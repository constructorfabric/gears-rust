//! Public inter-gear contract of the Account Management gear.
//!
//! [`AccountManagementApi`] is the single seam other gears and plugins
//! call into to drive AM's tenant, user, service-account, and metadata
//! surfaces. It is a `#[toolkit::contract]`: the same trait serves
//! in-process consumption (the gear registers a local implementation in
//! `ClientHub`) and out-of-process consumption (the REST client generated
//! from the [`rest`](crate::rest) projection). A consumer never branches on
//! the binding mode. Consumers obtain it from `ClientHub`:
//!
//! ```ignore
//! let client = ctx.client_hub().get::<dyn AccountManagementApi>()?;
//! let tenant = client.get_tenant(&sec_ctx, tenant_id).await?;
//! ```
//!
//! [`AccountManagementClient`] is the former name of the trait, kept as an
//! alias: `get::<dyn AccountManagementClient>()` resolves the same entry.
//!
//! # Authentication plane
//!
//! Every method is **tenant plane** (`cpt-cf-adr-two-plane-auth`): it runs
//! under the caller's [`SecurityContext`] and AM's PEP authorizes that
//! caller. Over REST the generated client forwards the context's bearer
//! token and AM rebuilds the caller from it, so a context without a bearer
//! (a system actor built in code) reaches AM unauthenticated and the call
//! fails with `Unauthenticated`. AM has no platform-plane contract.
//!
//! # Uniform `SecurityContext` posture
//!
//! Every public method on this contract takes a [`SecurityContext`]; the
//! impl-side service layer compiles the caller-supplied context into
//! an [`AccessScope`] via `PolicyEnforcer::access_scope_with` and
//! forwards that scope through the storage seam. Callers never
//! construct an `AccessScope` directly. This is the same posture
//! `resource_group_sdk::ResourceGroupApi` uses on every method;
//! both SDKs avoid leaking PDP-output shapes through their public
//! contract.
//!
//! # Conversion surface is intentionally absent
//!
//! `request_conversion` / `cancel` / `reject` / `approve` /
//! `list_inbound_for_parent` / `list_own_for_tenant` live on
//! `ConversionService` in the impl crate but are not yet plumbed
//! through this contract — their DTOs
//! (`ConversionRequest`, `ConversionCaller`, `ConversionStatus`,
//! `TargetMode`, `ListConversionsQuery`, …) have not been hoisted
//! into the SDK yet, and inter-gear Rust consumers of the
//! conversion lifecycle do not exist outside the (future) REST
//! handler. They will join [`AccountManagementApi`] once the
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

use gts::GtsTypeId;
use serde_json::Value;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use toolkit_canonical_errors::CanonicalError;

use crate::idp_service_account::{
    CreateServiceAccountRequest, IdpServiceAccountCredentials, ServiceAccountList,
};
use crate::idp_user::{IdpNewUser, IdpUser, IdpUserPatch, ListUsersQuery};
use crate::metadata::{MetadataEntry, ResolvedMetadata};
use crate::tenant::{CreateTenantRequest, Tenant, UpdateTenantRequest};

/// Former name of [`AccountManagementApi`], kept so existing callers compile.
///
/// `ClientHub` keys by the trait, so `get::<dyn AccountManagementClient>()`
/// and `get::<dyn AccountManagementApi>()` resolve the same registration.
pub use self::AccountManagementApi as AccountManagementClient;

/// Contract of the Account Management gear, authorized as the caller.
///
/// See the module docs for the authentication plane, the uniform
/// `SecurityContext` posture and the deferred-surface notes (conversion).
///
/// # Error envelope
///
/// Per [ADR 0005][adr] every fallible method returns
/// `Result<_, CanonicalError>`. The single authoritative AIP-193 ladder
/// (`From<DomainError> for CanonicalError`) lives in the impl crate's
/// `infra::sdk_error_mapping`; this contract surfaces that envelope
/// unchanged, in process and over REST alike (the REST route renders it as
/// an RFC 9457 problem and the generated client restores the same
/// variant). Consumers may propagate it, or opt into the typed
/// [`AccountManagementError`](crate::AccountManagementError) projection
/// (`From<CanonicalError>`) for flat dispatch — see its gear docs for
/// the dispatch table and the three integration patterns.
///
/// [adr]: https://github.com/constructorfabric/gears-rust/blob/main/docs/arch/errors/ADR/0005-cpt-cf-adr-sdk-canonical-projection.md
#[toolkit::contract(gear = "account-management", version = "v1")]
pub trait AccountManagementApi: Send + Sync {
    // -----------------------------------------------------------------
    // Tenant CRUD — PEP-gated inside the impl by `TenantService::authorize`
    // -----------------------------------------------------------------

