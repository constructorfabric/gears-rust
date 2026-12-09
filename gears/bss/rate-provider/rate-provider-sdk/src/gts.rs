//! GTS schema for FX rate-provider *source* plugins.
//!
//! The core `bss-rate-provider` gear owns and publishes this type. Each source
//! plugin (ECB, http-json, …) publishes a `PluginV1` instance of it; the core
//! gear discovers them by listing instances of this type and orders them by
//! `priority` (lower = tried first) to build the fallback composite.

use toolkit_gts::PluginV1;
use toolkit_gts::local::gts_type_schema;

/// GTS type for a rate-provider source-plugin instance.
///
/// Instance ids look like
/// `gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~<vendor>.<segment>`.
#[derive(Default)]
#[gts_type_schema(
    dir_path = "schemas",
    base = PluginV1,
    type_id = gts_id!("cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~"),
    description = "FX rate-provider source plugin specification",
    properties = "",
)]
pub struct RateProviderSourcePluginSpecV1;
