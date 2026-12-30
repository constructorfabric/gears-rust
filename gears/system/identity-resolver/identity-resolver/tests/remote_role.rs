//! The resolver with `rest.enabled` on the out-of-process host of the platform: the
//! order of its start-up, whose credential opens the routes, a consumer that finds it in
//! the service directory, and the same answers in process and over REST.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::sync::Arc;

use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestUser, TestViewer};
use identity_resolver_sdk::{
    GetUsersRequest, GetUsersResponse, IsUserInTenantRequest, TenantId, UserId, UserInfo,
};
use remote_fixture::{
    ConsumerHost, Directory, Host, PROVIDER, Setup, TOKEN, Viewers, post, post_raw, remote_clients,
};
use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use toolkit_security::constants::{DEFAULT_SUBJECT_ID, DEFAULT_TENANT_ID, INTERNAL_TOKEN_HEADER};
use types_registry_sdk::testing_platform::{Call, Fault};
use uuid::Uuid;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
const ANOTHER_TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0002));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11ce_0002));
const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11ce_0003));

const USERS: &str = "/users/lookup";
const IN_TENANT: &str = "/user-in-tenant/lookup";

/// May look up and verify. The hidden user is hidden from them.
const VIEWER: TestViewer =
    TestViewer::new(Uuid::from_u128(0x51ee_0001), TENANT).with_verification();
/// May look up only, and sees the hidden user.
const READER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee_0002), TENANT);
/// Somebody of another tenant.
const STRANGER: TestViewer =
    TestViewer::new(Uuid::from_u128(0x51ee_0003), ANOTHER_TENANT).with_verification();

/// The subject that a host without a check puts in the place of the viewer.
const DEFAULT: TestViewer = TestViewer::new(DEFAULT_SUBJECT_ID, TenantId(DEFAULT_TENANT_ID));

/// The context of `viewer` with the bearer that the host knows.
fn ctx(viewer: &TestViewer) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(viewer.subject_id)
        .subject_tenant_id(viewer.tenant_id.0)
        .bearer_token(bearer(viewer))
        .build()
        .unwrap()
}

fn bearer(viewer: &TestViewer) -> String {
    format!("bearer-of-{}", viewer.subject_id.simple())
}

fn viewers() -> Viewers {
    Viewers([VIEWER, READER, STRANGER].iter().map(ctx).collect())
}

fn plugin() -> Arc<MockIdentityResolver> {
    let user = |id, name| UserInfo::new(id, TENANT).with_display_name(name);
    let hidden = TestUser::new(user(HIDDEN, "Hidden")).hidden_from([&VIEWER]);
    Arc::new(MockIdentityResolver::new(
        TestRecords::new()
            .with_users([user(USER, "Ann Lee").into(), hidden])
            .with_viewers([VIEWER, READER, STRANGER, DEFAULT]),
    ))
}

fn users(ids: &[UserId]) -> GetUsersRequest {
    GetUsersRequest::new(TENANT, ids.iter().copied())
}

fn in_tenant(id: UserId) -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(TENANT, id)
}

/// The route and the body of one request for each operation.
fn lookups() -> [(&'static str, Value); 2] {
    let json = |request: serde_json::Result<Value>| request.unwrap();
    [
        (USERS, json(serde_json::to_value(users(&[USER])))),
        (IN_TENANT, json(serde_json::to_value(in_tenant(USER)))),
    ]
}

/// The resolver does not ask the types registry in its start-up. It is listed and serves
/// while the registry is down. A call is an error until one selects the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn the_resolver_is_listed_first_and_a_call_selects_the_plugin() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::start(&plugin, "acme", &viewers(), &directory);
    let outage = CanonicalError::service_unavailable().create();
    host.registry
        .inject(Fault::on(Call::List).first(1).fail(outage));
    let body = serde_json::to_value(users(&[USER])).unwrap();
    let valid = format!("Bearer {}", bearer(&VIEWER));
    let viewer = [("authorization", valid.as_str())];

    host.until_listed(&directory).await;
    assert_eq!(host.registry.calls(Call::List), 0, "nobody has asked yet");
    let (status, _) = post(&host.base_url, USERS, &viewer, &body).await;
    assert_eq!(status, 503, "the registry is down");
    assert_eq!(plugin.call_count(), 0);

    let (status, answer) = post(&host.base_url, USERS, &viewer, &body).await;
    assert_eq!(status, 200, "the registry is back");
    let ann = json!({ "id": USER, "tenant_id": TENANT, "display_name": "Ann Lee" });
    assert_eq!(answer, json!({ "users": [ann] }));
    assert_eq!(host.registry.calls(Call::List), 2);
}

