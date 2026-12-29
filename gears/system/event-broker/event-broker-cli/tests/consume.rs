//! `eventctl consume` driven as a process against an in-test axum broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets, then asserts the exit code, stdout, stderr and the
//! broker calls whole. The journal cases are Unix-only: they point
//! `XDG_DATA_HOME` (and, on macOS, `HOME`) at a per-test temp dir, which is
//! where `dirs` looks on Linux and macOS respectively; the Windows leg is left
//! to CI.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::Path as AxumPath;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use event_broker_cli::consume::EphemeralGroups;
use event_broker_cli::transport::BrokerEndpoint;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio_util::io::ReaderStream;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const DEMO_TOPIC: &str = "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1";
const OTHER_TOPIC: &str = "gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1";
const TYPE_ID: &str = "gts.cf.core.events.event.v1~example.reports.report.requested.v1~";
const SUBJECT_TYPE: &str = "gts.example.finance.report.subject.v1~";

const CREATE_PATH: &str = "/event-broker/v1/consumer-groups";
const TYPES_PATH: &str = "/event-broker/v1/event-types";
const SUBSCRIPTIONS_PATH: &str = "/event-broker/v1/subscriptions";
const STREAM_PATH: &str = "/event-broker/v1/events:stream";

/// The boundary the stream route frames its parts with, mirrored by the
/// decoder the SDK runs.
const BOUNDARY: &str = "evbk-boundary";

const GROUP_UUID: &str = "0193abcd-0000-7000-8000-000000000001";
const GROUP_ID: &str = "gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001";
const GROUP_BODY: &str = concat!(
    r#"{"id":"gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001","#,
    r#""kind":"anonymous","tenant":"00000000-0000-0000-0000-000000000002","#,
    r#""owner_principal":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","description":null,"#,
    r#""created_at":"2026-12-03T10:00:00Z"}"#
);
const TYPES_BODY: &str = concat!(
    r#"{"items":[{"id":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":null,"#,
    r#""allowed_subject_types":[],"partition_key":"/subject","data_schema":{}}],"#,
    r#""page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#
);
const EMPTY_TYPES_BODY: &str =
    r#"{"items":[],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;
const UNAUTHENTICATED: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~","title":"Unauthenticated","status":401,"detail":"Authentication required","instance":"/event-broker/v1/consumer-groups","trace_id":"0123456789abcdef0123456789abcdef","context":{"reason":"AUTHN_FAILED"}}"#;
const SERVICE_UNAVAILABLE: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~","title":"Service Unavailable","status":503,"detail":"the broker is unavailable","instance":"/event-broker/v1/subscriptions","trace_id":"0123456789abcdef0123456789abcdef","context":{}}"#;
const NOT_FOUND_GROUP: &str = concat!(
    r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~","#,
    r#""title":"Not Found","status":404,"detail":"consumer group not found","#,
    r#""instance":"/event-broker/v1/consumer-groups","#,
    r#""trace_id":"0123456789abcdef0123456789abcdef","context":{"resource_type":"#,
    r#""gts.cf.core.events.consumer_group.v1~","resource_name":"#,
    r#""gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001"#,
    r#""}}"#
);
const HAS_ACTIVE_MEMBERS: &str = concat!(
    r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~","#,
    r#""title":"Failed Precondition","status":409,"detail":"cannot delete a consumer group while it still has active subscriptions","#,
    r#""instance":"/event-broker/v1/consumer-groups","#,
    r#""trace_id":"0123456789abcdef0123456789abcdef","context":{"violations":[{"type":"#,
    r#""consumer_group_has_active_members","subject":"gts.cf.core.events.consumer_group.v1~","#,
    r#""description":"cannot delete a consumer group while it still has active subscriptions"}],"#,
    r#""resource_type":"gts.cf.core.events.consumer_group.v1~","resource_name":"#,
    r#""gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001"#,
    r#""}}"#
);
const FORBIDDEN_TYPES: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~","title":"Forbidden","status":403,"detail":"Not authorized","instance":"/event-broker/v1/event-types","trace_id":"0123456789abcdef0123456789abcdef","context":{"reason":"NOT_AUTHORIZED"}}"#;

/// The JOIN answer: one subscription on the demo topic, partition 0 assigned.
const JOIN_BODY: &str = concat!(
    r#"{"id":"0193abcd-0000-7000-8000-000000000777","#,
    r#""consumer_group":"gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001","#,
    r#""client_agent":"eventctl/0.1.0","#,
    r#""interests":[{"topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","#,
    r#""subject_tenant":"00000000-0000-0000-0000-000000000002","#,
    r#""ownership_filter":"entire_tenant","barrier_mode":"respect","types":[],"#,
    r#""subject_types":[],"filter":null,"unmatched_types":[]}],"#,
    r#""assigned":[{"topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","partition":0}],"#,
    r#""topology_version":1,"created_at":"2026-12-03T10:00:00Z"}"#
);
/// The SEEK answer: partition 0 resolved to offset 0.
const SEEK_BODY: &str = concat!(
    r#"{"positions":{"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1":"#,
    r#"[{"partition":0,"value":0}]}}"#
);

/// Bounds a child's exit: the idle deadline, the whole cleanup bound and
/// process slack.
const EXIT_BOUND: Duration = Duration::from_secs(8);

/// Bounds a child whose run takes the SDK's re-JOIN budget before it ends:
/// at most 62.75 s of waits + a fast LEAVE + the 5 s cleanup + slack. The
/// 16-attempt budget is #6183's and may change there; the bound only has to
/// hold this side of it.
const BUDGET_EXIT_BOUND: Duration = Duration::from_secs(70);

/// Bounds the wait for the child's create request to reach the broker: it
/// covers the child's start and its connect on loopback.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// How long after the idle deadline the test releases a gated create: inside
/// the 5 s cleanup bound, after the 1 s deadline.
const RELEASE_DELAY: Duration = Duration::from_millis(1500);

