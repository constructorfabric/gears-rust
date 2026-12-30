use serde_json::json;
use task_engine_sdk::TaskEventType;
use task_engine_sdk::gts::{QUEUE_TYPE, TASK_TYPE};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Suppression, published, timeout_type, timestamp};
use crate::domain::events::{Actor, EventRecord};

fn event(event_type: TaskEventType, data: serde_json::Value) -> EventRecord {
    EventRecord {
        id: Uuid::now_v7(),
        task_id: Some(Uuid::from_u128(7)),
        tenant_id: Uuid::from_u128(1),
        event_type,
        actor: Actor::Subject(Uuid::from_u128(9)),
        data,
        at: OffsetDateTime::UNIX_EPOCH,
    }
}

#[test]
fn a_created_task_is_published_with_its_type_queue_and_first_state() {
    let created = event(
        TaskEventType::TaskCreated,
        json!({"task_type": "gts.t~", "queue": "gts.q", "state": "scheduled",
               "urgency": "normal", "priority": 100, "run_after": 12}),
    );
    let form = published(&created, Some("gts.q")).expect("published");
    assert_eq!(
        form.type_id,
        "gts.cf.core.events.event.v1~cf.core.tasks.task_created.v1~"
    );
    assert_eq!(form.subject, Uuid::from_u128(7).to_string());
    assert_eq!(form.subject_type, TASK_TYPE);
    assert_eq!(
        form.data,
        json!({
            "task_id": Uuid::from_u128(7), "queue": "gts.q", "task_type": "gts.t~",
            "urgency": "normal", "priority": 100,
            "created_by": Uuid::from_u128(9).to_string(), "initial_state": "scheduled",
        })
    );
}

#[test]
fn members_the_schema_does_not_name_are_left_out() {
    let claimed = event(
        TaskEventType::TaskClaimed,
        json!({"worker_id": "w-1", "session_id": Uuid::nil(), "attempt": 2, "lease_epoch": 5}),
    );
    let form = published(&claimed, None).expect("published");
    assert_eq!(
        form.data,
        json!({
            "task_id": Uuid::from_u128(7), "actor": Uuid::from_u128(9).to_string(),
            "attempt": 2, "assignee": "w-1",
            "assignee_subject": Uuid::from_u128(9).to_string(),
        })
    );
}

#[test]
fn the_reason_of_a_queued_task_is_published_only_when_the_schema_knows_it() {
    let reason = |reason: &str| {
        let queued = event(
            TaskEventType::TaskQueued,
            json!({"reason": reason, "attempt": 1}),
        );
        published(&queued, Some("gts.q")).expect("published").data["reason"].clone()
    };
    assert_eq!(reason("released"), json!("released"));
    assert_eq!(reason("reenqueued"), json!("reenqueued"));
    assert_eq!(reason("wait_satisfied"), json!(null));
}

#[test]
fn a_timeout_is_published_by_the_name_of_its_deadline() {
    let timed_out = |deadline: &str| {
        let event = event(
            TaskEventType::TaskTimedOut,
            json!({"deadline": deadline, "attempt": 1}),
        );
        published(&event, None).map(|form| form.data)
    };
    assert_eq!(
        timed_out("execution_timeout"),
        Some(json!({
            "task_id": Uuid::from_u128(7),
            "timeout_type": "execution", "result_code": "timed_out",
        }))
    );
    // A lost worker: the lease of its session ended with its heartbeats.
    assert_eq!(
        timed_out("lease_expired"),
        Some(json!({
            "task_id": Uuid::from_u128(7),
            "timeout_type": "heartbeat", "result_code": "timed_out",
        }))
    );
    assert_eq!(
        timed_out("claim_revoked"),
        Some(json!({
            "task_id": Uuid::from_u128(7),
            "timeout_type": "claim_revoked", "result_code": "timed_out",
        }))
    );
    // A deadline the schema has no name for gives no published event. The
    // engine writes none: the timeout of a wait has its own event.
    assert_eq!(timed_out("some_other_deadline"), None);
}

