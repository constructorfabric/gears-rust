//! `rest::register_resource_group_api_rest_routes` and its `_with` form, used as
//! a host outside this repository uses them: one route, served by the given
//! implementation, called by the generated client.

#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use cf_gears_resource_group_sdk as resource_group_sdk;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use resource_group_sdk::rest::{
    register_resource_group_api_rest_routes, register_resource_group_api_rest_routes_with,
};
use resource_group_sdk::{
    CreateGroupRequest, ResourceGroup, ResourceGroupApi, ResourceGroupApiRestClient,
    ResourceGroupMembership, ResourceGroupWithDepth, UpdateGroupRequest,
};
use secrecy::SecretString;
use toolkit::api::{
    OpenApiInfo, OpenApiRegistry, OpenApiRegistryImpl, RestRouteOptions, UnknownOperations,
};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_gts::gts_id;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;
use uuid::Uuid;

const BEARER: &str = "caller-bearer";
const TENANT: Uuid = Uuid::from_u128(0x7e17);
const PATH: &str = "/resource-group/v1/groups/{group_id}/cascade";

#[resource_error(gts_id!("cf.core.rg.group.v2~"))]
struct Group;

fn unused() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("not used by this test")
        .create()
}

/// Records the caller of `delete_group_cascade`; a known group id succeeds,
/// every other id is `NotFound`.
struct Fake {
    known: Uuid,
    seen: Mutex<Vec<(Uuid, Uuid)>>,
}

impl Fake {
    fn knowing(known: Uuid) -> Arc<Self> {
        Arc::new(Self {
            known,
            seen: Mutex::default(),
        })
    }
}

#[async_trait]
impl ResourceGroupApi for Fake {
    async fn create_group(
        &self,
        _ctx: &SecurityContext,
        _request: CreateGroupRequest,
    ) -> Result<ResourceGroup, CanonicalError> {
        Err(unused())
    }
    async fn get_group(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError> {
        Err(unused())
    }
    async fn list_groups(
        &self,
        _ctx: &SecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError> {
        Err(unused())
    }
    async fn update_group(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _request: UpdateGroupRequest,
    ) -> Result<ResourceGroup, CanonicalError> {
        Err(unused())
    }
    async fn delete_group(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
    ) -> Result<(), CanonicalError> {
        Err(unused())
    }
    async fn delete_group_cascade(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.seen
            .lock()
            .unwrap()
            .push((ctx.subject_tenant_id(), group_id));
        if group_id == self.known {
            Ok(())
        } else {
            Err(Group::not_found(format!("group {group_id} not found"))
                .with_resource(group_id.to_string())
                .create())
        }
    }
    async fn get_group_descendants(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Err(unused())
    }
    async fn get_group_ancestors(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
        Err(unused())
    }
    async fn add_membership(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _resource_type: &str,
        _resource_id: &str,
    ) -> Result<ResourceGroupMembership, CanonicalError> {
        Err(unused())
    }
    async fn remove_membership(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _resource_type: &str,
        _resource_id: &str,
    ) -> Result<(), CanonicalError> {
        Err(unused())
    }
    async fn remove_resource_memberships(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _type_family: &str,
        _resource_id: &str,
    ) -> Result<(), CanonicalError> {
        Err(unused())
    }
    async fn list_memberships(
        &self,
        _ctx: &SecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
        Err(unused())
    }
}

/// Stands in for the route-auth stack: rebuilds the caller from the bearer
/// the client sent, refuses a request without one.
async fn bearer_to_context(mut request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if presented != Some(BEARER) {
        return CanonicalError::unauthenticated()
            .with_reason("MISSING_CREDENTIALS")
            .create()
            .into_response();
    }
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(TENANT)
        .build()
        .expect("caller context");
    request.extensions_mut().insert(ctx);
    next.run(request).await
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    format!("http://{addr}")
}

fn caller() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(Uuid::from_u128(1))
        .bearer_token(SecretString::from(BEARER.to_owned()))
        .build()
        .expect("caller")
}

fn document(openapi: &OpenApiRegistryImpl) -> serde_json::Value {
    let document = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    serde_json::to_value(document).unwrap()
}

/// The released signatures: a change of either does not compile.
#[test]
fn the_signatures_are_the_released_ones() {
    type Register = fn(Router, &dyn OpenApiRegistry, Arc<dyn ResourceGroupApi>) -> Router;
    type RegisterWith = fn(
        Router,
        &dyn OpenApiRegistry,
        Arc<dyn ResourceGroupApi>,
        &RestRouteOptions,
    ) -> Result<Router, UnknownOperations>;

    let _: Register = register_resource_group_api_rest_routes;
    let _: RegisterWith = register_resource_group_api_rest_routes_with;
}

#[tokio::test]
async fn the_route_round_trips_and_maps_errors() {
    let known = Uuid::now_v7();
    let fake = Fake::knowing(known);
    let router = register_resource_group_api_rest_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::clone(&fake) as Arc<dyn ResourceGroupApi>,
    )
    .layer(from_fn(bearer_to_context));
    let client =
        ResourceGroupApiRestClient::new(ClientConfig::new(serve(router).await)).expect("client");

