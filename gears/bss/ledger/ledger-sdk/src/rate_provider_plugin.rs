//! GTS schema for the FX rate-provider *composite* plugin the ledger discovers.
//!
//! The ledger owns this Type Schema: `bss-ledger` publishes it
//! (`gts_publication(crates = [.., bss_ledger_sdk])`). The external
//! `bss-rate-provider` core gear publishes a `PluginV1` instance of it and binds
//! a scoped [`crate::RateProviderV1`] client to the instance id. The ledger's
//! `RateSyncJob` discovers it each tick (platform `list_instances` +
//! vendor/priority select + `get_scoped`), falling back to
//! [`crate::UnconfiguredRateProviderV1`] when none is published.

use toolkit_gts::PluginV1;
use toolkit_gts::local::gts_type_schema;

/// GTS type for the composite rate-provider plugin instance.
///
/// Instance ids look like
/// `gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~<vendor>.<segment>`.
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~"),
    description = "FX rate-provider composite plugin specification",
    properties = "",
)]
pub struct RateProviderPluginSpecV1;
