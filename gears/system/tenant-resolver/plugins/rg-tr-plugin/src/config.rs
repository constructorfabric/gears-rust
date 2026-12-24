//! Configuration for the RG tenant resolver plugin.

use resource_group_sdk::{GROUP_TYPE_ID, TENANT_GROUP_TYPE_ID};
use serde::Deserialize;
use toolkit::api::odata::MAX_FILTER_LEN;
use types_registry_sdk::GtsTypeId;

use crate::domain::service::ids_per_list_request;

/// Plugin configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RgTrPluginConfig {
    /// Vendor name for GTS instance registration.
    pub vendor: String,

    /// Plugin priority (lower = higher priority).
    pub priority: i16,

    /// Exact RG type paths whose groups are treated as tenants (matched with
    /// `type in (...)`). Defaults to `[TENANT_GROUP_TYPE_ID]`.
    ///
    /// Unlike resource-group's `tenant_type_paths` (prefixes), these are
    /// concrete types: list every tenant type the deployment registers. A type
    /// RG does not know matches no group and reports no error, so a typo
    /// silently hides the tenants of that type.
    pub tenant_types: Vec<String>,
}

impl Default for RgTrPluginConfig {
    fn default() -> Self {
        Self {
            vendor: "constructorfabric".to_owned(),
            priority: 50,
            tenant_types: vec![TENANT_GROUP_TYPE_ID.to_owned()],
        }
    }
}

impl RgTrPluginConfig {
    /// Reject an empty `tenant_types` list, malformed entries, instance IDs
    /// (no trailing `~`), and a list too long for RG's `$filter` limit.
    ///
    /// Entries must be canonical (trimmed, lowercase) RG type paths: RG
    /// matches `type` filter values against stored type codes verbatim, so a
    /// malformed entry would match nothing and hide tenants without an error.
    ///
    /// # Errors
    ///
    /// Returns an error describing the first invalid entry.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.tenant_types.is_empty() {
            anyhow::bail!("rg-tr-plugin: tenant_types must not be empty");
        }
        for t in &self.tenant_types {
            let id = GtsTypeId::try_new(t).map_err(|e| {
                anyhow::anyhow!("rg-tr-plugin: invalid tenant_types entry '{t}': {e}")
            })?;
            anyhow::ensure!(
                id.as_ref().starts_with(GROUP_TYPE_ID),
                "rg-tr-plugin: tenant_types entry '{t}' must start with '{GROUP_TYPE_ID}'"
            );
        }
        // Every lookup sends the whole list in its `$filter`.
        anyhow::ensure!(
            ids_per_list_request(&self.tenant_types).is_some(),
            "rg-tr-plugin: the {} tenant_types entries do not fit in a $filter of at most \
             {MAX_FILTER_LEN} bytes; list fewer types",
            self.tenant_types.len()
        );
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        RgTrPluginConfig::default().validate().unwrap();
    }

    #[test]
    fn empty_list_is_rejected() {
        let cfg = RgTrPluginConfig {
            tenant_types: Vec::new(),
            ..RgTrPluginConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn instance_id_is_rejected() {
        // A well-formed GTS instance ID, not a type path (no trailing `~`).
        let cfg = RgTrPluginConfig {
            tenant_types: vec![format!("{GROUP_TYPE_ID}acme.core._.tenant.v1")],
            ..RgTrPluginConfig::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains(&cfg.tenant_types[0]), "{err}");
    }

    #[test]
    fn non_canonical_entry_is_rejected() {
        for t in [
            format!(" {TENANT_GROUP_TYPE_ID}"),
            TENANT_GROUP_TYPE_ID.to_uppercase(),
            String::new(),
            "not-a-gts-type".to_owned(),
            format!("{GROUP_TYPE_ID}not-a-gts-type"),
            // Valid GTS id, but outside the RG type namespace.
            toolkit_gts::gts_id!("acme.core._.tenant.v1~").to_owned(),
        ] {
            let cfg = RgTrPluginConfig {
                tenant_types: vec![t.clone()],
                ..RgTrPluginConfig::default()
            };
            assert!(cfg.validate().is_err(), "{t:?} must be rejected");
        }
    }

    #[test]
    fn type_list_over_the_filter_limit_is_rejected() {
        let with = |count: usize| RgTrPluginConfig {
            tenant_types: vec![TENANT_GROUP_TYPE_ID.to_owned(); count],
            ..RgTrPluginConfig::default()
        };
        with(100).validate().unwrap();

        let cfg = with(MAX_FILTER_LEN.div_euclid(TENANT_GROUP_TYPE_ID.len()));
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("do not fit"), "{err}");
    }
}