/// Every name the engine writes into the `deadline` of a `taskTimedOut`
/// event. A new cause that is not added to `timeout_type` would end tasks
/// without telling the subscribers.
#[test]
fn every_cause_that_ends_a_task_as_timed_out_has_a_published_name() {
    use crate::domain::timers::LeaseEndCause;

    let lease_ends = [
        LeaseEndCause::SessionExpired,
        LeaseEndCause::AssignmentTimeout,
        LeaseEndCause::ExecutionTimeout,
    ];
    let written = lease_ends.iter().map(|cause| cause.as_str()).chain([
        "queue_timeout",
        "lifetime_timeout",
        "claim_revoked",
    ]);
    let schema: serde_json::Value = serde_json::from_str(include_str!(concat!(
        "../../../docs/schemas/types/",
        "gts.cf.core.events.event.v1~cf.core.tasks.task_timed_out.v1~.schema.json"
    )))
    .expect("the schema");
    // The values the schema allows for `timeout_type`, and nothing else
    // of the schema: `queue` is also the name of a property.
    let allowed: Vec<&str> = schema
        .pointer("/allOf/1/properties/data/properties/timeout_type/enum")
        .and_then(serde_json::Value::as_array)
        .expect("the enum of timeout_type")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(allowed.contains(&"heartbeat"), "{allowed:?}");
    for deadline in written {
        let name = timeout_type(deadline);
        assert!(name.is_some(), "`{deadline}` has no published name");
        let name = name.unwrap_or_default();
        assert!(
            allowed.contains(&name),
            "the schema of taskTimedOut does not allow `{name}`"
        );
    }
}

#[test]
fn a_queue_event_is_about_its_queue() {
    let mut held = event(
        TaskEventType::QueueHeld,
        json!({"queue_id": Uuid::nil(), "queue": "gts.q", "reason": "maintenance",
               "held_since": null}),
    );
    held.task_id = None;
    let form = published(&held, None).expect("published");
    assert_eq!(
        (form.subject.as_str(), form.subject_type),
        ("gts.q", QUEUE_TYPE)
    );
    assert_eq!(
        form.data,
        json!({"queue": "gts.q", "actor": Uuid::from_u128(9).to_string(), "reason": "maintenance"})
    );
}

#[test]
fn history_only_events_are_not_published() {
    for event_type in [TaskEventType::TaskRenamed, TaskEventType::TaskNotesUpdated] {
        assert_eq!(published(&event(event_type, json!({})), None), None);
    }
}

#[test]
fn a_time_is_published_as_rfc_3339() {
    assert_eq!(
        timestamp(OffsetDateTime::UNIX_EPOCH),
        "1970-01-01T00:00:00Z"
    );
}

fn id_of(event_type: TaskEventType) -> String {
    task_engine_sdk::gts::event_type_id(event_type).expect("a published type")
}

#[test]
fn a_suppression_names_event_types_by_their_identifier() {
    let suppression = Suppression::of(&[
        id_of(TaskEventType::TaskClaimed),
        id_of(TaskEventType::TaskStarted),
    ])
    .expect("both are published types");

    assert!(suppression.suppresses(TaskEventType::TaskClaimed));
    assert!(suppression.suppresses(TaskEventType::TaskStarted));
    assert!(!suppression.suppresses(TaskEventType::TaskCompleted));
    assert_eq!(
        suppression.type_ids(),
        [
            id_of(TaskEventType::TaskClaimed),
            id_of(TaskEventType::TaskStarted)
        ]
    );
}

#[test]
fn a_pattern_with_a_star_suppresses_every_type_it_starts() {
    let waits = "gts.cf.core.events.event.v1~cf.core.tasks.wait_*".to_owned();

    let suppression = Suppression::of(&[waits]).expect("a pattern of published types");

    assert!(suppression.suppresses(TaskEventType::WaitConditionSet));
    assert!(suppression.suppresses(TaskEventType::WaitConditionSatisfied));
    assert!(suppression.suppresses(TaskEventType::WaitTimedOut));
    assert!(!suppression.suppresses(TaskEventType::TaskWaiting));
}

#[test]
fn a_pattern_that_names_no_published_type_is_refused() {
    let typo = "gts.cf.core.events.event.v1~cf.core.tasks.task_claimd.v1~".to_owned();
    // A rename is in the history only: it has no published form.
    let unpublished = "gts.cf.core.events.event.v1~cf.core.tasks.task_renamed.v1~".to_owned();

    let refused = Suppression::of(std::slice::from_ref(&typo)).expect_err("a typing error");

    assert!(refused.contains(&typo), "{refused}");
    assert!(Suppression::of(&[unpublished]).is_err());
}

#[test]
fn nothing_is_suppressed_by_default() {
    let suppression = Suppression::of(&[]).expect("an empty list");

    assert!(suppression.is_empty());
    assert!(
        TaskEventType::ALL
            .iter()
            .all(|event_type| !suppression.suppresses(*event_type))
    );
}
