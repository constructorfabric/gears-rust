#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use account_management_sdk::{USER_GROUP_RESOURCE_TYPE, UserGroupWriteOptions};
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::{SecurityContext, pep_properties};
use uuid::Uuid;

use super::UserGroupDeletionService;
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user_group::deletion::model::DeletionOutcome::{Blocked, Deleted};
use crate::domain::user_group::deletion::model::{Attempt, Begun, GroupDeletion, REQUEST_LIMIT};
use crate::domain::user_group::deletion::test_support::{
    CALLER, Step, Surroundings, TENANT, Verdict, accepted, deletion_of,
};
use crate::domain::user_group::grants::StoredGrantMode;
use crate::domain::user_group::replay::{Written, group_path};
use crate::domain::user_group::test_support::{Policy, seed_tenant};
use crate::test_support::event_lines::{contains_all, event_lines, only_event_line};

const GROUP: Uuid = Uuid::from_u128(0x1);

type Answer = Result<Written<GroupDeletion>, DomainError>;

/// The service of a caller who may delete groups and nothing else.
#[domain_model]
struct Fixture {
    service: UserGroupDeletionService,
    policy: Arc<Policy>,
    tenants: Arc<FakeTenantRepo>,
    asked: Arc<Surroundings>,
}

fn fixture() -> Fixture {
    fixture_with(&["delete"], TenantStatus::Active)
}

fn fixture_with(actions: &[&'static str], status: TenantStatus) -> Fixture {
    let policy = Policy::granting(actions, &[TENANT]);
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, TENANT, status);
    let asked = Arc::new(Surroundings::default());
    let service = UserGroupDeletionService::new(
        Arc::clone(&tenants) as _,
        Arc::clone(&asked) as _,
        Arc::clone(&asked) as _,
        policy.enforcer(),
    );
    Fixture {
        service,
        policy,
        tenants,
        asked,
    }
}

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(CALLER)
        .subject_tenant_id(TENANT)
        .build()
        .expect("ctx")
}

impl Fixture {
    async fn delete(&self) -> Answer {
        self.delete_with(None).await
    }

    async fn delete_with(&self, key: Option<&str>) -> Answer {
        self.delete_version(3, key).await
    }

    async fn delete_version(&self, version: i64, key: Option<&str>) -> Answer {
        let options = UserGroupWriteOptions::default();
        let options = match key {
            Some(key) => options.with_idempotency_key(key),
            None => options,
        };
        self.service
            .delete(&ctx(), TENANT, GROUP, version, options)
            .await
    }
}

#[track_caller]
fn fresh(answer: Answer) -> GroupDeletion {
    match answer {
        Ok(Written::Fresh(deletion)) => deletion,
        other => panic!("expected a new answer, got {other:?}"),
    }
}

/// The steps of a deletion that comes to its end.
fn all_steps(blocked: bool, keyed: bool) -> [Step; 3] {
    [
        Step::Begin,
        Step::AskAuthority(GROUP),
        Step::End(GROUP, blocked, keyed),
    ]
}

// ---- Authorization ---------------------------------------------------------

#[tokio::test]
async fn both_operations_need_the_permission_to_delete_and_no_other() {
    let every_other = ["create", "read", "list", "update", "add", "remove"];
    let f = fixture_with(&every_other, TenantStatus::Active);
    let refused = [
        f.delete().await.map(drop),
        f.service
            .get(&ctx(), TENANT, Uuid::new_v4())
            .await
            .map(drop),
    ];
    for refused in refused {
        let err = refused.expect_err("not granted");
        assert!(
            matches!(err, DomainError::CrossTenantDenied { .. }),
            "{err:?}"
        );
    }
    assert!(f.asked.take_steps().is_empty());
    assert!(f.asked.scopes.lock().unwrap().is_empty());

    let f = fixture();
    let deletion = fresh(f.delete().await);
    let read = f.service.get(&ctx(), TENANT, deletion.operation_id).await;
    assert_eq!(read.expect("the deletion"), deletion);

    // The second request does not name the group, so the scope has to cover it.
    let asked = f.policy.asked.lock().unwrap();
    let groups: Vec<_> = asked.iter().map(|asked| asked.resource.id).collect();
    assert_eq!(groups, [Some(GROUP), None]);
    for asked in &*asked {
        assert_eq!(asked.action.name, "delete");
        assert_eq!(asked.resource.resource_type, USER_GROUP_RESOURCE_TYPE);
        let owner = &asked.resource.properties[pep_properties::OWNER_TENANT_ID];
        assert_eq!(owner, &TENANT.to_string());
    }
}

