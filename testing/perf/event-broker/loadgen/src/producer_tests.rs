use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use event_broker_sdk::rest::RestBroker;
use event_broker_sdk::{EventBrokerError, EventV1, IngestOutcome, Sequence};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    OpenLoopSchedule, Pacing, ProducerCore, RequestResult, RequestStamp, Slot, open_interval_ns,
    run,
};
use crate::clock::now_unix_ns;
use crate::phase::{PhaseSpec, RateKind, RateSpec};
use crate::tokens::{AuthDocument, GrantTransport, TokenError, TokenManager};

const RUN: &str = "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c";
const T0: &str = "11111111-1111-4111-8111-111111111111";
const T1: &str = "22222222-2222-4222-8222-222222222222";
const T2: &str = "33333333-3333-4333-8333-333333333333";
const T3: &str = "44444444-4444-4444-8444-444444444444";
const TOPIC2: &str = "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1";
const FLAT2: &str = "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~";
const EMPTY2: &str = "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~";

/// Phase 1 with two topics, four producers publishing batches of two, and a
/// three-field `flat` body small enough to assert whole.
fn spec() -> PhaseSpec {
    PhaseSpec::from_json(&spec_json().to_string()).unwrap()
}

fn spec_json() -> Value {
    json!({
        "run_id": RUN,
        "phase": {"index": 1, "name": "fan-out", "scenario": "fan-out"},
        "broker_url": "http://eb-standalone-1:8080",
        "consumers_start_at_unix_ns": 1000,
        "start_at_unix_ns": 2000,
        "end_at_unix_ns": 3000,
        "drain_deadline_unix_ns": 4000,
        "quiet_period_ms": 5000,
        "request_timeout_ms": 10000,
        "partition_key": "tenant_id",
        "tenants": [T0, T1, T2, T3],
        "batch": {"max_size": 100, "max_payload_bytes": 1_048_576},
        "encoding": "text",
        "topics": [
            {"id": "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
             "event_types": [
                {"id": "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~", "shape": "empty",
                 "params": {}, "weight": 1, "body": null}]},
            {"id": TOPIC2,
             "event_types": [
                {"id": FLAT2, "shape": "flat", "params": {"fields": 3}, "weight": 2,
                 "body": {"distribution": "fixed", "bytes": 31}},
                {"id": EMPTY2, "shape": "empty", "params": {}, "weight": 1, "body": null}]}
        ],
        "producers": {"count": 4, "keys": 4, "mode": "stateless", "batch_size": 2,
                      "subject_type": "gts.cf.perf.identity.worker.v1~",
                      "rate": {"kind": "closed", "events_per_second": null, "profile": null},
                      "topics": [0, 1]},
        "consumers": null,
        "prefill": null
    })
}

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).unwrap()
}

fn rate_limited() -> EventBrokerError {
    EventBrokerError::RateLimited {
        retry_after_secs: 1,
        detail: "slow down".to_owned(),
    }
}

/// The publish-side fields of an event, for a whole-value compare (`EventV1` has
/// no `PartialEq`).
fn event_json(event: &EventV1) -> Value {
    json!({
        "id": event.id(),
        "type": event.event_type().to_string(),
        "subject_tenant": event.subject_tenant(),
        "source": event.source(),
        "subject": event.subject(),
        "subject_type": event.subject_type().to_string(),
        "occurred_at": event.occurred_at(),
        "trace_parent": event.trace_parent(),
        "data": event.data(),
        "partition": event.partition(),
        "sequence": event.sequence().map(Sequence::as_i64),
        "sequence_time": event.sequence_time(),
        "meta": event.meta().is_some(),
    })
}

