//! `eventctl topic list` driven as a process against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets (plus the plumbing in `eventctl`), then asserts the exit
//! code, stdout and stderr whole.

use std::ffi::OsString;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};

use httpmock::MockServer;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const BEARER: &str = "Bearer cli-test-token";

const PAGE_1: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}],"page_info":{"next_cursor":"c1","prev_cursor":null,"limit":1}}"#;
const PAGE_2: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1","description":"a topic this E2E suite publishes to","retention":"PT168H"}],"page_info":{"next_cursor":null,"prev_cursor":"c0","limit":1}}"#;
const BOTH_TOPICS: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null},{"id":"gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1","description":"a topic this E2E suite publishes to","retention":"PT168H"}],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;
const EMPTY_PAGE: &str =
    r#"{"items":[],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;
const UNAUTHENTICATED: &str = r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~","title":"Unauthenticated","status":401,"detail":"Authentication required","instance":"/event-broker/v1/topics","trace_id":"0123456789abcdef0123456789abcdef","context":{"reason":"AUTHN_FAILED"}}"#;

/// The no-broker usage refusal as the failure object a piped run prints.
const NO_BROKER: &str = concat!(
    r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no broker: "#,
    r#"pass --broker, set EVENTCTL_BROKER or select a context with a broker","#,
    r#""resource_type":null,"resource_name":null}}"#,
    "\n"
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
fn topic_list_prints_every_page_as_one_json_array() {
    let server = MockServer::start();
    let page_1 = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER)
            .query_param_missing("cursor");
        then.status(200)
            .header("content-type", "application/json")
            .body(PAGE_1);
    });
    let page_2 = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER)
            .query_param("cursor", "c1");
        then.status(200)
            .header("content-type", "application/json")
            .body(PAGE_2);
    });

    let out = run(
        &["--broker", &server.base_url(), "topic", "list"],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        concat!(
            r#"[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null},"#,
            r#"{"id":"gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1","description":"a topic this E2E suite publishes to","retention":"PT168H"}]"#,
            "\n"
        )
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(page_1.calls(), 1);
    assert_eq!(page_2.calls(), 1);
}

#[test]
fn topic_list_prints_a_table_when_asked() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(BOTH_TOPICS);
    });

    let out = run(
        &["--broker", &server.base_url(), "-o", "table", "topic", "ls"],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        concat!(
            "ID                                                            DESCRIPTION                                 RETENTION\n",
            "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1             Demo stream for the standalone quickstart.  -\n",
            "gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1  a topic this E2E suite publishes to         PT168H\n",
        )
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[test]
fn an_unknown_token_exits_3_and_names_the_401() {
    let server = MockServer::start();
    let refused = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(401)
            .header("content-type", "application/problem+json")
            .body(UNAUTHENTICATED);
    });

    let out = run(
        &["--broker", &server.base_url(), "topic", "list"],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"unauthenticated","status":401,"code":null,"#,
            r#""detail":"Authentication required","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(refused.calls(), 1);
}

#[test]
fn a_missing_token_exits_3_before_any_request() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200).body(EMPTY_PAGE);
    });
    let unset = vec![
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ];
    let empty = vec![
        ("EVENTCTL_TOKEN", ""),
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ];

    for (case, env) in [("unset", unset), ("empty", empty)] {
        let out = run(&["--broker", &server.base_url(), "topic", "list"], &env);

        assert_eq!(out.status.code(), Some(3), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(
            text(&out.stderr),
            concat!(
                r#"{"error":{"category":"unauthenticated","status":null,"code":null,"#,
                r#""detail":"no credential: EVENTCTL_TOKEN is empty or not set","#,
                r#""resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
            "case {case}"
        );
    }
    assert_eq!(any.calls(), 0);
}

#[test]
fn a_missing_broker_is_a_usage_error() {
    let out = run(&["topic", "list"], &valid_env());

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), NO_BROKER);
}

#[test]
fn the_broker_flag_wins_over_the_environment() {
    let flagged = MockServer::start();
    let from_flag = flagged.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let from_env_server = MockServer::start();
    let from_env = from_env_server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let env_broker = from_env_server.base_url();
    let mut env = valid_env();
    env.push(("EVENTCTL_BROKER", &env_broker));

    let out = run(&["--broker", &flagged.base_url(), "topic", "list"], &env);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "[]\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(from_flag.calls(), 1);
    assert_eq!(from_env.calls(), 0);
}

#[test]
fn the_environment_names_the_broker_when_no_flag_does() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let broker = server.base_url();
    let mut env = valid_env();
    env.push(("EVENTCTL_BROKER", &broker));

    let out = run(&["topic", "list"], &env);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "[]\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[test]
fn an_opaque_token_without_an_identity_is_a_usage_error() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200).body(EMPTY_PAGE);
    });
    let no_subject = vec![
        ("EVENTCTL_TOKEN", TOKEN),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ];
    let no_tenant = vec![
        ("EVENTCTL_TOKEN", TOKEN),
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
    ];

    for (case, env) in [("no subject", no_subject), ("no tenant", no_tenant)] {
        let out = run(&["--broker", &server.base_url(), "topic", "list"], &env);

        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(
            text(&out.stderr),
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no identity: "#,
                r#"set EVENTCTL_IDENTITY_SUBJECT and EVENTCTL_IDENTITY_TENANT or select a "#,
                r#"context with an identity","resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
            "case {case}"
        );
    }
    assert_eq!(any.calls(), 0);
}

