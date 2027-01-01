use std::sync::{Arc, Mutex};

use base64::Engine;
use chrono::{DateTime, Utc};
use event_broker_sdk::{
    ControlCode, EventBrokerError, EventV1, GtsTypeId, InterestTenant, OwnershipFilter, Sequence,
    StoredPosition, WireFrame,
};
use serde_json::json;
use uuid::Uuid;

use super::{Ended, Observation, StopRule, client_agent, group_context, interests};
use crate::phase::PhaseSpec;
use crate::tokens::{AuthDocument, GrantTransport, TokenError, TokenManager};

const RUN: &str = "6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c";
const T0: &str = "11111111-1111-4111-8111-111111111111";
const T1: &str = "22222222-2222-4222-8222-222222222222";
const TOPIC1: &str = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1";
const TOPIC2: &str = "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1";
const FLAT1: &str = "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~";
const EMPTY1: &str = "gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~";
const EMPTY2: &str = "gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~";

/// Ends at 1000 with a quiet period of 100 and a drain deadline at 2000.
fn rule() -> StopRule {
    StopRule::new(1000, 2000, 100)
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
}

/// One delivered event with a broker-stamped position; only the fields the
/// frame classifier reads vary.
fn delivered(type_id: &str, tenant: &str, subject: &str, partition: u32, sequence: i64) -> EventV1 {
    EventV1::builder_for(GtsTypeId::new(type_id), serde_json::Value::Null)
        .id(Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap())
        .subject_tenant(Uuid::parse_str(tenant).unwrap())
        .source("eb-perf-loadgen")
        .subject(subject.to_owned())
        .subject_type_of(GtsTypeId::new("gts.cf.perf.identity.user.v1~"))
        .occurred_at(at("2026-11-05T12:00:00Z"))
        .build()
        .unwrap()
        .stamp_position(StoredPosition {
            partition,
            sequence: Sequence::assigned(sequence),
            sequence_time: at("2026-11-05T12:00:01Z"),
        })
}

fn terminal(reason: &str) -> WireFrame {
    WireFrame::Control {
        code: ControlCode::Terminal,
        positions: Vec::new(),
        reason: Some(reason.to_owned()),
    }
}

#[test]
fn a_stream_that_ends_is_recorded_as_stream_closed() {
    let mut rule = rule();

    let ended = rule.observe(&Observation::Closed, 500);

    assert_eq!(ended, Some(Ended::StreamClosed));
    assert_eq!(Ended::StreamClosed.to_string(), "stream_closed");
}

#[test]
fn a_terminal_control_frame_stops_with_its_reason() {
    let mut rule = rule();

    let ended = rule.observe(&Observation::frame(&terminal("group deleted")), 500);

    assert_eq!(ended, Some(Ended::Terminal("group deleted".to_owned())));
    assert_eq!(
        Ended::Terminal("group deleted".to_owned()).to_string(),
        "terminal: group deleted"
    );
}

#[test]
fn a_stream_error_stops_with_its_message() {
    let mut rule = rule();

    let ended = rule.observe(
        &Observation::error(&EventBrokerError::Transport("reset".to_owned())),
        500,
    );

    assert_eq!(
        ended,
        Some(Ended::StreamError("transport: reset".to_owned()))
    );
    assert_eq!(
        Ended::StreamError("transport: reset".to_owned()).to_string(),
        "stream_error: transport: reset"
    );
}

#[test]
fn progress_and_heartbeat_frames_do_not_stop_the_stream() {
    let mut rule = rule();
    let progress = WireFrame::Control {
        code: ControlCode::Progress,
        positions: Vec::new(),
        reason: None,
    };
    let heartbeat = WireFrame::Heartbeat {
        at: "2026-11-05T12:00:00Z".to_owned(),
    };

    let ended = [
        rule.observe(&Observation::frame(&progress), 500),
        rule.observe(&Observation::frame(&heartbeat), 600),
    ];

    assert_eq!(ended, [None, None]);
}

