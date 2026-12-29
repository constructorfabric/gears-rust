//! `eventctl context set | use | list | show`, driven as a process.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets, then asserts the exit code, stdout, stderr and, after a
//! write, the config file's whole text.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Output;

use tempfile::TempDir;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "11111111-1111-1111-1111-111111111111";
const B_SUBJECT: &str = "22222222-2222-2222-2222-222222222222";
const B_TENANT: &str = "33333333-3333-3333-3333-333333333333";
const PLANTED_TOKEN: &str = "planted-token-value";

/// One `show` case: its label, its arguments, its environment and its whole
/// JSON stdout.
type Case<'a> = (&'a str, Vec<&'a str>, Vec<(&'a str, &'a str)>, String);

/// A file with two contexts, a `current-context` pointing at the other one,
/// and a relative `token-file` in it.
const TWO_CONTEXTS: &str = "current-context: other
contexts:
  e2e-a:
    auth:
      kind: static-bearer
      token-env: E2E_TOKEN
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
  other:
    broker: http://other.example:8080
    auth:
      kind: static-bearer
      token-file: rel-token
";

/// `TWO_CONTEXTS` after `context set e2e-a --broker http://h:1`: the broker
/// key is added, every other key of both contexts is as it was.
const TWO_CONTEXTS_WITH_BROKER: &str = "current-context: other
contexts:
  e2e-a:
    broker: http://h:1
    auth:
      kind: static-bearer
      token-env: E2E_TOKEN
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
  other:
    broker: http://other.example:8080
    auth:
      kind: static-bearer
      token-file: rel-token
";

/// A file for `context list`: one context with userinfo in its broker, one
/// whose broker does not parse, one with no broker.
const LIST_FILE: &str = "current-context: e2e-a
contexts:
  e2e-a:
    broker: http://user:pw@127.0.0.1:8080
  other:
    broker: ftp://bad
  bare: {}
";

/// A file for `context show`: the current context holds every setting, and a
/// second one holds a broker, a relative token file and an identity.
const SHOW_FILE: &str = "current-context: e2e-a
contexts:
  b:
    broker: http://b.example:8080
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-file: b-token
    identity:
      subject: 22222222-2222-2222-2222-222222222222
      tenant: 33333333-3333-3333-3333-333333333333
  e2e-a:
    broker: http://127.0.0.1:8080
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-file: e2e-token
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
";

/// `SystemRoot`, when the test process has it: Windows needs it in the child
/// to start networking.
fn system_root() -> Option<(&'static str, OsString)> {
    std::env::var_os("SystemRoot").map(|value| ("SystemRoot", value))
}

/// A directory that never exists. `env_clear` alone does not keep the user's
/// own config file out: with `HOME` unset, `dirs` falls back to the passwd
/// entry's home. Pointing `XDG_CONFIG_HOME` (Linux) and `HOME` (macOS) here
/// does, unless a case sets them itself.
fn no_config_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("eventctl-no-config-home")
}

/// `eventctl` with the platform plumbing in [`system_root`] and the
/// isolation in [`no_config_home`].
fn base_command() -> std::process::Command {
    let mut command = std::process::Command::new(EVENTCTL);
    command
        .env_clear()
        .envs(system_root())
        .env("XDG_CONFIG_HOME", no_config_home())
        .env("HOME", no_config_home());
    command
}

/// Runs `eventctl` with `args` and only `env` set, plus the platform
/// plumbing in [`system_root`] and the isolation in [`no_config_home`].
fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = base_command();
    command.args(args).envs(env.iter().copied());
    run_command(&mut command)
}

/// [`run`] with the child's working directory set to `dir`: a relative path
/// argument is resolved against `dir` without moving the parallel test
/// process the way `set_current_dir` would.
fn run_in(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = base_command();
    command
        .current_dir(dir)
        .args(args)
        .envs(env.iter().copied());
    run_command(&mut command)
}

/// [`run`] with arguments that need not be UTF-8.
fn run_os(args: &[OsString], env: &[(&str, &str)]) -> Output {
    let mut command = base_command();
    command.args(args).envs(env.iter().copied());
    run_command(&mut command)
}

