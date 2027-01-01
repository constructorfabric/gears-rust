#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]
//! Remote binding of the resource-group contracts (#6284).
//!
//! The gear's real REST routes (hand-written and generated) run on a real TCP
//! listener behind the production route-auth stack (`layer_route_auth`, with
//! the policy derived from the registered operation specs), over `SQLite`.
//! The generated `ResourceGroupApiRestClient` and
//! `PlatformResourceGroupReadApiRestClient` drive them the way an
//! out-of-process consumer would:
//!
//! - tenant plane: the caller's bearer travels with every call and the server
//!   rebuilds the caller from it (tenant isolation holds over the wire);
//! - platform plane: the internal credential admits unscoped reads, a missing
//!   or wrong one is refused, a tenant bearer never reaches those routes;
//! - `ODataQuery` values built in code (filters, limits, cursors) survive the
//!   wire, so cursor pagination drains as it does in process;
//! - domain failures come back as the same typed `CanonicalError`.
//!
//! Server and client share one test process: the listener is real, the
//! processes are not. `multi_process_test.rs` runs the gear in a process of
//! its own, mounted by the real out-of-process host.

mod common;

use std::sync::Arc;

use axum::Router;
use resource_group::domain::rg_service::RgService;
use resource_group_sdk::odata::{GroupFilterField, HierarchyFilterField, MembershipFilterField};
use resource_group_sdk::rest::register_resource_group_api_rest_routes;
use resource_group_sdk::{
    CreateGroupRequest, PlatformResourceGroupReadApi, PlatformResourceGroupReadApiRestClient,
    ResourceGroupApi, ResourceGroupApiRestClient, UpdateGroupRequest,
};
use secrecy::SecretString;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, InternalTokenProvider};
use toolkit_http_middleware::{RouteAuthPolicy, layer_route_auth};
use toolkit_odata::ast::{CompareOperator, Expr, Value};
use toolkit_odata::filter::FilterField;
use toolkit_odata::{CursorV1, ODataQuery, Page};
use toolkit_security::{
    AuthNError, BearerAuthenticator, DynBearerAuthenticator, DynInternalAuthenticator,
    PlatformSecurityContext, SecurityContext, SharedSecretInternalAuthenticator,
};
use uuid::Uuid;

const INTERNAL_TOKEN: &str = "rg-test-internal-token";
const BEARER_A: &str = "rg-test-bearer-tenant-a";
const BEARER_B: &str = "rg-test-bearer-tenant-b";
const TENANT_A: Uuid = Uuid::from_u128(0xA);
const TENANT_B: Uuid = Uuid::from_u128(0xB);

/// Maps each test bearer to its tenant; every other token is invalid.
struct StubBearer;

impl BearerAuthenticator for StubBearer {
    async fn authenticate(&self, token: &str) -> Result<SecurityContext, AuthNError> {
        let tenant = match token {
            BEARER_A => TENANT_A,
            BEARER_B => TENANT_B,
            _ => return Err(AuthNError::InvalidToken),
        };
        Ok(SecurityContext::builder()
            .subject_id(Uuid::now_v7())
            .subject_tenant_id(tenant)
            .bearer_token(SecretString::from(token.to_owned()))
            .build()
            .expect("a tenant context"))
    }
}

struct Served {
    base_url: String,
    addr: std::net::SocketAddr,
}

async fn serve() -> Served {
    let db = common::test_db().await;
    let group_service = Arc::new(common::make_group_service(db.clone()));
    let membership_service = Arc::new(common::make_membership_service(db));

    let openapi = OpenApiRegistryImpl::new();
    let router =
        common::register_routes(Router::new(), &openapi, group_service, membership_service);
    let policy: RouteAuthPolicy = openapi
        .operation_specs
        .iter()
        .map(|entry| {
            let spec = entry.value();
            (spec.method.clone(), spec.path.clone(), spec.auth)
        })
        .collect();
    let internal = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(INTERNAL_TOKEN.to_owned()),
        "rg-test".to_owned(),
    )
    .expect("a usable shared secret");
    let app = layer_route_auth(
        router,
        policy,
        Some(DynBearerAuthenticator::new(StubBearer)),
        Some(DynInternalAuthenticator::new(internal)),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a local port");
    let addr = listener.local_addr().expect("a bound address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    Served {
        base_url: format!("http://{addr}"),
        addr,
    }
}