#[test]
fn the_stream_stops_undrained_at_the_drain_deadline() {
    let mut rule = rule();

    let ended = [
        rule.observe(&Observation::Event, 1999),
        rule.observe(&Observation::Event, 2000),
    ];

    assert_eq!(ended, [None, Some(Ended::Deadline)]);
    assert!(!Ended::Deadline.drained());
    assert_eq!(Ended::Deadline.to_string(), "deadline");
}

#[test]
fn the_stream_stops_quiet_once_no_event_arrives_for_the_quiet_period_after_end() {
    let mut idle_from_end = rule();
    let mut idle_from_last_event = rule();
    let mut before_end = rule();

    let from_end = [
        idle_from_end.observe(&Observation::Idle, 1099),
        idle_from_end.observe(&Observation::Idle, 1100),
    ];
    let from_last_event = [
        idle_from_last_event.observe(&Observation::Event, 1050),
        idle_from_last_event.observe(&Observation::Idle, 1149),
        idle_from_last_event.observe(&Observation::Idle, 1150),
    ];
    let early = [
        before_end.observe(&Observation::Event, 500),
        before_end.observe(&Observation::Idle, 999),
    ];

    assert_eq!(from_end, [None, Some(Ended::Quiet)]);
    assert_eq!(from_last_event, [None, None, Some(Ended::Quiet)]);
    assert_eq!(early, [None, None]);
    assert!(Ended::Quiet.drained());
    assert_eq!(Ended::Quiet.to_string(), "quiet");
}

#[test]
fn a_join_asks_for_every_consumer_topic_and_tenant() {
    let spec = PhaseSpec::from_json(
        &json!({
            "run_id": RUN,
            "phase": {"index": 2, "name": "fan-out", "scenario": "fan-out"},
            "broker_url": "http://eb-standalone-1:8080",
            "consumers_start_at_unix_ns": 1000,
            "start_at_unix_ns": 2000,
            "end_at_unix_ns": 3000,
            "drain_deadline_unix_ns": 4000,
            "quiet_period_ms": 5000,
            "request_timeout_ms": 10000,
            "partition_key": "tenant_id",
            "tenants": [T0, T1],
            "batch": {"max_size": 100, "max_payload_bytes": 1_048_576},
            "encoding": "text",
            "topics": [
                {"id": TOPIC1,
                 "event_types": [
                    {"id": FLAT1, "shape": "flat", "params": {"fields": 3}, "weight": 2,
                     "body": {"distribution": "fixed", "bytes": 31}},
                    {"id": EMPTY1, "shape": "empty", "params": {}, "weight": 1, "body": null}]},
                {"id": TOPIC2,
                 "event_types": [
                    {"id": EMPTY2, "shape": "empty", "params": {}, "weight": 1, "body": null}]}
            ],
            "producers": null,
            "consumers": {"groups": 2, "members_per_group": 1, "transport": "multipart",
                          "start": "latest", "topics": [1, 0]},
            "prefill": null
        })
        .to_string(),
    )
    .unwrap();

    let asked: Vec<(String, InterestTenant, OwnershipFilter, Vec<String>)> = interests(&spec)
        .unwrap()
        .iter()
        .map(|interest| {
            (
                interest.topic().to_string(),
                interest.subject_tenant(),
                interest.ownership_filter(),
                interest
                    .types()
                    .iter()
                    .map(|t| t.pattern().to_owned())
                    .collect(),
            )
        })
        .collect();

    let t0 = InterestTenant::Tenant(Uuid::parse_str(T0).unwrap());
    let t1 = InterestTenant::Tenant(Uuid::parse_str(T1).unwrap());
    assert_eq!(
        asked,
        vec![
            (
                TOPIC2.to_owned(),
                t0,
                OwnershipFilter::EntireTenant,
                vec![EMPTY2.to_owned()]
            ),
            (
                TOPIC2.to_owned(),
                t1,
                OwnershipFilter::EntireTenant,
                vec![EMPTY2.to_owned()]
            ),
            (
                TOPIC1.to_owned(),
                t0,
                OwnershipFilter::EntireTenant,
                vec![FLAT1.to_owned(), EMPTY1.to_owned()]
            ),
            (
                TOPIC1.to_owned(),
                t1,
                OwnershipFilter::EntireTenant,
                vec![FLAT1.to_owned(), EMPTY1.to_owned()]
            ),
        ]
    );
    assert_eq!(
        client_agent(&spec, 5),
        "eb-perf-loadgen/6f1c2a4e-1b7d-4c1e-9a55-0d2f3e4a5b6c (ph2/g5)"
    );
}