/// A wrong vendor does not stop the service with its other routes.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_without_a_plugin_of_its_vendor_is_listed_and_refuses_each_call() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::start(&plugin, "globex", &viewers(), &directory);
    host.until_listed(&directory).await;
    let valid = format!("Bearer {}", bearer(&VIEWER));

    for (path, body) in lookups() {
        let viewer = [("authorization", valid.as_str())];
        let (status, answer) = post(&host.base_url, path, &viewer, &body).await;
        assert_eq!(status, 503, "{path}: {answer}");
    }
    assert_eq!(plugin.call_count(), 0);
}

/// Only the bearer of a viewer opens the routes. The credential of a workload does not
/// stand in for a viewer, and both together are refused.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_bearer_of_a_viewer_opens_the_routes() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::listed(&plugin, &viewers(), &directory).await;
    let valid = format!("Bearer {}", bearer(&VIEWER));
    let viewer = ("authorization", valid.as_str());
    let wrong = ("authorization", "Bearer of-nobody");
    let workload = (INTERNAL_TOKEN_HEADER, TOKEN);

    for (path, body) in lookups() {
        for (headers, reason) in [
            (&[][..], "MISSING_BEARER"),
            (&[workload], "MISSING_BEARER"),
            (&[wrong], "AUTHN_FAILED"),
            (&[workload, viewer], "MIXED_CREDENTIALS"),
        ] {
            let (status, answer) = post(&host.base_url, path, headers, &body).await;
            assert_eq!(status, 401, "{path}: {answer}");
            assert!(answer.to_string().contains(reason), "{path}: {answer}");
            assert!(!answer.to_string().contains("Ann Lee"), "{path}: {answer}");
        }
    }
    assert_eq!(plugin.call_count(), 0);

    for (path, body) in lookups() {
        let (status, answer) = post(&host.base_url, path, &[viewer], &body).await;
        assert_eq!(status, 200, "{path}: {answer}");
    }
    let seen = plugin.viewers();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|c| c.subject_id() == VIEWER.subject_id));
}

/// The host has no way to tell a viewer from nobody. It ends before it serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_tenant_check_does_not_start() {
    let (plugin, directory) = (plugin(), Directory::new());
    let setup = Setup {
        root: "identity-resolver",
        plugin: &plugin,
        vendor: "acme",
        viewers: None,
        auth_disabled: false,
    };
    let host = Host::start_with(&setup, &directory);

    let err = host.ended().await.expect_err("no tenant check");
    let err = format!("{err:#}");
    assert!(
        err.contains("no tenant authenticator is available"),
        "{err}"
    );

    assert!(directory.gears().is_empty(), "never listed");
}

/// For development. There is no check of a bearer, so the default subject of the
/// platform is the viewer of every request.
#[tokio::test(flavor = "multi_thread")]
async fn with_auth_disabled_the_default_subject_is_the_viewer() {
    let (plugin, directory) = (plugin(), Directory::new());
    let setup = Setup {
        root: "identity-resolver",
        plugin: &plugin,
        vendor: "acme",
        viewers: None,
        auth_disabled: true,
    };
    let host = Host::start_with(&setup, &directory);
    host.until_listed(&directory).await;
    let valid = format!("Bearer {}", bearer(&VIEWER));
    let viewer = ("authorization", valid.as_str());
    let workload = (INTERNAL_TOKEN_HEADER, TOKEN);
    let ids = json!([USER]);
    let own = json!({ "tenant_id": DEFAULT_TENANT_ID, "user_ids": ids });

    for headers in [&[][..], &[viewer], &[workload]] {
        let (status, answer) = post(&host.base_url, USERS, headers, &own).await;
        assert_eq!((status, answer), (200, json!({ "users": [] })));
    }
    for seen in plugin.viewers() {
        assert_eq!(seen.subject_id(), DEFAULT_SUBJECT_ID);
        assert_eq!(seen.subject_tenant_id(), DEFAULT_TENANT_ID);
        assert!(seen.bearer_token().is_none(), "also when one was sent");
    }
    assert_eq!(plugin.call_count(), 3);
    let (status, _) = post(&host.base_url, USERS, &[workload, viewer], &own).await;
    assert_eq!(status, 401, "both credentials");
}

