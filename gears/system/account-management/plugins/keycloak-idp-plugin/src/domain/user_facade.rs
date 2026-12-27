//! `UserFacade` — provision/update/deprovision/list users against Keycloak
//! per DESIGN "Interactions & Sequences".
//!
//! Implements `provision_user_inner`, `update_user_inner`,
//! `deprovision_user_inner`, `get_user_inner`, and `list_users_inner` across
//! all three [`RealmBinding`] modes (Shared / Adopted / Created). Metadata decode,
//! secret-source selection (DESIGN "Domain Model"), and user-operation audit events
//! are handled within this facade; the SDK boundary in `idp_impl.rs`
//! translates [`PluginError`] into the typed `IdpUserOperationFailure`
//! variants (`Rejected` / `Unavailable` / `UnsupportedOperation` /
//! `NotFound` / `FieldNotWritable` / `InvalidRecord`).
//!
//! Both mutating paths that take a `user_id` from the caller
//! (`update_user_inner`, `deprovision_user_inner`) MUST verify the user's
//! stored `tenant_id` attribute against the requesting tenant before
//! writing. Users live in Keycloak, not the AM database, so the
//! authorization layer's SQL scope predicate never constrains these calls
//! and that attribute check is the only thing standing between a
//! tenant-scoped caller and another tenant's user records.
//!
//! `deprovision_user_inner` also requires membership in the tenant group:
//! the attributes mark users this plugin does not manage as well, first of
//! all the platform administrator bound at bootstrap.
//!
//! [`TenantFacade`]: crate::domain::tenant_facade::TenantFacade

use std::collections::HashSet;
use std::hash::Hasher;
use std::sync::Arc;
use std::time::Instant;

use account_management_sdk::idp_user::{
    IdpDeprovisionUserRequest, IdpGetUserRequest, IdpListUsersRequest, IdpProvisionUserRequest,
    IdpUpdateUserRequest, IdpUser, IdpUserAttribute, IdpUserFilterField, IdpUserPagination,
    IdpUserPatch,
};
use credstore_sdk::SecretRef;
use fnv::FnvHasher;
use serde::Deserialize;
use toolkit_odata::filter::{FilterField, FilterNode, FilterOp, ODataValue};
use toolkit_odata::{CursorV1, ODataOrderBy, OrderKey, Page, PageInfo, SortDir};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::{PROVISIONED_USER_TYPE, RealmAdminConfig, UserFacadeConfig, is_service_type};
use crate::domain::audit;
use crate::domain::error::{KcStatusKind, PluginError, redact_secrets};
use crate::domain::kc::KcAdminClient;
use crate::domain::kc::factory::{KeycloakAdminClientFactory, SecretSource};
use crate::domain::kc::transport::truncate_2kb;
use crate::domain::kc_provisioning::encode_component;
use crate::domain::metadata_codec::{MetadataCodec, RealmBinding, TenantIdpMetadataV1};
use crate::domain::ports::metrics::{
    FailureMetricsPort, FailureVariant, MetadataCodecMetricsPort, OrphanCompensationOutcome,
    PluginOp, UserOp, UserOpMetricsPort, VersionObserved,
};
use crate::domain::service_account_facade::KC_SA_USERNAME_PREFIX;
use toolkit_macros::domain_model;

// `failure_variant_label` lives in `crate::domain::error` (single source of truth).

/// The one answer for an absent user and for a record the caller's tenant
/// does not own, so the two cannot be told apart.
fn user_not_found(user_id: Uuid) -> PluginError {
    PluginError::UserOpNotFound {
        detail: format!("user {user_id} not found in this tenant scope"),
    }
}

/// Whether Keycloak says that the realm has no such user: `404` with
/// `{"error":"User not found"}`. Every request below `/users/{id}` is answered so.
///
/// Nothing else says it. For a missing realm Keycloak sends the same status with
/// `Realm not found.`, and a proxy before it can send a 404 or a 410 of its own while
/// Keycloak starts. Account Management takes "no such user" as proof and removes the
/// access of the user. So every other answer is a failure that may pass.
fn says_no_such_user(status: u16, body: &str) -> bool {
    status == 404
        && serde_json::from_str::<serde_json::Value>(body).is_ok_and(|body| {
            body.get("error")
                .is_some_and(|error| error == "User not found")
        })
}

/// The value of a user attribute that has exactly one. Keycloak stores user
/// attributes as lists; an absent, empty or multi-valued one has no single
/// value to trust.
fn single_attribute<'a>(record: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    match record.get("attributes")?.get(name)?.as_array()?.as_slice() {
        [only] => only.as_str(),
        _ => None,
    }
}

/// Whether the record does not have the user attribute: it is absent or an
/// empty list. A value that cannot be used, a JSON `null` included, is there.
fn attribute_is_unset(record: &serde_json::Value, name: &str) -> bool {
    match record.get("attributes").and_then(|all| all.get(name)) {
        None => true,
        Some(values) => values.as_array().is_some_and(Vec::is_empty),
    }
}

/// Refuse a record that exists but cannot be vouched for. `reason` goes to
/// the operator and names the attribute, the field or the setting to look at. It
/// must not have a value of the record, which can say something about a person.
///
/// The line does not say whose record it is. Account Management does, in
/// `am.user.audit`, when a single user was asked for. That line has the digest and the
/// length of the reason and not its text. They are here too, made in the same way, so
/// that an operator finds the one line with the other.
fn invalid_user_record(tenant_id: Uuid, realm_name: &str, reason: &str) -> PluginError {
    let mut digest = FnvHasher::default();
    digest.write(reason.as_bytes());
    tracing::warn!(
        target: "keycloak_idp_plugin.user_binding",
        expected_tenant_id = %tenant_id,
        realm_name = %realm_name,
        reason,
        provider_detail_digest = digest.finish(),
        provider_detail_len = reason.chars().count(),
        "user record cannot be verified; the reason names what to correct"
    );
    PluginError::UserOpInvalidRecord {
        detail: reason.to_owned(),
    }
}

/// Why the representation of a user cannot be decoded. The text of the error would
/// have the value, so only the name of the field is used.
fn undecodable(err: &serde_path_to_error::Error<serde_json::Error>) -> String {
    if err.path().iter().next().is_none() {
        // The only field that must be there.
        return "the record has no `id`".to_owned();
    }
    format!("the field `{}` cannot be decoded", err.path())
}

/// Re-tag any [`PluginError::KcRest`] surfaced inside the user-op saga as a
/// [`PluginError::UserOpUnavailable`] per DESIGN "API Contracts" — transport / timeout /
/// 5xx upstream failures all map to the "provider is unreachable" lane Phase
/// 15 boundary translates to [`IdpUserOperationFailure::Unavailable`].
/// Non-[`PluginError::KcRest`] variants (e.g.
/// [`PluginError::CredStoreRead`], [`PluginError::BootstrapPermsMissing`])
/// pass through unchanged so the Phase 15 boundary can translate them.
///
/// [`IdpUserOperationFailure::Unavailable`]: account_management_sdk::idp_user::IdpUserOperationFailure::Unavailable
fn user_translate_kc(e: PluginError) -> PluginError {
    match e {
        // Preserve `KcRest{Http(401)}` verbatim so any enclosing
        // `with_reactive_401` wrapper can detect the rotation signal and
        // retry with a refreshed bearer. Without this carve-out the
        // wrapper would never see a 401 (everything would already be
        // collapsed into `UserOpUnavailable`). A 401 that escapes the
        // wrapper (i.e. the second-strike scenario) falls through the
        // Phase-15 boundary to `IdpUserOperationFailure::Unavailable`
        // via the catch-all in `translate_user_op_failure` (idp_impl.rs).
        e @ PluginError::KcRest {
            status: KcStatusKind::Http(401),
            ..
        } => e,
        PluginError::KcRest {
            method,
            path_template,
            status,
            body_first_2kb,
        } => PluginError::UserOpUnavailable {
            detail: format!("kc:{method} {path_template} -> {status}: {body_first_2kb}"),
        },
        other => other,
    }
}

/// Attribute a KC 409 user-create body to the colliding unique field
///. The HTTP 409 status itself is the machine signal that a
/// uniqueness invariant fired — on this endpoint it has no other cause
/// — so the caller classifies EVERY 409 as a duplicate and this
/// function only refines which field, never whether.
///
/// KC's admin REST emits machine constants in `errorMessage` (from KC
/// code, not the locale-dependent login theme):
/// `"User exists with same username"`, `"User exists with same
/// email"`, and the combined `"User exists with same username or
/// email"` from the `ModelDuplicateException` path — on KC 26 the
/// combined constant is the ONLY 409 `createUser` produces directly.
/// Matched case-insensitively on the discriminating nouns; a message
/// naming both fields, an unparseable body, or unrecognised wording
/// all yield the honest [`UsernameOrEmail`] attribution — wording
/// drift can degrade the field token, never the 409 status.
///
/// [`UsernameOrEmail`]: account_management_sdk::IdpUserDuplicateField::UsernameOrEmail
fn classify_kc_conflict(body_text: &str) -> account_management_sdk::IdpUserDuplicateField {
    use account_management_sdk::IdpUserDuplicateField as F;
    let msg = serde_json::from_str::<serde_json::Value>(body_text)
        .ok()
        .and_then(|v| v.get("errorMessage")?.as_str().map(str::to_ascii_lowercase));
    let Some(msg) = msg else {
        return F::UsernameOrEmail;
    };
    match (msg.contains("username"), msg.contains("email")) {
        (true, false) => F::Username,
        (false, true) => F::Email,
        _ => F::UsernameOrEmail,
    }
}

/// Detect a KC 400 password-policy reject on user-create.
/// KC signals policy failures in two shapes depending on version/path:
/// `{"errorMessage": "Password policy not met"}` (admin user-create with
/// an embedded credential) and `{"error": "invalidPasswordMinLengthMessage",
/// "error_description": ...}` (credential endpoints). Both carry an
/// `invalidPassword*` key or the literal "password policy" phrase; other
/// 400s (malformed payload, unknown fields) return `false` and keep the
/// current handling.
fn is_kc_password_policy_reject(body_text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body_text) else {
        return false;
    };
    let field_str = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let error_message = field_str("errorMessage");
    let error = field_str("error");
    error_message.contains("password policy")
        || error_message.starts_with("invalidpassword")
        || error.starts_with("invalidpassword")
}

/// Map a Keycloak `UserRepresentation` property name onto the SDK
/// attribute token AM attributes field violations to.
///
/// `display_name` is absent by design: it is not a KC property at all
/// (see [`UserFacade::user_rep_to_idp_user`] — AM's `display_name` is
/// *derived* from `firstName`/`lastName`), so KC can never name it in a
/// validation error. The un-writability of `display_name` is a static
/// fact about this plugin's mapping, rejected before any KC call by
/// [`UserFacade::preflight_unwritable_attribute`].
fn kc_field_to_attribute(kc_field: &str) -> Option<IdpUserAttribute> {
    match kc_field {
        "username" => Some(IdpUserAttribute::Username),
        "email" => Some(IdpUserAttribute::Email),
        "firstName" => Some(IdpUserAttribute::FirstName),
        "lastName" => Some(IdpUserAttribute::LastName),
        _ => None,
    }
}

/// Detect a KC read-only-attribute reject on user-update and localise it
/// to every refused attribute the body names.
///
/// This is the SAFETY NET, not the primary mechanism: `update_user` decides
/// writability up front from the structured
/// `userProfileMetadata.attributes[].readOnly` flags
/// ([`UserFacade::read_user_for_update`]), so a well-behaved patch never
/// reaches here. This path catches what pre-flight cannot: a KC that does not
/// serve profile metadata, a lock introduced between the read and the write,
/// or a lock the metadata does not model.
///
/// # Signal precedence
///
/// 1. **`errorMessage` equals a known read-only message KEY.** KC returns a
///    message key, not localized prose — verified against KC 26.5.3, where the
///    body is byte-identical under `Accept-Language: de`:
///    `{"field":"username","errorMessage":"error-user-attribute-read-only","params":["username"]}`.
///    Exact comparison only, over keys observed in real response bodies — see
///    the list's own notes on what is excluded and why. There is deliberately
///    NO substring fallback: a phrase test over the message could only add
///    false positives on unrelated 400s (`"cannot link read-only federated
///    store"` is not a locked field). KC does define
///    `updateReadOnlyAttributesRejectedMessage` for the legacy
///    read-only-attributes rejection, so that path is not keyless as such — it
///    is merely unproven on the admin API, and unreachable for the five profile
///    fields AM patches.
/// 2. **`field` from the body**, whether the body is that flat object or the
///    `{"errors":[…]}` array some validation paths emit. KC names the refused
///    property itself, so it is always preferred over inference, and EVERY
///    named entry is collected -- a multi-field patch can draw one `errors[]`
///    entry per locked attribute, and the caller needs the whole set in one
///    round trip, not just the first.
/// 3. **Single-touched-attribute inference**, only once (1) has already
///    established this IS a read-only reject and no entry named a modelled
///    field. Bounded by construction: it chooses *which* field, never
///    *whether*, so it cannot manufacture a locked-field error out of an
///    unrelated failure.
///
/// Returns an empty `Vec` for any 400 that is not a read-only reject, and for
/// a read-only reject that cannot be attributed to a modelled request
/// property — the caller then uses the generic rejection lane rather than
/// blaming an arbitrary field.
///
/// Several unrelated Keycloak features land here, which is why detection is not
/// tied to one config source:
///
/// * **Realm flag** — `editUsernameAllowed=false` locks `username`. This is
///   Keycloak's DEFAULT and needs no federation, so on a stock platform it is
///   the most likely trigger of this whole code path. Verified against the
///   `platform` realm: renaming a login is refused there out of the box.
/// * **Declarative user profile** (default since KC 24) — an attribute whose
///   `permissions.edit` excludes the caller. Produces the per-field
///   `errors[]` shape handled first below.
/// * **Federated read-only attributes** — an LDAP/User-Storage provider in
///   `editMode=READ_ONLY`, or an individual `user-attribute-ldap-mapper` with
///   `read.only=true`. The external directory owns the value, so Keycloak
///   refuses to write it.
/// * **Keycloak's internal attribute guard** — over system attributes
///   (`LDAP_ID`, `LDAP_ENTRY_DN`, `KERBEROS_PRINCIPAL`, `CREATED_TIMESTAMP`,
///   …). AM patches none of these — [`IdpUserAttribute`] models only the five
///   profile fields — so this cannot fire from here. Listed for completeness,
///   NOT handled: it surfaces as a generic `UserOpRejected` 400 if a future
///   field mapping ever reaches it, which is the correct conservative outcome
///   for a request AM should never have sent.
///
/// AM does not need to distinguish them: from a caller's perspective all four
/// mean "this provider will not let you write this field", which is exactly
/// what `IDP_MANAGED_FIELD` says.
fn classify_kc_read_only_reject(
    body_text: &str,
    touched: &[IdpUserAttribute],
) -> Vec<IdpUserAttribute> {
    /// The one message key KC is known to return for a read-only-attribute
    /// refusal. Compared for equality, not searched for: it is a stable
    /// identifier, byte-identical from KC 26.5.3 under `Accept-Language: de`.
    ///
    /// Observed verbatim:
    /// `{"field":"username","errorMessage":"error-user-attribute-read-only","params":["username"]}`
    ///
    /// Should a second key ever need adding, it MUST come with an observed
    /// admin-API body. Two earlier guesses did not: `error-user-read-only`
    /// turned out not to exist in KC 26.5.3's bundles at all, and a substring
    /// test over the message could only ever add false positives (an unrelated
    /// 400 reading `"cannot link read-only federated store"` is not a locked
    /// field). Real keys that remain excluded for want of evidence that the
    /// admin API returns them as `errorMessage` rather than rendering them as
    /// themed display text: `updateReadOnlyAttributesRejectedMessage` (the
    /// legacy read-only-attributes rejection), `readOnlyUserMessage`,
    /// `readOnlyUsernameMessage`, `readOnlyPasswordMessage`.
    const READ_ONLY_MESSAGE_KEY: &str = "error-user-attribute-read-only";

    let Ok(v) = serde_json::from_str::<serde_json::Value>(body_text) else {
        return Vec::new();
    };

    // KC states the refusal either as a flat object or as an `errors[]` array,
    // so treat the body as a list of candidate entries: the array's members
    // when present (most specific), then the root object itself.
    let nested: &[serde_json::Value] = v
        .get("errors")
        .and_then(serde_json::Value::as_array)
        .map_or(&[], Vec::as_slice);

    let mut read_only_signalled = false;
    let mut fields = Vec::new();
    for entry in nested.iter().chain(std::iter::once(&v)) {
        if entry
            .get("errorMessage")
            .and_then(serde_json::Value::as_str)
            != Some(READ_ONLY_MESSAGE_KEY)
        {
            continue;
        }
        read_only_signalled = true;
        // KC named the property — collected rather than returned
        // immediately, because a multi-field patch can draw one entry per
        // locked attribute and the caller needs the whole set. A field AM
        // does not model (a custom realm attribute) still signals a
        // read-only reject even though it contributes nothing to `fields`.
        if let Some(attribute) = entry
            .get("field")
            .and_then(serde_json::Value::as_str)
            .and_then(kc_field_to_attribute)
            && !fields.contains(&attribute)
        {
            fields.push(attribute);
        }
    }
    // No entry named a modelled field. A single-attribute patch is still
    // unambiguous: the refusal can only be about that one.
    if fields.is_empty()
        && read_only_signalled
        && let [only] = touched
    {
        fields.push(*only);
    }
    fields
}

