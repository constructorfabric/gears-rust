//! What the directory does with a viewer, with ids and with the answers of its plugin.
//! The selection of a plugin and the limits of a call are the same as for the groups,
//! and most of their tests are in `service_tests.rs`.

use std::sync::Arc;
use std::time::Duration;

use identity_resolver_sdk::testing::{MockIdentityDirectory, TestViewer};
use identity_resolver_sdk::{
    GroupInfo, MAX_LOOKUP_IDS, TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use tracing_test::traced_test;
use uuid::Uuid;

use super::*;
use crate::domain::Service;
use crate::domain::test_support::{
    GROUP, HIDDEN, HIDDEN_GROUP, MISSING, NAME, NO_GROUP, NoResult, PANIC_TEXT, RecordedMetrics,
    SEGMENT, STRANGER, TENANT, USER, VIEWER, add_directory, bind, ctx, direct, groups,
    hub_with_directory, in_tenant, named_user, one_group, one_line_with, platform, publish,
    records, users, viewer,
};

/// Text of a plugin. It must never get to a caller or a log.
const SENTINEL: &str = "foreign-sentinel-90bd";

#[resource_error(toolkit_gts::gts_id!("cf.test.directory.plugin.v1~"))]
struct Plugin;

const TIME_LIMIT: Duration = Duration::from_secs(3);

const ALL: [Operation; 3] = [
    Operation::GetUsers,
    Operation::GetGroups,
    Operation::IsUserInTenant,
];

fn service_with(hub: Arc<ClientHub>) -> (DirectoryService, Arc<RecordedMetrics>) {
    let metrics = Arc::new(RecordedMetrics::default());
    let sink = Arc::clone(&metrics) as Arc<dyn ResolverMetrics>;
    let service = DirectoryService::new(hub, "acme".to_owned(), TIME_LIMIT, sink);
    service.plugins_are_bound();
    (service, metrics)
}

fn service_of(plugin: &Arc<MockIdentityDirectory>) -> (DirectoryService, Arc<RecordedMetrics>) {
    service_with(hub_with_directory(plugin.clone()))
}

/// The errors of all operations for `ctx`.
async fn errors_for(service: &DirectoryService, ctx: &SecurityContext) -> [CanonicalError; 3] {
    let found_users = service.get_users(ctx.clone(), users(&[USER])).await;
    let found_groups = service.get_groups(ctx.clone(), groups(&[GROUP])).await;
    let verified = service
        .is_user_in_tenant(ctx.clone(), in_tenant(USER))
        .await;
    [
        found_users.expect_err("no users"),
        found_groups.expect_err("no groups"),
        verified.expect_err("no verification"),
    ]
}

async fn errors(service: &DirectoryService) -> [CanonicalError; 3] {
    errors_for(service, &viewer()).await
}

// The plugin.

/// Each contract finds the plugins of its own type. A plugin that supplies only one of
/// them leaves the other one without an answer, and nothing else.
#[tokio::test]
async fn either_contract_works_without_a_plugin_for_the_other_one() {
    let resolver = |hub| {
        let metrics = Arc::new(RecordedMetrics::default());
        let service = Service::new(hub, "acme".to_owned(), TIME_LIMIT, metrics);
        service.plugins_are_bound();
        service
    };

    let only_directory = hub_with_directory(records());
    let (directory, _) = service_with(Arc::clone(&only_directory));
    let found = directory.get_users(viewer(), users(&[USER])).await;
    assert_eq!(found.unwrap().users, [named_user()]);
    let err = resolver(only_directory)
        .get_direct_group_ids(ctx(), direct())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::ServiceUnavailable { .. }));

    let (only_groups, registry) = platform();
    let id = publish(&registry, SEGMENT, "acme", 0);
    bind(&only_groups, &id, one_group());
    let (directory, metrics) = service_with(Arc::clone(&only_groups));
    for err in errors(&directory).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
    assert_eq!(metrics.calls(), ALL.map(|o| (o, Outcome::NoPlugin)));
    let answer = resolver(only_groups)
        .get_direct_group_ids(ctx(), direct())
        .await;
    assert_eq!(answer.unwrap().group_ids, [GROUP]);
}

