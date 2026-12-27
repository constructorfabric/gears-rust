//! HTTP tests for `/account-management/v1/tenants/{tenant_id}/user-groups*`
//! through the real router and repository on `SQLite`, and the same operations
//! through the in-process `AccountManagementClient`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]

mod common;

use std::sync::Arc;

use account_management::AccountManagementClientImpl;
use account_management_sdk::{
    AccountManagementClient, CreateUserGroupRequest, USER_GROUP_RESOURCE_TYPE,
    UpdateUserGroupRequest, UserGroupWriteOptions,
};
use authz_resolver_sdk::PolicyEnforcer;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode, header};
use serde_json::{Value, json};
use toolkit_odata::ODataQuery;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use common::event_lines::{contains_all, event_lines};
use common::group_deletion::begin_deletion;
use common::groups::{Granted, one_group, whole_tenant};
use common::rest::{Answer, REPLAYED, encoded, keyed, send};
use common::*;

/// The API over a database with an active root tenant. The caller acts in the
/// root and may see the whole tree.
struct Api {
    harness: Harness,
    router: Router,
    root: Uuid,
}

impl Answer {
    fn id(&self) -> Uuid {
        self.body["id"].as_str().expect("id").parse().expect("uuid")
    }

    #[track_caller]
    fn names(&self) -> Vec<&str> {
        self.items()
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect()
    }
}

async fn api() -> Api {
    let harness = setup_sqlite().await.expect("sqlite");
    let root = Uuid::new_v4();
    seed_root(&harness, root).await;
    let router = build_test_router(&build_services(&harness));
    Api {
        harness,
        router,
        root,
    }
}

fn collection(tenant: Uuid) -> String {
    format!("/account-management/v1/tenants/{tenant}/user-groups")
}

fn item(tenant: Uuid, group: Uuid) -> String {
    format!("{}/{group}", collection(tenant))
}

impl Api {
    /// The same database behind another policy.
    fn with_policy(&self, enforcer: PolicyEnforcer) -> Router {
        build_test_router(&build_services_with_group_enforcer(&self.harness, enforcer))
    }

    async fn get(&self, uri: &str) -> Answer {
        send(
            &self.router,
            json_request("GET", uri, None, ctx_for(self.root)),
        )
        .await
    }

    async fn post(&self, tenant: Uuid, body: Value) -> Answer {
        let uri = collection(tenant);
        send(
            &self.router,
            json_request("POST", &uri, Some(body), ctx_for(self.root)),
        )
        .await
    }

    async fn create(&self, tenant: Uuid, name: &str) -> Answer {
        self.post(tenant, json!({ "name": name }))
            .await
            .expect(StatusCode::CREATED)
    }

    async fn patch(&self, uri: &str, if_match: &[&str], body: Value) -> Answer {
        send(
            &self.router,
            patch_request(uri, if_match, body, ctx_for(self.root)),
        )
        .await
    }
}

/// A PATCH with one `If-Match` header line per value.
fn patch_request(uri: &str, if_match: &[&str], body: Value, ctx: SecurityContext) -> Request<Body> {
    let mut request = json_request("PATCH", uri, Some(body), ctx);
    for value in if_match {
        let value = HeaderValue::from_str(value).expect("header value");
        request.headers_mut().append(header::IF_MATCH, value);
    }
    request
}

// ---- Create, read, rename, list -----------------------------------------

#[tokio::test]
async fn a_created_group_is_answered_with_its_location_and_etag() {
    let api = api().await;

    let answer = api
        .post(api.root, json!({ "name": "  Night shift " }))
        .await
        .expect(StatusCode::CREATED);

    let id = answer.id();
    assert_eq!(answer.header(&header::LOCATION), item(api.root, id));
    assert_eq!(answer.header(&header::ETAG), "\"1\"");
    assert_eq!(answer.body["tenant_id"], api.root.to_string());
    assert_eq!(answer.body["name"], "Night shift");
    assert_eq!(answer.body["state"], "active");
    assert_eq!(answer.body["created_at"], answer.body["updated_at"]);
    let mut members: Vec<_> = answer.body.as_object().expect("object").keys().collect();
    members.sort();
    assert_eq!(
        members,
        [
            "created_at",
            "id",
            "name",
            "state",
            "tenant_id",
            "updated_at"
        ]
    );
}

#[tokio::test]
async fn a_group_can_be_created_read_renamed_and_listed() {
    let api = api().await;
    let created = api.create(api.root, "Night shift").await;
    let uri = created.header(&header::LOCATION).to_owned();

    let read = api.get(&uri).await.expect(StatusCode::OK);
    assert_eq!(read.body, created.body);
    assert_eq!(read.header(&header::ETAG), "\"1\"");

    let renamed = api
        .patch(&uri, &["\"1\""], json!({ "name": "Day shift" }))
        .await
        .expect(StatusCode::OK);
    assert_eq!(renamed.id(), created.id());
    assert_eq!(renamed.body["name"], "Day shift");
    assert_eq!(renamed.header(&header::ETAG), "\"2\"");

    // Nothing to change: the version stays.
    let same = api
        .patch(&uri, &["\"2\""], json!({ "name": "Day shift" }))
        .await
        .expect(StatusCode::OK);
    assert_eq!(same.header(&header::ETAG), "\"2\"");
    assert_eq!(same.body, renamed.body);

    let list = api.get(&collection(api.root)).await.expect(StatusCode::OK);
    assert_eq!(list.body["items"], json!([renamed.body]));
    assert_eq!(list.body["page_info"]["limit"], 50);
}

