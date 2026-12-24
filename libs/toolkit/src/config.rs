//! Configuration gear for typed gear configuration access.
//!
//! This gear provides two distinct mechanisms for loading gear configuration:
//!
//! 1. **Lenient loading** (default): Falls back to `T::default()` when configuration is missing.
//!    - Used by `gear_config_or_default`
//!    - Allows gears to exist without configuration sections in the main config file
//!
//! 2. **Strict loading**: Requires configuration to be present and valid.
//!    - Used by `gear_config_required`
//!    - Returns errors when configuration is missing or invalid
//!
//! Both loaders hide the framework-owned [`GTS_PUBLICATION_CONFIG_KEY`] entry of the
//! `config` section from the gear's typed configuration, so a gear config with
//! `#[serde(deny_unknown_fields)]` accepts it; the runtime reads it from the raw
//! [`ConfigProvider`]. Every other key, unknown business fields included, still reaches
//! the gear's deserializer.

use serde::de::DeserializeOwned;

/// `gears.<gear>.config.gts_publication`: the gear's GTS publication policy, owned by
/// the runtime ([`crate::gts_publication::GtsPublicationOptions`]) and removed from the
/// typed gear configuration.
pub const GTS_PUBLICATION_CONFIG_KEY: &str = "gts_publication";

/// Deserialize a gear's `config` section without the framework-owned keys.
fn typed_config<T: DeserializeOwned>(
    gear_name: &str,
    config_section: &serde_json::Value,
) -> Result<T, ConfigError> {
    let mut section = config_section.clone();
    if let Some(obj) = section.as_object_mut() {
        obj.remove(GTS_PUBLICATION_CONFIG_KEY);
    }
    serde_json::from_value(section).map_err(|e| ConfigError::InvalidConfig {
        gear: gear_name.to_owned(),
        cause: e,
    })
}

/// Configuration error for typed config operations
#[derive(thiserror::Error, Debug)]
pub enum ConfigError {
    #[error("gear '{gear}' not found")]
    GearNotFound { gear: String },
    #[error("gear '{gear}' config must be an object")]
    InvalidGearStructure { gear: String },
    #[error("missing 'config' section in gear '{gear}'")]
    MissingConfigSection { gear: String },
    // Intentionally not named `source`; doing so would duplicate chained error output.
    #[error("invalid config for gear '{gear}': {cause}")]
    InvalidConfig {
        gear: String,
        cause: serde_json::Error,
    },
    #[error("variable expansion failed for gear '{gear}': {cause}")]
    VarExpand {
        gear: String,
        cause: toolkit_utils::var_expand::ExpandVarsError,
    },
}

/// Provider of gear-specific configuration (raw JSON sections only).
pub trait ConfigProvider: Send + Sync {
    /// Returns raw JSON section for the gear, if any.
    fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value>;
}

/// `gears.<gear>.enabled`: whether the host runs a gear it links or spawns.
///
/// Owned by the runtime and read before dependency validation; not the gear's own
/// `gears.<gear>.config.enabled`, which only the gear interprets.
pub const GEAR_ENABLED_KEY: &str = "enabled";

/// Whether `gears.<gear>.enabled` lets the gear run: `true` unless it is set to `false`,
/// so also for a gear absent from the configuration.
///
/// # Errors
/// Returns `ConfigError::InvalidConfig` if the value is not a boolean: a mistyped switch
/// must not start a gear the operator meant to disable.
pub fn gear_enabled(provider: &dyn ConfigProvider, gear_name: &str) -> Result<bool, ConfigError> {
    use serde::de::Error as _;

    let Some(value) = provider
        .get_gear_config(gear_name)
        .and_then(|gear| gear.get(GEAR_ENABLED_KEY))
    else {
        return Ok(true);
    };
    value.as_bool().ok_or_else(|| ConfigError::InvalidConfig {
        gear: gear_name.to_owned(),
        cause: serde_json::Error::custom(format!(
            "gears.{gear_name}.{GEAR_ENABLED_KEY} must be true or false"
        )),
    })
}

/// Refuse to run a process whose own gear is disabled: it would register in the directory
/// under the gear's name and serve nothing.
#[cfg(feature = "bootstrap")]
pub(crate) fn ensure_own_gear_enabled(
    provider: &dyn ConfigProvider,
    gear_name: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        gear_enabled(provider, gear_name)?,
        "this process runs gear '{gear_name}', which is disabled \
         (gears.{gear_name}.enabled: false); enable it or do not start the process"
    );
    Ok(())
}

