//! End-to-end test for `#[toolkit::rest_contract]` REST **server** codegen.
//!
//! The sibling `rest_client_codegen.rs` drives the generated client against
//! hand-written Axum handlers. This file does the opposite: it registers the
//! macro-generated routes and calls them through the generated client, so both
//! ends of a request are macro output and any disagreement between them shows
//! up as a wrong value rather than a compile error.
//!
//! The property under test is path-parameter binding. The client substitutes
//! placeholders *by name*, while axum fills a `Path<(T0, T1)>` tuple
//! *positionally* from the URL. When two path parameters share a type, a
//! declaration-order/template-order mismatch swaps their values silently — no
//! type error, no 400, just wrong data. The contract below declares its two
//! `String` path parameters in the reverse of the order they appear in the
//! route, which is the case that fails if the generated tuple is built in
//! declaration order.

#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use axum::Router;
use serde::{Deserialize, Serialize};
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_contract::{contract, rest_contract};
use toolkit_security::SecurityContext;

/// Config for a plaintext mock server. A FIPS build requires TLS by default
/// and installs no crypto provider, so opt in to plaintext and install one.
fn plaintext_config(base_url: impl Into<String>) -> ClientConfig {
    drop(toolkit_security::tls::configured_provider().install_default());
    ClientConfig::new(base_url).with_require_tls(false)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct PairResponse {
    /// Echo of the `{tenant_id}` segment as the server bound it.
    pub tenant: String,
    /// Echo of the `{order_id}` segment as the server bound it.
    pub order: String,
}

/// Every query shape that used to fail: a `Vec` (repeated keys), an omitted
/// `Option`, and a plain scalar inside the struct.
#[derive(
    Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, toolkit_contract::QueryParams,
)]
pub struct SearchQuery {
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct SearchResponse {
    /// Echo of the decoded query, so a client/server codec mismatch shows up as
    /// wrong data rather than a silent 400.
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub limit: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum PairError {
    #[error("transport error: {0}")]
    Transport(#[from] TransportError),
}

impl axum::response::IntoResponse for PairError {
    fn into_response(self) -> axum::response::Response {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            self.to_string(),
        )
            .into_response()
    }
}

mod _api_dto_markers {
    use super::{PairResponse, SearchResponse};
    use toolkit::api::api_dto::ResponseApiDto;

    impl ResponseApiDto for PairResponse {}
    impl ResponseApiDto for SearchResponse {}
}

#[contract(gear = "demo", version = "v1")]
pub trait PairApi: Send + Sync {
    #[idempotency(SafeRead)]
    async fn get_pair(
        &self,
        ctx: SecurityContext,
        order_id: String,
        tenant_id: String,
    ) -> Result<PairResponse, PairError>;

    #[idempotency(SafeRead)]
    async fn search(
        &self,
        ctx: SecurityContext,
        query: SearchQuery,
    ) -> Result<SearchResponse, PairError>;

    #[idempotency(SafeRead)]
    async fn probe(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;
}

#[rest_contract(base_path = "/api/pair/v1")]
pub trait PairApiRest: PairApi {
    // Declaration order is (order_id, tenant_id); template order is
    // (tenant_id, order_id). Deliberately mismatched — see the module docs.
    #[get("/tenants/{tenant_id}/orders/{order_id}")]
    async fn get_pair(
        &self,
        ctx: SecurityContext,
        order_id: String,
        tenant_id: String,
    ) -> Result<PairResponse, PairError>;

    #[get("/search")]
    async fn search(
        &self,
        ctx: SecurityContext,
        query: SearchQuery,
    ) -> Result<SearchResponse, PairError>;

    // Both axes at once, and deliberately in combination: a probe is reachable
    // from outside *and* needs no credential. The two are independent, so this
    // also pins that `.anonymous()` and `.exposed()` compose.
    #[get("/probe")]
    #[exposed]
    #[anonymous]
    async fn probe(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;
}

/// Echoes each path segment back under the name the handler bound it to, so a
/// swap is visible in the response body.
struct PairService;

#[async_trait::async_trait]
impl PairApi for PairService {
    async fn get_pair(
        &self,
        _ctx: SecurityContext,
        order_id: String,
        tenant_id: String,
    ) -> Result<PairResponse, PairError> {
        Ok(PairResponse {
            tenant: tenant_id,
            order: order_id,
        })
    }

    async fn search(
        &self,
        _ctx: SecurityContext,
        query: SearchQuery,
    ) -> Result<SearchResponse, PairError> {
        Ok(SearchResponse {
            tags: query.tags,
            status: query.status,
            limit: query.limit,
        })
    }

    async fn probe(&self, _ctx: SecurityContext) -> Result<PairResponse, PairError> {
        Ok(PairResponse {
            tenant: "probe".to_owned(),
            order: "probe".to_owned(),
        })
    }
}

/// A second contract whose trait-level default is `exposed`, so the default and
/// the per-method escape hatch can both be asserted.
#[contract(gear = "demo", version = "v1")]
pub trait EdgeApi: Send + Sync {
    #[idempotency(SafeRead)]
    async fn public_thing(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;

    #[idempotency(SafeRead)]
    async fn private_thing(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;

    #[idempotency(IdempotentWrite)]
    async fn drop_thing(&self, ctx: SecurityContext) -> Result<(), PairError>;
}

#[rest_contract(base_path = "/api/edge/v1", visibility = "exposed")]
pub trait EdgeApiRest: EdgeApi {
    // Inherits the trait default.
    #[get("/public")]
    async fn public_thing(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;

    // Opts back out. Without `#[internal]` there would be no way down from an
    // `exposed` default — which is why the per-method axis is a tri-state.
    #[get("/private")]
    #[internal]
    async fn private_thing(&self, ctx: SecurityContext) -> Result<PairResponse, PairError>;

    #[delete("/thing")]
    async fn drop_thing(&self, ctx: SecurityContext) -> Result<(), PairError>;
}

struct EdgeService;

#[async_trait::async_trait]
impl EdgeApi for EdgeService {
    async fn public_thing(&self, _ctx: SecurityContext) -> Result<PairResponse, PairError> {
        Ok(PairResponse {
            tenant: "pub".to_owned(),
            order: "pub".to_owned(),
        })
    }

    async fn private_thing(&self, _ctx: SecurityContext) -> Result<PairResponse, PairError> {
        Ok(PairResponse {
            tenant: "priv".to_owned(),
            order: "priv".to_owned(),
        })
    }

    async fn drop_thing(&self, _ctx: SecurityContext) -> Result<(), PairError> {
        Ok(())
    }
}

/// Leaves an empty `note` out of its own JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Label {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The published form of [`Label`]: `note` is always present.
#[derive(Serialize, utoipa::ToSchema)]
pub struct LabelDto {
    #[schema(required)]
    pub note: Option<String>,
}

impl toolkit::api::api_dto::ResponseApiDto for LabelDto {}

impl From<Label> for LabelDto {
    fn from(label: Label) -> Self {
        Self { note: label.note }
    }
}

#[contract(gear = "demo", version = "v1", rest(base_path = "/api/label/v1"))]
pub trait LabelApi: Send + Sync {
    #[idempotency(SafeRead)]
    #[get("/label")]
    #[rest(response_type = LabelDto)]
    async fn label(&self, ctx: SecurityContext) -> Result<Label, PairError>;
}

struct LabelService;

#[async_trait::async_trait]
impl LabelApi for LabelService {
    async fn label(&self, _ctx: SecurityContext) -> Result<Label, PairError> {
        Ok(Label { note: None })
    }
}

async fn start_generated_server() -> (String, serde_json::Value) {
    let svc: Arc<dyn PairApi> = Arc::new(PairService);

    // The gateway injects the SecurityContext in production; materialize an
    // anonymous one per request here, as the other integration tests do.
    let secctx_layer = axum::middleware::from_fn(
        |mut req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(SecurityContext::anonymous());
            next.run(req).await
        },
    );

    let edge: Arc<dyn EdgeApi> = Arc::new(EdgeService);

    let openapi = OpenApiRegistryImpl::new();
    let router = register_pair_api_rest_routes(Router::new(), &openapi, svc);
    let router = register_label_api_rest_routes(router, &openapi, Arc::new(LabelService));
    let app = register_edge_api_rest_routes(router, &openapi, edge).layer(secctx_layer);

    let doc = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    let spec = serde_json::to_value(&doc).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), spec)
}

#[tokio::test]
async fn path_params_bind_by_url_position_not_declaration_order() {
    let (base_url, _) = start_generated_server().await;
    let client = PairApiRestClient::new(plaintext_config(base_url)).unwrap();

    let got = PairApi::get_pair(
        &client,
        SecurityContext::anonymous(),
        "order-1".to_owned(),
        "tenant-9".to_owned(),
    )
    .await
    .unwrap();

    // Values are distinguishable strings of the same type: if the generated
    // handler built its `Path<(String, String)>` tuple in declaration order,
    // axum would fill it from the URL as (tenant-9, order-1) and these two
    // assertions would come back swapped.
    assert_eq!(got.tenant, "tenant-9");
    assert_eq!(got.order, "order-1");
}

#[tokio::test]
async fn a_response_type_changes_the_wire_and_not_the_contract() {
    let (base_url, spec) = start_generated_server().await;
    // Before the raw client below, which needs the crypto provider it installs.
    let config = plaintext_config(base_url.as_str());

    // The contract's own JSON leaves the key out; the route sends the DTO's.
    let contract = serde_json::to_string(&Label { note: None }).unwrap();
    assert_eq!(contract, "{}");
    let response = toolkit_http::HttpClient::builder()
        .transport(toolkit_http::TransportSecurity::AllowInsecureHttp)
        .build()
        .unwrap()
        .get(&format!("{base_url}/api/label/v1/label"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), r#"{"note":null}"#);

    // The generated client still returns the contract's type.
    let client = LabelApiRestClient::new(config).unwrap();
    let label = LabelApi::label(&client, SecurityContext::anonymous())
        .await
        .unwrap();
    assert_eq!(label, Label { note: None });

    let ok = &spec["paths"]["/api/label/v1/label"]["get"]["responses"]["200"];
    assert_eq!(
        ok["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/LabelDto"
    );
}

#[tokio::test]
async fn query_params_round_trip_through_generated_client_and_server() {
    let (base_url, _) = start_generated_server().await;
    let client = PairApiRestClient::new(plaintext_config(base_url)).unwrap();

    // A `Vec` (repeated keys), a present `Option`, and a scalar — the shapes
    // the old split codec could not carry. The client encoded repeated keys
    // that `serde_urlencoded` on the server could not collect into a sequence,
    // so this call used to come back as a 400.
    let sent = SearchQuery {
        tags: vec!["alpha".to_owned(), "beta".to_owned()],
        status: Some("active".to_owned()),
        limit: 25,
    };
    let got = PairApi::search(&client, SecurityContext::anonymous(), sent.clone())
        .await
        .unwrap();

    assert_eq!(got.tags, sent.tags);
    assert_eq!(got.status, sent.status);
    assert_eq!(got.limit, sent.limit);
}

#[tokio::test]
async fn query_params_round_trip_when_empty() {
    let (base_url, _) = start_generated_server().await;
    let client = PairApiRestClient::new(plaintext_config(base_url)).unwrap();

    // An empty `Vec` emits no key and a `None` is omitted, so the server sees a
    // query string with only `limit`. Both fields must still decode.
    let got = PairApi::search(
        &client,
        SecurityContext::anonymous(),
        SearchQuery {
            tags: Vec::new(),
            status: None,
            limit: 0,
        },
    )
    .await
    .unwrap();

    assert!(got.tags.is_empty());
    assert_eq!(got.status, None);
    assert_eq!(got.limit, 0);
}

#[tokio::test]
async fn openapi_documents_query_params_including_arrays() {
    let (_, spec) = start_generated_server().await;

    let params = spec["paths"]["/api/pair/v1/search"]["get"]["parameters"]
        .as_array()
        .expect("query parameters must be documented");

    let by_name = |name: &str| {
        params
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("`{name}` missing from the spec"))
            .clone()
    };

    // Flat-struct query params used to be absent from the spec entirely: the
    // macro could not see a struct's fields, so it documented nothing.
    let tags = by_name("tags");
    assert_eq!(tags["schema"]["type"], "array");
    assert_eq!(tags["schema"]["items"]["type"], "string");
    assert_eq!(tags["style"], "form");
    assert_eq!(tags["explode"], true);
    assert_eq!(tags["required"], false);

    let status = by_name("status");
    assert_eq!(status["schema"]["type"], "string");
    assert_eq!(status["required"], false);

    let limit = by_name("limit");
    assert_eq!(limit["schema"]["type"], "integer");
    assert_eq!(limit["required"], true);
}

/// The visibility axis reaches the `OpenAPI` document.
///
/// The gateway selects what to reverse-proxy by looking for
/// `x-toolkit-visibility: exposed` and skipping everything else, with no
/// fallback. Before this axis existed in the macro, a contract-declared route
/// could never carry the extension, so no contract endpoint could serve
/// external traffic in Profile 2/3 at all.
#[tokio::test]
async fn exposed_operations_carry_the_visibility_extension() {
    let (_, spec) = start_generated_server().await;

    let visibility = |path: &str| spec["paths"][path]["get"]["x-toolkit-visibility"].clone();

    // `#[exposed]` on an otherwise internal-by-default trait.
    assert_eq!(
        visibility("/api/pair/v1/probe"),
        serde_json::json!("exposed")
    );

    // Absent, not `"internal"` — the extension is omitted entirely for internal
    // routes, which is what the gateway's `!= Some("exposed")` check relies on.
    assert!(
        visibility("/api/pair/v1/search").is_null(),
        "an internal operation must not carry the extension at all"
    );
}

/// A trait-level `visibility = "exposed"` default applies to every method, and
/// `#[internal]` opts a single one back out.
#[tokio::test]
async fn trait_level_visibility_default_applies_and_is_overridable() {
    let (_, spec) = start_generated_server().await;

    let visibility = |path: &str| spec["paths"][path]["get"]["x-toolkit-visibility"].clone();

    assert_eq!(
        visibility("/api/edge/v1/public"),
        serde_json::json!("exposed"),
        "method with no marker should inherit the trait default"
    );
    assert!(
        visibility("/api/edge/v1/private").is_null(),
        "`#[internal]` must override an `exposed` trait default"
    );
}

/// A `Result<(), E>` method answers 200 with the JSON literal `null`, and the
/// document describes that body rather than a free-form object.
#[tokio::test]
async fn unit_responses_are_documented_as_the_null_they_return() {
    let (base_url, spec) = start_generated_server().await;

    let responses = &spec["paths"]["/api/edge/v1/thing"]["delete"]["responses"];
    assert_eq!(
        responses["200"]["content"]["application/json"]["schema"],
        serde_json::json!({ "type": "null" })
    );

    let client = EdgeApiRestClient::new(plaintext_config(base_url)).unwrap();
    EdgeApi::drop_thing(&client, SecurityContext::anonymous())
        .await
        .unwrap();
}

/// The auth axis is independent of visibility and no longer hardcoded.
///
/// `.anonymous()` also transitions the builder's license typestate on its own,
/// so this compiling at all is half the assertion — a generated
/// `.anonymous().no_license_required()` would not typecheck.
///
/// The registry emits a `security` requirement only for authenticated
/// operations and omits the key entirely otherwise. That is safe here because
/// the generated document sets no root-level `security` default, so the
/// gateway's lookup (operation `security`, else document default, else
/// anonymous) resolves an omitted key to anonymous.
#[tokio::test]
async fn anonymous_operations_carry_no_security_requirement() {
    let (_, spec) = start_generated_server().await;

    let security = |path: &str| spec["paths"][path]["get"]["security"].clone();

    assert!(
        security("/api/pair/v1/probe").is_null(),
        "an anonymous operation must not carry a security requirement"
    );

    let authenticated = security("/api/pair/v1/search");
    assert!(
        authenticated.as_array().is_some_and(|r| !r.is_empty()),
        "a default operation must still be authenticated, got: {authenticated}"
    );

    // No root-level default, so an omitted operation-level key really does mean
    // anonymous rather than inheriting one.
    assert!(
        spec["security"].is_null(),
        "document must set no security default"
    );
}

#[tokio::test]
async fn openapi_lists_path_params_in_url_order() {
    let (_, spec) = start_generated_server().await;

    let params =
        spec["paths"]["/api/pair/v1/tenants/{tenant_id}/orders/{order_id}"]["get"]["parameters"]
            .as_array()
            .expect("generated operation should declare path parameters");

    let names: Vec<&str> = params
        .iter()
        .filter(|p| p["in"] == "path")
        .map(|p| p["name"].as_str().unwrap())
        .collect();

    assert_eq!(names, vec!["tenant_id", "order_id"]);
}

/// Extra Problem statuses from `RestRouteOptions` reach the generated
/// operation they name, and only that one; standard errors stay.
#[test]
fn route_options_document_extra_problem_statuses_on_the_named_operation() {
    let options = toolkit::api::RestRouteOptions::default()
        .problem_status("search", axum::http::StatusCode::UNPROCESSABLE_ENTITY)
        .problem_status("probe", axum::http::StatusCode::NOT_IMPLEMENTED)
        .problem_status("probe", axum::http::StatusCode::SERVICE_UNAVAILABLE);
    let openapi = OpenApiRegistryImpl::new();
    let svc: Arc<dyn PairApi> = Arc::new(PairService);
    let _router = register_pair_api_rest_routes_with(Router::new(), &openapi, svc, &options)
        .expect("every configured operation exists");
    let spec =
        serde_json::to_value(openapi.build_openapi(&OpenApiInfo::default()).unwrap()).unwrap();

    let responses = |path: &str| spec["paths"][path]["get"]["responses"].clone();
    let problem = |description: &str| {
        serde_json::json!({
            "description": description,
            "content": {
                "application/problem+json": {
                    "schema": { "$ref": "#/components/schemas/Problem" }
                }
            }
        })
    };

    let probe = responses("/api/pair/v1/probe");
    assert_eq!(probe["501"], problem("Not Implemented"));
    assert_eq!(probe["503"], problem("Service Unavailable"));
    assert_eq!(probe["500"], problem("Internal Server Error"));
    assert!(probe.get("422").is_none(), "{probe}");

    let search = responses("/api/pair/v1/search");
    assert_eq!(search["422"], problem("Unprocessable Entity"));
    assert!(search.get("501").is_none(), "{search}");

    let pair = responses("/api/pair/v1/tenants/{tenant_id}/orders/{order_id}");
    for status in ["422", "501", "503"] {
        assert!(pair.get(status).is_none(), "{status}: {pair}");
    }
}

#[test]
fn route_options_naming_an_unknown_operation_only_for_a_status_fail_registration() {
    let options = toolkit::api::RestRouteOptions::default()
        .problem_status("porbe", axum::http::StatusCode::NOT_IMPLEMENTED);
    let openapi = OpenApiRegistryImpl::new();
    let svc: Arc<dyn PairApi> = Arc::new(PairService);
    let err = register_pair_api_rest_routes_with(Router::new(), &openapi, svc, &options)
        .expect_err("a misspelled operation is refused");
    assert_eq!(err.0, vec!["porbe".to_owned()]);
}