#[tokio::test]
async fn a_deleting_group_is_readable_and_refuses_a_rename() {
    let api = api().await;
    let created = api.create(api.root, "Leaving").await;
    begin_deletion(&api.harness, api.root, created.id(), 1).await;
    let uri = item(api.root, created.id());

    let read = api.get(&uri).await.expect(StatusCode::OK);
    let rename = api
        .patch(&uri, &["\"2\""], json!({ "name": "Staying" }))
        .await
        .expect(StatusCode::CONFLICT);

    assert_eq!(read.body["state"], "deleting");
    assert_eq!(rename.body["context"]["reason"], "GROUP_DELETING");
}

// ---- If-Match -----------------------------------------------------------

#[tokio::test]
async fn a_stale_if_match_is_412() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let uri = item(api.root, group);
    api.patch(&uri, &["\"1\""], json!({ "name": "Day shift" }))
        .await
        .expect(StatusCode::OK);

    api.patch(&uri, &["\"1\""], json!({ "name": "Late" }))
        .await
        .expect(StatusCode::PRECONDITION_FAILED);

    let read = api.get(&uri).await.expect(StatusCode::OK);
    assert_eq!(read.body["name"], "Day shift");
}

#[tokio::test]
async fn an_if_match_that_is_not_one_strong_tag_is_428() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let uri = item(api.root, group);

    for if_match in [
        &[][..],
        &["*"],
        &["W/\"1\""],
        &["\"1\"", "\"1\""],
        &["\"1\", \"2\""],
        &["\"1\",\"1\""],
        &["1"],
        &["\"1"],
        &["1\""],
        &["\""],
        &["\"\""],
        &[""],
        &["\"one\""],
        &["\"+1\""],
        &["\"01\""],
        &["\" 1\""],
        &["\"0\""],
        &["\"-1\""],
        &["\"9223372036854775808\""],
    ] {
        let answer = api
            .patch(&uri, if_match, json!({ "name": "Renamed" }))
            .await;
        assert_eq!(
            answer.status,
            StatusCode::PRECONDITION_REQUIRED,
            "{if_match:?}: {}",
            answer.body
        );
        let context = &answer.body["context"];
        assert_eq!(context["resource_type"], USER_GROUP_RESOURCE_TYPE);
        let violation = &context["violations"][0];
        assert_eq!(violation["type"], "PRECONDITION_REQUIRED", "{violation}");
        assert_eq!(violation["subject"], "request", "{violation}");
    }
    let read = api.get(&uri).await.expect(StatusCode::OK);
    assert_eq!(read.body["name"], "Night shift");
}

// ---- Body ---------------------------------------------------------------

#[tokio::test]
async fn a_body_that_breaks_the_contract_is_400() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let uri = item(api.root, group);

    for body in [
        json!({}),
        json!({ "name": null }),
        json!({ "name": 7 }),
        json!({ "name": "  " }),
        json!({ "name": "a\nb" }),
        json!({ "name": "n".repeat(256) }),
        // Refused before it is composed, although 255 characters would be left.
        json!({ "name": format!("{}n", " ".repeat(4_096)) }),
        json!({ "name": "Admins\u{200b}" }),
        json!({ "name": "\u{200d}" }),
        json!({ "name": "Day shift", "parent_id": Uuid::new_v4() }),
        json!({ "state": "deleting" }),
        json!("Day shift"),
    ] {
        for answer in [
            api.post(api.root, body.clone()).await,
            api.patch(&uri, &["\"1\""], body.clone()).await,
        ] {
            assert_eq!(
                answer.status,
                StatusCode::BAD_REQUEST,
                "{body}: {}",
                answer.body
            );
            assert_eq!(
                answer.header(&header::CONTENT_TYPE),
                "application/problem+json",
                "{body}"
            );
        }
    }
    let list = api.get(&collection(api.root)).await;
    assert_eq!(list.names(), ["Night shift"]);
}

/// `null` is not the same as a missing field: the answer names the `null`
/// and does not say that the request is empty.
#[tokio::test]
async fn a_null_name_is_refused_as_null() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();

    let answer = api
        .patch(&item(api.root, group), &["\"1\""], json!({ "name": null }))
        .await
        .expect(StatusCode::BAD_REQUEST);

    let text = answer.body.to_string();
    assert!(text.contains("invalid type: null"), "{text}");
}

