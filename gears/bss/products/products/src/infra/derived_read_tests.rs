//! P-D-287: the typed declaration read. A caller of the tenant reads on `sku:read`; a platform
//! service subject of another tenant on one `sku × service_read` decision in that tenant; every
//! other caller of another tenant is refused before the PDP; the tenant pin, the stored digest, the
//! store's failures and the hub's registration after the gear's init.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::ProductsDerivedUsageTypeRead;
use crate::api::rest::ApiState;
use crate::authz::{SERVICE_SUBJECT_TYPES, actions, labels};
use crate::domain::derived::{NewDerivedType, NewDerivedVersion};
use crate::infra::storage::repo::derived_usage_type_repo as store;
use crate::test_support::{TestDsn, drop_table, resolved_usage_types, rest_app_on_db, test_db};
use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext, TenantMode,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use bss_products_sdk::derived::{DerivedUsageDeclaration, MeterId};
use bss_products_sdk::derived_read::{DerivedDeclarationVersion, DerivedUsageTypeReadV1};
use serde_json::{Value, json};
use std::sync::Arc;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

const RAM_REF: &str = "gts.cf.core.uc.usage_record.v1~cf.test.usage.ram_mb.v1";
const CPU_REF: &str = "gts.cf.core.uc.usage_record.v1~cf.test.usage.cpu_mhz.v1";
const USER: &str = "gts.cf.core.security.subject_user.v1~";

/// One decision the policy was asked: resource type, action, context tenant, tenant mode and the
/// `OWNER_TENANT_ID` target.
type Asked = (
    String,
    String,
    Option<Uuid>,
    Option<TenantMode>,
    Option<Value>,
);

/// The decision point as the service read meets it, recording every decision. A platform service
/// subject holds only the actions it is given on `sku`, assigned at `assigned_at`; any other
/// subject holds every grant. The scope is `In([t])` at the tenant of the matching assignment, as
/// the platform's decision point materializes a `RootOnly` scope (P-D-283): `assigned_at` for a
/// service subject, `own` (the scope of a grant at the caller's own tenant) for any other.
struct Policy {
    assigned_at: Uuid,
    service_actions: Vec<&'static str>,
    own: Vec<Uuid>,
    asked: std::sync::Mutex<Vec<Asked>>,
}

