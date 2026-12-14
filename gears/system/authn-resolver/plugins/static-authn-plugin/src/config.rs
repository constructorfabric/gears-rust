//! Configuration for the static `AuthN` resolver plugin.

use secrecy::SecretString;
use serde::Deserialize;
use uuid::Uuid;

use toolkit_security::constants::{DEFAULT_SUBJECT_ID, DEFAULT_TENANT_ID};

/// Plugin configuration.
///
/// `mode` has no default, in configuration or in code: a missing section or
/// a missing `mode` fails `init`, and there is no [`Default`], so no code path
/// (such as `config_or_default`) can fall back to accepting every token.
#[derive(Debug, Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct StaticAuthNPluginConfig {
    /// Vendor name for GTS instance registration.
    #[serde(default = "default_vendor")]
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    #[serde(default = "default_priority")]
    pub priority: i16,

    /// Authentication mode. Required.
    pub mode: AuthNMode,

    /// Default identity returned in `accept_all` mode.
    #[serde(default)]
    pub default_identity: IdentityConfig,

    /// Static token-to-identity mappings for `static_tokens` mode.
    ///
    /// Secret fields expand `${NAME}` / `${NAME:-default}` from the environment
    /// at init (see the README); a literal `${NAME}` must come from a variable.
    #[expand_vars]
    #[serde(default)]
    pub tokens: Vec<TokenMapping>,

    /// S2S credential-to-identity mappings for `exchange_client_credentials`.
    #[expand_vars]
    #[serde(default)]
    pub s2s_credentials: Vec<S2sCredentialMapping>,
}

fn default_vendor() -> String {
    "constructorfabric".to_owned()
}

const fn default_priority() -> i16 {
    100
}

#[cfg(test)]
impl StaticAuthNPluginConfig {
    /// `accept_all` with the default identity: an explicit choice for tests.
    pub(crate) fn accept_all() -> Self {
        Self {
            vendor: default_vendor(),
            priority: default_priority(),
            mode: AuthNMode::AcceptAll,
            default_identity: IdentityConfig::default(),
            tokens: Vec::new(),
            s2s_credentials: Vec::new(),
        }
    }
}

/// The GTS publication's view of [`StaticAuthNPluginConfig`]: the instance's vendor
/// and priority, with the same defaults. It expands no variable, so a publishing
/// process without the server's secret environment builds the manifest; `init`
/// still expands and validates the full configuration.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct StaticAuthNPluginInstanceProbe {
    pub vendor: String,
    pub priority: i16,
}

impl Default for StaticAuthNPluginInstanceProbe {
    fn default() -> Self {
        Self {
            vendor: default_vendor(),
            priority: default_priority(),
        }
    }
}

/// Authentication mode. Configuration must name it; there is no default.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthNMode {
    /// Accept any non-empty token and return the default identity.
    AcceptAll,
    /// Map specific tokens to specific identities.
    StaticTokens,
}

/// Identity configuration for a subject.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityConfig {
    /// Subject ID (user/service).
    pub subject_id: Uuid,

    /// Subject's home tenant.
    pub subject_tenant_id: Uuid,

    /// Token scopes. `["*"]` means first-party / unrestricted.
    pub token_scopes: Vec<String>,

    /// Subject type — opaque metadata passed through to PDP via `EvaluationRequest.Subject`.
    /// Recommended format: GTS type identifier produced via `gts_id!(...)`.
    /// The platform does not interpret this value; PDP policies may use it for role/permission mapping.
    pub subject_type: Option<String>,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        Self {
            subject_id: DEFAULT_SUBJECT_ID,
            subject_tenant_id: DEFAULT_TENANT_ID,
            token_scopes: vec!["*".to_owned()],
            subject_type: None,
        }
    }
}

/// Maps a static token to a specific identity.
#[derive(Debug, Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct TokenMapping {
    /// The bearer token value to match.
    #[expand_vars]
    pub token: SecretString,
    /// The identity to return when this token is presented.
    pub identity: IdentityConfig,
}

/// Maps S2S client credentials to a specific identity.
#[derive(Clone, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct S2sCredentialMapping {
    /// `OAuth2` client identifier.
    pub client_id: String,
    /// Client secret (redacted in `Debug` output).
    #[expand_vars]
    pub client_secret: SecretString,
    /// The identity to return when these credentials are presented.
    /// When omitted, uses the default identity (`DEFAULT_SUBJECT_ID` / `DEFAULT_TENANT_ID`).
    #[serde(default)]
    pub identity: IdentityConfig,
    /// Bearer token to attach to the `SecurityContext` after a successful S2S exchange.
    /// When `None`, no token is set on the resulting context (redacted in `Debug` output).
    #[serde(default)]
    #[expand_vars]
    pub bearer_token: Option<SecretString>,
}

impl std::fmt::Debug for S2sCredentialMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S2sCredentialMapping")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("identity", &self.identity)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map_or("None", |_| "[REDACTED]"),
            )
            .finish()
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
