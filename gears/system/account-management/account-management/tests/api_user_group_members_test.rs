//! HTTP tests for the members of user groups,
//! `/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members*`
//! and `/account-management/v1/tenants/{tenant_id}/user-group-memberships`,
//! through the real router and repository on `SQLite`, and the same operations
//! through the in-process `AccountManagementClient`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]

mod common;

use std::any::Any;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management::AccountManagementClientImpl;
use account_management::domain::user::service::DELETION_LIMIT;
use account_management::domain::user_group::membership::model::{
    ADMISSION_LIFETIME, AdmissionLimits,
};
use account_management_sdk::{
    AccountManagementClient, IdpPluginClient, IdpUser, MembershipSelector, TENANT_RESOURCE_TYPE,
    USER_GROUP_MEMBERSHIP_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE, USER_RESOURCE_TYPE,
    UserGroupWriteOptions,
};
use authz_resolver_sdk::PolicyEnforcer;
use axum::Router;
use axum::http::{StatusCode, header};
use serde_json::{Value, json};
use toolkit::api::operation_builder::OperationSpec;
use toolkit::api::{OpenApiRegistry, RouteTimeout};
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{CursorV1, ODataOrderBy, ODataQuery, SortDir, ast};
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::Schema;
use uuid::Uuid;

use common::event_lines::{contains_all, event_lines};
use common::grant_authority::{Behavior, ROLE_NOT_ASSIGNABLE};
use common::groups::{Granted, Rights, one_group, this_tenant, whole_tenant};
use common::membership::{Members, OWNER, OWNER_ADMIN, Settings};
use common::rest::{Answer, REPLAYED, encoded, keyed, send};
use common::*;

/// The API of a process with an active root tenant and an active child. The
/// caller acts in the root and may do everything in both.
struct Api {
    m: Members,
    router: Router,
}

async fn api() -> Api {
    api_with(Settings::default()).await
}

async fn api_with(settings: Settings) -> Api {
    let harness = setup_sqlite().await.expect("sqlite");
    Api::of(Members::with(harness, settings).await)
}

fn group_uri(tenant: impl Display, group: impl Display) -> String {
    format!("/account-management/v1/tenants/{tenant}/user-groups/{group}")
}

fn members_uri(tenant: impl Display, group: impl Display) -> String {
    format!("{}/members", group_uri(tenant, group))
}

fn member_uri(tenant: Uuid, group: Uuid, user: Uuid) -> String {
    format!("{}/{user}", members_uri(tenant, group))
}

/// The links that `filter` selects, with more parameters in `rest`.
fn links_uri(tenant: Uuid, filter: &str, rest: &str) -> String {
    format!(
        "/account-management/v1/tenants/{tenant}/user-group-memberships?%24filter={}{rest}",
        encoded(filter)
    )
}

/// The filter for the links of these users.
fn of_users(users: &[Uuid]) -> String {
    let ids: Vec<_> = users.iter().map(Uuid::to_string).collect();
    format!("user_id in ({})", ids.join(", "))
}

impl Api {
    fn of(m: Members) -> Self {
        let router = build_test_router(&m.services());
        Self { m, router }
    }

    /// The same process behind another policy.
    fn with_policy(&self, enforcer: PolicyEnforcer) -> Self {
        Self::of(self.m.seen_through(enforcer))
    }

    async fn call(&self, method: &str, uri: &str, keys: &[&[u8]]) -> Answer {
        let request = json_request(method, uri, None, ctx_for(self.m.tenant));
        send(&self.router, keyed(request, keys)).await
    }

    async fn get(&self, uri: &str) -> Answer {
        self.call("GET", uri, &[]).await
    }

    async fn put(&self, group: Uuid, user: Uuid, key: &str) -> Answer {
        let uri = member_uri(self.m.tenant, group, user);
        self.call("PUT", &uri, &[key.as_bytes()]).await
    }

    async fn delete(&self, group: Uuid, user: Uuid) -> Answer {
        let uri = member_uri(self.m.tenant, group, user);
        self.call("DELETE", &uri, &[]).await
    }

    /// Store a link past every check, for tests about the lookups.
    async fn link(&self, group: Uuid, user: Uuid) {
        self.m.link(self.m.tenant, group, user).await;
    }

    /// A new group with these members.
    async fn group_of(&self, users: &[Uuid]) -> Uuid {
        let group = self.m.group().await;
        for user in users {
            self.link(group, *user).await;
        }
        group
    }

    /// Follow `next_cursor` from the first page of `uri` and return the items
    /// of each page. Every page has at most `limit` items.
    async fn walk(&self, uri: &str, limit: usize) -> Vec<Vec<Value>> {
        let separator = if uri.contains('?') { '&' } else { '?' };
        let first = format!("{uri}{separator}limit={limit}");
        let mut pages = Vec::new();
        let mut next = first.clone();
        loop {
            let page = self.get(&next).await.expect(StatusCode::OK);
            assert_eq!(page.body["page_info"]["limit"], limit);
            assert!(page.items().len() <= limit);
            pages.push(page.items().to_vec());
            let Some(cursor) = page.next_cursor() else {
                return pages;
            };
            assert!(pages.len() < 20, "the walk does not end");
            next = format!("{first}&cursor={cursor}");
        }
    }
}

/// A right to a list with the names of nobody.
fn bare_list(tenant: Uuid) -> Rights {
    Rights::default().with(
        USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
        "list",
        vec![whole_tenant(tenant)],
    )
}

fn users(count: u128) -> Vec<Uuid> {
    (1..=count).map(Uuid::from_u128).collect()
}

fn user_ids(items: &[Value]) -> Vec<Uuid> {
    items.iter().map(|item| id(item, "user_id")).collect()
}

fn id(item: &Value, field: &str) -> Uuid {
    item[field].as_str().expect(field).parse().expect("uuid")
}

/// User and group of each link.
fn pairs(items: &[Value]) -> Vec<(Uuid, Uuid)> {
    items
        .iter()
        .map(|item| (id(item, "user_id"), id(item, "group_id")))
        .collect()
}

#[track_caller]
fn assert_reason(answer: &Answer, reason: &str) {
    assert_eq!(answer.body["context"]["reason"], reason, "{}", answer.body);
}

// ---- Add and remove -----------------------------------------------------

