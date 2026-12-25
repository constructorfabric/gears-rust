//! Internal plugin error.
//!
//! Boundaries (`idp_impl.rs` in Phase 15) translate `PluginError` into the
//! typed SDK failure variants per DESIGN "API Contracts". Inside the plugin we deal in
//! `PluginError` exclusively so call sites don't sprinkle SDK-type construction
//! around the codebase.
//!
//! `detail` format per DESIGN "API Contracts":
//!   `kc:{METHOD} {path_template} -> {status}: {body_first_2KB}`
//! for KC REST failures; `internal:{component}: {short message}` otherwise.

use std::sync::OnceLock;

use thiserror::Error;
use toolkit_macros::domain_model;

/// DESIGN "Security and Data Protection" defence-in-depth: regex-redact obvious credential leaks in any
/// `body_first_2KB` we emit, before the value crosses the AM boundary. AM owns
/// the authoritative redaction; this is a belt-and-braces layer.
///
/// Two compiled patterns with explicit role split (so they don't fight each
/// other on the same input):
///
/// 1. `BEARER_RE` — matches `Bearer <token>` anywhere (HTTP-header echo,
///    JSON-wrapped `"Bearer X"`, form-body fragments). Covers every
///    `Authorization`-header echo we've seen from KC.
/// 2. `KV_RE` — matches `key[:=]value` for `client_secret` and `password`
///    only. `authorization` is deliberately NOT here — `kv_re`'s `\S+`
///    value capture is too greedy for the `Authorization: Bearer X`
///    shape (it would consume `Bearer` while leaving the token), and
///    `bearer_re` already covers that case.
#[allow(clippy::expect_used)] // regex literals are compile-time constants; cannot fail at runtime
fn bearer_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(bearer)\s+([A-Za-z0-9._~+/\-]+=*)").expect("valid regex")
    })
}

#[allow(clippy::expect_used)] // regex literals are compile-time constants; cannot fail at runtime
fn kv_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Value-bound without swallowing the fields after the secret (see
        // the regression test pinning the JSON-after-secret shape): a
        // quoted value runs to its closing quote, escapes included, so a
        // comma, `&` or `}` inside the secret cannot cut the match short
        // and leave the rest of it behind; a value cut off by the 2 KiB
        // truncation runs to the end. A bare value stops at the next JSON
        // / form / shell delimiter. Groups 2 and 3 capture the closing
        // quote, which the replacement keeps.
        //
        // Key set covers both snake_case (form bodies, our own
        // request/response shapes) and the camelCase variants Keycloak
        // emits on certain error / discovery responses
        // (`ClientRepresentation.secret`, `clientSecret`, `refreshToken`,
        // …). `(?i)` does NOT bridge snake_case↔camelCase, so each
        // shape is enumerated explicitly. `\bsecret\b` is anchored
        // with word boundaries so it doesn't false-positive on
        // `client_secrets` / `secretarial`.
        regex::Regex::new(
            r#"(?ix)
              ( client_secret
              | clientSecret
              | password
              | refresh_token
              | refreshToken
              | access_token
              | accessToken
              | id_token
              | idToken
              | \bsecret\b
              )
              ["'\s]*[:=]\s*
              (?: "(?:[^"\\]|\\.)*("?)
                | '(?:[^'\\]|\\.)*('?)
                | [^"',&\s}]+
              )
            "#,
        )
        .expect("valid regex")
    })
}

/// Redact obvious credential patterns from a response body string.
///
/// Implements DESIGN "Security and Data Protection" defence-in-depth before the value is stored in
/// `body_first_2kb` of a [`PluginError::KcRest`]:
///
/// - `Bearer <token>` → `Bearer <redacted>` (space separator, matching the
///   HTTP-header echo shape that the dedicated `BEARER_RE` pattern targets).
/// - `key[:=]value` for `client_secret` / `password` / `authorization`
///   → `key=<redacted>` (preserves the `=` form because that's how the
///   surrounding form-body or JSON serialises the original). A quoted
///   value is masked whole, through its closing quote, which is kept.
#[must_use]
pub fn redact_secrets(body: &str) -> String {
    let s = bearer_re().replace_all(body, "$1 <redacted>");
    kv_re()
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            let key = caps.get(1).map_or("", |m| m.as_str());
            let closing_quote = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map_or("", |m| m.as_str());
            format!("{key}=<redacted>{closing_quote}")
        })
        .into_owned()
}

