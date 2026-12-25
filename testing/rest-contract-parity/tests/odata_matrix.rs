//! The `OData` compatibility matrix of the contract-binding DESIGN on a
//! generated client and server: expressions, functions, paging, limits,
//! selection, and queries that mix `OData` with a gear's own parameters. Where
//! a hand-written route is the reference, the same request goes to both.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Query, Request};
use axum::response::IntoResponse as _;
use axum::routing::get;
use parking_lot::Mutex;
use resource_group_sdk::odata::GroupFilterField;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use toolkit::api::canonical_prelude::OData;
use toolkit::api::odata::{
    MAX_FILTER_LEN, MAX_NODES, MAX_ORDER_FIELDS, MAX_ORDERBY_LEN, MAX_SELECT_FIELDS, MAX_SELECT_LEN,
};
use toolkit::api::{OpenApiRegistryImpl, select};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_odata::filter::convert_expr_to_filter_node;
use toolkit_odata::{
    CursorV1, Error as ODataError, ODataQuery, Page, PageInfo, SortDir, parse_filter_string,
};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;

/// The item of every list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Group {
    /// Holds what the service was asked for.
    pub name: String,
    /// Always `null`.
    pub owner: Option<String>,
}

impl toolkit::api::api_dto::ResponseApiDto for Group {}

/// `OData` paging with parameters like Account Management's `recursive` and
/// Types Registry's `pattern` and `max_chain_depth`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, toolkit::QueryParams)]
pub struct ChildrenQuery {
    /// `$filter` as text.
    #[serde(rename = "$filter", default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Continuation token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// A flag with a default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recursive: bool,
    /// An optional text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// An optional number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chain_depth: Option<u32>,
}

/// A repeated key, which axum's `Query` cannot read.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, toolkit::QueryParams)]
pub struct TaggedQuery {
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The repeated key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag: Vec<String>,
    /// A flag beside the list.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recursive: bool,
    /// A number beside the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
}