fn run_command(command: &mut std::process::Command) -> Output {
    let started = command.output();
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

fn read(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        panic!("cannot read {}", path.display());
    };
    text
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

#[test]
fn set_creates_the_file_and_one_context() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    assert!(!config.exists(), "the config file exists before the run");

    let out = run(
        &[
            "context",
            "set",
            "e2e-a",
            "--broker",
            "http://127.0.0.1:8080",
            "--auth",
            "static-bearer",
            "--token-env",
            "EVENTCTL_TOKEN",
            "--identity-subject",
            SUBJECT,
            "--identity-tenant",
            TENANT,
        ],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(
        read(&config),
        format!(
            "contexts:\n  e2e-a:\n    broker: http://127.0.0.1:8080\n    auth:\n      kind: static-bearer\n      token-env: EVENTCTL_TOKEN\n    identity:\n      subject: {SUBJECT}\n      tenant: {TENANT}\n"
        )
    );
    let read = std::fs::read_dir(dir.path());
    let Ok(entries) = read else {
        panic!("cannot read the config dir");
    };
    assert_eq!(
        entries.count(),
        1,
        "only the config file is left in the dir"
    );
}

#[test]
fn set_updates_only_the_keys_it_is_given() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, TWO_CONTEXTS);

    let out = run(
        &["context", "set", "e2e-a", "--broker", "http://h:1"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(read(&config), TWO_CONTEXTS_WITH_BROKER);
}

#[test]
fn set_stores_a_token_file_as_an_absolute_path() {
    let dir = temp_dir();
    let work = dir.path().join("work");
    let created = std::fs::create_dir_all(&work);
    assert!(created.is_ok(), "cannot create {}", work.display());
    let config = dir.path().join("config.yaml");

    let out = run_in(
        &work,
        &[
            "context",
            "set",
            "e2e-a",
            "--auth",
            "static-bearer",
            "--token-file",
            "tok",
        ],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    #[cfg(unix)]
    let Ok(work) = work.canonicalize() else {
        panic!("cannot canonicalize {}", work.display());
    };
    assert_eq!(
        read(&config),
        format!(
            "contexts:\n  e2e-a:\n    auth:\n      kind: static-bearer\n      token-file: {}\n",
            work.join("tok").display()
        )
    );
}

#[test]
fn set_refuses_what_it_cannot_store() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, TWO_CONTEXTS);
    let before = read(&config);

    let cases: Vec<(&str, Vec<&str>, String)> = vec![
        (
            "no setting flag",
            vec!["context", "set", "e2e-a"],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"context set "#,
                r#"needs at least one of --broker, --auth, --identity-subject","#,
                r#""resource_type":null,"resource_name":null}}"#,
                "\n"
            )
            .to_owned(),
        ),
        (
            "auth without a token flag",
            vec!["context", "set", "e2e-a", "--auth", "static-bearer"],
            "error: the following required arguments were not provided:\n  <--token-env <VAR>|--token-file <PATH>>\n\nUsage: eventctl context set --auth <AUTH> <--token-env <VAR>|--token-file <PATH>> <NAME>\n\nFor more information, try '--help'.\n".to_owned(),
        ),
        (
            "both token flags",
            vec![
                "context",
                "set",
                "e2e-a",
                "--auth",
                "static-bearer",
                "--token-env",
                "T",
                "--token-file",
                "f",
            ],
            "error: the argument '--token-env <VAR>' cannot be used with '--token-file <PATH>'\n\nUsage: eventctl context set --auth <AUTH> <--token-env <VAR>|--token-file <PATH>> <NAME>\n\nFor more information, try '--help'.\n".to_owned(),
        ),
        (
            "an empty token-env",
            vec![
                "context",
                "set",
                "e2e-a",
                "--auth",
                "static-bearer",
                "--token-env",
                "",
            ],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"context "#,
                r#"e2e-a: auth needs exactly one non-empty --token-env or --token-file","#,
                r#""resource_type":null,"resource_name":null}}"#,
                "\n"
            )
            .to_owned(),
        ),
        (
            "one identity flag alone",
            vec![
                "context",
                "set",
                "e2e-a",
                "--identity-subject",
                SUBJECT,
            ],
            "error: the following required arguments were not provided:\n  --identity-tenant <UUID>\n\nUsage: eventctl context set --identity-subject <UUID> --identity-tenant <UUID> <NAME>\n\nFor more information, try '--help'.\n".to_owned(),
        ),
        (
            "a broker that is not http",
            vec!["context", "set", "e2e-a", "--broker", "ftp://x"],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: --broker must be an http or https URL","resource_type":null,"#,
                r#""resource_name":null}}"#,
                "\n"
            )
            .to_owned(),
        ),
        (
            "a token flag that does not exist",
            vec!["context", "set", "e2e-a", "--token", PLANTED_TOKEN],
            "error: unexpected argument '--token' found\n\n  tip: a similar argument exists: '--token-env'\n\nUsage: eventctl context set --token-env <VAR> <NAME>\n\nFor more information, try '--help'.\n".to_owned(),
        ),
    ];

    for (case, args, stderr) in cases {
        let out = run(&args, &[("EVENTCTL_CONFIG", utf8(&config))]);
        assert_eq!(out.status.code(), Some(2), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(text(&out.stderr), stderr, "case {case}");
        assert!(!text(&out.stderr).contains(PLANTED_TOKEN), "case {case}");
        assert_eq!(read(&config), before, "case {case}: the file is unchanged");
    }
}