/// Typed failure taxonomy of the Keycloak `IdP` plugin; each variant is mapped
/// at the plugin boundary onto the matching AM SDK failure type.
#[domain_model]
#[derive(Debug, Error)]
pub enum PluginError {
    /// Keycloak Admin REST failure. `path_template` keeps literal
    /// `{realm}` / `{tenant_id}` / `{client_uuid}` placeholders to stay
    /// grep-friendly; concrete IDs ride on adjacent structured fields.
    /// `body_first_2kb` is verbatim-truncated.
    #[error("kc:{method} {path_template} -> {status}: {body_first_2kb}")]
    KcRest {
        /// HTTP method of the failed Admin REST call.
        method: &'static str,
        /// Request path template with literal `{realm}` / `{tenant_id}` placeholders.
        path_template: String,
        /// Response status (or transport/timeout classification).
        status: KcStatusKind,
        /// Response body, truncated to the first 2 KiB.
        body_first_2kb: String,
    },
    /// Reading the bootstrap credentials from the credential store failed.
    #[error("internal:CredStoreReader: {detail}")]
    CredStoreRead {
        /// Failure detail from the credential store reader.
        detail: String,
    },
    /// Persisted provisioning metadata could not be decoded.
    #[error("internal:MetadataCodec: {0}")]
    MetadataDecode(#[from] crate::domain::metadata_codec::DecodeError),
    /// Plugin configuration or post-KC state is invalid.
    #[error("internal:Config: {detail}")]
    Config {
        /// Description of the configuration problem.
        detail: String,
    },
    /// Caller-supplied `provisioning_metadata` rejected by `parse_input`
    /// BEFORE any KC call (e.g. created+explicit-realm, shared with no
    /// parent metadata, bad mode/realm shape). Distinct from `Config` —
    /// which is also emitted post-KC — so it can map to a clean 400.
    #[error("provisioning input rejected: {detail}")]
    ProvisionInputRejected {
        /// Why the provisioning input was rejected.
        detail: String,
    },
    /// Bootstrap admin lacks `view-realm` / `query-groups` on the target realm.
    /// Phase 15 boundary translates this to `IdpProvisionFailure::UnsupportedOperation`
    /// per DESIGN "API Contracts". The detail string is the runbook key the
    /// operator searches for.
    #[error("bootstrap admin lacks view-realm/query-groups in {realm} - see Phase 0 IaC checklist")]
    BootstrapPermsMissing {
        /// Realm in which the bootstrap admin lacks permissions.
        realm: String,
    },

    /// `mode = created` requested but the target realm already exists in
    /// Keycloak. Validation rejection — NO IdP-side state was created.
    /// Phase 15 boundary maps this to
    /// [`IdpProvisionFailure::CleanFailure`] per DESIGN "API Contracts".
    #[error("mode = created but realm '{realm}' already exists")]
    CreatedRealmExists {
        /// Name of the already-existing realm.
        realm: String,
    },

    /// Adopted mode refused the realm the caller named, before any change in
    /// Keycloak: the realm holds a tenant boundary already, or the plugin
    /// created it for another tenant. Phase 15 maps this to
    /// [`IdpProvisionFailure::CleanFailure`], the answer a realm that does not
    /// exist gets too.
    #[error("adopted realm '{realm}' refused: {reason}")]
    AdoptedRealmRefused {
        /// Name of the refused realm.
        realm: String,
        /// Why the realm cannot be adopted; plugin-written, no provider body.
        reason: String,
    },

    /// A realm-create request returned an uncertain response, but the
    /// reconciliation probe then returned 404 and proved that no realm was
    /// retained. Phase 15 maps this to [`IdpProvisionFailure::CleanFailure`],
    /// allowing the caller to retry instead of invoking the ambiguity runbook.
    #[error("realm '{realm}' was not retained after failed create; retry is safe: {detail}")]
    RealmCreateNotRetained {
        /// Name of the realm that was proven absent.
        realm: String,
        /// Detail of the original failed create.
        detail: String,
    },

    /// Ambiguous Created-mode failure — Keycloak (or `OpenBao`) side effects
    /// may or may not be in place. Phase 15 boundary maps this to
    /// [`IdpProvisionFailure::Ambiguous { detail }`] per DESIGN "Interactions &
    /// Sequences" / "API Contracts": `detail = format!("ambig:{stage}: {body}")`. `stage`
    /// pinpoints which step failed so the operator reconciliation runbook
    /// (PRD "Risks", orphaned-resource-after-lost-response row) can prioritise cleanup.
    #[error("{stage}: {detail}")]
    AmbiguousCreated {
        /// Saga step that failed.
        stage: AmbiguousStage,
        /// Failure detail (redacted body).
        detail: String,
    },

    /// Deprovision target was already absent (vendor 404/410, or the
    /// missing-metadata branch — DESIGN "Audit and Metrics Boundary"). Phase 15 boundary maps to
    /// [`IdpDeprovisionFailure::NotFound`] which AM treats as a
    /// success-equivalent on the hard-delete pipeline.
    #[error("deprovision target not found in realm '{realm_name}'")]
    DeprovisionNotFound {
        /// Name of the realm that was already absent.
        realm_name: String,
    },

    /// Transient failure during deprovision (5xx / transport / timeout).
    /// Phase 15 boundary maps to [`IdpDeprovisionFailure::Retryable`]; the
    /// row is deferred to the next reaper / retention tick.
    #[error("deprovision retryable: {detail}")]
    DeprovisionRetryable {
        /// Transient failure detail.
        detail: String,
    },

    /// Operator-must-intervene deprovision failure — e.g. malformed
    /// persisted metadata or other irrecoverable state. Phase 15 boundary
    /// maps to [`IdpDeprovisionFailure::Terminal`].
    #[error("deprovision terminal: {detail}")]
    DeprovisionTerminal {
        /// Terminal failure detail for the operator.
        detail: String,
    },

    /// User-op payload was rejected by KC (400/422 that is not a
    /// recognised password-policy reject: invalid email format,
    /// user-profile attribute validation, malformed metadata). Phase
    /// 15 boundary maps this to [`IdpUserOperationFailure::Rejected`]
    /// per DESIGN "API Contracts" — AM surfaces a generic validation envelope.
    /// Uniqueness conflicts never land here: every KC 409 rides
    /// [`Self::UserOpDuplicate`].
    #[error("user op rejected: {detail}")]
    UserOpRejected {
        /// Why Keycloak rejected the payload.
        detail: String,
    },

    /// User-op hit a KC uniqueness collision — ANY 409 from
    /// user-create (the status is the machine signal; on that endpoint
    /// it has no other cause). `field` is refined from KC's
    /// `errorMessage` when attributable, `UsernameOrEmail` otherwise
    /// (KC 26's combined constant, unparseable bodies). Boundary maps
    /// this to [`IdpUserOperationFailure::DuplicateUser`] so AM
    /// surfaces HTTP 409 `already_exists` — wording drift
    /// in KC can degrade the field token, never the status.
    #[error("user op duplicate {field:?}: {detail}")]
    UserOpDuplicate {
        /// Colliding field, as far as attributable from Keycloak's message.
        field: account_management_sdk::IdpUserDuplicateField,
        /// Keycloak error detail.
        detail: String,
    },

    /// User-op was rejected by KC's password policy (400/422 with a
    /// recognised policy `errorMessage`). Boundary maps this to
    /// [`IdpUserOperationFailure::PasswordPolicy`] so AM can surface
    /// the structured `password` / `PASSWORD_POLICY` field violation
    /// Previously this fell through the non-409 catch-all
    /// into `UserOpUnavailable` and mis-surfaced as a retryable 503.
    #[error("user op password policy: {detail}")]
    UserOpPasswordPolicy {
        /// Password-policy violation message from Keycloak.
        detail: String,
    },

    /// User-op failed at transport / 5xx / timeout. Phase 15 boundary
    /// maps to [`IdpUserOperationFailure::Unavailable`] per DESIGN "API Contracts"
    /// — AM surfaces `idp_unavailable` and does NOT serve a fallback
    /// projection.
    #[error("user op unavailable: {detail}")]
    UserOpUnavailable {
        /// Transport / 5xx / timeout detail.
        detail: String,
    },

    /// User-op was explicitly declined by the provider (read-only /
    /// legacy profile). Phase 15 boundary maps to
    /// [`IdpUserOperationFailure::UnsupportedOperation`] per DESIGN "API Contracts".
    #[error("user op unsupported: {detail}")]
    UserOpUnsupported {
        /// Why the operation is unsupported.
        detail: String,
    },

    /// The target user is absent from the bound realm, OR its stored
    /// `tenant_id` attribute does not match the requesting tenant. The
    /// two collapse deliberately: `update_user` must not let a caller
    /// distinguish "exists in another tenant" from "does not exist", or
    /// the endpoint becomes a cross-tenant existence oracle. Boundary
    /// maps this to [`IdpUserOperationFailure::NotFound`] (HTTP 404).
    ///
    /// Unlike the deprovision path — which folds absence into
    /// `Ok(())` for idempotency — an update against a missing user is a
    /// genuine 404: there is no state in which the patch was applied.
    #[error("user op not found: {detail}")]
    UserOpNotFound {
        /// Detail on the missing user (not disclosing cross-tenant existence).
        detail: String,
    },

    /// KC has a record under the requested id, but the plugin cannot vouch
    /// that it is a user of exactly one tenant: the stored `tenant_id` or
    /// `user_type` attribute is malformed, multi-valued or unknown, the
    /// `tenant_id` is missing, or the record carries another id. A missing
    /// `user_type` is invalid only if the user is not in the tenant group or
    /// is the user of a client. Boundary maps this to
    /// [`IdpUserOperationFailure::InvalidRecord`].
    ///
    /// Never collapse it into [`Self::UserOpNotFound`]: the record exists,
    /// and "absent" would let a deletion report success without deleting.
    #[error("user op invalid record: {detail}")]
    UserOpInvalidRecord {
        /// What makes the record unusable.
        detail: String,
    },

    /// KC refused to write one or more attributes because they are
    /// provider-managed and not overridable (read-only user-profile
    /// attribute, or an attribute federated from a read-only mapper).
    /// Boundary maps this to [`IdpUserOperationFailure::FieldNotWritable`]
    /// so AM emits a 400 carrying one `field_violations[]` entry per
    /// refused attribute, each with `reason=IDP_MANAGED_FIELD`.
    ///
    /// `fields` is a *set*, not a single attribute: a merge patch can touch
    /// several attributes at once and a locked realm typically refuses more
    /// than one of them, so every caller MUST collect the full refused set
    /// before returning this variant rather than reporting one attribute
    /// per round trip. MUST be non-empty -- an attribution-less refusal
    /// belongs on [`Self::UserOpRejected`] instead.
    ///
    /// Distinct from [`Self::UserOpUnsupported`] (the provider
    /// implements no update at all → 501) and from
    /// [`Self::UserOpRejected`] (the *value* was bad, not the field).
    #[error(
        "user op fields not writable ({}): {detail}",
        fields.iter().map(|f| f.as_field_token()).collect::<Vec<_>>().join(", ")
    )]
    UserOpFieldNotWritable {
        /// Full, non-empty set of refused provider-managed attributes.
        fields: Vec<account_management_sdk::IdpUserAttribute>,
        /// Keycloak error detail.
        detail: String,
    },

    /// Service-account request rejected before any KC call
    /// (name/scope/conflict). Permanent client error.
    /// Boundary maps this to service-account-sdk's `InvalidInput`.
    #[error("sa invalid input: {detail}")]
    SaInvalidInput {
        /// Why the request was rejected.
        detail: String,
        /// Offending request field, when attributable.
        field: Option<String>,
    },
    /// Service-account client absent, or not owned by the addressed
    /// tenant (ownership-attribute mismatch is NOT revealed separately).
    /// Boundary maps this to service-account-sdk's `NotFound`.
    #[error("sa not found: {detail}")]
    SaNotFound {
        /// Detail on the missing service-account client.
        detail: String,
    },
    /// Service-account create refused before any KC mutation because the
    /// tenant already owns `per_tenant_quota` clients. Not permanent: it
    /// clears once the tenant revokes one. Boundary maps this to
    /// service-account-sdk's `QuotaExceeded` (AM: 429).
    #[error("sa quota exceeded: {detail}")]
    SaQuotaExceeded {
        /// Detail on the exceeded quota.
        detail: String,
    },
}

