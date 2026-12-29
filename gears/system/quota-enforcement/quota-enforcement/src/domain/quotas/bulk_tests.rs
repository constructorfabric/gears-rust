#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    DenyReason, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use gts::GtsTypeId;
use quota_enforcement_sdk::testing::InMemoryStorage;
use quota_enforcement_sdk::{
    BootstrapBundle, EnforcementMode, PeriodType, PolicyDraft, PolicySchemaSnapshot, PolicyScope,
    QuotaEnforcementStoragePluginV1, QuotaId, QuotaSource, QuotaStatus, QuotaType, SubjectRef,
};
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, pep_properties};
use uuid::Uuid;

use super::{
    BULK_MAX_ITEMS_CEILING, BulkCreateItem, BulkCreateRequest, BulkDeactivateItem,
    BulkDeactivateRequest, BulkUpdateItem, BulkUpdateRequest,
};
use crate::domain::admission::Admission;
use crate::domain::catalog::MetricCatalog;
use crate::domain::error::{DomainError, ResourceKind};
use crate::domain::quotas::QuotaManagement;
use crate::domain::quotas::request::{CreateQuotaRequest, Presence, UpdateQuotaRequest};
use crate::domain::quotas::validation::QuotaLimits;
use crate::domain::tokens;
use crate::test_support::{
    DenyAllPdp, METRIC_TOKENS, PermitTenantsPdp, RecordingMetrics, TupleMatchingPdp,
    USER_SUBJECT_TYPE, caller, tenant, test_catalog,
};

fn type_id(raw: &str) -> GtsTypeId {
    GtsTypeId::try_new(raw).expect("type id")
}

fn limits(bulk_max_items: usize) -> QuotaLimits {
    QuotaLimits {
        metadata_max_bytes: 4096,
        list_max_limit: 500,
        list_max_ids: 100,
        bulk_max_items,
    }
}

// Permits every call like `PermitTenantsPdp`, except one resource id.
struct DenyOnePdp {
    denied: Uuid,
    calls: AtomicUsize,
}

#[async_trait]
impl AuthZResolverApi for DenyOnePdp {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if request.resource.id == Some(self.denied) {
            return Ok(EvaluationResponse {
                decision: false,
                context: EvaluationResponseContext {
                    constraints: Vec::new(),
                    deny_reason: Some(DenyReason {
                        error_code: "NOT_THIS_ONE".to_owned(),
                        details: None,
                    }),
                },
            });
        }
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        vec![tenant().as_uuid()],
                    ))],
                }],
                ..EvaluationResponseContext::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

struct Harness {
    catalog: Arc<MetricCatalog>,
    admission: Admission,
    storage: Arc<InMemoryStorage>,
    metrics: Arc<RecordingMetrics>,
    limits: QuotaLimits,
}

impl Harness {
    async fn new(pdp: Arc<dyn AuthZResolverApi>) -> Self {
        let storage = Arc::new(InMemoryStorage::new());
        let mut bundle = BootstrapBundle::foundation();
        bundle.global_policy = Some(PolicyDraft {
            schema_snapshot: PolicySchemaSnapshot::default(),
            scope: PolicyScope::Global,
            engine_id: "most-restrictive-wins".to_owned(),
            engine_config: json!({}),
            timeout_ms: None,
            description: None,
            comment: None,
            created_by: "test".to_owned(),
        });
        storage.bootstrap(&bundle).await.expect("bootstrap");
        Self::over(pdp, storage, limits(50))
    }

    fn over(
        pdp: Arc<dyn AuthZResolverApi>,
        storage: Arc<InMemoryStorage>,
        limits: QuotaLimits,
    ) -> Self {
        let metrics = Arc::new(RecordingMetrics::default());
        Self {
            catalog: test_catalog().0,
            admission: Admission::new(PolicyEnforcer::new(pdp), metrics.clone()),
            storage,
            metrics,
            limits,
        }
    }

    fn quotas(&self) -> QuotaManagement<'_> {
        QuotaManagement::new(
            self.admission.pdp(caller()),
            &self.catalog,
            self.storage.as_ref(),
            self.metrics.as_ref(),
            self.limits,
        )
    }

    async fn create_one(&self, subject: &str) -> QuotaId {
        self.quotas()
            .create(draft(subject))
            .await
            .expect("create")
            .quota
            .id
    }
}

