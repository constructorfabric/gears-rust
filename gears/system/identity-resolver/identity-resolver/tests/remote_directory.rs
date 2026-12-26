//! The identity directory over REST on the out-of-process host of the platform: whose credential
//! opens the routes, a consumer in another process, and the same answers in process and
//! over REST.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::sync::Arc;

use identity_resolver_sdk::testing::{
    MockIdentityDirectory, MockIdentityResolver, TestDirectory, TestGroup, TestGroupInfo, TestUser,
    TestViewer,
};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, GetGroupsRequest, GetGroupsResponse,
    GetUsersRequest, GetUsersResponse, GroupInfo, IdentityResolverApi, IsUserInTenantRequest,
    TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use remote_fixture::{
    ConsumerHost, Directory, Host, PROVIDER, Setup, TOKEN, Viewers, fixed, post, post_raw,
    remote_identity_directories,
};
use serde_json::{Value, json};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::constants::{DEFAULT_SUBJECT_ID, DEFAULT_TENANT_ID, INTERNAL_TOKEN_HEADER};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
const ANOTHER_TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0002));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11ce_0002));
const MISSING: UserId = UserId(Uuid::from_u128(0x000a_11ce_0003));
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0001));
const HIDDEN_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0002));
const NO_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0003));

/// May look up and verify. The hidden records are hidden from them.
const VIEWER: TestViewer =
    TestViewer::new(Uuid::from_u128(0x51ee_0001), TENANT).with_verification();
/// May look up only, and sees the hidden records.
const READER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee_0002), TENANT);
/// Somebody of another tenant.
const STRANGER: TestViewer =
    TestViewer::new(Uuid::from_u128(0x51ee_0003), ANOTHER_TENANT).with_verification();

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
    let group = TestGroup::new(TENANT, GROUP, [USER]);
    Arc::new(MockIdentityResolver::new([group]))
}

fn records() -> Arc<MockIdentityDirectory> {
    let user = |id, name| UserInfo::new(id, TENANT).with_display_name(name);
    let group = |id, name| GroupInfo::new(id, TENANT, name);
    let hidden = TestUser::new(user(HIDDEN, "Hidden")).hidden_from([&VIEWER]);
    let hidden_group = TestGroupInfo::new(group(HIDDEN_GROUP, "Hidden")).hidden_from([&VIEWER]);
    Arc::new(MockIdentityDirectory::new(
        TestDirectory::new()
            .with_users([user(USER, "Ann Lee").into(), hidden])
            .with_groups([group(GROUP, "Staff").into(), hidden_group])
            .with_viewers([VIEWER, READER, STRANGER]),
    ))
}

fn users(ids: &[UserId]) -> GetUsersRequest {
    GetUsersRequest::new(TENANT, ids.iter().copied())
}

fn groups(ids: &[UserGroupId]) -> GetGroupsRequest {
    GetGroupsRequest::new(TENANT, ids.iter().copied())
}

fn in_tenant(id: UserId) -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(UserRef::new(TENANT, id))
}

/// The route and the body of one request for each operation of the directory.
fn lookups() -> [(&'static str, Value); 3] {
    let json = |request: serde_json::Result<Value>| request.unwrap();
    [
        (
            "/directory/users/lookup",
            json(serde_json::to_value(users(&[USER]))),
        ),
        (
            "/directory/groups/lookup",
            json(serde_json::to_value(groups(&[GROUP]))),
        ),
        (
            "/directory/user-in-tenant/lookup",
            json(serde_json::to_value(in_tenant(USER))),
        ),
    ]
}

/// Each plane opens its own routes. The workload credential does not stand in for a
/// viewer, a viewer does not get the complete facts, and both together are
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn each_plane_opens_its_own_routes_only() {
    let (plugin, records, directory) = (plugin(), records(), Directory::new());
    let host = Host::with_directory(&plugin, &records, &viewers(), &directory).await;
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
        }
    }
    let direct = GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER));
    let direct = serde_json::to_value(direct).unwrap();
    let group = json!({ "tenant_id": TENANT, "group_id": GROUP });
    for (path, body) in [
        ("/direct-groups/lookup", direct),
        ("/group-state/lookup", group),
    ] {
        let (status, answer) = post(&host.base_url, path, &[viewer], &body).await;
        assert_eq!(status, 401, "{path}: {answer}");
        assert!(!answer.to_string().contains(&GROUP.0.to_string()));
    }
    assert_eq!((plugin.call_count(), records.call_count()), (0, 0));

    for (path, body) in lookups() {
        let (status, answer) = post(&host.base_url, path, &[viewer], &body).await;
        assert_eq!(status, 200, "{path}: {answer}");
    }
    let seen = records.viewers();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|c| c.subject_id() == VIEWER.subject_id));
}