#[tokio::test]
async fn neither_operation_reaches_the_store_in_a_tenant_that_is_not_active() {
    let f = fixture_with(&["delete"], TenantStatus::Suspended);
    let hidden = Uuid::from_u128(0xB);
    seed_tenant(&f.tenants, hidden, TenantStatus::Active);
    let no_key = UserGroupWriteOptions::default;

    for (tenant, inactive) in [(TENANT, true), (hidden, false)] {
        let deleted = f.service.delete(&ctx(), tenant, GROUP, 1, no_key()).await;
        let read = f.service.get(&ctx(), tenant, GROUP).await;
        for err in [deleted.expect_err("refused"), read.expect_err("refused")] {
            let expected = if inactive {
                matches!(err, DomainError::Validation { .. })
            } else {
                matches!(err, DomainError::NotFound { .. })
            };
            assert!(expected, "{err:?}");
        }
    }
    assert!(f.asked.take_steps().is_empty());
    assert!(f.asked.scopes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_store_gets_the_scope_and_the_whole_request() {
    let f = fixture();

    f.delete_with(Some("k")).await.expect("deleted");
    f.delete_version(4, Some("k")).await.expect("deleted");

    let scopes = f.asked.scopes.lock().unwrap();
    assert!(scopes[0].contains_uuid(pep_properties::OWNER_TENANT_ID, TENANT));
    let requests = f.asked.requests.lock().unwrap();
    let [first, second] = &requests[..] else {
        panic!("two requests, got {requests:?}");
    };
    assert_eq!((first.tenant_id, first.group_id), (TENANT, GROUP));
    assert_eq!(first.expected_version, 3);
    assert_eq!(first.actor.subject_id, CALLER);
    let (first, second) = (first.replay.as_ref(), second.replay.as_ref());
    let (first, second) = (first.expect("a key"), second.expect("a key"));
    assert_eq!((first.method, first.key.as_str()), ("DELETE", "k"));
    assert_eq!(first.target_path, group_path(TENANT, GROUP));
    assert_ne!(first.payload_hash, second.payload_hash, "another version");
}

// ---- The course of a deletion ----------------------------------------------

#[tokio::test]
async fn the_authority_is_asked_between_the_two_transactions() {
    for key in [None, Some("k")] {
        let f = fixture();
        let deletion = fresh(f.delete_with(key).await);
        assert_eq!(deletion.outcome, Some(Deleted));
        assert_eq!(f.asked.take_steps(), all_steps(false, key.is_some()));

        f.asked.say([Verdict::Blocked]);
        let blocked = f.delete_with(key).await;
        let Err(DomainError::UserGroupConflict { reason, .. }) = &blocked else {
            panic!("expected a conflict, got {blocked:?}");
        };
        assert_eq!(*reason, "USER_GROUP_HAS_ASSIGNMENTS");
        assert_eq!(f.asked.take_steps(), all_steps(true, key.is_some()));
    }
}

/// An authority that says nothing has not said that the group can go.
#[tokio::test]
async fn a_deletion_without_a_verdict_is_left_as_it_is() {
    let f = fixture();
    f.asked.say([Verdict::NoAnswer]);

    let deletion = fresh(f.delete().await);

    assert_eq!(deletion.outcome, None);
    let steps = f.asked.take_steps();
    assert_eq!(steps, all_steps(false, false)[..2], "nothing is ended");
    let read = f.service.get(&ctx(), TENANT, deletion.operation_id).await;
    assert_eq!(read.expect("the deletion"), deletion);
}

/// The deletion is stored, so from then on a failure is no error for the caller.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_deletion_that_cannot_be_ended_now_is_left_to_the_sweep() {
    let f = fixture();
    let failure = DomainError::service_unavailable("the database is gone");
    let other_mode = Attempt::OtherMode(Some(StoredGrantMode::Closing));
    f.asked
        .ends
        .lock()
        .unwrap()
        .extend([Err(failure), Ok(other_mode)]);

    for _ in 0..2 {
        assert_eq!(fresh(f.delete().await).outcome, None);
        assert_eq!(f.asked.take_steps(), all_steps(false, false));
    }

    assert!(logs_contain("the database is gone"));
    assert!(logs_contain("process=required stored=closing"));
    logs_assert(|lines| match event_lines(lines)[..] {
        [] => Ok(()),
        ref lines => Err(format!("nothing has ended: {lines:?}")),
    });
}

/// The gateway would end the request without an answer, and the client would not
/// know the address of the deletion.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn the_client_gets_the_address_before_the_gateway_gives_up() {
    let f = fixture();
    *f.asked.begin_takes.lock().unwrap() = Duration::from_secs(20);
    f.asked.say([Verdict::Silent]);
    let start = Instant::now();

    let answer = tokio::time::timeout(2 * REQUEST_LIMIT, f.delete()).await;

    let deletion = fresh(answer.expect("an answer"));
    assert_eq!(start.elapsed(), REQUEST_LIMIT, "with the time of the store");
    assert_eq!(deletion.outcome, None);
    let steps = f.asked.take_steps();
    assert_eq!(steps, all_steps(false, false)[..2], "nothing is ended");
    assert!(logs_contain("the request has reached its time limit"));
}

