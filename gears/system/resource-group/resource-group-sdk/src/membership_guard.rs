//! Membership-guard contract.
//!
//! Resource Group knows nothing about what a membership *means* to other
//! gears. In some deployments a group is itself a principal that holds
//! grants, so adding a resource to the group is an indirect grant to that
//! resource. RG authorizes the caller to create memberships, but only the
//! gear that owns the grants can tell whether the caller may confer them.
//! RG has no dependency on such gears; instead it asks them.
//!
//! A gear that wants a say implements [`MembershipGuardV1`], publishes a
//! [`MembershipGuardSpecV1`](crate::gts::MembershipGuardSpecV1) plugin
//! instance through its gear's `gts_publication(entities = …)`, and in
//! `init` binds the implementation in `ClientHub` as the scoped client of
//! the admitted instance:
//!
//! ```ignore
//! use resource_group_sdk::{MembershipGuardSpecV1, MembershipGuardV1};
//! use toolkit::gts::PluginV1;
//! use toolkit::gts_publication::GtsPublicationInputs;
//! use toolkit::plugins::bind_plugin_instances;
//! use types_registry_sdk::GtsId;
//!
//! #[toolkit::gear(name = "my-gear", gts_publication(entities = MyGear::guard_instance))]
//! pub struct MyGear;
//!
//! impl MyGear {
//!     /// The guard's plugin instance, admitted to the platform catalogue by
//!     /// the runtime before any application `init`.
//!     fn guard_instance(
//!         _inputs: &GtsPublicationInputs<'_>,
//!     ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
//!         let (id, document) = PluginV1::<MembershipGuardSpecV1>::build_registration(
//!             "acme.core._.my_gear_guard.v1",
//!             "acme",
//!             0,
//!         )?;
//!         Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
//!     }
//! }
//!
//! // In `MyGear::init`: bind the guard to the instance the runtime admitted.
//! let guard: Arc<dyn MembershipGuardV1> = Arc::new(MyGuard::new(/* … */));
//! bind_plugin_instances::<MembershipGuardSpecV1, _>(
//!     &ctx.client_hub(),
//!     ctx.gts_publication_manifest()?.documents(),
//!     &guard,
//! )?;
//! ```
//!
//! Publish through the gear's publication, and bind in `init`: RG consults
//! exactly the guards the gears of its own process published, resolved to
//! their clients once every `init` has run. A guard registered any other way
//! (a runtime registry write, another process) is never consulted.
//!
//! # Contract
//!
//! * **Published in RG's process, fixed at start-up.** The guards are the
//!   instances the gears of RG's process published through
//!   `gts_publication(...)` (the runtime admits those before any `init`).
//!   RG resolves each to its scoped `ClientHub` client in its `post_init`,
//!   after every application `init`, so the relative init order of RG and a
//!   guard's gear does not matter. A published guard without a client fails
//!   start-up. Nothing is read from the types registry per addition, so the
//!   set cannot change while RG runs; retiring a guard means removing its
//!   gear and restarting.
//! * **Every guard, every addition.** RG consults every guard on every
//!   membership addition, concurrently. All must admit; the first guard, in
//!   instance-id order, that does not admit decides, so the outcome is
//!   deterministic. With no guard the addition is admitted. `vendor` and
//!   `priority` are ignored.
//! * **Fail closed.** A guard that does not answer in time or returns
//!   [`MembershipGuardError::Unavailable`] fails the addition as
//!   unavailable (HTTP 503, retryable); a panicking guard as an internal
//!   error (HTTP 500).
//! * **Refusal.** [`MembershipGuardError::Refused`] fails the addition as
//!   HTTP 403 carrying `reason` as the problem's reason. `detail` is logged
//!   and never sent to the client.
//! * **Caller identity.** Unlike a lifecycle hook, a guard is *expected* to
//!   gate on the identity in the `SecurityContext`: it is the context of the
//!   caller making the change.
//! * **Ordering.** The guard runs after RG authorized the operation and
//!   validated the request, and before anything is written. It MUST be
//!   read-only and cancellation-safe: RG drops the call when its time budget
//!   runs out or the caller goes away.

use async_trait::async_trait;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// A membership change a guard is asked to admit. `#[non_exhaustive]`: RG
/// may consult guards about new kinds of change; a guard MUST admit (return
/// `Ok(())`) a variant it does not recognise.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MembershipChange {
    /// A resource is about to be added to a group.
    Add {
        /// Tenant owning the group.
        tenant_id: Uuid,
        /// The group the resource is being added to.
        group_id: Uuid,
        /// GTS type id of the group.
        group_type: String,
        /// GTS type id of the member resource.
        resource_type: String,
        /// Identifier of the member resource.
        resource_id: String,
    },
}

impl MembershipChange {
    /// Stable `snake_case` name of the change kind, for logs and metric
    /// labels. Carries no ids.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Add { .. } => "add",
        }
    }
}

/// Why a guard did not admit a change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MembershipGuardError {
    /// The guard refuses the change. `reason` is a stable `UPPER_SNAKE`
    /// machine code surfaced to the client as the 403 problem's reason;
    /// `detail` is for logs only and MUST NOT be sent to the client.
    #[error("refused ({reason}): {detail}")]
    Refused { reason: String, detail: String },
    /// The guard cannot decide right now (dependency down, timeout). The
    /// operation fails closed as 503 (retryable).
    #[error("unavailable: {detail}")]
    Unavailable { detail: String },
}

/// A gear's veto over membership changes. See the module docs for how to
/// register one and for the contract.
#[async_trait]
pub trait MembershipGuardV1: Send + Sync + 'static {
    /// Admit or refuse one membership change. Called with the
    /// `SecurityContext` of the caller making the change, AFTER RG
    /// authorised the operation and validated the request, BEFORE anything
    /// is written. Unlike a lifecycle hook, the guard is EXPECTED to gate on
    /// the caller's identity. MUST be read-only and cancellation-safe.
    ///
    /// # Errors
    ///
    /// [`MembershipGuardError::Refused`] to refuse the change (403);
    /// [`MembershipGuardError::Unavailable`] when no decision can be made
    /// right now (503).
    async fn check(
        &self,
        ctx: &SecurityContext,
        change: &MembershipChange,
    ) -> Result<(), MembershipGuardError>;
}
