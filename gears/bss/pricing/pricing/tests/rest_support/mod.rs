//! Pricing-only boot harness. Platform clients are doubles; no products is registered.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use async_trait::async_trait;
use axum::Router;
use bss_pricing::module::BssPricingGear;
use std::sync::Arc;
use toolkit::api::OpenApiRegistryImpl;
use toolkit::contracts::RestApiCapability;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability as _};
use toolkit::{Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

#[path = "../common/mod.rs"]
pub mod common;

struct Config(serde_json::Value);
impl toolkit::config::ConfigProvider for Config {
    fn get_gear_config(&self, name: &str) -> Option<&serde_json::Value> {
        (name == "bss-pricing").then_some(&self.0)
    }
}

struct DenyingResolver;
#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for DenyingResolver {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, CanonicalError> {
        Err(CanonicalError::service_unavailable().create())
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// A PDP that grants every request, scoped to the owner tenant `tenant`.
pub struct AllowingResolver {
    pub tenant: Uuid,
}
#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for AllowingResolver {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, CanonicalError> {
        use authz_resolver_sdk::{
            Constraint, EvaluationResponse, EvaluationResponseContext, InPredicate, Predicate,
        };
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        toolkit_security::pep_properties::OWNER_TENANT_ID,
                        vec![self.tenant],
                    ))],
                }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// An initialized pricing gear and its real configuration/database context.
pub struct Harness {
    pub gear: BssPricingGear,
    pub ctx: GearCtx,
    /// The manifest the runtime published, and admitted, before `init`.
    pub manifest: Arc<GtsManifest>,
}

impl Harness {
    /// Initialize pricing with platform clients only.
    ///
    /// # Errors
    /// Propagates migration and initialization failures.
    pub async fn new() -> anyhow::Result<Self> {
        Self::with_config(serde_json::json!({})).await
    }

    /// Boot with explicit deployment policy.
    /// # Errors
    /// Invalid policy or runtime initialization failure.
    pub async fn with_config(config: serde_json::Value) -> anyhow::Result<Self> {
        Self::with_dependencies(config, true).await
    }

    /// Boot with an optional PDP to test missing-dependency failures.
    /// # Errors
    /// Missing PDP, invalid config or runtime initialization failure.
    pub async fn with_dependencies(
        config: serde_json::Value,
        with_pdp: bool,
    ) -> anyhow::Result<Self> {
        let pdp: Option<Arc<dyn authz_resolver_sdk::AuthZResolverApi>> =
            with_pdp.then(|| Arc::new(DenyingResolver) as _);
        Self::with_pdp(config, pdp).await
    }

    /// Boot with `pdp` as the gear's PDP, or none.
    /// # Errors
    /// Missing PDP, invalid config or runtime initialization failure.
    pub async fn with_pdp(
        config: serde_json::Value,
        pdp: Option<Arc<dyn authz_resolver_sdk::AuthZResolverApi>>,
    ) -> anyhow::Result<Self> {
        let db = common::migrated_db().await?;
        let hub = Arc::new(toolkit::ClientHub::new());
        if let Some(pdp) = pdp {
            hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(pdp);
        }
        let gear = BssPricingGear::default();
        let provider = Arc::new(Config(serde_json::json!({"config": config})));
        // The runtime admits the gear's publication before `init`; the harness
        // stands in for that with the manifest it would have published.
        let manifest = Arc::new(gear.descriptor().build_gts_manifest(provider.as_ref())?);
        bss_pricing::infra::tenant_settings::doubles::FakeSettingsReader::new().install(&hub);
        let ctx = GearCtx::new(
            "bss-pricing",
            Uuid::new_v4(),
            provider,
            hub,
            tokio_util::sync::CancellationToken::new(),
        )
        .with_db(db)
        .with_gts_publication_manifest_for_test(Arc::clone(&manifest));
        gear.init(&ctx).await?;
        Ok(Self {
            gear,
            ctx,
            manifest,
        })
    }

