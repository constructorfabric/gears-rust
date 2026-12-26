//! The resolver with `rest.enabled` on the out-of-process host of the platform:
//! the order of its start-up, the check of the token, a consumer that finds it in
//! the directory, and the same answers in process and over REST.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod remote_fixture;

use std::sync::Arc;

use identity_resolver_sdk::testing::{MockIdentityResolver, TestGroup};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, MAX_DIRECT_GROUPS, TenantId, UserGroupId, UserGroupState, UserId,
    UserRef,
};
use remote_fixture::{ConsumerHost, Directory, Host, TOKEN, fixed, post, resolving};
use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::constants::INTERNAL_TOKEN_HEADER;
use uuid::Uuid;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0001));
const LEAVING: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0002));

fn plugin() -> Arc<MockIdentityResolver> {
    Arc::new(MockIdentityResolver::new([
        TestGroup::new(TENANT, GROUP, [USER]).role_assignable(),
        TestGroup::new(TENANT, LEAVING, [USER]).deleting(),
    ]))
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn direct(user_id: UserId) -> GetDirectGroupIdsRequest {
    GetDirectGroupIdsRequest::new(UserRef::new(TENANT, user_id))
}

fn group_state(group_id: UserGroupId) -> GetGroupStateRequest {
    GetGroupStateRequest::new(TENANT, group_id)
}

/// While the registry has not named a plugin, nobody can find the resolver, and a
/// caller that knows its address gets no answer.
#[tokio::test(flavor = "multi_thread")]
async fn the_plugin_is_selected_before_the_resolver_serves_and_is_listed() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::start(&plugin, "acme", &directory);
    let body = serde_json::to_value(direct(USER)).unwrap();
    let token = [(INTERNAL_TOKEN_HEADER, TOKEN)];

    host.registry.until_asked().await;
    assert!(directory.gears().is_empty(), "not listed");
    let (status, _) = post(&host.base_url, "/direct-groups/lookup", &token, &body).await;
    assert_eq!(status, 503, "the host is up and the routes are not");
    assert_eq!(plugin.call_count(), 0);

    host.open(&directory).await;
    let (status, answer) = post(&host.base_url, "/direct-groups/lookup", &token, &body).await;
    assert_eq!(status, 200);
    assert_eq!(answer, json!({ "group_ids": [GROUP, LEAVING] }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_without_a_plugin_ends_and_was_never_listed() {
    let directory = Directory::new();
    let host = Host::start(&plugin(), "globex", &directory);
    host.registry.open();

    let err = host.ended().await.expect_err("no plugin of the vendor");

    assert!(format!("{err:#}").contains("plugin_not_found"), "{err:#}");
    assert!(directory.gears().is_empty());
}

/// Only the token of a workload opens the routes. The token of a user never does.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_token_of_a_workload_is_accepted() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::listed(&plugin, &directory).await;
    let bearer = ("authorization", "Bearer a-user-token");
    let valid = (INTERNAL_TOKEN_HEADER, TOKEN);
    let wrong = (INTERNAL_TOKEN_HEADER, "another-token");

    for (path, body) in [
        (
            "/direct-groups/lookup",
            serde_json::to_value(direct(USER)).unwrap(),
        ),
        (
            "/group-state/lookup",
            serde_json::to_value(group_state(GROUP)).unwrap(),
        ),
    ] {
        for headers in [&[][..], &[bearer], &[wrong], &[valid, bearer]] {
            let (status, answer) = post(&host.base_url, path, headers, &body).await;
            assert_eq!(status, 401, "{path}: {answer}");
            assert!(!answer.to_string().contains(&GROUP.0.to_string()), "{path}");
        }
    }
    assert_eq!(plugin.call_count(), 0);
}

/// The stock wiring of `#[toolkit::consumes]` in a process without a resolver.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_in_another_process_finds_the_resolver() {
    let (plugin, directory) = (plugin(), Directory::new());
    let _host = Host::listed(&plugin, &directory).await;
    let consumer = ConsumerHost::start(&directory, None).await;

    let groups = consumer.api.get_direct_group_ids(ctx(), direct(USER)).await;
    assert_eq!(groups.unwrap().group_ids, [GROUP, LEAVING]);
    let state = consumer
        .api
        .get_group_state(ctx(), group_state(GROUP))
        .await;
    let active = GetGroupStateResponse::new(UserGroupState::Active, true);
    assert_eq!(state.unwrap(), active);

    // The change is seen by the next call, also over the network.
    plugin.set_groups([]);
    let groups = consumer.api.get_direct_group_ids(ctx(), direct(USER)).await;
    assert!(groups.unwrap().group_ids.is_empty());
}

/// The host lists its root gear only. So a resolver in the service of the provider
/// is not in the directory, and a consumer needs its address in the configuration.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolver_beside_another_root_gear_needs_a_configured_endpoint() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::in_the_service_of_the_provider(&plugin, &directory).await;
    assert_eq!(directory.gears(), ["identity-provider"]);

    let lost = ConsumerHost::start(&directory, None).await;
    let answer = lost.api.get_direct_group_ids(ctx(), direct(USER)).await;
    assert!(
        matches!(answer, Err(CanonicalError::ServiceUnavailable { .. })),
        "{answer:?}"
    );

    let consumer = ConsumerHost::start(&directory, Some(&host.base_url)).await;
    let groups = consumer.api.get_direct_group_ids(ctx(), direct(USER)).await;
    assert_eq!(groups.unwrap().group_ids, [GROUP, LEAVING]);
    let answer = consumer
        .api
        .get_group_state(ctx(), group_state(LEAVING))
        .await;
    let deleting = GetGroupStateResponse::new(UserGroupState::Deleting, false);
    assert_eq!(answer.unwrap(), deleting);
}

