//! `eventctl` ended by a termination signal, driven as a process against an
//! in-test broker whose topics route never answers.
//!
//! Unix only: the signals are sent with `kill`.
#![cfg(unix)]

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post};
use event_broker_cli::consume::EphemeralGroups;
use event_broker_cli::transport::BrokerEndpoint;
use serde_json::json;
use tempfile::TempDir;
use tokio::net::unix::pipe;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const EVENTS_PATH: &str = "/event-broker/v1/events";
const CONSUMER_GROUPS_PATH: &str = "/event-broker/v1/consumer-groups";
/// The topic the consume cases read.
const CONSUME_TOPIC: &str = "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1";
/// The type the stalled-run's events carry.
const CONSUME_TYPE: &str = "gts.cf.core.events.event.v1~example.reports.report.requested.v1~";
const CONSUME_SUBJECT_TYPE: &str = "gts.example.finance.report.subject.v1~";

/// The body the produce runs send: the three required members only, so the
/// publish is built from defaults.
const BODY: &str = r#"{"type":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~"}"#;

/// Bounds the wait for the child's topics request to reach the broker, and for
/// the child to read what [`feed_ahead`] writes: it covers the child's start
/// and its connect on loopback.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// Bounds the wait for the child to exit once the signal was sent.
const EXIT_BOUND: Duration = Duration::from_secs(2);

/// The gap between the two signals of the abandon case: long enough that the
/// run has processed the first one, short enough to keep the test quick.
const SIGNAL_GAP: Duration = Duration::from_secs(1);

/// Bounds the stalled-reader run: 2 s idle + 5 s cleanup + 1 s slack, from
/// the spawn (the first successful write lands within the first second).
const STALL_EXIT_BOUND: Duration = Duration::from_secs(8);

/// The group the stalled run's create answers; its journal file stays.
const STALL_GROUP_UUID: &str = "0193abcd-0000-7000-8000-000000000001";

