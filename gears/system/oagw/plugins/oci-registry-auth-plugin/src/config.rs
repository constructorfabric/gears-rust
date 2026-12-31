//! Gear configuration.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use serde::Deserialize;

/// Configuration of the `oci-registry-auth-plugin` gear.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OciRegistryAuthConfig {
    /// The hosts an upstream's `token_endpoint` may name: `host` for port
    /// 443, or `host:port`. No wildcards. Empty, the default, allows none.
    pub allowed_token_hosts: Vec<String>,
    /// PEM bundle of the certificate authorities to trust for token
    /// endpoints, besides the default ones.
    pub ca_file: Option<PathBuf>,
    /// Limit for one token exchange, retries included. The deadline of the
    /// proxied request applies too.
    pub token_timeout_secs: u64,
    /// How many tokens to keep.
    pub cache_capacity: NonZeroUsize,
    /// How long to keep a token at most, however long it lives.
    pub cache_ttl_secs: u64,
}

impl Default for OciRegistryAuthConfig {
    fn default() -> Self {
        Self {
            allowed_token_hosts: Vec::new(),
            ca_file: None,
            token_timeout_secs: 10,
            cache_capacity: NonZeroUsize::new(10_000).unwrap_or(NonZeroUsize::MIN),
            cache_ttl_secs: 3600,
        }
    }
}
