//! `eventctl`'s cap on the local files it reads: the config file and the
//! token file are refused when they are larger than 1 MiB, as a process
//! against the real binary.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the plumbing in `eventctl`), then asserts the exit
//! code, stdout and stderr whole. The big files are generated into the case's
//! own temp dir; no fixture file is committed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;
use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const BEARER: &str = "Bearer file-token";

/// The cap `read_capped` refuses a local read over, 1 MiB.
const CAP: u64 = 1_048_576;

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

/// The cap as a `usize`: the file sizes below are built from it.
fn cap() -> usize {
    let Ok(cap) = usize::try_from(CAP) else {
        panic!("the cap does not fit usize");
    };
    cap
}

/// A file of `size` bytes of `x`, in the case's temp dir.
fn big_file(dir: &TempDir, name: &str, size: usize) -> PathBuf {
    let path = dir.path().join(name);
    let written = std::fs::write(&path, vec![b'x'; size]);
    assert!(written.is_ok(), "cannot write {}", path.display());
    path
}

/// The usage error line of a config read refused over the cap.
fn config_too_large_line(path: &Path, from: &str) -> String {
    format!(
        concat!(
            r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"cannot "#,
            r#"read the config file {0} (from {1}): larger than the 1 MiB cap","#,
            r#""resource_type":null,"resource_name":null}}}}"#,
            "\n"
        ),
        json_path(path),
        from
    )
}

/// The unauthenticated error line of a token file refused over the cap.
fn token_oversize_line(path: &Path) -> String {
    format!(
        concat!(
            r#"{{"error":{{"category":"unauthenticated","status":null,"code":null,"detail":"no "#,
            r#"credential: token file {0} is larger than the 1 MiB cap","#,
            r#""resource_type":null,"resource_name":null}}}}"#,
            "\n"
        ),
        json_path(path)
    )
}

/// A config file whose current context names `broker` and reads its token
/// from the file `token-name` next to the config file.
fn config_with_token_file(broker: &str, token_name: &str) -> String {
    format!(
        "current-context: e2e-a
contexts:
  e2e-a:
    broker: {broker}
    auth:
      kind: static-bearer
      token-file: {token_name}
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
"
    )
}

#[test]
fn a_config_file_over_the_cap_is_refused() {
    let dir = temp_dir();
    let big = big_file(&dir, "big.yaml", cap() + 1);

    let out = run(&["--config", utf8(&big), "topic", "list"], &[]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), config_too_large_line(&big, "--config"));
}

#[test]
fn a_config_file_over_the_cap_is_refused_for_set() {
    let dir = temp_dir();
    let big = big_file(&dir, "big.yaml", cap() + 1);

    let out = run(
        &[
            "--config",
            utf8(&big),
            "context",
            "set",
            "new-context",
            "--broker",
            "http://127.0.0.1:9",
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), config_too_large_line(&big, "--config"));
    assert_eq!(
        std::fs::read(&big).expect("cannot read the big file").len(),
        cap() + 1,
        "the refused file is left unchanged"
    );
}

#[test]
fn a_token_file_over_the_cap_is_refused() {
    let dir = temp_dir();
    let big = big_file(&dir, "big-token", cap() + 1);
    let config = dir.path().join("config.yaml");
    write(
        &config,
        &config_with_token_file("http://127.0.0.1:9", "big-token"),
    );

    let out = run(&["--config", utf8(&config), "topic", "list"], &[]);

    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), token_oversize_line(&big));
}

#[cfg(unix)]
#[test]
fn a_device_that_reads_forever_is_refused() {
    let out = run(&["--config", "/dev/zero", "topic", "list"], &[]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        config_too_large_line(Path::new("/dev/zero"), "--config")
    );
}

#[test]
fn a_file_at_the_cap_reads() {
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
    // The context reads its token from the variable, so the config file is
    // the only local file in play; a comment line pads it to exactly the
    // cap, which parses and is not a size refusal.
    let base = config_with_token_file(&server.base_url(), "unused-token");
    let pad = cap() - base.len();
    assert!(pad >= 2, "the base config does not fit under the cap");
    let text_at_cap = format!("{base}#{}\n", "x".repeat(pad - 2));
    assert_eq!(text_at_cap.len(), cap());
    write(&config, &text_at_cap);

    let out = run(
        &["--config", utf8(&config), "topic", "list", "-o", "json"],
        &[("EVENTCTL_TOKEN", "file-token")],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ONE_TOPIC_JSON);
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}
