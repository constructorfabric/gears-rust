//! The lists of License Enforcement, which its gear registers by hand and the
//! combined form generates.
//!
//! [`register_list_routes`] is a copy of the registration in
//! `license-enforcement/src/api/mod.rs`; only the service behind it differs.

use std::sync::Arc;

use axum::extract::{FromRequestParts as _, Query};
use axum::{Extension, Json, Router};
use license_enforcement_sdk::LicenseEnforcementApi;
use license_enforcement_sdk::dto::{GrantFilterField, ListQuery, PackFilterField};
use license_enforcement_sdk::models::{Grant, Pack};
use rest_contract_parity::{GrantOrderField, PackOrderField};
use toolkit::Page;
use toolkit::api::OpenApiRegistry;
use toolkit::api::canonical_prelude::{ApiResult, OData};
use toolkit::api::operation_builder::{OperationBuilder, OperationBuilderODataExt as _};
use toolkit_contract::query::{from_query_string, to_query_string};
use toolkit_odata::{CursorV1, ODataQuery, SortDir};
use toolkit_security::SecurityContext;

use crate::harness::{Call, Operation, Outcome, Pair, Reply, operations};

type Service = Arc<dyn LicenseEnforcementApi>;

/// `include_subtree` of the lists; the `OData` extractor ignores it.
#[derive(serde::Deserialize)]
struct Subtree {
    #[serde(default)]
    include_subtree: bool,
}

/// The accepted parameters as the contract carries them.
fn list_query(query: &ODataQuery, subtree: &Subtree) -> ListQuery {
    let wire = to_query_string(query).unwrap().unwrap_or_default();
    let mut list: ListQuery = from_query_string(&wire).unwrap();
    list.include_subtree = subtree.include_subtree;
    list
}

async fn list_grants(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Service>,
    OData(query): OData,
    Query(subtree): Query<Subtree>,
) -> ApiResult<Json<Page<Grant>>> {
    let query = list_query(&query, &subtree);
    Ok(Json(svc.list_grants(ctx, query).await?))
}

async fn list_packs(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Service>,
    OData(query): OData,
    Query(subtree): Query<Subtree>,
) -> ApiResult<Json<Page<Pack>>> {
    let query = list_query(&query, &subtree);
    Ok(Json(svc.list_packs(ctx, query).await?))
}

const API_TAG: &str = "License Enforcement";

/// Adds the two lists as the gear registers them.
pub fn register_list_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    grants: Service,
) -> Router {
    let router = OperationBuilder::get("/license-enforcement/v1/grants")
        .operation_id("license_enforcement.list_grants")
        .summary("List grants")
        .description("Grants of the caller's tenant, or of its subtree with include_subtree, in the scope that the PDP gives, with OData filter, order, and cursor")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .query_param_typed("limit", false, "Page size", "integer")
        .query_param("cursor", false, "next_cursor of the previous page")
        .query_param_typed(
            "include_subtree",
            false,
            "true lists the grants of the tenants below the caller too; needs read_subtree",
            "boolean",
        )
        .handler(list_grants)
        .json_response_with_schema::<Page<Grant>>(openapi, http::StatusCode::OK, "A page of grants")
        .with_odata_filter::<GrantFilterField>()
        .with_odata_orderby::<GrantOrderField>()
        .standard_errors(openapi)
        .register(router, openapi);

    let router = OperationBuilder::get("/license-enforcement/v1/packs")
        .operation_id("license_enforcement.list_packs")
        .summary("List packs")
        .description("Packs of the caller's tenant, or of its subtree with include_subtree, in the scope that the PDP gives, with OData filter on the members, order, and cursor")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .query_param_typed("limit", false, "Page size", "integer")
        .query_param("cursor", false, "next_cursor of the previous page")
        .query_param_typed(
            "include_subtree",
            false,
            "true lists the packs of the tenants below the caller too; needs read_subtree",
            "boolean",
        )
        .handler(list_packs)
        .json_response_with_schema::<Page<Pack>>(openapi, http::StatusCode::OK, "A page of packs")
        .with_odata_filter::<PackFilterField>()
        .with_odata_orderby::<PackOrderField>()
        .standard_errors(openapi)
        .register(router, openapi);

    router.layer(Extension(grants))
}

/// What the attempts ask the provider for, whatever their spelling.
async fn meaning(outcome: &Outcome) -> Vec<(String, bool)> {
    let mut asked = Vec::new();
    for attempt in &outcome.attempts {
        let uri = attempt.line.strip_prefix("GET ").unwrap();
        let (mut parts, ()) = http::Request::get(uri).body(()).unwrap().into_parts();
        let OData(query) = OData::from_request_parts(&mut parts, &()).await.unwrap();
        let Query(subtree) = Query::<Subtree>::try_from_uri(&parts.uri).unwrap();
        asked.push((format!("{query:?}"), subtree.include_subtree));
    }
    asked
}

fn list_operations(pair: &Pair) -> Vec<Operation> {
    let lists: Vec<_> = operations(&pair.combined.openapi, &[])
        .into_iter()
        .filter(|o| ["/grants", "/packs"].iter().any(|p| o.path.ends_with(p)))
        .filter(|o| o.call.method == "GET")
        .collect();
    assert_eq!(lists.len(), 2);
    lists
}

fn with_query(operation: &Operation, query: &str) -> Call {
    Call {
        uri: format!("{}?{query}", operation.call.uri),
        ..operation.call.clone()
    }
}

