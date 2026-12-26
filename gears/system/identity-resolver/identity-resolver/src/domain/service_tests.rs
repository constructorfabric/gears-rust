//! Selection of the plugin, and what the resolver does with its answers.

use std::sync::Arc;
use std::time::Duration;

use identity_resolver_sdk::testing::{MockIdentityResolver, TestGroup};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, MAX_DIRECT_GROUPS, TenantId, UserGroupId, UserGroupState, UserRef,
};
use toolkit::client_hub::ClientScope;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::{Call, Fault};
use uuid::Uuid;

use super::*;
use crate::domain::plugin::DISCOVERY_BUDGET;
use crate::domain::test_support::{
    GROUP, NoResult, PANIC_TEXT, RecordedMetrics, TENANT, USER, bind, ctx, direct, group_state,
    hub_with, one_group, one_line_with, platform, publish,
};

/// Text of a plugin or of the registry. It must never get to a caller or a log.
const SENTINEL: &str = "foreign-sentinel-5e11";

#[resource_error(toolkit_gts::gts_id!("cf.test.identity.plugin.v1~"))]
struct Plugin;

/// How long the resolver waits for a plugin in these tests.
const TIME_LIMIT: Duration = Duration::from_secs(3);

fn service_with(hub: Arc<ClientHub>) -> (Service, Arc<RecordedMetrics>) {
    let metrics = Arc::new(RecordedMetrics::default());
    let service = Service::new(
        hub,
        "acme".to_owned(),
        TIME_LIMIT,
        Arc::clone(&metrics) as Arc<dyn ResolverMetrics>,
    );
    service.plugins_are_bound();
    (service, metrics)
}

/// A provider whose only group, `n`, names it.
fn named(n: u128) -> Arc<MockIdentityResolver> {
    let group = UserGroupId(Uuid::from_u128(n));
    let group = TestGroup::new(TENANT, group, [USER]);
    Arc::new(MockIdentityResolver::new([group]))
}

/// The name of the provider that `service` asks.
async fn selected(service: &Service) -> Result<u128, CanonicalError> {
    let answer = service.get_direct_group_ids(ctx(), direct()).await?;
    Ok(answer.group_ids[0].0.as_u128())
}

/// The errors of both operations.
async fn errors(service: &Service) -> [CanonicalError; 2] {
    [
        service
            .get_direct_group_ids(ctx(), direct())
            .await
            .expect_err("no answer about a user"),
        service
            .get_group_state(ctx(), group_state())
            .await
            .expect_err("no answer about a group"),
    ]
}

const BOTH: [Operation; 2] = [Operation::GetDirectGroupIds, Operation::GetGroupState];

// Selection.

#[tokio::test]
async fn the_plugin_of_the_vendor_with_the_lowest_priority_value_is_selected() {
    let (hub, registry) = platform();
    for (n, segment, vendor, priority) in [
        (1, "cf.test.high.plugin.v1", "acme", 50),
        (2, "cf.test.low.plugin.v1", "acme", 10),
        (3, "cf.test.other.plugin.v1", "globex", 0),
    ] {
        bind(
            &hub,
            &publish(&registry, segment, vendor, priority),
            named(n),
        );
    }

    let (service, _) = service_with(hub);

    assert_eq!(selected(&service).await.unwrap(), 2);
}

/// The registry keeps the instances of plugins that an earlier start published.
#[tokio::test]
async fn an_instance_without_a_plugin_in_this_process_is_not_selected() {
    let (hub, registry) = platform();
    publish(&registry, "cf.test.stale.plugin.v1", "acme", 0);
    let id = publish(&registry, "cf.test.running.plugin.v1", "acme", 100);
    bind(&hub, &id, named(1));

    let (service, _) = service_with(hub);

    assert_eq!(selected(&service).await.unwrap(), 1);
}

#[tokio::test]
async fn without_a_plugin_of_the_vendor_every_call_is_unavailable_until_there_is_one() {
    let (hub, registry) = platform();
    let other = publish(&registry, "cf.test.other.plugin.v1", "globex", 0);
    bind(&hub, &other, named(1));
    let (service, metrics) = service_with(Arc::clone(&hub));

    for err in errors(&service).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::NoPlugin))
    );

    let id = publish(&registry, "cf.test.late.plugin.v1", "acme", 0);
    bind(&hub, &id, named(2));
    assert_eq!(selected(&service).await.unwrap(), 2);
}

