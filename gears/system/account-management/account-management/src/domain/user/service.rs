//! `UserService` -- domain orchestrator for tenant-scoped `IdP` user
//! operations.
//!
//! Composes a [`crate::domain::tenant::TenantRepo`] tenant-existence
//! guard with the resolved
//! [`account_management_sdk::IdpPluginClient`] plugin to
//! deliver the three flows defined by FEATURE
//! `idp-user-operations-contract`:
//!
//! * `create_user`  -- `POST /tenants/{tenant_id}/users` (REST drop-in)
//! * `delete_user` -- `DELETE /tenants/{tenant_id}/users/{user_id}`
//! * `list_users`      -- `GET /tenants/{tenant_id}/users`
//!
//! Every method:
//!
//! 1. Resolves `tenant_id` via `TenantRepo::find_by_id`.
//! 2. Rejects non-existent tenants with [`DomainError::NotFound`] and
//!    non-`Active` tenants with [`DomainError::TenantNotActive`] BEFORE any
//!    `IdP` call is issued, satisfying
//!    `cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`.
//! 3. Builds a tenant-scope-bound contract request and forwards it to
//!    the configured [`IdpPluginClient`] per
//!    `cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation`.
//! 4. Maps the SDK [`IdpUserOperationFailure`] variants onto
//!    [`DomainError`] via the redacting boundary helper in
//!    [`crate::domain::idp`].
//!
//! `delete_user` additionally implements the
//! `cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard`
//! rule: `Ok(())` from the plugin is treated as idempotent success
//! regardless of whether the user was actually removed on this call
//! or was already absent — the plugin maps vendor "user does not
//! exist" responses (HTTP 404 / 410) to `Ok(())`, so the DELETE
//! endpoint stays retry-safe per
//! `cpt-cf-account-management-fr-idp-user-deprovision`.
//!
//! Per `cpt-cf-account-management-constraint-no-user-storage` AM
//! persists no user table, projection cache, or membership cache; every
//! read and write of a user is a live pass-through to the `IdP`. The one
//! storage handle the service holds is the record of user deletions
//! ([`crate::domain::user::pending_deprovision`]): an operation marker of
//! ids and times, kept only until the deletion is over, not user data.
// @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-no-local-user-storage:p1:inst-dod-idp-user-operations-contract-no-local-user-storage-service

use std::sync::Arc;

use account_management_sdk::gts::{USER_GROUP_RG_TYPE_CODE, USER_RESOURCE_TYPE};
use account_management_sdk::{
    IdpDeprovisionUserRequest, IdpListUsersRequest, IdpNewUser, IdpPluginClient,
    IdpProvisionUserRequest, IdpTenantContext, IdpUpdateUserRequest, IdpUser, IdpUserFilterField,
    IdpUserOperationFailure, IdpUserPatch, ListUsersQuery, PrincipalLifecycleEvent,
};
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use resource_group_sdk::{ResourceGroupClient, ResourceGroupError};
use std::time::Duration;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_odata::Page;
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, OrderKey, SortDir};
use toolkit_security::AccessScope;
use toolkit_security::{SecurityContext, pep_properties};
use types_registry_sdk::TypesRegistryApi;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::idp::{UserOperationFailureExt, redact_provider_detail};
use crate::domain::metrics::{AM_DEPENDENCY_HEALTH, MetricKind, emit_metric};
use crate::domain::principal_lifecycle::{self, PrincipalLifecycleNotifier};
use crate::domain::tenant::TenantContext;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user::audit;
use crate::domain::user::pending_deprovision::{
    AttemptId, Confirmation, DeletionPhase, PendingDeprovisionRepo,
};
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user_group::audit::RequestedBy;

/// AM username whitespace policy, applied after authorization/tenant guards.
/// Trim in place so oversized input is not cloned before DTO length validation.
fn normalize_username(value: &mut String) {
    value.truncate(value.trim_end().len());
    let leading = value.len() - value.trim_start().len();
    drop(value.drain(..leading));
}

#[cfg(test)]
mod username_normalization_tests {
    use super::normalize_username;

    #[test]
    fn username_normalization_preserves_unicode_boundaries_and_internal_spaces() {
        for (input, expected) in [
            ("", ""),
            (" \t\r\n", ""),
            ("\u{2003}alice \t", "alice"),
            (" \u{44f} ", "\u{44f}"),
            ("\u{2003}al ice\u{2003}", "al ice"),
        ] {
            let mut value = input.to_owned();
            normalize_username(&mut value);
            assert_eq!(value, expected);
        }
    }
}

/// PEP descriptors. The literal type-name duplicates
/// `USER_RESOURCE_TYPE` because `ResourceType.name` is `&'static str`;
/// a cross-check test pins them in sync.
pub(crate) mod pep {
    use super::{ResourceType, pep_properties};
    use account_management_sdk::USER_RESOURCE_TYPE;

    /// Resource declaration for `IdpUser`. AM persists no user table
    /// (per `cpt-cf-account-management-constraint-no-user-storage`),
    /// so the compiled `AccessScope` does NOT clamp any AM-owned
    /// table — its role here is purely the PEP-side allow/deny gate
    /// plus the `InTenantSubtree` predicate the tenant-existence
    /// guard (`resolve_active_tenant`) consults.
    ///
    /// Supported PEP properties:
    ///
    /// * `OWNER_TENANT_ID` — the tenant the `IdP` user belongs to;
    ///   ownership-style policies consume this.
    /// * `RESOURCE_ID` — set to the tenant id (the per-user
    ///   `IdpUser.id` is not policy-visible because users are
    ///   IdP-side primitives, not AM resources). Matches the
    ///   `tenants` entity's `resource_col = "id"` declaration so the
    ///   compiled subtree clamp on `tenants` resolves through this
    ///   property.
    pub const USER: ResourceType = ResourceType::from_static(
        USER_RESOURCE_TYPE,
        &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
    );

    /// Action vocabulary. `get_user` returns one row of what `list_users`
    /// returns, so it shares the `LIST` bucket.
    pub mod actions {
        /// Action name for creating a user.
        pub const CREATE: &str = "create";
        /// Action name for listing or reading users.
        pub const LIST: &str = "list";
        /// Action name for deleting a user.
        pub const DELETE: &str = "delete";
        /// Action name for updating a user.
        pub const UPDATE: &str = "update";
        /// Action name for the question whether a user belongs to the tenant.
        /// The answer says whether a person exists, so `LIST` does not imply
        /// it. See
        /// [`DirectoryService`](crate::domain::directory::service::DirectoryService).
        pub const TENANT_VERIFY: &str = "tenant_verify";

        /// Every action in this vocabulary, in declaration order. The
        /// permission-catalog test asserts one `AuthzPermissionV1` per
        /// `(resource_type, action)` pair drawn from these slices, so an
        /// action that is enforced at a PEP gate but never declared as a
        /// grantable permission fails the test instead of silently
        /// becoming ungrantable. Add new actions here as well as above.
        /// Test-only: nothing in the production path enumerates actions.
        #[cfg(test)]
        pub const ALL: &[&str] = &[CREATE, LIST, DELETE, UPDATE, TENANT_VERIFY];
    }
}

/// The question of [`UserService::authorize`], also for the names of users in
/// the answers of another service: whoever cannot list the users of a tenant
/// gets no name from anywhere.
///
/// Delegates to [`crate::domain::authz::authz_scope`] for the uniform
/// PEP-gate shape. `User` keys both `OWNER_TENANT_ID` and `RESOURCE_ID` on
/// the `IdP` user's owning tenant.
///
/// # Errors
///
/// The errors of [`crate::domain::authz::authz_scope`].
pub(crate) async fn authorize(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    action: &str,
    tenant_id: Uuid,
) -> Result<AccessScope, DomainError> {
    crate::domain::authz::authz_scope(
        enforcer,
        ctx,
        &pep::USER,
        action,
        tenant_id,
        Some(tenant_id),
        |req| req,
    )
    .await
}

