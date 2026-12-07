use std::collections::BTreeMap;

use serde_json::json;
use uuid::Uuid;

use super::{ConsumerReport, ProducerReport, Report, write_report};
use crate::consumer::Ended;
use crate::tally::{
    IntervalSet, KeyExample, KeyOrder, LatencyStats, OrderViolations, PartitionExample, TallyReport,
};

const RUN: &str = "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c";
const T0: &str = "11111111-1111-4111-8111-111111111111";
const TOPIC1: &str = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1";
const GROUP: &str = "gts.cf.core.events.consumer_group.v1~aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const SUBSCRIPTION: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

fn set(values: &[u64]) -> IntervalSet {
    let mut set = IntervalSet::default();
    for value in values {
        set.insert(*value);
    }
    set
}

fn report() -> Report {
    Report {
        run_id: uuid(RUN),
        phase: 1,
        replica: 0,
        replicas: 2,
        producers: vec![ProducerReport {
            label: "ph1p0".to_owned(),
            topic: TOPIC1.to_owned(),
            keys: vec![uuid(T0)],
            requests: 6,
            sent_events: 6,
            acked: set(&[1, 2, 3, 5]),
            unknown: set(&[4]),
            errors: BTreeMap::from([("RateLimited".to_owned(), 1), ("Transport".to_owned(), 1)]),
            late_sends: 2,
            max_lag_ns: 1500,
            first_send_unix_ns: Some(2000),
            last_ack_unix_ns: Some(2900),
        }],
        consumers: vec![ConsumerReport {
            group: 0,
            group_id: Some(GROUP.to_owned()),
            subscription_id: Some(SUBSCRIPTION.to_owned()),
            assigned: vec![(TOPIC1.to_owned(), 0), (TOPIC1.to_owned(), 1)],
            tally: TallyReport {
                events: 6,
                foreign: 1,
                duplicates: 1,
                received: BTreeMap::from([("ph1p0".to_owned(), set(&[1, 2, 3, 5]))]),
                partition_order: OrderViolations {
                    violations: 1,
                    examples: vec![PartitionExample {
                        topic: TOPIC1.to_owned(),
                        partition: 1,
                        previous: 9,
                        sequence: 8,
                    }],
                },
                key_order: KeyOrder::Checked(OrderViolations {
                    violations: 1,
                    examples: vec![KeyExample {
                        producer: "ph1p0".to_owned(),
                        key: uuid(T0),
                        previous: 3,
                        seq: 2,
                    }],
                }),
                e2e_ns: LatencyStats {
                    count: 4,
                    min: 100,
                    max: 400,
                    sum: 1000,
                },
                first_event_unix_ns: Some(2100),
                last_event_unix_ns: Some(2950),
            },
            drained: true,
            ended: Ended::Quiet,
            leave_error: None,
        }],
    }
}

#[test]
fn a_report_serializes_to_the_documented_json() {
    let expected = json!({
        "run_id": RUN, "phase": 1, "replica": 0, "replicas": 2,
        "producers": [{
            "label": "ph1p0", "topic": TOPIC1, "keys": [T0],
            "requests": 6, "sent_events": 6, "acked": [[1, 3], [5, 5]], "unknown": [[4, 4]],
            "errors": {"RateLimited": 1, "Transport": 1},
            "late_sends": 2, "max_lag_ns": 1500,
            "first_send_unix_ns": 2000, "last_ack_unix_ns": 2900
        }],
        "consumers": [{
            "group": 0, "group_id": GROUP, "subscription_id": SUBSCRIPTION,
            "assigned": [[TOPIC1, 0], [TOPIC1, 1]],
            "events": 6, "foreign": 1, "duplicates": 1,
            "received": {"ph1p0": [[1, 3], [5, 5]]},
            "partition_order": {"violations": 1, "examples": [
                {"topic": TOPIC1, "partition": 1, "previous": 9, "sequence": 8}]},
            "key_order": {"violations": 1, "examples": [
                {"producer": "ph1p0", "key": T0, "previous": 3, "seq": 2}]},
            "e2e_ns": {"count": 4, "min": 100, "max": 400, "sum": 1000},
            "drained": true, "ended": "quiet", "leave_error": null,
            "first_event_unix_ns": 2100, "last_event_unix_ns": 2950
        }]
    });
    let path = std::env::temp_dir().join(format!("eb-perf-loadgen-report-{}.json", Uuid::new_v4()));

    let serialized = serde_json::to_value(report()).unwrap();
    write_report(&path, &report()).unwrap();
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    std::fs::remove_file(&path).unwrap();

    assert_eq!(serialized, expected);
    assert_eq!(written, expected);
}
