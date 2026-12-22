//! REST projection of the account-management contract, checked at the SDK
//! level: the wire form the generated client produces for the hand-written
//! routes (method, path encoding, query, body, bearer), the decoding of the
//! route bodies into the contract types, and the RFC 9457 error mapping. The
//! route bodies served here are the ones the gear's DTOs produce, written out
//! as JSON. The gear's own test
//! (`account-management/tests/rest_contract_test.rs`) drives every route
//! through the real handlers.

#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use account_management_sdk as am;

use am::{
    AccountManagementApi, AccountManagementApiRestClient, CreateServiceAccountRequest,
    CreateTenantRequest, IdpUserPagination, IdpUserPatch, ListUsersQuery,
};
use axum::Router;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use gts::GtsTypeId;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_gts::gts_id;
use toolkit_odata::ast::{CompareOperator, Expr, Value as ODataValue};
use toolkit_odata::{ODataOrderBy, ODataQuery, OrderKey, SortDir};
use toolkit_security::SecurityContext;
use uuid::Uuid;

const BEARER: &str = "caller-bearer";
const TENANT_TYPE: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~");
const METADATA_TYPE: &str =
    gts_id!("cf.core.am.tenant_metadata.v1~vendor.app.metadata.branding.v1~");

#[resource_error(gts_id!("cf.core.am.tenant.v1~"))]
struct TenantResource;

/// What the capturing route received.
#[derive(Clone, Debug)]
struct Seen {
    method: http::Method,
    path: String,
    query: Option<String>,
    body: Option<Value>,
    authorization: Option<String>,
    /// Whether the request carried the in-process security-context header.
    secctx_bin: bool,
}

type Reply = Arc<dyn Fn() -> Response + Send + Sync>;

/// A route standing in for every AM route: records the request and answers
/// with the reply set for the next call. A request without the caller's
/// bearer is refused the way the route-auth stack refuses it.
struct Stub {
    seen: Arc<Mutex<Option<Seen>>>,
    reply: Arc<Mutex<Reply>>,
    client: AccountManagementApiRestClient,
}

