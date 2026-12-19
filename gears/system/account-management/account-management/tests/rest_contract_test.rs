//! Remote binding of the account-management contract (#6283).
//!
//! The gear's real REST routes run on a real TCP listener behind the
//! production route-auth stack (`layer_route_auth`, with the policy derived
//! from the registered operation specs), over `SQLite`. The generated
//! `AccountManagementApiRestClient` drives them the way an out-of-process
//! consumer would, and every answer is compared with what the in-process
//! client (`AccountManagementClientImpl`) returns for the same call:
//!
//! - every contract method reaches its route and decodes into the same
//!   contract value as the local call;
//! - the caller's bearer travels with every call and the server rebuilds the
//!   caller from it, so the tenant scope is decided by the bearer, not by
//!   anything else the client sends;
//! - a context without a bearer is refused as `Unauthenticated`;
//! - domain failures come back as the same typed `CanonicalError`.
//!
//! Server and client share one test process: the listener is real, the
//! processes are not. The scenarios move onto the shared multi-process
//! harness once an account-management binary exists (#6283 follow-up).

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::doc_markdown
)]

mod common;

use std::sync::Arc;

use account_management::AccountManagementClientImpl;
use account_management::domain::metadata::registry::InheritancePolicy;
use account_management_sdk::{
    AccountManagementApi, AccountManagementApiRestClient, CreateServiceAccountRequest,
    CreateTenantRequest, IdpNewUser, IdpUserPagination, IdpUserPatch, ListUsersQuery,
    UpdateTenantRequest,
};
use axum::Router;
use gts::GtsTypeId;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_http_middleware::{RouteAuthPolicy, layer_route_auth};
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, OrderKey, SortDir};
use toolkit_security::{AuthNError, BearerAuthenticator, DynBearerAuthenticator, SecurityContext};
use uuid::Uuid;

use common::*;

const BEARER_A: &str = "am-test-bearer-tenant-a";
const BEARER_B: &str = "am-test-bearer-tenant-b";
const ROOT: Uuid = Uuid::from_u128(0x1);
const TENANT_A: Uuid = Uuid::from_u128(0xA);
const TENANT_B: Uuid = Uuid::from_u128(0xB);

/// Maps each test bearer to the tenant it is scoped to (two siblings under
/// the platform root); every other
/// token is invalid. `mock_enforcer` scopes reads to the subtree of the
/// caller's `subject_tenant_id`, so the bearer alone decides what a remote
/// caller can see.
struct StubBearer;

impl BearerAuthenticator for StubBearer {
    async fn authenticate(&self, token: &str) -> Result<SecurityContext, AuthNError> {
        let tenant = match token {
            BEARER_A => TENANT_A,
            BEARER_B => TENANT_B,
            _ => return Err(AuthNError::InvalidToken),
        };
        Ok(SecurityContext::builder()
            .subject_id(Uuid::from_u128(0xCAFE))
            .subject_tenant_id(tenant)
            .bearer_token(SecretString::from(token.to_owned()))
            .build()
            .expect("a tenant context"))
    }
}

struct Served {
    remote: AccountManagementApiRestClient,
    local:
        AccountManagementClientImpl<account_management::infra::storage::repo_impl::TenantRepoImpl>,
    _harness: Harness,
}