#[test]
fn set_never_overwrites_a_file_it_cannot_parse() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, "contexts: [\n");
    let before = read(&config);

    let out = run(
        &[
            "context",
            "set",
            "e2e-a",
            "--broker",
            "http://127.0.0.1:8080",
        ],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"config file {}: 1:11: invalid YAML or an unknown or misplaced key","#,
                r#""resource_type":null,"resource_name":null}}}}"#,
                "\n"
            ),
            json_path(&config)
        )
    );
    assert_eq!(read(&config), before);
}

#[test]
fn use_selects_the_current_context() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, TWO_CONTEXTS);

    let out = run(
        &["context", "use", "other"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(read(&config), TWO_CONTEXTS);
    assert_eq!(
        read(&config).split_once('\n').map(|(first, _)| first),
        Some("current-context: other"),
        "the current context changed"
    );

    let before = read(&config);
    let unknown = run(
        &["context", "use", "nope"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(text(&unknown.stdout), "");
    assert_eq!(
        text(&unknown.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"no "#,
                r#"context nope in {} (selected by context use)","resource_type":null,"#,
                r#""resource_name":null}}}}"#,
                "\n"
            ),
            json_path(&config)
        )
    );
    assert_eq!(read(&config), before);
}

#[test]
fn list_marks_the_current_context() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, LIST_FILE);
    let env = [("EVENTCTL_CONFIG", utf8(&config))];

    let json = run(&["context", "list", "-o", "json"], &env);

    assert_eq!(json.status.code(), Some(0));
    assert_eq!(
        text(&json.stdout),
        "[{\"name\":\"bare\",\"current\":false,\"broker\":null},{\"name\":\"e2e-a\",\"current\":true,\"broker\":\"http://<redacted>@127.0.0.1:8080/\"},{\"name\":\"other\",\"current\":false,\"broker\":\"<invalid>\"}]\n"
    );
    assert_eq!(text(&json.stderr), "");

    let table = run(&["context", "list", "-o", "table"], &env);

    assert_eq!(table.status.code(), Some(0));
    assert_eq!(
        text(&table.stdout),
        "CURRENT  NAME   BROKER\n-        bare   -\n*        e2e-a  http://<redacted>@127.0.0.1:8080/\n-        other  <invalid>\n"
    );
    assert_eq!(text(&table.stderr), "");

    let none = run(&["context", "list", "-o", "json"], &[]);

    assert_eq!(none.status.code(), Some(0));
    assert_eq!(text(&none.stdout), "[]\n");
    assert_eq!(text(&none.stderr), "");

    let header = run(&["context", "list", "-o", "table"], &[]);

    assert_eq!(header.status.code(), Some(0));
    assert_eq!(text(&header.stdout), "CURRENT  NAME  BROKER\n");
    assert_eq!(text(&header.stderr), "");
}