#[tokio::test]
async fn the_plugin_of_the_own_vendor_is_asked() {
    let platform = platform();
    let other = records();
    add_directory(
        &platform,
        "cf.test.other.plugin.v1",
        "globex",
        other.clone(),
    );
    let own = records();
    add_directory(&platform, "cf.test.own.plugin.v1", "acme", own.clone());

    let (service, _) = service_with(platform.0);
    service
        .get_users(viewer(), users(&[USER]))
        .await
        .expect("users");

    assert_eq!((own.call_count(), other.call_count()), (1, 0));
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

    let (a, b, c) = (ctx.clone(), ctx.clone(), ctx.clone());
    service.get_users(a, users(&[USER])).await.expect("users");
    service
        .get_groups(b, groups(&[GROUP]))
        .await
        .expect("groups");
    let answer = service.is_user_in_tenant(c, in_tenant(USER)).await;
    assert!(answer.expect("a verification").in_tenant);

    let seen = plugin.viewers();
    assert_eq!(seen.len(), 3);
    for seen in seen {
        assert!(seen.bearer_token().is_some());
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
    assert_eq!(metrics.calls(), ALL.map(|o| (o, Outcome::InvalidRequest)));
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
        assert!(format!("{err:?}").contains("IDENTITY_DIRECTORY_DENIED"));
    }
    assert_eq!(metrics.calls(), ALL.map(|o| (o, Outcome::Denied)));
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
            text.contains("IDENTITY_DIRECTORY_VIEWER_UNAUTHENTICATED"),
            "{text}"
        );
    }

    let outcome = Outcome::ViewerUnauthenticated;
    assert_eq!(outcome.as_label(), "viewer_unauthenticated");
    assert_eq!(metrics.calls(), ALL.map(|o| (o, outcome)));
    assert!(!logs_contain("a call has no answer"));
}

/// The plugin decides by the viewer, and the resolver keeps nothing between two calls.
#[tokio::test]
async fn two_viewers_of_one_tenant_get_what_each_may_see() {
    let (service, _) = service_of(&records());
    let colleague = TestViewer::new(Uuid::from_u128(0x51ee_0003), TENANT);
    for (viewer, expected) in [(VIEWER, 0), (colleague, 1), (VIEWER, 0)] {
        let found = service.get_users(viewer.context(), users(&[HIDDEN])).await;
        assert_eq!(found.unwrap().users.len(), expected);
        let request = groups(&[HIDDEN_GROUP]);
        let found = service.get_groups(viewer.context(), request).await;
        assert_eq!(found.unwrap().groups.len(), expected);
    }
}

// Missing and hidden.

#[tokio::test]
async fn a_missing_and_a_hidden_record_give_the_same_answer() {
    let plugin = records();
    let (service, metrics) = service_of(&plugin);
    let json = |value: serde_json::Result<String>| value.unwrap();

    let of_user = |id| service.get_users(viewer(), users(&[id]));
    let missing = json(serde_json::to_string(&of_user(MISSING).await.unwrap()));
    let hidden = json(serde_json::to_string(&of_user(HIDDEN).await.unwrap()));
    assert_eq!(missing, hidden);
    let of_group = |id| service.get_groups(viewer(), groups(&[id]));
    let missing = json(serde_json::to_string(&of_group(NO_GROUP).await.unwrap()));
    let hidden = json(serde_json::to_string(
        &of_group(HIDDEN_GROUP).await.unwrap(),
    ));
    assert_eq!(missing, hidden);

    // The metrics do not tell them apart either.
    let answered = |o| [(o, Outcome::Answered); 2];
    let expected = [
        answered(Operation::GetUsers),
        answered(Operation::GetGroups),
    ];
    assert_eq!(metrics.calls(), expected.concat());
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
    let found = service.get_groups(viewer(), groups(&[GROUP, GROUP])).await;
    assert_eq!(found.unwrap().groups.len(), 1);

    assert_eq!(plugin.user_calls(), [users(&[USER, MISSING])]);
    assert_eq!(plugin.group_calls(), [groups(&[GROUP])]);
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
        let user_ids: Vec<_> = ids.iter().copied().map(UserId).collect();
        let err = service.get_users(viewer(), users(&user_ids)).await;
        assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));
        let group_ids: Vec<_> = ids.into_iter().map(UserGroupId).collect();
        let err = service.get_groups(viewer(), groups(&group_ids)).await;
        assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));
    }
    let nobody = IsUserInTenantRequest::new(UserRef::new(TenantId(Uuid::nil()), USER));
    let err = service.is_user_in_tenant(viewer(), nobody).await;
    assert!(matches!(err, Err(CanonicalError::InvalidArgument { .. })));

    assert_eq!(plugin.call_count(), 0);
    let mut calls = metrics.calls();
    assert_eq!(calls.len(), 7);
    calls.retain(|(_, outcome)| *outcome != Outcome::InvalidRequest);
    assert_eq!(calls, []);
}