/// The SDK can register the cascade deletion for other hosts. It is the same
/// operation as the gear's own, down to the published description.
#[tokio::test]
async fn the_sdks_cascade_registrar_matches_the_gears_route() {
    let db = common::test_db().await;
    let groups = Arc::new(common::make_group_service(db.clone()));
    let memberships = Arc::new(common::make_membership_service(db));
    let api = Arc::new(RgService::new(groups.clone(), memberships.clone()));

    let gear = OpenApiRegistryImpl::new();
    drop(common::register_routes(
        Router::new(),
        &gear,
        groups,
        memberships,
    ));
    let sdk = OpenApiRegistryImpl::new();
    drop(register_resource_group_api_rest_routes(
        Router::new(),
        &sdk,
        api,
    ));

    let cascade = |openapi: &OpenApiRegistryImpl| {
        let document = openapi
            .build_openapi(&OpenApiInfo::default())
            .expect("a document");
        let mut document = serde_json::to_value(document).expect("JSON");
        document["paths"]["/resource-group/v1/groups/{group_id}/cascade"].take()
    };
    let published = cascade(&gear);
    assert!(published["delete"].is_object(), "{published}");
    assert_eq!(cascade(&sdk), published);
}

fn tenant_client(served: &Served) -> ResourceGroupApiRestClient {
    ResourceGroupApiRestClient::new(ClientConfig::new(served.base_url.clone()))
        .expect("a REST client")
}

fn platform_client(served: &Served, token: Option<&str>) -> PlatformResourceGroupReadApiRestClient {
    let config = ClientConfig::new(served.base_url.clone()).with_internal_token_provider(
        token.map(|t| InternalTokenProvider::from_token(SecretString::from(t.to_owned()))),
    );
    PlatformResourceGroupReadApiRestClient::new(config).expect("a REST client")
}

/// A caller context as a consumer process holds it: identity plus the bearer
/// it received. Only the bearer crosses the wire.
fn caller(bearer: &str, tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .bearer_token(SecretString::from(bearer.to_owned()))
        .build()
        .expect("a caller context")
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).expect("serializable")
}

fn platform() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn eq<F: FilterField>(field: &F, value: Value) -> Expr {
    Expr::Compare(
        Box::new(Expr::Identifier(field.name().to_owned())),
        CompareOperator::Eq,
        Box::new(Expr::Value(value)),
    )
}

/// A root type and a child type that admits members of a third type.
struct Types {
    root: String,
    child: String,
    member: String,
}

async fn types() -> Types {
    let svc = common::TestTypes;
    let member = common::create_root_type(&svc, "rmember").await.code;
    let root = common::create_root_type(&svc, "rroot").await.code;
    let child = common::create_child_type(&svc, "rchild", &[&root], &[&member])
        .await
        .code;
    Types {
        root,
        child,
        member,
    }
}

/// Drain every page of a paged read, following `next_cursor`.
async fn drain<T, F, Fut>(query: ODataQuery, mut read: F) -> Vec<T>
where
    F: FnMut(ODataQuery) -> Fut,
    Fut: std::future::Future<Output = Result<Page<T>, CanonicalError>>,
{
    let mut items = Vec::new();
    let mut query = query;
    let mut pages = 0;
    loop {
        let page = read(query.clone()).await.expect("a page");
        pages += 1;
        assert!(pages < 50, "pagination does not terminate");
        items.extend(page.items);
        match page.page_info.next_cursor {
            Some(cursor) => {
                query = query.with_cursor(CursorV1::decode(&cursor).expect("a cursor"));
            }
            None => break,
        }
    }
    items
}

/// Raw HTTP/1.1 GET, for requests the generated clients never send.
async fn raw_get_status(served: &Served, path: &str, headers: &[(&str, &str)]) -> u16 {
    let mut stream = tokio::net::TcpStream::connect(served.addr)
        .await
        .expect("connect");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n", served.addr);
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status line")
}

#[tokio::test]
async fn tenant_group_lifecycle_round_trips() {
    let served = serve().await;
    let client = tenant_client(&served);
    let ctx = caller(BEARER_A, TENANT_A);
    let types = types().await;

    let created = client
        .create_group(
            &ctx,
            CreateGroupRequest::new(types.root.clone(), "Root".to_owned())
                .with_metadata(Some(serde_json::json!({"k": "v"}))),
        )
        .await
        .expect("create over REST");
    assert_eq!(created.code, types.root);
    assert_eq!(created.hierarchy.tenant_id, TENANT_A, "the caller's tenant");
    assert_eq!(created.metadata, Some(serde_json::json!({"k": "v"})));

    let read = client.get_group(&ctx, created.id).await.expect("get");
    assert_eq!(json(&read), json(&created));

    let updated = client
        .update_group(
            &ctx,
            created.id,
            UpdateGroupRequest {
                name: "Renamed".to_owned(),
                parent_id: None,
                metadata: None,
            },
        )
        .await
        .expect("update");
    assert_eq!(updated.name, "Renamed");

    // A filter built from the AST, the way account-management builds it.
    let query = ODataQuery::default().with_filter(
        eq(&GroupFilterField::TenantId, Value::Uuid(TENANT_A)).and(eq(
            &GroupFilterField::Name,
            Value::String("Renamed".to_owned()),
        )),
    );
    let page = client.list_groups(&ctx, &query).await.expect("list");
    assert_eq!(
        page.items.iter().map(|g| g.id).collect::<Vec<_>>(),
        vec![created.id]
    );

    client.delete_group(&ctx, created.id).await.expect("delete");
    let gone = client.get_group(&ctx, created.id).await.unwrap_err();
    assert!(
        matches!(gone, CanonicalError::NotFound { .. }),
        "expected NotFound, got {gone:?}"
    );
}