/// The create, delete, event-types and subscription bodies the stalled run's
/// broker answers.
const STALL_CREATE_BODY: &str = concat!(
    r#"{"id":"gts.cf.core.events.consumer_group.v1~0193abcd-0000-7000-8000-000000000001","#,
    r#""kind":"anonymous","tenant":"00000000-0000-0000-0000-000000000002","#,
    r#""owner_principal":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","description":null,"#,
    r#""created_at":"2026-12-03T10:00:00Z"}"#
);
const STALL_TYPES_BODY: &str = concat!(
    r#"{"items":[{"id":"gts.cf.core.events.event.v1~example.reports.report.requested.v1~","#,
    r#""topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":null,"#,
    r#""allowed_subject_types":[],"partition_key":"/subject","data_schema":{}}],"#,
    r#""page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#
);
const STALL_JOIN_BODY: &str = concat!(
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
const STALL_SEEK_BODY: &str = concat!(
    r#"{"positions":{"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1":"#,
    r#"[{"partition":0,"value":0}]}}"#
);

/// The boundary the stalled run's stream frames its parts with.
const STALL_BOUNDARY: &str = "evbk-boundary";

/// The stream the stalled run reads: the opening topology frame and 2,000
/// events of about 1 KiB, more than the 64 KiB pipe buffer holds.
fn stall_frames() -> String {
    let filler = "x".repeat(700);
    let mut body = String::new();
    let part = |frame: &serde_json::Value| {
        format!("--{STALL_BOUNDARY}\r\nContent-Type: application/json\r\n\r\n{frame}\r\n")
    };
    body.push_str(&part(&json!({
        "kind": "topology",
        "topology_version": 1,
        "assigned": [
            {"topic": CONSUME_TOPIC, "partition": 0, "offset": 0, "last_examined": 0}
        ],
    })));
    for sequence in 1..=2000u32 {
        body.push_str(&part(&json!({
            "kind": "event",
            "payload": {
                "id": format!("0193abcd-0000-7000-8000-{sequence:012x}"),
                "type": CONSUME_TYPE,
                "subject_tenant": TENANT,
                "source": "orders-service",
                "subject": format!("order-{sequence}"),
                "subject_type": CONSUME_SUBJECT_TYPE,
                "subject_owner": null,
                "occurred_at": "2026-12-03T10:00:00Z",
                "trace_parent": null,
                "data": {"order_id": format!("o-{sequence}"), "filler": filler},
                "partition": 0,
                "sequence": sequence,
                "sequence_time": "2026-12-03T10:00:01Z",
            },
        })));
    }
    body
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

/// A directory that never exists. `env_clear` alone does not keep the
/// user's own config file out: with `HOME` unset, `dirs` falls back to the
/// passwd entry's home. Pointing `XDG_CONFIG_HOME` (Linux) and `HOME`
/// (macOS) here does.
fn no_config_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("eventctl-no-config-home")
}

/// Serves a broker whose topics route sends one message on the returned
/// receiver each time it is reached, then never answers; returns the base
/// URL.
async fn silent_broker() -> (String, mpsc::Receiver<()>) {
    let (reached, seen) = mpsc::channel(1);
    let router = Router::new().route(
        TOPICS_PATH,
        get(move || {
            let reached = reached.clone();
            async move {
                // The test has stopped waiting once the receiver is gone; the
                // request still never answers.
                reached.send(()).await.ok();
                std::future::pending::<()>().await;
            }
        }),
    );
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    (format!("http://{addr}"), seen)
}

/// Runs `eventctl topic list -o json` against a [`silent_broker`], sends it
/// `kill <flag>` once its request reached the broker, and returns its exit
/// code, stdout and stderr. The child is killed when it is dropped, so a
/// child that outlives a bound does not outlive the test.
async fn signalled_topic_list(flag: &str) -> (Option<i32>, String, String) {
    let (url, mut seen) = silent_broker().await;
    let spawned = Command::new(EVENTCTL)
        .args(["--broker", &url, "topic", "list", "-o", "json"])
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(valid_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let Ok(child) = spawned else {
        panic!("{flag}: eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("{flag}: eventctl has no pid");
    };

    let Ok(Some(())) = tokio::time::timeout(REQUEST_BOUND, seen.recv()).await else {
        panic!("{flag}: the topics request did not reach the broker");
    };
    let sent = std::process::Command::new("kill")
        .args([flag, &pid.to_string()])
        .status();
    let Ok(sent) = sent else {
        panic!("{flag}: kill did not start");
    };
    assert!(sent.success(), "{flag}: kill failed");

    let Ok(finished) = tokio::time::timeout(EXIT_BOUND, child.wait_with_output()).await else {
        panic!(
            "{flag}: eventctl did not exit within {} s of the signal",
            EXIT_BOUND.as_secs()
        );
    };
    let Ok(out) = finished else {
        panic!("{flag}: cannot wait for eventctl");
    };
    let Ok(stdout) = String::from_utf8(out.stdout) else {
        panic!("{flag}: stdout is not UTF-8");
    };
    let Ok(stderr) = String::from_utf8(out.stderr) else {
        panic!("{flag}: stderr is not UTF-8");
    };
    (out.status.code(), stdout, stderr)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_a_read_command_whose_request_never_answers() {
    let mut ended = Vec::new();
    for flag in ["-INT", "-TERM", "-HUP"] {
        let (code, stdout, stderr) = signalled_topic_list(flag).await;
        ended.push((flag, code, stdout, stderr));
    }

    assert_eq!(
        ended,
        [
            ("-INT", Some(130), String::new(), String::new()),
            ("-TERM", Some(143), String::new(), String::new()),
            ("-HUP", Some(129), String::new(), String::new()),
        ]
    );
}

/// Serves a broker whose events route signals each publish it receives on the
/// returned receiver, then holds the request until the test answers the
/// returned sender; returns the base URL. An answered publish answers 202.
async fn gated_publish_broker() -> (String, mpsc::Receiver<()>, oneshot::Sender<()>) {
    let (reached, seen) = mpsc::channel(1);
    let (release, hold) = oneshot::channel();
    let hold = Arc::new(tokio::sync::Mutex::new(hold));
    let router = Router::new().route(
        EVENTS_PATH,
        post(move || {
            let reached = reached.clone();
            let hold = Arc::clone(&hold);
            async move {
                reached.send(()).await.ok();
                let mut gate = hold.lock().await;
                // The test answers to let the publish finish; until then the
                // request stays held. A `oneshot::Receiver` is awaited
                // directly, as the future it is; a dropped sender (the test
                // ended without answering) reads as an error and is ignored.
                let _answer = (&mut *gate).await;
                (StatusCode::ACCEPTED, "{}")
            }
        }),
    );
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    (format!("http://{addr}"), seen, release)
}

/// Spawns `eventctl produce --data <body> -o json` against `url` with piped
/// output; the child is killed when the handle is dropped, so a child that
/// outlives a bound does not outlive the test.
fn spawned_produce(url: &str, body: &str) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args(["--broker", url, "-o", "json", "produce", "--data", body])
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(valid_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Sends `flag` to `pid`.
fn kill(flag: &str, pid: u32) {
    let sent = std::process::Command::new("kill")
        .args([flag, &pid.to_string()])
        .status();
    let Ok(sent) = sent else {
        panic!("{flag}: kill did not start");
    };
    assert!(sent.success(), "{flag}: kill failed");
}

/// Waits for `child` within [`EXIT_BOUND`] and returns its exit code, stdout
/// and stderr.
async fn exited(child: tokio::process::Child, label: &str) -> (Option<i32>, String, String) {
    let Ok(finished) = tokio::time::timeout(EXIT_BOUND, child.wait_with_output()).await else {
        panic!(
            "{label}: eventctl did not exit within {} s",
            EXIT_BOUND.as_secs()
        );
    };
    let Ok(out) = finished else {
        panic!("{label}: cannot wait for eventctl");
    };
    let Ok(stdout) = String::from_utf8(out.stdout) else {
        panic!("{label}: stdout is not UTF-8");
    };
    let Ok(stderr) = String::from_utf8(out.stderr) else {
        panic!("{label}: stderr is not UTF-8");
    };
    (out.status.code(), stdout, stderr)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_lets_the_publish_finish_and_exits_130() {
    let (url, mut reached, release) = gated_publish_broker().await;
    let Ok(child) = spawned_produce(&url, BODY).spawn() else {
        panic!("eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };

    let Ok(Some(())) = tokio::time::timeout(REQUEST_BOUND, reached.recv()).await else {
        panic!("the publish did not reach the broker");
    };
    kill("-INT", pid);
    // The gap keeps the kill ahead of the release: the signal is in the
    // child's hands before the publish can finish, so the race the test
    // proves is the one its name states.
    tokio::time::sleep(SIGNAL_GAP).await;
    let Ok(()) = release.send(()) else {
        panic!("the publish gate is gone");
    };
    let (code, stdout, stderr) = exited(child, "-INT").await;

    assert_eq!(code, Some(130));
    // The outcome was known, so the result line is on stdout; the id is the
    // builder's minted one, so only the line's shape is asserted.
    let Ok(line) = serde_json::from_str::<serde_json::Value>(stdout.trim_end()) else {
        panic!("stdout is not one JSON object: {stdout}");
    };
    assert_eq!(line["outcome"], "accepted");
    assert!(
        line["id"]
            .as_str()
            .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
    );
    assert!(stdout.ends_with('\n'));
    assert_eq!(stderr, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_interrupt_abandons_the_publish_and_exits_130() {
    let (url, mut reached, _release) = gated_publish_broker().await;
    let Ok(child) = spawned_produce(&url, BODY).spawn() else {
        panic!("eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };

    let Ok(Some(())) = tokio::time::timeout(REQUEST_BOUND, reached.recv()).await else {
        panic!("the publish did not reach the broker");
    };
    kill("-INT", pid);
    tokio::time::sleep(SIGNAL_GAP).await;
    kill("-INT", pid);
    let (code, stdout, stderr) = exited(child, "-INT").await;

    assert_eq!(code, Some(130));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "eventctl: the event's outcome is unknown; re-running may store it twice\n"
    );
}

/// Serves a broker whose group-create route signals each request then never
/// answers, and whose delete route counts its requests; returns the base
/// URL, the create arrivals, and the delete count.
async fn pending_create_broker() -> (String, mpsc::Receiver<()>, Arc<AtomicUsize>) {
    let (reached, seen) = mpsc::channel(1);
    let deletes = Arc::new(AtomicUsize::new(0));
    let delete_count = Arc::clone(&deletes);
    let router = Router::new()
        .route(
            CONSUMER_GROUPS_PATH,
            post(move || {
                let reached = reached.clone();
                async move {
                    // The test has stopped waiting once the receiver is gone;
                    // the request still never answers.
                    reached.send(()).await.ok();
                    std::future::pending::<()>().await;
                }
            }),
        )
        .route(
            "/event-broker/v1/consumer-groups/{id}",
            delete(move || {
                let deletes = Arc::clone(&delete_count);
                async move {
                    deletes.fetch_add(1, Ordering::Relaxed);
                    StatusCode::NO_CONTENT
                }
            }),
        );
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    (format!("http://{addr}"), seen, deletes)
}

/// Spawns `eventctl consume --topic <topic>` against `url` with piped
/// output; the child is killed when the handle is dropped.
fn spawned_consume(url: &str) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args(["--broker", url, "consume", "--topic", CONSUME_TOPIC])
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(valid_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_a_consume_still_preparing() {
    let (url, mut reached, deletes) = pending_create_broker().await;
    let Ok(child) = spawned_consume(&url).spawn() else {
        panic!("eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };

    let Ok(Some(())) = tokio::time::timeout(REQUEST_BOUND, reached.recv()).await else {
        panic!("the create request did not reach the broker");
    };
    kill("-INT", pid);
    let (code, stdout, stderr) = exited(child, "-INT").await;

    assert_eq!(code, Some(130));
    assert_eq!(stdout, "");
    assert_eq!(stderr, "");
    assert_eq!(deletes.load(Ordering::Relaxed), 0);
}

/// Serves the broker a stalled-reader run reads: the group create, the
/// delete, the event types, the subscription (JOIN, seek, LEAVE) and a
/// delivery stream that sends the opening topology frame and 2,000 events at
/// once, then holds. Returns the base URL.
async fn stall_broker() -> String {
    let frames = std::sync::Arc::new(stall_frames());
    let stream_frames = Arc::clone(&frames);
    let router = Router::new()
        .route(
            CONSUMER_GROUPS_PATH,
            post(move || async move { (StatusCode::OK, STALL_CREATE_BODY).into_response() }),
        )
        .route(
            "/event-broker/v1/consumer-groups/{id}",
            delete(move || async move { StatusCode::NO_CONTENT }),
        )
        .route(
            "/event-broker/v1/event-types",
            get(move || async move { (StatusCode::OK, STALL_TYPES_BODY).into_response() }),
        )
        .route(
            "/event-broker/v1/subscriptions",
            post(move || async move { (StatusCode::CREATED, STALL_JOIN_BODY).into_response() }),
        )
        .route(
            "/event-broker/v1/subscriptions/{id}",
            post(move || async move { (StatusCode::OK, STALL_SEEK_BODY).into_response() })
                .delete(move || async move { StatusCode::NO_CONTENT }),
        )
        .route(
            "/event-broker/v1/events:stream",
            get(move || {
                let frames = Arc::clone(&stream_frames);
                async move {
                    match Response::builder()
                        .header(
                            axum::http::header::CONTENT_TYPE,
                            format!("multipart/mixed; boundary={STALL_BOUNDARY}"),
                        )
                        .body(axum::body::Body::from((*frames).clone()))
                    {
                        Ok(response) => response,
                        Err(error) => panic!("the stalled stream response builds: {error}"),
                    }
                }
            }),
        );
    let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
        panic!("cannot bind a loopback port");
    };
    let Ok(addr) = listener.local_addr() else {
        panic!("cannot read the bound address");
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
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

/// Spawns `eventctl consume` against `url` with piped output and the journal
/// at `data_home`; the child is killed when the handle is dropped.
fn spawned_stall(url: &str, data_home: &Path) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args([
            "--broker",
            url,
            "consume",
            "--topic",
            CONSUME_TOPIC,
            "--from",
            "start",
            "--idle-timeout",
            "2s",
        ])
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        // macOS ignores `XDG_DATA_HOME`: the journal follows `HOME` there.
        .env(
            "HOME",
            if cfg!(target_os = "macos") {
                data_home.to_path_buf()
            } else {
                no_config_home()
            },
        )
        .env("XDG_DATA_HOME", data_home.display().to_string())
        .envs(valid_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// A reader that never reads must not hold the exit: the writes block, the
/// idle timeout still ends the run, and the 5 s cleanup bound cuts the
/// blocked consumer stop before the group delete, so the journal file stays
/// for the next run's sweep and stderr names the group. Margin: 2 s idle +
/// 5 s cleanup + 1 s slack, from the spawn.
#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_stdout_reader_does_not_hold_the_exit() {
    let url = stall_broker().await;
    let Ok(data) = TempDir::new() else {
        panic!("the temp dir is created");
    };
    let Ok(mut child) = spawned_stall(&url, data.path()).spawn() else {
        panic!("eventctl did not start");
    };
    // stdout stays a never-read pipe: its write blocks, and that blocked
    // write is what the idle timeout and the cleanup bound must not wait
    // for. stderr is taken so it can be read after the exit.
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");

    let started = tokio::time::Instant::now();
    let Ok(Ok(status)) = tokio::time::timeout(STALL_EXIT_BOUND, child.wait()).await else {
        panic!(
            "eventctl did not exit within {} s",
            STALL_EXIT_BOUND.as_secs()
        );
    };
    let mut stderr_bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stderr_pipe, &mut stderr_bytes)
        .await
        .expect("stderr is read");
    let Ok(stderr) = String::from_utf8(stderr_bytes) else {
        panic!("stderr is not UTF-8");
    };

    assert_eq!(status.code(), Some(0));
    assert!(
        stderr.contains(STALL_GROUP_UUID),
        "the group id is named: {stderr}"
    );
    let Ok(endpoint) = BrokerEndpoint::parse(&url) else {
        panic!("the broker url parses");
    };
    let journal = EphemeralGroups::dir_for(
        &data_dir(data.path()),
        &format!("--broker {endpoint} {SUBJECT}"),
    );
    let kept: Vec<String> = std::fs::read_dir(&journal)
        .expect("the journal dir exists")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(kept, vec![STALL_GROUP_UUID.to_owned()]);
    assert!(
        started.elapsed() <= STALL_EXIT_BOUND,
        "the exit came within the bound"
    );
}

/// How long the idle produce run waits before the signal: on an idle machine
/// the child's start (resolve, client build) is bounded well below it, so the
/// signal lands on the loop waiting for the first line; a machine under load
/// can push the start past it, and the scenario that then reads no exit code
/// discards the attempt instead of failing on it.
const SIGNAL_AT: Duration = Duration::from_secs(1);

/// How many times the stdin-waits scenario spawns the child and sends the
/// signal. The child makes no request before the first line, so nothing in
/// its output marks the handler as armed; a signal that lands before it is
/// killed by the default disposition and leaves no exit code, so that
/// attempt says nothing about the scenario and is discarded, fresh spawn
/// included. Every other wrong outcome (a real exit code that is not the
/// expected one, an empty-stdout or empty-stderr mismatch, the exit bound
/// exceeded) fails on its first occurrence: a genuine bug fails every
/// attempt the same way, so retrying cannot mask it.
///
/// Margin: 5 attempts x about 6 s worst case each (the 1 s [`SIGNAL_AT`]
/// wait plus the 5 s [`PRODUCE_EXIT_BOUND`] teardown bound) is about 30 s,
/// inside the coverage lane's per-test budget with margin; the pre-arming
/// window is the child's process start, milliseconds wide, so one retry is
/// near-certain to land and five is generous.
const SIGNAL_ATTEMPTS: usize = 5;

/// Bounds the wait for the child to exit once the signal was sent to an
/// idle or a stalled produce run: the run ends at once, the bound covers the
/// teardown.
const PRODUCE_EXIT_BOUND: Duration = Duration::from_secs(5);

/// Bounds the wait for the produce signal cases' batch route to be reached.
const BATCH_BOUND: Duration = Duration::from_secs(10);

/// How long the stalled run waits after the eighth batch, so the result
/// write the signal lands on is the blocked one.
const STALL_SETTLE: Duration = Duration::from_millis(500);

/// The event-types route the pipe's type read asks.
const EVENT_TYPES_PATH: &str = "/event-broker/v1/event-types";
/// The batch publish route the pipe form asks.
const BATCH_PATH: &str = "/event-broker/v1/events:batch";

/// The stderr line the abandoned publish leaves, `eventctl: ` prefix
/// included.
const ABANDONED_LINE: &str = "eventctl: lines 1-2 were sent and their outcome is unknown; \
                              re-run from line 1 (lines 1-2 may then be stored twice)\n";

/// The type of the pipe line whose push closes the batch before it: its topic
/// is not [`CONSUME_TYPE`]'s.
const WITHDRAWN_TYPE: &str = "gts.cf.core.events.event.v1~example.reports.report.withdrawn.v1~";
/// The event-types page the broker answers the read of [`WITHDRAWN_TYPE`]
/// with.
const WITHDRAWN_TYPES_BODY: &str = concat!(
    r#"{"items":[{"id":"gts.cf.core.events.event.v1~example.reports.report.withdrawn.v1~","#,
    r#""topic":"gts.cf.core.events.topic.v1~example.finance.withdrawals.topic.v1","description":null,"#,
    r#""allowed_subject_types":[],"partition_key":"/subject","data_schema":{}}],"#,
    r#""page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#
);

/// An event-types route that answers the read of [`WITHDRAWN_TYPE`] at once
/// and holds the first read of [`CONSUME_TYPE`] until `opened` is answered.
fn held_type_reads(opened: oneshot::Receiver<()>) -> MethodRouter {
    let opened = Arc::new(tokio::sync::Mutex::new(Some(opened)));
    get(move |Query(query): Query<HashMap<String, String>>| {
        let opened = Arc::clone(&opened);
        async move {
            let filter = query.get("$filter").cloned().unwrap_or_default();
            if filter == format!("id eq '{WITHDRAWN_TYPE}'") {
                return WITHDRAWN_TYPES_BODY;
            }
            let first = opened.lock().await.take();
            if let Some(first) = first {
                first.await.ok();
            }
            STALL_TYPES_BODY
        }
    })
}

/// The bytes of the blank line [`feed_ahead`] ends with: more than the OS
/// pipe (64 KiB) and one read of the child (8 KiB) hold together.
const BLANK_TAIL_BYTES: usize = 256 * 1024;

/// Writes `lines` and one long blank line to the child's stdin, then opens
/// `gate`, the one that holds the type read of the first line, and closes the
/// stdin.
///
/// The child takes the blank line's bytes only after it has queued every line
/// before it, and the blank line itself queues nothing. So when the gate opens,
/// the last of `lines` waits in the child's queue and is taken before the open
/// batch's linger deadline is looked at.
///
/// Exactly one line may follow the held one. The queue has room for one: with
/// two, the child stops reading and [`REQUEST_BOUND`] ends the write, so the
/// test fails.
async fn feed_ahead(mut stdin: tokio::process::ChildStdin, lines: &str, gate: oneshot::Sender<()>) {
    use tokio::io::AsyncWriteExt;
    let input = format!("{lines}{}\n", " ".repeat(BLANK_TAIL_BYTES));
    let Ok(Ok(())) = tokio::time::timeout(REQUEST_BOUND, stdin.write_all(input.as_bytes())).await
    else {
        panic!("the child did not read its input within the bound");
    };
    gate.send(()).ok();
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

/// Spawns `eventctl produce` against `url` with piped output and its stdin
/// piped; the child is killed when the handle is dropped.
fn spawned_pipe(url: &str) -> Command {
    let mut command = Command::new(EVENTCTL);
    command
        .args(["--broker", url, "produce"])
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(valid_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Feeds `lines` to the child's stdin from its own task: a run that stops
/// consuming (a blocked stdout write holds the loop) must not hold the test.
/// The write's failure once the child is gone is dropped.
fn feed(stdin: tokio::process::ChildStdin, lines: String) {
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let mut stdin = stdin;
        let _written = stdin.write_all(lines.as_bytes()).await;
        let _closed = stdin.shutdown().await;
    });
}

/// `n` valid pipe lines, each terminated.
fn pipe_lines(n: u64) -> String {
    let mut lines = String::new();
    for _ in 0..n {
        lines.push_str(BODY);
        lines.push('\n');
    }
    lines
}

// Margin: no line is ever written, so the run makes no request and waits on
// the line mailbox; the signal is sent SIGNAL_AT after the spawn, which on
// an idle machine is past the child's start, and PRODUCE_EXIT_BOUND covers
// only the teardown. The blocking stdin read must not hold the exit. Nothing
// the child does before the first line marks the handler as armed, so a
// signal that lands before it is not an outcome: the attempt (no exit code)
// is discarded and the scenario starts again with a fresh spawn, at most
// SIGNAL_ATTEMPTS times; any other wrong outcome fails at once.
//
// The test holds the child's stdin open until the child has exited:
// `wait_with_output` closes a stdin it still owns, and an end of input that
// reaches the child beside the signal can end the run as a finished pipe
// (exit 0) before the signal arrives, which is not the scenario named here.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_produce_while_stdin_waits() {
    for attempt in 1..=SIGNAL_ATTEMPTS {
        let Ok(mut child) = spawned_pipe("http://127.0.0.1:1").spawn() else {
            panic!("eventctl did not start");
        };
        let Some(pid) = child.id() else {
            panic!("eventctl has no pid");
        };
        let Some(stdin) = child.stdin.take() else {
            panic!("eventctl has no stdin pipe");
        };

        tokio::time::sleep(SIGNAL_AT).await;
        kill("-INT", pid);
        let waited = tokio::time::timeout(PRODUCE_EXIT_BOUND, child.wait_with_output()).await;
        drop(stdin);
        let Ok(finished) = waited else {
            panic!(
                "eventctl did not exit within {} s of the signal",
                PRODUCE_EXIT_BOUND.as_secs()
            );
        };
        let Ok(out) = finished else {
            panic!("cannot wait for eventctl");
        };

        if out.status.code().is_none() {
            eprintln!(
                "attempt {attempt}/{SIGNAL_ATTEMPTS} discarded: the signal \
                 landed before the handler armed (no exit code)"
            );
            continue;
        }
        let Ok(stdout) = String::from_utf8(out.stdout) else {
            panic!("stdout is not UTF-8");
        };
        let Ok(stderr) = String::from_utf8(out.stderr) else {
            panic!("stderr is not UTF-8");
        };

        assert_eq!(out.status.code(), Some(130));
        assert_eq!(stdout, "");
        assert_eq!(stderr, "");
        return;
    }

    panic!(
        "all {SIGNAL_ATTEMPTS} attempts were discarded: the signal never \
         landed on an armed handler"
    );
}

// Margin: `feed_ahead` puts both lines into the one batch, however slowly the
// child reads. The batch route never answers, so the first signal only arms the
// finish and the run is still alive SIGNAL_GAP after it; the second signal
// abandons, and EXIT_BOUND (2 s) covers the end from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_interrupt_abandons_a_pipes_publish_and_exits_130() {
    let (reached, mut seen) = mpsc::channel(1);
    let (gate, opened) = oneshot::channel();
    let url = served(
        Router::new()
            .route(EVENT_TYPES_PATH, held_type_reads(opened))
            .route(
                BATCH_PATH,
                post(move || {
                    let reached = reached.clone();
                    async move {
                        // The test has stopped waiting once the receiver is
                        // gone; the publish still never answers.
                        reached.send(()).await.ok();
                        std::future::pending::<()>().await;
                        (StatusCode::ACCEPTED, "{}")
                    }
                }),
            ),
    )
    .await;
    let Ok(mut child) = spawned_pipe(&url).spawn() else {
        panic!("eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };
    feed_ahead(
        child.stdin.take().expect("stdin is piped"),
        &pipe_lines(2),
        gate,
    )
    .await;

    let Ok(Some(())) = tokio::time::timeout(BATCH_BOUND, seen.recv()).await else {
        panic!("the batch publish did not reach the broker");
    };
    kill("-INT", pid);
    tokio::time::sleep(SIGNAL_GAP).await;
    let Ok(None) = child.try_wait() else {
        panic!("the run ended on the first signal before the second");
    };
    kill("-INT", pid);
    let (code, stdout, stderr) = exited(child, "-INT").await;

    assert_eq!(code, Some(130));
    assert_eq!(stdout, "");
    assert_eq!(stderr, ABANDONED_LINE);
}

// Margin: 2,000 result lines of about 80 bytes are about 160 KiB, past the
// 64 KiB pipe buffer, so a result write blocks before the run can end. The
// broker having seen eight batch publishes puts the results written within a
// few KiB of the buffer, so the next batch's report is the blocked write;
// the settle of SETTLE covers its start, and PRODUCE_EXIT_BOUND (5 s) covers
// the end from the signal sent there.
#[tokio::test(flavor = "multi_thread")]
async fn a_pipes_stalled_stdout_reader_does_not_hold_the_exit() {
    let batches = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&batches);
    let url = served(
        Router::new()
            .route(
                EVENT_TYPES_PATH,
                get(move || async move { (StatusCode::OK, STALL_TYPES_BODY).into_response() }),
            )
            .route(
                BATCH_PATH,
                post(move || {
                    let counted = Arc::clone(&counted);
                    async move {
                        counted.fetch_add(1, Ordering::Relaxed);
                        (StatusCode::ACCEPTED, "{}")
                    }
                }),
            ),
    )
    .await;
    let Ok(mut child) = spawned_pipe(&url).spawn() else {
        panic!("eventctl did not start");
    };
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };
    // stdout stays a never-read pipe: its write is what must not hold the
    // exit. stderr is taken so it can be read after the exit.
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    feed(
        child.stdin.take().expect("stdin is piped"),
        pipe_lines(2000),
    );

    let Ok(()) = tokio::time::timeout(BATCH_BOUND, async {
        while batches.load(Ordering::Relaxed) < 8 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    else {
        panic!("the eighth batch did not reach the broker within the bound");
    };
    tokio::time::sleep(STALL_SETTLE).await;
    kill("-INT", pid);
    let Ok(finished) = tokio::time::timeout(PRODUCE_EXIT_BOUND, child.wait()).await else {
        panic!(
            "eventctl did not exit within {} s of the signal",
            PRODUCE_EXIT_BOUND.as_secs()
        );
    };
    let Ok(status) = finished else {
        panic!("cannot wait for eventctl");
    };
    let mut stderr_bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stderr_pipe, &mut stderr_bytes)
        .await
        .expect("stderr is read");
    let Ok(stderr) = String::from_utf8(stderr_bytes) else {
        panic!("stderr is not UTF-8");
    };

    assert_eq!(status.code(), Some(130));
    // The signal ends the run wherever it landed: the lines read and not
    // sent are named, unless it landed before any line was read.
    assert!(
        stderr.is_empty()
            || (stderr.starts_with("eventctl: lines ")
                && stderr.contains(" were read and not sent; re-run from line ")),
        "the unsent lines are named: {stderr}"
    );
}

/// A pipe that takes no further byte: its write end for a child's stdout, its
/// read end, and the bytes that fill it.
async fn full_stdout_pipe() -> (Stdio, pipe::Receiver, String) {
    let Ok((sender, receiver)) = pipe::pipe() else {
        panic!("cannot create a pipe");
    };
    let block = ".".repeat(4096);
    let mut filler = String::new();
    let Ok(()) = sender.writable().await else {
        panic!("the empty pipe is not writable");
    };
    loop {
        match sender.try_write(block.as_bytes()) {
            Ok(written) => filler.push_str(&block[..written]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("the pipe is not filled: {error}"),
        }
    }
    let Ok(fd) = sender.into_blocking_fd() else {
        panic!("cannot make the write end blocking");
    };
    (Stdio::from(fd), receiver, filler)
}

// Margin: the child's stdout is full before the child starts, so any result
// line blocks. `feed_ahead` puts line 2 into the child's queue, and its topic is
// not line 1's: its push closes the batch of line 1 and leaves line 2 open while
// that batch's request is held. SIGNAL_GAP keeps the kill ahead of the release,
// so the signal is what the publish's wait sees, and PRODUCE_EXIT_BOUND (5 s)
// covers the end from the release. A report written after the answer would block
// on the full pipe and hold the exit past the bound.
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_publish_after_a_signal_does_not_write_to_a_stalled_stdout() {
    let (reached, mut seen) = mpsc::channel(1);
    let (gate, opened) = oneshot::channel();
    let (release, hold) = oneshot::channel::<()>();
    let hold = Arc::new(tokio::sync::Mutex::new(Some(hold)));
    let url = served(
        Router::new()
            .route(EVENT_TYPES_PATH, held_type_reads(opened))
            .route(
                BATCH_PATH,
                post(move || {
                    let reached = reached.clone();
                    let hold = Arc::clone(&hold);
                    async move {
                        reached.send(()).await.ok();
                        let first = hold.lock().await.take();
                        if let Some(first) = first {
                            // A dropped sender (the test ended without
                            // answering) reads as an error and is ignored.
                            first.await.ok();
                        }
                        (StatusCode::ACCEPTED, "{}")
                    }
                }),
            ),
    )
    .await;
    let (stdout, mut stdout_pipe, filler) = full_stdout_pipe().await;
    let mut command = spawned_pipe(&url);
    command.stdout(stdout);
    let Ok(mut child) = command.spawn() else {
        panic!("eventctl did not start");
    };
    // The command still holds the pipe's write end: the read to the end below
    // returns only once every write end is closed.
    drop(command);
    let Some(pid) = child.id() else {
        panic!("eventctl has no pid");
    };
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    feed_ahead(
        child.stdin.take().expect("stdin is piped"),
        &format!("{BODY}\n{}\n", BODY.replace(CONSUME_TYPE, WITHDRAWN_TYPE)),
        gate,
    )
    .await;

    let Ok(Some(())) = tokio::time::timeout(BATCH_BOUND, seen.recv()).await else {
        panic!("the batch publish did not reach the broker");
    };
    kill("-INT", pid);
    tokio::time::sleep(SIGNAL_GAP).await;
    let Ok(()) = release.send(()) else {
        panic!("the publish gate is gone");
    };
    let Ok(finished) = tokio::time::timeout(PRODUCE_EXIT_BOUND, child.wait()).await else {
        panic!(
            "eventctl did not exit within {} s of the answer",
            PRODUCE_EXIT_BOUND.as_secs()
        );
    };
    let Ok(status) = finished else {
        panic!("cannot wait for eventctl");
    };
    let mut stderr = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stderr_pipe, &mut stderr)
        .await
        .expect("stderr is read");
    let mut stdout = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stdout_pipe, &mut stdout)
        .await
        .expect("stdout is read");

    assert_eq!(status.code(), Some(130));
    assert_eq!(
        stdout.strip_prefix(&filler),
        Some(""),
        "the child wrote no result line"
    );
    assert_eq!(
        stderr,
        "eventctl: lines 2-2 were read and not sent; re-run from line 2\n"
    );
}