/// The generated lists accept the parameters of the hand-written ones and ask
/// the provider for the same page.
#[tokio::test]
async fn lists_accept_the_same_parameters() {
    let cursor = CursorV1 {
        k: vec!["7f1f5a0e-3a52-4a67-9d1c-0c2f6c8f1a11".to_owned()],
        o: SortDir::Asc,
        s: "+id".to_owned(),
        f: None,
        d: "fwd".to_owned(),
    }
    .encode()
    .unwrap();
    let after = format!("cursor={cursor}&limit=2");
    let skiptoken = format!("$skiptoken={cursor}&include_subtree=true");
    let queries = [
        "",
        "limit=5",
        "$top=5",
        "$filter=state%20eq%20%27active%27",
        "$filter=state%20eq%20%27a%27%20and%20not%20(resource_type%20eq%20%27b%27)&limit=3",
        "$orderby=id%20desc",
        "include_subtree=true",
        "include_subtree=false&$top=1",
        "$filter=state%20eq%20%27active%27&$orderby=id&limit=7&include_subtree=true",
        "$filter=no_such_field%20eq%201",
        "$select=id",
        "unknown=1",
        after.as_str(),
        skiptoken.as_str(),
    ];
    let pair = crate::license_enforcement_pair(crate::TIMEOUT).await;
    for operation in list_operations(&pair) {
        let reply = Reply::json(200, &operation.response);
        for query in queries {
            let call = with_query(&operation, query);
            let written = pair.standalone.call(&call, &reply).await;
            let generated = pair.combined.call(&call, &reply).await;
            assert_eq!(written.answer, generated.answer, "{call:?}");
            assert_eq!(written.attempts.len(), 1, "{call:?}: {written:?}");
            assert_eq!(
                meaning(&written).await,
                meaning(&generated).await,
                "{call:?}"
            );
        }
    }
}

const PROBLEM: &str = "application/problem+json";
const TEXT: &str = "text/plain; charset=utf-8";

/// Refused by the `OData` extractor, alone or before the gear's parameter.
const MALFORMED_OPTIONS: &[&str] = &[
    "$filter=state%20eq",
    "$orderby=id%20sideways",
    "limit=0",
    "limit=many",
    "limit=1&limit=2",
    "limit=1&$top=2",
    "cursor=garbage",
    "$skip=1",
    "$filtre=x",
    "include_subtree=maybe&limit=0",
];

const MALFORMED_SUBTREE: &[&str] = &[
    "include_subtree=maybe",
    "include_subtree=",
    "include_subtree=1",
    "include_subtree=on",
    "$top=5&include_subtree=on",
    "include_subtree=true&include_subtree=false",
    "limit=5&include_subtree=TRUE",
    "$top=5&include_subtree=maybe",
    "include_subtree=maybe&$top=5",
];

/// Status, headers and body of every refusal agree, and nothing is dispatched.
async fn refuse_alike(pair: &Pair, queries: &[&str], media_type: &str) {
    for operation in list_operations(pair) {
        let reply = Reply::json(200, &operation.response);
        for query in queries {
            let call = with_query(&operation, query);
            let outcome = pair.same(query, &call, &reply).await;
            assert_eq!(outcome.answer.line, "400 Bad Request", "{call:?}");
            assert_eq!(outcome.attempts, [], "{call:?}: dispatched");
            let headers = &outcome.answer.headers;
            assert_eq!(headers["content-type"], media_type, "{call:?}");
        }
    }
}

/// The hand-written handler reads `include_subtree` with axum's extractor,
/// which refuses in plain text.
#[tokio::test]
async fn lists_refuse_the_same_parameters() {
    let pair = crate::license_enforcement_pair(crate::TIMEOUT).await;
    refuse_alike(&pair, MALFORMED_OPTIONS, PROBLEM).await;
    refuse_alike(&pair, MALFORMED_SUBTREE, TEXT).await;
}

/// What a client of either host sees: the middleware turns the plain text into
/// a problem without a canonical type.
#[tokio::test]
async fn lists_refuse_alike_behind_the_error_middleware() {
    let pair = crate::license_enforcement_pair(crate::TIMEOUT)
        .await
        .behind_canonical_errors();
    refuse_alike(&pair, MALFORMED_OPTIONS, PROBLEM).await;
    refuse_alike(&pair, MALFORMED_SUBTREE, PROBLEM).await;

    let operation = list_operations(&pair).remove(0);
    let reply = Reply::json(200, &operation.response);
    let call = with_query(&operation, "include_subtree=maybe");
    let outcome = pair.same("the problem", &call, &reply).await;
    let problem: serde_json::Value = serde_json::from_str(&outcome.answer.body).unwrap();
    assert_eq!(problem["type"], "about:blank", "{problem}");
}

/// Empty options mean the same to both, whether they are refused or not.
#[tokio::test]
async fn lists_treat_empty_options_alike() {
    let pair = crate::license_enforcement_pair(crate::TIMEOUT).await;
    for operation in list_operations(&pair) {
        let reply = Reply::json(200, &operation.response);
        for query in [
            "limit=",
            "cursor=",
            "$filter=",
            "$orderby=",
            "$select=",
            "&",
        ] {
            let call = with_query(&operation, query);
            let written = pair.standalone.call(&call, &reply).await;
            let generated = pair.combined.call(&call, &reply).await;
            assert_eq!(written.answer, generated.answer, "{call:?}");
            assert_eq!(
                meaning(&written).await,
                meaning(&generated).await,
                "{call:?}"
            );
        }
    }
}
