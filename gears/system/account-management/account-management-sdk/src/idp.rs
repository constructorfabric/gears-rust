//! `IdP` provider-plugin contract.
//!
//! Public contract that deployment-specific `IdP` plugins implement and
//! that AM consumes through `ClientHub`. The trait carries two
//! tenant-lifecycle methods ([`IdpPluginClient::provision_tenant`],
//! [`IdpPluginClient::deprovision_tenant`]), four user-lifecycle
//! methods ([`IdpPluginClient::provision_user`],
//! [`IdpPluginClient::update_user`],
//! [`IdpPluginClient::deprovision_user`],
//! [`IdpPluginClient::list_users`]), and four service-account
//! methods ([`IdpPluginClient::provision_service_account`],
//! [`IdpPluginClient::rotate_service_account_secret`],
//! [`IdpPluginClient::revoke_service_account`],
//! [`IdpPluginClient::list_service_accounts`]) — together with the
//! request / result / failure shapes they exchange. Every method
//! ships a default impl that returns the `UnsupportedOperation`
//! variant for its category so deployments that ship a partial
//! adapter (e.g. tenant-only, or users without machine identities)
//! only need to override the methods they implement.
//!
//! There is no separate availability probe: `provision_tenant` IS the
//! readiness signal. Plugins MUST return
//! [`IdpProvisionFailure::CleanFailure`] for failures that proved no
//! `IdP`-side state was retained, and [`IdpProvisionFailure::Ambiguous`]
//! for uncertain outcomes. AM's saga handles retry vs reaper-deferral
//! per variant.
//!
//! The trait runs **outside** any database transaction — the
//! provisioning step is an external side effect that must not hold
//! locks in `tenants`.
//!
//! # Plugin-private metadata
//!
//! AM is a stateful echo proxy for plugin-owned per-tenant data.
//! [`IdpProvisionResult::metadata`] is an opaque blob the plugin returns
//! on successful provisioning; AM persists it in `tenant_idp_metadata`
//! keyed by `tenant_id` and replays it on every subsequent `IdP` call
//! for that tenant via [`crate::idp_user::IdpTenantContext::metadata`]
//! and [`IdpDeprovisionTenantRequest::tenant_context`]. AM does NOT
//! interpret, validate, or namespace the value — the plugin owns the
//! shape entirely. Size is capped at the AM service boundary.
//!
//! # Failure model
//!
//! The `Ok` variant of `provision_tenant` carries optional opaque
//! metadata produced by the provider, which AM persists alongside the
//! `active` status flip. The `Err` variant is a [`IdpProvisionFailure`]
//! discriminating between:
//!
//! * [`IdpProvisionFailure::CleanFailure`] — AM can prove no `IdP`-side
//!   state was retained (connection refused before send, 4xx from the
//!   provider with a contract-defined "nothing retained" semantic).
//!   AM runs the compensating TX, deletes the `provisioning` row, and
//!   surfaces an AIP-193 `ServiceUnavailable` (HTTP 503).
//! * [`IdpProvisionFailure::Ambiguous`] — transport failure / timeout /
//!   5xx where the provider may or may not have retained state. AM
//!   leaves the `provisioning` row for the provisioning reaper to
//!   compensate asynchronously (and puts it back if the reaper has
//!   removed it meanwhile) and surfaces `Internal` (HTTP 500). Not
//!   retry-safe without reconciliation.
//! * [`IdpProvisionFailure::UnsupportedOperation`] — the provider
//!   signalled that the requested provisioning cannot be performed at
//!   all. AM surfaces `Unimplemented` (HTTP 501); compensation rules
//!   match the `CleanFailure` path (nothing was ever written
//!   provider-side).
//!
//! The `provider_detail` strings carried by the failure variants are
//! routed through AM's redaction pipeline before reaching public
//! envelopes (see the impl-side `From<IdpProvisionFailure>
//! for DomainError` boundary in `cf-gears-account-management::domain::idp`).
//! Plugin authors do not need to redact themselves — they pass the
//! raw vendor text and AM owns the public-surface mapping.
//!
//! See [`crate::idp_user`] for the user-operations DTOs forwarded
//! into the same trait's user-side methods, and
//! [`crate::idp_service_account`] for the service-account DTOs.
//! The service-account half deliberately does NOT reuse the
//! digest-and-forward posture the tenant / user halves apply to
//! provider `detail` text: it discards that text entirely and answers
//! each category with a fixed AM-owned message, because a machine
//! identity's failure paths are the ones most likely to carry a
//! credential in a vendor error string. That module documents the
//! reasoning and the obligation it places on adapters (log your own
//! diagnostics in-process).

use async_trait::async_trait;
use gts::GtsTypeId;
use serde_json::Value;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use toolkit_odata::Page;

