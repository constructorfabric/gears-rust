//! Principal-lifecycle hook contract.
//!
//! Other gears keep state keyed by principals that Account Management owns —
//! access grants naming a user, and so on. When AM deletes such a principal,
//! that state must go too, or it lingers as orphans pointing at an identity
//! that no longer exists. When AM erases a deleted tenant's name, copies of
//! that name kept elsewhere must go too. AM has no dependency on those gears,
//! so it cannot clean up after them; instead it tells them.
//!
//! Tenants have their own contract: a gear that keeps state on a tenant's
//! behalf implements [`crate::tenant_lifecycle`], which also lets it hold
//! back a tenant's deletion while the tenant still owns something. A name
//! erasure is not a deletion, though: it is a caller's request, answered
//! only once every hook has taken it, so it is delivered here as
//! [`PrincipalLifecycleEvent::TenantErased`].
//!
//! A gear that wants to hear about these events implements
//! [`PrincipalLifecycleHookV1`], publishes a
//! [`PrincipalLifecycleHookSpecV1`](crate::gts::PrincipalLifecycleHookSpecV1)
//! plugin instance through its gear's `gts_publication(entities = …)`, and
//! in `init` binds the implementation in `ClientHub` as the scoped client of
//! the admitted instance:
//!
//! The gear needs `types-registry-sdk` with its `rest-client` feature as a
//! direct dependency: the `gts_publication` expansion uses the SDK's REST
//! client, and the SDK enables no feature by default.
//!
//! ```ignore
//! use account_management_sdk::{PrincipalLifecycleHookSpecV1, PrincipalLifecycleHookV1};
//! use toolkit::gts::PluginV1;
//! use toolkit::gts_publication::GtsPublicationInputs;
//! use toolkit::plugins::bind_plugin_instances;
//! use types_registry_sdk::GtsId;
//!
//! #[toolkit::gear(name = "my-gear", gts_publication(entities = MyGear::hook_instance))]
//! pub struct MyGear;
//!
//! impl MyGear {
//!     /// The hook's plugin instance, admitted to the platform catalogue by
//!     /// the runtime before any application `init`.
//!     fn hook_instance(
//!         _inputs: &GtsPublicationInputs<'_>,
//!     ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
//!         let (id, document) = PluginV1::<PrincipalLifecycleHookSpecV1>::build_registration(
//!             "acme.core._.my_gear_cleanup.v1",
//!             "acme",
//!             0,
//!         )?;
//!         Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
//!     }
//! }
//!
//! // In `MyGear::init`: bind the hook to the instance the runtime admitted.
//! let hook: Arc<dyn PrincipalLifecycleHookV1> = Arc::new(MyCleanup::new(/* … */));
//! bind_plugin_instances::<PrincipalLifecycleHookSpecV1, _>(
//!     &ctx.client_hub(),
//!     ctx.gts_publication_manifest()?.documents(),
//!     &hook,
//! )?;
//! ```
//!
//! The vendor passed to `build_registration` must be admitted by the
//! types-registry's `registration_policy` for the instance's GTS region: by
//! default only the platform vendor `cf` is admitted, so an example vendor
//! like `acme` needs a `registration_policy` entry in the deployment's
//! types-registry config (see the `types-registry-sdk` README). Without it,
//! publication is refused and application startup fails.
//!
//! Publish through the gear's publication rather than a runtime write with
//! the legacy `TypesRegistryClient`: AM discovers hooks in the platform
//! catalogue (`PlatformTypesRegistryApi`), which legacy writes made after
//! start-up do not reach. A hook registered that way is never called, and
//! the deletion completes without its cleanup.
//!
//! AM resolves every registered hook each time it delivers an event and
//! calls them all; there is no vendor selection and the priority is
//! ignored. Resolution happens at delivery time, never at AM's init, so the
//! relative init order of AM and the hook's gear does not matter.
//!
//! # Delivery contract
//!
//! * **Synchronous and in-band.** AM delivers the event inside the
//!   operation that caused it and does not report that operation as
//!   finished until every hook has succeeded. A failing hook fails the
//!   operation; see [`PrincipalLifecycleHookError`] for how each failure
//!   class surfaces.
//! * **At least once.** A failed operation is retried by the client, and
//!   every hook sees the event again, including hooks that succeeded the
//!   first time. The hard delete of an erased tenant also delivers
//!   `TenantErased` once more, and on a failure delivers it again on its
//!   next attempt. Two deliveries of one event can also overlap: a retry
//!   that starts while the first call still runs, or an erasure that lands
//!   while a hard delete delivers `TenantErased` again. Hooks MUST be
//!   idempotent and tolerate running concurrently for the same event.
//! * **To the hooks registered at that moment.** AM resolves the hooks in
//!   its own process each time it delivers. A gear that runs in another
//!   process, or whose hook is registered only later, does not hear the
//!   event, and AM keeps no record of an erasure once the tenant is
//!   hard-deleted: after that, nothing delivers `TenantErased` for it.
//! * **Cancellable.** AM awaits the hook under a time budget and drops it
//!   when the budget runs out, when the caller of the operation goes away,
//!   or when AM shuts down; the hook then stops at whatever await point it
//!   had reached, and the operation fails as retryable. Hooks MUST be
//!   cancellation-safe: leave consistent state at every await point (for
//!   instance, one transaction per step) so the retry can carry on, and
//!   spawn no work that outlives the call.
//! * **After the fact, for users.** `UserDeprovisioned` is delivered after
//!   the identity provider removed the user, so the hook never strips a user
//!   that still exists. AM delivers it only for a user it confirmed, before
//!   deleting, to belong to `tenant_id`; a delete request naming a user of
//!   another tenant delivers nothing.
//! * **After the fact, for a tenant erasure.** `TenantErased` is delivered
//!   after AM replaced the tenant's name with its id, so a hook that reads
//!   the tenant back never gets the erased name. AM reports the erasure as
//!   done only once every hook has succeeded; until then the client retries
//!   it, and each retry delivers the event again.
//! * **Erasure is not deletion.** The hard delete of a tenant that was never
//!   erased never delivers `TenantErased`, and an erasure never runs the
//!   tenant-lifecycle cleanup
//!   ([`crate::TenantLifecycleHookV1::cleanup_tenant`]). A gear that keeps a
//!   deleted tenant's name — for reports on the periods the tenant existed
//!   in, say — keeps it until it hears `TenantErased`. The hard delete of an
//!   erased tenant delivers `TenantErased` once more, before it runs that
//!   cleanup, and does not proceed until every hook has taken it, so a
//!   delivery that failed at erasure time and was never retried still
//!   reaches every hook.
//! * **An erasure can arrive during a hard delete.** An erasure that
//!   commits after the hard delete checked the tenant's name reaches the
//!   hooks while the hard delete goes on, possibly after the cleanup removed
//!   a gear's state for the tenant. AM then keeps the tenant, and its next
//!   attempt delivers `TenantErased` and runs the cleanup again, in that
//!   order, before the tenant goes. A hook MUST therefore handle
//!   `TenantErased` for a tenant whose state is already gone.
//! * **Already authorized.** AM has authorized the operation before it
//!   delivers the event. The `SecurityContext` passed along identifies the
//!   actor for audit only — the caller for a user delete or a tenant
//!   erasure, AM's platform-scoped system actor when a hard delete delivers
//!   `TenantErased` again — and a hook MUST NOT gate its cleanup on that
//!   actor's own permissions, which typically cannot see every scope the
//!   cleanup has to reach. Nor may a hook widen what it reads or changes
//!   because of that actor: it acts on the event's ids only.