    /// Create a child tenant under `input.parent_id`; AM allocates the new
    /// tenant's id and returns it on the [`Tenant`]. Implements the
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
    /// * `InvalidArgument` (HTTP 400) -- parent missing / inactive,
    ///   invalid normalized name, target type incompatible, depth ceiling exceeded.
    /// * `Unimplemented` (HTTP 501) -- the configured `IdP` plugin
    ///   reports the operation as unsupported.
    /// * `ServiceUnavailable` (HTTP 503) -- `IdP` transport failure;
    ///   the saga compensates the local provisioning row.
    #[idempotency(NonIdempotentWrite)]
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
    #[idempotency(SafeRead)]
    async fn get_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// List direct children of `tenant_id`. The listing is
    /// **direct-only** (`WHERE tenants.parent_id = :tenant_id`) — full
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
    #[idempotency(SafeRead)]
    async fn list_children(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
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
    #[idempotency(IdempotentWrite)]
    async fn update_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        patch: UpdateTenantRequest,
    ) -> Result<Tenant, CanonicalError>;

    /// Transition `tenant_id` from `Active` to `Suspended`. Calling on an
    /// already-`Suspended` tenant is an idempotent no-op and returns
    /// the same tenant projection. `Deleted` tenants are rejected as
    /// `FailedPrecondition` (lifecycle is terminal during retention).
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::get_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- target tenant is in
    ///   `Deleted` status.
    #[idempotency(IdempotentWrite)]
    async fn suspend_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// Transition `tenant_id` from `Suspended` back to `Active`. Calling on
    /// an already-`Active` tenant is an idempotent no-op. `Deleted`
    /// tenants are rejected as `FailedPrecondition`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::get_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- target tenant is in
    ///   `Deleted` status.
    #[idempotency(IdempotentWrite)]
    async fn unsuspend_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, CanonicalError>;

