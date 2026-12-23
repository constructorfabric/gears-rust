//! Lazy client bindings: a consumer keeps a client of a contract before the
//! provider exists.
//!
//! [`ClientHub::bind`] returns a stable client that looks its target up on
//! every call, so gears can hold clients of each other whatever order they
//! initialize in. [`ClientHub::get`] is unchanged and still needs the provider.
//!
//! # From a declaration to a target
//!
//! `#[toolkit::contract]` generates the forwarding client,
//! `#[toolkit::consumes]` submits a [`BindingDemand`] and `#[toolkit::provides]`
//! a [`ProviderRegistration`]. Just before application `init` the runtime turns
//! every demand of an application gear into a plan, keyed by consumer and
//! contract. A plan alone changes nothing; the first `bind` installs its
//! handle. The plan fixes the target ([`BindingTarget`]) for good:
//!
//! - the provider gear runs here and offers the contract locally: only what
//!   that gear registers through its own hub view;
//! - the provider is elsewhere, or runs here and offers the contract over a
//!   transport only: only the consumer's own proxy from consumer wiring.
//!
//! So a local provider that is late or failed never turns into a remote call.
//! A binding that cannot be planned is refused by `bind`, with the reason: a
//! system gear on either side, a contract without a lazy client, a provider
//! gear that does not declare the contract, or two providers of one contract.
//!
//! # While the target is missing
//!
//! A call fails at once with `BINDING_PENDING`, during startup and later. An
//! `async` call within [`with_binding_deadline`] waits instead. A target bound
//! during `init` is checked by the runtime, so a missing one fails startup; a
//! first bind after `init` needs its target at once. After shutdown a call fails
//! with `BINDING_EXPIRED`.

use std::any::{TypeId, type_name};
use std::fmt;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use arc_swap::ArcSwapOption;
use futures_core::Stream;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::contract::{LazyContract, LazyErrorStream, LazyResolver};

use crate::client_hub::{BindingKey, ClientHub, ClientScope, Storage};

mod deadline;
mod discovery_wait;

use deadline::unavailable;
pub use deadline::with_binding_deadline;
use discovery_wait::DiscoveryWait;
pub(crate) use discovery_wait::provider_wait;

/// What a binding resolves on every call, in the binding's scope if it has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingTarget {
    /// What this gear of the process registered through its own hub view.
    Local(&'static str),
    /// The remote proxy registered through the consumer's own view.
    OwnProxy,
}

impl fmt::Display for BindingTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(gear) => write!(f, "in-process gear '{gear}'"),
            Self::OwnProxy => f.write_str("its own remote proxy"),
        }
    }
}

/// The target a [`LazyBinding`] last resolved and the hub revision it was read
/// at. Weak, so a cached target is not kept alive.
struct Cached<T: ?Sized> {
    revision: u64,
    target: Weak<T>,
}

/// Why a [`LazyBinding`] has no target right now.
#[derive(Clone, Copy)]
enum Missing {
    /// The target is not registered.
    Pending,
    /// The hub is gone, or the runtime shut down.
    Expired,
}

impl From<Missing> for CanonicalError {
    /// Fixed text: it can reach an API client, so it names no type or gear.
    fn from(missing: Missing) -> Self {
        match missing {
            Missing::Pending => {
                unavailable("BINDING_PENDING", "The service provider is not available")
            }
            Missing::Expired => {
                unavailable("BINDING_EXPIRED", "The service binding is no longer valid")
            }
        }
    }
}

/// The resolver behind a bound client: finds the target of one binding per
/// call.
///
/// It holds the hub and the target weakly, so gears that hold clients of each
/// other form no reference cycle. A cached target is used only while nothing
/// was registered, replaced or removed in the hub since it was looked up.
pub struct LazyBinding<T: ?Sized> {
    storage: Weak<Storage>,
    revision: Arc<AtomicU64>,
    retired: Arc<AtomicBool>,
    key: BindingKey,
    target: BindingTarget,
    cache: ArcSwapOption<Cached<T>>,
}

impl<T: ?Sized> LazyBinding<T> {
    /// The resolver of the binding `key` to `target`, with nothing cached yet.
    /// It answers `BINDING_EXPIRED` once `retired` is set or the hub is gone.
    pub(crate) fn new(
        storage: &Arc<Storage>,
        retired: &Arc<AtomicBool>,
        key: BindingKey,
        target: BindingTarget,
    ) -> Self {
        Self {
            storage: Arc::downgrade(storage),
            revision: Arc::clone(storage.revision()),
            retired: Arc::clone(retired),
            key,
            target,
            cache: ArcSwapOption::empty(),
        }
    }
}