/// Stable `failure_variant` label string for the `keycloak_idp_plugin_failure_total`
/// metric (DESIGN "Observability"). Must stay 1:1 with [`PluginError`] variants so dashboards
/// and alerts don't drift when a new variant is added — every new variant adds
/// one branch here.
#[must_use]
pub fn failure_variant_label(e: &PluginError) -> &'static str {
    match e {
        PluginError::Config { .. } => "config",
        PluginError::ProvisionInputRejected { .. } => "provision_input_rejected",
        PluginError::CredStoreRead { .. } => "credstore_read",
        PluginError::MetadataDecode(_) => "metadata_decode",
        PluginError::KcRest { .. } => "kc_rest",
        PluginError::AmbiguousCreated { .. } => "ambiguous_created",
        PluginError::CreatedRealmExists { .. } => "created_realm_exists",
        PluginError::RealmCreateNotRetained { .. } => "realm_create_not_retained",
        PluginError::AdoptedRealmRefused { .. } => "adopted_realm_refused",
        PluginError::BootstrapPermsMissing { .. } => "bootstrap_perms_missing",
        PluginError::DeprovisionNotFound { .. } => "deprovision_not_found",
        PluginError::DeprovisionRetryable { .. } => "deprovision_retryable",
        PluginError::DeprovisionTerminal { .. } => "deprovision_terminal",
        PluginError::UserOpRejected { .. } => "user_op_rejected",
        PluginError::UserOpDuplicate { .. } => "user_op_duplicate",
        PluginError::UserOpPasswordPolicy { .. } => "user_op_password_policy",
        PluginError::UserOpUnavailable { .. } => "user_op_unavailable",
        PluginError::UserOpUnsupported { .. } => "user_op_unsupported",
        PluginError::UserOpNotFound { .. } => "user_op_not_found",
        PluginError::UserOpInvalidRecord { .. } => "user_op_invalid_record",
        PluginError::UserOpFieldNotWritable { .. } => "user_op_field_not_writable",
        PluginError::SaInvalidInput { .. } => "sa_invalid_input",
        PluginError::SaNotFound { .. } => "sa_not_found",
        PluginError::SaQuotaExceeded { .. } => "sa_quota_exceeded",
    }
}

