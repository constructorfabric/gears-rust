//! Shared pieces of a rate-provider plugin gear's GTS publication — the source
//! plugins (`RateProviderSourcePluginSpecV1`) and the core composite gear
//! (`bss_ledger_sdk::RateProviderPluginSpecV1`) all publish a `PluginV1`
//! instance and bind a scoped `RateProviderV1` client the same way.
//!
//! The calling gear publishes: it declares
//! `gts_publication(entities = Self::plugin_instance)`, whose function builds
//! the instance with [`plugin_instance`] after [`config_gate`] decided whether
//! the gear is configured at all; the runtime admits it under the gear's own
//! publisher before `init`, which binds its client to the admitted manifest
//! (`toolkit::plugins::bind_plugin_instances`). Nothing here calls the
//! registry.

use gts::GtsId;
use toolkit::config::ConfigError;
use toolkit::gts::PluginV1;

/// The bss config gate shared by every rate-provider gear: a gear absent from
/// the `gears:` block is inert (`None` — no instance, no client); present with
/// no `config` section uses the defaults; anything else that fails to load
/// aborts, naming `gear`.
///
/// Apply it alike in the gear's `entities` function and in its `init`, so the
/// published instance and the bound client follow one decision.
///
/// # Errors
/// The config is present but does not load.
pub fn config_gate<T: Default>(
    gear: &str,
    loaded: Result<T, ConfigError>,
) -> anyhow::Result<Option<T>> {
    match loaded {
        Ok(cfg) => Ok(Some(cfg)),
        Err(ConfigError::MissingConfigSection { .. }) => Ok(Some(T::default())),
        Err(ConfigError::GearNotFound { .. }) => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!("{gear}: invalid config"))),
    }
}

/// The `PluginV1<Spec>` instance document a rate-provider gear publishes: its
/// id under `Spec` (the `instance_segment` appended) and its body carrying
/// `vendor` and `priority`.
///
/// # Errors
/// A malformed `instance_segment`, or an id that does not parse as a GTS id.
pub fn plugin_instance<Spec>(
    instance_segment: &str,
    vendor: impl Into<String>,
    priority: i16,
) -> anyhow::Result<(GtsId, serde_json::Value)>
where
    Spec: gts::GtsSchema + gts::GtsSerialize + Default,
{
    let (id, document) = PluginV1::<Spec>::build_registration(instance_segment, vendor, priority)?;
    Ok((GtsId::try_new(id.as_ref())?, document))
}

/// Test helper: assert a `PluginV1<Spec>` built for `instance_segment` parses
/// as a valid GTS id. Shared by every rate-provider plugin gear's
/// `gts_id_tests` module.
///
/// # Panics
/// Panics if the instance cannot be built — intended for use inside `#[test]`
/// functions only.
#[allow(
    clippy::expect_used,
    reason = "test-only helper: panicking here is exactly a failed assertion in the caller's #[test] fn"
)]
pub fn assert_registration_builds_valid_gts_id<Spec>(
    instance_segment: &str,
    vendor: &str,
    priority: i16,
) where
    Spec: gts::GtsSchema + gts::GtsSerialize + Default,
{
    let (id, document) = plugin_instance::<Spec>(instance_segment, vendor, priority)
        .expect("plugin_instance should succeed for a well-formed instance segment");
    assert_eq!(
        document["id"].as_str(),
        Some(id.id()),
        "instance document carries another id"
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "publication_tests.rs"]
mod tests;
