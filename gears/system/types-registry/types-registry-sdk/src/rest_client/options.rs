//! Client options a consumer sets for its Types Registry clients in
//! `gears.<consumer>.clients.consumes.types-registry.options`, and the
//! [`ConsumedClient`] impls through which `#[toolkit::consumes]` applies them
//! (contract-binding ADR-0004, "Client entries").
//!
//! ```yaml
//! gears:
//!   my-gear:
//!     clients:
//!       consumes:
//!         types-registry:
//!           timeout: "5s"            # transport tuning, read by the runtime
//!           options:                 # read here
//!             cache:
//!               freshness_window: "10s"
//!               max_entries: 2048
//! ```
//!
//! Every key is optional and overrides one [`CacheSettings`] default; unknown
//! keys and wrong types are boot errors. One block serves both clients
//! (platform and tenant), and each of them builds its own cache from it.
//!
//! With a co-located registry the consumer gets the registry's shared local
//! client, whose cache is configured on the provider
//! (`gears.types-registry.config.local_client.cache`). The block is then
//! still validated, not applied, and a warning names it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use toolkit_contract::runtime::client_options::{
    Binding, ClientOptions, ClientOptionsError, ConsumedClient,
};
use toolkit_contract::runtime::resolving::EndpointResolver;
use toolkit_contract::wiring::ClientTuning;

use super::resolving::{
    PlatformTypesRegistryApiRestResolvingClient, TypesRegistryApiRestResolvingClient,
};
use crate::cache::CacheSettings;

/// The `options` block of a consumer's `types-registry` client entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TypesRegistryClientOptions {
    /// The client cache of each resolving client.
    pub cache: CacheOptions,
}

/// `options.cache`: overrides of [`CacheSettings`], key by key. The keys and
/// their meaning are those of the provider's `local_client.cache`, except that
/// `max_size_bytes` is a plain integer byte count here, not a size string
/// such as `"64MB"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CacheOptions {
    /// [`CacheSettings::freshness_window`], as a duration (`"10s"`); `"0s"`
    /// revalidates every snapshot read.
    #[serde(with = "toolkit_utils::humantime_serde::option")]
    pub freshness_window: Option<Duration>,
    /// [`CacheSettings::max_size_bytes`], as an integer number of bytes.
    pub max_size_bytes: Option<usize>,
    /// [`CacheSettings::max_entries`]; zero disables snapshot retention.
    pub max_entries: Option<usize>,
    /// [`CacheSettings::max_identity_entries`].
    pub max_identity_entries: Option<usize>,
}

impl TypesRegistryClientOptions {
    /// The cache settings: [`CacheSettings::default`] with the set keys
    /// applied.
    #[must_use]
    pub fn cache_settings(&self) -> CacheSettings {
        let defaults = CacheSettings::default();
        CacheSettings {
            freshness_window: self
                .cache
                .freshness_window
                .unwrap_or(defaults.freshness_window),
            max_size_bytes: self.cache.max_size_bytes.unwrap_or(defaults.max_size_bytes),
            max_entries: self.cache.max_entries.unwrap_or(defaults.max_entries),
            max_identity_entries: self
                .cache
                .max_identity_entries
                .unwrap_or(defaults.max_identity_entries),
        }
    }

    /// Parse the block of a client entry; the defaults when it is absent.
    ///
    /// # Errors
    /// An unknown key or a value of the wrong type.
    pub fn parse(options: &ClientOptions<'_>) -> Result<Self, ClientOptionsError> {
        options.deserialize::<Self>()
    }
}

/// The cache settings of `options`, warning when a local binding leaves a
/// non-empty block unapplied: once per entry and process, although both
/// clients parse the block.
fn cache_settings(options: &ClientOptions<'_>) -> Result<CacheSettings, ClientOptionsError> {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let parsed = TypesRegistryClientOptions::parse(options)?;
    if options.binding() == Binding::Local
        && !options.is_empty()
        && WARNED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(options.config_path().to_owned())
    {
        tracing::warn!(
            path = %format_args!("{}.options", options.config_path()),
            "types-registry is co-located: the client options are valid but not applied; \
             its local client's cache is configured by \
             `gears.types-registry.config.local_client.cache`"
        );
    }
    Ok(parsed.cache_settings())
}

impl ConsumedClient for PlatformTypesRegistryApiRestResolvingClient {
    type Options = CacheSettings;

    fn parse_options(options: &ClientOptions<'_>) -> Result<CacheSettings, ClientOptionsError> {
        cache_settings(options)
    }

    fn build(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: &'static str,
        tuning: ClientTuning,
        options: CacheSettings,
    ) -> Self {
        Self::with_cache_settings(resolver, from_gear, tuning, options)
    }
}

impl ConsumedClient for TypesRegistryApiRestResolvingClient {
    type Options = CacheSettings;

    fn parse_options(options: &ClientOptions<'_>) -> Result<CacheSettings, ClientOptionsError> {
        cache_settings(options)
    }

    fn build(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: &'static str,
        tuning: ClientTuning,
        options: CacheSettings,
    ) -> Self {
        Self::with_cache_settings(resolver, from_gear, tuning, options)
    }
}

#[cfg(test)]
#[path = "options_tests.rs"]
mod options_tests;