/// Central AM domain service for the `IdP` user-operations contract.
/// Pass-through service: no clock seam, no batch-size knobs — the
/// contract has no AM-side lifecycle state.
#[domain_model]
pub struct UserService {
    /// Resolves the tenant of a request and reads one user of it.
    point_read: UserPointRead,
    idp_user: Arc<dyn IdpPluginClient>,
    /// PEP gate run before any `IdP` / RG round trip.
    enforcer: PolicyEnforcer,
    /// RG client for `delete_user` membership cleanup. `None` in
    /// tests that don't exercise the cleanup path; production wiring
    /// always sets it.
    rg_client: Option<Arc<dyn ResourceGroupClient + Send + Sync>>,
    /// Delivers [`PrincipalLifecycleEvent::UserDeprovisioned`] to the
    /// hooks other gears register, so their state keyed by the deleted
    /// user goes with it. `None` in tests that don't exercise delivery;
    /// production wiring always sets it.
    lifecycle: Option<Arc<dyn PrincipalLifecycleNotifier>>,
    /// Record of user deletions, so one that stops on the way can be
    /// finished after the `IdP` no longer has the user, and the links to user
    /// groups go with the user (see
    /// [`crate::domain::user::pending_deprovision`]).
    pending: Arc<dyn PendingDeprovisionRepo>,
    /// Per-deployment listing cap. Defaults to
    /// [`account_management_sdk::IdpUserPagination::MAX_TOP`];
    /// production wiring overrides via [`Self::with_listing_max_top`]
    /// from `cfg.listing.max_top`.
    max_listing_top: u32,
}

/// Per-call RG timeout. Matches `CASCADE_TIMEOUT` so cleanup and
/// cascade share one operator-tunable bound.
#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
const RG_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum user-group rows fetched per `list_groups` page during cleanup.
///
/// Matches `CASCADE_PAGE_SIZE` in `domain::user_groups::cascade`.
const RG_CLEANUP_PAGE_SIZE: u64 = 100;

/// Overall cleanup budget. Tighter than `CASCADE_BUDGET` because
/// cleanup runs on the synchronous `delete_user` request path
/// (user-visible response), not on a background retention tick.
#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
const RG_CLEANUP_BUDGET: Duration = Duration::from_secs(60);

/// How long [`UserService::delete_user`] works for its caller. It is below the limit of
/// its route in the gateway, so that the caller always hears how far the deletion has
/// come.
///
/// The limits of the steps add up to far more: about three minutes for the `IdP` with
/// the default settings of the Keycloak plugin (see
/// [`SETTLE_AFTER`](crate::domain::user::pending_deprovision::SETTLE_AFTER)), up to 70
/// seconds for each of three changes in the database, [`RG_CLEANUP_BUDGET`], and 30
/// seconds for each hook. Nobody waits that long for a request. What is left goes on in
/// the sweep ([`crate::domain::user::retirement`]), after
/// [`SETTLE_AFTER`](crate::domain::user::pending_deprovision::SETTLE_AFTER).
pub const DELETION_LIMIT: Duration = Duration::from_secs(65);

fn out_of_time() -> DomainError {
    DomainError::service_unavailable("the request has reached its time limit")
}

/// Returns `Some(uuid)` when `filter` is exactly a top-level binary
/// `IdpUserFilterField::Id eq ODataValue::Uuid(uuid)` clause —
/// the single-user listing shape produced by [`ListUsersQuery::with_id`].
/// Used by `list_users` to preserve the historical `user_id_filter`
/// defensive guard against plugins that silently ignore the filter and
/// return unrelated rows.
fn extract_top_level_id_eq(filter: Option<&FilterNode<IdpUserFilterField>>) -> Option<Uuid> {
    match filter? {
        FilterNode::Binary {
            field: IdpUserFilterField::Id,
            op: FilterOp::Eq,
            value: ODataValue::Uuid(u),
        } => Some(*u),
        _ => None,
    }
}

/// What a caller hears when the `IdP` was asked to delete a user and did not
/// say what became of it.
pub(super) const OUTCOME_UNKNOWN: &str = "it is not known whether the identity provider has \
     deleted the user; repeat the request to finish the deletion";

/// Whether the provider vouches that the user still exists: see
/// [`IdpPluginClient::deprovision_user`]. Whatever does not say so clearly, a
/// failure of a later SDK version included, leaves the outcome open.
fn nothing_deleted(failure: &IdpUserOperationFailure) -> bool {
    matches!(
        failure,
        IdpUserOperationFailure::Rejected { .. }
            | IdpUserOperationFailure::UnsupportedOperation { .. }
    )
}

/// The error of a deletion whose outcome `failure` leaves open. The text of the
/// failure itself is for another operation and could tell the caller that the
/// user still exists. So only its kind and the digest of its text go to the log.
fn outcome_unknown(
    failure: &IdpUserOperationFailure,
    tenant_id: Uuid,
    user_id: Uuid,
) -> DomainError {
    let (digest, len) = redact_provider_detail(failure.detail());
    tracing::warn!(
        target: "am.idp",
        tenant_id = %tenant_id,
        user_id = %user_id,
        failure = failure.as_metric_label(),
        provider_detail_digest = digest,
        provider_detail_len = len,
        "it is not known whether the IdP has deleted the user; the deletion stays recorded"
    );
    DomainError::service_unavailable(OUTCOME_UNKNOWN)
}

/// Who has done the cleanup after a deletion.
#[domain_model]
enum CleanUp {
    DoneNow,
    /// Another request or the sweep.
    DoneBefore,
}

/// The answer to a request whose user is deleted, and leave the cause in the log: the
/// caller does not hear it.
fn cleanup_pending(cause: DomainError, tenant_id: Uuid, user_id: Uuid) -> DomainError {
    let error = cause.for_log();
    if cause.is_transient() {
        tracing::warn!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            %error,
            "the cleanup after the deletion of a user could not be finished now; the sweep \
             tries again"
        );
    } else {
        tracing::error!(
            target: "am.lifecycle",
            %tenant_id,
            %user_id,
            %error,
            "the cleanup after the deletion of a user cannot be finished; the sweep tries again, \
             but it can fail until somebody has repaired the cause"
        );
    }
    let retry_after = match &cause {
        DomainError::ServiceUnavailable { retry_after, .. } => *retry_after,
        _ => None,
    };
    DomainError::UserCleanupPending {
        retry_after,
        cause: Box::new(cause),
    }
}

/// What [`UserService::delete_user`] has to do.
#[domain_model]
enum Admission {
    /// The user is in the tenant, and this attempt to delete it is recorded.
    Delete { attempt: AttemptId },
    /// The user is gone, and its deletion is unfinished.
    Finish,
    /// The tenant has no such user. The caller must still answer exactly as for
    /// a real deletion, so the response does not tell whether a user id exists
    /// in some other tenant.
    Nothing,
}

impl UserService {
    /// Construct a fully-wired service.
    ///
    /// `pending` is the record of user deletions. It is no option: only the
    /// confirmation there removes the links of a deleted user to user groups.
    ///
    /// The optional [`ResourceGroupClient`] cleanup wiring is set via
    /// [`Self::with_rg_membership_cleanup`] after construction so
    /// existing test fixtures that don't model membership scenarios
    /// can build the service without a fake RG client.
    #[must_use]
    pub fn new(
        tenant_repo: Arc<dyn TenantRepo>,
        idp_user: Arc<dyn IdpPluginClient>,
        types_registry: Arc<dyn TypesRegistryApi>,
        enforcer: PolicyEnforcer,
        pending: Arc<dyn PendingDeprovisionRepo>,
    ) -> Self {
        Self {
            point_read: UserPointRead::new(tenant_repo, Arc::clone(&idp_user), types_registry),
            idp_user,
            enforcer,
            rg_client: None,
            lifecycle: None,
            pending,
            max_listing_top: account_management_sdk::IdpUserPagination::MAX_TOP,
        }
    }