/// One list for each way to take `OData` options.
#[toolkit::contract(gear = "groups", version = "v1", rest(base_path = "/groups/v1"))]
pub trait GroupsApi: Send + Sync {
    /// `OData` options only.
    #[idempotency(SafeRead)]
    #[get("/groups")]
    #[rest(odata(filter = GroupFilterField, select))]
    async fn list_groups(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Group>, CanonicalError>;

    /// Options beside scalars.
    #[idempotency(SafeRead)]
    #[get("/children")]
    #[rest(odata(filter = GroupFilterField))]
    async fn list_children(
        &self,
        ctx: &SecurityContext,
        query: ChildrenQuery,
    ) -> Result<Page<Group>, CanonicalError>;

    /// Options beside a list.
    #[idempotency(SafeRead)]
    #[get("/tagged")]
    #[rest(odata(filter = GroupFilterField))]
    async fn list_tagged(
        &self,
        ctx: &SecurityContext,
        query: TaggedQuery,
    ) -> Result<Page<Group>, CanonicalError>;
}

fn page(name: String) -> Page<Group> {
    Page {
        items: vec![Group { name, owner: None }],
        page_info: PageInfo {
            next_cursor: None,
            prev_cursor: Some("before".to_owned()),
            limit: 25,
        },
    }
}

fn asked(recursive: bool, pattern: Option<&str>, depth: Option<u32>) -> Page<Group> {
    page(format!("{recursive} {pattern:?} {depth:?}"))
}

/// Keeps the queries it got.
#[derive(Default)]
struct Groups {
    /// Convert the filter to Resource Group's fields, as its service does.
    typed: bool,
    queries: Mutex<Vec<ODataQuery>>,
    tags: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl GroupsApi for Groups {
    async fn list_groups(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Group>, CanonicalError> {
        if self.typed
            && let Some(filter) = query.filter()
        {
            convert_expr_to_filter_node::<GroupFilterField>(filter)
                .map_err(|e| ODataError::InvalidFilter(e.to_string()))?;
        }
        self.queries.lock().push(query.clone());
        Ok(page("a group".to_owned()))
    }

    async fn list_children(
        &self,
        _ctx: &SecurityContext,
        query: ChildrenQuery,
    ) -> Result<Page<Group>, CanonicalError> {
        Ok(asked(
            query.recursive,
            query.pattern.as_deref(),
            query.max_chain_depth,
        ))
    }

    async fn list_tagged(
        &self,
        _ctx: &SecurityContext,
        query: TaggedQuery,
    ) -> Result<Page<Group>, CanonicalError> {
        self.tags.lock().push(query.tag);
        Ok(page("a group".to_owned()))
    }
}

fn routes(groups: &Arc<Groups>) -> Router {
    let openapi = OpenApiRegistryImpl::new();
    register_groups_api_rest_routes(Router::new(), &openapi, Arc::clone(groups) as _)
        .layer(axum::Extension(SecurityContext::anonymous()))
}

async fn client(groups: &Arc<Groups>) -> Box<dyn GroupsApi> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = routes(groups);
    tokio::spawn(async move { axum::serve(listener, router).await });
    let config = ClientConfig::new(format!("http://{address}"));
    Box::new(GroupsApiRestClient::new(config).unwrap())
}

/// Status, content type and body.
async fn answer(router: &Router, uri: &str) -> (u16, String, String) {
    let request = Request::get(uri).body(Body::empty()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let media_type = response.headers()["content-type"].to_str().unwrap();
    let media_type = media_type.to_owned();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (
        status,
        media_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

/// Percent-encode everything that is not unreserved.
fn encode(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
        out
    })
}

// What the service gets from a remote caller is what it would get from a
// local one.
#[tokio::test]
async fn every_expression_reaches_the_service_unchanged() {
    let groups = Arc::new(Groups::default());
    let client = client(&groups).await;
    let ctx = SecurityContext::anonymous();
    for text in [
        "name eq 'a'",
        "name ne 'a'",
        "size gt 1",
        "size ge -1",
        "size lt 1.50",
        "size le 100000000000000000000",
        "id in (00000000-0000-0000-0000-000000000001,00000000-0000-0000-0000-000000000002)",
        "name in ('a','b, c')",
        // Precedence and grouping.
        "name eq 'a' or name eq 'b' and size gt 1",
        "(name eq 'a' or name eq 'b') and size gt 1",
        "not (name eq 'a' or not (size gt 1))",
        // Literals.
        "owner eq null",
        "owner ne null",
        "active eq true",
        "hierarchy/parent_id eq 7f1f5a0e-3a52-4a67-9d1c-0c2f6c8f1a11",
        "created_at ge 2026-01-02T03:04:05Z",
        "created_at lt 2026-01-02T03:04:05.123456Z",
        "day eq 2026-01-02",
        "name eq 'O''Brien'",
        "name eq '100% & = + # ? / \\'",
        "name eq 'Zo\u{eb} \u{4f60}\u{597d} \u{1f389}'",
        "name eq ''",
        // The parser takes these; whether a service does is its own rule.
        "contains(name,'x')",
        "startswith(name,'x')",
        "endswith(name,'x')",
        "contains(id,'x')",
        "length(name) gt 3",
        "tolower(name) eq 'x'",
        "concat(name,'x') eq 'yx'",
        "substring(name,1) eq 'x'",
    ] {
        let filter = parse_filter_string(text)
            .unwrap_or_else(|e| panic!("{text}: {e}"))
            .into_expr();
        let query = ODataQuery::new().with_filter(filter.clone());
        client.list_groups(&ctx, &query).await.expect(text);
        let got = groups.queries.lock().pop().unwrap();
        assert_eq!(got.filter(), Some(&filter), "{text}");
    }
}

#[tokio::test]
async fn a_cursor_keeps_its_direction() {
    let groups = Arc::new(Groups::default());
    let client = client(&groups).await;
    let ctx = SecurityContext::anonymous();
    for (direction, order) in [("fwd", SortDir::Asc), ("bwd", SortDir::Desc)] {
        let cursor = CursorV1 {
            k: vec!["a|b".to_owned(), "\u{eb}".to_owned()],
            o: order,
            s: "-name,+id".to_owned(),
            f: None,
            d: direction.to_owned(),
        };
        let query = ODataQuery::new().with_cursor(cursor.clone()).with_limit(3);
        let page = client.list_groups(&ctx, &query).await.unwrap();
        assert_eq!(page.page_info.prev_cursor.as_deref(), Some("before"));
        let got = groups.queries.lock().pop().unwrap();
        assert_eq!((got.cursor, got.limit), (Some(cursor), Some(3)));
    }
}

/// Resource Group filters names with functions and refuses them on an id.
#[tokio::test]
async fn a_service_refuses_what_its_fields_do_not_support() {
    let groups = Arc::new(Groups {
        typed: true,
        ..Groups::default()
    });
    let router = routes(&groups);
    let cases = [
        ("contains(name,'x')", 200),
        ("startswith(name,'x')", 200),
        ("endswith(name,'x')", 200),
        (
            "hierarchy/parent_id eq 7f1f5a0e-3a52-4a67-9d1c-0c2f6c8f1a11",
            200,
        ),
        ("contains(id,'x')", 400),
        ("startswith(tenant_id,'x')", 400),
        ("length(name) gt 3", 400),
        ("tolower(name) eq 'x'", 400),
        ("name gt 'x'", 400),
        ("no_such_field eq 1", 400),
        ("id eq null", 400),
    ];
    for (filter, expected) in cases {
        let uri = format!("/groups/v1/groups?$filter={}", encode(filter));
        let (status, media_type, body) = answer(&router, &uri).await;
        assert_eq!(status, expected, "{filter}: {body}");
        if expected == 400 {
            assert_eq!(media_type, "application/problem+json", "{filter}");
            assert!(body.contains("INVALID_FILTER"), "{filter}: {body}");
        }
    }

    // A caller of the client gets the same refusal as an error.
    let client = client(&groups).await;
    let filter = parse_filter_string("contains(id,'x')").unwrap().into_expr();
    let error = client
        .list_groups(
            &SecurityContext::anonymous(),
            &ODataQuery::new().with_filter(filter),
        )
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 400, "{error}");
}

fn joined(count: usize, separator: &str, item: impl Fn(usize) -> String) -> String {
    (0..count).map(item).collect::<Vec<_>>().join(separator)
}

#[tokio::test]
async fn options_over_a_limit_are_refused_before_dispatch() {
    let groups = Arc::new(Groups::default());
    let router = routes(&groups);
    let long = |length: usize| format!("name eq '{}'", "x".repeat(length));
    let in_list = |count| format!("size in ({})", joined(count, ",", |_| "1".to_owned()));
    let nested = |depth: usize| {
        let (open, close) = ("(".repeat(depth), ")".repeat(depth));
        format!("{open}size eq 1{close}")
    };
    let fields = |count| joined(count, ",", |i| format!("f{i}"));
    for (option, accepted, refused) in [
        ("$filter", long(100), long(MAX_FILTER_LEN)),
        ("$filter", in_list(100), in_list(MAX_NODES)),
        ("$filter", nested(20), nested(200)),
        (
            "$orderby",
            fields(MAX_ORDER_FIELDS),
            fields(MAX_ORDER_FIELDS + 1),
        ),
        ("$orderby", "f".to_owned(), "f".repeat(MAX_ORDERBY_LEN + 1)),
        (
            "$select",
            fields(MAX_SELECT_FIELDS),
            fields(MAX_SELECT_FIELDS + 1),
        ),
        ("$select", "f".to_owned(), "f".repeat(MAX_SELECT_LEN + 1)),
    ] {
        let uri = |value: &str| format!("/groups/v1/groups?{option}={}", encode(value));
        let (status, _, body) = answer(&router, &uri(&accepted)).await;
        assert_eq!(status, 200, "{option}: {body}");
        assert_eq!(groups.queries.lock().drain(..).count(), 1);

        let (status, media_type, body) = answer(&router, &uri(&refused)).await;
        assert_eq!(status, 400, "{option}: {body}");
        assert_eq!(media_type, "application/problem+json", "{option}");
        assert_eq!(groups.queries.lock().len(), 0, "{option}: dispatched");
    }
}

/// `$select` answers byte for byte like a handler over the shared helpers.
#[tokio::test]
async fn select_answers_like_a_hand_written_route() {
    let written = Router::new().route(
        "/groups/v1/groups",
        get(|OData(query): OData| async move {
            let page = page("a group".to_owned());
            match query.selected_fields() {
                Some(fields) => {
                    axum::Json(select::page_to_projected_json(&page, Some(fields))).into_response()
                }
                None => axum::Json(page).into_response(),
            }
        }),
    );
    let generated = routes(&Arc::new(Groups::default()));
    for (query, status) in [
        ("", 200),
        ("$select=name", 200),
        ("$select=NAME", 200),
        ("$select=owner", 200),
        ("$select=owner,%20name", 200),
        ("$select=none", 200),
        ("$select=name,name", 400),
        ("$select=name&$select=owner", 400),
        ("$select=", 400),
        ("$select=name,,owner", 200),
        ("select=name", 200),
    ] {
        let uri = format!("/groups/v1/groups?{query}");
        let expected = answer(&written, &uri).await;
        assert_eq!(answer(&generated, &uri).await, expected, "{query}");
        assert_eq!(expected.0, status, "{query}: {}", expected.2);
    }
}

/// The gear's own parameters, read by a hand-written list next to `OData`.
#[derive(Debug, Deserialize)]
struct Own {
    #[serde(default)]
    recursive: bool,
    pattern: Option<String>,
    max_chain_depth: Option<u32>,
}

#[tokio::test]
async fn mixed_queries_answer_like_a_hand_written_route() {
    let written = Router::new().route(
        "/groups/v1/children",
        get(|OData(_): OData, Query(own): Query<Own>| async move {
            axum::Json(asked(
                own.recursive,
                own.pattern.as_deref(),
                own.max_chain_depth,
            ))
        }),
    );
    let generated = routes(&Arc::new(Groups::default()));
    for (query, status) in [
        ("", 200),
        ("recursive=true", 200),
        ("recursive=false&limit=5", 200),
        ("pattern=gts.cf.*&max_chain_depth=2&$top=5", 200),
        ("pattern=", 200),
        ("pattern=a%26b%3Dc%20%2B%C3%AB", 200),
        ("$filter=name%20eq%20%27a%27&recursive=true", 200),
        ("unknown=1&recursive=true", 200),
        // The gear's parameters are malformed.
        ("recursive=True", 400),
        ("recursive=1", 400),
        ("recursive=on", 400),
        ("$top=5&recursive=on", 400),
        ("recursive=", 400),
        ("max_chain_depth=", 400),
        ("max_chain_depth=&recursive=true&$top=5", 400),
        ("recursive=true&recursive=true", 400),
        ("max_chain_depth=-1", 400),
        ("max_chain_depth=many&recursive=1", 400),
        ("pattern=a&pattern=b", 400),
        ("$top=5&recursive=maybe", 400),
        ("recursive=maybe&$top=5", 400),
        // `OData` options are, alone and beside the others.
        ("recursive=true&limit=0", 400),
        ("recursive=maybe&$skip=1", 400),
        ("pattern=a&$filter=name%20eq", 400),
    ] {
        let uri = format!("/groups/v1/children?{query}");
        let expected = answer(&written, &uri).await;
        assert_eq!(answer(&generated, &uri).await, expected, "{query}");
        assert_eq!(expected.0, status, "{query}: {}", expected.2);
    }
}

#[tokio::test]
async fn a_client_sends_the_gears_own_parameters() {
    let client = client(&Arc::new(Groups::default())).await;
    let query = ChildrenQuery {
        filter: Some("name eq 'a&b'".to_owned()),
        limit: Some(5),
        cursor: None,
        recursive: true,
        pattern: Some("gts.*~ \u{eb}&=".to_owned()),
        max_chain_depth: Some(2),
    };
    let got = client
        .list_children(&SecurityContext::anonymous(), query.clone())
        .await
        .unwrap();
    let expected = asked(true, query.pattern.as_deref(), query.max_chain_depth);
    assert_eq!(got, expected);
}

#[tokio::test]
async fn repeated_keys_become_a_list() {
    let groups = Arc::new(Groups::default());
    let client = client(&groups).await;
    for tag in [
        vec![],
        vec!["a,b".to_owned()],
        vec!["b".to_owned(), "a".to_owned()],
    ] {
        let query = TaggedQuery {
            tag: tag.clone(),
            ..TaggedQuery::default()
        };
        let ctx = SecurityContext::anonymous();
        client.list_tagged(&ctx, query).await.unwrap();
        assert_eq!(groups.tags.lock().pop().unwrap(), tag);
    }

    // The refusal is about the malformed key, not about the repeated one, in
    // whichever order they come.
    let router = routes(&groups);
    let refused = answer(&router, "/groups/v1/tagged?recursive=maybe").await;
    for query in [
        "tag=a&tag=b&recursive=maybe",
        "recursive=maybe&tag=a&tag=b",
        "tag=a&$top=5&recursive=maybe&tag=b",
    ] {
        let uri = format!("/groups/v1/tagged?{query}");
        assert_eq!(answer(&router, &uri).await, refused, "{query}");
    }
    let (status, media_type, body) = refused;
    assert_eq!(status, 400);
    assert_eq!(media_type, "application/problem+json");
    let problem: Value = serde_json::from_str(&body).unwrap();
    assert!(!problem.to_string().contains("sequence"), "{problem}");
}

/// A list beside it does not make a scalar more lenient: `on` is not a way to
/// ask for the whole subtree.
#[tokio::test]
async fn a_list_does_not_loosen_the_scalars_beside_it() {
    let groups = Arc::new(Groups::default());
    let router = routes(&groups);
    for query in [
        "recursive=on",
        "tag=a&tag=b&recursive=on",
        "recursive=on&tag=a&tag=b",
        "recursive=on&tag=on",
        "tag=a&recursive=true&recursive=true",
        "tag=a&depth=",
        "depth=&tag=a&$top=5",
    ] {
        let uri = format!("/groups/v1/tagged?{query}");
        let (status, media_type, body) = answer(&router, &uri).await;
        assert_eq!(status, 400, "{query}: {body}");
        assert_eq!(media_type, "application/problem+json", "{query}");
        assert!(!body.contains("sequence"), "{query}: {body}");
    }
    assert_eq!(groups.tags.lock().len(), 0, "dispatched");

    // The list takes any text, an empty one included, wherever its keys stand.
    for (query, tags) in [
        ("tag=on&recursive=true&tag=", ["on", ""]),
        ("tag=a&$top=5&depth=2&tag=a", ["a", "a"]),
    ] {
        let uri = format!("/groups/v1/tagged?{query}");
        let (status, _, body) = answer(&router, &uri).await;
        assert_eq!(status, 200, "{query}: {body}");
        assert_eq!(groups.tags.lock().pop().unwrap(), tags, "{query}");
    }
}