impl Stub {
    async fn start() -> Self {
        let seen: Arc<Mutex<Option<Seen>>> = Arc::new(Mutex::new(None));
        let reply: Arc<Mutex<Reply>> = Arc::new(Mutex::new(Arc::new(|| {
            http::StatusCode::NO_CONTENT.into_response()
        })));
        let (seen_in, reply_in) = (Arc::clone(&seen), Arc::clone(&reply));
        let app = Router::new().fallback(move |request: Request| {
            let seen = Arc::clone(&seen_in);
            let reply = Arc::clone(&reply_in);
            async move {
                let (parts, body) = request.into_parts();
                let bytes = axum::body::to_bytes(body, 1 << 20).await.expect("body");
                let authorization = parts
                    .headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *seen.lock().unwrap() = Some(Seen {
                    method: parts.method.clone(),
                    path: parts.uri.path().to_owned(),
                    query: parts.uri.query().map(str::to_owned),
                    body: (!bytes.is_empty())
                        .then(|| serde_json::from_slice(&bytes).expect("a JSON body")),
                    authorization: authorization.clone(),
                    secctx_bin: parts.headers.contains_key("x-secctx-bin"),
                });
                // Fail the call outright, so a request whose `Seen` is never
                // taken is still checked.
                if parts.headers.contains_key("x-secctx-bin") {
                    return CanonicalError::internal("x-secctx-bin crossed the wire")
                        .create()
                        .into_response();
                }
                if authorization.as_deref() != Some(&format!("Bearer {BEARER}")) {
                    return CanonicalError::unauthenticated()
                        .with_reason("MISSING_CREDENTIALS")
                        .create()
                        .into_response();
                }
                let reply = Arc::clone(&*reply.lock().unwrap());
                reply()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        let client =
            AccountManagementApiRestClient::new(ClientConfig::new(format!("http://{addr}")))
                .expect("client");
        Self {
            seen,
            reply,
            client,
        }
    }

    fn answer(&self, status: http::StatusCode, body: Value) {
        *self.reply.lock().unwrap() =
            Arc::new(move || (status, axum::Json(body.clone())).into_response());
    }

    fn answer_with(&self, reply: impl Fn() -> Response + Send + Sync + 'static) {
        *self.reply.lock().unwrap() = Arc::new(reply);
    }

    /// The last request. Every request is checked here: the caller crosses
    /// the wire only as its bearer, never as a serialized security context.
    fn take(&self) -> Seen {
        let seen = self.seen.lock().unwrap().take().expect("a request");
        assert!(
            !seen.secctx_bin,
            "{} {} carried x-secctx-bin",
            seen.method, seen.path
        );
        seen
    }
}

fn caller() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(Uuid::from_u128(1))
        .bearer_token(SecretString::from(BEARER.to_owned()))
        .build()
        .expect("caller")
}

fn query_pairs(seen: &Seen) -> Vec<(String, String)> {
    serde_html_form::from_str(seen.query.as_deref().unwrap_or("")).expect("a form query")
}

/// A tenant body exactly as `TenantDto` serializes it.
fn tenant_body(id: Uuid, parent: Uuid) -> Value {
    json!({
        "id": id,
        "name": "acme",
        "status": "active",
        "tenant_type": TENANT_TYPE,
        "parent_id": parent,
        "self_managed": false,
        "depth": 1,
        "child_count": 0,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-02T00:00:00Z",
    })
}

#[tokio::test]
async fn tenant_methods_speak_the_tenant_routes() {
    let stub = Stub::start().await;
    let (parent, child) = (Uuid::now_v7(), Uuid::now_v7());

    // create: the body is the route's request DTO (no client-chosen id).
    stub.answer(http::StatusCode::CREATED, tenant_body(child, parent));
    let tenant = stub
        .client
        .create_tenant(
            &caller(),
            CreateTenantRequest::new(parent, "acme", GtsTypeId::new(TENANT_TYPE)),
        )
        .await
        .expect("create");
    let got = stub.take();
    assert_eq!(got.method, http::Method::POST);
    assert_eq!(got.path, "/account-management/v1/tenants");
    assert_eq!(
        got.body,
        Some(json!({
            "parent_id": parent,
            "name": "acme",
            "self_managed": false,
            "tenant_type": TENANT_TYPE,
        }))
    );
    assert_eq!(got.authorization.as_deref(), Some("Bearer caller-bearer"));
    assert_eq!(tenant.id.0, child);
    assert_eq!(
        tenant.tenant_type.as_deref(),
        Some(TENANT_TYPE),
        "the REST `tenant_type` key reaches the SDK field"
    );
    assert_eq!(tenant.parent_id.map(|p| p.0), Some(parent));

    // list_children: path-scoped parent, OData query on the URL.
    stub.answer(
        http::StatusCode::OK,
        json!({
            "items": [tenant_body(child, parent)],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 5 }
        }),
    );
    let query = ODataQuery::default()
        .with_filter(Expr::Compare(
            Box::new(Expr::Identifier("status".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(ODataValue::String("active".to_owned()))),
        ))
        .with_limit(5);
    let page = stub
        .client
        .list_children(&caller(), parent, &query)
        .await
        .expect("children");
    let got = stub.take();
    assert_eq!(got.method, http::Method::GET);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{parent}/children")
    );
    assert_eq!(
        query_pairs(&got),
        vec![
            ("$filter".to_owned(), "status eq 'active'".to_owned()),
            ("limit".to_owned(), "5".to_owned()),
        ]
    );
    assert_eq!(page.items.len(), 1);

    // update / suspend / unsuspend.
    stub.answer(http::StatusCode::OK, tenant_body(child, parent));
    stub.client
        .update_tenant(
            &caller(),
            child,
            am::UpdateTenantRequest::new().with_name("renamed"),
        )
        .await
        .expect("update");
    let got = stub.take();
    assert_eq!(got.method, http::Method::PATCH);
    assert_eq!(got.path, format!("/account-management/v1/tenants/{child}"));
    assert_eq!(got.body, Some(json!({ "name": "renamed" })));

    stub.client
        .suspend_tenant(&caller(), child)
        .await
        .expect("suspend");
    let got = stub.take();
    assert_eq!(got.method, http::Method::POST);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{child}/suspend")
    );
    assert_eq!(got.body, None);

    // delete answers 204 with no body.
    stub.answer_with(|| http::StatusCode::NO_CONTENT.into_response());
    stub.client
        .delete_tenant(&caller(), child)
        .await
        .expect("delete");
    let got = stub.take();
    assert_eq!(got.method, http::Method::DELETE);
    assert_eq!(got.path, format!("/account-management/v1/tenants/{child}"));
}

