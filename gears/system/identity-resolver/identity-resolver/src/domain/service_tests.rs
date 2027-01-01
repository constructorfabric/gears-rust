//! Selection of the plugin, and what the resolver does with a viewer, with ids and with
//! the answers of its plugin.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords};
use identity_resolver_sdk::{
    IdentityResolverPluginBackend, MAX_LOOKUP_IDS, TenantId, UserId, UserInfo,
};
use secrecy::ExposeSecret;
use toolkit::client_hub::ClientScope;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use tracing_test::traced_test;
use types_registry_sdk::testing_platform::{Call, Fault};
use uuid::Uuid;

use super::*;
use crate::config::DEFAULT_PLUGIN_TIMEOUT_MS;
use crate::domain::Outcome;
use crate::domain::plugin::DISCOVERY_BUDGET;
use crate::domain::test_support::{
    COLLEAGUE, HIDDEN, MISSING, NAME, NoResult, PANIC_TEXT, RecordedMetrics, STRANGER, TENANT,
    USER, VIEWER, bind, hub_with, in_tenant, named_user, one_line_with, platform, publish, records,
    users, viewer,
};

/// Text of a plugin or of the registry. It must never get to a caller or a log.
const SENTINEL: &str = "foreign-sentinel-90bd";

#[resource_error(toolkit_gts::gts_id!("cf.test.identity.plugin.v1~"))]
struct Plugin;

/// How long the resolver waits for a plugin in these tests.
const TIME_LIMIT: Duration = Duration::from_secs(3);

const BOTH: [Operation; 2] = [Operation::GetUsers, Operation::IsUserInTenant];

fn service_with(hub: Arc<ClientHub>) -> (Service, Arc<RecordedMetrics>) {
    let metrics = Arc::new(RecordedMetrics::default());
    let sink = Arc::clone(&metrics) as Arc<dyn ResolverMetrics>;
    let service = Service::new(hub, "acme".to_owned(), TIME_LIMIT, sink);
    service.plugins_are_bound();
    (service, metrics)
}

fn service_of(plugin: &Arc<MockIdentityResolver>) -> (Service, Arc<RecordedMetrics>) {
    service_with(hub_with(plugin.clone()).0)
}

/// A provider whose only user has the username `n`, which names it.
fn named(n: u8) -> Arc<MockIdentityResolver> {
    let user = UserInfo::new(USER, TENANT).with_username(n.to_string());
    Arc::new(MockIdentityResolver::new(
        TestRecords::new().with_users([user]).with_viewers([VIEWER]),
    ))
}

/// The name of the provider that `service` asks.
async fn selected(service: &Service) -> Result<u8, CanonicalError> {
    let answer = service.get_users(viewer(), users(&[USER])).await?;
    let name = answer.users[0].username.as_deref();
    Ok(name.and_then(|n| n.parse().ok()).expect("a named provider"))
}

/// The errors of both operations for `ctx`.
async fn errors_for(service: &Service, ctx: &SecurityContext) -> [CanonicalError; 2] {
    let found = service.get_users(ctx.clone(), users(&[USER])).await;
    let verified = service
        .is_user_in_tenant(ctx.clone(), in_tenant(USER))
        .await;
    [
        found.expect_err("no users"),
        verified.expect_err("no verification"),
    ]
}

async fn errors(service: &Service) -> [CanonicalError; 2] {
    errors_for(service, &viewer()).await
}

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
        let (hub, registry) = hub_with(named(1));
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

/// The operator sees a silent registry: the call is counted and gives a warning.
#[traced_test]
#[tokio::test(start_paused = true)]
async fn a_silent_registry_ends_the_selection_at_its_budget() {
    let (hub, registry) = hub_with(named(1));
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(3600)));
    let (service, metrics) = service_with(hub);
    let started = tokio::time::Instant::now();

    let err = selected(&service).await.unwrap_err();

    assert_eq!(started.elapsed(), DISCOVERY_BUDGET);
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(metrics.calls(), [(Operation::GetUsers, Outcome::NoPlugin)]);
    logs_assert(one_line_with("reason=\"registry_unavailable\""));
}