async fn serve() -> Served {
    let harness = setup_sqlite().await.expect("sqlite");
    seed_root(&harness, ROOT).await;
    seed_active_child(&harness, TENANT_A, ROOT, "tenant-a", 1).await;
    seed_active_child(&harness, TENANT_B, ROOT, "tenant-b", 1).await;
    let services = build_services_full(
        &harness,
        fake_idp(),
        metadata_registry_with(vec![(
            GtsTypeId::new(REGISTERED_METADATA_SCHEMA),
            InheritancePolicy::OverrideOnly,
        )]),
        types_registry_for_users(),
    );

    let openapi = OpenApiRegistryImpl::new();
    let router = account_management::api::rest::routes::register_routes(
        Router::new(),
        &openapi,
        Arc::clone(&services.tenant_service),
        Arc::clone(&services.metadata_service),
        Arc::clone(&services.user_service),
        Arc::clone(&services.service_account_service),
        Arc::clone(&services.conversion_service),
    );
    let policy: RouteAuthPolicy = openapi
        .operation_specs
        .iter()
        .map(|entry| {
            let spec = entry.value();
            (spec.method.clone(), spec.path.clone(), spec.auth)
        })
        .collect();
    let app = layer_route_auth(
        router,
        policy,
        Some(DynBearerAuthenticator::new(StubBearer)),
        None,
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let addr = listener.local_addr().expect("a bound address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    Served {
        remote: AccountManagementApiRestClient::new(ClientConfig::new(format!("http://{addr}")))
            .expect("a REST client"),
        local: AccountManagementClientImpl::new(
            Arc::clone(&services.tenant_service),
            Arc::clone(&services.user_service),
            Arc::clone(&services.service_account_service),
            Arc::clone(&services.metadata_service),
        ),
        _harness: harness,
    }
}

/// A caller context as a consumer process holds it: identity plus the bearer
/// it received. Only the bearer crosses the wire, so the tenant set here is
/// deliberately a third one the server never sees.
fn caller(bearer: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(Uuid::from_u128(0xDEAD))
        .bearer_token(SecretString::from(bearer.to_owned()))
        .build()
        .expect("a caller context")
}

/// The context the in-process client is called with: the one the server
/// rebuilds from `BEARER_A`.
fn local_a() -> SecurityContext {
    ctx_for(TENANT_A)
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).expect("serializable")
}

fn tenant_type() -> GtsTypeId {
    GtsTypeId::new(HARNESS_TENANT_TYPE_ID)
}

#[tokio::test]
async fn tenant_methods_round_trip_and_match_the_local_client() {
    let s = serve().await;
    let a = caller(BEARER_A);

    let created = s
        .remote
        .create_tenant(
            &a,
            CreateTenantRequest::new(TENANT_A, "acme", tenant_type())
                .with_provisioning_metadata(json!({ "region": "eu" })),
        )
        .await
        .expect("create over REST");
    let child = created.id.0;
    assert_eq!(created.parent_id.map(|p| p.0), Some(TENANT_A));
    assert_eq!(created.name, "acme");
    assert_eq!(created.tenant_type.as_deref(), Some(HARNESS_TENANT_TYPE_ID));

    let remote = s.remote.get_tenant(&a, child).await.expect("get over REST");
    let local = s
        .local
        .get_tenant(&local_a(), child)
        .await
        .expect("local get");
    assert_eq!(json(&remote), json(&local));

    let query = ODataQuery::default()
        .with_filter(Expr::Compare(
            Box::new(Expr::Identifier("status".to_owned())),
            CompareOperator::Eq,
            Box::new(Expr::Value(Value::String("active".to_owned()))),
        ))
        .with_limit(10);
    let remote = s
        .remote
        .list_children(&a, TENANT_A, &query)
        .await
        .expect("children over REST");
    let local = s
        .local
        .list_children(&local_a(), TENANT_A, &query)
        .await
        .expect("local children");
    assert_eq!(remote.items.len(), 1);
    assert_eq!(json(&remote.items), json(&local.items));

    let remote = s
        .remote
        .update_tenant(&a, child, UpdateTenantRequest::new().with_name("acme 2"))
        .await
        .expect("update over REST");
    assert_eq!(remote.name, "acme 2");
    assert_eq!(
        json(&remote),
        json(&s.local.get_tenant(&local_a(), child).await.unwrap())
    );

    let suspended = s
        .remote
        .suspend_tenant(&a, child)
        .await
        .expect("suspend over REST");
    assert_eq!(json(&suspended.status), json(&"suspended"));
    let active = s
        .remote
        .unsuspend_tenant(&a, child)
        .await
        .expect("unsuspend over REST");
    assert_eq!(json(&active.status), json(&"active"));

    s.remote
        .delete_tenant(&a, child)
        .await
        .expect("delete over REST");
    // Delete is a soft delete: the row stays readable with status `deleted`.
    let remote = s
        .remote
        .get_tenant(&a, child)
        .await
        .expect("get after delete");
    assert_eq!(json(&remote.status), json(&"deleted"));
    assert_eq!(
        json(&remote),
        json(&s.local.get_tenant(&local_a(), child).await.unwrap())
    );
}

