//! `eventctl auth whoami | auth token`, driven as a process.
//!
//! Neither verb calls a broker: every case runs the real binary with a
//! cleared environment and only the variables it sets, then asserts the exit
//! code, stdout and stderr whole. The planted token appears only in `auth
//! token`'s stdout, never in a whoami output or an error line.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const OPAQUE_TOKEN: &str = "planted-token-value";
const ENV_SUBJECT: &str = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
const ENV_TENANT: &str = "22222222-2222-2222-2222-222222222222";

/// A JWT whose payload reads, with the claim names `sub2` and `tenant2`,
/// subject `aaaaaaaa-...` and tenant `1111-...`, issued by
/// `https://idp.example/realms/r` until `2026-12-02T15:00:00Z`.
const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoiYWFhYWFhYWEtYWFhYS1hYWFhLWFhYWEtYWFhYWFhYWFhYWFhIiwidGVuYW50MiI6IjExMTExMTExLTExMTEtMTExMS0xMTExLTExMTExMTExMTExMSJ9.c2ln";

const CLAIMS_JSON: &str = concat!(
    r#"{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"11111111-1111-1111-1111-111111111111","#,
    r#""source":{"kind":"token-claims","issuer":"https://idp.example/realms/r","expires_at":"2026-12-02T15:00:00Z"},"#,
    r#""verification":"read locally, not verified"}"#,
    "\n"
);
const CONTEXT_JSON: &str = concat!(
    r#"{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"11111111-1111-1111-1111-111111111111","#,
    r#""source":{"kind":"context"},"verification":"read locally, not verified"}"#,
    "\n"
);
const ENV_PAIR_JSON: &str = concat!(
    r#"{"subject":"bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb","tenant":"22222222-2222-2222-2222-222222222222","#,
    r#""source":{"kind":"context"},"verification":"read locally, not verified"}"#,
    "\n"
);
const CLAIMS_TABLE: &str = concat!(
    "SUBJECT                               TENANT                                SOURCE\n",
    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa  11111111-1111-1111-1111-111111111111  token claims from https://idp.example/realms/r, read locally, not verified\n",
);

/// A context whose identity names claims; no broker. The token comes from
/// `EVENTCTL_TOKEN`, which wins over the context's `token-env`.
const CLAIMS_CONTEXT: &str = "current-context: claims
contexts:
  claims:
    auth:
      kind: static-bearer
      token-env: CLAIMS_TOKEN
    identity:
      claims:
        subject: sub2
        tenant: tenant2
";

/// A context whose identity names the ids directly; no broker.
const VALUES_CONTEXT: &str = "current-context: values
contexts:
  values:
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
";

/// A context with a credential and neither a broker nor an identity.
const TOKEN_ONLY_CONTEXT: &str = "current-context: token
contexts:
  token:
    auth:
      kind: static-bearer
      token-env: CASE_TOKEN
";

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

/// Writes `config` into a fresh temp dir and returns the dir (the config
/// file lives as long as it) and `EVENTCTL_CONFIG`'s value.
fn config(config: &str) -> (TempDir, String) {
    let dir = temp_dir();
    let path = dir.path().join("config.yaml");
    write(&path, config);
    let value = utf8(&path).to_owned();
    (dir, value)
}

#[test]
fn auth_token_prints_the_env_token() {
    let out = run(&["auth", "token"], &[("EVENTCTL_TOKEN", OPAQUE_TOKEN)]);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "planted-token-value\n");
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_token_reads_a_token_file() {
    let dir = temp_dir();
    let path = dir.path().join("config.yaml");
    write(
        &path,
        "current-context: a\ncontexts:\n  a:\n    auth:\n      kind: static-bearer\n      token-file: token\n",
    );
    write(&dir.path().join("token"), "file-token-value\n");

    let out = run(&["auth", "token"], &[("EVENTCTL_CONFIG", utf8(&path))]);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "file-token-value\n");
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_token_needs_neither_a_broker_nor_an_identity() {
    let (dir, config) = config(TOKEN_ONLY_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "token"],
        &[("EVENTCTL_CONFIG", &config), ("CASE_TOKEN", "case-token")],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "case-token\n");
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_token_without_a_credential_exits_3() {
    let out = run(&["auth", "token"], &[]);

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
}

#[test]
fn auth_whoami_reports_the_token_claims() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami", "-o", "json"],
        &[("EVENTCTL_CONFIG", &config), ("EVENTCTL_TOKEN", JWT)],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), CLAIMS_JSON);
    assert_eq!(text(&out.stderr), "");
    assert!(!text(&out.stdout).contains(JWT));
    assert!(!text(&out.stderr).contains(JWT));
}

