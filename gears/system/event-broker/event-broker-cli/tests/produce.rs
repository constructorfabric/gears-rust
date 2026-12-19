//! `eventctl produce --data` driven as a process against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the plumbing in `eventctl`), then asserts the exit
//! code, stdout and stderr whole.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use httpmock::{HttpMockRequest, HttpMockResponse, MockServer};
use toolkit_gts::gts_id;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const EVENTS_PATH: &str = "/event-broker/v1/events";
const BEARER: &str = "Bearer cli-test-token";

/// The full body the happy path sends: the fixed id and instant included.
const BODY: &str = r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~","id":"0193abcd-0000-7000-8000-000000000001","occurred_at":"2026-12-03T10:00:00Z","data":{"amount":12}}"#;

/// The stdout line the happy path prints.
const RESULT_LINE: &str = concat!(
    r#"{"id":"0193abcd-0000-7000-8000-000000000001","outcome":"accepted"}"#,
    "\n",
);

/// The wire body the broker receives for [`BODY`]: every member the publish
/// wire carries for it, the broker-stamped members absent. The key order on
/// the wire is `serde_json`'s, so the captured body is compared as a value.
fn expected_wire_body() -> serde_json::Value {
    serde_json::json!({
        "id": "0193abcd-0000-7000-8000-000000000001",
        "type": "gts.cf.core.events.event.v1~example.reports.report.requested.v1~",
        "subject_tenant": "00000000-0000-0000-0000-000000000002",
        "source": "eventctl",
        "subject": "r-1",
        "subject_type": "gts.example.finance.report.subject.v1~",
        "occurred_at": "2026-12-03T10:00:00Z",
        "data": {"amount": 12},
    })
}

/// The 403 the broker answers a publish it refuses with.
const FORBIDDEN: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~","title":"Permission denied","status":403,"detail":"not allowed to produce this event type","instance":"/event-broker/v1/events","trace_id":"0123456789abcdef0123456789abcdef","context":{"reason":"PRODUCER_NOT_AUTHORIZED"},"error_code":"NotAuthorizedToProduce"}"#;

/// The stderr line a `-o json` run ends with on [`FORBIDDEN`]: the S1 error
/// object, the detail and event resource the canonical round-trip of a 403
/// keeps.
const FORBIDDEN_LINE: &str = concat!(
    r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
    r#""detail":"You do not have permission to perform this operation","#,
    r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
    "\n",
);

/// The 404 the broker answers a publish of an unknown event type with.
const UNKNOWN_TYPE: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~","title":"Not found","status":404,"detail":"event type is not registered or not loaded yet","instance":"/event-broker/v1/events","trace_id":"0123456789abcdef0123456789abcdef","context":{}}"#;

/// The stderr line a `-o json` run ends with on [`UNKNOWN_TYPE`].
const UNKNOWN_TYPE_LINE: &str = concat!(
    r#"{"error":{"category":"not_found","status":404,"code":null,"#,
    r#""detail":"event type is not registered or not loaded yet","#,
    r#""resource_type":null,"resource_name":null}}"#,
    "\n",
);

/// The body of the read-only refusal case: one read-only member added.
const READ_ONLY_BODY: &str = r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~","partition":3}"#;

/// The stderr line a `-o json` run ends with on [`READ_ONLY_BODY`]: the S1
/// error object for a local refusal.
const READ_ONLY_LINE: &str = concat!(
    r#"{"error":{"category":"invalid_argument","status":null,"code":null,"#,
    r#""detail":"`partition` is filled by the broker on publish; remove it from the body","#,
    r#""resource_type":null,"resource_name":null}}"#,
    "\n",
);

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

/// A directory that never exists. `env_clear` alone does not keep the
/// user's own config file out: with `HOME` unset, `dirs` falls back to the
/// passwd entry's home. Pointing `XDG_CONFIG_HOME` (Linux) and `HOME`
/// (macOS) here does, unless a case sets them itself.
fn no_config_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("eventctl-no-config-home")
}

/// An `eventctl` command with `args` and only `env` set, plus the platform
/// plumbing in [`system_root`] and the isolation in [`no_config_home`].
fn eventctl(args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args(args)
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(env.iter().copied());
    command
}

/// Runs `eventctl` with only `env` set and returns its output.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let started = eventctl(args, env).output();
    let Ok(output) = started else {
        panic!("eventctl did not start");
    };
    output
}

