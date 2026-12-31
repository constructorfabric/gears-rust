//! The same consumer against the local Model Registry client, the generated
//! REST client and the directory-resolving one. The server is the gear's own
//! router over its real service and an in-memory database.
#![cfg(feature = "rest-client")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::middleware::Next;
use axum::{Extension, Router};
use model_registry::api::rest::routes::register_routes;
use model_registry::config::ModelRegistryConfig;
use model_registry::domain::access_guard::AccessGuard;
use model_registry::domain::clock::ManualClock;
use model_registry::domain::error::DomainError;
use model_registry::domain::local_client::LocalClient;
use model_registry::domain::service::Service;
use model_registry::infra::chain_cache::ChainCache;
use model_registry::infra::storage::migrations::Migrator;
use model_registry::testing::{
    StaticAuthz, StaticSchemaSource, StaticSecretRefSource, security_context,
};
use model_registry_sdk::{ApprovalState, ModelRegistryClientV1};
use model_registry_select::{
    ModelFields, ModelListExt, ModelRowsApiRestClient, ModelRowsApiRestResolvingClient, Projection,
    RemoteModels,
};
use parking_lot::Mutex;
use sea_orm_migration::MigratorTrait as _;
use serde_json::{Value, json};
use tenant_resolver_sdk::testing::MockTenantResolver;
use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus};
use toolkit::api::{OpenApiRegistryImpl, canonical_error_middleware};
use toolkit_contract::ClientTuning;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use toolkit_gts::gts_id;
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, Page, parse_filter_string};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;
use uuid::Uuid;

const OPENAI: &str = gts_id!("cf.genai.model.provider.v1~cf.genai._.openai.v1~");
const BEARER: &str = "consumer-token";

/// Flat fields.
#[derive(Debug, PartialEq, Projection)]
#[projection(of = ModelFields)]
struct Summary {
    id: Uuid,
    name: String,
}

/// Nested and optional fields.
#[derive(Debug, PartialEq, Projection)]
#[projection(of = ModelFields)]
struct Card {
    canonical_id: String,
    display_name: String,
    base_url: Option<String>,
    family: Option<String>,
    approval_state: ApprovalState,
    available_for_eval: bool,
}

/// Every field that the example maps, so that a wrong path or type shows up.
#[allow(clippy::struct_excessive_bools)] // the fields are the gear's
#[derive(Debug, PartialEq, Projection)]
#[projection(of = ModelFields)]
struct Everything {
    id: Uuid,
    tenant_id: Uuid,
    provider_id: Uuid,
    name: String,
    canonical_id: String,
    sharing_mode: model_registry_sdk::SharingMode,
    approval_state: ApprovalState,
    display_name: String,
    base_url: Option<String>,
    family: Option<String>,
    sort_order: i32,
    version: i64,
    created_at: chrono::DateTime<chrono::Utc>,
    created_by: Uuid,
    updated_at: chrono::DateTime<chrono::Utc>,
    updated_by: Uuid,
    inherited: bool,
    shadowed: bool,
    provider_enabled: bool,
    available_for_eval: bool,
}

/// What the server saw: the query string, and the keys of the first item.
type Seen = Arc<Mutex<Vec<(String, BTreeSet<String>)>>>;

struct Registry {
    local: LocalClient,
    router: Router,
    ctx: SecurityContext,
    seen: Seen,
}

async fn record(
    Extension(seen): Extension<Seen>,
    request: Request,
    next: Next,
) -> axum::response::Response {
    assert_eq!(
        request.headers()["authorization"],
        format!("Bearer {BEARER}")
    );
    let query = request.uri().query().unwrap_or_default().to_owned();
    let (parts, body) = next.run(request).await.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    let page: Value = serde_json::from_slice(&bytes).unwrap();
    let mut keys = BTreeSet::new();
    if let Some(item) = page["items"].get(0) {
        paths("", item, &mut keys);
    }
    seen.lock().push((query, keys));
    axum::response::Response::from_parts(parts, Body::from(bytes))
}

/// The dotted paths of the leaves of an item.
fn paths(at: &str, value: &Value, out: &mut BTreeSet<String>) {
    match value.as_object() {
        Some(fields) => {
            for (key, value) in fields {
                let path = if at.is_empty() {
                    key.clone()
                } else {
                    format!("{at}.{key}")
                };
                paths(&path, value, out);
            }
        }
        None => {
            out.insert(at.to_owned());
        }
    }
}