/// The calls the broker saw, per route.
#[derive(Clone, Default)]
struct Calls {
    create: Arc<AtomicUsize>,
    delete: Arc<AtomicUsize>,
    types: Arc<AtomicUsize>,
    join: Arc<AtomicUsize>,
    leave: Arc<AtomicUsize>,
    /// The path id of each delete request, in order.
    deleted: Arc<Mutex<Vec<String>>>,
    /// The parsed body of each JOIN request, in order.
    join_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Calls {
    fn count(&self, route: Route) -> usize {
        match route {
            Route::Create => self.create.load(Ordering::Relaxed),
            Route::Delete => self.delete.load(Ordering::Relaxed),
            Route::Types => self.types.load(Ordering::Relaxed),
            Route::Join => self.join.load(Ordering::Relaxed),
            Route::Leave => self.leave.load(Ordering::Relaxed),
        }
    }

    fn deleted_ids(&self) -> Vec<String> {
        let Ok(log) = self.deleted.lock() else {
            panic!("the delete log is not poisoned");
        };
        log.clone()
    }

    fn record_join_body(&self, body: serde_json::Value) {
        let Ok(mut log) = self.join_bodies.lock() else {
            panic!("the join log is not poisoned");
        };
        log.push(body);
    }

    fn join_bodies(&self) -> Vec<serde_json::Value> {
        let Ok(log) = self.join_bodies.lock() else {
            panic!("the join log is not poisoned");
        };
        log.clone()
    }
}

/// The routes the counters cover.
#[derive(Clone, Copy)]
enum Route {
    Create,
    Delete,
    Types,
    Join,
    Leave,
}

/// How the create route answers.
#[derive(Clone, Copy)]
enum Create {
    /// One group body at once.
    Group,
    /// Never answers.
    Pending,
    /// Waits for the test's release, then answers one group body.
    Gated,
}

/// How the delete route answers.
#[derive(Clone, Copy)]
enum Delete {
    /// No content.
    Gone,
    /// The not-found problem for the group.
    NotFound,
    /// The has-active-members problem for the group.
    HasMembers,
    /// The unauthenticated problem.
    Unauthorized,
}

/// How the event-types route answers.
#[derive(Clone)]
enum Types {
    /// One event type on the demo topic.
    One,
    /// An empty page.
    Empty,
    /// The permission-denied problem.
    Forbidden,
    /// Never answers.
    Pending,
    /// One event type per requested id: the map names each id's topic. A
    /// requested id the map lacks answers an empty page.
    Mapped(Arc<HashMap<String, String>>),
}

/// The refusal a JOIN answers with.
#[derive(Clone, Copy)]
enum Refusal {
    /// The unauthenticated problem.
    Unauthorized,
    /// The permission-denied problem.
    Forbidden,
    /// The service-unavailable problem.
    Unavailable,
}

/// How the JOIN route answers.
#[derive(Clone, Copy)]
enum Join {
    /// One 201 subscription body at once.
    Created,
    /// The problem `refusal` on every JOIN: the first-JOIN case.
    Refused(Refusal),
    /// A 201 first JOIN, then the problem `refusal` on every re-JOIN.
    RejoinRefused(Refusal),
}

/// How the LEAVE route (DELETE on the subscription path) answers.
#[derive(Clone, Copy)]
enum Leave {
    /// No content.
    Gone,
    /// The unauthenticated problem.
    Unauthorized,
}

/// How the delivery stream answers.
#[derive(Clone)]
enum Stream {
    /// The request never answers: the run's stream open is held.
    Quiet,
    /// All `frames` at once, one multipart part each: one batch.
    Batch(Vec<serde_json::Value>),
    /// `frames` one per `gap` (the first at once), then the connection is
    /// held: the printed events land while the run is live.
    Timed {
        frames: Vec<serde_json::Value>,
        gap: Duration,
    },
}

/// The in-test broker, its counters, and the gate of a gated create.
struct Broker {
    url: String,
    calls: Calls,
    /// Signals each create request's arrival.
    create_reached: mpsc::Receiver<()>,
    /// Releases a gated create; `None` when no create is gated.
    release: Option<oneshot::Sender<()>>,
}

/// The problem `body` with the content type the problem decode reads.
fn problem(status: StatusCode, body: &'static str) -> Response {
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/problem+json")],
        body,
    )
        .into_response()
}

/// The problem `refusal` names, with the content type the problem decode
/// reads.
fn refusal_response(refusal: Refusal) -> Response {
    match refusal {
        Refusal::Unauthorized => problem(StatusCode::UNAUTHORIZED, UNAUTHENTICATED),
        Refusal::Forbidden => problem(StatusCode::FORBIDDEN, FORBIDDEN_TYPES),
        Refusal::Unavailable => problem(StatusCode::SERVICE_UNAVAILABLE, SERVICE_UNAVAILABLE),
    }
}

/// The opening topology frame the delivery stream sends: partition 0 of the
/// demo topic, at offset 0.
fn topology_frame() -> serde_json::Value {
    json!({
        "kind": "topology",
        "topology_version": 1,
        "assigned": [
            {"topic": DEMO_TOPIC, "partition": 0, "offset": 0, "last_examined": 0}
        ],
    })
}

/// The terminal control frame that ends a delivery stream cleanly: the SDK's
/// REST layer does not reconnect after it, so the next thing the dispatcher
/// does is its own re-JOIN.
fn terminal_frame() -> serde_json::Value {
    json!({"kind": "control", "code": "terminal", "positions": []})
}

/// A heartbeat frame; the printed lines never include one.
fn heartbeat_frame() -> serde_json::Value {
    json!({"kind": "heartbeat", "at": "2026-12-03T10:00:00Z"})
}

/// The event frame of sequence `sequence` on partition 0: a full stored
/// `EventV1` body, fixed verbatim.
fn event_frame(sequence: u32) -> serde_json::Value {
    json!({
        "kind": "event",
        "payload": {
            "id": format!("0193abcd-0000-7000-8000-{sequence:012x}"),
            "type": TYPE_ID,
            "subject_tenant": TENANT,
            "source": "orders-service",
            "subject": format!("order-{sequence}"),
            "subject_type": SUBJECT_TYPE,
            "subject_owner": null,
            "occurred_at": "2026-12-03T10:00:00Z",
            "trace_parent": null,
            "data": {"order_id": format!("o-{sequence}")},
            "partition": 0,
            "sequence": sequence,
            "sequence_time": "2026-12-03T10:00:01Z",
        },
    })
}

/// One multipart part of the stream body: the frame's JSON as its body,
/// mirrored from the SDK's own multipart helper.
fn multipart_part(frame: &serde_json::Value) -> String {
    format!("--{BOUNDARY}\r\nContent-Type: application/json\r\n\r\n{frame}\r\n")
}

