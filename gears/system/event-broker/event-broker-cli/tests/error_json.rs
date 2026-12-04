//! `eventctl -o json` failing with the JSON error object, driven as a process
//! against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the plumbing in `eventctl`), then asserts the exit
//! code, stdout and stderr whole.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const BEARER: &str = "Bearer cli-test-token";

/// A 503 problem body. The SDK reads a canonical `service_unavailable` back
/// as a transport error, so the object carries no status.
const UNAVAILABLE_PROBLEM: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~","title":"Service Unavailable","status":503,"detail":"no ingest instance is reachable","context":{}}"#;

/// A 404 problem body naming the topic it refuses, as the broker stamps it.
const NOT_FOUND_PROBLEM: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~","title":"Not Found","status":404,"detail":"no topic answers","context":{"resource_type":"gts.cf.core.events.topic.v1~","resource_name":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#;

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

/// Runs `eventctl` with only `env` set and returns its output.
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let started = Command::new(EVENTCTL)
        .args(args)
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home())
        .envs(env.iter().copied())
        .output();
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
fn a_503_problem_has_no_status() {
    let server = MockServer::start();
    // The mock's call count is the SDK retry policy's business, not this
    // object's, so it is not asserted.
    let _refused = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(503)
            .header("content-type", "application/problem+json")
            .body(UNAVAILABLE_PROBLEM);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "topic",
            "list",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(8));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
            r#""detail":"no ingest instance is reachable","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
}

#[test]
fn a_404_refusal_names_the_resource() {
    let server = MockServer::start();
    let refused = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(404)
            .header("content-type", "application/problem+json")
            .body(NOT_FOUND_PROBLEM);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "topic",
            "list",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"not_found","status":404,"code":null,"#,
            r#""detail":"no topic answers","resource_type":"gts.cf.core.events.topic.v1~","#,
            r#""resource_name":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#,
            "\n"
        )
    );
    assert_eq!(refused.calls(), 1);
}

#[test]
fn a_usage_error_is_an_object_on_a_pipe() {
    let out = run(&["-o", "json", "topic", "list"], &valid_env());

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no broker: "#,
            r#"pass --broker, set EVENTCTL_BROKER or select a context with a broker","#,
            r#""resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
}

/// With `-o table` a broker failure keeps the plain line, byte for byte.
#[test]
fn a_table_run_keeps_the_broker_plain_line() {
    let server = MockServer::start();
    let refused = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(404)
            .header("content-type", "application/problem+json")
            .body(NOT_FOUND_PROBLEM);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "table",
            "topic",
            "list",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        "eventctl: not_found (404): no topic answers\n"
    );
    assert_eq!(refused.calls(), 1);
}

/// With `-o table` the failure keeps the plain line, byte for byte.
#[test]
fn a_table_run_keeps_the_plain_line() {
    let out = run(&["-o", "table", "topic", "list"], &valid_env());

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        "eventctl: no broker: pass --broker, set EVENTCTL_BROKER or select a context with a broker\n"
    );
}
