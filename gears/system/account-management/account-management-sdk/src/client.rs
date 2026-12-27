//! Public inter-gear client trait for the Account Management gear.
//!
//! [`AccountManagementClient`] is the single seam other gears and
//! plugins call into to drive AM's tenant, user, service-account,
//! user-group, and metadata surfaces. Consumers obtain it from `ClientHub`:
//!
//! ```ignore
//! let client = ctx.client_hub().get::<dyn AccountManagementClient>()?;
//! let tenant = client.get_tenant(&sec_ctx, tenant_id).await?;
//! ```
//!
//! # Uniform `SecurityContext` posture
//!
//! Every public method on this trait takes a [`SecurityContext`]; the
//! impl-side service layer compiles the caller-supplied context into
//! an [`AccessScope`] via `PolicyEnforcer::access_scope_with` and
//! forwards that scope through the storage seam. Callers never
//! construct an `AccessScope` directly. This is the same posture
//! [`resource_group_sdk::ResourceGroupClient`] uses on every method;
//! both SDKs avoid leaking PDP-output shapes through their public
//! contract.
//!
//! # Conversion surface is intentionally absent
//!
//! `request_conversion` / `cancel` / `reject` / `approve` /
//! `list_inbound_for_parent` / `list_own_for_tenant` live on
//! `ConversionService` in the impl crate but are not yet plumbed
//! through this trait — their DTOs
//! (`ConversionRequest`, `ConversionCaller`, `ConversionStatus`,
//! `TargetMode`, `ListConversionsQuery`, …) have not been hoisted
//! into the SDK yet, and inter-gear Rust consumers of the
//! conversion lifecycle do not exist outside the (future) REST
//! handler. They will join `AccountManagementClient` once the
//! conversion DTO move lands. Until then the REST handler depends on
//! the impl crate directly for conversion endpoints.
//!
//! # Tenant metadata surface
//!
//! Five PEP-gated methods (`get_metadata`, `resolve_metadata`,
//! `list_metadata`, `upsert_metadata`, `delete_metadata`) drive the AM
//! tenant-metadata feature. The listing surface follows the
//! `resource-group-sdk` convention — callers supply a
//! [`toolkit_odata::ODataQuery`] (filter / order / cursor / select)
//! and AM returns a [`toolkit_odata::Page<MetadataEntry>`]. The cursor
//! is AM-owned ([`toolkit_odata::CursorV1`]) and the wire envelope is
//! identical to the one `resource-group-sdk::list_groups` /
//! `list_types` already use.
//!
//! `get_metadata` and `resolve_metadata` are deliberately separate
//! operations: `get_metadata` reads the row attached to a single
//! tenant (404 on miss), while `resolve_metadata` walks up the
//! ancestor chain honouring `self_managed` barriers and
//! `OverrideOnly` policy (returns `None` on a legitimate miss).

use async_trait::async_trait;
use gts::GtsTypeId;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use toolkit_canonical_errors::CanonicalError;

use crate::idp_service_account::{IdpServiceAccountCredentials, IdpServiceAccountSummary};
use crate::idp_user::{IdpNewUser, IdpUser, IdpUserPatch, ListUsersQuery};
use crate::metadata::{MetadataEntry, UpsertMetadataRequest};
use crate::tenant::{CreateTenantRequest, Tenant, UpdateTenantRequest};
use crate::user_group::{
    self, CreateUserGroupRequest, UpdateUserGroupRequest, UserGroup, UserGroupDeletion,
    UserGroupWriteOptions,
};
use crate::user_group_membership::{MembershipSelector, UserGroupMember, UserGroupMembership};