/// The stdout line the handler prints for the event of sequence `sequence`:
/// the full `EventV1` the frame's payload builds into, compared as JSON so
/// the assert is the whole body.
fn printed_line(sequence: u32) -> serde_json::Value {
    json!({
        "id": format!("0193abcd-0000-7000-8000-{sequence:012x}"),
        "type": TYPE_ID,
        "subject_tenant": TENANT,
        "source": "orders-service",
        "subject": format!("order-{sequence}"),
        "subject_type": SUBJECT_TYPE,
        "subject_owner": null,
        "occurred_at": "2026-12-03T10:00:00Z",
        "trace_parent": null,
        "data": {"order_id": format!("o-{sequence}")},
        "partition": 0,
        "sequence": sequence,
        "sequence_time": "2026-12-03T10:00:01Z",
        "meta": null,
    })
}

/// The stdout lines of a run, as the JSON values of the events printed.
fn printed(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("a printed line is one JSON object ({error}): {line}");
            })
        })
        .collect()
}

/// The frames of a stream that opens with the topology frame and then
/// delivers `count` events.
fn event_stream(count: u32) -> Vec<serde_json::Value> {
    let mut frames = vec![topology_frame()];
    frames.extend((1..=count).map(event_frame));
    frames
}

/// Serves the create, delete, event-types, subscription (JOIN, seek, LEAVE)
/// and delivery-stream routes with the answers the case gives, on a loopback
/// port. The JOIN always answers 201 and the LEAVE always 204: the shape
/// every prepare-and-deliver case reads on.
async fn serve(create: Create, route_delete: Delete, types: Types, stream: Stream) -> Broker {
    serve_run_end(
        create,
        route_delete,
        types,
        stream,
        Join::Created,
        Leave::Gone,
    )
    .await
}

/// The same broker with the case's own JOIN and LEAVE answers: the run-end
/// cases state what their re-JOINs and the exhaust LEAVE meet.
async fn serve_run_end(
    create: Create,
    route_delete: Delete,
    types: Types,
    stream: Stream,
    join: Join,
    leave: Leave,
) -> Broker {
    let calls = Calls::default();
    let (reached_tx, create_reached) = mpsc::channel(1);
    let (release_tx, release_rx) = oneshot::channel();
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

    let create_calls = calls.clone();
    let create_router = post(move || {
        let calls = create_calls.clone();
        let reached = reached_tx.clone();
        let release_rx = Arc::clone(&release_rx);
        async move {
            calls.create.fetch_add(1, Ordering::Relaxed);
            reached.send(()).await.ok();
            match create {
                Create::Group => (StatusCode::OK, GROUP_BODY).into_response(),
                Create::Gated => {
                    let release = release_rx.lock().await.take();
                    if let Some(release) = release {
                        // The test answers to let the create finish; a dropped
                        // sender reads as an error and is ignored.
                        let _answered = release.await;
                    }
                    (StatusCode::OK, GROUP_BODY).into_response()
                }
                // The request has reached the broker and never answers.
                Create::Pending => std::future::pending().await,
            }
        }
    });
    let delete_calls = calls.clone();
    let delete_router = delete(move |AxumPath(id): AxumPath<String>| {
        let calls = delete_calls.clone();
        async move {
            calls.delete.fetch_add(1, Ordering::Relaxed);
            let Ok(mut log) = calls.deleted.lock() else {
                panic!("the delete log is not poisoned");
            };
            log.push(id);
            match route_delete {
                Delete::Gone => StatusCode::NO_CONTENT.into_response(),
                Delete::NotFound => problem(StatusCode::NOT_FOUND, NOT_FOUND_GROUP),
                Delete::HasMembers => problem(StatusCode::CONFLICT, HAS_ACTIVE_MEMBERS),
                Delete::Unauthorized => problem(StatusCode::UNAUTHORIZED, UNAUTHENTICATED),
            }
        }
    });
    let types_calls = calls.clone();
    let types_router = get(
        move |query: axum::extract::Query<HashMap<String, String>>| {
            let calls = types_calls.clone();
            let types = types.clone();
            async move {
                calls.types.fetch_add(1, Ordering::Relaxed);
                match types {
                    Types::One => (StatusCode::OK, TYPES_BODY).into_response(),
                    Types::Empty => (StatusCode::OK, EMPTY_TYPES_BODY).into_response(),
                    Types::Forbidden => problem(StatusCode::FORBIDDEN, FORBIDDEN_TYPES),
                    // The request has reached the broker and never answers.
                    Types::Pending => std::future::pending().await,
                    Types::Mapped(map) => {
                        // The CLI reads one type per request: `id eq '<id>'`.
                        let id = query
                            .get("$filter")
                            .and_then(|filter| filter.strip_prefix("id eq '"))
                            .and_then(|rest| rest.strip_suffix('\''));
                        let topic = id.and_then(|id| map.get(id));
                        match (id, topic) {
                            (Some(id), Some(topic)) => {
                                // The same wire shape `TYPES_BODY` answers.
                                let body = json!({
                                    "items": [{
                                        "id": id,
                                        "topic": topic,
                                        "description": null,
                                        "allowed_subject_types": [],
                                        "partition_key": "/subject",
                                        "data_schema": {},
                                    }],
                                    "page_info": {
                                        "next_cursor": null,
                                        "prev_cursor": null,
                                        "limit": 25,
                                    },
                                })
                                .to_string();
                                (StatusCode::OK, body).into_response()
                            }
                            // An id the map lacks reads as unregistered.
                            _ => (StatusCode::OK, EMPTY_TYPES_BODY).into_response(),
                        }
                    }
                }
            }
        },
    );
    let join_calls = calls.clone();
    let join_router = post(move |body: String| {
        let calls = join_calls.clone();
        async move {
            calls.join.fetch_add(1, Ordering::Relaxed);
            calls.record_join_body(serde_json::from_str(&body).unwrap_or(serde_json::Value::Null));
            match join {
                Join::Created => (StatusCode::CREATED, JOIN_BODY).into_response(),
                Join::Refused(refusal) => refusal_response(refusal),
                // The first JOIN subscribes; every re-JOIN meets the refusal.
                Join::RejoinRefused(refusal) => {
                    if calls.join.load(Ordering::Relaxed) == 1 {
                        (StatusCode::CREATED, JOIN_BODY).into_response()
                    } else {
                        refusal_response(refusal)
                    }
                }
            }
        }
    });
    let leave_calls = calls.clone();
    let leave_handler = move |AxumPath(id): AxumPath<String>| {
        let calls = leave_calls.clone();
        let _ = id;
        async move {
            calls.leave.fetch_add(1, Ordering::Relaxed);
            match leave {
                Leave::Gone => StatusCode::NO_CONTENT.into_response(),
                Leave::Unauthorized => problem(StatusCode::UNAUTHORIZED, UNAUTHENTICATED),
            }
        }
    };
    let stream_router = get(move || {
        let stream = stream.clone();
        async move {
            match stream {
                // The open is held: no response head, so no frame ever
                // arrives and the run's stream open waits.
                Stream::Quiet => std::future::pending().await,
                Stream::Batch(frames) => {
                    let mut body = String::new();
                    for frame in &frames {
                        body.push_str(&multipart_part(frame));
                    }
                    match Response::builder()
                        .header(
                            axum::http::header::CONTENT_TYPE,
                            format!("multipart/mixed; boundary={BOUNDARY}"),
                        )
                        .body(axum::body::Body::from(body))
                    {
                        Ok(response) => response,
                        Err(error) => panic!("the batch stream response builds: {error}"),
                    }
                }
                Stream::Timed { frames, gap } => {
                    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
                    tokio::spawn(async move {
                        for frame in frames {
                            let part = multipart_part(&frame);
                            // A reader that went away ends the delivery.
                            if writer.write_all(part.as_bytes()).await.is_err() {
                                return;
                            }
                            let _flushed = writer.flush().await;
                            tokio::time::sleep(gap).await;
                        }
                        // The frames are out; the stream stays open and quiet
                        // until the reader stops it.
                        std::future::pending::<()>().await;
                    });
                    match Response::builder()
                        .header(
                            axum::http::header::CONTENT_TYPE,
                            format!("multipart/mixed; boundary={BOUNDARY}"),
                        )
                        .body(axum::body::Body::from_stream(ReaderStream::new(reader)))
                    {
                        Ok(response) => response,
                        Err(error) => panic!("the timed stream response builds: {error}"),
                    }
                }
            }
        }
    });

    let router = Router::new()
        .route(CREATE_PATH, create_router)
        .route("/event-broker/v1/consumer-groups/{id}", delete_router)
        .route(TYPES_PATH, types_router)
        .route(SUBSCRIPTIONS_PATH, join_router)
        // The seek action rides the id segment with its `:seek` suffix, the
        // way the broker routes it; the LEAVE shares the path by method.
        .route(
            "/event-broker/v1/subscriptions/{id}",
            post(move || async move { (StatusCode::OK, SEEK_BODY).into_response() })
                .delete(leave_handler),
        )
        .route(STREAM_PATH, stream_router);
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    Broker {
        url: format!("http://{addr}"),
        calls,
        create_reached,
        release: Some(release_tx),
    }
}