#[tokio::test]
async fn a_body_that_cannot_be_read_keeps_its_status() {
    // With the rest of the body it is above the limit of 8 KiB.
    const TOO_LARGE: usize = 8 * 1024;
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let targets = [
        ("POST", collection(api.root)),
        ("PATCH", item(api.root, group)),
    ];

    for (method, uri) in targets {
        for (content_type, name, status) in [
            (
                "application/json",
                "n".repeat(TOO_LARGE),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                "text/plain",
                "Day shift".to_owned(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
        ] {
            let body = Some(json!({ "name": name }));
            let mut request = json_request(method, &uri, body, ctx_for(api.root));
            let headers = request.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            headers.insert(header::IF_MATCH, HeaderValue::from_static("\"1\""));

            let answer = send(&api.router, request).await.expect(status);
            assert_eq!(
                answer.header(&header::CONTENT_TYPE),
                "application/problem+json"
            );
        }
    }
}

#[tokio::test]
async fn a_refused_body_is_not_repeated_at_full_length() {
    let api = api().await;
    let field = "f".repeat(8_000);

    let answer = api
        .post(api.root, json!({ "name": "Night shift", field: 1 }))
        .await
        .expect(StatusCode::BAD_REQUEST);

    let text = answer.body.to_string();
    assert!(text.contains("(truncated)"), "{}", text.len());
    assert!(text.len() < 2_000, "{}", text.len());
}

#[tokio::test]
async fn a_taken_name_is_409_and_says_nothing_about_the_other_group() {
    let api = api().await;
    let holder = api.create(api.root, "\u{c4}rzte").await;
    let other = api.create(api.root, "Other").await;

    let created = api.post(api.root, json!({ "name": "\u{e4}RZTE" })).await;
    let renamed = api
        .patch(
            &item(api.root, other.id()),
            &["\"1\""],
            json!({ "name": "\u{e4}rzte" }),
        )
        .await;

    for answer in [created, renamed] {
        let answer = answer.expect(StatusCode::CONFLICT);
        assert_eq!(answer.body["context"]["reason"], "GROUP_NAME_TAKEN");
        let text = answer.body.to_string();
        assert!(!text.contains(&holder.id().to_string()), "{text}");
        assert!(!text.contains("active"), "{text}");
        assert!(!text.contains("\u{c4}rzte"), "{text}");
    }
}

/// `Ärzte` in the two ways that Unicode can write it. A person cannot tell
/// them apart, so they are one name.
const COMPOSED: &str = "\u{c4}rzte";
const DECOMPOSED: &str = "A\u{308}rzte";

#[tokio::test]
async fn a_composed_and_a_decomposed_name_are_one_name() {
    for (first, second) in [(COMPOSED, DECOMPOSED), (DECOMPOSED, COMPOSED)] {
        let api = api().await;
        let created = api.create(api.root, first).await;
        assert_eq!(created.body["name"], COMPOSED, "the stored name");
        let other = api.create(api.root, "Nurses").await.id();

        let creation = api.post(api.root, json!({ "name": second })).await;
        let rename = api
            .patch(
                &item(api.root, other),
                &["\"1\""],
                json!({ "name": second }),
            )
            .await;

        for refused in [creation, rename] {
            let refused = refused.expect(StatusCode::CONFLICT);
            assert_eq!(refused.body["context"]["reason"], "GROUP_NAME_TAKEN");
        }
    }
}

#[tokio::test]
async fn a_rename_stores_the_composed_name() {
    let api = api().await;
    let group = api.create(api.root, "Nurses").await.id();
    let uri = item(api.root, group);

    let renamed = api
        .patch(&uri, &["\"1\""], json!({ "name": DECOMPOSED }))
        .await
        .expect(StatusCode::OK);
    assert_eq!(renamed.body["name"], COMPOSED);
    // The same name once more changes nothing.
    let again = api
        .patch(&uri, &["\"2\""], json!({ "name": COMPOSED }))
        .await
        .expect(StatusCode::OK);
    assert_eq!(again.header(&header::ETAG), "\"2\"");
}

/// Some languages need a joiner in a word, so it is stored. It does not make
/// another name of it, because nobody sees it.
#[tokio::test]
async fn a_joiner_is_stored_and_makes_no_other_name() {
    let api = api().await;
    api.create(api.root, "Admins").await;

    let twin = api
        .post(api.root, json!({ "name": "Admins\u{200d}" }))
        .await;
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    let stored = api.create(api.root, family).await;

    let twin = twin.expect(StatusCode::CONFLICT);
    assert_eq!(twin.body["context"]["reason"], "GROUP_NAME_TAKEN");
    assert_eq!(stored.body["name"], family);
}

// ---- List ---------------------------------------------------------------

/// Follow `next_cursor` from the first page of `query` and return the pages.
async fn walk(api: &Api, tenant: Uuid, query: &str) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut uri = format!("{}?{query}", collection(tenant));
    loop {
        let page = api.get(&uri).await.expect(StatusCode::OK);
        pages.push(page.names().into_iter().map(ToOwned::to_owned).collect());
        let Some(cursor) = page.next_cursor() else {
            return pages;
        };
        assert!(pages.len() < 10, "the walk does not end");
        uri = format!("{}?{query}&cursor={cursor}", collection(tenant));
    }
}

#[tokio::test]
async fn pages_visit_each_group_once_in_name_order() {
    let api = api().await;
    for name in ["delta", "alpha", "echo", "charlie", "bravo"] {
        api.create(api.root, name).await;
    }

    assert_eq!(
        walk(&api, api.root, "limit=2").await,
        [
            vec!["alpha", "bravo"],
            vec!["charlie", "delta"],
            vec!["echo"]
        ]
    );
    assert_eq!(
        walk(&api, api.root, "limit=3&%24filter=name%20ne%20%27bravo%27").await,
        [vec!["alpha", "charlie", "delta"], vec!["echo"]]
    );
}

#[tokio::test]
async fn a_list_is_filtered_by_id_and_name() {
    let api = api().await;
    let a = api.create(api.root, "alpha").await.id();
    let b = api.create(api.root, "bravo").await.id();
    api.create(api.root, "charlie").await;
    let list = |filter: String| {
        let filter = filter.replace(' ', "%20").replace('\'', "%27");
        let uri = format!("{}?%24filter={filter}", collection(api.root));
        let api = &api;
        async move { api.get(&uri).await }
    };

    let by_ids = list(format!("id in ({b}, {a})")).await;
    assert_eq!(by_ids.names(), ["alpha", "bravo"]);
    assert_eq!(list(format!("id eq {b}")).await.names(), ["bravo"]);
    assert_eq!(
        list("name eq 'charlie'".to_owned()).await.names(),
        ["charlie"]
    );
    assert_eq!(
        list("contains(name,'ar')".to_owned()).await.names(),
        ["charlie"]
    );
    assert!(list("name eq 'nobody'".to_owned()).await.names().is_empty());
    // `eq`, `ne` and `in` regard letter case. The other three ignore it for
    // ASCII letters on SQLite, but not on PostgreSQL.
    for exact in ["name eq 'ALPHA'", "name in ('ALPHA', 'BRAVO')"] {
        assert!(list(exact.to_owned()).await.names().is_empty(), "{exact}");
    }
    for part in [
        "contains(name,'LPH')",
        "startswith(name,'AL')",
        "endswith(name,'PHA')",
    ] {
        assert_eq!(list(part.to_owned()).await.names(), ["alpha"], "{part}");
    }
    list("state eq 'active'".to_owned())
        .await
        .expect(StatusCode::BAD_REQUEST);
}

/// `PostgreSQL` refuses a text with U+0000, so it must not get there.
#[tokio::test]
async fn u_0000_in_a_filter_is_400() {
    let api = api().await;
    api.create(api.root, "alpha").await;

    for filter in [
        "name eq 'a\0b'",
        "name ne '\0'",
        "name in ('alpha', 'a\0')",
        "contains(name,'\0')",
        "startswith(name,'a\0')",
        "endswith(name,'\0a')",
    ] {
        let uri = format!("{}?%24filter={}", collection(api.root), encoded(filter));
        let answer = api.get(&uri).await.expect(StatusCode::BAD_REQUEST);
        assert!(
            answer.body.to_string().contains("U+0000"),
            "{}",
            answer.body
        );
    }
}

/// The answer always has all fields, so a selection would be ignored.
#[tokio::test]
async fn a_selection_of_fields_is_refused() {
    let api = api().await;
    api.create(api.root, "alpha").await;
    let uri = format!("{}?%24select=name", collection(api.root));

    let over_rest = api.get(&uri).await.expect(StatusCode::BAD_REQUEST);
    let query = ODataQuery::new().with_select(vec!["name".to_owned()]);
    let over_sdk = sdk_client(&api)
        .list_user_groups(&ctx_for(api.root), api.root, query)
        .await
        .expect_err("a selection");

    let text = over_rest.body.to_string();
    assert!(text.contains("$select"), "{text}");
    assert_eq!(over_sdk.status_code(), 400);
}

/// The stored name is composed. A client that writes `\u{c4}` as two characters
/// must find it all the same, with every operator that `name` has.
#[tokio::test]
async fn a_decomposed_value_in_a_filter_finds_the_composed_name() {
    let api = api().await;
    api.create(api.root, COMPOSED).await;
    api.create(api.root, "Nurses").await;
    // One letter of the name in two characters.
    let (whole, start, end) = (DECOMPOSED, "A\u{308}rz", "rzte");
    let part = "A\u{308}";

    for (filter, found) in [
        (format!("name eq '{whole}'"), &[COMPOSED][..]),
        (format!("name ne '{whole}'"), &["Nurses"]),
        (format!("name in ('Nobody', '{whole}')"), &[COMPOSED]),
        (format!("contains(name,'{part}')"), &[COMPOSED]),
        (format!("startswith(name,'{start}')"), &[COMPOSED]),
        (format!("endswith(name,'{part}{end}')"), &[COMPOSED]),
        (format!("not (name eq '{whole}')"), &["Nurses"]),
    ] {
        let uri = format!("{}?%24filter={}", collection(api.root), encoded(&filter));
        let list = api.get(&uri).await.expect(StatusCode::OK);
        assert_eq!(list.names(), found, "{filter}");
    }
}

#[tokio::test]
async fn a_cursor_of_one_tenant_is_refused_for_another() {
    let api = api().await;
    let other = Uuid::new_v4();
    seed_active_child(&api.harness, other, api.root, "other", 1).await;
    for tenant in [api.root, other] {
        for name in ["alpha", "bravo"] {
            api.create(tenant, name).await;
        }
    }
    let page = api
        .get(&format!("{}?limit=1", collection(api.root)))
        .await
        .expect(StatusCode::OK);
    let cursor = page.next_cursor().expect("next_cursor");
    let next = |tenant: Uuid| format!("{}?limit=1&cursor={cursor}", collection(tenant));

    let refused = api.get(&next(other)).await.expect(StatusCode::BAD_REQUEST);
    let continued = api.get(&next(api.root)).await.expect(StatusCode::OK);

    assert!(refused.body.to_string().contains("FILTER_MISMATCH"));
    assert_eq!(continued.names(), ["bravo"]);
}

#[tokio::test]
async fn a_page_size_outside_1_to_100_is_400() {
    let api = api().await;
    for (limit, status) in [
        ("0", StatusCode::BAD_REQUEST),
        ("1", StatusCode::OK),
        ("100", StatusCode::OK),
        ("101", StatusCode::BAD_REQUEST),
        ("-1", StatusCode::BAD_REQUEST),
        ("many", StatusCode::BAD_REQUEST),
    ] {
        let answer = api
            .get(&format!("{}?limit={limit}", collection(api.root)))
            .await;
        assert_eq!(answer.status, status, "{limit}: {}", answer.body);
    }
}

// ---- Visibility ---------------------------------------------------------

#[tokio::test]
async fn a_group_of_another_tenant_is_answered_like_an_unknown_one() {
    let api = api().await;
    let other = Uuid::new_v4();
    seed_active_child(&api.harness, other, api.root, "other", 1).await;
    let foreign = api.create(other, "Foreign").await.id();
    let unknown = Uuid::new_v4();
    let rename = || json!({ "name": "Renamed" });

    // Both ids are asked for under the root tenant.
    let reads = [
        api.get(&item(api.root, foreign)).await,
        api.get(&item(api.root, unknown)).await,
    ];
    // Any version: a stale one must not reveal that the group exists.
    let renames = [
        api.patch(&item(api.root, foreign), &["\"7\""], rename())
            .await,
        api.patch(&item(api.root, unknown), &["\"7\""], rename())
            .await,
    ];

    for [hidden, absent] in [reads, renames] {
        let hidden = hidden.expect(StatusCode::NOT_FOUND);
        let absent = absent.expect(StatusCode::NOT_FOUND);
        assert_eq!(hidden.shape(foreign), absent.shape(unknown));
    }
    let list = api.get(&collection(api.root)).await;
    assert!(list.names().is_empty(), "{:?}", list.names());
}

/// The repository reports the state of an inactive tenant without a look at
/// the scope, so the service has to hide the tenant first.
#[tokio::test]
async fn a_hidden_tenant_is_answered_like_an_unknown_one_whatever_its_state() {
    let api = api().await;
    let suspended = Uuid::new_v4();
    // No closure row to the root: outside the caller's subtree.
    insert_tenant(
        &api.harness.provider,
        suspended,
        Some(api.root),
        "suspended",
        SUSPENDED,
        false,
        1,
    )
    .await
    .expect("seed");
    let unknown = Uuid::new_v4();
    let group = Uuid::new_v4();
    let body = || json!({ "name": "Admins" });

    let creates = [
        api.post(suspended, body()).await,
        api.post(unknown, body()).await,
    ];
    let renames = [
        api.patch(&item(suspended, group), &["\"1\""], body()).await,
        api.patch(&item(unknown, group), &["\"1\""], body()).await,
    ];
    let reads = [
        api.get(&item(suspended, group)).await,
        api.get(&item(unknown, group)).await,
    ];
    let lists = [
        api.get(&collection(suspended)).await,
        api.get(&collection(unknown)).await,
    ];

    for [hidden, absent] in [creates, renames, reads, lists] {
        let hidden = hidden.expect(StatusCode::NOT_FOUND);
        let absent = absent.expect(StatusCode::NOT_FOUND);
        assert_eq!(hidden.shape(suspended), absent.shape(unknown));
    }
}

#[tokio::test]
async fn a_scope_limited_to_one_group_filters_every_answer() {
    let api = api().await;
    let granted = api.create(api.root, "Granted").await.id();
    let hidden = api.create(api.root, "Hidden").await.id();
    let policy = Granted::enforcer(vec![one_group(api.root, granted)]);
    let router = api.with_policy(policy);
    let get = |uri: String| {
        let router = &router;
        let ctx = ctx_for(api.root);
        async move { send(router, json_request("GET", &uri, None, ctx)).await }
    };
    let rename = |group: Uuid| {
        let router = &router;
        let uri = item(api.root, group);
        let body = json!({ "name": "Renamed" });
        let request = patch_request(&uri, &["\"1\""], body, ctx_for(api.root));
        async move { send(router, request).await }
    };

    get(item(api.root, granted)).await.expect(StatusCode::OK);
    get(item(api.root, hidden))
        .await
        .expect(StatusCode::NOT_FOUND);
    rename(granted).await.expect(StatusCode::OK);
    rename(hidden).await.expect(StatusCode::NOT_FOUND);
    let list = get(collection(api.root)).await;
    assert_eq!(list.names(), ["Renamed"]);

    // A new group is not the granted one. The answer is the one for a tenant
    // that the caller cannot see.
    let unknown = Uuid::new_v4();
    let post = |tenant: Uuid| {
        let router = &router;
        let body = json!({ "name": "New" });
        let request = json_request("POST", &collection(tenant), Some(body), ctx_for(api.root));
        async move { send(router, request).await }
    };
    let refused = post(api.root).await.expect(StatusCode::NOT_FOUND);
    let absent = post(unknown).await.expect(StatusCode::NOT_FOUND);
    assert_eq!(refused.shape(api.root), absent.shape(unknown));
    let stored = api.get(&collection(api.root)).await;
    assert_eq!(stored.names(), ["Hidden", "Renamed"]);
}

#[tokio::test]
async fn a_right_to_the_whole_tenant_next_to_one_group_allows_a_create() {
    let api = api().await;
    let group = api.create(api.root, "Granted").await.id();
    let router = api.with_policy(Granted::enforcer(vec![
        one_group(api.root, group),
        whole_tenant(api.root),
    ]));

    let request = json_request(
        "POST",
        &collection(api.root),
        Some(json!({ "name": "New" })),
        ctx_for(api.root),
    );
    send(&router, request).await.expect(StatusCode::CREATED);

    let stored = api.get(&collection(api.root)).await;
    assert_eq!(stored.names(), ["Granted", "New"]);
}

#[tokio::test]
async fn each_permission_opens_its_own_operation_only() {
    let api = api().await;
    let group = api.create(api.root, "Admins").await.id();

    for granted in ["create", "read", "list", "update", "delete"] {
        let router = api.with_policy(enforcer_allowing(&[granted]));
        let ctx = || ctx_for(api.root);
        let name = json!({ "name": format!("Group of {granted}") });
        let requests = [
            (
                "create",
                json_request("POST", &collection(api.root), Some(name.clone()), ctx()),
                StatusCode::CREATED,
            ),
            (
                "read",
                json_request("GET", &item(api.root, group), None, ctx()),
                StatusCode::OK,
            ),
            (
                "list",
                json_request("GET", &collection(api.root), None, ctx()),
                StatusCode::OK,
            ),
            (
                "update",
                patch_request(&item(api.root, group), &["\"1\""], name, ctx()),
                StatusCode::OK,
            ),
        ];
        for (action, request, allowed) in requests {
            let expected = if action == granted {
                allowed
            } else {
                StatusCode::FORBIDDEN
            };
            let answer = send(&router, request).await;
            assert_eq!(
                answer.status, expected,
                "{granted} is granted, {action} is asked: {}",
                answer.body
            );
        }
    }
}

// ---- Idempotency-Key ----------------------------------------------------

impl Api {
    async fn post_keyed(&self, body: Value, keys: &[&[u8]]) -> Answer {
        let uri = collection(self.root);
        let request = json_request("POST", &uri, Some(body), ctx_for(self.root));
        send(&self.router, keyed(request, keys)).await
    }

    async fn patch_keyed(&self, uri: &str, tag: &str, body: Value, keys: &[&[u8]]) -> Answer {
        let request = patch_request(uri, &[tag], body, ctx_for(self.root));
        send(&self.router, keyed(request, keys)).await
    }
}

/// What a client sees, without the header that only a replay has.
fn visible(
    answer: &Answer,
) -> (
    StatusCode,
    Option<&HeaderValue>,
    Option<&HeaderValue>,
    &Value,
) {
    (
        answer.status,
        answer.headers.get(header::ETAG),
        answer.headers.get(header::LOCATION),
        &answer.body,
    )
}

#[tokio::test]
async fn a_repeated_request_gets_the_first_answer_and_a_replay_header() {
    let api = api().await;
    let name = || json!({ "name": "Night shift" });
    let created = api.post_keyed(name(), &[b"k"]).await;
    let created = created.expect(StatusCode::CREATED);
    let uri = created.header(&header::LOCATION).to_owned();
    let new_name = || json!({ "name": "Day shift" });
    let renamed = api.patch_keyed(&uri, "\"1\"", new_name(), &[b"k"]).await;
    let renamed = renamed.expect(StatusCode::OK);
    // The group moves on. A repeated request still gets its own answer.
    api.patch(&uri, &["\"2\""], json!({ "name": "Late shift" }))
        .await
        .expect(StatusCode::OK);

    let repeats = [
        (&created, api.post_keyed(name(), &[b"k"]).await),
        (
            &renamed,
            api.patch_keyed(&uri, "\"1\"", new_name(), &[b"k"]).await,
        ),
    ];

    for (first, second) in repeats {
        assert_eq!(visible(first), visible(&second));
        assert_eq!(first.headers.get(REPLAYED), None);
        assert_eq!(second.header(&REPLAYED), "true");
        assert_eq!(second.header(&header::CONTENT_TYPE), "application/json");
    }
    let list = api.get(&collection(api.root)).await;
    assert_eq!(list.names(), ["Late shift"]);
}

/// A deployment that has groups can switch them off and still look after them.
#[tokio::test]
async fn only_the_creation_is_refused_while_user_groups_are_off() {
    let mut api = api().await;
    let created = api.create(api.root, "Night shift").await;
    let uri = item(api.root, created.id());
    api.router = build_test_router(&build_services_with_groups_off(&api.harness));

    let refused = api.post(api.root, json!({ "name": "Day shift" })).await;

    let refused = refused.expect(StatusCode::BAD_REQUEST);
    let violation = &refused.body["context"]["violations"][0];
    assert_eq!(violation["subject"], "configuration");
    assert_eq!(violation["type"], "USER_GROUPS_DISABLED");
    api.get(&uri).await.expect(StatusCode::OK);
    api.patch(&uri, &["\"1\""], json!({ "name": "Late shift" }))
        .await
        .expect(StatusCode::OK);
    let list = api.get(&collection(api.root)).await;
    assert_eq!(list.names(), ["Late shift"]);
}

/// The gateway mounts the routes below its `prefix_path`, and only the address with
/// the prefix leads anywhere.
#[tokio::test]
async fn the_location_has_the_prefix_of_the_gateway() {
    let api = api().await;
    // A prefix that looks like a part of the path.
    for prefix in ["/cf", "/account-management/v1"] {
        let gateway = Router::new().nest(prefix, api.router.clone());
        let uri = format!("{prefix}{}", collection(api.root));
        let name = format!("Group behind {prefix}");
        let create = || {
            let body = Some(json!({ "name": name }));
            let request = json_request("POST", &uri, body, ctx_for(api.root));
            send(&gateway, keyed(request, &[prefix.as_bytes()]))
        };

        let fresh = create().await.expect(StatusCode::CREATED);
        let stored = create().await.expect(StatusCode::CREATED);

        assert_eq!(stored.header(&REPLAYED), "true");
        let location = format!("{prefix}{}", item(api.root, fresh.id()));
        assert_eq!(fresh.header(&header::LOCATION), location);
        assert_eq!(visible(&fresh), visible(&stored));
        let read = json_request("GET", &location, None, ctx_for(api.root));
        let read = send(&gateway, read).await.expect(StatusCode::OK);
        assert_eq!(read.body, fresh.body);
    }
}

/// A client may write the id of the tenant in capital letters. The group has
/// one address all the same, in the fresh answer and in the stored one.
#[tokio::test]
async fn the_location_does_not_repeat_the_spelling_of_the_request() {
    let api = api().await;
    let uri =
        collection(api.root).replace(&api.root.to_string(), &api.root.to_string().to_uppercase());
    assert_ne!(uri, collection(api.root));
    let create = || {
        let body = Some(json!({ "name": "Night shift" }));
        let request = json_request("POST", &uri, body, ctx_for(api.root));
        send(&api.router, keyed(request, &[b"k"]))
    };

    let fresh = create().await.expect(StatusCode::CREATED);
    let stored = create().await.expect(StatusCode::CREATED);

    assert_eq!(stored.header(&REPLAYED), "true");
    let location = item(api.root, fresh.id());
    assert_eq!(fresh.header(&header::LOCATION), location);
    assert_eq!(stored.header(&header::LOCATION), location);
}

#[tokio::test]
async fn a_key_for_another_request_is_409() {
    let api = api().await;
    let created = api.post_keyed(json!({ "name": "One" }), &[b"k"]).await;
    let uri = item(api.root, created.id());
    let body = json!({ "name": "Two" });
    api.patch_keyed(&uri, "\"1\"", body.clone(), &[b"k"])
        .await
        .expect(StatusCode::OK);

    for answer in [
        api.post_keyed(json!({ "name": "Three" }), &[b"k"]).await,
        api.patch_keyed(&uri, "\"2\"", body, &[b"k"]).await,
    ] {
        let answer = answer.expect(StatusCode::CONFLICT);
        assert_eq!(answer.body["context"]["reason"], "IDEMPOTENCY_KEY_REUSED");
        assert_eq!(answer.headers.get(REPLAYED), None);
    }
}

#[tokio::test]
async fn a_key_that_is_not_1_to_255_visible_ascii_characters_is_400() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let uri = item(api.root, group);
    let too_long = [b'k'; 256];

    let bad: [&[&[u8]]; 7] = [
        &[b""],
        &[b"a b"],
        &[b"a\tb"],
        &["schl\u{fc}ssel".as_bytes()],
        &[b"\xff"],
        &[&too_long],
        // Two keys name no request, also when they are equal.
        &[b"k", b"k"],
    ];
    for keys in bad {
        for answer in [
            api.post_keyed(json!({ "name": "New" }), keys).await,
            api.patch_keyed(&uri, "\"1\"", json!({ "name": "New" }), keys)
                .await,
        ] {
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{keys:?}");
            let text = answer.body.to_string();
            assert!(text.contains("Idempotency-Key"), "{text}");
        }
    }
    api.post_keyed(json!({ "name": "New" }), &[&too_long[1..]])
        .await
        .expect(StatusCode::CREATED);
}

