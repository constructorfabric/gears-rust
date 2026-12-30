//! The REST clients against a real server: every answer arrives for the viewer, the
//! bearer of the viewer is the only credential, ids count once, and the records of an
//! answer are checked. What goes wrong on the way is in `rest_client_errors.rs`.
#![cfg(all(feature = "rest-client", feature = "rest-server"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, header};
use common::{
    BEARER, TENANT, USER, VIEWER, clients, errors, in_tenant, listen, peer, serve, users, viewer,
    viewer_with,
};
use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestUser, TestViewer};
use identity_resolver_sdk::{
    GetUsersRequest, IdentityResolverApiExt as _, IsUserInTenantRequest, MAX_LOOKUP_IDS, TenantId,
    UserId, UserInfo, UserRef,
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

fn provider() -> Arc<MockIdentityResolver> {
    let viewer = TestViewer::new(VIEWER, TENANT).with_verification();
    let hidden = UserInfo::new(HIDDEN, TENANT).with_username("hidden");
    let hidden = TestUser::new(hidden).hidden_from([&viewer]);
    Arc::new(MockIdentityResolver::new(
        TestRecords::new()
            .with_users([ann().into(), hidden])
            .with_viewers([viewer]),
    ))
}

#[tokio::test]
async fn both_clients_carry_both_operations_for_the_viewer() {
    let service = provider();
    let endpoint = serve(&service).await;

    for (name, client) in clients(&endpoint) {
        let found = client.get_users(viewer(), users()).await;
        assert_eq!(found.expect(name).users, [ann()], "{name}");
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        assert!(answer.expect(name).in_tenant, "{name}");
        let nobody = IsUserInTenantRequest::new(TENANT, MISSING);
        let answer = client.is_user_in_tenant(viewer(), nobody).await;
        assert!(!answer.expect(name).in_tenant, "{name}");
        let one = client.get_user(viewer(), UserRef::new(TENANT, USER)).await;
        assert_eq!(one.expect(name), ann(), "{name}");
    }

    assert_eq!(service.call_count(), 8);
    for seen in service.viewers() {
        assert_eq!(seen.subject_id(), VIEWER);
        assert_eq!(seen.subject_tenant_id(), TENANT.0);
    }
}

/// A lookup with the maximum of ids, each with every name: the request and the answer
/// of the allowed size arrive.
#[tokio::test]
async fn both_clients_carry_the_largest_lookup() {
    let numbers = (1_u128..).take(MAX_LOOKUP_IDS);
    let one_of_many = |n| {
        let mut user = ann();
        user.id = UserId(Uuid::from_u128(u128::MAX - n));
        user
    };
    let all: Vec<_> = numbers.map(one_of_many).collect();
    let viewer_of_all = TestViewer::new(VIEWER, TENANT);
    let holds = TestRecords::new().with_users(all.clone());
    let service = Arc::new(MockIdentityResolver::new(
        holds.with_viewers([viewer_of_all]),
    ));
    let endpoint = serve(&service).await;
    let request = GetUsersRequest::new(TENANT, all.iter().map(|user| user.id));

    for (name, client) in clients(&endpoint) {
        let found = client.get_users(viewer(), request.clone()).await;
        let mut found = found.expect(name).users;
        found.sort_by_key(|user| std::cmp::Reverse(user.id));
        assert_eq!(found, all, "{name}");
    }
}

#[tokio::test]
async fn a_missing_and_a_hidden_user_are_the_same_for_a_remote_caller() {
    let endpoint = serve(&provider()).await;
    for (name, client) in clients(&endpoint) {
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

/// Both clients could present the credential of their process. Each call sends the
/// bearer of the viewer and never that credential.
#[tokio::test]
async fn a_call_sends_the_bearer_of_the_viewer_and_no_other_credential() {
    let answer = r#"{"users":[],"in_tenant":true}"#;
    let (endpoint, seen) = headers_of(answer).await;
    let internal = toolkit_security::constants::INTERNAL_TOKEN_HEADER;

    for (name, client) in clients(&endpoint) {
        client.get_users(viewer(), users()).await.expect(name);
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        answer.expect(name);
    }
    let sent = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(sent.len(), 4);
    for headers in sent {
        assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {BEARER}"));
        assert!(!headers.contains_key(internal));
    }
}

/// A gear that has built the context itself has no bearer, an empty one is none, and an
/// anonymous caller is nobody. The credential of the process does not stand in for
/// either.
#[tokio::test]
async fn without_a_viewer_nothing_is_sent() {
    let (endpoint, seen) = headers_of("{}").await;
    let no_bearer = SecurityContext::builder()
        .subject_id(VIEWER)
        .subject_tenant_id(TENANT.0)
        .build()
        .unwrap();
    // The reason tells a viewer without a token from no viewer at all.
    for (ctx, reason) in [
        (no_bearer, "IDENTITY_RESOLVER_NO_BEARER"),
        (viewer_with(""), "IDENTITY_RESOLVER_NO_BEARER"),
        (SecurityContext::anonymous(), "IDENTITY_RESOLVER_NO_VIEWER"),
    ] {
        for (name, client) in clients(&endpoint) {
            for err in errors(&client, &ctx, name).await {
                let text = format!("{err:?}");
                assert!(
                    matches!(err, CanonicalError::Unauthenticated { .. }),
                    "{name}: {text}"
                );
                assert!(text.contains(reason), "{name}: {text}");
            }
        }
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_wrong_bearer_is_unauthenticated_and_does_not_reach_the_resolver() {
    let service = provider();
    let endpoint = serve(&service).await;
    for (name, client) in clients(&endpoint) {
        for err in errors(&client, &viewer_with("another-bearer"), name).await {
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
    let service = provider();
    let endpoint = serve(&service).await;
    for (name, client) in clients(&endpoint) {
        let request = GetUsersRequest::new(TENANT, [USER, MISSING, USER, USER]);
        let found = client.get_users(viewer(), request).await;
        assert_eq!(found.expect(name).users.len(), 1, "{name}");
    }
    let once = GetUsersRequest::new(TENANT, [USER, MISSING]);
    assert_eq!(service.user_calls(), [once.clone(), once]);
}

#[tokio::test]
async fn a_wrong_request_is_refused_without_a_call() {
    let service = provider();
    let endpoint = serve(&service).await;
    let ids = || (1..).take(MAX_LOOKUP_IDS + 1).map(Uuid::from_u128);
    for (name, client) in clients(&endpoint) {
        for ids in [Vec::new(), ids().collect(), vec![Uuid::nil()]] {
            let request = GetUsersRequest::new(TENANT, ids.into_iter().map(UserId));
            let err = client.get_users(viewer(), request).await.expect_err(name);
            assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
        }
        let no_tenant = GetUsersRequest::new(TenantId(Uuid::nil()), [USER]);
        let err = client.get_users(viewer(), no_tenant).await.expect_err(name);
        assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
        let request = IsUserInTenantRequest::new(TENANT, UserId(Uuid::nil()));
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
    let nil = Uuid::nil();
    for case in [
        "another tenant",
        "not asked for",
        "nil",
        "nil tenant",
        "twice",
    ] {
        let found = match case {
            "another tenant" => vec![user(USER.0, another)],
            "not asked for" => vec![user(stranger, TENANT)],
            "nil" => vec![user(nil, TENANT)],
            "nil tenant" => vec![user(USER.0, TenantId(nil))],
            _ => vec![user(USER.0, TENANT), user(USER.0, TENANT)],
        };
        let body = json!({ "users": found });
        let (endpoint, _) = peer(200, JSON, body.to_string()).await;
        for (name, client) in clients(&endpoint) {
            let answer = client.get_users(viewer(), users()).await;
            let err = answer.expect_err(case);
            assert!(
                matches!(err, CanonicalError::Internal { .. }),
                "{case}, {name}: {err:?}"
            );
            assert!(!format!("{err:?}").contains("ann.lee"), "{case}, {name}");
        }
    }
}

/// The answer of the other operation is no answer either.
#[tokio::test]
async fn a_mixed_up_answer_is_an_error() {
    let (of_users, _) = peer(200, JSON, r#"{"users":[]}"#).await;
    let (of_a_verification, _) = peer(200, JSON, r#"{"in_tenant":true}"#).await;
    for (name, client) in clients(&of_a_verification) {
        let err = client.get_users(viewer(), users()).await.expect_err(name);
        assert!(matches!(err, CanonicalError::Internal { .. }), "{name}");
    }
    for (name, client) in clients(&of_users) {
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        let err = answer.expect_err(name);
        assert!(matches!(err, CanonicalError::Internal { .. }), "{name}");
    }
}
