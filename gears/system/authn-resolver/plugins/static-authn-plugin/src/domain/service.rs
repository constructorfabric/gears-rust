// Updated: 2026-04-07 by Constructor Tech
//! Service implementation for the static `AuthN` resolver plugin.

use std::collections::HashMap;
use std::fmt;

use secrecy::{ExposeSecret, SecretString};
use toolkit_macros::domain_model;

use crate::config::{AuthNMode, IdentityConfig, StaticAuthNPluginConfig};
use authn_resolver_sdk::{
    AuthenticationOutcome, AuthenticationResult, CachePolicy, ClientCredentialsOutcome,
    ClientCredentialsRequest, ClientCredentialsResult, Rejection, RejectionReason,
    WireSecurityContext,
};

/// Wraps a `SecretString` bearer token so it can be a `HashMap` key.
///
/// `secrecy::SecretString` deliberately has no `Hash`/`Eq` — and being a
/// foreign type, we can't add them directly here either (orphan rule). This
/// newtype supplies both by delegating to the exposed value, and delegates
/// `Debug` to `SecretString`'s own redacting impl so a Debug dump of the map
/// never prints the raw token.
struct TokenKey(SecretString);

impl PartialEq for TokenKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.expose_secret() == other.0.expose_secret()
    }
}
impl Eq for TokenKey {}

impl std::hash::Hash for TokenKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.expose_secret().hash(state);
    }
}

impl std::borrow::Borrow<str> for TokenKey {
    fn borrow(&self) -> &str {
        self.0.expose_secret()
    }
}

impl fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// Static `AuthN` resolver service.
///
/// Provides token-to-identity mapping based on configuration mode:
/// - `accept_all`: Any non-empty token maps to the default identity
/// - `static_tokens`: Specific tokens map to specific identities
#[domain_model]
pub struct Service {
    mode: AuthNMode,
    default_identity: IdentityConfig,
    token_map: HashMap<TokenKey, IdentityConfig>,
    s2s_credentials: HashMap<String, S2sEntry>,
}

/// Internal entry for S2S credential lookup.
#[domain_model]
struct S2sEntry {
    client_secret: SecretString,
    identity: IdentityConfig,
    bearer_token: Option<SecretString>,
}

impl Service {
    /// Create a service from plugin configuration.
    #[must_use]
    pub fn from_config(cfg: &StaticAuthNPluginConfig) -> Self {
        let token_map = cfg
            .tokens
            .iter()
            .map(|m| (TokenKey(m.token.clone()), m.identity.clone()))
            .collect();

        let s2s_credentials: HashMap<String, S2sEntry> = cfg
            .s2s_credentials
            .iter()
            .map(|m| {
                (
                    m.client_id.clone(),
                    S2sEntry {
                        client_secret: m.client_secret.clone(),
                        identity: m.identity.clone(),
                        bearer_token: m.bearer_token.clone(),
                    },
                )
            })
            .collect();

        Self {
            mode: cfg.mode.clone(),
            default_identity: cfg.default_identity.clone(),
            token_map,
            s2s_credentials,
        }
    }

    /// Authenticate a bearer token.
    ///
    /// `Rejected(invalid)` when the token is empty or (in `static_tokens`
    /// mode) not configured. A success is never reusable (`NoStore`) and
    /// carries no expiry.
    #[must_use]
    pub fn authenticate(&self, bearer_token: &str) -> AuthenticationOutcome {
        if bearer_token.is_empty() {
            return rejected(RejectionReason::Invalid);
        }
        let identity = match &self.mode {
            AuthNMode::AcceptAll => &self.default_identity,
            AuthNMode::StaticTokens => match self.token_map.get(bearer_token) {
                Some(identity) => identity,
                None => return rejected(RejectionReason::Invalid),
            },
        };
        AuthenticationOutcome::Authenticated(AuthenticationResult::new(
            wire_identity(identity),
            CachePolicy::NoStore,
        ))
    }

    /// Exchange client credentials.
    ///
    /// Looks up `client_id` in the configured S2S credentials and compares the
    /// `client_secret` in constant time; `Rejected(invalid_client)` when either
    /// does not match. The configured `bearer_token`, if any, is the issued
    /// access token.
    #[must_use]
    pub fn exchange_client_credentials(
        &self,
        request: &ClientCredentialsRequest,
    ) -> ClientCredentialsOutcome {
        let Some(entry) = self.s2s_credentials.get(&request.client_id) else {
            return ClientCredentialsOutcome::Rejected(Rejection::new(
                RejectionReason::InvalidClient,
            ));
        };
        if !toolkit_security::crypto::constant_time_eq(
            entry.client_secret.expose_secret().as_bytes(),
            request.client_secret.expose_secret().as_bytes(),
        ) {
            return ClientCredentialsOutcome::Rejected(Rejection::new(
                RejectionReason::InvalidClient,
            ));
        }
        let mut result =
            ClientCredentialsResult::new(wire_identity(&entry.identity), CachePolicy::NoStore);
        if let Some(token) = &entry.bearer_token {
            result = result.with_access_token(token.clone());
        }
        ClientCredentialsOutcome::Issued(result)
    }
}

fn rejected(reason: RejectionReason) -> AuthenticationOutcome {
    AuthenticationOutcome::Rejected(Rejection::new(reason))
}

fn wire_identity(identity: &IdentityConfig) -> WireSecurityContext {
    let wire = WireSecurityContext::new(
        identity.subject_id,
        identity.subject_tenant_id,
        identity.token_scopes.clone(),
    );
    match &identity.subject_type {
        Some(subject_type) => wire.with_subject_type(subject_type),
        None => wire,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
