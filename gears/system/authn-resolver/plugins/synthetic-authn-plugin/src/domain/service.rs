//! Service implementation for the synthetic `AuthN` resolver plugin.

use authn_resolver_sdk::{
    AuthenticationOutcome, AuthenticationResult, CachePolicy, Rejection, RejectionReason,
    WireSecurityContext,
};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::config::SyntheticAuthNPluginConfig;

/// Reads the identity from the token: `<prefix>.<tenant id>.<subject id>`.
///
/// Nothing is stored for a token, so the number of users has no limit.
#[domain_model]
pub struct Service {
    prefix: String,
    token_scopes: Vec<String>,
    subject_type: Option<String>,
}

impl Service {
    /// Creates the service from configuration.
    ///
    /// # Errors
    ///
    /// Propagates [`SyntheticAuthNPluginConfig::validate`] errors.
    pub fn from_config(cfg: &SyntheticAuthNPluginConfig) -> anyhow::Result<Self> {
        cfg.validate()?;
        Ok(Self {
            prefix: cfg.token_prefix.clone(),
            token_scopes: cfg.token_scopes.clone(),
            subject_type: cfg.subject_type.clone(),
        })
    }

    /// Authenticates a bearer token.
    ///
    /// `Rejected(invalid)` for every token that is not the prefix and two
    /// UUIDs. A success is never reusable (`NoStore`) and has no expiry.
    #[must_use]
    pub fn authenticate(&self, bearer_token: &str) -> AuthenticationOutcome {
        let Some((tenant, subject)) = self.read(bearer_token) else {
            return AuthenticationOutcome::Rejected(Rejection::new(RejectionReason::Invalid));
        };
        let wire = WireSecurityContext::new(subject, tenant, self.token_scopes.clone());
        let wire = match &self.subject_type {
            Some(subject_type) => wire.with_subject_type(subject_type),
            None => wire,
        };
        AuthenticationOutcome::Authenticated(AuthenticationResult::new(wire, CachePolicy::NoStore))
    }

    /// The tenant and the subject of a token.
    fn read(&self, token: &str) -> Option<(Uuid, Uuid)> {
        let rest = token
            .strip_prefix(self.prefix.as_str())?
            .strip_prefix('.')?;
        let (tenant, subject) = rest.split_once('.')?;
        Some((hyphenated(tenant)?, hyphenated(subject)?))
    }
}

/// A UUID in its usual form only, so that one identity has one token.
fn hyphenated(text: &str) -> Option<Uuid> {
    let id = Uuid::try_parse(text).ok()?;
    (text.len() == 36 && id.as_hyphenated().to_string() == text).then_some(id)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
