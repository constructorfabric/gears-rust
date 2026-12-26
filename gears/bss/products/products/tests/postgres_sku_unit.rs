//! P-D-286 on `PostgreSQL`: a recurring or one-time SKU serves the unit it stores, through the doors
//! and the in-process registry of a booted gear, and its head and newest version store the same one.
//! The twin on `SQLite` is `src/api/rest/sku_unit_tests.rs`.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod pg_support;

use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use axum::{Router, body::Body, http::Request};
use bss_products::gear::BssProductsGear;
use pg_support::Pg;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde_json::{Value, json};
use std::sync::Arc;
use toolkit::api::{OpenApiRegistryImpl, canonical_prelude::CanonicalError};
use toolkit::contracts::{DatabaseCapability, RestApiCapability};
use toolkit::{Gear, GearCtx};
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use tower::ServiceExt;
use uuid::Uuid;

/// Every subject of the tenant holds every grant: a flat `In` over the owner tenant.
struct Tenant(Uuid);
#[async_trait]
impl AuthZResolverApi for Tenant {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        _: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        vec![self.0],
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

struct NoConfig;
impl toolkit::config::ConfigProvider for NoConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        None
    }
}

/// A booted Products gear on its own Postgres database.
struct Products {
    pg: Pg,
    app: Router,
    hub: Arc<toolkit::ClientHub>,
    ctx: SecurityContext,
    tenant: Uuid,
    _gear: BssProductsGear,
}

impl Products {
    /// The gear, with its approval policy at quorum 0: a submit and a change apply at once.
    async fn boot() -> Self {
        let tenant = Uuid::new_v4();
        let gear = BssProductsGear::default();
        let pg = Pg::empty().await;
        let db = pg.db().await;
        toolkit_db::migration_runner::run_migrations_for_testing(&db, gear.migrations())
            .await
            .unwrap();
        let hub = Arc::new(toolkit::ClientHub::new());
        hub.register::<dyn AuthZResolverApi>(Arc::new(Tenant(tenant)));
        let ctx = GearCtx::new(
            "bss-products",
            Uuid::new_v4(),
            Arc::new(NoConfig),
            hub.clone(),
            tokio_util::sync::CancellationToken::new(),
        )
        .with_db(toolkit_db::legacy::DBProvider::new(db))
        .with_gts_publication_manifest_for_test(Arc::new(
            toolkit::gts_publication::GtsPublicationCapability::descriptor(&gear)
                .build_gts_manifest(&NoConfig)
                .unwrap(),
        ));
        gear.init(&ctx).await.unwrap();
        let app = gear
            .register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
            .unwrap();
        let this = Self {
            pg,
            app,
            hub,
            ctx: SecurityContext::builder()
                .subject_id(Uuid::now_v7())
                .subject_tenant_id(tenant)
                .subject_type("gts.cf.core.security.subject_user.v1~")
                .token_scopes(vec!["*".to_owned()])
                .build()
                .unwrap(),
            tenant,
            _gear: gear,
        };
        let (status, _, tag) = this.send("GET", "/approval-policy", None, None).await;
        assert_eq!(status, 200);
        let (status, body, _) = this
            .send(
                "PUT",
                "/approval-policy",
                Some(json!({"quorum": 0})),
                tag.as_deref(),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        this
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        if_match: Option<&str>,
    ) -> (u16, Value, Option<String>) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/bss-products/v1{path}"))
            .extension(self.ctx.clone())
            .header("content-type", "application/json")
            .header("idempotency-key", Uuid::new_v4().to_string());
        if let Some(tag) = if_match {
            request = request.header("if-match", tag);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let tag = response
            .headers()
            .get("etag")
            .map(|t| t.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            tag,
        )
    }

    async fn read(&self, path: &str) -> Value {
        let (status, body, _) = self.send("GET", path, None, None).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// A published SKU of `kind` with `unit`; its id.
    async fn published(&self, code: &str, kind: &str, unit: Value) -> Uuid {
        let (status, sku, _) = self
            .send(
                "POST",
                "/skus",
                Some(json!({"code": code, "name": code, "type": kind, "unit": unit})),
                None,
            )
            .await;
        assert_eq!(status, 201, "{sku}");
        let id = sku["id"].as_str().unwrap().parse().unwrap();
        let (status, body, _) = self
            .send("POST", &format!("/skus/{id}/submit"), Some(json!({})), None)
            .await;
        assert_eq!((status, &body["applied"]), (200, &json!(true)), "{body}");
        id
    }

    async fn change(&self, id: Uuid, body: Value) -> (u16, Value) {
        let (status, body, _) = self
            .send("POST", &format!("/skus/{id}/changes"), Some(body), None)
            .await;
        (status, body)
    }

    /// The unit the head's row stores and the unit its newest version's snapshot stores.
    async fn stored_units(&self, id: Uuid) -> (Option<String>, Option<String>) {
        let raw = self.pg.raw().await;
        let row = raw
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                format!(
                    "SELECT s.unit AS head, (SELECT v.content::jsonb ->> 'unit' \
                       FROM bss.products_sku_version v WHERE v.sku_id = s.id \
                      ORDER BY v.effective_from DESC, v.published_version DESC LIMIT 1) AS version \
                     FROM bss.products_sku s WHERE s.id = '{id}'"
                ),
            ))
            .await
            .unwrap()
            .unwrap();
        let units = (
            row.try_get("", "head").unwrap(),
            row.try_get("", "version").unwrap(),
        );
        raw.close().await.unwrap();
        units
    }
}