#[tokio::test]
async fn user_methods_round_trip_and_match_the_local_client() {
    let s = serve().await;
    let a = caller(BEARER_A);

    let ann = s
        .remote
        .create_user(
            &a,
            TENANT_A,
            IdpNewUser::new("ann").with_email("ann@example.com"),
        )
        .await
        .expect("create user over REST");
    s.remote
        .create_user(&a, TENANT_A, IdpNewUser::new("bob"))
        .await
        .expect("create a second user");

    let remote = s
        .remote
        .get_user(&a, TENANT_A, ann.id)
        .await
        .expect("get user over REST");
    let local = s
        .local
        .get_user(&local_a(), TENANT_A, ann.id)
        .await
        .expect("local get user");
    assert_eq!(json(&remote), json(&local));
    assert_eq!(remote.email.as_deref(), Some("ann@example.com"));

    let remote = s
        .remote
        .list_users(&a, TENANT_A, ListUsersQuery::with_id(ann.id))
        .await
        .expect("filtered list over REST");
    assert_eq!(remote.items.len(), 1);
    assert_eq!(remote.items[0].id, ann.id);

    let remote = s
        .remote
        .list_users(&a, TENANT_A, ListUsersQuery::default())
        .await
        .expect("list over REST");
    let local = s
        .local
        .list_users(&local_a(), TENANT_A, ListUsersQuery::default())
        .await
        .expect("local list");
    assert_eq!(remote.items.len(), 2);
    assert_eq!(json(&remote.items), json(&local.items));

    let updated = s
        .remote
        .update_user(
            &a,
            TENANT_A,
            ann.id,
            IdpUserPatch::new()
                .with_email(None)
                .with_display_name(Some("Ann".to_owned())),
        )
        .await
        .expect("update over REST");
    assert_eq!(updated.email, None, "a null in the merge patch clears");
    assert_eq!(updated.display_name.as_deref(), Some("Ann"));

    s.remote
        .delete_user(&a, TENANT_A, ann.id)
        .await
        .expect("delete over REST");
    let err = s.remote.get_user(&a, TENANT_A, ann.id).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "a deleted user is 404 on the per-user GET, got {err:?}"
    );
}

#[tokio::test]
async fn service_account_methods_round_trip_and_match_the_local_client() {
    let s = serve().await;
    let a = caller(BEARER_A);

    let created = s
        .remote
        .create_service_account(
            &a,
            TENANT_A,
            CreateServiceAccountRequest::new("ci", vec!["platform.read".to_owned()]),
        )
        .await
        .expect("create over REST");
    assert_eq!(created.client_secret.expose_secret(), FAKE_CLIENT_SECRET);

    let remote = s
        .remote
        .list_service_accounts(&a, TENANT_A)
        .await
        .expect("list over REST");
    let local = s
        .local
        .list_service_accounts(&local_a(), TENANT_A)
        .await
        .expect("local list");
    assert_eq!(remote.service_accounts.len(), 1);
    assert_eq!(json(&remote), json(&local));
    assert_eq!(remote.service_accounts[0].client_id, created.client_id);

    let rotated = s
        .remote
        .rotate_service_account_secret(&a, TENANT_A, &created.client_id)
        .await
        .expect("rotate over REST");
    assert_eq!(rotated.client_id, created.client_id);

    s.remote
        .revoke_service_account(&a, TENANT_A, &created.client_id)
        .await
        .expect("revoke over REST");
    assert!(
        s.remote
            .list_service_accounts(&a, TENANT_A)
            .await
            .expect("list after revoke")
            .service_accounts
            .is_empty()
    );
}

