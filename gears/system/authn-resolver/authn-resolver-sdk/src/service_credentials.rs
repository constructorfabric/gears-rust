//! Service-to-service credentials: a gear acting as itself.
//!
//! [`ClientCredentialsConfig`] is the config section a gear declares for its
//! `OAuth2` client; [`ServiceCredentials`] binds it to the `AuthN` resolver and
//! returns a [`SecurityContext`] on every call. It keeps no token and no
//! context: reuse is the job of the SDK cache (remote binding) and of the
//! plugin's token cache (in process).
//!
//! # Downstream `401`
//!
//! After a `401` attributable to the bearer sent on that hop (the callee's
//! authentication rejected it, before execution), retry **only the failed
//! call, once**, within its original deadline, with a context from
//! [`ServiceCredentials::refreshed_security_context`]; check its subject and
//! tenant before the replay (credential rotation can change them), then return
//! the error — never loop. The SDK never replays a call itself.

use std::fmt;
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use crate::client_id::is_well_formed_client_id;
use crate::contract::AuthNResolverApi;
use crate::error::Rejection;
use crate::models::{ClientCredentialsOutcome, ClientCredentialsRequest, WireSecret};
use crate::scopes::{ScopeSet, ScopeSetError};

/// `OAuth2` client credentials of a gear, as a config section.
///
/// Both `client_id` and `client_secret` support `${VAR}` expansion. The secret
/// is never serialized and never printed by `Debug`.
#[derive(Clone, Serialize, Deserialize, toolkit::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct ClientCredentialsConfig {
    /// `OAuth2` client identifier.
    #[expand_vars]
    #[serde(default)]
    pub client_id: String,
    /// `OAuth2` client secret.
    #[expand_vars]
    #[serde(default = "empty_secret", skip_serializing)]
    pub client_secret: SecretString,
    /// Scopes to request; absent asks for the `IdP`'s defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
}

fn empty_secret() -> SecretString {
    SecretString::from(String::new())
}

impl Default for ClientCredentialsConfig {
    /// Blank credentials: [`ClientCredentialsConfig::validate`] refuses them.
    fn default() -> Self {
        Self::new(String::new(), empty_secret())
    }
}

impl ClientCredentialsConfig {
    /// Credentials for `client_id` / `client_secret`, with the `IdP`'s default scopes.
    #[must_use]
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<SecretString>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scopes: None,
        }
    }

    /// Request `scopes` instead of the `IdP`'s defaults.
    #[must_use]
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }

    /// Check the section after `${VAR}` expansion.
    ///
    /// # Errors
    ///
    /// When `client_id` or `client_secret` is blank, `client_id` is not
    /// printable ASCII (RFC 6749 `VSCHAR`), or `scopes` is not a valid
    /// [`ScopeSet`]. The error names the field, never a value.
    pub fn validate(&self) -> Result<(), ClientCredentialsConfigError> {
        self.scope_set().map(|_| ())
    }

    /// The validated scopes (`None` = the `IdP`'s defaults).
    fn scope_set(&self) -> Result<Option<ScopeSet>, ClientCredentialsConfigError> {
        if self.client_id.trim().is_empty() {
            return Err(ClientCredentialsConfigError::BlankClientId);
        }
        if !is_well_formed_client_id(&self.client_id) {
            return Err(ClientCredentialsConfigError::MalformedClientId);
        }
        if self.client_secret.expose_secret().trim().is_empty() {
            return Err(ClientCredentialsConfigError::BlankClientSecret);
        }
        self.scopes
            .as_ref()
            .map(|scopes| ScopeSet::new(scopes).map_err(ClientCredentialsConfigError::Scopes))
            .transpose()
    }
}

