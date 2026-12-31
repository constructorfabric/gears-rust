//! Minimalistic, type-safe `ClientHub`.
//!
//! Design goals:
//! - Providers register an implementation once (local or remote).
//! - Consumers fetch by *interface type* (trait object): `get::<dyn my::Api>()`.
//! - For plugin-like scenarios, multiple implementations of the same interface can coexist
//!   under different scopes (e.g. selected by GTS instance ID).
//! - Remote proxies wired by `#[toolkit::consumes]` belong to the consuming gear: each gear
//!   reads the hub through its own view ([`ClientHub::for_gear`]) and gets its own proxy.
//! - A provider whose clients go over a configured transport still calls its own
//!   implementation: one registration carries both ([`ClientHub::register_with_local`]).
//! - [`ClientHub::bind`] returns a client that finds its provider on each call, so a
//!   consumer can keep it before the provider exists (see [`crate::binding`]). Every other
//!   lookup, `len()` and `is_empty()` ignore these handles.
//!
//! Implementation details:
//! - Key = type name. We use `type_name::<T>()`, which works for `T = dyn Trait`.
//! - Value = `Arc<T>` stored as `Box<dyn Any + Send + Sync>` (downcast on read).
//! - Sync hot path: `get()` is non-async; no hidden per-entry cells or lazy slots.
//!
//! Notes:
//! - Re-registering overwrites the previous value atomically; existing Arcs held by consumers remain valid.
//! - For testing, just register a mock under the same trait type. For a consumer that calls
//!   `bind`, install the handle first ([`ClientHub::install_binding`]).

use parking_lot::RwLock;
use std::{
    any::{Any, TypeId, type_name},
    collections::{HashMap, hash_map::Entry},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::watch;
use toolkit_contract::contract::LazyContract;

use crate::binding::{BindingPlan, BindingTarget, Installer, LazyBinding};

/// Stable type key for trait objects — uses fully-qualified `type_name::<T>()`.
#[derive(Clone, Eq, PartialEq, Hash)]
pub struct TypeKey(&'static str);

impl TypeKey {
    #[inline]
    fn of<T: ?Sized + 'static>() -> Self {
        TypeKey(std::any::type_name::<T>())
    }
}

impl fmt::Debug for TypeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A scope for resolving multiple implementations of the same interface type.
///
/// This is intentionally opaque: the scope semantics are defined by the caller.
/// One common scope is a full GTS entity/instance ID.
#[derive(Clone, Eq, PartialEq, Hash)]
pub struct ClientScope(Arc<str>);

impl ClientScope {
    /// Create a new scope from an arbitrary string.
    #[inline]
    #[must_use]
    pub fn new(scope: impl Into<Arc<str>>) -> Self {
        Self(scope.into())
    }

    /// Create a scope derived from a GTS identifier.
    ///
    /// Internally we prefix the scope to avoid accidental collisions with other scope kinds.
    #[must_use]
    pub fn gts_id(gts_id: &str) -> Self {
        let mut s = String::with_capacity("gts:".len() + gts_id.len());
        s.push_str("gts:");
        s.push_str(gts_id);
        Self(Arc::<str>::from(s))
    }

    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ClientScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Eq, PartialEq, Hash)]
struct ScopedKey {
    type_key: TypeKey,
    scope: ClientScope,
}

impl fmt::Debug for ScopedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScopedKey")
            .field("type_key", &self.type_key)
            .field("scope", &self.scope)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientHubError {
    #[error("client not found: type={type_key:?}")]
    NotFound { type_key: TypeKey },

    #[error("type mismatch in hub for type={type_key:?}")]
    TypeMismatch { type_key: TypeKey },

    #[error("scoped client not found: type={type_key:?} scope={scope:?}")]
    ScopedNotFound {
        type_key: TypeKey,
        scope: ClientScope,
    },

    #[error("type mismatch in hub for type={type_key:?} scope={scope:?}")]
    ScopedTypeMismatch {
        type_key: TypeKey,
        scope: ClientScope,
    },
}

type Boxed = Box<dyn Any + Send + Sync>;

/// A local or scoped registration and the gear whose view made it (`None` for
/// the process-wide hub). One entry, so all of it is replaced together.
struct Registration {
    owner: Option<Arc<str>>,
    client: Boxed,
    own: OwnClient,
}

/// What the registering gear itself gets.
enum OwnClient {
    /// The same client as every other view.
    Same,
    /// Its implementation; the others use a transport client.
    Local(Boxed),
    /// Its implementation could not be built. It does not get the transport
    /// client instead: that would call this process over the network.
    Unavailable,
}

impl OwnClient {
    fn new<T>(local: anyhow::Result<Arc<T>>) -> Self
    where
        T: ?Sized + Send + Sync + 'static,
    {
        match local {
            Ok(local) => Self::Local(Box::new(local)),
            Err(error) => {
                tracing::warn!(
                    contract = type_name::<T>(),
                    %error,
                    "the provider's local client could not be built: its own calls of the \
                     contract are unavailable, other gears use the configured transport"
                );
                Self::Unavailable
            }
        }
    }
}

impl Registration {
    /// The client for a view owned by `caller`.
    fn client_for(&self, caller: Option<&str>) -> Option<&Boxed> {
        if caller.is_some() && self.owner.as_deref() == caller {
            match &self.own {
                OwnClient::Same => {}
                OwnClient::Local(local) => return Some(local),
                OwnClient::Unavailable => return None,
            }
        }
        Some(&self.client)
    }
}

/// Internal map type for the client hub.
type ClientMap = HashMap<TypeKey, Registration>;

/// Internal map type for the scoped client hub.
type ScopedClientMap = HashMap<ScopedKey, Registration>;