#[test]
fn show_reports_each_setting_and_where_it_came_from() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, SHOW_FILE);
    write(&dir.path().join("e2e-token"), "e2e-file-token\n");
    write(&dir.path().join("b-token"), "b-file-token\n");
    let env = [("EVENTCTL_CONFIG", utf8(&config))];
    let e2e_credential = format!("file:{}", json_path(&dir.path().join("e2e-token")));
    let from_b = format!(
        concat!(
            "{{\"context\":\"b\",\"config\":\"{config}\",",
            "\"broker\":{{\"value\":\"http://b.example:8080/\",\"from\":\"broker in context b\"}},",
            "\"credential\":{{\"value\":\"file:{token}\",\"from\":\"auth in context b\"}},",
            "\"identity\":{{\"value\":{{\"subject\":\"{subject}\",\"tenant\":\"{tenant}\"}},",
            "\"from\":\"identity in context b\"}},",
            "\"output\":{{\"value\":\"json\",\"from\":\"-o\"}}}}\n"
        ),
        config = json_path(&config),
        token = json_path(&dir.path().join("b-token")),
        subject = B_SUBJECT,
        tenant = B_TENANT,
    );

    let cases: Vec<Case> = vec![
        (
            "every setting comes from the current context",
            vec!["context", "show", "-o", "json"],
            env.to_vec(),
            format!(
                concat!(
                    "{{\"context\":\"e2e-a\",\"config\":\"{config}\",",
                    "\"broker\":{{\"value\":\"http://127.0.0.1:8080/\",\"from\":\"broker in context e2e-a\"}},",
                    "\"credential\":{{\"value\":\"{credential}\",\"from\":\"auth in context e2e-a\"}},",
                    "\"identity\":{{\"value\":{{\"subject\":\"{subject}\",\"tenant\":\"{tenant}\"}},",
                    "\"from\":\"identity in context e2e-a\"}},",
                    "\"output\":{{\"value\":\"json\",\"from\":\"-o\"}}}}\n"
                ),
                config = json_path(&config),
                credential = e2e_credential,
                subject = SUBJECT,
                tenant = TENANT,
            ),
        ),
        (
            "the broker flag wins over the context",
            vec![
                "--broker",
                "http://flag.example:8080",
                "context",
                "show",
                "-o",
                "json",
            ],
            env.to_vec(),
            format!(
                concat!(
                    "{{\"context\":\"e2e-a\",\"config\":\"{config}\",",
                    "\"broker\":{{\"value\":\"http://flag.example:8080/\",\"from\":\"--broker\"}},",
                    "\"credential\":{{\"value\":\"{credential}\",\"from\":\"auth in context e2e-a\"}},",
                    "\"identity\":{{\"value\":{{\"subject\":\"{subject}\",\"tenant\":\"{tenant}\"}},",
                    "\"from\":\"identity in context e2e-a\"}},",
                    "\"output\":{{\"value\":\"json\",\"from\":\"-o\"}}}}\n"
                ),
                config = json_path(&config),
                credential = e2e_credential,
                subject = SUBJECT,
                tenant = TENANT,
            ),
        ),
        (
            "EVENTCTL_TOKEN wins over the context",
            vec!["context", "show", "-o", "json"],
            vec![
                ("EVENTCTL_CONFIG", utf8(&config)),
                ("EVENTCTL_TOKEN", PLANTED_TOKEN),
            ],
            format!(
                concat!(
                    "{{\"context\":\"e2e-a\",\"config\":\"{config}\",",
                    "\"broker\":{{\"value\":\"http://127.0.0.1:8080/\",\"from\":\"broker in context e2e-a\"}},",
                    "\"credential\":{{\"value\":\"env:EVENTCTL_TOKEN\",\"from\":\"EVENTCTL_TOKEN\"}},",
                    "\"identity\":{{\"value\":{{\"subject\":\"{subject}\",\"tenant\":\"{tenant}\"}},",
                    "\"from\":\"identity in context e2e-a\"}},",
                    "\"output\":{{\"value\":\"json\",\"from\":\"-o\"}}}}\n"
                ),
                config = json_path(&config),
                subject = SUBJECT,
                tenant = TENANT,
            ),
        ),
        (
            "a named context is shown over the current one",
            vec!["context", "show", "b", "-o", "json"],
            env.to_vec(),
            from_b,
        ),
    ];

    for (case, args, env, stdout) in cases {
        let out = run(&args, &env);
        assert_eq!(out.status.code(), Some(0), "case {case}");
        assert_eq!(text(&out.stdout), stdout, "case {case}");
        assert_eq!(text(&out.stderr), "", "case {case}");
        assert!(
            !text(&out.stdout).contains(PLANTED_TOKEN)
                && !text(&out.stderr).contains(PLANTED_TOKEN),
            "case {case}: the token value is on the output"
        );
    }

    let table = run(
        &["context", "show", "-o", "table"],
        &[
            ("EVENTCTL_CONFIG", utf8(&config)),
            ("EVENTCTL_TOKEN", PLANTED_TOKEN),
        ],
    );

    assert_eq!(table.status.code(), Some(0));
    assert_eq!(
        text(&table.stdout),
        concat!(
            "SETTING           VALUE                                 FROM\n",
            "broker            http://127.0.0.1:8080/                broker in context e2e-a\n",
            "credential        env:EVENTCTL_TOKEN                    EVENTCTL_TOKEN\n",
            "identity subject  aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa  identity in context e2e-a\n",
            "identity tenant   11111111-1111-1111-1111-111111111111  identity in context e2e-a\n",
            "output            table                                 -o\n",
        )
    );
    assert_eq!(text(&table.stderr), "");
}