#[tokio::test]
async fn user_methods_speak_the_user_routes() {
    let stub = Stub::start().await;
    let tenant = Uuid::now_v7();
    let (a, b) = (Uuid::from_u128(0xA), Uuid::from_u128(0xB));
    let user_body = json!({ "id": a, "username": "ann", "email": "ann@example.com" });

    // get_user: the per-user GET added for the contract.
    stub.answer(http::StatusCode::OK, user_body.clone());
    let user = stub
        .client
        .get_user(&caller(), tenant, a)
        .await
        .expect("get user");
    let got = stub.take();
    assert_eq!(got.method, http::Method::GET);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/users/{a}")
    );
    assert_eq!(user.id, a);
    assert_eq!(user.email.as_deref(), Some("ann@example.com"));

    // list_users: the typed id-set filter becomes `$filter` text.
    stub.answer(
        http::StatusCode::OK,
        json!({
            "items": [user_body],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 2 }
        }),
    );
    let page = stub
        .client
        .list_users(
            &caller(),
            tenant,
            ListUsersQuery::with_ids([b, a]).expect("query"),
        )
        .await
        .expect("list users");
    let got = stub.take();
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/users")
    );
    assert_eq!(
        query_pairs(&got),
        vec![
            ("$filter".to_owned(), format!("id in ({a},{b})")),
            ("limit".to_owned(), "2".to_owned()),
        ]
    );
    assert_eq!(page.items.len(), 1);

    // A continuation sends the cursor and no `$orderby`; a first page sends
    // the order.
    let order = ODataOrderBy(vec![OrderKey {
        field: "username".to_owned(),
        dir: SortDir::Desc,
    }]);
    stub.client
        .list_users(
            &caller(),
            tenant,
            ListUsersQuery::new(IdpUserPagination::new(10, None).expect("pagination"))
                .with_order(order.clone()),
        )
        .await
        .expect("first page");
    assert_eq!(
        query_pairs(&stub.take()),
        vec![
            ("$orderby".to_owned(), "username desc".to_owned()),
            ("limit".to_owned(), "10".to_owned()),
        ]
    );
    stub.client
        .list_users(
            &caller(),
            tenant,
            ListUsersQuery::new(
                IdpUserPagination::new(10, Some("opaque-cursor".to_owned())).expect("pagination"),
            )
            .with_order(order),
        )
        .await
        .expect("next page");
    assert_eq!(
        query_pairs(&stub.take()),
        vec![
            ("cursor".to_owned(), "opaque-cursor".to_owned()),
            ("limit".to_owned(), "10".to_owned()),
        ]
    );

    // update_user: a JSON Merge Patch — omitted, cleared (null) and set.
    stub.answer(http::StatusCode::OK, json!({ "id": a, "username": "ann" }));
    let mut patch = IdpUserPatch::new()
        .with_email(None)
        .with_first_name(Some("Ann".to_owned()));
    patch = patch.with_password("s3cret", true);
    stub.client
        .update_user(&caller(), tenant, a, patch)
        .await
        .expect("update user");
    let got = stub.take();
    assert_eq!(got.method, http::Method::PATCH);
    assert_eq!(
        got.body,
        Some(json!({
            "email": null,
            "first_name": "Ann",
            "password": { "value": "s3cret", "temporary": true },
        }))
    );

    stub.answer_with(|| http::StatusCode::NO_CONTENT.into_response());
    stub.client
        .delete_user(&caller(), tenant, a)
        .await
        .expect("delete user");
    assert_eq!(stub.take().method, http::Method::DELETE);
}

#[tokio::test]
async fn service_account_methods_speak_the_service_account_routes() {
    let stub = Stub::start().await;
    let tenant = Uuid::now_v7();
    let subject = Uuid::now_v7();
    let credentials = json!({
        "client_id": "svc/a b",
        "client_secret": "the-secret",
        "token_url": "https://idp.example/token",
        "subject_id": subject,
    });

    stub.answer(http::StatusCode::CREATED, credentials.clone());
    let created = stub
        .client
        .create_service_account(
            &caller(),
            tenant,
            CreateServiceAccountRequest::new("ci", vec!["platform.read".to_owned()]),
        )
        .await
        .expect("create");
    let got = stub.take();
    assert_eq!(got.method, http::Method::POST);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/service-accounts")
    );
    assert_eq!(
        got.body,
        Some(json!({ "name": "ci", "scopes": ["platform.read"] }))
    );
    assert_eq!(created.client_secret.expose_secret(), "the-secret");
    assert_eq!(created.subject_id, subject);

    stub.answer(
        http::StatusCode::OK,
        json!({ "service_accounts": [
            { "client_id": "svc/a b", "name": "ci", "enabled": true, "scopes": ["platform.read"] }
        ]}),
    );
    let listed = stub
        .client
        .list_service_accounts(&caller(), tenant)
        .await
        .expect("list");
    assert_eq!(listed.service_accounts.len(), 1);
    assert_eq!(listed.service_accounts[0].name, "ci");

    // The opaque client id is one percent-encoded path segment.
    stub.answer(http::StatusCode::OK, credentials);
    stub.client
        .rotate_service_account_secret(&caller(), tenant, "svc/a b")
        .await
        .expect("rotate");
    let got = stub.take();
    assert_eq!(got.method, http::Method::POST);
    assert_eq!(
        got.path,
        format!(
            "/account-management/v1/tenants/{tenant}/service-accounts/svc%2Fa%20b/rotate-secret"
        )
    );
    assert_eq!(got.body, None);

    stub.answer_with(|| http::StatusCode::NO_CONTENT.into_response());
    stub.client
        .revoke_service_account(&caller(), tenant, "svc/a b")
        .await
        .expect("revoke");
    let got = stub.take();
    assert_eq!(got.method, http::Method::DELETE);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/service-accounts/svc%2Fa%20b")
    );
}

