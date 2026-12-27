//! `TenantService` — the central domain orchestrator for the four
//! in-scope tenant-hierarchy-management flows: create-child, read-tenant,
//! list-children, and update-tenant-mutable.
//!
//! The service depends only on the domain-level [`TenantRepo`] and
//! the SDK-level
//! [`account_management_sdk::IdpPluginClient`] traits. All
//! tests in this file use pure in-memory fakes — no DB, no network,
//! no filesystem.

use std::sync::Arc;
use std::time::Duration;

use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use parking_lot::Mutex as PlMutex;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext, pep_properties};
use tracing::warn;
use uuid::Uuid;

/// AM's authoritative PEP vocabulary (DESIGN §4.2 — Authorization Model).
///
/// Resource type and supported PEP properties are pinned here so the
/// enforcer call sites cannot drift from the contract. Action names
/// match DESIGN §4.2 line 1363; renaming them is a contract change.
pub(crate) mod pep {
    use super::{ResourceType, pep_properties};
    use account_management_sdk::TENANT_RESOURCE_TYPE;

    /// `Tenant` resource — `gts.cf.core.am.tenant.v1~`.
    ///
    /// Per DESIGN §4.2 line 1356 the supported PEP properties are
    /// `OWNER_TENANT_ID` and `RESOURCE_ID`. The values supplied by the
    /// AM PEP gate depend on the action:
    ///
    /// * `create`, `list_children` — `OWNER_TENANT_ID = parent_id`
    ///   (the tenant under which the action runs). The action lives
    ///   *in* the parent's scope, and barriers naturally clamp the
    ///   PDP's `parent_id ∈ subtree(Y_caller)` query against
    ///   `tenant_closure.barrier`.
    /// * `read`, `update`, `delete`, `erase` — `OWNER_TENANT_ID = tenant.id`
    ///   (the row's own id). A tenant row IS its own scope: the
    ///   self-row `(id, id, barrier=0)` makes `id ∈ subtree(id)`
    ///   trivially true, while the strict-ancestor row `(M, T)`
    ///   carries `barrier=1` whenever `T` (or any tenant on the
    ///   `M → T` path excluding `M`) is `self_managed`. Sending
    ///   `parent_id` here would let `M`'s admin read a self-managed
    ///   child `T` because `(M, M, barrier=0)` is always present —
    ///   the barrier bit lives on `(M, T)`, so the PDP must query
    ///   the descendant's own id to consult it.
    ///
    /// `RESOURCE_ID` is conveyed via the standard `resource_id`
    /// argument (the tenant id itself for `read` / `update` / `delete` / `erase`,
    /// absent for `create` / `list_children` which have no single
    /// target tenant).
    pub const TENANT: ResourceType = ResourceType::from_static(
        TENANT_RESOURCE_TYPE,
        &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
    );

    /// Action vocabulary mirroring DESIGN §4.2 line 1363.
    pub mod actions {
        /// Action name for creating a tenant.
        pub const CREATE: &str = "create";
        /// Action name for reading a tenant.
        pub const READ: &str = "read";
        /// Action name for updating a tenant.
        pub const UPDATE: &str = "update";
        /// Action name for deleting a tenant.
        pub const DELETE: &str = "delete";
        /// Action name for erasing the name of a deleted tenant. Its own
        /// action rather than `delete`, so a policy can let a caller
        /// delete a tenant without letting it erase one.
        pub const ERASE: &str = "erase";
        /// Action name for listing a tenant's children.
        pub const LIST_CHILDREN: &str = "list_children";

        /// Every action in this vocabulary — see the note on the user
        /// service's `actions::ALL`. Add new actions here as well as above.
        #[cfg(test)]
        pub const ALL: &[&str] = &[CREATE, READ, UPDATE, DELETE, ERASE, LIST_CHILDREN];
    }
}

use account_management_sdk::{
    CreateTenantRequest, IdpDeprovisionFailure, IdpDeprovisionTenantRequest, IdpPluginClient,
    IdpProvisionFailure, IdpProvisionTenantRequest, IdpTenantContext, Tenant, TenantAncestor,
    TenantNode, UpdateTenantRequest,
};
use serde_json::Value;
use tenant_resolver_sdk::TenantId;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use types_registry_sdk::{PlatformTypesRegistryApi, TypesRegistryApi};

use crate::config::AccountManagementConfig;
use crate::domain::after_commit::CommitOutcome;
use crate::domain::error::DomainError;
use crate::domain::idp::ProvisionFailureExt;
use crate::domain::metrics::{
    AM_DEPENDENCY_HEALTH, AM_HIERARCHY_DEPTH_EXCEEDANCE, AM_TENANT_RETENTION, MetricKind,
    emit_metric,
};
use crate::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use crate::domain::tenant::closure::build_activation_rows;
use crate::domain::tenant::compensation::{
    CompensationClaim, NOT_FREE, PATIENCE, claim_or_put_back, keep_for_reaper, reaper_is_near,
    release_claim,
};
use crate::domain::tenant::context::TenantContext;
use crate::domain::tenant::hooks::TenantHardDeleteHook;
use crate::domain::tenant::model::{
    ChildCountFilter, NewTenant, TenantAncestorRow, TenantModel, TenantName, TenantStatus,
    reject_reserved_tenant_name, verify_tenant_name,
};
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::resource_checker::ResourceOwnershipChecker;
use crate::domain::tenant_type::checker::TenantTypeChecker;
use crate::domain::types_registry_reader::TypesRegistryReader;

/// Upper bound on the byte size of the opaque `IdP`-metadata blob AM
/// will persist into `tenant_idp_metadata` and replay on every
/// subsequent `IdpPluginClient` call. The cap protects against:
///
/// * A buggy / hostile plugin returning a multi-MB
///   `IdpProvisionResult::metadata` blob (which would then be reshipped
///   on every `provision_user` / `deprovision_user` / `list_users` /
///   `deprovision_tenant` call for the tenant — the cost amplifies
///   per user-op, not per provisioning call).
/// * A caller-supplied `provisioning_metadata` / `root_tenant_metadata`
///   blob exceeding the AM-side serialization budget on the
///   activation `SERIALIZABLE` TX.
///
/// 64 KiB is generous for realistic plugin state (Keycloak realm
/// name + vendor org id + a few token-bearing fields fit comfortably
/// in `~1 KiB`) and matches the order-of-magnitude conservatism of
/// `IdpUserPagination::MAX_CURSOR_LEN` (4 KiB) and
/// `child_tenant_name` (255 chars at most). Above this cap the
/// service rejects with `DomainError::Validation` before the `IdP`
/// round-trip / DB write happens. The doc string on
/// `tenant_idp_metadata` (entity + `docs/migration.sql` + SDK
/// `IdpProvisionResult::metadata`) references this constant as the
/// load-bearing cap.
pub const MAX_IDP_METADATA_BYTES: usize = 64 * 1024;

/// Reject an opaque IdP-metadata blob whose serialised JSON
/// representation exceeds [`MAX_IDP_METADATA_BYTES`]. `None`
/// short-circuits to `Ok(())` — the documented "plugin owns no
/// per-tenant state" / "caller submitted no provisioning hint" path
/// has nothing to measure. Used by the create-child saga (both on
/// the caller-supplied input and on the plugin-returned blob) and by
/// the platform-bootstrap saga.
///
/// `pub(crate)` so the bootstrap gear shares the same cap without
/// duplicating the const + serde-roundtrip logic.
pub(crate) fn check_idp_metadata_size(
    label: &'static str,
    value: Option<&Value>,
) -> Result<(), DomainError> {
    let Some(v) = value else {
        return Ok(());
    };
    let bytes = serde_json::to_vec(v).map_err(|err| DomainError::Internal {
        diagnostic: format!("{label}: idp metadata serialization failed: {err}"),
        cause: None,
    })?;
    if bytes.len() > MAX_IDP_METADATA_BYTES {
        return Err(DomainError::Validation {
            detail: format!(
                "{label}: idp metadata exceeds the {MAX_IDP_METADATA_BYTES}-byte AM boundary cap (got {} bytes)",
                bytes.len()
            ),
        });
    }
    Ok(())
}

/// Tells the operator when the caller of `create_tenant` goes away while the
/// saga waits for the row that it has to compensate. The reaper can remove the
/// row after that, and then nothing in AM points to the `IdP` part.
#[domain_model]
struct WarnOnDrop {
    tenant_id: Uuid,
    consequence: &'static str,
}

impl WarnOnDrop {
    fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for WarnOnDrop {
    fn drop(&mut self) {
        warn!(
            target: "am.tenant.saga",
            tenant_id = %self.tenant_id,
            "saga compensation: the request was dropped before the row was claimed; {}",
            self.consequence
        );
        emit_metric(
            AM_TENANT_RETENTION,
            MetricKind::Counter,
            &[
                ("retention_job", "saga_compensation"),
                ("outcome", "idp_unconfirmed"),
            ],
        );
    }
}

/// What can be left when the saga undoes nothing.
const MAY_REMAIN: &str = "an IdP part of this request may remain";

/// The same after an activation of which nobody knows whether it is stored.
const MAY_BE_ACTIVE: &str = "the tenant may be active, and the reaper never looks at \
     an active one, or an IdP part of this request may remain";

/// Tell an operator that the saga has not claimed the row of a tenant, and what
/// can remain because of that. `unknown` says it for a claim that has failed. A
/// claimed row needs no line.
fn warn_not_claimed(
    tenant_id: Uuid,
    claim: Result<CompensationClaim, DomainError>,
    unknown: &'static str,
) {
    let (reason, consequence, outcome) = match claim {
        Ok(CompensationClaim::Claimed(_)) => return,
        Ok(CompensationClaim::Active(_)) => (
            "the row is gone; another request has created the tenant again and it is active"
                .to_owned(),
            MAY_REMAIN,
            "idp_unconfirmed",
        ),
        Ok(CompensationClaim::Gone) => (
            "the row is gone and could not be put back".to_owned(),
            MAY_REMAIN,
            "idp_unconfirmed",
        ),
        Ok(CompensationClaim::Held) => (NOT_FREE.to_owned(), MAY_REMAIN, "compensate_failed"),
        Err(err) => (err.to_string(), unknown, "compensate_failed"),
    };
    warn!(
        target: "am.tenant.saga",
        tenant_id = %tenant_id,
        reason,
        "saga compensation: row not claimed, nothing undone; {consequence}"
    );
    emit_metric(
        AM_TENANT_RETENTION,
        MetricKind::Counter,
        &[("retention_job", "saga_compensation"), ("outcome", outcome)],
    );
}

/// Central AM domain service for tenant-hierarchy CRUD.
#[domain_model]
pub struct TenantService<R: TenantRepo> {
    repo: Arc<R>,
    idp: Arc<dyn IdpPluginClient>,
    cfg: AccountManagementConfig,
    /// Cascade hooks registered by sibling AM features (user-groups,
    /// tenant-metadata). Invoked in registration order at the start of
    /// the hard-delete pipeline — before the `IdP` call and the DB
    /// teardown.
    hooks: Arc<PlMutex<Vec<TenantHardDeleteHook>>>,
    /// Resource-ownership probe; owns the `tenant_has_resources` reject
    /// path inside `delete_tenant`.
    resource_checker: Arc<dyn ResourceOwnershipChecker>,
    /// Tenant-type compatibility barrier (FEATURE 2.3
    /// `tenant-type-enforcement`). Invoked at saga step 3
    /// (`inst-algo-saga-type-check`) of `create_tenant` between the
    /// parent-read and the `provisioning` row insert; rejects
    /// incompatible parent / child type pairings before any tenants /
    /// closure rows are written.
    tenant_type_checker: Arc<dyn TenantTypeChecker + Send + Sync>,
    /// Request registry for type hydration and parent `IdP` context
    /// (types-registry SPEC §8.4). Single returns use `resolve_type_id`; `list_children` batches with
    /// `resolve_type_ids`. Tests may omit it, leaving `Tenant.tenant_type` as `None`.
    /// Reads hit the database until the SDK's client cache (types-registry SPEC §8.3).
    types_registry: Option<Arc<dyn TypesRegistryApi>>,
    /// The platform client for the service's own background pipelines —
    /// retention and the provisioning reaper — which run for no request
    /// and so have no caller to name. Never used on a request path.
    platform_types_registry: Option<Arc<dyn PlatformTypesRegistryApi>>,
    /// PEP boundary (DESIGN §4.2). Every public CRUD method calls
    /// [`Self::authorize`] before any structural precondition or
    /// repo read. Cross-tenant authorization (subtree clamp,
    /// platform-admin override) is owned by the PDP behind this
    /// enforcer — AM does not duplicate the check at the service
    /// layer. The Tenant Resolver Plugin (separate PR in this
    /// stack) feeds the PDP the tenant hierarchy via the standard
    /// `in_tenant_subtree` constraint.
    enforcer: PolicyEnforcer,
    /// Delivers `TenantErased` to other gears' principal-lifecycle
    /// hooks after an erasure. `None` in tests that do not exercise
    /// delivery; production wires the dispatcher.
    lifecycle: Option<Arc<dyn PrincipalLifecycleNotifier>>,
}

mod erasure;
pub(super) mod reaper;
pub(super) mod retention;
mod scope_util;

/// Who a [`TenantService`] registry read is made for (types-registry SPEC §8.4).
#[domain_model]
#[derive(Clone, Copy)]
pub(crate) enum CallerOrigin<'a> {
    /// The caller of the request being served; read through the tenant
    /// API under exactly this context.
    Request(&'a SecurityContext),
    /// Retention or the provisioning reaper: an autonomous pipeline with
    /// no request behind it, read through the platform API.
    Background,
}

impl<R: TenantRepo> TenantService<R> {
    /// Construct with explicit type and resource-ownership checkers. Production
    /// [`crate::gear::AccountManagementGear`] requires `TypesRegistryApi` from the
    /// local registry and `ResourceGroupClient` from its hard dependency; missing
    /// clients fail init. Tests supply inert checkers or fakes.
    #[must_use]
    pub fn new(
        repo: Arc<R>,
        idp: Arc<dyn IdpPluginClient>,
        resource_checker: Arc<dyn ResourceOwnershipChecker>,
        tenant_type_checker: Arc<dyn TenantTypeChecker + Send + Sync>,
        enforcer: PolicyEnforcer,
        cfg: AccountManagementConfig,
    ) -> Self {
        Self {
            repo,
            idp,
            cfg,
            hooks: Arc::new(PlMutex::new(Vec::new())),
            resource_checker,
            tenant_type_checker,
            types_registry: None,
            platform_types_registry: None,
            enforcer,
            lifecycle: None,
        }
    }