// ---- Audit --------------------------------------------------------------

/// Every refused request leaves one line, also the one that the service never
/// sees because a header or the body cannot be read.
#[tracing_test::traced_test]
#[tokio::test]
async fn each_refused_change_leaves_one_line_without_the_name() {
    let api = api().await;
    let group = api.create(api.root, "Night shift").await.id();
    let uri = item(api.root, group);
    let body = || json!({ "name": "Secret name" });

    api.patch(&uri, &[], body())
        .await
        .expect(StatusCode::PRECONDITION_REQUIRED);
    api.patch(&uri, &["\"7\""], body())
        .await
        .expect(StatusCode::PRECONDITION_FAILED);
    api.patch(&uri, &["\"1\""], json!({ "name": ["Secret name"] }))
        .await
        .expect(StatusCode::BAD_REQUEST);
    api.post(api.root, json!({ "Secret name": 1 }))
        .await
        .expect(StatusCode::BAD_REQUEST);

    logs_assert(|lines| {
        let events = event_lines(lines);
        let expected = [
            ("user_group_update", "PRECONDITION_REQUIRED"),
            ("user_group_update", "PRECONDITION_FAILED"),
            ("user_group_update", "VALIDATION"),
            ("user_group_create", "VALIDATION"),
        ];
        if events.len() != expected.len() {
            return Err(format!("expected {} lines, got {events:?}", expected.len()));
        }
        for (line, (operation, reason)) in events.iter().zip(expected) {
            contains_all(
                line,
                [
                    format!("event=\"{operation}\""),
                    "outcome=\"denied\"".to_owned(),
                    format!("reason=\"{reason}\""),
                    format!(" tenant_id={}", api.root),
                ],
            )?;
            if line.contains("Secret name") {
                return Err(format!("the name is in: {line}"));
            }
        }
        Ok(())
    });
}

