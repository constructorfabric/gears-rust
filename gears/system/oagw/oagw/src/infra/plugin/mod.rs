/// API-key auth plugin.
pub(crate) mod apikey_auth;
/// AWS Signature Version 4 auth plugin.
pub(crate) mod aws_sigv4_auth;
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

use credstore_sdk::{
    CredStoreClientV2, CredStoreError, OwnerBound, SecretRef, SecretValue, TenantId,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::plugin::PluginError;
use crate::domain::plugin::credentials::{credstore_read_error, secret_missing};

pub(crate) use registry::AuthPluginRegistry;
pub(crate) use registry::GuardPluginRegistry;
pub(crate) use registry::TransformPluginRegistry;

/// The secret behind `secret_ref`, from the auth config `key`, read as the
/// caller from the record of `owner`, the tenant whose auth config is in
/// effect: the value comes from that tenant's own record, never from a
/// record of a tenant below it (an override of a descendant). A record of the
/// owner that inherits its value from above, or no record of the owner at
/// all, is a missing secret. Store errors follow the one credential mapping
/// of every auth plugin ([`credstore_read_error`]); a missing secret is
/// `SecretNotFound`. Each names the key only, never the reference or the
/// store's own text, which may quote it (F0008).
pub(crate) async fn read_credential(
    credstore: &dyn CredStoreClientV2,
    security_context: &SecurityContext,
    owner: Uuid,
    key: &'static str,
    secret_ref: &SecretRef,
) -> Result<SecretValue, PluginError> {
    let response = credstore
        .get_secret_within(
            security_context,
            secret_ref,
            OwnerBound::Exactly(TenantId(owner)),
            None,
        )
        .await
        .map_err(|e| credstore_read_error(key, &CredStoreError::from(e)))?
        .ok_or_else(|| secret_missing(key))?;
    Ok(response.secret)
}