/// Lenient configuration loader that falls back to defaults.
///
/// This function provides forgiving behavior for gears that don't require configuration:
/// - If the gear is not present in config → returns `Ok(T::default())`
/// - If the gear value is not an object → returns `Ok(T::default())`
/// - If the gear has no "config" field → returns `Ok(T::default())`
/// - If "config" is present but invalid → returns `Err(ConfigError::InvalidConfig)`
/// - The framework-owned `config.gts_publication` entry is not part of `T`
///
/// Use this for gears that can operate with default configuration.
///
/// # Errors
/// Returns `ConfigError::InvalidConfig` if the config section exists but cannot be deserialized.
pub fn gear_config_or_default<T: DeserializeOwned + Default>(
    provider: &dyn ConfigProvider,
    gear_name: &str,
) -> Result<T, ConfigError> {
    // If gear not found, use defaults
    let Some(gear_raw) = provider.get_gear_config(gear_name) else {
        return Ok(T::default());
    };

    // If gear is not an object, use defaults
    let Some(obj) = gear_raw.as_object() else {
        return Ok(T::default());
    };

    // If no config section, use defaults
    let Some(config_section) = obj.get("config") else {
        return Ok(T::default());
    };

    // Config section exists, try to parse it
    typed_config(gear_name, config_section)
}