fn draft(subject: &str) -> CreateQuotaRequest {
    CreateQuotaRequest {
        tenant_id: tenant(),
        subject: SubjectRef {
            subject_type: type_id(USER_SUBJECT_TYPE),
            subject_id: subject.to_owned(),
        },
        metric: METRIC_TOKENS.to_owned(),
        quota_type: QuotaType::Consumption,
        period: Presence::Value(PeriodType::Month),
        enforcement_mode: EnforcementMode::Hard,
        cap: Some(100),
        notification_thresholds: vec![50],
        validity_window: None,
        fail_open_hint: false,
        metadata: None,
        source: QuotaSource::Operator,
    }
}

fn creates(key: &str, drafts: Vec<CreateQuotaRequest>) -> BulkCreateRequest {
    BulkCreateRequest {
        tenant_id: tenant(),
        idempotency_key: key.to_owned(),
        items: drafts
            .into_iter()
            .map(|request| BulkCreateItem {
                idempotency_key: None,
                request: Ok(request),
            })
            .collect(),
    }
}

fn cap_patch(cap: i64) -> UpdateQuotaRequest {
    UpdateQuotaRequest {
        cap: Presence::Value(cap),
        ..UpdateQuotaRequest::default()
    }
}

fn updates(key: &str, items: Vec<(QuotaId, UpdateQuotaRequest)>) -> BulkUpdateRequest {
    BulkUpdateRequest {
        tenant_id: tenant(),
        idempotency_key: key.to_owned(),
        items: items
            .into_iter()
            .map(|(quota_id, request)| BulkUpdateItem {
                idempotency_key: None,
                quota_id,
                request: Ok(request),
            })
            .collect(),
    }
}

fn deactivations(key: &str, ids: &[QuotaId]) -> BulkDeactivateRequest {
    BulkDeactivateRequest {
        tenant_id: tenant(),
        idempotency_key: key.to_owned(),
        items: ids
            .iter()
            .map(|quota_id| BulkDeactivateItem {
                idempotency_key: None,
                quota_id: *quota_id,
            })
            .collect(),
    }
}

fn item_error(error: &DomainError) -> (usize, &DomainError) {
    match error {
        DomainError::BulkItem { index, cause } => (*index, cause.as_ref()),
        other => panic!("expected an item error, got {other:?}"),
    }
}

#[tokio::test]
async fn an_envelope_over_the_ceiling_is_refused_before_any_pdp_call() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp.clone()).await;
    let ids: Vec<QuotaId> = (0..=BULK_MAX_ITEMS_CEILING)
        .map(|_| QuotaId::generate())
        .collect();
    let err = h
        .quotas()
        .bulk_deactivate(deactivations("off", &ids))
        .await
        .expect_err("too large");
    assert_eq!(
        err,
        DomainError::BulkTooLarge {
            items: BULK_MAX_ITEMS_CEILING + 1,
            max: BULK_MAX_ITEMS_CEILING
        }
    );
    assert_eq!(
        pdp.calls(),
        0,
        "no authorization work for an oversized envelope"
    );
}

#[tokio::test]
async fn a_bulk_create_commits_every_draft_and_a_lowered_limit_refuses_its_replay() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp.clone()).await;
    let request = creates("pack", vec![draft("u1"), draft("u2")]);
    let created = h
        .quotas()
        .bulk_create(request.clone())
        .await
        .expect("bulk create");
    assert_eq!(created.items.len(), 2);
    assert_eq!(pdp.calls(), 1, "one tenant-level check for the envelope");
    for item in &created.items {
        let quota = h.storage.quota(item.quota_id).expect("stored");
        assert_eq!(quota.status, QuotaStatus::Active);
    }

    let lowered = Harness::over(pdp, Arc::clone(&h.storage), limits(1));
    let replay = lowered
        .quotas()
        .bulk_create(request)
        .await
        .expect_err("the limit comes before the replay");
    assert_eq!(replay, DomainError::BulkTooLarge { items: 2, max: 1 });
    let fresh = lowered
        .quotas()
        .bulk_create(creates("pack-2", vec![draft("u3"), draft("u4")]))
        .await
        .expect_err("a new envelope meets the lowered limit");
    assert_eq!(fresh, DomainError::BulkTooLarge { items: 2, max: 1 });
}