/// Status, headers and body are the same for a remote caller who knows the address.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_and_a_hidden_user_are_the_same_on_the_wire() {
    let directory = Directory::new();
    let host = Host::listed(&plugin(), &viewers(), &directory).await;
    let ask = async |viewer: &TestViewer, path, body: Value| {
        let bearer = format!("Bearer {}", bearer(viewer));
        post_raw(&host.base_url, path, &[("authorization", &bearer)], &body).await
    };
    let user = |id| serde_json::to_value(users(&[id])).unwrap();
    let verify = |id| serde_json::to_value(in_tenant(id)).unwrap();

    let missing = ask(&VIEWER, USERS, user(MISSING)).await;
    assert_eq!(missing.0, 200);
    assert_eq!(missing.2, br#"{"users":[]}"#);
    assert_eq!(missing, ask(&VIEWER, USERS, user(HIDDEN)).await);

    // A colleague who may see them gets them, whoever asked before.
    let found = ask(&READER, USERS, user(HIDDEN)).await;
    assert!(String::from_utf8(found.2).unwrap().contains("Hidden"));
    let hidden = ask(&VIEWER, USERS, user(HIDDEN)).await;
    assert_eq!(hidden.2, br#"{"users":[]}"#);

    // Without the permission of its own a verification says nothing about the user.
    for viewer in [&READER, &STRANGER] {
        let refused = ask(viewer, IN_TENANT, verify(MISSING)).await;
        assert_eq!(refused.0, 403);
        for id in [HIDDEN, USER] {
            assert_eq!(
                without_trace(&refused),
                without_trace(&ask(viewer, IN_TENANT, verify(id)).await)
            );
        }
    }
}

type Raw = (u16, Vec<(String, String)>, Vec<u8>);

/// The host adds the id of the request to each problem.
fn without_trace((status, headers, body): &Raw) -> (u16, Vec<(String, String)>, Value) {
    let mut problem: Value = serde_json::from_slice(body).expect("a problem");
    problem
        .as_object_mut()
        .expect("an object")
        .remove("trace_id");
    let mut headers = headers.clone();
    headers.retain(|(name, _)| name != "content-length");
    (*status, headers, problem)
}

/// The stock wiring of `#[toolkit::consumes]` in a process without a resolver. The
/// viewer of the consumer is the viewer of the provider, and a context without a bearer
/// is nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_in_another_process_asks_for_its_viewer() {
    let (plugin, directory) = (plugin(), Directory::new());
    let _host = Host::listed(&plugin, &viewers(), &directory).await;
    let consumer = ConsumerHost::start(&directory, None).await;

    let found = consumer.api.get_users(ctx(&VIEWER), users(&[USER])).await;
    assert_eq!(
        found.unwrap().users[0].display_name.as_deref(),
        Some("Ann Lee")
    );
    let refused = consumer.api.get_users(ctx(&STRANGER), users(&[USER])).await;
    assert!(matches!(
        refused,
        Err(CanonicalError::PermissionDenied { .. })
    ));
    let seen: Vec<_> = plugin
        .viewers()
        .iter()
        .map(SecurityContext::subject_id)
        .collect();
    assert_eq!(seen, [VIEWER.subject_id, STRANGER.subject_id]);

    let no_bearer = VIEWER.context();
    let refused = consumer.api.get_users(no_bearer, users(&[USER])).await;
    assert!(matches!(
        refused,
        Err(CanonicalError::Unauthenticated { .. })
    ));
    assert_eq!(plugin.call_count(), 2, "nothing was sent");

    // A change is seen by the next call, also over the network.
    plugin.set(TestRecords::new().with_viewers([VIEWER]));
    let found = consumer.api.get_users(ctx(&VIEWER), users(&[USER])).await;
    assert!(found.unwrap().users.is_empty());
    let answer = consumer
        .api
        .is_user_in_tenant(ctx(&VIEWER), in_tenant(USER));
    assert!(!answer.await.unwrap().in_tenant);
}

/// The host lists its root gear only. So a resolver in the service of the provider
/// is not in the service directory, and a consumer needs its address in the
/// configuration.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_beside_another_root_gear_needs_a_configured_endpoint() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::in_the_service_of_the_provider(&plugin, &viewers(), &directory).await;
    assert_eq!(directory.gears(), [PROVIDER]);

    let lost = ConsumerHost::start(&directory, None).await;
    let answer = lost.api.get_users(ctx(&VIEWER), users(&[USER])).await;
    assert!(
        matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
        "{answer:?}"
    );

    let consumer = ConsumerHost::start(&directory, Some(&host.base_url)).await;
    let found = consumer.api.get_users(ctx(&READER), users(&[HIDDEN])).await;
    assert_eq!(
        found.unwrap().users[0].display_name.as_deref(),
        Some("Hidden")
    );
    let answer = consumer
        .api
        .is_user_in_tenant(ctx(&VIEWER), in_tenant(USER));
    assert!(answer.await.unwrap().in_tenant);
}