/// Strict configuration loader that requires configuration to be present.
///
/// This function enforces that configuration must exist and be valid:
/// - If the gear is not present → returns `Err(ConfigError::GearNotFound)`
/// - If the gear value is not an object → returns `Err(ConfigError::InvalidGearStructure)`
/// - If the gear has no "config" field → returns `Err(ConfigError::MissingConfigSection)`
/// - If "config" is present but invalid → returns `Err(ConfigError::InvalidConfig)`
/// - The framework-owned `config.gts_publication` entry is not part of `T`
///
/// Use this for gears that cannot operate without explicit configuration.
///
/// # Errors
/// Returns `ConfigError` if the gear is not found, has invalid structure, or config is invalid.
pub fn gear_config_required<T: DeserializeOwned>(
    provider: &dyn ConfigProvider,
    gear_name: &str,
) -> Result<T, ConfigError> {
    let gear_raw =
        provider
            .get_gear_config(gear_name)
            .ok_or_else(|| ConfigError::GearNotFound {
                gear: gear_name.to_owned(),
            })?;

    // Extract config section from: gears.<name> = { database: ..., config: ... }
    let obj = gear_raw
        .as_object()
        .ok_or_else(|| ConfigError::InvalidGearStructure {
            gear: gear_name.to_owned(),
        })?;

    let config_section = obj
        .get("config")
        .ok_or_else(|| ConfigError::MissingConfigSection {
            gear: gear_name.to_owned(),
        })?;

    typed_config(gear_name, config_section)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;
    use std::collections::HashMap;

    #[derive(Debug, PartialEq, Deserialize, Default)]
    struct TestConfig {
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        timeout_ms: u64,
        #[serde(default)]
        enabled: bool,
    }

    struct MockConfigProvider {
        gears: HashMap<String, serde_json::Value>,
    }

    impl MockConfigProvider {
        fn new() -> Self {
            let mut gears = HashMap::new();

            // Valid gear config
            gears.insert(
                "test_gear".to_owned(),
                json!({
                    "database": {
                        "url": "postgres://localhost/test"
                    },
                    "config": {
                        "api_key": "secret123",
                        "timeout_ms": 5000,
                        "enabled": true
                    }
                }),
            );

            // Gear without config section
            gears.insert(
                "no_config_gear".to_owned(),
                json!({
                    "database": {
                        "url": "postgres://localhost/test"
                    }
                }),
            );

            // Gear with invalid structure (not an object)
            gears.insert("invalid_gear".to_owned(), json!("not an object"));

            Self { gears }
        }
    }

    impl ConfigProvider for MockConfigProvider {
        fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value> {
            self.gears.get(gear_name)
        }
    }

    // ========== Tests for the gear switch (gear_enabled) ==========

    struct Section(Option<serde_json::Value>);

    impl ConfigProvider for Section {
        fn get_gear_config(&self, _gear: &str) -> Option<&serde_json::Value> {
            self.0.as_ref()
        }
    }

    #[test]
    fn a_gear_is_enabled_unless_its_switch_is_false() {
        for (section, enabled) in [
            (None, true),
            (Some(json!({})), true),
            (Some(json!({ "enabled": true })), true),
            (Some(json!({ "enabled": false })), false),
            // The gear's own setting is not the host's switch.
            (Some(json!({ "config": { "enabled": false } })), true),
        ] {
            assert_eq!(
                gear_enabled(&Section(section.clone()), "g").unwrap(),
                enabled,
                "{section:?}"
            );
        }
    }

    #[test]
    fn a_switch_that_is_not_a_boolean_is_refused_naming_the_gear() {
        for value in [json!("false"), json!(0), json!(null)] {
            let err = gear_enabled(&Section(Some(json!({ "enabled": value }))), "g").unwrap_err();
            assert!(
                matches!(&err, ConfigError::InvalidConfig { gear, cause }
                    if gear == "g" && cause.to_string().contains("gears.g.enabled")),
                "{err:?}"
            );
        }
    }

    // ========== Tests for lenient loading (gear_config_or_default) ==========

    #[test]
    fn test_lenient_success() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "test_gear");

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.api_key, "secret123");
        assert_eq!(config.timeout_ms, 5000);
        assert!(config.enabled);
    }

    #[test]
    fn test_lenient_gear_not_found_returns_default() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "nonexistent");

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config, TestConfig::default());
    }

    #[test]
    fn test_lenient_missing_config_section_returns_default() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "no_config_gear");

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config, TestConfig::default());
    }

    #[test]
    fn test_lenient_invalid_structure_returns_default() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "invalid_gear");

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config, TestConfig::default());
    }

    #[test]
    fn test_lenient_invalid_config_returns_error() {
        let mut provider = MockConfigProvider::new();
        // Add gear with invalid config structure
        provider.gears.insert(
            "bad_config_gear".to_owned(),
            json!({
                "config": {
                    "api_key": "secret123",
                    "timeout_ms": "not_a_number", // Should be u64
                    "enabled": true
                }
            }),
        );

        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "bad_config_gear");

        assert!(matches!(result, Err(ConfigError::InvalidConfig { .. })));
        if let Err(ConfigError::InvalidConfig { gear, .. }) = result {
            assert_eq!(gear, "bad_config_gear");
        }
    }

    #[test]
    fn test_lenient_helper_with_multiple_scenarios() {
        let provider = MockConfigProvider::new();

        // Gear not found should return default
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "nonexistent");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), TestConfig::default());

        // Valid config should parse correctly
        let result: Result<TestConfig, ConfigError> =
            gear_config_or_default(&provider, "test_gear");
        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.api_key, "secret123");
    }

    // ========== Tests for strict loading (gear_config_required) ==========

    #[test]
    fn test_strict_success() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> = gear_config_required(&provider, "test_gear");

        assert!(result.is_ok());
        let config = result.unwrap();
        assert_eq!(config.api_key, "secret123");
        assert_eq!(config.timeout_ms, 5000);
        assert!(config.enabled);
    }

    #[test]
    fn test_strict_gear_not_found() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_required(&provider, "nonexistent");

        assert!(matches!(result, Err(ConfigError::GearNotFound { .. })));
        if let Err(ConfigError::GearNotFound { gear }) = result {
            assert_eq!(gear, "nonexistent");
        }
    }

    #[test]
    fn test_strict_missing_config_section() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_required(&provider, "no_config_gear");

        assert!(matches!(
            result,
            Err(ConfigError::MissingConfigSection { .. })
        ));
        if let Err(ConfigError::MissingConfigSection { gear }) = result {
            assert_eq!(gear, "no_config_gear");
        }
    }

    #[test]
    fn test_strict_invalid_structure() {
        let provider = MockConfigProvider::new();
        let result: Result<TestConfig, ConfigError> =
            gear_config_required(&provider, "invalid_gear");

        assert!(matches!(
            result,
            Err(ConfigError::InvalidGearStructure { .. })
        ));
        if let Err(ConfigError::InvalidGearStructure { gear }) = result {
            assert_eq!(gear, "invalid_gear");
        }
    }

    #[test]
    fn test_strict_invalid_config() {
        let mut provider = MockConfigProvider::new();
        // Add gear with invalid config structure
        provider.gears.insert(
            "bad_config_gear".to_owned(),
            json!({
                "config": {
                    "api_key": "secret123",
                    "timeout_ms": "not_a_number", // Should be u64
                    "enabled": true
                }
            }),
        );

        let result: Result<TestConfig, ConfigError> =
            gear_config_required(&provider, "bad_config_gear");

        assert!(matches!(result, Err(ConfigError::InvalidConfig { .. })));
        if let Err(ConfigError::InvalidConfig { gear, .. }) = result {
            assert_eq!(gear, "bad_config_gear");
        }
    }

    // ========== The framework-owned `gts_publication` entry ==========

    /// A gear config as strict as the real resolver/plugin/AM configs.
    #[derive(Debug, PartialEq, Deserialize, Default)]
    #[serde(deny_unknown_fields)]
    struct StrictConfig {
        #[serde(default)]
        vendor: String,
    }

    fn strict_provider(config: &serde_json::Value) -> MockConfigProvider {
        let mut provider = MockConfigProvider::new();
        provider
            .gears
            .insert("strict_gear".to_owned(), json!({ "config": config }));
        provider
    }

    #[test]
    fn strict_gear_config_accepts_the_gts_publication_section() {
        let provider = strict_provider(&json!({
            "vendor": "acme",
            "gts_publication": { "timeout": "5s", "batch_size": 3 },
        }));
        let required: StrictConfig = gear_config_required(&provider, "strict_gear").unwrap();
        let lenient: StrictConfig = gear_config_or_default(&provider, "strict_gear").unwrap();
        assert_eq!(required.vendor, "acme");
        assert_eq!(lenient.vendor, "acme");
        // The runtime still reads the section from the raw provider.
        assert_eq!(
            provider.get_gear_config("strict_gear").unwrap()["config"][GTS_PUBLICATION_CONFIG_KEY]
                ["batch_size"],
            3
        );
    }

    #[test]
    fn strict_gear_config_still_rejects_an_unknown_business_field() {
        let provider = strict_provider(&json!({
            "vendor": "acme",
            "gts_publication": { "batch_size": 3 },
            "vendro": "typo",
        }));
        for result in [
            gear_config_required::<StrictConfig>(&provider, "strict_gear"),
            gear_config_or_default::<StrictConfig>(&provider, "strict_gear"),
        ] {
            let err = result.unwrap_err();
            assert!(
                matches!(&err, ConfigError::InvalidConfig { gear, cause }
                    if gear == "strict_gear" && cause.to_string().contains("unknown field `vendro`")),
                "{err}"
            );
        }
    }

    #[test]
    fn only_the_gts_publication_key_is_hidden() {
        // Any other key keeps reaching the gear's deserializer.
        let provider = strict_provider(&json!({ "publication": {} }));
        let err = gear_config_required::<StrictConfig>(&provider, "strict_gear").unwrap_err();
        assert!(
            err.to_string().contains("unknown field `publication`"),
            "{err}"
        );
    }

    // ========== Tests for ConfigError display messages ==========

    #[test]
    fn test_config_error_messages() {
        let gear_not_found = ConfigError::GearNotFound {
            gear: "test".to_owned(),
        };
        assert_eq!(gear_not_found.to_string(), "gear 'test' not found");

        let invalid_structure = ConfigError::InvalidGearStructure {
            gear: "test".to_owned(),
        };
        assert_eq!(
            invalid_structure.to_string(),
            "gear 'test' config must be an object"
        );

        let missing_config = ConfigError::MissingConfigSection {
            gear: "test".to_owned(),
        };
        assert_eq!(
            missing_config.to_string(),
            "missing 'config' section in gear 'test'"
        );
    }

    #[test]
    fn test_invalid_config_message_is_not_duplicated_by_source_chain() {
        let mut provider = MockConfigProvider::new();
        provider.gears.insert(
            "bad_config_gear".to_owned(),
            json!({
                "config": {
                    "api_key": "secret123",
                    "timeout_ms": "not_a_number",
                    "enabled": true
                }
            }),
        );
        let result: Result<TestConfig, ConfigError> =
            gear_config_required(&provider, "bad_config_gear");
        let err = result.unwrap_err();

        assert_eq!(
            err.to_string(),
            "invalid config for gear 'bad_config_gear': invalid type: string \"not_a_number\", expected u64"
        );

        assert!(std::error::Error::source(&err).is_none());
        let anyhow_err: anyhow::Error = err.into();
        assert_eq!(
            format!("{anyhow_err:#}"),
            "invalid config for gear 'bad_config_gear': invalid type: string \"not_a_number\", expected u64"
        );
    }

    #[test]
    fn test_var_expand_message_is_not_duplicated_by_source_chain() {
        let err = ConfigError::VarExpand {
            gear: "test".to_owned(),
            cause: toolkit_utils::var_expand::ExpandVarsError::Regex("boom".to_owned()),
        };

        assert_eq!(
            err.to_string(),
            "variable expansion failed for gear 'test': env expansion regex error: boom"
        );
        assert!(std::error::Error::source(&err).is_none());
    }
}