/// The variables of a run that has a credential and an identity.
fn valid_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("EVENTCTL_TOKEN", TOKEN),
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ]
}

/// `SystemRoot`, when the test process has it: Windows needs it in the child
/// to start networking.
fn system_root() -> Option<(&'static str, OsString)> {
    std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value))
}

/// A directory that never exists. `env_clear` alone does not keep the user's
/// own config file out: with `HOME` unset, `dirs` falls back to the passwd
/// entry's home. Pointing `XDG_CONFIG_HOME` (Linux) and `HOME` (macOS) here
/// does.
fn no_config_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("eventctl-no-config-home")
}

/// Where `dirs::data_local_dir()` points when `HOME` and `XDG_DATA_HOME` are
/// `data_home`: `XDG_DATA_HOME` itself on Linux, `Library/Application Support`
/// under `HOME` on macOS.
fn data_dir(data_home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        data_home.join("Library").join("Application Support")
    } else {
        data_home.to_path_buf()
    }
}

/// An `eventctl consume` command with `args` and only the environment the
/// case sets, with piped output and `XDG_DATA_HOME` (and `HOME` on macOS) at
/// `data_home` when given.
fn eventctl(args: &[&str], data_home: Option<&Path>) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args(args)
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home());
    if let Some(data_home) = data_home {
        command.env("XDG_DATA_HOME", data_home.display().to_string());
        if cfg!(target_os = "macos") {
            command.env("HOME", data_home);
        }
    }
    command
        .envs(valid_env())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Runs one child within [`EXIT_BOUND`] and returns its exit code, stdout and
/// stderr.
async fn run_child(args: &[&str], data_home: Option<&Path>) -> (Option<i32>, String, String) {
    run_child_within(args, data_home, EXIT_BOUND).await
}

/// Runs one child within `bound` and returns its exit code, stdout and
/// stderr.
async fn run_child_within(
    args: &[&str],
    data_home: Option<&Path>,
    bound: Duration,
) -> (Option<i32>, String, String) {
    let Ok(child) = eventctl(args, data_home).spawn() else {
        panic!("eventctl did not start");
    };
    wait(child, bound).await
}

/// Waits for `child` within `bound`.
async fn wait(child: tokio::process::Child, bound: Duration) -> (Option<i32>, String, String) {
    let Ok(finished) = tokio::time::timeout(bound, child.wait_with_output()).await else {
        panic!("eventctl did not exit within {} s", bound.as_secs());
    };
    let Ok(out) = finished else {
        panic!("cannot wait for eventctl");
    };
    let Ok(stdout) = String::from_utf8(out.stdout) else {
        panic!("stdout is not UTF-8");
    };
    let Ok(stderr) = String::from_utf8(out.stderr) else {
        panic!("stderr is not UTF-8");
    };
    (out.status.code(), stdout, stderr)
}

