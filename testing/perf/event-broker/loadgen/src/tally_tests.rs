use std::collections::HashMap;

use chrono::{DateTime, Utc};
use event_broker_sdk::{EventV1, GtsInstanceId, GtsTypeId, Sequence, StoredPosition};
use serde_json::json;
use uuid::Uuid;

use super::{ConsumerTally, IntervalSet, ProducerLabel, SubjectTally, TallyScope};
use crate::phase::PartitionKey;

const RUN: &str = "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c";
const OTHER_RUN: &str = "0a0b0c0d-0000-4000-8000-000000000001";
const T0: &str = "11111111-1111-4111-8111-111111111111";
const T1: &str = "22222222-2222-4222-8222-222222222222";
const TOPIC1: &str = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1";
const TOPIC2: &str = "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1";
const FLAT1: &str = "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~";
const FLAT2: &str = "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~";
const UNMAPPED: &str = "gts.cf.core.events.event.v1~cf.perf.t0009.flat.v1~";
const SUBJECT_TYPE: &str = "gts.cf.perf.identity.user.v1~";

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
}

fn scope(partition_key: PartitionKey) -> TallyScope {
    TallyScope {
        run_id: uuid(RUN),
        phase_index: 1,
        topic_of_type: HashMap::from([
            (
                GtsTypeId::new(FLAT1),
                GtsInstanceId::try_new(TOPIC1).unwrap(),
            ),
            (
                GtsTypeId::new(FLAT2),
                GtsInstanceId::try_new(TOPIC2).unwrap(),
            ),
        ]),
        partition_key,
    }
}

/// One delivered event with a broker-stamped position; only the fields the
/// tally reads vary.
fn event(type_id: &str, tenant: &str, subject: &str, partition: u32, sequence: i64) -> EventV1 {
    EventV1::builder_for(GtsTypeId::new(type_id), serde_json::Value::Null)
        .id(uuid("99999999-9999-4999-8999-999999999999"))
        .subject_tenant(uuid(tenant))
        .source("eb-perf-loadgen")
        .subject(subject.to_owned())
        .subject_type_of(GtsTypeId::new(SUBJECT_TYPE))
        .occurred_at(at("2026-11-05T12:00:00Z"))
        .build()
        .unwrap()
        .stamp_position(StoredPosition {
            partition,
            sequence: Sequence::assigned(sequence),
            sequence_time: at("2026-11-05T12:00:01Z"),
        })
}

fn subject(label: &str, seq: u64, sent_at_ns: u64) -> String {
    format!("{RUN}:{label}:{seq}:{sent_at_ns}")
}

#[test]
fn inserting_out_of_order_values_merges_adjacent_ranges() {
    let mut set = IntervalSet::default();

    let inserted: Vec<bool> = [3, 1, 2, 7, 5, 6].map(|v| set.insert(v)).to_vec();

    assert_eq!(inserted, vec![true, true, true, true, true, true]);
    assert_eq!(set.ranges(), vec![[1, 3], [5, 7]]);
}

#[test]
fn inserting_a_present_value_reports_a_duplicate() {
    let mut set = IntervalSet::default();

    let first = set.insert(4);
    let second = set.insert(4);

    assert!(first);
    assert!(!second);
    assert_eq!(set.ranges(), vec![[4, 4]]);
}

#[test]
fn a_subject_round_trips_through_format_and_parse() {
    let tally = SubjectTally {
        run_id: uuid(RUN),
        label: ProducerLabel::new("ph1p3").unwrap(),
        seq: 42,
        sent_at_ns: 1_730_000_000_000_000_000,
    };

    let text = tally.to_string();

    assert_eq!(
        text,
        "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c:ph1p3:42:1730000000000000000"
    );
    assert_eq!(SubjectTally::parse(&text), Some(tally));
}

#[test]
fn a_subject_with_a_fifth_part_does_not_parse() {
    assert_eq!(
        SubjectTally::parse(&format!("{RUN}:ph1p3:42:1730000000000000000:extra")),
        None
    );
}

#[test]
fn a_producer_label_may_hold_letters_digits_and_hyphens() {
    assert_eq!(
        ProducerLabel::new("Run-7-ph1p3").unwrap().as_str(),
        "Run-7-ph1p3"
    );
}

#[test]
fn the_longest_subject_is_143_characters() {
    let tally = SubjectTally {
        run_id: uuid(RUN),
        label: ProducerLabel::new("a".repeat(64)).unwrap(),
        seq: u64::MAX,
        sent_at_ns: u64::MAX,
    };

    let text = tally.to_string();

    assert_eq!(text.len(), 143);
    assert!(text.chars().all(|c| c.is_ascii_graphic()));
}