    /// Run `init` with the database, a PDP and `config`, but no admitted
    /// manifest: the state the runtime never hands a gear whose publication
    /// was not admitted. Returns the outcome and the hub `init` would publish to.
    ///
    /// # Errors
    /// Migration failure; `init`'s own failure is the returned outcome.
    pub async fn init_without_manifest(
        config: serde_json::Value,
    ) -> anyhow::Result<(anyhow::Result<()>, Arc<toolkit::ClientHub>)> {
        let db = common::migrated_db().await?;
        let hub = Arc::new(toolkit::ClientHub::new());
        hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(DenyingResolver));
        let ctx = GearCtx::new(
            "bss-pricing",
            Uuid::new_v4(),
            Arc::new(Config(serde_json::json!({"config": config}))),
            Arc::clone(&hub),
            tokio_util::sync::CancellationToken::new(),
        )
        .with_db(db);
        Ok((BssPricingGear::default().init(&ctx).await, hub))
    }

    /// Register through the actual gear capability, preserving the host router.
    ///
    /// # Errors
    /// Propagates router registration failures.
    /// # Panics
    /// Fails if the runtime route inventory differs from the exact census.
    pub fn router(&self, host: Router) -> anyhow::Result<(Router, OpenApiRegistryImpl)> {
        let registry = OpenApiRegistryImpl::new();
        let router = self.gear.register_rest(&self.ctx, host, &registry)?;
        let registered: std::collections::BTreeSet<_> = registry
            .operation_specs
            .iter()
            .map(|e| {
                let (m, p) = e.key().split_once(':').unwrap();
                (m.to_owned(), p.to_owned())
            })
            .collect();
        let expected: std::collections::BTreeSet<_> = [
            ("POST", "/bss-pricing/v1/price-books"),
            ("POST", "/bss-pricing/v1/price-books/{id}/entries"),
            ("GET", "/bss-pricing/v1/price-book-entries/{id}"),
            ("PATCH", "/bss-pricing/v1/price-book-entries/{id}"),
            ("DELETE", "/bss-pricing/v1/price-book-entries/{id}"),
            ("GET", "/bss-pricing/v1/reference-ops"),
            ("GET", "/bss-pricing/v1/price-books"),
            ("GET", "/bss-pricing/v1/price-books/{id}"),
            ("PATCH", "/bss-pricing/v1/price-books/{id}"),
            ("DELETE", "/bss-pricing/v1/price-books/{id}"),
            ("POST", "/bss-pricing/v1/price-books/{id}/archive"),
            ("POST", "/bss-pricing/v1/price-books/{id}/unarchive"),
            ("GET", "/bss-pricing/v1/price-books/{id}/entries"),
            ("GET", "/bss-pricing/v1/price-books/{id}/export"),
            ("GET", "/bss-pricing/v1/settings"),
            ("PUT", "/bss-pricing/v1/settings"),
            ("GET", "/bss-pricing/v1/currencies"),
            ("GET", "/bss-pricing/v1/dimension-keys"),
            ("PUT", "/bss-pricing/v1/dimension-keys"),
            ("POST", "/bss-pricing/v1/price-book-entries/{id}/prices"),
            ("PATCH", "/bss-pricing/v1/prices/{id}"),
            ("DELETE", "/bss-pricing/v1/prices/{id}"),
            ("POST", "/bss-pricing/v1/prices/{id}/cancel"),
            ("POST", "/bss-pricing/v1/prices/{id}/end"),
            ("POST", "/bss-pricing/v1/prices/{id}/submit"),
            ("GET", "/bss-pricing/v1/price-books/{id}/publish-changes"),
            ("POST", "/bss-pricing/v1/price-books/{id}/publish-changes"),
            ("GET", "/bss-pricing/v1/approval-units"),
            ("GET", "/bss-pricing/v1/approval-units/counts"),
            ("GET", "/bss-pricing/v1/approval-units/{id}"),
            ("POST", "/bss-pricing/v1/approval-units/{id}/approve"),
            ("POST", "/bss-pricing/v1/approval-units/{id}/reject"),
            ("POST", "/bss-pricing/v1/approval-units/{id}/withdraw"),
            ("GET", "/bss-pricing/v1/approval-policy"),
            ("PUT", "/bss-pricing/v1/approval-policy"),
            ("POST", "/bss-pricing/v1/plans"),
            ("GET", "/bss-pricing/v1/plans"),
            ("GET", "/bss-pricing/v1/plans/counts"),
            ("GET", "/bss-pricing/v1/plans/{id}"),
            ("PATCH", "/bss-pricing/v1/plans/{id}"),
            ("POST", "/bss-pricing/v1/plans/{id}/revisions"),
            ("GET", "/bss-pricing/v1/plan-revisions/{id}"),
            ("PATCH", "/bss-pricing/v1/plan-revisions/{id}"),
            ("DELETE", "/bss-pricing/v1/plan-revisions/{id}"),
            ("POST", "/bss-pricing/v1/plan-revisions/{id}/items"),
            ("PATCH", "/bss-pricing/v1/plan-items/{id}"),
            ("DELETE", "/bss-pricing/v1/plan-items/{id}"),
            ("GET", "/bss-pricing/v1/plan-revisions/checks"),
            ("GET", "/bss-pricing/v1/plan-revisions/{id}/checks"),
            ("POST", "/bss-pricing/v1/plan-revisions/{id}/submit"),
            ("POST", "/bss-pricing/v1/plans/{id}/clone"),
            ("GET", "/bss-pricing/v1/resolve"),
            ("GET", "/bss-pricing/v1/prices/{id}"),
            ("GET", "/bss-pricing/v1/price-book-entries"),
            ("GET", "/bss-pricing/v1/plan-items/{id}"),
            ("DELETE", "/bss-pricing/v1/approval-policy/{kind}"),
            ("PATCH", "/bss-pricing/v1/dimension-keys"),
            ("GET", "/bss-pricing/v1/price-book-entries/{id}/prices"),
            ("POST", "/bss-pricing/v1/plan-revisions/{id}/unschedule"),
            ("GET", "/bss-pricing/v1/plan-revisions/{id}/reservations"),
            ("GET", "/bss-pricing/v1/approval-policy/{kind}/effective"),
        ]
        .into_iter()
        .map(|(m, p)| (m.to_owned(), p.to_owned()))
        .collect();
        assert_eq!(registered, expected);
        Ok((router, registry))
    }
}

