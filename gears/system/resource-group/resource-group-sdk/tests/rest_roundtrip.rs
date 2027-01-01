//! The requests of the generated clients: verb, path and retries of every
//! operation, request bodies, path encoding, the `OData` query and the
//! credential of each plane. The gear's own tests (`resource-group/tests/rest_contract_test.rs`,
//! `multi_process_test.rs`) drive the same clients against the real routes.

#![cfg(feature = "rest-client")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cf_gears_resource_group_sdk as resource_group_sdk;

use axum::Router;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use resource_group_sdk::{
    CreateGroupRequest, PlatformResourceGroupReadApi, PlatformResourceGroupReadApiRestClient,
    ResourceGroupApi, ResourceGroupApiRestClient, UpdateGroupRequest,
    platform_resource_group_read_api_rest_http_binding, resource_group_api_rest_http_binding,
};
use secrecy::{ExposeSecret, SecretString};
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider, RetryConfig};
use toolkit_gts::gts_id;
use toolkit_odata::ODataQuery;
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

const BEARER: &str = "caller-bearer";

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

/// A request a client sent.
#[derive(Clone, Debug, Default)]
struct Seen {
    method: Method,
    path: String,
    query: Option<String>,
    authorization: Option<String>,
    internal_token: Option<String>,
    body: String,
}

type Requests = Arc<Mutex<Vec<Seen>>>;

/// Record every request and answer it with `status`: an empty page, or no
/// content for a delete.
fn capture(seen: &Requests, status: StatusCode) -> Router {
    let seen = Arc::clone(seen);
    Router::new().fallback(move |request: Request| {
        let header = |name: &str| {
            let value = request.headers().get(name)?;
            Some(value.to_str().expect("text").to_owned())
        };
        let method = request.method().clone();
        let mut got = Seen {
            method: method.clone(),
            path: request.uri().path().to_owned(),
            query: request.uri().query().map(str::to_owned),
            authorization: header("authorization"),
            internal_token: header("x-toolkit-internal-token"),
            body: String::new(),
        };
        let seen = Arc::clone(&seen);
        async move {
            let body = axum::body::to_bytes(request.into_body(), usize::MAX);
            got.body = String::from_utf8(body.await.unwrap().to_vec()).unwrap();
            seen.lock().unwrap().push(got);
            if status == StatusCode::OK && method == Method::DELETE {
                return StatusCode::NO_CONTENT.into_response();
            }
            let page = serde_json::json!({
                "items": [],
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 5 }
            });
            (status, axum::Json(page)).into_response()
        }
    })
}

/// The one request sent since the last call.
fn only(seen: &Requests) -> Seen {
    let mut requests = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(requests.len(), 1, "{requests:?}");
    requests.remove(0)
}

/// Against a server that is always unavailable a read is sent twice, up to the
/// attempts configured here, and a write once.
#[tokio::test]
async fn every_operation_sends_its_request_and_only_reads_are_retried() {
    let seen = Requests::default();
    let base = serve(capture(&seen, StatusCode::SERVICE_UNAVAILABLE)).await;
    let config = ClientConfig::new(base).with_retry(RetryConfig {
        max_attempts: 2,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
        multiplier: 1.0,
    });
    let api = ResourceGroupApiRestClient::new(config.clone()).unwrap();
    let reads = PlatformResourceGroupReadApiRestClient::new(config).unwrap();

    let ctx = &caller();
    let platform = &PlatformSecurityContext::outbound_marker();
    let query = &ODataQuery::default();
    let id = Uuid::from_u128(7);
    let family = gts_id!("cf.core.rg.group.v2~");
    let create = CreateGroupRequest::new(family, "G");
    let update = UpdateGroupRequest {
        name: "G".to_owned(),
        parent_id: None,
        metadata: None,
    };

    let mut operations = 0;
    macro_rules! sends {
        ($attempts:literal, $method:ident $path:expr, $call:expr) => {
            $call.await.expect_err("the server is unavailable");
            let requests = std::mem::take(&mut *seen.lock().unwrap());
            assert_eq!(requests.len(), $attempts, "{requests:?}");
            for request in requests {
                assert_eq!(request.method, Method::$method);
                assert_eq!(request.path, format!("/resource-group/v1{}", $path));
            }
            operations += 1;
        };
    }
    let (group, member) = (format!("/groups/{id}"), format!("/memberships/{id}"));
    sends!(1, POST "/groups", api.create_group(ctx, create));
    sends!(2, GET group, api.get_group(ctx, id));
    sends!(2, GET "/groups", api.list_groups(ctx, query));
    sends!(1, PUT group, api.update_group(ctx, id, update));
    sends!(1, DELETE group, api.delete_group(ctx, id));
    sends!(1, DELETE format!("{group}/cascade"), api.delete_group_cascade(ctx, id));
    sends!(2, GET format!("{group}/descendants"), api.get_group_descendants(ctx, id, query));
    sends!(2, GET format!("{group}/ancestors"), api.get_group_ancestors(ctx, id, query));
    sends!(1, POST format!("{member}/{family}/r"), api.add_membership(ctx, id, family, "r"));
    sends!(1, DELETE format!("{member}/{family}/r"), api.remove_membership(ctx, id, family, "r"));
    sends!(
        1,
        DELETE format!("{member}/type-family/{family}/r"),
        api.remove_resource_memberships(ctx, id, family, "r")
    );
    sends!(2, GET "/memberships", api.list_memberships(ctx, query));
    assert_eq!(
        operations,
        resource_group_api_rest_http_binding().methods.len()
    );

    operations = 0;
    let group = format!("/platform{group}");
    sends!(2, GET "/platform/groups", reads.list_groups(platform, query));
    sends!(2, GET group, reads.get_group(platform, id));
    sends!(
        2,
        GET format!("{group}/descendants"),
        reads.get_group_descendants(platform, id, query)
    );
    sends!(2, GET format!("{group}/ancestors"), reads.get_group_ancestors(platform, id, query));
    sends!(2, GET "/platform/memberships", reads.list_memberships(platform, query));
    assert_eq!(
        operations,
        platform_resource_group_read_api_rest_http_binding()
            .methods
            .len()
    );
}