impl fmt::Debug for ClientCredentialsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCredentialsConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Why a [`ClientCredentialsConfig`] is not usable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ClientCredentialsConfigError {
    /// `client_id` is empty or whitespace.
    #[error("client_credentials client_id must not be empty")]
    BlankClientId,
    /// `client_id` holds a byte outside printable ASCII (RFC 6749 `VSCHAR`),
    /// e.g. a newline from a mis-expanded variable.
    #[error("client_credentials client_id must be printable ASCII (RFC 6749 VSCHAR)")]
    MalformedClientId,
    /// `client_secret` is empty or whitespace.
    #[error("client_credentials client_secret must not be empty")]
    BlankClientSecret,
    /// `scopes` is not a valid scope set.
    #[error("client_credentials scopes are invalid: {0}")]
    Scopes(#[source] ScopeSetError),
}

/// Why [`ServiceCredentials`] returned no context.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ServiceCredentialsError {
    /// The `IdP` refused the configured credentials: a configuration error.
    #[error("the configured client credentials were rejected ({})", .0.reason.as_str())]
    Rejected(Rejection),
    /// The exchange failed (resolver, plugin or `IdP` unavailable, …).
    #[error("the client credentials exchange failed")]
    Call(#[source] CanonicalError),
    /// No replacement for the rejected bearer: the resolver returned the same
    /// token or none. Do not replay the failed call.
    #[error("no replacement for the rejected service token")]
    StillRejected,
    /// The rejected context carries no bearer, so there is nothing to replace.
    #[error("the rejected security context carries no bearer token")]
    NoRejectedBearer,
}

/// A gear's client credentials bound to the `AuthN` resolver.
///
/// Build it once where the gear acquires the `AuthN` client (lazily, after
/// proxy wiring, for consumers that may run remote) and call
/// [`Self::security_context`] each time a context is needed.
#[derive(Clone)]
pub struct ServiceCredentials {
    api: Arc<dyn AuthNResolverApi>,
    client_id: String,
    client_secret: WireSecret,
    scopes: Option<ScopeSet>,
}

impl ServiceCredentials {
    /// Bind `config` to `api`.
    ///
    /// # Errors
    ///
    /// When `config` does not pass [`ClientCredentialsConfig::validate`].
    pub fn new(
        api: Arc<dyn AuthNResolverApi>,
        config: &ClientCredentialsConfig,
    ) -> Result<Self, ClientCredentialsConfigError> {
        let scopes = config.scope_set()?;
        Ok(Self {
            api,
            client_id: config.client_id.clone(),
            client_secret: WireSecret::from(config.client_secret.clone()),
            scopes,
        })
    }

    /// The gear's security context, from an exchange through the resolver.
    ///
    /// # Errors
    ///
    /// [`ServiceCredentialsError::Rejected`] when the `IdP` refused the
    /// credentials, [`ServiceCredentialsError::Call`] when the exchange failed.
    pub async fn security_context(&self) -> Result<SecurityContext, ServiceCredentialsError> {
        self.exchange(self.request()).await
    }

    /// A replacement for `rejected`, a context whose bearer a downstream
    /// service refused (compare-and-refresh): a different live token when the
    /// resolver holds one, otherwise a newly issued one.
    ///
    /// # Errors
    ///
    /// [`ServiceCredentialsError::NoRejectedBearer`] when `rejected` carries no
    /// bearer (no exchange is made); [`ServiceCredentialsError::StillRejected`]
    /// when the replacement has no bearer, an empty one or the same one;
    /// otherwise as
    /// [`Self::security_context`].
    pub async fn refreshed_security_context(
        &self,
        rejected: &SecurityContext,
    ) -> Result<SecurityContext, ServiceCredentialsError> {
        let rejected_bearer = rejected
            .bearer_token()
            .ok_or(ServiceCredentialsError::NoRejectedBearer)?;
        let request = self.request().replacing(rejected_bearer);
        let replacement = self.exchange(request).await?;
        match replacement.bearer_token() {
            // An empty bearer is no replacement, whatever the binding.
            Some(bearer)
                if !bearer.expose_secret().is_empty()
                    && !toolkit_security::crypto::constant_time_eq(
                        bearer.expose_secret().as_bytes(),
                        rejected_bearer.expose_secret().as_bytes(),
                    ) =>
            {
                Ok(replacement)
            }
            _ => Err(ServiceCredentialsError::StillRejected),
        }
    }

    fn request(&self) -> ClientCredentialsRequest {
        ClientCredentialsRequest::new(self.client_id.clone(), self.client_secret.clone())
            .with_scopes(self.scopes.clone())
    }

    async fn exchange(
        &self,
        request: ClientCredentialsRequest,
    ) -> Result<SecurityContext, ServiceCredentialsError> {
        match self
            .api
            .exchange_client_credentials(PlatformSecurityContext::outbound_marker(), request)
            .await
            .map_err(ServiceCredentialsError::Call)?
        {
            ClientCredentialsOutcome::Issued(result) => result
                .security_context()
                .map_err(ServiceCredentialsError::Call),
            ClientCredentialsOutcome::Rejected(rejection) => {
                Err(ServiceCredentialsError::Rejected(rejection))
            }
        }
    }
}

impl fmt::Debug for ServiceCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceCredentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_credentials_tests.rs"]
mod service_credentials_tests;