#[test]
fn show_fails_like_a_command_would() {
    let dir = temp_dir();
    let no_broker = dir.path().join("no-broker.yaml");
    write(
        &no_broker,
        "current-context: e2e-a
contexts:
  e2e-a:
    auth:
      kind: static-bearer
      token-env: EVENTCTL_TOKEN
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
",
    );
    let no_token = dir.path().join("no-token.yaml");
    write(
        &no_token,
        "current-context: e2e-a
contexts:
  e2e-a:
    broker: http://127.0.0.1:8080
",
    );
    let cases = [
        (
            "no broker anywhere",
            &no_broker,
            2,
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no broker: "#,
                r#"pass --broker, set EVENTCTL_BROKER or select a context with a broker","#,
                r#""resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
        ),
        (
            "no credential anywhere",
            &no_token,
            3,
            concat!(
                r#"{"error":{"category":"unauthenticated","status":null,"code":null,"#,
                r#""detail":"no credential: EVENTCTL_TOKEN is empty or not set","#,
                r#""resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
        ),
    ];

    for (case, config, code, stderr) in cases {
        let out = run(&["context", "show"], &[("EVENTCTL_CONFIG", utf8(config))]);
        assert_eq!(out.status.code(), Some(code), "case {case}");
        assert_eq!(text(&out.stdout), "", "case {case}");
        assert_eq!(text(&out.stderr), stderr, "case {case}");
    }
}

/// A config file for the `show` guard: two contexts with no broker, so a
/// run that gets past the guard fails with the no-broker line, not the
/// twice line.
const TWO_BROKERLESS_CONTEXTS: &str = "contexts:
  a:
    auth:
      kind: static-bearer
      token-env: A_TOKEN
  b:
    auth:
      kind: static-bearer
      token-env: B_TOKEN
";

#[test]
fn show_takes_a_name_or_the_flag_not_both() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, TWO_BROKERLESS_CONTEXTS);
    let env = [("EVENTCTL_CONFIG", utf8(&config))];
    let no_broker = concat!(
        r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no broker: "#,
        r#"pass --broker, set EVENTCTL_BROKER or select a context with a broker","#,
        r#""resource_type":null,"resource_name":null}}"#,
        "\n"
    );

    let both = run(&["context", "show", "a", "--context", "b"], &env);

    assert_eq!(both.status.code(), Some(2));
    assert_eq!(text(&both.stdout), "");
    assert_eq!(
        text(&both.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"context show "#,
            r#"takes a context name or --context, not both","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );

    let name_only = run(&["context", "show", "a"], &env);

    assert_eq!(name_only.status.code(), Some(2));
    assert_eq!(text(&name_only.stdout), "");
    assert_eq!(
        text(&name_only.stderr),
        no_broker,
        "a name alone is not the twice error"
    );

    let flag_only = run(&["context", "show", "--context", "b"], &env);

    assert_eq!(flag_only.status.code(), Some(2));
    assert_eq!(text(&flag_only.stdout), "");
    assert_eq!(
        text(&flag_only.stderr),
        no_broker,
        "the flag alone is not the twice error"
    );
}

/// A config file for the nameless-show case: the current context differs
/// from the one `--context` selects, and both hold every setting.
const CURRENT_AND_FLAGGED: &str = "current-context: dev
contexts:
  dev:
    broker: http://dev.example:8080
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-env: DEV_TOKEN
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
  prod:
    broker: http://prod.example:8080
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-env: PROD_TOKEN
    identity:
      subject: 22222222-2222-2222-2222-222222222222
      tenant: 33333333-3333-3333-3333-333333333333
";

#[test]
fn show_without_a_name_keeps_the_context_flag() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, CURRENT_AND_FLAGGED);
    // Both token variables are set, so the only thing the run can differ on
    // is which of the two contexts it resolves.
    let env = [
        ("EVENTCTL_CONFIG", utf8(&config)),
        ("DEV_TOKEN", "dev-token"),
        ("PROD_TOKEN", "prod-token"),
    ];

    let out = run(
        &["--context", "prod", "context", "show", "-o", "json"],
        &env,
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!(
            concat!(
                "{{\"context\":\"prod\",\"config\":\"{config}\",",
                "\"broker\":{{\"value\":\"http://prod.example:8080/\",\"from\":\"broker in context prod\"}},",
                "\"credential\":{{\"value\":\"env:PROD_TOKEN\",\"from\":\"auth in context prod\"}},",
                "\"identity\":{{\"value\":{{\"subject\":\"{subject}\",\"tenant\":\"{tenant}\"}},",
                "\"from\":\"identity in context prod\"}},",
                "\"output\":{{\"value\":\"json\",\"from\":\"-o\"}}}}\n"
            ),
            config = json_path(&config),
            subject = B_SUBJECT,
            tenant = B_TENANT,
        )
    );
    assert_eq!(text(&out.stderr), "");
}