#[tokio::test]
async fn a_member_is_added_listed_and_removed() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let members = members_uri(api.m.tenant, group);

    let added = api.put(group, user, "k").await;
    let listed = api.get(&members).await.expect(StatusCode::OK);
    let removed = api.delete(group, user).await;
    let left = api.get(&members).await.expect(StatusCode::OK);

    for changed in [added, removed] {
        let changed = changed.expect(StatusCode::NO_CONTENT);
        assert_eq!(changed.body, Value::Null, "204 has no body");
        assert_eq!(changed.headers.get(REPLAYED), None);
        assert_eq!(changed.headers.get(header::ETAG), None);
    }
    assert_eq!(user_ids(listed.items()), [user]);
    assert!(left.items().is_empty());
}

/// The lists have the names of people, and what a caller sees of them changes with the
/// rights. So no cache may keep an answer, a refusal included.
#[tokio::test]
async fn no_answer_about_members_is_stored_by_a_cache() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let tenant = api.m.tenant;
    let member = member_uri(tenant, group, user);
    let hidden = members_uri(tenant, Uuid::new_v4());

    for (method, uri, status) in [
        ("PUT", &member, StatusCode::NO_CONTENT),
        ("GET", &members_uri(tenant, group), StatusCode::OK),
        (
            "GET",
            &links_uri(tenant, &of_users(&[user]), ""),
            StatusCode::OK,
        ),
        ("DELETE", &member, StatusCode::NO_CONTENT),
        ("GET", &hidden, StatusCode::NOT_FOUND),
        ("GET", &links_uri(tenant, "", ""), StatusCode::BAD_REQUEST),
    ] {
        let answer = api.call(method, uri, &[b"k"]).await.expect(status);
        let cache = answer.header(&header::CACHE_CONTROL);
        assert_eq!(cache, "no-store", "{method} {uri}");
    }
}

#[tokio::test]
async fn each_permission_opens_its_own_operation_only() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let tenant = api.m.tenant;
    let member = member_uri(tenant, group, user);
    let by_group = links_uri(tenant, &format!("group_id eq {group}"), "");
    let by_user = links_uri(tenant, &of_users(&[user]), "");

    for granted in ["add", "remove", "list"] {
        let limited = api.with_policy(enforcer_allowing(&[granted]));
        for (action, method, uri, allowed) in [
            ("add", "PUT", &member, StatusCode::NO_CONTENT),
            ("remove", "DELETE", &member, StatusCode::NO_CONTENT),
            ("list", "GET", &members_uri(tenant, group), StatusCode::OK),
            ("list", "GET", &by_group, StatusCode::OK),
            ("list", "GET", &by_user, StatusCode::OK),
        ] {
            let answer = limited.call(method, uri, &[b"k"]).await;
            let expected = if action == granted {
                allowed
            } else {
                StatusCode::FORBIDDEN
            };
            assert_eq!(
                answer.status, expected,
                "{granted} is granted, {method} {uri}: {}",
                answer.body
            );
            if expected == StatusCode::FORBIDDEN {
                assert_reason(&answer, "CROSS_TENANT_DENIED");
            }
        }
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn an_addition_without_a_usable_key_is_400_and_asks_nobody() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let uri = member_uri(api.m.tenant, group, user);
    let too_long = [b'k'; 256];

    let bad: [&[&[u8]]; 5] = [&[], &[b""], &[b"a b"], &[&too_long], &[b"k", b"k"]];
    for keys in bad {
        let answer = api.call("PUT", &uri, keys).await;
        let answer = answer.expect(StatusCode::BAD_REQUEST);
        let text = answer.body.to_string();
        assert!(text.contains("Idempotency-Key"), "{keys:?}: {text}");
    }

    assert_eq!(api.m.asked(), (0, 0));
    assert!(api.m.of(group).await.is_empty());
    logs_assert(|lines| {
        let events = event_lines(lines);
        if events.len() != bad.len() {
            return Err(format!("expected {} lines, got {events:?}", bad.len()));
        }
        events.iter().try_for_each(|line| {
            contains_all(
                line,
                [
                    "event=\"member_added\"".to_owned(),
                    "outcome=\"denied\"".to_owned(),
                    "reason=\"VALIDATION\"".to_owned(),
                    format!(" user_id={user}"),
                ],
            )
        })
    });

    // A removal does not need a key, but a key that is there must be usable.
    api.call("DELETE", &uri, &[b"a b"])
        .await
        .expect(StatusCode::BAD_REQUEST);
    api.call("DELETE", &uri, &[])
        .await
        .expect(StatusCode::NO_CONTENT);
}

/// The answer to an addition is lost, and somebody removes the user. A client
/// that repeats its request must not bring the user back.
#[tokio::test]
async fn a_repeated_addition_does_not_undo_a_removal() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());

    let first = api.put(group, user, "k").await;
    let repeated = api.put(group, user, "k").await;
    assert_eq!(api.m.asked(), (1, 1), "nobody is asked again");
    api.delete(group, user).await.expect(StatusCode::NO_CONTENT);
    let after_removal = api.put(group, user, "k").await;

    assert_eq!(
        first.expect(StatusCode::NO_CONTENT).headers.get(REPLAYED),
        None
    );
    for replay in [repeated, after_removal] {
        let replay = replay.expect(StatusCode::NO_CONTENT);
        assert_eq!(replay.header(&REPLAYED), "true");
        assert_eq!(replay.body, Value::Null);
    }
    assert!(api.m.of(group).await.is_empty(), "the removal stays");

    let added = api.put(group, user, "new").await;
    assert_eq!(
        added.expect(StatusCode::NO_CONTENT).headers.get(REPLAYED),
        None
    );
    assert_eq!(api.m.of(group).await, [user]);

    // The same for a removal with a key.
    let uri = member_uri(api.m.tenant, group, user);
    for replayed in [None, Some("true")] {
        let answer = api.call("DELETE", &uri, &[b"k"]).await;
        let answer = answer.expect(StatusCode::NO_CONTENT);
        let header = answer.headers.get(REPLAYED);
        assert_eq!(header.map(|value| value.to_str().unwrap()), replayed);
    }
}