use crate::idp_service_account::{
    IdpListServiceAccountsRequest, IdpProvisionServiceAccountRequest,
    IdpRevokeServiceAccountRequest, IdpRotateServiceAccountSecretRequest,
    IdpServiceAccountCredentials, IdpServiceAccountFailure, IdpServiceAccountSummary,
};
use crate::idp_user::{
    IdpDeprovisionUserRequest, IdpGetUserRequest, IdpListUsersRequest, IdpProvisionUserRequest,
    IdpTenantContext, IdpUpdateUserRequest, IdpUser, IdpUserOperationFailure,
};

/// Whether the tenant being provisioned is the platform root or a
/// regular child. Lives inside [`IdpProvisionTenantRequest::target`] so
/// the root-bootstrap branch is expressed by an explicit named variant
/// rather than by the absence of a parent id — the explicit variant
/// reads as a canonical bootstrap signal, not as missing data.
///
/// Call-sites do not construct this enum directly — they go through
/// [`IdpProvisionTenantRequest::for_root`] (bootstrap) or
/// [`IdpProvisionTenantRequest::new`] (steady-state child). The variant
/// remains in the public surface so plugin authors that want to
/// branch on the target inside `provision_tenant` can match on it.
///
/// `#[non_exhaustive]` lets the SDK introduce a new topology
/// (e.g. impersonation, shadow, sub-tenant) in a minor release
/// without breaking compilation on plugins that exhaustively
/// matched the two current variants. Plugins MUST include a `_`
/// arm and surface unknown variants as
/// [`IdpProvisionFailure::UnsupportedOperation`] until they explicitly
/// add support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdpProvisionTarget {
    /// Platform-root bootstrap. Emitted exactly once per deployment
    /// by [`account_management_sdk`]'s bootstrap saga.
    Root,
    /// Regular child tenant under `parent_id`.
    Child { parent_id: Uuid },
}

/// Context passed to [`IdpPluginClient::provision_tenant`].
///
/// Carries the identifiers and opaque provider metadata produced during
/// the pre-provisioning validation step. The `tenant_type` here is the
/// full chained GTS identifier (DESIGN §3.1 "Input and storage
/// format"); `target` distinguishes the canonical root-bootstrap path
/// ([`IdpProvisionTarget::Root`]) from steady-state child creation
/// ([`IdpProvisionTarget::Child { parent_id }`]).
///
/// Construct via [`Self::for_root`] (once-per-deployment bootstrap)
/// or [`Self::new`] (steady-state child tenant — the everyday path).
/// `IdpProvisionTarget` never appears in call-sites — only inside plugin
/// impls that choose to match on `req.target`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct IdpProvisionTenantRequest {
    pub tenant_id: Uuid,
    pub target: IdpProvisionTarget,
    pub name: String,
    /// Full chained GTS schema identifier (e.g.
    /// `gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~`).
    /// Typed via [`GtsTypeId`] rather than `String` so the field
    /// is self-describing for plugin authors and surfaces with
    /// `x-gts-type-ref: "gts.*"` in any generated JSON Schema. The
    /// wire shape stays a string; AM-side consumers run full chain
    /// validation by passing the value through `gts::GtsId::try_new`.
    pub tenant_type: GtsTypeId,
    /// Opaque provider-specific metadata from `TenantCreateRequest.provisioning_metadata`.
    pub metadata: Option<Value>,
    /// The parent tenant's resolved snapshot, replayed so the plugin can
    /// derive the effective realm from the parent's opaque `metadata`.
    /// `None` for the root-bootstrap path. AM remains the sole echo-proxy;
    /// the plugin remains the sole interpreter of the blob.
    pub parent_context: Option<IdpTenantContext>,
}

impl IdpProvisionTenantRequest {
    /// Construct a request for the platform-root bootstrap path.
    /// Emitted exactly once per deployment by the bootstrap saga;
    /// every steady-state tenant creation uses [`Self::new`] instead.
    #[must_use]
    pub fn for_root(tenant_id: Uuid, name: impl Into<String>, tenant_type: GtsTypeId) -> Self {
        Self {
            tenant_id,
            target: IdpProvisionTarget::Root,
            name: name.into(),
            tenant_type,
            metadata: None,
            parent_context: None,
        }
    }

    /// Construct a request for a child tenant under `parent_id` —
    /// the everyday steady-state path used by the create-child-tenant
    /// saga. For the once-per-deployment platform-root bootstrap use
    /// [`Self::for_root`].
    #[must_use]
    pub fn new(
        tenant_id: Uuid,
        parent_id: Uuid,
        name: impl Into<String>,
        tenant_type: GtsTypeId,
    ) -> Self {
        Self {
            tenant_id,
            target: IdpProvisionTarget::Child { parent_id },
            name: name.into(),
            tenant_type,
            metadata: None,
            parent_context: None,
        }
    }

