//! Client options: the SDK-owned block of a consumer's client entry
//! (`gears.<owner>.clients.consumes.<dep>.options`), and the hook through which
//! `#[toolkit::consumes]` hands it to the SDK's resolving client.
//!
//! The runtime loads the block and passes it on unparsed; the SDK owns its
//! schema, defaults and validation (contract-binding ADR-0004, amendment of
//! 2026-12-13, "Client entries"). The block goes to the SDK together with the
//! binding kind:
//!
//! - [`Binding::Remote`]: the wire fn builds the consumer's own resolving
//!   client with [`ConsumedClient::build`] from the parsed options.
//! - [`Binding::Local`]: a client for the contract is already registered in
//!   the process, usually the co-located provider's local client, but also any
//!   other shared registration (`ClientHub::register`, for example a remote
//!   `clients.provides` wiring). The options are still parsed, so a mistake
//!   fails in a single-process run too, but the consumer gets that shared
//!   client. Wrapping that client per consumer
//!   (`wrap_local`, #6106) is not implemented: an SDK whose options would
//!   matter for a local binding should say so, for example with a `warn!`.
//!
//! One entry serves every contract the gear consumes from the dependency, so
//! by convention all SDK clients of one provider gear share one options
//! schema.
//!
//! [`ConsumedClient`] is implemented by every resolving client that
//! `#[toolkit::consumes]` can register: the generated `<Trait>RestResolvingClient`
//! and `<Trait>GrpcResolvingClient` implement it with no options (the block is
//! accepted and not read), and a hand-written resolving client implements it
//! with its own [`ConsumedClient::Options`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;

use crate::runtime::resolving::EndpointResolver;
use crate::wiring::ClientTuning;

/// How a consumer is bound to its provider when its client entry is wired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Binding {
    /// A client for the contract is registered in the process and shared by
    /// every gear: usually the co-located provider's local client, but any
    /// shared registration counts, also a REST client a remote
    /// `clients.provides` wiring registered. The consumer gets that client.
    Local,
    /// The consumer gets its own resolving client for a provider elsewhere.
    Remote,
}

/// The `options` block of one client entry, with the binding it is wired for
/// and the config path of the entry, as handed to
/// [`ConsumedClient::parse_options`].
#[derive(Clone, Copy, Debug)]
pub struct ClientOptions<'a> {
    value: Option<&'a serde_json::Value>,
    binding: Binding,
    config_path: &'a str,
    read: Option<&'a AtomicBool>,
}

impl<'a> ClientOptions<'a> {
    /// The block `value` (`None` when the entry has no `options`), wired for
    /// `binding`, of the entry at `config_path`
    /// (`gears.<owner>.clients.consumes.<dep>`).
    #[must_use]
    pub fn new(
        value: Option<&'a serde_json::Value>,
        binding: Binding,
        config_path: &'a str,
    ) -> Self {
        Self {
            value,
            binding,
            config_path,
            read: None,
        }
    }

    /// Set `read` when the client reads the block ([`Self::value`] or
    /// [`Self::deserialize`]). The runtime warns at boot for a non-empty block
    /// no client of the dependency read.
    #[must_use]
    pub fn with_read_flag(mut self, read: &'a AtomicBool) -> Self {
        self.read = Some(read);
        self
    }

    /// The raw block, without marking it read.
    fn raw(&self) -> Option<&'a serde_json::Value> {
        self.value.filter(|v| !v.is_null())
    }

    /// The raw block; `None` when the entry has none or sets it to `null`.
    /// Marks the block read.
    #[must_use]
    pub fn value(&self) -> Option<&'a serde_json::Value> {
        if let Some(read) = self.read {
            read.store(true, Ordering::Relaxed);
        }
        self.raw()
    }

    /// Whether the entry sets no option: no block, `null`, or an object whose
    /// values are all empty in the same sense (`{}`, `{"cache": {}}`), so it
    /// changes no default of a client whose options are all optional. A
    /// scalar or an array is not empty. Does not mark the block read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.raw().is_none_or(is_empty_value)
    }

    /// The binding the options are wired for.
    #[must_use]
    pub fn binding(&self) -> Binding {
        self.binding
    }

    /// Config path of the client entry, `gears.<owner>.clients.consumes.<dep>`;
    /// the block itself is at `<config_path>.options`.
    #[must_use]
    pub fn config_path(&self) -> &'a str {
        self.config_path
    }

    /// Deserialize the block into `T`; `T::default()` when it is absent (no
    /// block or `null`). Marks the block read.
    ///
    /// # Errors
    /// The block does not deserialize into `T` (wrong type, unknown key when
    /// `T` denies them, invalid value).
    pub fn deserialize<T: DeserializeOwned + Default>(&self) -> Result<T, ClientOptionsError> {
        match self.value() {
            None => Ok(T::default()),
            Some(value) => T::deserialize(value).map_err(ClientOptionsError::new),
        }
    }
}

/// `null`, or an object whose values are all empty.
fn is_empty_value(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Object(map) => map.values().all(is_empty_value),
        _ => false,
    }
}

/// Whether `value`, an entry's `options` block, sets no option (see
/// [`ClientOptions::is_empty`]).
#[must_use]
pub fn options_are_empty(value: &serde_json::Value) -> bool {
    is_empty_value(value)
}

/// Invalid client options. The wire fn adds the consuming gear, the dependency
/// and the config path of the block to its message.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ClientOptionsError {
    message: String,
}

impl ClientOptionsError {
    /// An error with `message` (what is wrong with which option).
    #[must_use]
    pub fn new(message: impl std::fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

/// A client `#[toolkit::consumes]` can register for a contract: parses the
/// SDK-owned options of the consumer's entry and builds the resolving client
/// from them. See the [module docs](self).
///
/// One entry serves every contract the gear consumes from the dependency, so
/// several clients may parse the same block. A client with no options of its
/// own accepts any block without reading it ([`NoClientOptions`]); validation
/// belongs to the SDK that owns a schema.
pub trait ConsumedClient: Sized {
    /// The parsed options; `()` or [`NoClientOptions`] for a client without
    /// options.
    type Options;

    /// Parse and validate `options`. Called for every binding, before the wire
    /// fn decides whether to build a client, so an invalid block is a boot
    /// error also when a co-located provider wins. Omitted options must give
    /// the client's defaults.
    ///
    /// # Errors
    /// The block is invalid for this client.
    fn parse_options(options: &ClientOptions<'_>) -> Result<Self::Options, ClientOptionsError>;

    /// Build the resolving client that discovers `from_gear` through
    /// `resolver`, with the consumer's transport `tuning` and the parsed
    /// `options`. Called only for [`Binding::Remote`].
    fn build(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: &'static str,
        tuning: ClientTuning,
        options: Self::Options,
    ) -> Self;
}

/// [`ConsumedClient::Options`] of a client without options: any block is
/// accepted and not read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoClientOptions;

impl NoClientOptions {
    /// Accept `options` without reading them.
    ///
    /// # Errors
    /// Never; the signature matches [`ConsumedClient::parse_options`].
    pub fn accept(_options: &ClientOptions<'_>) -> Result<Self, ClientOptionsError> {
        Ok(Self)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_options_tests.rs"]
mod client_options_tests;
