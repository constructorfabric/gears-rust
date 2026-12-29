//! GTS Type for cluster plugin instances.
//!
//! The cluster gear's contract, kept among the platform base types for one
//! reason: that gear is a system gear, which starts before the runtime's
//! publication step and cannot publish its declarations. `types-registry` seeds
//! the types of this crate, so the specification is seeded with them.
//!
//! The registry must not link `cluster-sdk` for it instead. That crate registers
//! the `cluster` gear as a consumed dependency of its process, and every host
//! that runs the registry would then wait for a cluster it may not have.
//!
//! Use it through `cluster_sdk`, which re-exports it.

use crate::{PluginV1, gts_type_schema};

/// GTS type definition for cluster plugin instances.
///
/// A plugin that is to be discovered through the types-registry is described by
/// an instance of this type with its vendor-specific instance ID. No plugin
/// publishes one yet: a profile's backends are selected by the provider names in
/// the cluster gear's configuration.
///
/// # Instance ID Format
///
/// This type's identifier followed by the instance segment of the plugin,
/// `<vendor>.<package>.<plugin>.plugin.v1`, where `<vendor>` is the plugin
/// author's registered vendor. For the built-in standalone plugin:
///
/// ```text
/// gts.cf.toolkit.plugins.plugin.v1~cf.core.cluster.plugin.v1~cf.builtin.standalone_cluster.plugin.v1
/// ```
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.core.cluster.plugin.v1~"),
    description = "Cluster plugin specification",
    properties = "",
)]
pub struct ClusterPluginSpecV1;

#[cfg(test)]
mod tests {
    use gts::GtsSchema as _;

    use super::ClusterPluginSpecV1;

    /// Seeded by the registry with the other types of this crate.
    #[test]
    fn the_cluster_plugin_spec_is_a_base_type_of_this_crate() {
        let uri = format!("gts://{}", ClusterPluginSpecV1::TYPE_ID);
        let schemas = crate::all_inventory_type_schemas().expect("the inventory collects");
        assert!(schemas.iter().any(|schema| schema["$id"] == uri));
    }
}