/// A record of the requested tenant that passed
/// [`UserFacade::verify_tenant_user`].
#[domain_model]
enum TenantRecord {
    /// The type of the record says that it is a user.
    User(UserRep),
    /// The record has no type. It is a user only if it is in the tenant group.
    Untyped(UserRep),
}

/// The part of Keycloak's `GroupRepresentation` that the membership check
/// needs. The id stays a string: a realm may hold groups whose ids are not
/// UUIDs, and one of them must not fail the read.
#[allow(unknown_lints, de0101_no_serde_in_contract)]
#[domain_model]
#[derive(Deserialize)]
struct GroupRep {
    id: String,
}

/// Subset of Keycloak's `UserRepresentation` the facade needs:
///
/// * UUID discovery after `provision_user` — only `id` is required.
/// * `list_users` group-members listing — `id` + profile fields the
///   facade projects into [`IdpUser`].
///
/// `firstName` / `lastName` are concatenated into [`IdpUser::display_name`]
/// per DESIGN "Interactions & Sequences" (KC `firstName + lastName` is the canonical KC profile
/// shape; OIDC `name` claim is not surfaced by the admin REST endpoint).
// Field subset of Keycloak's `UserRepresentation`; the derive is the decoder.
#[allow(unknown_lints, de0101_no_serde_in_contract)]
#[domain_model]
#[derive(Deserialize)]
struct UserRep {
    id: Uuid,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, rename = "firstName")]
    first_name: Option<String>,
    #[serde(default, rename = "lastName")]
    last_name: Option<String>,
}

/// Decoded view of the `IdpUserPagination.cursor` opaque string, as
/// constructed by [`UserFacade::encode_cursor`] and consumed by
/// [`UserFacade::decode_cursor`].
///
/// Wire format is [`toolkit_odata::CursorV1`] base64url-JSON — the same
/// cursor envelope AM's tenant `list_children` flow uses, so `OData`
/// extractor parsing + handler order-recovery (`ODataOrderBy::
/// from_signed_tokens(&c.s)`) work uniformly across the
/// plugin-emitted and AM-native cursor paths (see
/// `account-management/src/api/rest/handlers/users.rs::
/// lower_odata_to_list_users_query`).
///
/// Field mapping into [`CursorV1`]:
///
///   * `k` — the last emitted user's key tuple, one projected string
///     per key of the effective order (see [`ListUsersOrder`]). When
///     the full tuple would push the cursor past
///     [`IdpUserPagination::MAX_CURSOR_LEN`] (long profile values
///     across several keys), the profile values are cut to a common
///     byte cap and `k` carries one extra trailing element: a mask of
///     `'0'` / `'1'`, one per key, marking the values that are now
///     strict prefixes. The `id` value is never cut, so the cursor
///     still names its row exactly (see
///     [`UserFacade::list_users_impl`]'s cursor skip).
///   * `o` / `s` — the effective order's leading direction and signed
///     tokens (e.g. `"+username,+id"`). AM's handler recovers
///     `req.order` from `s` on continuation requests and checks it
///     against the `IdpUserFilterField` allow-list, so `s` only ever
///     names fields from that set (DESIGN "Interactions & Sequences").
///   * `f = Some(filter_hash)` — short FNV-1a fingerprint of
///     `(tenant_id, realm_name, id_filter, string_filters)`. A realm
///     re-binding or filter change across pages surfaces as
///     `invalid cursor`.
///   * `d = "fwd"` — the plugin does not implement backward
///     pagination (it would require fetching from an offset > 0,
///     which v1 forbids).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListUsersCursor {
    filter_hash: String,
    last_key: Vec<String>,
    /// Indices into `last_key` whose value is a strict prefix of the
    /// row's sort value; empty when the tuple is carried in full.
    truncated: Vec<usize>,
}

/// Effective `list_users` order, resolved from
/// `IdpListUsersRequest.order` against the [`IdpUserFilterField`]
/// allow-list. Always ends in an `id` key, so it is a total order.
#[domain_model]
#[derive(Debug, Clone)]
struct ListUsersOrder {
    /// Wire form, pinned in [`CursorV1::s`] / [`CursorV1::o`].
    odata: ODataOrderBy,
    /// Typed keys, parallel to `odata.0`.
    keys: Vec<(IdpUserFilterField, SortDir)>,
}