// Run-3 route contract: method | path | resource:action | If-Match | Idempotency-Key
// POST /price-books price_book:author false true
// GET /price-books price_book:read false false
// GET /price-books/{id} price_book:read false false
// PATCH /price-books/{id} price_book:author true false
// GET /price-books/{id}/entries price_book_entry:read false false
// GET /price-books/{id}/export price_book:read false false
// GET /settings config:read false false
// PUT /settings config:settings true false
// GET /currencies authenticated false false (D-537: no permission, no PDP call)
// GET /dimension-keys config:read false false
// PUT /dimension-keys config:settings true false

// POST /price-books/{id}/entries price_book_entry:author false true
// GET /price-book-entries/{id} price_book_entry:read false false
// PATCH /price-book-entries/{id} price_book_entry:author true false
// DELETE /price-book-entries/{id} price_book_entry:author false false

// GET /reference-ops config:settings false false

// Run-4 prices: method | path | resource:action | If-Match | Idempotency-Key
// POST /price-book-entries/{id}/prices price:author false true
// PATCH /prices/{id} price:author true false
// DELETE /prices/{id} price:author true false
// POST /prices/{id}/cancel price:author false true
// POST /prices/{id}/end price:author false true

// Run-4 approvals: method | path | resource:action | If-Match | Idempotency-Key
// POST /prices/{id}/submit price:submit false true
// GET /price-books/{id}/publish-changes price_book:read false false
// POST /price-books/{id}/publish-changes price_book:submit false true
// GET /approval-units approval_unit:read false false
// GET /approval-units/counts approval_unit:read false false (D-470)
// GET /approval-units/{id} approval_unit:read false false
// POST /approval-units/{id}/approve approval_unit:approve false true
// POST /approval-units/{id}/reject approval_unit:approve false true
// POST /approval-units/{id}/withdraw approval_unit:submit false true
// GET /approval-policy config:read false false
// PUT /approval-policy config:settings true false

// Run 3.3 plans: method | path | resource:action | If-Match | Idempotency-Key
// POST /plans plan:author (then price_book:read, D-456) false true
// GET /plans plan:read false false
// GET /plans/counts plan:read false false (D-485)
// GET /plans/{id} plan:read false false
// PATCH /plans/{id} plan:author true false
// POST /plans/{id}/revisions plan:author false true
// GET /plan-revisions/{id} plan:read (then price_book:read for the sale-date price, D-480) false false
// PATCH /plan-revisions/{id} plan:author (then price_book:read when it names a book, D-456) true false
// DELETE /plan-revisions/{id} plan:author false false

// Run 3.3 items and checks: method | path | resource:action | If-Match | Idempotency-Key
// POST /plan-revisions/{id}/items plan:author false true
// PATCH /plan-items/{id} plan:author true false
// DELETE /plan-items/{id} plan:author false false
// GET /plan-revisions/checks plan:read false false
// GET /plan-revisions/{id}/checks plan:read false false

// Run 3.4 plan approvals: method | path | resource:action | If-Match | Idempotency-Key
// POST /plan-revisions/{id}/submit plan:submit false true
// POST /plans/{id}/clone plan:author (then price_book:read, D-456) false true

// Run 4.3 read contract: method | path | resource:action | If-Match | Idempotency-Key
// GET /resolve plan:read false false
// GET /prices/{id} price:read false false

// Run 8.2 (D-452): method | path | resource:action | If-Match | Idempotency-Key
// POST /plan-revisions/{id}/unschedule plan:submit false true

// Run 9.6 (D-480, D-481): method | path | resource:action | If-Match | Idempotency-Key
// GET /plan-revisions/{id}/reservations plan:read false false
// GET /approval-policy/{kind}/effective price_book_entry:read for prices, plan:read for plan_revision false false