/// Every file name under `data`, in sorted walk order.
fn journal_files(data: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut stack = vec![data.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    names
}

/// The journal key of a run with no context: the broker and the subject, as
/// the run computes it.
fn no_context_key(url: &str) -> String {
    let Ok(endpoint) = BrokerEndpoint::parse(url) else {
        panic!("the broker url parses");
    };
    format!("--broker {endpoint} {SUBJECT}")
}

/// Plants a journal file named `name` for `key`, its mtime 61 s ago; returns
/// its path.
fn plant(data: &Path, key: &str, name: &str) -> PathBuf {
    let dir = EphemeralGroups::dir_for(&data_dir(data), key);
    let Ok(()) = std::fs::create_dir_all(&dir) else {
        panic!("the journal dir is created");
    };
    let path = dir.join(name);
    let Ok(file) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
    else {
        panic!("the planted file is created");
    };
    let Some(modified) = std::time::SystemTime::now().checked_sub(Duration::from_secs(61)) else {
        panic!("the instant subtracts");
    };
    if file
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .is_err()
    {
        panic!("the mtime is set");
    }
    path
}

/// The uuids the sweep cases plant in the journal.
const PLANTED_DEAD: &str = "0193abcd-0000-7000-8000-000000000002";
const PLANTED_KEPT: &str = "0193abcd-0000-7000-8000-000000000003";
const PLANTED_LIVE: &str = "0193abcd-0000-7000-8000-000000000004";

/// The group id of a journal file named by its uuid.
fn journal_group_id(uuid: &str) -> String {
    format!("gts.cf.core.events.consumer_group.v1~{uuid}")
}

/// Runs one `consume --topic` against `broker` with the journal at `data`.
/// Its stream never sends a frame and the idle timeout bounds the run.
async fn run_consume(broker: &Broker, data: &TempDir) -> (Option<i32>, String, String) {
    run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--idle-timeout",
            "2s",
        ],
        Some(data.path()),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_consume_prepares_an_ephemeral_group_and_deletes_it_on_exit() {
    let broker = serve(Create::Group, Delete::Gone, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert_eq!(broker.calls.count(Route::Create), 1);
    assert_eq!(broker.calls.count(Route::Delete), 1);
    assert_eq!(broker.calls.deleted_ids(), vec![GROUP_ID.to_owned()]);
    assert_eq!(journal_files(data.path()), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn the_group_delete_failing_keeps_the_journal_file() {
    let broker = serve(
        Create::Group,
        Delete::Unauthorized,
        Types::One,
        Stream::Quiet,
    )
    .await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert!(
        stderr.contains(GROUP_UUID),
        "the group id is named: {stderr}"
    );
    assert_eq!(journal_files(data.path()), vec![GROUP_UUID.to_owned()]);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_deleted_group_that_is_already_gone_still_removes_the_journal_file() {
    let broker = serve(Create::Group, Delete::NotFound, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert_eq!(journal_files(data.path()), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_type_read_exits_5_before_the_group_create() {
    let broker = serve(Create::Group, Delete::Gone, Types::Empty, Stream::Quiet).await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "-o",
            "table",
            "consume",
            "--type",
            TYPE_ID,
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(5));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: not registered, not loaded yet (up to 60 s), or not visible to you; \
         use --topic to see the broker's answer to a JOIN\n"
    );
    assert_eq!(broker.calls.count(Route::Types), 1);
    assert_eq!(broker.calls.count(Route::Create), 0);
    assert_eq!(broker.calls.count(Route::Delete), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_type_read_exits_by_its_category() {
    let broker = serve(Create::Group, Delete::Gone, Types::Forbidden, Stream::Quiet).await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "-o",
            "table",
            "consume",
            "--type",
            TYPE_ID,
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(4));
    assert_eq!(stdout, "");
    // The SDK reads a 403 back as `Unauthorized` and re-canonicalizes it
    // with the category's own detail; the body's detail does not survive.
    assert_eq!(
        stderr,
        "eventctl: permission_denied (403): You do not have permission to perform this operation\n"
    );
    assert_eq!(broker.calls.count(Route::Types), 1);
    assert_eq!(broker.calls.count(Route::Create), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sub_second_idle_timeout_is_refused_before_any_request() {
    let broker = serve(Create::Group, Delete::Gone, Types::One, Stream::Quiet).await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "-o",
            "table",
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--idle-timeout",
            "500ms",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(2));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "eventctl: --idle-timeout must use at least 1s\n");
    assert_eq!(broker.calls.count(Route::Create), 0);
    assert_eq!(broker.calls.count(Route::Delete), 0);
    assert_eq!(broker.calls.count(Route::Types), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_from_entry_with_more_than_one_topic_is_refused() {
    let broker = serve(Create::Group, Delete::Gone, Types::One, Stream::Quiet).await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "-o",
            "table",
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--topic",
            OTHER_TOPIC,
            "--from",
            "0:5",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(2));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: --from P:N needs exactly one topic in the run\n"
    );
    assert_eq!(broker.calls.count(Route::Create), 0);
    assert_eq!(broker.calls.count(Route::Delete), 0);
    assert_eq!(broker.calls.count(Route::Types), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn idle_ends_a_consume_whose_group_create_never_answers() {
    let broker = serve(Create::Pending, Delete::Gone, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--count",
            "1",
            "--idle-timeout",
            "2s",
        ],
        Some(data.path()),
    )
    .await;

    assert_eq!(code, Some(10));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: --idle-timeout reached after 0 of 1 events\n"
    );
    assert_eq!(broker.calls.count(Route::Delete), 0);
    assert_eq!(journal_files(data.path()), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_ends_a_consume_whose_type_read_never_answers() {
    let broker = serve(Create::Group, Delete::Gone, Types::Pending, Stream::Quiet).await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--type",
            TYPE_ID,
            "--count",
            "1",
            "--idle-timeout",
            "2s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(10));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: --idle-timeout reached after 0 of 1 events\n"
    );
    assert_eq!(broker.calls.count(Route::Create), 0);
    assert_eq!(broker.calls.count(Route::Delete), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn an_idle_end_awaits_the_in_flight_create_and_deletes_the_group() {
    let mut broker = serve(Create::Gated, Delete::Gone, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };
    let Ok(child) = eventctl(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--count",
            "1",
            "--idle-timeout",
            "1s",
        ],
        Some(data.path()),
    )
    .spawn() else {
        panic!("eventctl did not start");
    };

    let reached = tokio::time::timeout(REQUEST_BOUND, broker.create_reached.recv()).await;
    assert!(matches!(reached, Ok(Some(()))), "the create did not arrive");
    tokio::time::sleep(RELEASE_DELAY).await;
    let Some(release) = broker.release else {
        panic!("the create gate is armed");
    };
    let released = release.send(()).is_ok();

    let (code, stdout, stderr) = wait(child, EXIT_BOUND).await;

    assert!(released, "the create gate is gone");
    assert_eq!(code, Some(10));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: --idle-timeout reached after 0 of 1 events\n"
    );
    assert_eq!(broker.calls.count(Route::Create), 1);
    assert_eq!(broker.calls.count(Route::Delete), 1);
    assert_eq!(journal_files(data.path()), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn the_next_consume_sweeps_a_dead_runs_group() {
    let broker = serve(Create::Group, Delete::Gone, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };
    let planted = plant(data.path(), &no_context_key(&broker.url), PLANTED_DEAD);

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert!(
        broker
            .calls
            .deleted_ids()
            .contains(&journal_group_id(PLANTED_DEAD)),
        "the planted group is deleted: {:?}",
        broker.calls.deleted_ids()
    );
    assert!(!planted.exists());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_sweep_whose_delete_fails_keeps_the_file() {
    let broker = serve(Create::Group, Delete::HasMembers, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };
    let planted = plant(data.path(), &no_context_key(&broker.url), PLANTED_KEPT);

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert!(
        stderr.contains(PLANTED_KEPT),
        "the planted group id is named: {stderr}"
    );
    assert!(planted.exists());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_live_runs_journal_file_is_never_swept() {
    let broker = serve(Create::Group, Delete::Gone, Types::One, Stream::Quiet).await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };
    let planted = plant(data.path(), &no_context_key(&broker.url), PLANTED_LIVE);
    let Ok(lock) = OpenOptions::new().read(true).open(&planted) else {
        panic!("the planted file opens");
    };
    let Ok(()) = lock.lock() else {
        panic!("the lock is taken");
    };

    let (code, stdout, stderr) = run_consume(&broker, &data).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert!(
        !broker
            .calls
            .deleted_ids()
            .contains(&journal_group_id(PLANTED_LIVE)),
        "the planted group is never deleted: {:?}",
        broker.calls.deleted_ids()
    );
    assert!(planted.exists());
    drop(lock);
}

/// `-n 2` prints exactly the first two events of one five-event batch, and
/// the group is deleted: the handler stops writing at the count even though
/// the batch carried more.
#[tokio::test(flavor = "multi_thread")]
async fn count_prints_exactly_n_events_from_one_batch() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Batch(event_stream(5)),
    )
    .await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "-n",
            "2",
            "--idle-timeout",
            "30s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(0));
    assert_eq!(printed(&stdout), vec![printed_line(1), printed_line(2)]);
    assert_eq!(stderr, "");
    assert_eq!(broker.calls.count(Route::Create), 1);
    assert_eq!(broker.calls.count(Route::Delete), 1);
    assert_eq!(broker.calls.deleted_ids(), vec![GROUP_ID.to_owned()]);
}

/// A stream that sends only heartbeats never prints, so the idle timeout
/// ends the run with the group deleted: the margin is 2 s idle + 5 s cleanup
/// + 1 s slack, inside the 8 s exit bound.
#[tokio::test(flavor = "multi_thread")]
async fn idle_ends_a_quiet_stream() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Timed {
            frames: vec![
                topology_frame(),
                heartbeat_frame(),
                heartbeat_frame(),
                heartbeat_frame(),
            ],
            gap: Duration::from_secs(1),
        },
    )
    .await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--idle-timeout",
            "2s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// One event then heartbeats only: the count stays at 1 of 2, so the idle
/// end exits 10 and names the shortfall.
#[tokio::test(flavor = "multi_thread")]
async fn idle_before_count_exits_10() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Timed {
            frames: vec![
                topology_frame(),
                event_frame(1),
                heartbeat_frame(),
                heartbeat_frame(),
                heartbeat_frame(),
            ],
            gap: Duration::from_secs(1),
        },
    )
    .await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--count",
            "2",
            "--idle-timeout",
            "2s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(10));
    assert_eq!(printed(&stdout), vec![printed_line(1)]);
    assert_eq!(
        stderr,
        "eventctl: --idle-timeout reached after 1 of 2 events\n"
    );
}

/// One event a second keeps the idle deadline moving: the run outlives the
/// deadline each event sets and ends 2 s after the last one. The events land
/// at about 0, 1, 2, 3 and 4 s of the stream, so the run is at least 6 s.
#[tokio::test(flavor = "multi_thread")]
async fn idle_restarts_on_every_printed_event() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Timed {
            frames: event_stream(5),
            gap: Duration::from_secs(1),
        },
    )
    .await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--idle-timeout",
            "2s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(0));
    assert_eq!(
        printed(&stdout),
        (1..=5).map(printed_line).collect::<Vec<_>>()
    );
    assert_eq!(stderr, "");
    assert!(
        started.elapsed() >= Duration::from_secs(6),
        "the run outlived every event's deadline: {:?}",
        started.elapsed()
    );
}

/// The same stream with `--count 3`: the count stops the run at the third
/// printed event.
#[tokio::test(flavor = "multi_thread")]
async fn idle_and_count_stop_at_three_printed_events() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Timed {
            frames: event_stream(5),
            gap: Duration::from_secs(1),
        },
    )
    .await;

    let (code, stdout, stderr) = run_child(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--count",
            "3",
            "--idle-timeout",
            "2s",
        ],
        None,
    )
    .await;

    assert_eq!(code, Some(0));
    assert_eq!(
        printed(&stdout),
        (1..=3).map(printed_line).collect::<Vec<_>>()
    );
    assert_eq!(stderr, "");
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// A reader that stops reading ends the run: the next write fails with
/// `BrokenPipe`, the exit is 0 within 5 s of the drop, the group is deleted,
/// and the event already printed is not printed again. Unix only: the pipe
/// drop is the Windows leg's job in CI.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_stdout_ends_the_consume() {
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::One,
        // One event a second: the first is read, the read end dropped, and
        // the next write is the one that fails.
        Stream::Timed {
            frames: event_stream(6),
            gap: Duration::from_secs(1),
        },
    )
    .await;
    let Ok(mut child) = eventctl(
        &[
            "--broker",
            &broker.url,
            "consume",
            "--topic",
            DEMO_TOPIC,
            "--idle-timeout",
            "30s",
        ],
        None,
    )
    .spawn() else {
        panic!("eventctl did not start");
    };

    let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut first = String::new();
    let Ok(read) = stdout.read_line(&mut first).await else {
        panic!("no line was printed");
    };
    assert!(read > 0, "stdout ended before a line was printed");
    drop(stdout);

    let dropped = tokio::time::Instant::now();
    let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(5), child.wait()).await else {
        panic!("eventctl did not exit within 5 s of the drop");
    };

    assert_eq!(status.code(), Some(0));
    let line = serde_json::from_str::<serde_json::Value>(first.trim_end())
        .unwrap_or_else(|error| panic!("the printed line is one JSON object ({error}): {first}"));
    assert_eq!(line, printed_line(1), "the first event, printed once");
    assert_eq!(broker.calls.count(Route::Delete), 1);
    assert!(
        dropped.elapsed() < Duration::from_secs(5),
        "the exit came within the bound"
    );
}