#[test]
fn an_identity_that_is_not_a_uuid_is_a_usage_error() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200).body(EMPTY_PAGE);
    });
    let cases = [
        (
            "subject",
            vec![
                ("EVENTCTL_TOKEN", TOKEN),
                ("EVENTCTL_IDENTITY_SUBJECT", "not-a-uuid"),
                ("EVENTCTL_IDENTITY_TENANT", TENANT),
            ],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: EVENTCTL_IDENTITY_SUBJECT must be a UUID","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            ),
        ),
        (
            "tenant",
            vec![
                ("EVENTCTL_TOKEN", TOKEN),
                ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
                ("EVENTCTL_IDENTITY_TENANT", "not-a-uuid"),
            ],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: EVENTCTL_IDENTITY_TENANT must be a UUID","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            ),
        ),
    ];

    for (case, env, stderr) in cases {
        let out = run(&["--broker", &server.base_url(), "topic", "list"], &env);

        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(text(&out.stderr), stderr, "case {case}");
        assert!(!text(&out.stderr).contains("not-a-uuid"), "case {case}");
    }
    assert_eq!(any.calls(), 0);
}

/// `Transport error: ` is the workspace HTTP client's own prefix. The text
/// after it is the third-party HTTP library's message, a format this crate
/// does not control, so only the prefix and the object's tail are pinned.
/// The `https` run fails at the connect, before any TLS, so it ends the same
/// way and proves an `https` broker is accepted.
#[test]
fn an_unreachable_broker_exits_8() {
    let port = {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
            panic!("cannot bind a local port");
        };
        let Ok(address) = listener.local_addr() else {
            panic!("the bound listener has no address");
        };
        address.port()
    };

    for scheme in ["http", "https"] {
        let broker = format!("{scheme}://127.0.0.1:{port}");

        let out = run(&["--broker", &broker, "topic", "list"], &valid_env());

        assert_eq!(out.status.code(), Some(8), "scheme {scheme}");
        assert_eq!(text(&out.stdout), "", "scheme {scheme}");
        let stderr = text(&out.stderr);
        assert!(
            stderr.starts_with(concat!(
                r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
                r#""detail":"Transport error: "#
            )),
            "scheme {scheme}, stderr {stderr}"
        );
        assert!(
            stderr.ends_with(concat!(
                r#","resource_type":null,"resource_name":null}}"#,
                "\n"
            )),
            "scheme {scheme}, stderr {stderr}"
        );
        assert!(!stderr.contains(TOKEN), "scheme {scheme}, stderr {stderr}");
    }
}

#[test]
fn an_empty_broker_setting_counts_as_unset() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let mut empty_env_broker = valid_env();
    empty_env_broker.push(("EVENTCTL_BROKER", ""));
    let broker = server.base_url();
    let mut env_broker = valid_env();
    env_broker.push(("EVENTCTL_BROKER", &broker));

    for (case, args, env) in [
        (
            "empty flag",
            vec!["--broker", "", "topic", "list"],
            valid_env(),
        ),
        ("empty variable", vec!["topic", "list"], empty_env_broker),
    ] {
        let out = run(&args, &env);

        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(text(&out.stderr), NO_BROKER, "case {case}");
    }

    let out = run(&["--broker", "", "topic", "list"], &env_broker);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "[]\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

#[test]
fn a_broker_that_is_not_an_http_url_is_a_usage_error() {
    let mut ftp_env = valid_env();
    ftp_env.push(("EVENTCTL_BROKER", "ftp://127.0.0.1:21"));
    let cases = [
        (
            "not a URL",
            vec!["--broker", "not-a-url", "topic", "list"],
            valid_env(),
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: --broker must be an http or https URL","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            ),
        ),
        (
            "ftp variable",
            vec!["topic", "list"],
            ftp_env,
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: EVENTCTL_BROKER must be an http or https URL","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            ),
        ),
        (
            "no host",
            vec!["--broker", "http://", "topic", "list"],
            valid_env(),
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: --broker must be an http or https URL","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            ),
        ),
    ];

    for (case, args, env, stderr) in cases {
        let out = run(&args, &env);

        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(text(&out.stderr), stderr, "case {case}");
        assert!(!text(&out.stderr).contains("not-a-url"), "case {case}");
        assert!(!text(&out.stderr).contains("ftp"), "case {case}");
    }
}

#[test]
fn a_missing_broker_is_reported_before_a_missing_token() {
    let env = [
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ];

    let out = run(&["topic", "list"], &env);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), NO_BROKER);
}