/// The process has the gear and takes the contract from the service that owns the
/// users. Nobody asks the plugin of its own resolver.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_with_the_gear_takes_the_contract_from_another_process() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::listed(&plugin, &viewers(), &directory).await;
    let own = UserInfo::new(USER, TENANT).with_display_name("Of the own plugin");
    let own = TestRecords::new().with_users([own]).with_viewers([VIEWER]);
    let own = Arc::new(MockIdentityResolver::new(own));

    let service = ConsumerHost::with_embedded_resolver(&own, &host.base_url, &directory).await;

    let found = service.api.get_users(ctx(&VIEWER), users(&[USER, HIDDEN]));
    let found = found.await.unwrap();
    assert_eq!(found.users.len(), 1);
    assert_eq!(found.users[0].display_name.as_deref(), Some("Ann Lee"));
    assert_eq!(plugin.viewers()[0].subject_id(), VIEWER.subject_id);
    let no_bearer = service.api.get_users(VIEWER.context(), users(&[USER]));
    assert!(matches!(
        no_bearer.await,
        Err(CanonicalError::Unauthenticated { .. })
    ));
    assert_eq!((own.call_count(), plugin.call_count()), (0, 1));
}

/// What a caller can rely on: the answer, or the category of the error. The texts
/// differ on purpose, the clients carry none of the resolver.
fn seen<T>(result: Result<T, CanonicalError>) -> Result<T, (&'static str, Option<u64>)> {
    result.map_err(|err| (err.gts_type(), err.retry_after_seconds()))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answers_in_process_and_over_rest_are_the_same() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::listed(&plugin, &viewers(), &directory).await;
    let local = host.local();
    let remote = remote_clients(&host.base_url, &directory);
    let nil = Uuid::nil();
    let user = |id, tenant| UserInfo::new(id, tenant);
    let unavailable = CanonicalError::service_unavailable().with_retry_after_seconds(5);
    let unavailable = unavailable.create();
    let internal = CanonicalError::internal("no").create();
    let all = |users| Ok(GetUsersResponse::new(users));
    // An answer that the plugin is told to give, or none to answer from its records.
    for (case, forced) in [
        ("records", None),
        (
            "of another tenant",
            Some(all(vec![user(USER, ANOTHER_TENANT)])),
        ),
        (
            "not asked for",
            Some(all(vec![user(UserId(Uuid::from_u128(9)), TENANT)])),
        ),
        (
            "twice",
            Some(all(vec![user(USER, TENANT), user(USER, TENANT)])),
        ),
        ("unavailable", Some(Err(unavailable))),
        ("internal", Some(Err(internal))),
    ] {
        if let Some(forced) = forced {
            // A failure of the source is one of both operations.
            if let Err(error) = &forced {
                plugin.in_tenant_returns(Err(error.clone()));
            }
            plugin.users_returns(forced);
        }
        for viewer in [VIEWER, READER, STRANGER] {
            for ids in [
                &[USER][..],
                &[HIDDEN],
                &[MISSING],
                &[USER, HIDDEN, MISSING, USER],
                &[],
                &[UserId(nil)],
            ] {
                let expected = seen(local.get_users(ctx(&viewer), users(ids)).await);
                for (name, client) in &remote {
                    let answer = client.get_users(ctx(&viewer), users(ids)).await;
                    assert_eq!(seen(answer), expected, "{case}, {name}");
                }
            }
            for id in [USER, HIDDEN, MISSING, UserId(nil)] {
                let ask = in_tenant(id);
                let expected = seen(local.is_user_in_tenant(ctx(&viewer), ask.clone()).await);
                for (name, client) in &remote {
                    let answer = client.is_user_in_tenant(ctx(&viewer), ask.clone()).await;
                    assert_eq!(seen(answer), expected, "{case}, {name}");
                }
            }
        }
    }
    let nobody = SecurityContext::anonymous();
    let expected = seen(local.get_users(nobody.clone(), users(&[USER])).await);
    assert!(expected.is_err());
    for (name, client) in &remote {
        let answer = client.get_users(nobody.clone(), users(&[USER])).await;
        assert_eq!(seen(answer), expected, "{name}");
    }
}