// Answers.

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
        let wrong = |id: Uuid, other: Uuid| match case {
            "another tenant" => (id, abroad),
            "nobody asked for" => (other, TENANT),
            _ => (id, TENANT),
        };
        let user = |(id, tenant)| {
            UserInfo::new(UserId(id), tenant).with_username(format!("{NAME}-of-the-answer"))
        };
        let group = |(id, tenant)| GroupInfo::new(UserGroupId(id), tenant, NAME);
        let plugin = records();
        plugin.users_returns(Ok(GetUsersResponse::new(vec![
            user((USER.0, TENANT)),
            user(wrong(USER.0, MISSING.0)),
        ])));
        plugin.groups_returns(Ok(GetGroupsResponse::new(vec![
            group((GROUP.0, TENANT)),
            group(wrong(GROUP.0, NO_GROUP.0)),
        ])));
        let (service, metrics) = service_of(&plugin);

        let of_users = service.get_users(viewer(), users(&[USER])).await;
        let of_groups = service.get_groups(viewer(), groups(&[GROUP])).await;

        for err in [of_users.map(drop), of_groups.map(drop)] {
            let err = err.expect_err(case);
            assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
            assert!(!format!("{err:?}").contains(NAME), "{err:?}");
        }
        assert_eq!(
            metrics.calls(),
            [
                (Operation::GetUsers, Outcome::InvalidAnswer),
                (Operation::GetGroups, Outcome::InvalidAnswer),
            ]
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
    plugin.fail_for(MISSING.0, outage.create());
    plugin.fail_for(NO_GROUP.0, CanonicalError::internal(SENTINEL).create());
    let (service, _) = service_of(&plugin);

    let found = service.get_users(viewer(), users(&[USER, MISSING])).await;
    let err = found.unwrap_err();
    assert!(matches!(err, CanonicalError::ServiceUnavailable { .. }));
    assert_eq!(err.retry_after_seconds(), Some(4));
    let found = service
        .get_groups(viewer(), groups(&[GROUP, NO_GROUP]))
        .await;
    assert!(matches!(found, Err(CanonicalError::Internal { .. })));
    let answer = service
        .is_user_in_tenant(viewer(), in_tenant(MISSING))
        .await;
    assert!(matches!(
        answer,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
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
        assert_eq!(metrics.calls(), ALL.map(|o| (o, outcome)));
    }
}

#[tokio::test(start_paused = true)]
async fn a_plugin_that_hangs_is_unavailable_at_the_time_limit() {
    let (service, metrics) = service_with(hub_with_directory(Arc::new(NoResult::Hangs)));
    let started = tokio::time::Instant::now();

    for err in errors(&service).await {
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }

    assert_eq!(started.elapsed(), 3 * TIME_LIMIT, "three calls");
    assert_eq!(metrics.calls(), ALL.map(|o| (o, Outcome::PluginTimeout)));
}

#[tokio::test]
async fn a_plugin_that_panics_is_an_internal_error() {
    let (service, metrics) = service_with(hub_with_directory(Arc::new(NoResult::Panics)));

    for err in errors(&service).await {
        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        assert!(!format!("{err:?}").contains(PANIC_TEXT), "{err:?}");
    }

    assert_eq!(metrics.calls(), ALL.map(|o| (o, Outcome::PluginPanic)));
}

// Logs.

/// Every kind of call, with an answer and without one.
#[traced_test]
#[tokio::test]
async fn no_log_line_has_a_name_a_user_or_a_viewer() {
    let plugin = records();
    let (service, _) = service_of(&plugin);

    let found = service.get_users(viewer(), users(&[USER, HIDDEN])).await;
    assert_eq!(found.unwrap().users.len(), 1);
    let found = service.get_groups(viewer(), groups(&[GROUP])).await;
    assert_eq!(found.unwrap().groups.len(), 1);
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

    logs_assert(one_line_with("outcome=\"plugin_error\""));
    assert!(logs_contain("operation=\"get_users\""));
    for secret in [SENTINEL, NAME] {
        assert!(!logs_contain(secret), "{secret}");
    }
    for person in [USER.0, HIDDEN.0, VIEWER.subject_id, STRANGER.subject_id] {
        assert!(!logs_contain(&person.to_string()), "{person}");
    }
}