/// The host has no way to tell a viewer from nobody. It ends before it serves.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_a_tenant_check_does_not_start_with_the_directory() {
    let (plugin, records, directory) = (plugin(), records(), Directory::new());
    let setup = Setup {
        root: "identity-resolver",
        plugin: Some(&plugin),
        vendor: "acme",
        records: Some(&records),
        viewers: None,
        auth_disabled: false,
    };
    let host = Host::start_with(&setup, &directory);
    host.registry.open();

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
    let (plugin, records, directory) = (plugin(), records(), Directory::new());
    let setup = Setup {
        root: "identity-resolver",
        plugin: Some(&plugin),
        vendor: "acme",
        records: Some(&records),
        viewers: None,
        auth_disabled: true,
    };
    let host = Host::start_with(&setup, &directory);
    host.open(&directory).await;
    let valid = format!("Bearer {}", bearer(&VIEWER));
    let viewer = ("authorization", valid.as_str());
    let workload = (INTERNAL_TOKEN_HEADER, TOKEN);
    let ids = json!([USER]);
    let own = json!({ "tenant_id": DEFAULT_TENANT_ID, "user_ids": ids });
    let path = "/directory/users/lookup";

    for headers in [&[][..], &[viewer], &[workload]] {
        let (status, answer) = post(&host.base_url, path, headers, &own).await;
        assert_eq!((status, answer), (200, json!({ "users": [] })));
    }
    for seen in records.viewers() {
        assert_eq!(seen.subject_id(), DEFAULT_SUBJECT_ID);
        assert_eq!(seen.subject_tenant_id(), DEFAULT_TENANT_ID);
        assert!(seen.bearer_token().is_none(), "also when one was sent");
    }
    assert_eq!(records.call_count(), 3);
    let (status, _) = post(&host.base_url, path, &[workload, viewer], &own).await;
    assert_eq!(status, 401, "both credentials");

    // The routes of the complete facts still want the token of a workload.
    let direct = GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER));
    let direct = serde_json::to_value(direct).unwrap();
    let (status, _) = post(&host.base_url, "/direct-groups/lookup", &[], &direct).await;
    assert_eq!(status, 401);
}