    /// Builder-style setter for [`Self::metadata`].
    #[must_use]
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Builder-style setter for [`Self::parent_context`].
    #[must_use]
    pub fn with_parent_context(mut self, ctx: IdpTenantContext) -> Self {
        self.parent_context = Some(ctx);
        self
    }
}

/// Result returned by the provider on successful tenant provisioning.
///
/// Carries an opaque plugin-private metadata blob that AM persists in
/// `tenant_idp_metadata` and replays on every subsequent `IdP` call for
/// this tenant via [`crate::idp_user::IdpTenantContext::metadata`] and
/// [`IdpDeprovisionTenantRequest::tenant_context`]. The shape of the value
/// is owned entirely by the plugin — AM does not interpret, validate,
/// or namespace it. `None` means the plugin owns no per-tenant state
/// (typical for providers that bind via external configuration or
/// naming convention).
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct IdpProvisionResult {
    pub metadata: Option<Value>,
}

impl IdpProvisionResult {
    /// Construct a result carrying the given opaque metadata blob.
    /// Use [`Default::default`] for the "no metadata returned" path.
    #[must_use]
    pub const fn new(metadata: Option<Value>) -> Self {
        Self { metadata }
    }
}

/// Failure discriminant for `provision_tenant`.
///
/// See gear docs for compensation semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdpProvisionFailure {
    /// AM can prove no `IdP`-side state was retained. Triggers the
    /// compensating TX that deletes the `provisioning` row.
    CleanFailure { detail: String },
    /// Outcome is uncertain; provider may have retained state. The
    /// provisioning reaper compensates asynchronously.
    Ambiguous { detail: String },
    /// Provider does not support the requested provisioning at all.
    /// Surfaces as `idp_unsupported_operation`.
    UnsupportedOperation { detail: String },
    /// Provider rejected the input as malformed/incomplete BEFORE
    /// making any external call. Permanent client error: nothing was
    /// attempted on the provider side, so the saga short-circuits
    /// without a real compensation step (the `provisioning` row is
    /// still cleaned up for repo hygiene). Maps to
    /// `CanonicalError::InvalidArgument` (HTTP 400) — distinct from
    /// `CleanFailure` (which carries the "transient outage" 503
    /// shape) so clients can tell "fix your request" from "retry
    /// later" without parsing the detail string.
    ///
    /// `field` carries the dotted-path reference (e.g.
    /// `"provisioning_metadata.realm_name"`) describing where in the
    /// request body the violation lives. The AM-side boundary maps
    /// this to `CanonicalError::InvalidArgument` and the canonical
    /// envelope surfaces it as `field_violations[0].field` with
    /// `reason = "IDP_INVALID_INPUT"` (the SDK projection's
    /// `AccountManagementError::InvalidArgument`).
    /// `None` means the plugin couldn't localise the violation to a
    /// specific key — the canonical mapping then falls back to the
    /// shared `"provisioning_metadata"` field key.
    InvalidInput {
        detail: String,
        field: Option<String>,
    },
}

impl IdpProvisionFailure {
    /// Stable, snake-case metric-label form of this variant. Used as
    /// the `outcome` label on `am.dependency_health` counter samples
    /// emitted by the create-tenant saga; kept on the SDK type so
    /// producers (impl-side service layer) do not duplicate the
    /// variant → string mapping in match arms.
    #[must_use]
    pub const fn as_metric_label(&self) -> &'static str {
        match self {
            Self::CleanFailure { .. } => "clean_failure",
            Self::Ambiguous { .. } => "ambiguous",
            Self::UnsupportedOperation { .. } => "unsupported_operation",
            Self::InvalidInput { .. } => "invalid_input",
        }
    }

    /// Raw provider-supplied `detail` string carried by every variant.
    /// Consumers (audit pipeline, structured logging, redaction) read
    /// the detail uniformly across all `IdP` failure enums.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::CleanFailure { detail }
            | Self::Ambiguous { detail }
            | Self::UnsupportedOperation { detail }
            | Self::InvalidInput { detail, .. } => detail,
        }
    }
}

impl core::fmt::Display for IdpProvisionFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}: {}", self.as_metric_label(), self.detail())
    }
}

impl core::error::Error for IdpProvisionFailure {}

/// Context passed to [`IdpPluginClient::deprovision_tenant`]
/// during the hard-delete pipeline or the provisioning reaper.
///
/// Carries the unified [`IdpTenantContext`] so the plugin receives the
/// same tenant snapshot (`tenant_id`, `tenant_name`, `tenant_type`,
/// opaque plugin-private `metadata`) as on every user-ops call. The
/// `metadata` field lets the plugin recover its own binding state
/// (realm name, vendor org id, …) before tearing down vendor-side
/// resources, symmetric with how `provision_user` / `list_users` /
/// `deprovision_user` consume it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct IdpDeprovisionTenantRequest {
    pub tenant_context: IdpTenantContext,
}

