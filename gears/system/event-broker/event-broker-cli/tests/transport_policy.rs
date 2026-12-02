//! `eventctl` refusing to send a credential in clear text to a remote host,
//! driven as a process.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the platform plumbing in `eventctl`), then asserts
//! the exit code, stdout and stderr whole.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const REFUSAL: &str = concat!(
    r#"{"error":{"category":"usage","status":null,"code":null,"detail":"refusing a "#,
    r#"clear-text credential to http://10.0.0.1:8080/: set allow-insecure-http: true "#,
    r#"in the selected context, or use https","resource_type":null,"#,
    r#""resource_name":null}}"#,
    "\n"
);
const NO_CREDENTIAL: &str = concat!(
    r#"{"error":{"category":"unauthenticated","status":null,"code":null,"#,
    r#""detail":"no credential: EVENTCTL_TOKEN is empty or not set","#,
    r#""resource_type":null,"resource_name":null}}"#,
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

/// No config file at all: `XDG_CONFIG_HOME` and `HOME` sit at
/// [`no_config_home`], a path that is never created, and no `--config` or
/// `EVENTCTL_CONFIG` names one. The broker, the token and the identity come
/// from the environment or the flags, so no context is selected - the
/// clear-text refusal must hold there too, with `allow-insecure-http`
/// defaulting to false.
#[test]
fn an_env_only_run_refuses_a_remote_clear_text_credential() {
    let env_only: &[(&str, &str)] = &[
        ("EVENTCTL_TOKEN", "planted-clear-text-token"),
        (
            "EVENTCTL_IDENTITY_SUBJECT",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ),
        (
            "EVENTCTL_IDENTITY_TENANT",
            "11111111-1111-1111-1111-111111111111",
        ),
    ];
    let rows = [
        (
            "--broker",
            &["topic", "list", "--broker", "http://10.0.0.1:8080"][..],
            env_only,
        ),
        (
            "EVENTCTL_BROKER",
            &["topic", "list"][..],
            &[
                ("EVENTCTL_BROKER", "http://10.0.0.1:8080"),
                ("EVENTCTL_TOKEN", "planted-clear-text-token"),
                (
                    "EVENTCTL_IDENTITY_SUBJECT",
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                ),
                (
                    "EVENTCTL_IDENTITY_TENANT",
                    "11111111-1111-1111-1111-111111111111",
                ),
            ],
        ),
    ];
    for (label, args, env) in rows {
        let out = run(args, env);
        assert_eq!(out.status.code(), Some(2), "row {label}: exit code");
        assert_eq!(text(&out.stdout), "", "row {label}: stdout");
        assert_eq!(text(&out.stderr), REFUSAL, "row {label}: stderr");
    }
}

#[test]
fn a_clear_text_credential_to_a_remote_host_is_refused() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker("http://10.0.0.1:8080"));

    let out = run(
        &["topic", "list"],
        &[
            ("EVENTCTL_CONFIG", utf8(&config)),
            ("EVENTCTL_TOKEN", "planted-clear-text-token"),
        ],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), REFUSAL);
}

#[test]
fn the_policy_speaks_only_with_a_credential() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, &config_with_broker("http://10.0.0.1:8080"));

    let out = run(&["topic", "list"], &[("EVENTCTL_CONFIG", utf8(&config))]);

    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), NO_CREDENTIAL);
}
