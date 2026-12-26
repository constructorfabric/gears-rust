//! What only the clients of the directory have: the credential of the viewer, ids that
//! count once, and records that are checked. The failures that both contracts share
//! are in `rest_client.rs`.
#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, header};
use common::{
    BEARER, GROUP, TENANT, USER, VIEWER, both, clients, ctx, direct, directories, directory_errors,
    groups, in_tenant, listen, peer, users, viewer, viewer_with,
};
use identity_resolver_sdk::testing::{
    MockIdentityDirectory, MockIdentityResolver, TestDirectory, TestUser, TestViewer,
};
use identity_resolver_sdk::{
    GetGroupsRequest, GetUsersRequest, GroupInfo, IdentityDirectoryApiExt as _,
    IsUserInTenantRequest, MAX_LOOKUP_IDS, TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11ce_0002));
const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11ce_0003));
const JSON: &[(&str, &str)] = &[("content-type", "application/json")];

fn ann() -> UserInfo {
    UserInfo::new(USER, TENANT)
        .with_username("ann.lee")
        .with_first_name("Ann")
        .with_last_name("Lee")
        .with_display_name("Ann Lee")
        .with_email("ann@example.com")
}

fn directory() -> Arc<MockIdentityDirectory> {
    let viewer = TestViewer::new(VIEWER, TENANT).with_verification();
    let hidden = UserInfo::new(HIDDEN, TENANT).with_username("hidden");
    let hidden = TestUser::new(hidden).hidden_from([&viewer]);
    Arc::new(MockIdentityDirectory::new(
        TestDirectory::new()
            .with_users([ann().into(), hidden])
            .with_groups([GroupInfo::new(GROUP, TENANT, "Staff")])
            .with_viewers([viewer]),
    ))
}

async fn serve(directory: &Arc<MockIdentityDirectory>) -> String {
    both(&Arc::new(MockIdentityResolver::default()), directory).await
}

#[tokio::test]
async fn both_clients_carry_all_operations_for_the_viewer() {
    let service = directory();
    let endpoint = serve(&service).await;

    for (name, client) in directories(&endpoint) {
        let found = client.get_users(viewer(), users()).await;
        assert_eq!(found.expect(name).users, [ann()], "{name}");
        let found = client.get_groups(viewer(), groups()).await;
        assert_eq!(found.expect(name).groups[0].name, "Staff", "{name}");
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        assert!(answer.expect(name).in_tenant, "{name}");
        let nobody = IsUserInTenantRequest::new(UserRef::new(TENANT, MISSING));
        let answer = client.is_user_in_tenant(viewer(), nobody).await;
        assert!(!answer.expect(name).in_tenant, "{name}");
        let one = client.get_user(viewer(), UserRef::new(TENANT, USER)).await;
        assert_eq!(one.expect(name), ann(), "{name}");
    }

    assert_eq!(service.call_count(), 10);
    for seen in service.viewers() {
        assert_eq!(seen.subject_id(), VIEWER);
        assert_eq!(seen.subject_tenant_id(), TENANT.0);
    }
}

#[tokio::test]
async fn a_missing_and_a_hidden_user_are_the_same_for_a_remote_caller() {
    let endpoint = serve(&directory()).await;
    for (name, client) in directories(&endpoint) {
        let ask = |id| client.get_users(viewer(), GetUsersRequest::new(TENANT, [id]));
        let (missing, hidden) = (ask(MISSING).await.expect(name), ask(HIDDEN).await);
        assert_eq!(missing, hidden.expect(name), "{name}");
        assert!(missing.users.is_empty(), "{name}");
        let one = |id| client.get_user(viewer(), UserRef::new(TENANT, id));
        let (missing, hidden) = (one(MISSING).await, one(HIDDEN).await);
        let (missing, hidden) = (missing.expect_err(name), hidden.expect_err(name));
        assert!(matches!(missing, CanonicalError::NotFound { .. }), "{name}");
        assert_eq!(format!("{missing:?}"), format!("{hidden:?}"), "{name}");
    }
}

/// Answers `body` to everybody and keeps the headers of each request.
async fn headers_of(body: &'static str) -> (String, Arc<Mutex<Vec<HeaderMap>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let keeps = Arc::clone(&seen);
    let app = axum::Router::new().fallback(move |headers: HeaderMap| {
        keeps.lock().unwrap().push(headers);
        async move { ([(header::CONTENT_TYPE, "application/json")], body) }
    });
    (listen(app).await, seen)
}

/// Both clients can present the workload credential. Each contract sends its own
/// credential and never the other one.
#[tokio::test]
async fn each_contract_sends_the_credential_of_its_plane_only() {
    let answer = r#"{"users":[],"groups":[],"in_tenant":true,"group_ids":[]}"#;
    let (endpoint, seen) = headers_of(answer).await;
    let internal = toolkit_security::constants::INTERNAL_TOKEN_HEADER;

    for (name, client) in directories(&endpoint) {
        client.get_users(viewer(), users()).await.expect(name);
        client.get_groups(viewer(), groups()).await.expect(name);
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        answer.expect(name);
    }
    let of_directory = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(of_directory.len(), 6);
    for headers in of_directory {
        assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {BEARER}"));
        assert!(!headers.contains_key(internal));
    }

    for (name, client) in clients(&endpoint) {
        let answer = client.get_direct_group_ids(ctx(), direct()).await;
        answer.expect(name);
    }
    let of_groups = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(of_groups.len(), 2);
    for headers in of_groups {
        assert_eq!(headers[internal], common::TOKEN);
        assert!(!headers.contains_key(header::AUTHORIZATION));
    }
}