/// The exact bodies: a create leaves out what is not set, an update always sends
/// all three fields, and no other write has a body.
#[tokio::test]
async fn writes_send_their_request_bodies() {
    let seen = Requests::default();
    let base = serve(capture(&seen, StatusCode::SERVICE_UNAVAILABLE)).await;
    let api = ResourceGroupApiRestClient::new(ClientConfig::new(base)).unwrap();
    let ctx = &caller();
    let id = Uuid::nil();
    let family = gts_id!("cf.core.rg.group.v2~");
    let metadata = Some(serde_json::json!({"k": [1, null]}));

    let minimal = CreateGroupRequest::new(family, "G");
    let full = minimal
        .clone()
        .with_id(Some(id))
        .with_parent_id(Some(id))
        .with_tenant_id(Some(id))
        .with_metadata(metadata.clone());
    let creates = [
        (minimal, format!(r#"{{"type":"{family}","name":"G"}}"#)),
        (
            full,
            format!(
                r#"{{"id":"{id}","type":"{family}","name":"G","parent_id":"{id}","tenant_id":"{id}","metadata":{{"k":[1,null]}}}}"#
            ),
        ),
    ];
    for (request, body) in creates {
        api.create_group(ctx, request).await.unwrap_err();
        assert_eq!(only(&seen).body, body);
    }

    let updates = [
        (
            None,
            None,
            r#"{"name":"G","parent_id":null,"metadata":null}"#.to_owned(),
        ),
        (
            Some(id),
            metadata,
            format!(r#"{{"name":"G","parent_id":"{id}","metadata":{{"k":[1,null]}}}}"#),
        ),
    ];
    for (parent_id, metadata, body) in updates {
        let request = UpdateGroupRequest {
            name: "G".to_owned(),
            parent_id,
            metadata,
        };
        api.update_group(ctx, id, request).await.unwrap_err();
        assert_eq!(only(&seen).body, body);
    }

    api.add_membership(ctx, id, family, "r").await.unwrap_err();
    assert_eq!(only(&seen).body, "");
    api.delete_group_cascade(ctx, id).await.unwrap_err();
    assert_eq!(only(&seen).body, "");
}

#[tokio::test]
async fn tenant_client_sends_the_wire_of_the_public_routes() {
    let seen = Requests::default();
    let base = serve(capture(&seen, StatusCode::OK)).await;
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
    let got = only(&seen);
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
    assert_eq!(
        only(&seen).path,
        format!("/resource-group/v1/memberships/{group}/type-family/{family}/a%2Fb%20c")
    );
}

#[tokio::test]
async fn platform_client_sends_the_internal_credential_only() {
    let seen = Requests::default();
    let base = serve(capture(&seen, StatusCode::OK)).await;
    let token = SecretString::from("platform-secret".to_owned());
    let client = PlatformResourceGroupReadApiRestClient::new(
        ClientConfig::new(base)
            .with_internal_token_provider(InternalTokenProvider::from_token(token.clone())),
    )
    .expect("client");

    client
        .get_group_descendants(
            &PlatformSecurityContext::outbound_marker(),
            Uuid::now_v7(),
            &ODataQuery::default(),
        )
        .await
        .expect("descendants");
    let got = only(&seen);
    assert_eq!(got.query, None, "an empty query sends no parameters");
    assert_eq!(got.internal_token.as_deref(), Some(token.expose_secret()));
    assert_eq!(
        got.authorization, None,
        "no tenant bearer on the platform plane"
    );
}
