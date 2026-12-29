//! The gear over the SQL storage plugin and the real authorization plugins:
//! what a caller of one tenant may do to the Quotas of another.
//!
//! The in-memory storage double keeps no scopes, so only these tests show a
//! PDP answer and the storage scope working together. The tenant tree is
//! `root` -> {[`CHILD`], [`SIBLING`], self-managed [`SELF_MANAGED`]}, where
//! `root` is the fixture tenant.

use authz_resolver_sdk::{
    AuthZResolverPluginClient, EvaluationBatchRequest, EvaluationBatchResponse, EvaluationRequest,
    EvaluationResponse,
};
use quota_enforcement_sdk::{
    BulkDeactivateItem, BulkDeactivateQuotasRequest, BulkUpdateItem, BulkUpdateQuotasRequest,
    CapPatch, EnforcementMode, MetricId, PeriodType, Quota, QuotaId, QuotaSource, QuotaSpec,
    QuotaStatus, QuotaType, QuotaUpdate, ReadQuotasRequest, TenantId, UpdateQuotaRequest,
};
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsResponse,
    GetTenantsOptions, IsAncestorOptions, TenantId as TreeId, TenantInfo, TenantResolverClient,
    TenantResolverError, TenantResolverPluginClient,
};
use tokio::task::JoinHandle;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use super::*;
use crate::test_support::METRIC_TOKENS;

const CHILD: TenantId = TenantId::new(Uuid::from_u128(0xc41d));
const SIBLING: TenantId = TenantId::new(Uuid::from_u128(0x51b));
const SELF_MANAGED: TenantId = TenantId::new(Uuid::from_u128(0x5e1f));

/// The static tenant resolver as the client the tr-authz plugin calls.
struct Tree(static_tr_plugin::domain::Service);

#[async_trait]
impl TenantResolverClient for Tree {
    async fn get_tenant(
        &self,
        ctx: &SecurityContext,
        id: TreeId,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.0.get_tenant(ctx, id).await
    }

    async fn get_root_tenant(
        &self,
        ctx: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.0.get_root_tenant(ctx).await
    }

    async fn get_tenants(
        &self,
        ctx: &SecurityContext,
        ids: &[TreeId],
        options: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        self.0.get_tenants(ctx, ids, options).await
    }

    async fn get_ancestors(
        &self,
        ctx: &SecurityContext,
        id: TreeId,
        options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        self.0.get_ancestors(ctx, id, options).await
    }

    async fn get_descendants(
        &self,
        ctx: &SecurityContext,
        id: TreeId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        self.0.get_descendants(ctx, id, options).await
    }

    async fn is_ancestor(
        &self,
        ctx: &SecurityContext,
        ancestor_id: TreeId,
        descendant_id: TreeId,
        options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        self.0
            .is_ancestor(ctx, ancestor_id, descendant_id, options)
            .await
    }
}

/// An authorization plugin as the client the gear calls.
struct RealPdp<P>(P);

#[async_trait]
impl<P: AuthZResolverPluginClient> AuthZResolverApi for RealPdp<P> {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.0
            .evaluate(request)
            .await
            .map_err(|error| CanonicalError::internal(error.to_string()).create())
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: EvaluationBatchRequest,
    ) -> Result<EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

fn tr_authz() -> Arc<dyn AuthZResolverApi> {
    let root = tenant().as_uuid();
    let config = serde_json::from_value(json!({
        "tenants": [
            { "id": root, "name": "root" },
            { "id": CHILD.as_uuid(), "name": "child", "parent_id": root },
            { "id": SIBLING.as_uuid(), "name": "sibling", "parent_id": root },
            {
                "id": SELF_MANAGED.as_uuid(),
                "name": "self-managed",
                "parent_id": root,
                "self_managed": true
            },
        ]
    }))
    .expect("tenant tree config");
    let tree = static_tr_plugin::domain::Service::from_config(&config).expect("a valid tree");
    Arc::new(RealPdp(tr_authz_plugin::domain::Service::new(Arc::new(
        Tree(tree),
    ))))
}