use async_trait::async_trait;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// A deletion, or a tenant name erasure, other gears must react to.
/// `#[non_exhaustive]`: AM may deliver
/// new kinds of events; a hook MUST treat an event it does not recognise as
/// handled and return `Ok(())`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PrincipalLifecycleEvent {
    /// A user was removed from the identity provider. `user_id` is the
    /// subject id the user's tokens carried; `tenant_id` is the tenant the
    /// user belonged to.
    ///
    /// A tenant's hard delete removes every user in it without delivering a
    /// `UserDeprovisioned` for each of them; gears hear about it through
    /// [`crate::TenantLifecycleHookV1::cleanup_tenant`] instead.
    UserDeprovisioned { tenant_id: Uuid, user_id: Uuid },
    /// The name of a soft-deleted tenant was erased under its account's
    /// deletion: AM replaced it with the tenant's id. A gear that keeps a
    /// copy of the tenant's name MUST remove it and show the id instead.
    ///
    /// Delivered by an explicit erasure, and once more by the hard delete
    /// of an erased tenant; never for a tenant whose name was not erased.
    /// The tenant-lifecycle cleanup at a hard delete is not an erasure: a
    /// gear may keep the name of a tenant it cleaned up until it hears this
    /// event. AM tells an erased name by its value, the tenant's own id in
    /// its lowercase hyphenated form, which create and rename refuse. A tenant that took its own id as a
    /// name before that was refused counts as erased, so its hard delete
    /// delivers this event as well. A gear may still hold a name such a
    /// tenant had before that rename, and MUST replace it as for any other
    /// erasure.
    /// The tenant stays soft-deleted, and its retention window is unchanged;
    /// at the end of it the hard delete waits until every hook has taken this
    /// event once more.
    ///
    /// An erasure covers one tenant: an account's deletion erases each of
    /// its deleted tenants, every descendant included, and only within the
    /// tenant's retention window, since a hard-deleted tenant can no longer
    /// be erased.
    TenantErased { tenant_id: Uuid },
}