/// The next attempt would meet it again, so it is not a guard that is down.
#[tracing_test::traced_test]
#[tokio::test]
async fn stored_data_that_contradict_each_other_are_an_error_in_the_log() {
    let f = fixture();
    let ends = [
        DomainError::internal("the group is not being deleted"),
        DomainError::service_unavailable("the database is gone"),
    ];
    f.asked.ends.lock().unwrap().extend(ends.map(Err));

    for _ in 0..2 {
        assert_eq!(fresh(f.delete().await).outcome, None);
    }

    logs_assert(|lines| {
        for (level, text) in [
            ("ERROR", "the group is not being deleted"),
            ("WARN", "the database is gone"),
        ] {
            let logged = |line: &&str| line.contains(level) && line.contains(text);
            if lines.iter().copied().filter(logged).count() != 1 {
                return Err(format!("not one {level} with `{text}`: {lines:?}"));
            }
        }
        Ok(())
    });
}

#[tokio::test]
async fn a_deletion_that_is_over_needs_no_question() {
    for (outcome, blocked) in [(Deleted, false), (Blocked, true)] {
        let f = fixture();
        let deletion = f.asked.store();
        f.asked.end_elsewhere(deletion.operation_id, outcome);

        let attempt = f.service.finish(&deletion, None).await;

        let expected = Attempt::Ended {
            outcome,
            by_this_attempt: false,
        };
        assert_eq!(attempt.expect("an outcome"), expected);
        let steps = f.asked.take_steps();
        assert_eq!(steps, [Step::End(deletion.group_id, blocked, false)]);
    }
}

#[tokio::test]
async fn a_repeated_request_and_a_running_deletion_start_no_check() {
    let f = fixture();
    let running = deletion_of(GROUP);
    let answer = accepted(&running);
    f.asked.begun.lock().unwrap().extend([
        Ok(Written::Replayed(answer.clone())),
        Ok(Written::Fresh(Begun::Running(running.clone()))),
    ]);

    let replayed = f.delete_with(Some("k")).await.expect("replay");
    let second = fresh(f.delete().await);

    assert_eq!(replayed, Written::Replayed(answer));
    assert_eq!(second, running);
    assert_eq!(f.asked.take_steps(), [Step::Begin, Step::Begin]);
}

#[tokio::test]
async fn a_deletion_that_is_not_there_is_not_found() {
    let f = fixture();
    let unknown = Uuid::new_v4();

    let err = f.service.get(&ctx(), TENANT, unknown).await;

    let Err(DomainError::UserGroupNotFound { resource, .. }) = &err else {
        panic!("expected UserGroupNotFound, got {err:?}");
    };
    assert_eq!(resource, &unknown.to_string());
}

// ---- Audit -----------------------------------------------------------------

/// The line of a deletion that has started comes from the outbox.
#[tracing_test::traced_test]
#[tokio::test]
async fn only_a_deletion_that_does_not_start_leaves_a_line_here() {
    let f = fixture();
    f.delete().await.expect("deleted");
    f.asked.say([Verdict::Blocked]);
    f.delete().await.expect_err("blocked");
    f.asked.say([Verdict::NoAnswer]);
    f.delete().await.expect("pending");

    f.delete_with(Some("no key")).await.expect_err("a bad key");

    logs_assert(|lines| {
        let line = only_event_line(lines)?;
        let expected = [
            "event=\"user_group_delete\"".to_owned(),
            "outcome=\"denied\"".to_owned(),
            "reason=\"VALIDATION\"".to_owned(),
            format!("subject_id={CALLER}"),
            format!("tenant_id={TENANT}"),
            format!("group_id={GROUP}"),
        ];
        contains_all(line, expected)
    });
}