/// A gear that has built the context itself has no bearer, an empty one is none, and an
/// anonymous caller is nobody. The workload credential does not stand in for either.
#[tokio::test]
async fn without_a_viewer_nothing_is_sent() {
    let (endpoint, seen) = headers_of("{}").await;
    let no_bearer = SecurityContext::builder()
        .subject_id(VIEWER)
        .subject_tenant_id(TENANT.0)
        .build()
        .unwrap();
    for ctx in [no_bearer, viewer_with(""), SecurityContext::anonymous()] {
        for (name, client) in directories(&endpoint) {
            for err in directory_errors(&client, &ctx, name).await {
                let text = format!("{err:?}");
                assert!(
                    matches!(err, CanonicalError::Unauthenticated { .. }),
                    "{name}: {text}"
                );
                assert!(text.contains("IDENTITY_DIRECTORY_NO_VIEWER"), "{text}");
            }
        }
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_wrong_bearer_is_unauthenticated_and_does_not_reach_the_directory() {
    let service = directory();
    let endpoint = serve(&service).await;
    for (name, client) in directories(&endpoint) {
        for err in directory_errors(&client, &viewer_with("another-bearer"), name).await {
            assert!(
                matches!(err, CanonicalError::Unauthenticated { .. }),
                "{name}: {err:?}"
            );
        }
    }
    assert_eq!(service.call_count(), 0);
}

#[tokio::test]
async fn repeated_ids_are_sent_once() {
    let service = directory();
    let endpoint = serve(&service).await;
    for (name, client) in directories(&endpoint) {
        let request = GetUsersRequest::new(TENANT, [USER, MISSING, USER, USER]);
        let found = client.get_users(viewer(), request).await;
        assert_eq!(found.expect(name).users.len(), 1, "{name}");
        let request = GetGroupsRequest::new(TENANT, [GROUP, GROUP]);
        let found = client.get_groups(viewer(), request).await;
        assert_eq!(found.expect(name).groups.len(), 1, "{name}");
    }
    let once = GetUsersRequest::new(TENANT, [USER, MISSING]);
    assert_eq!(service.user_calls(), [once.clone(), once]);
    assert_eq!(service.group_calls(), [groups(), groups()]);
}

#[tokio::test]
async fn a_wrong_request_is_refused_without_a_call() {
    let service = directory();
    let endpoint = serve(&service).await;
    let ids = || (1..).take(MAX_LOOKUP_IDS + 1).map(Uuid::from_u128);
    for (name, client) in directories(&endpoint) {
        for ids in [Vec::new(), ids().collect(), vec![Uuid::nil()]] {
            let request = GetUsersRequest::new(TENANT, ids.iter().copied().map(UserId));
            let err = client.get_users(viewer(), request).await.expect_err(name);
            assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
            let request = GetGroupsRequest::new(TENANT, ids.into_iter().map(UserGroupId));
            let err = client.get_groups(viewer(), request).await.expect_err(name);
            assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
        }
        let request = IsUserInTenantRequest::new(UserRef::new(TENANT, UserId(Uuid::nil())));
        let answer = client.is_user_in_tenant(viewer(), request).await;
        let err = answer.expect_err(name);
        assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
    }
    assert_eq!(service.call_count(), 0);
}

/// A resolver at the other end that does not keep the contract: a record of another
/// tenant, one that nobody asked for, one with a nil id, and one that is there twice.
#[tokio::test]
async fn an_answer_with_a_wrong_record_is_refused() {
    let another = TenantId(Uuid::from_u128(0x7e4a_0002));
    let stranger = Uuid::from_u128(0xbad);
    let user = |id: Uuid, tenant| json!({ "id": id, "tenant_id": tenant, "username": "ann.lee" });
    let group = |id: Uuid, tenant| json!({ "id": id, "tenant_id": tenant, "name": "Staff" });
    let nil = Uuid::nil();
    for case in [
        "another tenant",
        "not asked for",
        "nil",
        "nil tenant",
        "twice",
    ] {
        let (users_found, groups_found) = match case {
            "another tenant" => (vec![user(USER.0, another)], vec![group(GROUP.0, another)]),
            "not asked for" => (vec![user(stranger, TENANT)], vec![group(stranger, TENANT)]),
            "nil" => (vec![user(nil, TENANT)], vec![group(nil, TENANT)]),
            "nil tenant" => (
                vec![user(USER.0, TenantId(nil))],
                vec![group(GROUP.0, TenantId(nil))],
            ),
            _ => (
                vec![user(USER.0, TENANT), user(USER.0, TENANT)],
                vec![group(GROUP.0, TENANT), group(GROUP.0, TENANT)],
            ),
        };
        let body = json!({ "users": users_found, "groups": groups_found });
        let (endpoint, _) = peer(200, JSON, body.to_string()).await;
        for (name, client) in directories(&endpoint) {
            let of_users = client.get_users(viewer(), users()).await.map(drop);
            let of_groups = client.get_groups(viewer(), groups()).await.map(drop);
            for answer in [of_users, of_groups] {
                let err = answer.expect_err(case);
                assert!(
                    matches!(err, CanonicalError::Internal { .. }),
                    "{case}, {name}: {err:?}"
                );
                assert!(!format!("{err:?}").contains("ann.lee"), "{case}, {name}");
            }
        }
    }
}