#[tokio::test]
async fn changes_over_rest_and_the_sdk_leave_the_same_events() {
    let api = api().await;
    let sdk = sdk_client(&api);
    let caller = SecurityContext::builder()
        .subject_id(Uuid::from_u128(0xCAFE))
        .subject_type("user")
        .subject_tenant_id(api.root)
        .build()
        .expect("ctx");
    let post = json_request(
        "POST",
        &collection(api.root),
        Some(json!({ "name": "Over REST" })),
        caller.clone(),
    );

    let over_rest =
        toolkit::api::with_request_id(Some("req-rest".to_owned()), send(&api.router, post))
            .await
            .expect(StatusCode::CREATED);
    let create = CreateUserGroupRequest::new("Over the SDK");
    let options = UserGroupWriteOptions::default();
    let over_sdk = toolkit::api::with_request_id(
        Some("req-sdk".to_owned()),
        sdk.create_user_group(&caller, api.root, create, options),
    )
    .await
    .expect("create");

    let events =
        groups::committed_events(&api.harness.provider, &api.harness.outbox, api.root).await;
    let seen: Vec<_> = events
        .iter()
        .map(|event| (event.group_id, event.correlation_id.as_deref()))
        .collect();
    assert_eq!(
        seen,
        [
            (Some(over_rest.id()), Some("req-rest")),
            (Some(over_sdk.id), Some("req-sdk")),
        ]
    );
    for event in events {
        assert_eq!(event.operation, "user_group_create");
        let actor = event.actor.expect("a caller");
        assert_eq!(actor.subject_id, caller.subject_id());
        assert_eq!(actor.subject_type.as_deref(), Some("user"));
        assert_eq!(actor.subject_tenant_id, api.root);
    }
}