    /// Operator-tunable per-deployment listing cap. The gear
    /// bootstrap passes `cfg.listing.max_top` so the user listing
    /// surface stays uniform with the tenant / conversion / metadata
    /// listing caps.
    #[must_use]
    pub const fn with_listing_max_top(mut self, max_top: u32) -> Self {
        self.max_listing_top = max_top;
        self
    }

    /// Per-deployment `top` cap. The `list_users` REST handler clamps
    /// the caller-supplied `limit` against this ceiling so a
    /// deployment that tightened `cfg.listing.max_top` below the SDK
    /// constructor's absolute ceiling (200) sees the tighter cap take
    /// effect.
    #[must_use]
    pub const fn max_listing_top(&self) -> u32 {
        self.max_listing_top
    }

    /// PEP gate. Calls the platform-side `PolicyEnforcer`, returns
    /// the [`AccessScope`] the tenant-existence guard
    /// (`resolve_active_tenant`) forwards through `toolkit_db`'s
    /// secure builders.
    ///
    /// Mirrors `TenantService::authorize` / `MetadataService::authorize`:
    ///
    /// * `OWNER_TENANT_ID = tenant_id` — the `IdP` user's owning tenant.
    /// * `RESOURCE_ID = tenant_id` — matches `tenants.id` so the PDP-
    ///   emitted `InTenantSubtree` predicate clamps the `tenants`
    ///   read in `resolve_active_tenant` to the caller's subtree.
    /// * `require_constraints(true)` — a PDP returning `decision: true,
    ///   constraints: []` fails closed via `CompileFailed →
    ///   CrossTenantDenied` rather than silently widening the read.
    ///
    /// AM persists no user table; the PEP role here is purely the
    /// allow/deny + tenant-existence-gate subtree clamp.
    async fn authorize(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
    ) -> Result<AccessScope, DomainError> {
        authorize(&self.enforcer, ctx, action, tenant_id).await
    }

    /// Wire the [`ResourceGroupClient`] used by
    /// [`Self::delete_user`] to clean up dangling user-group
    /// memberships referencing the deprovisioned user. Without this,
    /// hard-deleted AM users leave orphaned rows in RG's
    /// `resource_group_membership` table (their `resource_id`
    /// references a non-existent AM user); the next listing of the
    /// containing group would surface a member that is no longer
    /// a valid user.
    ///
    /// Production wiring in `gear.rs` always invokes this builder;
    /// tests that don't exercise the cleanup path skip it and leave
    /// `rg_client = None` so the cleanup branch short-circuits.
    #[must_use]
    pub fn with_rg_membership_cleanup(
        mut self,
        rg_client: Arc<dyn ResourceGroupClient + Send + Sync>,
    ) -> Self {
        self.rg_client = Some(rg_client);
        self
    }

    /// Wire the [`PrincipalLifecycleNotifier`] [`Self::delete_user`] uses to
    /// tell other gears a user is gone. Without it, state other gears keep
    /// for the user — access grants naming them, for instance — outlives
    /// the user as orphans.
    ///
    /// Production wiring in `gear.rs` always invokes this builder; tests
    /// that don't exercise delivery skip it.
    #[must_use]
    pub fn with_principal_lifecycle(
        mut self,
        notifier: Arc<dyn PrincipalLifecycleNotifier>,
    ) -> Self {
        self.lifecycle = Some(notifier);
        self
    }

    // ----------------------------------------------------------------
    // Provision user
    // ----------------------------------------------------------------