/// Public inter-gear client trait for the Account Management gear.
///
/// See the gear docstring for the uniform `SecurityContext`
/// posture and the deferred-surface notes (conversion).
///
/// # Error envelope
///
/// Per [ADR 0005][adr] every fallible method returns
/// `Result<_, CanonicalError>`. The single authoritative AIP-193 ladder
/// (`From<DomainError> for CanonicalError`) lives in the impl crate's
/// `infra::sdk_error_mapping`; this trait surfaces that envelope
/// unchanged. Consumers may propagate it, or opt into the typed
/// [`AccountManagementError`](crate::AccountManagementError) projection
/// (`From<CanonicalError>`) for flat dispatch — see its gear docs for
/// the dispatch table and the three integration patterns.
///
/// [adr]: https://github.com/constructorfabric/gears-rust/blob/main/docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md
#[async_trait]
pub trait AccountManagementClient: Send + Sync + 'static {
    // -----------------------------------------------------------------
    // Tenant CRUD — PEP-gated inside the impl by `TenantService::authorize`
    // -----------------------------------------------------------------

    /// Create a child tenant under `input.parent_id`. Implements the
    /// three-step create-tenant saga (insert provisioning row -> `IdP`
    /// `provision_tenant` -> activation finalisation) with full
    /// compensation on each branch failure. Names are trimmed and checked via
    /// [`CreateTenantRequest::validate`] before writes or provider calls; the
    /// Tenant resource schema is not read for fixed command validation.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- caller is not authorized to
    ///   create a tenant under `parent_id`.
    /// * `InvalidArgument` (HTTP 400) -- parent missing / inactive or
    ///   outside the caller's scope (answered as a missing one),
    ///   invalid normalized name, target type incompatible, depth ceiling exceeded.
    /// * `Unimplemented` (HTTP 501) -- the configured `IdP` plugin
    ///   reports the operation as unsupported.
    /// * `ServiceUnavailable` (HTTP 503) -- the `IdP` or the database gives no
    ///   answer. The saga takes back what it has begun, and the provisioning
    ///   reaper later removes what is left. When it was the database, the tenant
    ///   can exist all the same: look for it before you repeat the call.
    async fn create_tenant(
        &self,
        ctx: &SecurityContext,
        input: CreateTenantRequest,
    ) -> Result<Tenant, CanonicalError>;

    /// Read a tenant by id. Returns the live tenant row projected to
    /// [`Tenant`]. AM-internal `Provisioning` rows surface as
    /// `NotFound` (they are not part of the SDK contract). Soft-deleted
    /// tenants **are** returned — with `status == Deleted` and
    /// `deleted_at` set to the soft-delete timestamp — so callers can
    /// observe the tombstone during the retention window. Callers that
    /// want to ignore soft-deleted rows match on `status` themselves.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- caller has no scope to read
    ///   this tenant.
    /// * `NotFound` (HTTP 404) -- tenant does not exist, is
    ///   `Provisioning`, or sits outside the caller's PDP-compiled
    ///   subtree.
    async fn get_tenant(&self, ctx: &SecurityContext, id: Uuid) -> Result<Tenant, CanonicalError>;

    /// List direct children of `parent_id`. The listing is
    /// **direct-only** (`WHERE tenants.parent_id = :parent_id`) — full
    /// subtree walks go through the tenant-closure layer, not this
    /// surface. The PDP-compiled scope clamps the result to the
    /// caller's subtree; self-managed children sitting behind a
    /// closure barrier (`barrier = 1`) are excluded unless the caller
    /// explicitly holds a barrier-penetrating scope.
    ///
    /// Filtering / ordering / cursor pagination go through `query`
    /// (`$filter`, `$orderby`, `$top`, `$cursor`). The filterable
    /// column set is declared by [`crate::TenantInfoQuery`]; callers
    /// may filter on `status`, `tenant_type_uuid`, `self_managed`,
    /// `created_at`, `updated_at`. Path-scoped `parent_id` is NOT a
    /// filter column; the listing surface is always scoped to a
    /// single parent.
    ///
    /// When `query` does not mention `status`, the repo layer ANDs
    /// `status IN (Active, Suspended)` so soft-deleted rows stay
    /// hidden by default. Callers wanting to see deleted rows pass
    /// `$filter=status eq 'deleted'` explicitly (string form matching
    /// the [`crate::TenantStatus`] serde rename).
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) / `NotFound` (HTTP 404) -- see
    ///   [`Self::get_tenant`].
    /// * `InvalidArgument` (HTTP 400) -- `$filter` / `$orderby`
    ///   references a column not declared in
    ///   [`crate::TenantInfoQuery`], or cursor token rejected by the
    ///   [`toolkit_odata::CursorV1`] validator (filter-hash mismatch,
    ///   truncated token, order-mismatch).
    async fn list_children(
        &self,
        ctx: &SecurityContext,
        parent_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<Tenant>, CanonicalError>;

    /// PATCH-style update on the mutable tenant fields. An empty
    /// patch is rejected as `InvalidArgument`.
    ///
    /// `status` is **not** mutable through this method — use
    /// [`Self::suspend_tenant`] / [`Self::unsuspend_tenant`] for the
    /// `Active` ↔ `Suspended` flip and [`Self::delete_tenant`] for
    /// soft-delete. Calling `update_tenant` on an already-deleted
    /// tenant surfaces as `FailedPrecondition` (the row is read-only
    /// during the retention window).
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::get_tenant`].
    /// * `InvalidArgument` (HTTP 400) -- empty patch, name validation
    ///   failure under [`UpdateTenantRequest::validate`] after trimming.
    /// * `FailedPrecondition` (HTTP 400) -- target tenant is in
    ///   `Deleted` status (read-only during retention).
    async fn update_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
        patch: UpdateTenantRequest,
    ) -> Result<Tenant, CanonicalError>;

    /// Transition `id` from `Active` to `Suspended`. Calling on an
    /// already-`Suspended` tenant is an idempotent no-op and returns
    /// the same tenant projection. `Deleted` tenants are rejected as
    /// `FailedPrecondition` (lifecycle is terminal during retention).
    ///
    /// The status of a managed tenant is its parent's to change: the
    /// caller must be allowed to update the parent as well. A
    /// self-managed tenant changes its own.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- also when the parent of a
    ///   managed tenant is outside the caller's scope.
    /// * `NotFound` -- see [`Self::get_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- target tenant is in
    ///   `Deleted` status.
    async fn suspend_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// Transition `id` from `Suspended` back to `Active`. Calling on
    /// an already-`Active` tenant is an idempotent no-op. `Deleted`
    /// tenants are rejected as `FailedPrecondition`. Who may call it is
    /// as for [`Self::suspend_tenant`].
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::suspend_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- target tenant is in
    ///   `Deleted` status.
    async fn unsuspend_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// Schedule a soft-delete of `tenant_id`. The tenant transitions
    /// to `Deleted` with `deleted_at` stamped to the current wall-clock
    /// (which also starts the retention timer — the sweep runs at
    /// `deleted_at + retention_window`); the retention sweep performs
    /// the `IdP`-side deprovision + hard-delete asynchronously.
    ///
    /// **Idempotent**. Calling on a tenant that is already in
    /// `Deleted` status returns the existing tombstone (with the
    /// original `deleted_at`) without re-dispatching the preflight
    /// checks, the resource-group probe, or the DB write — the
    /// retention timer is not restarted.
    ///
    /// Refuses the root tenant, tenants with non-deleted children,
    /// tenants with active resource-group memberships, and tenants that
    /// still have a user group.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::get_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- tenant has children OR
    ///   active resource references OR is the platform root.
    /// * `ServiceUnavailable` (HTTP 503) -- a dependency or the database gives
    ///   no answer, or too many changes are waiting. If the error has a time to
    ///   wait, nothing was changed. If it has none, the tenant can be deleted
    ///   already: the answer of the database to the change got lost, or AM could
    ///   not read the tenant once more after it. The request can be repeated in
    ///   both cases.
    async fn delete_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    // -----------------------------------------------------------------
    // IdpUser CRUD — PEP-gated inside the impl by `UserService::authorize`
    // -----------------------------------------------------------------

    /// Provision a user inside `tenant_id` via the configured `IdP`
    /// plugin. The plugin owns the user-side identity primitives;
    /// AM orchestrates tenant/type guards, username normalization and
    /// [`IdpNewUser::validate`] before the provider call and [`IdpUser`] projection.
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- caller is not authorised to
    ///   create users on `tenant_id`.
    /// * `NotFound` (HTTP 404) -- `tenant_id` does not resolve, is
    ///   soft-deleted, or sits outside the caller's PDP-compiled
    ///   subtree.
    /// * `InvalidArgument` (HTTP 400) -- payload validation failure
    ///   (username trim / max length, profile field length, etc.) OR
    ///   the `IdP` plugin rejected the request.
    /// * `Unimplemented` (HTTP 501) -- `IdP` plugin declined the
    ///   operation.
    /// * `ServiceUnavailable` (HTTP 503) -- mandatory tenant-type/DB resolution or `IdP` transport failure.
    async fn create_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        payload: IdpNewUser,
    ) -> Result<IdpUser, CanonicalError>;

    /// Fetch a single user by id from `tenant_id` with
    /// [`crate::IdpPluginClient::get_user`], a point read of the configured
    /// `IdP` plugin. It does not go through [`Self::list_users`] and does not
    /// fall back to it, so the two can disagree about a user that is bound to
    /// the tenant but that the provider does not list. Use this method to
    /// learn whether the tenant has a user.
    ///
    /// Profile mutation is exposed through [`Self::update_user`] as a
    /// pure pass-through to the `IdP` (AM persists nothing per
    /// `cpt-cf-account-management-adr-idp-user-identity-source-of-truth`);
    /// this method is the read-side projection only.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- as on [`Self::create_user`].
    /// * `NotFound` (HTTP 404) -- the tenant as on [`Self::create_user`], or
    ///   the tenant has no such user. A user of another tenant and a service
    ///   account read the same as an absent user.
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, or the
    ///   `IdP` plugin rejected the request.
    /// * `Internal` (HTTP 500) -- the provider has a record with this id but
    ///   cannot verify its tenant, its type or its id. The user is not
    ///   absent, a retry does not help, and the record has to be repaired in
    ///   the `IdP`.
    /// * `Unimplemented` (HTTP 501) -- the `IdP` plugin has no point read. AM
    ///   cannot delete a user through such a plugin either.
    /// * `ServiceUnavailable` (HTTP 503) -- mandatory tenant-type/DB
    ///   resolution or `IdP` transport failure.
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<IdpUser, CanonicalError>;

    /// List users in `tenant_id` via the configured `IdP` plugin.
    /// `$filter = id eq <uuid>` (via [`crate::ListUsersQuery::with_id`])
    /// narrows the listing to one user: the empty page is a success, NOT
    /// `NotFound`. It says that the provider does not list the user, not
    /// that the tenant does not have it; ask [`Self::get_user`] for that.
    ///
    /// When the filter has that shape the AM seam enforces
    /// `pagination.top == 1` and `pagination.cursor == None` so the
    /// filtered listing has at most one row; either violation surfaces as
    /// `InvalidArgument`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- as on
    ///   [`Self::create_user`].
    /// * `InvalidArgument` -- tenant is not `Active`, pagination
    ///   contract violated, or `IdP` plugin rejected the request.
    /// * `Unimplemented` / `ServiceUnavailable` -- as on
    ///   [`Self::create_user`].
    async fn list_users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ListUsersQuery,
    ) -> Result<Page<IdpUser>, CanonicalError>;

    /// Deprovision a user from `tenant_id` via the configured `IdP`
    /// plugin. When the `IdP` has deleted the user, AM removes its links to
    /// user groups and lets the principal-lifecycle hooks of other gears clean
    /// up. Vendor-side "user already gone" responses are mapped to success by
    /// the plugin layer (idempotent contract).
    ///
    /// After an error a repeated call goes on from where the deletion stopped.
    /// When it is not known whether the `IdP` has deleted the user, the user
    /// keeps its links and cannot be added to a group. If nobody repeats the
    /// call, AM asks the `IdP` after about five minutes whether the user still
    /// exists. It never deletes a user on its own.
    ///
    /// A call ends after 65 seconds at the latest. What is not done by then is an
    /// error, as if it had failed.
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- as on
    ///   [`Self::create_user`].
    /// * `InvalidArgument` -- one of two. The tenant is not active, and this says
    ///   nothing about the user: an earlier call can have deleted it. Or the
    ///   provider has refused the deletion, and the user still exists.
    /// * `Aborted` (HTTP 409, `SERIALIZATION_CONFLICT`) -- other changes in
    ///   the tenant kept the database busy, so the deletion could not be
    ///   recorded. Nothing was deleted, and the request can be repeated.
    /// * `ServiceUnavailable` (HTTP 503) -- one of three. The request can be
    ///   repeated after each of them.
    ///   * With the reason
    ///     [`USER_DELETED_CLEANUP_PENDING`](crate::reason::unavailable::USER_DELETED_CLEANUP_PENDING):
    ///     the user is deleted, and something that follows has failed or takes
    ///     too long, also when a hook of another gear has failed for good. AM
    ///     goes on with it by itself.
    ///   * The outcome at the `IdP` is not known, after any failure of the
    ///     deletion that does not vouch for the user. The detail says so.
    ///   * Neither of these. It comes from before this call asked the `IdP` to
    ///     delete the user, as on [`Self::create_user`], and says nothing about
    ///     the user, whom an earlier call can have deleted. Only if the detail
    ///     says that too many changes are waiting, nothing was deleted.
    /// * `Internal` (HTTP 500) -- this call has not asked the `IdP` to delete
    ///   the user. As a rule the `IdP` has a record of the user that it cannot
    ///   vouch for, so the user still exists. An internal failure of AM has the
    ///   same category and says nothing about the user.
    /// * `Unimplemented` -- as on [`Self::create_user`].
    async fn delete_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), CanonicalError>;

    /// Apply a JSON Merge Patch to a user's mutable attributes in
    /// `tenant_id` via the configured `IdP` plugin. The `IdP` remains
    /// the source of truth; AM orchestrates the saga (tenant guard ->
    /// fixed SDK DTO validation of supplied fields -> `IdP` plugin call ->
    /// projection back to [`IdpUser`]) and persists nothing.
    ///
    /// The patch semantics are documented on [`IdpUserPatch`]: omitted
    /// fields are unchanged, `Some(None)` clears a nullable profile
    /// field, and a `password` value sets a new credential. An
    /// all-empty patch is rejected.
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- caller is not authorised to
    ///   update users on `tenant_id`.
    /// * `NotFound` (HTTP 404) -- `tenant_id` does not resolve, sits
    ///   outside the caller's PDP-compiled subtree, or the `IdP`
    ///   reports the target user as absent.
    /// * `InvalidArgument` (HTTP 400) -- empty patch, profile-field
    ///   validation failure (profile bounds / plain-address email policy), an attempt to clear
    ///   the required `username`, a rejected password, or the `IdP`
    ///   plugin rejected the request.
    /// * `AlreadyExists` (HTTP 409) -- a username rename collided with
    ///   an existing login.
    /// * `Unimplemented` (HTTP 501) -- `IdP` plugin does not support
    ///   user updates.
    /// * `ServiceUnavailable` (HTTP 503) -- mandatory tenant-type/DB resolution or `IdP` transport failure.
    async fn update_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
        patch: IdpUserPatch,
    ) -> Result<IdpUser, CanonicalError>;

    // -----------------------------------------------------------------
    // Service accounts — PEP-gated inside the impl by `ServiceAccountService`
    // -----------------------------------------------------------------

    // @cpt-begin:cpt-cf-account-management-dod-service-accounts-contract-trait-surface:p1:inst-dod-sa-am-client-trait-surface
    /// Create a tenant-scoped machine identity and return its credentials.
    /// The client secret is returned only by this operation and
    /// [`Self::rotate_service_account_secret`]; callers must persist it
    /// immediately because AM provides no credential read-back method.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` — the caller cannot create service accounts
    ///   for `tenant_id`.
    /// * `NotFound` — the tenant is absent or outside the caller's scope.
    /// * `InvalidArgument` — the tenant is inactive, AM boundary validation
    ///   failed, or the provider rejected the requested name/scopes.
    /// * `Aborted` — creation may have landed at the provider; reconcile by
    ///   calling [`Self::list_service_accounts`] rather than blindly retrying.
    /// * `Unimplemented` — the configured `IdP` does not support service accounts.
    /// * `ServiceUnavailable` — a clean provider or platform dependency failure.
    async fn create_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        name: String,
        scopes: Vec<String>,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError>;

    /// List every service account owned by `tenant_id`. The entries never
    /// contain credentials; `name` is the correlation key for reconciling an
    /// ambiguous create, and `subject_id` is the id to assign a role to.
    async fn list_service_accounts(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Vec<IdpServiceAccountSummary>, CanonicalError>;

    /// Generate and return a new secret for the tenant-owned `client_id`.
    /// The old secret is invalid after a successful return. An absent or
    /// foreign account returns `NotFound`; an uncertain mutation returns
    /// `Aborted` and must not be blindly retried.
    async fn rotate_service_account_secret(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        client_id: &str,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError>;

    /// Revoke the tenant-owned `client_id`. Account absence is folded into
    /// success, making repeated revocation idempotent. Tenant absence still
    /// returns `NotFound`, and an uncertain provider mutation returns
    /// `Aborted` rather than simulated success.
    async fn revoke_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        client_id: &str,
    ) -> Result<(), CanonicalError>;
    // @cpt-end:cpt-cf-account-management-dod-service-accounts-contract-trait-surface:p1:inst-dod-sa-am-client-trait-surface

    // -----------------------------------------------------------------
    // User groups — PEP-gated inside the impl by `UserGroupService`
    // -----------------------------------------------------------------
    //
    // Each method has a default body, so that a client written before user
    // groups existed still compiles.

    /// Create a user group in `tenant_id`. AM issues the id. The new group is
    /// active and has version 1.
    ///
    /// With an [`idempotency_key`](UserGroupWriteOptions::idempotency_key), a
    /// repeated request returns the group as it was created, also after a
    /// rename.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- the caller may not create user
    ///   groups.
    /// * `NotFound` (HTTP 404) -- the tenant does not exist or is outside the
    ///   caller's scope, or a repeated request has created a group that the
    ///   scope does not cover any more.
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, the name
    ///   breaks the rules of [`CreateUserGroupRequest::name`], or the
    ///   idempotency key is not valid.
    /// * `FailedPrecondition` (HTTP 400) -- the deployment does not use the
    ///   user groups of AM (`USER_GROUPS_DISABLED`). A repeated request still
    ///   gets its first answer.
    /// * `Aborted` (HTTP 409) -- another group of the tenant has the name in
    ///   any letter case (`GROUP_NAME_TAKEN`), the idempotency key belongs to
    ///   another request (`IDEMPOTENCY_KEY_REUSED`), or database contention
    ///   outlasted the retries (`SERIALIZATION_CONFLICT`).
    /// * `ServiceUnavailable` (HTTP 503) -- the policy service or the database
    ///   is not available, or too many changes are waiting. If the text says that
    ///   the change may have been made, the answer of the database got lost: send
    ///   the request again with the same idempotency key, or read what is stored.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn create_user_group(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        input: CreateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<UserGroup, CanonicalError> {
        let _ = (ctx, tenant_id, input, options);
        Err(user_group::not_implemented())
    }

    /// Read one user group, also while it is being deleted.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `ServiceUnavailable` -- as on
    ///   [`Self::create_user_group`].
    /// * `NotFound` (HTTP 404) -- the tenant or the group does not exist or is
    ///   outside the caller's scope. A hidden group gives the same error as an
    ///   absent one.
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn get_user_group(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<UserGroup, CanonicalError> {
        let _ = (ctx, tenant_id, group_id);
        Err(user_group::not_implemented())
    }

    /// List the user groups of `tenant_id` that the caller may see, ordered
    /// by name and then by id unless `query` asks for another order.
    ///
    /// `query` accepts the fields of [`crate::UserGroupQuery`] and a limit of
    /// 1 to 100. A cursor continues only the list it was issued for: the same
    /// caller, visibility, tenant and filter.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` / `ServiceUnavailable` -- as on
    ///   [`Self::create_user_group`].
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, the limit
    ///   is out of range, the filter or the order is not supported, `query`
    ///   selects fields, or the cursor was issued for another list.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn list_user_groups(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ODataQuery,
    ) -> Result<Page<UserGroup>, CanonicalError> {
        drop(query);
        let _ = (ctx, tenant_id);
        Err(user_group::not_implemented())
    }

    /// Rename a user group. `expected_version` is [`UserGroup::version`] as
    /// the caller last read it. A request that changes nothing returns the
    /// current group and keeps its version.
    ///
    /// With an [`idempotency_key`](UserGroupWriteOptions::idempotency_key), a
    /// repeated request returns the first answer although `expected_version`
    /// is stale by then.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` / `ServiceUnavailable` -- as on
    ///   [`Self::get_user_group`].
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, `input`
    ///   sets no field, or the name or the idempotency key breaks the rules.
    /// * `FailedPrecondition` (HTTP 412) -- the group has another version.
    /// * `Aborted` (HTTP 409) -- as on [`Self::create_user_group`], or the
    ///   group is being deleted (`GROUP_DELETING`).
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn update_user_group(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        input: UpdateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<UserGroup, CanonicalError> {
        let _ = (ctx, tenant_id, group_id, expected_version, input, options);
        Err(user_group::not_implemented())
    }

    /// Delete a user group with its memberships, if nothing depends on it.
    /// `expected_version` is [`UserGroup::version`] as the caller last read it.
    ///
    /// While a role is assigned to the group, or is about to be, the group is
    /// not deleted and the call ends with an error. There is no way to force
    /// it. Until AM knows, the members keep their access.
    ///
    /// The result is [`Deleted`](crate::UserGroupDeletionOutcome::Deleted), or
    /// [`Pending`](crate::UserGroupDeletionOutcome::Pending) when the grant authority
    /// gave no answer in time. AM then goes on by itself, also after a restart.
    /// Read the outcome with [`Self::get_user_group_deletion`]. A call for a
    /// group that is being deleted already, with its current version, returns
    /// the deletion that is running.
    ///
    /// With an [`idempotency_key`](UserGroupWriteOptions::idempotency_key), a
    /// repeated request returns the first answer, also when the group is gone.
    /// If that answer was `Pending`, it stays so whatever has happened since. There is
    /// one exception. When the time of the first request was over while the deletion was
    /// just ending, the repeated request gets `Deleted` if the group is gone, and is a new
    /// request if the group has stayed.
    ///
    /// It works in a deployment that does not use the user groups of AM any
    /// more.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` / `ServiceUnavailable` -- as on
    ///   [`Self::get_user_group`]. `ServiceUnavailable` also when too many
    ///   changes are waiting. No deletion has started then, unless the detail says
    ///   that the change may have been made.
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, or the
    ///   idempotency key is not valid.
    /// * `FailedPrecondition` (HTTP 412) -- the group has another version.
    /// * `Aborted` (HTTP 409) -- a role is assigned to the group or is about to
    ///   be (`USER_GROUP_HAS_ASSIGNMENTS`). The group is active again and has a
    ///   new version. Or, before anything has changed, the idempotency key
    ///   belongs to another request (`IDEMPOTENCY_KEY_REUSED`), or database
    ///   contention outlasted the retries (`SERIALIZATION_CONFLICT`).
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn delete_user_group(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        options: UserGroupWriteOptions,
    ) -> Result<UserGroupDeletion, CanonicalError> {
        let _ = (ctx, tenant_id, group_id, expected_version, options);
        Err(user_group::not_implemented())
    }

    /// Read how the deletion of a user group stands, also after the group is
    /// gone. It needs the permission to delete the group.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `InvalidArgument` / `ServiceUnavailable` -- as on
    ///   [`Self::get_user_group`].
    /// * `NotFound` (HTTP 404) -- the tenant as on [`Self::get_user_group`], or
    ///   the deletion: it does not exist, belongs to another tenant or to a
    ///   group outside the caller's scope, or was over more than 24 hours ago.
    ///   All of them give the same error.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn get_user_group_deletion(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        operation_id: Uuid,
    ) -> Result<UserGroupDeletion, CanonicalError> {
        let _ = (ctx, tenant_id, operation_id);
        Err(user_group::not_implemented())
    }

    // -----------------------------------------------------------------
    // Members of user groups — PEP-gated inside the impl by
    // `UserGroupMembershipService`
    // -----------------------------------------------------------------
    //
    // Default bodies as for user groups.

    /// Make the user a member of the group. A user who is one already stays
    /// one, and the answer does not tell the two cases apart.
    ///
    /// Whoever adds a member hands out the roles of the group. So AM confirms
    /// with the identity provider that the tenant has this user, and asks the
    /// grant authority whether the caller may assign those roles.
    ///
    /// `idempotency_key` has the rules of
    /// [`UserGroupWriteOptions::idempotency_key`] and is mandatory here. The
    /// answer to an addition can get lost, and the user can be removed since.
    /// Without the key a repeated request would undo that removal. With it,
    /// AM gives the first answer again and changes nothing, for 24 hours. Do
    /// not repeat a request later than that: read the members and send a new
    /// request with a new key.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- the caller may not add members, or
    ///   may not assign a role of the group. In the second case `reason` comes
    ///   from the grant authority, or is `REFUSED_BY_GRANT_AUTHORITY`.
    /// * `NotFound` (HTTP 404) -- the tenant or the group, as on
    ///   [`Self::get_user_group`], or the user. A user of another tenant and a
    ///   service account give the same error as an absent user.
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, or the
    ///   idempotency key is not valid.
    /// * `FailedPrecondition` (HTTP 400) -- the deployment does not use the
    ///   user groups of AM (`USER_GROUPS_DISABLED`). A repeated request still
    ///   gets its first answer.
    /// * `Aborted` (HTTP 409) -- the group is being deleted
    ///   (`GROUP_DELETING`), the user is being deleted
    ///   (`USER_DELETION_PENDING`), the same user was removed from the group or
    ///   a deletion of the group began and was blocked while the user was
    ///   checked, or the checks took longer than 60 seconds (`GROUP_CHANGED`),
    ///   or database contention outlasted the retries
    ///   (`SERIALIZATION_CONFLICT`). After the last two nothing was changed,
    ///   and the same request can be sent again with the same key. AM does not
    ///   do that by itself: the user can have been removed in the meantime,
    ///   and only the caller knows whether the addition is still wanted.
    ///   Removals of other users do not disturb an addition.
    /// * `ResourceExhausted` (HTTP 429) -- the user is in as many groups of the
    ///   tenant as the deployment allows (subject
    ///   [`USER_GROUP_MEMBERSHIPS`](crate::quota::USER_GROUP_MEMBERSHIPS)).
    /// * `Internal` (HTTP 500) -- the identity provider has a record of the
    ///   user that it cannot vouch for, as on [`Self::get_user`].
    /// * `Unimplemented` (HTTP 501) -- the identity provider cannot read a
    ///   single user, or this client does not implement user groups.
    /// * `ServiceUnavailable` (HTTP 503) -- the policy service, the database,
    ///   the identity provider or the grant authority gives no answer, too many
    ///   changes are waiting, or the grant mode of the deployment is being
    ///   changed. The change may have been made if the text says so, see
    ///   [`Self::create_user_group`].
    async fn add_user_group_member(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        idempotency_key: String,
    ) -> Result<(), CanonicalError> {
        let _ = (ctx, tenant_id, group_id, user_id, idempotency_key);
        Err(user_group::not_implemented())
    }

    /// Make sure that the user is not a member of the group. It succeeds also
    /// when the user is not a member or does not exist. An addition of the same
    /// user to this group that AM is checking at the moment ends with
    /// `GROUP_CHANGED`, and additions of other users go on.
    ///
    /// Neither the identity provider nor the grant authority is asked. It works
    /// while the group is being deleted, and in a deployment that does not use
    /// the user groups of AM any more.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- the caller may not remove members.
    /// * `NotFound` (HTTP 404) -- the tenant or the group, as on
    ///   [`Self::get_user_group`].
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, or the
    ///   idempotency key is not valid.
    /// * `Aborted` (HTTP 409) -- database contention outlasted the retries
    ///   (`SERIALIZATION_CONFLICT`). The request can be sent again.
    /// * `ServiceUnavailable` (HTTP 503) -- the policy service or the database
    ///   is not available, or too many changes are waiting. The change may have
    ///   been made if the text says so, see [`Self::create_user_group`].
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn remove_user_group_member(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        options: UserGroupWriteOptions,
    ) -> Result<(), CanonicalError> {
        let _ = (ctx, tenant_id, group_id, user_id, options);
        Err(user_group::not_implemented())
    }

    /// List the members of a group, ordered by user id. The group may be in any
    /// state.
    ///
    /// `query` takes a limit of 1 to 100 and a cursor, and no filter, no order
    /// and no selection of fields. A cursor continues only the list it was
    /// issued for: the same caller, visibility, tenant and group.
    ///
    /// The names of the users need the permission to list users. Without it the
    /// list is the same and has no names. All names of a page have two seconds.
    /// The ones that the identity provider does not give in that time are absent
    /// too.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) -- the caller may not list members.
    /// * `NotFound` (HTTP 404) -- the tenant or the group, as on
    ///   [`Self::get_user_group`].
    /// * `InvalidArgument` (HTTP 400) -- the tenant is not active, the limit is
    ///   out of range, `query` has something that it does not take, or the
    ///   cursor was issued for another list.
    /// * `ServiceUnavailable` (HTTP 503) -- the policy service or the database
    ///   is not available. A name that cannot be read is no error.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn list_user_group_members(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        query: ODataQuery,
    ) -> Result<Page<UserGroupMember>, CanonicalError> {
        drop(query);
        let _ = (ctx, tenant_id, group_id);
        Err(user_group::not_implemented())
    }

    /// List the links of 1 to 100 users, or of one group, ordered by user id
    /// and then by group id. A link to a group that the caller may not see is
    /// left out.
    ///
    /// A user without a link that the caller may see gives no row, and nothing
    /// tells why: the user can be absent, in no group, or in hidden groups
    /// only.
    ///
    /// `query` and the names of the users are as on
    /// [`Self::list_user_group_members`]. The name of a group needs the
    /// permission to read that group. It is absent too if it cannot be read
    /// within the two seconds.
    ///
    /// # Errors
    ///
    /// * The errors of [`Self::list_user_group_members`]. `NotFound` for a group
    ///   only if `selector` names it.
    /// * `InvalidArgument` (HTTP 400) -- `selector` has no user or more than
    ///   100.
    /// * `Unimplemented` (HTTP 501) -- this client does not implement user
    ///   groups.
    async fn list_user_group_memberships(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        selector: MembershipSelector,
        query: ODataQuery,
    ) -> Result<Page<UserGroupMembership>, CanonicalError> {
        drop((selector, query));
        let _ = (ctx, tenant_id);
        Err(user_group::not_implemented())
    }

    // -----------------------------------------------------------------
    // Tenant metadata — PEP-gated inside the impl by `MetadataService::authorize`
    // -----------------------------------------------------------------

    /// Read the metadata entry attached **directly** to `tenant_id`
    /// for `type_id`. Does NOT walk up the ancestor chain — use
    /// [`Self::resolve_metadata`] for the inheritance-aware lookup.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` (HTTP 403) — caller has no scope to read
    ///   metadata on this tenant.
    /// * `NotFound` (HTTP 404) — tenant does not exist OR no row
    ///   exists at `(tenant_id, type_id)`. The two cases carry
    ///   distinct AM resource types
    ///   (`gts.cf.core.am.tenant.v1~` vs
    ///   `gts.cf.core.am.tenant_metadata.v1~`) on the canonical
    ///   envelope so consumers can disambiguate.
    /// * `FailedPrecondition` (HTTP 400) — tenant is not `Active`.
    /// * `ServiceUnavailable` (HTTP 503) — types-registry transport
    ///   failure on the schema-existence gate.
    async fn get_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<MetadataEntry, CanonicalError>;

    /// Resolve the **effective** metadata for `tenant_id` at
    /// `type_id`, walking up the ancestor chain per the FEATURE
    /// algorithm:
    ///
    /// 1. Direct row at `tenant_id` — hit returns immediately.
    /// 2. `OverrideOnly` schema policy — short-circuits with `None`.
    /// 3. `self_managed` start tenant — short-circuits with `None`
    ///    (start-tenant barrier).
    /// 4. Walk up ancestors; `self_managed` ancestor terminates the
    ///    walk; suspended ancestors are skipped without reading.
    ///
    /// `Ok(None)` is a legitimate "no value anywhere in the chain"
    /// success, distinct from the `NotFound` raised by
    /// [`Self::get_metadata`].
    ///
    /// # Errors
    ///
    /// * `PermissionDenied`, `FailedPrecondition`, `ServiceUnavailable`
    ///   as on [`Self::get_metadata`].
    /// * `NotFound` (HTTP 404) — tenant does not exist OR schema is
    ///   not registered.
    async fn resolve_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<Option<MetadataEntry>, CanonicalError>;

    /// List metadata entries attached directly to `tenant_id`,
    /// filtered + paginated via the supplied [`ODataQuery`]. The
    /// query supports `$filter`, `$orderby`, `$top` and `$cursor`
    /// over `MetadataEntry` columns (`type_id`, `updated_at`).
    /// Inherited entries are NOT included — this is a direct-only
    /// listing (mirrors [`Self::get_metadata`] vs [`Self::resolve_metadata`]).
    ///
    /// # Errors
    ///
    /// * `PermissionDenied`, `FailedPrecondition` as on
    ///   [`Self::get_metadata`].
    /// * `NotFound` (HTTP 404) — tenant does not exist.
    /// * `InvalidArgument` (HTTP 400) — cursor token rejected by the
    ///   [`toolkit_odata::CursorV1`] validator (filter-hash mismatch,
    ///   truncated token, order-mismatch).
    async fn list_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<MetadataEntry>, CanonicalError>;

    /// Upsert the metadata row at `(tenant_id, input.type_id)`.
    /// Returns the post-write [`MetadataEntry`] — REST handlers
    /// in front of this method MAY emit HTTP 200 uniformly per
    /// RFC 7231 PUT semantics, OR distinguish 201/200 by GET-first;
    /// the SDK contract does NOT surface the insert-vs-update
    /// discriminator (per-`am.events` audit logging inside the
    /// service preserves the distinction for aggregators that
    /// need it).
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied`, `FailedPrecondition` as on
    ///   [`Self::get_metadata`].
    /// * `NotFound` (HTTP 404) — tenant does not exist OR schema is
    ///   not registered.
    /// * `InvalidArgument` (HTTP 400) — `input.value` violates the
    ///   registered JSON Schema.
    /// * `ServiceUnavailable` (HTTP 503) — types-registry transport
    ///   failure.
    /// * `Internal` (HTTP 500) — registered schema is not a valid
    ///   JSON Schema (catalog drift).
    async fn upsert_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        input: UpsertMetadataRequest,
    ) -> Result<MetadataEntry, CanonicalError>;

    /// Delete the metadata row attached **directly** to `tenant_id`
    /// for `type_id`. Inherited entries (resolved through an
    /// ancestor) are NOT affected — only the direct row is removed.
    ///
    /// Idempotent on missing rows: returns `Ok(())` whether the row
    /// existed and was removed or was already absent (mirrors
    /// [`Self::delete_user`] deprovision idempotency). The
    /// tenant-existence and schema-registration gates still raise
    /// `NotFound` if the tenant cannot be resolved or the schema is
    /// not registered.
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied`, `FailedPrecondition` as on
    ///   [`Self::get_metadata`].
    /// * `NotFound` (HTTP 404) — tenant does not exist or schema is
    ///   not registered.
    async fn delete_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<(), CanonicalError>;
}