impl<T> LazyBinding<T>
where
    T: ?Sized + Send + Sync + 'static,
{
    /// The target right now, from the cache while it is valid.
    fn current(&self) -> Result<Arc<T>, Missing> {
        if self.retired.load(Ordering::Acquire) {
            return Err(Missing::Expired);
        }
        // Takes no lock while the hub lives and did not change.
        if self.storage.strong_count() != 0
            && let Some(cached) = self.cache.load().as_deref()
            && cached.revision == self.revision.load(Ordering::Acquire)
            && let Some(target) = cached.target.upgrade()
        {
            return Ok(target);
        }
        self.look_up()
    }

    /// Ask the hub, then cache the answer unless a newer one is cached.
    fn look_up(&self) -> Result<Arc<T>, Missing> {
        let storage = self.storage.upgrade().ok_or(Missing::Expired)?;
        let (revision, target) = storage.target::<T>(&self.key, self.target);
        drop(storage);
        let target = target.ok_or(Missing::Pending)?;
        let fresh = Some(Arc::new(Cached {
            revision,
            target: Arc::downgrade(&target),
        }));
        drop(self.cache.rcu(|current| match current {
            Some(newer) if newer.revision >= revision => Some(Arc::clone(newer)),
            _ => fresh.clone(),
        }));
        Ok(target)
    }

    /// [`Self::current`], waiting for a missing target within
    /// [`with_binding_deadline`].
    // cancel-safe: dropping it drops only the subscription to hub changes.
    async fn wait(&self) -> Result<Arc<T>, Missing> {
        match self.current() {
            Err(Missing::Pending) => {}
            answer => return answer,
        }
        let Some(_waiting) = deadline::Waiting::begin() else {
            return Err(Missing::Pending);
        };
        tracing::debug!(
            consumer = self.key.consumer(),
            contract = type_name::<T>(),
            target = %self.target,
            "waiting for a client registration"
        );
        loop {
            // Subscribed before looking again, so a registration in between is
            // not missed. The hub is not kept alive across the wait.
            let mut changes = self
                .storage
                .upgrade()
                .map(|storage| storage.subscribe())
                .ok_or(Missing::Expired)?;
            match self.current() {
                Err(Missing::Pending) => {}
                answer => {
                    if answer.is_ok() {
                        // Before `_waiting` ends, so the scope never looks idle.
                        deadline::handed_off();
                    }
                    return answer;
                }
            }
            if changes.changed().await.is_err() {
                return Err(Missing::Expired);
            }
        }
    }
}

impl<T> LazyResolver<T> for LazyBinding<T>
where
    T: ?Sized + Send + Sync + 'static,
{
    type Error = CanonicalError;

    fn resolve(&self) -> Result<Arc<T>, CanonicalError> {
        let target = self.current()?;
        deadline::handed_off();
        Ok(target)
    }

    async fn resolve_async(&self) -> Result<Arc<T>, CanonicalError> {
        let target = self.wait().await?;
        deadline::handed_off();
        Ok(target)
    }

    /// Within [`with_binding_deadline`] the consumer's own proxy may wait for
    /// its provider, until this handle is retired. A call that found its
    /// provider runs on after that.
    async fn call<R, E>(&self, call: impl Future<Output = Result<R, E>> + Send) -> Result<R, E>
    where
        E: From<CanonicalError>,
    {
        let waits = self.target == BindingTarget::OwnProxy && deadline::may_wait();
        let wait = waits.then(|| DiscoveryWait::new(&self.storage, &self.retired));
        let result = discovery_wait::run(wait.clone(), call).await;
        if result.is_err() && wait.is_some_and(|wait| wait.was_ended()) {
            return Err(E::from(Missing::Expired.into()));
        }
        result
    }
}

/// The boxed stream an immediate-open streaming contract method returns.
pub type BoxedStream<T, E> = Pin<Box<dyn Stream<Item = Result<T, E>> + Send + 'static>>;