/// A host drops a call at its own limit, and then there is no warning and no metric. So a
/// first call ends before that, also when the plugin then needs its whole default limit.
#[test]
fn a_first_call_ends_before_the_gateway_ends_the_request() {
    let plugin = Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS);
    let gateway = api_gateway::ApiGatewayConfig::default();
    let gateway = gateway.defaults.request_timeout;
    assert!(DISCOVERY_BUDGET + plugin < gateway);
}

/// A known limit (DESIGN 4.7). The selection ends with the call that started it, so callers
/// who wait less than the registry needs never get a plugin, and nobody counts them. One call
/// that waits long enough selects it for all of them.
#[traced_test]
#[tokio::test(start_paused = true)]
async fn callers_that_give_up_before_the_registry_answers_select_nothing() {
    let (hub, registry) = hub_with(named(1));
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(3)));
    let (service, metrics) = service_with(hub);
    let impatient = || tokio::time::timeout(Duration::from_secs(2), selected(&service));

    for asked in 1..=5 {
        assert!(impatient().await.is_err(), "the caller gave up first");
        assert_eq!(registry.calls(Call::List), asked, "each call starts again");
    }
    assert_eq!(metrics.calls(), []);
    assert!(!logs_contain("a call has no answer"));

    assert_eq!(selected(&service).await.unwrap(), 1);
    assert_eq!(impatient().await.expect("in time").unwrap(), 1);
    assert_eq!(registry.calls(Call::List), 6);
}

// The viewer.

/// The resolver neither drops nor adds something: the plugin decides by the context.
#[tokio::test]
async fn the_context_of_the_viewer_reaches_the_plugin_as_it_is() {
    let plugin = records();
    let (service, _) = service_of(&plugin);
    let ctx = SecurityContext::builder()
        .subject_id(VIEWER.subject_id)
        .subject_type("a-type")
        .subject_tenant_id(TENANT.0)
        .token_scopes(vec!["a-scope".to_owned()])
        .bearer_token("a-bearer".to_owned())
        .build()
        .unwrap();

    let (a, b) = (ctx.clone(), ctx.clone());
    service.get_users(a, users(&[USER])).await.expect("users");
    let answer = service.is_user_in_tenant(b, in_tenant(USER)).await;
    assert!(answer.expect("a verification").in_tenant);

    let seen = plugin.viewers();
    assert_eq!(seen.len(), 2);
    for seen in seen {
        // The wire form has no bearer, so that one is compared on its own.
        let bearer = seen.bearer_token().map(ExposeSecret::expose_secret);
        assert_eq!(bearer, Some("a-bearer"));
        let wire = |ctx: &SecurityContext| serde_json::to_value(ctx).unwrap();
        assert_eq!(wire(&seen), wire(&ctx));
    }
}

#[tokio::test]
async fn an_anonymous_viewer_does_not_reach_the_plugin() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);

    for err in errors_for(&service, &SecurityContext::anonymous()).await {
        assert!(
            matches!(err, CanonicalError::Unauthenticated { .. }),
            "{err:?}"
        );
    }

    assert_eq!(plugin.call_count(), 0);
    assert_eq!(metrics.calls(), BOTH.map(|o| (o, Outcome::InvalidRequest)));
}

/// The refusal is about the viewer. It is no defect of the plugin, so nobody is warned.
#[traced_test]
#[tokio::test]
async fn a_viewer_without_the_permission_is_denied() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);

    let errors = errors_for(&service, &STRANGER.context()).await;

    for err in errors {
        assert!(
            matches!(err, CanonicalError::PermissionDenied { .. }),
            "{err:?}"
        );
        assert!(format!("{err:?}").contains("IDENTITY_RESOLVER_DENIED"));
    }
    assert_eq!(metrics.calls(), BOTH.map(|o| (o, Outcome::Denied)));
    assert!(!logs_contain("a call has no answer"));
}

/// An expired token is no defect of the plugin, so there is no warning.
#[traced_test]
#[tokio::test]
async fn a_viewer_whose_credential_the_provider_refuses_is_unauthenticated() {
    let plugin = records();
    let refused = CanonicalError::unauthenticated().with_reason(SENTINEL);
    plugin.fail_with(refused.create());
    let (service, metrics) = service_of(&plugin);

    for err in errors(&service).await {
        let text = format!("{err:?}");
        assert!(
            text.contains("IDENTITY_RESOLVER_VIEWER_UNAUTHENTICATED"),
            "{text}"
        );
    }

    let outcome = Outcome::ViewerUnauthenticated;
    assert_eq!(outcome.as_label(), "viewer_unauthenticated");
    assert_eq!(metrics.calls(), BOTH.map(|o| (o, outcome)));
    assert!(!logs_contain("a call has no answer"));
}