#[test]
fn a_producer_label_outside_the_grammar_is_refused() {
    let refusals: Vec<String> = [String::new(), "a".repeat(65), "ph0_p1".to_owned()]
        .into_iter()
        .map(|label| ProducerLabel::new(label).unwrap_err().to_string())
        .collect();

    assert_eq!(
        refusals,
        vec![
            "producer label '' must match [A-Za-z0-9-]{1,64}".to_owned(),
            format!(
                "producer label '{}' must match [A-Za-z0-9-]{{1,64}}",
                "a".repeat(65)
            ),
            "producer label 'ph0_p1' must match [A-Za-z0-9-]{1,64}".to_owned(),
        ]
    );
    assert_eq!(
        ProducerLabel::new("a".repeat(64)).unwrap().as_str(),
        "a".repeat(64)
    );
}

#[test]
fn consumer_tally_counts_foreign_events_and_duplicates() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 1_000), 0, 1), 1_750);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 1_000), 0, 2), 1_800);
    tally.observe(&event(FLAT1, T0, "not-a-subject", 0, 3), 1_900);
    tally.observe(
        &event(FLAT1, T0, &format!("{OTHER_RUN}:ph1p0:2:1000"), 0, 4),
        2_000,
    );
    tally.observe(&event(FLAT1, T0, &subject("ph2p0", 2, 1_000), 0, 5), 2_100);
    tally.observe(
        &event(UNMAPPED, T0, &subject("ph1p0", 3, 1_000), 0, 6),
        2_200,
    );
    tally.observe(&event(FLAT2, T1, &subject("ph1p3", 1, 2_000), 0, 1), 2_300);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 7,
            "foreign": 4,
            "duplicates": 1,
            "received": {"ph1p0": [[1, 1]], "ph1p3": [[1, 1]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 2, "min": 300, "max": 750, "sum": 1050},
            "first_event_unix_ns": 1750,
            "last_event_unix_ns": 2300
        })
    );
}

#[test]
fn a_sequence_that_does_not_increase_within_a_partition_is_a_violation() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 3, 10), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 3, 12), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 3, 11), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 4, 100), 3, 11), 200);
    tally.observe(&event(FLAT2, T0, &subject("ph1p0", 5, 100), 3, 5), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 6, 100), 4, 1), 200);

    let report = serde_json::to_value(tally.report()).unwrap();

    assert_eq!(
        report["partition_order"],
        json!({
            "violations": 2,
            "examples": [
                {"topic": TOPIC1, "partition": 3, "previous": 12, "sequence": 11},
                {"topic": TOPIC1, "partition": 3, "previous": 11, "sequence": 11}
            ]
        })
    );
    assert_eq!(
        report["key_order"],
        json!({"violations": 0, "examples": []})
    );
}

#[test]
fn a_seq_that_goes_backwards_for_one_key_is_a_key_order_violation() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 1), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 2), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 3), 200);
    tally.observe(&event(FLAT1, T1, &subject("ph1p0", 1, 100), 1, 1), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p1", 1, 100), 0, 4), 200);

    let report = serde_json::to_value(tally.report()).unwrap();

    assert_eq!(
        report["key_order"],
        json!({
            "violations": 1,
            "examples": [{"producer": "ph1p0", "key": T0, "previous": 3, "seq": 2}]
        })
    );
    assert_eq!(
        report["partition_order"],
        json!({"violations": 0, "examples": []})
    );
}

#[test]
fn key_order_is_skipped_for_the_id_partition_key() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::Id));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 1), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 2), 200);

    let report = serde_json::to_value(tally.report()).unwrap();

    assert_eq!(report["key_order"], json!("skipped"));
    assert_eq!(report["received"], json!({"ph1p0": [[2, 3]]}));
}

#[test]
fn violation_examples_stop_at_ten_while_the_count_goes_on() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    for (seq, sequence) in (1..=13).zip((88..=100).rev()) {
        tally.observe(
            &event(FLAT1, T0, &subject("ph1p0", seq, 100), 0, sequence),
            200,
        );
    }

    let report = serde_json::to_value(tally.report()).unwrap();

    assert_eq!(
        report["partition_order"],
        json!({
            "violations": 12,
            "examples": [
                {"topic": TOPIC1, "partition": 0, "previous": 100, "sequence": 99},
                {"topic": TOPIC1, "partition": 0, "previous": 99, "sequence": 98},
                {"topic": TOPIC1, "partition": 0, "previous": 98, "sequence": 97},
                {"topic": TOPIC1, "partition": 0, "previous": 97, "sequence": 96},
                {"topic": TOPIC1, "partition": 0, "previous": 96, "sequence": 95},
                {"topic": TOPIC1, "partition": 0, "previous": 95, "sequence": 94},
                {"topic": TOPIC1, "partition": 0, "previous": 94, "sequence": 93},
                {"topic": TOPIC1, "partition": 0, "previous": 93, "sequence": 92},
                {"topic": TOPIC1, "partition": 0, "previous": 92, "sequence": 91},
                {"topic": TOPIC1, "partition": 0, "previous": 91, "sequence": 90}
            ]
        })
    );
}