fn static_authz() -> Arc<dyn AuthZResolverApi> {
    Arc::new(RealPdp(static_authz_plugin::domain::Service::new()))
}

/// A running gear and its manager contract.
struct Running {
    manager: Arc<dyn QuotaManagerApi>,
    cancel: CancellationToken,
    serve: JoinHandle<anyhow::Result<()>>,
    cluster: ClusterFixture,
}

impl Running {
    async fn over(pdp: Arc<dyn AuthZResolverApi>) -> Self {
        let hub = hub_with_documents(sql_plugin_documents());
        register_pdp(&hub, pdp);
        let cluster = wire_cluster(&hub);
        StoragePluginGear::default()
            .init(&sql_plugin_ctx(hub.clone()).await)
            .await
            .expect("plugin init");
        let gear = Arc::new(QuotaEnforcementGear::default());
        gear.init(&make_ctx(hub.clone())).await.expect("init");
        let (tx, rx) = oneshot::channel();
        let cancel = CancellationToken::new();
        let serve = tokio::spawn(gear.serve(cancel.clone(), ReadySignal::from_sender(tx)));
        rx.await.expect("ready");
        Self {
            manager: hub.get::<dyn QuotaManagerApi>().expect("manager client"),
            cancel,
            serve,
            cluster,
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.serve
            .await
            .expect("serve task joins")
            .expect("serve returns Ok on shutdown");
        self.cluster.stop().await;
    }

    /// A Quota with cap 100, created by a member of its own tenant.
    async fn quota_of(&self, owner: TenantId) -> QuotaId {
        let spec = QuotaSpec {
            tenant_id: owner,
            subject: SubjectRef {
                subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
                subject_id: "u1".to_owned(),
            },
            metric: MetricId::parse(METRIC_TOKENS).expect("metric"),
            quota_type: QuotaType::Consumption,
            period: Some(PeriodType::Month),
            enforcement_mode: EnforcementMode::Hard,
            cap: Some(100),
            notification_thresholds: Vec::new(),
            validity_window: None,
            fail_open_hint: false,
            metadata: serde_json::Map::new(),
            source: QuotaSource::Operator,
        };
        self.manager
            .create_quota(&member_of(owner), spec)
            .await
            .expect("a member creates a Quota in its own tenant")
    }

    /// The one Quota of `owner`, as a member of that tenant reads it.
    async fn seen_by_owner(&self, owner: TenantId) -> Quota {
        let page = self
            .manager
            .read_quotas(
                &member_of(owner),
                ReadQuotasRequest {
                    filter: QuotaFilter::default(),
                    page: PageRequest::first(10),
                },
            )
            .await
            .expect("a member reads its own tenant");
        assert_eq!(page.items.len(), 1, "one Quota in the tenant");
        page.items.into_iter().next().expect("the Quota").quota
    }

    /// Both bulk operations of `caller` on `id`, in an envelope naming
    /// `envelope`; each must be refused.
    async fn both_refused(
        &self,
        caller: TenantId,
        envelope: TenantId,
        id: QuotaId,
    ) -> [CanonicalError; 2] {
        let ctx = member_of(caller);
        [
            self.manager
                .bulk_update_quotas(&ctx, raise(envelope, "raise", id))
                .await
                .expect_err("the update is refused"),
            self.manager
                .bulk_deactivate_quotas(&ctx, switch_off(envelope, "off", id))
                .await
                .expect_err("the deactivation is refused"),
        ]
    }

    async fn assert_untouched(&self, owner: TenantId) {
        let quota = self.seen_by_owner(owner).await;
        assert_eq!(quota.cap, Some(100));
        assert_eq!(quota.status, QuotaStatus::Active);
    }
}

fn member_of(tenant: TenantId) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x5eed))
        .subject_tenant_id(tenant.as_uuid())
        .build()
        .expect("security context")
}