    /// Provision a user in `tenant_id` via the configured `IdP` plugin.
    ///
    /// Implements
    /// `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`.
    ///
    /// Guard ordering MUST match
    /// `cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`:
    ///
    /// 1. Load tenant via `tenant_repo.find_by_id`.
    /// 2. Reject `None` with [`DomainError::NotFound`] -- no `IdP` call.
    /// 3. Reject any non-`Active` status with
    ///    [`DomainError::TenantNotActive`] -- no `IdP` call.
    /// 4. Forward to [`IdpPluginClient::provision_user`].
    ///
    /// The actor recorded on the outcome `am.events` line is
    /// `ctx.subject_id()`. AM does not re-validate it — platform
    /// `AuthN` is a precondition per
    /// `cpt-cf-account-management-nfr-authentication-context`.
    ///
    /// # Errors
    ///
    /// * [`DomainError::NotFound`] -- `tenant_id` does not resolve.
    /// * [`DomainError::TenantNotActive`] -- tenant exists but is not
    ///   [`crate::domain::tenant::model::TenantStatus::Active`] (provisioning, suspended, deleted).
    /// * [`DomainError::Validation`] -- payload rejected before the
    ///   `IdP` call: empty / whitespace-only username, invalid profile
    ///   lengths or an email that violates the plain-address policy.
    /// * [`DomainError::ServiceUnavailable`] -- registry or DB failure
    ///   in mandatory tenant-type resolution, independently of DTO validation.
    /// * [`DomainError::IdpUnavailable`] -- transport failure or
    ///   timeout on the `IdP` call.
    /// * [`DomainError::UnsupportedOperation`] -- provider declined
    ///   the operation.
    /// * [`DomainError::Validation`] -- provider rejected the payload
    ///   (duplicate username, vendor-side checks, etc.).
    /// * [`DomainError::Internal`] -- provider returned `Uuid::nil()`
    ///   as the user id (plugin contract violation) or an unknown
    ///   SDK failure variant.
    // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-service
    pub async fn create_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        mut payload: IdpNewUser,
    ) -> Result<IdpUser, DomainError> {
        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-resolve-tenant
        // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-puser
        // PEP gate FIRST: compiles the caller's `SecurityContext`
        // into an `AccessScope` (`InTenantSubtree` predicate rooted
        // at the caller's subtree). A denied caller surfaces as
        // `CrossTenantDenied` BEFORE any IdP / Types Registry round
        // trip. Mirrors the production posture in `TenantService`
        // and `MetadataService`.
        let scope = self.authorize(ctx, pep::actions::CREATE, tenant_id).await?;
        let actor = ctx.subject_id();

        // Tenant existence + status guard runs AFTER the PEP gate so
        // a request against a non-existent / soft-deleted / out-of-
        // scope tenant surfaces as `NotFound` / `Validation` without
        // leaking tenant topology through a payload-shape error.
        let tenant_context = self.resolve_active_tenant(ctx, &scope, tenant_id).await?;
        // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-puser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-resolve-tenant

        // Username whitespace-equivalence is AM policy. Preserve the PEP and
        // active-tenant guards before normalization and fixed DTO validation.
        normalize_username(&mut payload.username);
        if payload.username.is_empty() {
            return Err(DomainError::Validation {
                detail: "create_user: username MUST not be all-whitespace".to_owned(),
            });
        }
        payload
            .validate()
            .map_err(|error| DomainError::Validation {
                detail: format!("create_user: {error}"),
            })?;

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-invoke-contract
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-puser
        // Convert the AM-internal `TenantContext` to the SDK-facing
        // `IdpTenantContext` at the plugin-SPI boundary so internal
        // additions stay out of the public plugin contract.
        let req = IdpProvisionUserRequest::new(IdpTenantContext::from(&tenant_context), payload);
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-puser

        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-puser
        let outcome = self.idp_user.provision_user(ctx, &req).await;
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-puser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-invoke-contract

        match outcome {
            Ok(projection) => {
                // Plugin-contract guard: a `Uuid::nil()` user id is a
                // contract violation. The id flows into `am.events`
                // as the authoritative IdP-issued identifier and into
                // any downstream membership write keyed on it; a nil
                // value would coalesce distinct users into one audit
                // / membership bucket the same way a nil
                // `requested_by` would. Mirrors the `id eq <uuid>`
                // contract-drift gate further down in `list_users`.
                if projection.id.is_nil() {
                    tracing::warn!(
                        target: "am.user.audit",
                        tenant_id = %tenant_id,
                        "create_user: provider returned Uuid::nil() as user id (plugin contract violation)"
                    );
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "create_user: provider returned Uuid::nil() as user id for tenant {tenant_id} (plugin contract violation)"
                        ),
                        cause: None,
                    });
                }
                // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-success-return
                // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-puser
                // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-user-projection-schema:p1:inst-dod-user-projection-schema-puser
                // Response-side schema validation is intentionally NOT performed:
                // AM trusts the plugin's published projection contract. A
                // response-side fence would either break the listing on a single
                // drifted field or silently drop bad rows — both worse than the
                // contract-trust posture.
                // Only the Ok arm emits am.events; failure correlation lives on
                // am.idp warn lines so downstream consumers grouping by event
                // count successes, not attempts.
                tracing::info!(
                    target: "am.events",
                    event = "user_provisioned",
                    tenant_id = %tenant_id,
                    user_id = %projection.id,
                    actor_uuid = %actor,
                    outcome = "ok",
                    "am user provisioned"
                );
                Ok(projection)
                // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-user-projection-schema:p1:inst-dod-user-projection-schema-puser
                // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-puser
                // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-success-return
            }
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-provider-error-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-unavailable-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-unavailable-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-provider-error-return
            Err(failure) => Err(failure.into_domain_error(tenant_id)),
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-provider-error-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-unavailable-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-unavailable-branch
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-provider-error-branch
        }
    }
    // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-provision-user:p1:inst-flow-puser-service

    // ----------------------------------------------------------------
    // Deprovision user
    // ----------------------------------------------------------------

    /// Deprovision `user_id` in `tenant_id` via the configured `IdP`
    /// plugin. Idempotent: an already-absent user returns `Ok(())`.
    ///
    /// Implements
    /// `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`
    /// and the
    /// `cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard`
    /// rule.
    ///
    /// The idempotency guard is fully delegated to the plugin: plugins
    /// MUST map vendor "user does not exist" responses to `Ok(())` so
    /// AM observes a uniform success regardless of whether the user
    /// was actually removed on this call or was already gone.
    /// `UnsupportedOperation` passes through unchanged. After `Unavailable`
    /// nobody knows whether the user is gone, and the error says so with
    /// [`OUTCOME_UNKNOWN`], per
    /// `cpt-cf-account-management-dod-idp-user-operations-contract-deprovision-idempotency`.
    ///
    /// The order is: a point read of the user, the record of the attempt, the
    /// `IdP`, the links to user groups, the Resource Group cleanup, the
    /// principal-lifecycle hooks and the completion of the record (see
    /// [`crate::domain::user::pending_deprovision`]). A user the tenant does
    /// not have -- one from another tenant, or one already fully deleted --
    /// returns the same `Ok(())`, so the response reveals nothing, but
    /// nothing else happens: no `IdP` call, no membership cleanup, and no
    /// principal-lifecycle event, which would otherwise tell other gears to
    /// drop the state of a user that still exists. If a deletion of that user
    /// is recorded and unfinished, the call goes on with it after the `IdP`:
    /// the point read has shown that the user is gone.
    ///
    /// When the `IdP` refuses for good, the record goes and the user keeps its
    /// links. When its answer leaves open what has happened, the record stays:
    /// the user keeps its links and cannot be added to a group. A repeated
    /// call or the sweep ([`crate::domain::user::retirement`]) ends that.
    ///
    /// It ends after [`DELETION_LIMIT`]. What is not done by then is an error,
    /// as if it had failed.
    ///
    /// # Errors
    ///
    /// * [`DomainError::NotFound`] -- `tenant_id` does not resolve.
    /// * [`DomainError::TenantNotActive`] -- tenant exists but is not
    ///   [`crate::domain::tenant::model::TenantStatus::Active`].
    /// * [`DomainError::ServiceUnavailable`] -- GTS Types Registry or
    ///   DB transport failure inside `resolve_active_tenant`, or the record of
    ///   an earlier deletion could not be read.
    /// * [`DomainError::Aborted`] or [`DomainError::ServiceUnavailable`] --
    ///   the deletion could not be recorded, because too many changes were in
    ///   progress. The `IdP` still had the user a moment before, and was not
    ///   asked to delete it.
    /// * [`DomainError::UserCleanupPending`] -- the user is deleted, and
    ///   anything that comes after it has failed: its confirmation could not be
    ///   recorded, Resource Group or a hook is not available, or a hook has
    ///   failed for good. The deletion stays recorded. A repeated call or the
    ///   sweep goes on from there.
    /// * [`DomainError::IdpUnavailable`] -- transport failure or
    ///   timeout on the point read. The `IdP` was not asked to delete the user.
    /// * [`DomainError::ServiceUnavailable`] with [`OUTCOME_UNKNOWN`] --
    ///   every failure of the deletion itself but the next two. The user may
    ///   be gone, and the deletion stays recorded.
    /// * [`DomainError::UnsupportedOperation`] -- provider declined
    ///   the operation. The user still exists.
    /// * [`DomainError::Validation`] -- provider rejected the request. The
    ///   user still exists.
    /// * [`DomainError::Internal`] -- on the point read: the provider cannot
    ///   verify the record of the user, or unknown SDK failure variant
    ///   (catch-all in the internal failure-mapping helper). Or a failure of the
    ///   database that waiting does not help against. The `IdP` was not asked to
    ///   delete the user.
    ///
    /// Where the `IdP` was not asked, that is said of this call. An earlier one can
    /// have deleted the user.
    // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-service
    pub async fn delete_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        let until = Instant::now() + DELETION_LIMIT;
        let admitted = tokio::time::timeout_at(until, self.admit(ctx, tenant_id, user_id));
        let (tenant_context, admission) = admitted.await.unwrap_or_else(|_elapsed| {
            Err(DomainError::service_unavailable(
                "the request has reached its time limit, and the identity provider was not asked \
                 to delete the user",
            ))
        })?;
        let attempt = match admission {
            Admission::Delete { attempt } => attempt,
            Admission::Finish => return self.finish_deletion(ctx, tenant_id, user_id, until).await,
            Admission::Nothing => return Ok(()),
        };

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-invoke-contract
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-duser
        // Convert internal `TenantContext` → SDK `IdpTenantContext` at
        // the plugin-SPI boundary.
        let req = IdpDeprovisionUserRequest::new(IdpTenantContext::from(&tenant_context), user_id);
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-duser
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-duser
        let outcome = tokio::time::timeout_at(until, self.idp_user.deprovision_user(ctx, &req));
        let outcome = outcome.await.unwrap_or_else(|_elapsed| {
            Err(IdpUserOperationFailure::Unavailable {
                detail: "the request has reached its time limit".to_owned(),
            })
        });
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-duser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-invoke-contract

        match outcome {
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-absent-branch
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-absent-return
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-branch-removed
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-return-removed
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-absent-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-idempotency-check
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-idempotent-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-success-return
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-duser
            // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-deprovision-idempotency:p1:inst-dod-deprovision-idempotency-service
            // Plugin maps vendor "user does not exist" responses to
            // `Ok(())` itself; AM observes a single success arm
            // regardless of removed-vs-absent provenance. A plugin that
            // reports the absence as a failure all the same has said
            // explicitly that the user is gone.
            Ok(()) | Err(IdpUserOperationFailure::NotFound { .. }) => {
                self.finish_deletion(ctx, tenant_id, user_id, until).await
            }
            // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-deprovision-idempotency:p1:inst-dod-deprovision-idempotency-service
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-duser
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-success-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-idempotent-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-idempotency-check
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-absent-branch
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-return-removed
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-branch-removed
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-absent-return
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-absent-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-unavailable-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-provider-error-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-unavailable-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-provider-error-return
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-branch-failure
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-return-failure
            // "Non-absent failure" arms of the idempotency guard: error
            // correlation lives on `am.idp` warn lines emitted by
            // [`UserOperationFailureExt::into_domain_error`]. Only a refusal
            // that vouches for the user passes through.
            Err(failure) if nothing_deleted(&failure) => {
                self.withdraw_attempt(tenant_id, user_id, attempt, until)
                    .await;
                Err(failure.into_domain_error(tenant_id))
            }
            Err(failure) => Err(outcome_unknown(&failure, tenant_id, user_id)),
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-return-failure
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard:p1:inst-algo-dig-other-branch-failure
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-provider-error-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-unavailable-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-provider-error-branch
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-unavailable-branch
        }
    }
    // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-service

    // ----------------------------------------------------------------
    // Update user
    // ----------------------------------------------------------------

    /// Apply a JSON Merge Patch to `user_id`'s mutable attributes in
    /// `tenant_id` via the configured `IdP` plugin. The `IdP` remains
    /// the source of truth; AM orchestrates the saga (empty-patch guard
    /// -> PEP gate -> tenant scope -> username normalisation -> SDK
    /// DTO validation of supplied fields -> `IdP` call -> nil-id
    /// guard) and persists nothing per
    /// `cpt-cf-account-management-constraint-no-user-storage`.
    ///
    /// The patch semantics are documented on [`IdpUserPatch`]: omitted
    /// fields are unchanged, `Some(None)` clears a nullable profile
    /// field, and a `password` value sets a new credential. Unlike
    /// `delete_user`, an absent user is NOT folded into success — the
    /// provider surfaces [`account_management_sdk::IdpUserOperationFailure::NotFound`]
    /// which AM maps to [`DomainError::UserNotFound`] (HTTP 404).
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] -- empty patch; a username rename
    ///   that is all-whitespace or over the length cap; a profile field
    ///   outside its DTO bounds or violating email syntax; a provider payload
    ///   rejection (incl. rejected password).
    /// * [`DomainError::UserAlreadyExists`] -- a username rename
    ///   collided with an existing login (HTTP 409).
    /// * [`DomainError::IdpFieldNotWritable`] -- the provider refused one
    ///   or more patched attributes as `IdP`-managed and not overridable
    ///   (HTTP 400, carrying every offending field as its own
    ///   `field_violations[].field` with `reason =
    ///   "IDP_MANAGED_FIELD"`). Distinct from
    ///   [`DomainError::UnsupportedOperation`], which means the provider
    ///   implements no `update_user` at all.
    /// * [`DomainError::UserNotFound`] -- the `IdP` reports the target
    ///   user absent in this tenant scope (HTTP 404).
    /// * [`DomainError::NotFound`] -- `tenant_id` does not resolve.
    /// * [`DomainError::ServiceUnavailable`] -- GTS Types Registry / DB
    ///   transport failure inside `resolve_active_tenant` or the patch
    ///   validator.
    /// * [`DomainError::IdpUnavailable`] -- transport failure or timeout
    ///   on the `IdP` call.
    /// * [`DomainError::UnsupportedOperation`] -- provider declined the
    ///   operation.
    /// * [`DomainError::Internal`] -- provider returned `Uuid::nil()`
    ///   (plugin contract violation) or an unknown SDK failure variant.
    // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-service
    pub async fn update_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
        mut patch: IdpUserPatch,
    ) -> Result<IdpUser, DomainError> {
        // Reject an all-`None` patch before any PEP / IdP round trip:
        // a no-field PATCH carries no intent and must not issue an IdP
        // call. Mirrors `TenantService::update_tenant`'s empty guard.
        if patch.is_empty() {
            return Err(DomainError::Validation {
                detail: "update_user: patch is empty; at least one field required".to_owned(),
            });
        }

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-resolve-tenant
        // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-uuser
        // PEP gate FIRST, then tenant existence + status guard — same
        // security ordering as create_user / delete_user.
        let scope = self.authorize(ctx, pep::actions::UPDATE, tenant_id).await?;
        let actor = ctx.subject_id();
        let tenant_context = self.resolve_active_tenant(ctx, &scope, tenant_id).await?;
        // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-uuser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-resolve-tenant

        // Normalize only a supplied username; clears and omitted fields retain
        // their patch meaning. The SDK validates every supplied profile value.
        if let Some(username) = patch.username.as_mut() {
            normalize_username(username);
            if username.is_empty() {
                return Err(DomainError::Validation {
                    detail: "update_user: username MUST not be all-whitespace".to_owned(),
                });
            }
        }
        patch.validate().map_err(|error| DomainError::Validation {
            detail: format!("update_user: {error}"),
        })?;

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-invoke-contract
        // Convert internal `TenantContext` → SDK `IdpTenantContext` at
        // the plugin-SPI boundary.
        let req =
            IdpUpdateUserRequest::new(IdpTenantContext::from(&tenant_context), user_id, patch);
        let outcome = self.idp_user.update_user(ctx, &req).await;
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-invoke-contract

        match outcome {
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-success-return
            Ok(projection) => {
                // Plugin-contract guard: a `Uuid::nil()` user id is a
                // contract violation (mirrors create_user). The id
                // flows into `am.events` as the authoritative IdP-issued
                // identifier; a nil value would coalesce distinct users
                // into one audit bucket.
                if projection.id.is_nil() {
                    tracing::warn!(
                        target: "am.user.audit",
                        tenant_id = %tenant_id,
                        "update_user: provider returned Uuid::nil() as user id (plugin contract violation)"
                    );
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "update_user: provider returned Uuid::nil() as user id for tenant {tenant_id} (plugin contract violation)"
                        ),
                        cause: None,
                    });
                }
                tracing::info!(
                    target: "am.events",
                    event = "user_updated",
                    tenant_id = %tenant_id,
                    user_id = %projection.id,
                    actor_uuid = %actor,
                    outcome = "ok",
                    "am user updated"
                );
                Ok(projection)
            }
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-success-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-provider-error-return
            // Absent target user is a 404 for update (NOT folded into
            // success the way `deprovision_user` treats an absent user).
            // Pre-empt the shared failure mapping here — where `user_id`
            // is in scope — so the canonical envelope carries the precise
            // resource identifier.
            Err(IdpUserOperationFailure::NotFound { .. }) => Err(DomainError::UserNotFound {
                detail: format!("user {user_id} not found in tenant {tenant_id}"),
                resource: user_id.to_string(),
            }),
            // All other failure categories share the redact + warn
            // mapping in [`UserOperationFailureExt::into_domain_error`].
            Err(failure) => Err(failure.into_domain_error(tenant_id)),
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-provider-error-return
        }
    }
    // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-update-user:p1:inst-flow-uuser-service

    // ----------------------------------------------------------------
    // List users
    // ----------------------------------------------------------------

    /// Fetch a single user by id from `tenant_id` through the `IdP`
    /// plugin's point read, [`IdpPluginClient::get_user`]. The cost does
    /// not depend on the size of the tenant, and there is no fallback to a
    /// listing: a provider without the point read is reported as such.
    ///
    /// User profile mutation is exposed through [`Self::update_user`]
    /// as a pure pass-through to the `IdP` (AM persists nothing per
    /// `cpt-cf-account-management-adr-idp-user-identity-source-of-truth`).
    /// This method is the read-side projection; the full user surface is
    /// the lifecycle saga (`create_user` / `update_user` / `delete_user`)
    /// plus the read side (`get_user` / `list_users`).
    ///
    /// # Errors
    ///
    /// * [`DomainError::NotFound`] -- `tenant_id` does not resolve.
    /// * [`DomainError::UserNotFound`] -- the tenant has no such user.
    /// * [`DomainError::TenantNotActive`] -- tenant exists but is not
    ///   [`crate::domain::tenant::model::TenantStatus::Active`].
    /// * [`DomainError::ServiceUnavailable`] -- GTS Types Registry or
    ///   DB transport failure inside `resolve_active_tenant`.
    /// * [`DomainError::IdpUnavailable`] -- transport failure or timeout.
    /// * [`DomainError::UnsupportedOperation`] -- the provider has no
    ///   point read.
    /// * [`DomainError::Internal`] -- the provider holds a record it cannot
    ///   vouch for, or returned a record with another id.
    pub async fn get_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<IdpUser, DomainError> {
        // Same guard order as `list_users`: PEP first, then the tenant.
        let scope = self.authorize(ctx, pep::actions::LIST, tenant_id).await?;
        let tenant_context = self.resolve_active_tenant(ctx, &scope, tenant_id).await?;
        self.point_read.require(ctx, &tenant_context, user_id).await
    }

    /// List users in `tenant_id` via the configured `IdP` plugin.
    /// A top-level `$filter = id eq <uuid>` clause (the shape produced
    /// by [`ListUsersQuery::with_id`]) narrows the listing to one user. An
    /// empty page then means that the provider does not list the user. Only
    /// [`Self::get_user`] proves that the tenant does not have it.
    ///
    /// Implements
    /// `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] -- pagination shape: `cursor`
    ///   present or `top != 1` combined with the `id eq <uuid>` filter
    ///   shape (the filtered listing has at most one row, so there is
    ///   nothing to page through).
    /// * [`DomainError::NotFound`] -- `tenant_id` does not resolve.
    /// * [`DomainError::TenantNotActive`] -- tenant exists but is not
    ///   [`crate::domain::tenant::model::TenantStatus::Active`].
    /// * [`DomainError::ServiceUnavailable`] -- GTS Types Registry or
    ///   DB transport failure inside `resolve_active_tenant`.
    /// * [`DomainError::IdpUnavailable`] -- transport failure or
    ///   timeout. NO stale projection is served per
    ///   `cpt-cf-account-management-principle-idp-agnostic`.
    /// * [`DomainError::UnsupportedOperation`] -- provider declined
    ///   the operation.
    /// * [`DomainError::Validation`] -- provider rejected the request.
    /// * [`DomainError::Internal`] -- provider returned a row that
    ///   does not match the `id eq <uuid>` filter (contract-drift
    ///   guard) or an unknown SDK failure variant.
    // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-service
    pub async fn list_users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ListUsersQuery,
    ) -> Result<Page<IdpUser>, DomainError> {
        let ListUsersQuery {
            pagination,
            filter,
            order,
            ..
        } = query;
        let single_user_id: Option<Uuid> = extract_top_level_id_eq(filter.as_ref());
        // PEP gate FIRST. `get_user` asks for the same `LIST` action, so
        // one policy decision governs both reads. The compiled scope
        // clamps the tenant-existence guard below.
        let scope = self.authorize(ctx, pep::actions::LIST, tenant_id).await?;

        // Tenant existence + status guard runs after PEP so a request
        // against a non-existent / soft-deleted / out-of-scope tenant
        // surfaces as `NotFound` / `Validation` without leaking
        // tenant topology through a pagination-shape error.
        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-resolve-tenant
        // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-luser
        let tenant_context = self.resolve_active_tenant(ctx, &scope, tenant_id).await?;
        // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-luser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-resolve-tenant

        // When the filter is exactly a top-level `id eq <uuid>` clause
        // the page has at most one row. Reject cursor/top>1: a
        // continuation cursor can step past that row; top>1 lets a vendor that
        // ignores the filter return unrelated rows and surface a caller
        // bug as Internal 500 instead of Validation 400.
        if single_user_id.is_some() {
            if pagination.cursor().is_some() {
                return Err(DomainError::Validation {
                    detail: "list_users: cursor MUST be absent when filtering by `id eq` \
                        (the filtered list has at most one user and is not paginated)"
                        .to_owned(),
                });
            }
            if pagination.top() != 1 {
                return Err(DomainError::Validation {
                    detail: "list_users: top MUST be 1 when filtering by `id eq` (the \
                        filtered list has at most one user and is not paginated)"
                        .to_owned(),
                });
            }
        }

        // Inject default order + `id ASC` tiebreaker before SPI
        // dispatch. Plugins receive a deterministic ordering even when
        // the caller supplied none, and any caller-supplied order gets
        // a stable tiebreaker so cursor continuations are well-defined.
        let effective_order = order
            .unwrap_or_else(|| {
                ODataOrderBy(vec![OrderKey {
                    field: "username".into(),
                    dir: SortDir::Asc,
                }])
            })
            .ensure_tiebreaker("id", SortDir::Asc);

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-invoke-contract
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-luser
        // Convert internal `TenantContext` → SDK `IdpTenantContext` at
        // the plugin-SPI boundary.
        let req = {
            let mut base =
                IdpListUsersRequest::new(IdpTenantContext::from(&tenant_context), pagination);
            if let Some(f) = filter {
                base = base.with_filter(f);
            }
            base.with_order(effective_order)
        };
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-package-request-luser
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-luser
        let outcome = self.idp_user.list_users(ctx, &req).await;
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-invoke-luser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-invoke-contract

        match outcome {
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-success-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-project
            // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-luser
            Ok(page) => {
                // Provider contract guard: surface `id eq` filter drift
                // as Internal 500 — a caller takes the row for the
                // user it asked for, so silent drift is
                // security-relevant.
                if let Some(filter_id) = single_user_id
                    && (page.items.len() > 1 || page.items.iter().any(|u| u.id != filter_id))
                {
                    let bad_ids: Vec<Uuid> = page.items.iter().map(|u| u.id).collect();
                    tracing::warn!(
                        target: "am.user.audit",
                        tenant_id = %tenant_id,
                        requested_user_id = %filter_id,
                        returned_ids = ?bad_ids,
                        count = page.items.len(),
                        "list_users: provider violated `$filter=id eq <uuid>` contract"
                    );
                    return Err(DomainError::Internal {
                        diagnostic: format!(
                            "list_users: provider returned {} item(s) for \
                             `$filter=id eq {filter_id}`; expected at most 1 \
                             item with matching id",
                            page.items.len()
                        ),
                        cause: None,
                    });
                }
                // Response-side schema validation is intentionally NOT performed
                // (see `create_user` for the rationale).
                Ok(page)
            }
            // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-success-return-luser
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-project
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-success-return
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-unavailable-branch
            // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-unavailable-return
            Err(failure) => Err(failure.into_domain_error(tenant_id)),
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-unavailable-return
            // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-unavailable-branch
        }
    }
    // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-list-users:p1:inst-flow-luser-service

    // ----------------------------------------------------------------
    // Helpers
    // ----------------------------------------------------------------

    /// The [`TenantContext`] of an active tenant, see
    /// [`UserPointRead::resolve_tenant`].
    async fn resolve_active_tenant(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<TenantContext, DomainError> {
        self.point_read.resolve_tenant(ctx, scope, tenant_id).await
    }

    // ----------------------------------------------------------------
    // Principal-lifecycle delivery post user-deprovision
    // ----------------------------------------------------------------

    /// Everything of `delete_user` before the `IdP` is asked to delete the user.
    async fn admit(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(TenantContext, Admission), DomainError> {
        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-resolve-tenant
        // @cpt-begin:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-duser
        let scope = self.authorize(ctx, pep::actions::DELETE, tenant_id).await?;
        let tenant_context = self.resolve_active_tenant(ctx, &scope, tenant_id).await?;
        // @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation:p1:inst-dod-authenticated-tenant-scoped-invocation-duser
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-resolve-tenant

        // @cpt-begin:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-membership-check
        // Membership gate: see `admit_deletion`. A user this tenant does
        // not have gets the same `Ok(())` as a real deletion, and nothing
        // else happens.
        let admission = self
            .admit_deletion(ctx, &tenant_context, tenant_id, user_id)
            .await?;
        // @cpt-end:cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user:p1:inst-flow-duser-membership-check
        Ok((tenant_context, admission))
    }

    /// Decide what `delete_user` does with `user_id`, recording the attempt
    /// when the user is in the tenant.
    ///
    /// The caller is authorized on `tenant_id`, not on the user, and an
    /// `IdP` answers `Ok(())` both for a user it removed and for one this
    /// tenant never had (a user of another tenant is skipped, and in a
    /// dedicated realm it is simply absent). Deciding after the delete is
    /// therefore impossible, so decide first: a user present in the tenant
    /// gets its deletion recorded before the `IdP` is asked to delete it;
    /// for an absent user the call goes on only while the record says that
    /// its deletion is unfinished. Users do not move between tenants, so
    /// the answer cannot change between this check and the delete.
    async fn admit_deletion(
        &self,
        ctx: &SecurityContext,
        tenant_context: &TenantContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Admission, DomainError> {
        if self
            .point_read
            .find(ctx, tenant_context, user_id)
            .await?
            .is_some()
        {
            let attempt = AttemptId::issue();
            self.pending
                .begin(tenant_id, user_id, attempt, &ctx.into())
                .await?;
            return Ok(Admission::Delete { attempt });
        }
        let recorded = self.pending.find(tenant_id, user_id).await?;
        if recorded.is_some_and(|deletion| deletion.phase != DeletionPhase::Completed) {
            return Ok(Admission::Finish);
        }
        tracing::info!(
            target: "am.events",
            event = "user_deprovision_skipped",
            tenant_id = %tenant_id,
            user_id = %user_id,
            actor_uuid = %ctx.subject_id(),
            "user is not in this tenant and no deletion of it is unfinished; nothing to do"
        );
        Ok(Admission::Nothing)
    }

    /// The user is gone. Do everything that follows, for the caller of the
    /// request, unless another request or the sweep has done it already.
    ///
    /// # Errors
    ///
    /// Only [`DomainError::UserCleanupPending`], whatever has gone wrong.
    async fn finish_deletion(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
        until: Instant,
    ) -> Result<(), DomainError> {
        let requested_by = Some(RequestedBy::from(ctx));
        let line = |event, text| audit::line(event, tenant_id, user_id, requested_by.clone(), text);
        let clean_up = async {
            // The rest can take a while, and the sweep may have to do it.
            let audit = line(
                audit::CONFIRMED,
                "the identity provider has deleted the user; the cleanup and the hooks follow",
            );
            let requested_by = requested_by.clone();
            let confirmed = self
                .pending
                .confirmed(tenant_id, user_id, requested_by, audit);
            if confirmed.await? == Confirmation::CompletedBefore {
                return Ok(CleanUp::DoneBefore);
            }
            self.clean_up_after(ctx, tenant_id, user_id).await?;
            Ok(CleanUp::DoneNow)
        };
        let clean_up = tokio::time::timeout_at(until, clean_up).await;
        match clean_up.unwrap_or_else(|_elapsed| Err(out_of_time())) {
            Ok(CleanUp::DoneNow) => {}
            Ok(CleanUp::DoneBefore) => return Ok(()),
            Err(cause) => return Err(cleanup_pending(cause, tenant_id, user_id)),
        }
        let audit = line(audit::DEPROVISIONED, "am user deprovisioned");
        // The line belongs to the end of the deletion. Whoever completes the
        // record writes it, this request or the sweep, and so there is one.
        let completed = self.pending.completed(tenant_id, user_id, audit);
        let completed = tokio::time::timeout_at(until, completed).await;
        if let Err(err) = completed.unwrap_or_else(|_elapsed| Err(out_of_time())) {
            // Nothing is left to do for the caller. The sweep repeats the
            // idempotent cleanup once, completes the record and writes the line.
            tracing::warn!(
                target: "am.events",
                tenant_id = %tenant_id,
                user_id = %user_id,
                actor_uuid = %ctx.subject_id(),
                error = %err.for_log(),
                "could not complete the record of a finished user deletion"
            );
        }
        Ok(())
    }

    /// The Resource Group cleanup and then the hooks of other gears, for a user
    /// that is gone and has no links to user groups any more.
    ///
    /// The hooks come after AM's own cleanup and never hear of a user that
    /// still exists. Both steps are idempotent: after a failure the caller
    /// repeats both, and every hook gets the event again.
    ///
    /// # Errors
    ///
    /// The error of the step that failed.
    pub(super) async fn clean_up_after(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        self.cleanup_user_group_memberships(ctx, tenant_id, user_id)
            .await?;
        self.notify_user_deprovisioned(ctx, tenant_id, user_id)
            .await
    }

    /// The `IdP` has deleted nothing. A failure only logs, because the caller
    /// must get the reason of the `IdP`. The sweep finds the user later and
    /// forgets the deletion then.
    async fn withdraw_attempt(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
        until: Instant,
    ) {
        let refused = self.pending.refused(tenant_id, user_id, attempt);
        let refused = tokio::time::timeout_at(until, refused).await;
        match refused.unwrap_or_else(|_elapsed| Err(out_of_time())) {
            Ok(true) => {}
            Ok(false) => tracing::info!(
                target: "am.lifecycle",
                %tenant_id,
                %user_id,
                "another attempt or the sweep has gone on with a user deletion that the identity \
                 provider has refused, and its record is left to them"
            ),
            Err(err) => tracing::warn!(
                target: "am.events",
                tenant_id = %tenant_id,
                user_id = %user_id,
                error = %err.for_log(),
                "could not remove the record of a refused user deletion"
            ),
        }
    }

    /// Deliver [`PrincipalLifecycleEvent::UserDeprovisioned`] to the
    /// registered hooks. A no-op when no notifier is wired.
    async fn notify_user_deprovisioned(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        let Some(lifecycle) = self.lifecycle.as_ref() else {
            return Ok(());
        };
        let event = PrincipalLifecycleEvent::UserDeprovisioned { tenant_id, user_id };
        lifecycle
            .notify(ctx, &event)
            .await
            .map_err(|err| principal_lifecycle::into_domain_error(&event, err))
    }

    // ----------------------------------------------------------------
    // RG-membership cleanup post user-deprovision
    // ----------------------------------------------------------------

    /// Remove every RG user-group membership row that references the
    /// deprovisioned user as a member. Closes the orphaned-row gap
    /// left by AM hard-deleting a user while RG still holds rows
    /// pointing at it.
    ///
    /// Short-circuits on `rg_client = None` (test fixtures that don't
    /// model membership scenarios). Runs under the CALLER's `ctx`
    /// (VHP-190): the caller that deleted the user authorizes clearing
    /// its RG memberships, which keeps this read off the elevated
    /// system-actor PDP path. Only the sweep, which has no caller, passes
    /// a context of the `system_actor` factories.
    ///
    /// Two-step, tenant-scoped by construction:
    ///
    /// 1. `list_groups($filter = tenant_id eq T AND type eq USER_GROUP_RG_TYPE_CODE)`
    ///    — drain all pages → `Vec<group_id>`. Listing groups (not
    ///    memberships) is what clamps the cleanup to a single tenant:
    ///    `ResourceGroup` carries `tenant_id` directly, whereas
    ///    `ResourceGroupMembership` does not, so a membership-keyed
    ///    listing cannot express a tenant filter without joining
    ///    through `group_id`.
    /// 2. Remove links for the AM user type family in each
    ///    group. `NotFound` is idempotent success —
    ///    the user simply isn't a member of that group, or a peer
    ///    cleanup tick has already removed the row.
    ///
    /// Symmetric with `domain::user_groups::cascade::cascade_inner`,
    /// which also lists tenant-scoped user-groups and then dispatches
    /// per-group cleanup. The whole body is wrapped in a single
    /// [`tokio::time::timeout`] (`RG_CLEANUP_BUDGET`) so a tenant with
    /// pathologically many user-groups cannot pin the deprovision
    /// request future indefinitely.
    ///
    /// # Errors
    ///
    /// * [`DomainError::ServiceUnavailable`] -- RG transport failure or a
    ///   conflict in it, per-call timeout, or overall-budget exceeded. The user has
    ///   already been removed from `IdP`; a retry finds the record of the
    ///   deletion and repeats the cleanup against the still-orphaned RG
    ///   rows. The mapping to AIP-193
    ///   `ServiceUnavailable` (HTTP 503) matches other RG-failure
    ///   call sites (cascade hook, resource ownership checker) so
    ///   the dependency-health signal is uniform across AM.
    /// * [`DomainError::Internal`] -- RG refused the call, for example because
    ///   the policy forbids it, had an internal error, or gave an `OData`
    ///   cursor that cannot be decoded. Waiting does not help against these,
    ///   see [`cleanup_failure`].
    async fn cleanup_user_group_memberships(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        let Some(rg) = self.rg_client.as_ref() else {
            return Ok(());
        };
        let body = cleanup_inner(rg.as_ref(), ctx, tenant_id, user_id);
        match tokio::time::timeout(RG_CLEANUP_BUDGET, body).await {
            Ok(res) => res,
            Err(_elapsed) => {
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "resource_group"),
                        ("op", "user_cleanup_memberships"),
                        ("outcome", "budget_exceeded"),
                    ],
                );
                Err(DomainError::service_unavailable(format!(
                    "resource-group: cleanup of memberships for deprovisioned user {user_id} in \
                     tenant {tenant_id} exceeded overall budget of {}s",
                    RG_CLEANUP_BUDGET.as_secs()
                )))
            }
        }
    }
}