fn text(bytes: &[u8]) -> &str {
    let Ok(text) = std::str::from_utf8(bytes) else {
        panic!("eventctl wrote bytes that are not UTF-8");
    };
    text
}

#[test]
fn produce_publishes_the_supplied_event_body() {
    let server = MockServer::start();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    let publish = server.mock(|when, then| {
        when.method("POST")
            .path(EVENTS_PATH)
            .header("authorization", BEARER);
        then.respond_with(move |request: &HttpMockRequest| {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.body_string());
            HttpMockResponse::builder().status(202).body("{}").build()
        });
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "produce",
            "--data",
            BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), RESULT_LINE);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(publish.calls(), 1);
    let bodies = captured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let [body] = bodies.as_slice() else {
        panic!("the broker saw {} request bodies", bodies.len());
    };
    let Ok(sent) = serde_json::from_str::<serde_json::Value>(body) else {
        panic!("the captured body is not JSON: {body}");
    };
    assert_eq!(sent, expected_wire_body());
}

#[test]
fn produce_reports_a_refused_publish_as_the_broker_answered_when_forbidden() {
    let server = MockServer::start();
    let refused = server.mock(|when, then| {
        when.method("POST")
            .path(EVENTS_PATH)
            .header("authorization", BEARER);
        then.status(403)
            .header("content-type", "application/problem+json")
            .body(FORBIDDEN);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "produce",
            "--data",
            BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(4));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), FORBIDDEN_LINE);
    assert_eq!(refused.calls(), 1);
}

#[test]
fn produce_reports_a_refused_publish_as_the_broker_answered_when_the_type_is_unknown() {
    let server = MockServer::start();
    let refused = server.mock(|when, then| {
        when.method("POST")
            .path(EVENTS_PATH)
            .header("authorization", BEARER);
        then.status(404)
            .header("content-type", "application/problem+json")
            .body(UNKNOWN_TYPE);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "produce",
            "--data",
            BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), UNKNOWN_TYPE_LINE);
    assert_eq!(refused.calls(), 1);
}

#[test]
fn produce_refuses_a_read_only_member_before_any_request() {
    let server = MockServer::start();
    let publish = server.mock(|when, then| {
        when.any_request();
        then.status(202).body("{}");
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "produce",
            "--data",
            READ_ONLY_BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), READ_ONLY_LINE);
    assert_eq!(publish.calls(), 0);
}

/// The event type the pipe cases' bodies carry, the one the type read lists.
const PIPE_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");
/// The subject type the pipe cases' bodies carry.
const PIPE_SUBJECT_TYPE: &str = gts_id!("gts.example.finance.report.subject.v1~");

/// The event-types route the pipe's type read asks.
const EVENT_TYPES_PATH: &str = "/event-broker/v1/event-types";
/// The batch publish route the pipe form asks.
const BATCH_PATH: &str = "/event-broker/v1/events:batch";

/// The event-types page the broker answers the type read with: the type and
/// the topic its `topic` trait names, one page.
const TYPES_BODY: &str = concat!(
    r#"{"items":[{"id":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""topic":"gts.cf.core.events.topic.v1~example.finance.reports.topic.v1","description":null,"#,
    r#""allowed_subject_types":[],"partition_key":"/subject","data_schema":{}}],"#,
    r#""page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#
);

/// An empty event-types page: the broker does not report the type.
const EMPTY_TYPES_BODY: &str =
    r#"{"items":[],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;

/// The `-o`-less run's failure line for a locally refused pipe line: the S1
/// error object names the line, the rule and the re-run line.
const LOCAL_REFUSAL_LINE: &str = concat!(
    r#"{"error":{"category":"invalid_argument","status":null,"code":null,"#,
    r#""detail":"line 101: the event body is not valid JSON; re-run from line 101","#,
    r#""resource_type":null,"resource_name":null}}"#,
    "\n",
);

/// The stderr of a run whose second batch the broker refused: the refused
/// range with the re-run line, then the S1 error object of the refusal.
const REFUSED_BATCH_STDERR: &str = concat!(
    "eventctl: lines 101-150 were refused by the broker and are not stored; \
     re-run from line 101\n",
    r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
    r#""detail":"You do not have permission to perform this operation","#,
    r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
    "\n",
);