#[tokio::test]
async fn metadata_methods_round_trip_and_match_the_local_client() {
    let s = serve().await;
    let a = caller(BEARER_A);
    let type_id = GtsTypeId::new(REGISTERED_METADATA_SCHEMA);

    let written = s
        .remote
        .upsert_metadata(&a, TENANT_A, type_id.clone(), json!({ "enabled": true }))
        .await
        .expect("upsert over REST");
    assert_eq!(written.type_id, type_id);
    assert_eq!(written.value, json!({ "enabled": true }));

    let remote = s
        .remote
        .get_metadata(&a, TENANT_A, type_id.clone())
        .await
        .expect("get over REST");
    let local = s
        .local
        .get_metadata(&local_a(), TENANT_A, type_id.clone())
        .await
        .expect("local get");
    assert_eq!(json(&remote), json(&local));

    let remote = s
        .remote
        .resolve_metadata(&a, TENANT_A, type_id.clone())
        .await
        .expect("resolve over REST");
    let local = s
        .local
        .resolve_metadata(&local_a(), TENANT_A, type_id.clone())
        .await
        .expect("local resolve");
    assert!(remote.resolved);
    assert_eq!(json(&remote), json(&local));

    let remote = s
        .remote
        .list_metadata(&a, TENANT_A, &ODataQuery::default())
        .await
        .expect("list over REST");
    let local = s
        .local
        .list_metadata(&local_a(), TENANT_A, &ODataQuery::default())
        .await
        .expect("local list");
    assert_eq!(remote.items.len(), 1);
    assert_eq!(json(&remote.items), json(&local.items));

    s.remote
        .delete_metadata(&a, TENANT_A, type_id.clone())
        .await
        .expect("delete over REST");
    let unresolved = s
        .remote
        .resolve_metadata(&a, TENANT_A, type_id)
        .await
        .expect("resolve after delete");
    assert!(!unresolved.resolved);
    assert_eq!(unresolved.value, None);
}

#[tokio::test]
async fn the_bearer_decides_the_tenant_scope() {
    let s = serve().await;
    let child = s
        .remote
        .create_tenant(
            &caller(BEARER_A),
            CreateTenantRequest::new(TENANT_A, "only-in-a", tenant_type()),
        )
        .await
        .expect("create in A")
        .id
        .0;

    // The same call with B's bearer cannot see A's subtree. The caller's
    // in-process `subject_tenant_id` never reaches the server.
    let err = s
        .remote
        .get_tenant(&caller(BEARER_B), child)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "tenant B does not see tenant A's child, got {err:?}"
    );
    let a_children = s
        .remote
        .list_children(&caller(BEARER_A), TENANT_A, &ODataQuery::default())
        .await
        .expect("A lists its own children");
    assert_eq!(a_children.items.len(), 1);
    let err = s
        .remote
        .list_children(&caller(BEARER_B), TENANT_A, &ODataQuery::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "B cannot list A's children, got {err:?}"
    );
    // A create is authorized by the PDP decision on the parent; the harness
    // PDP permits every action, so cross-tenant creates are not probed here.
    let b_children = s
        .remote
        .list_children(&caller(BEARER_B), TENANT_B, &ODataQuery::default())
        .await
        .expect("B lists its own children");
    assert!(b_children.items.is_empty());
}

#[tokio::test]
async fn missing_or_invalid_bearer_is_unauthenticated() {
    let s = serve().await;
    // A system context built in code carries no bearer, so it cannot cross
    // the process boundary (the known gap of AM's internal actors).
    let system = ctx_for(TENANT_A);
    let err = s.remote.get_tenant(&system, TENANT_A).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "no bearer, got {err:?}"
    );
    let err = s
        .remote
        .get_tenant(&caller("not-a-known-token"), TENANT_A)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "an invalid bearer, got {err:?}"
    );
}