impl IdpDeprovisionTenantRequest {
    #[must_use]
    pub const fn new(tenant_context: IdpTenantContext) -> Self {
        Self { tenant_context }
    }
}

/// Failure discriminant for `deprovision_tenant`.
///
/// `Terminal` means the tenant cannot be deprovisioned by this
/// provider and the operator must intervene; `Retryable` defers to the
/// next tick; `UnsupportedOperation` is the default path that
/// preserves Phase 1/2 behaviour when no provider plugin is
/// registered. `NotFound` is the "vendor-side already gone" path — AM
/// treats it as a success-equivalent and proceeds with the local DB
/// teardown (see the trait-level doc on idempotency vs typed errors).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdpDeprovisionFailure {
    /// Non-recoverable; logs/audits and skips the tenant this tick.
    Terminal { detail: String },
    /// Transient; defer the tenant to the next retention tick.
    Retryable { detail: String },
    /// Provider does not support deprovisioning at all.
    UnsupportedOperation { detail: String },
    /// Provider reports the target tenant does not exist on its side
    /// (e.g. HTTP 404 / 410 from the vendor SDK). AM treats this as a
    /// success-equivalent — the local DB teardown still runs — and
    /// emits an `outcome=already_absent` metric so the operational
    /// signal is observable distinct from a fresh `compensated`.
    NotFound { detail: String },
}

impl IdpDeprovisionFailure {
    /// Stable, snake-case metric-label form of this variant. Used as
    /// the `outcome` label on `am.dependency_health` counter samples
    /// emitted by the hard-delete pipeline; kept on the SDK type so
    /// producers (impl-side service layer) do not duplicate the
    /// variant → string mapping in match arms.
    #[must_use]
    pub const fn as_metric_label(&self) -> &'static str {
        match self {
            Self::Terminal { .. } => "terminal",
            Self::Retryable { .. } => "retryable",
            Self::UnsupportedOperation { .. } => "unsupported_operation",
            Self::NotFound { .. } => "already_absent",
        }
    }

    /// Raw provider-supplied `detail` string carried by every variant.
    /// Mirrors [`IdpProvisionFailure::detail`] so consumers read the
    /// detail uniformly across all `IdP` failure enums.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Terminal { detail }
            | Self::Retryable { detail }
            | Self::UnsupportedOperation { detail }
            | Self::NotFound { detail } => detail,
        }
    }
}

impl core::fmt::Display for IdpDeprovisionFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}: {}", self.as_metric_label(), self.detail())
    }
}

impl core::error::Error for IdpDeprovisionFailure {}