/// Wire prefix on every `IdpProvisionFailure::Ambiguous::detail` produced by
/// the plugin (DESIGN "Interactions & Sequences"). Operator reconciliation tooling parses this
/// prefix to bucket failures by saga stage.
pub const AMBIG_PREFIX: &str = "ambig:";

/// Which Created-mode saga step produced an
/// [`PluginError::AmbiguousCreated`]. Stable strings — these are part of the
/// `detail` prefix emitted to AM (DESIGN "API Contracts": `ambig:kc_realm_create`,
/// `ambig:kc_client_create`, `ambig:kc_role_mapping`,
/// `ambig:kc_client_secret_read`, `ambig:openbao_put_after_kc_success`).
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbiguousStage {
    /// Realm create outcome unknown. Wire detail: `ambig:kc_realm_create`.
    KcRealmCreate,
    /// Client create outcome unknown. Wire detail: `ambig:kc_client_create`.
    KcClientCreate,
    /// Service-role mapping outcome unknown. Wire detail: `ambig:kc_role_mapping`.
    KcRoleMapping,
    /// Client secret read outcome unknown. Wire detail: `ambig:kc_client_secret_read`.
    KcClientSecretRead,
    /// `OpenBao` put failed after Keycloak side effects succeeded.
    /// Wire detail: `ambig:openbao_put_after_kc_success`.
    OpenBaoPutAfterKcSuccess,
    /// Saga exceeded `provision_timeout_ms`. Wire detail: `ambig:timeout`.
    Timeout,
    /// Shared-mode admin-user bind (GET-modify-PUT on `/users/{id}`)
    /// failed AFTER the tenant group was already created. Operator
    /// runbook: the tenant group exists in KC but the admin user is
    /// not bound — re-run provisioning is safe (idempotent), or
    /// operator can manually set `tenant_id` + `user_type` attributes
    /// on the admin user. Wire detail: `ambig:admin_user_bind`.
    AdminUserBind,
    /// SA-user attribute GET-modify-PUT failed after client create.
    /// Wire detail: `ambig:kc_sa_attr_set`.
    KcSaAttrSet,
    /// Client-scope attach failed after client create.
    /// Wire detail: `ambig:kc_client_scope_attach`.
    KcClientScopeAttach,
    /// Secret regeneration POST outcome unknown.
    /// Wire detail: `ambig:kc_client_secret_rotate`.
    KcClientSecretRotate,
    /// Client DELETE outcome unknown.
    /// Wire detail: `ambig:kc_client_delete`.
    KcClientDelete,
    /// Created-mode tenant-group ensure failed after the realm, the
    /// realm-admin client and its stored secret already exist.
    /// Wire detail: `ambig:kc_tenant_group_create`.
    KcTenantGroupCreate,
}