/// The stderr of a run whose only batch the broker refused with the unknown
/// type's 404: the refused range with the re-run line, then the S1 object.
const UNKNOWN_TYPE_BATCH_STDERR: &str = concat!(
    "eventctl: lines 1-2 were refused by the broker and are not stored; \
     re-run from line 1\n",
    r#"{"error":{"category":"not_found","status":404,"code":null,"#,
    r#""detail":"event type is not registered or not loaded yet","#,
    r#""resource_type":null,"resource_name":null}}"#,
    "\n",
);

/// One pipe line: a valid body with the required members only.
fn pipe_line(subject: u64) -> String {
    format!(
        r#"{{"type":"{PIPE_TYPE}","subject":"r-{subject}","subject_type":"{PIPE_SUBJECT_TYPE}"}}"#
    )
}

/// `n` pipe lines, each terminated.
fn pipe_lines(n: u64) -> String {
    (1..=n).map(pipe_line).collect::<Vec<_>>().join("\n") + "\n"
}

/// Runs `eventctl produce` with `args`, `stdin` on its standard input and
/// only `env` set, and returns its output. The stdin pipe closes once the
/// lines are written, so the run reads to its end.
fn run_pipe(args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Output {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = match eventctl(args, env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => panic!("eventctl did not start: {error}"),
    };
    let Some(mut pipe) = child.stdin.take() else {
        panic!("stdin is piped");
    };
    if let Err(error) = pipe.write_all(stdin.as_bytes()) {
        panic!("stdin is written: {error}");
    }
    drop(pipe);
    match child.wait_with_output() {
        Ok(output) => output,
        Err(error) => panic!("eventctl did not run: {error}"),
    }
}

/// Asserts the stdout of a run whose first `count` lines were accepted: one
/// compact JSON line per event, in line order, each with a minted id.
fn assert_accepted_lines(stdout: &str, count: u64) {
    let lines: Vec<&str> = stdout.lines().collect();
    let Ok(count) = usize::try_from(count) else {
        panic!("the count fits usize");
    };
    assert_eq!(lines.len(), count, "the result lines: {stdout}");
    for (index, line) in lines.iter().enumerate() {
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(line) else {
            panic!("the result line is not JSON: {line}");
        };
        assert_eq!(
            parsed["line"],
            (index + 1) as u64,
            "the result line: {line}"
        );
        assert_eq!(parsed["outcome"], "accepted", "the result line: {line}");
        assert!(
            parsed["id"]
                .as_str()
                .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok()),
            "the result line's id: {line}"
        );
    }
}

/// A broker that answers the event-types read and closes every later
/// connection before any answer: a publish whose request was already sent
/// and whose answer never came. Returns the base URL.
fn type_read_then_silent_broker(types_body: &'static str) -> String {
    use std::io::{Read, Write};

    let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) => panic!("cannot bind a loopback port: {error}"),
    };
    let address = match listener.local_addr() {
        Ok(address) => address,
        Err(error) => panic!("cannot read the bound address: {error}"),
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut head = Vec::new();
            let mut buffer = [0_u8; 8192];
            while let Ok(read) = stream.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&head);
            if request.contains("event-types") {
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{}",
                    types_body.len(),
                    types_body
                );
                let _written = stream.write_all(response.as_bytes());
            }
            // Every other request is answered by closing the connection.
        }
    });
    format!("http://{address}")
}

/// Serves `router` on a loopback port and returns the base URL.
async fn served(router: Router) -> String {
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}

/// The broker of the pipe cases, an axum server that keeps the publish
/// connection alive: the type read answers `types_body` and counts its
/// calls, and the batch route counts its calls and answers 202 until its
/// `refuse_from`th call and the `refusal_status` problem body after. Returns
/// the runtime that keeps the server alive, the base URL, the batch call
/// count and the type-read call count.
fn pipe_broker(
    types_body: &'static str,
    refuse_from: usize,
    refusal_status: u16,
    refusal_body: &'static str,
) -> (
    tokio::runtime::Runtime,
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => panic!("the test runtime did not build: {error}"),
    };
    let batches = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&batches);
    let types = Arc::new(AtomicUsize::new(0));
    let counted_types = Arc::clone(&types);
    let url = runtime.block_on(async {
        let status =
            StatusCode::from_u16(refusal_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let router = Router::new()
            .route(
                EVENT_TYPES_PATH,
                get(move || {
                    let counted = Arc::clone(&counted_types);
                    async move {
                        counted.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, types_body).into_response()
                    }
                }),
            )
            .route(
                BATCH_PATH,
                post(move || {
                    let counted = Arc::clone(&counted);
                    async move {
                        let call = counted.fetch_add(1, Ordering::SeqCst);
                        if call >= refuse_from {
                            (
                                status,
                                [("content-type", "application/problem+json")],
                                refusal_body,
                            )
                                .into_response()
                        } else {
                            (StatusCode::ACCEPTED, "{}").into_response()
                        }
                    }
                }),
            );
        served(router).await
    });
    (runtime, url, batches, types)
}