#[tokio::test]
async fn caller_bearer_is_propagated_not_a_fixed_identity() {
    let served = serve().await;
    let client = tenant_client(&served);
    let types = types().await;

    let group = client
        .create_group(
            &caller(BEARER_A, TENANT_A),
            CreateGroupRequest::new(types.root.clone(), "A".to_owned()),
        )
        .await
        .expect("create in tenant A");

    // Tenant B's bearer: the server rebuilds tenant B and scopes it out. The
    // tenant id in the client-side context is not trusted, only the bearer:
    // a context claiming tenant A with B's bearer is tenant B.
    let as_b = caller(BEARER_B, TENANT_A);
    let err = client.get_group(&as_b, group.id).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "another tenant must not see the group, got {err:?}"
    );

    // No bearer at all: nothing is attached and the route refuses the call.
    let anonymous = SecurityContext::anonymous();
    let err = client.get_group(&anonymous, group.id).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "expected Unauthenticated, got {err:?}"
    );

    // An invalid bearer is refused the same way.
    let err = client
        .get_group(&caller("not-a-valid-bearer", TENANT_A), group.id)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "expected Unauthenticated, got {err:?}"
    );
}

#[tokio::test]
async fn hierarchy_reads_paginate_with_cursors_on_both_planes() {
    let served = serve().await;
    let client = tenant_client(&served);
    let reads = platform_client(&served, Some(INTERNAL_TOKEN));
    let ctx = caller(BEARER_A, TENANT_A);
    let types = types().await;

    let root = client
        .create_group(
            &ctx,
            CreateGroupRequest::new(types.root.clone(), "Root".to_owned()),
        )
        .await
        .expect("root");
    let mut children = Vec::new();
    for i in 0..3 {
        let child = client
            .create_group(
                &ctx,
                CreateGroupRequest::new(types.child.clone(), format!("Child {i}"))
                    .with_parent_id(Some(root.id)),
            )
            .await
            .expect("child");
        children.push(child.id);
    }

    // Tenant plane, one row per page.
    let descendants = drain(ODataQuery::default().with_limit(1), |q| {
        let client = &client;
        let ctx = &ctx;
        async move { client.get_group_descendants(ctx, root.id, &q).await }
    })
    .await;
    assert_eq!(descendants.len(), 4, "root (depth 0) and three children");

    // Platform plane, with the shape of filter rg-tr-plugin sends
    // (`type in (<tenant types>)`), two rows per page.
    let filter = Expr::In(
        Box::new(Expr::Identifier(
            HierarchyFilterField::Type.name().to_owned(),
        )),
        vec![Expr::Value(Value::String(types.child.clone()))],
    );
    let platform_descendants = drain(
        ODataQuery::default().with_filter(filter).with_limit(2),
        |q| {
            let reads = &reads;
            async move { reads.get_group_descendants(&platform(), root.id, &q).await }
        },
    )
    .await;
    let mut ids: Vec<Uuid> = platform_descendants.iter().map(|g| g.id).collect();
    ids.sort_unstable();
    children.sort_unstable();
    assert_eq!(ids, children);

    let self_row = reads
        .get_group_ancestors(
            &platform(),
            children[0],
            &ODataQuery::default().with_filter(eq(
                &HierarchyFilterField::HierarchyDepth,
                Value::Number(0i64.into()),
            )),
        )
        .await
        .expect("ancestors at depth 0");
    assert_eq!(self_row.items.len(), 1);
    assert_eq!(self_row.items[0].id, children[0]);

    let ancestors = reads
        .get_group_ancestors(&platform(), children[1], &ODataQuery::default())
        .await
        .expect("ancestors");
    assert!(ancestors.items.iter().any(|g| g.id == root.id));

    // A filter the hierarchy reads cannot evaluate is refused on both planes
    // rather than answered with extra rows.
    let either_depth = ODataQuery::default().with_filter(
        eq(
            &HierarchyFilterField::HierarchyDepth,
            Value::Number(0i64.into()),
        )
        .or(eq(
            &HierarchyFilterField::HierarchyDepth,
            Value::Number(1i64.into()),
        )),
    );
    let depth_in = ODataQuery::default().with_filter(Expr::In(
        Box::new(Expr::Identifier(
            HierarchyFilterField::HierarchyDepth.name().to_owned(),
        )),
        vec![Expr::Value(Value::Number(0i64.into()))],
    ));
    for query in [&either_depth, &depth_in] {
        for result in [
            client.get_group_descendants(&ctx, root.id, query).await,
            client.get_group_ancestors(&ctx, children[0], query).await,
            reads
                .get_group_descendants(&platform(), root.id, query)
                .await,
            reads
                .get_group_ancestors(&platform(), children[0], query)
                .await,
        ] {
            let err = result.expect_err("an unsupported hierarchy filter");
            assert!(
                matches!(err, CanonicalError::InvalidArgument { .. }),
                "expected InvalidArgument, got {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn platform_reads_are_unscoped_and_refuse_other_credentials() {
    let served = serve().await;
    let client = tenant_client(&served);
    let types = types().await;

    let in_a = client
        .create_group(
            &caller(BEARER_A, TENANT_A),
            CreateGroupRequest::new(types.root.clone(), "In A".to_owned()),
        )
        .await
        .expect("group in A");
    let in_b = client
        .create_group(
            &caller(BEARER_B, TENANT_B),
            CreateGroupRequest::new(types.root.clone(), "In B".to_owned()),
        )
        .await
        .expect("group in B");

    let reads = platform_client(&served, Some(INTERNAL_TOKEN));
    // Unscoped: one platform caller sees both tenants.
    let both = Expr::In(
        Box::new(Expr::Identifier(GroupFilterField::Id.name().to_owned())),
        vec![
            Expr::Value(Value::Uuid(in_a.id)),
            Expr::Value(Value::Uuid(in_b.id)),
        ],
    );
    let page = reads
        .list_groups(&platform(), &ODataQuery::default().with_filter(both))
        .await
        .expect("platform list");
    assert_eq!(page.items.len(), 2);
    let read_b = reads.get_group(&platform(), in_b.id).await.expect("get");
    assert_eq!(json(&read_b), json(&in_b));
    let missing = reads
        .get_group(&platform(), Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(
        matches!(missing, CanonicalError::NotFound { .. }),
        "expected NotFound, got {missing:?}"
    );

    // No internal credential, or a wrong one: refused.
    for token in [None, Some("wrong-internal-token")] {
        let err = platform_client(&served, token)
            .get_group(&platform(), in_a.id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CanonicalError::Unauthenticated { .. }),
            "token {token:?}: expected Unauthenticated, got {err:?}"
        );
    }

    // A tenant bearer never reaches a platform route.
    let path = format!("/resource-group/v1/platform/groups/{}", in_a.id);
    let bearer = format!("Bearer {BEARER_A}");
    assert_eq!(
        raw_get_status(&served, &path, &[("Authorization", &bearer)]).await,
        401
    );
    // And the internal credential does not open a tenant route.
    let tenant_path = format!("/resource-group/v1/groups/{}", in_a.id);
    assert_eq!(
        raw_get_status(
            &served,
            &tenant_path,
            &[("X-ToolKit-Internal-Token", INTERNAL_TOKEN)]
        )
        .await,
        401
    );
}

#[tokio::test]
async fn memberships_and_cleanup_round_trip() {
    let served = serve().await;
    let client = tenant_client(&served);
    let reads = platform_client(&served, Some(INTERNAL_TOKEN));
    let ctx = caller(BEARER_A, TENANT_A);
    let types = types().await;

    let root = client
        .create_group(
            &ctx,
            CreateGroupRequest::new(types.root.clone(), "Root".to_owned()),
        )
        .await
        .expect("root");
    let child = client
        .create_group(
            &ctx,
            CreateGroupRequest::new(types.child.clone(), "Child".to_owned())
                .with_parent_id(Some(root.id)),
        )
        .await
        .expect("child");

    // The GTS type path is a path segment: it survives encoding both ways.
    let added = client
        .add_membership(&ctx, child.id, &types.member, "res/1 \u{e4}")
        .await
        .expect("add membership");
    assert_eq!(added.resource_type, types.member);
    assert_eq!(added.resource_id, "res/1 \u{e4}");
    client
        .add_membership(&ctx, child.id, &types.member, "res-2")
        .await
        .expect("add a second membership");
    let duplicate = client
        .add_membership(&ctx, child.id, &types.member, "res-2")
        .await
        .unwrap_err();
    assert!(
        matches!(duplicate, CanonicalError::AlreadyExists { .. }),
        "expected AlreadyExists, got {duplicate:?}"
    );

    let by_group = ODataQuery::default()
        .with_filter(eq(&MembershipFilterField::GroupId, Value::Uuid(child.id)));
    let listed = client
        .list_memberships(&ctx, &by_group)
        .await
        .expect("list memberships");
    assert_eq!(listed.items.len(), 2);
    let platform_listed = reads
        .list_memberships(&platform(), &by_group)
        .await
        .expect("platform list memberships");
    assert_eq!(platform_listed.items.len(), 2);

    client
        .remove_membership(&ctx, child.id, &types.member, "res/1 \u{e4}")
        .await
        .expect("remove membership");
    // Account-management's cleanup: by type family, here the member type itself.
    client
        .remove_resource_memberships(&ctx, child.id, &types.member, "res-2")
        .await
        .expect("remove by type family");
    let empty = client
        .list_memberships(&ctx, &by_group)
        .await
        .expect("list after removal");
    assert!(empty.items.is_empty());

    // A plain delete of a group with a child is refused; the cascade succeeds.
    client
        .add_membership(&ctx, child.id, &types.member, "res-3")
        .await
        .expect("re-add");
    let refused = client.delete_group(&ctx, root.id).await.unwrap_err();
    assert!(
        matches!(refused, CanonicalError::FailedPrecondition { .. }),
        "expected FailedPrecondition, got {refused:?}"
    );
    client
        .delete_group_cascade(&ctx, root.id)
        .await
        .expect("cascade delete");
    let gone = reads.get_group(&platform(), child.id).await.unwrap_err();
    assert!(
        matches!(gone, CanonicalError::NotFound { .. }),
        "the cascade removed the child, got {gone:?}"
    );
}

#[tokio::test]
async fn invalid_requests_map_to_canonical_errors() {
    let served = serve().await;
    let client = tenant_client(&served);
    let ctx = caller(BEARER_A, TENANT_A);
    let types = types().await;

    // Unknown filter field: rejected by the server's typed OData binding.
    let unknown_field = ODataQuery::default().with_filter(Expr::Compare(
        Box::new(Expr::Identifier("no_such_field".to_owned())),
        CompareOperator::Eq,
        Box::new(Expr::Value(Value::String("x".to_owned()))),
    ));
    let err = client.list_groups(&ctx, &unknown_field).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "expected InvalidArgument, got {err:?}"
    );

    // A filter with no `$filter` spelling fails before it is sent.
    let unrepresentable = ODataQuery::default().with_filter(Expr::Compare(
        Box::new(Expr::Value(Value::Null)),
        CompareOperator::Eq,
        Box::new(Expr::Identifier("not name".to_owned())),
    ));
    assert!(client.list_groups(&ctx, &unrepresentable).await.is_err());

    // A child type cannot be a root: the domain's validation crosses the wire.
    let err = client
        .create_group(
            &ctx,
            CreateGroupRequest::new(types.child.clone(), "Orphan".to_owned()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            CanonicalError::InvalidArgument { .. } | CanonicalError::FailedPrecondition { .. }
        ),
        "expected a validation error, got {err:?}"
    );

    // An over-long resource id is refused before the service runs, with the
    // validation error `add_membership` gives.
    let too_long = "r".repeat(resource_group_sdk::MAX_MEMBERSHIP_RESOURCE_ID_BYTES + 1);
    let removal = client
        .remove_resource_memberships(&ctx, Uuid::now_v7(), &types.member, &too_long)
        .await
        .unwrap_err();
    let addition = client
        .add_membership(&ctx, Uuid::now_v7(), &types.member, &too_long)
        .await
        .unwrap_err();
    assert!(
        matches!(removal, CanonicalError::InvalidArgument { .. }),
        "expected InvalidArgument, got {removal:?}"
    );
    assert_eq!(format!("{removal:?}"), format!("{addition:?}"));
    let at_limit = "r".repeat(resource_group_sdk::MAX_MEMBERSHIP_RESOURCE_ID_BYTES);
    let err = client
        .remove_resource_memberships(&ctx, Uuid::now_v7(), &types.member, &at_limit)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "an id at the limit reaches the service, got {err:?}"
    );

    // Missing group on the generated cascade route.
    let err = client
        .delete_group_cascade(&ctx, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "expected NotFound, got {err:?}"
    );
}
