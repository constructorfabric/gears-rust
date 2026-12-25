//! Inbound REST routes of contracts provided with
//! `#[toolkit::provides(expose = [rest])]`.
//!
//! The macro submits one [`ExposedContract`] per contract. When the gear
//! registry is built, the exposed contracts of a gear and its hand-written
//! [`RestApiCapability`], if any, become one capability ([`ExposedRoutes`]).
//! Both hosts, the in-process gateway and the out-of-process server, compose
//! it like any other.
//!
//! [`RouteLedger`] compares every operation with the ones registered before.
//! An operation that collides with an exposed contract is refused before
//! `OperationBuilder` adds its route: axum panics on a duplicate, which would
//! hide the owners.
//!
//! A contract registers on a router of its own. A hand-written capability gets
//! the router built so far, as in a process that exposes nothing, so a
//! `.layer()` it adds covers the same routes. Hand-written capabilities are
//! not checked against each other: axum and the `OpenAPI` registry treat them
//! as before.
//!
//! Routes added with a bare `Router::route` are not recorded. axum still
//! refuses a duplicate among them.

use std::any::{Any, TypeId};
use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

/// The router a registrar extends. Generated code names it through this crate,
/// so a provider does not need `axum` among its own dependencies.
pub use axum::Router;
use parking_lot::Mutex;
use toolkit_contract::ir::binding::HttpBindingIr;

use crate::api::{OpenApiRegistry, OperationSpec};
use crate::context::GearCtx;
use crate::contracts::RestApiCapability;

/// One contract a gear exposes over REST. Submitted through `inventory` by
/// `#[toolkit::provides]`; not written by hand.
#[doc(hidden)]
pub struct ExposedContract {
    /// Concrete type of the providing gear.
    pub gear: fn() -> TypeId,
    /// Contract path as written on the provider, for ordering and diagnostics.
    pub contract: &'static str,
    /// HTTP binding of the projection: the operations `register` must add.
    pub binding: fn() -> HttpBindingIr,
    /// Adds the routes over the gear's local implementation.
    pub register: fn(&GearCtx, Router, &dyn OpenApiRegistry) -> anyhow::Result<Router>,
}

inventory::collect!(ExposedContract);

/// The implementation gear `G` serves for contract `T`. It has its own key in
/// the hub, so a remote client registered for `T` never answers an inbound
/// request.
struct LocalService<G, T: ?Sized>(Arc<T>, PhantomData<fn() -> G>);

/// Keep the implementation that serves the inbound routes of `T`.
#[doc(hidden)]
pub fn retain_local<G, T>(ctx: &GearCtx, service: Arc<T>)
where
    G: 'static,
    T: ?Sized + Send + Sync + 'static,
{
    ctx.client_hub()
        .register::<LocalService<G, T>>(Arc::new(LocalService(service, PhantomData)));
}

/// The implementation kept by [`retain_local`].
///
/// # Errors
/// The gear did not wire the contract before its routes were composed.
#[doc(hidden)]
pub fn local<G, T>(ctx: &GearCtx, contract: &str, wire_method: &str) -> anyhow::Result<Arc<T>>
where
    G: 'static,
    T: ?Sized + Send + Sync + 'static,
{
    ctx.client_hub()
        .try_get_local::<LocalService<G, T>>()
        .map(|local| Arc::clone(&local.0))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "gear `{}` exposes `{contract}` over REST but has not wired it: call \
                 `self.{wire_method}(ctx).await?` in `init`",
                ctx.gear_name()
            )
        })
}

/// One recorded operation.
#[derive(Debug, Clone)]
struct Operation {
    method: http::Method,
    path: String,
    shape: Vec<Part>,
    id: Option<String>,
}

/// A piece of a path as the router compares it. Parameter names do not count:
/// `/a/{x}` and `/a/{y}` match alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// A character of the path itself, an escaped brace included.
    Literal(char),
    /// `{name}`
    Param,
    /// `{*name}`
    CatchAll,
}

/// Split `path` by the rules of axum's router: `{{` and `}}` are literal
/// braces, and a parameter may follow literal text in its segment.
fn shape(path: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        let escaped = matches!(c, '{' | '}') && chars.next_if_eq(&c).is_some();
        if c != '{' || escaped {
            parts.push(Part::Literal(c));
            continue;
        }
        parts.push(match chars.peek() {
            Some('*') => Part::CatchAll,
            _ => Part::Param,
        });
        // Skip the name, which may hold escaped braces too.
        while let Some(c) = chars.next() {
            if c == '}' && chars.next_if_eq(&'}').is_none() {
                break;
            }
        }
    }
    parts
}