// ---- SDK client ---------------------------------------------------------

fn sdk_client(api: &Api) -> Arc<dyn AccountManagementClient> {
    let services = build_services(&api.harness);
    Arc::new(AccountManagementClientImpl::new(
        services.tenant_service,
        services.user_service,
        services.service_account_service,
        services.user_group_service,
        services.user_group_deletion_service,
        services.user_group_membership_service,
        services.metadata_service,
    ))
}

#[tokio::test]
async fn a_key_names_the_same_request_over_rest_and_the_sdk() {
    let api = api().await;
    let sdk = sdk_client(&api);
    let ctx = ctx_for(api.root);
    let key = || UserGroupWriteOptions::default().with_idempotency_key("k");
    let new = CreateUserGroupRequest::new("Night shift");
    let first = api
        .post_keyed(json!({ "name": "Night shift" }), &[b"k"])
        .await;
    let first = first.expect(StatusCode::CREATED);

    let second = sdk
        .create_user_group(&ctx, api.root, new.clone(), key())
        .await
        .expect("replay");
    let other = sdk
        .create_user_group(&ctx, api.root, CreateUserGroupRequest::new("Other"), key())
        .await
        .expect_err("the key belongs to another request");
    let bad = sdk
        .create_user_group(&ctx, api.root, new, key().with_idempotency_key(""))
        .await
        .expect_err("an empty key");

    assert_eq!((second.id, second.version), (first.id(), 1));
    assert_eq!(second.name, "Night shift");
    assert_eq!((other.status_code(), bad.status_code()), (409, 400));
}

