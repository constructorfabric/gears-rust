use std::collections::HashSet;

use crate::error::{QueueResource, Reason, TaskResource};
use crate::gts;

#[test]
fn reason_codes_are_unique_and_round_trip() {
    let mut seen = HashSet::new();
    for reason in Reason::ALL {
        assert!(seen.insert(reason.as_str()), "{reason} is repeated");
        assert_eq!(Reason::parse(reason.as_str()), Some(*reason));
        assert!(
            reason
                .as_str()
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_'),
            "{reason} must be upper snake case"
        );
    }
    assert_eq!(Reason::parse("A_REASON_FROM_THE_FUTURE"), None);
}

#[test]
fn only_lease_lost_and_claim_revoked_end_the_lease() {
    let ending: Vec<Reason> = Reason::ALL
        .iter()
        .copied()
        .filter(|r| r.ends_lease())
        .collect();
    assert_eq!(ending, vec![Reason::LeaseLost, Reason::ClaimRevoked]);
    // A generic retry layer may retry this one, and must not retry the two above.
    assert!(!Reason::ConcurrentModification.ends_lease());
}

#[test]
fn the_reason_is_read_from_each_error_category() {
    let aborted = TaskResource::aborted("the lease token is stale")
        .with_reason(Reason::LeaseLost.as_str())
        .create();
    assert_eq!(Reason::of(&aborted), Some(Reason::LeaseLost));
    assert_eq!(aborted.status_code(), 409);

    let denied = TaskResource::permission_denied()
        .with_reason(Reason::ClaimRevoked.as_str())
        .create();
    assert_eq!(Reason::of(&denied), Some(Reason::ClaimRevoked));
    assert_eq!(denied.status_code(), 403);

    let precondition = TaskResource::failed_precondition()
        .with_precondition_violation(
            "task",
            "creator checks expired",
            Reason::AuthorityExpired.as_str(),
        )
        .create();
    assert_eq!(Reason::of(&precondition), Some(Reason::AuthorityExpired));
    assert_eq!(precondition.status_code(), 400);

    let exhausted = QueueResource::resource_exhausted("the queue is full")
        .with_quota_violation(
            Reason::QueueDepthLimit.as_str(),
            "queue depth limit reached",
        )
        .create();
    assert_eq!(Reason::of(&exhausted), Some(Reason::QueueDepthLimit));
    assert_eq!(exhausted.status_code(), 429);

    let invalid = TaskResource::invalid_argument()
        .with_field_violation(
            "parent_task_id",
            "parent and child tasks are not available yet",
            Reason::FeatureNotAvailable.as_str(),
        )
        .create();
    assert_eq!(Reason::of(&invalid), Some(Reason::FeatureNotAvailable));
    assert_eq!(invalid.status_code(), 400);

    let other = TaskResource::aborted("something else")
        .with_reason("SOMETHING_ELSE")
        .create();
    assert_eq!(Reason::of(&other), None);
}

#[test]
fn errors_name_the_task_and_queue_resource_types() {
    let task = TaskResource::not_found("no such task")
        .with_resource("0190a0c0-0000-7000-8000-000000000001")
        .create();
    assert_eq!(task.resource_type(), Some(gts::TASK_TYPE));
    assert_eq!(task.status_code(), 404);
    assert_eq!(Reason::of(&task), None);

    let queue = QueueResource::not_found("no such queue")
        .with_resource("q")
        .create();
    assert_eq!(queue.resource_type(), Some(gts::QUEUE_TYPE));
}
