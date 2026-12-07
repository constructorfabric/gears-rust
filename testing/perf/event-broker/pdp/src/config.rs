// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! Configuration of the performance suite's policy plugin.

use serde::Deserialize;

/// How the plugin instance registers: which vendor it answers for and its
/// priority among the plugins of that vendor (lower wins).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    pub priority: i16,
}

/// The configuration a host that gives the gear none runs with: vendor
/// `eb-perf`, priority 100. The runtime reads an absent gear configuration
/// through `Default` (`toolkit::context::GearCtx::config_or_default`).
impl Default for Config {
    fn default() -> Self {
        Self {
            vendor: "eb-perf".to_owned(),
            priority: 100,
        }
    }
}