#[tokio::test]
async fn a_plugin_whose_client_is_gone_is_unavailable() {
    let (hub, registry) = platform();
    let id = publish(&registry, "cf.test.gone.plugin.v1", "acme", 0);
    bind(&hub, &id, named(1));
    let (service, _) = service_with(Arc::clone(&hub));
    selected(&service).await.expect("selected");

    hub.remove_scoped::<dyn IdentityResolverPluginBackend>(&ClientScope::gts_id(&id));

    let err = selected(&service).await.unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn without_a_registry_there_is_no_plugin() {
    let (service, _) = service_with(Arc::new(ClientHub::new()));
    for err in errors(&service).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
}

/// An outage of the registry can pass. Any other failure of it is a fault.
#[tokio::test]
async fn a_registry_failure_is_an_error_and_is_not_kept() {
    let refused = Plugin::permission_denied().with_reason(SENTINEL).create();
    for (failure, outage) in [
        (
            CanonicalError::service_unavailable()
                .with_detail(SENTINEL)
                .create(),
            true,
        ),
        (refused, false),
        (CanonicalError::internal(SENTINEL).create(), false),
    ] {
        let (hub, registry) = hub_with(one_group());
        registry.inject(Fault::on(Call::List).first(1).fail(failure));
        let (service, _) = service_with(hub);

        let err = selected(&service).await.unwrap_err();

        assert_eq!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            outage,
            "{err:?}"
        );
        assert_eq!(
            matches!(err, CanonicalError::Internal { .. }),
            !outage,
            "{err:?}"
        );
        assert!(!format!("{err:?}").contains(SENTINEL), "{err:?}");
        selected(&service).await.expect("the next call selects");
    }
}

#[tokio::test]
async fn an_unreadable_instance_is_an_internal_error() {
    let (hub, registry) = platform();
    let id = publish(&registry, "cf.test.broken.plugin.v1", "acme", 0);
    bind(&hub, &id, named(1));
    registry.seed(
        &id,
        serde_json::json!({ "vendor": "acme", "priority": SENTINEL }),
    );
    let (service, _) = service_with(hub);

    let err = selected(&service).await.unwrap_err();

    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert!(!format!("{err:?}").contains(SENTINEL), "{err:?}");
}

#[tokio::test(start_paused = true)]
async fn a_silent_registry_ends_the_selection_at_its_budget() {
    let (hub, registry) = hub_with(one_group());
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let (service, _) = service_with(hub);
    let started = tokio::time::Instant::now();

    let err = selected(&service).await.unwrap_err();

    assert_eq!(started.elapsed(), DISCOVERY_BUDGET);
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

// Answers.

#[tokio::test]
async fn the_answers_of_the_plugin_arrive() {
    let plugin = one_group();
    let (service, metrics) = service_with(hub_with(plugin.clone()).0);

    let groups = service.get_direct_group_ids(ctx(), direct()).await;
    let state = service.get_group_state(ctx(), group_state()).await;

    assert_eq!(groups.unwrap().group_ids, [GROUP]);
    let active = GetGroupStateResponse::new(UserGroupState::Active, true);
    assert_eq!(state.unwrap(), active);
    assert_eq!(plugin.direct_group_calls(), [direct()]);
    assert_eq!(plugin.group_state_calls(), [group_state()]);
    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::Answered))
    );
}

/// The resolver keeps no answer.
#[tokio::test]
async fn a_change_is_seen_by_the_next_call() {
    let plugin = one_group();
    let (service, _) = service_with(hub_with(plugin.clone()).0);
    selected(&service).await.expect("a member");

    plugin.set_groups([]);

    let groups = service.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert!(groups.group_ids.is_empty());
    let state = service.get_group_state(ctx(), group_state()).await;
    assert_eq!(state.unwrap().state, UserGroupState::Absent);
}

#[tokio::test]
async fn an_answer_with_the_maximum_of_groups_is_handed_out() {
    let plugin = one_group();
    let largest = GetDirectGroupIdsResponse::new(group_ids(MAX_DIRECT_GROUPS));
    plugin.direct_groups_returns(Ok(largest.clone()));
    let (service, _) = service_with(hub_with(plugin.clone()).0);

    let answer = service.get_direct_group_ids(ctx(), direct()).await.unwrap();

    assert_eq!(answer, largest);
}

fn group_ids(count: usize) -> Vec<UserGroupId> {
    (0_u128..)
        .take(count)
        .map(|n| UserGroupId(Uuid::from_u128(n + 1)))
        .collect()
}