/// The error of a call to Resource Group that has failed during the cleanup. `what`
/// says which one.
///
/// The sweep tries again after each of them. But a refusal, for example by the policy,
/// is there again until somebody has repaired the cause. So it must not look like an
/// outage that passes.
fn cleanup_failure(err: &ResourceGroupError, what: &str) -> DomainError {
    let text = format!("resource-group: {what}: {err}");
    match err {
        ResourceGroupError::PermissionDenied { .. }
        | ResourceGroupError::InvalidArgument { .. }
        | ResourceGroupError::Internal { .. } => DomainError::internal(text),
        ResourceGroupError::NotFound { .. }
        | ResourceGroupError::AlreadyExists { .. }
        | ResourceGroupError::FailedPrecondition { .. }
        | ResourceGroupError::Aborted { .. }
        | ResourceGroupError::Other { .. } => DomainError::service_unavailable(text),
    }
}

/// Inner cleanup body — extracted so the overall budget timeout in
/// [`UserService::cleanup_user_group_memberships`] can wrap it as one
/// future.
///
/// Lists every user-group in the tenant, then issues one
/// `remove_resource_memberships` for the AM user type family per
/// listed group. `NotFound` on remove is idempotent (the user
/// wasn't a member of that group); every other error goes through
/// [`cleanup_failure`], and the caller's retry path re-enters the flow.
async fn cleanup_inner(
    rg: &(dyn ResourceGroupClient + Send + Sync),
    sys_ctx: &SecurityContext,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<(), DomainError> {
    let user_id_str = user_id.to_string();
    let groups = list_tenant_user_groups(rg, sys_ctx, tenant_id, user_id).await?;

    let mut removed: usize = 0;
    let mut already_gone: usize = 0;
    for group_id in &groups {
        // The trait boundary is `CanonicalError` (ADR 0005); project the
        // inner result into the typed SDK view so the `NotFound`
        // idempotent arm dispatches as before.
        let outcome = tokio::time::timeout(
            RG_CLEANUP_TIMEOUT,
            rg.remove_resource_memberships(sys_ctx, *group_id, USER_RESOURCE_TYPE, &user_id_str),
        )
        .await
        .map(|r| r.map_err(ResourceGroupError::from));
        match outcome {
            Err(_elapsed) => {
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "resource_group"),
                        ("op", "user_cleanup_remove_membership"),
                        ("outcome", "timeout"),
                    ],
                );
                return Err(DomainError::service_unavailable(format!(
                    "resource-group: timeout removing user {user_id} from group {group_id} \
                     during deprovision cleanup"
                )));
            }
            Ok(Err(ResourceGroupError::NotFound { .. })) => {
                // Either the user was never a member of this group,
                // or a peer cleanup tick removed the row between our
                // list and remove calls. Idempotent success — emit
                // a distinct outcome so the metric distinguishes "we
                // removed it" from "it wasn't there".
                already_gone += 1;
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "resource_group"),
                        ("op", "user_cleanup_remove_membership"),
                        ("outcome", "already_gone"),
                    ],
                );
            }
            Ok(Err(e)) => {
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "resource_group"),
                        ("op", "user_cleanup_remove_membership"),
                        ("outcome", "error"),
                    ],
                );
                tracing::warn!(
                    target: "am.events",
                    tenant_id = %tenant_id,
                    user_id = %user_id,
                    group_id = %group_id,
                    error = %e,
                    "RG user-group membership cleanup failed during user deprovision; \
                     orphaned membership row pending retry"
                );
                return Err(cleanup_failure(
                    &e,
                    &format!(
                        "failed to remove user {user_id} from group {group_id} during \
                         deprovision cleanup"
                    ),
                ));
            }
            Ok(Ok(())) => {
                removed += 1;
            }
        }
    }

    emit_metric(
        AM_DEPENDENCY_HEALTH,
        MetricKind::Counter,
        &[
            ("target", "resource_group"),
            ("op", "user_cleanup_memberships"),
            ("outcome", "success"),
        ],
    );
    tracing::debug!(
        target: "am.user_groups",
        tenant_id = %tenant_id,
        user_id = %user_id,
        groups_listed = groups.len(),
        memberships_removed = removed,
        already_gone,
        "deprovision cleanup completed"
    );

    Ok(())
}