impl PrincipalLifecycleEvent {
    /// Stable `snake_case` name of the event kind, for logs and metric
    /// labels. Carries no ids.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::UserDeprovisioned { .. } => "user_deprovisioned",
            Self::TenantErased { .. } => "tenant_erased",
        }
    }

    /// The tenant the event is about, for logs.
    #[must_use]
    pub const fn tenant_id(&self) -> Uuid {
        match self {
            Self::UserDeprovisioned { tenant_id, .. } | Self::TenantErased { tenant_id } => {
                *tenant_id
            }
        }
    }
}

/// Why a hook could not handle an event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PrincipalLifecycleHookError {
    /// Transient — a dependency was unavailable. The operation fails as
    /// retryable (HTTP 503; when a hard delete delivers `TenantErased`
    /// again, the tenant waits for the next retention tick) and the event is
    /// delivered again on retry.
    #[error("retryable: {detail}")]
    Retryable { detail: String },
    /// Permanent — retrying will not help without operator action. The
    /// operation fails as an internal error (HTTP 500; when a hard delete
    /// delivers `TenantErased` again, the tenant is parked for an operator).
    #[error("terminal: {detail}")]
    Terminal { detail: String },
}

/// A gear's handler for AM principal-lifecycle events. See the module docs
/// for how to register one and for the delivery contract.
#[async_trait]
pub trait PrincipalLifecycleHookV1: Send + Sync + 'static {
    /// Handle one event. MUST be idempotent: the same event can arrive more
    /// than once. MUST be cancellation-safe: AM may drop the returned future
    /// at any await point (see the module docs) and deliver the event again
    /// later.
    ///
    /// # Errors
    ///
    /// [`PrincipalLifecycleHookError::Retryable`] to have the operation
    /// fail as retryable and the event delivered again;
    /// [`PrincipalLifecycleHookError::Terminal`] when a retry cannot help.
    async fn on_event(
        &self,
        ctx: &SecurityContext,
        event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError>;
}
