//! `Batcher`: when a batch closes, and what a closed batch carries.

use std::time::Duration;

use event_broker_sdk::{EventV1, GtsInstanceId, GtsTypeId};
use serde_json::json;
use toolkit_gts::gts_id;

use super::{Batcher, NumberedEvent};
use crate::produce::type_directory::BatchKey;

/// The event type id the events in these tests carry.
const TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");
/// A second event type id, for the two-types-of-one-topic test.
const TYPE_2: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.settled.v1~");
/// The subject type id the events in these tests carry.
const SUBJECT_TYPE: &str = gts_id!("gts.example.finance.report.subject.v1~");
/// The topic the first batch key names.
const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~example.finance.reports.topic.v1");
/// A second topic, whose key differs from [`TOPIC`]'s.
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~example.finance.audit.topic.v1");
/// The tenant the events in these tests carry.
const TENANT: &str = "11111111-1111-1111-1111-111111111111";

/// The UUID `text` names.
fn uuid(text: &str) -> uuid::Uuid {
    let Ok(uuid) = uuid::Uuid::try_parse(text) else {
        panic!("{text} is not a UUID");
    };
    uuid
}

/// An event of type `type_text` with the fixed subject members and `data`.
fn event_of_type(type_text: &str, data: serde_json::Value) -> EventV1 {
    match EventV1::builder_for(
        GtsTypeId::try_new(type_text)
            .unwrap_or_else(|_| panic!("{type_text} is not a GTS type id")),
        data,
    )
    .subject_tenant(uuid(TENANT))
    .subject("r-1")
    .subject_type_of(
        GtsTypeId::try_new(SUBJECT_TYPE)
            .unwrap_or_else(|_| panic!("{SUBJECT_TYPE} is not a GTS type id")),
    )
    .build()
    {
        Ok(event) => event,
        Err(error) => panic!("the fixed test event does not build: {error}"),
    }
}

/// An event of the first type with the fixed small data.
fn event() -> EventV1 {
    event_of_type(TYPE, json!({"amount": 12}))
}

/// The event at pipe line `line`.
fn numbered(line: u64, event: EventV1) -> NumberedEvent {
    NumberedEvent { line, event }
}

/// The batch key of `text`.
fn key(text: &str) -> BatchKey {
    BatchKey::Topic(
        GtsInstanceId::try_new(text).unwrap_or_else(|_| panic!("{text} is not a GTS instance id")),
    )
}

#[test]
fn a_key_change_closes_the_open_batch() {
    let mut batcher = Batcher::new();
    assert!(batcher.push(key(TOPIC), numbered(1, event())).is_none());
    assert!(batcher.push(key(TOPIC), numbered(2, event())).is_none());

    let Some(batch) = batcher.push(key(OTHER_TOPIC), numbered(3, event())) else {
        panic!("the key change did not close the open batch");
    };
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 2);
    let [first, second] = batch.events() else {
        panic!(
            "the closed batch held {:?} events, not 2",
            batch.events().len()
        );
    };
    assert_eq!(
        first.event_type(),
        &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
    );
    assert_eq!(
        second.event_type(),
        &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
    );

    // The third event opened the next batch.
    let Some(batch) = batcher.flush() else {
        panic!("the event after the key change was not kept open");
    };
    assert_eq!(batch.first_line(), 3);
    assert_eq!(batch.last_line(), 3);
    assert_eq!(batch.events().len(), 1);
}

#[test]
fn two_types_of_one_topic_share_a_batch() {
    let mut batcher = Batcher::new();
    assert!(
        batcher
            .push(
                key(TOPIC),
                numbered(1, event_of_type(TYPE, json!({"n": 1})))
            )
            .is_none()
    );
    assert!(
        batcher
            .push(
                key(TOPIC),
                numbered(2, event_of_type(TYPE_2, json!({"n": 2})))
            )
            .is_none()
    );

    let Some(batch) = batcher.push(key(OTHER_TOPIC), numbered(3, event())) else {
        panic!("two types of one topic did not share a batch");
    };
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 2);
    let [first, second] = batch.events() else {
        panic!(
            "the closed batch held {:?} events, not 2",
            batch.events().len()
        );
    };
    assert_eq!(
        first.event_type(),
        &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
    );
    assert_eq!(
        second.event_type(),
        &GtsTypeId::try_new(TYPE_2).unwrap_or_else(|_| panic!("{TYPE_2} is not a GTS type id"))
    );
}