    /// Schedule a soft-delete of `tenant_id`. The tenant transitions
    /// to `Deleted` with `deleted_at` stamped to the current wall-clock
    /// (which also starts the retention timer — the sweep runs at
    /// `deleted_at + retention_window`); the retention sweep performs
    /// the `IdP`-side deprovision + hard-delete asynchronously.
    ///
    /// **Idempotent**. Calling on a tenant that is already in
    /// `Deleted` status succeeds again without re-dispatching the
    /// preflight checks, the resource-group probe, or the DB write — the
    /// retention timer is not restarted. Read the tombstone (with its
    /// `deleted_at`) through [`Self::get_tenant`].
    ///
    /// Refuses the root tenant, tenants with non-deleted children,
    /// and tenants with active resource-group memberships.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- see [`Self::get_tenant`].
    /// * `FailedPrecondition` (HTTP 400) -- tenant has children OR
    ///   active resource references OR is the platform root.
    #[idempotency(IdempotentWrite)]
    async fn delete_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<(), CanonicalError>;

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
    #[idempotency(NonIdempotentWrite)]
    async fn create_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        payload: IdpNewUser,
    ) -> Result<IdpUser, CanonicalError>;

    /// Fetch a single user by id from `tenant_id` via the configured
    /// `IdP` plugin. Thin wrapper over [`Self::list_users`] with the
    /// canonical existence-check shape — `$filter = id eq <user_id>`,
    /// `top = 1`, `cursor = None` — constructed via
    /// [`crate::ListUsersQuery::with_id`]. Returns `NotFound` when the
    /// user is not present in the plugin's response (empty page is
    /// success on `list_users`; the `get_user` shape collapses it to
    /// `NotFound` for REST semantics — `GET /users/{id}` is either 200
    /// or 404).
    ///
    /// Profile mutation is exposed through [`Self::update_user`] as a
    /// pure pass-through to the `IdP` (AM persists nothing per
    /// `cpt-cf-account-management-adr-idp-user-identity-source-of-truth`);
    /// this method is the read-side projection only.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- as on [`Self::create_user`].
    /// * All other categories surfaced by [`Self::list_users`].
    #[idempotency(SafeRead)]
    async fn get_user(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<IdpUser, CanonicalError>;

    /// List users in `tenant_id` via the configured `IdP` plugin.
    /// `$filter = id eq <uuid>` (via [`crate::ListUsersQuery::with_id`])
    /// is the authoritative existence signal consumed by sibling
    /// features (e.g. user-groups membership writes): the empty page
    /// is success-with-absence, NOT `NotFound`.
    ///
    /// When the filter has that shape the AM seam enforces
    /// `pagination.top == 1` and `pagination.cursor == None` so the
    /// filtered lookup keeps single-row existence semantics; either
    /// violation surfaces as `InvalidArgument`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- as on
    ///   [`Self::create_user`].
    /// * `InvalidArgument` -- tenant is not `Active`, pagination
    ///   contract violated, or `IdP` plugin rejected the request.
    /// * `Unimplemented` / `ServiceUnavailable` -- as on
    ///   [`Self::create_user`].
    #[idempotency(SafeRead)]
    async fn list_users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ListUsersQuery,
    ) -> Result<Page<IdpUser>, CanonicalError>;

    /// Deprovision a user from `tenant_id` via the configured `IdP`
    /// plugin. AM's deprovision saga additionally cleans up
    /// dangling user-group memberships before delegating to the `IdP`
    /// plugin teardown. Vendor-side "user already gone" responses are
    /// mapped to success by the plugin layer (idempotent contract).
    ///
    /// The actor recorded on audit lines is `ctx.subject_id()`.
    ///
    /// # Errors
    ///
    /// * `PermissionDenied` / `NotFound` -- as on
    ///   [`Self::create_user`].
    /// * `InvalidArgument` -- tenant inactive.
    /// * `ServiceUnavailable` / `Unimplemented` -- as on
    ///   [`Self::create_user`].
    #[idempotency(IdempotentWrite)]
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
    #[idempotency(IdempotentWrite)]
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
    #[idempotency(NonIdempotentWrite)]
    async fn create_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        request: CreateServiceAccountRequest,
    ) -> Result<IdpServiceAccountCredentials, CanonicalError>;

    /// List every service account owned by `tenant_id`. The entries never
    /// contain credentials; `name` is the correlation key for reconciling an
    /// ambiguous create. Unpaginated by contract.
    #[idempotency(SafeRead)]
    async fn list_service_accounts(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<ServiceAccountList, CanonicalError>;

    /// Generate and return a new secret for the tenant-owned `client_id`.
    /// The old secret is invalid after a successful return. An absent or
    /// foreign account returns `NotFound`; an uncertain mutation returns
    /// `Aborted` and must not be blindly retried.
    #[idempotency(NonIdempotentWrite)]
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
    #[idempotency(IdempotentWrite)]
    async fn revoke_service_account(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        client_id: &str,
    ) -> Result<(), CanonicalError>;
    // @cpt-end:cpt-cf-account-management-dod-service-accounts-contract-trait-surface:p1:inst-dod-sa-am-client-trait-surface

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
    #[idempotency(SafeRead)]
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
    /// A [`ResolvedMetadata`] with `resolved == false` is a legitimate
    /// "no value anywhere in the chain" success, distinct from the
    /// `NotFound` raised by [`Self::get_metadata`].
    ///
    /// # Errors
    ///
    /// * `PermissionDenied`, `FailedPrecondition`, `ServiceUnavailable`
    ///   as on [`Self::get_metadata`].
    /// * `NotFound` (HTTP 404) — tenant does not exist OR schema is
    ///   not registered.
    #[idempotency(SafeRead)]
    async fn resolve_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<ResolvedMetadata, CanonicalError>;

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
    #[idempotency(SafeRead)]
    async fn list_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<MetadataEntry>, CanonicalError>;

    /// Upsert the metadata row at `(tenant_id, type_id)` with `value`
    /// (replace semantics; last write wins).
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
    /// * `InvalidArgument` (HTTP 400) — `value` is `null` or violates the
    ///   registered JSON Schema.
    /// * `ServiceUnavailable` (HTTP 503) — types-registry transport
    ///   failure.
    /// * `Internal` (HTTP 500) — registered schema is not a valid
    ///   JSON Schema (catalog drift).
    #[idempotency(IdempotentWrite)]
    async fn upsert_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
        value: Value,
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
    #[idempotency(IdempotentWrite)]
    async fn delete_metadata(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        type_id: GtsTypeId,
    ) -> Result<(), CanonicalError>;
}
