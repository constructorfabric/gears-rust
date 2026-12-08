//! P-D-245: `skus_for_write` leaves out a missing or unadmitted id, and the default and Products'
//! override agree. 403 and 503 fail the whole call. The override binds the id set once.
//! P-D-283: a platform service subject of another tenant reads SKU heads on `sku:service_read`.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::LocalReferenceRegistry;
use crate::domain::sku::NewSku;
use crate::infra::storage::repo;
use crate::test_support::{
    TestDsn, authed_ctx, flat_in_enforcer, recorded_test_db, resolved_usage_types, rest_app_on_db,
    test_db,
};
use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use bss_products_sdk::ReferenceRegistryV1;
use bss_products_sdk::models::{
    ReferenceKind, ReferenceState, ReservationReceipt, Sku, SkuType, SkuVersion,
};
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

/// The trait's default `skus_for_write`, over the same registry the override is.
struct ThroughDefault(Arc<LocalReferenceRegistry>);

#[async_trait]
impl ReferenceRegistryV1 for ThroughDefault {
    async fn reserve(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        sku_id: Uuid,
        kind: ReferenceKind,
        ref_id: Uuid,
    ) -> Result<ReservationReceipt, CanonicalError> {
        self.0.reserve(ctx, tenant, sku_id, kind, ref_id).await
    }
    async fn confirm(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.0.confirm(ctx, tenant, id).await
    }
    async fn release(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.0.release(ctx, tenant, id).await
    }
    async fn states(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, ReferenceState)>, CanonicalError> {
        self.0.states(ctx, tenant, ids).await
    }
    async fn sku_for_write(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<Sku, CanonicalError> {
        self.0.sku_for_write(ctx, tenant, id).await
    }
    async fn sku_version_as_of(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
        date: time::Date,
    ) -> Result<Option<SkuVersion>, CanonicalError> {
        self.0.sku_version_as_of(ctx, tenant, id, date).await
    }
}

struct Policy {
    tenant: Uuid,
    /// `None`: the caller may read every SKU. `Some`: only these ids.
    admitted: Option<Vec<Uuid>>,
    deny: bool,
    down: bool,
}

#[async_trait]
impl AuthZResolverApi for Policy {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        _: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        if self.down {
            return Err(CanonicalError::service_unavailable().create());
        }
        let mut predicates = vec![Predicate::In(InPredicate::new(
            pep_properties::OWNER_TENANT_ID,
            vec![self.tenant],
        ))];
        if let Some(ids) = &self.admitted {
            predicates.push(Predicate::In(InPredicate::new(
                pep_properties::RESOURCE_ID,
                ids.clone(),
            )));
        }
        Ok(EvaluationResponse {
            decision: !self.deny,
            context: EvaluationResponseContext {
                constraints: vec![Constraint { predicates }],
                deny_reason: None,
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

struct Held {
    registry: Arc<LocalReferenceRegistry>,
    tenant: Uuid,
    ctx: SecurityContext,
    _dsn: TestDsn,
}

async fn author_scope(tenant: Uuid) -> AccessScope {
    crate::authz::access_scope(
        &flat_in_enforcer(tenant),
        &authed_ctx(tenant),
        &crate::authz::resource_types::SKU,
        crate::authz::actions::AUTHOR,
        Some(tenant),
    )
    .await
    .unwrap()
}

fn enforcer(tenant: Uuid) -> PolicyEnforcer {
    PolicyEnforcer::new(Arc::new(Policy {
        tenant,
        admitted: None,
        deny: false,
        down: false,
    }))
}

async fn agree(held: &Held, asked: &[Uuid]) -> (Vec<Sku>, Vec<Sku>) {
    let via_default = ThroughDefault(held.registry.clone())
        .skus_for_write(&held.ctx, held.tenant, asked)
        .await;
    let via_override = held
        .registry
        .skus_for_write(&held.ctx, held.tenant, asked)
        .await;
    (via_default.unwrap(), via_override.unwrap())
}

/// The default and the override leave out the same missing id and agree for 1, 10 and 100.
#[tokio::test]
async fn the_default_and_the_override_agree_for_1_10_and_100_ids() {
    let (db, _, tenant, dsn) = test_db().await;
    let scope = author_scope(tenant).await;
    let mut ids = Vec::new();
    let foreign_tenant;
    {
        let conn = db.conn().unwrap();
        for i in 0..100 {
            let sku = repo::insert_sku(
                &conn,
                &scope,
                tenant,
                NewSku {
                    code: format!("sku-{i:03}"),
                    name: format!("SKU {i:03}"),
                    r#type: SkuType::Usage,
                    category_id: None,
                    description: String::new(),
                    sellable: true,
                    gl_code: None,
                    tax_category: None,
                    invoice_line_template: None,
                    billing_timing: None,
                    usage_type_ref: None,
                    unit: None,
                },
                Uuid::nil(),
                time::OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .unwrap();
            ids.push(sku.id);
        }
        let other = uuid::Uuid::new_v4();
        foreign_tenant = other;
        let other_scope = author_scope(other).await;
        let foreign = repo::insert_sku(
            &conn,
            &other_scope,
            other,
            NewSku {
                code: "foreign".into(),
                name: "Foreign".into(),
                r#type: SkuType::Usage,
                category_id: None,
                description: String::new(),
                sellable: true,
                gl_code: None,
                tax_category: None,
                invoice_line_template: None,
                billing_timing: None,
                usage_type_ref: None,
                unit: None,
            },
            Uuid::nil(),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .await
        .unwrap();
        ids.push(foreign.id);
    }
    let (_, state) = rest_app_on_db(
        tenant,
        crate::api::rest::skus::router,
        resolved_usage_types(),
        "test",
        db,
    )
    .await;
    let held = Held {
        registry: Arc::new(
            LocalReferenceRegistry::for_owner("pricing")
                .with_runtime(state, Arc::new(enforcer(tenant))),
        ),
        tenant,
        ctx: authed_ctx(tenant),
        _dsn: dsn,
    };
    let missing = Uuid::now_v7();
    for n in [1, 10, 100] {
        let mut asked: Vec<Uuid> = ids[..n].iter().rev().copied().collect();
        asked.push(asked[0]);
        asked.insert(0, missing);
        let (default, over) = agree(&held, &asked).await;
        assert_eq!(default, over, "{n}");
        assert_eq!(default.len(), n, "{n}");
        assert!(default.iter().all(|sku| sku.id != missing));
        let expected: Vec<Uuid> = ids[..n].iter().rev().copied().collect();
        assert_eq!(
            default.iter().map(|sku| sku.id).collect::<Vec<_>>(),
            expected,
            "{n}"
        );
    }
    let foreign = ids[100];
    let (left_out, also) = agree(&held, &[ids[0], foreign]).await;
    assert_eq!(left_out, also);
    assert_eq!(
        left_out.iter().map(|sku| sku.id).collect::<Vec<_>>(),
        vec![ids[0]]
    );
    let mismatch = held
        .registry
        .skus_for_write(&held.ctx, foreign_tenant, &ids[..1])
        .await
        .unwrap_err();
    assert_eq!(mismatch.status_code(), 403);
    let body =
        serde_json::to_string(&toolkit_canonical_errors::Problem::from_error(&mismatch).unwrap())
            .unwrap();
    assert!(body.contains("REFERENCE_OWNER_MISMATCH"), "{body}");
}

/// An id outside the caller's products-read scope is left out by both, as a 404 would be.
#[tokio::test]
async fn an_unadmitted_id_is_left_out_by_the_default_and_the_override() {
    let (db, _, tenant, dsn) = test_db().await;
    let scope = author_scope(tenant).await;
    let mut ids = Vec::new();
    {
        let conn = db.conn().unwrap();
        for i in 0..4 {
            ids.push(
                repo::insert_sku(
                    &conn,
                    &scope,
                    tenant,
                    NewSku {
                        code: format!("n-{i}"),
                        name: format!("N {i}"),
                        r#type: SkuType::Usage,
                        category_id: None,
                        description: String::new(),
                        sellable: true,
                        gl_code: None,
                        tax_category: None,
                        invoice_line_template: None,
                        billing_timing: None,
                        usage_type_ref: None,
                        unit: None,
                    },
                    Uuid::nil(),
                    time::OffsetDateTime::UNIX_EPOCH,
                )
                .await
                .unwrap()
                .id,
            );
        }
    }
    let admitted = vec![ids[0], ids[2]];
    let (_, state) = rest_app_on_db(
        tenant,
        crate::api::rest::skus::router,
        resolved_usage_types(),
        "test",
        db,
    )
    .await;
    let held = Held {
        registry: Arc::new(LocalReferenceRegistry::for_owner("pricing").with_runtime(
            state,
            Arc::new(PolicyEnforcer::new(Arc::new(Policy {
                tenant,
                admitted: Some(admitted.clone()),
                deny: false,
                down: false,
            }))),
        )),
        tenant,
        ctx: authed_ctx(tenant),
        _dsn: dsn,
    };
    let (default, over) = agree(&held, &ids).await;
    assert_eq!(default, over);
    assert_eq!(
        default.iter().map(|sku| sku.id).collect::<Vec<_>>(),
        admitted
    );
}

/// 403 and 503 fail the whole call, on the default and on the override.
#[tokio::test]
async fn a_refused_or_unanswered_caller_fails_the_whole_batch() {
    let (db, _, tenant, dsn) = test_db().await;
    let (_, state) = rest_app_on_db(
        tenant,
        crate::api::rest::skus::router,
        resolved_usage_types(),
        "test",
        db,
    )
    .await;
    let id = Uuid::now_v7();
    for (deny, down, status) in [(true, false, 403), (false, true, 503)] {
        let registry = Arc::new(LocalReferenceRegistry::for_owner("pricing").with_runtime(
            state.clone(),
            Arc::new(PolicyEnforcer::new(Arc::new(Policy {
                tenant,
                admitted: None,
                deny,
                down,
            }))),
        ));
        let ctx = authed_ctx(tenant);
        let via_default = ThroughDefault(registry.clone())
            .skus_for_write(&ctx, tenant, &[id])
            .await
            .unwrap_err();
        let via_override = registry
            .skus_for_write(&ctx, tenant, &[id])
            .await
            .unwrap_err();
        assert_eq!(via_default.status_code(), status);
        assert_eq!(via_override.status_code(), status);
    }
    let _dsn = dsn;
}

/// P-D-245: the id set is one bind, so 1 id and 100 ids are the same statement.
#[tokio::test]
async fn the_batch_binds_the_id_set_once() {
    let (db, scope, tenant, _dsn, recorder) = recorded_test_db().await;
    let conn = db.conn().unwrap();
    let mut ids = Vec::new();
    for i in 0..100 {
        ids.push(
            repo::insert_sku(
                &conn,
                &scope,
                tenant,
                NewSku {
                    code: format!("b-{i:03}"),
                    name: format!("B {i:03}"),
                    r#type: SkuType::Usage,
                    category_id: None,
                    description: String::new(),
                    sellable: true,
                    gl_code: None,
                    tax_category: None,
                    invoice_line_template: None,
                    billing_timing: None,
                    usage_type_ref: None,
                    unit: None,
                },
                Uuid::nil(),
                time::OffsetDateTime::UNIX_EPOCH,
            )
            .await
            .unwrap()
            .id,
        );
    }
    let backend = db.db().backend();
    let mut shapes = Vec::new();
    for n in [1, 10, 100] {
        recorder.clear();
        let found = repo::find_skus(&conn, backend, &scope, tenant, &ids[..n])
            .await
            .unwrap();
        assert_eq!(found.len(), n);
        let selects: Vec<_> = recorder
            .events()
            .into_iter()
            .filter(|q| q.sql.to_lowercase().starts_with("select"))
            .collect();
        assert_eq!(
            selects.len(),
            1,
            "{n}: {:?}",
            selects.iter().map(|q| &q.sql).collect::<Vec<_>>()
        );
        assert!(
            selects[0].raw_sql.contains("json_each"),
            "{n}: {}",
            selects[0].raw_sql
        );
        shapes.push((selects[0].sql.clone(), selects[0].param_count));
    }
    assert_eq!(shapes[0], shapes[1]);
    assert_eq!(shapes[1], shapes[2]);
}

/// One decision a [`ServiceRead`] PDP was asked: resource type, action, context tenant, tenant
/// mode and the `OWNER_TENANT_ID` target.
type Asked = (
    String,
    String,
    Option<Uuid>,
    Option<authz_resolver_sdk::models::TenantMode>,
    Option<serde_json::Value>,
);

/// P-D-283: a policy whose scope is `In([holds])`. A platform service subject holds only
/// `sku:service_read`; any other subject holds every grant. Every decision is recorded.
struct ServiceRead {
    holds: Uuid,
    asked: std::sync::Mutex<Vec<Asked>>,
}

#[async_trait]
impl AuthZResolverApi for ServiceRead {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tc = request.context.tenant_context;
        self.asked.lock().unwrap().push((
            request.resource.resource_type.clone(),
            request.action.name.clone(),
            tc.as_ref().and_then(|tc| tc.root_id),
            tc.map(|tc| tc.mode),
            request
                .resource
                .properties
                .get(pep_properties::OWNER_TENANT_ID)
                .cloned(),
        ));
        let service = request
            .subject
            .subject_type
            .as_deref()
            .is_some_and(|t| crate::authz::SERVICE_SUBJECT_TYPES.contains(&t));
        Ok(EvaluationResponse {
            decision: !service || request.action.name == crate::authz::actions::SERVICE_READ,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        vec![self.holds],
                    ))],
                }],
                deny_reason: None,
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

/// The seller's SKUs behind a registry bound to `pricing`, on a [`ServiceRead`] PDP whose scope
/// is `In([holds])`, or the seller's own when `holds` is `None`.
struct Seller {
    registry: Arc<LocalReferenceRegistry>,
    /// The in-process `ProductsClient` over the same database and PDP (P-D-284).
    products: crate::infra::sdk_client::LocalProductsClient,
    pdp: Arc<ServiceRead>,
    tenant: Uuid,
    skus: Vec<Uuid>,
    _dsn: TestDsn,
}

impl Seller {
    async fn new(holds: Option<Uuid>) -> Self {
        let (db, _, tenant, dsn) = test_db().await;
        let scope = author_scope(tenant).await;
        let mut skus = Vec::new();
        {
            let conn = db.conn().unwrap();
            for i in 0..2 {
                skus.push(
                    repo::insert_sku(
                        &conn,
                        &scope,
                        tenant,
                        NewSku {
                            code: format!("s-{i}"),
                            name: format!("S {i}"),
                            r#type: SkuType::Usage,
                            category_id: None,
                            description: String::new(),
                            sellable: true,
                            gl_code: None,
                            tax_category: None,
                            invoice_line_template: None,
                            billing_timing: None,
                            usage_type_ref: None,
                            unit: None,
                        },
                        Uuid::nil(),
                        time::OffsetDateTime::UNIX_EPOCH,
                    )
                    .await
                    .unwrap()
                    .id,
                );
            }
        }
        let (_, state) = rest_app_on_db(
            tenant,
            crate::api::rest::skus::router,
            resolved_usage_types(),
            "test",
            db,
        )
        .await;
        let pdp = Arc::new(ServiceRead {
            holds: holds.unwrap_or(tenant),
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let enforcer = Arc::new(PolicyEnforcer::new(pdp.clone()));
        let products =
            crate::infra::sdk_client::LocalProductsClient::new(state.db.db(), enforcer.clone());
        Self {
            registry: Arc::new(
                LocalReferenceRegistry::for_owner("pricing").with_runtime(state, enforcer),
            ),
            products,
            pdp,
            tenant,
            skus,
            _dsn: dsn,
        }
    }
    fn asked(&self) -> Vec<Asked> {
        self.pdp.asked.lock().unwrap().clone()
    }
}

/// A subject of `subject_type` homed in `tenant`.
fn subject(tenant: Uuid, subject_type: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .subject_type(subject_type)
        .build()
        .unwrap()
}

/// The service read's one decision in `tenant` (P-D-283).
fn service_read_in(tenant: Uuid) -> Asked {
    (
        crate::authz::labels::SKU.to_owned(),
        crate::authz::actions::SERVICE_READ.to_owned(),
        Some(tenant),
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
        Some(serde_json::Value::String(tenant.to_string())),
    )
}

fn reason(error: &CanonicalError) -> String {
    serde_json::to_string(&toolkit_canonical_errors::Problem::from_error(error).unwrap()).unwrap()
}

/// P-D-283: a platform service subject homed in another tenant (the platform root), granted
/// `sku:service_read` at the seller, reads the seller's SKU heads through both reads, each call
/// decided once on `(sku, service_read, context = seller, RootOnly)` with the seller as its
/// target. The pre-rename subject type takes the same path.
#[tokio::test]
async fn a_service_principal_of_another_tenant_reads_the_skus_on_one_service_read_decision() {
    let s = Seller::new(None).await;
    for subject_type in crate::authz::SERVICE_SUBJECT_TYPES {
        s.pdp.asked.lock().unwrap().clear();
        let principal = subject(Uuid::now_v7(), subject_type);
        let missing = Uuid::now_v7();
        let found = s
            .registry
            .skus_for_write(&principal, s.tenant, &[s.skus[1], missing, s.skus[0]])
            .await
            .unwrap();
        assert_eq!(
            found.iter().map(|sku| sku.id).collect::<Vec<_>>(),
            vec![s.skus[1], s.skus[0]],
            "{subject_type}"
        );
        assert_eq!(s.asked(), vec![service_read_in(s.tenant)], "{subject_type}");
        let one = s
            .registry
            .sku_for_write(&principal, s.tenant, s.skus[0])
            .await
            .unwrap();
        assert_eq!((one.id, one.tenant_id), (s.skus[0], s.tenant));
        assert_eq!(
            s.asked(),
            vec![service_read_in(s.tenant); 2],
            "{subject_type}"
        );
    }
}

/// P-D-283: a service-path scope that does not hold the named tenant (the role assigned at the
/// platform root answers `In([root])`) is 403, and no row is read.
#[tokio::test]
async fn a_service_path_scope_without_the_named_tenant_is_refused() {
    let root = Uuid::now_v7();
    let s = Seller::new(Some(root)).await;
    let principal = subject(root, crate::authz::SERVICE_SUBJECT_TYPES[0]);
    let refused = s
        .registry
        .skus_for_write(&principal, s.tenant, &s.skus)
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert!(!reason(&refused).contains("REFERENCE_OWNER_MISMATCH"));
    let refused = s
        .registry
        .sku_for_write(&principal, s.tenant, s.skus[0])
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert_eq!(s.asked(), vec![service_read_in(s.tenant); 2]);
}

/// P-D-283: a caller of another tenant that is not a platform service subject (a user, another
/// gear's system subject) keeps 403 `REFERENCE_OWNER_MISMATCH`, and the PDP is never asked.
#[tokio::test]
async fn a_caller_of_another_tenant_that_is_not_a_service_subject_is_an_owner_mismatch() {
    let s = Seller::new(None).await;
    for subject_type in [
        toolkit_gts::gts_id!("cf.core.security.subject_user.v1~"),
        "bss-rating.system",
    ] {
        let caller = subject(Uuid::now_v7(), subject_type);
        for refused in [
            s.registry
                .skus_for_write(&caller, s.tenant, &s.skus)
                .await
                .unwrap_err(),
            s.registry
                .sku_for_write(&caller, s.tenant, s.skus[0])
                .await
                .unwrap_err(),
        ] {
            assert_eq!(refused.status_code(), 403, "{subject_type}");
            assert!(
                reason(&refused).contains("REFERENCE_OWNER_MISMATCH"),
                "{subject_type}"
            );
        }
    }
    assert_eq!(s.asked(), vec![]);
}

/// P-D-283: only the two SKU-head reads take the service path. A service subject of another
/// tenant is 403 `REFERENCE_OWNER_MISMATCH` on the four reference methods and on the dated version
/// read, before the PDP.
#[tokio::test]
async fn a_service_principal_of_another_tenant_keeps_the_owner_check_on_every_other_method() {
    let s = Seller::new(None).await;
    let principal = subject(Uuid::now_v7(), crate::authz::SERVICE_SUBJECT_TYPES[0]);
    let any = Uuid::now_v7();
    let refusals = [
        s.registry
            .reserve(
                &principal,
                s.tenant,
                s.skus[0],
                ReferenceKind::PriceBookEntry,
                any,
            )
            .await
            .map(|_| ())
            .unwrap_err(),
        s.registry
            .confirm(&principal, s.tenant, any)
            .await
            .unwrap_err(),
        s.registry
            .release(&principal, s.tenant, any)
            .await
            .unwrap_err(),
        s.registry
            .states(&principal, s.tenant, &[any])
            .await
            .map(|_| ())
            .unwrap_err(),
        s.registry
            .sku_version_as_of(
                &principal,
                s.tenant,
                s.skus[0],
                time::Date::from_calendar_date(2026, time::Month::January, 1).unwrap(),
            )
            .await
            .map(|_| ())
            .unwrap_err(),
    ];
    for refused in refusals {
        assert_eq!(refused.status_code(), 403);
        assert!(reason(&refused).contains("REFERENCE_OWNER_MISMATCH"));
    }
    assert_eq!(s.asked(), vec![]);
}

/// P-D-283 leaves the rest as it was: pricing's system actor reads its own tenant without the PDP
/// (P-D-222) and is `REFERENCE_OWNER_MISMATCH` in another, and a service subject of the named
/// tenant asks `read` there, not `service_read`.
#[tokio::test]
async fn the_system_actor_and_an_own_tenant_service_subject_keep_their_paths() {
    let s = Seller::new(None).await;
    let system = SecurityContext::builder()
        .subject_id(bss_products_sdk::PRICING_SYSTEM_ACTOR)
        .subject_tenant_id(s.tenant)
        .subject_type(bss_products_sdk::PRICING_SYSTEM_SUBJECT_TYPE)
        .build()
        .unwrap();
    assert_eq!(
        s.registry
            .skus_for_write(&system, s.tenant, &s.skus)
            .await
            .unwrap()
            .len(),
        2
    );
    s.registry
        .sku_for_write(&system, s.tenant, s.skus[0])
        .await
        .unwrap();
    assert_eq!(s.asked(), vec![], "the system actor is trusted in-process");
    let refused = s
        .registry
        .skus_for_write(&system, Uuid::now_v7(), &s.skus)
        .await
        .unwrap_err();
    assert!(reason(&refused).contains("REFERENCE_OWNER_MISMATCH"));
    assert_eq!(s.asked(), vec![]);

    let own = subject(s.tenant, crate::authz::SERVICE_SUBJECT_TYPES[0]);
    let refused = s
        .registry
        .skus_for_write(&own, s.tenant, &s.skus)
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert_eq!(
        s.asked(),
        vec![(
            crate::authz::labels::SKU.to_owned(),
            crate::authz::actions::READ.to_owned(),
            None,
            Some(authz_resolver_sdk::models::TenantMode::RootOnly),
            None,
        )],
        "a role that names only `service_read` does not reach `read`"
    );
}

/// P-D-283: a service subject with a nil id or a nil tenant, or a call that names the nil tenant,
/// is 403 `REFERENCE_OWNER_MISMATCH` before the PDP is asked, as on every other call.
#[tokio::test]
async fn a_nil_subject_or_tenant_on_the_service_path_is_refused_before_the_pdp() {
    let s = Seller::new(None).await;
    let root = Uuid::now_v7();
    for (id, home, named) in [
        (Uuid::nil(), root, s.tenant),
        (Uuid::now_v7(), Uuid::nil(), s.tenant),
        (Uuid::now_v7(), root, Uuid::nil()),
    ] {
        let caller = SecurityContext::builder()
            .subject_id(id)
            .subject_tenant_id(home)
            .subject_type(crate::authz::SERVICE_SUBJECT_TYPES[0])
            .build()
            .unwrap();
        let refused = s
            .registry
            .skus_for_write(&caller, named, &s.skus)
            .await
            .unwrap_err();
        assert!(
            reason(&refused).contains("REFERENCE_OWNER_MISMATCH"),
            "{id} {home} {named}"
        );
    }
    assert_eq!(s.asked(), vec![]);
}

/// The `sku:read` question with no context tenant: the PDP scopes it to the caller's own tenant
/// (P-D-265).
fn own_read() -> Asked {
    (
        crate::authz::labels::SKU.to_owned(),
        crate::authz::actions::READ.to_owned(),
        None,
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
        None,
    )
}

/// P-D-284: a platform service subject homed in another tenant (the platform root), granted
/// `sku:service_read` at the seller, reads one of the seller's SKUs through the in-process
/// `ProductsClient`, on one `(sku, service_read, context = seller, RootOnly)` decision with the
/// seller as its target. The pre-rename subject type takes the same path.
#[tokio::test]
async fn a_service_principal_of_another_tenant_gets_a_sku_on_one_service_read_decision() {
    use bss_products_sdk::ProductsClient;
    let s = Seller::new(None).await;
    for subject_type in crate::authz::SERVICE_SUBJECT_TYPES {
        s.pdp.asked.lock().unwrap().clear();
        let principal = subject(Uuid::now_v7(), subject_type);
        let sku = s
            .products
            .get_sku(&principal, s.tenant, s.skus[0])
            .await
            .unwrap();
        assert_eq!((sku.id, sku.tenant_id), (s.skus[0], s.tenant));
        assert_eq!(s.asked(), vec![service_read_in(s.tenant)], "{subject_type}");
    }
}

/// P-D-284: a service-path scope that does not hold the named tenant (the role assigned at the
/// platform root answers `In([root])`) is 403.
#[tokio::test]
async fn a_get_sku_service_scope_without_the_named_tenant_is_refused() {
    use bss_products_sdk::ProductsClient;
    let root = Uuid::now_v7();
    let s = Seller::new(Some(root)).await;
    let principal = subject(root, crate::authz::SERVICE_SUBJECT_TYPES[0]);
    let refused = s
        .products
        .get_sku(&principal, s.tenant, s.skus[0])
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert_eq!(s.asked(), vec![service_read_in(s.tenant)]);
}

/// P-D-284 changes only who takes the service path: a caller of another tenant that is not a
/// platform service subject, a service subject of the named tenant, and a service subject with a
/// nil id or home tenant each keep `sku:read` with no context tenant, which a real PDP scopes to
/// the caller's own tenant (P-D-265). The mock policy's answers are beside the point; the
/// question asked is what is pinned.
#[tokio::test]
async fn other_callers_keep_the_sku_read_question() {
    use bss_products_sdk::ProductsClient;
    let s = Seller::new(None).await;
    let user = subject(
        Uuid::now_v7(),
        toolkit_gts::gts_id!("cf.core.security.subject_user.v1~"),
    );
    drop(s.products.get_sku(&user, s.tenant, s.skus[0]).await);
    let own = subject(s.tenant, crate::authz::SERVICE_SUBJECT_TYPES[0]);
    drop(s.products.get_sku(&own, s.tenant, s.skus[0]).await);
    for (id, home) in [(Uuid::nil(), Uuid::now_v7()), (Uuid::now_v7(), Uuid::nil())] {
        let caller = SecurityContext::builder()
            .subject_id(id)
            .subject_tenant_id(home)
            .subject_type(crate::authz::SERVICE_SUBJECT_TYPES[0])
            .build()
            .unwrap();
        drop(s.products.get_sku(&caller, s.tenant, s.skus[0]).await);
    }
    assert_eq!(s.asked(), vec![own_read(); 4]);
}
