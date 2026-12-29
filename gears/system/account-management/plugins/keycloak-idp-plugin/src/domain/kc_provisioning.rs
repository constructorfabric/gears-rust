//! Provisioning primitives shared by every facade that mutates Keycloak.
//!
//! This module exists to break a module cycle, not to group things by
//! topic. Both [`crate::domain::tenant_facade`] and
//! [`crate::domain::service_account_facade`] need the ownership marker and
//! the ambiguity re-tag; both used to reach for `tenant_facade`'s copies,
//! which made `service_account_facade` depend on `tenant_facade` at the
//! same time as `tenant_facade` depended on `service_account_facade` for
//! the deprovision purge cascade.
//!
//! These are the facts every mutating saga has to agree on:
//!
//! * which attribute key marks a Keycloak object as owned by an AM tenant,
//! * what a transport failure *after* a mutation was sent means, and
//! * how a client scope is looked up and attached, so the two facades cannot
//!   drift on error shape or body redaction.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::error::{AmbiguousStage, KcStatusKind, PluginError, redact_secrets};
use crate::domain::kc::client::KcAdminClient;
use crate::domain::kc::transport::truncate_2kb;

/// Percent-encode one path segment or query value using the RFC 3986
/// unreserved set (`ALPHA / DIGIT / "-" / "." / "_" / "~"`). This avoids
/// form-style `+` encoding: a plus sign in a path is literal and must never
/// stand in for a space.
#[must_use]
pub fn encode_component(value: &str) -> String {
    const COMPONENT_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
        .add(b' ')
        .add(b'!')
        .add(b'"')
        .add(b'#')
        .add(b'$')
        .add(b'%')
        .add(b'&')
        .add(b'\'')
        .add(b'(')
        .add(b')')
        .add(b'*')
        .add(b'+')
        .add(b',')
        .add(b'/')
        .add(b':')
        .add(b';')
        .add(b'<')
        .add(b'=')
        .add(b'>')
        .add(b'?')
        .add(b'@')
        .add(b'[')
        .add(b'\\')
        .add(b']')
        .add(b'^')
        .add(b'`')
        .add(b'{')
        .add(b'|')
        .add(b'}');
    percent_encoding::utf8_percent_encode(value, COMPONENT_ENCODE_SET).to_string()
}

/// Attribute key stamping the AM tenant that owns a provisioned Keycloak
/// object — a Created-mode realm, or a service-account client.
///
/// Written into the object's `attributes` map at create time so that (run
/// am-functional-22):
///   * on the realm surface, a retried / re-entrant create recognises a realm
///     as its own — the unique-name 409 from a duplicate realm POST reconciles
///     to idempotent success instead of a false `AmbiguousCreated` → AM 500;
///   * service-account ownership lookups reject foreign clients without
///     adopting a same-name account (the service-account contract requires
///     strict rejection rather than resume-on-409); and
///   * the orphan reaper can GC by owning tenant.
///
/// The key is deliberately shared between the realm and service-account
/// surfaces: an ownership check that differed between them would let one
/// facade's reaper walk past the other's objects.
pub const PROVISIONING_TENANT_ID_ATTR: &str = "cf.provisioning.tenant_id";

/// Re-tag a transport-level [`PluginError::KcRest`] surfaced by
/// [`KcAdminClient::raw_request`] as an [`PluginError::AmbiguousCreated`] so the
/// caller's stage attribution is preserved. Mid-saga transport failures are
/// inherently ambiguous (the request may have landed; we just never got the
/// response), so this collapse is correct.
///
/// Call it only at sites that sit AFTER a mutation was sent. Applying it to a
/// pre-mutation read would claim uncertainty the caller does not have, and the
/// caller would defer to a reaper instead of simply retrying.
///
/// [`KcAdminClient::raw_request`]: crate::domain::kc::client::KcAdminClient::raw_request
#[must_use]
pub fn ambiguous_from_kc_error(stage: AmbiguousStage, e: PluginError) -> PluginError {
    match e {
        PluginError::KcRest {
            method,
            path_template,
            status,
            body_first_2kb,
        } => PluginError::AmbiguousCreated {
            stage,
            detail: format!("kc:{method} {path_template} -> {status}: {body_first_2kb}"),
        },
        other => other,
    }
}

/// Decode a Keycloak JSON response body, mapping a non-2xx status →
/// [`PluginError::KcRest`] (truncated + redacted body) and a decode failure →
/// [`PluginError::KcRest`] carrying the serde message. Shared by every read
/// helper so the non-2xx + decode shape cannot drift between them.
pub fn kc_json<T: DeserializeOwned>(
    method: &'static str,
    path_template: &'static str,
    status: u16,
    body: &str,
) -> Result<T, PluginError> {
    if !(200..=299).contains(&status) {
        return Err(PluginError::KcRest {
            method,
            path_template: path_template.into(),
            status: KcStatusKind::Http(status),
            body_first_2kb: redact_secrets(&truncate_2kb(body)),
        });
    }
    serde_json::from_str(body).map_err(|e| PluginError::KcRest {
        method,
        path_template: path_template.into(),
        status: KcStatusKind::Http(status),
        body_first_2kb: format!("json decode: {e}"),
    })
}

/// Field subset of Keycloak's `ClientScopeRepresentation`, decoded by `kc_json`.
#[allow(unknown_lints, de0101_no_serde_in_contract)]
#[domain_model]
#[derive(Deserialize)]
pub struct ScopeRep {
    /// Keycloak's internal id of the client scope.
    pub id: Uuid,
    /// Client scope name, unique within its realm.
    pub name: String,
}

/// `GET {admin_base}/client-scopes`, where `admin_base` is
/// `{base}admin/realms/{realm}`. Every failure is a bare
/// [`PluginError::KcRest`], a 401 included, so a reactive-401 wrapper can
/// retry it; the caller decides what a failure means for its saga.
pub async fn list_client_scopes(
    bootstrap: &KcAdminClient,
    admin_base: &str,
) -> Result<Vec<ScopeRep>, PluginError> {
    let path_template = "/admin/realms/{realm}/client-scopes";
    let (status, body) = bootstrap
        .raw_request(
            "GET",
            &format!("{admin_base}/client-scopes"),
            None,
            path_template,
        )
        .await?;
    kc_json("GET", path_template, status, &body)
}

/// `PUT {admin_base}/clients/{client_uuid}/default-client-scopes/{scope_uuid}`.
/// Idempotent on the Keycloak side. Every failure is a bare
/// [`PluginError::KcRest`] with a redacted body, a 401 included, so a
/// reactive-401 wrapper can retry it; the caller re-tags the rest with its
/// stage after the wrapper.
pub async fn attach_default_client_scope(
    bootstrap: &KcAdminClient,
    admin_base: &str,
    client_uuid: Uuid,
    scope_uuid: Uuid,
) -> Result<(), PluginError> {
    let path_template = "/admin/realms/{realm}/clients/{uuid}/default-client-scopes/{scope}";
    let (status, body) = bootstrap
        .raw_request(
            "PUT",
            &format!("{admin_base}/clients/{client_uuid}/default-client-scopes/{scope_uuid}"),
            None,
            path_template,
        )
        .await?;
    if (200..=299).contains(&status) {
        return Ok(());
    }
    Err(PluginError::KcRest {
        method: "PUT",
        path_template: path_template.into(),
        status: KcStatusKind::Http(status),
        body_first_2kb: redact_secrets(&truncate_2kb(&body)),
    })
}