/// Whether the router refuses two different paths side by side: their shapes
/// are equal, or one has a parameter where the other has a catch-all.
fn conflict(a: &[Part], b: &[Part]) -> bool {
    match a.iter().zip(b).find(|(a, b)| a != b) {
        Some((Part::Literal(_), _) | (_, Part::Literal(_))) => false,
        Some(_) => true,
        // One path continues where the other ends.
        None => a.len() == b.len(),
    }
}

thread_local! {
    /// Whether a [`Recorder`] refused the operation being registered. A gear
    /// may wrap the registry it was given, so the answer cannot be a return
    /// value of [`OpenApiRegistry::register_operation`].
    static REFUSED: Cell<bool> = const { Cell::new(false) };
}

/// Run `register`, which passes one operation to an [`OpenApiRegistry`].
/// `true` when the operation collides, so that its route must not be added.
pub(crate) fn refused_during(register: impl FnOnce()) -> bool {
    let outer = REFUSED.replace(false);
    register();
    REFUSED.replace(outer)
}

/// Checks operations on their way to the host's registry.
struct Recorder<'a> {
    inner: &'a dyn OpenApiRegistry,
    owner: Owner,
    claims: Mutex<Claims<'a>>,
}

struct Claims<'a> {
    ledger: &'a mut RouteLedger,
    seen: Vec<Operation>,
    /// The first collision.
    collision: Option<anyhow::Error>,
}

impl OpenApiRegistry for Recorder<'_> {
    fn register_operation(&self, spec: &OperationSpec) {
        let operation = Operation {
            method: spec.method.clone(),
            path: spec.path.clone(),
            shape: shape(&spec.path),
            id: spec.operation_id.clone(),
        };
        {
            let mut claims = self.claims.lock();
            if let Err(collision) = claims.ledger.claim(&operation, &self.owner) {
                claims.collision.get_or_insert(collision);
                REFUSED.set(true);
                return;
            }
            claims.seen.push(operation);
        }
        self.inner.register_operation(spec);
    }

    fn ensure_schema_raw(
        &self,
        name: &str,
        schemas: Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) -> String {
        self.inner.ensure_schema_raw(name, schemas)
    }

    fn as_any(&self) -> &dyn Any {
        self.inner.as_any()
    }
}

/// Who registered an operation.
#[derive(Debug, Clone)]
enum Owner {
    Contract {
        contract: &'static str,
        gear: String,
    },
    /// The gear's own [`RestApiCapability`].
    HandWritten { gear: String },
}

impl Owner {
    /// Whether an operation both of them claim is an error. Hand-written
    /// routes were never checked against each other here, and exposing a
    /// contract does not start it.
    fn excludes(&self, other: &Self) -> bool {
        matches!(self, Self::Contract { .. }) || matches!(other, Self::Contract { .. })
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Contract { contract, gear } => {
                write!(f, "contract `{contract}` of gear `{gear}`")
            }
            Self::HandWritten { gear } => write!(f, "the `RestApiCapability` of gear `{gear}`"),
        }
    }
}

/// The operations of one listener and their owners.
#[derive(Default)]
pub(crate) struct RouteLedger {
    claimed: Vec<(Operation, Owner)>,
}

impl RouteLedger {
    /// Run one registrar on `router`.
    ///
    /// # Errors
    /// The registrar failed, or one of its operations is already taken.
    fn add(
        &mut self,
        owner: Owner,
        router: Router,
        openapi: &dyn OpenApiRegistry,
        register: impl FnOnce(Router, &dyn OpenApiRegistry) -> anyhow::Result<Router>,
    ) -> anyhow::Result<(Router, Vec<Operation>)> {
        let recorder = Recorder {
            inner: openapi,
            owner,
            claims: Mutex::new(Claims {
                ledger: self,
                seen: Vec::new(),
                collision: None,
            }),
        };
        let registered = register(router, &recorder);
        let claims = recorder.claims.into_inner();
        // The registrar does not learn that a route was refused.
        if let Some(collision) = claims.collision {
            return Err(collision);
        }
        Ok((registered?, claims.seen))
    }

    fn claim(&mut self, operation: &Operation, owner: &Owner) -> anyhow::Result<()> {
        let Operation {
            method,
            path,
            shape,
            id,
        } = operation;
        let rivals = || {
            self.claimed
                .iter()
                .filter(|(_, other)| owner.excludes(other))
        };
        if let Some((_, other)) =
            rivals().find(|(known, _)| known.method == *method && known.shape == *shape)
        {
            anyhow::bail!(
                "duplicate REST route `{method} {path}`: registered by {other} and by {owner}"
            );
        }
        // The router keeps one spelling of a path for all its methods.
        if let Some((known, other)) =
            rivals().find(|(known, _)| known.path != *path && conflict(&known.shape, shape))
        {
            let reason = if known.shape == *shape {
                "differ only in parameter names"
            } else {
                "have a parameter and a catch-all in the same place"
            };
            anyhow::bail!(
                "conflicting REST paths: `{}` of {other} and `{path}` of {owner} {reason}",
                known.path
            );
        }
        if let Some(id) = id
            && let Some((known, other)) = rivals().find(|(known, _)| known.id.as_ref() == Some(id))
        {
            anyhow::bail!(
                "duplicate REST operation id `{id}`: `{} {}` of {other} and `{method} {path}` of \
                 {owner}",
                known.method,
                known.path
            );
        }
        self.claimed.push((operation.clone(), owner.clone()));
        Ok(())
    }