#[tokio::test]
async fn metadata_methods_speak_the_metadata_routes() {
    let stub = Stub::start().await;
    let tenant = Uuid::now_v7();
    let type_id = GtsTypeId::new(METADATA_TYPE);
    let entry_body = json!({
        "tenant_id": tenant,
        "type_id": METADATA_TYPE,
        "value": { "theme": "dark" },
        "updated_at": "2026-01-01T00:00:00Z",
    });

    // upsert: PUT with the bare value as the body.
    stub.answer(http::StatusCode::OK, entry_body.clone());
    let entry = stub
        .client
        .upsert_metadata(
            &caller(),
            tenant,
            type_id.clone(),
            json!({ "theme": "dark" }),
        )
        .await
        .expect("upsert");
    let got = stub.take();
    assert_eq!(got.method, http::Method::PUT);
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/metadata/{METADATA_TYPE}")
    );
    assert_eq!(got.body, Some(json!({ "theme": "dark" })));
    assert_eq!(entry.type_id, type_id);
    assert_eq!(entry.value, json!({ "theme": "dark" }));

    stub.client
        .get_metadata(&caller(), tenant, type_id.clone())
        .await
        .expect("get");
    assert_eq!(stub.take().method, http::Method::GET);

    stub.answer(
        http::StatusCode::OK,
        json!({ "tenant_id": tenant, "type_id": METADATA_TYPE, "resolved": false }),
    );
    let resolved = stub
        .client
        .resolve_metadata(&caller(), tenant, type_id.clone())
        .await
        .expect("resolve");
    let got = stub.take();
    assert_eq!(
        got.path,
        format!("/account-management/v1/tenants/{tenant}/metadata/{METADATA_TYPE}/resolved")
    );
    assert!(!resolved.resolved);
    assert_eq!(resolved.value, None);

    stub.answer(
        http::StatusCode::OK,
        json!({
            "items": [entry_body],
            "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 50 }
        }),
    );
    let page = stub
        .client
        .list_metadata(&caller(), tenant, &ODataQuery::default())
        .await
        .expect("list");
    let got = stub.take();
    assert_eq!(got.query, None, "an empty query sends no parameters");
    assert_eq!(page.items.len(), 1);

    stub.answer_with(|| http::StatusCode::NO_CONTENT.into_response());
    stub.client
        .delete_metadata(&caller(), tenant, type_id)
        .await
        .expect("delete");
    assert_eq!(stub.take().method, http::Method::DELETE);
}

#[tokio::test]
async fn errors_come_back_as_the_same_canonical_variant() {
    let stub = Stub::start().await;
    let missing = Uuid::now_v7();
    stub.answer_with(move || {
        TenantResource::not_found(format!("tenant {missing} not found"))
            .with_resource(missing.to_string())
            .create()
            .into_response()
    });
    let err = stub
        .client
        .get_tenant(&caller(), missing)
        .await
        .unwrap_err();
    match &err {
        CanonicalError::NotFound { .. } => {
            assert_eq!(err.resource_name(), Some(missing.to_string().as_str()));
            assert_eq!(err.resource_type(), Some(gts_id!("cf.core.am.tenant.v1~")));
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    // A context without a bearer sends none, and the route refuses it.
    let err = stub
        .client
        .get_tenant(&SecurityContext::anonymous(), missing)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "got {err:?}"
    );
    assert_eq!(stub.take().authorization, None);
}

#[test]
fn a_filter_without_an_odata_spelling_fails_before_sending() {
    // An empty `and` has no `$filter` text; serializing refuses it.
    let query = ListUsersQuery::new(IdpUserPagination::default())
        .with_filter(toolkit_odata::filter::FilterNode::and(Vec::new()));
    assert!(serde_html_form::to_string(&query).is_err());
}