impl Policy {
    fn new(assigned_at: Uuid, service_actions: &[&'static str], own: &[Uuid]) -> Arc<Self> {
        Arc::new(Self {
            assigned_at,
            service_actions: service_actions.to_vec(),
            own: own.to_vec(),
            asked: std::sync::Mutex::new(Vec::new()),
        })
    }
    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl AuthZResolverApi for Policy {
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
            .is_some_and(|t| SERVICE_SUBJECT_TYPES.contains(&t));
        let (decision, tenants) = if service {
            (
                request.resource.resource_type == labels::SKU
                    && self.service_actions.contains(&request.action.name.as_str()),
                vec![self.assigned_at],
            )
        } else {
            (true, self.own.clone())
        };
        Ok(EvaluationResponse {
            decision,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        tenants,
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

/// A policy that cannot be reached.
struct Unreachable;
#[async_trait]
impl AuthZResolverApi for Unreachable {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        _: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Err(CanonicalError::service_unavailable().create())
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// The cloudlet of P-D-229's decision 1 on the wire, selling `unit`.
fn cloudlet(unit: &str) -> Value {
    let share = |name: &str, divisor: &str| json!({"op":"ceil","arg":{"op":"div_const","arg":{"op":"input","name":name},"divisor":divisor}});
    json!({
        "output_unit": unit,
        "granularity": "hour",
        "inputs": [
            {"name":"ram_mb","usage_type_ref":RAM_REF,"granule_fold":"peak","unit":"MB"},
            {"name":"cpu_mhz","usage_type_ref":CPU_REF,"granule_fold":"peak","unit":"MHz"}
        ],
        "formula": {"op":"max","args":[share("ram_mb","128"), share("cpu_mhz","400")]},
        "output_scale": 0,
        "output_round": "half_even"
    })
}

/// A stored digest that no declaration hashes to: an answer that recomputed it would differ.
fn stored_digest(fill: char) -> String {
    std::iter::repeat_n(fill, 64).collect()
}

/// Seed `code` of `tenant` through the repository, one version per `(declaration, stored digest)`.
async fn seed(dsn: &str, tenant: Uuid, code: &str, versions: &[(Value, String)]) {
    let (db, _) = crate::test_support::repo_connection(dsn, tenant).await;
    let conn = db.conn().unwrap();
    let scope = AccessScope::for_tenant(tenant);
    let now = time::OffsetDateTime::now_utc();
    let t = store::create_type(
        &conn,
        &scope,
        tenant,
        NewDerivedType {
            code: code.to_owned(),
            name: format!("{code} name"),
        },
        Uuid::from_u128(7),
        now,
    )
    .await
    .unwrap();
    for (n, (declaration, digest)) in (1..).zip(versions) {
        store::insert_version(
            &conn,
            &scope,
            tenant,
            NewDerivedVersion {
                type_id: t.id,
                version: n,
                declaration_json: declaration.clone(),
                digest: digest.clone(),
                created_by: Uuid::from_u128(7),
                created_at: now,
            },
        )
        .await
        .unwrap();
    }
}

/// The declaration `wire` names, as the SDK reads it.
fn declared(wire: &Value) -> DerivedUsageDeclaration {
    let dto: crate::api::rest::dto::ProductsDerivedDeclaration =
        serde_json::from_value(wire.clone()).unwrap();
    DerivedUsageDeclaration::try_from(&dto).unwrap()
}

/// The answer for `code@n`, declaring `wire`, its version storing `fill` × 64 as its digest.
fn version(code: &str, n: u32, wire: &Value, fill: char) -> DerivedDeclarationVersion {
    DerivedDeclarationVersion {
        meter: MeterId::new(code, n).unwrap(),
        declaration: declared(wire),
        digest: [u8::from_str_radix(&format!("{fill}{fill}"), 16).unwrap(); 32],
    }
}

fn meter(code: &str, n: u32) -> MeterId {
    MeterId::new(code, n).unwrap()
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

/// The service read's one decision in `tenant`.
fn service_read_in(tenant: Uuid) -> Asked {
    (
        labels::SKU.to_owned(),
        actions::SERVICE_READ.to_owned(),
        Some(tenant),
        Some(TenantMode::RootOnly),
        Some(Value::String(tenant.to_string())),
    )
}

/// The `sku:read` gate at the caller's own tenant (O-3, P-D-265): no context tenant, no target.
fn own_read() -> Asked {
    (
        labels::SKU.to_owned(),
        actions::READ.to_owned(),
        None,
        Some(TenantMode::RootOnly),
        None,
    )
}

fn no_routes(_: Arc<ApiState>, _: &dyn toolkit::api::OpenApiRegistry) -> axum::Router {
    axum::Router::new()
}

/// A seller whose tenant holds `cloudlets` @1 (`cloudlet·hour`, stored digest `a…a`) and @2
/// (`cloudlet·day`, `b…b`).
struct Seller {
    state: Arc<ApiState>,
    /// Holds the outbox the state's sink writes to.
    _app: axum::Router,
    dsn: TestDsn,
    tenant: Uuid,
}

impl Seller {
    async fn new() -> Self {
        let (db, _, _, dsn) = test_db().await;
        let tenant = Uuid::new_v4();
        let (app, state) =
            rest_app_on_db(tenant, no_routes, resolved_usage_types(), "test", db).await;
        seed(
            &dsn,
            tenant,
            "cloudlets",
            &[
                (cloudlet("cloudlet\u{b7}hour"), stored_digest('a')),
                (cloudlet("cloudlet\u{b7}day"), stored_digest('b')),
            ],
        )
        .await;
        Self {
            state,
            _app: app,
            dsn,
            tenant,
        }
    }

    fn read(&self, policy: &Arc<Policy>) -> ProductsDerivedUsageTypeRead {
        ProductsDerivedUsageTypeRead::new(
            self.state.clone(),
            Arc::new(PolicyEnforcer::new(policy.clone())),
        )
    }

    /// The seller's own caller, under a grant of its tenant.
    fn own(&self) -> (SecurityContext, Arc<Policy>) {
        (
            subject(self.tenant, USER),
            Policy::new(self.tenant, &[], &[self.tenant]),
        )
    }
}

/// A caller of the tenant reads the exact version the meter names, on `sku:read` there, with the
/// STORED digest (which no declaration here hashes to). Version 2 is never answered for version
/// 1, and a code or version the tenant does not hold is `None`.
#[tokio::test]
async fn a_caller_of_the_tenant_reads_the_stored_version_on_sku_read() {
    let s = Seller::new().await;
    let (caller, policy) = s.own();
    let read = s.read(&policy);
    assert_eq!(
        read.declaration(&caller, s.tenant, &meter("cloudlets", 1))
            .await
            .unwrap(),
        Some(version(
            "cloudlets",
            1,
            &cloudlet("cloudlet\u{b7}hour"),
            'a'
        ))
    );
    assert_eq!(
        read.declaration(&caller, s.tenant, &meter("cloudlets", 2))
            .await
            .unwrap(),
        Some(version("cloudlets", 2, &cloudlet("cloudlet\u{b7}day"), 'b'))
    );
    for missing in [meter("cloudlets", 3), meter("absent", 1)] {
        assert_eq!(
            read.declaration(&caller, s.tenant, &missing).await.unwrap(),
            None,
            "{missing}"
        );
    }
    assert_eq!(policy.asked(), vec![own_read(); 4]);
}

/// A platform service subject homed in another tenant (the platform root), granted
/// `sku:service_read` at the seller, reads the seller's declaration on one decision
/// `(sku, service_read, context = seller, RootOnly, target seller)`: the same answer the seller's
/// own caller reads. The pre-rename subject type takes the same path.
#[tokio::test]
async fn a_service_principal_of_another_tenant_reads_on_one_sku_service_read_decision() {
    let s = Seller::new().await;
    let (own, own_policy) = s.own();
    let expected = s
        .read(&own_policy)
        .declaration(&own, s.tenant, &meter("cloudlets", 1))
        .await
        .unwrap();
    assert!(expected.is_some());
    for subject_type in SERVICE_SUBJECT_TYPES {
        let policy = Policy::new(s.tenant, &[actions::SERVICE_READ], &[]);
        let root = subject(Uuid::new_v4(), subject_type);
        let read = s.read(&policy);
        assert_eq!(
            read.declaration(&root, s.tenant, &meter("cloudlets", 1))
                .await
                .unwrap(),
            expected,
            "{subject_type}"
        );
        assert_eq!(
            read.declaration(&root, s.tenant, &meter("cloudlets", 9))
                .await
                .unwrap(),
            None,
            "{subject_type}"
        );
        assert_eq!(
            policy.asked(),
            vec![service_read_in(s.tenant); 2],
            "{subject_type}"
        );
    }
}

/// The decision point materializes a `RootOnly` scope at the tenant of the matching assignment: a
/// role assigned at the platform root answers `In([root])`, which does not hold the seller, so the
/// read is 403. A role that names only `sku:read` does not reach the service read: 403 too.
#[tokio::test]
async fn a_service_read_without_the_grant_at_the_seller_is_refused() {
    let s = Seller::new().await;
    let root = Uuid::new_v4();
    let principal = subject(root, SERVICE_SUBJECT_TYPES[0]);
    for policy in [
        Policy::new(root, &[actions::SERVICE_READ], &[]),
        Policy::new(s.tenant, &[actions::READ], &[]),
    ] {
        let error = s
            .read(&policy)
            .declaration(&principal, s.tenant, &meter("cloudlets", 1))
            .await
            .unwrap_err();
        assert_eq!(error.status_code(), 403, "{error:?}");
        assert_eq!(
            error.resource_type(),
            Some(labels::DERIVED_USAGE_TYPE),
            "{error:?}"
        );
        assert_eq!(policy.asked(), vec![service_read_in(s.tenant)]);
    }
}

/// A caller of another tenant that is not a platform service subject (a user, another gear's
/// system subject) is refused before the PDP is asked, and so is a nil subject, subject tenant or
/// named tenant. A service subject of the seller's own tenant asks `sku:read` there, not
/// `service_read`, so a role that names only `service_read` does not reach it.
#[tokio::test]
async fn other_callers_are_refused_before_the_pdp_or_keep_sku_read() {
    let s = Seller::new().await;
    let policy = Policy::new(s.tenant, &[actions::SERVICE_READ], &[s.tenant]);
    let read = s.read(&policy);
    let other = Uuid::new_v4();
    let nil_subject = SecurityContext::builder()
        .subject_id(Uuid::nil())
        .subject_tenant_id(other)
        .subject_type(SERVICE_SUBJECT_TYPES[0])
        .build()
        .unwrap();
    let callers = [
        (subject(other, USER), s.tenant),
        (subject(other, "bss-rating.system"), s.tenant),
        (subject(Uuid::nil(), SERVICE_SUBJECT_TYPES[0]), s.tenant),
        (nil_subject, s.tenant),
        (subject(other, SERVICE_SUBJECT_TYPES[0]), Uuid::nil()),
    ];
    for (caller, tenant) in callers {
        let error = read
            .declaration(&caller, tenant, &meter("cloudlets", 1))
            .await
            .unwrap_err();
        assert_eq!(error.status_code(), 403, "{caller:?} {tenant}");
    }
    assert_eq!(policy.asked(), Vec::<Asked>::new(), "no PDP call");

    let own_service = subject(s.tenant, SERVICE_SUBJECT_TYPES[1]);
    let error = read
        .declaration(&own_service, s.tenant, &meter("cloudlets", 1))
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 403, "{error:?}");
    assert_eq!(policy.asked(), vec![own_read()]);
}

/// The named tenant is the read's key, beside `tenant_only()` of the decided scope: a caller whose
/// own grant spans its tenant and another never reads the other's declaration, and a service
/// subject reads the named tenant's version where both tenants hold the code.
#[tokio::test]
async fn the_named_tenant_is_pinned() {
    let s = Seller::new().await;
    let other = Uuid::new_v4();
    seed(
        &s.dsn,
        other,
        "cloudlets",
        &[(cloudlet("other\u{b7}hour"), stored_digest('c'))],
    )
    .await;
    seed(
        &s.dsn,
        other,
        "elsewhere",
        &[(cloudlet("other\u{b7}hour"), stored_digest('c'))],
    )
    .await;
    let caller = subject(s.tenant, USER);
    let policy = Policy::new(s.tenant, &[], &[s.tenant, other]);
    let read = s.read(&policy);
    assert_eq!(
        read.declaration(&caller, s.tenant, &meter("elsewhere", 1))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        read.declaration(&caller, s.tenant, &meter("cloudlets", 1))
            .await
            .unwrap()
            .unwrap()
            .digest,
        [0xaa; 32]
    );

    let policy = Policy::new(other, &[actions::SERVICE_READ], &[]);
    let root = subject(Uuid::new_v4(), SERVICE_SUBJECT_TYPES[0]);
    assert_eq!(
        s.read(&policy)
            .declaration(&root, other, &meter("cloudlets", 1))
            .await
            .unwrap(),
        Some(version("cloudlets", 1, &cloudlet("other\u{b7}hour"), 'c'))
    );
}

/// A stored declaration that does not read is a data-loss 500 whose body does not name it (the
/// stored digest's shape is the schema's CHECK); a store that cannot answer is 503, and so is a PDP
/// that cannot be reached.
#[tokio::test]
async fn a_corrupt_row_is_500_and_an_unavailable_store_or_pdp_503() {
    let s = Seller::new().await;
    seed(
        &s.dsn,
        s.tenant,
        "corrupt",
        &[(json!({"output_unit": 7}), stored_digest('d'))],
    )
    .await;
    let (caller, policy) = s.own();
    let read = s.read(&policy);
    let error = read
        .declaration(&caller, s.tenant, &meter("corrupt", 1))
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 500, "{error:?}");
    let body =
        serde_json::to_string(&toolkit::api::canonical_prelude::Problem::from(error)).unwrap();
    assert!(
        body.contains("a stored derived meter row does not read"),
        "{body}"
    );
    assert!(!body.contains("output_unit"), "{body}");
    let unreachable = ProductsDerivedUsageTypeRead::new(
        s.state.clone(),
        Arc::new(PolicyEnforcer::new(Arc::new(Unreachable))),
    )
    .declaration(&caller, s.tenant, &meter("cloudlets", 1))
    .await
    .unwrap_err();
    assert_eq!(unreachable.status_code(), 503, "{unreachable:?}");
    drop_table(&s.dsn, "products_derived_usage_type_version").await;
    let error = read
        .declaration(&caller, s.tenant, &meter("cloudlets", 1))
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 503, "{error:?}");
}

/// After the gear's own init the hub's `dyn DerivedUsageTypeReadV1` is this read over the gear's
/// database; before the init nothing answers.
#[tokio::test]
async fn the_hubs_declaration_read_is_products_after_the_gears_init() {
    use toolkit::Gear;
    use toolkit::contracts::DatabaseCapability;
    struct NoConfig;
    impl toolkit::config::ConfigProvider for NoConfig {
        fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
            None
        }
    }
    let gear = crate::gear::BssProductsGear::default();
    let dsn = TestDsn::new("products-declaration-init-");
    let db = toolkit_db::connect_db(
        &dsn,
        toolkit_db::ConnectOpts {
            max_conns: Some(4),
            min_conns: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    toolkit_db::migration_runner::run_migrations_for_testing(&db, gear.migrations())
        .await
        .unwrap();
    let tenant = Uuid::new_v4();
    let hub = Arc::new(toolkit::ClientHub::new());
    hub.register::<dyn AuthZResolverApi>(Policy::new(tenant, &[], &[tenant]));
    assert!(hub.get::<dyn DerivedUsageTypeReadV1>().is_err());
    let ctx = toolkit::GearCtx::new(
        "bss-products",
        Uuid::new_v4(),
        Arc::new(NoConfig),
        hub.clone(),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db(toolkit_db::DBProvider::new(db))
    // The manifest the runtime would have published, and admitted, before `init`.
    .with_gts_publication_manifest_for_test(Arc::new(
        toolkit::gts_publication::GtsPublicationCapability::descriptor(&gear)
            .build_gts_manifest(&NoConfig)
            .unwrap(),
    ));
    gear.init(&ctx).await.unwrap();
    seed(
        &dsn,
        tenant,
        "cloudlets",
        &[(cloudlet("cloudlet\u{b7}hour"), stored_digest('a'))],
    )
    .await;
    let read = hub.get::<dyn DerivedUsageTypeReadV1>().unwrap();
    assert_eq!(
        read.declaration(&subject(tenant, USER), tenant, &meter("cloudlets", 1))
            .await
            .unwrap(),
        Some(version(
            "cloudlets",
            1,
            &cloudlet("cloudlet\u{b7}hour"),
            'a'
        ))
    );
}
