/// API-key auth plugin.
pub(crate) mod apikey_auth;
/// AWS Signature Version 4 auth plugin.
pub(crate) mod aws_sigv4_auth;
/// HTTP Basic auth plugin.
pub(crate) mod basic_auth;
#[cfg(test)]
mod basic_auth_tests;
/// Auth plugins supplied by other gears.
pub(crate) mod external;
/// Log capture for the credential leak tests.
#[cfg(test)]
mod log_capture;
/// No-op auth plugin.
pub(crate) mod noop_auth;
/// OAuth2 client-credentials auth plugin.
pub(crate) mod oauth2_client_cred_auth;
#[cfg(test)]
#[cfg(not(feature = "fips"))]
mod private_key_jwt_tests;
/// Plugin registries keyed by GTS plugin ID.
pub(crate) mod registry;
/// Transform plugin that injects a request ID header.
pub(crate) mod request_id_transform;
/// Guard plugin that requires configured headers on the request.
pub(crate) mod required_headers_guard;
/// What a running auth plugin waits on.
pub(crate) mod waiting;

use credstore_sdk::{CredStoreClientV2, CredStoreError, SecretRef, SecretValue};
use toolkit_security::SecurityContext;

use crate::domain::plugin::PluginError;
use crate::domain::plugin::credentials::{credstore_read_error, secret_missing};

pub(crate) use registry::AuthPluginRegistry;
pub(crate) use registry::GuardPluginRegistry;
pub(crate) use registry::TransformPluginRegistry;

use waiting::{Backend, waiting_on};

/// The secret behind `secret_ref`, from the auth config `key`, read as the
/// caller. Store errors follow the one credential mapping of every auth
/// plugin ([`credstore_read_error`]); a missing secret is `SecretNotFound`.
/// Each names the key only, never the reference or the store's own text,
/// which may quote it (F0008).
pub(crate) async fn read_credential(
    credstore: &dyn CredStoreClientV2,
    security_context: &SecurityContext,
    key: &'static str,
    secret_ref: &SecretRef,
) -> Result<SecretValue, PluginError> {
    // cancel-safe: `get_secret` only reads. No limit of its own: `authenticate` and
    // `sign` run under the request deadline, and the mark lets the proxy name
    // the store when it passes.
    let read = credstore.get_secret(security_context, secret_ref);
    let response = waiting_on(Backend::CredentialStore { key }, read)
        .await
        .map_err(|e| credstore_read_error(key, &CredStoreError::from(e)))?
        .ok_or_else(|| secret_missing(key))?;
    Ok(response.secret)
}
