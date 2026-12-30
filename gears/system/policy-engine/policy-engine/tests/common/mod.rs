//! Gear fixtures using the canonical Types Registry SDK mock, a single-tenant
//! hierarchy, allow-all `AuthZ` and migrated in-memory SQLite storage.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use policy_engine::PolicyEngine;
use serde_json::{Value, json};
use tenant_resolver_sdk::testing::MockTenantResolver;
use tenant_resolver_sdk::{PlatformTenantResolverApi, TenantId, TenantInfo, TenantStatus};
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::contracts::DatabaseCapability;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::migration_runner::run_migrations_for_gear;
use toolkit_db::{ConnectOpts, Db, DbError, connect_db, legacy::DBProvider};
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

pub const GEAR: &str = "policy-engine";
pub const WIDGET: &str = "gts.cf.core.test.widget.v1~";
pub const TENANT: Uuid = Uuid::from_u128(0xA1);
pub const SUBJECT: Uuid = Uuid::from_u128(0x51);

/// A caller in [`TENANT`].
pub fn tenant_user() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(SUBJECT)
        .subject_tenant_id(TENANT)
        .build()
        .unwrap()
}

pub struct MockConfigProvider {
    gears: HashMap<String, Value>,
}

impl MockConfigProvider {
    pub fn new(config: &Value) -> Self {
        let mut gears = HashMap::new();
        gears.insert(GEAR.to_owned(), json!({ "config": config.clone() }));
        Self { gears }
    }
}

impl ConfigProvider for MockConfigProvider {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.gears.get(gear_name)
    }
}

/// SDK registry mock seeded with the platform declarations and test resource.
pub fn registry() -> Arc<MockTypesRegistry> {
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed_inventory();
    registry.seed(
        WIDGET,
        json!({
            "$id": format!("gts://{WIDGET}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
        }),
    );
    registry
}

/// Only [`TENANT`] exists. It reaches itself and has no ancestors.
pub fn tenant_resolver() -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(vec![TenantInfo::new(
        TenantId(TENANT),
        "tenant",
        TenantStatus::Active,
    )]))
}

/// A decision point that grants every request, constrained requests over
/// the caller's own tenant.
pub struct AllowAllAuthz;

#[async_trait]
impl AuthZResolverApi for AllowAllAuthz {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        // A constrained request (a management write or listing) is granted
        // over the caller's own tenant, as a real PDP scopes it.
        let constraints = if request.context.require_constraints {
            let tenant = request
                .subject
                .properties
                .get("tenant_id")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .expect("subject tenant");
            vec![Constraint {
                predicates: vec![Predicate::In(InPredicate::new(
                    pep_properties::OWNER_TENANT_ID,
                    [tenant],
                ))],
            }]
        } else {
            Vec::new()
        };
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints,
                ..Default::default()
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

/// The evaluation budget every smoke test decides under unless its config
/// sets one: the gear's 5 ms default is a production bound a loaded runner or
/// a debug build can exceed, turning an expected decision into a timeout.
pub const TEST_EVALUATION_TIMEOUT: &str = "1s";

/// A `GearCtx` for the gear over a fresh hub holding the fakes above and a
/// migrated in-memory `SQLite` database.
pub async fn gear_ctx(config: &Value) -> (GearCtx, Arc<ClientHub>) {
    let hub = Arc::new(ClientHub::new());
    registry().install(&hub);
    let ctx = gear_ctx_over(config, Arc::clone(&hub)).await;
    (ctx, hub)
}

/// A `GearCtx` for the gear over `hub`, which holds a types-registry client,
/// adding the tenant-resolver and authz fakes above and a migrated in-memory
/// `SQLite` database.
pub async fn gear_ctx_over(config: &Value, hub: Arc<ClientHub>) -> GearCtx {
    let mut config = config.clone();
    if let Some(gear) = config.as_object_mut() {
        gear.entry("evaluation_timeout")
            .or_insert_with(|| json!(TEST_EVALUATION_TIMEOUT));
    }
    let db: Db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(1),
            min_conns: Some(1),
            ..Default::default()
        },
    )
    .await
    .expect("db connect");
    run_migrations_for_gear(&db, GEAR, PolicyEngine::default().migrations())
        .await
        .expect("migrate");
    let dbp: DBProvider<DbError> = DBProvider::new(db);

    hub.for_gear(GEAR)
        .install_binding::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>("tenant-resolver")
        .expect("tenant resolver binding");
    hub.for_gear("tenant-resolver")
        .register::<dyn PlatformTenantResolverApi>(tenant_resolver());
    hub.register::<dyn AuthZResolverApi>(Arc::new(AllowAllAuthz));

    let provider = Arc::new(MockConfigProvider::new(&config));
    let manifest = PolicyEngine::default()
        .descriptor()
        .build_gts_manifest(provider.as_ref())
        .expect("valid publication manifest");
    GearCtx::new(
        GEAR,
        Uuid::new_v4(),
        provider,
        hub,
        CancellationToken::new(),
    )
    .with_db(dbp)
    .with_gts_publication_manifest_for_test(Arc::new(manifest))
}