#[tokio::test]
async fn a_bulk_update_admits_every_item_under_one_admission_span() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp).await;
    let created = h
        .quotas()
        .bulk_create(creates(
            "ten",
            (1..=10).map(|i| draft(&format!("u{i}"))).collect(),
        ))
        .await
        .expect("ten drafts");
    let ids: Vec<QuotaId> = created.items.iter().map(|item| item.quota_id).collect();
    let capture = crate::test_support::SpanCapture::default();
    capture
        .within(h.quotas().bulk_update(updates(
            "u-ten",
            ids.iter().map(|id| (*id, cap_patch(300))).collect(),
        )))
        .await
        .expect("ten patches");
    let admission = capture
        .spans()
        .into_iter()
        .find(|s| s.name == "quota_enforcement.admission")
        .expect("one admission span");
    assert_eq!(
        admission.item_count,
        Some(10),
        "one PDP call per item, one span"
    );
    assert_eq!(
        admission.parent.as_deref(),
        Some("quota_enforcement.quotas.bulk_update")
    );
}

#[tokio::test]
async fn the_configured_limit_is_checked_before_any_pdp_call() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp.clone()).await;
    let ids = [h.create_one("u1").await, h.create_one("u2").await];
    let lowered = Harness::over(pdp.clone(), Arc::clone(&h.storage), limits(1));
    let before = pdp.calls();
    let quotas = lowered.quotas();
    let errors = [
        quotas
            .bulk_create(creates("pack", vec![draft("u3"), draft("u4")]))
            .await
            .expect_err("too large"),
        quotas
            .bulk_update(updates(
                "raise",
                ids.iter().map(|id| (*id, cap_patch(200))).collect(),
            ))
            .await
            .expect_err("too large"),
        quotas
            .bulk_deactivate(deactivations("off", &ids))
            .await
            .expect_err("too large"),
    ];
    for err in errors {
        assert_eq!(err, DomainError::BulkTooLarge { items: 2, max: 1 });
    }
    assert_eq!(
        pdp.calls(),
        before,
        "no authorization work for an envelope over the limit"
    );
}

#[tokio::test]
async fn a_create_replay_reads_every_page_of_its_quotas() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let request = creates("pack", vec![draft("u1"), draft("u2")]);
    let created = h
        .quotas()
        .bulk_create(request.clone())
        .await
        .expect("bulk create");
    h.storage.cap_pages(1);
    let replay = h
        .quotas()
        .bulk_create(request)
        .await
        .expect("the replay reads past the first page");
    assert_eq!(replay, created);
}

#[tokio::test]
async fn a_create_replay_follows_a_cursor_past_an_empty_page() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let request = creates("pack", vec![draft("u1"), draft("u2")]);
    let created = h
        .quotas()
        .bulk_create(request.clone())
        .await
        .expect("bulk create");
    h.storage.empty_first_quota_page();
    let replay = h
        .quotas()
        .bulk_create(request)
        .await
        .expect("the replay reads past the empty page");
    assert_eq!(replay, created);
}

#[tokio::test]
async fn the_size_check_comes_before_any_item_check() {
    let h = Harness::over(
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
        Arc::new(InMemoryStorage::new()),
        limits(1),
    );
    let mut invalid = draft("u2");
    invalid.metric = "not a metric".to_owned();
    let err = h
        .quotas()
        .bulk_create(creates("pack", vec![draft("u1"), invalid]))
        .await
        .expect_err("too large");
    assert_eq!(err, DomainError::BulkTooLarge { items: 2, max: 1 });
}