impl<T, I, E> LazyErrorStream<BoxedStream<I, E>, E> for LazyBinding<T>
where
    T: ?Sized,
    I: Send + 'static,
    E: Send + 'static,
{
    fn error_stream(err: E) -> BoxedStream<I, E> {
        Box::pin(futures_util::stream::once(std::future::ready(Err(err))))
    }
}

/// Result of an [`Installer`], named here so generated code needs no `anyhow`
/// dependency of its own.
#[doc(hidden)]
pub type InstallResult = anyhow::Result<()>;

/// Installs a contract's lazy client into the consumer's hub view, in a scope
/// if one is given, bound to the target.
#[doc(hidden)]
pub type Installer = fn(&ClientHub, Option<ClientScope>, BindingTarget) -> InstallResult;

/// The [`Installer`] of `T`. Fails through the process-wide hub, after shutdown,
/// or when the gear bound `T` in that scope to another target.
pub(crate) fn install<T>(
    hub: &ClientHub,
    scope: Option<ClientScope>,
    target: BindingTarget,
) -> InstallResult
where
    T: ?Sized + LazyContract<LazyBinding<T>>,
{
    hub.install_handle::<T>(scope, target, <T as LazyContract<LazyBinding<T>>>::lazy)
}

/// Finds the [`Installer`] of `dyn Contract` when `#[toolkit::consumes]`
/// expands. `Probe::<dyn Contract>::INSTALL` is the inherent constant when the
/// contract has a lazy client that converts [`CanonicalError`], and otherwise
/// the `None` of [`ProbeFallback`].
#[doc(hidden)]
pub struct Probe<T: ?Sized>(PhantomData<T>);

impl<T> Probe<T>
where
    T: ?Sized + LazyContract<LazyBinding<T>>,
{
    /// The installer of `T`, which has a lazy client.
    pub const INSTALL: Option<Installer> = Some(install::<T>);
}

/// See [`Probe`].
#[doc(hidden)]
pub trait ProbeFallback {
    /// `None`: the contract has no lazy client.
    const INSTALL: Option<Installer> = None;
}

impl<T: ?Sized> ProbeFallback for Probe<T> {}

/// A contract one gear consumes from another, submitted by
/// `#[toolkit::consumes]` next to its
/// [`ConsumerRegistration`](crate::discovery::ConsumerRegistration).
#[doc(hidden)]
pub struct BindingDemand {
    /// Consuming gear.
    pub owner_gear: &'static str,
    /// Providing gear.
    pub dep_gear: &'static str,
    /// `TypeId` of `dyn Contract`.
    pub contract: fn() -> TypeId,
    /// Contract trait name, for errors.
    pub name: &'static str,
    /// `None` when the contract has no lazy client.
    pub install: Option<Installer>,
}

inventory::collect!(BindingDemand);

/// A contract a gear type declares with `#[toolkit::provides]`.
#[doc(hidden)]
pub struct ProviderRegistration {
    /// `TypeId` of the gear struct.
    pub provider: fn() -> TypeId,
    /// `TypeId` of `dyn Contract`.
    pub contract: fn() -> TypeId,
    /// Key of the contract under `gears.<gear>.clients.provides`.
    pub config_key: &'static str,
    /// Whether the declared transports include `local`.
    pub local: bool,
}

inventory::collect!(ProviderRegistration);

/// `TypeId::of::<T>()` as a fn pointer for the records above.
#[doc(hidden)]
#[must_use]
pub fn type_id_of<T: ?Sized + 'static>() -> TypeId {
    TypeId::of::<T>()
}

/// Why a demand cannot be bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The consumer is a system gear.
    SystemConsumer,
    /// The provider is a system gear of this process.
    SystemProvider,
    /// The contract has no lazy client.
    NoLazyClient,
    /// The provider runs in this process, but its gear type does not declare
    /// the contract with `#[toolkit::provides]`.
    Undeclared,
}

/// The binding one consumer gets for one contract.
#[derive(Clone, Copy)]
pub(crate) struct BindingPlan {
    /// Consuming gear.
    pub(crate) owner: &'static str,
    /// Providing gear.
    pub(crate) dep: &'static str,
    /// `TypeId` of `dyn Contract`.
    pub(crate) contract: TypeId,
    /// Contract trait name, for errors.
    pub(crate) name: &'static str,
    /// The target and what installs a handle of it, or why the bind is refused.
    pub(crate) route: Result<(BindingTarget, Installer), Refusal>,
}