/// What [`Products::stored_units`] reads when the head and the version hold the same unit.
fn both(unit: Option<&str>) -> (Option<String>, Option<String>) {
    (unit.map(str::to_owned), unit.map(str::to_owned))
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers)"]
async fn every_read_serves_the_unit_and_the_rows_agree_on_postgres() {
    let p = Products::boot().await;
    let today = time::OffsetDateTime::now_utc().date();
    for kind in ["recurring", "one_time"] {
        let id = p.published(kind, kind, json!("seat")).await;
        assert_eq!(p.read(&format!("/skus/{id}")).await["sku"]["unit"], "seat");
        let listed = p
            .read(&format!("/skus?$filter=id%20eq%20{id}&q=seat"))
            .await;
        assert_eq!(listed["items"][0]["unit"], "seat", "{listed}");
        let versions = p.read(&format!("/skus/{id}/versions")).await;
        assert_eq!(versions[0]["content"]["unit"], "seat", "{versions}");
        let dated = p
            .read(&format!("/skus/{id}/versions/as-of?date={today}"))
            .await;
        assert_eq!(dated["content"]["unit"], "seat", "{dated}");
        // The three reads pricing makes in-process.
        let registry = bss_pricing::infra::reference_registry::resolve(&p.hub).unwrap();
        let head = registry.sku_for_write(&p.ctx, p.tenant, id).await.unwrap();
        assert_eq!(head.unit.as_deref(), Some("seat"), "{kind}");
        let heads = registry
            .skus_for_write(&p.ctx, p.tenant, &[id])
            .await
            .unwrap();
        assert_eq!(heads[0].unit.as_deref(), Some("seat"), "{kind}");
        let version = registry
            .sku_version_as_of(&p.ctx, p.tenant, id, today)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version.content.unit.as_deref(), Some("seat"), "{kind}");

        assert_eq!(p.stored_units(id).await, both(Some("seat")), "{kind}");
        let (status, b) = p.change(id, json!({"gl_code": "4000"})).await;
        assert_eq!(status, 200, "{b}");
        assert_eq!(
            p.stored_units(id).await,
            both(Some("seat")),
            "{kind}: a change that does not name the unit keeps it"
        );
    }
}

#[tokio::test]
#[ignore = "requires Docker (testcontainers)"]
async fn a_published_sku_takes_a_unit_and_then_keeps_it_on_postgres() {
    let p = Products::boot().await;
    for (kind, other) in [("recurring", "one_time"), ("one_time", "recurring")] {
        let id = p.published(kind, kind, Value::Null).await;
        assert_eq!(p.stored_units(id).await, both(None), "{kind}");
        let (status, b) = p.change(id, json!({"unit": "seat"})).await;
        assert_eq!(status, 200, "{b}");
        assert_eq!(b["sku"]["unit"], "seat", "{b}");
        assert_eq!(p.stored_units(id).await, both(Some("seat")), "{kind}");

        for body in [json!({"unit": "pack"}), json!({"unit": null})] {
            let (status, b) = p.change(id, body.clone()).await;
            assert_eq!(status, 400, "{body}: {b}");
            assert!(b.to_string().contains("SKU_UNIT_IMMUTABLE"), "{b}");
        }
        assert_eq!(p.stored_units(id).await, both(Some("seat")), "{kind}");

        let (status, b) = p.change(id, json!({"type": other})).await;
        assert_eq!(status, 200, "{b}");
        assert_eq!(p.stored_units(id).await, both(Some("seat")), "{other}");
        let (status, b) = p.change(id, json!({"type": "bundle"})).await;
        assert_eq!(status, 200, "{b}");
        assert_eq!(p.stored_units(id).await, both(None), "a bundle has none");
    }
}