/// The broker of a run whose consumer dies at its first re-JOIN: the stream
/// opens, ends with a terminal frame, and every re-JOIN then meets
/// `refusal`, the exhaust LEAVE `leave`, and the cleanup's group delete
/// `delete`.
async fn dead_consumer_broker(refusal: Refusal, leave: Leave, delete: Delete) -> Broker {
    serve_run_end(
        Create::Group,
        delete,
        Types::One,
        Stream::Batch(vec![topology_frame(), terminal_frame()]),
        Join::RejoinRefused(refusal),
        leave,
    )
    .await
}

/// The consume arguments of a run-end case: the demo topic, `--count 1`, and
/// `idle` as the `--idle-timeout`.
fn run_end_args<'a>(broker: &'a Broker, idle: &'a str) -> Vec<&'a str> {
    vec![
        "--broker",
        &broker.url,
        "consume",
        "--topic",
        DEMO_TOPIC,
        "--count",
        "1",
        "--idle-timeout",
        idle,
    ]
}

/// The cause-to-exit mapping is pinned by the unit table; the run-end cases
/// prove it end to end, and take the SDK's re-JOIN budget in real time. The
/// 16-attempt budget is #6183's and may change there; the mapping does not.
#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_revoked_static_bearer_exits_3_and_the_journal_is_kept() {
    let broker = dead_consumer_broker(
        Refusal::Unauthorized,
        Leave::Unauthorized,
        Delete::Unauthorized,
    )
    .await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };

    let (code, stdout, stderr) = run_child_within(
        &run_end_args(&broker, "120s"),
        Some(data.path()),
        BUDGET_EXIT_BOUND,
    )
    .await;

    assert_eq!(code, Some(3));
    assert_eq!(stdout, "");
    // No `-o` flag: stdout is a pipe, so the run is a JSON run and its
    // run-phase refusal writes the JSON error object; the kept-journal warn
    // stays a plain line.
    assert_eq!(
        stderr,
        format!(
            "eventctl: cannot delete the group {GROUP_UUID}; its journal file is kept \
             for the next run's sweep\n{}",
            concat!(
                r#"{"error":{"category":"unauthenticated","status":401,"code":null,"#,
                r#""detail":"the broker refused the token (revoked?)","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            )
        )
    );
    assert!(
        broker.calls.count(Route::Join) > 1,
        "the re-JOINs ran: {}",
        broker.calls.count(Route::Join)
    );
    assert_eq!(journal_files(data.path()), vec![GROUP_UUID.to_owned()]);
}