/// The read cap `read_capped` refuses a local file over, 1 MiB.
const CAP: usize = 1_048_576;

#[test]
fn set_refuses_a_config_write_over_the_read_cap() {
    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    // Written exactly as the CLI serializes the file, so the file's own text
    // is what `context set` re-serializes: 30 bytes are left under the cap,
    // and the context the run adds below serializes to 40 bytes.
    let prefix = "current-context: big\ncontexts:\n  big:\n    auth:\n      kind: static-bearer\n      token-env: ";
    let padded = format!("{prefix}{}\n", "B".repeat(CAP - 30 - prefix.len() - 1));
    assert_eq!(padded.len(), CAP - 30);
    write(&config, &padded);
    let before = std::fs::read(&config).expect("cannot read the config file");

    let out = run(
        &["context", "set", "extra", "--broker", "http://127.0.0.1:9"],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"usage","status":null,"code":null,"detail":"cannot "#,
                r#"write the config file {0} (from the context being saved): larger than "#,
                r#"the 1 MiB cap","resource_type":null,"resource_name":null}}}}"#,
                "\n"
            ),
            json_path(&config)
        )
    );
    assert_eq!(
        std::fs::read(&config).expect("cannot read the config file"),
        before,
        "the file is unchanged"
    );
}

#[test]
fn set_creates_a_nested_config_directory() {
    let dir = temp_dir();
    let config = dir.path().join("a/b/config.yaml");
    assert!(!config.exists(), "the config file exists before the run");

    let out = run(
        &[
            "context",
            "set",
            "e2e-a",
            "--broker",
            "http://127.0.0.1:8080",
        ],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(
        read(&config),
        "contexts:\n  e2e-a:\n    broker: http://127.0.0.1:8080\n"
    );
    let entries = std::fs::read_dir(config.parent().expect("the config file has a parent"));
    let Ok(entries) = entries else {
        panic!("cannot read the config dir");
    };
    let names: Vec<OsString> = entries.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, vec![OsString::from("config.yaml")]);
}

#[cfg(unix)]
#[test]
fn set_refuses_a_token_file_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = temp_dir();
    let config = dir.path().join("config.yaml");
    write(&config, TWO_CONTEXTS);
    let before = std::fs::read(&config).expect("cannot read the config file");
    let token_file = OsStr::from_bytes(b"tok\xff");

    let out = run_os(
        &[
            OsString::from("context"),
            OsString::from("set"),
            OsString::from("e2e-a"),
            OsString::from("--auth"),
            OsString::from("static-bearer"),
            OsString::from("--token-file"),
            token_file.to_owned(),
        ],
        &[("EVENTCTL_CONFIG", utf8(&config))],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
            r#"setting: --token-file is not valid UTF-8","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(
        std::fs::read(&config).expect("cannot read the config file"),
        before,
        "the file is unchanged"
    );
}

#[cfg(unix)]
#[test]
fn set_refuses_a_config_flag_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = temp_dir();
    let not_utf8 = OsStr::from_bytes(b"\xff/config.yaml");
    assert!(!dir.path().join(not_utf8).exists());

    let out = run_os(
        &[
            OsString::from("context"),
            OsString::from("set"),
            OsString::from("e2e-a"),
            OsString::from("--broker"),
            OsString::from("http://127.0.0.1:8080"),
            OsString::from("--config"),
            not_utf8.to_owned(),
        ],
        &[],
    );

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
            r#"setting: --config is not valid UTF-8","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
}
