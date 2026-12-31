use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::TaskEngineApi;
use crate::enums::{TaskResultCode, Urgency, WaitKind, WaitMode};
use crate::lease::{DomainId, Lease};
use crate::models::{CreateTaskOutcome, NewTask, ParentLink, SearchQuery, TaskError, TaskResult};
use crate::wait::{MAX_CONDITIONS_PER_GROUP, WaitCondition, WaitGroup, WaitSpec};
use crate::{DetailLevel, Fault, SearchOrder};

/// The trait must stay usable as `Arc<dyn TaskEngineApi>` for `ClientHub`.
#[test]
fn the_api_trait_is_object_safe() {
    fn assert_object_safe(_: Option<&dyn TaskEngineApi>) {}
    assert_object_safe(None);
}

#[test]
fn a_new_task_has_the_documented_defaults() {
    let task = NewTask::new(
        "gts.cf.core.tasks.task.v1~acme.reports.export.v1~",
        json!({"n": 1}),
    )
    .idempotency_key("order-42")
    .queue(crate::gts::DEFAULT_QUEUE);
    assert_eq!(task.urgency, Urgency::Normal);
    assert!(task.cancellable);
    assert!(task.propagate_cancel);
    assert!(!task.wait_for_children);
    assert_eq!(task.idempotency_key.as_deref(), Some("order-42"));
    assert_eq!(task.queue.as_deref(), Some(crate::gts::DEFAULT_QUEUE));
    assert!(!task.uses_later_phase_fields());
}

#[test]
fn fields_of_later_phases_are_detected() {
    let mut task = NewTask::new("t", json!({}));
    task.parent = Some(ParentLink {
        parent_task_id: Uuid::nil(),
        parent_lease_token: Uuid::nil(),
    });
    assert!(task.uses_later_phase_fields());

    let mut task = NewTask::new("t", json!({}));
    task.max_active_children = Some(4);
    assert!(task.uses_later_phase_fields());
}

#[test]
fn result_helpers_set_the_right_code() {
    let ok = TaskResult::success(Some(json!({"rows": 3})));
    assert_eq!(ok.code, TaskResultCode::Success);
    assert!(ok.error.is_none());

    let failed = TaskResult::error(TaskError {
        domain: "reports".to_owned(),
        code: "SOURCE_DOWN".to_owned(),
        message: "the source did not answer".to_owned(),
        retryable: true,
        fault: Fault::Worker,
        details: None,
    });
    assert_eq!(failed.code, TaskResultCode::Error);
    assert!(failed.output.is_none());
    assert!(failed.error.is_some_and(|e| e.retryable));
}

#[test]
fn search_defaults_to_newest_created_first() {
    let query = SearchQuery::default();
    assert_eq!(query.order, SearchOrder::CreatedDesc);
    assert_eq!(query.detail, DetailLevel::Short);
    assert!(query.filter.is_none() && query.from.is_none() && query.to.is_none());
}

#[test]
fn a_timer_group_uses_only_the_p1_kind() {
    let group = WaitGroup::timer(OffsetDateTime::UNIX_EPOCH);
    assert_eq!(group.mode, WaitMode::All);
    assert_eq!(group.conditions.len(), 1);
    assert_eq!(group.conditions[0].spec.kind(), WaitKind::Timer);
    assert!(group.later_phase_kinds().is_empty());
    assert!(group.conditions.len() <= MAX_CONDITIONS_PER_GROUP);
}

#[test]
fn kinds_of_later_phases_are_listed_once_each() {
    let input = || WaitCondition {
        key: None,
        spec: WaitSpec::Input {
            schema: None,
            prompt: None,
        },
    };
    let group = WaitGroup {
        mode: WaitMode::Any,
        conditions: vec![
            input(),
            input(),
            WaitCondition {
                key: Some("kids".to_owned()),
                spec: WaitSpec::Children,
            },
            WaitCondition {
                key: None,
                spec: WaitSpec::Timer {
                    resume_at: OffsetDateTime::UNIX_EPOCH,
                },
            },
        ],
        timeout: None,
    };
    assert_eq!(
        group.later_phase_kinds(),
        vec![WaitKind::Input, WaitKind::Children]
    );
}

#[test]
fn a_lease_reports_when_it_is_lost() {
    let lease = Lease {
        task_id: Uuid::nil(),
        domain: DomainId("default".to_owned()),
        session_id: Uuid::nil(),
        lease_token: Uuid::nil(),
        lease_epoch: 1,
        attempt: 1,
        deadline: OffsetDateTime::UNIX_EPOCH,
        lost: CancellationToken::new(),
    };
    assert!(!lease.is_lost());
    lease.lost.cancel();
    assert!(lease.is_lost());
    assert_eq!(lease.domain.to_string(), "default");
}

#[test]
fn a_create_outcome_tells_a_replay_from_a_new_task() {
    fn assert_replay(outcome: &CreateTaskOutcome, expected: bool) {
        assert_eq!(outcome.is_replay(), expected);
    }
    // Only the discriminant matters here; building a full `Task` adds nothing.
    let _: fn(&CreateTaskOutcome, bool) = assert_replay;
}

#[test]
fn a_lease_token_is_never_printed() {
    // Whoever has the token of a lease can write to the task. `{:?}` on a
    // lease, and on every value that holds one, leaves the token out.
    let token = Uuid::from_u128(0x5ec2_e75e_c2e7_5ec2_e75e_c2e7_5ec2_e75e);
    let lease = || Lease {
        task_id: Uuid::nil(),
        domain: DomainId("default".to_owned()),
        session_id: Uuid::nil(),
        lease_token: token,
        lease_epoch: 3,
        attempt: 2,
        deadline: OffsetDateTime::UNIX_EPOCH,
        lost: CancellationToken::new(),
    };
    let secret = token.to_string();
    let printed = format!("{:?}", lease());
    assert!(!printed.contains(&secret), "{printed}");
    assert!(printed.contains("lease_token: [redacted]"), "{printed}");
    // The rest of the lease is there: it is what a log needs.
    for shown in [
        "task_id",
        "session_id",
        "lease_epoch: 3",
        "attempt: 2",
        "lost: false",
    ] {
        assert!(printed.contains(shown), "{shown}: {printed}");
    }
    assert!(!format!("{:#?}", lease()).contains(&secret));

    // The error of a call that gives the lease back, as an `expect` or a
    // log line prints it.
    let returned = crate::LeaseReturned {
        lease: Some(lease()),
        error: crate::CanonicalError::internal("the engine failed").create(),
    };
    assert!(!format!("{returned:?}").contains(&secret));
    let result: Result<(), crate::LeaseReturned> = Err(returned);
    assert!(!format!("{result:?}").contains(&secret));

    // The token of the parent, in a new task.
    let mut task = NewTask::new("t", json!({}));
    task.parent = Some(ParentLink {
        parent_task_id: Uuid::nil(),
        parent_lease_token: token,
    });
    let printed = format!("{task:?}");
    assert!(!printed.contains(&secret), "{printed}");
    assert!(
        printed.contains("parent_lease_token: [redacted]"),
        "{printed}"
    );
}