#[tokio::test]
async fn the_first_failing_item_is_reported_and_nothing_is_created() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let mut unknown = draft("u2");
    unknown.metric = "gts.cf.core.quota.metric.v1~cf.test.qe.unknown.v1~".to_owned();
    let mut foreign = draft("u3");
    foreign.tenant_id = quota_enforcement_sdk::TenantId::new(Uuid::from_u128(0xf0));
    let err = h
        .quotas()
        .bulk_create(creates("pack", vec![draft("u1"), unknown, foreign]))
        .await
        .expect_err("item 1 fails");
    let (index, cause) = item_error(&err);
    assert_eq!(index, 1, "the first failing item, not the last");
    assert!(
        matches!(cause, DomainError::MetricNotRegistered { .. }),
        "{cause:?}"
    );
    assert!(h.storage.events().is_empty(), "nothing of the envelope");

    let err = h
        .quotas()
        .bulk_create(creates(
            "pack-2",
            vec![draft("u1"), draft("u2"), {
                let mut other = draft("u4");
                other.tenant_id = quota_enforcement_sdk::TenantId::new(Uuid::from_u128(0xf0));
                other
            }],
        ))
        .await
        .expect_err("item 2 names another tenant");
    assert_eq!(
        err,
        DomainError::InvalidArgument {
            field: "tenant_id",
            reason: tokens::BATCH_TENANT_MIXED,
        }
        .at_item(2)
    );
}

#[tokio::test]
async fn repeated_targets_and_item_keys_are_refused_at_the_second_occurrence() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let first = h.create_one("u1").await;
    let second = h.create_one("u2").await;
    let err = h
        .quotas()
        .bulk_update(updates(
            "raise",
            vec![
                (first, cap_patch(200)),
                (second, cap_patch(200)),
                (first, cap_patch(300)),
            ],
        ))
        .await
        .expect_err("a Quota named twice");
    assert_eq!(
        err,
        DomainError::InvalidArgument {
            field: "quota_id",
            reason: tokens::BULK_QUOTA_DUPLICATE,
        }
        .at_item(2)
    );

    let mut request = deactivations("off", &[first, second]);
    for item in &mut request.items {
        item.idempotency_key = Some("same".to_owned());
    }
    let err = h
        .quotas()
        .bulk_deactivate(request)
        .await
        .expect_err("an item key used twice");
    assert_eq!(
        err,
        DomainError::InvalidArgument {
            field: "idempotency_key",
            reason: tokens::BATCH_ITEM_KEY_DUPLICATE,
        }
        .at_item(1)
    );
}

#[tokio::test]
async fn each_update_item_is_authorized_as_a_single_update_is() {
    let permitting = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(permitting).await;
    let first = h.create_one("u1").await;
    let denied = h.create_one("u2").await;
    let pdp = Arc::new(DenyOnePdp {
        denied: denied.as_uuid(),
        calls: AtomicUsize::new(0),
    });
    let restricted = Harness::over(pdp.clone(), Arc::clone(&h.storage), limits(50));
    let err = restricted
        .quotas()
        .bulk_update(updates(
            "raise",
            vec![(first, cap_patch(200)), (denied, cap_patch(200))],
        ))
        .await
        .expect_err("item 1 is denied");
    let (index, cause) = item_error(&err);
    assert_eq!(index, 1);
    assert!(matches!(cause, DomainError::PdpDenied { .. }), "{cause:?}");
    assert_eq!(pdp.calls.load(Ordering::SeqCst), 2, "one check per item");
    assert_eq!(
        h.storage.quota(first).expect("first").cap,
        Some(100),
        "nothing was applied"
    );
}

/// A tenant other than the caller's home tenant.
fn child_tenant() -> quota_enforcement_sdk::TenantId {
    quota_enforcement_sdk::TenantId::new(Uuid::from_u128(0xc41d))
}

/// A hierarchy-aware PDP: it permits requests about `owner` only, with a scope
/// of that tenant.
fn pdp_for(owner: quota_enforcement_sdk::TenantId) -> Arc<TupleMatchingPdp> {
    let mut expected = serde_json::Map::new();
    expected.insert(
        pep_properties::OWNER_TENANT_ID.to_owned(),
        json!(owner.as_uuid()),
    );
    Arc::new(TupleMatchingPdp::new(expected, vec![owner.as_uuid()]))
}