fn cap_200() -> QuotaUpdate {
    QuotaUpdate {
        cap: Some(CapPatch::Bounded(200)),
        ..QuotaUpdate::default()
    }
}

fn raise(tenant_id: TenantId, key: &str, quota_id: QuotaId) -> BulkUpdateQuotasRequest {
    BulkUpdateQuotasRequest {
        tenant_id,
        idempotency_key: key.to_owned(),
        items: vec![BulkUpdateItem {
            idempotency_key: None,
            quota_id,
            patch: cap_200(),
        }],
    }
}

fn switch_off(tenant_id: TenantId, key: &str, quota_id: QuotaId) -> BulkDeactivateQuotasRequest {
    BulkDeactivateQuotasRequest {
        tenant_id,
        idempotency_key: key.to_owned(),
        items: vec![BulkDeactivateItem {
            idempotency_key: None,
            quota_id,
        }],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_tr_authz_an_ancestor_manages_a_childs_quota_through_an_envelope() {
    let running = Running::over(tr_authz()).await;
    let manager = &running.manager;
    let id = running.quota_of(CHILD).await;
    let root = member_of(tenant());

    // An id alone names no tenant, so the PDP is asked about the root tenant.
    let by_id = UpdateQuotaRequest {
        quota_id: id,
        patch: cap_200(),
    };
    for err in [
        manager
            .update_quota(&root, by_id)
            .await
            .expect_err("update by id"),
        manager
            .deactivate_quota(&root, id)
            .await
            .expect_err("deactivate by id"),
    ] {
        assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    }
    running.assert_untouched(CHILD).await;

    let updated = manager
        .bulk_update_quotas(&root, raise(CHILD, "raise", id))
        .await
        .expect("bulk update in the child tenant");
    assert_eq!(running.seen_by_owner(CHILD).await.cap, Some(200));
    assert_eq!(
        manager
            .bulk_update_quotas(&root, raise(CHILD, "raise", id))
            .await
            .expect("the update replay"),
        updated
    );

    let deactivated = manager
        .bulk_deactivate_quotas(&root, switch_off(CHILD, "off", id))
        .await
        .expect("bulk deactivate in the child tenant");
    assert_eq!(
        running.seen_by_owner(CHILD).await.status,
        QuotaStatus::Deactivated
    );
    assert_eq!(
        manager
            .bulk_deactivate_quotas(&root, switch_off(CHILD, "off", id))
            .await
            .expect("the deactivation replay"),
        deactivated
    );
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_tr_authz_a_tenant_the_caller_does_not_reach_is_denied() {
    let running = Running::over(tr_authz()).await;
    for (caller, owner, why) in [
        (tenant(), SELF_MANAGED, "a barrier hides the tenant"),
        (SIBLING, CHILD, "a sibling is no ancestor"),
        (CHILD, tenant(), "a child does not reach up"),
    ] {
        let id = running.quota_of(owner).await;
        for err in running.both_refused(caller, owner, id).await {
            assert!(
                matches!(err, CanonicalError::PermissionDenied { .. }),
                "{why}: {err:?}"
            );
        }
        running.assert_untouched(owner).await;
    }
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_tr_authz_an_envelope_reaches_only_the_tenant_it_names() {
    let running = Running::over(tr_authz()).await;
    let id = running.quota_of(CHILD).await;
    for named in [tenant(), SIBLING] {
        for err in running.both_refused(tenant(), named, id).await {
            assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
        }
    }
    running.assert_untouched(CHILD).await;
    running.stop().await;
}

/// The static plugin permits every request with the caller's own tenant as the
/// scope, so the storage scope alone keeps the child's Quotas hidden.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_static_authz_a_childs_quotas_stay_hidden() {
    let running = Running::over(static_authz()).await;
    let id = running.quota_of(CHILD).await;
    for err in running.both_refused(tenant(), CHILD, id).await {
        assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    }
    running.assert_untouched(CHILD).await;
    running.stop().await;
}