/// The cause-to-exit mapping is pinned by the unit table; the run-end cases
/// prove it end to end, and take the SDK's re-JOIN budget in real time. The
/// 16-attempt budget is #6183's and may change there; the mapping does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_rejoin_exits_4() {
    let broker = dead_consumer_broker(Refusal::Forbidden, Leave::Gone, Delete::Gone).await;

    let (code, stdout, stderr) =
        run_child_within(&run_end_args(&broker, "120s"), None, BUDGET_EXIT_BOUND).await;

    assert_eq!(code, Some(4));
    assert_eq!(stdout, "");
    // No `-o` flag: stdout is a pipe, so the run is a JSON run and its
    // run-phase refusal writes the JSON error object.
    assert_eq!(
        stderr,
        concat!(
            r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
            r#""detail":"You do not have permission to perform this operation","#,
            r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
            "\n"
        )
    );
    assert!(
        broker.calls.count(Route::Join) > 1,
        "the re-JOINs ran: {}",
        broker.calls.count(Route::Join)
    );
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The cause-to-exit mapping is pinned by the unit table; the run-end cases
/// prove it end to end, and take the SDK's re-JOIN budget in real time. The
/// 16-attempt budget is #6183's and may change there; the mapping does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_503_rejoin_exits_8_naming_the_broker() {
    let broker = dead_consumer_broker(Refusal::Unavailable, Leave::Gone, Delete::Gone).await;

    let (code, stdout, stderr) =
        run_child_within(&run_end_args(&broker, "120s"), None, BUDGET_EXIT_BOUND).await;

    assert_eq!(code, Some(8));
    assert_eq!(stdout, "");
    // No `-o` flag: stdout is a pipe, so the run is a JSON run and its
    // run-phase refusal writes the JSON error object; the 503 cause rides a
    // Transport error, so the status is null and the authored transport line
    // is the detail.
    assert_eq!(
        stderr,
        concat!(
            r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
            r#""detail":"the broker could not be reached","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert!(
        broker.calls.count(Route::Join) > 1,
        "the re-JOINs ran: {}",
        broker.calls.count(Route::Join)
    );
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The first JOIN refused ends the run at once: no re-JOIN, no LEAVE - the
/// counts prove it, and the group is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_first_join_exits_4_at_once() {
    let broker = serve_run_end(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Quiet,
        Join::Refused(Refusal::Forbidden),
        Leave::Gone,
    )
    .await;

    let (code, stdout, stderr) = run_child(&run_end_args(&broker, "120s"), None).await;

    assert_eq!(code, Some(4));
    assert_eq!(stdout, "");
    // No `-o` flag: stdout is a pipe, so the run is a JSON run and its
    // run-phase refusal writes the JSON error object.
    assert_eq!(
        stderr,
        concat!(
            r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
            r#""detail":"You do not have permission to perform this operation","#,
            r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(broker.calls.count(Route::Join), 1);
    assert_eq!(broker.calls.count(Route::Leave), 0);
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The same first-JOIN refusal as `a_refused_first_join_exits_4_at_once`,
/// under `-o json`: one JSON error object, one line, the fields the canonical
/// round-trip of the 403 keeps (the object the publish refusals write).
#[tokio::test(flavor = "multi_thread")]
async fn a_run_phase_refusal_writes_the_json_error_object_under_json_output() {
    let broker = serve_run_end(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Quiet,
        Join::Refused(Refusal::Forbidden),
        Leave::Gone,
    )
    .await;
    let mut args: Vec<&str> = vec!["-o", "json"];
    args.extend(run_end_args(&broker, "120s"));

    let (code, stdout, stderr) = run_child(&args, None).await;

    assert_eq!(code, Some(4));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        concat!(
            r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
            r#""detail":"You do not have permission to perform this operation","#,
            r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(broker.calls.count(Route::Join), 1);
    assert_eq!(broker.calls.count(Route::Leave), 0);
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The same first-JOIN refusal as `a_refused_first_join_exits_4_at_once`,
/// under `-o table`: the failure line takes the plain branch, one category
/// line under the `eventctl: ` prefix instead of the JSON object.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_phase_refusal_writes_the_plain_line_under_table_output() {
    let broker = serve_run_end(
        Create::Group,
        Delete::Gone,
        Types::One,
        Stream::Quiet,
        Join::Refused(Refusal::Forbidden),
        Leave::Gone,
    )
    .await;
    let mut args: Vec<&str> = vec!["-o", "table"];
    args.extend(run_end_args(&broker, "120s"));

    let (code, stdout, stderr) = run_child(&args, None).await;

    assert_eq!(code, Some(4));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: permission_denied (403): You do not have permission to perform this operation\n"
    );
    assert_eq!(broker.calls.count(Route::Join), 1);
    assert_eq!(broker.calls.count(Route::Leave), 0);
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The cause-to-exit mapping is pinned by the unit table; the run-end cases
/// prove it end to end, and take the SDK's re-JOIN budget in real time. The
/// 16-attempt budget is #6183's and may change there; the mapping does not.
#[tokio::test(flavor = "multi_thread")]
async fn idle_ends_a_dead_consumer_with_10() {
    let broker = dead_consumer_broker(Refusal::Unavailable, Leave::Gone, Delete::Gone).await;

    let (code, stdout, stderr) = run_child(&run_end_args(&broker, "2s"), None).await;

    assert_eq!(code, Some(10));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: --idle-timeout reached after 0 of 1 events\n"
    );
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The cause-to-exit mapping is pinned by the unit table; the run-end cases
/// prove it end to end, and take the SDK's re-JOIN budget in real time. The
/// 16-attempt budget is #6183's and may change there; the mapping does not.
#[tokio::test(flavor = "multi_thread")]
async fn the_budget_ends_a_dead_consumer_before_a_long_idle() {
    let broker = dead_consumer_broker(Refusal::Unavailable, Leave::Gone, Delete::Gone).await;

    let (code, stdout, stderr) =
        run_child_within(&run_end_args(&broker, "120s"), None, BUDGET_EXIT_BOUND).await;

    assert_eq!(code, Some(8));
    assert_eq!(stdout, "");
    // No `-o` flag: stdout is a pipe, so the run is a JSON run and its
    // run-phase refusal writes the JSON error object.
    assert_eq!(
        stderr,
        concat!(
            r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
            r#""detail":"the broker could not be reached","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(broker.calls.count(Route::Delete), 1);
}

/// The type id of the mapped selections: `n` names it, so the ids are
/// distinct and deterministic.
fn mapped_type_id(n: u32) -> String {
    format!("gts.cf.core.events.event.v1~example.reports.report.requested{n}.v1~")
}

/// A `--type` selection whose types resolve to two topics JOINs one interest
/// per topic, carrying only that topic's patterns: topic-equality in the
/// interest scopes pattern matching, so a pattern whose type resolved to the
/// other topic never matched on this topic's interest - and 33 patterns on
/// every interest refuse the JOIN's 1..=32 limit before it is sent.
#[tokio::test(flavor = "multi_thread")]
async fn types_resolved_to_two_topics_join_one_interest_per_topic() {
    let mut map = HashMap::new();
    for n in 1..=17 {
        map.insert(mapped_type_id(n), DEMO_TOPIC.to_owned());
    }
    for n in 18..=33 {
        map.insert(mapped_type_id(n), OTHER_TOPIC.to_owned());
    }
    let ids: Vec<String> = (1..=33).map(mapped_type_id).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::Mapped(Arc::new(map)),
        Stream::Quiet,
    )
    .await;
    let mut args: Vec<&str> = vec!["--broker", &broker.url, "-o", "table", "consume"];
    for id in &refs {
        args.push("--type");
        args.push(id);
    }
    args.extend(["--idle-timeout", "2s"]);

    let (code, stdout, stderr) = run_child(&args, None).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    // 33 filtered type reads plus the SDK type cache's one prime read over the
    // JOIN's topics.
    assert_eq!(broker.calls.count(Route::Types), 34);
    assert_eq!(broker.calls.count(Route::Create), 1);
    assert_eq!(broker.calls.count(Route::Delete), 1);
    let joins = broker.calls.join_bodies();
    let [join] = joins.as_slice() else {
        panic!("one JOIN request: {}", joins.len());
    };
    assert_eq!(join["consumer_group"], json!(GROUP_ID));
    let interests = join["interests"]
        .as_array()
        .expect("the JOIN names interests");
    assert_eq!(interests.len(), 2);
    let demo_types: Vec<String> = (1..=17).map(mapped_type_id).collect();
    let other_types: Vec<String> = (18..=33).map(mapped_type_id).collect();
    assert_eq!(
        interests[0],
        json!({
            "topic": DEMO_TOPIC,
            "ownership_filter": "entire_tenant",
            "barrier_mode": "respect",
            "types": demo_types,
        })
    );
    assert_eq!(
        interests[1],
        json!({
            "topic": OTHER_TOPIC,
            "ownership_filter": "entire_tenant",
            "barrier_mode": "respect",
            "types": other_types,
        })
    );
}

/// Thirty-two types resolving to one topic stay under the JOIN's per-interest
/// 1..=32 limit: the run still JOINs, one interest carrying its 32 patterns.
#[tokio::test(flavor = "multi_thread")]
async fn thirty_two_types_on_one_topic_still_join() {
    let map: HashMap<String, String> = (1..=32)
        .map(|n| (mapped_type_id(n), DEMO_TOPIC.to_owned()))
        .collect();
    let ids: Vec<String> = (1..=32).map(mapped_type_id).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let broker = serve(
        Create::Group,
        Delete::Gone,
        Types::Mapped(Arc::new(map)),
        Stream::Quiet,
    )
    .await;
    let mut args: Vec<&str> = vec!["--broker", &broker.url, "-o", "table", "consume"];
    for id in &refs {
        args.push("--type");
        args.push(id);
    }
    args.extend(["--idle-timeout", "2s"]);

    let (code, stdout, stderr) = run_child(&args, None).await;

    assert_eq!(code, Some(0));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    // 32 filtered type reads plus the SDK type cache's one prime read.
    assert_eq!(broker.calls.count(Route::Types), 33);
    assert_eq!(broker.calls.count(Route::Create), 1);
    assert_eq!(broker.calls.count(Route::Delete), 1);
    let joins = broker.calls.join_bodies();
    let [join] = joins.as_slice() else {
        panic!("one JOIN request: {}", joins.len());
    };
    let interests = join["interests"]
        .as_array()
        .expect("the JOIN names interests");
    assert_eq!(interests.len(), 1);
    let types: Vec<String> = (1..=32).map(mapped_type_id).collect();
    assert_eq!(
        interests[0],
        json!({
            "topic": DEMO_TOPIC,
            "ownership_filter": "entire_tenant",
            "barrier_mode": "respect",
            "types": types,
        })
    );
}
