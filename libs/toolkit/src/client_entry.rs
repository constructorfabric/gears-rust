//! Support for the wire fns `#[toolkit::consumes]` and `gts_publication(...)`
//! generate: the client options of the consumer's `clients.consumes.<dep>`
//! entry (contract-binding ADR-0004, "SDK client options"). Used through
//! [`crate::discovery`]; not part of the stable API.

use std::marker::PhantomData;
use std::sync::Arc;

use toolkit_contract::runtime::client_options::{
    Binding, ClientOptions, ClientOptionsBlock, ClientOptionsError, ConsumedClient,
};
use toolkit_contract::runtime::resolving::EndpointResolver;
use toolkit_contract::wiring::ClientTuning;

use crate::client_hub::ClientHub;

/// The client entry one wire fn wires `contract` for.
pub struct ClientEntry {
    owner: &'static str,
    dep: &'static str,
    contract: &'static str,
    config_path: String,
    options: Option<ClientOptionsBlock>,
}

impl ClientEntry {
    /// The entry, with the options `hub` carries for this wiring.
    #[must_use]
    pub fn new(
        hub: &ClientHub,
        owner: &'static str,
        dep: &'static str,
        contract: &'static str,
    ) -> Self {
        Self {
            owner,
            dep,
            contract,
            config_path: format!("gears.{owner}.clients.consumes.{dep}"),
            options: hub.client_options().cloned(),
        }
    }

    /// The options, bound as `hub` would serve `C`: [`Binding::Local`] when a
    /// shared client is registered.
    #[must_use]
    pub fn options<C: ?Sized + Send + Sync + 'static>(&self, hub: &ClientHub) -> ClientOptions<'_> {
        let binding = if hub.try_get_local::<C>().is_some() {
            Binding::Local
        } else {
            Binding::Remote
        };
        ClientOptions::new(self.options.as_ref(), binding, &self.config_path)
    }

    /// The boot error for options the SDK refused.
    #[must_use]
    pub fn invalid(&self, error: &ClientOptionsError) -> anyhow::Error {
        anyhow::anyhow!(
            "gear `{}` wires `{}` from `{}`: invalid client options at `{}.options`: {error}",
            self.owner,
            self.contract,
            self.dep,
            self.config_path,
        )
    }

    /// The wire fn reuses the proxy for `C` instead of building one. Say so
    /// when this entry's non-empty options do nothing for it:
    ///
    /// - In a hub without an owning gear the proxy is process-wide and was
    ///   built from the first consumer's options.
    /// - In a gear's view a publication reuses the gear's own consumed client,
    ///   which can be one without options. Validating the options marked them
    ///   read, so the runtime does not report them. Options nobody read are
    ///   left to the runtime.
    pub fn reuses_proxy<C: ?Sized + 'static>(&self, hub: &ClientHub) {
        let Some(options) = self.options.as_ref().filter(|o| !o.is_empty()) else {
            return;
        };
        if hub.owner().is_none() {
            tracing::warn!(
                gear = self.owner,
                contract = self.contract,
                dep = self.dep,
                path = %format_args!("{}.options", self.config_path),
                "the client options are ignored: the process-wide client for this contract \
                 was already built from another consumer's options"
            );
        } else if options.was_read() && !hub.proxy_read_options::<C>(options) {
            tracing::warn!(
                gear = self.owner,
                contract = self.contract,
                dep = self.dep,
                path = %format_args!("{}.options", self.config_path),
                "the client options are valid but not applied to the publication: it reuses \
                 the client the gear consumes this contract with, which was built without them"
            );
        }
    }
}

/// Calls `T`'s [`ConsumedClient`] when it implements the trait, else
/// [`PlainClient`]. An inherent function wins over a trait's, and exists only
/// where its bound holds, so `ClientProbe::<T>::build` with a concrete `T` and
/// [`PlainClient`] in scope picks the right one at compile time.
pub struct ClientProbe<T>(PhantomData<T>);

impl<T: ConsumedClient> ClientProbe<T> {
    /// [`ConsumedClient::parse_options`].
    ///
    /// # Errors
    /// The options are invalid for `T`.
    pub fn parse_options(options: &ClientOptions<'_>) -> Result<T::Options, ClientOptionsError> {
        T::parse_options(options)
    }

    /// [`ConsumedClient::build`].
    pub fn build(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: &'static str,
        tuning: ClientTuning,
        options: T::Options,
        _new: impl FnOnce(Arc<dyn EndpointResolver>, &'static str, ClientTuning) -> T,
    ) -> T {
        T::build(resolver, from_gear, tuning, options)
    }
}

/// A resolving client without options of its own: the block stays unread and
/// `new` builds the client.
pub trait PlainClient {
    /// Leave the options unread.
    ///
    /// # Errors
    /// Never; the signature is that of [`ConsumedClient::parse_options`].
    fn parse_options(_options: &ClientOptions<'_>) -> Result<NoOptions, ClientOptionsError> {
        Ok(NoOptions)
    }

    /// `new(resolver, from_gear, tuning)`. A hand-written `new` may return
    /// another type than its own, such as a wrapper or an `impl Contract`.
    fn build<R>(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: &'static str,
        tuning: ClientTuning,
        _options: NoOptions,
        new: impl FnOnce(Arc<dyn EndpointResolver>, &'static str, ClientTuning) -> R,
    ) -> R {
        new(resolver, from_gear, tuning)
    }
}

impl<T> PlainClient for ClientProbe<T> {}

/// The parsed options of a [`PlainClient`].
pub struct NoOptions;