#[test]
fn a_request_holds_one_event_per_seq_with_its_key_shape_and_subject() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();
    let occurred_at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-11-05T12:00:00Z")
        .unwrap()
        .to_utc();
    let mut next = 0_u128;
    let mut next_id = || {
        next += 1;
        Uuid::from_u128(next)
    };

    let events: Vec<Value> = core
        .build_request(
            &RequestStamp {
                sent_at_unix_ns: 2500,
                occurred_at,
            },
            &mut next_id,
            None,
        )
        .iter()
        .map(event_json)
        .collect();

    assert_eq!(
        events,
        vec![
            json!({
                "id": "00000000-0000-0000-0000-000000000001",
                "type": FLAT2, "subject_tenant": T1, "source": "eb-perf-loadgen",
                "subject": format!("{RUN}:ph1p1:1:2500"),
                "subject_type": "gts.cf.perf.identity.worker.v1~",
                "occurred_at": "2026-11-05T12:00:00Z", "trace_parent": null,
                "data": {"f00": "x".repeat(3), "f01": 0, "f02": 0.5},
                "partition": null, "sequence": null, "sequence_time": null, "meta": false
            }),
            json!({
                "id": "00000000-0000-0000-0000-000000000002",
                "type": EMPTY2, "subject_tenant": T2, "source": "eb-perf-loadgen",
                "subject": format!("{RUN}:ph1p1:2:2500"),
                "subject_type": "gts.cf.perf.identity.worker.v1~",
                "occurred_at": "2026-11-05T12:00:00Z", "trace_parent": null,
                "data": null,
                "partition": null, "sequence": null, "sequence_time": null, "meta": false
            }),
        ]
    );
    assert_eq!(core.topic().to_string(), TOPIC2);
}

#[test]
fn an_accepted_request_adds_its_seqs_to_acked() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();

    core.record_send(2100);
    core.record(RequestResult::Completed(Ok(IngestOutcome::Accepted)), 2200);
    core.record_send(2300);
    core.record(RequestResult::Completed(Ok(IngestOutcome::Duplicate)), 2400);

    assert_eq!(core.pending_seqs(), 5..=6);
    assert_eq!(
        serde_json::to_value(core.report()).unwrap(),
        json!({
            "label": "ph1p1", "topic": TOPIC2, "keys": [T1, T2, T3, T0],
            "requests": 2, "sent_events": 4, "acked": [[1, 4]], "unknown": [], "errors": {},
            "late_sends": 0, "max_lag_ns": 0,
            "first_send_unix_ns": 2100, "last_ack_unix_ns": 2400
        })
    );
}

#[test]
fn a_rejected_request_reuses_its_seqs() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();

    core.record_send(2100);
    core.record(RequestResult::Completed(Err(rate_limited())), 2200);
    let after_rejection = core.pending_seqs();
    core.record_send(2300);
    core.record(RequestResult::Completed(Ok(IngestOutcome::Accepted)), 2400);

    assert_eq!(after_rejection, 1..=2);
    assert_eq!(
        serde_json::to_value(core.report()).unwrap(),
        json!({
            "label": "ph1p1", "topic": TOPIC2, "keys": [T1, T2, T3, T0],
            "requests": 2, "sent_events": 4, "acked": [[1, 2]], "unknown": [],
            "errors": {"RateLimited": 1},
            "late_sends": 0, "max_lag_ns": 0,
            "first_send_unix_ns": 2100, "last_ack_unix_ns": 2400
        })
    );
}

#[test]
fn a_transport_error_marks_its_seqs_unknown_and_advances() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();

    core.record_send(2100);
    core.record(
        RequestResult::Completed(Err(EventBrokerError::Transport("reset".to_owned()))),
        2200,
    );

    assert_eq!(core.pending_seqs(), 3..=4);
    assert_eq!(
        serde_json::to_value(core.report()).unwrap(),
        json!({
            "label": "ph1p1", "topic": TOPIC2, "keys": [T1, T2, T3, T0],
            "requests": 1, "sent_events": 2, "acked": [], "unknown": [[1, 2]],
            "errors": {"Transport": 1},
            "late_sends": 0, "max_lag_ns": 0,
            "first_send_unix_ns": 2100, "last_ack_unix_ns": null
        })
    );
}