/// Drain every user-group in `tenant_id`, paginated by `CursorV1`.
///
/// Filters `tenant_id eq T AND type eq USER_GROUP_RG_TYPE_CODE` so
/// the result set is tenant-clamped at the source. `user_id` is
/// included in error diagnostics only; the listing itself is
/// per-tenant, not per-user.
async fn list_tenant_user_groups(
    rg: &(dyn ResourceGroupClient + Send + Sync),
    sys_ctx: &SecurityContext,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<Vec<Uuid>, DomainError> {
    let filter = Expr::And(
        Box::new(Expr::Compare(
            Box::new(Expr::Identifier("tenant_id".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::Uuid(tenant_id))),
        )),
        Box::new(Expr::Compare(
            Box::new(Expr::Identifier("type".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::String(
                USER_GROUP_RG_TYPE_CODE.to_owned(),
            ))),
        )),
    );

    let mut all_ids = Vec::new();
    let mut cursor: Option<CursorV1> = None;
    loop {
        let mut query = ODataQuery::default()
            .with_limit(RG_CLEANUP_PAGE_SIZE)
            .with_filter(filter.clone());
        if let Some(c) = cursor.take() {
            query = query.with_cursor(c);
        }

        let page =
            match tokio::time::timeout(RG_CLEANUP_TIMEOUT, rg.list_groups(sys_ctx, &query)).await {
                Err(_elapsed) => {
                    emit_metric(
                        AM_DEPENDENCY_HEALTH,
                        MetricKind::Counter,
                        &[
                            ("target", "resource_group"),
                            ("op", "user_cleanup_list_groups"),
                            ("outcome", "timeout"),
                        ],
                    );
                    return Err(DomainError::service_unavailable(format!(
                        "resource-group: timeout listing user-groups for deprovisioned user \
                         {user_id} in tenant {tenant_id}"
                    )));
                }
                Ok(Err(e)) => {
                    emit_metric(
                        AM_DEPENDENCY_HEALTH,
                        MetricKind::Counter,
                        &[
                            ("target", "resource_group"),
                            ("op", "user_cleanup_list_groups"),
                            ("outcome", "error"),
                        ],
                    );
                    return Err(cleanup_failure(
                        &e.into(),
                        &format!(
                            "failed to list user-groups for deprovisioned user {user_id} in \
                             tenant {tenant_id}"
                        ),
                    ));
                }
                Ok(Ok(p)) => p,
            };

        all_ids.extend(page.items.into_iter().map(|g| g.id));

        match page.page_info.next_cursor {
            Some(token) => {
                cursor = Some(CursorV1::decode(&token).map_err(|e| DomainError::Internal {
                    diagnostic: format!(
                        "resource-group: invalid cursor from list_groups during \
                         user-deprovision cleanup ({user_id} in {tenant_id}): {e}"
                    ),
                    cause: None,
                })?);
            }
            None => break,
        }
    }

    Ok(all_ids)
}

// @cpt-end:cpt-cf-account-management-dod-idp-user-operations-contract-no-local-user-storage:p1:inst-dod-idp-user-operations-contract-no-local-user-storage-service