/// The stored answer needs the right to the group, like every other answer about it.
/// Without the right a repeated request is answered like a new one, and the change is
/// not made a second time.
#[tokio::test]
async fn a_repeated_change_is_answered_only_to_who_may_change_the_group() {
    let api = api().await;
    let (group, other, user) = (api.m.group().await, api.m.group().await, api.m.user());
    let uri = member_uri(api.m.tenant, group, user);
    let limited_to = |granted: Uuid, enabled: bool| {
        let rights = Granted::enforcer(vec![one_group(api.m.tenant, granted)]);
        let m = if enabled {
            api.m.clone()
        } else {
            api.m.switched_off()
        };
        Api::of(m.seen_through(rights))
    };

    for (method, members) in [("PUT", vec![user]), ("DELETE", vec![])] {
        let first = limited_to(group, true).call(method, &uri, &[b"k"]).await;
        first.expect(StatusCode::NO_CONTENT);
        for enabled in [true, false] {
            let hidden = limited_to(other, enabled);
            let repeated = hidden.call(method, &uri, &[b"k"]).await;
            let new = limited_to(other, true).call(method, &uri, &[b"new"]).await;
            let (repeated, new) = (
                repeated.expect(StatusCode::NOT_FOUND),
                new.expect(StatusCode::NOT_FOUND),
            );
            assert_eq!(repeated.body, new.body, "{method}, enabled: {enabled}");
            assert_eq!(repeated.headers.get(REPLAYED), None);

            let visible = limited_to(group, enabled).call(method, &uri, &[b"k"]).await;
            let visible = visible.expect(StatusCode::NO_CONTENT);
            assert_eq!(visible.header(&REPLAYED), "true");
        }
        assert_eq!(api.m.of(group).await, members, "{method}");
    }
}

/// The static provider of the repository has service accounts, which are no
/// users.
#[tokio::test]
async fn whoever_is_no_user_of_the_tenant_gives_one_and_the_same_404() {
    let mut api = api().await;
    let idp: Arc<dyn IdpPluginClient> = Arc::new(static_idp_plugin::domain::Service::new());
    api.router = build_test_router(&TestServices {
        user_group_membership_service: api.m.service_over(Arc::clone(&idp)),
        ..build_services_with(&api.m.harness, idp, empty_metadata_registry())
    });
    let create = |tenant: Uuid, what: &str, body: Value, field: &'static str| {
        let uri = format!("/account-management/v1/tenants/{tenant}/{what}");
        let request = json_request("POST", &uri, Some(body), ctx_for(api.m.tenant));
        let router = &api.router;
        async move {
            let created = send(router, request).await.expect(StatusCode::CREATED);
            id(&created.body, field)
        }
    };
    let (tenant, child) = (api.m.tenant, api.m.child);
    let user = create(tenant, "users", json!({ "username": "ada" }), "id").await;
    let foreign = create(child, "users", json!({ "username": "bob" }), "id").await;
    let account = json!({ "name": "ci", "scopes": [] });
    let service_account = create(tenant, "service-accounts", account, "subject_id").await;
    let group = api.m.group().await;

    let mut shapes = BTreeSet::new();
    for stranger in [Uuid::new_v4(), foreign, service_account] {
        let answer = api.put(group, stranger, "k").await;
        let answer = answer.expect(StatusCode::NOT_FOUND);
        assert_eq!(answer.body["context"]["resource_type"], USER_RESOURCE_TYPE);
        shapes.insert(answer.shape(stranger));
        // A removal says nothing about the user.
        let removed = api.delete(group, stranger).await;
        removed.expect(StatusCode::NO_CONTENT);
    }

    assert_eq!(shapes.len(), 1, "{shapes:?}");
    assert_eq!(api.m.authority.questions(), 0);
    let added = api.put(group, user, "k").await;
    added.expect(StatusCode::NO_CONTENT);
}

/// Every operation answers for a group that the caller cannot see as a read of
/// a group that does not exist.
#[tokio::test]
async fn a_hidden_group_a_foreign_one_and_an_absent_one_give_the_404_of_a_read() {
    let api = api().await;
    let user = api.m.user();
    let hidden = api.group_of(&[user]).await;
    let foreign = api.m.group_in(api.m.child).await;
    let absent = Uuid::new_v4();
    let tenant = api.m.tenant;
    let visible = api.m.group().await;
    let policy = Rights::default()
        .with(
            USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
            "add",
            vec![one_group(tenant, visible)],
        )
        .with(
            USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
            "remove",
            vec![one_group(tenant, visible)],
        )
        .with(
            USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
            "list",
            vec![one_group(tenant, visible)],
        );
    let limited = api.with_policy(policy.enforcer());
    let read = api.get(&group_uri(tenant, absent)).await;
    let read = read.expect(StatusCode::NOT_FOUND);
    assert_eq!(
        read.body["context"]["resource_type"],
        USER_GROUP_RESOURCE_TYPE
    );

    for group in [hidden, foreign, absent] {
        let member = member_uri(tenant, group, user);
        let members = members_uri(tenant, group);
        let links = links_uri(tenant, &format!("group_id eq {group}"), "");
        for (method, uri) in [
            ("PUT", &member),
            ("DELETE", &member),
            ("GET", &members),
            ("GET", &links),
        ] {
            let answer = limited.call(method, uri, &[b"k"]).await;
            let answer = answer.expect(StatusCode::NOT_FOUND);
            assert_eq!(answer.shape(group), read.shape(absent), "{method} {uri}");
        }
    }
    assert_eq!(api.m.of(hidden).await, [user]);
    let members = limited.get(&members_uri(tenant, visible)).await;
    assert!(members.expect(StatusCode::OK).items().is_empty());
}

/// A tenant outside the caller's subtree, whatever its state.
#[tokio::test]
async fn a_hidden_tenant_is_answered_like_an_unknown_one() {
    let api = api().await;
    let suspended = Uuid::new_v4();
    let parent = Some(api.m.tenant);
    let provider = &api.m.harness.provider;
    // No closure row to the root: outside the caller's subtree.
    insert_tenant(
        provider,
        suspended,
        parent,
        "suspended",
        SUSPENDED,
        false,
        1,
    )
    .await
    .expect("seed");
    let unknown = Uuid::new_v4();
    let (group, user) = (Uuid::new_v4(), Uuid::new_v4());

    let answers = |tenant: Uuid| {
        let api = &api;
        async move {
            let member = member_uri(tenant, group, user);
            [
                api.call("PUT", &member, &[b"k"]).await,
                api.call("DELETE", &member, &[]).await,
                api.get(&members_uri(tenant, group)).await,
                api.get(&links_uri(tenant, &of_users(&[user]), "")).await,
            ]
        }
    };
    for (hidden, absent) in answers(suspended)
        .await
        .into_iter()
        .zip(answers(unknown).await)
    {
        let hidden = hidden.expect(StatusCode::NOT_FOUND);
        let absent = absent.expect(StatusCode::NOT_FOUND);
        assert_eq!(
            hidden.body["context"]["resource_type"],
            TENANT_RESOURCE_TYPE
        );
        assert_eq!(hidden.shape(suspended), absent.shape(unknown));
    }
}

