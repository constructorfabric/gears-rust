//! Client options: the SDK-owned block of a consumer's client entry
//! (`gears.<owner>.clients.consumes.<dep>.options`), and the hook through which
//! `#[toolkit::consumes]` hands it to the SDK's resolving client.
//!
//! The runtime loads the block and passes it on unparsed; the SDK owns its
//! schema, defaults and validation (contract-binding ADR-0004, "SDK client
//! options"). A resolving client that has options implements
//! [`ConsumedClient`]. Any other client, generated or hand-written, needs only
//! its `new(resolver, from_gear, tuning)` constructor and leaves the block
//! unread.
//!
//! The block goes to the SDK together with the binding kind:
//!
//! - [`Binding::Remote`]: the consumer gets its own resolving client, built by
//!   [`ConsumedClient::build`] from the parsed options.
//! - [`Binding::Local`]: a client for the contract is already registered in the
//!   process, usually by the co-located provider, but any shared registration
//!   counts (`ClientHub::register`, for example a remote `clients.provides`
//!   wiring). The options are still parsed, so a mistake fails in a
//!   single-process run too, but the consumer gets that shared client. An SDK
//!   whose options would matter there should say so, for example with a `warn!`.
//!
//! One entry serves every contract the gear consumes from the dependency, so
//! all SDK clients of one provider gear share one options schema.
//!
//! # Secrets
//!
//! Options are ordinary configuration, not a place for credentials. Should one
//! end up there anyway, this module does not repeat it: `Debug` output and the
//! errors of [`ClientOptions::deserialize`] name keys and types, never values.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::runtime::resolving::EndpointResolver;
use crate::wiring::ClientTuning;

mod de;

/// The unparsed `options` block of one client entry, as the runtime carries it
/// to the wire fn.
///
/// Clones share one "read" mark, so the runtime can tell after wiring whether
/// any client looked at the block.
#[derive(Clone)]
pub struct ClientOptionsBlock {
    value: Arc<Value>,
    read: Arc<AtomicBool>,
}

impl ClientOptionsBlock {
    /// The block `value`, not read yet.
    #[must_use]
    pub fn new(value: Value) -> Self {
        Self {
            value: Arc::new(value),
            read: Arc::default(),
        }
    }

    /// Whether the block sets no option: `null`, or an object whose values are
    /// all empty in the same sense (`{}`, `{"cache": {}}`). A scalar or an
    /// array is not empty. Does not mark the block read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        is_empty_value(&self.value)
    }

    /// Whether a client read the block ([`ClientOptions::value`] or
    /// [`ClientOptions::deserialize`]).
    #[must_use]
    pub fn was_read(&self) -> bool {
        self.read.load(Ordering::Relaxed)
    }

    /// Whether `other` sets the same options. Does not mark either block read.
    #[must_use]
    pub fn same_options(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

/// Without the values: see the [module docs](self#secrets).
impl fmt::Debug for ClientOptionsBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientOptionsBlock")
            .field("is_empty", &self.is_empty())
            .field("was_read", &self.was_read())
            .finish_non_exhaustive()
    }
}

fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.values().all(is_empty_value),
        _ => false,
    }
}

/// How a consumer is bound to its provider when its client entry is wired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Binding {
    /// The consumer gets the client registered in the process for every gear:
    /// usually the co-located provider's, but any shared registration counts,
    /// also a REST client a remote `clients.provides` wiring registered.
    Local,
    /// The consumer gets its own resolving client for a provider elsewhere.
    Remote,
}

/// The `options` of one client entry, with the binding they are wired for and
/// the config path of the entry, as handed to [`ConsumedClient::parse_options`].
#[derive(Clone, Copy, Debug)]
pub struct ClientOptions<'a> {
    block: Option<&'a ClientOptionsBlock>,
    binding: Binding,
    config_path: &'a str,
}

impl<'a> ClientOptions<'a> {
    /// The `block` (`None` when the entry has no `options`), wired for
    /// `binding`, of the entry at `config_path`
    /// (`gears.<owner>.clients.consumes.<dep>`).
    #[must_use]
    pub fn new(
        block: Option<&'a ClientOptionsBlock>,
        binding: Binding,
        config_path: &'a str,
    ) -> Self {
        Self {
            block,
            binding,
            config_path,
        }
    }

    /// The raw block; `None` when the entry has none or sets it to `null`.
    /// Marks the block read. An error built from it must not quote its values;
    /// [`Self::deserialize`] takes care of that.
    #[must_use]
    pub fn value(&self) -> Option<&'a Value> {
        let block = self.block?;
        block.read.store(true, Ordering::Relaxed);
        Some(block.value.as_ref()).filter(|value| !value.is_null())
    }

    /// Whether the entry sets no option: no block, or
    /// [an empty one](ClientOptionsBlock::is_empty).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.block.is_none_or(ClientOptionsBlock::is_empty)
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
    /// The block does not deserialize into `T`: a wrong type, an invalid value,
    /// an unknown key when `T` denies them. The error names the key inside the
    /// block and what was expected there. It leaves out the configured value,
    /// and so also the text of a custom error of a `Deserialize` impl, which
    /// may quote it.
    pub fn deserialize<T: DeserializeOwned + Default>(&self) -> Result<T, ClientOptionsError> {
        match self.value() {
            None => Ok(T::default()),
            Some(value) => T::deserialize(de::Options(value)).map_err(ClientOptionsError::new),
        }
    }
}

/// Invalid client options. The wire fn adds the consuming gear, the contract,
/// the dependency and the config path of the block to its message.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ClientOptionsError {
    message: String,
}

impl ClientOptionsError {
    /// An error with `message`: what is wrong with which option. It ends up in
    /// the start-up log, so it must not quote a value that may be secret.
    #[must_use]
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

/// A resolving client with SDK-specific options: parses the block of the
/// consumer's entry and builds the client from the result. See the
/// [module docs](self).
///
/// `#[toolkit::consumes]` and `gts_publication(...)` find the implementation on
/// the resolving client by themselves. The client also keeps its
/// `new(resolver, from_gear, tuning)` constructor, which must return `Self` with
/// the default options: the generated code names it for every client and calls
/// it for those without this trait. Without this trait `new` may return any
/// type that implements the contract.
///
/// One entry serves every contract the gear consumes from the dependency, so
/// several clients may parse the same block, each on its own.
pub trait ConsumedClient: Sized {
    /// The parsed and validated options.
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_options_tests.rs"]
mod client_options_tests;