/// A harness whose storage holds one Quota of [`child_tenant`].
async fn with_child_quota() -> (Harness, QuotaId) {
    let child = child_tenant();
    let h = Harness::new(pdp_for(child)).await;
    let mut owned = draft("u1");
    owned.tenant_id = child;
    let id = h.quotas().create(owned).await.expect("create").quota.id;
    (h, id)
}

#[tokio::test]
async fn update_and_deactivate_ask_the_pdp_about_the_envelope_tenant() {
    let child = child_tenant();
    let (ancestor, id) = with_child_quota().await;

    let mut update = updates("raise", vec![(id, cap_patch(200))]);
    update.tenant_id = child;
    ancestor
        .quotas()
        .bulk_update(update)
        .await
        .expect("bulk update in the child tenant");
    let mut deactivate = deactivations("off", &[id]);
    deactivate.tenant_id = child;
    ancestor
        .quotas()
        .bulk_deactivate(deactivate)
        .await
        .expect("bulk deactivate in the child tenant");

    let stored = ancestor.storage.quota(id).expect("quota");
    assert_eq!(stored.cap, Some(200));
    assert_eq!(stored.status, QuotaStatus::Deactivated);
}

#[tokio::test]
async fn an_ancestor_replays_its_envelopes_in_the_child_tenant() {
    let child = child_tenant();
    let (ancestor, id) = with_child_quota().await;
    let mut raise = updates("raise", vec![(id, cap_patch(200))]);
    raise.tenant_id = child;
    let raised = ancestor
        .quotas()
        .bulk_update(raise.clone())
        .await
        .expect("bulk update");
    let mut lower = updates("lower", vec![(id, cap_patch(150))]);
    lower.tenant_id = child;
    ancestor
        .quotas()
        .bulk_update(lower)
        .await
        .expect("a later update");
    assert_eq!(
        ancestor
            .quotas()
            .bulk_update(raise)
            .await
            .expect("the update replay"),
        raised
    );
    assert_eq!(
        ancestor.storage.quota(id).expect("quota").cap,
        Some(150),
        "a replay applies nothing"
    );

    let mut off = deactivations("off", &[id]);
    off.tenant_id = child;
    let deactivated = ancestor
        .quotas()
        .bulk_deactivate(off.clone())
        .await
        .expect("bulk deactivate");
    assert_eq!(
        ancestor
            .quotas()
            .bulk_deactivate(off)
            .await
            .expect("the deactivation replay, not QUOTA_DEACTIVATED"),
        deactivated
    );
}

#[tokio::test]
async fn a_denied_envelope_tenant_is_a_denial_that_hides_whether_the_quota_exists() {
    let child = child_tenant();
    let (seeding, known) = with_child_quota().await;
    // Permitted at home, denied in the child tenant.
    let stranger = Harness::over(pdp_for(tenant()), Arc::clone(&seeding.storage), limits(50));

    for id in [known, QuotaId::generate()] {
        let mut update = updates("raise", vec![(id, cap_patch(200))]);
        update.tenant_id = child;
        let mut deactivate = deactivations("off", &[id]);
        deactivate.tenant_id = child;
        for err in [
            stranger
                .quotas()
                .bulk_update(update)
                .await
                .expect_err("no grant in the child tenant"),
            stranger
                .quotas()
                .bulk_deactivate(deactivate)
                .await
                .expect_err("no grant in the child tenant"),
        ] {
            let (index, cause) = item_error(&err);
            assert_eq!(index, 0);
            assert!(matches!(cause, DomainError::PdpDenied { .. }), "{cause:?}");
        }
    }
    let stored = seeding.storage.quota(known).expect("quota");
    assert_eq!(stored.cap, Some(100));
    assert_eq!(stored.status, QuotaStatus::Active);
}

