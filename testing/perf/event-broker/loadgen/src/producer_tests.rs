use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroU64;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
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
const TOPIC1: &str = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1";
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
                "type": EMPTY2, "subject_tenant": T1, "source": "eb-perf-loadgen",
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
fn keys_rotate_over_the_producers_tenants_by_batch() {
    let mut document = spec_json();
    document["producers"]["batch_size"] = json!(1);
    let single = PhaseSpec::from_json(&document.to_string()).unwrap();
    let keys = |spec: &PhaseSpec| -> Vec<Uuid> {
        let core = ProducerCore::new(spec, 1).unwrap();
        (1..=9).map(|seq| core.key_for_seq(seq)).collect()
    };

    assert_eq!(
        keys(&spec()),
        [T1, T1, T2, T2, T3, T3, T0, T0, T1].map(uuid)
    );
    assert_eq!(
        keys(&single),
        [T1, T2, T3, T0, T1, T2, T3, T0, T1].map(uuid)
    );
}

#[test]
fn a_batch_has_one_tenant_and_a_refused_batch_goes_out_again_with_the_same_one() {
    let mut core = ProducerCore::new(&spec(), 1).unwrap();
    let stamp = RequestStamp {
        sent_at_unix_ns: 2500,
        occurred_at: DateTime::UNIX_EPOCH,
    };

    let batches: Vec<Vec<Uuid>> = [
        Ok(IngestOutcome::Accepted),
        Err(rate_limited()),
        Ok(IngestOutcome::Accepted),
        Ok(IngestOutcome::Accepted),
    ]
    .into_iter()
    .map(|outcome| {
        let tenants = core
            .build_request(&stamp, &mut || Uuid::from_u128(1), None)
            .iter()
            .map(EventV1::subject_tenant)
            .collect();
        core.record(RequestResult::Completed(outcome), 2600);
        tenants
    })
    .collect();

    assert_eq!(
        batches,
        [[T1, T1], [T2, T2], [T2, T2], [T3, T3]].map(|batch| batch.map(uuid).to_vec())
    );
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

/// The interval that puts a schedule's second slot after [`FAR_END_NS`].
const LONG_INTERVAL_NS: u64 = 7_200_000_000_000;
const FAR_END_NS: u64 = 3_600_000_000_000;
const FIVE_SECONDS_NS: u64 = 5_000_000_000;
/// Bounds the wait for the request the listener keeps.
const BOUND: Duration = Duration::from_secs(10);

/// What a producer reported and the batch it published.
struct Published {
    report: Value,
    events: Vec<Value>,
}

impl Published {
    fn report_ns(&self, field: &str) -> u64 {
        self.report[field].as_u64().unwrap()
    }

    fn event_texts(&self, field: &str) -> Vec<&str> {
        self.events
            .iter()
            .map(|event| event[field].as_str().unwrap())
            .collect()
    }

    /// The whole report of one accepted request, with the times the run measured.
    fn assert_one_accepted_request(&self, late_sends: u64) {
        assert_eq!(
            self.report,
            json!({
                "label": "ph1p0", "topic": TOPIC1, "keys": [T0, T1, T2, T3],
                "requests": 1, "sent_events": 2, "acked": [[1, 2]], "unknown": [], "errors": {},
                "late_sends": late_sends, "max_lag_ns": self.report_ns("max_lag_ns"),
                "first_send_unix_ns": self.report_ns("first_send_unix_ns"),
                "last_ack_unix_ns": self.report_ns("last_ack_unix_ns")
            })
        );
    }
}

/// Runs producer 0 of the `identity` phase against a listener that keeps the
/// first request, asks for the shutdown and accepts it, so exactly one goes out.
async fn publish_once(identity: &str, pacing: Pacing) -> Published {
    let mut document = spec_json();
    document["producers"]["identity"] = json!(identity);
    let spec = PhaseSpec::from_json(&document.to_string()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown_tx, shutdown) = watch::channel(false);
    let (kept_tx, kept) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        kept_tx.send(read_json_body(&stream)).unwrap();
        shutdown_tx.send_replace(true);
        stream
            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .unwrap();
    });

    let report = run(
        ProducerCore::new(&spec, 0).unwrap(),
        RestBroker::new(url).unwrap(),
        pacing,
        BOUND,
        shutdown,
        manager_over(Arc::new(GrantingTransport)),
    )
    .await;

    let mut body = kept.recv_timeout(BOUND).unwrap();
    Published {
        report: serde_json::to_value(report).unwrap(),
        events: serde_json::from_value(body["events"].take()).unwrap(),
    }
}