/// The resolver does not repair an answer: it cannot know what else is wrong.
#[tokio::test]
async fn an_answer_that_breaks_the_contract_is_an_internal_error() {
    for ids in [group_ids(MAX_DIRECT_GROUPS + 1), vec![GROUP, GROUP]] {
        let plugin = one_group();
        plugin.direct_groups_returns(Ok(GetDirectGroupIdsResponse::new(ids)));
        let (service, metrics) = service_with(hub_with(plugin.clone()).0);

        let err = selected(&service).await.unwrap_err();

        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert_eq!(
            metrics.calls(),
            [(Operation::GetDirectGroupIds, Outcome::InvalidAnswer)]
        );
    }
}

/// A group that is not there has no properties.
#[traced_test]
#[tokio::test]
async fn an_absent_group_that_is_role_assignable_is_an_internal_error() {
    let plugin = one_group();
    let contradiction = GetGroupStateResponse::new(UserGroupState::Absent, true);
    plugin.group_state_returns(Ok(contradiction));
    let (service, metrics) = service_with(hub_with(plugin.clone()).0);

    let answer = service.get_group_state(ctx(), group_state()).await;

    let err = answer.unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert_eq!(
        metrics.calls(),
        [(Operation::GetGroupState, Outcome::InvalidAnswer)]
    );
    logs_assert(one_line_with("reason=\"absent_and_role_assignable\""));
}

/// The members of a group stay members until it is gone.
#[tokio::test]
async fn a_group_whose_deletion_has_begun_is_still_a_group_of_its_members() {
    let group = TestGroup::new(TENANT, GROUP, [USER]).deleting();
    let plugin = Arc::new(MockIdentityResolver::new([group]));
    let (service, _) = service_with(hub_with(plugin).0);

    let state = service.get_group_state(ctx(), group_state()).await;
    assert_eq!(state.unwrap().state, UserGroupState::Deleting);
    let groups = service.get_direct_group_ids(ctx(), direct()).await;
    assert_eq!(groups.unwrap().group_ids, [GROUP]);
}

#[tokio::test]
async fn a_request_with_a_nil_id_does_not_reach_the_plugin() {
    let plugin = one_group();
    let (service, metrics) = service_with(hub_with(plugin.clone()).0);
    let nobody = GetDirectGroupIdsRequest::new(UserRef::new(TenantId(Uuid::nil()), USER));
    let nothing = GetGroupStateRequest::new(TENANT, UserGroupId(Uuid::nil()));

    let groups = service.get_direct_group_ids(ctx(), nobody).await;
    let state = service.get_group_state(ctx(), nothing).await;

    assert!(matches!(
        groups,
        Err(CanonicalError::InvalidArgument { .. })
    ));
    assert!(matches!(state, Err(CanonicalError::InvalidArgument { .. })));
    assert_eq!(plugin.call_count(), 0);
    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::InvalidRequest))
    );
}

// A plugin that gives no result.

/// The resolver does not wait for a plugin for ever: whoever called waits behind it.
#[tokio::test(start_paused = true)]
async fn a_plugin_that_hangs_is_unavailable_at_the_time_limit() {
    let (service, metrics) = service_with(hub_with(Arc::new(NoResult::Hangs)).0);
    let started = tokio::time::Instant::now();

    for err in errors(&service).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }

    assert_eq!(started.elapsed(), 2 * TIME_LIMIT, "two calls");
    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::PluginTimeout))
    );
}

/// A panic is the fault of the plugin. It must not end the task of the caller.
#[traced_test]
#[tokio::test]
async fn a_plugin_that_panics_is_an_internal_error() {
    let (service, metrics) = service_with(hub_with(Arc::new(NoResult::Panics)).0);

    for err in errors(&service).await {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert!(!format!("{err:?}").contains(PANIC_TEXT), "{err:?}");
    }

    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::PluginPanic))
    );
    logs_assert(one_line_with("outcome=\"plugin_panic\""));
    assert!(!logs_contain(PANIC_TEXT));
}

// Errors of a plugin.

/// Both operations with a plugin that fails with `error`, a call of `outcome`.
async fn normalized(error: CanonicalError, outcome: Outcome) -> [CanonicalError; 2] {
    let plugin = one_group();
    plugin.fail_with(error);
    let (service, metrics) = service_with(hub_with(plugin.clone()).0);
    let errors = errors(&service).await;
    assert_eq!(metrics.calls(), BOTH.map(|operation| (operation, outcome)));
    for err in &errors {
        let text = format!("{err:?} {err}");
        assert!(!text.contains(SENTINEL), "text of the plugin: {text}");
    }
    errors
}