#[tokio::test]
async fn an_envelope_never_reaches_a_quota_of_another_visible_tenant() {
    let child = child_tenant();
    let both = vec![tenant().as_uuid(), child.as_uuid()];
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(both))).await;
    let mut owned = draft("u1");
    owned.tenant_id = child;
    let id = h.quotas().create(owned).await.expect("create").quota.id;

    let hidden = DomainError::NotFound {
        kind: ResourceKind::Quota,
        id: id.to_string(),
    }
    .at_item(0);
    assert_eq!(
        h.quotas()
            .bulk_update(updates("raise", vec![(id, cap_patch(200))]))
            .await
            .expect_err("the envelope names the home tenant"),
        hidden
    );
    assert_eq!(
        h.quotas()
            .bulk_deactivate(deactivations("off", &[id]))
            .await
            .expect_err("the envelope names the home tenant"),
        hidden
    );
    let stored = h.storage.quota(id).expect("quota");
    assert_eq!(stored.cap, Some(100));
    assert_eq!(stored.status, QuotaStatus::Active);

    // Its state must not show either: a deactivated one is just as absent.
    let mut close = deactivations("close", &[id]);
    close.tenant_id = child;
    h.quotas().bulk_deactivate(close).await.expect("deactivate");
    assert_eq!(
        h.quotas()
            .bulk_update(updates("raise", vec![(id, cap_patch(200))]))
            .await
            .expect_err("the envelope names the home tenant"),
        hidden
    );
    assert_eq!(
        h.quotas()
            .bulk_deactivate(deactivations("off", &[id]))
            .await
            .expect_err("the envelope names the home tenant"),
        hidden
    );
}

#[tokio::test]
async fn a_replay_is_answered_only_after_the_pdp_permits_it() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let id = h.create_one("u1").await;
    let request = deactivations("off", &[id]);
    h.quotas()
        .bulk_deactivate(request.clone())
        .await
        .expect("bulk deactivate");
    let denying = Harness::over(Arc::new(DenyAllPdp), Arc::clone(&h.storage), limits(50));
    let err = denying
        .quotas()
        .bulk_deactivate(request)
        .await
        .expect_err("no replay without a permit");
    let (index, cause) = item_error(&err);
    assert_eq!(index, 0);
    assert!(matches!(cause, DomainError::PdpDenied { .. }), "{cause:?}");
}

#[tokio::test]
async fn a_used_envelope_key_answers_nothing_to_a_caller_who_cannot_see_the_targets() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let known = h.create_one("u1").await;
    h.quotas()
        .bulk_update(updates("up", vec![(known, cap_patch(7))]))
        .await
        .expect("the key is now in use");
    h.quotas()
        .bulk_deactivate(deactivations("off", &[known]))
        .await
        .expect("the key is now in use");

    let unseen = QuotaId::generate();
    let hidden = DomainError::NotFound {
        kind: ResourceKind::Quota,
        id: unseen.to_string(),
    }
    .at_item(0);
    assert_eq!(
        h.quotas()
            .bulk_deactivate(deactivations("off", &[unseen]))
            .await
            .expect_err("not a payload mismatch"),
        hidden
    );
    assert_eq!(
        h.quotas()
            .bulk_update(updates("up", vec![(unseen, cap_patch(7))]))
            .await
            .expect_err("not a payload mismatch"),
        hidden
    );
}

#[tokio::test]
async fn a_bulk_deactivate_of_an_unknown_quota_names_it() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let known = h.create_one("u1").await;
    let unknown = QuotaId::generate();
    let err = h
        .quotas()
        .bulk_deactivate(deactivations("off", &[known, unknown]))
        .await
        .expect_err("unknown item");
    assert_eq!(
        err,
        DomainError::NotFound {
            kind: ResourceKind::Quota,
            id: unknown.to_string(),
        }
        .at_item(1)
    );
    assert_eq!(
        h.storage.quota(known).expect("known").status,
        QuotaStatus::Active
    );
}