/// Reads one HTTP request with a `content-length` body.
fn read_json_body(stream: &TcpStream) -> Value {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// The schedule whose only slot is due at `due_unix_ns`.
fn one_slot(due_unix_ns: u64) -> Pacing {
    Pacing::Open(OpenLoopSchedule {
        start_unix_ns: due_unix_ns,
        end_unix_ns: due_unix_ns + FAR_END_NS,
        interval_ns: LONG_INTERVAL_NS,
    })
}

async fn assert_a_late_slot_carries_its_due_time(identity: &str) {
    let due = now_unix_ns() - FIVE_SECONDS_NS;

    let published = publish_once(identity, one_slot(due)).await;

    published.assert_one_accepted_request(1);
    assert_eq!(
        published.event_texts("subject"),
        [
            format!("{RUN}:ph1p0:1:{due}"),
            format!("{RUN}:ph1p0:2:{due}")
        ]
    );
    assert!(published.report_ns("first_send_unix_ns") >= due + FIVE_SECONDS_NS);
    assert!(published.report_ns("max_lag_ns") >= FIVE_SECONDS_NS);
    for occurred_at in published.event_texts("occurred_at") {
        let occurred_at = DateTime::parse_from_rfc3339(occurred_at).unwrap();
        let occurred_ns = u64::try_from(occurred_at.timestamp_nanos_opt().unwrap()).unwrap();
        assert!(occurred_ns >= due + FIVE_SECONDS_NS);
    }
}

#[tokio::test]
async fn a_late_worker_request_carries_its_slots_due_time_and_reports_its_real_send_time() {
    assert_a_late_slot_carries_its_due_time("tenant_wide").await;
}

#[tokio::test]
async fn a_late_user_request_carries_its_slots_due_time_and_reports_its_real_send_time() {
    assert_a_late_slot_carries_its_due_time("user_scoped").await;
}

/// The slot is due 1 s from now, which leaves `run` time to see it as a
/// wait, and a timer never fires before its deadline.
#[tokio::test]
async fn an_open_loop_request_sent_on_time_carries_its_slots_due_time() {
    let due = now_unix_ns() + 1_000_000_000;

    let published = publish_once("tenant_wide", one_slot(due)).await;

    published.assert_one_accepted_request(0);
    assert_eq!(
        published.event_texts("subject"),
        [
            format!("{RUN}:ph1p0:1:{due}"),
            format!("{RUN}:ph1p0:2:{due}")
        ]
    );
    assert!(published.report_ns("first_send_unix_ns") >= due);
}

#[tokio::test]
async fn a_closed_loop_request_carries_its_real_send_time() {
    let start_unix_ns = now_unix_ns() - FIVE_SECONDS_NS;

    let published = publish_once(
        "tenant_wide",
        Pacing::Closed {
            start_unix_ns,
            end_unix_ns: start_unix_ns + FAR_END_NS,
        },
    )
    .await;

    published.assert_one_accepted_request(0);
    let sent = published.report_ns("first_send_unix_ns");
    assert_eq!(
        published.event_texts("subject"),
        [
            format!("{RUN}:ph1p0:1:{sent}"),
            format!("{RUN}:ph1p0:2:{sent}")
        ]
    );
    assert!(sent >= start_unix_ns + FIVE_SECONDS_NS);
}

/// A manager this test never mints from: it sends nothing, so the transport panics if a
/// token is asked for.
fn test_manager() -> Arc<TokenManager> {
    manager_over(Arc::new(PanickingTransport))
}

/// A manager for the worker and the one user of tenant [`T0`].
fn manager_over(transport: Arc<dyn GrantTransport>) -> Arc<TokenManager> {
    let document: AuthDocument = serde_json::from_value(json!({
        "token_endpoint": "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token",
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": [{
            "tenant": "11111111-1111-4111-8111-111111111111",
            "client_id": "eb-perf-worker-a",
            "secret_env": "EB_PERF_WORKER_A_SECRET"
        }],
        "users": [{
            "tenant": "11111111-1111-4111-8111-111111111111",
            "username": "eb-perf-u1-1",
            "password_env": "EB_PERF_USER_1_1"
        }]
    }))
    .unwrap();
    let ca_pem = format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR"));
    let lookup = |name: &str| match name {
        "EB_PERF_IDP_CA" => Some(ca_pem.clone()),
        "EB_PERF_WORKER_A_SECRET" => Some("<EB_PERF_WORKER_A_SECRET>".to_owned()),
        "EB_PERF_USER_1_1" => Some("<EB_PERF_USER_1_1>".to_owned()),
        _ => None,
    };
    Arc::new(TokenManager::from_document_with_transport(document, &lookup, transport).unwrap())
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

/// A transport that grants every mint a JWT whose `sub` is a fixed user.
struct GrantingTransport;

#[async_trait::async_trait]
impl GrantTransport for GrantingTransport {
    async fn post_form(
        &self,
        _url: &str,
        _fields: &[(&str, &str)],
        _ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError> {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"55555555-5555-4555-8555-555555555555"}"#);
        let body = json!({"access_token": format!("e30.{payload}.sig"), "expires_in": 300});
        Ok((200, body.to_string()))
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