async fn registry() -> Registry {
    // One connection: every connection to `sqlite::memory:` is its own database.
    let opts = ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite::memory:", opts).await.unwrap();
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .unwrap();

    let tenant = Uuid::new_v4();
    let config = ModelRegistryConfig::default();
    let clock = Arc::new(ManualClock::fixed());
    let chain = ChainCache::new(
        Arc::new(MockTenantResolver::with_tenants([TenantInfo::new(
            TenantId(tenant),
            "tenant",
            TenantStatus::Active,
        )])),
        clock.clone(),
        config.chain_cache_ttl(),
        config.chain_cache_max_entries,
        config.tenant_resolver_deadline(),
    );
    let guard = AccessGuard::new(
        PolicyEnforcer::new(Arc::new(StaticAuthz::permit_own_tenant()))
            .with_deadline(config.pdp_deadline()),
        config.max_pdp_constraint_values,
    );
    let service = Arc::new(Service::new(
        Arc::new(DBProvider::<DomainError>::new(db)),
        Arc::new(chain),
        guard,
        Arc::new(StaticSchemaSource::new().with_open_type(OPENAI)),
        Arc::new(StaticSecretRefSource::new()),
        clock,
        &config,
    ));

    let router = register_routes(Router::new(), &OpenApiRegistryImpl::new(), service.clone())
        .layer(axum::middleware::from_fn(canonical_error_middleware))
        .layer(Extension(security_context(tenant)));
    let registry = Registry {
        local: LocalClient::new(service),
        router,
        ctx: SecurityContext::builder()
            .subject_id(security_context(tenant).subject_id())
            .subject_tenant_id(tenant)
            .bearer_token(BEARER.to_owned())
            .build()
            .unwrap(),
        seen: Seen::default(),
    };
    registry.seed().await;
    registry
}