    /// Add the routes of one gear.
    ///
    /// A process without exposed contracts passes its registry straight to the
    /// gears, as it always did.
    ///
    /// # Errors
    /// The gear's registration failed, or it collides with an earlier one.
    pub(crate) fn add_gear(
        &mut self,
        gear: &crate::registry::GearEntry,
        rest: &dyn RestApiCapability,
        ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        if let Some(exposed) = &gear.exposed {
            return exposed.add_to(self, ctx, router, openapi);
        }
        if inventory::iter::<ExposedContract>
            .into_iter()
            .next()
            .is_none()
        {
            return rest.register_rest(ctx, router, openapi);
        }
        self.add_hand_written(rest, ctx, router, openapi)
    }

    fn add_hand_written(
        &mut self,
        rest: &dyn RestApiCapability,
        ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let owner = Owner::HandWritten {
            gear: ctx.gear_name().to_owned(),
        };
        let (router, _) = self.add(owner, router, openapi, |router, openapi| {
            rest.register_rest(ctx, router, openapi)
        })?;
        Ok(router)
    }
}

/// REST capability of a gear with exposed contracts.
pub(crate) struct ExposedRoutes {
    contracts: Vec<&'static ExposedContract>,
    custom: Option<Arc<dyn RestApiCapability>>,
}

impl ExposedRoutes {
    /// Join the exposed contracts of `gear` with its own capability. `None`
    /// when the gear exposes no contract.
    pub(crate) fn of_gear(
        gear: TypeId,
        custom: Option<Arc<dyn RestApiCapability>>,
    ) -> Option<Self> {
        let mut contracts: Vec<_> = inventory::iter::<ExposedContract>
            .into_iter()
            .filter(|exposed| (exposed.gear)() == gear)
            .collect();
        if contracts.is_empty() {
            return None;
        }
        // Submission order depends on linking.
        contracts.sort_by_key(|exposed| exposed.contract);
        Some(Self { contracts, custom })
    }

    /// Add the contracts, then the gear's own capability.
    fn add_to(
        &self,
        ledger: &mut RouteLedger,
        ctx: &GearCtx,
        mut router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        for exposed in &self.contracts {
            let owner = Owner::Contract {
                contract: exposed.contract,
                gear: ctx.gear_name().to_owned(),
            };
            let (added, operations) =
                ledger.add(owner, Router::new(), openapi, |router, openapi| {
                    (exposed.register)(ctx, router, openapi)
                })?;
            check_coverage(exposed, &operations)?;
            router = router.merge(added);
        }
        match &self.custom {
            Some(custom) => ledger.add_hand_written(custom.as_ref(), ctx, router, openapi),
            None => Ok(router),
        }
    }
}

/// Every operation of the binding, unless a peer may omit it, must have been
/// registered: a client calls all of them.
fn check_coverage(exposed: &ExposedContract, operations: &[Operation]) -> anyhow::Result<()> {
    let binding = (exposed.binding)();
    let missing: Vec<String> = binding
        .methods
        .iter()
        .filter(|method| !method.optional)
        .filter_map(|method| {
            let verb = format!("{:?}", method.http_method).to_uppercase();
            let path = format!("{}{}", binding.base_path, method.path_template);
            let expected = shape(&path);
            let registered = operations
                .iter()
                .any(|op| op.method.as_str() == verb && op.shape == expected);
            (!registered).then(|| format!("{} ({verb} {path})", method.method_name))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "the REST registrar of `{}` left operations unregistered: {}",
        exposed.contract,
        missing.join(", ")
    )
}

impl RestApiCapability for ExposedRoutes {
    fn register_rest(
        &self,
        ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        self.add_to(&mut RouteLedger::default(), ctx, router, openapi)
    }

    fn healthcheck(&self, ctx: &GearCtx) -> Option<Arc<dyn crate::healthcheck::Healthcheck>> {
        self.custom.as_ref()?.healthcheck(ctx)
    }

    fn advertised_in_directory(&self) -> bool {
        self.custom
            .as_ref()
            .is_none_or(|custom| custom.advertised_in_directory())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "exposed_rest_tests.rs"]
mod tests;
