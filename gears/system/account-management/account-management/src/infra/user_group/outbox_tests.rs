#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::{Value, json};
use toolkit_db::outbox::{LeasedMessageHandler, MessageResult, OutboxMessage};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{AUDIT_PARTITIONS, AuditHandler, migrations, partition};
use crate::domain::user_group::audit::{AuditLine, GroupAuditEvent, Operation};
use crate::test_support::event_lines::{contains_all, event_lines, only_event_line};

const CALLER: Uuid = Uuid::from_u128(0xCAFE);
const HOME: Uuid = Uuid::from_u128(0x40);
const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);

fn payload() -> Value {
    let ctx = SecurityContext::builder()
        .subject_id(CALLER)
        .subject_type("user")
        .subject_tenant_id(HOME)
        .build()
        .expect("ctx");
    let event = GroupAuditEvent::new(&ctx, Operation::CreateGroup, TENANT, Some(GROUP));
    serde_json::to_value(AuditLine::from(event)).expect("JSON")
}

async fn deliver(payload: &Value) -> MessageResult {
    let message = OutboxMessage {
        partition_id: 7,
        seq: 11,
        payload: serde_json::to_vec(payload).expect("bytes"),
        payload_type: "application/json".to_owned(),
        created_at: std::time::SystemTime::UNIX_EPOCH.into(),
        attempts: 0,
    };
    LeasedMessageHandler::handle(&AuditHandler, &message).await
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_delivered_event_becomes_one_line_with_the_actor_apart_from_the_tenant() {
    let event = payload();
    let event_id = event["event_id"].as_str().expect("id").to_owned();

    assert_eq!(deliver(&event).await, MessageResult::Ok);

    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [
                " INFO ".to_owned(),
                "event=\"user_group_create\"".to_owned(),
                format!("event_id={event_id}"),
                "outcome=\"ok\"".to_owned(),
                format!("subject_id={CALLER}"),
                "subject_type=\"user\"".to_owned(),
                format!("subject_tenant_id={HOME}"),
                format!(" tenant_id={TENANT}"),
                format!("group_id={GROUP}"),
            ],
        )
    });
}

/// A change that AM makes on its own, without a request, has no actor. Both
/// ways to store that are read.
#[tracing_test::traced_test]
#[tokio::test]
async fn an_event_without_an_actor_is_written_as_one_of_the_system() {
    let mut null = payload();
    null["actor"] = Value::Null;
    let mut missing = payload();
    missing
        .as_object_mut()
        .expect("an object")
        .remove("actor")
        .expect("an actor");

    for event in [&null, &missing] {
        assert_eq!(deliver(event).await, MessageResult::Ok);
    }

    logs_assert(|lines| {
        let lines = event_lines(lines);
        let system = |line: &&&str| line.contains("actor=\"system\"") && !line.contains("subject_");
        match lines.iter().filter(system).count() {
            2 if lines.len() == 2 => Ok(()),
            _ => Err(format!("expected two lines of the system, got {lines:?}")),
        }
    });
}

/// During an update of AM two versions share the queue.
#[tracing_test::traced_test]
#[tokio::test]
async fn an_event_of_a_newer_version_is_written_too() {
    let mut event = payload();
    event["operation"] = json!("user_group_merge");
    event["new_field"] = json!(1);

    assert_eq!(deliver(&event).await, MessageResult::Ok);

    assert!(logs_contain("event=\"user_group_merge\""));
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_message_that_cannot_be_read_becomes_a_reported_dead_letter() {
    let result = deliver(&json!({ "operation": "Night shift" })).await;

    assert!(matches!(result, MessageResult::Reject(_)), "{result:?}");
    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [" ERROR ", "partition_id=7", "seq=11"],
        )
    });
    assert!(!logs_contain("Night shift"));
}

#[test]
fn a_tenant_keeps_its_partition() {
    for tenant in [Uuid::nil(), TENANT, Uuid::from_u128(u128::MAX)] {
        assert!(partition(tenant) < u32::from(AUDIT_PARTITIONS));
        assert_eq!(partition(tenant), partition(tenant));
    }
    let used: std::collections::BTreeSet<_> =
        (0..64).map(|n| partition(Uuid::from_u128(n))).collect();
    assert_eq!(used.len(), usize::from(AUDIT_PARTITIONS));
}

/// An invalid prefix would leave the list empty.
#[test]
fn the_table_prefix_is_valid() {
    let names: Vec<_> = migrations().iter().map(|m| m.name().to_owned()).collect();
    assert_eq!(names.len(), 2);
    for name in names {
        assert!(name.contains("am_user_groups_outbox"), "{name}");
    }
}