#[tokio::test]
async fn domain_errors_come_back_as_the_same_canonical_variant() {
    let s = serve().await;
    let a = caller(BEARER_A);
    let missing = Uuid::now_v7();

    let remote = s.remote.get_tenant(&a, missing).await.unwrap_err();
    let local = s.local.get_tenant(&local_a(), missing).await.unwrap_err();
    assert!(
        matches!(remote, CanonicalError::NotFound { .. }),
        "{remote:?}"
    );
    assert_eq!(remote.status_code(), local.status_code());
    assert_eq!(remote.resource_type(), local.resource_type());
    assert_eq!(remote.resource_name(), local.resource_name());

    // An unregistered metadata schema keeps its own 404 identity.
    let unregistered = GtsTypeId::new(UNREGISTERED_METADATA_SCHEMA);
    let remote = s
        .remote
        .get_metadata(&a, TENANT_A, unregistered.clone())
        .await
        .unwrap_err();
    let local = s
        .local
        .get_metadata(&local_a(), TENANT_A, unregistered)
        .await
        .unwrap_err();
    assert_eq!(remote.status_code(), local.status_code());
    assert_eq!(remote.resource_type(), local.resource_type());

    // A rejected create (bad name) is a validation failure on both paths.
    let bad = CreateTenantRequest::new(TENANT_A, "   ", tenant_type());
    let remote = s.remote.create_tenant(&a, bad.clone()).await.unwrap_err();
    let local = s.local.create_tenant(&local_a(), bad).await.unwrap_err();
    assert_eq!(remote.status_code(), 400, "{remote:?}");
    assert_eq!(remote.status_code(), local.status_code());
}

#[tokio::test]
async fn the_largest_id_set_lookup_fits_the_server_filter_limit() {
    let s = serve().await;
    let a = caller(BEARER_A);
    // `ListUsersQuery::with_ids` accepts up to the AM page maximum; that many
    // UUIDs must still pass the REST server's `$filter` length limit.
    let ids: Vec<Uuid> = (0..200u128).map(|n| Uuid::from_u128(0x1000 + n)).collect();
    let page = s
        .remote
        .list_users(
            &a,
            TENANT_A,
            ListUsersQuery::with_ids(ids).expect("200 ids"),
        )
        .await
        .expect("a 200-id lookup is accepted over REST");
    assert!(page.items.is_empty());
}

#[tokio::test]
async fn pagination_order_and_full_patches_survive_the_wire() {
    let s = serve().await;
    let a = caller(BEARER_A);

    // Tenant children, drained two at a time by following `next_cursor`: the
    // continuation request carries only the cursor and the limit.
    let mut created = Vec::new();
    for name in ["c1", "c2", "c3"] {
        created.push(
            s.remote
                .create_tenant(&a, CreateTenantRequest::new(TENANT_A, name, tenant_type()))
                .await
                .expect("create a child")
                .id
                .0,
        );
    }
    let mut query = ODataQuery::default().with_limit(2);
    let mut seen = Vec::new();
    for page_no in 0.. {
        assert!(page_no < 5, "pagination does not terminate");
        let page = s
            .remote
            .list_children(&a, TENANT_A, &query)
            .await
            .expect("a page of children over REST");
        assert!(page.items.len() <= 2);
        seen.extend(page.items.iter().map(|t| t.id.0));
        match page.page_info.next_cursor {
            Some(cursor) => {
                query = query.with_cursor(CursorV1::decode(&cursor).expect("a cursor"));
            }
            None => break,
        }
    }
    seen.sort();
    created.sort();
    assert_eq!(seen, created, "every child exactly once");

    // Users: `$orderby` and `limit` reach the route and pass its whitelist.
    // (A user continuation is not driven here: the REST route accepts only
    // a `CursorV1` cursor, which the real IdP plugins emit, while the test
    // IdP fake pages with decimal offsets.)
    for username in ["ann", "bob", "cid"] {
        s.remote
            .create_user(&a, TENANT_A, IdpNewUser::new(username))
            .await
            .expect("create a user");
    }
    let order = ODataOrderBy(vec![OrderKey {
        field: "username".to_owned(),
        dir: SortDir::Desc,
    }]);
    let first = s
        .remote
        .list_users(
            &a,
            TENANT_A,
            ListUsersQuery::new(IdpUserPagination::new(2, None).expect("pagination"))
                .with_order(order),
        )
        .await
        .expect("an ordered first page over REST");
    assert_eq!(first.items.len(), 2);
    assert!(
        first.page_info.next_cursor.is_some(),
        "a third user remains"
    );
    let all = s
        .remote
        .list_users(&a, TENANT_A, ListUsersQuery::default())
        .await
        .expect("all users");
    let mut names: Vec<_> = all.items.iter().map(|u| u.username.clone()).collect();
    names.sort();
    assert_eq!(names, ["ann", "bob", "cid"]);

    // A patch that renames and sets a password reaches the route's DTO.
    let bob = all
        .items
        .iter()
        .find(|u| u.username == "bob")
        .expect("bob")
        .id;
    let renamed = s
        .remote
        .update_user(
            &a,
            TENANT_A,
            bob,
            IdpUserPatch::new()
                .with_username("robert")
                .with_password("n3w-secret", true),
        )
        .await
        .expect("rename and password over REST");
    assert_eq!(renamed.username, "robert");
}