impl std::fmt::Display for AmbiguousStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::KcRealmCreate => "kc_realm_create",
            Self::KcClientCreate => "kc_client_create",
            Self::KcRoleMapping => "kc_role_mapping",
            Self::KcClientSecretRead => "kc_client_secret_read",
            Self::OpenBaoPutAfterKcSuccess => "openbao_put_after_kc_success",
            Self::Timeout => "timeout",
            Self::AdminUserBind => "admin_user_bind",
            Self::KcSaAttrSet => "kc_sa_attr_set",
            Self::KcClientScopeAttach => "kc_client_scope_attach",
            Self::KcClientSecretRotate => "kc_client_secret_rotate",
            Self::KcClientDelete => "kc_client_delete",
            Self::KcTenantGroupCreate => "kc_tenant_group_create",
        };
        write!(f, "{AMBIG_PREFIX}{name}")
    }
}

/// Classification of a Keycloak call outcome used in [`PluginError::KcRest`].
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KcStatusKind {
    /// Keycloak answered with this HTTP status code.
    Http(u16),
    /// No connection was made (DNS, TCP connect, TLS handshake, or the
    /// connect timeout) to the host the request was last sent to, so that
    /// host never got it. The client follows redirects, so an earlier hop may
    /// have answered the request with one; Keycloak's Admin REST API does not
    /// redirect, so such a hop is a proxy that did not pass the request on.
    /// Either way the request never reached Keycloak.
    Connect,
    /// Transport-level failure (e.g. a reset) after the request may have been
    /// sent, before any status.
    Transport,
    /// The request timed out.
    Timeout,
}

impl KcStatusKind {
    /// `true` when this outcome is worth retrying. Transport- and
    /// timeout-class failures are always transient; HTTP responses defer to
    /// [`is_retryable_status`] (5xx / 429 retry, the rest fast-bail).
    #[must_use]
    pub fn is_retryable(self) -> bool {
        match self {
            Self::Http(s) => is_retryable_status(s),
            Self::Connect | Self::Transport | Self::Timeout => true,
        }
    }
}

/// HTTP-status retry policy shared between the low-level transport
/// (`infra::kc_http`) and bootstrap-init pre-warm (`module`). 5xx and 429
/// are treated as transient; everything else in 4xx is permanent so callers
/// fast-bail instead of burning their retry budget on guaranteed-permanent
/// failures (`invalid_client`, missing realm, missing role mapping).
#[must_use]
pub fn is_retryable_status(status: u16) -> bool {
    status >= 500 || status == 429
}

impl std::fmt::Display for KcStatusKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(s) => write!(f, "{s}"),
            Self::Connect => write!(f, "connect"),
            Self::Transport => write!(f, "transport"),
            Self::Timeout => write!(f, "timeout"),
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