/// A source that was too slow is an outage as well. `DeadlineExceeded` stays the
/// deadline of the caller.
#[tokio::test]
async fn a_plugin_with_a_missed_deadline_is_unavailable() {
    let error = Plugin::deadline_exceeded(SENTINEL).create();
    for err in normalized(error, Outcome::PluginUnavailable).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn an_unavailable_plugin_is_unavailable_with_its_hint() {
    for hint in [None, Some(7)] {
        let error = CanonicalError::service_unavailable().with_detail(SENTINEL);
        let error = match hint {
            Some(seconds) => error.with_retry_after_seconds(seconds).create(),
            None => error.create(),
        };
        for err in normalized(error, Outcome::PluginUnavailable).await {
            assert!(
                matches!(err, CanonicalError::ServiceUnavailable { .. }),
                "{err:?}"
            );
            assert_eq!(err.retry_after_seconds(), hint);
        }
    }
}

#[tokio::test]
async fn a_request_that_the_plugin_refuses_is_an_invalid_argument() {
    let error = Plugin::invalid_argument()
        .with_constraint(SENTINEL)
        .create();
    for err in normalized(error, Outcome::PluginError).await {
        assert!(
            matches!(err, CanonicalError::InvalidArgument { .. }),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn every_other_error_of_a_plugin_is_internal() {
    for error in [
        Plugin::not_found(SENTINEL).with_resource(SENTINEL).create(),
        Plugin::permission_denied().with_reason(SENTINEL).create(),
        Plugin::unimplemented(SENTINEL).create(),
        Plugin::unknown(SENTINEL).create(),
        CanonicalError::unauthenticated()
            .with_reason(SENTINEL)
            .create(),
        CanonicalError::internal(SENTINEL).create(),
    ] {
        for err in normalized(error, Outcome::PluginError).await {
            assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        }
    }
}

// Logs.

#[traced_test]
#[tokio::test]
async fn a_failing_plugin_is_logged_once_per_interval_without_its_text_or_the_user() {
    let plugin = one_group();
    // The text of this error is in its `Display` form.
    let error = Plugin::not_found(SENTINEL).with_resource(SENTINEL).create();
    assert!(error.to_string().contains(SENTINEL), "{error}");
    plugin.fail_with(error);
    let (service, _) = service_with(hub_with(plugin.clone()).0);

    for _ in 0..5 {
        errors(&service).await;
    }

    logs_assert(one_line_with("outcome=\"plugin_error\""));
    assert!(logs_contain("reason=\"Not Found\""));
    assert!(logs_contain("operation=\"get_direct_group_ids\""));
    assert!(logs_contain("vendor=acme"));
    assert!(!logs_contain(SENTINEL));
    assert!(!logs_contain(&USER.0.to_string()));
}

/// An outage repeats with each request. It must not hide a defect.
#[traced_test]
#[tokio::test]
async fn an_outage_and_a_defect_have_a_warning_each() {
    let plugin = one_group();
    let (service, _) = service_with(hub_with(plugin.clone()).0);

    for _ in 0..3 {
        plugin.fail_with(CanonicalError::service_unavailable().create());
        errors(&service).await;
        plugin.fail_with(CanonicalError::internal("no").create());
        errors(&service).await;
    }

    logs_assert(one_line_with("outcome=\"plugin_unavailable\""));
    logs_assert(one_line_with("outcome=\"plugin_error\""));
}

#[traced_test]
#[tokio::test]
async fn a_refused_answer_is_logged_by_its_reason() {
    for (second, reason) in [
        (GROUP, "reason=\"repeated_group\""),
        (UserGroupId(Uuid::nil()), "reason=\"nil_group\""),
    ] {
        let plugin = one_group();
        let answer = GetDirectGroupIdsResponse::new(vec![GROUP, second]);
        plugin.direct_groups_returns(Ok(answer));
        let (service, _) = service_with(hub_with(plugin.clone()).0);

        for _ in 0..5 {
            let err = selected(&service).await.unwrap_err();
            assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        }

        logs_assert(one_line_with(reason));
    }
    assert!(!logs_contain(&USER.0.to_string()));
}

#[traced_test]
#[tokio::test]
async fn a_failed_selection_is_logged_by_its_reason_and_the_vendor() {
    let (hub, registry) = platform();
    registry.inject(
        Fault::on(Call::List).fail(
            CanonicalError::service_unavailable()
                .with_detail(SENTINEL)
                .create(),
        ),
    );
    let (service, _) = service_with(hub);

    for _ in 0..5 {
        errors(&service).await;
    }

    logs_assert(one_line_with("reason=\"registry_unavailable\""));
    assert!(logs_contain("vendor=acme"));
    assert!(!logs_contain(SENTINEL));
}