/// Status, headers and body are the same for a remote caller who knows the address.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_and_a_hidden_record_are_the_same_on_the_wire() {
    let directory = Directory::new();
    let host = Host::with_directory(&plugin(), &records(), &viewers(), &directory).await;
    let ask = async |viewer: &TestViewer, path, body: Value| {
        let bearer = format!("Bearer {}", bearer(viewer));
        post_raw(&host.base_url, path, &[("authorization", &bearer)], &body).await
    };
    let user = |id| serde_json::to_value(users(&[id])).unwrap();
    let group = |id| serde_json::to_value(groups(&[id])).unwrap();
    let verify = |id| serde_json::to_value(in_tenant(id)).unwrap();

    let path = "/directory/users/lookup";
    let missing = ask(&VIEWER, path, user(MISSING)).await;
    assert_eq!(missing.0, 200);
    assert_eq!(missing.2, br#"{"users":[]}"#);
    assert_eq!(missing, ask(&VIEWER, path, user(HIDDEN)).await);
    let path = "/directory/groups/lookup";
    let missing = ask(&VIEWER, path, group(NO_GROUP)).await;
    assert_eq!(missing.2, br#"{"groups":[]}"#);
    assert_eq!(missing, ask(&VIEWER, path, group(HIDDEN_GROUP)).await);

    // A colleague who may see it gets it, whoever asked before.
    let path = "/directory/users/lookup";
    let found = ask(&READER, path, user(HIDDEN)).await;
    assert!(String::from_utf8(found.2).unwrap().contains("Hidden"));
    assert_eq!(ask(&VIEWER, path, user(HIDDEN)).await.2, br#"{"users":[]}"#);

    // Without the permission of its own a verification says nothing about the user.
    let path = "/directory/user-in-tenant/lookup";
    for viewer in [&READER, &STRANGER] {
        let refused = ask(viewer, path, verify(MISSING)).await;
        assert_eq!(refused.0, 403);
        for id in [HIDDEN, USER] {
            assert_eq!(
                without_trace(&refused),
                without_trace(&ask(viewer, path, verify(id)).await)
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

/// The stock wiring of `#[toolkit::consumes]`. The viewer of the consumer is the
/// viewer of the provider, and a context without a bearer is nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_in_another_process_asks_for_its_viewer() {
    let (records, directory) = (records(), Directory::new());
    let _host = Host::with_directory(&plugin(), &records, &viewers(), &directory).await;
    let consumer = ConsumerHost::start(&directory, None).await;

    let found = consumer
        .records
        .get_users(ctx(&VIEWER), users(&[USER]))
        .await;
    assert_eq!(
        found.unwrap().users[0].display_name.as_deref(),
        Some("Ann Lee")
    );
    let refused = consumer
        .records
        .get_users(ctx(&STRANGER), users(&[USER]))
        .await;
    assert!(matches!(
        refused,
        Err(CanonicalError::PermissionDenied { .. })
    ));
    let seen: Vec<_> = records
        .viewers()
        .iter()
        .map(SecurityContext::subject_id)
        .collect();
    assert_eq!(seen, [VIEWER.subject_id, STRANGER.subject_id]);

    let no_bearer = VIEWER.context();
    let refused = consumer.records.get_users(no_bearer, users(&[USER])).await;
    assert!(matches!(
        refused,
        Err(CanonicalError::Unauthenticated { .. })
    ));
    assert_eq!(records.call_count(), 2, "nothing was sent");

    let user = UserRef::new(TENANT, USER);
    let groups = consumer.api.get_direct_group_ids(
        PlatformSecurityContext::outbound_marker(),
        GetDirectGroupIdsRequest::new(user),
    );
    assert_eq!(groups.await.unwrap().group_ids, [GROUP]);
}

/// A service that has names only serves them, and nobody has to supply complete facts
/// beside it. A consumer finds the resolver in the directory. For the contract that it
/// does not serve there is an error, and never an empty answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_can_serve_the_directory_only() {
    let (records, directory) = (records(), Directory::new());
    let setup = Setup {
        root: "identity-resolver",
        plugin: None,
        vendor: "acme",
        records: Some(&records),
        viewers: Some(viewers()),
        auth_disabled: false,
    };
    let host = Host::start_with(&setup, &directory);
    host.open(&directory).await;
    assert_eq!(directory.gears(), ["identity-resolver"]);
    let consumer = ConsumerHost::start(&directory, None).await;

    let found = consumer.records.get_users(ctx(&VIEWER), users(&[USER]));
    assert_eq!(found.await.unwrap().users.len(), 1);

    let facts = async |api: Arc<dyn IdentityResolverApi>| {
        let caller = PlatformSecurityContext::outbound_marker;
        let direct = GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER));
        let direct = api.get_direct_group_ids(caller(), direct).await;
        let state = GetGroupStateRequest::new(TENANT, GROUP);
        let state = api.get_group_state(caller(), state).await;
        [
            direct.expect_err("no plugin for the direct groups"),
            state.expect_err("no plugin for the state"),
        ]
    };
    for err in facts(host.local()).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
    // This host asks for the token of a user before it says that a path is unknown.
    for api in [consumer.api.clone(), fixed(&host.base_url)] {
        for err in facts(api).await {
            assert!(
                matches!(err, CanonicalError::Unauthenticated { .. }),
                "{err:?}"
            );
        }
    }
}

/// The other side: complete facts and no names. The host needs no tenant check then.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_can_serve_the_complete_facts_only() {
    let directory = Directory::new();
    let host = Host::listed(&plugin(), &directory).await;
    assert_eq!(directory.gears(), ["identity-resolver"]);
    let consumer = ConsumerHost::start(&directory, None).await;

    let direct = consumer.api.get_direct_group_ids(
        PlatformSecurityContext::outbound_marker(),
        GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER)),
    );
    assert_eq!(direct.await.unwrap().group_ids, [GROUP]);

    let mut clients = vec![consumer.records.clone(), host.local_identity_directory()];
    let remote = remote_identity_directories(&host.base_url, &directory);
    clients.extend(remote.map(|(_, client)| client));
    for client in clients {
        let found = client.get_users(ctx(&VIEWER), users(&[USER])).await;
        assert!(
            matches!(found, Err(CanonicalError::ServiceUnavailable { .. })),
            "{found:?}"
        );
        let found = client.get_groups(ctx(&VIEWER), groups(&[GROUP])).await;
        assert!(
            matches!(found, Err(CanonicalError::ServiceUnavailable { .. })),
            "{found:?}"
        );
        let found = client
            .is_user_in_tenant(ctx(&VIEWER), in_tenant(USER))
            .await;
        assert!(
            matches!(found, Err(CanonicalError::ServiceUnavailable { .. })),
            "{found:?}"
        );
    }
}