/// The batch calls the broker saw.
fn batch_calls(calls: &Arc<AtomicUsize>) -> usize {
    calls.load(Ordering::SeqCst)
}

#[test]
fn a_refused_batch_stops_the_run_and_names_its_lines() {
    let (_runtime, url, calls, types) = pipe_broker(TYPES_BODY, 1, 403, FORBIDDEN);
    let out = run_pipe(
        &["--broker", &url, "produce"],
        &pipe_lines(150),
        &valid_env(),
    );

    // The first batch (lines 1-100) was stored, its result lines written;
    // the second (lines 101-150) was refused whole, and the run stopped.
    assert_eq!(
        out.status.code(),
        Some(4),
        "the run's stderr: {}",
        text(&out.stderr)
    );
    assert_accepted_lines(text(&out.stdout), 100);
    assert_eq!(text(&out.stderr), REFUSED_BATCH_STDERR);
    assert_eq!(batch_calls(&calls), 2);
    // The type read is seen once: the directory cached it for both batches.
    assert_eq!(types.load(Ordering::SeqCst), 1);
}

#[test]
fn a_locally_refused_line_sends_the_open_batch_first() {
    let (_runtime, url, calls, _types) = pipe_broker(TYPES_BODY, usize::MAX, 403, FORBIDDEN);
    let stdin = format!("{}{{bad\n", pipe_lines(100));
    let out = run_pipe(&["--broker", &url, "produce"], &stdin, &valid_env());

    // The open batch (lines 1-100) went out before the run ended on the
    // refused line; the malformed line's value is named nowhere.
    assert_eq!(out.status.code(), Some(7));
    assert_accepted_lines(text(&out.stdout), 100);
    assert_eq!(text(&out.stderr), LOCAL_REFUSAL_LINE);
    assert!(!text(&out.stderr).contains("{bad"), "no value is quoted");
    assert_eq!(batch_calls(&calls), 1);
}

#[test]
fn an_unknown_type_exits_5_from_the_brokers_answer() {
    let (_runtime, url, calls, _types) = pipe_broker(EMPTY_TYPES_BODY, 0, 404, UNKNOWN_TYPE);
    let out = run_pipe(&["--broker", &url, "produce"], &pipe_lines(2), &valid_env());

    // The type read left the type unresolved, so the batch went out and the
    // broker's 404 is the answer: exit 5, nothing stored, the range named.
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), UNKNOWN_TYPE_BATCH_STDERR);
    assert_eq!(batch_calls(&calls), 1);
}

/// The stderr of a run whose open batch the broker refused after a locally
/// refused line: the refused range with the re-run line, the refused line's
/// own line under it, then the S1 error object of the refusal.
const REFUSED_BATCH_AFTER_A_LOCAL_REFUSAL_STDERR: &str = concat!(
    "eventctl: lines 1-50 were refused by the broker and are not stored; \
     re-run from line 1\n",
    "eventctl: line 51: the event body is not valid JSON; re-run from line 51\n",
    r#"{"error":{"category":"permission_denied","status":403,"code":null,"#,
    r#""detail":"You do not have permission to perform this operation","#,
    r#""resource_type":"gts.cf.core.events.event.v1~","resource_name":null}}"#,
    "\n",
);

#[test]
fn a_locally_refused_line_keeps_its_line_when_the_open_batch_is_refused() {
    let (_runtime, url, calls, _types) = pipe_broker(TYPES_BODY, 0, 403, FORBIDDEN);
    let stdin = format!("{}{{bad\n", pipe_lines(50));
    let out = run_pipe(&["--broker", &url, "produce"], &stdin, &valid_env());

    // The open batch (lines 1-50) went out before the run ended on the
    // refused line, and its refusal ended the run over that line: both are
    // reported, the batch refusal's exit code stands.
    assert_eq!(
        out.status.code(),
        Some(4),
        "the run's stderr: {}",
        text(&out.stderr)
    );
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        REFUSED_BATCH_AFTER_A_LOCAL_REFUSAL_STDERR
    );
    assert_eq!(batch_calls(&calls), 1);
}