#[test]
fn observation_classifies_each_frame_kind() {
    let event = WireFrame::Event(delivered(FLAT1, T0, &format!("{RUN}:ph1p0:1:100"), 0, 1));
    let heartbeat = WireFrame::Heartbeat {
        at: "2026-11-05T12:00:00Z".to_owned(),
    };
    let topology = WireFrame::Topology {
        topology_version: 3,
        assigned: Vec::new(),
    };
    let progress = WireFrame::Control {
        code: ControlCode::Progress,
        positions: Vec::new(),
        reason: None,
    };
    let silent_terminal = WireFrame::Control {
        code: ControlCode::Terminal,
        positions: Vec::new(),
        reason: None,
    };

    let observed = [
        Observation::frame(&event),
        Observation::frame(&heartbeat),
        Observation::frame(&topology),
        Observation::frame(&progress),
        Observation::frame(&terminal("group deleted")),
        Observation::frame(&silent_terminal),
        Observation::error(&EventBrokerError::Transport("reset".to_owned())),
        Observation::Closed,
    ];

    assert_eq!(
        observed,
        [
            Observation::Event,
            Observation::Other,
            Observation::Other,
            Observation::Other,
            Observation::Terminal("group deleted".to_owned()),
            Observation::Terminal(String::new()),
            Observation::StreamError("transport: reset".to_owned()),
            Observation::Closed,
        ]
    );
}

#[test]
fn an_interrupted_consumer_reports_interrupted() {
    assert_eq!(
        (
            Ended::Interrupted.to_string(),
            serde_json::to_value(Ended::Interrupted).unwrap(),
            Ended::Interrupted.drained(),
        ),
        ("interrupted".to_owned(), json!("interrupted"), false)
    );
}

const SUB: &str = "55555555-5555-4555-8555-555555555555";

/// The auth document of a run with one worker per tenant and four users, two per
/// tenant, in document order `[T0, T0, T1, T1]`.
fn auth_document_json() -> String {
    json!({
        "token_endpoint": "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token",
        "audience": "event-broker",
        "user_client_id": "eb-perf-cli",
        "workers": [
            {"tenant": T0, "client_id": "eb-perf-worker-a",
             "secret_env": "EB_PERF_WORKER_A_SECRET"},
            {"tenant": T1, "client_id": "eb-perf-worker-b",
             "secret_env": "EB_PERF_WORKER_B_SECRET"}
        ],
        "users": [
            {"tenant": T0, "username": "eb-perf-u1-1", "password_env": "EB_PERF_USER_1_1"},
            {"tenant": T0, "username": "eb-perf-u1-2", "password_env": "EB_PERF_USER_1_2"},
            {"tenant": T1, "username": "eb-perf-u2-1", "password_env": "EB_PERF_USER_2_1"},
            {"tenant": T1, "username": "eb-perf-u2-2", "password_env": "EB_PERF_USER_2_2"}
        ]
    })
    .to_string()
}

/// A transport that records the grant it is asked for and answers with a JWT whose
/// payload names `subject`.
struct RecordingGrant {
    subject: String,
    fields: Mutex<Vec<(String, String)>>,
}

impl RecordingGrant {
    fn new(subject: &str) -> Self {
        Self {
            subject: subject.to_owned(),
            fields: Mutex::new(Vec::new()),
        }
    }

