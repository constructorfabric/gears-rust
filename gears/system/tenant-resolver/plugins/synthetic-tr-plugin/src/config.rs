//! Configuration for the synthetic tenant resolver plugin.

use anyhow::ensure;
use serde::Deserialize;
use uuid::Uuid;

/// Plugin configuration.
///
/// `root_id` has no default: a tree nobody asked for must not appear.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticTrPluginConfig {
    /// Vendor name for GTS instance registration.
    #[serde(default = "default_vendor")]
    pub vendor: String,

    /// Plugin priority (lower = higher priority). Without it the plugin has
    /// the last priority there is, so a plugin of its vendor with a lower
    /// number is chosen before it. A plugin that is set to the last
    /// priority too ties with it, and the first listed wins a tie.
    #[serde(default = "default_priority")]
    pub priority: i16,

    /// The id of the root tenant.
    pub root_id: Uuid,

    /// The number of child tenants. Child `n` (from 1) has the id
    /// `root_id + n`, where the id is read as a 128-bit number.
    #[serde(default)]
    pub tenants: u64,

    /// The first children that belong to a partner: a tenant between the root
    /// and them, with the id `root_id + tenants + 1`. `0` means no partner.
    ///
    /// A user of the partner reaches exactly this number of tenants, also
    /// when the tree has millions of them.
    #[serde(default)]
    pub partner_tenants: u64,
}

fn default_vendor() -> String {
    "constructorfabric".to_owned()
}

/// The last priority. The plugins for production have 100 by default, and
/// the first listed wins a tie: with the same default, the order of a list
/// would decide whether this plugin, with tenants that nobody listed,
/// is the one in use.
const fn default_priority() -> i16 {
    i16::MAX
}

impl SyntheticTrPluginConfig {
    /// Checks that every id exists as a number, and that the partner has no
    /// more tenants than the tree.
    ///
    /// # Errors
    ///
    /// When the last id does not fit into 128 bits, or `partner_tenants` is
    /// more than `tenants`.
    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.partner_tenants <= self.tenants,
            "synthetic-tr-plugin: partner_tenants {} is more than tenants {}",
            self.partner_tenants,
            self.tenants,
        );
        let last = u128::from(self.tenants) + u128::from(self.partner_tenants > 0);
        ensure!(
            self.root_id.as_u128().checked_add(last).is_some(),
            "synthetic-tr-plugin: root_id {} leaves no room for {} tenants",
            self.root_id,
            self.tenants,
        );
        Ok(())
    }
}

/// The GTS publication's view of [`SyntheticTrPluginConfig`]: the instance's
/// vendor and priority, with the same defaults. The manifest is built from
/// it, so a process that only publishes needs no `root_id`.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct SyntheticTrPluginInstanceProbe {
    pub vendor: String,
    pub priority: i16,
}

impl Default for SyntheticTrPluginInstanceProbe {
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
