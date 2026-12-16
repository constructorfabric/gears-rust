//! REST projections of the resource-group contracts, checked at the SDK
//! level: the generated route (`delete_group_cascade`) against the generated
//! client, the RFC 9457 error mapping, and the wire form the generated clients
//! produce for the hand-written routes (path encoding, `OData` query, plane
//! credential). The gear's own test (`resource-group/tests/rest_contract_test.rs`)
//! drives every route through the real handlers.

#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use cf_gears_resource_group_sdk as resource_group_sdk;

use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use resource_group_sdk::rest::register_resource_group_api_rest_routes;
use resource_group_sdk::{
    CreateGroupRequest, PlatformResourceGroupReadApi, PlatformResourceGroupReadApiRestClient,
    ResourceGroup, ResourceGroupApi, ResourceGroupApiRestClient, ResourceGroupMembership,
    ResourceGroupWithDepth, UpdateGroupRequest,
};
use secrecy::{ExposeSecret, SecretString};
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider};
use toolkit_gts::gts_id;
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

const BEARER: &str = "caller-bearer";
const TENANT: Uuid = Uuid::from_u128(0x7e17);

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
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    match presented.as_deref() {
        Some(BEARER) => {
            let ctx = SecurityContext::builder()
                .subject_id(Uuid::now_v7())
                .subject_tenant_id(TENANT)
                .build()
                .expect("caller context");
            request.extensions_mut().insert(ctx);
            next.run(request).await
        }
        _ => CanonicalError::unauthenticated()
            .with_reason("MISSING_CREDENTIALS")
            .create()
            .into_response(),
    }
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

#[tokio::test]
async fn generated_cascade_route_round_trips_and_maps_errors() {
    let known = Uuid::now_v7();
    let fake = Arc::new(Fake {
        known,
        seen: Mutex::new(Vec::new()),
    });
    let openapi = OpenApiRegistryImpl::new();
    let router = register_resource_group_api_rest_routes(
        Router::new(),
        &openapi,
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
    match err {
        CanonicalError::NotFound { .. } => {
            assert_eq!(err.resource_name(), Some(missing.to_string().as_str()));
            assert_eq!(err.resource_type(), Some(gts_id!("cf.core.rg.group.v2~")));
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    let err = client
        .delete_group_cascade(&SecurityContext::anonymous(), known)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "no bearer is sent without one in the context, got {err:?}"
    );
}

/// What a capturing route received.
#[derive(Clone, Debug, Default)]
struct Seen {
    path: String,
    query: Option<String>,
    authorization: Option<String>,
    internal_token: Option<String>,
}

fn capture(seen: Arc<Mutex<Option<Seen>>>, body: serde_json::Value) -> Router {
    Router::new().fallback(move |request: Request| {
        let seen = Arc::clone(&seen);
        let body = body.clone();
        async move {
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            *seen.lock().unwrap() = Some(Seen {
                path: request.uri().path().to_owned(),
                query: request.uri().query().map(str::to_owned),
                authorization: header("authorization"),
                internal_token: header("x-toolkit-internal-token"),
            });
            // The public routes answer a delete with `204 No Content`.
            if request.method() == http::Method::DELETE {
                http::StatusCode::NO_CONTENT.into_response()
            } else {
                axum::Json(body).into_response()
            }
        }
    })
}

fn empty_page() -> serde_json::Value {
    serde_json::json!({
        "items": [],
        "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 5 }
    })
}

#[tokio::test]
async fn tenant_client_sends_the_wire_of_the_public_routes() {
    let seen = Arc::new(Mutex::new(None));
    let base = serve(capture(Arc::clone(&seen), empty_page())).await;
    // The provider is configured on purpose: the tenant plane must not send the
    // internal credential even when the client has one.
    let client =
        ResourceGroupApiRestClient::new(ClientConfig::new(base).with_internal_token_provider(
            InternalTokenProvider::from_token(SecretString::from("platform-secret".to_owned())),
        ))
        .expect("client");

    let query = ODataQuery::default()
        .with_filter(Expr::Compare(
            Box::new(Expr::Identifier("name".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::String("O'Brien & co".to_owned()))),
        ))
        .with_limit(5);
    client
        .list_groups(&caller(), &query)
        .await
        .expect("list groups");
    let got = seen.lock().unwrap().take().expect("a request");
    assert_eq!(got.path, "/resource-group/v1/groups");
    let pairs: Vec<(String, String)> =
        serde_html_form::from_str(got.query.as_deref().expect("a query")).expect("form");
    assert_eq!(
        pairs,
        vec![
            ("$filter".to_owned(), "name eq 'O''Brien & co'".to_owned()),
            ("limit".to_owned(), "5".to_owned()),
        ]
    );
    assert_eq!(got.authorization.as_deref(), Some("Bearer caller-bearer"));
    assert_eq!(got.internal_token, None);

    // The GTS type path and a free-form resource id are path segments.
    let group = Uuid::now_v7();
    let family = gts_id!("cf.core.rg.group.v2~");
    client
        .remove_resource_memberships(&caller(), group, family, "a/b c")
        .await
        .expect("remove by family");
    let got = seen.lock().unwrap().take().expect("a request");
    assert_eq!(
        got.path,
        format!("/resource-group/v1/memberships/{group}/type-family/{family}/a%2Fb%20c")
    );
}

#[tokio::test]
async fn platform_client_sends_the_internal_credential_only() {
    let seen = Arc::new(Mutex::new(None));
    let base = serve(capture(Arc::clone(&seen), empty_page())).await;
    let token = SecretString::from("platform-secret".to_owned());
    let client = PlatformResourceGroupReadApiRestClient::new(
        ClientConfig::new(base)
            .with_internal_token_provider(InternalTokenProvider::from_token(token.clone())),
    )
    .expect("client");

    let group = Uuid::now_v7();
    client
        .get_group_descendants(
            &PlatformSecurityContext::outbound_marker(),
            group,
            &ODataQuery::default(),
        )
        .await
        .expect("descendants");
    let got = seen.lock().unwrap().take().expect("a request");
    assert_eq!(
        got.path,
        format!("/resource-group/v1/platform/groups/{group}/descendants")
    );
    assert_eq!(got.query, None, "an empty query sends no parameters");
    assert_eq!(got.internal_token.as_deref(), Some(token.expose_secret()));
    assert_eq!(
        got.authorization, None,
        "no tenant bearer on the platform plane"
    );
}
