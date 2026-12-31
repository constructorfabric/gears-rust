//! Manual REST route for the consumer's charge-proxy endpoint.
//!
//! Mirrors the hand-written `OperationBuilder` pattern used in the provider
//! crate (`api-contracts/src/api/rest/routes.rs`). The handler resolves the
//! consumed `PaymentApi` (via [`ChargeProxyService`]) and forwards the charge.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::{Extension, Json, Router};
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{CredentialHeader, OperationBuilder};
use toolkit_security::SecurityContext;

use api_contracts_sdk::models::{ChargeRequest, ChargeResponse};

use crate::domain::ChargeProxyService;

const API_TAG: &str = "API Contracts \u{2014} Consumer";

/// Register the consumer's routes on the given router.
///
/// `POST /api-contracts-consumer/v1/charge` forwards to the consumed
/// `PaymentApi` and is **exposed**: the edge publishes it. The domain service is
/// layered by value into the handler closure (per request it resolves
/// `Arc<dyn PaymentApi>` from the hub). It also accepts its credential from `x-api-key`,
/// which the edge learns from the published document.
///
/// `GET /api-contracts-consumer/v1/status` is **internal** (the default): it
/// round-trips a value through the cluster cache and is reachable only on this
/// gear's own listener -- a mixed surface on one gear, which is what the edge's
/// publication is tested against.
#[allow(clippy::needless_pass_by_value)]
pub fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    service: Arc<ChargeProxyService>,
) -> Router {
    let router = OperationBuilder::post("/api-contracts-consumer/v1/charge")
        .operation_id("api_contracts_consumer.charge")
        .summary("Charge via the consumed PaymentApi")
        .description(
            "Forwards a charge to the `PaymentApi` contract resolved from the \
             ClientHub. The backing provider may be in-process (local-wins) or a \
             remote REST service; the consumer code is identical either way.",
        )
        .tag(API_TAG)
        .authenticated_accepting(CredentialHeader::XApiKey)
        .exposed()
        .no_license_required()
        .json_request::<ChargeRequest>(openapi, "")
        .handler({
            let service = Arc::clone(&service);
            move |Extension(ctx): Extension<SecurityContext>, Json(req): Json<ChargeRequest>| {
                let service = Arc::clone(&service);
                async move { service.place_charge(ctx, req).await.map(Json) }
            }
        })
        .json_response_with_schema::<ChargeResponse>(openapi, StatusCode::OK, "")
        .standard_errors(openapi)
        .register(router, openapi);

    #[cfg(feature = "oop_remote_authn")]
    let router = whoami(router, openapi);

    OperationBuilder::get("/api-contracts-consumer/v1/status")
        .operation_id("api_contracts_consumer.status")
        .summary("Round-trip a value through the cluster cache")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .handler(move |Extension(ctx): Extension<SecurityContext>| {
            let service = Arc::clone(&service);
            async move {
                let version = service.cluster_round_trip(ctx.subject_tenant_id()).await?;
                Ok::<_, toolkit_canonical_errors::CanonicalError>(Json(
                    serde_json::json!({"cluster": "ok", "version": version}),
                ))
            }
        })
        .json_response(StatusCode::OK, "cluster round trip")
        .standard_errors(openapi)
        .register(router, openapi)
}

/// `GET /api-contracts-consumer/v1/whoami` (feature `oop_remote_authn`, exposed): the
/// subject and tenant of this worker's own `SecurityContext`, with no downstream call,
/// so a test sees what the worker's authenticator decided.
#[cfg(feature = "oop_remote_authn")]
fn whoami(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::get("/api-contracts-consumer/v1/whoami")
        .operation_id("api_contracts_consumer.whoami")
        .summary("The authenticated subject and tenant")
        .tag(API_TAG)
        .authenticated()
        .exposed()
        .no_license_required()
        .handler(|Extension(ctx): Extension<SecurityContext>| async move {
            Ok::<_, toolkit_canonical_errors::CanonicalError>(Json(serde_json::json!({
                "subject_id": ctx.subject_id(),
                "subject_tenant_id": ctx.subject_tenant_id(),
            })))
        })
        .json_response(StatusCode::OK, "the authenticated subject and tenant")
        .standard_errors(openapi)
        .register(router, openapi)
}