/// What a bearer of another tenant gets for a resource of tenant A: an
/// error that reveals nothing, never the data and never `Unauthenticated`.
fn assert_hidden<T: std::fmt::Debug>(what: &str, result: Result<T, CanonicalError>) {
    match result {
        Err(CanonicalError::NotFound { .. } | CanonicalError::PermissionDenied { .. }) => {}
        other => panic!("{what}: tenant B must not see tenant A's resource, got {other:?}"),
    }
}

#[tokio::test]
async fn a_bearer_of_another_tenant_sees_none_of_tenant_a_resources() {
    let s = serve().await;
    let a = caller(BEARER_A);
    let b = caller(BEARER_B);
    let type_id = GtsTypeId::new(REGISTERED_METADATA_SCHEMA);

    let user = s
        .remote
        .create_user(&a, TENANT_A, IdpNewUser::new("ann"))
        .await
        .expect("a user in A");
    let account = s
        .remote
        .create_service_account(&a, TENANT_A, CreateServiceAccountRequest::new("ci", vec![]))
        .await
        .expect("a service account in A");
    s.remote
        .upsert_metadata(&a, TENANT_A, type_id.clone(), json!({ "enabled": true }))
        .await
        .expect("metadata in A");

    // Users.
    assert_hidden(
        "list_users",
        s.remote
            .list_users(&b, TENANT_A, ListUsersQuery::default())
            .await,
    );
    assert_hidden("get_user", s.remote.get_user(&b, TENANT_A, user.id).await);
    // Service accounts.
    assert_hidden(
        "list_service_accounts",
        s.remote.list_service_accounts(&b, TENANT_A).await,
    );
    assert_hidden(
        "rotate_service_account_secret",
        s.remote
            .rotate_service_account_secret(&b, TENANT_A, &account.client_id)
            .await,
    );
    // Metadata.
    assert_hidden(
        "get_metadata",
        s.remote.get_metadata(&b, TENANT_A, type_id.clone()).await,
    );
    assert_hidden(
        "resolve_metadata",
        s.remote
            .resolve_metadata(&b, TENANT_A, type_id.clone())
            .await,
    );
    assert_hidden(
        "list_metadata",
        s.remote
            .list_metadata(&b, TENANT_A, &ODataQuery::default())
            .await,
    );

    // Tenant A's resources are intact after B's attempts.
    assert_eq!(
        s.remote
            .list_service_accounts(&a, TENANT_A)
            .await
            .expect("A lists its accounts")
            .service_accounts[0]
            .client_id,
        account.client_id
    );
    assert!(
        s.remote
            .resolve_metadata(&a, TENANT_A, type_id)
            .await
            .expect("A resolves its metadata")
            .resolved
    );
}

#[tokio::test]
async fn an_unlimited_listing_has_the_same_page_size_locally_and_remotely() {
    let s = serve().await;
    let a = caller(BEARER_A);
    let remote = s
        .remote
        .list_children(&a, TENANT_A, &ODataQuery::default())
        .await
        .expect("remote children");
    let local = s
        .local
        .list_children(&local_a(), TENANT_A, &ODataQuery::default())
        .await
        .expect("local children");
    assert_eq!(remote.page_info.limit, local.page_info.limit);
    let remote = s
        .remote
        .list_metadata(&a, TENANT_A, &ODataQuery::default())
        .await
        .expect("remote metadata");
    let local = s
        .local
        .list_metadata(&local_a(), TENANT_A, &ODataQuery::default())
        .await
        .expect("local metadata");
    assert_eq!(remote.page_info.limit, local.page_info.limit);
}
