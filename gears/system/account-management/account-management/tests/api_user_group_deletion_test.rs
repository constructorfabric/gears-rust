//! HTTP tests for the deletion of user groups,
//! `DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}` and
//! `GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}`,
//! through the real router and repository on `SQLite`, and the same operations
//! through the in-process `AccountManagementClient`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::doc_markdown)]

mod common;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use account_management::AccountManagementClientImpl;
use account_management::domain::user_group::membership::model::ADMISSION_LIFETIME;
use account_management::infra::storage::entity::user_group_operations;
use account_management_sdk::{
    AccountManagementClient, USER_GROUP_RESOURCE_TYPE, UserGroupDeletion, UserGroupDeletionOutcome,
    UserGroupWriteOptions,
};
use authz_resolver_sdk::PolicyEnforcer;
use axum::Router;
use axum::http::{HeaderValue, StatusCode, header};
use sea_orm::EntityTrait;
use sea_orm::sea_query::Expr;
use serde_json::{Value, json};
use time::OffsetDateTime;
use toolkit::api::operation_builder::OperationSpec;
use toolkit::api::{OpenApiRegistry, RouteTimeout};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::SecureUpdateExt;
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::Schema;
use uuid::Uuid;

use common::event_lines::{contains_all, event_lines};
use common::grant_authority::Behavior;
use common::groups::{Rights, one_group, whole_tenant};
use common::membership::{Members, OWNER, OWNER_ADMIN};
use common::rest::{Answer, REPLAYED, keyed, send};
use common::*;

/// The API of a process with an active root tenant and a grant authority. The
/// caller acts in the root and may do everything.
struct Api {
    m: Members,
    router: Router,
}

async fn api() -> Api {
    let m = Members::new(setup_sqlite().await.expect("sqlite")).await;
    let router = build_test_router(&m.services());
    Api { m, router }
}

fn group_uri(tenant: Uuid, group: Uuid) -> String {
    format!("/account-management/v1/tenants/{tenant}/user-groups/{group}")
}

fn deletion_uri(tenant: Uuid, operation: Uuid) -> String {
    format!("/account-management/v1/tenants/{tenant}/user-group-deletions/{operation}")
}

impl Answer {
    /// The last part of the address of a deletion.
    #[track_caller]
    fn operation(&self) -> Uuid {
        let location = self.header(&header::LOCATION);
        let (_, id) = location.rsplit_once('/').expect("a path");
        id.parse().expect("a UUID")
    }

    #[track_caller]
    fn assert_has_no(&self, names: &[header::HeaderName]) {
        for name in names {
            assert_eq!(self.headers.get(name), None, "{name}");
        }
    }
}

impl Api {
    /// The same process, whose caller may do this and nothing else about
    /// deletions.
    fn with_rights(&self, enforcer: PolicyEnforcer) -> Self {
        let services = TestServices {
            user_group_deletion_service: self.m.group_deletion_service(enforcer),
            ..self.m.services()
        };
        Self {
            m: self.m.clone(),
            router: build_test_router(&services),
        }
    }

    async fn get(&self, uri: &str) -> Answer {
        let request = json_request("GET", uri, None, ctx_for(self.m.tenant));
        send(&self.router, request).await
    }

    /// A DELETE with one `If-Match` header line per value.
    async fn delete_with(&self, group: Uuid, if_match: &[&str], keys: &[&[u8]]) -> Answer {
        let uri = group_uri(self.m.tenant, group);
        let mut request = json_request("DELETE", &uri, None, ctx_for(self.m.tenant));
        for value in if_match {
            let value = HeaderValue::from_str(value).expect("header value");
            request.headers_mut().append(header::IF_MATCH, value);
        }
        send(&self.router, keyed(request, keys)).await
    }

    async fn delete(&self, group: Uuid, version: i64) -> Answer {
        self.delete_with(group, &[&format!("\"{version}\"")], &[])
            .await
    }

    async fn delete_keyed(&self, group: Uuid, version: i64, key: &str) -> Answer {
        let if_match = format!("\"{version}\"");
        self.delete_with(group, &[&if_match], &[key.as_bytes()])
            .await
    }