/// What a caller can rely on: the answer, or the category of the error. The texts
/// differ on purpose, the clients carry none of the resolver.
fn seen<T>(result: Result<T, CanonicalError>) -> Result<T, (&'static str, Option<u64>)> {
    result.map_err(|err| (err.gts_type(), err.retry_after_seconds()))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answers_in_process_and_over_rest_are_the_same() {
    let (plugin, directory) = (plugin(), Directory::new());
    let host = Host::listed(&plugin, &directory).await;
    let local = host.local();
    let remote = [
        ("fixed", fixed(&host.base_url)),
        ("resolving", resolving(&directory)),
    ];
    let many = |count: usize| {
        let ids = (1_u128..).take(count).map(Uuid::from_u128);
        Ok(GetDirectGroupIdsResponse::new(
            ids.map(UserGroupId).collect(),
        ))
    };
    let unavailable = CanonicalError::service_unavailable().with_retry_after_seconds(5);
    let unavailable = unavailable.create();
    let unknown = Uuid::from_u128(0xdead);
    // An answer that the plugin is told to give, or none to answer from its groups.
    for (case, forced) in [
        ("groups", None),
        ("the maximum", Some(many(MAX_DIRECT_GROUPS))),
        ("too many", Some(many(MAX_DIRECT_GROUPS + 1))),
        ("unavailable", Some(Err(unavailable.clone()))),
        (
            "internal",
            Some(Err(CanonicalError::internal("no").create())),
        ),
    ] {
        if let Some(forced) = forced {
            plugin.direct_groups_returns(forced);
        }
        for user_id in [USER.0, unknown, Uuid::nil()].map(UserId) {
            let expected = local.get_direct_group_ids(ctx(), direct(user_id)).await;
            let expected = seen(expected);
            for (name, client) in &remote {
                let answer = client.get_direct_group_ids(ctx(), direct(user_id)).await;
                assert!(seen(answer) == expected, "{case}, {name}, {user_id:?}");
            }
        }
    }
    // An answer that the plugin is told to give, or none to answer from its groups.
    let contradiction = GetGroupStateResponse::new(UserGroupState::Absent, true);
    for (case, forced) in [
        ("groups", None),
        ("a contradiction", Some(Ok(contradiction))),
        ("unavailable", Some(Err(unavailable))),
    ] {
        if let Some(forced) = forced {
            plugin.group_state_returns(forced);
        }
        for group_id in [GROUP.0, LEAVING.0, unknown, Uuid::nil()].map(UserGroupId) {
            let expected = local.get_group_state(ctx(), group_state(group_id)).await;
            let expected = seen(expected);
            for (name, client) in &remote {
                let answer = client.get_group_state(ctx(), group_state(group_id));
                assert_eq!(seen(answer.await), expected, "{case}, {name}, {group_id:?}");
            }
        }
    }
}