#[tokio::test]
async fn a_refusal_of_the_authority_is_403_with_its_reason_and_without_its_detail() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let assigned = api
        .m
        .authority
        .assign(OWNER_ADMIN, api.m.tenant, group, OWNER);
    assigned.await.expect("assign");

    let refused = api.put(group, user, "k").await;

    let refused = refused.expect(StatusCode::FORBIDDEN);
    assert_reason(&refused, ROLE_NOT_ASSIGNABLE);
    let text = refused.body.to_string();
    assert!(!text.contains("may not assign"), "{text}");
    assert!(!text.contains(OWNER), "{text}");
    assert!(api.m.of(group).await.is_empty());
}

#[tokio::test]
async fn nobody_is_added_while_the_authority_or_the_provider_is_down() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());

    api.m.authority.behave(Behavior::Fail);
    let no_authority = api.put(group, user, "k").await;
    api.m.authority.behave(Behavior::Answer);
    api.m.idp.set_down(true);
    let no_provider = api.put(group, user, "k").await;

    for answer in [no_authority, no_provider] {
        let answer = answer.expect(StatusCode::SERVICE_UNAVAILABLE);
        let text = answer.body.to_string();
        assert!(!text.contains("the test wants a failure"), "{text}");
    }
    assert!(api.m.of(group).await.is_empty());

    // Nobody is asked about a removal.
    api.m.authority.behave(Behavior::Fail);
    api.link(group, user).await;
    api.delete(group, user).await.expect(StatusCode::NO_CONTENT);
    assert!(api.m.of(group).await.is_empty());
}

#[tokio::test]
async fn a_user_with_too_many_groups_is_429() {
    let api = api_with(Settings {
        limits: AdmissionLimits::new(1),
        ..Settings::default()
    })
    .await;
    let user = api.m.user();
    api.group_of(&[user]).await;
    let group = api.m.group().await;

    let refused = api.put(group, user, "k").await;

    let refused = refused.expect(StatusCode::TOO_MANY_REQUESTS);
    let violation = &refused.body["context"]["violations"][0];
    assert_eq!(violation["subject"], "user_group_memberships");
    assert!(api.m.of(group).await.is_empty());
}

