//! `eventctl` reading its settings from a context file, driven as a process
//! against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the plumbing in `eventctl`), then asserts the exit
//! code, stdout and stderr whole.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;
use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const BEARER: &str = "Bearer file-token";

const ONE_TOPIC: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;
const ONE_TOPIC_JSON: &str = concat!(
    r#"[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}]"#,
    "\n"
);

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
        panic!("the temp path {} is not UTF-8", path.display());
    };
    text
}

/// The path as the text inside the JSON string the CLI writes: escaped the
/// way `serde_json` escapes it, the literal's quotes excluded.
fn json_path(path: &Path) -> String {
    let Ok(quoted) = serde_json::to_string(&path.display().to_string()) else {
        panic!("the path {} does not serialize", path.display());
    };
    quoted[1..quoted.len() - 1].to_owned()
}

/// A config file whose current context names `broker`, a `token-file` next
/// to the config file (relative) and an identity.
fn config_with_broker(broker: &str) -> String {
    format!(
        "current-context: e2e-a
contexts:
  e2e-a:
    broker: {broker}
    auth:
      kind: static-bearer
      token-file: token
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
"
    )
}

/// The test's working directory is the crate directory, never the config
/// file's directory, so the token file is found only relative to the config
/// file.
#[test]
fn a_context_file_supplies_every_setting() {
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
    write(&dir.path().join("token"), "file-token\n");

    let out = run(
        &["topic", "list", "-o", "json"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ONE_TOPIC_JSON);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn the_default_config_path_is_read() {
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
    let eventctl_dir = dir.path().join("eventctl");
    write(
        &eventctl_dir.join("config.yaml"),
        &config_with_broker(&server.base_url()),
    );
    write(&eventctl_dir.join("token"), "file-token\n");

    let out = run(
        &["topic", "list", "-o", "json"],
        &[("XDG_CONFIG_HOME", utf8(dir.path()))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ONE_TOPIC_JSON);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[test]
fn an_unknown_context_is_a_usage_error() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker("http://127.0.0.1:9"));

    let out = run(
        &["--context", "nope", "topic", "list"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"no "#,
                r#"context nope in {} (selected by --context)","resource_type":null,"#,
                r#""resource_name":null}}}}"#,
                "\n"
            ),
            json_path(&config)
        )
    );
}

#[test]
fn a_named_config_file_that_is_missing_is_a_usage_error() {
    let dir = temp_dir();
    let absent = dir.path().join("absent.yaml");

    let by_flag = run(&["--config", utf8(&absent), "topic", "list"], &[]);
    let by_var = run(&["topic", "list"], &[("EVENTCTL_CONFIG", utf8(&absent))]);

    for (case, out, from) in [
        ("flag", by_flag, "--config"),
        ("variable", by_var, "EVENTCTL_CONFIG"),
    ] {
        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(
            text(&out.stderr),
            format!(
                concat!(
                    r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"cannot "#,
                    r#"read the config file {0} (from {1}): entity not found","#,
                    r#""resource_type":null,"resource_name":null}}}}"#,
                    "\n"
                ),
                json_path(&absent),
                from
            ),
            "case {case}"
        );
    }
}

#[test]
fn an_invalid_config_file_never_echoes_its_values() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(
        &config,
        "contexts:
  e2e-a:
    tokn: planted-secret-value
",
    );

    let out = run(&["topic", "list"], &[("EVENTCTL_CONFIG", utf8(&config))]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"config file {}: 3:5: invalid YAML or an unknown or misplaced key","#,
                r#""resource_type":null,"resource_name":null}}}}"#,
                "\n"
            ),
            json_path(&config)
        )
    );
    assert!(!text(&out.stderr).contains("planted-secret-value"));
}

#[test]
fn a_context_selected_without_a_file_is_a_usage_error() {
    let out = run(&["topic", "list"], &[("EVENTCTL_CONTEXT", "e2e-a")]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"EVENTCTL_CONTEXT "#,
            r#"selects e2e-a but no config file was found","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
}