#[test]
fn auth_whoami_reports_a_context_identity_for_an_opaque_token() {
    let (dir, config) = config(VALUES_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami", "-o", "json"],
        &[
            ("EVENTCTL_CONFIG", &config),
            ("EVENTCTL_TOKEN", OPAQUE_TOKEN),
        ],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), CONTEXT_JSON);
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_whoami_prefers_the_env_pair_over_the_context() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami", "-o", "json"],
        &[
            ("EVENTCTL_CONFIG", &config),
            ("EVENTCTL_TOKEN", OPAQUE_TOKEN),
            ("EVENTCTL_IDENTITY_SUBJECT", ENV_SUBJECT),
            ("EVENTCTL_IDENTITY_TENANT", ENV_TENANT),
        ],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), ENV_PAIR_JSON);
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_whoami_needs_neither_a_broker_nor_flags() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami"],
        &[("EVENTCTL_CONFIG", &config), ("EVENTCTL_TOKEN", JWT)],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), CLAIMS_JSON);
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn auth_whoami_refuses_an_opaque_token_with_a_claims_context() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami"],
        &[
            ("EVENTCTL_CONFIG", &config),
            ("EVENTCTL_TOKEN", OPAQUE_TOKEN),
        ],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
            r#"setting: identity claims in context claims: the token is not a JWT","#,
            r#""resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
    assert!(!text(&out.stdout).contains(OPAQUE_TOKEN));
    assert!(!text(&out.stderr).contains(OPAQUE_TOKEN));
}

#[test]
fn auth_whoami_without_an_identity_exits_2() {
    let out = run(&["auth", "whoami"], &[("EVENTCTL_TOKEN", OPAQUE_TOKEN)]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no identity: "#,
            r#"set EVENTCTL_IDENTITY_SUBJECT and EVENTCTL_IDENTITY_TENANT or select a "#,
            r#"context with an identity","resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
}

#[test]
fn auth_whoami_table_form() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let out = run(
        &["auth", "whoami", "-o", "table"],
        &[("EVENTCTL_CONFIG", &config), ("EVENTCTL_TOKEN", JWT)],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), CLAIMS_TABLE);
    assert_eq!(text(&out.stderr), "");
}

/// A JWT shaped like [`JWT`] whose `iss` claim carries ESC (a CSI and an
/// OSC sequence), BEL, DEL and the C1 controls CSI, OSC and ST once
/// JSON-decoded: a token someone else wrote, inspected with `whoami`.
const CONTROL_ISS_JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL1x1MDAxYlsyS1x1MDAxYl0wO3RpdGxlXHUwMDA3XHUwMDdmXHUwMDliMktcdTAwOWQwO3RcdTAwOWN4IiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoiYWFhYWFhYWEtYWFhYS1hYWFhLWFhYWEtYWFhYWFhYWFhYWFhIiwidGVuYW50MiI6IjExMTExMTExLTExMTEtMTExMS0xMTExLTExMTExMTExMTExMSJ9.c2ln";

const CONTROL_ISS_JSON: &str = concat!(
    r#"{"subject":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","tenant":"11111111-1111-1111-1111-111111111111","#,
    r#""source":{"kind":"token-claims","issuer":"https://idp.example/\u001b[2K\u001b]0;title\u0007\u007f\u009b2K\u009d0;t\u009cx","expires_at":"2026-12-02T15:00:00Z"},"#,
    r#""verification":"read locally, not verified"}"#,
    "\n"
);
const CONTROL_ISS_TABLE: &str = concat!(
    "SUBJECT                               TENANT                                SOURCE\n",
    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa  11111111-1111-1111-1111-111111111111  token claims from https://idp.example/\\u{1b}[2K\\u{1b}]0;title\\u{7}\\u{7f}\\u{9b}2K\\u{9d}0;t\\u{9c}x, read locally, not verified\n",
);

#[test]
fn auth_whoami_writes_no_raw_control_character_from_the_issuer_claim() {
    let (dir, config) = config(CLAIMS_CONTEXT);
    let _keep = dir;

    let json = run(
        &["auth", "whoami", "-o", "json"],
        &[
            ("EVENTCTL_CONFIG", &config),
            ("EVENTCTL_TOKEN", CONTROL_ISS_JWT),
        ],
    );

    assert_eq!(json.status.code(), Some(0));
    assert_eq!(text(&json.stdout), CONTROL_ISS_JSON);
    assert_eq!(text(&json.stderr), "");

    let table = run(
        &["auth", "whoami", "-o", "table"],
        &[
            ("EVENTCTL_CONFIG", &config),
            ("EVENTCTL_TOKEN", CONTROL_ISS_JWT),
        ],
    );

    assert_eq!(table.status.code(), Some(0));
    assert_eq!(text(&table.stdout), CONTROL_ISS_TABLE);
    assert_eq!(text(&table.stderr), "");
    for stdout in [text(&json.stdout), text(&table.stdout)] {
        assert!(
            !stdout.chars().any(|c| c != '\n' && c.is_control()),
            "the report carries no raw control character: {stdout:?}"
        );
    }
}