#[tokio::test]
async fn a_deletion_in_progress_refuses_a_member_and_still_shows_the_links() {
    let api = api().await;
    let (member, leaving, user) = (api.m.user(), api.m.user(), api.m.user());
    let group = api.group_of(&[member]).await;
    api.m.start_user_deletion(leaving).await;

    let user_refused = api.put(group, leaving, "k").await;
    api.m.begin_deletion(group).await;
    let group_refused = api.put(group, user, "k").await;

    for (refused, reason) in [
        (user_refused, "USER_DELETION_PENDING"),
        (group_refused, "GROUP_DELETING"),
    ] {
        let refused = refused.expect(StatusCode::CONFLICT);
        assert_reason(&refused, reason);
        // The reason says enough about a person.
        let detail = refused.body["detail"].as_str().expect("a detail");
        for user in [leaving, user] {
            assert!(!detail.contains(&user.to_string()), "{detail}");
        }
    }
    for uri in [
        members_uri(api.m.tenant, group),
        links_uri(api.m.tenant, &format!("group_id eq {group}"), ""),
        links_uri(api.m.tenant, &of_users(&[member]), ""),
    ] {
        let page = api.get(&uri).await.expect(StatusCode::OK);
        assert_eq!(user_ids(page.items()), [member], "{uri}");
    }
    let removed = api.delete(group, member).await;
    removed.expect(StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_group_that_changes_during_an_addition_is_409_and_the_request_can_be_repeated() {
    let api = api().await;
    let (group, user) = (api.m.group().await, api.m.user());
    let removing = api.m.clone();
    api.m.authority.meanwhile(async move {
        removing.remove(group, user).await.expect("remove");
    });

    let refused = api.put(group, user, "k").await;
    let repeated = api.put(group, user, "k").await;

    let refused = refused.expect(StatusCode::CONFLICT);
    assert_reason(&refused, "GROUP_CHANGED");
    let detail = refused.body["detail"].as_str().expect("a text");
    for told in ["can be sent again", "same `Idempotency-Key`"] {
        assert!(detail.contains(told), "{told}: {detail}");
    }
    let repeated = repeated.expect(StatusCode::NO_CONTENT);
    assert_eq!(repeated.headers.get(REPLAYED), None, "a new answer");
}

/// Remembers the declared time limit of each operation.
#[derive(Default)]
struct Limits(Mutex<HashMap<String, RouteTimeout>>);

impl OpenApiRegistry for Limits {
    fn register_operation(&self, spec: &OperationSpec) {
        let operation = format!("{} {}", spec.method, spec.path);
        let mut limits = self.0.lock().unwrap();
        limits.insert(operation, spec.request_timeout);
    }

    fn ensure_schema_raw(&self, name: &str, _: Vec<(String, RefOr<Schema>)>) -> String {
        name.to_owned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The gateway ends a request after 30 seconds by default. An addition and the
/// deletion of a user may need twice that time, and a client that gets a 504 does not
/// know how it ended.
#[tokio::test]
async fn the_gateway_waits_for_a_request_as_long_as_it_may_take() {
    let limits = Limits::default();
    drop(router_with(&api().await.m.services(), &limits));

    let limits = limits.0.lock().unwrap();
    let limit = |operation: &str| limits[operation];
    let member = members_uri("{tenant_id}", "{group_id}") + "/{user_id}";
    let RouteTimeout::Custom(addition) = limit(&format!("PUT {member}")) else {
        panic!("an addition has no time limit of its own");
    };
    let checks = ADMISSION_LIFETIME.unsigned_abs();
    assert!(checks < addition && addition <= checks + Duration::from_secs(10));
    assert_eq!(limit(&format!("DELETE {member}")), RouteTimeout::Inherit);

    let user = "DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id}";
    let RouteTimeout::Custom(deletion) = limit(user) else {
        panic!("the deletion of a user has no time limit of its own");
    };
    assert!(DELETION_LIMIT < deletion);
    // What the design tells operators about `defaults.max_request_timeout`.
    assert!(deletion.max(addition) <= Duration::from_secs(70));
}

/// A deployment that has groups can switch them off and still take rights away.
#[tokio::test]
async fn only_the_addition_is_refused_while_user_groups_are_off() {
    let api = api().await;
    let (user, new) = (api.m.user(), api.m.user());
    let group = api.m.group().await;
    api.put(group, user, "k")
        .await
        .expect(StatusCode::NO_CONTENT);
    let asked = api.m.asked();
    let off = Api::of(api.m.switched_off());

    let refused = off.put(group, new, "k").await;
    let repeated = off.put(group, user, "k").await;

    let refused = refused.expect(StatusCode::BAD_REQUEST);
    let violation = &refused.body["context"]["violations"][0];
    assert_eq!(violation["type"], "USER_GROUPS_DISABLED");
    let repeated = repeated.expect(StatusCode::NO_CONTENT);
    assert_eq!(repeated.header(&REPLAYED), "true");
    assert_eq!(api.m.asked(), asked, "nobody is asked");
    for uri in [
        members_uri(api.m.tenant, group),
        links_uri(api.m.tenant, &of_users(&[user, new]), ""),
    ] {
        let page = off.get(&uri).await.expect(StatusCode::OK);
        assert_eq!(user_ids(page.items()), [user], "{uri}");
    }
    let removed = off.delete(group, user).await;
    removed.expect(StatusCode::NO_CONTENT);
}

// ---- Pages --------------------------------------------------------------

#[tokio::test]
async fn the_members_of_a_group_come_in_pages_ordered_by_user() {
    let api = api().await;
    let users = users(5);
    // Stored in another order than they are listed.
    let stored: Vec<_> = users.iter().rev().copied().collect();
    let group = api.group_of(&stored).await;
    api.group_of(&[Uuid::from_u128(9)]).await;
    let uri = members_uri(api.m.tenant, group);

    let pages = api.walk(&uri, 2).await;

    let sizes: Vec<_> = pages.iter().map(Vec::len).collect();
    assert_eq!(sizes, [2, 2, 1]);
    assert_eq!(user_ids(&pages.concat()), users);
    // The default page is large enough for all.
    let page = api.get(&uri).await.expect(StatusCode::OK);
    assert_eq!(user_ids(page.items()), users);
    assert_eq!(page.body["page_info"]["limit"], 50);
}

#[tokio::test]
async fn the_links_of_several_users_come_in_pages_ordered_by_user_and_group() {
    let api = api().await;
    let users = users(4);
    let one = api.group_of(&[users[0], users[1], users[3]]).await;
    let two = api.group_of(&[users[0], users[1]]).await;
    let three = api.group_of(&[users[0]]).await;
    let mut expected = vec![
        (users[0], one),
        (users[0], two),
        (users[0], three),
        (users[1], one),
        (users[1], two),
    ];
    expected.sort_unstable();
    // The third user is in no group and the fourth is not asked for. Neither
    // the order nor a repeated id changes the answer.
    let asked = [users[2], users[1], users[0], users[1]];
    let uri = links_uri(api.m.tenant, &of_users(&asked), "");

    let pages = api.walk(&uri, 2).await;

    let sizes: Vec<_> = pages.iter().map(Vec::len).collect();
    assert_eq!(sizes, [2, 2, 1]);
    assert_eq!(pairs(&pages.concat()), expected);

    let uri = links_uri(api.m.tenant, &format!("group_id eq {one}"), "");
    let pages = api.walk(&uri, 2).await;
    assert_eq!(
        pairs(&pages.concat()),
        [(users[0], one), (users[1], one), (users[3], one)]
    );
}

#[tokio::test]
async fn a_page_size_outside_1_to_100_is_400() {
    let api = api().await;
    let user = api.m.user();
    let group = api.group_of(&[user]).await;
    let members = format!("{}?", members_uri(api.m.tenant, group));
    let links = links_uri(api.m.tenant, &of_users(&[user]), "&");

    for uri in [members, links] {
        for (limit, status) in [
            ("0", StatusCode::BAD_REQUEST),
            ("1", StatusCode::OK),
            ("100", StatusCode::OK),
            ("101", StatusCode::BAD_REQUEST),
        ] {
            let answer = api.get(&format!("{uri}limit={limit}")).await;
            assert_eq!(answer.status, status, "{uri}{limit}: {}", answer.body);
        }
    }
}

// ---- Filters ------------------------------------------------------------

#[tokio::test]
async fn only_1_to_100_users_or_one_group_can_be_asked_for() {
    let api = api().await;
    let user = Uuid::from_u128(1);
    let group = api.group_of(&[user]).await;
    let base = format!(
        "/account-management/v1/tenants/{}/user-group-memberships",
        api.m.tenant
    );
    let filtered = |filter: &str| links_uri(api.m.tenant, filter, "");
    let mut repeated = users(100);
    repeated.push(user);

    let mut refused = vec![
        base.clone(),
        format!("{base}?limit=10"),
        format!("{base}?user_id={user}"),
        format!("{base}?group_id={group}"),
        filtered(""),
        filtered("  "),
        filtered("user_id in ()"),
        filtered(&of_users(&users(101))),
        // The bound is on what is sent.
        filtered(&of_users(&repeated)),
    ];
    for filter in [
        format!("user_id eq {user}"),
        format!("user_id ne {user}"),
        format!("group_id ne {group}"),
        format!("group_id in ({group})"),
        format!("group_id eq {group} and user_id in ({user})"),
        format!("group_id eq {group} or user_id in ({user})"),
        format!("not (user_id in ({user}))"),
        format!("not (group_id eq {group})"),
        format!("group_id eq '{group}'"),
        "group_id eq null".to_owned(),
        "user_id in ('all')".to_owned(),
        format!("tenant_id eq {}", api.m.tenant),
        "group_name eq 'Admins'".to_owned(),
    ] {
        refused.push(filtered(&filter));
    }
    for uri in refused {
        let answer = api.get(&uri).await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{uri}: {}",
            answer.body
        );
    }

    for filter in [of_users(&users(100)), format!("group_id eq {group}")] {
        let page = api.get(&filtered(&filter)).await.expect(StatusCode::OK);
        assert_eq!(pairs(page.items()), [(user, group)]);
    }
}

/// An option that has no effect would let the caller take a page for something
/// that it is not.
#[tokio::test]
async fn an_option_that_a_lookup_would_ignore_is_refused() {
    let api = api().await;
    let user = api.m.user();
    let group = api.group_of(&[user]).await;
    let members = members_uri(api.m.tenant, group);
    let filter = encoded(&format!("user_id in ({user})"));

    for uri in [
        format!("{members}?%24filter={filter}"),
        format!("{members}?%24orderby=user_id%20desc"),
        links_uri(
            api.m.tenant,
            &of_users(&[user]),
            "&%24orderby=group_id%20asc",
        ),
        format!("{members}?%24select=user_id"),
        links_uri(api.m.tenant, &of_users(&[user]), "&%24select=user_id"),
        // The platform has no total for a page with a cursor.
        format!("{members}?%24count=true"),
        links_uri(api.m.tenant, &of_users(&[user]), "&%24count=true"),
    ] {
        let answer = api.get(&uri).await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{uri}: {}",
            answer.body
        );
    }
}

// ---- Visibility ---------------------------------------------------------

#[tokio::test]
async fn a_grant_for_one_group_limits_rows_and_pages() {
    let api = api().await;
    let users = users(3);
    let (one, two, three) = (users[0], users[1], users[2]);
    let hidden = api.group_of(&[one, two, three]).await;
    let granted = api.group_of(&[one, three]).await;
    let tenant = api.m.tenant;
    let policy = Rights::default().with(
        USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
        "list",
        vec![one_group(tenant, granted)],
    );
    let limited = api.with_policy(policy.enforcer());
    let by_users = links_uri(tenant, &of_users(&users), "");

    let page = limited.get(&by_users).await.expect(StatusCode::OK);
    let pages = limited.walk(&by_users, 1).await;
    let members = limited
        .get(&members_uri(tenant, granted))
        .await
        .expect(StatusCode::OK);

    let visible = [(one, granted), (three, granted)];
    assert_eq!(pairs(page.items()), visible);
    assert_eq!(pairs(&pages.concat()), visible);
    assert_eq!(pages.len(), 2, "no page is short for a hidden link");
    assert_eq!(user_ids(members.items()), [one, three]);
    let text = format!("{}{}", page.body, members.body);
    assert!(!text.contains(&hidden.to_string()), "{text}");

    // A user in hidden groups only, one in no group and one who does not exist
    // give the same answer.
    let mut answers = BTreeSet::new();
    for user in [two, api.m.user(), Uuid::new_v4()] {
        let uri = links_uri(tenant, &of_users(&[user]), "");
        let answer = limited.get(&uri).await.expect(StatusCode::OK);
        assert!(answer.items().is_empty());
        answers.insert(answer.shape(user));
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
}

/// The same id can be a user of two tenants. A lookup never leaves the tenant
/// of the path, although the caller may see both.
#[tokio::test]
async fn a_lookup_stays_in_its_tenant() {
    let api = api().await;
    let user = Uuid::from_u128(1);
    let group = api.group_of(&[user]).await;
    let foreign = api.m.group_in(api.m.child).await;
    api.m.link(api.m.child, foreign, user).await;

    for (tenant, group) in [(api.m.tenant, group), (api.m.child, foreign)] {
        let uri = links_uri(tenant, &of_users(&[user]), "");
        let page = api.get(&uri).await.expect(StatusCode::OK);
        assert_eq!(pairs(page.items()), [(user, group)]);
    }
}

#[tokio::test]
async fn a_cursor_continues_only_the_list_it_was_issued_for() {
    let api = api().await;
    let users = users(3);
    let group = api.group_of(&users).await;
    let other = api.group_of(&users).await;
    let tenant = api.m.tenant;
    let foreign = api.m.group_in(api.m.child).await;
    let members = format!("{}?limit=1", members_uri(tenant, group));
    let links = links_uri(tenant, &of_users(&users), "&limit=1");
    let cursor_of = |uri: &str| {
        let (api, uri) = (&api, uri.to_owned());
        async move {
            let page = api.get(&uri).await.expect(StatusCode::OK);
            page.next_cursor().expect("another page").to_owned()
        }
    };
    let of_members = cursor_of(&members).await;
    let of_links = cursor_of(&links).await;

    let mismatched = [
        format!("{}?limit=1&cursor={of_members}", members_uri(tenant, other)),
        format!(
            "{}?limit=1&cursor={of_members}",
            members_uri(api.m.child, foreign)
        ),
        format!("{links}&cursor={of_members}"),
        format!("{members}&cursor={of_links}"),
        links_uri(
            tenant,
            &of_users(&users[..2]),
            &format!("&cursor={of_links}"),
        ),
        links_uri(
            tenant,
            &format!("group_id eq {group}"),
            &format!("&cursor={of_links}"),
        ),
        links_uri(
            api.m.child,
            &of_users(&users),
            &format!("&cursor={of_links}"),
        ),
    ];
    for uri in mismatched {
        let answer = api.get(&uri).await.expect(StatusCode::BAD_REQUEST);
        let text = answer.body.to_string();
        assert!(text.contains("FILTER_MISMATCH"), "{uri}: {text}");
    }

    let other_policy = api.with_policy(bare_list(tenant).enforcer());
    for (uri, cursor) in [(&members, &of_members), (&links, &of_links)] {
        let uri = format!("{uri}&cursor={cursor}");
        // Another caller with the same rights.
        let ctx = ctx_for_with_subject(tenant, OWNER_ADMIN);
        let another_caller = send(&api.router, json_request("GET", &uri, None, ctx)).await;
        // The same caller with other rights.
        let other_rights = other_policy.get(&uri).await;
        for answer in [another_caller, other_rights] {
            let text = answer.expect(StatusCode::BAD_REQUEST).body.to_string();
            assert!(text.contains("FILTER_MISMATCH"), "{uri}: {text}");
        }
        let continued = api.get(&uri).await;
        assert_eq!(continued.expect(StatusCode::OK).items().len(), 1);
    }

    // The order and a repetition of the ids do not make another list.
    let same = [users[2], users[0], users[1], users[0]];
    let rest = format!("&limit=1&cursor={of_links}");
    api.get(&links_uri(tenant, &of_users(&same), &rest))
        .await
        .expect(StatusCode::OK);
}

// ---- Names --------------------------------------------------------------

const FULL_NAME: &str = "Ada Lovelace";
const LOGIN: &str = "ada.l";

/// A user with a display name.
fn ada(api: &Api) -> Uuid {
    let user = IdpUser::new(Uuid::new_v4(), LOGIN).with_display_name(FULL_NAME);
    let id = user.id;
    api.m.idp.insert(api.m.tenant, user);
    id
}

/// The name of the group in the store.
async fn name_of(api: &Api, group: Uuid) -> String {
    api.m.stored_group(group).await.name
}

#[tokio::test]
async fn a_caller_with_both_rights_gets_the_names() {
    let api = api().await;
    let user = ada(&api);
    let group = api.group_of(&[user]).await;
    let tenant = api.m.tenant;
    let link = json!([{
        "user_id": user,
        "group_id": group,
        "group_name": name_of(&api, group).await,
        "user_display_name": FULL_NAME,
    }]);

    let members = api.get(&members_uri(tenant, group)).await;
    let by_user = api.get(&links_uri(tenant, &of_users(&[user]), "")).await;
    let by_group = links_uri(tenant, &format!("group_id eq {group}"), "");
    let by_group = api.get(&by_group).await;

    assert_eq!(
        members.expect(StatusCode::OK).body["items"],
        json!([{ "user_id": user, "display_name": FULL_NAME, "username": LOGIN }])
    );
    assert_eq!(by_user.expect(StatusCode::OK).body["items"], link);
    assert_eq!(by_group.expect(StatusCode::OK).body["items"], link);
}

/// Each name needs its own right. The links are the same without it.
#[tokio::test]
async fn a_name_is_left_out_without_the_right_to_it() {
    let api = api().await;
    let user = ada(&api);
    let group = api.group_of(&[user]).await;
    let tenant = api.m.tenant;
    let group_name = name_of(&api, group).await;
    let with_users =
        |rights: Rights| rights.with(USER_RESOURCE_TYPE, "list", vec![this_tenant(tenant)]);
    let with_groups =
        |rights: Rights| rights.with(USER_GROUP_RESOURCE_TYPE, "read", vec![whole_tenant(tenant)]);

    for (rights, sees_user, sees_group) in [
        (bare_list(tenant), false, false),
        (with_users(bare_list(tenant)), true, false),
        (with_groups(bare_list(tenant)), false, true),
        (with_groups(with_users(bare_list(tenant))), true, true),
    ] {
        let limited = api.with_policy(rights.enforcer());
        let reads = api.m.idp.reads();
        let members = limited.get(&members_uri(tenant, group)).await;
        let links = limited
            .get(&links_uri(tenant, &of_users(&[user]), ""))
            .await;

        let mut member = json!({ "user_id": user });
        let mut link = json!({ "user_id": user, "group_id": group });
        if sees_user {
            member["display_name"] = json!(FULL_NAME);
            member["username"] = json!(LOGIN);
            link["user_display_name"] = json!(FULL_NAME);
        }
        if sees_group {
            link["group_name"] = json!(group_name);
        }
        let members = members.expect(StatusCode::OK);
        let links = links.expect(StatusCode::OK);
        assert_eq!(members.body["items"], json!([member]));
        assert_eq!(links.body["items"], json!([link]));
        let read = api.m.idp.reads() - reads;
        assert_eq!(read, if sees_user { 2 } else { 0 }, "reads of the user");
    }
}

/// The right to list members of a group is not the right to read its name.
#[tokio::test]
async fn the_name_of_a_group_follows_the_right_to_read_that_group() {
    let api = api().await;
    let user = api.m.user();
    let (named, unnamed) = (api.group_of(&[user]).await, api.group_of(&[user]).await);
    let tenant = api.m.tenant;
    let rights = bare_list(tenant).with(
        USER_GROUP_RESOURCE_TYPE,
        "read",
        vec![one_group(tenant, named)],
    );
    let limited = api.with_policy(rights.enforcer());

    let page = limited
        .get(&links_uri(tenant, &of_users(&[user]), ""))
        .await;

    let page = page.expect(StatusCode::OK);
    assert_eq!(page.items().len(), 2);
    for item in page.items() {
        let expected = (id(item, "group_id") == named).then_some(name_of(&api, named).await);
        assert_eq!(
            item.get("group_name").and_then(Value::as_str),
            expected.as_deref()
        );
    }
    assert!(page.body.to_string().contains(&unnamed.to_string()));
}

#[tokio::test]
async fn a_name_that_cannot_be_read_leaves_the_link_in_the_page() {
    let api = api().await;
    let (known, broken, deleted) = (ada(&api), ada(&api), ada(&api));
    let group = api.group_of(&[known, broken, deleted]).await;
    let tenant = api.m.tenant;
    api.m.idp.break_record(broken, "broken");
    api.m.idp.delete(tenant, deleted);
    let everybody = sorted(vec![known, broken, deleted]);
    let members = members_uri(tenant, group);
    let links = links_uri(tenant, &of_users(&everybody), "");

    for provider_down in [false, true] {
        api.m.idp.set_down(provider_down);
        for (uri, field) in [(&members, "display_name"), (&links, "user_display_name")] {
            let page = api.get(uri).await.expect(StatusCode::OK);
            assert_eq!(user_ids(page.items()), everybody);
            for item in page.items() {
                let named = !provider_down && id(item, "user_id") == known;
                let name = named.then_some(FULL_NAME);
                assert_eq!(item.get(field).and_then(Value::as_str), name, "{uri}");
            }
        }
    }
}

/// The names are in the answers of the callers who may read them, and nowhere
/// else.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_name_of_a_user_never_reaches_a_log_line_or_an_error() {
    let api = api().await;
    let (user, broken) = (ada(&api), ada(&api));
    let group = api.group_of(&[broken]).await;
    api.m
        .idp
        .break_record(broken, &format!("cannot read {FULL_NAME} ({LOGIN})"));
    let tenant = api.m.tenant;
    let uris = [
        members_uri(tenant, group),
        links_uri(tenant, &of_users(&[user, broken]), ""),
    ];

    api.put(group, user, "k")
        .await
        .expect(StatusCode::NO_CONTENT);
    let refused = api.put(group, broken, "k").await;
    for uri in &uris {
        let page = api.get(uri).await.expect(StatusCode::OK);
        assert!(page.body.to_string().contains(FULL_NAME));
    }

    let refused = refused.expect(StatusCode::SERVICE_UNAVAILABLE);
    let text = refused.body.to_string();
    assert!(!text.contains(FULL_NAME) && !text.contains(LOGIN), "{text}");
    logs_assert(|lines| {
        let named = |line: &&&str| line.contains(FULL_NAME) || line.contains(LOGIN);
        match lines.iter().find(named) {
            None => Ok(()),
            Some(line) => Err(format!("a name is in: {line}")),
        }
    });
}

// ---- SDK client ---------------------------------------------------------

fn sdk_client(api: &Api) -> Arc<dyn AccountManagementClient> {
    let services = api.m.services();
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

fn no_key() -> UserGroupWriteOptions {
    UserGroupWriteOptions::default()
}

fn key(key: &str) -> UserGroupWriteOptions {
    no_key().with_idempotency_key(key)
}

#[tokio::test]
async fn the_sdk_client_adds_lists_and_removes_members() {
    let api = api().await;
    let (sdk, ctx, tenant) = (sdk_client(&api), ctx_for(api.m.tenant), api.m.tenant);
    let user = ada(&api);
    let group = api.m.group().await;
    let group_name = name_of(&api, group).await;

    sdk.add_user_group_member(&ctx, tenant, group, user, "k".to_owned())
        .await
        .expect("add");
    let members = sdk
        .list_user_group_members(&ctx, tenant, group, ODataQuery::new())
        .await
        .expect("members");
    let mut links = Vec::new();
    for selector in [
        MembershipSelector::Users(vec![user, user]),
        MembershipSelector::Group(group),
    ] {
        let page = sdk
            .list_user_group_memberships(&ctx, tenant, selector, ODataQuery::new())
            .await
            .expect("links");
        links.extend(page.items);
    }

    let [member] = members.items.as_slice() else {
        panic!("unexpected members: {members:?}");
    };
    assert_eq!(member.user_id, user);
    assert_eq!(member.display_name.as_deref(), Some(FULL_NAME));
    assert_eq!(member.username.as_deref(), Some(LOGIN));
    assert_eq!(links.len(), 2);
    for link in links {
        assert_eq!((link.user_id, link.group_id), (user, group));
        assert_eq!(link.group_name.as_deref(), Some(group_name.as_str()));
        assert_eq!(link.user_display_name.as_deref(), Some(FULL_NAME));
    }

    // A key names the same request over REST and the SDK.
    let over_rest = api.put(group, user, "k").await;
    let over_rest = over_rest.expect(StatusCode::NO_CONTENT);
    assert_eq!(over_rest.header(&REPLAYED), "true");
    sdk.remove_user_group_member(&ctx, tenant, group, user, key("k"))
        .await
        .expect("remove");
    sdk.add_user_group_member(&ctx, tenant, group, user, "k".to_owned())
        .await
        .expect("the first answer");
    assert!(api.m.of(group).await.is_empty(), "the removal stays");
}

/// What a caller learns from an error: the status and the whole body.
fn problem(err: &CanonicalError) -> (u16, String) {
    let problem = toolkit_canonical_errors::Problem::from(err.clone());
    let body = serde_json::to_string(&problem).expect("JSON");
    (err.status_code(), body)
}

#[tokio::test]
async fn the_sdk_client_gives_the_errors_of_rest() {
    let api = api().await;
    let (sdk, ctx, tenant) = (sdk_client(&api), ctx_for(api.m.tenant), api.m.tenant);
    let user = api.m.user();
    let group = api.group_of(&[user]).await;
    let absent = Uuid::from_u128(0xAB5E);
    let page = |limit: u64| ODataQuery::new().with_limit(limit);

    let mut compared = Vec::new();
    for (group, user, key) in [(group, absent, "k"), (absent, user, "k"), (group, user, "")] {
        let over_sdk = sdk
            .add_user_group_member(&ctx, tenant, group, user, key.to_owned())
            .await;
        compared.push((over_sdk.err(), api.put(group, user, key).await));
    }
    let over_sdk = sdk
        .remove_user_group_member(&ctx, tenant, absent, user, no_key())
        .await;
    compared.push((over_sdk.err(), api.delete(absent, user).await));
    for (group, limit) in [(absent, 10), (group, 101)] {
        let over_sdk = sdk
            .list_user_group_members(&ctx, tenant, group, page(limit))
            .await;
        let uri = format!("{}?limit={limit}", members_uri(tenant, group));
        compared.push((over_sdk.err(), api.get(&uri).await));
    }
    for (selector, filter, limit) in [
        (
            MembershipSelector::Group(absent),
            format!("group_id eq {absent}"),
            10,
        ),
        (
            MembershipSelector::Users(users(101)),
            of_users(&users(101)),
            10,
        ),
        (
            MembershipSelector::Users(vec![user]),
            of_users(&[user]),
            101,
        ),
    ] {
        let over_sdk = sdk
            .list_user_group_memberships(&ctx, tenant, selector, page(limit))
            .await;
        let uri = links_uri(tenant, &filter, &format!("&limit={limit}"));
        compared.push((over_sdk.err(), api.get(&uri).await));
    }

    for (over_sdk, over_rest) in compared {
        let (status, body) = problem(&over_sdk.expect("a refusal"));
        assert_eq!(status, over_rest.status.as_u16(), "{body}");
        let over_sdk: Value = serde_json::from_str(&body).expect("JSON");
        for field in ["type", "title", "detail", "context"] {
            assert_eq!(over_sdk[field], over_rest.body[field], "{field}");
        }
    }
}

/// The type of `query` allows more than a lookup takes.
#[tokio::test]
async fn the_sdk_client_refuses_a_query_that_it_would_have_to_ignore() {
    let api = api().await;
    let (sdk, ctx, tenant) = (sdk_client(&api), ctx_for(api.m.tenant), api.m.tenant);
    let user = api.m.user();
    let group = api.group_of(&[user]).await;
    let filter = ast::Expr::In(
        Box::new(ast::Expr::Identifier("user_id".to_owned())),
        vec![ast::Expr::Value(ast::Value::Uuid(user))],
    );
    let order = ODataOrderBy::empty().ensure_tiebreaker("user_id", SortDir::Desc);
    let foreign_cursor = CursorV1 {
        k: vec![user.to_string(), group.to_string()],
        o: SortDir::Asc,
        s: "+user_id,+group_id".to_owned(),
        f: None,
        d: "fwd".to_owned(),
    };

    for query in [
        ODataQuery::new().with_filter(filter),
        ODataQuery::new().with_order(order),
        ODataQuery::new().with_select(vec!["user_id".to_owned()]),
        ODataQuery::new().with_cursor(foreign_cursor),
    ] {
        let members = sdk
            .list_user_group_members(&ctx, tenant, group, query.clone())
            .await
            .err();
        let selector = MembershipSelector::Users(vec![user]);
        let links = sdk
            .list_user_group_memberships(&ctx, tenant, selector, query)
            .await
            .err();
        for refusal in [members, links] {
            assert_eq!(refusal.expect("a refusal").status_code(), 400);
        }
    }
    let nobody = MembershipSelector::Users(Vec::new());
    let refusal = sdk
        .list_user_group_memberships(&ctx, tenant, nobody, ODataQuery::new())
        .await
        .expect_err("no user");
    assert_eq!(refusal.status_code(), 400);
}