/// The plugin decides by the viewer, and the resolver keeps nothing between two calls.
#[tokio::test]
async fn two_viewers_of_one_tenant_get_what_each_may_see() {
    let (service, _) = service_of(&records());
    for (viewer, expected) in [(VIEWER, 0), (COLLEAGUE, 1), (VIEWER, 0)] {
        let found = service.get_users(viewer.context(), users(&[HIDDEN])).await;
        assert_eq!(found.unwrap().users.len(), expected);
    }
}

// Missing and hidden.

#[tokio::test]
async fn a_missing_and_a_hidden_user_give_the_same_answer() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);
    let json = |value: serde_json::Result<String>| value.unwrap();

    let of_user = |id| service.get_users(viewer(), users(&[id]));
    let missing = json(serde_json::to_string(&of_user(MISSING).await.unwrap()));
    let hidden = json(serde_json::to_string(&of_user(HIDDEN).await.unwrap()));
    assert_eq!(missing, hidden);

    // The metrics do not tell them apart either.
    assert_eq!(
        metrics.calls(),
        [(Operation::GetUsers, Outcome::Answered); 2]
    );
}

/// The exception: with the permission of its own the answer says that a user is there.
#[tokio::test]
async fn a_verification_says_whether_the_user_is_there() {
    let (service, _) = service_of(&records());
    for (user, expected) in [(USER, true), (HIDDEN, true), (MISSING, false)] {
        let answer = service.is_user_in_tenant(viewer(), in_tenant(user)).await;
        assert_eq!(answer.unwrap().in_tenant, expected);
    }
}

// Requests.

#[tokio::test]
async fn the_plugin_gets_each_id_once() {
    let plugin = records();
    let (service, _) = service_of(&plugin);
    let mut repeated = vec![USER; 500];
    repeated.push(MISSING);

    let found = service.get_users(viewer(), users(&repeated)).await;
    assert_eq!(found.unwrap().users.len(), 1);

    assert_eq!(plugin.user_calls(), [users(&[USER, MISSING])]);
}

#[tokio::test]
async fn a_wrong_request_does_not_reach_the_plugin() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);
    let too_many: Vec<_> = (1..)
        .take(MAX_LOOKUP_IDS + 1)
        .map(Uuid::from_u128)
        .collect();

    for ids in [Vec::new(), too_many, vec![Uuid::nil()]] {
        let user_ids: Vec<_> = ids.into_iter().map(UserId).collect();
        let err = service.get_users(viewer(), users(&user_ids)).await;
        assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));
    }
    let nobody = IsUserInTenantRequest::new(TenantId(Uuid::nil()), USER);
    let err = service.is_user_in_tenant(viewer(), nobody).await;
    assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));
    let nobody = IsUserInTenantRequest::new(TENANT, UserId(Uuid::nil()));
    let err = service.is_user_in_tenant(viewer(), nobody).await;
    assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));

    assert_eq!(plugin.call_count(), 0);
    let mut calls = metrics.calls();
    assert_eq!(calls.len(), 5);
    calls.retain(|(_, outcome)| *outcome != Outcome::InvalidRequest);
    assert_eq!(calls, []);
}

// Answers.

#[tokio::test]
async fn the_answers_of_the_plugin_arrive() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);

    let found = service.get_users(viewer(), users(&[USER])).await;
    let verified = service.is_user_in_tenant(viewer(), in_tenant(USER)).await;

    assert_eq!(found.unwrap().users, [named_user()]);
    assert!(verified.unwrap().in_tenant);
    assert_eq!(plugin.user_calls(), [users(&[USER])]);
    assert_eq!(plugin.in_tenant_calls(), [in_tenant(USER)]);
    assert_eq!(
        metrics.calls(),
        BOTH.map(|operation| (operation, Outcome::Answered))
    );
}