/// Trait implemented by the deployment-specific `IdP` provider plugin.
///
/// Single combined contract carrying both tenant-lifecycle and
/// user-lifecycle methods. Every method ships a default impl that
/// returns the `UnsupportedOperation` variant for its category, so
/// deployments that ship a partial adapter (tenant-only, user-only,
/// or read-only directory) compile without stubbing every method
/// explicitly.
///
/// # `SecurityContext` parameter
///
/// Every method receives `ctx: &SecurityContext` so the plugin can
/// reach platform services (credential store, secret manager, audit
/// pipeline) on behalf of the caller — e.g. fetching the IdP-side
/// service credentials from credstore keyed by the system or tenant
/// subject. AM forwards the resolver-built request context on
/// REST-driven call sites (`provision_user` / `deprovision_user` /
/// `list_users` and the user-initiated `provision_tenant` /
/// `deprovision_tenant`). For background-driven flows (bootstrap,
/// provisioning reaper, hard-delete retention) AM forwards a stable
/// AM-internal system context minted by one of the per-site
/// factories in `cf-gears-account-management::domain::system_actor`
/// (`for_bootstrap` / `for_provisioning_reaper` / `for_retention_sweep`);
/// the plugin sees `subject_type = "am.system"` and a fixed,
/// hand-picked `subject_id` stable across processes, which it MAY use
/// to switch
/// to a system credstore path. This is an AM-local convention, not a
/// platform-wide standard — other gears calling external services
/// in background flows MAY adopt their own (`<gear>_system_context`)
/// pending a `toolkit-security` canonical helper.
///
/// # Retry, backoff, and rate-limiting are owned by the plugin
///
/// AM does NOT wrap calls into this trait in retry loops, exponential
/// backoff, jittered scheduling, or circuit-breakers. Each AM call
/// site issues exactly one invocation per logical attempt:
///
/// * `provision_tenant` — one call per `create_tenant` saga.
/// * `deprovision_tenant` — at most one call per claimed row per
///   tick, creation or bootstrap attempt (`hard_delete_batch`,
///   `reap_stuck_provisioning` and the compensation of a failed
///   creation or bootstrap all take a 600-second DB lease before
///   invoking the plugin, so two replicas do not call for the same
///   tenant at the same time while the lease holds). A call that takes
///   longer than the lease can meet a second one: another worker takes an
///   expired lease over.
/// * `provision_user` / `update_user` / `deprovision_user` /
///   `list_users` — exactly one call per public REST request (or
///   sibling SDK consumer).
/// * `get_user` — one call per user read, one before a
///   `deprovision_user` to decide whether the tenant has the user, and one
///   when AM settles a deletion whose outcome it does not know.
///
/// Plugins MUST own their transport-level resilience: retries with
/// vendor-appropriate backoff, ratelimit handling, circuit breaking
/// after sustained failure, and any client-side dedup. A `Retryable`
/// return value signals that the plugin has exhausted its own retry
/// budget for this call; AM defers the row to the next reaper /
/// retention tick (default 30 s and 60 s respectively) and re-issues
/// from scratch. A misbehaving plugin that does not ratelimit will
/// see a steady periodic call rate (one per tick), not a thundering
/// herd — but the call frequency is the plugin's to manage.
///
/// # No silent no-op on mutating calls
///
/// `provision_tenant`, `deprovision_tenant`, `provision_user`, and
/// `deprovision_user` MUST NOT silently no-op. A provider that
/// cannot perform a mutating operation MUST return the
/// `UnsupportedOperation` variant for its failure category so AM
/// surfaces `idp_unsupported_operation` (HTTP 501) per PRD section
/// 5.5 and DESIGN section 3.8.
///
/// # Idempotency by error-mapping
///
/// Plugins do NOT need to silently no-op on already-removed tenants.
/// Instead they MUST surface vendor-side "tenant does not exist"
/// responses as [`IdpDeprovisionFailure::NotFound`] (typically HTTP 404
/// or 410 from the vendor SDK). AM's pipelines treat `NotFound` as
/// success-equivalent and proceed with the local DB teardown,
/// emitting an `outcome=already_absent` metric so the operational
/// signal stays observable. This shifts the "is this a re-call?"
/// interpretation from the plugin to AM — plugins map vendor errors
/// 1:1, AM business logic decides what each error means.
///
/// The user-side `deprovision_user` is intentionally simpler:
/// returning `Ok(())` is enough whether the `IdP` actually removed
/// the user on this call or the user was already absent. AM does
/// not distinguish the two cases (no reaper-style counter
/// equivalent exists on the user side; the audit log records the
/// call without branching on removed-vs-absent), so forcing every
/// plugin author to thread an extra return variant only adds noise.
///
/// # `ClientHub` registration
///
/// Plugins register themselves in `ClientHub` as
/// `Arc<dyn IdpPluginClient>`; AM's gear entry-point
/// resolves the plugin via
/// `ctx.client_hub().get::<dyn IdpPluginClient>()` and
/// falls back to a noop provisioner when no plugin is registered (dev
/// / test deployments).
#[async_trait]
pub trait IdpPluginClient: Send + Sync + 'static {
    // ---- Tenant lifecycle -----------------------------------------

    /// Create any `IdP`-side resources for the new tenant.
    ///
    /// Invariants:
    /// * Runs outside any DB transaction.
    /// * MUST NOT silently no-op — provider implementations that
    ///   cannot perform the operation MUST return
    ///   [`IdpProvisionFailure::UnsupportedOperation`].
    /// * Any transport-layer uncertainty MUST be reported as
    ///   [`IdpProvisionFailure::Ambiguous`]; the provider MUST NOT
    ///   pretend a timed-out request succeeded.
    /// * MUST own retry / backoff / rate-limiting policy (see trait-
    ///   level doc). AM issues exactly one call per saga attempt.
    /// * The returned metadata MUST NOT carry the tenant's name: AM keeps
    ///   it until the hard delete, and an erasure does not rewrite it. A
    ///   plugin that keeps the name elsewhere (a realm's display name, say)
    ///   MUST register a principal-lifecycle hook that replaces it on
    ///   [`crate::PrincipalLifecycleEvent::TenantErased`].
    async fn provision_tenant(
        &self,
        ctx: &SecurityContext,
        req: &IdpProvisionTenantRequest,
    ) -> Result<IdpProvisionResult, IdpProvisionFailure> {
        let _ = (ctx, req);
        Err(IdpProvisionFailure::UnsupportedOperation {
            detail: "provision_tenant not implemented".to_owned(),
        })
    }

    /// Tear down `IdP`-side resources attached to the tenant.
    ///
    /// Default impl returns
    /// [`IdpDeprovisionFailure::UnsupportedOperation`]. Providers that
    /// own teardown MUST override this method.
    ///
    /// Invariants:
    /// * MUST map vendor-side "tenant does not exist" responses
    ///   (typically HTTP 404 / 410) to
    ///   [`IdpDeprovisionFailure::NotFound`]. AM uses this signal as a
    ///   success-equivalent — the local DB teardown still proceeds —
    ///   so plugins do NOT need to magic-map "already gone" into
    ///   `Ok(())` themselves. Idempotency by error-mapping is the
    ///   contract.
    /// * MUST own retry / backoff / rate-limiting policy (see trait-
    ///   level doc). AM issues at most one call per reaper /
    ///   retention tick per row (rows are claimed via the same
    ///   600-second DB lease that the retention pipeline uses), so a
    ///   `Retryable` return defers the row to the next tick.
    async fn deprovision_tenant(
        &self,
        ctx: &SecurityContext,
        req: &IdpDeprovisionTenantRequest,
    ) -> Result<(), IdpDeprovisionFailure> {
        let _ = (ctx, req);
        Err(IdpDeprovisionFailure::UnsupportedOperation {
            detail: "deprovision_tenant not implemented".to_owned(),
        })
    }

    // ---- IdpUser lifecycle -------------------------------------------
    // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-contract-trait-surface:p1:inst-trait-user-ops-surface

    /// Provision a user in the supplied tenant scope.
    ///
    /// On success the provider returns the `IdP`-assigned
    /// [`IdpUser`] (the `id` field is the authoritative,
    /// `IdP`-issued user UUID).
    ///
    /// Default impl returns
    /// [`IdpUserOperationFailure::UnsupportedOperation`] so tenant-only
    /// adapters compile without stubbing user methods.
    async fn provision_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpProvisionUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let _ = (ctx, req);
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "provision_user not implemented".to_owned(),
        })
    }

    /// Deprovision a user in the supplied tenant scope. Removes any
    /// active sessions where the provider supports session
    /// revocation.
    ///
    /// Returns `Ok(())` both when the user existed and was removed
    /// and when the user was already absent — the contract is "the
    /// user is gone in this tenant scope after the call". Plugins
    /// MUST map vendor-side "user does not exist" responses
    /// (typically HTTP 404 / 410 from the `IdP` SDK) to `Ok(())`, not
    /// to `Err`, so `DELETE /tenants/{tenant_id}/users/{user_id}`
    /// stays retry-safe per
    /// `cpt-cf-account-management-fr-idp-user-deprovision`. Only a response
    /// about this user is one. A 404 for a missing realm, or one that a proxy
    /// sends in the place of the provider, is
    /// [`IdpUserOperationFailure::Unavailable`]: AM takes `Ok(())` as proof and
    /// removes the access of the user.
    ///
    /// A user of the tenant that the provider does not manage is refused
    /// with [`IdpUserOperationFailure::Rejected`] before anything about it
    /// changes, never reported as `Ok(())`.
    ///
    /// [`IdpUserOperationFailure::Rejected`] and
    /// [`IdpUserOperationFailure::UnsupportedOperation`] promise that nothing
    /// was deleted and nothing will be: AM forgets the deletion, and the user
    /// can be added to user groups again. In any doubt, for example after a
    /// timeout, the answer MUST be [`IdpUserOperationFailure::Unavailable`].
    /// AM treats every other failure in the same way: the user may be gone. It
    /// then asks [`Self::get_user`] five minutes after the call began, so
    /// no request of this call may still be on its way at that time.
    ///
    /// AM calls this method only inside a request of an authorized caller, and
    /// only for a user that [`Self::get_user`] has just returned. A provider
    /// that implements only this method answers every deletion with
    /// "unsupported".
    ///
    /// Default impl returns
    /// [`IdpUserOperationFailure::UnsupportedOperation`].
    async fn deprovision_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpDeprovisionUserRequest,
    ) -> Result<(), IdpUserOperationFailure> {
        let _ = (ctx, req);
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "deprovision_user not implemented".to_owned(),
        })
    }

    /// Read one user of the supplied tenant by id.
    ///
    /// This is the authoritative answer to "is `user_id` a user of this
    /// tenant". AM uses it for single-user reads, before it admits a user
    /// deletion, and to settle one whose outcome is not known. In that case
    /// `NotFound` removes the user from every user group of the tenant, so it
    /// MUST NOT stand for a failed read, nor for a 404 that is not about this
    /// user, see [`Self::deprovision_user`].
    ///
    /// Invariants:
    /// * The work MUST NOT depend on how many users the tenant has. A
    ///   provider that can only enumerate the tenant returns
    ///   [`IdpUserOperationFailure::UnsupportedOperation`] instead of
    ///   enumerating; AM does not fall back to [`Self::list_users`].
    /// * `Ok` vouches for the whole record: the returned id is the requested
    ///   one, the record is bound to exactly this tenant, and it is a user,
    ///   not a service account.
    /// * An absent user, a user of another tenant and a service account are
    ///   all [`IdpUserOperationFailure::NotFound`], so the answer does not
    ///   tell whether the id exists elsewhere.
    /// * A record the provider cannot vouch for is
    ///   [`IdpUserOperationFailure::InvalidRecord`], never `NotFound`. That
    ///   includes a record without any tenant binding, also when it belongs
    ///   to a service account. It tells the caller that the id exists, which
    ///   is acceptable: ids are random, so nobody can search for such records,
    ///   and AM tells it only to a caller who has a permission for the users or
    ///   the members of this tenant. The caller need not administer it.
    ///
    /// Default impl returns
    /// [`IdpUserOperationFailure::UnsupportedOperation`].
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let _ = (ctx, req);
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "get_user not implemented".to_owned(),
        })
    }

    /// List users in the supplied tenant scope, optionally filtered to
    /// a single `user_id`. Cursor-based pagination via
    /// [`crate::IdpUserPagination`]: AM forwards an opaque
    /// `Option<String>` cursor on the request and returns
    /// `toolkit_odata::Page<IdpUser>` whose `page_info.next_cursor` is
    /// the plugin-shaped token for the following page (`None` when
    /// the listing is exhausted).
    ///
    /// At the plugin SPI the cursor is plugin-shaped; AM does not
    /// inspect it on this side. Plugins backed by a SQL store SHOULD
    /// encode a filter hash and a stable sort key (see
    /// [`toolkit_odata::pagination`]) so a client switching `$filter`
    /// mid-pagination receives a deterministic invalid-cursor error
    /// rather than silently jumping pages. The current AM REST surface
    /// narrows the wire-side cursor to `toolkit_odata::CursorV1`; see
    /// [`crate::IdpUserPagination`] for the forward-compat notes on
    /// vendor-native tokens.
    ///
    /// A listing can be narrowed to one user with `$filter = id eq <uuid>`
    /// (constructed at the AM-client side via
    /// [`crate::ListUsersQuery::with_id`]). Both the one-element and the
    /// empty page are success. The empty page is not proof of absence: a
    /// provider may list fewer users than it can read by id. Whether the
    /// tenant has a user is answered by [`Self::get_user`].
    ///
    /// Default impl returns
    /// [`IdpUserOperationFailure::UnsupportedOperation`].
    async fn list_users(
        &self,
        ctx: &SecurityContext,
        req: &IdpListUsersRequest,
    ) -> Result<Page<IdpUser>, IdpUserOperationFailure> {
        let _ = (ctx, req);
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "list_users not implemented".to_owned(),
        })
    }

    /// Apply a JSON Merge Patch to a user's mutable attributes in the
    /// supplied tenant scope.
    ///
    /// On success the provider returns the post-update [`IdpUser`]
    /// projection. The patch semantics are documented on
    /// [`crate::IdpUserPatch`]: omitted fields are left unchanged,
    /// `Some(None)` clears a nullable field, and a `password` value
    /// sets a new credential.
    ///
    /// Unlike `deprovision_user`, this operation MUST NOT treat an
    /// absent user as a success: a patch against a user the provider
    /// cannot find returns [`IdpUserOperationFailure::NotFound`] so the
    /// REST surface can answer `404`. A username rename that collides
    /// with an existing login returns
    /// [`IdpUserOperationFailure::DuplicateUser`]; a rejected password
    /// returns [`IdpUserOperationFailure::PasswordPolicy`].
    ///
    /// Default impl returns
    /// [`IdpUserOperationFailure::UnsupportedOperation`] so tenant-only
    /// and read-only adapters compile without stubbing this method;
    /// mutating providers MUST override it and MUST NOT silently no-op.
    async fn update_user(
        &self,
        ctx: &SecurityContext,
        req: &IdpUpdateUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let _ = (ctx, req);
        Err(IdpUserOperationFailure::UnsupportedOperation {
            detail: "update_user not implemented".to_owned(),
        })
    }
    // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-contract-trait-surface:p1:inst-trait-user-ops-surface

    // ---- Service-account lifecycle ---------------------------------
    // @cpt-begin:cpt-cf-account-management-dod-service-accounts-contract-trait-surface:p1:inst-trait-sa-ops-surface

    /// Provision a confidential `client_credentials`-only client owned
    /// by `req.tenant_context.tenant_id` — a tenant-scoped machine
    /// identity. Issued tokens carry the owning `tenant_id` and a
    /// service-subject `user_type`.
    ///
    /// Implementors **MUST** reject a request whose `req.name` is
    /// already live in the tenant with
    /// [`IdpServiceAccountFailure::InvalidInput`], and **MUST NOT**
    /// resume, reveal, or modify the existing account — including when
    /// that account is a half-created one left behind by an earlier
    /// `Ambiguous` failure. So `(tenant_id, name)` identifies at most
    /// one live account, which is precisely what makes the correlation
    /// step below unambiguous: a name matches one listing entry or none,
    /// never several. See
    /// [`crate::idp_service_account::IdpServiceAccountSummary::name`].
    ///
    /// This check MUST be atomic with respect to concurrent calls: two
    /// concurrent provisions for the same `(tenant_id, name)` MUST NOT
    /// both succeed.
    ///
    /// Recovering from `Ambiguous` therefore starts with correlation,
    /// not with a blind retry: list the tenant and look for the entry
    /// whose `name` equals the submitted one. If it is present the
    /// provision did land, and the caller resolves it by that entry's
    /// `client_id` — either rotate to obtain usable credentials without
    /// deleting, or revoke followed by a fresh provision. If it is
    /// absent, the provision did not land and a plain retry is safe.
    /// Accounts are deleted when their owning tenant is
    /// deprovisioned.
    ///
    /// Rotate is the cheaper of the two recoveries but it is NOT
    /// guaranteed to be available. An `Ambiguous` provision may have
    /// stopped at any stage, and an implementor whose account is only
    /// usable once several stages completed **MAY** reject a rotate
    /// against such an account with
    /// [`IdpServiceAccountFailure::InvalidInput`] rather than hand back
    /// a secret for a partially provisioned identity. Callers MUST
    /// therefore treat `InvalidInput` from the rotate leg as "this one
    /// is not repairable" and fall through to revoke + provision, which
    /// is always available. See `ServiceAccountFacade::rotate_secret` in
    /// the Keycloak adapter for a concrete implementation of that
    /// rejection.
    ///
    /// The secret in the returned
    /// [`IdpServiceAccountCredentials`] is surfaced exactly once —
    /// there is no read-back path, and recovery from loss is a rotate.
    ///
    /// Default impl returns
    /// [`IdpServiceAccountFailure::UnsupportedOperation`] so tenant-
    /// and user-only adapters compile without stubbing the
    /// service-account methods.
    async fn provision_service_account(
        &self,
        ctx: &SecurityContext,
        req: &IdpProvisionServiceAccountRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        let _ = (ctx, req);
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "provision_service_account not implemented".to_owned(),
        })
    }

    /// Regenerate the account's secret; the old one stops working.
    ///
    /// A `client_id` that does not resolve within
    /// `req.tenant_context.tenant_id` MUST be reported as
    /// [`IdpServiceAccountFailure::NotFound`] — AM answers `404`.
    /// Unlike revoke, absence is NOT folded into success: rotating a
    /// account that is not there produced no credential the caller
    /// could use.
    ///
    /// Default impl returns
    /// [`IdpServiceAccountFailure::UnsupportedOperation`].
    async fn rotate_service_account_secret(
        &self,
        ctx: &SecurityContext,
        req: &IdpRotateServiceAccountSecretRequest,
    ) -> Result<IdpServiceAccountCredentials, IdpServiceAccountFailure> {
        let _ = (ctx, req);
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "rotate_service_account_secret not implemented".to_owned(),
        })
    }

    /// Delete the account.
    ///
    /// Idempotency by error-mapping, as on the tenant side: plugins map
    /// a vendor-side "client does not exist" response 1:1 to
    /// [`IdpServiceAccountFailure::NotFound`] rather than magic-mapping
    /// it to `Ok(())`; AM treats that variant as success-equivalent so a
    /// repeated `DELETE` still answers `204`.
    ///
    /// Default impl returns
    /// [`IdpServiceAccountFailure::UnsupportedOperation`].
    async fn revoke_service_account(
        &self,
        ctx: &SecurityContext,
        req: &IdpRevokeServiceAccountRequest,
    ) -> Result<(), IdpServiceAccountFailure> {
        let _ = (ctx, req);
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "revoke_service_account not implemented".to_owned(),
        })
    }

    /// List the tenant's service accounts (no secrets). Backs audit,
    /// management surfaces, and the ambiguous-create reconciliation
    /// path.
    ///
    /// Unpaginated by contract — see
    /// [`IdpListServiceAccountsRequest`]. Each entry carries the
    /// caller-supplied `name`, which implementors MUST report verbatim:
    /// it is what lets a caller correlate an `Ambiguous` provision with
    /// the account it may have produced. Each entry also carries the
    /// account's subject id, under the rules of
    /// [`IdpServiceAccountSummary::subject_id`].
    ///
    /// Default impl returns
    /// [`IdpServiceAccountFailure::UnsupportedOperation`].
    async fn list_service_accounts(
        &self,
        ctx: &SecurityContext,
        req: &IdpListServiceAccountsRequest,
    ) -> Result<Vec<IdpServiceAccountSummary>, IdpServiceAccountFailure> {
        let _ = (ctx, req);
        Err(IdpServiceAccountFailure::UnsupportedOperation {
            detail: "list_service_accounts not implemented".to_owned(),
        })
    }
    // @cpt-end:cpt-cf-account-management-dod-service-accounts-contract-trait-surface:p1:inst-trait-sa-ops-surface
}

#[cfg(test)]
#[path = "idp_tests.rs"]
mod tests;