/// The process has a plugin for the complete facts only. The directory comes from the
/// service that owns the users.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_with_an_embedded_resolver_takes_the_directory_from_another_process() {
    let (remote_plugin, records, directory) = (plugin(), records(), Directory::new());
    let host = Host::with_directory(&remote_plugin, &records, &viewers(), &directory).await;
    let own_group = UserGroupId(Uuid::from_u128(0x6e0_0009));
    let own = TestGroup::new(TENANT, own_group, [USER]);
    let own = Arc::new(MockIdentityResolver::new([own]));

    let service = ConsumerHost::with_embedded_resolver(&own, &host.base_url, &directory).await;

    let found = service
        .records
        .get_users(ctx(&VIEWER), users(&[USER, HIDDEN]));
    let found = found.await.unwrap();
    assert_eq!(found.users.len(), 1);
    assert_eq!(found.users[0].display_name.as_deref(), Some("Ann Lee"));
    assert_eq!(records.viewers()[0].subject_id(), VIEWER.subject_id);
    let no_bearer = service.records.get_users(VIEWER.context(), users(&[USER]));
    assert!(matches!(
        no_bearer.await,
        Err(CanonicalError::Unauthenticated { .. })
    ));

    let groups = service.api.get_direct_group_ids(
        PlatformSecurityContext::outbound_marker(),
        GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER)),
    );
    assert_eq!(groups.await.unwrap().group_ids, [own_group]);
    assert_eq!((own.call_count(), remote_plugin.call_count()), (1, 0));
}

/// The variant in the service of the provider: not listed, reached by its address.
#[tokio::test(flavor = "multi_thread")]
async fn beside_another_root_gear_the_directory_needs_a_configured_endpoint() {
    let (plugin, records, directory) = (plugin(), records(), Directory::new());
    let setup = Setup {
        root: PROVIDER,
        plugin: Some(&plugin),
        vendor: "acme",
        records: Some(&records),
        viewers: Some(viewers()),
        auth_disabled: false,
    };
    let host = Host::start_with(&setup, &directory);
    host.open(&directory).await;
    assert_eq!(directory.gears(), [PROVIDER]);

    let consumer = ConsumerHost::start(&directory, Some(&host.base_url)).await;
    let found = consumer.records.get_groups(ctx(&READER), groups(&[GROUP]));
    assert_eq!(found.await.unwrap().groups[0].name, "Staff");
}

/// What a caller can rely on: the answer, or the category of the error.
fn seen<T>(result: Result<T, CanonicalError>) -> Result<T, (&'static str, Option<u64>)> {
    result.map_err(|err| (err.gts_type(), err.retry_after_seconds()))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answers_in_process_and_over_rest_are_the_same() {
    let (records, directory) = (records(), Directory::new());
    let host = Host::with_directory(&plugin(), &records, &viewers(), &directory).await;
    let local = host.local_identity_directory();
    let remote = remote_identity_directories(&host.base_url, &directory);
    let nil = Uuid::nil();
    let user = |id, tenant| UserInfo::new(id, tenant);
    let group = |id, tenant| GroupInfo::new(id, tenant, "Staff");
    let unavailable = CanonicalError::service_unavailable().with_retry_after_seconds(5);
    let unavailable = unavailable.create();
    let internal = CanonicalError::internal("no").create();
    let all_users = |users| Ok(GetUsersResponse::new(users));
    let all_groups = |groups| Ok(GetGroupsResponse::new(groups));
    // Answers that the plugin is told to give, or none to answer from its records.
    for (case, forced) in [
        ("records", None),
        (
            "of another tenant",
            Some((
                all_users(vec![user(USER, ANOTHER_TENANT)]),
                all_groups(vec![group(GROUP, ANOTHER_TENANT)]),
            )),
        ),
        (
            "not asked for",
            Some((
                all_users(vec![user(UserId(Uuid::from_u128(9)), TENANT)]),
                all_groups(vec![group(UserGroupId(Uuid::from_u128(9)), TENANT)]),
            )),
        ),
        (
            "twice",
            Some((
                all_users(vec![user(USER, TENANT), user(USER, TENANT)]),
                all_groups(vec![group(GROUP, TENANT), group(GROUP, TENANT)]),
            )),
        ),
        (
            "unavailable",
            Some((Err(unavailable.clone()), Err(unavailable))),
        ),
        ("internal", Some((Err(internal.clone()), Err(internal)))),
    ] {
        if let Some((users, groups)) = forced {
            records.users_returns(users);
            records.groups_returns(groups);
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
            for ids in [
                &[GROUP][..],
                &[HIDDEN_GROUP],
                &[NO_GROUP],
                &[GROUP, HIDDEN_GROUP, GROUP],
                &[],
                &[UserGroupId(nil)],
            ] {
                let expected = seen(local.get_groups(ctx(&viewer), groups(ids)).await);
                for (name, client) in &remote {
                    let answer = client.get_groups(ctx(&viewer), groups(ids)).await;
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