impl ListUsersOrder {
    /// Resolve the effective order: the request's order, or
    /// `username ASC` when a direct SPI caller omits it, with an
    /// `id ASC` tiebreaker appended — the same default and tiebreaker
    /// AM injects before SPI dispatch and `static-idp-plugin` applies.
    ///
    /// # Errors
    ///
    /// [`PluginError::UserOpUnsupported`] when a key names a field
    /// outside [`IdpUserFilterField`] (e.g. `created_at`).
    fn resolve(order: Option<&ODataOrderBy>) -> Result<Self, PluginError> {
        let odata = order
            .cloned()
            .unwrap_or_else(|| {
                ODataOrderBy(vec![OrderKey {
                    field: IdpUserFilterField::Username.name().to_owned(),
                    dir: SortDir::Asc,
                }])
            })
            .ensure_tiebreaker(IdpUserFilterField::Id.name(), SortDir::Asc);
        let keys = odata
            .0
            .iter()
            .map(|key| {
                IdpUserFilterField::FIELDS
                    .iter()
                    .find(|f| f.name() == key.field)
                    .map(|f| (*f, key.dir))
                    .ok_or_else(|| PluginError::UserOpUnsupported {
                        detail: format!("list_users: unsupported order field `{}`", key.field),
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { odata, keys })
    }

    /// Project `rep` to its key tuple under this order. Each key maps to
    /// a comparable string: `id` via its canonical text form, absent or
    /// empty profile fields as `""` (KC stores a cleared field as `""`,
    /// and [`UserFacade::user_rep_to_idp_user`] reads it back as absent)
    /// — the same projection `static-idp-plugin` sorts on.
    fn project(&self, rep: &UserRep) -> Vec<String> {
        self.keys
            .iter()
            .map(|(field, _)| match field {
                IdpUserFilterField::Id => rep.id.to_string(),
                IdpUserFilterField::Username => rep.username.clone().unwrap_or_default(),
                IdpUserFilterField::Email => rep.email.clone().unwrap_or_default(),
                IdpUserFilterField::DisplayName => {
                    UserFacade::user_rep_display_name(rep).unwrap_or_default()
                }
                IdpUserFilterField::FirstName => rep.first_name.clone().unwrap_or_default(),
                IdpUserFilterField::LastName => rep.last_name.clone().unwrap_or_default(),
            })
            .collect()
    }

    /// Compare two key tuples key by key, applying each key's direction.
    fn compare(&self, a: &[String], b: &[String]) -> std::cmp::Ordering {
        for (idx, (_, dir)) in self.keys.iter().enumerate() {
            let lhs = a.get(idx).map_or("", String::as_str);
            let rhs = b.get(idx).map_or("", String::as_str);
            let ord = match dir {
                SortDir::Asc => lhs.cmp(rhs),
                SortDir::Desc => rhs.cmp(lhs),
            };
            if !ord.is_eq() {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    }

    /// Whether `key` is the row `cursor` was issued for: every full
    /// value equal, every truncated value a prefix. The `id` value is
    /// never truncated, so at most one row matches.
    fn matches_cursor(&self, key: &[String], cursor: &ListUsersCursor) -> bool {
        (0..self.keys.len()).all(|idx| {
            let value = key.get(idx).map_or("", String::as_str);
            let stored = cursor.last_key.get(idx).map_or("", String::as_str);
            if cursor.truncated.contains(&idx) {
                value.starts_with(stored)
            } else {
                value == stored
            }
        })
    }

    /// Whether `key` sorts strictly after the cursor's position, judged
    /// from the stored values alone. A truncated value only bounds the
    /// row's real value by a prefix, so a `key` value that extends the
    /// same prefix cannot be placed: it counts as after (re-emitted
    /// rather than skipped).
    fn is_after_cursor(&self, key: &[String], cursor: &ListUsersCursor) -> bool {
        for (idx, (_, dir)) in self.keys.iter().enumerate() {
            let value = key.get(idx).map_or("", String::as_str);
            let stored = cursor.last_key.get(idx).map_or("", String::as_str);
            let ord = if cursor.truncated.contains(&idx) {
                if value.len() > stored.len() && value.starts_with(stored) {
                    return true;
                }
                // Equal to the prefix means shorter than the real value.
                value.cmp(stored).then(std::cmp::Ordering::Less)
            } else {
                value.cmp(stored)
            };
            let ord = match dir {
                SortDir::Asc => ord,
                SortDir::Desc => ord.reverse(),
            };
            if !ord.is_eq() {
                return ord.is_gt();
            }
        }
        false
    }

    /// Leading key's direction, pinned in [`CursorV1::o`].
    fn primary_dir(&self) -> SortDir {
        self.keys.first().map_or(SortDir::Asc, |(_, dir)| *dir)
    }
}

/// FNV-1a 64-bit offset basis / prime — deterministic, non-cryptographic
/// fingerprint (DE0708: no non-FIPS hashers). Public Fowler–Noll–Vo spec with
/// fixed constants → identical output across Rust versions and platforms.
const FNV1A_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01B3;

/// Mix `bytes` into an in-progress FNV-1a 64-bit state.
fn fnv1a_update(state: &mut u64, bytes: impl AsRef<[u8]>) {
    for &b in bytes.as_ref() {
        *state ^= u64::from(b);
        *state = state.wrapping_mul(FNV1A_PRIME);
    }
}

/// Pagination direction pinned in [`CursorV1::d`]; forward-only.
const CURSOR_DIRECTION: &str = "fwd";

/// Hard cap on the total tenant-group members drained in one
/// `list_users` call. Bounds memory on a pathological membership;
/// reaching it is logged loudly in `list_users_impl` rather than
/// silently truncating. The realm-wide `/users?q=tenant_id:UUID`
/// path is the scale answer past this cap.
const MEMBERS_DRAIN_HARD_CAP: usize = 10_000;

/// String-field match operator lowered from the `OData` `$filter`.
#[domain_model]
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum StringMatchOp {
    /// `eq` — exact, case-sensitive (mirrors KC `exact=true`).
    Eq,
    /// `contains` — substring, case-insensitive (user search).
    Contains,
}

/// Client-side predicate lowered from the typed `OData` `$filter`,
/// evaluated over each KC-fetched member. Mirrors the operator subset
/// the `/users` list contract supports: `and` / `or` of `eq` /
/// `contains` clauses on the string fields (`username` / `email` /
/// `first_name` / `last_name` / `display_name`), and exact typed UUID sets
/// (`id in (...)`) at any supported nesting level.
///
/// `id eq <uuid>` is captured separately by
/// [`UserFacade::extract_id_filter`]; inside a top-level `and` it
/// lowers to [`StringMatcher::Always`] here, and inside an `or` it is
/// rejected (the id half cannot be hoisted out of a disjunction).
///
/// [`StringMatcher::Always`] is the "no string constraint" identity
/// (the no-`$filter` case) and matches every member.
#[domain_model]
#[derive(Default, PartialEq, Eq, Debug, Clone)]
enum StringMatcher {
    #[default]
    Always,
    /// Exact typed ID set, evaluated in place even inside a composite filter.
    IdSet(std::collections::BTreeSet<Uuid>),
    Field {
        field: IdpUserFilterField,
        op: StringMatchOp,
        needle: String,
    },
    All(Vec<StringMatcher>),
    Any(Vec<StringMatcher>),
}

impl StringMatcher {
    /// `true` when `rep` satisfies the predicate. `Always` matches
    /// unconditionally; `All` is conjunction, `Any` disjunction. A
    /// `Field` clause reads the named field off the rep and applies
    /// `op` (case-insensitive substring for `Contains`, exact for
    /// `Eq`); a field absent on the rep never matches.
    fn matches(&self, rep: &UserRep) -> bool {
        match self {
            StringMatcher::Always => true,
            StringMatcher::IdSet(ids) => ids.contains(&rep.id),
            StringMatcher::All(children) => children.iter().all(|c| c.matches(rep)),
            StringMatcher::Any(children) => children.iter().any(|c| c.matches(rep)),
            StringMatcher::Field { field, op, needle } => {
                let actual: Option<String> = match field {
                    IdpUserFilterField::Username => rep.username.clone(),
                    IdpUserFilterField::Email => rep.email.clone(),
                    IdpUserFilterField::FirstName => rep.first_name.clone(),
                    IdpUserFilterField::LastName => rep.last_name.clone(),
                    IdpUserFilterField::DisplayName => UserFacade::user_rep_display_name(rep),
                    // `id` never reaches a Field clause (handled in the
                    // builder); treat defensively as non-matching.
                    IdpUserFilterField::Id => None,
                };
                match (actual, op) {
                    (Some(a), StringMatchOp::Eq) => a == *needle,
                    (Some(a), StringMatchOp::Contains) => {
                        a.to_lowercase().contains(needle.to_lowercase().as_str())
                    }
                    (None, _) => false,
                }
            }
        }
    }

    /// Feed the predicate into the cursor `filter_hash` in a canonical,
    /// collision-resistant shape (variant tag + length-prefixed parts)
    /// so a continuation cursor is only valid for an identical filter.
    fn feed_hash(&self, state: &mut u64) {
        match self {
            StringMatcher::Always => fnv1a_update(state, [0u8]),
            StringMatcher::IdSet(ids) => {
                fnv1a_update(state, [4u8]);
                fnv1a_update(state, ids.len().to_be_bytes());
                for id in ids {
                    fnv1a_update(state, id.as_bytes());
                }
            }
            StringMatcher::Field { field, op, needle } => {
                let field_tag: u8 = match field {
                    IdpUserFilterField::Id => 0,
                    IdpUserFilterField::Username => 1,
                    IdpUserFilterField::Email => 2,
                    IdpUserFilterField::FirstName => 3,
                    IdpUserFilterField::LastName => 4,
                    IdpUserFilterField::DisplayName => 5,
                };
                let op_tag: u8 = match op {
                    StringMatchOp::Eq => 0,
                    StringMatchOp::Contains => 1,
                };
                fnv1a_update(state, [1u8]);
                fnv1a_update(state, [field_tag]);
                fnv1a_update(state, [op_tag]);
                fnv1a_update(state, needle.len().to_be_bytes());
                fnv1a_update(state, needle.as_bytes());
            }
            StringMatcher::All(children) => {
                fnv1a_update(state, [2u8]);
                fnv1a_update(state, children.len().to_be_bytes());
                for c in children {
                    c.feed_hash(state);
                }
            }
            StringMatcher::Any(children) => {
                fnv1a_update(state, [3u8]);
                fnv1a_update(state, children.len().to_be_bytes());
                for c in children {
                    c.feed_hash(state);
                }
            }
        }
    }
}

/// Keycloak-backed user operations (provision / deprovision / update / list) within a tenant.
#[domain_model]
pub struct UserFacade {
    cfg: UserFacadeConfig,
    realm_admin_cfg: RealmAdminConfig,
    kc_factory: Arc<KeycloakAdminClientFactory>,
    codec: Arc<MetadataCodec>,
    // Segregated metric ports (DESIGN "Observability"). One `Arc` per subdomain.
    user_metrics: Arc<dyn UserOpMetricsPort>,
    metadata_metrics: Arc<dyn MetadataCodecMetricsPort>,
    failure_metrics: Arc<dyn FailureMetricsPort>,
}

impl UserFacade {
    /// Construct the facade over the Keycloak admin-client factory, metadata codec and
    /// segregated metric ports.
    #[must_use]
    pub fn new(
        cfg: UserFacadeConfig,
        realm_admin_cfg: RealmAdminConfig,
        kc_factory: Arc<KeycloakAdminClientFactory>,
        codec: Arc<MetadataCodec>,
        user_metrics: Arc<dyn UserOpMetricsPort>,
        metadata_metrics: Arc<dyn MetadataCodecMetricsPort>,
        failure_metrics: Arc<dyn FailureMetricsPort>,
    ) -> Self {
        Self {
            cfg,
            realm_admin_cfg,
            kc_factory,
            codec,
            user_metrics,
            metadata_metrics,
            failure_metrics,
        }
    }

    /// Provision a user in the tenant's bound realm (DESIGN "Interactions & Sequences").
    ///
    /// 1. Decode tenant metadata.
    /// 2. Resolve realm-admin secret source (env for default-shared,
    ///    `OpenBao` [`SecretRef`] otherwise — DESIGN "Domain Model").
    /// 3. `POST /admin/realms/{realm}/users` with `requiredActions` from
    ///    config.
    /// 4. Discover the user's UUID via
    ///    `GET .../users?username=...&exact=true` (defensive — sibling Phase
    ///    10 client-create uses the same pattern instead of parsing
    ///    `Location`).
    /// 5. Add the user to the tenant group via
    ///    `PUT .../users/{uuid}/groups/{tenant_group_id}`.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UserOpRejected`] — malformed metadata, KC 409 on
    ///   user-create (duplicate), or KC 404 on group-add (tenant group
    ///   disappeared).
    /// * [`PluginError::UserOpUnavailable`] — KC 5xx / transport / timeout
    ///   on any step (re-tagged from [`PluginError::KcRest`] by
    ///   [`user_translate_kc`]).
    /// * [`PluginError::CredStoreRead`] — realm-admin credential resolution
    ///   failure from `OpenBao` (Adopted / Created modes; Phase 15 maps this
    ///   via the same boundary table as the tenant-side facade).
    pub async fn provision_user_inner(
        &self,
        ctx: &SecurityContext,
        req: &IdpProvisionUserRequest,
    ) -> Result<IdpUser, PluginError> {
        let started = Instant::now();
        let result = self.provision_user_impl(req).await;
        let elapsed = started.elapsed().as_secs_f64();
        self.user_metrics
            .user_op_duration(UserOp::ProvisionUser, elapsed);
        match &result {
            Ok((user, realm_name, realm_binding)) => {
                audit::emit_user_provisioned(
                    ctx,
                    req.tenant_context.tenant_id,
                    realm_name,
                    *realm_binding,
                    user.id,
                    &user.username,
                );
            }
            Err(e) => {
                self.record_user_op_failure(PluginOp::ProvisionUser, e);
            }
        }
        result.map(|(user, _, _)| user)
    }

    /// Inner implementation returning the [`IdpUser`] plus the bound
    /// realm name / binding so the outer wrapper can emit a fully-labelled
    /// `user.provisioned` audit event without re-decoding the metadata.
    #[allow(
        clippy::cognitive_complexity,
        reason = "flat provisioning sequence (decode metadata -> resolve realm -> create user -> set credential -> compensate on failure) is the ordering reviewers verify against DESIGN 5.2; extracting steps would scatter the compensation path"
    )]
    async fn provision_user_impl(
        &self,
        req: &IdpProvisionUserRequest,
    ) -> Result<(IdpUser, String, RealmBinding), PluginError> {
        // ---- Step 1: decode metadata. ----
        let metadata = self.decode_tenant_metadata(req.tenant_context.metadata.as_ref())?;

        // ---- Step 2: resolve realm-admin secret source. ----
        let secret_source = self.build_secret_source(&metadata)?;

        // ---- Step 4: create user in target realm. ----
        //
        // Each KC step is wrapped INDIVIDUALLY in `with_reactive_401`
        // (not as a single block) because `create_user` is the only
        // non-idempotent step in the chain: a block-level retry would
        // re-issue the POST on the 2nd pass and trip KC's 409
        // duplicate-username branch, surfacing as a phantom
        // `UserOpRejected` to AM. Per-call wrapping keeps each retry
        // narrowly scoped to the call whose token was rejected.
        self.kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    // Clone-in-closure: the `Fn` bound requires the
                    // closure to be callable multiple times (the
                    // wrapper may invoke it twice on a 401 retry), so
                    // owned-`String` captures must clone here rather
                    // than be moved by the inner `async move`.
                    let realm_name = metadata.realm_name.clone();
                    async move { self.create_user(&realm_admin, &realm_name, req).await }
                },
            )
            .await
            .map_err(user_translate_kc)?;

        // ---- Step 5: discover the new user's UUID. ----
        let user_uuid = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    let username = req.payload.username.clone();
                    async move {
                        self.lookup_user_uuid(&realm_admin, &realm_name, &username)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;

        // ---- Step 6: add user to tenant group. ----
        // If the group-add fails after the user was just created, the
        // user is orphaned in KC with no tenant binding. Best-effort
        // delete the user before propagating the error so AM doesn't
        // leave a permanent dangling identity behind. Delete failure
        // is logged but doesn't override the original group-add error
        // — operators see the primary failure first.
        let add_result = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    let tenant_group_id = metadata.tenant_group_id;
                    async move {
                        self.add_user_to_group(
                            &realm_admin,
                            &realm_name,
                            user_uuid,
                            tenant_group_id,
                        )
                        .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc);
        if let Err(group_err) = add_result {
            // Compensation: delete the orphan user. Same reactive-401
            // wrap so a rotated secret doesn't break the compensation
            // path (which would leave a permanent dangling identity).
            let compensation = self
                .kc_factory
                .with_reactive_401(
                    &metadata.realm_name,
                    &metadata.admin_client_id,
                    &secret_source,
                    |realm_admin| {
                        let realm_name = metadata.realm_name.clone();
                        async move { self.delete_user(&realm_admin, &realm_name, user_uuid).await }
                    },
                )
                .await
                .map_err(user_translate_kc);
            if let Err(compensation_err) = compensation {
                tracing::warn!(
                    target: "keycloak_idp_plugin.user_facade",
                    user_uuid = %user_uuid,
                    realm = %metadata.realm_name,
                    primary_error = %group_err,
                    compensation_error = %compensation_err,
                    "orphan-user compensation FAILED: KC user remains without tenant binding",
                );
                // Emit the actionable counter so dashboards alert on
                // dangling KC users — `tracing::warn!` alone isn't a
                // metric and operators have no way to graph it.
                self.user_metrics
                    .orphan_user_compensation(OrphanCompensationOutcome::Failed);
            } else {
                tracing::info!(
                    target: "keycloak_idp_plugin.user_facade",
                    user_uuid = %user_uuid,
                    realm = %metadata.realm_name,
                    primary_error = %group_err,
                    "orphan-user compensation OK: deleted KC user after add_user_to_group failure",
                );
                self.user_metrics
                    .orphan_user_compensation(OrphanCompensationOutcome::Ok);
            }
            return Err(group_err);
        }

        // ---- Step 7: build the projection. ----
        let mut user = IdpUser::new(user_uuid, &req.payload.username);
        if let Some(email) = req.payload.email.as_ref() {
            user = user.with_email(email);
        }
        if let Some(display_name) = req.payload.display_name.as_ref() {
            user = user.with_display_name(display_name);
        }
        Ok((user, metadata.realm_name, metadata.realm_binding))
    }

    /// Shared failure-recording helper for user-op sites. Increments both
    /// the generic `keycloak_idp_plugin_failure_total` counter and (when the
    /// underlying error is a metadata-decode failure) the dedicated
    /// `keycloak_idp_plugin_metadata_decode_failure_total` trigger metric.
    fn record_user_op_failure(&self, op: PluginOp, e: &PluginError) {
        if let PluginError::MetadataDecode(de) = e {
            self.metadata_metrics
                .metadata_decode_failure(VersionObserved::from(de));
        }
        self.failure_metrics.failure(op, FailureVariant::from(e));
    }

    /// Decode the persisted [`TenantIdpMetadataV1`] from an optional metadata
    /// blob. A missing or malformed blob is a user-op rejection (the tenant
    /// must exist and be bound before users can be provisioned into it).
    ///
    /// All three user-op entry points (`provision_user_impl`,
    /// `deprovision_user_impl`, `list_users_impl`) share this single decode
    /// step so error messages and error variant stay consistent.
    ///
    /// **Variant preservation**: a malformed blob surfaces as
    /// [`PluginError::MetadataDecode`] (not `UserOpRejected`), so
    /// [`record_user_op_failure`]'s dedicated
    /// `metadata_decode_failure` counter fires with the right
    /// `version_observed` label on the user-side path symmetric with
    /// the tenant-side. The SDK boundary in `idp_impl.rs` translates
    /// `MetadataDecode` to `IdpUserOperationFailure::Rejected`, so
    /// AM sees the same `Rejected` shape as before — but operators
    /// now keep the per-decode-variant telemetry.
    ///
    /// [`record_user_op_failure`]: Self::record_user_op_failure
    fn decode_tenant_metadata(
        &self,
        blob: Option<&serde_json::Value>,
    ) -> Result<TenantIdpMetadataV1, PluginError> {
        match self.codec.decode(blob.cloned()) {
            Ok(Some(m)) => Ok(m),
            Ok(None) => Err(PluginError::UserOpRejected {
                detail: "metadata decode failed: tenant has no persisted IdP metadata".into(),
            }),
            // Keep the typed `DecodeError` so the dedicated decode-
            // failure counter can be incremented at the failure-
            // recording seam. The Phase 15 SDK boundary translates
            // `MetadataDecode` → `IdpUserOperationFailure::Rejected`
            // so AM sees no behaviour change.
            Err(e) => Err(PluginError::MetadataDecode(e)),
        }
    }

    /// DESIGN "Domain Model" selection: Shared blobs are persisted with
    /// `admin_secret_ref = None` and resolve via the env-backed inline
    /// secret (the `${VAR}` placeholder is expanded at module init via
    /// toolkit's `ExpandVars`); Adopted / Created always carry a templated
    /// `OpenBao` [`SecretRef`] on the metadata blob.
    fn build_secret_source(
        &self,
        metadata: &TenantIdpMetadataV1,
    ) -> Result<SecretSource, PluginError> {
        if let Some(ref_str) = metadata.admin_secret_ref.as_ref() {
            let secret_ref = SecretRef::new(ref_str).map_err(|e| PluginError::UserOpRejected {
                detail: format!("admin_secret_ref invalid: {e}"),
            })?;
            Ok(SecretSource::OpenBaoRef(secret_ref))
        } else {
            Ok(SecretSource::Inline(
                self.realm_admin_cfg
                    .default_shared_realm_secret
                    .clone_into_secret_string(),
            ))
        }
    }

    /// `POST /admin/realms/{realm}/users` with the canonical create-user
    /// payload (DESIGN "Interactions & Sequences"). Returns success on any 2xx. Every 409 is
    /// [`PluginError::UserOpDuplicate`] — the status itself is the
    /// uniqueness signal; KC's `errorMessage` only refines the colliding
    /// field. A 400/422 carrying a KC password-policy reject
    /// becomes [`PluginError::UserOpPasswordPolicy`], any other 400/422
    /// is a terminal [`PluginError::UserOpRejected`]; 5xx / transport /
    /// timeout re-tag as [`PluginError::UserOpUnavailable`] via
    /// [`user_translate_kc`].
    async fn create_user(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        req: &IdpProvisionUserRequest,
    ) -> Result<(), PluginError> {
        let url = format!(
            "{}admin/realms/{}/users",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
        );
        let mut body = serde_json::Map::new();
        body.insert(
            "username".into(),
            serde_json::Value::String(req.payload.username.clone()),
        );
        body.insert("enabled".into(), serde_json::Value::Bool(true));
        // Tenant-scoped users always get `user_type=user`. The realm protocol
        // mapper consumes this attribute into the `user_type` JWT claim that
        // the AuthN plugin propagates into the SecurityContext. Platform /
        // system identities have separate provisioning paths and set their
        // own `user_type` outside this facade.
        body.insert(
            "attributes".into(),
            serde_json::json!({
                "tenant_id": [req.tenant_context.tenant_id.to_string()],
                "user_type": [PROVISIONED_USER_TYPE],
            }),
        );
        // Required actions: start from the plugin-level default and append
        // UPDATE_PASSWORD when the caller supplied a temporary password. This
        // preserves operator-configured baseline (e.g. VERIFY_EMAIL in prod)
        // while still honouring the per-request temporary-credential signal.
        let mut required_actions: Vec<String> = self.cfg.default_user_required_actions.clone();
        if let Some(pw) = req.payload.password.as_ref()
            && pw.temporary
            && !required_actions.iter().any(|a| a == "UPDATE_PASSWORD")
        {
            required_actions.push("UPDATE_PASSWORD".to_owned());
        }
        // `emailVerified` is derived from `required_actions` so the two stay
        // coupled: KC silently skips the `VERIFY_EMAIL` action when the user
        // is already marked verified. When the operator opts users into
        // VERIFY_EMAIL we send `emailVerified=false` so the verify-email
        // flow actually gates token issuance; otherwise AM is treated as
        // authoritative for the address and the user is immediately usable
        // for the password grant. Single source of truth prevents the
        // classic misconfiguration where `[VERIFY_EMAIL]` is set but the
        // pre-verified flag silently nullifies it.
        let email_verified = !required_actions.iter().any(|a| a == "VERIFY_EMAIL");
        body.insert(
            "emailVerified".into(),
            serde_json::Value::Bool(email_verified),
        );
        body.insert(
            "requiredActions".into(),
            serde_json::json!(required_actions),
        );
        if let Some(email) = req.payload.email.as_ref() {
            body.insert("email".into(), serde_json::Value::String(email.clone()));
        }
        if let Some(first_name) = req.payload.first_name.as_ref() {
            body.insert(
                "firstName".into(),
                serde_json::Value::String(first_name.clone()),
            );
        }
        if let Some(last_name) = req.payload.last_name.as_ref() {
            body.insert(
                "lastName".into(),
                serde_json::Value::String(last_name.clone()),
            );
        }
        if let Some(pw) = req.payload.password.as_ref() {
            // Embed the initial credential in the same POST so the user is
            // immediately usable for password grant. Keycloak accepts a
            // credentials array on user-create; `temporary: false` makes the
            // password permanent, `true` flips the required-actions branch
            // above. The plaintext value lives only on this request's stack
            // and the outbound HTTPS body — AM never persists it.
            body.insert(
                "credentials".into(),
                serde_json::json!([
                    {
                        "type": "password",
                        "value": pw.value,
                        "temporary": pw.temporary,
                    }
                ]),
            );
        }
        let body = serde_json::Value::Object(body);
        let (status, body_text) = realm_admin
            .raw_request("POST", &url, Some(&body), "/admin/realms/{realm}/users")
            .await
            .map_err(user_translate_kc)?;
        if (200..=299).contains(&status) {
            return Ok(());
        }
        if status == 401 {
            // Surface to the enclosing reactive-401 wrapper for rotation
            // recovery. Auth-layer rejection → no user created → safe
            // for the wrapper's exactly-once retry contract.
            return Err(PluginError::KcRest {
                method: "POST",
                path_template: "/admin/realms/{realm}/users".into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        let redacted = redact_secrets(&truncate_2kb(&body_text));
        if status == 409 {
            // on this endpoint a 409 has no cause other than a
            // uniqueness collision, so the STATUS is the classification —
            // every 409 rides the typed duplicate lane and stays HTTP 409
            // at the AM boundary regardless of KC wording drift; the body
            // only refines which field collided (unattributable bodies →
            // `UsernameOrEmail`).
            return Err(PluginError::UserOpDuplicate {
                field: classify_kc_conflict(&body_text),
                detail: format!(
                    "user already exists: kc:POST /admin/realms/{{realm}}/users -> 409: {redacted}"
                ),
            });
        }
        // KC's payload-rejection statuses. A recognised
        // password-policy reject surfaces the structured `password` /
        // `PASSWORD_POLICY` violation; every other 400/422 (invalid email
        // format, user-profile attribute validation, malformed payload) is
        // a terminal rejection — previously these fell through to the
        // catch-all below and mis-surfaced as a retryable 503.
        if status == 400 || status == 422 {
            if is_kc_password_policy_reject(&body_text) {
                return Err(PluginError::UserOpPasswordPolicy {
                    detail: format!(
                        "password policy rejected: kc:POST /admin/realms/{{realm}}/users -> \
                         {status}: {redacted}"
                    ),
                });
            }
            return Err(PluginError::UserOpRejected {
                detail: format!("kc:POST /admin/realms/{{realm}}/users -> {status}: {redacted}"),
            });
        }
        // Everything else (5xx, transport oddities, 403/404 realm-level
        // problems) keeps the unavailable lane: not a payload rejection,
        // and a retry after operator intervention can succeed.
        Err(PluginError::UserOpUnavailable {
            detail: format!("kc:POST /admin/realms/{{realm}}/users -> {status}: {redacted}"),
        })
    }

    /// `GET /admin/realms/{realm}/users?username={u}&exact=true` — defensive
    /// UUID discovery to avoid the `Location`-header parse Keycloak returns
    /// on `POST /users` (Phase 10's `lookup_client_uuid` uses the same
    /// pattern). Empty result → [`PluginError::UserOpUnavailable`] (the
    /// user was created moments ago; this is a KC-side consistency
    /// anomaly, not a payload rejection).
    async fn lookup_user_uuid(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        username: &str,
    ) -> Result<Uuid, PluginError> {
        let url = format!(
            "{}admin/realms/{}/users?username={}&exact=true",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            encode_component(username),
        );
        let (status, body_text) = realm_admin
            .raw_request("GET", &url, None, "/admin/realms/{realm}/users")
            .await
            .map_err(user_translate_kc)?;
        if status == 401 {
            // Surface 401 verbatim so the enclosing reactive-401 wrapper
            // re-acquires + retries against a fresh bearer.
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: "/admin/realms/{realm}/users".into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/users -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        let users: Vec<UserRep> =
            serde_json::from_str(&body_text).map_err(|e| PluginError::UserOpUnavailable {
                detail: format!("kc:GET /admin/realms/{{realm}}/users json decode: {e}"),
            })?;
        users
            .into_iter()
            .next()
            .map(|u| u.id)
            .ok_or_else(|| PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/users -> 200: username '{username}' not found after create",
                ),
            })
    }

    /// `PUT /admin/realms/{realm}/users/{user_uuid}/groups/{tenant_group_id}`
    /// — idempotent membership add. 2xx → success. 404 → tenant group
    /// disappeared (operator/concurrent delete) — surface as
    /// [`PluginError::UserOpRejected`] so AM treats the call as a payload
    /// rejection rather than a transient outage. 5xx / transport →
    /// [`PluginError::UserOpUnavailable`] via [`user_translate_kc`].
    async fn add_user_to_group(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_uuid: Uuid,
        tenant_group_id: Uuid,
    ) -> Result<(), PluginError> {
        let url = format!(
            "{}admin/realms/{}/users/{}/groups/{}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_uuid,
            tenant_group_id,
        );
        let (status, body_text) = realm_admin
            .raw_request(
                "PUT",
                &url,
                None,
                "/admin/realms/{realm}/users/{user_uuid}/groups/{tenant_group_id}",
            )
            .await
            .map_err(user_translate_kc)?;
        if (200..=299).contains(&status) {
            return Ok(());
        }
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "PUT",
                path_template: "/admin/realms/{realm}/users/{user_uuid}/groups/{tenant_group_id}"
                    .into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if status == 404 {
            return Err(PluginError::UserOpRejected {
                detail: format!(
                    "tenant group disappeared: kc:PUT /admin/realms/{{realm}}/users/{{user_uuid}}/groups/{{tenant_group_id}} -> 404: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        Err(PluginError::UserOpUnavailable {
            detail: format!(
                "kc:PUT /admin/realms/{{realm}}/users/{{user_uuid}}/groups/{{tenant_group_id}} -> {status}: {}",
                redact_secrets(&truncate_2kb(&body_text)),
            ),
        })
    }

    /// Deprovision a user from the tenant's bound realm (DESIGN "Interactions &
    /// Sequences" and "API Contracts").
    ///
    /// 1. Decode tenant metadata.
    /// 2. Resolve realm-admin secret source (env vs `OpenBaoRef`), then check
    ///    the user: an absent user and a user of another tenant end the call
    ///    with `Ok(())`, and a user of this tenant that is not in its group
    ///    is refused, because the plugin does not manage it.
    /// 3. *(Optional)* `POST /admin/realms/{realm}/users/{id}/logout` to
    ///    revoke active sessions when
    ///    [`UserFacadeConfig::session_revoke_on_deprovision`] is `true`.
    ///    Logout is best-effort: 2xx and 404 both proceed; transport /
    ///    5xx are logged + ignored — the delete is the primary effect
    ///    per the DESIGN trait-doc contract.
    /// 4. `DELETE /admin/realms/{realm}/users/{user_id}`:
    ///    - 2xx → `Ok(())`.
    ///    - 404 for a missing user → `Ok(())` (idempotency contract — DESIGN "Interactions & Sequences").
    ///    - 5xx / transport / timeout → [`PluginError::UserOpUnavailable`].
    ///
    /// # Errors
    ///
    /// * [`PluginError::UserOpRejected`] — malformed metadata, or a user
    ///   outside the tenant group.
    /// * [`PluginError::UserOpUnavailable`] — KC 5xx / transport /
    ///   timeout on the checks or the delete step (re-tagged from
    ///   [`PluginError::KcRest`] by [`user_translate_kc`]).
    pub async fn deprovision_user_inner(
        &self,
        ctx: &SecurityContext,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(), PluginError> {
        let started = Instant::now();
        let result = self.deprovision_user_impl(req).await;
        let elapsed = started.elapsed().as_secs_f64();
        self.user_metrics
            .user_op_duration(UserOp::DeprovisionUser, elapsed);
        match &result {
            Ok((realm_name, realm_binding)) => {
                audit::emit_user_deprovisioned(
                    ctx,
                    req.tenant_context.tenant_id,
                    realm_name,
                    *realm_binding,
                    req.user_id,
                    // The DELETE step folds "no such user" into success per the
                    // idempotency contract — we don't currently distinguish
                    // the two at this layer, so `already_absent = false`
                    // for every Ok path. (DESIGN "Audit and Metrics Boundary" marks this as a
                    // future-precision target.)
                    /* already_absent = */
                    false,
                );
            }
            Err(e) => {
                self.record_user_op_failure(PluginOp::DeprovisionUser, e);
            }
        }
        result.map(|_| ())
    }

    /// Inner implementation returning the bound realm name / binding so
    /// the outer wrapper can emit a fully-labelled `user.deprovisioned`
    /// audit event without re-decoding the metadata.
    async fn deprovision_user_impl(
        &self,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(String, RealmBinding), PluginError> {
        // ---- Step 1: decode metadata. ----
        let metadata = self.decode_tenant_metadata(req.tenant_context.metadata.as_ref())?;

        // ---- Step 2: resolve realm-admin secret source. ----
        let secret_source = self.build_secret_source(&metadata)?;

        // ---- Step 2.5: binding check before any destructive call. ----
        //
        // Refuse to drive the delete unless the user's stored
        // `tenant_id` attribute (set by `create_user` per `ADR-0006`) matches
        // the request's `tenant_context.tenant_id`. Without this check the
        // handler is willing to delete any KC user by `user_id` from any
        // tenant path — the AuthZ-emitted SQL constraint
        // (`OWNER_TENANT_ID IN [caller_tid]`) clamps AM-DB writes, but
        // users live in KC, so the SQL clamp never sees this path. The
        // binding check is therefore the only defence against
        // cross-tenant user deletion.
        //
        // A mismatch (or a missing attribute) is collapsed onto the
        // idempotent-absent success contract documented in
        // `cpt-cf-account-management-fr-idp-user-deprovision`: the call
        // returns the same shape a "user already gone" path would, so the
        // caller cannot distinguish "wrong tenant" from "already
        // deprovisioned". A tracing WARN under
        // `keycloak_idp_plugin.user_binding` records the rejection for
        // operator visibility without leaking the discriminator over the
        // wire.
        let expected_tid = req.tenant_context.tenant_id;
        let actual_tid = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.read_user_owner_tenant(&realm_admin, &realm_name, req.user_id)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        if actual_tid != Some(expected_tid) {
            tracing::warn!(
                target: "keycloak_idp_plugin.user_binding",
                user_id = %req.user_id,
                expected_tenant_id = %expected_tid,
                actual_tenant_id = ?actual_tid,
                realm_name = %metadata.realm_name,
                "user deprovision skipped: stored tenant_id attribute does not match request - cross-tenant DELETE prevented"
            );
            // Idempotent-absent return: skip revoke_sessions + delete_user
            // entirely. AM observes `Ok(())` and surfaces HTTP 204 No
            // Content to the caller, identical to the genuine
            // already-absent path.
            return Ok((metadata.realm_name, metadata.realm_binding));
        }

        // ---- Step 2.6: only a member of the tenant group is deleted. ----
        //
        // The attributes alone also mark users this plugin does not manage:
        // the platform administrator bound at bootstrap
        // (`bind_admin_user_to_tenant` writes them and joins no group),
        // imported users and orphans of a failed group join. A deletion
        // cannot be undone, and deleting that administrator can lock out the
        // platform, so such a user is refused before anything touches it.
        let tenant_group_id = metadata.tenant_group_id;
        let is_member = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.user_is_in_group(
                            &realm_admin,
                            &realm_name,
                            req.user_id,
                            tenant_group_id,
                        )
                        .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        if !is_member {
            tracing::warn!(
                target: "keycloak_idp_plugin.user_binding",
                user_id = %req.user_id,
                tenant_id = %expected_tid,
                %tenant_group_id,
                realm_name = %metadata.realm_name,
                "user deprovision refused: the user carries the tenant's attributes but is not in the tenant group; delete it in Keycloak if that is intended"
            );
            return Err(PluginError::UserOpRejected {
                detail: format!(
                    "user {} is not a member of the tenant group and is not managed by this plugin",
                    req.user_id
                ),
            });
        }

        // ---- Steps 3-5: realm-admin work wrapped in reactive-401.
        // Both `revoke_sessions` (idempotent best-effort) and
        // `delete_user` (idempotent: KC's "no such user" → ok) tolerate
        // exactly-once retry, so a single closure wrap is safe even
        // if the 401 fires on `delete_user` after `revoke_sessions`
        // already succeeded.
        //
        // `realm_name` is cloned INSIDE the outer closure (not in the
        // inner `async move`) so the `Fn` bound on `with_reactive_401`
        // is satisfied — the wrapper may invoke the closure twice on a
        // 401 retry, and each invocation needs its own owned copy.
        self.kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        if self.cfg.session_revoke_on_deprovision {
                            self.revoke_sessions(&realm_admin, &realm_name, req.user_id)
                                .await;
                        }
                        self.delete_user(&realm_admin, &realm_name, req.user_id)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        Ok((metadata.realm_name, metadata.realm_binding))
    }

    /// Apply AM's merge patch to a user in the tenant's bound realm and
    /// return the post-update projection.
    ///
    /// Emits `user.updated` on success and records a failure metric
    /// otherwise, mirroring [`Self::provision_user_inner`].
    ///
    /// # Errors
    ///
    /// See [`Self::update_user_impl`].
    pub async fn update_user_inner(
        &self,
        ctx: &SecurityContext,
        req: &IdpUpdateUserRequest,
    ) -> Result<IdpUser, PluginError> {
        let started = Instant::now();
        let result = self.update_user_impl(req).await;
        let elapsed = started.elapsed().as_secs_f64();
        self.user_metrics
            .user_op_duration(UserOp::UpdateUser, elapsed);
        match &result {
            Ok((user, realm_name, realm_binding)) => {
                audit::emit_user_updated(
                    ctx,
                    req.tenant_context.tenant_id,
                    realm_name,
                    *realm_binding,
                    user.id,
                    &Self::changed_labels(&req.patch),
                );
            }
            Err(e) => {
                self.record_user_op_failure(PluginOp::UpdateUser, e);
            }
        }
        result.map(|(user, _, _)| user)
    }

    /// Inner implementation returning the [`IdpUser`] plus the bound realm
    /// name / binding so the wrapper can label the audit event without
    /// re-decoding the metadata.
    ///
    /// Ordering (each step gated on the previous):
    ///
    /// 1. Decode tenant metadata; resolve the realm-admin secret source.
    /// 2. Pre-flight the statically-unwritable attributes
    ///    ([`Self::preflight_unwritable_attribute`]) — refused before any
    ///    KC call, so a `display_name` patch costs no round trip.
    /// 3. **Binding check** — the user's stored `tenant_id` attribute MUST
    ///    equal the requesting tenant. This is the only defence against
    ///    cross-tenant user mutation: users live in KC, so the `AuthZ` SQL
    ///    clamp that protects AM-DB writes never sees this path. Same
    ///    guard as [`Self::deprovision_user_impl`] step 2.5, but a
    ///    mismatch here returns [`PluginError::UserOpNotFound`] rather
    ///    than folding into success — an update must not silently no-op.
    /// 4. `PUT /users/{id}` with only the touched profile fields.
    /// 5. `PUT /users/{id}/reset-password` when the patch carries one.
    /// 6. Re-read the user and project it.
    ///
    /// Step 6 is a real GET rather than echoing the request: KC normalises
    /// what it stores (lower-cases `username`, may trim or reformat
    /// profile fields), so the only truthful 200 body is the one read back
    /// from the provider.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UserOpFieldNotWritable`] — an attribute is
    ///   provider-managed (`display_name` always; any attribute KC
    ///   reports read-only).
    /// * [`PluginError::UserOpNotFound`] — user absent from the realm, or
    ///   bound to a different tenant.
    /// * [`PluginError::UserOpDuplicate`] — a `username` rename collided.
    /// * [`PluginError::UserOpPasswordPolicy`] — KC rejected the password.
    /// * [`PluginError::UserOpRejected`] — any other terminal 400/422.
    /// * [`PluginError::UserOpUnavailable`] — 5xx / transport / timeout.
    async fn update_user_impl(
        &self,
        req: &IdpUpdateUserRequest,
    ) -> Result<(IdpUser, String, RealmBinding), PluginError> {
        // ---- Step 1: metadata + secret source. ----
        let metadata = self.decode_tenant_metadata(req.tenant_context.metadata.as_ref())?;
        let secret_source = self.build_secret_source(&metadata)?;

        // ---- Step 2: statically-unwritable attributes. ----
        if let Some(attribute) = Self::preflight_unwritable_attribute(&req.patch) {
            return Err(PluginError::UserOpFieldNotWritable {
                fields: vec![attribute],
                detail: format!(
                    "{} is derived from the Keycloak firstName/lastName pair and is not a \
                     writable provider attribute; patch first_name / last_name instead",
                    attribute.as_field_token()
                ),
            });
        }

        // ---- Step 3: single pre-write read — binding + writability. ----
        let expected_tid = req.tenant_context.tenant_id;
        let (actual_tid, read_only) = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.read_user_for_update(&realm_admin, &realm_name, req.user_id)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        if actual_tid != Some(expected_tid) {
            tracing::warn!(
                target: "keycloak_idp_plugin.user_binding",
                user_id = %req.user_id,
                expected_tenant_id = %expected_tid,
                actual_tenant_id = ?actual_tid,
                realm_name = %metadata.realm_name,
                "user update refused: stored tenant_id attribute does not match request - cross-tenant PATCH prevented"
            );
            // Deliberately indistinguishable from a genuine absence: a
            // caller must not be able to probe for users in other
            // tenants by comparing 403 against 404.
            return Err(user_not_found(req.user_id));
        }

        // ---- Step 3b: refuse attributes KC reports as non-writable. ----
        //
        // Decided from the structured `readOnly` flags rather than from a
        // rejected write, which buys three things: the refusal names the exact
        // field even when the patch touched several, no write is attempted for
        // a patch that cannot fully apply (so a multi-field patch cannot land
        // half-applied), and the classification does not depend on KC's error
        // wording. `classify_kc_read_only_reject` still guards the PUT for
        // locks this read cannot see.
        //
        // Ordering is deliberate where both could apply: a locked `username` is
        // reported even when the requested login would ALSO collide with an
        // existing one. The two answers are not equally useful —
        // `already_exists` invites a retry with a different login, which is
        // false when no login would be accepted. Refusing on the unconditional
        // fact beats reporting the incidental one, and it means uniqueness is
        // never probed for a field the caller cannot write.
        let touched = Self::touched_attributes(&req.patch);
        let locked_touched: Vec<IdpUserAttribute> = touched
            .iter()
            .copied()
            .filter(|a| read_only.contains(a))
            .collect();
        if !locked_touched.is_empty() {
            return Err(PluginError::UserOpFieldNotWritable {
                detail: format!(
                    "kc reports {} as read-only for this realm",
                    locked_touched
                        .iter()
                        .map(|a| a.as_field_token())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                fields: locked_touched,
            });
        }

        // ---- Step 4: profile PUT (skipped for a password-only patch). ----
        if !touched.is_empty() {
            self.kc_factory
                .with_reactive_401(
                    &metadata.realm_name,
                    &metadata.admin_client_id,
                    &secret_source,
                    |realm_admin| {
                        let realm_name = metadata.realm_name.clone();
                        let touched = touched.clone();
                        async move {
                            self.patch_user(&realm_admin, &realm_name, req, &touched)
                                .await
                        }
                    },
                )
                .await
                .map_err(user_translate_kc)?;
        }

        // ---- Step 5: credential reset. ----
        if let Some(password) = req.patch.password.as_ref() {
            self.kc_factory
                .with_reactive_401(
                    &metadata.realm_name,
                    &metadata.admin_client_id,
                    &secret_source,
                    |realm_admin| {
                        let realm_name = metadata.realm_name.clone();
                        async move {
                            self.reset_password(&realm_admin, &realm_name, req.user_id, password)
                                .await
                        }
                    },
                )
                .await
                .map_err(user_translate_kc)?;
        }

        // ---- Step 6: re-read and project. ----
        let rep = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.read_user_rep(&realm_admin, &realm_name, req.user_id)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        Ok((
            Self::user_rep_to_idp_user(rep),
            metadata.realm_name,
            metadata.realm_binding,
        ))
    }

    /// Attributes in `patch` that this plugin cannot write at all,
    /// independent of realm configuration.
    ///
    /// Only `display_name`: AM models it as a first-class field, but
    /// Keycloak has no such property — the projection composes it from
    /// `firstName`/`lastName` (see [`Self::user_rep_to_idp_user`]).
    /// Accepting the write and silently dropping it would make a 200
    /// response a lie, and splitting a single string back into given /
    /// family names is guesswork, so the honest answer is a refusal
    /// naming the field, which AM renders as a 400 carrying
    /// `field=display_name, reason=IDP_MANAGED_FIELD`.
    fn preflight_unwritable_attribute(patch: &IdpUserPatch) -> Option<IdpUserAttribute> {
        patch
            .display_name
            .as_ref()
            .map(|_| IdpUserAttribute::DisplayName)
    }

    /// Writable profile attributes the patch touches, in a stable order.
    /// `Some(_)` counts as touched whether it sets or clears; `password`
    /// is excluded because it is written through a separate endpoint and
    /// is not a user-profile attribute.
    fn touched_attributes(patch: &IdpUserPatch) -> Vec<IdpUserAttribute> {
        let mut touched = Vec::new();
        if patch.username.is_some() {
            touched.push(IdpUserAttribute::Username);
        }
        if patch.email.is_some() {
            touched.push(IdpUserAttribute::Email);
        }
        if patch.first_name.is_some() {
            touched.push(IdpUserAttribute::FirstName);
        }
        if patch.last_name.is_some() {
            touched.push(IdpUserAttribute::LastName);
        }
        touched
    }

    /// AM request-property names the patch touched, for the audit event.
    /// Names only — never values (see [`audit::emit_user_updated`]).
    fn changed_labels(patch: &IdpUserPatch) -> Vec<&'static str> {
        let mut changed: Vec<&'static str> = Self::touched_attributes(patch)
            .iter()
            .map(|a| a.as_field_token())
            .collect();
        if patch.password.is_some() {
            changed.push("password");
        }
        changed
    }

    /// `PUT /admin/realms/{realm}/users/{user_id}` — apply the touched
    /// profile fields.
    ///
    /// Only touched fields are sent, which is what preserves AM's merge
    /// semantics: KC leaves a property it does not receive unchanged. A
    /// *clear* (`Some(None)`) is sent as an empty string, which is KC's
    /// way of blanking a profile field — `null` is indistinguishable from
    /// "absent" to KC and would silently no-op. Because step 6 re-reads
    /// the user, a realm that refuses to blank a field surfaces the
    /// still-populated value in the 200 body rather than a false claim of
    /// success.
    ///
    /// `display_name` never reaches here — [`Self::preflight_unwritable_attribute`]
    /// rejects it first.
    async fn patch_user(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        req: &IdpUpdateUserRequest,
        touched: &[IdpUserAttribute],
    ) -> Result<(), PluginError> {
        const PATH: &str = "/admin/realms/{realm}/users/{user_id}";
        let url = format!(
            "{}admin/realms/{}/users/{}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            req.user_id,
        );
        let mut body = serde_json::Map::new();
        // `username` is set-only: AM rejects an explicit `null` upstream
        // (the login identifier is required), so `Some(v)` is always a
        // rename to a concrete value.
        if let Some(username) = req.patch.username.as_ref() {
            body.insert(
                "username".into(),
                serde_json::Value::String(username.clone()),
            );
        }
        // Tri-state → KC: `Some(Some(v))` sets, `Some(None)` blanks via
        // the empty string, `None` omits the key entirely.
        let mut insert_tristate = |key: &str, value: Option<&Option<String>>| {
            if let Some(slot) = value {
                body.insert(
                    key.to_owned(),
                    serde_json::Value::String(slot.clone().unwrap_or_default()),
                );
            }
        };
        insert_tristate("email", req.patch.email.as_ref());
        insert_tristate("firstName", req.patch.first_name.as_ref());
        insert_tristate("lastName", req.patch.last_name.as_ref());
        let body = serde_json::Value::Object(body);
        let (status, body_text) = realm_admin
            .raw_request("PUT", &url, Some(&body), PATH)
            .await
            .map_err(user_translate_kc)?;
        if (200..=299).contains(&status) {
            return Ok(());
        }
        if status == 401 {
            // Idempotent request → safe for the wrapper's exactly-once
            // retry after re-minting the bearer.
            return Err(PluginError::KcRest {
                method: "PUT",
                path_template: PATH.into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        let redacted = redact_secrets(&truncate_2kb(&body_text));
        if says_no_such_user(status, &body_text) {
            return Err(user_not_found(req.user_id));
        }
        if status == 409 {
            // On this endpoint a 409 can only be a uniqueness collision
            // from the rename; the body only refines which field.
            return Err(PluginError::UserOpDuplicate {
                field: classify_kc_conflict(&body_text),
                detail: format!("user already exists: kc:PUT {PATH} -> 409: {redacted}"),
            });
        }
        if status == 400 || status == 422 {
            let read_only_fields = classify_kc_read_only_reject(&body_text, touched);
            if !read_only_fields.is_empty() {
                return Err(PluginError::UserOpFieldNotWritable {
                    detail: format!(
                        "kc reports {} read-only: kc:PUT {PATH} -> {status}: {redacted}",
                        read_only_fields
                            .iter()
                            .map(|a| a.as_field_token())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    fields: read_only_fields,
                });
            }
            if is_kc_password_policy_reject(&body_text) {
                return Err(PluginError::UserOpPasswordPolicy {
                    detail: format!(
                        "password policy rejected: kc:PUT {PATH} -> {status}: {redacted}"
                    ),
                });
            }
            return Err(PluginError::UserOpRejected {
                detail: format!("kc:PUT {PATH} -> {status}: {redacted}"),
            });
        }
        Err(PluginError::UserOpUnavailable {
            detail: format!("kc:PUT {PATH} -> {status}: {redacted}"),
        })
    }

    /// `PUT /admin/realms/{realm}/users/{user_id}/reset-password` — set a
    /// new credential.
    ///
    /// A separate call because KC accepts an embedded `credentials` array
    /// only on user-create; on update the credential endpoint is the
    /// supported path. `temporary: true` makes KC require a password
    /// change at next login. The plaintext lives only on this request's
    /// stack and the outbound HTTPS body — it is never logged (the
    /// failure details below carry only KC's response, itself passed
    /// through [`redact_secrets`]).
    async fn reset_password(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
        password: &account_management_sdk::NewUserPassword,
    ) -> Result<(), PluginError> {
        const PATH: &str = "/admin/realms/{realm}/users/{user_id}/reset-password";
        let url = format!(
            "{}admin/realms/{}/users/{}/reset-password",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let body = serde_json::json!({
            "type": "password",
            "value": password.value,
            "temporary": password.temporary,
        });
        let (status, body_text) = realm_admin
            .raw_request("PUT", &url, Some(&body), PATH)
            .await
            .map_err(user_translate_kc)?;
        if (200..=299).contains(&status) {
            return Ok(());
        }
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "PUT",
                path_template: PATH.into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        let redacted = redact_secrets(&truncate_2kb(&body_text));
        if says_no_such_user(status, &body_text) {
            return Err(user_not_found(user_id));
        }
        if status == 400 || status == 422 {
            if is_kc_password_policy_reject(&body_text) {
                return Err(PluginError::UserOpPasswordPolicy {
                    detail: format!(
                        "password policy rejected: kc:PUT {PATH} -> {status}: {redacted}"
                    ),
                });
            }
            return Err(PluginError::UserOpRejected {
                detail: format!("kc:PUT {PATH} -> {status}: {redacted}"),
            });
        }
        Err(PluginError::UserOpUnavailable {
            detail: format!("kc:PUT {PATH} -> {status}: {redacted}"),
        })
    }

    /// `GET /admin/realms/{realm}/users/{user_id}?userProfileMetadata=true`
    /// → `(stored tenant_id, attributes KC reports as non-writable)`.
    ///
    /// The update path's single pre-write read. It answers both questions
    /// `update_user` must settle before touching anything, in one round trip:
    ///
    /// * **Who owns this user** — `attributes.tenant_id[0]`, the cross-tenant
    ///   binding check (same datum [`Self::read_user_owner_tenant`] reads for
    ///   the deprovision path).
    /// * **Which attributes are writable** —
    ///   `userProfileMetadata.attributes[].readOnly`, a structured boolean per
    ///   attribute. This is KC's own computed verdict, so it accounts uniformly
    ///   for every locking mechanism (the `editUsernameAllowed` realm flag,
    ///   declarative-user-profile `permissions.edit`, a federated read-only
    ///   mapper) without this code having to know which one applied.
    ///
    /// Preferring this over parsing the refusal is what keeps
    /// [`classify_kc_read_only_reject`] a fallback: a structured boolean cannot
    /// drift with KC's wording, and it lets the refusal name the offending
    /// field even when the patch touched several.
    ///
    /// `tenant_id` mirrors [`Self::read_user_owner_tenant`]'s tolerance: an
    /// absent user, a missing attribute, or an unparseable value all yield
    /// `None`, which the caller treats as "no usable binding" and refuses. An
    /// absent `userProfileMetadata` (older KC, or the query param ignored)
    /// yields an empty lock set — pre-flight then permits everything and the
    /// post-hoc classifier remains the guard.
    async fn read_user_for_update(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
    ) -> Result<(Option<Uuid>, Vec<IdpUserAttribute>), PluginError> {
        const PATH: &str = "/admin/realms/{realm}/users/{user_id}";
        let url = format!(
            "{}admin/realms/{}/users/{}?userProfileMetadata=true",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let (status, body_text) = realm_admin
            .raw_request("GET", &url, None, PATH)
            .await
            .map_err(user_translate_kc)?;
        if says_no_such_user(status, &body_text) {
            return Ok((None, Vec::new()));
        }
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: PATH.into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET {PATH}?userProfileMetadata=true -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        // Parsed loosely as `Value`: only two sub-trees are needed, and
        // tolerating the rest keeps this resilient to KC representation growth.
        let user: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| PluginError::UserOpUnavailable {
                detail: format!("kc:GET {PATH}?userProfileMetadata=true json decode: {e}"),
            })?;
        let tenant_id = user
            .get("attributes")
            .and_then(|a| a.get("tenant_id"))
            .and_then(|t| t.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok());
        let read_only = user
            .get("userProfileMetadata")
            .and_then(|m| m.get("attributes"))
            .and_then(serde_json::Value::as_array)
            .map(|attrs| {
                attrs
                    .iter()
                    .filter(|a| {
                        a.get("readOnly")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false)
                    })
                    .filter_map(|a| a.get("name").and_then(serde_json::Value::as_str))
                    .filter_map(kc_field_to_attribute)
                    .collect()
            })
            .unwrap_or_default();
        Ok((tenant_id, read_only))
    }

    /// `GET /admin/realms/{realm}/users/{user_id}` → parsed [`UserRep`].
    ///
    /// The post-update read for [`Self::update_user_impl`]. Distinct from
    /// [`Self::read_user_owner_tenant`], which decodes only the
    /// `attributes.tenant_id` binding and folds a 404 into `Ok(None)`;
    /// here an absent user is a genuine
    /// [`PluginError::UserOpNotFound`] — it can only mean the user was
    /// deleted concurrently between the patch and the read.
    async fn read_user_rep(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
    ) -> Result<UserRep, PluginError> {
        let record = self
            .read_user_record(realm_admin, realm_name, user_id)
            .await?;
        serde_json::from_value(record).map_err(|e| PluginError::UserOpUnavailable {
            detail: format!("kc:GET /admin/realms/{{realm}}/users/{{user_id}} json decode: {e}"),
        })
    }

    /// `GET /admin/realms/{realm}/users/{user_id}` as Keycloak sent it. An
    /// absent user is [`PluginError::UserOpNotFound`], see [`says_no_such_user`].
    async fn read_user_record(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
    ) -> Result<serde_json::Value, PluginError> {
        const PATH: &str = "/admin/realms/{realm}/users/{user_id}";
        let url = format!(
            "{}admin/realms/{}/users/{}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let (status, body_text) = realm_admin
            .raw_request("GET", &url, None, PATH)
            .await
            .map_err(user_translate_kc)?;
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: PATH.into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if says_no_such_user(status, &body_text) {
            return Err(user_not_found(user_id));
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET {PATH} -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        serde_json::from_str(&body_text).map_err(|e| PluginError::UserOpUnavailable {
            detail: format!("kc:GET {PATH} json decode: {e}"),
        })
    }

    /// Read one user of the tenant with a single `GET /users/{id}`, whatever
    /// the size of the tenant. The binding is the `tenant_id` attribute
    /// (`ADR-0006`), and `user_type` tells a user from a service account.
    ///
    /// Imported and federated users may have no `user_type`. Only for such a
    /// record a second request reads the groups of the user: a member of the
    /// tenant group is a user, because a service account never joins it.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UserOpNotFound`] — no such user, or the record belongs
    ///   to another tenant or to a service account.
    /// * [`PluginError::UserOpInvalidRecord`] — the record exists but
    ///   [`Self::verify_tenant_user`] cannot vouch for it, or it has no type
    ///   and the user is not in the tenant group.
    /// * [`PluginError::UserOpUnavailable`] — KC failure, transport error,
    ///   timeout or a body that is not JSON, on either request. A failed read
    ///   of the groups never decides about the user.
    pub async fn get_user_inner(
        &self,
        _ctx: &SecurityContext, // read-only, so no audit event — as `list_users_inner`
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, PluginError> {
        let started = Instant::now();
        let result = self.get_user_impl(req).await;
        let elapsed = started.elapsed().as_secs_f64();
        self.user_metrics.user_op_duration(UserOp::GetUser, elapsed);
        // "No such user" is one of the two ordinary answers to this read, so
        // it does not count as a failure of the operation.
        if let Err(e) = &result
            && !matches!(e, PluginError::UserOpNotFound { .. })
        {
            self.record_user_op_failure(PluginOp::GetUser, e);
        }
        result
    }

    async fn get_user_impl(&self, req: &IdpGetUserRequest) -> Result<IdpUser, PluginError> {
        let metadata = self.decode_tenant_metadata(req.tenant_context.metadata.as_ref())?;
        let secret_source = self.build_secret_source(&metadata)?;
        let record = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.read_user_record(&realm_admin, &realm_name, req.user_id)
                            .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        let tenant_id = req.tenant_context.tenant_id;
        let rep =
            match self.verify_tenant_user(record, tenant_id, req.user_id, &metadata.realm_name)? {
                TenantRecord::User(rep) => return Ok(Self::user_rep_to_idp_user(rep)),
                TenantRecord::Untyped(rep) => rep,
            };

        let is_member = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    async move {
                        self.user_is_in_group(
                            &realm_admin,
                            &realm_name,
                            req.user_id,
                            metadata.tenant_group_id,
                        )
                        .await
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;
        if !is_member {
            return Err(invalid_user_record(
                tenant_id,
                &metadata.realm_name,
                "no user_type attribute, and the user is not in the tenant group",
            ));
        }
        Ok(Self::user_rep_to_idp_user(rep))
    }

    /// Accept `record` only if it is the requested record of exactly the
    /// requested tenant and not one of a service account.
    ///
    /// The binding is decided before the type, so nothing about a record of
    /// another tenant but its absence reaches the caller.
    ///
    /// A record without a type is [`TenantRecord::Untyped`]: the caller still
    /// has to check the tenant group. The user of a client is refused here,
    /// because somebody could have put it into that group.
    fn verify_tenant_user(
        &self,
        record: serde_json::Value,
        tenant_id: Uuid,
        user_id: Uuid,
        realm_name: &str,
    ) -> Result<TenantRecord, PluginError> {
        let invalid = |reason: &str| invalid_user_record(tenant_id, realm_name, reason);

        let bound_tenant = single_attribute(&record, "tenant_id")
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| invalid("no single valid tenant_id attribute"))?;
        if bound_tenant != tenant_id {
            tracing::warn!(
                target: "keycloak_idp_plugin.user_binding",
                expected_tenant_id = %tenant_id,
                actual_tenant_id = %bound_tenant,
                realm_name = %realm_name,
                "user read refused: stored tenant_id attribute does not match request"
            );
            return Err(user_not_found(user_id));
        }

        let untyped = attribute_is_unset(&record, "user_type");
        match single_attribute(&record, "user_type") {
            Some(user_type) if self.cfg.admits_user_type(user_type) => {}
            Some(user_type) if is_service_type(user_type) => return Err(user_not_found(user_id)),
            Some(user_type) if user_type.trim().is_empty() => {
                return Err(invalid("the user_type attribute is blank"));
            }
            Some(_) => {
                return Err(invalid(
                    "the user_type attribute has a type that is not admitted; correct it in \
                     Keycloak, or add the type to `user_facade.additional_user_types`",
                ));
            }
            None if untyped => {}
            None => {
                return Err(invalid(
                    "the user_type attribute does not have exactly one text value",
                ));
            }
        }

        let rep: UserRep =
            serde_path_to_error::deserialize(record).map_err(|err| invalid(&undecodable(&err)))?;
        if rep.id != user_id {
            return Err(invalid("the `id` of the record is not the requested one"));
        }
        if !untyped {
            return Ok(TenantRecord::User(rep));
        }
        // Keycloak names the user of every client this way.
        match rep.username.as_deref() {
            Some(username) if !username.starts_with(KC_SA_USERNAME_PREFIX) => {
                Ok(TenantRecord::Untyped(rep))
            }
            Some(_) => Err(invalid(
                "no user_type attribute, and the username is one of a service account",
            )),
            None => Err(invalid("neither a user_type attribute nor a username")),
        }
    }

    /// List users from the tenant's bound realm (DESIGN "Interactions & Sequences").
    ///
    /// 1. Decode tenant metadata.
    /// 2. Resolve realm-admin secret source.
    /// 3. Resolve the effective order (`req.order`, default
    ///    `username ASC`, plus an `id ASC` tiebreaker) — a key outside
    ///    [`IdpUserFilterField`] → [`PluginError::UserOpUnsupported`].
    ///    Decode the opaque cursor (if any) and validate that its order
    ///    pin + `filter_hash` still match this request — mismatch →
    ///    [`PluginError::UserOpRejected`] ("invalid cursor").
    /// 4. Resolve effective page limit:
    ///    `limit = min(req.pagination.top(), max)`. (`top()` is already
    ///    `>= 1` and `<= MAX_TOP` per SDK constructor invariants; the
    ///    facade's own `list_users_page_limit_max` is the stricter
    ///    cap.)
    /// 5. `GET /admin/realms/{realm}/groups/{tenant_group_id}/members?first=0&max={limit+1}`.
    /// 6. Sort the drained members by the effective order client-side.
    /// 7. Skip entries already returned on prior pages (cursor key tuple).
    /// 8. Apply optional `user_id_filter` post-skip.
    /// 9. Emit first `limit` items; encode the last-emitted user's key
    ///    tuple as `next_cursor` when more rows remain after the skip.
    ///
    /// # Errors
    ///
    /// * [`PluginError::UserOpRejected`] — malformed metadata or
    ///   mismatched cursor.
    /// * [`PluginError::UserOpUnsupported`] — unsupported `$filter`
    ///   shape or order key.
    /// * [`PluginError::UserOpUnavailable`] — KC 4xx (non-404 group
    ///   gone) / 5xx / transport / timeout on the members fetch.
    pub async fn list_users_inner(
        &self,
        _ctx: &SecurityContext, // list_users emits no audit event (read-only) — DESIGN "Audit and Metrics Boundary"
        req: &IdpListUsersRequest,
    ) -> Result<Page<IdpUser>, PluginError> {
        let started = Instant::now();
        let result = self.list_users_impl(req).await;
        let elapsed = started.elapsed().as_secs_f64();
        self.user_metrics
            .user_op_duration(UserOp::ListUsers, elapsed);
        if let Err(e) = &result {
            self.record_user_op_failure(PluginOp::ListUsers, e);
        }
        result
    }

    // TODO(admin-bind follow-up): the v1 client-side filter strategy drains bounded
    // pages from KC's `/groups/{tenant_group_id}/members` endpoint
    // (which has no search params) and post-filters. That is correct
    // for small/medium tenants but doesn't scale to "find one user in
    // a tenant with 100k members". Larger follow-up: (a) switch to
    // KC's realm-wide `/users?username=…&q=tenant_id:<uuid>&exact=true`
    // when string filters are present so KC narrows server-side; (b)
    // widen the test matrix across
    // field×op×order×pagination shapes. The wire-contract bug
    // (string-field filters returning the full user set) is closed by
    // [`Self::build_string_matcher`] + the post-id-filter retain
    // below. Typed UUID `id in (...)` supports batch lookup; other
    // `InList`/`not`/`ne`/`startswith`/`endswith`/invalid literal
    // shapes (and `id eq` inside `or`) surface `UnsupportedOperation`
    // (HTTP 501) instead of silently dropping the filter clause.
    async fn list_users_impl(
        &self,
        req: &IdpListUsersRequest,
    ) -> Result<Page<IdpUser>, PluginError> {
        // ---- Step 1: decode metadata. ----
        let metadata = self.decode_tenant_metadata(req.tenant_context.metadata.as_ref())?;

        // ---- Step 2: resolve realm-admin secret source. ----
        let secret_source = self.build_secret_source(&metadata)?;

        // ---- Step 3: decode + validate the inbound cursor (if any). ----
        let tenant_id = req.tenant_context.tenant_id;
        let id_filter = Self::extract_id_filter(req.filter.as_ref());
        // Lower string clauses and typed UUID ID sets into a predicate.
        // Unsupported operators (`ne`, non-ID `in`,
        // `not`, `startswith`, …, or `id eq` inside `or`) surface as
        // `UnsupportedOperation` → 501 BEFORE any KC call, distinct from
        // a 200-with-unfiltered-set false-success.
        let string_matcher = Self::build_string_matcher(req.filter.as_ref())?;
        let filter_hash =
            Self::filter_hash(tenant_id, &metadata.realm_name, id_filter, &string_matcher);
        // Sort on the caller's effective order (DESIGN "Interactions &
        // Sequences": ordering is honored, not fixed). An order key
        // outside `IdpUserFilterField` is `UnsupportedOperation` before
        // any KC call.
        let order = ListUsersOrder::resolve(req.order.as_ref())?;
        // Decode the optional inbound cursor + verify it was issued
        // under this order and this filter shape. The hash folds in
        // `realm_name`, so a realm-rebinding mid-pagination surfaces
        // here as `invalid cursor` too.
        let after: Option<ListUsersCursor> = match req.pagination.cursor() {
            Some(c) => {
                let cursor = Self::decode_cursor(c, &order)?;
                if cursor.filter_hash != filter_hash {
                    return Err(PluginError::UserOpRejected {
                        detail: "invalid cursor".into(),
                    });
                }
                Some(cursor)
            }
            None => None,
        };

        // ---- Step 4: resolve effective page limit. ----
        // `top()` is already bounded by `IdpUserPagination::MAX_TOP` (200)
        // per the SDK constructor; the facade's `list_users_page_limit_max`
        // can further tighten the cap (operator policy).
        let limit = req.pagination.top().min(self.cfg.list_users_page_limit_max);

        // ---- Step 5: drain the FULL group membership, then sort / skip /
        //              filter client-side (reactive-401 wrapped). ----
        //
        // `/admin/realms/{realm}/groups/{tenant_group_id}/members` has no
        // server-side sort or `q=`-filter knobs, so the facade pages the
        // ENTIRE membership into memory and applies the effective order
        // + cursor-skip + filters
        // itself. The loop drains every KC page (`first += page_size`)
        // until a short page signals the end.
        //
        // The pre-fix code fetched a single `first = 0` window of
        // `list_users_page_limit_max + 1` rows, which silently hid every
        // member KC ordered past that window (KC orders group members by
        // username). Any tenant with more than one page of members lost
        // users from BOTH the listing and `$filter` — create-then-list
        // returned 201 yet the user never appeared.
        //
        // `MEMBERS_DRAIN_HARD_CAP` bounds the total pulled so a
        // pathological membership cannot pin unbounded memory; reaching it
        // is logged loudly, never silently truncated. The realm-wide
        // `/users?q=tenant_id:UUID` path is the scale answer past that cap.
        //
        // `fetch_group_members` is a pure read, so the exactly-once 401
        // retry `with_reactive_401` performs re-runs the whole drain
        // safely (realm-admin secret rotation recovery without surfacing a
        // transient 401 to AM).
        let page_size = self.cfg.list_users_page_limit_max.max(1);
        let mut members = self
            .kc_factory
            .with_reactive_401(
                &metadata.realm_name,
                &metadata.admin_client_id,
                &secret_source,
                |realm_admin| {
                    let realm_name = metadata.realm_name.clone();
                    let tenant_group_id = metadata.tenant_group_id;
                    async move {
                        let mut all: Vec<UserRep> = Vec::new();
                        let mut offset: u32 = 0;
                        loop {
                            let batch = self
                                .fetch_group_members(
                                    &realm_admin,
                                    &realm_name,
                                    tenant_group_id,
                                    offset,
                                    page_size,
                                )
                                .await?;
                            let got = batch.len();
                            all.extend(batch);
                            // Short page ⇒ the group is fully drained.
                            if got < page_size as usize {
                                break;
                            }
                            // Loud safety valve — see cap rationale above.
                            if all.len() >= MEMBERS_DRAIN_HARD_CAP {
                                tracing::warn!(
                                    target: "keycloak_idp_plugin.user_facade",
                                    tenant_id = %tenant_id,
                                    realm = %realm_name,
                                    drained = all.len(),
                                    cap = MEMBERS_DRAIN_HARD_CAP,
                                    "list_users: tenant group membership exceeds drain \
                                     hard-cap before complete enumeration; refusing an incomplete result"
                                );
                                return Err(PluginError::UserOpUnavailable {
                                    detail: "tenant membership enumeration exceeded its safety limit".into(),
                                });
                            }
                            offset = offset.saturating_add(page_size);
                        }
                        Ok(all)
                    }
                },
            )
            .await
            .map_err(user_translate_kc)?;

        // KC does not guarantee a stable order across offset pages, so
        // the drain can re-observe a row that shifted across a page
        // boundary. Keep the first sighting of each id so a user is never
        // double-counted in the page or the cursor math.
        let mut seen = HashSet::with_capacity(members.len());
        members.retain(|u| seen.insert(u.id));

        // Project each member to its key tuple once, then sort on it.
        let mut keyed: Vec<(Vec<String>, UserRep)> = members
            .into_iter()
            .map(|u| (order.project(&u), u))
            .collect();
        keyed.sort_by(|(a, _), (b, _)| order.compare(a, b));

        // Skip entries already returned on prior pages. Resume from the
        // cursor's row by its full current key when the row is still a
        // member — exact even when the cursor carries truncated values.
        // If it left the group (or was renamed) between pages, place the
        // remaining rows against the stored values instead.
        if let Some(after) = after.as_ref() {
            let anchor = keyed
                .iter()
                .find(|(key, _)| order.matches_cursor(key, after))
                .map(|(key, _)| key.clone());
            match anchor {
                Some(anchor) => keyed.retain(|(key, _)| order.compare(key, &anchor).is_gt()),
                None => keyed.retain(|(key, _)| order.is_after_cursor(key, after)),
            }
        }

        // Apply optional id-eq filter post-skip.
        keyed.retain(|(_, u)| id_filter.is_none_or(|wanted| u.id == wanted));
        // Apply the string-field predicate (`eq` / `contains` / `and` /
        // `or`) lowered from `$filter`. `StringMatcher::Always` (the
        // no-`$filter` case) matches every row, so this is a no-op then.
        keyed.retain(|(_, u)| string_matcher.matches(u));

        // `has_more` is computed AFTER cursor-skip + filter-retain so
        // it reflects how many rows the CALLER still has past this
        // page. Pre-fix this was computed pre-filter against
        // `limit + 1`, which masked the offset-zero fetch limitation
        // by stamping `has_more = true` even when client-side skip
        // left no real follow-on row. Now `has_more` is the
        // authoritative "should I emit a cursor" signal.
        let has_more = keyed.len() > limit as usize;
        keyed.truncate(limit as usize);

        // Encode the last emitted user's key tuple as the next page's
        // cursor, pinned to the effective order. CursorV1 envelope; the
        // realm_name pinning lives inside `filter_hash`.
        let next_cursor = if has_more {
            keyed
                .last()
                .map(|(last_key, _)| Self::bounded_cursor(&filter_hash, last_key, &order))
        } else {
            None
        };

        let items: Vec<IdpUser> = keyed
            .into_iter()
            .map(|(_, u)| Self::user_rep_to_idp_user(u))
            .collect();

        Ok(Page::new(
            items,
            PageInfo {
                next_cursor,
                prev_cursor: None,
                limit: u64::from(limit),
            },
        ))
    }

    /// Best-effort `POST /admin/realms/{realm}/users/{id}/logout` —
    /// logout-all to invalidate active sessions before the delete. Per
    /// DESIGN "Interactions & Sequences", sessions cleanup is non-fatal: 2xx and 404 both
    /// continue silently; transport / 5xx are logged + ignored so the
    /// delete (the primary effect) still gets a chance to run.
    async fn revoke_sessions(&self, realm_admin: &KcAdminClient, realm_name: &str, user_id: Uuid) {
        let url = format!(
            "{}admin/realms/{}/users/{}/logout",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        match realm_admin
            .raw_request(
                "POST",
                &url,
                None,
                "/admin/realms/{realm}/users/{user_id}/logout",
            )
            .await
        {
            Ok((status, _)) => {
                if !(200..=299).contains(&status) && status != 404 {
                    tracing::warn!(
                        target: "keycloak_idp_plugin.user_facade",
                        %status,
                        %user_id,
                        realm = %realm_name,
                        "session-revoke best-effort: KC logout returned non-2xx/404; continuing to DELETE",
                    );
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "keycloak_idp_plugin.user_facade",
                    error = %e,
                    %user_id,
                    realm = %realm_name,
                    "session-revoke best-effort: KC logout transport error; continuing to DELETE",
                );
            }
        }
    }

    /// `DELETE /admin/realms/{realm}/users/{user_id}` — the primary
    /// effect of `deprovision_user`. Keycloak's answer that there is no such user
    /// ([`says_no_such_user`]) is folded into success per the idempotency contract
    /// (DESIGN "Interactions & Sequences"). Any other 404 or 410, 5xx / transport →
    /// [`PluginError::UserOpUnavailable`].
    async fn delete_user(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
    ) -> Result<(), PluginError> {
        let url = format!(
            "{}admin/realms/{}/users/{}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let (status, body_text) = realm_admin
            .raw_request(
                "DELETE",
                &url,
                None,
                "/admin/realms/{realm}/users/{user_id}",
            )
            .await
            .map_err(user_translate_kc)?;
        if (200..=299).contains(&status) || says_no_such_user(status, &body_text) {
            return Ok(());
        }
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "DELETE",
                path_template: "/admin/realms/{realm}/users/{user_id}".into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        Err(PluginError::UserOpUnavailable {
            detail: format!(
                "kc:DELETE /admin/realms/{{realm}}/users/{{user_id}} -> {status}: {}",
                redact_secrets(&truncate_2kb(&body_text)),
            ),
        })
    }

    /// Read a KC user's stored `tenant_id` attribute — the binding check
    /// primitive for [`Self::deprovision_user_impl`] (`ADR-0006`: `IdP` stores
    /// the user-tenant binding as a tenant identity attribute on the user
    /// record). Returns:
    ///
    /// * `Ok(None)` — KC says that the realm has no such user, OR the
    ///   user exists but has no `tenant_id` attribute / the value is not a
    ///   parseable `Uuid`. Both collapse to the same "no usable binding"
    ///   outcome — the caller treats this as `mismatch` for safety so that
    ///   data anomalies cannot become silent cross-tenant writes.
    /// * `Ok(Some(uuid))` — user exists with a parseable `tenant_id`.
    /// * `Err(PluginError::KcRest)` with `Http(401)` — surfaced verbatim so
    ///   the enclosing `with_reactive_401` wrapper re-mints the bearer
    ///   and retries the closure once.
    /// * `Err(PluginError::UserOpUnavailable)` — any other non-2xx response, a
    ///   404 that does not name the user included, or JSON decode failure
    ///   (transient infra signal — AM may retry).
    async fn read_user_owner_tenant(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
    ) -> Result<Option<Uuid>, PluginError> {
        let url = format!(
            "{}admin/realms/{}/users/{}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let (status, body_text) = realm_admin
            .raw_request("GET", &url, None, "/admin/realms/{realm}/users/{user_id}")
            .await
            .map_err(user_translate_kc)?;
        if says_no_such_user(status, &body_text) {
            return Ok(None);
        }
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: "/admin/realms/{realm}/users/{user_id}".into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/users/{{user_id}} -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        // Parse the user record loosely — we only need `attributes.tenant_id[0]`,
        // not the full `UserRep`. Tolerating `Value` keeps the helper resilient
        // to future KC representation additions.
        let user: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/users/{{user_id}} json decode: {e}"
                ),
            })?;
        let tid_str = user
            .get("attributes")
            .and_then(|a| a.get("tenant_id"))
            .and_then(|t| t.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| v.as_str());
        match tid_str {
            Some(s) => Ok(Uuid::parse_str(s).ok()),
            // Attribute absent or malformed — treat as "no binding" so the
            // caller's mismatch check fires. We do NOT return Err here:
            // a data anomaly on the user row should not block the
            // idempotent-absent contract for the deprovision endpoint.
            None => Ok(None),
        }
    }

    /// Whether the user is a member of `group_id`, read with one
    /// `GET /admin/realms/{realm}/users/{user_id}/groups`, so the work depends
    /// on the groups of the user and not on the size of the tenant.
    ///
    /// The request has no `first` and `max`: Keycloak then returns every group
    /// of the user. Paging would not end, because Keycloak 26.2 and later
    /// ignores both without a search term and returns the full list each time.
    ///
    /// `Ok(false)` means that Keycloak listed the groups and `group_id` was not
    /// among them. Everything else that is not a hit is
    /// [`PluginError::UserOpUnavailable`], a 404 included: the user was there
    /// a moment ago, so the caller repeats the operation and learns the state
    /// from the first read.
    async fn user_is_in_group(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        user_id: Uuid,
        group_id: Uuid,
    ) -> Result<bool, PluginError> {
        const PATH: &str = "/admin/realms/{realm}/users/{user_id}/groups";
        let url = format!(
            "{}admin/realms/{}/users/{}/groups",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            user_id,
        );
        let (status, body_text) = realm_admin
            .raw_request("GET", &url, None, PATH)
            .await
            .map_err(user_translate_kc)?;
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: PATH.into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET {PATH} -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        let groups: Vec<GroupRep> =
            serde_json::from_str(&body_text).map_err(|e| PluginError::UserOpUnavailable {
                detail: format!("kc:GET {PATH} json decode: {e}"),
            })?;
        Ok(groups
            .iter()
            .any(|group| Uuid::parse_str(&group.id).is_ok_and(|id| id == group_id)))
    }

    /// `GET /admin/realms/{realm}/groups/{tenant_group_id}/members?first={offset}&max={limit}`
    /// — the listing primitive for `list_users`. 2xx → parsed
    /// `Vec<UserRep>`. Any non-2xx → [`PluginError::UserOpUnavailable`]:
    /// a 404 here means the tenant group disappeared (operator /
    /// concurrent delete), which the user-list surface treats as a
    /// provider outage (AM has no way to repair the group from this
    /// path) — same lane as 5xx so AM gets a consistent retry signal.
    async fn fetch_group_members(
        &self,
        realm_admin: &KcAdminClient,
        realm_name: &str,
        tenant_group_id: Uuid,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<UserRep>, PluginError> {
        let url = format!(
            "{}admin/realms/{}/groups/{}/members?first={}&max={}",
            self.kc_factory.base_url_str(),
            encode_component(realm_name),
            tenant_group_id,
            offset,
            limit,
        );
        let (status, body_text) = realm_admin
            .raw_request(
                "GET",
                &url,
                None,
                "/admin/realms/{realm}/groups/{tenant_group_id}/members",
            )
            .await
            .map_err(user_translate_kc)?;
        if status == 401 {
            return Err(PluginError::KcRest {
                method: "GET",
                path_template: "/admin/realms/{realm}/groups/{tenant_group_id}/members".into(),
                status: KcStatusKind::Http(401),
                body_first_2kb: redact_secrets(&truncate_2kb(&body_text)),
            });
        }
        if !(200..=299).contains(&status) {
            return Err(PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/groups/{{tenant_group_id}}/members -> {status}: {}",
                    redact_secrets(&truncate_2kb(&body_text)),
                ),
            });
        }
        serde_json::from_str::<Vec<UserRep>>(&body_text)
            .map_err(|e| PluginError::UserOpUnavailable {
                detail: format!(
                    "kc:GET /admin/realms/{{realm}}/groups/{{tenant_group_id}}/members json decode: {e}",
                ),
            })
    }

    /// Project a Keycloak [`UserRep`] into the SDK-facing [`IdpUser`].
    /// `firstName + lastName` populates `display_name` when at least one
    /// is present (KC convention; OIDC `name` claim is not surfaced by
    /// the admin-REST shape).
    fn user_rep_to_idp_user(rep: UserRep) -> IdpUser {
        let username = rep.username.unwrap_or_default();
        let mut user = IdpUser::new(rep.id, username);
        // KC blanks a profile field by storing the empty string (that is
        // also how `patch_user` clears one), so treat empty as absent
        // throughout -- `email` included: a cleared field must read back as
        // omitted, not `""`.
        if let Some(email) = rep.email.filter(|e| !e.is_empty()) {
            user = user.with_email(email);
        }
        let first_name = rep.first_name.filter(|f| !f.is_empty());
        let last_name = rep.last_name.filter(|l| !l.is_empty());
        let display_name = match (first_name.as_deref(), last_name.as_deref()) {
            (Some(f), Some(l)) => Some(format!("{f} {l}")),
            (Some(f), None) => Some(f.to_owned()),
            (None, Some(l)) => Some(l.to_owned()),
            (None, None) => None,
        };
        if let Some(dn) = display_name {
            user = user.with_display_name(dn);
        }
        // Project the underlying pair as well, not just the composed
        // `display_name`. The SDK models `first_name` / `last_name`
        // separately and they are the only writable half of the pair, so
        // a caller that patches `first_name` has to be able to read it
        // back — otherwise a successful update appears to have dropped
        // the field.
        if let Some(f) = first_name {
            user = user.with_first_name(f);
        }
        if let Some(l) = last_name {
            user = user.with_last_name(l);
        }
        user
    }

    /// Extract the canonical `id eq <uuid>` shape from a SDK filter.
    /// Mirrors `IdpListUsersRequest::with_id`. Returns `None` when the
    /// id-eq clause is not present at the top level or under a
    /// supported `and` composition; the rest of the filter (string
    /// fields) is handled by [`Self::build_string_matcher`].
    fn extract_id_filter(filter: Option<&FilterNode<IdpUserFilterField>>) -> Option<Uuid> {
        let node = filter?;
        // Drill through one level of `and` so a caller may combine
        // `id eq <uuid> and username eq '<name>'` — the id-eq half is
        // captured here; the string half is captured by
        // `build_string_matcher` which walks the same tree.
        match node {
            FilterNode::Binary {
                field: IdpUserFilterField::Id,
                op: FilterOp::Eq,
                value: ODataValue::Uuid(uuid),
            } => Some(*uuid),
            FilterNode::Composite {
                op: FilterOp::And,
                children,
            } => children
                .iter()
                .find_map(|child| Self::extract_id_filter(Some(child))),
            _ => None,
        }
    }

    /// Lower the typed `OData` `$filter` into a [`StringMatcher`]
    /// predicate evaluated client-side over the KC-fetched member set.
    ///
    /// Supported shapes (the `/users` list contract):
    ///   * `<string_field> eq '<literal>'` — exact, case-sensitive
    ///   * `<string_field> contains '<literal>'` — substring, case-insensitive
    ///   * `<a> and <b> …`, `<a> or <b> …` — nested freely
    ///   * `id in (<uuid>, …)` — exact UUID set, including under `and` / `or`
    ///   * `id eq <uuid>` — captured by [`Self::extract_id_filter`];
    ///     inside a top-level `and` it lowers to
    ///     [`StringMatcher::Always`] here.
    ///
    /// String fields: `username` / `email` / `first_name` /
    /// `last_name` / `display_name`.
    ///
    /// Unsupported shapes surface as [`PluginError::UserOpUnsupported`]
    /// (HTTP 501): operators other than the shapes above (`ne`, non-ID `in`,
    /// `not`, `startswith`, `endswith`, comparisons), a literal of the wrong
    /// type, or `id eq` nested inside an `or` (the equality half cannot be
    /// hoisted out of a disjunction).
    /// `None` (no `$filter`) lowers to [`StringMatcher::Always`].
    fn build_string_matcher(
        filter: Option<&FilterNode<IdpUserFilterField>>,
    ) -> Result<StringMatcher, PluginError> {
        match filter {
            None => Ok(StringMatcher::Always),
            Some(node) => Self::build_string_matcher_node(node, false),
        }
    }

    fn build_string_matcher_node(
        node: &FilterNode<IdpUserFilterField>,
        in_or: bool,
    ) -> Result<StringMatcher, PluginError> {
        match node {
            // `id eq <uuid>` is captured by `extract_id_filter`. Inside
            // an `and` it is the identity here; inside an `or` it cannot
            // be hoisted out, so reject rather than silently widen.
            FilterNode::Binary {
                field: IdpUserFilterField::Id,
                op: FilterOp::Eq,
                ..
            } => {
                if in_or {
                    Err(PluginError::UserOpUnsupported {
                        detail: "`id eq` inside `or` is not supported on /users filter".into(),
                    })
                } else {
                    Ok(StringMatcher::Always)
                }
            }
            FilterNode::Binary {
                field,
                op: op @ (FilterOp::Eq | FilterOp::Contains),
                value,
            } => {
                let needle = match value {
                    ODataValue::String(s) => s.clone(),
                    other => {
                        return Err(PluginError::UserOpUnsupported {
                            detail: format!(
                                "filter field `{field:?}`: expected string literal, got {other}"
                            ),
                        });
                    }
                };
                let match_op = match op {
                    FilterOp::Contains => StringMatchOp::Contains,
                    _ => StringMatchOp::Eq,
                };
                Ok(StringMatcher::Field {
                    field: *field,
                    op: match_op,
                    needle,
                })
            }
            FilterNode::Binary { op, .. } => Err(PluginError::UserOpUnsupported {
                detail: format!(
                    "operator `{op}` not supported on /users filter; \
                     supported: `eq`, `contains`, `and`, `or`"
                ),
            }),
            FilterNode::Composite {
                op: FilterOp::And,
                children,
            } => {
                let parts = children
                    .iter()
                    .map(|c| Self::build_string_matcher_node(c, in_or))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(StringMatcher::All(parts))
            }
            FilterNode::Composite {
                op: FilterOp::Or,
                children,
            } => {
                let parts = children
                    .iter()
                    .map(|c| Self::build_string_matcher_node(c, true))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(StringMatcher::Any(parts))
            }
            FilterNode::Composite { op, .. } => Err(PluginError::UserOpUnsupported {
                detail: format!(
                    "composite operator `{op}` not supported on /users filter; \
                     supported: `and`, `or`"
                ),
            }),
            FilterNode::InList {
                field: IdpUserFilterField::Id,
                values,
            } => {
                let ids = values
                    .iter()
                    .map(|value| match value {
                        ODataValue::Uuid(id) => Ok(*id),
                        _ => Err(PluginError::UserOpUnsupported {
                            detail: "id-set lookup requires UUID literals".into(),
                        }),
                    })
                    .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
                Ok(StringMatcher::IdSet(ids))
            }
            FilterNode::InList { .. } => Err(PluginError::UserOpUnsupported {
                detail: "operator `in` not supported on /users filter".into(),
            }),
            FilterNode::Not(_) => Err(PluginError::UserOpUnsupported {
                detail: "operator `not` not supported on /users filter".into(),
            }),
        }
    }

    /// Mirror of [`Self::user_rep_to_idp_user`]'s `display_name`
    /// derivation, used for client-side filter matching without
    /// fully projecting the rep first.
    fn user_rep_display_name(rep: &UserRep) -> Option<String> {
        match (&rep.first_name, &rep.last_name) {
            (Some(f), Some(l)) if !f.is_empty() && !l.is_empty() => Some(format!("{f} {l}")),
            (Some(f), _) if !f.is_empty() => Some(f.clone()),
            (_, Some(l)) if !l.is_empty() => Some(l.clone()),
            _ => None,
        }
    }

    /// Short hash of `(tenant_id, realm_name, id_filter,
    /// string_filters)` stuffed into [`CursorV1::f`] so cursor
    /// continuation requests carry their original filter context.
    /// FNV-1a 64-bit rendered as 16 hex chars — adequate for the small
    /// filter space the API exposes and well below
    /// [`IdpUserPagination::MAX_CURSOR_LEN`].
    ///
    /// `realm_name` is folded into the hash so a tenant whose
    /// realm binding changes between pages surfaces as `invalid
    /// cursor` through the same path as a filter / tenant change —
    /// this replaces the pre-CursorV1 explicit `decoded.realm_name
    /// != metadata.realm_name` reject (same effective check, now
    /// bundled in the hash).
    ///
    /// Including the string filter set is load-bearing: a client
    /// that pages through `username eq 'alice'` results and then
    /// changes the filter MUST be rejected rather than silently
    /// jumping between result sets. The [`StringMatcher::feed_hash`]
    /// helper encodes the predicate tree canonically (variant tag +
    /// length-prefixed parts) so a cursor is only valid for an
    /// identical filter.
    fn filter_hash(
        tenant_id: Uuid,
        realm_name: &str,
        user_id_filter: Option<Uuid>,
        matcher: &StringMatcher,
    ) -> String {
        let mut h = FNV1A_BASIS;
        fnv1a_update(&mut h, tenant_id.as_bytes());
        // Length-prefix the realm name so `realm_name="ab" + ...` and
        // `realm_name="a" + "b" + ...` can't collide via concatenation.
        fnv1a_update(&mut h, realm_name.len().to_be_bytes());
        fnv1a_update(&mut h, realm_name.as_bytes());
        // Distinguish "no filter" from "filter = Uuid::nil()" by salting
        // the hash with a 1-byte presence tag.
        match user_id_filter {
            Some(u) => {
                fnv1a_update(&mut h, [1u8]);
                fnv1a_update(&mut h, u.as_bytes());
            }
            None => {
                fnv1a_update(&mut h, [0u8]);
            }
        }
        matcher.feed_hash(&mut h);
        // 16 hex chars (64-bit) is plenty for a cursor fingerprint.
        format!("{h:016x}")
    }

    /// Encode the opaque pagination cursor as
    /// [`CursorV1`]-base64url-JSON. Wire-compatible with AM's
    /// tenant `list_children` cursor (and any other toolkit-odata
    /// consumer) so the `OData` query extractor on the *next* request
    /// parses our cursor through the exact same `CursorV1::decode`
    /// path, with no plugin-specific extractor hook.
    ///
    /// The `k`/`o`/`s` triple pins the effective order; AM's handler
    /// recovers `req.order` from `cursor.s` via
    /// `ODataOrderBy::from_signed_tokens`, so a continuation request
    /// without `$orderby` still reaches the plugin with the same
    /// effective order.
    //
    // `CursorV1::encode` returns `serde_json::Result<String>`;
    // serialisation can only fail on a non-serialisable inner type,
    // and CursorV1's wire shape is all primitives. The `expect`
    // anchors the invariant in the same style as the previous
    // hand-rolled implementation.
    #[expect(
        clippy::expect_used,
        reason = "CursorV1 has no serialiser-defeating shape; the expect anchors that invariant"
    )]
    fn encode_cursor(cursor: &ListUsersCursor, order: &ListUsersOrder) -> String {
        let mut k = cursor.last_key.clone();
        if !cursor.truncated.is_empty() {
            k.push(
                (0..order.keys.len())
                    .map(|idx| {
                        if cursor.truncated.contains(&idx) {
                            '1'
                        } else {
                            '0'
                        }
                    })
                    .collect(),
            );
        }
        CursorV1 {
            k,
            o: order.primary_dir(),
            s: order.odata.to_signed_tokens(),
            f: Some(cursor.filter_hash.clone()),
            d: CURSOR_DIRECTION.to_owned(),
        }
        .encode()
        .expect("CursorV1 with primitive fields is always serialisable")
    }

    /// Encode the `next_cursor` for the row keyed `last_key`, keeping
    /// it within [`IdpUserPagination::MAX_CURSOR_LEN`] — AM rejects a
    /// longer continuation cursor before it reaches the plugin.
    ///
    /// The full key tuple is used when it fits. Otherwise every profile
    /// value longer than a byte cap is cut to that cap (on a char
    /// boundary) and marked truncated; the cap is the largest one that
    /// fits. Encoded length only grows with the cap, and a cap of zero
    /// leaves the `id` value, the order pin, and the filter hash —
    /// far below the limit — so the search always lands on a cursor
    /// that fits.
    fn bounded_cursor(filter_hash: &str, last_key: &[String], order: &ListUsersOrder) -> String {
        let encode_capped = |cap: Option<usize>| {
            let mut key = Vec::with_capacity(last_key.len());
            let mut truncated = Vec::new();
            for (idx, (value, (field, _))) in last_key.iter().zip(&order.keys).enumerate() {
                match cap {
                    Some(cap) if *field != IdpUserFilterField::Id && value.len() > cap => {
                        key.push(value[..value.floor_char_boundary(cap)].to_owned());
                        truncated.push(idx);
                    }
                    _ => key.push(value.clone()),
                }
            }
            Self::encode_cursor(
                &ListUsersCursor {
                    filter_hash: filter_hash.to_owned(),
                    last_key: key,
                    truncated,
                },
                order,
            )
        };
        let full = encode_capped(None);
        if full.len() <= IdpUserPagination::MAX_CURSOR_LEN {
            return full;
        }
        // Binary search for the largest fitting cap: `fits` always
        // fits, `overflows` never does (it truncates nothing).
        let (mut fits, mut overflows) = (0, last_key.iter().map(String::len).max().unwrap_or(0));
        while overflows - fits > 1 {
            let mid = fits.midpoint(overflows);
            if encode_capped(Some(mid)).len() <= IdpUserPagination::MAX_CURSOR_LEN {
                fits = mid;
            } else {
                overflows = mid;
            }
        }
        encode_capped(Some(fits))
    }

    /// Decode the opaque pagination cursor issued under `order`.
    /// Failure modes that all surface as [`PluginError::UserOpRejected`]
    /// ("invalid cursor"):
    ///
    ///   * Malformed base64 / unsupported `v` / shape mismatch from
    ///     [`CursorV1::decode`].
    ///   * `o` / `s` deviate from the effective order — the cursor was
    ///     issued under a different `$orderby` (or by another list
    ///     endpoint, or by a build that pinned `+created_at,+id`), so
    ///     its key tuple is not a position in this walk.
    ///   * `d` is not the forward direction.
    ///   * `k` doesn't carry exactly one string per order key, plus at
    ///     most a truncation mask that marks only profile values (never
    ///     `id`) and marks at least one.
    ///   * `f` (`filter_hash`) is absent — the plugin always sets one,
    ///     so this is structurally invalid.
    fn decode_cursor(raw: &str, order: &ListUsersOrder) -> Result<ListUsersCursor, PluginError> {
        let invalid = || PluginError::UserOpRejected {
            detail: "invalid cursor".into(),
        };
        let cursor = CursorV1::decode(raw).map_err(|_| invalid())?;
        if cursor.o != order.primary_dir()
            || !order.odata.equals_signed_tokens(&cursor.s)
            || cursor.d != CURSOR_DIRECTION
        {
            return Err(invalid());
        }
        let mut last_key = cursor.k;
        let truncated = if last_key.len() == order.keys.len() + 1 {
            let mask = last_key.pop().unwrap_or_default();
            if mask.len() != order.keys.len() {
                return Err(invalid());
            }
            let mut truncated = Vec::new();
            for (idx, (flag, (field, _))) in mask.chars().zip(&order.keys).enumerate() {
                match flag {
                    '0' => {}
                    '1' if *field != IdpUserFilterField::Id => truncated.push(idx),
                    _ => return Err(invalid()),
                }
            }
            if truncated.is_empty() {
                return Err(invalid());
            }
            truncated
        } else if last_key.len() == order.keys.len() {
            Vec::new()
        } else {
            return Err(invalid());
        };
        let filter_hash = cursor.f.ok_or_else(invalid)?;
        Ok(ListUsersCursor {
            filter_hash,
            last_key,
            truncated,
        })
    }
}

#[cfg(test)]
#[path = "user_facade_tests.rs"]
mod user_facade_tests;
