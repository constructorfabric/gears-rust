//! Configuration for the synthetic `AuthN` resolver plugin.

use anyhow::ensure;
use serde::Deserialize;

/// Plugin configuration.
///
/// `token_prefix` has no default, in configuration or in code: a missing
/// section fails `init`, and there is no [`Default`], so the plugin never
/// accepts tokens that nobody configured.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticAuthNPluginConfig {
    /// Vendor name for GTS instance registration.
    #[serde(default = "default_vendor")]
    pub vendor: String,

    /// Plugin priority (lower = higher priority). Without it the plugin has
    /// the last priority there is, so a plugin of its vendor with a lower
    /// number is chosen before it. A plugin that is set to the last
    /// priority too ties with it, and the first listed wins a tie.
    #[serde(default = "default_priority")]
    pub priority: i16,

    /// The first part of every token. Required.
    pub token_prefix: String,

    /// The scopes of every identity. `["*"]` means first-party / unrestricted.
    #[serde(default = "default_scopes")]
    pub token_scopes: Vec<String>,

    /// The subject type of every identity; opaque to the platform.
    #[serde(default)]
    pub subject_type: Option<String>,
}

fn default_vendor() -> String {
    "constructorfabric".to_owned()
}

/// The last priority. The plugins for production have 100 by default, and
/// the first listed wins a tie: with the same default, the order of a list
/// would decide whether this plugin, with tokens that anyone can write,
/// is the one in use.
const fn default_priority() -> i16 {
    i16::MAX
}

fn default_scopes() -> Vec<String> {
    vec!["*".to_owned()]
}

impl SyntheticAuthNPluginConfig {
    /// Checks the prefix: it is the first of three parts divided by `.`, so
    /// it must be a word.
    ///
    /// # Errors
    ///
    /// When the prefix is empty or has a character that is not an ASCII
    /// letter, a digit, `-`, or `_`.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            !self.token_prefix.is_empty(),
            "synthetic-authn-plugin: token_prefix must not be empty"
        );
        ensure!(
            self.token_prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "synthetic-authn-plugin: token_prefix may have only letters, digits, '-', and '_'"
        );
        Ok(())
    }
}

/// The GTS publication's view of [`SyntheticAuthNPluginConfig`]: the
/// instance's vendor and priority, with the same defaults.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct SyntheticAuthNPluginInstanceProbe {
    pub vendor: String,
    pub priority: i16,
}

impl Default for SyntheticAuthNPluginInstanceProbe {
    fn default() -> Self {
        Self {
            vendor: default_vendor(),
            priority: default_priority(),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod config_tests;