/// Key of what belongs to one consumer: the contract, the consuming gear
/// (`None` for the process-wide hub) and an optional scope. Keys the remote
/// proxies and the binding handles.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub(crate) struct BindingKey {
    contract: TypeId,
    consumer: Option<Arc<str>>,
    scope: Option<ClientScope>,
}

impl BindingKey {
    fn of<T: ?Sized + 'static>(consumer: Option<Arc<str>>, scope: Option<ClientScope>) -> Self {
        Self {
            contract: TypeId::of::<T>(),
            consumer,
            scope,
        }
    }

    /// The consuming gear, or `None` for the process-wide hub.
    pub(crate) fn consumer(&self) -> Option<&str> {
        self.consumer.as_deref()
    }
}

/// The handles [`ClientHub::bind`] returned.
#[derive(Default)]
struct Handles {
    /// Set when these handles are retired. Shared with each of them.
    retired: Arc<AtomicBool>,
    entries: HashMap<BindingKey, Handle>,
}

struct Handle {
    target: BindingTarget,
    client: Boxed,
}

/// How far the runtime is, for a first bind.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    /// Nothing planned yet: before application `init`, or no runtime.
    #[default]
    Unplanned,
    /// Application `init`: a target may still be missing.
    Init,
    Running,
    Stopped,
}

#[derive(Default)]
struct Plans {
    phase: Phase,
    /// By consumer gear and contract. Plans of one contract from different
    /// providers are kept, to refuse the bind.
    entries: HashMap<(&'static str, TypeId), Vec<BindingPlan>>,
    /// First binds made during `init`; the runtime checks their targets.
    bound: Vec<BoundInInit>,
}

#[derive(Clone)]
struct BoundInInit {
    key: BindingKey,
    plan: BindingPlan,
    /// As planned; see [`Storage::effective_target`].
    target: BindingTarget,
    has_target: fn(&Storage, &BindingKey, BindingTarget) -> bool,
}

/// When the runtime checks the targets bound during application `init`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingCheck {
    /// After `init`: what gears register themselves.
    Registered,
    /// After consumer wiring: the unscoped proxies it creates.
    Wired,
}

/// A binding made during `init` without a target.
pub(crate) struct MissingTarget {
    /// The gear at fault.
    pub(crate) gear: &'static str,
    /// What is missing and why, for the startup error.
    pub(crate) detail: String,
}

/// A consumer-wiring proxy and the options read while wiring it. One entry, so
/// both are replaced together.
struct Proxy {
    client: Boxed,
    /// `None` when the wiring read no options or only empty ones.
    options: Option<crate::discovery::ClientOptionsBlock>,
}

/// Registrations shared by every view of one hub.
#[derive(Default)]
pub(crate) struct Storage {
    map: RwLock<ClientMap>,
    scoped_map: RwLock<ScopedClientMap>,
    /// Discovery-resolving proxies registered by consumer wiring, kept apart
    /// from `map` so a proxy is never mistaken for an in-process impl.
    ///
    /// Keyed by consumer because each consumer wires the contract with its own
    /// `clients.consumes.<dep>` settings (endpoint, timeout, retry, TLS). One
    /// proxy per contract would hand every consumer the settings of whichever
    /// wired first.
    proxies: RwLock<HashMap<BindingKey, Proxy>>,
    handles: RwLock<Handles>,
    plans: RwLock<Plans>,
    /// Bumped under the write lock of `map`, `scoped_map` or `proxies` on each
    /// change, so a target read under a read lock is current while the
    /// revision read with it is.
    revision: Arc<AtomicU64>,
    /// Signalled after each bump. Dropping the storage ends every wait.
    changes: watch::Sender<()>,
}

impl Storage {
    /// Change one of the client maps, then invalidate the cached targets and
    /// wake the waiting calls. What `change` takes out is returned: a client
    /// may run any drop code, so it must not be dropped under the lock.
    fn update<M, R>(&self, map: &RwLock<M>, change: impl FnOnce(&mut M) -> R) -> R {
        let out = {
            let mut map = map.write();
            let out = change(&mut map);
            self.revision.fetch_add(1, Ordering::Release);
            out
        };
        self.changes.send_replace(());
        out
    }

    /// Counts the changes of the client maps. A target cached at an older value
    /// has to be looked up again.
    pub(crate) fn revision(&self) -> &Arc<AtomicU64> {
        &self.revision
    }

    /// Sees every later change, and an error once the storage is dropped.
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// `target` of the binding `key`, with the revision it was read at.
    ///
    /// A local target is only what that gear registered through its own view,
    /// in the binding's scope if it has one. An own proxy is only the one under
    /// exactly `key`.
    pub(crate) fn target<T>(&self, key: &BindingKey, target: BindingTarget) -> (u64, Option<Arc<T>>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let cast = |client: &Boxed| client.downcast_ref::<Arc<T>>().cloned();
        let from = |entry: &Registration, gear: &str| {
            if entry.owner.as_deref() != Some(gear) {
                return None;
            }
            entry.client_for(key.consumer()).and_then(cast)
        };
        let type_key = TypeKey::of::<T>();
        match (target, &key.scope) {
            (BindingTarget::Local(gear), None) => {
                let map = self.map.read();
                let revision = self.revision.load(Ordering::Acquire);
                (revision, map.get(&type_key).and_then(|e| from(e, gear)))
            }
            (BindingTarget::Local(gear), Some(scope)) => {
                let scoped = ScopedKey {
                    type_key,
                    scope: scope.clone(),
                };
                let map = self.scoped_map.read();
                let revision = self.revision.load(Ordering::Acquire);
                (revision, map.get(&scoped).and_then(|e| from(e, gear)))
            }
            (BindingTarget::OwnProxy, _) => {
                let proxies = self.proxies.read();
                let revision = self.revision.load(Ordering::Acquire);
                (revision, proxies.get(key).and_then(|p| cast(&p.client)))
            }
        }
    }

