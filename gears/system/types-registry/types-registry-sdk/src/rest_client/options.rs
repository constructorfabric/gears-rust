//! Client options a consumer sets for its Types Registry clients in
//! `gears.<consumer>.clients.consumes.types-registry.options`, and the
//! [`ConsumedClient`] impls through which `#[toolkit::consumes]` and
//! `gts_publication(...)` apply them (contract-binding ADR-0004, "SDK client
//! options").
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
//!               max_size_bytes: "32MB"
//! ```
//!
//! Every key is optional and overrides one [`CacheSettings`] default; unknown
//! keys and wrong types are boot errors. One block serves both clients
//! (platform and tenant), and each of them builds its own cache from it.
//!
//! With a [`Binding::Local`] binding the consumer gets the client already
//! registered in the process for the contract instead of building its own:
//! the co-located registry's local client, whose cache is configured on the
//! provider (`gears.types-registry.config.local_client.cache`), or a client
//! another gear registered (a remote `clients.provides` wiring, a test
//! double), configured where it is built. The block is then still validated,
//! not applied, and a warning names it.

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
use crate::ByteSize;
use crate::cache::CacheSettings;

/// The `options` block of a consumer's `types-registry` client entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct TypesRegistryClientOptions {
    /// The client cache of each resolving client.
    pub cache: CacheOptions,
}

/// `options.cache`: overrides of [`CacheSettings`], key by key. The keys, their
/// meaning and their value shapes are those of the provider's
/// `local_client.cache`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct CacheOptions {
    /// [`CacheSettings::freshness_window`], as a duration (`"10s"`); `"0s"`
    /// revalidates every snapshot read.
    #[serde(with = "toolkit_utils::humantime_serde::option")]
    pub freshness_window: Option<Duration>,
    /// [`CacheSettings::max_size_bytes`], as an integer number of bytes or a
    /// [`ByteSize`] string such as `"64MB"`.
    pub max_size_bytes: Option<ByteSize>,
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
            max_size_bytes: self
                .cache
                .max_size_bytes
                .map_or(defaults.max_size_bytes, ByteSize::bytes),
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
///
/// `WARNED` is process-wide, not per runtime: a second runtime in the same
/// process (another test of one test binary) that wires the same config path
/// logs no warning. A test that asserts the warning uses a config path no
/// other test of its binary wires locally.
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
            "the client options are valid but not applied: the consumer gets the \
             types-registry client already registered in this process, not one built \
             from these options; the co-located registry's local client is configured \
             by `gears.types-registry.config.local_client.cache`, any other registered \
             client where it is built"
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