#[test]
fn a_timed_out_request_counts_under_timeout() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();

    core.record_send(2100);
    core.record(RequestResult::TimedOut, 2200);

    assert_eq!(core.pending_seqs(), 3..=4);
    assert_eq!(
        serde_json::to_value(core.report()).unwrap(),
        json!({
            "label": "ph1p1", "topic": TOPIC2, "keys": [T1, T2, T3, T0],
            "requests": 1, "sent_events": 2, "acked": [], "unknown": [[1, 2]],
            "errors": {"timeout": 1},
            "late_sends": 0, "max_lag_ns": 0,
            "first_send_unix_ns": 2100, "last_ack_unix_ns": null
        })
    );
}

#[test]
fn keys_rotate_over_the_producers_tenants_by_seq() {
    let core = ProducerCore::new(&spec(), 1).unwrap();

    let keys: Vec<Uuid> = (1..=5).map(|seq| core.key_for_seq(seq)).collect();

    assert_eq!(keys, vec![uuid(T1), uuid(T2), uuid(T3), uuid(T0), uuid(T1)]);
}

#[test]
fn the_open_loop_schedule_spaces_requests_by_batch_and_rate() {
    let interval = open_interval_ns(16, 4, 2000);
    let schedule = OpenLoopSchedule {
        start_unix_ns: 1_000_000_000,
        end_unix_ns: 1_100_000_000,
        interval_ns: interval,
    };

    assert_eq!(interval, 32_000_000);
    assert_eq!(
        [
            schedule.slot(0, 900_000_000),
            schedule.slot(1, 1_032_000_000),
            schedule.slot(1, 1_032_000_005),
            schedule.slot(3, 1_050_000_000),
            schedule.slot(4, 1_050_000_000),
        ],
        [
            Slot::WaitUntil(1_000_000_000),
            Slot::WaitUntil(1_032_000_000),
            Slot::Late { lag_ns: 5 },
            Slot::WaitUntil(1_096_000_000),
            Slot::Done,
        ]
    );

    let mut core = ProducerCore::new(&spec(), 1).unwrap();
    core.record_late(5);
    core.record_late(3);
    let report = serde_json::to_value(core.report()).unwrap();
    assert_eq!(
        (&report["late_sends"], &report["max_lag_ns"]),
        (&json!(2), &json!(5))
    );
}

#[test]
fn a_slot_due_before_the_end_but_seen_after_it_is_done() {
    let schedule = OpenLoopSchedule {
        start_unix_ns: 0,
        end_unix_ns: 1000,
        interval_ns: 100,
    };

    assert_eq!(schedule.slot(9, 1000), Slot::Done);
}

#[test]
fn a_slot_seen_just_before_the_end_is_late_and_a_slot_due_at_the_end_is_done() {
    let schedule = OpenLoopSchedule {
        start_unix_ns: 0,
        end_unix_ns: 1000,
        interval_ns: 100,
    };

    assert_eq!(
        [schedule.slot(9, 999), schedule.slot(10, 0)],
        [Slot::Late { lag_ns: 99 }, Slot::Done]
    );
}

#[test]
fn may_send_is_true_only_before_the_end() {
    let schedule = OpenLoopSchedule {
        start_unix_ns: 0,
        end_unix_ns: 1000,
        interval_ns: 100,
    };

    assert_eq!(
        [
            schedule.may_send(999),
            schedule.may_send(1000),
            schedule.may_send(1001)
        ],
        [true, false, false]
    );
}

/// The only slot is due 20 ms from now, which leaves `run` time to see it
/// as a wait, and the phase ends 1 ns after it. A timer fires on a
/// millisecond tick at or after its deadline, so the wake lands at or past
/// the end. The broker URL is the discard port, so a request that went out
/// would still count in `requests`.
#[tokio::test]
async fn an_open_loop_wake_at_or_after_the_end_sends_nothing() {
    let start_unix_ns = now_unix_ns() + 20_000_000;
    let (_shutdown_tx, shutdown) = watch::channel(false);

    let report = run(
        ProducerCore::new(&spec(), 1).unwrap(),
        RestBroker::new("http://127.0.0.1:9").unwrap(),
        Pacing::Open(OpenLoopSchedule {
            start_unix_ns,
            end_unix_ns: start_unix_ns + 1,
            interval_ns: 1_000_000,
        }),
        Duration::from_secs(1),
        shutdown,
        test_manager(),
    )
    .await;

    assert_eq!(
        serde_json::to_value(report).unwrap(),
        json!({
            "label": "ph1p1", "topic": TOPIC2, "keys": [T1, T2, T3, T0],
            "requests": 0, "sent_events": 0, "acked": [], "unknown": [], "errors": {},
            "late_sends": 0, "max_lag_ns": 0,
            "first_send_unix_ns": null, "last_ack_unix_ns": null
        })
    );
}