#[tokio::test]
async fn item_checks_report_the_first_failing_item_in_submission_order() {
    let h = Harness::new(Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))).await;
    let ids = [
        h.create_one("u1").await,
        h.create_one("u2").await,
        h.create_one("u3").await,
    ];
    // A blank key at item 1 comes before the Quota repeated at item 3.
    let mut request = updates(
        "raise",
        vec![
            (ids[0], cap_patch(200)),
            (ids[1], cap_patch(200)),
            (ids[2], cap_patch(200)),
            (ids[0], cap_patch(300)),
        ],
    );
    request.items[1].idempotency_key = Some("  ".to_owned());
    let err = h
        .quotas()
        .bulk_update(request)
        .await
        .expect_err("item 1 fails first");
    assert_eq!(
        err,
        DomainError::InvalidArgument {
            field: "idempotency_key",
            reason: tokens::IDEMPOTENCY_KEY_REQUIRED,
        }
        .at_item(1)
    );

    // An invalid draft at item 0 comes before the key repeated at item 2.
    let mut invalid = draft("u4");
    invalid.cap = Some(-1);
    let mut request = creates("pack", vec![invalid, draft("u5"), draft("u6")]);
    request.items[1].idempotency_key = Some("same".to_owned());
    request.items[2].idempotency_key = Some("same".to_owned());
    let err = h
        .quotas()
        .bulk_create(request)
        .await
        .expect_err("item 0 fails first");
    let (index, _) = item_error(&err);
    assert_eq!(index, 0, "{err:?}");
}

#[tokio::test]
async fn an_item_the_transport_could_not_convert_fails_after_the_envelope_checks() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp.clone()).await;
    let unconverted = |index: usize| BulkCreateItem {
        idempotency_key: None,
        request: Err(DomainError::InvalidArgument {
            field: "cap",
            reason: tokens::CAP_OUT_OF_RANGE,
        }
        .at_item(index)),
    };
    let oversized = BulkCreateRequest {
        tenant_id: tenant(),
        idempotency_key: "pack".to_owned(),
        items: (0..=BULK_MAX_ITEMS_CEILING).map(unconverted).collect(),
    };
    assert_eq!(
        h.quotas()
            .bulk_create(oversized)
            .await
            .expect_err("too large"),
        DomainError::BulkTooLarge {
            items: BULK_MAX_ITEMS_CEILING + 1,
            max: BULK_MAX_ITEMS_CEILING
        },
        "the ceiling comes before any item"
    );
    assert_eq!(pdp.calls(), 0);

    let mut request = creates("pack", vec![draft("u1"), draft("u2")]);
    request.items[1].request = Err(DomainError::InvalidArgument {
        field: "cap",
        reason: tokens::CAP_OUT_OF_RANGE,
    });
    let err = h
        .quotas()
        .bulk_create(request)
        .await
        .expect_err("item 1 did not convert");
    assert_eq!(
        err,
        DomainError::InvalidArgument {
            field: "cap",
            reason: tokens::CAP_OUT_OF_RANGE,
        }
        .at_item(1)
    );
}

#[tokio::test]
async fn an_empty_envelope_or_a_blank_envelope_key_is_refused_before_any_pdp_call() {
    let pdp = Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]));
    let h = Harness::new(pdp.clone()).await;

    let empty = h
        .quotas()
        .bulk_create(creates("pack", Vec::new()))
        .await
        .expect_err("no items");
    assert_eq!(
        empty,
        DomainError::InvalidArgument {
            field: "items",
            reason: tokens::BATCH_EMPTY,
        }
    );

    let blank = h
        .quotas()
        .bulk_create(creates("  ", vec![draft("u1")]))
        .await
        .expect_err("blank envelope key");
    assert_eq!(
        blank,
        DomainError::InvalidArgument {
            field: "idempotency_key",
            reason: tokens::IDEMPOTENCY_KEY_REQUIRED,
        }
    );
    let long = h
        .quotas()
        .bulk_create(creates(&"k".repeat(257), vec![draft("u1")]))
        .await
        .expect_err("an envelope key above 256 characters");
    assert_eq!(
        long,
        DomainError::InvalidArgument {
            field: "idempotency_key",
            reason: tokens::IDEMPOTENCY_KEY_TOO_LONG,
        }
    );
    assert_eq!(
        pdp.calls(),
        0,
        "envelope checks come before any authorization"
    );

    let mut request = creates("pack", vec![draft("u1")]);
    request.items[0].idempotency_key = Some("k".repeat(257));
    let long = h
        .quotas()
        .bulk_create(request)
        .await
        .expect_err("an item key above 256 characters");
    assert_eq!(
        long,
        DomainError::InvalidArgument {
            field: "idempotency_key",
            reason: tokens::IDEMPOTENCY_KEY_TOO_LONG,
        }
        .at_item(0)
    );
}