#[test]
fn a_missing_token_is_reported_before_a_missing_identity() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200).body(EMPTY_PAGE);
    });

    let out = run(&["--broker", &server.base_url(), "topic", "list"], &[]);

    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"unauthenticated","status":null,"code":null,"#,
            r#""detail":"no credential: EVENTCTL_TOKEN is empty or not set","#,
            r#""resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(any.calls(), 0);
}

/// stdout is a pipe whose read end is dropped before the spawn, so it has no
/// reader and the child's first write to it fails with `EPIPE`. The Rust
/// runtime ignores `SIGPIPE`, so the write returns `ErrorKind::BrokenPipe`
/// instead of killing the child. Unix only: the Windows leg does not run it.
#[cfg(unix)]
#[test]
fn a_closed_stdout_ends_topic_list_with_0_and_no_message() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let Ok((reader, writer)) = std::io::pipe() else {
        panic!("cannot create a pipe");
    };
    drop(reader);

    let finished = eventctl(
        &["--broker", &server.base_url(), "topic", "list"],
        &valid_env(),
    )
    .stdout(Stdio::from(writer))
    .output();
    let Ok(out) = finished else {
        panic!("eventctl did not start");
    };

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
}

/// clap writes help to stdout; with no reader there, the write fails with
/// `ErrorKind::BrokenPipe`, as in
/// `a_closed_stdout_ends_topic_list_with_0_and_no_message`. Unix only: the
/// Windows leg does not run it.
#[cfg(unix)]
#[test]
fn help_to_a_closed_stdout_exits_0_silently() {
    let Ok((reader, writer)) = std::io::pipe() else {
        panic!("cannot create a pipe");
    };
    drop(reader);

    let finished = eventctl(&["--help"], &[])
        .stdout(Stdio::from(writer))
        .output();
    let Ok(out) = finished else {
        panic!("eventctl did not start");
    };

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stderr), "");
}

/// Writing to `/dev/full` fails with "no space left", which is not a closed
/// reader, so the run still fails. The text after the prefix is the OS's.
/// Linux only: macOS and Windows have no `/dev/full`.
#[cfg(target_os = "linux")]
#[test]
fn a_full_stdout_exits_1_and_says_so() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET").path(TOPICS_PATH);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let Ok(full) = std::fs::OpenOptions::new().write(true).open("/dev/full") else {
        panic!("cannot open /dev/full");
    };

    let finished = eventctl(
        &["--broker", &server.base_url(), "topic", "list"],
        &valid_env(),
    )
    .stdout(Stdio::from(full))
    .output();
    let Ok(out) = finished else {
        panic!("eventctl did not start");
    };

    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.starts_with(concat!(
            r#"{"error":{"category":"internal","status":null,"code":null,"#,
            r#""detail":"cannot write the output: "#
        )),
        "stderr {stderr}"
    );
    assert!(
        stderr.ends_with(concat!(
            r#","resource_type":null,"resource_name":null}}"#,
            "\n"
        )),
        "stderr {stderr}"
    );
    assert_eq!(topics.calls(), 1);
}

/// `/dev/full` fails every write with ENOSPC, which is not a closed reader, so
/// clap's failed stdout print ends the run with 1. Linux only, because
/// `/dev/full` is Linux only.
#[cfg(target_os = "linux")]
#[test]
fn help_to_a_full_stdout_exits_1() {
    for (label, args) in [("--help", ["--help"]), ("--version", ["--version"])] {
        let Ok(full) = std::fs::OpenOptions::new().write(true).open("/dev/full") else {
            panic!("cannot open /dev/full");
        };

        let finished = eventctl(&args, &[]).stdout(Stdio::from(full)).output();
        let Ok(out) = finished else {
            panic!("eventctl did not start for {label}");
        };

        assert_eq!(out.status.code(), Some(1), "exit code for {label}");
        assert_eq!(text(&out.stderr), "", "stderr for {label}");
    }
}

/// stderr is a pipe whose read end is dropped before the spawn, so clap's
/// usage error cannot be written. Only a closed stdout reader keeps clap's
/// code; a failed stderr write ends the run with 1. Unix only: the Windows
/// leg does not run it.
#[cfg(unix)]
#[test]
fn a_usage_error_to_a_closed_stderr_exits_1() {
    let Ok((reader, writer)) = std::io::pipe() else {
        panic!("cannot create a pipe");
    };
    drop(reader);

    let finished = eventctl(&["--no-such-flag"], &[])
        .stderr(Stdio::from(writer))
        .output();
    let Ok(out) = finished else {
        panic!("eventctl did not start");
    };

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stdout), "");
}

/// With no broker set the run fails with 2 and writes its error line to
/// stderr, a pipe whose read end is dropped before the spawn. The failed
/// write is dropped and the run keeps its code. Unix only: the Windows leg
/// does not run it.
#[cfg(unix)]
#[test]
fn a_closed_stderr_does_not_turn_a_failure_into_a_panic() {
    let Ok((reader, writer)) = std::io::pipe() else {
        panic!("cannot create a pipe");
    };
    drop(reader);

    let finished = eventctl(&["topic", "list"], &[])
        .stderr(Stdio::from(writer))
        .output();
    let Ok(out) = finished else {
        panic!("eventctl did not start");
    };

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
}