    fn fields(&self) -> Vec<(String, String)> {
        self.fields.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl GrantTransport for RecordingGrant {
    async fn post_form(
        &self,
        _url: &str,
        fields: &[(&str, &str)],
        _ca_pem: &[u8],
    ) -> Result<(u16, String), TokenError> {
        self.fields.lock().unwrap().extend(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let payload = json!({"sub": self.subject}).to_string();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
        Ok((
            200,
            json!({"access_token": format!("header.{encoded}.signature"), "expires_in": 300})
                .to_string(),
        ))
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "from_document_with_transport takes a fallible-looking env lookup"
)]
fn lookup(name: &str) -> Option<String> {
    if name == "EB_PERF_IDP_CA" {
        Some(format!("{}/Cargo.toml", env!("CARGO_MANIFEST_DIR")))
    } else {
        Some(format!("<{name}>"))
    }
}

/// A fan-out phase whose consumers read only their caller's events.
fn only_mine_spec(groups: u32) -> PhaseSpec {
    PhaseSpec::from_json(
        &json!({
            "run_id": RUN,
            "phase": {"index": 2, "name": "fan-out", "scenario": "fan-out"},
            "broker_url": "http://eb-standalone-1:8080",
            "consumers_start_at_unix_ns": 1000,
            "start_at_unix_ns": 2000,
            "end_at_unix_ns": 3000,
            "drain_deadline_unix_ns": 4000,
            "quiet_period_ms": 5000,
            "request_timeout_ms": 10000,
            "partition_key": "tenant_id",
            "tenants": [T0, T1],
            "batch": {"max_size": 100, "max_payload_bytes": 1_048_576},
            "encoding": "text",
            "topics": [
                {"id": TOPIC1,
                 "event_types": [
                    {"id": FLAT1, "shape": "flat", "params": {"fields": 3}, "weight": 2,
                     "body": {"distribution": "fixed", "bytes": 31}}]}
            ],
            "producers": {"count": 2, "keys": 4, "mode": "stateless", "batch_size": 1,
                          "identity": "user_scoped",
                          "subject_type": "gts.cf.perf.identity.worker.v1~",
                          "rate": {"kind": "closed", "events_per_second": null, "profile": null},
                          "topics": [0]},
            "consumers": {"groups": groups, "members_per_group": 1, "transport": "multipart",
                          "start": "latest", "ownership": "only_mine", "topics": [0]},
            "prefill": null
        })
        .to_string(),
    )
    .unwrap()
}

#[test]
fn an_only_mine_phase_asks_one_caller_interest_per_topic() {
    let spec = only_mine_spec(2);

    let asked: Vec<(String, InterestTenant, OwnershipFilter)> = interests(&spec)
        .unwrap()
        .iter()
        .map(|interest| {
            (
                interest.topic().to_string(),
                interest.subject_tenant(),
                interest.ownership_filter(),
            )
        })
        .collect();

    assert_eq!(
        asked,
        vec![(
            TOPIC1.to_owned(),
            InterestTenant::Caller,
            OwnershipFilter::OnlyMine
        )]
    );
}

#[tokio::test]
async fn a_group_of_an_only_mine_phase_mints_the_user_of_its_share() {
    let spec = only_mine_spec(4);
    let grants = Arc::new(RecordingGrant::new(SUB));
    let manager = TokenManager::from_document_with_transport(
        serde_json::from_str::<AuthDocument>(&auth_document_json()).unwrap(),
        &lookup,
        grants.clone(),
    )
    .unwrap();

    let context = group_context(&manager, &spec, 5).await.unwrap();

    assert_eq!(context.subject_id(), Uuid::parse_str(SUB).unwrap());
    assert_eq!(context.subject_tenant_id(), Uuid::parse_str(T1).unwrap());
    assert_eq!(
        grants.fields(),
        vec![
            ("grant_type".to_owned(), "password".to_owned()),
            ("client_id".to_owned(), "eb-perf-cli".to_owned()),
            ("username".to_owned(), "eb-perf-u2-1".to_owned()),
            ("password".to_owned(), "<EB_PERF_USER_2_1>".to_owned()),
            ("audience".to_owned(), "event-broker".to_owned()),
        ]
    );
}
