//! Shared authorized commercial boundary over immutable versioned receipts.
mod assess;
mod check;
pub mod errors;
mod fulfilment;
pub mod wire;
use crate::{
    api::rest::authoring::AuthoringState,
    authz::{self, OwnerTenant, ResourceRef, actions, resource_types},
    config::SellerHoldPolicy,
    infra::{
        clock::Clock,
        pricing_reads,
        storage::{RepoError, repo::acceptance_repo},
    },
};
use authz_resolver_sdk::PolicyEnforcer;
use bss_pricing_sdk::acceptance::{AcceptanceQuery, AcceptanceReceipt, CommercialReason};
use bss_pricing_sdk::assessment::HoldPolicy;
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// One service shared by the sellability and acceptance capabilities.
pub struct CommercialTermsService {
    state: Arc<AuthoringState>,
    enforcer: Arc<PolicyEnforcer>,
    clock: Arc<dyn Clock>,
    policy: SellerHoldPolicy,
    limits: crate::config::CommercialReads,
}
impl CommercialTermsService {
    /// Attach runtime dependencies. Gear startup validates the policy first.
    #[must_use]
    pub fn new(
        state: Arc<AuthoringState>,
        enforcer: Arc<PolicyEnforcer>,
        clock: Arc<dyn Clock>,
        policy: SellerHoldPolicy,
    ) -> Self {
        Self {
            state,
            enforcer,
            clock,
            policy,
            limits: crate::config::CommercialReads::default(),
        }
    }

    /// Configure Products wait time and the batch size supported by this deployment.
    #[must_use]
    pub fn with_read_limits(mut self, limits: crate::config::CommercialReads) -> Self {
        self.limits = limits;
        self
    }
    pub(crate) async fn scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        action: &str,
        id: Option<Uuid>,
    ) -> Result<AccessScope, CanonicalError> {
        if !crate::api::rest::authoring::support::authenticated(ctx) {
            return Err(CanonicalError::unauthenticated()
                .with_reason("AUTHENTICATION_REQUIRED")
                .create());
        }
        authz::access_scope(
            &self.enforcer,
            ctx,
            &resource_types::ACCEPTANCE,
            action,
            Some(OwnerTenant(tenant)),
            id.map(ResourceRef),
        )
        .await
        .map_err(errors::authorization)
    }
    /// The gate of the acceptance command, `check` (D-572). A caller of the seller's catalog
    /// tenant asks `create` there (D-523, D-506). A platform service subject of another tenant
    /// asks `service_create`, decided with `tenant` as the context tenant, `RootOnly`, `tenant`
    /// the single target ([`authz::service_access_scope`]); the scope must hold `tenant`. Any
    /// other caller of another tenant keeps the `create` gate, which refuses it. The flag is true
    /// on the service path.
    pub(crate) async fn create_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
    ) -> Result<(AccessScope, bool), CanonicalError> {
        if !authz::takes_service_read(ctx, tenant) {
            let scope = self.scope(ctx, tenant, actions::CREATE, None).await?;
            return Ok((scope, false));
        }
        if !crate::api::rest::authoring::support::authenticated(ctx) {
            return Err(CanonicalError::unauthenticated()
                .with_reason("AUTHENTICATION_REQUIRED")
                .create());
        }
        let scope = authz::service_access_scope(
            &self.enforcer,
            ctx,
            &resource_types::ACCEPTANCE,
            actions::SERVICE_CREATE,
            OwnerTenant(tenant),
            None,
        )
        .await
        .map_err(errors::authorization)?;
        Ok((scope, true))
    }
    /// The gate of a receipt read, `acceptance` and `check_fulfilment` (D-555). A caller of the
    /// catalog's tenant asks `read` there (D-523). A service principal of another tenant
    /// ([`authz::takes_service_read`], shared with the read contract's reads, D-567) asks
    /// `service_read`, decided with `tenant` as the context tenant: [`Self::scope`]'s gate would
    /// decide it in the principal's own tenant and refuse it. Any other caller of another tenant,
    /// and a read naming a nil tenant, keeps the `read` gate, which refuses it. The flag is true on
    /// the service read path.
    pub(crate) async fn read_scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(AccessScope, bool), CanonicalError> {
        if !authz::takes_service_read(ctx, tenant) {
            let scope = self.scope(ctx, tenant, actions::READ, Some(id)).await?;
            return Ok((scope, false));
        }
        if !crate::api::rest::authoring::support::authenticated(ctx) {
            return Err(CanonicalError::unauthenticated()
                .with_reason("AUTHENTICATION_REQUIRED")
                .create());
        }
        let scope = authz::service_access_scope(
            &self.enforcer,
            ctx,
            &resource_types::ACCEPTANCE,
            actions::SERVICE_READ,
            OwnerTenant(tenant),
            Some(ResourceRef(id)),
        )
        .await
        .map_err(errors::authorization)?;
        Ok((scope, true))
    }
    /// One receipt of the catalog the query names, behind [`Self::read_scope`].
    pub(crate) async fn acceptance(
        &self,
        ctx: &SecurityContext,
        query: AcceptanceQuery,
    ) -> Result<AcceptanceReceipt, CanonicalError> {
        let (scope, _) = self
            .read_scope(ctx, query.catalog.tenant_id, query.acceptance_id)
            .await?;
        let conn = self
            .state
            .db
            .conn()
            .map_err(|e| errors::storage(RepoError::from(e)))?;
        let row =
            acceptance_repo::find(&conn, &scope, query.catalog.tenant_id, query.acceptance_id)
                .await
                .map_err(errors::storage)?
                .ok_or_else(|| CanonicalError::from(CommercialReason::ReceiptNotFound))?;
        wire::decode_acceptance(&row.receipt_json).map_err(errors::storage)
    }
    /// The deployment's seller hold policy (D-569). It is configuration, not catalog data, so
    /// the gate is the collection-level `plan:read` with no resource id, asked in `catalog`, else
    /// in the caller's own tenant: a caller who may read a catalog may read the policy its holds
    /// will follow. A platform service subject of another tenant asks `plan × service_read` there
    /// instead, decided with `catalog` as the context tenant, `RootOnly`
    /// ([`authz::service_access_scope`]), as its plan reads do (D-571); any other caller of
    /// another tenant keeps the `read` gate, which refuses it. A refusal is the plan read's own
    /// ([`pricing_reads::plan_denied`]), as an assessment's plan gate answers it. Nothing is
    /// stored or written; `observed_at` is the service clock at the read.
    pub async fn hold_policy(
        &self,
        ctx: &SecurityContext,
        catalog: Option<Uuid>,
    ) -> Result<HoldPolicy, CanonicalError> {
        if !crate::api::rest::authoring::support::authenticated(ctx) {
            return Err(CanonicalError::unauthenticated()
                .with_reason("AUTHENTICATION_REQUIRED")
                .create());
        }
        let tenant = catalog.unwrap_or_else(|| ctx.subject_tenant_id());
        if authz::takes_service_read(ctx, tenant) {
            authz::service_access_scope(
                &self.enforcer,
                ctx,
                &resource_types::PLAN,
                actions::SERVICE_READ,
                OwnerTenant(tenant),
                None,
            )
            .await
        } else {
            authz::access_scope(
                &self.enforcer,
                ctx,
                &resource_types::PLAN,
                actions::READ,
                Some(OwnerTenant(tenant)),
                None,
            )
            .await
        }
        .map_err(pricing_reads::plan_denied)?;
        Ok(HoldPolicy::new(
            self.policy.version.get(),
            self.policy.duration_seconds.get(),
            self.clock.now(),
        ))
    }
}