#[test]
fn pacing_is_open_only_for_an_open_rate_with_events_per_second() {
    let with_rate = |kind: RateKind| {
        let mut spec = spec();
        if let Some(producers) = spec.producers.as_mut() {
            producers.rate = RateSpec {
                kind,
                events_per_second: NonZeroU64::new(2000),
                profile: None,
            };
        }
        Pacing::for_phase(&spec)
    };

    assert_eq!(
        [
            Pacing::for_phase(&spec()),
            with_rate(RateKind::Closed),
            with_rate(RateKind::Open),
        ],
        [
            Pacing::Closed {
                start_unix_ns: 2000,
                end_unix_ns: 3000,
            },
            Pacing::Closed {
                start_unix_ns: 2000,
                end_unix_ns: 3000,
            },
            Pacing::Open(OpenLoopSchedule {
                start_unix_ns: 2000,
                end_unix_ns: 3000,
                interval_ns: 4_000_000,
            }),
        ]
    );
}

/// A manager this test never mints from: it sends nothing, so the transport panics if a
/// token is asked for.
fn test_manager() -> Arc<TokenManager> {
    let document: AuthDocument = serde_json::from_value(json!({
        "token_endpoint": "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token",
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": [{
            "tenant": "11111111-1111-4111-8111-111111111111",
            "client_id": "eb-perf-worker-a",
            "secret_env": "EB_PERF_WORKER_A_SECRET"
        }],
        "users": []
    }))
    .unwrap();
    let ca_pem = format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR"));
    let lookup = |name: &str| match name {
        "EB_PERF_IDP_CA" => Some(ca_pem.clone()),
        "EB_PERF_WORKER_A_SECRET" => Some("<EB_PERF_WORKER_A_SECRET>".to_owned()),
        _ => None,
    };
    Arc::new(
        TokenManager::from_document_with_transport(document, &lookup, Arc::new(PanickingTransport))
            .unwrap(),
    )
}

/// A transport that fails the test if a token is minted for a case that sends nothing.
struct PanickingTransport;

#[async_trait::async_trait]
impl GrantTransport for PanickingTransport {
    async fn post_form(
        &self,
        _url: &str,
        _fields: &[(&str, &str)],
        _ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError> {
        panic!("this test sends nothing, so no token is minted")
    }
}

#[test]
fn a_user_scoped_producer_owns_every_event_of_its_bound_tenant_and_user() {
    let mut document = spec_json();
    document["producers"]["identity"] = json!("user_scoped");
    document["producers"]["subject_type"] = json!("gts.cf.perf.identity.user.v1~");
    let spec = PhaseSpec::from_json(&document.to_string()).unwrap();
    let mut core = ProducerCore::new(&spec, 2).unwrap();
    let tenant = uuid(T2);
    let owner = uuid("55555555-5555-4555-8555-555555555555");
    let occurred_at: DateTime<Utc> = DateTime::parse_from_rfc3339("2026-11-05T12:00:00Z")
        .unwrap()
        .to_utc();
    let mut next = 0_u128;
    let mut next_id = || {
        next += 1;
        Uuid::from_u128(next)
    };

    let events = core.build_request(
        &RequestStamp {
            sent_at_unix_ns: 2500,
            occurred_at,
        },
        &mut next_id,
        Some((tenant, owner)),
    );

    assert_eq!(core.user_slot(), Some((2, 4)));
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(event.subject_tenant(), tenant);
        assert_eq!(event.subject_owner(), Some(owner));
        assert_eq!(
            event.subject_type().to_string(),
            "gts.cf.perf.identity.user.v1~"
        );
    }
}