impl BindingPlan {
    /// Why [`ClientHub::bind`] refuses this plan.
    pub(crate) fn refused(&self, refusal: Refusal) -> String {
        let Self {
            owner, dep, name, ..
        } = self;
        match refusal {
            Refusal::SystemConsumer => format!(
                "system gear '{owner}' cannot bind `{name}` lazily: its clients are wired \
                 before its `post_init`, use `get()` there"
            ),
            Refusal::SystemProvider => format!(
                "gear '{owner}' cannot bind `{name}` lazily: system gear '{dep}' provides it \
                 before application `init`, use `get()`"
            ),
            Refusal::NoLazyClient => format!(
                "gear '{owner}' cannot bind `{name}`: the contract has no lazy client. It needs \
                 `#[toolkit::contract]`, only `Send`, `Sync` and `'static` supertraits, `&self` \
                 methods without `where` or `cfg`, results that do not borrow from the provider, \
                 parameters that do not fix its lifetime, and error types that name no lifetime \
                 of the method and implement `From<CanonicalError>`"
            ),
            Refusal::Undeclared => format!(
                "gear '{owner}' cannot bind `{name}`: gear '{dep}' runs in this process but its \
                 type does not declare the contract with `#[toolkit::provides]`"
            ),
        }
    }

    /// Why a bound plan has no target.
    pub(crate) fn missing(&self, target: BindingTarget, scope: Option<&ClientScope>) -> String {
        let Self {
            owner, dep, name, ..
        } = self;
        let scope = scope.map_or_else(String::new, |s| format!(" in scope '{}'", s.as_str()));
        match target {
            BindingTarget::Local(gear) if gear == *owner => format!(
                "gear '{owner}' binds its own `{name}`{scope} and has no local client of it: it \
                 registered none through its own hub view, or its local factory failed (see the \
                 log)"
            ),
            BindingTarget::Local(gear) => format!(
                "gear '{owner}' binds `{name}`{scope} to in-process gear '{gear}', which has \
                 not registered it through its own hub view"
            ),
            BindingTarget::OwnProxy => format!(
                "gear '{owner}' binds `{name}`{scope} from '{dep}' to its own remote proxy, \
                 which is not registered. A local registration by another gear prevents consumer \
                 wiring from creating it"
            ),
        }
    }
}

/// How a gear named by a demand runs in this process.
#[derive(Clone, Copy)]
pub(crate) enum InProcess {
    /// An application gear of this concrete type.
    Application(TypeId),
    /// A system gear, which is wired before application `init`.
    System,
}

/// One plan per demand of a gear in this process. `gear` tells how a gear runs
/// here, `transport_wired` whether a gear's config selects a transport client
/// for the `clients.provides` key.
pub(crate) fn plan(
    demands: &[&'static BindingDemand],
    providers: &[&'static ProviderRegistration],
    gear: &dyn Fn(&str) -> Option<InProcess>,
    transport_wired: &dyn Fn(&str, &str) -> bool,
) -> Vec<BindingPlan> {
    let target = |demand: &BindingDemand| {
        let provider = match gear(demand.dep_gear) {
            None => return Ok(BindingTarget::OwnProxy),
            Some(InProcess::System) => return Err(Refusal::SystemProvider),
            Some(InProcess::Application(provider)) => provider,
        };
        let declared = providers
            .iter()
            .find(|p| (p.provider)() == provider && (p.contract)() == (demand.contract)())
            .ok_or(Refusal::Undeclared)?;
        // A provider without `local` registers a client here only when its
        // config selects a transport; otherwise its consumers discover it.
        if declared.local || transport_wired(demand.dep_gear, declared.config_key) {
            Ok(BindingTarget::Local(demand.dep_gear))
        } else {
            Ok(BindingTarget::OwnProxy)
        }
    };
    demands
        .iter()
        .filter_map(|demand| {
            let route = match gear(demand.owner_gear)? {
                InProcess::System => Err(Refusal::SystemConsumer),
                InProcess::Application(_) => target(demand).and_then(|target| {
                    let install = demand.install.ok_or(Refusal::NoLazyClient)?;
                    Ok((target, install))
                }),
            };
            Some(BindingPlan {
                owner: demand.owner_gear,
                dep: demand.dep_gear,
                contract: (demand.contract)(),
                name: demand.name,
                route,
            })
        })
        .collect()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "binding_tests.rs"]
mod tests;
