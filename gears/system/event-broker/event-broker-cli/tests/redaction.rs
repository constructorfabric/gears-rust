//! `eventctl --debug` writing one stderr line per SDK call and never the
//! credential, driven as a process against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the platform plumbing in `eventctl`), then asserts
//! the exit code, stdout and stderr whole; the debug line's elapsed time is
//! the one field asserted by prefix, as it is wall-clock time.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;
use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOPICS_PATH: &str = "/event-broker/v1/topics";
/// The bearer the planted token in `EVENTCTL_TOKEN` produces.
const BEARER: &str = "Bearer planted-token-value";
const PLANTED_TOKEN: &str = "planted-token-value";

const ONE_TOPIC: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;

/// The one-topic listing as a table, whole.
const ONE_TOPIC_TABLE: &str = "ID                                                 DESCRIPTION                                 RETENTION\ngts.cf.core.events.topic.v1~cf.core.demo.topic.v1  Demo stream for the standalone quickstart.  -\n";

/// A 404 the SDK decodes to a `not_found` canonical error.
const NOT_FOUND_PROBLEM: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~","title":"not_found","status":404,"detail":"no topic answers"}"#;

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

/// Runs `eventctl` with `args` and only `env` set, plus the platform
/// plumbing in [`system_root`] and the isolation in [`no_config_home`].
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

fn temp_dir() -> TempDir {
    let Ok(dir) = TempDir::new() else {
        panic!("cannot create a temp dir");
    };
    dir
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        let created = std::fs::create_dir_all(parent);
        assert!(created.is_ok(), "cannot create {}", parent.display());
    }
    let written = std::fs::write(path, contents);
    assert!(written.is_ok(), "cannot write {}", path.display());
}

fn utf8(path: &Path) -> &str {
    let Some(text) = path.to_str() else {
        panic!("the temp path {} is not UTF-8", path.to_string_lossy());
    };
    text
}

/// A config file whose current context names `broker`, a token in
/// `EVENTCTL_TOKEN` and an identity.
fn config_with_broker(broker: &str) -> String {
    format!(
        "current-context: e2e-a
contexts:
  e2e-a:
    broker: {broker}
    auth:
      kind: static-bearer
      token-env: EVENTCTL_TOKEN
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
"
    )
}

#[test]
fn debug_logs_one_line_per_call_and_not_the_token() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC);
    });
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker(&server.base_url()));

    let out = run(
        &["topic", "list", "--debug", "-o", "table"],
        &[
            ("EVENTCTL_CONFIG", utf8(&config)),
            ("EVENTCTL_TOKEN", PLANTED_TOKEN),
        ],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ONE_TOPIC_TABLE);
    assert_eq!(topics.calls(), 1);

    let stderr = text(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr holds one line: {stderr}");
    let prefix = format!(
        "eventctl debug: list_topics {}:{}: ok in ",
        server.host(),
        server.port()
    );
    assert!(stderr.starts_with(&prefix), "stderr {stderr}");
    assert!(
        !stderr.contains(PLANTED_TOKEN),
        "the token is on stderr: {stderr}"
    );
}

#[test]
fn without_debug_nothing_is_logged() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC);
    });
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker(&server.base_url()));

    let out = run(
        &["topic", "list", "-o", "table"],
        &[
            ("EVENTCTL_CONFIG", utf8(&config)),
            ("EVENTCTL_TOKEN", PLANTED_TOKEN),
        ],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ONE_TOPIC_TABLE);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[test]
fn debug_names_the_category_and_status_on_a_refusal() {
    let server = MockServer::start();
    let not_found = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(404)
            .header("content-type", "application/problem+json")
            .body(NOT_FOUND_PROBLEM);
    });
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker(&server.base_url()));

    let out = run(
        &["topic", "list", "--debug"],
        &[
            ("EVENTCTL_CONFIG", utf8(&config)),
            ("EVENTCTL_TOKEN", PLANTED_TOKEN),
        ],
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(not_found.calls(), 1);

    let stderr = text(&out.stderr);
    let mut lines = stderr.lines();
    let debug_line = lines.next().expect("the debug line is on stderr");
    let error_line = lines.next().expect("the error line is on stderr");
    assert!(lines.next().is_none(), "stderr {stderr}");

    let prefix = format!(
        "eventctl debug: list_topics {}:{}: not_found 404 in ",
        server.host(),
        server.port()
    );
    assert!(debug_line.starts_with(&prefix), "stderr {stderr}");
    assert_eq!(
        error_line,
        concat!(
            r#"{"error":{"category":"not_found","status":404,"code":null,"#,
            r#""detail":"no topic answers","resource_type":null,"resource_name":null}}"#
        )
    );
}