    fn has_target<T>(&self, key: &BindingKey, target: BindingTarget) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.target::<T>(key, target).1.is_some()
    }

    /// The target of a binding planned to `planned`: an explicit scoped client
    /// of the consumer takes its place. Final only under the lock of `handles`.
    fn effective_target(&self, key: &BindingKey, planned: BindingTarget) -> BindingTarget {
        if key.scope.is_some() && self.proxies.read().contains_key(key) {
            BindingTarget::OwnProxy
        } else {
            planned
        }
    }

    fn handle<T>(&self, key: &BindingKey) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let handles = self.handles.read();
        let handle = handles.entries.get(key)?;
        handle.client.downcast_ref::<Arc<T>>().cloned()
    }
}

/// Type-safe registry of clients keyed by interface type.
///
/// A hub is shared storage plus an optional owner gear. [`Self::for_gear`]
/// returns a view of the same storage owned by a gear; `GearCtx::client_hub`
/// hands each gear its own view. Plain and scoped registrations are shared by
/// all views. Remote proxies and bindings made through a view belong to its owner.
#[derive(Default)]
pub struct ClientHub {
    storage: Arc<Storage>,
    owner: Option<Arc<str>>,
    /// The `options` of the client entry being wired; set only on the view a
    /// wire fn gets.
    client_options: Option<crate::discovery::ClientOptionsBlock>,
}

impl ClientHub {
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A view of this hub's storage owned by `gear`.
    ///
    /// Local and scoped registrations are shared with every other view. A
    /// remote proxy registered through the view is seen only by this view and
    /// does not replace another gear's proxy for the same contract.
    #[must_use]
    pub fn for_gear(&self, gear: impl Into<Arc<str>>) -> Arc<Self> {
        Arc::new(Self {
            storage: Arc::clone(&self.storage),
            owner: Some(gear.into()),
            client_options: None,
        })
    }

    /// This view, same storage and owner, for wiring one client entry whose
    /// `options` are `options`. The runtime passes it to the entry's wire fn;
    /// not part of the stable API.
    #[doc(hidden)]
    #[must_use]
    pub fn with_client_options(
        &self,
        options: Option<crate::discovery::ClientOptionsBlock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            storage: Arc::clone(&self.storage),
            owner: self.owner.clone(),
            client_options: options,
        })
    }

    /// The `options` of the client entry being wired; `None` outside wiring or when the entry sets none.
    pub(crate) fn client_options(&self) -> Option<&crate::discovery::ClientOptionsBlock> {
        self.client_options.as_ref()
    }

    /// Whether the wiring of this view's proxy for `T` read the same options as
    /// `options`, in this or an earlier batch.
    pub(crate) fn proxy_read_options<T: ?Sized + 'static>(
        &self,
        options: &crate::discovery::ClientOptionsBlock,
    ) -> bool {
        self.storage
            .proxies
            .read()
            .get(&self.key::<T>(None))
            .and_then(|proxy| proxy.options.as_ref())
            .is_some_and(|read| read.same_options(options))
    }

    /// The gear that owns this view, or `None` for the process-wide hub.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// This view's key of `T`, in `scope` if one is given.
    fn key<T: ?Sized + 'static>(&self, scope: Option<ClientScope>) -> BindingKey {
        BindingKey::of::<T>(self.owner.clone(), scope)
    }

    /// Local impl first, then this owner's proxy, then the process-wide proxy.
    fn lookup<T>(&self) -> Result<Arc<T>, ClientHubError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let type_key = TypeKey::of::<T>();
        let downcast = |boxed: &Boxed| {
            boxed
                .downcast_ref::<Arc<T>>()
                .cloned()
                .ok_or_else(|| ClientHubError::TypeMismatch {
                    type_key: type_key.clone(),
                })
        };
        if let Some(entry) = self.storage.map.read().get(&type_key) {
            // No proxy stands in for a local client that failed.
            return match entry.client_for(self.owner()) {
                Some(boxed) => downcast(boxed),
                None => Err(ClientHubError::NotFound { type_key }),
            };
        }
        let proxies = self.storage.proxies.read();
        let mut key = self.key::<T>(None);
        if key.consumer.is_some()
            && let Some(proxy) = proxies.get(&key)
        {
            return downcast(&proxy.client);
        }
        key.consumer = None;
        match proxies.get(&key) {
            Some(proxy) => downcast(&proxy.client),
            None => Err(ClientHubError::NotFound { type_key }),
        }
    }
}

impl ClientHub {
    /// Register a client under the interface type `T`.
    /// `T` can be a trait object like `dyn my_gear::api::MyClient`.
    ///
    /// The registration is shared by every view and wins over any remote
    /// proxy for `T` in [`Self::get`], also when it is registered after one.
    pub fn register<T>(&self, client: Arc<T>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.insert::<T>(client, OwnClient::Same);
    }

    /// Register one provider whose other consumers go over a transport:
    /// `client` for every other view, `local` for this view's gear.
    ///
    /// Both belong to one registration, so they are replaced and removed
    /// together, and once another view registers `T` this gear uses that
    /// client too. If `local` is an error, the gear's own lookups find nothing
    /// and its bindings stay pending; they do not fall back to `client` or to a
    /// proxy. `#[toolkit::provides]` calls this when the config selects a
    /// transport.
    pub fn register_with_local<T>(&self, client: Arc<T>, local: anyhow::Result<Arc<T>>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.insert::<T>(client, OwnClient::new(local));
    }