    /// Start a deletion that the authority says nothing about.
    async fn pending(&self, group: Uuid) -> Answer {
        self.m.authority.behave(Behavior::Fail);
        let answer = self.delete(group, 1).await.expect(StatusCode::ACCEPTED);
        self.m.authority.behave(Behavior::Answer);
        answer
    }
}

#[track_caller]
fn assert_reason(answer: &Answer, reason: &str) {
    assert_eq!(answer.body["context"]["reason"], reason, "{}", answer.body);
}

// ---- The answers of a deletion ------------------------------------------

#[tokio::test]
async fn a_group_without_a_role_is_deleted_with_204() {
    let api = api().await;
    let group = api.m.group().await;

    let answer = api.delete(group, 1).await.expect(StatusCode::NO_CONTENT);

    assert_eq!(answer.body, Value::Null);
    answer.assert_has_no(&[
        header::LOCATION,
        header::RETRY_AFTER,
        header::ETAG,
        REPLAYED,
    ]);
    api.get(&group_uri(api.m.tenant, group))
        .await
        .expect(StatusCode::NOT_FOUND);
    api.delete(group, 1).await.expect(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_group_with_a_role_is_409_and_active_again() {
    let api = api().await;
    let (group, tenant) = (api.m.group().await, api.m.tenant);
    let assigned = api.m.authority.assign(OWNER_ADMIN, tenant, group, OWNER);
    assigned.await.expect("assign");

    let answer = api.delete(group, 1).await.expect(StatusCode::CONFLICT);

    assert_reason(&answer, "USER_GROUP_HAS_ASSIGNMENTS");
    assert_eq!(
        answer.body["context"]["resource_type"], USER_GROUP_RESOURCE_TYPE,
        "{}",
        answer.body
    );
    assert!(!answer.body.to_string().contains(OWNER), "{}", answer.body);
    let read = api.get(&group_uri(tenant, group)).await;
    let read = read.expect(StatusCode::OK);
    assert_eq!(read.header(&header::ETAG), "\"3\"");
    assert_eq!(read.body["state"], "active");
}

/// The client gets the address at once, and finds the same representation there
/// until the deletion is over.
#[tokio::test]
async fn a_check_without_an_answer_is_202_with_the_address_of_the_outcome() {
    let api = api().await;
    let tenant = api.m.tenant;
    for blocked in [false, true] {
        let group = api.m.group().await;
        let answer = api.pending(group).await;

        let operation = answer.operation();
        let location = answer.header(&header::LOCATION).to_owned();
        assert_eq!(location, deletion_uri(tenant, operation));
        assert_eq!(answer.header(&header::RETRY_AFTER), "30");
        answer.assert_has_no(&[header::ETAG, REPLAYED]);
        let mut expected = json!({
            "operation_id": operation,
            "group_id": group,
            "outcome": "pending",
        });
        assert_eq!(answer.body, expected);
        let during = api.get(&location).await.expect(StatusCode::OK);
        assert_eq!(during.body, expected);
        let read = api.get(&group_uri(tenant, group)).await;
        assert_eq!(read.expect(StatusCode::OK).body["state"], "deleting");

        if blocked {
            let reserved = api.m.authority.reserve(OWNER_ADMIN, tenant, group, OWNER);
            reserved.expect("reserve");
            expected["reason"] = "USER_GROUP_HAS_ASSIGNMENTS".into();
        }
        api.m.sweep_groups_later().await;

        expected["outcome"] = if blocked { "blocked" } else { "deleted" }.into();
        let after = api.get(&location).await.expect(StatusCode::OK);
        assert_eq!(after.body, expected);
        let read = api.get(&group_uri(tenant, group)).await;
        let status = if blocked {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        read.expect(status);
    }
}

/// The gateway mounts the routes below its `prefix_path`. The 202 tells the client to
/// read the outcome at exactly this address, so it must lead there.
#[tokio::test]
async fn the_address_of_a_deletion_has_the_prefix_of_the_gateway() {
    let mut api = api().await;
    let group = api.m.group().await;
    api.router = Router::new().nest("/cf", api.router);
    api.m.authority.behave(Behavior::Fail);
    let delete = async || {
        let uri = format!("/cf{}", group_uri(api.m.tenant, group));
        let mut request = json_request("DELETE", &uri, None, ctx_for(api.m.tenant));
        let version = HeaderValue::from_static("\"1\"");
        request.headers_mut().insert(header::IF_MATCH, version);
        let answer = send(&api.router, keyed(request, &[b"k"])).await;
        answer.expect(StatusCode::ACCEPTED)
    };

    let (first, repeated) = (delete().await, delete().await);

    let location = deletion_uri(api.m.tenant, first.operation());
    let location = format!("/cf{location}");
    for answer in [&first, &repeated] {
        assert_eq!(answer.header(&header::LOCATION), location);
    }
    let read = api.get(&location).await.expect(StatusCode::OK);
    assert_eq!(read.body, first.body);
}

#[tokio::test]
async fn a_second_deletion_with_the_current_etag_gets_the_same_address() {
    let api = api().await;
    let group = api.m.group().await;
    let first = api.pending(group).await;

    let stale = api.delete(group, 1).await;
    let second = api.delete(group, 2).await.expect(StatusCode::ACCEPTED);

    let stale = stale.expect(StatusCode::PRECONDITION_FAILED);
    let violation = &stale.body["context"]["violations"][0];
    assert_eq!(violation["type"], "PRECONDITION_FAILED");
    assert_eq!(second.body, first.body);
    for name in [header::LOCATION, header::RETRY_AFTER] {
        assert_eq!(second.header(&name), first.header(&name));
    }
}

#[tokio::test]
async fn a_deletion_without_one_strong_etag_is_428_and_changes_nothing() {
    let api = api().await;
    let group = api.m.group().await;

    for if_match in [&[][..], &["*"], &["W/\"1\""], &["\"1\"", "\"1\""], &["1"]] {
        let answer = api.delete_with(group, if_match, &[b"k"]).await;
        let answer = answer.expect(StatusCode::PRECONDITION_REQUIRED);
        let violation = &answer.body["context"]["violations"][0];
        assert_eq!(violation["type"], "PRECONDITION_REQUIRED", "{if_match:?}");
    }

    let read = api.get(&group_uri(api.m.tenant, group)).await;
    assert_eq!(read.expect(StatusCode::OK).header(&header::ETAG), "\"1\"");
    assert!(api.m.operations().await.is_empty());
}

/// Remembers the declared operations.
#[derive(Default)]
struct Declared(Mutex<HashMap<String, OperationSpec>>);

impl OpenApiRegistry for Declared {
    fn register_operation(&self, spec: &OperationSpec) {
        let operation = format!("{} {}", spec.method, spec.path);
        self.0.lock().unwrap().insert(operation, spec.clone());
    }

    fn ensure_schema_raw(&self, name: &str, _: Vec<(String, RefOr<Schema>)>) -> String {
        name.to_owned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The time limit of the authority can be almost a minute. A client that gets a
/// 504 before does not know the address.
#[tokio::test]
async fn the_document_has_every_answer_and_the_time_that_a_deletion_may_take() {
    let declared = Declared::default();
    drop(router_with(&api().await.m.services(), &declared));

    let declared = declared.0.lock().unwrap();
    let path = "/account-management/v1/tenants/{tenant_id}";
    let deletion = &declared[&format!("DELETE {path}/user-groups/{{group_id}}")];
    let RouteTimeout::Custom(limit) = deletion.request_timeout else {
        panic!("a deletion has no time limit of its own");
    };
    assert!(limit > ADMISSION_LIFETIME.unsigned_abs());
    let headers_of = |status: u16| {
        let mut answers = deletion.responses.iter();
        let answer = answers.find(|answer| answer.status == status);
        let answer = answer.unwrap_or_else(|| panic!("no {status}"));
        let names = answer.headers.iter().map(|header| header.name.as_str());
        names.collect::<Vec<_>>()
    };
    assert_eq!(headers_of(204), ["Idempotency-Replayed"]);
    let accepted = ["Location", "Retry-After", "Idempotency-Replayed"];
    assert_eq!(headers_of(202), accepted);
    for status in [409, 412, 428, 503] {
        headers_of(status);
    }
    let outcome = &declared[&format!("GET {path}/user-group-deletions/{{operation_id}}")];
    for status in [200, 404] {
        assert!(
            outcome
                .responses
                .iter()
                .any(|answer| answer.status == status)
        );
    }
}

// ---- Replay -------------------------------------------------------------

#[tokio::test]
async fn a_repeated_deletion_gets_the_same_answer_with_the_same_headers() {
    let api = api().await;
    let (gone, group) = (api.m.group().await, api.m.group().await);

    api.delete_keyed(gone, 1, "k")
        .await
        .expect(StatusCode::NO_CONTENT);
    let repeated = api.delete_keyed(gone, 1, "k").await;
    let repeated = repeated.expect(StatusCode::NO_CONTENT);
    assert_eq!(repeated.header(&REPLAYED), "true");
    assert_eq!(repeated.body, Value::Null);
    repeated.assert_has_no(&[header::LOCATION, header::RETRY_AFTER]);

    api.m.authority.behave(Behavior::Fail);
    let first = api.delete_keyed(group, 1, "k").await;
    let first = first.expect(StatusCode::ACCEPTED);
    first.assert_has_no(&[REPLAYED]);
    api.m.authority.behave(Behavior::Answer);
    for ended in [false, true] {
        if ended {
            api.m.sweep_groups_later().await;
        }
        let repeated = api.delete_keyed(group, 1, "k").await;
        let repeated = repeated.expect(StatusCode::ACCEPTED);
        assert_eq!(repeated.header(&REPLAYED), "true");
        assert_eq!(repeated.body, first.body);
        for name in [header::LOCATION, header::RETRY_AFTER, header::CONTENT_TYPE] {
            assert_eq!(repeated.header(&name), first.header(&name), "{name}");
        }
    }
    let read = api.get(first.header(&header::LOCATION)).await;
    assert_eq!(read.expect(StatusCode::OK).body["outcome"], "deleted");
}

#[tokio::test]
async fn a_key_that_cannot_be_used_is_refused_before_anything_changes() {
    let api = api().await;
    let group = api.m.group().await;
    let reserved = api
        .m
        .authority
        .reserve(OWNER_ADMIN, api.m.tenant, group, OWNER);
    let reserved = reserved.expect("reserve");

    let bad = api.delete_with(group, &["\"1\""], &[b"a", b"b"]).await;
    bad.expect(StatusCode::BAD_REQUEST);
    assert!(api.m.operations().await.is_empty());

    // An error is not stored, so its key is free for another request.
    let blocked = api.delete_keyed(group, 1, "k").await;
    blocked.expect(StatusCode::CONFLICT);
    api.m.authority.revoke(reserved);
    let deleted = api.delete_keyed(group, 3, "k").await;
    deleted.expect(StatusCode::NO_CONTENT);
    let reused = api.delete_keyed(group, 4, "k").await;
    let reused = reused.expect(StatusCode::CONFLICT);
    assert_reason(&reused, "IDEMPOTENCY_KEY_REUSED");
}

// ---- Who may do it ------------------------------------------------------

#[tokio::test]
async fn one_permission_opens_both_operations_and_no_other_does() {
    let api = api().await;
    let (group, tenant) = (api.m.group().await, api.m.tenant);
    let everything = || vec![whole_tenant(tenant)];
    let mut others = Rights::default();
    for action in ["create", "read", "list", "update"] {
        others = others.with(USER_GROUP_RESOURCE_TYPE, action, everything());
    }
    let others = api.with_rights(others.enforcer());
    let only = Rights::default().with(USER_GROUP_RESOURCE_TYPE, "delete", everything());
    let only = api.with_rights(only.enforcer());

    others.delete(group, 1).await.expect(StatusCode::FORBIDDEN);
    let operation = only.pending(group).await.operation();
    let uri = deletion_uri(tenant, operation);

    only.get(&uri).await.expect(StatusCode::OK);
    let refused = others.get(&uri).await.expect(StatusCode::FORBIDDEN);
    assert_reason(&refused, "CROSS_TENANT_DENIED");
}

/// A right to one group covers the deletion of that group, also when the group
/// is gone. Any other deletion looks like one that does not exist.
#[tokio::test]
async fn a_hidden_group_and_its_deletion_are_404_like_unknown_ones() {
    let api = api().await;
    let (group, other, tenant) = (api.m.group().await, api.m.group().await, api.m.tenant);
    let right_to = |group: Uuid| {
        let rights = vec![one_group(tenant, group)];
        api.with_rights(
            Rights::default()
                .with(USER_GROUP_RESOURCE_TYPE, "delete", rights)
                .enforcer(),
        )
    };
    let (own, foreign) = (right_to(group), right_to(other));
    let unknown = Uuid::new_v4();

    let hidden = foreign.delete(group, 1).await;
    let absent = foreign.delete(unknown, 1).await;
    let hidden = hidden.expect(StatusCode::NOT_FOUND).shape(group);
    assert_eq!(hidden, absent.expect(StatusCode::NOT_FOUND).shape(unknown));

    let operation = own.pending(group).await.operation();
    for ended in [false, true] {
        if ended {
            api.m.sweep_groups_later().await;
        }
        let uri = deletion_uri(tenant, operation);
        own.get(&uri).await.expect(StatusCode::OK);
        let absent = foreign.get(&deletion_uri(tenant, unknown)).await;
        let absent = absent.expect(StatusCode::NOT_FOUND).shape(unknown);
        let elsewhere = api.get(&deletion_uri(api.m.child, operation)).await;
        for hidden in [foreign.get(&uri).await, elsewhere] {
            let hidden = hidden.expect(StatusCode::NOT_FOUND).shape(operation);
            assert_eq!(hidden, absent);
        }
    }
}

#[tokio::test]
async fn an_outcome_is_404_after_24_hours() {
    let api = api().await;
    let group = api.m.group().await;
    let answer = api.pending(group).await;
    let uri = answer.header(&header::LOCATION);
    api.m.sweep_groups_later().await;
    api.get(uri).await.expect(StatusCode::OK);

    let expire = user_group_operations::Entity::update_many()
        .col_expr(
            user_group_operations::Column::ExpiresAt,
            Expr::value(OffsetDateTime::now_utc()),
        )
        .secure()
        .scope_with(&allow_all());
    let conn = &api.m.harness.provider.conn().expect("conn");
    expire.exec(conn).await.expect("expire");

    let expired = api.get(uri).await.expect(StatusCode::NOT_FOUND);
    let operation = answer.operation();
    let unknown = Uuid::new_v4();
    let absent = api.get(&deletion_uri(api.m.tenant, unknown)).await;
    assert_eq!(expired.shape(operation), absent.shape(unknown));
}

#[tracing_test::traced_test]
#[tokio::test]
async fn each_deletion_that_does_not_start_leaves_one_line() {
    let api = api().await;
    let group = api.m.group().await;
    api.pending(group).await;

    api.delete_with(group, &[], &[]).await;
    api.delete(group, 1).await;
    api.delete(Uuid::new_v4(), 1).await;
    // It finds the running one, and that is no refusal.
    api.delete(group, 2).await.expect(StatusCode::ACCEPTED);

    logs_assert(|lines| {
        let lines = event_lines(lines);
        let reasons = [
            "PRECONDITION_REQUIRED",
            "PRECONDITION_FAILED",
            "USER_GROUP_NOT_FOUND",
        ];
        if lines.len() != reasons.len() {
            return Err(format!("{lines:?}"));
        }
        for (line, reason) in lines.into_iter().zip(reasons) {
            let expected = [
                "event=\"user_group_delete\"".to_owned(),
                "outcome=\"denied\"".to_owned(),
                format!("reason=\"{reason}\""),
            ];
            contains_all(line, expected)?;
        }
        Ok(())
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

#[tokio::test]
async fn the_sdk_client_deletes_and_reads_the_outcome() {
    use UserGroupDeletionOutcome::{Blocked, Deleted, Pending};
    let api = api().await;
    let (sdk, ctx, tenant) = (sdk_client(&api), ctx_for(api.m.tenant), api.m.tenant);
    let [free, waiting, assigned] = [
        api.m.group().await,
        api.m.group().await,
        api.m.group().await,
    ];
    let no_key = UserGroupWriteOptions::default;
    let reserved = api
        .m
        .authority
        .reserve(OWNER_ADMIN, tenant, assigned, OWNER);
    reserved.expect("reserve");

    let deleted = sdk.delete_user_group(&ctx, tenant, free, 1, no_key()).await;
    let deleted = deleted.expect("deleted");
    assert_eq!((deleted.group_id, deleted.outcome), (free, Deleted));
    let blocked = sdk
        .delete_user_group(&ctx, tenant, assigned, 1, no_key())
        .await
        .expect_err("a blocker is an error");
    let stale = sdk
        .delete_user_group(&ctx, tenant, assigned, 1, no_key())
        .await
        .expect_err("another version");
    let unknown = sdk
        .get_user_group_deletion(&ctx, tenant, Uuid::new_v4())
        .await
        .expect_err("unknown");
    let statuses = [blocked, stale, unknown].map(|err: CanonicalError| err.status_code());
    assert_eq!(statuses, [409, 412, 404]);

    api.m.authority.behave(Behavior::Fail);
    let pending = sdk
        .delete_user_group(&ctx, tenant, waiting, 1, no_key())
        .await
        .expect("it goes on");
    api.m.authority.behave(Behavior::Answer);
    let read = async || {
        let read = sdk.get_user_group_deletion(&ctx, tenant, pending.operation_id);
        read.await.expect("the deletion")
    };
    let expected = |outcome| UserGroupDeletion::new(pending.operation_id, waiting, outcome);
    assert_eq!(pending, expected(Pending));
    assert_eq!(read().await, pending);
    let reserved = api.m.authority.reserve(OWNER_ADMIN, tenant, waiting, OWNER);
    reserved.expect("reserve");
    api.m.sweep_groups_later().await;
    let reason = "USER_GROUP_HAS_ASSIGNMENTS".to_owned();
    assert_eq!(read().await, expected(Blocked { reason }));
}

/// The key names the same request over both. The answer of the SDK has an id
/// also when REST answers with an empty body.
#[tokio::test]
async fn a_deletion_can_be_repeated_over_rest_and_the_sdk() {
    let api = api().await;
    let (sdk, ctx, tenant) = (sdk_client(&api), ctx_for(api.m.tenant), api.m.tenant);
    let key = || UserGroupWriteOptions::default().with_idempotency_key("k");

    let gone = api.m.group().await;
    let first = sdk.delete_user_group(&ctx, tenant, gone, 1, key()).await;
    let first = first.expect("deleted");
    let over_rest = api.delete_keyed(gone, 1, "k").await;
    let over_rest = over_rest.expect(StatusCode::NO_CONTENT);
    assert_eq!(over_rest.header(&REPLAYED), "true");
    let again = sdk.delete_user_group(&ctx, tenant, gone, 1, key()).await;
    assert_eq!(again.expect("replayed"), first);

    let waiting = api.m.group().await;
    api.m.authority.behave(Behavior::Fail);
    let over_rest = api.delete_keyed(waiting, 1, "k").await;
    let over_rest = over_rest.expect(StatusCode::ACCEPTED);
    let again = sdk.delete_user_group(&ctx, tenant, waiting, 1, key()).await;
    let pending = UserGroupDeletionOutcome::Pending;
    let expected = UserGroupDeletion::new(over_rest.operation(), waiting, pending);
    assert_eq!(again.expect("replayed"), expected);
}