#[test]
fn end_to_end_latency_is_receive_time_minus_sent_at() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 1_000), 0, 1), 1_750);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 2_000), 0, 2), 2_300);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 3_000), 0, 3), 3_500);

    let report = serde_json::to_value(tally.report()).unwrap();

    assert_eq!(
        report["e2e_ns"],
        json!({"count": 3, "min": 300, "max": 750, "sum": 1550})
    );
}

#[test]
fn a_redelivered_event_counts_only_as_a_duplicate() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 11), 300);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 400);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 12), 500);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 4,
            "foreign": 0,
            "duplicates": 1,
            "received": {"ph1p0": [[1, 3]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 3, "min": 100, "max": 400, "sum": 700},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 500
        })
    );
}

#[test]
fn a_redelivered_event_leaves_the_order_checks_where_they_were() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 11), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 11), 200);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 4,
            "foreign": 0,
            "duplicates": 1,
            "received": {"ph1p0": [[1, 3]]},
            "partition_order": {
                "violations": 1,
                "examples": [{"topic": TOPIC1, "partition": 0, "previous": 11, "sequence": 11}]
            },
            "key_order": {
                "violations": 1,
                "examples": [{"producer": "ph1p0", "key": T0, "previous": 3, "seq": 2}]
            },
            "e2e_ns": {"count": 3, "min": 100, "max": 100, "sum": 300},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 200
        })
    );
}

#[test]
fn an_event_with_a_foreign_subject_still_counts_for_partition_order() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, "not-a-subject", 0, 9), 200);
    tally.observe(
        &event(FLAT1, T0, &format!("{OTHER_RUN}:ph1p0:2:100"), 0, 8),
        200,
    );

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 3,
            "foreign": 2,
            "duplicates": 0,
            "received": {"ph1p0": [[1, 1]]},
            "partition_order": {
                "violations": 2,
                "examples": [
                    {"topic": TOPIC1, "partition": 0, "previous": 10, "sequence": 9},
                    {"topic": TOPIC1, "partition": 0, "previous": 9, "sequence": 8}
                ]
            },
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 1, "min": 100, "max": 100, "sum": 100},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 200
        })
    );
}

#[test]
fn a_redelivered_foreign_event_is_not_a_partition_order_violation() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));
    let foreign = format!("{OTHER_RUN}:ph1p0:1:100");

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, &foreign, 0, 11), 300);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 12), 400);
    tally.observe(&event(FLAT1, T0, &foreign, 0, 11), 500);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 13), 600);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 5,
            "foreign": 2,
            "duplicates": 0,
            "received": {"ph1p0": [[1, 3]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 3, "min": 100, "max": 500, "sum": 900},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 600
        })
    );
}

#[test]
fn a_fresh_own_event_on_a_seen_broker_sequence_is_still_flagged() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));

    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 1, 100), 0, 10), 200);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 2, 100), 0, 11), 300);
    tally.observe(&event(FLAT1, T0, &subject("ph1p0", 3, 100), 0, 10), 400);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 3,
            "foreign": 0,
            "duplicates": 0,
            "received": {"ph1p0": [[1, 3]]},
            "partition_order": {
                "violations": 1,
                "examples": [{"topic": TOPIC1, "partition": 0, "previous": 11, "sequence": 10}]
            },
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 3, "min": 100, "max": 300, "sum": 600},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 400
        })
    );
}

#[test]
fn a_negative_broker_sequence_skips_the_seen_set_and_is_order_checked() {
    let mut tally = ConsumerTally::new(scope(PartitionKey::TenantId));
    let foreign = format!("{OTHER_RUN}:ph1p0:1:100");

    tally.observe(&event(FLAT1, T0, &foreign, 0, -1), 200);
    tally.observe(&event(FLAT1, T0, &foreign, 0, -1), 300);

    assert_eq!(
        serde_json::to_value(tally.report()).unwrap(),
        json!({
            "events": 2,
            "foreign": 2,
            "duplicates": 0,
            "received": {},
            "partition_order": {
                "violations": 1,
                "examples": [{"topic": TOPIC1, "partition": 0, "previous": -1, "sequence": -1}]
            },
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
            "first_event_unix_ns": 200,
            "last_event_unix_ns": 300
        })
    );
}