    fn insert<T>(&self, client: Arc<T>, own: OwnClient)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let entry = Registration {
            owner: self.owner.clone(),
            client: Box::new(client),
            own,
        };
        let key = TypeKey::of::<T>();
        drop(
            self.storage
                .update(&self.storage.map, |map| map.insert(key, entry)),
        );
    }

    /// Register a scoped client under the interface type `T`.
    ///
    /// This enables multiple implementations of the same interface to coexist,
    /// distinguished by a caller-defined `ClientScope` (e.g., a GTS instance ID).
    pub fn register_scoped<T>(&self, scope: ClientScope, client: Arc<T>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.insert_scoped::<T>(scope, client, OwnClient::Same);
    }

    /// [`Self::register_with_local`] for one scope: this view's gear calls
    /// `local` in exactly `scope`, every other view calls `client`.
    pub fn register_scoped_with_local<T>(
        &self,
        scope: ClientScope,
        client: Arc<T>,
        local: anyhow::Result<Arc<T>>,
    ) where
        T: ?Sized + Send + Sync + 'static,
    {
        self.insert_scoped::<T>(scope, client, OwnClient::new(local));
    }

    fn insert_scoped<T>(&self, scope: ClientScope, client: Arc<T>, own: OwnClient)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let key = ScopedKey {
            type_key: TypeKey::of::<T>(),
            scope,
        };
        let entry = Registration {
            owner: self.owner.clone(),
            client: Box::new(client),
            own,
        };
        drop(
            self.storage
                .update(&self.storage.scoped_map, |map| map.insert(key, entry)),
        );
    }

    /// Fetch a client by interface type `T`.
    ///
    /// Returns, in order: a local registration, this view's remote proxy, a
    /// process-wide remote proxy. The gear that made the registration gets its
    /// own implementation ([`Self::register_with_local`]).
    ///
    /// # Errors
    /// Returns `ClientHubError::NotFound` if no client is registered for the type.
    /// Returns `ClientHubError::TypeMismatch` if the stored type doesn't match.
    pub fn get<T>(&self) -> Result<Arc<T>, ClientHubError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.lookup::<T>()
    }

    /// Try to fetch a client by interface type `T`.
    ///
    /// Same lookup order as [`Self::get`]; returns `None` if nothing is
    /// registered or the stored type doesn't match. Use [`Self::try_get_local`]
    /// when the answer needs to mean "satisfied in-process".
    #[must_use]
    pub fn try_get<T>(&self) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.lookup::<T>().ok()
    }

    /// Register a client that is a discovery-resolving proxy to a *remote*
    /// provider, not an in-process implementation.
    ///
    /// The proxy belongs to this view's owner, or is process-wide when the hub
    /// has no owner. It never hides a local registration of `T`.
    pub fn register_remote_proxy<T>(&self, client: Arc<T>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        drop(self.insert_proxy::<T>(None, client));
    }

    /// Returns the proxy it replaced, to be dropped with no lock held.
    #[must_use]
    fn insert_proxy<T>(&self, scope: Option<ClientScope>, client: Arc<T>) -> Option<Proxy>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let key = self.key::<T>(scope);
        let proxy = Proxy {
            client: Box::new(client),
            // A client with options has read them by now, one without never does.
            options: self
                .client_options
                .as_ref()
                .filter(|options| options.was_read() && !options.is_empty())
                .cloned(),
        };
        self.storage
            .update(&self.storage.proxies, |map| map.insert(key, proxy))
    }

    /// Register this gear's own remote client of `T` in `scope`, for example
    /// one for an explicit endpoint. Replaces an earlier one.
    ///
    /// Only this gear's [`Self::bind_scoped`] in `scope` uses it. Register it
    /// before that bind: it then takes the place of an in-process provider.
    ///
    /// # Errors
    /// Through the process-wide hub, or when this gear already bound `T` in
    /// `scope` to an in-process provider.
    pub fn register_scoped_remote_proxy<T>(
        &self,
        scope: ClientScope,
        client: Arc<T>,
    ) -> anyhow::Result<()>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let owner = self.consumer::<T>()?;
        let key = self.key::<T>(Some(scope.clone()));
        // Held until the client is in, so `install_handle` sees it or is seen.
        let handles = self.storage.handles.write();
        let bound = handles.entries.get(&key).map(|handle| handle.target);
        if let Some(target @ BindingTarget::Local(_)) = bound {
            anyhow::bail!(
                "gear '{owner}' already bound `{}` in scope '{}' to {target}: register the \
                 remote client before `bind_scoped`",
                type_name::<T>(),
                scope.as_str(),
            );
        }
        let replaced = self.insert_proxy::<T>(Some(scope), client);
        drop(handles);
        drop(replaced);
        Ok(())
    }

    /// This view's gear, which a binding belongs to.
    fn consumer<T: ?Sized>(&self) -> anyhow::Result<&Arc<str>> {
        self.owner.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "the process-wide hub has no bindings: bind `{}` through the consuming gear's \
                 view (`GearCtx::client_hub`)",
                type_name::<T>()
            )
        })
    }

    /// Try to fetch a client by interface type `T`, ignoring remote proxies.
    ///
    /// This is the short-circuit probe for consumer wiring: a compile-time
    /// (local) registration takes priority over a discovery-based proxy, so the
    /// wiring closure asks whether a *local* implementation exists before
    /// registering one of its own. Seeing a proxy here would let a consumer
    /// report its dependency as local and turn `/readyz` green before the
    /// provider exists.
    #[must_use]
    pub fn try_get_local<T>(&self) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let r = self.storage.map.read();
        let boxed = r.get(&TypeKey::of::<T>())?.client_for(self.owner())?;
        boxed.downcast_ref::<Arc<T>>().cloned()
    }

    /// Fails when this view's gear provides `T` over a transport and its local
    /// client could not be built. Consumer wiring of a gear that consumes its
    /// own contract asks this first: a proxy would call the gear itself.
    #[doc(hidden)]
    pub fn check_own_client<T>(&self) -> anyhow::Result<()>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let map = self.storage.map.read();
        let failed = map
            .get(&TypeKey::of::<T>())
            .is_some_and(|entry| entry.client_for(self.owner()).is_none());
        anyhow::ensure!(
            !failed,
            "gear '{}' consumes its own `{}`, whose local client could not be built",
            self.owner().unwrap_or_default(),
            type_name::<T>()
        );
        Ok(())
    }

    /// Whether this view already holds a remote proxy for interface type `T`:
    /// its owner's proxy, or the process-wide one for a hub without an owner.
    ///
    /// Another gear's proxy does not count, so each consumer builds a proxy
    /// from its own wiring settings.
    #[must_use]
    pub fn has_remote_proxy<T>(&self) -> bool
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.storage
            .proxies
            .read()
            .contains_key(&self.key::<T>(None))
    }

    /// This gear's lazy client of `T`: a stable handle that looks its provider
    /// up on every call, so it can be stored before the provider exists.
    ///
    /// ```ignore
    /// let billing = ctx.client_hub().bind::<dyn BillingApi>()?;
    /// ```
    ///
    /// The gear must consume the contract with `#[toolkit::consumes]`. The
    /// handle has one target for good, planned from the declarations: the named
    /// provider gear when it runs in this process, else this gear's own remote
    /// proxy ([`crate::binding`]). A call without its target fails with
    /// `BINDING_PENDING`; within
    /// [`with_binding_deadline`](crate::binding::with_binding_deadline) an
    /// `async` call waits.
    ///
    /// # Errors
    /// When the binding was refused (the error says why), or on a first bind
    /// after application `init` while the target is missing.
    pub fn bind<T>(&self) -> anyhow::Result<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.bind_in::<T>(None)
    }

    /// [`Self::bind`] in exactly `scope`: the provider gear's registration in
    /// that scope, or the client this gear registered with
    /// [`Self::register_scoped_remote_proxy`]. Another scope or an unscoped
    /// client is never used.
    ///
    /// # Errors
    /// As [`Self::bind`]. For a provider in another process register the
    /// scoped remote proxy during `init`: consumer wiring creates only
    /// unscoped ones.
    pub fn bind_scoped<T>(&self, scope: &ClientScope) -> anyhow::Result<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.bind_in::<T>(Some(scope.clone()))
    }

    fn bind_in<T>(&self, scope: Option<ClientScope>) -> anyhow::Result<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.consumer::<T>()?;
        let key = self.key::<T>(scope);
        if let Some(handle) = self.storage.handle::<T>(&key) {
            return Ok(handle);
        }
        let (target, install) = self.claim_plan::<T>(&key)?;
        install(self, key.scope.clone(), target)?;
        self.storage.handle::<T>(&key).ok_or_else(|| {
            anyhow::anyhow!(
                "the binding of `{}` was retired while it was made",
                type_name::<T>()
            )
        })
    }

    /// The target and installer planned for `key`. Notes a first bind during
    /// `init` for the runtime's check; later the target must exist already.
    fn claim_plan<T>(&self, key: &BindingKey) -> anyhow::Result<(BindingTarget, Installer)>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let name = type_name::<T>();
        let owner = self.owner().unwrap_or_default();
        let (plan, target, install) = {
            let mut plans = self.storage.plans.write();
            match plans.phase {
                Phase::Unplanned => anyhow::bail!(
                    "gear '{owner}' cannot bind `{name}` yet: bindings are planned just before \
                     application `init`"
                ),
                Phase::Stopped => {
                    anyhow::bail!("gear '{owner}' cannot bind `{name}`: the runtime shut down")
                }
                Phase::Init | Phase::Running => {}
            }
            let entries: &HashMap<(&str, TypeId), Vec<BindingPlan>> = &plans.entries;
            let plan = match entries.get(&(owner, key.contract)).map(Vec::as_slice) {
                Some([plan]) => *plan,
                Some([first, second, ..]) => anyhow::bail!(
                    "gear '{owner}' consumes `{}` from both '{}' and '{}': a binding needs one \
                     provider",
                    first.name,
                    first.dep,
                    second.dep,
                ),
                Some([]) | None => anyhow::bail!(
                    "gear '{owner}' does not consume `{name}`: declare it with \
                     `#[toolkit::consumes]` to bind it"
                ),
            };
            let (target, install) = plan
                .route
                .map_err(|refusal| anyhow::anyhow!(plan.refused(refusal)))?;
            if plans.phase == Phase::Init {
                plans.bound.push(BoundInInit {
                    key: key.clone(),
                    plan,
                    target,
                    has_target: Storage::has_target::<T>,
                });
                return Ok((target, install));
            }
            (plan, target, install)
        };
        let target = self.storage.effective_target(key, target);
        anyhow::ensure!(
            self.storage.has_target::<T>(key, target),
            "{} (first bound after application `init`)",
            plan.missing(target, key.scope.as_ref())
        );
        Ok((target, install))
    }

    /// Create the handle of this view's binding, unless it exists with the same
    /// target. `make` wraps the resolver into the contract's lazy client.
    ///
    /// The target is `target`, or this gear's own scoped client if it registered
    /// one by now. [`Self::register_scoped_remote_proxy`] holds the same lock, so
    /// it does not register one that the binding ignores.
    ///
    /// Refused after shutdown. The phase is read under the lock of the handles,
    /// and [`Self::take_bindings`] changes it before it takes them. So a handle
    /// made during shutdown is either refused or retired with the others.
    pub(crate) fn install_handle<T>(
        &self,
        scope: Option<ClientScope>,
        target: BindingTarget,
        make: fn(LazyBinding<T>) -> Arc<T>,
    ) -> anyhow::Result<()>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let owner = self.consumer::<T>()?;
        let mut handles = self.storage.handles.write();
        anyhow::ensure!(
            self.storage.plans.read().phase != Phase::Stopped,
            "gear '{owner}' cannot bind `{}`: the runtime shut down",
            type_name::<T>()
        );
        let key = self.key::<T>(scope);
        let target = self.storage.effective_target(&key, target);
        let Handles { retired, entries } = &mut *handles;
        match entries.entry(key) {
            Entry::Vacant(slot) => {
                let binding = LazyBinding::new(&self.storage, retired, slot.key().clone(), target);
                let client = Box::new(make(binding));
                slot.insert(Handle { target, client });
                Ok(())
            }
            Entry::Occupied(slot) if slot.get().target == target => Ok(()),
            Entry::Occupied(slot) => anyhow::bail!(
                "gear '{owner}' binds `{}` to {} already, not to {target}",
                type_name::<T>(),
                slot.get().target,
            ),
        }
    }

    /// Install the handle [`Self::bind`] returns to this view's gear, bound to
    /// what gear `dep` registers through its own view. For tests of a gear
    /// without a runtime, which has no plans:
    ///
    /// ```ignore
    /// hub.for_gear("orders").install_binding::<dyn BillingApi>("billing")?;
    /// hub.for_gear("billing").register::<dyn BillingApi>(mock);
    /// ```
    ///
    /// # Errors
    /// Through the process-wide hub, after shutdown, or when the gear bound `T`
    /// to another target.
    pub fn install_binding<T>(&self, dep: &'static str) -> anyhow::Result<()>
    where
        T: ?Sized + LazyContract<LazyBinding<T>>,
    {
        crate::binding::install::<T>(self, None, BindingTarget::Local(dep))
    }

    /// Store `plans` and start application `init`: until [`Self::end_init`] a
    /// first bind may miss its target.
    pub(crate) fn plan_bindings(&self, plans: Vec<BindingPlan>) {
        let mut state = self.storage.plans.write();
        state.phase = Phase::Init;
        for plan in plans {
            let same = state
                .entries
                .entry((plan.owner, plan.contract))
                .or_default();
            if same.iter().all(|other| other.dep != plan.dep) {
                same.push(plan);
            }
        }
    }

    /// Application `init` is over: a first bind now needs its target at once.
    pub(crate) fn end_init(&self) {
        let mut plans = self.storage.plans.write();
        if plans.phase == Phase::Init {
            plans.phase = Phase::Running;
        }
    }

    /// A target bound during `init` that `check` expects and does not find.
    pub(crate) fn missing_target(&self, check: BindingCheck) -> Option<MissingTarget> {
        // Copied out: a looked-up client may be dropped here, and its drop code
        // must not run under the lock.
        let mut bound = self.storage.plans.read().bound.clone();
        for b in &mut bound {
            b.target = self.storage.effective_target(&b.key, b.target);
        }
        let missing = bound.iter().find(|b| {
            let wired = b.target == BindingTarget::OwnProxy && b.key.scope.is_none();
            wired == (check == BindingCheck::Wired)
                && !(b.has_target)(&self.storage, &b.key, b.target)
        })?;
        Some(MissingTarget {
            gear: match missing.target {
                BindingTarget::Local(gear) => gear,
                BindingTarget::OwnProxy => missing.plan.owner,
            },
            detail: missing
                .plan
                .missing(missing.target, missing.key.scope.as_ref()),
        })
    }

    /// The runtime shut down: handles the gears still hold answer
    /// `BINDING_EXPIRED`, waiting calls end, and `bind` is refused. The clients
    /// themselves stay registered until the hub is dropped.
    pub(crate) fn retire_bindings(&self) {
        let stopped = Plans {
            phase: Phase::Stopped,
            ..Plans::default()
        };
        drop(self.take_bindings(stopped));
    }

    /// Replace the plans, then retire every handle: [`Self::install_handle`]
    /// relies on that order. It also locks the plans while it holds the handles,
    /// so nothing may lock the handles while it holds the plans.
    fn take_bindings(&self, plans: Plans) -> (Plans, Handles) {
        let plans = std::mem::replace(&mut *self.storage.plans.write(), plans);
        let handles = std::mem::take(&mut *self.storage.handles.write());
        handles.retired.store(true, Ordering::Release);
        self.storage.changes.send_replace(());
        (plans, handles)
    }

    /// Fetch a scoped client by interface type `T` and scope. The gear that
    /// registered it gets its own implementation, as in [`Self::get`].
    ///
    /// # Errors
    /// Returns `ClientHubError::ScopedNotFound` if no client is registered for the `(type, scope)` pair.
    /// Returns `ClientHubError::ScopedTypeMismatch` if the stored type doesn't match.
    pub fn get_scoped<T>(&self, scope: &ClientScope) -> Result<Arc<T>, ClientHubError>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let key = ScopedKey {
            type_key: TypeKey::of::<T>(),
            scope: scope.clone(),
        };
        let r = self.storage.scoped_map.read();

        let boxed = r
            .get(&key)
            .and_then(|entry| entry.client_for(self.owner()))
            .ok_or_else(|| ClientHubError::ScopedNotFound {
                type_key: key.type_key.clone(),
                scope: key.scope.clone(),
            })?;

        if let Some(arc_t) = boxed.downcast_ref::<Arc<T>>() {
            return Ok(arc_t.clone());
        }
        Err(ClientHubError::ScopedTypeMismatch {
            type_key: key.type_key,
            scope: key.scope,
        })
    }

    /// Try to fetch a scoped client by interface type `T` and scope.
    ///
    /// Returns `None` if not found or if the stored type doesn't match.
    #[must_use]
    pub fn try_get_scoped<T>(&self, scope: &ClientScope) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let key = ScopedKey {
            type_key: TypeKey::of::<T>(),
            scope: scope.clone(),
        };
        let r = self.storage.scoped_map.read();
        let boxed = r.get(&key)?.client_for(self.owner())?;

        boxed.downcast_ref::<Arc<T>>().cloned()
    }

    /// Remove a local client by interface type; returns the removed client if
    /// it was present. Remote proxies are not touched.
    #[expect(
        clippy::must_use_candidate,
        reason = "callers remove for the side effect and may drop the client"
    )]
    pub fn remove<T>(&self) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let type_key = TypeKey::of::<T>();
        let entry = self
            .storage
            .update(&self.storage.map, |map| map.remove(&type_key))?;
        entry.client.downcast::<Arc<T>>().ok().map(|b| *b)
    }

    /// Remove a scoped client by interface type + scope; returns the removed client if it was present.
    #[expect(
        clippy::must_use_candidate,
        reason = "callers remove for the side effect and may drop the client"
    )]
    pub fn remove_scoped<T>(&self, scope: &ClientScope) -> Option<Arc<T>>
    where
        T: ?Sized + Send + Sync + 'static,
    {
        let key = ScopedKey {
            type_key: TypeKey::of::<T>(),
            scope: scope.clone(),
        };
        let entry = self
            .storage
            .update(&self.storage.scoped_map, |map| map.remove(&key))?;
        entry.client.downcast::<Arc<T>>().ok().map(|b| *b)
    }

    /// Run `f` while every client map is write-locked.
    #[cfg(test)]
    pub(crate) fn with_registrations_locked<R>(&self, f: impl FnOnce() -> R) -> R {
        let _locked = (
            self.storage.map.write(),
            self.storage.scoped_map.write(),
            self.storage.proxies.write(),
        );
        f()
    }

    /// Clear everything (useful in tests). Handles from [`Self::bind`] expire.
    pub fn clear(&self) {
        let storage = &self.storage;
        // Dropped at the end, with no lock held.
        let _cleared = (
            self.take_bindings(Plans::default()),
            storage.update(&storage.map, std::mem::take),
            storage.update(&storage.scoped_map, std::mem::take),
            storage.update(&storage.proxies, std::mem::take),
        );
    }

    /// Introspection: (total entries). Bindings do not count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.storage.map.read().len()
            + self.storage.scoped_map.read().len()
            + self.storage.proxies.read().len()
    }

    /// Check if the hub is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.storage.map.read().is_empty()
            && self.storage.scoped_map.read().is_empty()
            && self.storage.proxies.read().is_empty()
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use toolkit_gts::gts_id;

    #[async_trait::async_trait]
    trait TestApi: Send + Sync {
        async fn id(&self) -> usize;
    }

    struct ImplA(usize);
    #[async_trait::async_trait]
    impl TestApi for ImplA {
        async fn id(&self) -> usize {
            self.0
        }
    }

    #[tokio::test]
    async fn register_and_get_dyn_trait() {
        let hub = ClientHub::new();
        let api: Arc<dyn TestApi> = Arc::new(ImplA(7));
        hub.register::<dyn TestApi>(api.clone());

        let got = hub.get::<dyn TestApi>().unwrap();
        assert_eq!(got.id().await, 7);
        assert_eq!(Arc::as_ptr(&api), Arc::as_ptr(&got));
    }

    #[tokio::test]
    async fn remove_works() {
        let hub = ClientHub::new();
        let api: Arc<dyn TestApi> = Arc::new(ImplA(42));
        hub.register::<dyn TestApi>(api);

        assert!(hub.get::<dyn TestApi>().is_ok());

        let removed = hub.remove::<dyn TestApi>();
        assert!(removed.is_some());
        assert!(hub.get::<dyn TestApi>().is_err());
    }

    #[tokio::test]
    async fn try_get_local_ignores_a_remote_proxy() {
        let hub = ClientHub::new();
        let proxy: Arc<dyn TestApi> = Arc::new(ImplA(1));
        hub.register_remote_proxy::<dyn TestApi>(proxy);

        // Reachable for business calls...
        assert!(hub.try_get::<dyn TestApi>().is_some());
        assert!(hub.get::<dyn TestApi>().is_ok());
        // ...but not a local implementation. This is what stops a second
        // consumer of the same contract from reporting `WireOutcome::Local`
        // and marking the dependency readiness-resolved while the provider is
        // still absent.
        assert!(hub.try_get_local::<dyn TestApi>().is_none());
        assert!(hub.has_remote_proxy::<dyn TestApi>());
    }

    #[tokio::test]
    async fn try_get_local_sees_a_plain_registration() {
        let hub = ClientHub::new();
        let local: Arc<dyn TestApi> = Arc::new(ImplA(2));
        hub.register::<dyn TestApi>(local);

        assert!(hub.try_get_local::<dyn TestApi>().is_some());
        assert!(!hub.has_remote_proxy::<dyn TestApi>());
    }

    #[tokio::test]
    async fn a_late_local_registration_wins_over_the_proxy() {
        // A consumer wires a directory proxy under the contract first...
        let hub = ClientHub::new();
        let view = hub.for_gear("orders");
        view.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(1)));
        assert!(view.try_get_local::<dyn TestApi>().is_none());

        // ...then the real in-process provider registers its local impl. It must
        // win in every view, the proxy owner's included.
        hub.register::<dyn TestApi>(Arc::new(ImplA(2)));
        let local = view
            .try_get_local::<dyn TestApi>()
            .expect("the late local registration must be visible as local");
        assert_eq!(local.id().await, 2);
        assert_eq!(view.get::<dyn TestApi>().unwrap().id().await, 2);
    }

    #[tokio::test]
    async fn each_gear_gets_its_own_proxy() {
        let hub = ClientHub::new();
        let a = hub.for_gear("a");
        let b = hub.for_gear("b");
        a.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(1)));

        assert!(a.has_remote_proxy::<dyn TestApi>());
        assert!(!b.has_remote_proxy::<dyn TestApi>());
        assert!(b.try_get::<dyn TestApi>().is_none());
        assert!(hub.try_get::<dyn TestApi>().is_none());

        b.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(2)));
        assert_eq!(a.get::<dyn TestApi>().unwrap().id().await, 1);
        assert_eq!(b.get::<dyn TestApi>().unwrap().id().await, 2);
    }

    #[tokio::test]
    async fn a_view_falls_back_to_the_process_wide_proxy() {
        let hub = ClientHub::new();
        hub.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(1)));
        let view = hub.for_gear("orders");

        assert_eq!(view.get::<dyn TestApi>().unwrap().id().await, 1);
        // It is not this gear's proxy, so wiring builds one of its own.
        assert!(!view.has_remote_proxy::<dyn TestApi>());

        view.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(2)));
        assert_eq!(view.get::<dyn TestApi>().unwrap().id().await, 2);
        assert_eq!(hub.get::<dyn TestApi>().unwrap().id().await, 1);
    }

    #[tokio::test]
    async fn removing_the_local_impl_leaves_the_proxy() {
        let hub = ClientHub::new();
        hub.register_remote_proxy::<dyn TestApi>(Arc::new(ImplA(1)));
        hub.register::<dyn TestApi>(Arc::new(ImplA(2)));

        assert!(hub.remove::<dyn TestApi>().is_some());
        assert!(hub.try_get_local::<dyn TestApi>().is_none());
        assert!(hub.has_remote_proxy::<dyn TestApi>());
        assert_eq!(hub.get::<dyn TestApi>().unwrap().id().await, 1);
    }

    #[test]
    fn views_share_local_and_scoped_registrations() {
        let hub = ClientHub::new();
        let view = hub.for_gear("orders");
        let scope = ClientScope::new("pricing");
        view.register::<str>(Arc::from("local"));
        view.register_scoped::<str>(scope.clone(), Arc::from("scoped"));

        assert_eq!(view.owner(), Some("orders"));
        assert_eq!(hub.owner(), None);
        assert_eq!(&*hub.get::<str>().unwrap(), "local");
        assert_eq!(&*hub.get_scoped::<str>(&scope).unwrap(), "scoped");
        assert_eq!(&*hub.for_gear("billing").get::<str>().unwrap(), "local");
    }

    #[tokio::test]
    async fn overwrite_replaces_atomically() {
        let hub = ClientHub::new();
        hub.register::<dyn TestApi>(Arc::new(ImplA(1)));

        let old = hub.get::<dyn TestApi>().unwrap();
        assert_eq!(old.id().await, 1);

        hub.register::<dyn TestApi>(Arc::new(ImplA(2)));

        let new = hub.get::<dyn TestApi>().unwrap();
        assert_eq!(new.id().await, 2);

        // Old Arc is still valid
        assert_eq!(old.id().await, 1);
    }

    #[tokio::test]
    async fn scoped_register_and_get_dyn_trait() {
        let hub = ClientHub::new();
        let scope_a = ClientScope::gts_id(gts_id!(
            "cf.core.toolkit.plugins.v1~cf.core.tenant_resolver.plugin.v1~contoso.app._.plugin.v1.0"
        ));
        let scope_b = ClientScope::gts_id(gts_id!(
            "cf.core.toolkit.plugins.v1~cf.core.tenant_resolver.plugin.v1~fabrikam.app._.plugin.v1.0"
        ));

        let api_a: Arc<dyn TestApi> = Arc::new(ImplA(1));
        let api_b: Arc<dyn TestApi> = Arc::new(ImplA(2));

        hub.register_scoped::<dyn TestApi>(scope_a.clone(), api_a.clone());
        hub.register_scoped::<dyn TestApi>(scope_b.clone(), api_b.clone());

        assert_eq!(
            hub.get_scoped::<dyn TestApi>(&scope_a).unwrap().id().await,
            1
        );
        assert_eq!(
            hub.get_scoped::<dyn TestApi>(&scope_b).unwrap().id().await,
            2
        );
    }

    #[test]
    fn scoped_get_is_independent_from_global_get() {
        let hub = ClientHub::new();
        let scope = ClientScope::gts_id(gts_id!(
            "cf.core.toolkit.plugins.v1~cf.core.tenant_resolver.plugin.v1~fabrikam.app._.plugin.v1.0"
        ));
        hub.register::<str>(Arc::from("global"));
        hub.register_scoped::<str>(scope.clone(), Arc::from("scoped"));

        assert_eq!(&*hub.get::<str>().unwrap(), "global");
        assert_eq!(&*hub.get_scoped::<str>(&scope).unwrap(), "scoped");
    }

    #[test]
    fn try_get_scoped_returns_some_on_hit() {
        let hub = ClientHub::new();
        let scope = ClientScope::gts_id(gts_id!(
            "cf.core.toolkit.plugins.v1~cf.core.tenant_resolver.plugin.v1~contoso.app._.plugin.v1.0"
        ));
        hub.register_scoped::<str>(scope.clone(), Arc::from("scoped"));

        let got = hub.try_get_scoped::<str>(&scope);
        assert_eq!(got.as_deref(), Some("scoped"));
    }

    #[test]
    fn try_get_scoped_returns_none_on_miss() {
        let hub = ClientHub::new();
        let scope = ClientScope::gts_id(gts_id!(
            "cf.core.toolkit.plugins.v1~cf.core.tenant_resolver.plugin.v1~fabrikam.app._.plugin.v1.0"
        ));

        let got = hub.try_get_scoped::<str>(&scope);
        assert!(got.is_none());
    }
}