/// The resolver keeps no answer.
#[tokio::test]
async fn a_change_is_seen_by_the_next_call() {
    let plugin = records();
    let (service, _) = service_of(&plugin);
    let found = service.get_users(viewer(), users(&[USER])).await;
    assert_eq!(found.unwrap().users.len(), 1);

    plugin.set(TestRecords::new().with_viewers([VIEWER]));

    let found = service.get_users(viewer(), users(&[USER])).await;
    assert!(found.unwrap().users.is_empty());
    let answer = service.is_user_in_tenant(viewer(), in_tenant(USER)).await;
    assert!(!answer.unwrap().in_tenant);
}

#[tokio::test]
async fn an_answer_with_the_maximum_of_users_is_handed_out() {
    let ids = (1..).take(MAX_LOOKUP_IDS).map(Uuid::from_u128);
    let ids: Vec<_> = ids.map(UserId).collect();
    let all = ids.iter().map(|id| UserInfo::new(*id, TENANT));
    let largest = GetUsersResponse::new(all.collect());
    let plugin = records();
    plugin.users_returns(Ok(largest.clone()));
    let (service, _) = service_of(&plugin);

    let answer = service.get_users(viewer(), users(&ids)).await.unwrap();

    assert_eq!(answer, largest);
}

/// The resolver gives no part of such an answer: it cannot know what else is wrong.
#[traced_test]
#[tokio::test]
async fn an_answer_with_a_wrong_record_is_refused_as_a_whole() {
    let abroad = STRANGER.tenant_id;
    for (case, reason) in [
        ("another tenant", "record_of_another_tenant"),
        ("nobody asked for", "record_not_asked_for"),
        ("twice", "repeated_record"),
    ] {
        let wrong = match case {
            "another tenant" => (USER, abroad),
            "nobody asked for" => (MISSING, TENANT),
            _ => (USER, TENANT),
        };
        let user =
            |(id, tenant)| UserInfo::new(id, tenant).with_username(format!("{NAME}-of-the-answer"));
        let plugin = records();
        plugin.users_returns(Ok(GetUsersResponse::new(vec![
            user((USER, TENANT)),
            user(wrong),
        ])));
        let (service, metrics) = service_of(&plugin);

        for _ in 0..5 {
            let answer = service.get_users(viewer(), users(&[USER])).await;
            let err = answer.expect_err(case);
            assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
            assert!(!format!("{err:?}").contains(NAME), "{err:?}");
        }

        assert_eq!(
            metrics.calls(),
            [(Operation::GetUsers, Outcome::InvalidAnswer); 5]
        );
        logs_assert(one_line_with(&format!("reason=\"{reason}\"")));
    }
    assert!(!logs_contain(NAME));
    assert!(!logs_contain(&USER.0.to_string()));
}

/// The source cannot read one of two users. The other one alone would say that the
/// second is missing or hidden.
#[tokio::test]
async fn a_failed_part_fails_the_whole_call() {
    let plugin = records();
    let outage = CanonicalError::service_unavailable().with_retry_after_seconds(4);
    plugin.fail_for(MISSING, outage.create());
    let (service, _) = service_of(&plugin);

    let found = service.get_users(viewer(), users(&[USER, MISSING])).await;
    let err = found.unwrap_err();
    assert!(matches!(err, CanonicalError::ServiceUnavailable { .. }));
    assert_eq!(err.retry_after_seconds(), Some(4));
    let answer = service
        .is_user_in_tenant(viewer(), in_tenant(MISSING))
        .await;
    assert!(matches!(
        answer,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));

    let broken = records();
    broken.fail_for(MISSING, CanonicalError::internal(SENTINEL).create());
    let (service, _) = service_of(&broken);
    let found = service.get_users(viewer(), users(&[USER, MISSING])).await;
    assert!(matches!(found, Err(CanonicalError::Internal { .. })));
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
    assert_eq!(metrics.calls(), BOTH.map(|o| (o, Outcome::PluginTimeout)));
}