#[test]
fn an_unresolved_key_cuts_like_a_topic_change() {
    let mut batcher = Batcher::new();
    assert!(batcher.push(key(TOPIC), numbered(1, event())).is_none());

    let Some(batch) = batcher.push(
        BatchKey::Unresolved(
            GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        ),
        numbered(2, event()),
    ) else {
        panic!("the unresolved key did not close the open batch");
    };
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 1);

    let Some(batch) = batcher.push(key(TOPIC), numbered(3, event())) else {
        panic!("the topic key did not close the unresolved event's batch");
    };
    assert_eq!(batch.first_line(), 2);
    assert_eq!(batch.last_line(), 2);

    // The third event opened the third batch.
    let Some(batch) = batcher.flush() else {
        panic!("the event after the unresolved key was not kept open");
    };
    assert_eq!(batch.first_line(), 3);
    assert_eq!(batch.last_line(), 3);
}

#[test]
fn the_101st_event_opens_a_new_batch() {
    let mut batcher = Batcher::new();
    for line in 1..=100u64 {
        assert!(
            batcher.push(key(TOPIC), numbered(line, event())).is_none(),
            "the {line}th event closed a batch"
        );
    }

    let Some(batch) = batcher.push(key(TOPIC), numbered(101, event())) else {
        panic!("the 101st event did not close the full batch");
    };
    assert_eq!(batch.events().len(), 100);
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 100);

    let Some(batch) = batcher.flush() else {
        panic!("the 101st event was not kept open");
    };
    assert_eq!(batch.events().len(), 1);
    assert_eq!(batch.first_line(), 101);
}

#[test]
fn a_batch_closes_before_one_mib_encoded() {
    let mut batcher = Batcher::new();
    // 17 of these events stay under the 1 MiB cap; the 18th would pass it.
    let len = event_of_type(TYPE, json!("a".repeat(61_000)))
        .encoded_len()
        .unwrap_or(0);
    assert!(17 * len < Batcher::MAX_BATCH_ENCODED_BYTES);
    assert!(18 * len > Batcher::MAX_BATCH_ENCODED_BYTES);

    for line in 1..=17u64 {
        assert!(
            batcher
                .push(
                    key(TOPIC),
                    numbered(line, event_of_type(TYPE, json!("a".repeat(61_000))))
                )
                .is_none(),
            "the {line}th big event closed a batch"
        );
    }

    let Some(batch) = batcher.push(
        key(TOPIC),
        numbered(18, event_of_type(TYPE, json!("a".repeat(61_000)))),
    ) else {
        panic!("the event past 1 MiB encoded did not close the batch");
    };
    assert_eq!(batch.events().len(), 17);
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 17);
}

// The deadline itself is asserted by instant arithmetic, not by a wall-clock
// window: the 10 ms gap between the pushes sits strictly inside
// [LINGER, LINGER + gap) for a first-event anchor and outside it for a
// second-event one, so no assertion reads the clock's exact speed.
#[tokio::test]
async fn a_batch_goes_out_at_linger_from_its_first_event() {
    let mut batcher = Batcher::new();
    let opened_at = tokio::time::Instant::now();
    assert!(batcher.push(key(TOPIC), numbered(1, event())).is_none());
    tokio::time::sleep(Duration::from_millis(10)).await;
    let second_at = tokio::time::Instant::now();
    assert!(batcher.push(key(TOPIC), numbered(2, event())).is_none());

    // The deadline is the first event's arrival plus LINGER, not the second's.
    let Some(deadline) = batcher.deadline() else {
        panic!("an open batch has no deadline");
    };
    assert!(deadline >= opened_at + Batcher::LINGER);
    assert!(deadline < second_at + Batcher::LINGER);

    let Some(batch) = batcher.flush() else {
        panic!("the lingered batch did not flush");
    };
    assert_eq!(batch.events().len(), 2);
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 2);
    assert_eq!(batcher.deadline(), None);

    // A push after the flush opens a new batch: its deadline moves with the
    // new first event, so a steady stream cannot hold one batch open.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let reopened_at = tokio::time::Instant::now();
    assert!(batcher.push(key(TOPIC), numbered(3, event())).is_none());
    let Some(reopened) = batcher.deadline() else {
        panic!("the reopened batch has no deadline");
    };
    assert!(reopened >= reopened_at + Batcher::LINGER);
    assert_ne!(reopened, deadline);
}

#[test]
fn flush_returns_the_open_batch_and_empties_it() {
    let mut batcher = Batcher::new();
    assert!(batcher.push(key(TOPIC), numbered(1, event())).is_none());
    assert!(batcher.push(key(TOPIC), numbered(2, event())).is_none());

    let Some(batch) = batcher.flush() else {
        panic!("the open batch did not flush");
    };
    assert_eq!(batch.events().len(), 2);
    assert_eq!(batch.first_line(), 1);
    assert_eq!(batch.last_line(), 2);

    // The batcher is empty after the flush.
    assert_eq!(batcher.deadline(), None);
    assert!(batcher.flush().is_none());
}

#[test]
fn an_empty_batch_has_no_deadline() {
    assert_eq!(Batcher::new().deadline(), None);
    let mut batcher = Batcher::new();
    assert!(batcher.push(key(TOPIC), numbered(1, event())).is_none());
    assert_ne!(batcher.deadline(), None);
}