/// A body whose one unknown member name carries terminal control characters
/// once JSON-decoded: ESC (a CSI and an OSC sequence) and BEL.
const CONTROL_KEY_BODY: &str = concat!(
    r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~","#,
    r#""\u001b[2K\u001b]0;title\u0007x":1}"#,
);

/// The member as the refusal renders it: every control character in the
/// body's key in its `escape_debug` form, the key's printable bytes unchanged.
const ESCAPED_MEMBER: &str = r"\u{1b}[2K\u{1b}]0;title\u{7}x";

#[test]
fn a_refused_member_name_reaches_stderr_with_its_control_characters_escaped() {
    let server = MockServer::start();
    let publish = server.mock(|when, then| {
        when.any_request();
        then.status(202).body("{}");
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            // The failure line's shape on a terminal (stdout a TTY): the
            // text line, not the JSON error object.
            "-o",
            "table",
            "produce",
            "--data",
            CONTROL_KEY_BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(publish.calls(), 0);
    assert_eq!(
        text(&out.stderr),
        format!("eventctl: the event body has no member `{ESCAPED_MEMBER}`\n"),
    );
}

#[test]
fn a_refused_pipe_line_names_its_member_with_its_control_characters_escaped() {
    let (_runtime, url, calls, _types) = pipe_broker(TYPES_BODY, usize::MAX, 403, FORBIDDEN);
    let stdin = format!("{CONTROL_KEY_BODY}\n");
    // `-o table`: the failure line's shape on a terminal (stdout a TTY).
    let out = run_pipe(
        &["--broker", &url, "-o", "table", "produce"],
        &stdin,
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(batch_calls(&calls), 0);
    assert_eq!(
        text(&out.stderr),
        format!(
            "eventctl: line 1: the event body has no member `{ESCAPED_MEMBER}`; \
             re-run from line 1\n"
        ),
    );
}

/// The `-o json` refusal of [`CONTROL_KEY_BODY`]: the object's `detail` is the
/// same escaped text the plain line carries, with the escapes' backslashes as
/// JSON escapes them.
#[test]
fn a_refused_member_names_no_control_character_in_the_json_error_object() {
    let server = MockServer::start();
    let publish = server.mock(|when, then| {
        when.any_request();
        then.status(202).body("{}");
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "produce",
            "--data",
            CONTROL_KEY_BODY,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(publish.calls(), 0);
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"invalid_argument","status":null,"code":null,"#,
            r#""detail":"the event body has no member `\\u{1b}[2K\\u{1b}]0;title\\u{7}x`","#,
            r#""resource_type":null,"resource_name":null}}"#,
            "\n",
        ),
    );
}

#[test]
fn a_transport_failure_after_the_send_reports_the_outcome_unknown() {
    let url = type_read_then_silent_broker(TYPES_BODY);
    let out = run_pipe(&["--broker", &url, "produce"], &pipe_lines(2), &valid_env());

    // The batch's request was sent and nothing answered, so the batch may
    // be stored: the run reports the unknown outcome and the line to re-run
    // from, not a refusal, and exits by the transport's own category. The
    // failure object's detail tail is the HTTP client's own transport text,
    // so it is asserted by its prefix.
    assert_eq!(
        out.status.code(),
        Some(8),
        "the run's stderr: {}",
        text(&out.stderr)
    );
    assert_eq!(text(&out.stdout), "");
    let lines: Vec<&str> = text(&out.stderr).lines().collect();
    let &[wording, failure] = lines.as_slice() else {
        panic!("two stderr lines: {:?}", text(&out.stderr));
    };
    assert_eq!(
        wording,
        "eventctl: lines 1-2 were sent and their outcome is unknown; \
         re-run from line 1 (lines 1-2 may then be stored twice)"
    );
    let Ok(failed) = serde_json::from_str::<serde_json::Value>(failure) else {
        panic!("the failure line is not an error object: {failure}");
    };
    assert_eq!(
        failed,
        serde_json::json!({
            "error": {
                "category": "service_unavailable",
                "status": null,
                "code": null,
                "detail": failed["error"]["detail"],
                "resource_type": null,
                "resource_name": null,
            }
        })
    );
    let serde_json::Value::String(detail) = &failed["error"]["detail"] else {
        panic!("the failure's detail is a string: {failure}");
    };
    assert!(
        detail.starts_with("Transport error: "),
        "the transport failure is named: {failure}"
    );
}