/// A caller that goes away before the plugin answers leaves no metric and no warning:
/// only a finished call is counted.
#[traced_test]
#[tokio::test(start_paused = true)]
async fn a_call_that_the_caller_drops_is_not_counted() {
    let (service, metrics) = service_with(hub_with(Arc::new(NoResult::Hangs)).0);

    let call = service.get_users(viewer(), users(&[USER]));
    let dropped = tokio::time::timeout(Duration::from_millis(1), call).await;

    assert!(dropped.is_err(), "the caller stopped waiting first");
    assert_eq!(metrics.calls(), []);
    assert!(!logs_contain("a call has no answer"));

    // The next call ends at the limit of the resolver, and that one is counted.
    let err = service.get_users(viewer(), users(&[USER])).await;
    assert!(matches!(
        err,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert_eq!(
        metrics.calls(),
        [(Operation::GetUsers, Outcome::PluginTimeout)]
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

    assert_eq!(metrics.calls(), BOTH.map(|o| (o, Outcome::PluginPanic)));
    logs_assert(one_line_with("outcome=\"plugin_panic\""));
    assert!(!logs_contain(PANIC_TEXT));
}

/// Panics at its first call, and answers from its records after that.
struct PanicsOnce {
    panicked: AtomicBool,
    then: Arc<MockIdentityResolver>,
}

impl PanicsOnce {
    fn panic_at_the_first_call(&self) {
        assert!(self.panicked.swap(true, Ordering::SeqCst), "{PANIC_TEXT}");
    }
}

#[async_trait]
impl IdentityResolverPluginBackend for PanicsOnce {
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        self.panic_at_the_first_call();
        IdentityResolverPluginBackend::get_users(self.then.as_ref(), ctx, req).await
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        self.panic_at_the_first_call();
        IdentityResolverPluginBackend::is_user_in_tenant(self.then.as_ref(), ctx, req).await
    }
}

/// The panic stays in its call. The plugin is still the selected one, and the next call
/// gets its answer.
#[tokio::test]
async fn the_call_after_a_panic_gets_an_answer() {
    let plugin = Arc::new(PanicsOnce {
        panicked: AtomicBool::new(false),
        then: records(),
    });
    let (service, metrics) = service_with(hub_with(plugin).0);

    let failed = service.get_users(viewer(), users(&[USER])).await;
    let answered = service.get_users(viewer(), users(&[USER])).await;

    let err = failed.expect_err("a panic");
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert_eq!(answered.expect("an answer").users, [named_user()]);
    assert_eq!(
        metrics.calls(),
        [
            (Operation::GetUsers, Outcome::PluginPanic),
            (Operation::GetUsers, Outcome::Answered),
        ]
    );
}

// Errors of a plugin.

type Is = fn(&CanonicalError) -> bool;

#[tokio::test]
async fn every_error_of_a_plugin_gets_a_documented_category_without_its_text() {
    let unavailable = || CanonicalError::service_unavailable().with_detail(SENTINEL);
    let is_denied: Is = |err| matches!(err, CanonicalError::PermissionDenied { .. });
    let is_unauthenticated: Is = |err| matches!(err, CanonicalError::Unauthenticated { .. });
    let is_invalid: Is = |err| matches!(err, CanonicalError::InvalidArgument { .. });
    let is_unavailable: Is = |err| matches!(err, CanonicalError::ServiceUnavailable { .. });
    let is_internal: Is = |err| matches!(err, CanonicalError::Internal { .. });
    for (error, outcome, expected) in [
        (
            Plugin::permission_denied().with_reason(SENTINEL).create(),
            Outcome::Denied,
            is_denied,
        ),
        (
            Plugin::invalid_argument()
                .with_constraint(SENTINEL)
                .create(),
            Outcome::PluginError,
            is_invalid,
        ),
        (
            unavailable().create(),
            Outcome::PluginUnavailable,
            is_unavailable,
        ),
        // A source that was too slow is an outage as well. `DeadlineExceeded` stays the
        // deadline of the caller.
        (
            Plugin::deadline_exceeded(SENTINEL).create(),
            Outcome::PluginUnavailable,
            is_unavailable,
        ),
        // A missing record is left out. This says something else.
        (
            Plugin::not_found(SENTINEL).with_resource(SENTINEL).create(),
            Outcome::PluginError,
            is_internal,
        ),
        // About the credential of the viewer, as the denial is about their permission.
        (
            CanonicalError::unauthenticated()
                .with_reason(SENTINEL)
                .create(),
            Outcome::ViewerUnauthenticated,
            is_unauthenticated,
        ),
        (
            Plugin::unimplemented(SENTINEL).create(),
            Outcome::PluginError,
            is_internal,
        ),
        (
            Plugin::unknown(SENTINEL).create(),
            Outcome::PluginError,
            is_internal,
        ),
        (
            CanonicalError::internal(SENTINEL).create(),
            Outcome::PluginError,
            is_internal,
        ),
    ] {
        let plugin = records();
        plugin.fail_with(error);
        let (service, metrics) = service_of(&plugin);
        for err in errors(&service).await {
            assert!(expected(&err), "{outcome:?}: {err:?}");
            let text = format!("{err:?} {err}");
            assert!(!text.contains(SENTINEL), "text of the plugin: {text}");
        }
        assert_eq!(metrics.calls(), BOTH.map(|o| (o, outcome)));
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
        let plugin = records();
        plugin.fail_with(error);
        let (service, _) = service_of(&plugin);
        for err in errors(&service).await {
            assert!(
                matches!(err, CanonicalError::ServiceUnavailable { .. }),
                "{err:?}"
            );
            assert_eq!(err.retry_after_seconds(), hint);
        }
    }
}

// Logs.

/// The one warning about a call without an answer has each of `fields` among its own
/// fields. The span in front of the line does not count.
fn one_warning_with<'a>(fields: &'a [&'a str]) -> impl Fn(&[&str]) -> Result<(), String> + 'a {
    move |lines| {
        let text = "a call has no answer";
        let own_fields = lines.iter().filter_map(|line| line.split_once(text));
        let warnings: Vec<_> = own_fields.map(|(_, fields)| fields).collect();
        let [warning] = warnings[..] else {
            return Err(format!("{} warnings", warnings.len()));
        };
        let missing = fields.iter().find(|field| !warning.contains(**field));
        missing.map_or(Ok(()), |field| Err(format!("no {field} in {warning:?}")))
    }
}

#[traced_test]
#[tokio::test]
async fn a_failing_plugin_is_logged_once_per_interval_without_its_text_or_the_user() {
    let plugin = records();
    // The text of this error is in its `Display` form.
    let error = Plugin::not_found(SENTINEL).with_resource(SENTINEL).create();
    assert!(error.to_string().contains(SENTINEL), "{error}");
    plugin.fail_with(error);
    let (service, _) = service_of(&plugin);

    for _ in 0..5 {
        errors(&service).await;
    }

    logs_assert(one_warning_with(&[
        "outcome=\"plugin_error\"",
        "reason=\"Not Found\"",
        "operation=\"get_users\"",
        "vendor=acme",
    ]));
    assert!(!logs_contain(SENTINEL));
    assert!(!logs_contain(&USER.0.to_string()));
}

/// An outage repeats with each request. It must not hide a defect.
#[traced_test]
#[tokio::test]
async fn an_outage_and_a_defect_have_a_warning_each() {
    let plugin = records();
    let (service, _) = service_of(&plugin);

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

/// An answer, a denial, a defect of the plugin and an outage that it reports.
#[traced_test]
#[tokio::test]
async fn no_log_line_has_a_name_a_user_or_a_viewer() {
    let plugin = records();
    let (service, _) = service_of(&plugin);

    let found = service.get_users(viewer(), users(&[USER, HIDDEN])).await;
    assert_eq!(found.unwrap().users.len(), 1);
    let answer = service.is_user_in_tenant(viewer(), in_tenant(USER)).await;
    assert!(answer.unwrap().in_tenant);
    errors_for(&service, &STRANGER.context()).await;
    let quotes = format!("{SENTINEL} {NAME} {}", USER.0);
    let error = Plugin::not_found(quotes.as_str())
        .with_resource(quotes.as_str())
        .create();
    plugin.fail_with(error);
    for _ in 0..3 {
        errors(&service).await;
    }
    let outage = CanonicalError::service_unavailable().with_detail(quotes.as_str());
    plugin.fail_with(outage.create());
    for _ in 0..3 {
        errors(&service).await;
    }

    logs_assert(one_line_with("outcome=\"plugin_error\""));
    logs_assert(one_line_with("outcome=\"plugin_unavailable\""));
    for secret in [SENTINEL, NAME] {
        assert!(!logs_contain(secret), "{secret}");
    }
    for person in [USER.0, HIDDEN.0, VIEWER.subject_id, STRANGER.subject_id] {
        assert!(!logs_contain(&person.to_string()), "{person}");
    }
}
