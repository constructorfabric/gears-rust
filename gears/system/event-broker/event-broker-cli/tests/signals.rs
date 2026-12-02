//! `eventctl` ended by a termination signal, driven as a process against an
//! in-test broker whose topics route never answers.
//!
//! Unix only: the signals are sent with `kill`.
#![cfg(unix)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use tokio::process::Command;
use tokio::sync::mpsc;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const TOPICS_PATH: &str = "/event-broker/v1/topics";

/// Bounds the wait for the child's topics request to reach the broker: it
/// covers the child's start and its connect on loopback.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// Bounds the wait for the child to exit once the signal was sent.
const EXIT_BOUND: Duration = Duration::from_secs(2);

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