    client
        .delete_group_cascade(&caller(), known)
        .await
        .expect("cascade over REST");
    assert_eq!(
        fake.seen.lock().unwrap().as_slice(),
        &[(TENANT, known)],
        "the server saw the caller rebuilt from the bearer"
    );

    let missing = Uuid::now_v7();
    let err = client
        .delete_group_cascade(&caller(), missing)
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    assert_eq!(err.resource_name(), Some(missing.to_string().as_str()));
    assert_eq!(err.resource_type(), Some(gts_id!("cf.core.rg.group.v2~")));

    let err = client
        .delete_group_cascade(&SecurityContext::anonymous(), known)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "no bearer is sent without one in the context, got {err:?}"
    );
}

#[tokio::test]
async fn it_registers_one_route_beside_the_callers_own() {
    let known = Uuid::now_v7();
    let openapi = OpenApiRegistryImpl::new();
    let own = Router::new().route("/own", axum::routing::get(|| async { "own" }));
    let app = register_resource_group_api_rest_routes(own, &openapi, Fake::knowing(known))
        .layer(from_fn(bearer_to_context));

    let send = |method: Method, path: String| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {BEARER}"))
            .body(Body::empty())
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    let group = format!("/resource-group/v1/groups/{known}");

    let cascade = send(Method::DELETE, format!("{group}/cascade")).await;
    assert_eq!(cascade, (StatusCode::OK, "null".to_owned()));
    assert_eq!(send(Method::GET, "/own".to_owned()).await.1, "own");
    assert_eq!(send(Method::GET, group).await.0, StatusCode::NOT_FOUND);

    let document = document(&openapi);
    let paths = document["paths"].as_object().unwrap();
    assert_eq!(paths.keys().collect::<Vec<_>>(), [PATH]);
    let operation = &paths[PATH]["delete"];
    assert_eq!(
        operation["operationId"],
        "resource_group_api_rest_delete_group_cascade"
    );
}

#[test]
fn options_apply_to_the_cascade_and_to_nothing_else() {
    let openapi = OpenApiRegistryImpl::new();
    let register = |options: &RestRouteOptions| {
        register_resource_group_api_rest_routes_with(
            Router::new(),
            &openapi,
            Fake::knowing(Uuid::nil()),
            options,
        )
    };

    let options = RestRouteOptions::default().body_limit("get_group", 1);
    assert!(
        register(&options).is_err(),
        "only `delete_group_cascade` is registered here"
    );

    let options = RestRouteOptions::default()
        .body_limit("delete_group_cascade", 1)
        .problem_status("delete_group_cascade", StatusCode::GATEWAY_TIMEOUT);
    assert!(register(&options).is_ok(), "a known operation");
    let document = document(&openapi);
    let responses = &document["paths"][PATH]["delete"]["responses"];
    for status in ["200", "413", "504"] {
        assert!(responses[status].is_object(), "{status}: {responses}");
    }
}
