#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! `bss-rate-provider-sdk` — the FX rate-provider source-plugin contract.
//!
//! Defines the GTS plugin spec [`gts::RateProviderSourcePluginSpecV1`] that a
//! rate-provider *source* plugin (ECB, http-json, …) registers as a `PluginV1`
//! instance in the types-registry, and the shared utilities every rate-provider
//! plugin gear needs: exact-decimal [`conversion`], HTTP-to-domain [`error`]
//! mapping, the [`metrics`] fetch-metrics seam, a shared [`http_client`]
//! constructor, an instrumented [`fetch`] helper, the [`publication_time`]
//! guard on a feed's own `as_of`, and the shared [`publication`] pieces every
//! plugin gear's GTS publication uses.
//!
//! The `bss-rate-provider` core gear publishes the source-plugin spec
//! (`gts_publication(crates = [bss_rate_provider_sdk])`). A source plugin
//! publishes its `PluginV1` instance and binds a scoped
//! `bss_ledger_sdk::RateProviderV1` client to its GTS instance id; the core gear
//! discovers the instances, orders them by `priority`, and composes them.

// The source-plugin spec is a local declaration: `bss-rate-provider` publishes
// it (`gts_publication(crates = [bss_rate_provider_sdk])`).
toolkit_gts::declare_gts_inventory!();

pub mod conversion;
pub mod currency;
pub mod error;
pub mod fetch;
pub mod gts;
pub mod http_client;
pub mod metrics;
pub mod publication;
pub mod publication_time;

pub use gts::RateProviderSourcePluginSpecV1;