    /// Deliver `TenantErased` to the principal-lifecycle hooks other
    /// gears register (see [`Self::erase_tenant`]). Production init
    /// wires the same dispatcher the hard-delete pipeline uses.
    #[must_use]
    pub fn with_principal_lifecycle(
        mut self,
        notifier: Arc<dyn PrincipalLifecycleNotifier>,
    ) -> Self {
        self.lifecycle = Some(notifier);
        self
    }

    /// Wire request reads under each caller's context and background reads through
    /// the platform API. Production init resolves both from `ClientHub`.
    /// Tests may leave them unset, yielding `Tenant.tenant_type = None`.
    #[must_use]
    pub fn with_types_registry(
        mut self,
        requests: Arc<dyn TypesRegistryApi>,
        background: Arc<dyn PlatformTypesRegistryApi>,
    ) -> Self {
        self.types_registry = Some(requests);
        self.platform_types_registry = Some(background);
        self
    }

    /// The registry reads for `origin`: a request's under its caller, the
    /// background pipelines' through the platform API. Neither stands in
    /// for the other.
    fn types_registry_reader<'a>(
        &'a self,
        origin: CallerOrigin<'a>,
    ) -> Option<TypesRegistryReader<'a>> {
        match origin {
            CallerOrigin::Request(ctx) => self
                .types_registry
                .as_deref()
                .map(|api| TypesRegistryReader::caller(api, ctx)),
            CallerOrigin::Background => self
                .platform_types_registry
                .as_deref()
                .map(TypesRegistryReader::Platform),
        }
    }

    /// Load a [`TenantContext`] with its resolved type and opaque `tenant_idp_metadata`.
    /// The create saga reads for [`CallerOrigin::Request`]; retention and the reaper
    /// use [`CallerOrigin::Background`] for `IdpPluginClient::deprovision_tenant`.
    /// Registry unavailability returns [`DomainError::service_unavailable`] so cleanup
    /// can defer the row. A removed row returns [`DomainError::NotFound`].
    pub(crate) async fn load_tenant_context(
        &self,
        origin: CallerOrigin<'_>,
        tenant_id: Uuid,
    ) -> Result<TenantContext, DomainError> {
        let system_scope = AccessScope::allow_all();
        let tenant = self
            .repo
            .find_by_id(&system_scope, tenant_id)
            .await?
            .ok_or_else(|| DomainError::NotFound {
                detail: format!("tenant {tenant_id} not found"),
                resource: tenant_id.to_string(),
            })?;
        let reader = self.types_registry_reader(origin).ok_or_else(|| {
            DomainError::service_unavailable(format!(
                "tenant_type resolution requires a types-registry client \
                 (tenant {tenant_id} cannot be fed to the IdP plugin without one)"
            ))
        })?;
        let tenant_type = match reader.resolve_type_id(tenant.tenant_type_uuid).await {
            Ok(type_id) => type_id,
            // Catalog drift: the tenant row references a
            // `tenant_type_uuid` that the registry no longer
            // resolves. SDK contract on `IdpTenantContext::tenant_type`
            // is that the value is the *resolved* chained
            // `GtsTypeId` ("AM treats failures of the underlying
            // Types Registry reverse-resolve as service-level errors
            // rather than leaking an `Option` into the plugin"), so
            // a synthesised placeholder would violate the contract
            // — a plugin that routes teardown by `tenant_type` could
            // either no-op (leaving IdP state behind) or target the
            // wrong vendor backend. Surface `ServiceUnavailable` so
            // the calling pipeline (`reap_stuck_provisioning` /
            // `hard_delete_batch`) routes the row through its
            // existing `context_load_failed` Defer arm. Drift is
            // operationally observable via the
            // `am.tenant.retention{outcome="context_load_failed"}`
            // counter plus the dedicated `am.tenant.service` warn
            // event below; recovery is a registry restore or a
            // backfill of the missing schema, not a silent fake.
            Err(CanonicalError::NotFound { .. }) => {
                tracing::warn!(
                    target: "am.tenant.service",
                    tenant_id = %tenant.id,
                    tenant_type_uuid = %tenant.tenant_type_uuid,
                    "tenant_type uuid not registered (catalog drift); deferring row \
                     to the next cleanup tick -- operator must restore or backfill the \
                     missing type schema before the IdP plugin can be called"
                );
                return Err(DomainError::service_unavailable(format!(
                    "tenant_type uuid {} is not registered in the Types Registry \
                     (catalog drift); deprovision_tenant cannot be called without a \
                     resolved tenant_type",
                    tenant.tenant_type_uuid
                )));
            }
            Err(err) => {
                return Err(reader.failure(
                    err,
                    format_args!("tenant_type resolution failed for tenant {tenant_id}"),
                ));
            }
        };
        let metadata = self
            .repo
            .find_idp_metadata(&system_scope, tenant_id)
            .await?;
        Ok(TenantContext::new(
            tenant.id,
            tenant.name,
            tenant_type,
            metadata,
        ))
    }

    /// Resolve a tenant-type UUID into its chained GTS string via the
    /// configured registry client, for the request's caller. `None` when
    /// no registry is wired or when the lookup fails otherwise — the
    /// public `tenant_type` field on [`Tenant`] is `Option<String>`
    /// precisely so a registry blip doesn't fail an otherwise-fine read.
    ///
    /// # Errors
    /// A registry refusal of the request's caller (401/403) is the caller's
    /// answer, as on the mandatory type reads, and is never swallowed.
    /// Mutations resolve before their side effect, so a refusal never
    /// follows a committed change.
    async fn resolve_tenant_type(
        &self,
        ctx: &SecurityContext,
        type_uuid: Uuid,
    ) -> Result<Option<String>, DomainError> {
        let Some(reader) = self.types_registry_reader(CallerOrigin::Request(ctx)) else {
            return Ok(None);
        };
        match reader.resolve_type_id(type_uuid).await {
            Ok(type_id) => Ok(Some(type_id.as_ref().to_owned())),
            Err(err) if is_caller_refusal(&err) => {
                Err(reader.failure(err, "tenant_type resolution"))
            }
            Err(err) => {
                tracing::warn!(
                    target: "am.tenant.service",
                    tenant_type_uuid = %type_uuid,
                    error = %err,
                    "tenant_type uuid -> chained-id resolution failed; returning None"
                );
                Ok(None)
            }
        }
    }

    /// Lower an internal [`TenantModel`] to the public [`Tenant`]
    /// shape (consumed by REST consumers / sibling SDK callers via
    /// `tenant-resolver-sdk`).
    ///
    /// **Invariant:** the caller must filter `Provisioning` rows
    /// before invoking this helper — every public CRUD method either
    /// short-circuits with `NotFound` for SDK-invisible rows
    /// (`get_tenant`, `update_tenant`, `delete_tenant`) or filters
    /// them out (`list_children`). The status conversion uses
    /// `TryFrom<TenantStatus>` so a bypass surfaces as
    /// [`DomainError::Internal`] (HTTP 500) instead of a process
    /// panic.
    ///
    /// `tenant_type` is resolved by the caller (see
    /// [`Self::resolve_tenant_type`]): a mutation resolves it before its
    /// side effect, so lowering itself reads no registry.
    async fn lower_to_tenant(
        &self,
        scope: &AccessScope,
        model: TenantModel,
        tenant_type: Option<String>,
    ) -> Result<Tenant, DomainError> {
        let status =
            account_management_sdk::TenantStatus::try_from(model.status).map_err(|_| {
                DomainError::Internal {
                    diagnostic: format!(
                        "tenant {} reached lower_to_tenant with status=Provisioning; \
                     upstream is_sdk_visible filter was bypassed",
                        model.id
                    ),
                    cause: None,
                }
            })?;
        // Derived public read-shape field: count of direct children
        // visible to the caller — scope-filtered, excludes Provisioning,
        // includes Deleted. One indexed grouped COUNT for this single id.
        let child_count = self
            .repo
            .count_children_grouped(scope, &[model.id])
            .await?
            .get(&model.id)
            .copied()
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
        Ok(Tenant {
            id: TenantId(model.id),
            name: model.name,
            status,
            tenant_type,
            parent_id: model.parent_id.map(TenantId),
            self_managed: model.self_managed,
            depth: model.depth,
            child_count,
            created_at: model.created_at,
            updated_at: model.updated_at,
            deleted_at: model.deleted_at,
        })
    }

    /// One types-registry round-trip for a set of tenant-type uuids.
    /// Unknown uuids, and every uuid of an otherwise failed read, are absent
    /// from the map; the projection then carries `tenant_type: None`
    /// (best-effort, same policy as the single-row helper). Empty when no
    /// registry is wired.
    ///
    /// # Errors
    /// A registry refusal of the request's caller, as
    /// [`Self::resolve_tenant_type`].
    async fn resolve_type_strings(
        &self,
        ctx: &SecurityContext,
        mut uuids: Vec<Uuid>,
    ) -> Result<std::collections::HashMap<Uuid, String>, DomainError> {
        let mut out = std::collections::HashMap::new();
        let Some(reader) = self.types_registry_reader(CallerOrigin::Request(ctx)) else {
            return Ok(out);
        };
        uuids.sort_unstable();
        uuids.dedup();
        if uuids.is_empty() {
            return Ok(out);
        }
        match reader.resolve_type_ids(&uuids).await {
            Ok(found) => {
                out.extend(found.into_iter().filter_map(|(uuid, type_id)| {
                    type_id.map(|type_id| (uuid, type_id.as_ref().to_owned()))
                }));
            }
            Err(err) if is_caller_refusal(&err) => {
                return Err(reader.failure(err, "tenant_type batch resolution"));
            }
            Err(err) => {
                tracing::warn!(
                    target: "am.tenant.service",
                    error = %err,
                    "tenant_type batch resolution failed; returning the page without tenant types"
                );
            }
        }
        Ok(out)
    }

    /// Batched lowering of a listing page (`list_children`): one
    /// types-registry round-trip and one grouped child-count query per
    /// page, so latency scales with pages, not rows.
    async fn lower_to_tenant_page(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        page: Page<TenantModel>,
    ) -> Result<Page<Tenant>, DomainError> {
        let type_strings = self
            .resolve_type_strings(ctx, page.items.iter().map(|m| m.tenant_type_uuid).collect())
            .await?;
        self.lower_page_with_types(scope, page, &type_strings).await
    }

    /// [`Self::lower_to_tenant_page`] with the tenant-type strings
    /// already resolved, so `list_descendants` can resolve the page's
    /// and the ancestor chains' types in a single registry round-trip.
    async fn lower_page_with_types(
        &self,
        scope: &AccessScope,
        page: Page<TenantModel>,
        type_strings: &std::collections::HashMap<Uuid, String>,
    ) -> Result<Page<Tenant>, DomainError> {
        let Page { items, page_info } = page;

        // One grouped COUNT covers the whole page's direct-child tallies
        // (scope-filtered, excludes Provisioning, includes Deleted) — no
        // N+1 across rows. Ids absent from the map default to 0.
        let child_ids: Vec<Uuid> = items.iter().map(|m| m.id).collect();
        let child_counts = self.repo.count_children_grouped(scope, &child_ids).await?;

        let mut mapped: Vec<Tenant> = Vec::with_capacity(items.len());
        for m in items {
            let status =
                account_management_sdk::TenantStatus::try_from(m.status).map_err(|_| {
                    DomainError::Internal {
                        diagnostic: format!(
                            "tenant {} reached lower_to_tenant_page with status=Provisioning; \
                             upstream is_sdk_visible retain was bypassed",
                            m.id
                        ),
                        cause: None,
                    }
                })?;
            mapped.push(Tenant {
                id: TenantId(m.id),
                name: m.name,
                status,
                tenant_type: type_strings.get(&m.tenant_type_uuid).cloned(),
                parent_id: m.parent_id.map(TenantId),
                self_managed: m.self_managed,
                depth: m.depth,
                child_count: child_counts
                    .get(&m.id)
                    .copied()
                    .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
                created_at: m.created_at,
                updated_at: m.updated_at,
                deleted_at: m.deleted_at,
            });
        }

        Ok(Page::new(mapped, page_info))
    }

    /// Append a cascade hook. Hooks run in registration order.
    ///
    /// Eventual consistency: each retention tick snapshots the hook
    /// list once at the start (`service/retention.rs:hook_snapshot`)
    /// to avoid re-cloning the registration `Vec` on every row in the
    /// batch. A hook registered while a tick is in flight therefore
    /// takes effect on the **next** tick, not the current one. In
    /// practice all hooks are registered at gear-init time before
    /// the first tick fires, so the window is empty in production.
    pub fn register_hard_delete_hook(&self, hook: TenantHardDeleteHook) {
        self.hooks.lock().push(hook);
    }

    /// Borrow the configured retention tick interval (used by the
    /// gear `serve` lifecycle entry).
    #[must_use]
    pub fn retention_tick(&self) -> Duration {
        Duration::from_secs(self.cfg.retention.tick_secs)
    }

    /// Borrow the configured `$top` cap for `listChildren` (used by
    /// the REST handler so the operator-tunable cap is honoured at
    /// the API boundary instead of a hardcoded 200).
    #[must_use]
    pub const fn max_list_children_top(&self) -> u32 {
        self.cfg.listing.max_top
    }

    /// Borrow the configured reaper tick interval.
    #[must_use]
    pub fn reaper_tick(&self) -> Duration {
        Duration::from_secs(self.cfg.reaper.tick_secs)
    }

    /// Borrow the configured hard-delete batch size cap.
    #[must_use]
    pub fn hard_delete_batch_size(&self) -> usize {
        self.cfg.retention.hard_delete_batch_size
    }

    /// Borrow the configured provisioning-timeout threshold.
    #[must_use]
    pub fn provisioning_timeout(&self) -> Duration {
        Duration::from_secs(self.cfg.reaper.provisioning_timeout_secs)
    }

    /// Borrow the configured periodic integrity-check job
    /// configuration. Cloned (cheaply — `IntegrityCheckConfig` is a
    /// handful of `u64` / `f64` / `bool` fields) by `serve` before
    /// the loop is spawned so the loop owns its config end-to-end.
    #[must_use]
    pub fn integrity_check_config(&self) -> crate::domain::integrity_check::IntegrityCheckConfig {
        self.cfg.integrity_check.clone()
    }

    // -----------------------------------------------------------------
    // PEP gate
    // -----------------------------------------------------------------

    /// PEP gate. Calls the platform-side `PolicyEnforcer`, returns the
    /// compiled [`AccessScope`] the caller is permitted to see for
    /// `(action, resource_id)` on the `Tenant` resource type. The
    /// PDP owns the cross-tenant decision — including subtree-clamp
    /// and platform-admin override — fed by the Tenant Resolver
    /// Plugin's hierarchy projection.
    ///
    /// `OWNER_TENANT_ID` is supplied by the call site per the
    /// `pep::TENANT` contract: `parent_id` for `create` /
    /// `list_children` (the action lives in the parent's scope) and
    /// the target tenant's own `id` for `read` / `update` / `delete`
    /// (a tenant row IS its own scope; the closure's `barrier` bit
    /// sits on `(ancestor, descendant)` pairs, so the PDP must
    /// receive the row's own id to evaluate barrier-clamp on
    /// self-managed descendants).
    ///
    /// `RESOURCE_ID` is set on the [`AccessRequest`] (when
    /// `resource_id.is_some()`) **in addition** to flowing through
    /// the standard `resource_id` argument. The duplication is
    /// intentional: the standard argument lands on
    /// `EvaluationRequest::resource.id` per the `AuthZEN` spec, while
    /// the `resource_property` slot is what the PEP compiler reads
    /// to bind the `InTenantSubtree(RESOURCE_ID, …)` predicate's
    /// property value at constraint-compile time. Without the
    /// property bind, a PDP that returns `InTenantSubtree` on
    /// `RESOURCE_ID` would compile cleanly but the secure-extension
    /// would have nothing to clamp against.
    ///
    /// Errors:
    /// - PDP `Denied` → [`DomainError::CrossTenantDenied`] (HTTP 403).
    /// - PDP transport failure → [`DomainError::ServiceUnavailable`]
    ///   (HTTP 503). DESIGN §4.3 mandates fail-closed; AM does not
    ///   provide a local authorization fallback.
    /// - Constraint compile failure (unsupported predicate shape,
    ///   empty constraints with `require_constraints=true`, etc.) →
    ///   [`DomainError::CrossTenantDenied`] (HTTP 403). The
    ///   `EnforcerError::CompileFailed → CrossTenantDenied` mapping
    ///   lives in [`crate::domain::error`]; this is **fail-closed**,
    ///   not a 5xx — a misconfigured policy bundle denies access
    ///   rather than leaking it via a silent `allow_all`.
    ///
    /// `require_constraints(true)` — the AM PEP-side
    /// `InTenantSubtree` compiler is live (gears-rust#1813) and
    /// the `tenants` entity now declares `resource_col = "id"`, so
    /// the compiled `AccessScope` materialises a subtree-clamp JOIN
    /// against `tenant_closure` at the database. A PDP that emits
    /// `decision: true, constraints: []` against `require_constraints
    /// = true` fails loudly via the `CompileFailed → CrossTenantDenied`
    /// mapping rather than silently widening the read.
    async fn authorize(
        &self,
        ctx: &SecurityContext,
        action: &str,
        owner_tenant_id: Uuid,
        resource_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        // Delegates to [`crate::domain::authz::authz_scope`] so the
        // PEP gate stays uniform across `TenantService` /
        // `UserService` / `MetadataService` / `ConversionService`.
        // `Tenant` is the one resource type whose `resource_id` is
        // optional (`create` / `list_children` have no single target).
        crate::domain::authz::authz_scope(
            &self.enforcer,
            ctx,
            &pep::TENANT,
            action,
            owner_tenant_id,
            resource_id,
            |req| req,
        )
        .await
    }

    // -----------------------------------------------------------------
    // Create child tenant (three-step saga)
    // -----------------------------------------------------------------

    /// Implements FEATURE `Create Child Tenant` (flow §2) + `Create-Tenant
    /// Saga` (algo §3). Runs saga steps 1–3 inline.
    ///
    /// An activation whose answer is lost is no error: the saga finds out
    /// that the tenant is active and returns it.
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access to the parent tenant.
    /// - [`DomainError::Validation`] when the parent is missing, outside
    ///   the caller's scope or not
    ///   `Active` (create under a suspended / deleted / provisioning
    ///   parent is rejected), or when `name` is empty or
    ///   all-whitespace. A valid name is persisted trimmed.
    /// - [`DomainError::ServiceUnavailable`] when the provider reports a
    ///   clean compensable failure; the `provisioning` row is removed.
    /// - [`DomainError::UnsupportedOperation`] when the provider signals
    ///   it cannot perform the requested provisioning.
    /// - [`DomainError::Internal`] when the provider outcome is ambiguous;
    ///   the `provisioning` row is left for the reaper to compensate.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-create-child-tenant:p1:inst-flow-create-service
    // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-create-tenant-saga:p1:inst-algo-saga-service
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-create-child-tenant-saga:p1:inst-dod-create-child-saga
    #[allow(
        clippy::cognitive_complexity,
        reason = "linear saga: authorize -> ancestor check -> validations -> insert -> IdP -> activate; \
                  splitting fragments the saga and obscures compensation branches"
    )]
    #[allow(
        clippy::too_many_lines,
        reason = "saga has six steps inline (PEP -> parent fetch -> tenant_type checker -> insert -> IdP dispatch with three compensation branches -> activate -> event); \
                  the hot variant is the linear happy path, hoisting compensation branches out splits the IdP-failure classification ladder into a method body that loses access to the saga's local state and forces re-clones"
    )]
    pub async fn create_tenant(
        &self,
        ctx: &SecurityContext,
        mut input: CreateTenantRequest,
    ) -> Result<Tenant, DomainError> {
        // PEP gate (DESIGN §4.2). resource_id=None — child not committed
        // yet; ownership PEP keys on parent_id.
        let scope = self
            .authorize(ctx, pep::actions::CREATE, input.parent_id, None)
            .await?;

        // Pure parse — derives the canonical UUIDv5 from the chained
        // GTS string. No IO. `gts::GtsId::try_new` enforces the chain
        // shape; `to_uuid()` is the same algorithm Types Registry
        // uses internally (`types-registry-sdk/src/models.rs:152`),
        // so the derived uuid is the lookup key the registry stores
        // under. Runs ahead of any registry-backed validation so a
        // malformed `tenant_type` string fails fast as
        // `InvalidTenantType` rather than after a wasted Types
        // Registry round-trip.
        let tenant_type_uuid = gts::GtsId::try_new(input.tenant_type.as_ref())
            .map_err(|e| DomainError::InvalidTenantType {
                detail: format!("invalid tenant_type chain `{}`: {e}", input.tenant_type),
            })?
            .to_uuid();

        // Saga pre-step: validate parent exists + is Active.
        // Read under the caller's scope, as `gate_listing_parent` does:
        // the permit alone does not say that the parent is in the
        // caller's subtree, the returned constraints do. A parent
        // outside it, or behind a barrier, is answered as a missing one.
        // Runs BEFORE
        // any registry-backed GTS validation so a Types Registry
        // outage cannot mask `parent tenant not found / not active`
        // as a 503 or add external latency to a request that would
        // fail locally anyway — same error-channel protection that
        // `update_tenant` already applies.
        let parent = self
            .repo
            .find_by_id(&scope, input.parent_id)
            .await?
            .ok_or_else(|| DomainError::Validation {
                detail: format!("parent tenant {} not found", input.parent_id),
            })?;
        if !matches!(parent.status, TenantStatus::Active) {
            return Err(DomainError::Validation {
                detail: format!(
                    "parent tenant {} not active (status={:?}); child creation requires active parent",
                    parent.id, parent.status
                ),
            });
        }

        // Normalize the owned name, then check the fixed DTO contract before
        // any write or IdP call. Opaque provisioning metadata is not cloned.
        input.name = verify_tenant_name("create_tenant", input.name)?.into_inner();
        reject_reserved_tenant_name("create_tenant", input.child_id, &input.name)?;
        input.validate().map_err(|error| DomainError::Validation {
            detail: format!("create_tenant: {error}"),
        })?;
        let name = input.name;
        // No AM-side schema validation of `input.provisioning_metadata`:
        // the IdP plugin owns that shape end-to-end per the
        // IdP-metadata isolation contract. A misshaped payload
        // surfaces during the IdP call below and routes through
        // the standard `IdpProvisionFailure` ladder.
        //
        // Size-only cap is enforced here: the blob will be reshipped
        // on every subsequent IdP call via `TenantContext::metadata`,
        // so an unbounded payload amplifies per user-op (not per
        // provisioning call). Cap at the AM boundary before the
        // saga's first DB write so an oversize payload never
        // produces a `provisioning` row.
        check_idp_metadata_size(
            "create_tenant.provisioning_metadata",
            input.provisioning_metadata.as_ref(),
        )?;

        // Pre-saga gate — `inst-algo-saga-type-check`. Pre-write
        // tenant-type compatibility barrier (FEATURE 2.3
        // `tenant-type-enforcement`). Runs BEFORE the `provisioning`
        // row insert (saga step 1) so an incompatible parent / child
        // type pairing never produces a `tenants` row, and BEFORE the
        // depth check so type-incompatibility reports as
        // `type_not_allowed` rather than masking under a depth
        // rejection. Registry unavailability surfaces as
        // `service_unavailable` (HTTP 503) with no DB side effects.
        self.tenant_type_checker
            .check_parent_child(ctx, parent.tenant_type_uuid, tenant_type_uuid)
            .await?;

        // `checked_add` rather than `saturating_add` so an overflow
        // surfaces as a loud `Internal` rather than silently saturating
        // and tripping the threshold check below with a misleading
        // `observed_depth = u32::MAX`. `AccountManagementConfig::validate`
        // bounds `depth_threshold ≤ MAX_DEPTH_THRESHOLD` (1_000_000),
        // and the schema-level depth column is `INT4` whose values
        // never approach `u32::MAX` in practice, so this is purely
        // defensive.
        let observed_depth = parent.depth.checked_add(1).ok_or_else(|| {
            DomainError::internal(format!(
                "parent.depth + 1 overflowed u32 (parent_id={}, parent.depth={})",
                parent.id, parent.depth,
            ))
        })?;
        let threshold = self.cfg.hierarchy.depth_threshold;
        let threshold_str = threshold.to_string();

        // Per `algo-depth-threshold-evaluation` (feature-tenant-
        // hierarchy-management.md §3 lines 301-308) the contract is:
        //   IF depth ≤ threshold → proceed silently
        //   ELSE IF advisory     → emit + proceed
        //   ELSE strict          → reject with `tenant_depth_exceeded`
        // Both branches fire at `depth > threshold`. Strict-mode is
        // checked first so a strict reject pre-empts the advisory
        // emission at the same boundary.
        // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-depth-threshold-evaluation:p1:inst-algo-depth-evaluate-create
        // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-depth-threshold:p1:inst-dod-depth-threshold-create
        if observed_depth > threshold {
            if self.cfg.hierarchy.depth_strict_mode {
                emit_metric(
                    AM_HIERARCHY_DEPTH_EXCEEDANCE,
                    MetricKind::Counter,
                    &[
                        ("mode", "strict"),
                        ("outcome", "reject"),
                        ("threshold", threshold_str.as_str()),
                    ],
                );
                return Err(DomainError::TenantDepthExceeded {
                    detail: format!("child depth {observed_depth} > strict limit {threshold}"),
                });
            }

            // Advisory mode — log + metric, then proceed. The log
            // structure is fingerprinted by AC `inst-algo-depth-
            // advisory-log` (line 305).
            warn!(
                target: "am.tenant.hierarchy",
                tenant_id = %input.child_id,
                parent_id = %parent.id,
                observed_depth,
                threshold,
                "tenant hierarchy advisory depth threshold exceeded"
            );
            emit_metric(
                AM_HIERARCHY_DEPTH_EXCEEDANCE,
                MetricKind::Counter,
                &[
                    ("mode", "advisory"),
                    ("outcome", "warn"),
                    ("threshold", threshold_str.as_str()),
                ],
            );
        }
        // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-depth-threshold:p1:inst-dod-depth-threshold-create
        // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-depth-threshold-evaluation:p1:inst-algo-depth-evaluate-create

        // Saga step 1 — insert `provisioning` row (no closure writes).
        let new_tenant = NewTenant {
            id: input.child_id,
            parent_id: Some(parent.id),
            name: name.as_str().to_owned(),
            self_managed: input.self_managed,
            tenant_type_uuid,
            depth: observed_depth,
        };
        let provisioning_row = self
            .repo
            .insert_provisioning(&AccessScope::allow_all(), &new_tenant)
            .await?;

        // Saga step 2 — invoke IdP provider outside any TX.
        // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provision:p1:inst-dod-idp-provision-call
        let parent_ctx = self
            .load_tenant_context(CallerOrigin::Request(ctx), parent.id)
            .await?;
        let mut req = IdpProvisionTenantRequest::new(
            provisioning_row.id,
            parent.id,
            name.as_str().to_owned(),
            input.tenant_type.clone(),
        )
        .with_parent_context((&parent_ctx).into());
        if let Some(meta) = input.provisioning_metadata.clone() {
            req = req.with_metadata(meta);
        }
        let provision_result = match self.idp.provision_tenant(ctx, &req).await {
            Ok(result) => {
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "idp"),
                        ("op", "provision_tenant"),
                        ("outcome", "success"),
                    ],
                );
                result
            }
            Err(failure) => {
                // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provisioning-failure:p1:inst-dod-idp-provision-failure-classify
                emit_metric(
                    AM_DEPENDENCY_HEALTH,
                    MetricKind::Counter,
                    &[
                        ("target", "idp"),
                        ("op", "provision_tenant"),
                        ("outcome", failure.as_metric_label()),
                    ],
                );
                match failure {
                    IdpProvisionFailure::CleanFailure { detail } => {
                        // Compensating TX — delete the provisioning row. No
                        // closure cleanup needed: nothing was ever written.
                        // Log compensation failures but always return the
                        // original IdP error so the caller sees the right
                        // variant; a stray provisioning row is handled by
                        // the reaper.
                        if let Err(e) = self
                            .repo
                            // Saga path: pass `None` so the repo
                            // fences the DELETE on `claimed_by IS
                            // NULL`. If a peer reaper claimed the
                            // row mid-IdP-call (timeout-driven
                            // takeover), the compensation MUST
                            // refuse rather than erase the
                            // reaper's in-flight work.
                            .compensate_provisioning(
                                &AccessScope::allow_all(),
                                provisioning_row.id,
                                None,
                            )
                            .await
                        {
                            warn!(
                                target: "am.tenant.saga",
                                tenant_id = %provisioning_row.id,
                                error = %e,
                                "compensate_provisioning failed after IdP CleanFailure; \
                                 provisioning row left for reaper"
                            );
                            // Mirrors the reaper-side
                            // `compensate_failed` counter so the
                            // dashboard can show saga-vs-reaper
                            // compensation ratios. Distinct `job`
                            // label so saga-side compensation
                            // health is separable from the reaper
                            // safety-net.
                            emit_metric(
                                AM_TENANT_RETENTION,
                                MetricKind::Counter,
                                &[
                                    ("retention_job", "saga_compensation"),
                                    ("outcome", "compensate_failed"),
                                ],
                            );
                        }
                        return Err(IdpProvisionFailure::CleanFailure { detail }
                            .into_domain_error(provisioning_row.id));
                    }
                    IdpProvisionFailure::Ambiguous { detail } => {
                        // Leave the provisioning row in place for the reaper,
                        // which can have removed it meanwhile.
                        // The `From<IdpProvisionFailure> for DomainError` impl
                        // redacts the raw provider detail so vendor text
                        // never reaches the public envelope.
                        self.keep_row_for_reaper(&provisioning_row).await;
                        return Err(IdpProvisionFailure::Ambiguous { detail }
                            .into_domain_error(provisioning_row.id));
                    }
                    IdpProvisionFailure::UnsupportedOperation { detail } => {
                        // Treat as clean compensable — no IdP-side state exists.
                        // Same compensation-failure policy as CleanFailure above.
                        if let Err(e) = self
                            .repo
                            // Saga path: pass `None` so the repo
                            // fences the DELETE on `claimed_by IS
                            // NULL`. If a peer reaper claimed the
                            // row mid-IdP-call (timeout-driven
                            // takeover), the compensation MUST
                            // refuse rather than erase the
                            // reaper's in-flight work.
                            .compensate_provisioning(
                                &AccessScope::allow_all(),
                                provisioning_row.id,
                                None,
                            )
                            .await
                        {
                            warn!(
                                target: "am.tenant.saga",
                                tenant_id = %provisioning_row.id,
                                error = %e,
                                "compensate_provisioning failed after IdP UnsupportedOperation; \
                                 provisioning row left for reaper"
                            );
                            emit_metric(
                                AM_TENANT_RETENTION,
                                MetricKind::Counter,
                                &[
                                    ("retention_job", "saga_compensation"),
                                    ("outcome", "compensate_failed"),
                                ],
                            );
                        }
                        return Err(IdpProvisionFailure::UnsupportedOperation { detail }
                            .into_domain_error(provisioning_row.id));
                    }
                    IdpProvisionFailure::InvalidInput { detail, field } => {
                        // Permanent client error: the plugin rejected
                        // the request shape BEFORE making any provider
                        // call. Compensate the `provisioning` row
                        // (same shape as CleanFailure — nothing on the
                        // IdP side to undo) and surface as 400
                        // invalid_argument so the caller sees "fix
                        // your request" rather than "retry later".
                        if let Err(e) = self
                            .repo
                            // Saga path: pass `None` so the repo
                            // fences the DELETE on `claimed_by IS
                            // NULL`. Symmetric with the CleanFailure /
                            // UnsupportedOperation arms above — a peer
                            // reaper mid-takeover must not be erased
                            // by the saga's compensation.
                            .compensate_provisioning(
                                &AccessScope::allow_all(),
                                provisioning_row.id,
                                None,
                            )
                            .await
                        {
                            warn!(
                                target: "am.tenant.saga",
                                tenant_id = %provisioning_row.id,
                                error = %e,
                                "compensate_provisioning failed after IdP InvalidInput; \
                                 provisioning row left for reaper"
                            );
                            emit_metric(
                                AM_TENANT_RETENTION,
                                MetricKind::Counter,
                                &[
                                    ("job", "saga_compensation"),
                                    ("outcome", "compensate_failed"),
                                ],
                            );
                        }
                        return Err(IdpProvisionFailure::InvalidInput { detail, field }
                            .into_domain_error(provisioning_row.id));
                    }
                    other => {
                        // SDK is `#[non_exhaustive]`; future variants
                        // arrive without an AM-side recompile. We do
                        // not know whether the new variant proves
                        // "no IdP-side state retained" (compensable)
                        // or leaves residue (ambiguous), so we take
                        // the conservative path: leave the
                        // provisioning row for the reaper to
                        // compensate, and surface as the From-impl
                        // wildcard chooses (Internal). Logged loudly
                        // so the missing arm surfaces in operator
                        // logs the moment the new variant ships.
                        tracing::error!(
                            target: "am.tenant.saga",
                            tenant_id = %provisioning_row.id,
                            variant = other.as_metric_label(),
                            "unknown IdpProvisionFailure variant; treating as Ambiguous (provisioning row left for reaper)"
                        );
                        self.keep_row_for_reaper(&provisioning_row).await;
                        return Err(other.into_domain_error(provisioning_row.id));
                    }
                }
                // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provisioning-failure:p1:inst-dod-idp-provision-failure-classify
            }
        };
        // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provision:p1:inst-dod-idp-provision-call

        // Saga step 3 — finalize: load the ancestor chain, build closure
        // rows, and flip the tenant to Active in one TX. The caller
        // already holds the parent row in scope, so feed `parent.id`
        // directly to skip the redundant child-row fetch the previous
        // child-keyed shape required.
        //
        // Best-effort IdP+row compensation on step-3 failure: once
        // `provision_tenant` succeeded the IdP holds vendor-side
        // state. If the closure load or `activate_tenant` step then
        // fails, we claim the row and run a best-effort
        // `deprovision_tenant` + row compensation here so the failure
        // does not leave orphaned IdP state until the next reaper
        // tick. Failures of the compensation itself are logged and the
        // original error is propagated unchanged — the reaper still
        // owns the last-resort cleanup if any compensation step fails.
        //
        // If the claim shows that the tenant is active, only the answer
        // of the activation was lost: nothing is undone and the saga
        // goes on with that row.
        // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provision:p1:inst-dod-idp-provision-metadata
        let idp_metadata = provision_result.metadata;
        // Size cap on the plugin-returned blob: same
        // `MAX_IDP_METADATA_BYTES` budget as the caller-supplied
        // input above. Reject + run best-effort `deprovision_tenant`
        // compensation so an oversize plugin blob does not orphan
        // vendor-side state OR get persisted into
        // `tenant_idp_metadata` past the boundary cap.
        if let Err(size_err) =
            check_idp_metadata_size("create_tenant.idp_returned_metadata", idp_metadata.as_ref())
        {
            tracing::warn!(
                target: "am.tenant.saga",
                tenant_id = %provisioning_row.id,
                error = %size_err,
                "plugin returned an oversize idp metadata blob; running best-effort \
                 IdP compensation so the vendor-side tenant does not orphan"
            );
            self.compensate_failed_activation(
                ctx,
                &parent,
                &provisioning_row,
                input.tenant_type.clone(),
                name.as_str().to_owned(),
                idp_metadata.as_ref(),
            )
            .await;
            return Err(size_err);
        }
        // Persist plugin-private metadata BEFORE `finalize_provisioning`
        // opens its SERIALIZABLE TX: the reaper rebuilds
        // `IdpDeprovisionTenantRequest` exclusively from
        // `tenant_idp_metadata`, so without this up-front upsert any
        // post-activation failure would leak vendor-side state with no
        // local record. Successful activation overwrites this row
        // atomically with the status flip (idempotent).
        // Route through compensate_failed_activation: a bare ? on the
        // upsert leaks vendor-side state when the DB blip beats the
        // next reaper tick.
        if let Err(upsert_err) = self
            .repo
            .upsert_idp_metadata(
                &AccessScope::allow_all(),
                provisioning_row.id,
                idp_metadata.as_ref(),
            )
            .await
        {
            tracing::warn!(
                target: "am.tenant.saga",
                tenant_id = %provisioning_row.id,
                error = %upsert_err,
                "saga step-3 pre-activation metadata upsert failed; running best-effort \
                 IdP compensation so the vendor-side tenant does not orphan"
            );
            self.compensate_failed_activation(
                ctx,
                &parent,
                &provisioning_row,
                input.tenant_type.clone(),
                name.as_str().to_owned(),
                idp_metadata.as_ref(),
            )
            .await;
            return Err(upsert_err);
        }
        let activated = match self
            .finalize_provisioning(
                &parent,
                &provisioning_row,
                input.self_managed,
                idp_metadata.as_ref(),
            )
            .await
        {
            Ok(row) => row,
            Err(err) => {
                // Pass the same `idp_metadata` blob through to the
                // compensation path so `deprovision_tenant` sees the
                // plugin's own per-tenant state when tearing down.
                let already_active = self
                    .compensate_failed_activation(
                        ctx,
                        &parent,
                        &provisioning_row,
                        input.tenant_type.clone(),
                        name.as_str().to_owned(),
                        idp_metadata.as_ref(),
                    )
                    .await;
                let Some(row) = already_active else {
                    return Err(err);
                };
                warn!(
                    target: "am.tenant.saga",
                    tenant_id = %row.id,
                    error = %err,
                    "the activation is stored and only its answer was lost; \
                     the tenant is active and nothing was undone"
                );
                emit_metric(
                    AM_TENANT_RETENTION,
                    MetricKind::Counter,
                    &[
                        ("retention_job", "saga_compensation"),
                        ("outcome", "already_active"),
                    ],
                );
                row
            }
        };
        // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-idp-tenant-provision:p1:inst-dod-idp-provision-metadata

        // TODO(events): emit AM event when platform event-bus lands.
        // Placeholder log marks the emission point so the future
        // event-bus wiring can replace this site without losing the
        // payload shape.
        tracing::info!(
            target: "am.events",
            kind = "tenantStateChanged",
            actor = "tenant_scoped",
            subject_id = %ctx.subject_id(),
            subject_tenant_id = %ctx.subject_tenant_id(),
            tenant_id = %activated.id,
            event = "created",
            parent_id = ?activated.parent_id,
            tenant_type = %input.tenant_type,
            self_managed = input.self_managed,
            depth = activated.depth,
            "am tenant state changed"
        );

        // Saga step 3 returns an `Active` row, so lowering through the
        // `is_sdk_visible` invariant is safe.
        // tenant_type forwarded verbatim — chain already validated
        // upstream, so no registry read follows the activation. The
        // typed `GtsTypeId` lowers to the SDK's `Option<String>` wire form.
        // A freshly created tenant is always a 0-child leaf; `child_count`
        // resolves to 0 regardless of scope, so the saga's `allow_all`
        // posture is fine here.
        self.lower_to_tenant(
            &AccessScope::allow_all(),
            activated,
            Some(input.tenant_type.into_string()),
        )
        .await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-create-child-tenant-saga:p1:inst-dod-create-child-saga
    // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-create-tenant-saga:p1:inst-algo-saga-service
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-create-child-tenant:p1:inst-flow-create-service

    /// Saga step 3 inner pipeline: load ancestor chain → build
    /// closure rows → flip the tenant to `Active`. Extracted so the
    /// caller (`create_tenant`) can wrap it in a single error-handling
    /// `match` and drive [`Self::compensate_failed_activation`] on
    /// any failure.
    async fn finalize_provisioning(
        &self,
        parent: &TenantModel,
        provisioning_row: &TenantModel,
        self_managed: bool,
        idp_metadata: Option<&Value>,
    ) -> Result<TenantModel, DomainError> {
        // No AM-side schema validation of the IdP-returned blob —
        // the plugin owns the shape end-to-end per the IdP-metadata
        // isolation contract. Whatever the plugin produced is
        // persisted verbatim in `tenant_idp_metadata` and replayed
        // through `TenantContext::metadata` on every subsequent
        // IdP call for this tenant. The `MAX_IDP_METADATA_BYTES`
        // size cap IS enforced upstream in `create_tenant` against
        // both the caller-supplied input and the plugin-returned
        // blob before we reach this finalizer (see
        // `check_idp_metadata_size` call site upstream).
        let ancestors = self
            .repo
            .load_ancestor_chain_through_parent(&AccessScope::allow_all(), parent.id)
            .await?;
        let closure_rows = build_activation_rows(
            provisioning_row.id,
            TenantStatus::Active,
            self_managed,
            ancestors.as_slice(),
        );
        self.repo
            .activate_tenant(
                &AccessScope::allow_all(),
                provisioning_row.id,
                provisioning_row.created_at,
                &closure_rows,
                idp_metadata,
            )
            .await
    }

    /// Best-effort cleanup after `finalize_provisioning` fails post-
    /// `idp.provision_tenant` success. Runs:
    ///   1. [`claim_or_put_back`]. The error of the activation does not
    ///      say that the tenant is not active, the claim does. Without the
    ///      claim nothing is undone. If the reaper has removed the row while
    ///      `provision_tenant` was still running, the row is put back for
    ///      the next steps;
    ///   2. `idp.deprovision_tenant` to release vendor-side state;
    ///   3. `compensate_provisioning` to remove the local `Provisioning`
    ///      row, fenced on the claim (skipped on `Retryable` /
    ///      `Terminal` outcomes of step 2 — those need vendor-side
    ///      retry, not a row delete).
    ///
    /// When step 2 or 3 does not finish, the claim is released. The reaper
    /// then takes the row as soon as it is older than
    /// `provisioning_timeout_secs`, as it does with an unclaimed one.
    ///
    /// Returns the row of this request when the tenant turns out to be
    /// active: the activation went through and only its answer was lost.
    /// (That cannot happen to the callers that have not tried to activate
    /// it yet.) Otherwise the caller propagates the **original** error.
    /// Every failure here is logged at `am.tenant.saga` and
    /// suppressed.
    ///
    /// The reaper remains the last-resort cleanup, but only for a row that
    /// is still `Provisioning`. If the row is gone and cannot be put back,
    /// an `IdP` part of this request can remain with nothing in AM that
    /// points to it. If the claim failed with an error, the tenant can be
    /// active. Both have their own line.
    async fn compensate_failed_activation(
        &self,
        ctx: &SecurityContext,
        parent: &TenantModel,
        provisioning_row: &TenantModel,
        tenant_type: gts::GtsTypeId,
        tenant_name: String,
        idp_metadata: Option<&Value>,
    ) -> Option<TenantModel> {
        let _ = parent;
        let provisioning_id = provisioning_row.id;
        // Step 1 — the claim. Without it nothing is undone: the row and its
        // IdP part belong to somebody else, or nobody knows to whom.
        let on_drop = WarnOnDrop {
            tenant_id: provisioning_id,
            consequence: MAY_BE_ACTIVE,
        };
        let claim = claim_or_put_back(&*self.repo, provisioning_row, idp_metadata, PATIENCE).await;
        on_drop.disarm();
        match claim {
            Ok(CompensationClaim::Claimed(worker_id)) => {
                self.compensate_claimed(
                    ctx,
                    provisioning_id,
                    worker_id,
                    tenant_type,
                    tenant_name,
                    idp_metadata,
                )
                .await;
                None
            }
            Ok(CompensationClaim::Active(row)) if row.created_at == provisioning_row.created_at => {
                Some(row)
            }
            not_claimed => {
                warn_not_claimed(provisioning_id, not_claimed, MAY_BE_ACTIVE);
                None
            }
        }
    }

    /// The `IdP` does not say how the provisioning of `provisioning_row` ended.
    /// The saga undoes nothing: it only makes sure that the row is there for
    /// the reaper ([`keep_for_reaper`]). The caller propagates the answer of
    /// the `IdP`; a row that could not be kept is logged at `am.tenant.saga`.
    async fn keep_row_for_reaper(&self, provisioning_row: &TenantModel) {
        if !reaper_is_near(provisioning_row, self.provisioning_timeout()) {
            return;
        }
        let on_drop = WarnOnDrop {
            tenant_id: provisioning_row.id,
            consequence: MAY_REMAIN,
        };
        let kept = keep_for_reaper(&*self.repo, provisioning_row, PATIENCE).await;
        on_drop.disarm();
        warn_not_claimed(provisioning_row.id, kept, MAY_REMAIN);
    }

    /// Steps 2 and 3 of [`Self::compensate_failed_activation`], with the
    /// claim of `worker_id` on the row.
    #[allow(
        clippy::cognitive_complexity,
        reason = "best-effort multi-step compensation: each branch logs a distinct outcome and degrades silently to the reaper; collapsing the IdP/row legs hides which step ran"
    )]
    async fn compensate_claimed(
        &self,
        ctx: &SecurityContext,
        provisioning_id: Uuid,
        worker_id: Uuid,
        tenant_type: gts::GtsTypeId,
        tenant_name: String,
        idp_metadata: Option<&Value>,
    ) {
        // Step 2 — vendor-side cleanup. We only run the row delete
        // when the IdP confirms there is nothing left to orphan
        // (`Ok` / `NotFound` / `UnsupportedOperation` under
        // `idp.required=false`). Retryable / Terminal failures —
        // and `UnsupportedOperation` from a real plugin under
        // `idp.required=true` — require vendor-side resolution;
        // leave the row for the reaper, which already classifies
        // these outcomes correctly.
        //
        // Build the AM-internal `TenantContext` from the saga's
        // in-scope facts: the in-flight tenant id + name + chained
        // type the caller submitted (saga step 2 already validated
        // the chain shape via `tenant_type_uuid` derivation) plus
        // whatever the plugin returned from `provision_tenant`.
        // Convert to the SDK envelope `IdpTenantContext` at the
        // `IdpPluginClient::deprovision_tenant` boundary so the
        // public plugin contract sees only the SDK type — the
        // internal `TenantContext` is kept distinct so future
        // AM-internal additions do not leak through the SPI.
        let tenant_context = TenantContext::new(
            provisioning_id,
            tenant_name,
            tenant_type,
            idp_metadata.cloned(),
        );
        let idp_clean = match self
            .idp
            .deprovision_tenant(
                ctx,
                &IdpDeprovisionTenantRequest::new(IdpTenantContext::from(&tenant_context)),
            )
            .await
        {
            Ok(()) | Err(IdpDeprovisionFailure::NotFound { .. }) => true,
            Err(IdpDeprovisionFailure::UnsupportedOperation { .. }) => {
                // Symmetric with the retention pipeline (see
                // `process_single_hard_delete`'s `UnsupportedOperation`
                // arm) and the reaper (`classify_deprovision`):
                // `UnsupportedOperation` is only safe to treat as
                // "no IdP-side state retained" when the deployment
                // explicitly opted out of an IdP via
                // `cfg.idp.required = false` (the wired-in
                // `NoopIdpProvider` path). A real plugin returning
                // this variant under `idp.required = true` signals
                // that vendor-side state may exist but the plugin
                // can't deprovision it — hard-deleting the AM row
                // would orphan that state with no local repair
                // handle. Defer to the reaper instead.
                if self.cfg.idp.required {
                    warn!(
                        target: "am.tenant.saga",
                        tenant_id = %provisioning_id,
                        outcome = "unsupported_required",
                        "saga step-3 compensation: IdP plugin returned UnsupportedOperation \
                         but idp.required=true; refusing to orphan vendor-side state, \
                         leaving provisioning row for the reaper"
                    );
                    emit_metric(
                        AM_TENANT_RETENTION,
                        MetricKind::Counter,
                        &[
                            ("retention_job", "saga_compensation"),
                            ("outcome", "unsupported_required"),
                        ],
                    );
                    false
                } else {
                    true
                }
            }
            Err(failure) => {
                let label = failure.as_metric_label();
                warn!(
                    target: "am.tenant.saga",
                    tenant_id = %provisioning_id,
                    outcome = label,
                    "saga step-3 compensation: IdP deprovision did not confirm cleanup; \
                     leaving provisioning row for the reaper"
                );
                // Saga-side step-3 cleanup that did not confirm
                // vendor-side teardown. Distinct `outcome` label so
                // operators can tell this apart from a storage
                // fault on the row delete below; both are still
                // "saga failed → reaper covers", but the remediation
                // is different (IdP plugin health vs DB health).
                emit_metric(
                    AM_TENANT_RETENTION,
                    MetricKind::Counter,
                    &[
                        ("retention_job", "saga_compensation"),
                        ("outcome", "idp_unconfirmed"),
                    ],
                );
                false
            }
        };
        if !idp_clean {
            self.release_compensation_claim(provisioning_id, worker_id)
                .await;
            return;
        }

        // Step 3 — local row delete, fenced on our claim and no
        // terminal stamp. A `Conflict` here means that the claim
        // outlived `RETENTION_CLAIM_TTL` during step 2 and the reaper
        // took it over — log and let the reaper's own
        // `compensate_provisioning_row` finish the cleanup.
        if let Err(err) = self
            .repo
            .compensate_provisioning(&AccessScope::allow_all(), provisioning_id, Some(worker_id))
            .await
        {
            warn!(
                target: "am.tenant.saga",
                tenant_id = %provisioning_id,
                error = %err,
                "saga step-3 compensation: row delete failed (the reaper may have \
                 taken the claim over); leaving for the reaper"
            );
            emit_metric(
                AM_TENANT_RETENTION,
                MetricKind::Counter,
                &[
                    ("retention_job", "saga_compensation"),
                    ("outcome", "compensate_failed"),
                ],
            );
            self.release_compensation_claim(provisioning_id, worker_id)
                .await;
        }
    }

    /// Give back a row that [`Self::compensate_failed_activation`] has
    /// claimed and did not delete ([`release_claim`]). `RETENTION_CLAIM_TTL`
    /// is the fallback if this call does not land.
    async fn release_compensation_claim(&self, tenant_id: Uuid, worker_id: Uuid) {
        if let Err(err) = release_claim(&*self.repo, tenant_id, worker_id).await {
            warn!(
                target: "am.tenant.saga",
                tenant_id = %tenant_id,
                error = %err,
                "saga step-3 compensation: failed to clear claim; will be released by \
                 RETENTION_CLAIM_TTL"
            );
            emit_metric(
                AM_TENANT_RETENTION,
                MetricKind::Counter,
                &[
                    ("retention_job", "saga_compensation"),
                    ("outcome", "claim_clear_failed"),
                ],
            );
        }
    }

    // -----------------------------------------------------------------
    // Read tenant details
    // -----------------------------------------------------------------

    /// Implements FEATURE `Read Tenant Details`. Returns `NotFound` when
    /// the row is absent OR the row is SDK-invisible (`Provisioning`).
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access to the target tenant.
    /// - [`DomainError::NotFound`] when the tenant does not exist or is in
    ///   the internal `Provisioning` state.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-read-tenant:p1:inst-flow-read-service
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-tenant-read-scope:p1:inst-dod-read-scope-service
    pub async fn get_tenant(&self, ctx: &SecurityContext, id: Uuid) -> Result<Tenant, DomainError> {
        // PEP gate (DESIGN §4.2) + DB-level subtree clamp (gears-rust#1813).
        // scope flows into the read so an out-of-subtree caller
        // collapses to NotFound at the DB JOIN, not just at the PEP gate.
        let scope = self
            .authorize(ctx, pep::actions::READ, id, Some(id))
            .await?;
        // Direct-child carve-out across self-managed barriers. When
        // the standard Respect-scope read collapses to `None`, the
        // target may still be a *direct* child of a Respect-reachable
        // tenant (the canonical case: `P` reads its self-managed
        // direct child `S`; `(P, S).barrier = 1` hides `S` from the
        // standard read, but the identity-level contract opens it).
        // We retry under a barrier-relaxed clone of the same scope,
        // then re-check that the candidate's `parent_id` is reachable
        // under the original (barrier-respecting) scope. This bounds
        // the carve-out to "identity of a direct child of any
        // Respect-visible tenant" and never leaks anything below a
        // barrier — `(S, GC)` rows stay barrier-clamped because `S`
        // itself is not Respect-reachable, so the parent re-check on
        // `GC.parent = S` fails.
        let tenant =
            if let Some(t) = self.repo.find_by_id(&scope, id).await? {
                t
            } else {
                let relaxed = scope_util::relax_barriers(&scope);
                let candidate = self.repo.find_by_id(&relaxed, id).await?.ok_or_else(|| {
                    DomainError::NotFound {
                        detail: format!("tenant {id} not found"),
                        resource: id.to_string(),
                    }
                })?;
                // Root tenants have no parent — carve-out can never apply
                // (the root is its own scope-root and the standard read
                // above would have already succeeded if the caller is
                // permitted at all).
                let parent_id = candidate.parent_id.ok_or_else(|| DomainError::NotFound {
                    detail: format!("tenant {id} not found"),
                    resource: id.to_string(),
                })?;
                // Parent reachability re-check under the ORIGINAL
                // (Respect) scope: if the candidate's parent is not
                // Respect-visible to the caller, the candidate sits
                // strictly below an unreachable boundary and must
                // collapse to `NotFound`.
                if self.repo.find_by_id(&scope, parent_id).await?.is_none() {
                    return Err(DomainError::NotFound {
                        detail: format!("tenant {id} not found"),
                        resource: id.to_string(),
                    });
                }
                candidate
            };
        // `Provisioning` is AM-internal and has no SDK representation.
        // `Deleted` rows are public tombstones (the `Tenant` projection
        // carries `deleted_at`), so they are returned as-is —
        // matching the SDK contract.
        if matches!(tenant.status, TenantStatus::Provisioning) {
            return Err(DomainError::NotFound {
                detail: format!("tenant {id} not found"),
                resource: id.to_string(),
            });
        }
        let tenant_type = self
            .resolve_tenant_type(ctx, tenant.tenant_type_uuid)
            .await?;
        self.lower_to_tenant(&scope, tenant, tenant_type).await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-tenant-read-scope:p1:inst-dod-read-scope-service
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-read-tenant:p1:inst-flow-read-service

    // -----------------------------------------------------------------
    // List children (paginated, status-filterable)
    // -----------------------------------------------------------------

    /// PEP gate plus parent-existence gate shared by `list_children`
    /// and `list_descendants`: authorize `LIST_CHILDREN` on
    /// `parent_id` (DESIGN §4.2, DB-level subtree clamp per
    /// gears-rust#1813; `resource_id = None` because listings return a
    /// collection), then require the parent to exist and be
    /// SDK-visible under the PDP-emitted barrier-respecting scope — an
    /// out-of-subtree or past-barrier parent collapses to `NotFound`
    /// at the DB JOIN, not just at the PEP gate.
    async fn gate_listing_parent(
        &self,
        ctx: &SecurityContext,
        parent_id: Uuid,
    ) -> Result<(AccessScope, TenantModel), DomainError> {
        let scope = self
            .authorize(ctx, pep::actions::LIST_CHILDREN, parent_id, None)
            .await?;
        let parent = self
            .repo
            .find_by_id(&scope, parent_id)
            .await?
            .ok_or_else(|| DomainError::NotFound {
                detail: format!("tenant {parent_id} not found"),
                resource: parent_id.to_string(),
            })?;
        if !parent.status.is_sdk_visible() {
            return Err(DomainError::NotFound {
                detail: format!("tenant {parent_id} not found"),
                resource: parent_id.to_string(),
            });
        }
        Ok((scope, parent))
    }

    /// Implements FEATURE `List Children (Paginated, Status-Filterable)`.
    /// The parent itself must exist + be SDK-visible, otherwise the
    /// whole call is `NotFound`.
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access to the parent tenant.
    /// - [`DomainError::NotFound`] when the parent does not exist or is
    ///   SDK-invisible (`Provisioning`). Repository-level errors are
    ///   propagated unchanged.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-list-children:p1:inst-flow-listch-service
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-children-query-paginated:p1:inst-dod-children-query-service
    pub async fn list_children(
        &self,
        ctx: &SecurityContext,
        parent_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<Tenant>, DomainError> {
        // PEP gate (DESIGN §4.2) + DB-level subtree clamp (gears-rust#1813).
        // scope flows into the read so an out-of-subtree caller
        // collapses to NotFound at the DB JOIN, not just at the PEP gate.
        // resource_id=None — listings return a collection, not a single row.
        let (scope, _parent) = self.gate_listing_parent(ctx, parent_id).await?;
        // Direct-child carve-out: the parent-existence gate above
        // stays under the PDP-emitted barrier-respecting scope, so any
        // `parent_id` past a self-managed barrier already collapses to
        // `NotFound`. For the listing call itself we relax barriers so
        // a Respect-visible parent's *direct* self-managed children
        // surface in the identity-level enumeration. The depth-1 SQL
        // pin `tenants.parent_id = $parent_id` (applied inside
        // `TenantRepo::list_children`) bounds the relaxed scope to
        // direct children only — nothing below a barrier is exposed.
        // See `scope_util` for the broader invariant table and why
        // this cannot be expressed as a PDP-side `BarrierMode::Ignore`.
        let relaxed = scope_util::relax_barriers(&scope);
        let mut page = self.repo.list_children(&relaxed, parent_id, query).await?;
        // Defense-in-depth: drop any `Provisioning` row that slips
        // through the repo filter before we lower the page to the
        // public shape (where `Provisioning` is unrepresentable).
        page.items.retain(|r| r.status.is_sdk_visible());
        // Pass the original (barrier-respecting) scope, not the
        // `relaxed` one used for the listing query: a self-managed
        // child's own subtree stays behind its barrier, so its
        // `child_count` is scope-filtered to what the caller may see.
        self.lower_to_tenant_page(ctx, &scope, page).await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-children-query-paginated:p1:inst-dod-children-query-service
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-list-children:p1:inst-flow-listch-service

    // -----------------------------------------------------------------
    // List descendants (recursive children listing)
    // -----------------------------------------------------------------

    /// Implements the `recursive=true` mode of FEATURE `List Children`
    /// (`algo-recursive-visible-set`): every descendant of `root_id`
    /// that iterating `list_children` level by level would reach under
    /// the caller's scope, cursor-paginated, each row with its ancestor
    /// chain relative to `root_id`.
    ///
    /// Visibility is the `list_children` direct-child carve-out
    /// generalised over the subtree: the repository lists rows whose
    /// parent is in `root_id`'s subtree AND visible under the
    /// PDP-emitted scope, with the rows themselves under the
    /// barrier-relaxed clone — so a self-managed direct child of any
    /// visible tenant is returned as an identity and nothing below a
    /// barrier ever is. `child_count` and the ancestor rows are read
    /// under the original scope, and a row whose chain comes back with
    /// a hole (an ancestor on the path not visible under that scope —
    /// a per-descendant `descendant_status` list, or a barrier change
    /// that committed between the page read and the chain read) is
    /// dropped: iteration could not have reached it. The page may
    /// therefore hold fewer than `limit` rows; `next_cursor` stays valid.
    ///
    /// # Errors
    ///
    /// Same as [`Self::list_children`]: `CrossTenantDenied` from the
    /// PDP, `NotFound` for a missing / `Provisioning` / out-of-scope
    /// root, repository errors propagated unchanged.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-list-children:p1:inst-flow-listch-recursive-set
    // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-recursive-visible-set:p1:inst-algo-rvs-gate
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-children-query-paginated:p1:inst-dod-children-query-recursive-service
    pub async fn list_descendants(
        &self,
        ctx: &SecurityContext,
        root_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<TenantNode>, DomainError> {
        let (scope, root) = self.gate_listing_parent(ctx, root_id).await?;
        // `scope` gates the parents (PDP scope, barrier-respecting, any
        // `descendant_status` list included); `relaxed` bounds the rows
        // so a self-managed direct child of a visible parent surfaces as
        // an identity — the same split `list_children` makes between its
        // parent gate and its enumeration query.
        let relaxed = scope_util::relax_barriers(&scope);
        let mut page = self
            .repo
            .list_descendants(&scope, &relaxed, root_id, query)
            .await?;
        // Defence-in-depth, as in `list_children`.
        page.items.retain(|r| r.status.is_sdk_visible());

        let ids: Vec<Uuid> = page.items.iter().map(|m| m.id).collect();
        let mut chains = self.repo.ancestor_chains(&scope, root.depth, &ids).await?;
        // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-recursive-visible-set:p1:inst-algo-rvs-complete-chain
        let listed = page.items.len();
        page.items.retain(|m| {
            chain_is_complete(root.depth, m.depth, chains.get(&m.id).map(Vec::as_slice))
        });
        if page.items.len() != listed {
            tracing::debug!(
                target: "am.tenant",
                root_id = %root_id,
                dropped = listed - page.items.len(),
                "list_descendants dropped rows whose ancestor chain is not visible"
            );
        }
        // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-recursive-visible-set:p1:inst-algo-rvs-complete-chain

        // One registry round-trip for the rows' and the chains' types.
        let type_strings = self
            .resolve_type_strings(
                ctx,
                page.items
                    .iter()
                    .map(|m| m.tenant_type_uuid)
                    .chain(chains.values().flatten().map(|a| a.tenant_type_uuid))
                    .collect(),
            )
            .await?;

        let Page { items, page_info } = self
            .lower_page_with_types(&scope, page, &type_strings)
            .await?;
        let nodes: Vec<TenantNode> = items
            .into_iter()
            .map(|tenant| {
                let ancestors = chains
                    .remove(&tenant.id.0)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|a| TenantAncestor {
                        id: TenantId(a.id),
                        name: a.name,
                        tenant_type: type_strings.get(&a.tenant_type_uuid).cloned(),
                    })
                    .collect();
                TenantNode { tenant, ancestors }
            })
            .collect();
        Ok(Page::new(nodes, page_info))
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-children-query-paginated:p1:inst-dod-children-query-recursive-service
    // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-recursive-visible-set:p1:inst-algo-rvs-gate
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-list-children:p1:inst-flow-listch-recursive-set

    // -----------------------------------------------------------------
    // Update tenant (mutable-fields-only)
    // -----------------------------------------------------------------

    /// Implements FEATURE `Update Tenant Mutable Fields`.
    ///
    /// PATCH carries only the `name` field. Lifecycle transitions
    /// (`Active` ↔ `Suspended`, soft-delete) go through dedicated
    /// methods ([`Self::suspend_tenant`], [`Self::unsuspend_tenant`],
    /// [`Self::delete_tenant`]) so each transition stays idempotent on
    /// its own surface.
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access to the target tenant.
    /// - [`DomainError::Validation`] when the patch is empty, the new
    ///   name is empty/all-whitespace or exceeds the fixed DTO bounds.
    ///   A valid name is persisted trimmed.
    /// - [`DomainError::Conflict`] when the target tenant is in
    ///   `Deleted` status (read-only during retention).
    /// - [`DomainError::NotFound`] when the target tenant does not exist or
    ///   is `Provisioning`.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-update-tenant:p1:inst-flow-update-service
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-update-mutable-only:p1:inst-dod-update-mutable-service
    pub async fn update_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
        mut patch: UpdateTenantRequest,
    ) -> Result<Tenant, DomainError> {
        if patch.is_empty() {
            return Err(DomainError::Validation {
                detail: "update patch is empty; at least one field required".into(),
            });
        }
        // PEP gate (DESIGN §4.2) + DB-level subtree clamp (gears-rust#1813).
        // scope flows into the read so an out-of-subtree caller
        // collapses to NotFound at the DB JOIN, not just at the PEP gate.
        // The same clamp re-fires inside the SERIALIZABLE update below.
        let scope = self
            .authorize(ctx, pep::actions::UPDATE, id, Some(id))
            .await?;
        // Authorize and load the row before input validation so missing or
        // out-of-scope tenants preserve their existing error channel.
        let current =
            self.repo
                .find_by_id(&scope, id)
                .await?
                .ok_or_else(|| DomainError::NotFound {
                    detail: format!("tenant {id} not found"),
                    resource: id.to_string(),
                })?;
        // `Provisioning` is AM-internal — surface as `NotFound` so the
        // boundary never leaks the internal status. `Deleted` rows are
        // SDK-visible (tombstone), but read-only — they fall through
        // to the repo guard which returns `Conflict` (defence-in-depth
        // against a future caller that mints a patch through an
        // internal seam).
        if matches!(current.status, TenantStatus::Provisioning) {
            return Err(DomainError::NotFound {
                detail: format!("tenant {id} not found"),
                resource: id.to_string(),
            });
        }
        // Normalize before checking bounds, including same-name requests from
        // legacy rows. The repo still owns valid no-op detection.
        patch.name = patch
            .name
            .take()
            .map(|name| verify_tenant_name("update_tenant", name).map(TenantName::into_inner))
            .transpose()?;
        if let Some(name) = patch.name.as_deref() {
            reject_reserved_tenant_name("update_tenant", id, name)?;
        }
        patch.validate().map_err(|error| DomainError::Validation {
            detail: format!("update_tenant: {error}"),
        })?;
        // The response's tenant type, read before the write: a refusal of
        // the caller must not follow a committed change. A `Deleted` row is
        // refused by the repo guard below with its `Conflict`, which keeps
        // its precedence over any registry answer, so nothing is read for it.
        let tenant_type = if matches!(current.status, TenantStatus::Deleted) {
            None
        } else {
            self.resolve_tenant_type(ctx, current.tenant_type_uuid)
                .await?
        };
        let updated = self.repo.update_tenant_mutable(&scope, id, &patch).await?;

        // Suppress the lifecycle event log on an idempotent no-op.
        // The repo skips the DB write when `name` is unchanged, so
        // `updated.updated_at` stays equal to `current.updated_at`.
        let was_no_op = updated.updated_at == current.updated_at;
        if !was_no_op {
            // TODO(events): emit AM event when platform event-bus lands.
            tracing::info!(
                target: "am.events",
                kind = "tenantStateChanged",
                actor = "tenant_scoped",
                subject_id = %ctx.subject_id(),
                subject_tenant_id = %ctx.subject_tenant_id(),
                tenant_id = %updated.id,
                event = "updated",
                name_from = %current.name,
                name_to = ?patch.name.as_deref(),
                "am tenant state changed"
            );
        }

        self.lower_to_tenant(&scope, updated, tenant_type).await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-update-mutable-only:p1:inst-dod-update-mutable-service
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-update-tenant:p1:inst-flow-update-service

    /// Transition `id` from `Active` to `Suspended`. Idempotent on
    /// already-suspended rows.
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access.
    /// - [`DomainError::NotFound`] when the tenant does not exist or is
    ///   `Provisioning`.
    /// - [`DomainError::Conflict`] when the tenant is in `Deleted`
    ///   status (terminal during retention).
    /// - [`DomainError::RootTenantCannotChangeStatus`] when `id` is
    ///   the platform root tenant (root status is bootstrap-owned).
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-status-change-non-cascading:p1:inst-dod-status-change-service-suspend
    pub async fn suspend_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
    ) -> Result<Tenant, DomainError> {
        self.set_status_internal(ctx, id, TenantStatus::Suspended, "suspended")
            .await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-status-change-non-cascading:p1:inst-dod-status-change-service-suspend

    /// Transition `id` from `Suspended` back to `Active`. Idempotent
    /// on already-active rows.
    ///
    /// # Errors
    ///
    /// See [`Self::suspend_tenant`].
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-status-change-non-cascading:p1:inst-dod-status-change-service-unsuspend
    pub async fn unsuspend_tenant(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
    ) -> Result<Tenant, DomainError> {
        self.set_status_internal(ctx, id, TenantStatus::Active, "unsuspended")
            .await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-status-change-non-cascading:p1:inst-dod-status-change-service-unsuspend

    /// The status of a managed tenant is its parent's to change: the caller must hold `update` on
    /// the parent too, or a tenant's own administrator could end the suspension that somebody
    /// above it ordered. A self-managed tenant is not asked about here: no administrator above it
    /// reaches it, so its status is its own.
    ///
    /// # Errors
    ///
    /// [`DomainError::CrossTenantDenied`] when the parent is outside the caller's scope.
    async fn gate_status_by_parent(
        &self,
        ctx: &SecurityContext,
        parent_id: Uuid,
    ) -> Result<(), DomainError> {
        let scope = self
            .authorize(ctx, pep::actions::UPDATE, parent_id, Some(parent_id))
            .await?;
        match self.repo.find_by_id(&scope, parent_id).await? {
            Some(_) => Ok(()),
            None => Err(DomainError::CrossTenantDenied { cause: None }),
        }
    }

    /// Shared body for [`Self::suspend_tenant`] /
    /// [`Self::unsuspend_tenant`]: PEP gate, `Provisioning`/`Deleted`
    /// rejection, the gate on the parent, dispatch to
    /// `TenantRepo::set_status`, audit log on non-no-op transitions.
    async fn set_status_internal(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
        target: TenantStatus,
        event_label: &'static str,
    ) -> Result<Tenant, DomainError> {
        let scope = self
            .authorize(ctx, pep::actions::UPDATE, id, Some(id))
            .await?;
        let current =
            self.repo
                .find_by_id(&scope, id)
                .await?
                .ok_or_else(|| DomainError::NotFound {
                    detail: format!("tenant {id} not found"),
                    resource: id.to_string(),
                })?;
        // `Provisioning` is AM-internal — surface as `NotFound`.
        // `Deleted` is terminal during retention — surface as
        // `Conflict` so the caller can distinguish "tenant gone" from
        // "tenant frozen". The repo layer enforces both again under
        // SERIALIZABLE retry; the eager checks here keep error
        // messages crisp and avoid a TX round-trip on the obvious
        // rejections.
        if matches!(current.status, TenantStatus::Provisioning) {
            return Err(DomainError::NotFound {
                detail: format!("tenant {id} not found"),
                resource: id.to_string(),
            });
        }
        if matches!(current.status, TenantStatus::Deleted) {
            return Err(DomainError::Conflict {
                detail: format!("tenant {id} is deleted; status is terminal during retention"),
            });
        }
        // Symmetric ROOT-guard with `delete_tenant` /
        // `update_tenant`: the platform root tenant's lifecycle
        // state is bootstrap-owned and must not flip from the
        // public `/suspend` or `/unsuspend` endpoints. Without this
        // guard, any admin token could suspend the root (every
        // downstream gear that branches on `root.status` would
        // hit an unexpected path) or "unsuspend" it back without
        // audit attribution. Root is identified by
        // `parent_id.is_none()`, same shape as `delete_tenant`'s
        // guard. Fires AFTER `find_by_id` so a missing-id caller
        // still gets 404 — preserves the "tenant not found" surface
        // for malformed admin scripts.
        let Some(parent_id) = current.parent_id else {
            return Err(DomainError::RootTenantCannotChangeStatus);
        };
        if !current.self_managed {
            self.gate_status_by_parent(ctx, parent_id).await?;
        }
        // Read before the write, as in `update_tenant`.
        let tenant_type = self
            .resolve_tenant_type(ctx, current.tenant_type_uuid)
            .await?;
        let now = OffsetDateTime::now_utc();
        let updated = self
            .repo
            .set_status(&scope, id, current.self_managed, target, now)
            .await?;
        let was_no_op = updated.updated_at == current.updated_at;
        if !was_no_op {
            // TODO(events): emit AM event when platform event-bus lands.
            tracing::info!(
                target: "am.events",
                kind = "tenantStateChanged",
                actor = "tenant_scoped",
                subject_id = %ctx.subject_id(),
                subject_tenant_id = %ctx.subject_tenant_id(),
                tenant_id = %updated.id,
                event = event_label,
                status_from = current.status.as_str(),
                status_to = target.as_str(),
                "am tenant state changed"
            );
        }
        self.lower_to_tenant(&scope, updated, tenant_type).await
    }

    // -----------------------------------------------------------------
    // Soft delete + hard-delete batch + reaper + integrity
    // -----------------------------------------------------------------

    /// Implements FEATURE `Soft-Delete Tenant`.
    ///
    /// Idempotent: calling on a tenant that is already in `Deleted`
    /// status short-circuits to the existing tombstone (no preflight,
    /// no RG probe, no DB write — the retention timer is preserved).
    ///
    /// # Errors
    ///
    /// - [`DomainError::CrossTenantDenied`] when the PDP denies the
    ///   caller access to the target tenant.
    /// - [`DomainError::RootTenantCannotDelete`] when `tenant_id` is the root tenant.
    /// - [`DomainError::NotFound`] when the tenant does not exist or is `Provisioning`.
    /// - [`DomainError::TenantHasChildren`] when any child tenant still exists.
    /// - [`DomainError::TenantHasResources`] when the RG ownership probe finds any rows,
    ///   or when the tenant still has a user group.
    // @cpt-begin:cpt-cf-account-management-flow-tenant-hierarchy-management-soft-delete-tenant:p1:inst-flow-sdel-service
    // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-algo-sdelpc-service
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-dod-soft-delete-preconditions
    // @cpt-begin:cpt-cf-account-management-dod-tenant-hierarchy-management-data-lifecycle:p1:inst-dod-data-lifecycle-soft-delete
    pub async fn delete_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<Tenant, DomainError> {
        // PEP gate (DESIGN §4.2) + DB-level subtree clamp (gears-rust#1813).
        // scope flows into the row read + schedule_deletion write;
        // structural guards (count_children, the ownership checker's
        // find_blocker) stay allow_all — they are saga guards, and the
        // blocker shown back names only a kind, not data.
        let scope = self
            .authorize(ctx, pep::actions::DELETE, tenant_id, Some(tenant_id))
            .await?;
        let tenant = self
            .repo
            .find_by_id(&scope, tenant_id)
            .await?
            .ok_or_else(|| DomainError::NotFound {
                detail: format!("tenant {tenant_id} not found"),
                resource: tenant_id.to_string(),
            })?;
        if tenant.parent_id.is_none() {
            return Err(DomainError::RootTenantCannotDelete);
        }
        // `Provisioning` rows are AM-internal — they have no public
        // representation and are reaped through the provisioning
        // saga / reaper, not soft-delete. Surface as `NotFound` so the
        // SDK boundary never observes the internal status.
        if matches!(tenant.status, TenantStatus::Provisioning) {
            return Err(DomainError::NotFound {
                detail: format!("tenant {tenant_id} not found"),
                resource: tenant_id.to_string(),
            });
        }
        // Idempotent short-circuit: already in `Deleted`, the row is
        // a tombstone. Return it without re-running RG probes or
        // re-stamping `deleted_at` (which would push back the
        // retention deadline and let a malicious caller indefinitely
        // delay the hard-delete sweep). The authoritative idempotency
        // boundary lives inside `TenantRepo::schedule_deletion`'s
        // SERIALIZABLE TX (it also returns the existing tombstone on
        // re-entry); this service-level short-circuit is a pure
        // optimisation to skip the RG ownership probe on the
        // un-contended retry path. Audit log emission is intentionally
        // skipped here — idempotent retries are silent, mirroring the
        // no-op suppression on `update_tenant` / `set_status`. If a
        // future audit policy requires a "retry observed" signal,
        // wire it through the `am.events` channel with a distinct
        // event label (e.g. `event = "soft_delete_retry_noop"`) so
        // downstream filters can distinguish first-write events from
        // idempotent retries.
        if matches!(tenant.status, TenantStatus::Deleted) {
            let tenant_type = self
                .resolve_tenant_type(ctx, tenant.tenant_type_uuid)
                .await?;
            return self.lower_to_tenant(&scope, tenant, tenant_type).await;
        }
        // 1. Child-rejection guard. `include_deleted = false` excludes
        // ONLY rows in `Deleted` status; `Provisioning`, `Active` and
        // `Suspended` children all count and block the soft-delete with
        // `TenantHasChildren`. This is intentional:
        // - `Provisioning` children are mid-saga and may still settle
        //   into `Active`; the parent's deletion must wait for them.
        // - `Deleted` children are already in the retention pipeline
        //   and the leaf-first ordering of the hard-delete batch
        //   guarantees they get reaped before their parent's row
        //   teardown runs. Counting them here would deadlock: parent
        //   never goes to `Deleted`, so children never get reaped.
        let child_count = self
            .repo
            .count_children(
                &AccessScope::allow_all(),
                tenant_id,
                ChildCountFilter::NonDeleted,
            )
            .await?;
        if child_count > 0 {
            return Err(DomainError::TenantHasChildren);
        }
        // 2. Resource-ownership rejection. Like the child count above it
        // is a structural guard, so it runs without the caller's `ctx`:
        // the answer must be the same whoever deletes the tenant, or a
        // caller who cannot see the tenant's resources could delete it
        // from under them (see `ResourceOwnershipChecker`).
        if let Some(blocker) = self.resource_checker.find_blocker(tenant_id).await? {
            return Err(DomainError::TenantHasResources { blocker });
        }
        // Read before the write, as in `update_tenant`.
        let tenant_type = self
            .resolve_tenant_type(ctx, tenant.tenant_type_uuid)
            .await?;
        // 3. Flip row + retention columns in one TX.
        let now = OffsetDateTime::now_utc();
        let retention: Option<Duration> = if self.cfg.retention.default_window_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.cfg.retention.default_window_secs))
        };
        let (subject_id, subject_tenant_id) = (ctx.subject_id(), ctx.subject_tenant_id());
        let retention_secs = self.cfg.retention.default_window_secs;
        // The deletion goes on when the caller goes away, and a repeated one is
        // silent. So the line is written with the commit and not from here.
        // It stands for an event until the platform has an event bus.
        let audit = Box::new(move |commit: CommitOutcome| {
            tracing::info!(
                target: "am.events",
                kind = "tenantStateChanged",
                actor = "tenant_scoped",
                subject_id = %subject_id,
                subject_tenant_id = %subject_tenant_id,
                tenant_id = %tenant_id,
                event = "soft_delete_requested",
                retention_secs,
                outcome = commit.as_str(),
                "am tenant state changed"
            );
        });
        let updated = self
            .repo
            .schedule_deletion(&scope, tenant_id, subject_id, now, retention, audit)
            .await?;
        self.lower_to_tenant(&scope, updated, tenant_type).await
    }
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-data-lifecycle:p1:inst-dod-data-lifecycle-soft-delete
    // @cpt-end:cpt-cf-account-management-dod-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-dod-soft-delete-preconditions
    // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-algo-sdelpc-service
    // @cpt-end:cpt-cf-account-management-flow-tenant-hierarchy-management-soft-delete-tenant:p1:inst-flow-sdel-service
}

/// A registry refusal of the request's own caller (401/403).
fn is_caller_refusal(err: &CanonicalError) -> bool {
    matches!(
        err,
        CanonicalError::Unauthenticated { .. } | CanonicalError::PermissionDenied { .. }
    )
}

/// `true` when `chain` holds exactly one ancestor per depth strictly
/// between the listing root and the row (`root_depth + 1 ..
/// row_depth`), top-down. A missing depth means an ancestor on the path
/// is not visible under the caller's scope, so level-by-level iteration
/// of `list_children` could not have reached the row.
fn chain_is_complete(root_depth: u32, row_depth: u32, chain: Option<&[TenantAncestorRow]>) -> bool {
    let expected = root_depth.saturating_add(1)..row_depth;
    let chain = chain.unwrap_or(&[]);
    chain.len() == expected.len() && chain.iter().zip(expected).all(|(a, d)| a.depth == d)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