impl Registry {
    async fn post(&self, path: &str, body: &Value) -> Value {
        let request = Request::post(format!("/model-registry/v1{path}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, 201, "{reply}");
        reply
    }

    async fn seed(&self) {
        let provider = self
            .post(
                "/providers",
                &json!({ "slug": "openai", "name": "openai", "gts_type": OPENAI }),
            )
            .await;
        for (name, extra) in [
            ("a", json!({ "sort_order": 1 })),
            (
                "b",
                json!({ "sort_order": 5, "base_url": "https://b.example/v1" }),
            ),
            (
                "c",
                json!({ "sort_order": 3, "family": "it's \u{dc}n\u{ef}" }),
            ),
            ("d", json!({ "sort_order": 4, "approval_state": "pending" })),
        ] {
            let mut model = json!({
                "provider_id": provider["id"],
                "name": name,
                "provider_model_id": name,
                "display_name": format!("Model {name}"),
                "context_window": { "max_input_tokens": 8 }
            });
            model
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().cloned().unwrap());
            self.post("/models", &model).await;
        }
    }

    /// Serves the router, recording requests, and returns its address.
    async fn serve(&self) -> String {
        let app = self
            .router
            .clone()
            .layer(axum::middleware::from_fn(record))
            .layer(Extension(Arc::clone(&self.seen)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{address}")
    }

    /// The remote clients: for a fixed address, and through the directory.
    async fn remotes(
        &self,
    ) -> (
        RemoteModels<ModelRowsApiRestClient>,
        RemoteModels<ModelRowsApiRestResolvingClient>,
    ) {
        struct Directory(String);

        #[async_trait]
        impl EndpointResolver for Directory {
            async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
                assert_eq!(gear, "model-registry");
                Ok(Some(self.0.clone()))
            }
        }

        let address = self.serve().await;
        let fixed = ModelRowsApiRestClient::new(ClientConfig::new(address.clone())).unwrap();
        let resolving = ModelRowsApiRestResolvingClient::new(
            Arc::new(Directory(address)),
            "model-registry",
            ClientTuning::default(),
        );
        (RemoteModels(fixed), RemoteModels(resolving))
    }
}

fn filter(text: &str) -> ODataQuery {
    ODataQuery::new().with_filter(parse_filter_string(text).unwrap().into_expr())
}

fn order(signed: &str) -> ODataOrderBy {
    ODataOrderBy::from_signed_tokens(signed).unwrap()
}

fn next(page: &Page<Summary>) -> CursorV1 {
    CursorV1::decode(page.page_info.next_cursor.as_deref().expect("a next page")).unwrap()
}

fn names(page: &Page<Summary>) -> Vec<&str> {
    page.items.iter().map(|m| m.name.as_str()).collect()
}

/// The consumer: it does not know which client it has.
async fn list<P>(
    client: &(impl ModelListExt + ?Sized),
    ctx: &SecurityContext,
    query: &ODataQuery,
) -> Page<P>
where
    P: toolkit_odata::Projection<Fields = ModelFields> + Send,
{
    client.list_models_as(ctx, query).await.unwrap()
}

/// Requires the same page of `P` from every client, and returns it.
async fn same<P>(registry: &Registry, query: &ODataQuery) -> Page<P>
where
    P: toolkit_odata::Projection<Fields = ModelFields> + Send + PartialEq + std::fmt::Debug,
{
    let local: &dyn ModelRegistryClientV1 = &registry.local;
    let expected = list::<P>(local, &registry.ctx, query).await;
    let (fixed, resolving) = registry.remotes().await;
    assert_eq!(list::<P>(&fixed, &registry.ctx, query).await, expected);
    assert_eq!(list::<P>(&resolving, &registry.ctx, query).await, expected);
    expected
}

#[tokio::test]
async fn every_client_gives_the_same_fields() {
    let registry = registry().await;
    let query = ODataQuery::new();

    let cards = same::<Card>(&registry, &query).await;
    let urls: Vec<_> = cards.items.iter().map(|c| c.base_url.as_deref()).collect();
    assert_eq!(urls, [None, Some("https://b.example/v1"), None, None]);
    assert_eq!(cards.items[2].family.as_deref(), Some("it's \u{dc}n\u{ef}"));
    assert_eq!(cards.items[3].approval_state, ApprovalState::Pending);

    let everything = same::<Everything>(&registry, &query).await;
    assert_eq!(everything.items.len(), 4);
}

/// The server gets the selection and sends no other key.
#[tokio::test]
async fn only_the_selected_fields_cross_the_network() {
    let registry = registry().await;
    let (fixed, resolving) = registry.remotes().await;
    let query = ODataQuery::new().with_limit(1);
    list::<Summary>(&fixed, &registry.ctx, &query).await;
    list::<Card>(&resolving, &registry.ctx, &query).await;

    let seen = registry.seen.lock().clone();
    let keys = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<BTreeSet<_>>();
    assert_eq!(
        seen,
        [
            (
                "limit=1&%24select=id%2Cname".to_owned(),
                keys(&["id", "name"])
            ),
            (
                "limit=1&%24select=canonical_id%2Cinfo.display_name%2Cinfo.base_url%2C\
                 info.family%2Capproval.state%2Cavailable_for_eval"
                    .to_owned(),
                // The first model has neither a base URL nor a family.
                keys(&[
                    "canonical_id",
                    "info.display_name",
                    "approval.state",
                    "available_for_eval",
                ]),
            ),
        ]
    );
}

#[tokio::test]
async fn typed_filters_select_the_same_models() {
    let registry = registry().await;
    let first = same::<Summary>(&registry, &ODataQuery::new()).await.items[0].id;
    for (text, expected) in [
        ("name eq 'b'".to_owned(), &["b"][..]),
        ("name ne 'b'".to_owned(), &["a", "c", "d"]),
        (format!("id eq {first}"), &["a"]),
        ("sort_order gt 3".to_owned(), &["b", "d"]),
        (
            "sort_order ge 3 and sort_order le 4".to_owned(),
            &["c", "d"],
        ),
        ("name in ('a','c')".to_owned(), &["a", "c"]),
        ("contains(display_name,'del c')".to_owned(), &["c"]),
        ("family eq 'it''s \u{dc}n\u{ef}'".to_owned(), &["c"]),
        ("vision eq true".to_owned(), &[]),
        (
            "created_at gt 2000-01-01T00:00:00Z".to_owned(),
            &["a", "b", "c", "d"],
        ),
        (
            "approval_state eq 'pending' or name eq 'a'".to_owned(),
            &["a", "d"],
        ),
        ("not (name eq 'a' or name eq 'b')".to_owned(), &["c", "d"]),
    ] {
        let page = same::<Summary>(&registry, &filter(&text)).await;
        assert_eq!(names(&page), expected, "{text}");
    }
}

#[tokio::test]
async fn pages_follow_the_order_in_both_directions() {
    let registry = registry().await;
    let query = filter("name ne 'a'")
        .with_order(order("-sort_order"))
        .with_limit(2);

    let first = same::<Summary>(&registry, &query).await;
    assert_eq!(names(&first), ["b", "d"]);
    assert_eq!(first.page_info.limit, 2);

    // The caller keeps the order in its query; the cursor carries it.
    let after = query.clone().with_cursor(next(&first));
    let second = same::<Summary>(&registry, &after).await;
    assert_eq!(names(&second), ["c"]);
    assert_eq!(second.page_info.next_cursor, None);

    let before = second
        .page_info
        .prev_cursor
        .as_deref()
        .expect("a previous page");
    let back = query.with_cursor(CursorV1::decode(before).unwrap());
    let again = same::<Summary>(&registry, &back).await;
    assert_eq!(names(&again), ["b", "d"]);
}

/// Every client refuses the query with the same status and reason.
async fn same_refusal(registry: &Registry, query: &ODataQuery) -> Value {
    let refusal = |error: toolkit_canonical_errors::CanonicalError| {
        let status = error.status_code();
        let problem = toolkit_canonical_errors::Problem::from(error);
        let context = serde_json::to_value(problem).unwrap()["context"].clone();
        (status, context)
    };
    let (fixed, resolving) = registry.remotes().await;
    let ctx = &registry.ctx;
    let local = registry.local.list_models_as::<Summary>(ctx, query).await;
    let fixed = fixed.list_models_as::<Summary>(ctx, query).await;
    let resolving = resolving.list_models_as::<Summary>(ctx, query).await;
    let expected = refusal(local.unwrap_err());
    assert_eq!(refusal(fixed.unwrap_err()), expected);
    assert_eq!(refusal(resolving.unwrap_err()), expected);
    assert_eq!(expected.0, 400, "{}", expected.1);
    expected.1
}

/// Pagination would raise the limit to one.
#[tokio::test]
async fn a_limit_of_zero_is_refused_by_every_client() {
    let registry = registry().await;
    let refusal = same_refusal(&registry, &ODataQuery::new().with_limit(0)).await;
    assert_eq!(
        refusal["field_violations"][0]["reason"], "INVALID_LIMIT",
        "{refusal}"
    );
}

#[tokio::test]
async fn a_cursor_binds_its_filter_for_every_client() {
    let registry = registry().await;
    let query = filter("name ne 'a'").with_limit(1);
    let page = same::<Summary>(&registry, &query).await;

    let other = filter("name ne 'b'").with_limit(1).with_cursor(next(&page));
    let refusal = same_refusal(&registry, &other).await;
    assert_eq!(
        refusal["field_violations"][0]["field"], "cursor",
        "{refusal}"
    );
}

#[tokio::test]
async fn unknown_filter_and_order_fields_are_refused_by_every_client() {
    let registry = registry().await;
    same_refusal(&registry, &filter("no_such_field eq 1")).await;
    same_refusal(&registry, &ODataQuery::new().with_order(order("+family"))).await;
}

#[tokio::test]
async fn a_selection_beside_the_result_type_is_refused_before_dispatch() {
    let registry = registry().await;
    let query = ODataQuery::new().with_select(vec!["name".to_owned()]);
    let refusal = same_refusal(&registry, &query).await;
    assert_eq!(refusal["field_violations"][0]["field"], "$select");
    assert_eq!(registry.seen.lock().len(), 0);

    // The full operation keeps ignoring it.
    let full = registry.local.list_models(&registry.ctx, &query).await;
    assert_eq!(full.unwrap().items.len(), 4);
}

/// A provider that breaks the contract is an error, not a default.
#[tokio::test]
async fn a_malformed_partial_page_is_an_error() {
    for item in [
        json!({ "name": "x" }),
        json!({ "id": null, "name": "x" }),
        json!({ "id": "not a uuid", "name": "x" }),
    ] {
        let page = json!({
            "items": [item],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 1 }
        });
        let app = Router::new().fallback(move || async move { axum::Json(page) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let config = ClientConfig::new(format!("http://{address}"));
        let client = RemoteModels(ModelRowsApiRestClient::new(config).unwrap());
        let error = client
            .list_models_as::<Summary>(&security_context(Uuid::nil()), &ODataQuery::new())
            .await
            .unwrap_err();
        assert_eq!(error.status_code(), 500);
    }
}