#[tokio::test]
async fn the_sdk_client_offers_the_same_operations_and_errors() {
    let api = api().await;
    let client = sdk_client(&api);
    let ctx = ctx_for(api.root);
    let new = |name: &str| CreateUserGroupRequest::new(name);
    let rename = |name: &str| UpdateUserGroupRequest::new().with_name(name);
    let no_key = UserGroupWriteOptions::default;

    let created = client
        .create_user_group(&ctx, api.root, new(" Night shift "), no_key())
        .await
        .expect("create");
    let renamed = client
        .update_user_group(&ctx, api.root, created.id, 1, rename("Day shift"), no_key())
        .await
        .expect("update");
    let read = client
        .get_user_group(&ctx, api.root, created.id)
        .await
        .expect("get");
    let page = client
        .list_user_groups(&ctx, api.root, ODataQuery::new())
        .await
        .expect("list");

    assert_eq!((created.name.as_str(), created.version), ("Night shift", 1));
    assert_eq!((renamed.name.as_str(), renamed.version), ("Day shift", 2));
    assert_eq!(read, renamed);
    assert_eq!(page.items, [renamed]);

    let limit = ODataQuery::new().with_limit(101);
    let refusals = [
        (
            409,
            client
                .create_user_group(&ctx, api.root, new("DAY shift"), no_key())
                .await
                .err(),
        ),
        (
            400,
            client
                .create_user_group(&ctx, api.root, new(" "), no_key())
                .await
                .err(),
        ),
        (
            412,
            client
                .update_user_group(&ctx, api.root, created.id, 1, rename("Late"), no_key())
                .await
                .err(),
        ),
        (
            400,
            client
                .update_user_group(
                    &ctx,
                    api.root,
                    created.id,
                    2,
                    UpdateUserGroupRequest::new(),
                    no_key(),
                )
                .await
                .err(),
        ),
        (
            404,
            client
                .get_user_group(&ctx, api.root, Uuid::new_v4())
                .await
                .err(),
        ),
        (
            400,
            client.list_user_groups(&ctx, api.root, limit).await.err(),
        ),
    ];
    for (status, refusal) in refusals {
        let err = refusal.expect("a refusal");
        assert_eq!(err.status_code(), status, "{err:?}");
    }
}
