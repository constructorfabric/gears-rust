use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use secrecy::ExposeSecret;
use tempfile::TempDir;
use uuid::Uuid;

use super::{
    ConfigSource, ContextResolver, ContextSelection, DEFAULT_FILE, Environment, Flags,
    MAX_LOCAL_READ_BYTES, ReadCappedError, ResolveError, ResolvedContext, SettingOrigin,
    StdoutKind, read_capped,
};
use crate::exit::ExitCode;
use crate::identity::IdentitySource;
use crate::output::OutputFormat;
use crate::signin::{Credential, SignInError, StaticToken, TokenSource};
use crate::transport::{BrokerEndpoint, RawBrokerUrl};

fn valid_vars() -> HashMap<String, String> {
    [
        ("EVENTCTL_BROKER", "http://127.0.0.1:8080"),
        ("EVENTCTL_TOKEN", "unit-test-token"),
        (
            "EVENTCTL_IDENTITY_SUBJECT",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ),
        (
            "EVENTCTL_IDENTITY_TENANT",
            "00000000-0000-0000-0000-000000000002",
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect()
}

fn output_for(stdout: StdoutKind, flags: &Flags) -> OutputFormat {
    let resolver = ContextResolver::new(Environment::from_vars(valid_vars(), stdout));
    let Ok(context) = resolver.resolve(flags) else {
        panic!("valid settings did not resolve");
    };
    context.output()
}

/// Only `output()` is asserted: the resolved context holds the bearer token
/// and has no `PartialEq`, and the other settings have their own tests.
#[test]
fn the_output_defaults_to_a_table_on_a_terminal_and_json_on_a_pipe() {
    let json = Flags {
        output: Some(OutputFormat::Json),
        ..Flags::default()
    };

    assert_eq!(
        output_for(StdoutKind::Terminal, &Flags::default()),
        OutputFormat::Table
    );
    assert_eq!(
        output_for(StdoutKind::Pipe, &Flags::default()),
        OutputFormat::Json
    );
    assert_eq!(output_for(StdoutKind::Terminal, &json), OutputFormat::Json);
}

const SUBJECT_ENV: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);
const TENANT_ENV: Uuid = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb);
const SUBJECT_CURRENT: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
const TENANT_CURRENT: Uuid = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
const SUBJECT_CHOSEN: Uuid = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);
const TENANT_CHOSEN: Uuid = Uuid::from_u128(0x4444_4444_4444_4444_4444_4444_4444_4444);
const SUBJECT_BY_VAR: Uuid = Uuid::from_u128(0x5555_5555_5555_5555_5555_5555_5555_5555);
const TENANT_BY_VAR: Uuid = Uuid::from_u128(0x6666_6666_6666_6666_6666_6666_6666_6666);

/// A JWT whose payload reads, with the claim names `sub2` and `tenant2`,
/// [`SUBJECT_CLAIMS`] and [`TENANT_CLAIMS`], issued by [`ISSUER`] until the
/// fixed epoch `1_796_223_600` (`2026-12-02T15:00:00Z`).
const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lkcC5leGFtcGxlL3JlYWxtcy9yIiwiZXhwIjoxNzk2MjIzNjAwLCJzdWIyIjoiYWFhYWFhYWEtYWFhYS1hYWFhLWFhYWEtYWFhYWFhYWFhYWFhIiwidGVuYW50MiI6IjExMTExMTExLTExMTEtMTExMS0xMTExLTExMTExMTExMTExMSJ9.c2ln";
const ISSUER: &str = "https://idp.example/realms/r";
const SUBJECT_CLAIMS: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);
const TENANT_CLAIMS: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);

/// The `exp` of [`JWT`]: `2026-12-02T15:00:00Z`.
fn claims_expires_at() -> DateTime<Utc> {
    let Some(expires_at) = DateTime::from_timestamp(1_796_223_600, 0) else {
        panic!("the fixed expiry is a valid timestamp");
    };
    expires_at
}

const CONFIG: &str = "current-context: current
contexts:
  current:
    broker: http://current.example:8080
    allow-insecure-http: true
    registry: http://current-registry.example:8080
    auth:
      kind: static-bearer
      token-file: current-token
    identity:
      subject: 11111111-1111-1111-1111-111111111111
      tenant: 22222222-2222-2222-2222-222222222222
  chosen:
    broker: http://chosen.example:8080
    allow-insecure-http: true
    registry: http://chosen-registry.example:8080
    auth:
      kind: static-bearer
      token-env: CHOSEN_TOKEN
    identity:
      subject: 33333333-3333-3333-3333-333333333333
      tenant: 44444444-4444-4444-4444-444444444444
  by-var:
    broker: http://by-var.example:8080
    allow-insecure-http: true
    registry: http://by-var-registry.example:8080
    auth:
      kind: static-bearer
      token-env: BY_VAR_TOKEN
    identity:
      subject: 55555555-5555-5555-5555-555555555555
      tenant: 66666666-6666-6666-6666-666666666666
  claims:
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-env: CLAIMS_TOKEN
    identity:
      claims:
        subject: sub2
        tenant: tenant2
  bare: {}
  ftp-broker:
    broker: ftp://ftp.example
  lost-token:
    auth:
      kind: static-bearer
      token-file: absent-token
  bad-subject:
    identity:
      subject: not-a-uuid
      tenant: 22222222-2222-2222-2222-222222222222
  no-registry:
    broker: http://no-registry.example:8080
    allow-insecure-http: true
    auth:
      kind: static-bearer
      token-env: NO_REGISTRY_TOKEN
    identity:
      subject: 77777777-7777-7777-7777-777777777777
      tenant: 88888888-8888-8888-8888-888888888888
  bad-registry:
    broker: http://bad.example:8080
    allow-insecure-http: true
    registry: ftp://ftp.example
    auth:
      kind: static-bearer
      token-env: BAD_REGISTRY_TOKEN
    identity:
      subject: 12121212-1212-1212-1212-121212121212
      tenant: 13131313-1313-1313-1313-131313131313
  remote-registry:
    broker: http://127.0.0.1:8080
    registry: http://10.0.0.1:8081
    auth:
      kind: static-bearer
      token-env: REMOTE_REGISTRY_TOKEN
    identity:
      subject: 14141414-1414-1414-1414-141414141414
      tenant: 15151515-1515-1515-1515-151515151515
";

/// The default file a config dir holds: one context with only a broker.
const DEFAULT_CONFIG: &str = "current-context: home
contexts:
  home:
    broker: http://home.example:8080
    allow-insecure-http: true
";

/// A config dir, inside the fixture's dir, whose default file is a
/// directory, so reading it fails with an error other than "not found".
const DIRECTORY_AS_DEFAULT_FILE: &str = "directory-config/eventctl/config.yaml";

/// (broker URL, output, bearer, subject, tenant, identity source).
type Settings = (
    &'static str,
    OutputFormat,
    &'static str,
    Uuid,
    Uuid,
    IdentitySource,
);

struct Case {
    label: &'static str,
    env: Environment,
    flags: Flags,
    expected: Result<Settings, ResolveError>,
}

/// A config file, its token file and a config dir whose default file is a
/// directory in one temp dir; a config dir holding `eventctl/config.yaml`;
/// and an empty config dir.
struct Fixture {
    dir: TempDir,
    default_dir: TempDir,
    empty_dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let (Ok(dir), Ok(default_dir), Ok(empty_dir)) =
            (TempDir::new(), TempDir::new(), TempDir::new())
        else {
            panic!("cannot create the temp dirs");
        };
        let eventctl_dir = default_dir.path().join("eventctl");
        let written = std::fs::write(dir.path().join("config.yaml"), CONFIG)
            .and_then(|()| std::fs::write(dir.path().join("current-token"), "token-from-file\n"))
            .and_then(|()| std::fs::create_dir(&eventctl_dir))
            .and_then(|()| std::fs::write(eventctl_dir.join("config.yaml"), DEFAULT_CONFIG))
            .and_then(|()| std::fs::create_dir_all(dir.path().join(DIRECTORY_AS_DEFAULT_FILE)));
        assert!(written.is_ok(), "cannot write the fixture: {written:?}");
        Self {
            dir,
            default_dir,
            empty_dir,
        }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.yaml")
    }

    fn absent(&self) -> PathBuf {
        self.dir.path().join("absent.yaml")
    }

    /// `vars` plus `EVENTCTL_CONFIG` naming the fixture's file; stdout is a
    /// pipe and there is no default config dir.
    fn env(&self, vars: &[(&str, &str)]) -> Environment {
        let config = self.config().display().to_string();
        let mut all = vars.to_vec();
        all.push(("EVENTCTL_CONFIG", &config));
        bare_env(&all)
    }
}

/// Exactly `vars`; stdout is a pipe and there is no default config dir.
fn bare_env(vars: &[(&str, &str)]) -> Environment {
    let vars = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Environment::from_vars(vars, StdoutKind::Pipe)
}

fn raw_broker(url: &str) -> RawBrokerUrl {
    let Ok(raw) = url.parse::<RawBrokerUrl>();
    raw
}

fn broker_and_output_cases(fx: &Fixture) -> Vec<Case> {
    let token_and_identity = [
        ("EVENTCTL_TOKEN", "token-from-env"),
        (
            "EVENTCTL_IDENTITY_SUBJECT",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ),
        (
            "EVENTCTL_IDENTITY_TENANT",
            "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        ),
    ];
    vec![
        Case {
            label: "broker: the flag wins over the variable and the context",
            env: fx.env(&[("EVENTCTL_BROKER", "http://env.example:8080")]),
            flags: Flags {
                broker: Some(raw_broker("http://flag.example:8080")),
                ..Flags::default()
            },
            expected: Ok((
                "http://flag.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "broker: the variable wins over the context",
            env: fx.env(&[("EVENTCTL_BROKER", "http://env.example:8080")]),
            flags: Flags::default(),
            expected: Ok((
                "http://env.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "broker: an empty flag and an empty variable fall to the context",
            env: fx.env(&[("EVENTCTL_BROKER", "")]),
            flags: Flags {
                broker: Some(raw_broker("")),
                ..Flags::default()
            },
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "broker: none anywhere is a usage error",
            env: fx.env(&token_and_identity),
            flags: Flags {
                context: Some("bare".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::NoBroker),
        },
        Case {
            label: "broker: a context broker that is not http names its key",
            env: fx.env(&token_and_identity),
            flags: Flags {
                context: Some("ftp-broker".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::NotAnHttpUrl {
                origin: SettingOrigin::Context {
                    key: "broker",
                    context: "ftp-broker".to_owned(),
                },
            }),
        },
        Case {
            label: "output: the flag wins over the default",
            env: fx.env(&[]),
            flags: Flags {
                output: Some(OutputFormat::Table),
                ..Flags::default()
            },
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Table,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
    ]
}

fn token_cases(fx: &Fixture) -> Vec<Case> {
    let chosen = Flags {
        context: Some("chosen".to_owned()),
        ..Flags::default()
    };
    vec![
        Case {
            label: "token: EVENTCTL_TOKEN wins over token-file",
            env: fx.env(&[("EVENTCTL_TOKEN", "token-from-env")]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-env",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "token: EVENTCTL_TOKEN wins over token-env",
            env: fx.env(&[
                ("EVENTCTL_TOKEN", "token-from-env"),
                ("CHOSEN_TOKEN", "token-from-chosen"),
            ]),
            flags: chosen.clone(),
            expected: Ok((
                "http://chosen.example:8080/",
                OutputFormat::Json,
                "token-from-env",
                SUBJECT_CHOSEN,
                TENANT_CHOSEN,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "token: token-env reads the variable it names",
            env: fx.env(&[("CHOSEN_TOKEN", "token-from-chosen")]),
            flags: chosen.clone(),
            expected: Ok((
                "http://chosen.example:8080/",
                OutputFormat::Json,
                "token-from-chosen",
                SUBJECT_CHOSEN,
                TENANT_CHOSEN,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "token: an empty EVENTCTL_TOKEN falls to the context's token-file",
            env: fx.env(&[("EVENTCTL_TOKEN", "")]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "token: a token-env variable that is not set names that variable",
            env: fx.env(&[]),
            flags: chosen,
            expected: Err(ResolveError::Credential(SignInError::NoCredential {
                origin: TokenSource::Env("CHOSEN_TOKEN".to_owned()),
            })),
        },
        Case {
            label: "token: a token-file that is missing names the file",
            env: fx.env(&[]),
            flags: Flags {
                broker: Some(raw_broker("http://flag.example:8080")),
                context: Some("lost-token".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::Credential(SignInError::Unreadable {
                origin: TokenSource::File(fx.dir.path().join("absent-token")),
                kind: ErrorKind::NotFound,
            })),
        },
        Case {
            label: "token: none anywhere names EVENTCTL_TOKEN",
            env: fx.env(&[]),
            flags: Flags {
                broker: Some(raw_broker("http://flag.example:8080")),
                context: Some("bare".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::Credential(SignInError::NoCredential {
                origin: TokenSource::Env("EVENTCTL_TOKEN".to_owned()),
            })),
        },
    ]
}

fn identity_cases(fx: &Fixture) -> Vec<Case> {
    vec![
        Case {
            label: "identity: the variable pair wins over the context",
            env: fx.env(&[
                (
                    "EVENTCTL_IDENTITY_SUBJECT",
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                ),
                (
                    "EVENTCTL_IDENTITY_TENANT",
                    "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
                ),
            ]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_ENV,
                TENANT_ENV,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "identity: the subject variable alone falls to the context",
            env: fx.env(&[(
                "EVENTCTL_IDENTITY_SUBJECT",
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            )]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "identity: the tenant variable alone falls to the context",
            env: fx.env(&[(
                "EVENTCTL_IDENTITY_TENANT",
                "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            )]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "identity: none anywhere is a usage error",
            env: fx.env(&[("EVENTCTL_TOKEN", "token-from-env")]),
            flags: Flags {
                broker: Some(raw_broker("http://flag.example:8080")),
                context: Some("bare".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::NoIdentity),
        },
        Case {
            label: "identity: a context subject that is not a UUID names its key",
            env: fx.env(&[("EVENTCTL_TOKEN", "token-from-env")]),
            flags: Flags {
                broker: Some(raw_broker("http://flag.example:8080")),
                context: Some("bad-subject".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::NotAUuid {
                origin: SettingOrigin::Context {
                    key: "identity.subject",
                    context: "bad-subject".to_owned(),
                },
            }),
        },
        Case {
            label: "identity: a claims context reads the token's payload",
            env: fx.env(&[
                ("EVENTCTL_BROKER", "http://env.example:8080"),
                ("CLAIMS_TOKEN", JWT),
            ]),
            flags: Flags {
                context: Some("claims".to_owned()),
                ..Flags::default()
            },
            expected: Ok((
                "http://env.example:8080/",
                OutputFormat::Json,
                JWT,
                SUBJECT_CLAIMS,
                TENANT_CLAIMS,
                IdentitySource::TokenClaims {
                    issuer: ISSUER.to_owned(),
                    expires_at: claims_expires_at(),
                },
            )),
        },
        Case {
            label: "identity: the variable pair wins over a claims context",
            env: fx.env(&[
                ("EVENTCTL_BROKER", "http://env.example:8080"),
                ("CLAIMS_TOKEN", JWT),
                (
                    "EVENTCTL_IDENTITY_SUBJECT",
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                ),
                (
                    "EVENTCTL_IDENTITY_TENANT",
                    "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
                ),
            ]),
            flags: Flags {
                context: Some("claims".to_owned()),
                ..Flags::default()
            },
            expected: Ok((
                "http://env.example:8080/",
                OutputFormat::Json,
                JWT,
                SUBJECT_ENV,
                TENANT_ENV,
                IdentitySource::Context,
            )),
        },
    ]
}

fn selection_cases(fx: &Fixture) -> Vec<Case> {
    // The broker is loopback: with no selected context there is no
    // allow-insecure-http to set, so a remote clear-text broker would be
    // refused before these cases could prove what they are for.
    let env_only = [
        ("EVENTCTL_BROKER", "http://127.0.0.1:8080"),
        ("EVENTCTL_TOKEN", "token-from-env"),
        (
            "EVENTCTL_IDENTITY_SUBJECT",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ),
        (
            "EVENTCTL_IDENTITY_TENANT",
            "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        ),
    ];
    let env_only_settings = Ok((
        "http://127.0.0.1:8080/",
        OutputFormat::Json,
        "token-from-env",
        SUBJECT_ENV,
        TENANT_ENV,
        IdentitySource::Context,
    ));
    let absent = fx.absent().display().to_string();
    vec![
        Case {
            label: "selection: --context wins over EVENTCTL_CONTEXT and current-context",
            env: fx.env(&[
                ("EVENTCTL_CONTEXT", "by-var"),
                ("CHOSEN_TOKEN", "token-from-chosen"),
                ("BY_VAR_TOKEN", "token-from-by-var"),
            ]),
            flags: Flags {
                context: Some("chosen".to_owned()),
                ..Flags::default()
            },
            expected: Ok((
                "http://chosen.example:8080/",
                OutputFormat::Json,
                "token-from-chosen",
                SUBJECT_CHOSEN,
                TENANT_CHOSEN,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "selection: EVENTCTL_CONTEXT wins over current-context",
            env: fx.env(&[
                ("EVENTCTL_CONTEXT", "by-var"),
                ("BY_VAR_TOKEN", "token-from-by-var"),
            ]),
            flags: Flags::default(),
            expected: Ok((
                "http://by-var.example:8080/",
                OutputFormat::Json,
                "token-from-by-var",
                SUBJECT_BY_VAR,
                TENANT_BY_VAR,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "selection: current-context applies when nothing else selects",
            env: fx.env(&[]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "selection: a name the file does not hold is a usage error",
            env: fx.env(&[("EVENTCTL_CONTEXT", "nope")]),
            flags: Flags::default(),
            expected: Err(ResolveError::NoSuchContext {
                name: "nope".to_owned(),
                path: fx.config(),
                selected_by: ContextSelection::Var,
            }),
        },
        Case {
            label: "selection: --context without any config file is a usage error",
            env: bare_env(&env_only),
            flags: Flags {
                context: Some("chosen".to_owned()),
                ..Flags::default()
            },
            expected: Err(ResolveError::NoConfigFile {
                name: "chosen".to_owned(),
                selected_by: ContextSelection::Flag,
            }),
        },
        Case {
            label: "file: --config wins over EVENTCTL_CONFIG",
            env: bare_env(&[("EVENTCTL_CONFIG", absent.as_str())]),
            flags: Flags {
                config: Some(fx.config()),
                ..Flags::default()
            },
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "file: a file EVENTCTL_CONFIG names that is missing is a usage error",
            env: bare_env(&[("EVENTCTL_CONFIG", absent.as_str())]),
            flags: Flags::default(),
            expected: Err(ResolveError::ConfigUnreadable {
                path: fx.absent(),
                from: ConfigSource::Var,
                kind: ErrorKind::NotFound,
            }),
        },
        Case {
            label: "file: the default file in the config dir is read",
            env: bare_env(&env_only[1..]).with_config_dir(fx.default_dir.path().to_owned()),
            flags: Flags::default(),
            expected: Ok((
                "http://home.example:8080/",
                OutputFormat::Json,
                "token-from-env",
                SUBJECT_ENV,
                TENANT_ENV,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "file: a config dir without the default file means no contexts",
            env: bare_env(&env_only).with_config_dir(fx.empty_dir.path().to_owned()),
            flags: Flags::default(),
            expected: env_only_settings.clone(),
        },
        Case {
            label: "file: a default file that cannot be read is a usage error",
            env: bare_env(&env_only).with_config_dir(fx.dir.path().join("directory-config")),
            flags: Flags::default(),
            // The path is joined as the resolver joins it, so the separators
            // match on Windows too. Opening a directory as a file fails with
            // `IsADirectory` on Unix and `PermissionDenied` on Windows.
            expected: Err(ResolveError::ConfigUnreadable {
                path: fx.dir.path().join("directory-config").join(DEFAULT_FILE),
                from: ConfigSource::Default,
                kind: if cfg!(windows) {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::IsADirectory
                },
            }),
        },
        Case {
            label: "file: no config dir and no selection use flags and variables only",
            env: bare_env(&env_only),
            flags: Flags::default(),
            expected: env_only_settings,
        },
    ]
}

/// An empty flag or variable naming the config file or the context counts
/// as unset: one case per source.
fn empty_selection_cases(fx: &Fixture) -> Vec<Case> {
    vec![
        Case {
            label: "file: an empty --config falls to the file EVENTCTL_CONFIG names",
            env: fx
                .env(&[])
                .with_config_dir(fx.default_dir.path().to_owned()),
            flags: Flags {
                config: Some(PathBuf::new()),
                ..Flags::default()
            },
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "file: an empty EVENTCTL_CONFIG falls to the default file",
            env: bare_env(&[
                ("EVENTCTL_CONFIG", ""),
                ("EVENTCTL_TOKEN", "token-from-env"),
                (
                    "EVENTCTL_IDENTITY_SUBJECT",
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                ),
                (
                    "EVENTCTL_IDENTITY_TENANT",
                    "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
                ),
            ])
            .with_config_dir(fx.default_dir.path().to_owned()),
            flags: Flags::default(),
            expected: Ok((
                "http://home.example:8080/",
                OutputFormat::Json,
                "token-from-env",
                SUBJECT_ENV,
                TENANT_ENV,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "selection: an empty --context falls to EVENTCTL_CONTEXT",
            env: fx.env(&[
                ("EVENTCTL_CONTEXT", "by-var"),
                ("BY_VAR_TOKEN", "token-from-by-var"),
            ]),
            flags: Flags {
                context: Some(String::new()),
                ..Flags::default()
            },
            expected: Ok((
                "http://by-var.example:8080/",
                OutputFormat::Json,
                "token-from-by-var",
                SUBJECT_BY_VAR,
                TENANT_BY_VAR,
                IdentitySource::Context,
            )),
        },
        Case {
            label: "selection: an empty EVENTCTL_CONTEXT falls to current-context",
            env: fx.env(&[("EVENTCTL_CONTEXT", "")]),
            flags: Flags::default(),
            expected: Ok((
                "http://current.example:8080/",
                OutputFormat::Json,
                "token-from-file",
                SUBJECT_CURRENT,
                TENANT_CURRENT,
                IdentitySource::Context,
            )),
        },
    ]
}

fn settings(
    context: &ResolvedContext,
) -> (String, OutputFormat, String, Uuid, Uuid, IdentitySource) {
    (
        context.broker().url().to_owned(),
        context.output(),
        context.credential().bearer().expose_secret().to_owned(),
        context.identity().subject(),
        context.identity().tenant(),
        context.identity().source().clone(),
    )
}

#[test]
fn a_flag_overrides_the_environment_which_overrides_the_context() {
    let fx = Fixture::new();
    let cases = [
        broker_and_output_cases(&fx),
        token_cases(&fx),
        identity_cases(&fx),
        selection_cases(&fx),
        empty_selection_cases(&fx),
    ]
    .into_iter()
    .flatten();

    for case in cases {
        let resolved = ContextResolver::new(case.env)
            .resolve(&case.flags)
            .map(|context| settings(&context));
        let actual = resolved
            .as_ref()
            .map(|(broker, output, bearer, subject, tenant, source)| {
                (
                    broker.as_str(),
                    *output,
                    bearer.as_str(),
                    *subject,
                    *tenant,
                    source.clone(),
                )
            });

        assert_eq!(
            actual,
            case.expected.as_ref().cloned(),
            "case {}",
            case.label
        );
    }
}

#[test]
fn the_no_config_directory_line_is_pinned() {
    let resolver = ContextResolver::new(Environment::from_vars(HashMap::new(), StdoutKind::Pipe));

    let error = resolver
        .config_path(&Flags::default())
        .expect_err("a resolver with no config dir answered a path");

    assert_eq!(error, ResolveError::NoConfigDir);
    assert_eq!(
        error.to_string(),
        "no config directory: pass --config or set EVENTCTL_CONFIG"
    );
    assert_eq!(error.exit_code(), ExitCode::USAGE);
}

#[test]
fn a_token_file_loses_one_trailing_newline_only() {
    let path = Path::new("/run/secrets/eventctl-token");
    let source = TokenSource::File(path.to_owned());
    let cases = [
        ("one LF", "t\n", Ok("t")),
        ("one CRLF", "t\r\n", Ok("t")),
        ("two LFs", "t\n\n", Ok("t\n")),
        ("spaces", " t ", Ok(" t ")),
        (
            "only an LF",
            "\n",
            Err(SignInError::NoCredential {
                origin: source.clone(),
            }),
        ),
    ];

    for (case, contents, expected) in cases {
        let read = StaticToken::read(&source, |_| Ok(Some(contents.to_owned())));
        let bearer = read
            .as_ref()
            .map(|token| {
                Credential::StaticBearer(token.clone())
                    .bearer()
                    .expose_secret()
                    .to_owned()
            })
            .map_err(|error| (*error).clone());

        assert_eq!(bearer, expected.map(str::to_owned), "case {case}");
        if let Err(error) = read {
            assert_eq!(
                ResolveError::from(error).exit_code(),
                ExitCode::UNAUTHENTICATED,
                "case {case}"
            );
        }
    }
}

#[test]
fn the_policy_refuses_a_remote_credential_at_resolve() {
    let fx = Fixture::new();
    let vars = [
        ("EVENTCTL_BROKER", "http://10.0.0.1:8080"),
        ("EVENTCTL_TOKEN", "token-from-env"),
        (
            "EVENTCTL_IDENTITY_SUBJECT",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ),
        (
            "EVENTCTL_IDENTITY_TENANT",
            "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        ),
    ];

    // `bare` sets no allow-insecure-http, so the clear-text credential to the
    // remote broker is refused.
    let refused = ContextResolver::new(fx.env(&vars)).resolve(&Flags {
        context: Some("bare".to_owned()),
        ..Flags::default()
    });
    let Err(error) = refused else {
        panic!("a clear-text credential to a remote host resolved");
    };
    let Ok(endpoint) = BrokerEndpoint::parse("http://10.0.0.1:8080") else {
        panic!("the broker URL does not parse");
    };
    assert_eq!(error, ResolveError::ClearTextCredential { endpoint });
    assert_eq!(
        error.to_string(),
        "refusing a clear-text credential to http://10.0.0.1:8080/: set allow-insecure-http: true in the selected context, or use https"
    );
    assert_eq!(error.exit_code(), ExitCode::USAGE);

    // The current context sets allow-insecure-http: true, so the same run
    // resolves.
    let Ok(context) = ContextResolver::new(fx.env(&vars)).resolve(&Flags::default()) else {
        panic!("the context's allow-insecure-http did not allow the credential");
    };
    assert_eq!(context.broker().url(), "http://10.0.0.1:8080/");
    assert_eq!(context.output(), OutputFormat::Json);
    assert_eq!(
        context.credential().bearer().expose_secret(),
        "token-from-env"
    );
    assert_eq!(context.identity().subject(), SUBJECT_ENV);
    assert_eq!(context.identity().tenant(), TENANT_ENV);
}

/// (registry URL, where the registry setting came from); the URL is empty and
/// the origin `None` when no source set one.
fn registry_of(context: &ResolvedContext) -> (String, Option<String>) {
    (
        context
            .registry()
            .map(|registry| registry.url().to_owned())
            .unwrap_or_default(),
        context.registry_origin().map(ToString::to_string),
    )
}

#[test]
fn the_registry_setting_precedence() {
    type Expected = Result<(&'static str, Option<&'static str>), ResolveError>;
    let fx = Fixture::new();
    let cases: [(&'static str, Environment, Flags, Expected); 5] = [
        (
            "registry: the flag wins over the variable and the context",
            fx.env(&[("EVENTCTL_REGISTRY", "http://env-registry.example:8080")]),
            Flags {
                registry: Some(raw_broker("http://flag-registry.example:8080")),
                ..Flags::default()
            },
            Ok(("http://flag-registry.example:8080/", Some("--registry"))),
        ),
        (
            "registry: the variable wins over the context",
            fx.env(&[("EVENTCTL_REGISTRY", "http://env-registry.example:8080")]),
            Flags::default(),
            Ok((
                "http://env-registry.example:8080/",
                Some("EVENTCTL_REGISTRY"),
            )),
        ),
        (
            "registry: an empty flag and an empty variable fall to the context",
            fx.env(&[("EVENTCTL_REGISTRY", "")]),
            Flags {
                registry: Some(raw_broker("")),
                ..Flags::default()
            },
            Ok((
                "http://current-registry.example:8080/",
                Some("registry in context current"),
            )),
        ),
        (
            "registry: none anywhere leaves no registry",
            fx.env(&[("NO_REGISTRY_TOKEN", "token-from-env")]),
            Flags {
                context: Some("no-registry".to_owned()),
                ..Flags::default()
            },
            Ok(("", None)),
        ),
        (
            "registry: a context registry that is not http names its key",
            fx.env(&[("BAD_REGISTRY_TOKEN", "token-from-env")]),
            Flags {
                context: Some("bad-registry".to_owned()),
                ..Flags::default()
            },
            Err(ResolveError::NotAnHttpUrl {
                origin: SettingOrigin::Context {
                    key: "registry",
                    context: "bad-registry".to_owned(),
                },
            }),
        ),
    ];

    for (label, env, flags, expected) in cases {
        let resolved = ContextResolver::new(env)
            .resolve(&flags)
            .map(|context| registry_of(&context));
        assert_eq!(
            resolved,
            expected.map(|(url, origin)| (url.to_owned(), origin.map(str::to_owned))),
            "case {label}"
        );
    }
}

/// A self-signed CA certificate, PEM.
fn ca_pem() -> String {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};

    let (Ok(mut params), Ok(key)) = (
        CertificateParams::new(Vec::<String>::new()),
        KeyPair::generate(),
    ) else {
        panic!("cannot generate the CA parameters");
    };
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let Ok(ca) = CertifiedIssuer::self_signed(params, key) else {
        panic!("cannot self-sign the CA");
    };
    ca.pem()
}

/// A directory holding `config.yaml`, whose current context `tls` reaches
/// `broker` with `tls.ca: ca.crt`, and `ca.crt` itself when `ca` is given.
fn tls_config(broker: &str, ca: Option<&str>) -> TempDir {
    let Ok(dir) = TempDir::new() else {
        panic!("cannot create the temp dir");
    };
    let config = format!(
        "current-context: tls
contexts:
  tls:
    broker: {broker}
    auth:
      kind: static-bearer
      token-env: TLS_TOKEN
    identity:
      subject: 11111111-1111-1111-1111-111111111111
      tenant: 22222222-2222-2222-2222-222222222222
    tls:
      ca: ca.crt
"
    );
    let written = std::fs::write(dir.path().join("config.yaml"), config).and_then(|()| match ca {
        Some(pem) => std::fs::write(dir.path().join("ca.crt"), pem),
        None => Ok(()),
    });
    assert!(written.is_ok(), "cannot write the fixture: {written:?}");
    dir
}

fn resolve_in(dir: &TempDir, flags: &Flags) -> Result<ResolvedContext, ResolveError> {
    let config = dir.path().join("config.yaml").display().to_string();
    ContextResolver::new(bare_env(&[
        ("EVENTCTL_CONFIG", config.as_str()),
        ("TLS_TOKEN", "token-from-env"),
    ]))
    .resolve(flags)
}

#[test]
fn a_context_tls_block_reaches_the_broker_over_https_only() {
    let ca = ca_pem();

    // The context's broker, and a broker the flag names, are both reached
    // under the context's bundle, its relative `ca` joined to the file's
    // directory.
    let dir = tls_config("https://broker.example:8443", Some(&ca));
    let expected_ca = Some(dir.path().join("ca.crt"));
    for flags in [
        Flags::default(),
        Flags {
            broker: Some(raw_broker("https://other.example:8443")),
            ..Flags::default()
        },
    ] {
        let Ok(context) = resolve_in(&dir, &flags) else {
            panic!("an https broker with a loadable ca did not resolve");
        };
        assert_eq!(
            context.broker().tls().map(|spec| spec.ca.clone()),
            Some(expected_ca.clone()),
            "flags {flags:?}"
        );
    }

    // A plaintext broker is refused before any client exists, whichever
    // host it names.
    for broker in ["http://127.0.0.1:8080", "http://10.0.0.1:8080"] {
        let dir = tls_config(broker, Some(&ca));
        let Err(error) = resolve_in(&dir, &Flags::default()) else {
            panic!("{broker} resolved under a tls block");
        };
        let Ok(endpoint) = BrokerEndpoint::parse(broker) else {
            panic!("the broker URL does not parse");
        };
        assert_eq!(
            error.to_string(),
            format!("context tls sets tls, so the broker must be an https URL, not {endpoint}")
        );
        assert_eq!(
            error,
            ResolveError::TlsNeedsHttps {
                context: "tls".to_owned(),
                endpoint,
            }
        );
        assert_eq!(error.exit_code(), ExitCode::USAGE);
    }

    // A ca file that cannot be read is a usage error naming the context.
    let dir = tls_config("https://broker.example:8443", None);
    let Err(error) = resolve_in(&dir, &Flags::default()) else {
        panic!("a missing ca file resolved");
    };
    assert!(
        matches!(&error, ResolveError::TlsUnloadable { context, .. } if context == "tls"),
        "{error:?}"
    );
    assert_eq!(error.exit_code(), ExitCode::USAGE);
}

#[test]
fn a_context_without_tls_keeps_the_default_transport() {
    let fx = Fixture::new();
    let Ok(context) = ContextResolver::new(fx.env(&[])).resolve(&Flags::default()) else {
        panic!("the current context did not resolve");
    };
    assert_eq!(context.broker().tls(), None);
}

#[test]
fn the_clear_text_policy_covers_the_registry() {
    let fx = Fixture::new();

    // The remote-registry context sets no allow-insecure-http, so the
    // clear-text registry setting is refused like a clear-text broker.
    let refused = ContextResolver::new(fx.env(&[("REMOTE_REGISTRY_TOKEN", "token-from-env")]))
        .resolve(&Flags {
            context: Some("remote-registry".to_owned()),
            ..Flags::default()
        });
    let Err(error) = refused else {
        panic!("a clear-text registry setting resolved");
    };
    let Ok(endpoint) = BrokerEndpoint::parse("http://10.0.0.1:8081") else {
        panic!("the registry URL does not parse");
    };
    assert_eq!(error, ResolveError::ClearTextCredential { endpoint });
    assert_eq!(
        error.to_string(),
        "refusing a clear-text credential to http://10.0.0.1:8081/: set allow-insecure-http: true in the selected context, or use https"
    );
    assert_eq!(error.exit_code(), ExitCode::USAGE);

    // The current context sets allow-insecure-http: true, so the same
    // registry setting resolves.
    let Ok(context) =
        ContextResolver::new(fx.env(&[("EVENTCTL_REGISTRY", "http://10.0.0.1:8081")]))
            .resolve(&Flags::default())
    else {
        panic!("the context's allow-insecure-http did not allow the registry credential");
    };
    assert_eq!(
        context.registry().map(BrokerEndpoint::url),
        Some("http://10.0.0.1:8081/")
    );
    assert_eq!(
        context.registry_origin().map(ToString::to_string),
        Some("EVENTCTL_REGISTRY".to_owned())
    );
}

#[test]
fn a_local_read_at_the_cap_reads_and_over_the_cap_is_refused() {
    let Ok(cap) = usize::try_from(MAX_LOCAL_READ_BYTES) else {
        panic!("the cap does not fit usize");
    };
    let Ok(dir) = TempDir::new() else {
        panic!("cannot create a temp dir");
    };
    let at = dir.path().join("at-cap.bin");
    let written = std::fs::write(&at, vec![b'x'; cap]);
    assert!(written.is_ok(), "cannot write {}", at.display());
    let over = dir.path().join("over-cap.bin");
    let written = std::fs::write(&over, vec![b'x'; cap + 1]);
    assert!(written.is_ok(), "cannot write {}", over.display());

    let Ok(at_text) = read_capped(&at) else {
        panic!("a file at the cap did not read");
    };
    assert_eq!(at_text.len(), cap);

    let Err(error) = read_capped(&over) else {
        panic!("a file over the cap read");
    };
    assert!(matches!(error, ReadCappedError::TooLarge));
    assert_eq!(error.to_string(), "larger than the 1 MiB cap");
}

#[test]
fn a_config_file_over_the_cap_is_a_usage_error() {
    let Ok(dir) = TempDir::new() else {
        panic!("cannot create a temp dir");
    };
    let big = dir.path().join("big.yaml");
    let Ok(cap) = usize::try_from(MAX_LOCAL_READ_BYTES) else {
        panic!("the cap does not fit usize");
    };
    let written = std::fs::write(&big, vec![b'x'; cap + 1]);
    assert!(written.is_ok(), "cannot write {}", big.display());
    let Some(big_path) = big.to_str() else {
        panic!("the temp path {} is not UTF-8", big.display());
    };
    let env = bare_env(&[("EVENTCTL_CONFIG", big_path)]);

    let error = ContextResolver::new(env)
        .resolve(&Flags::default())
        .expect_err("a config file over the cap resolved");

    assert_eq!(
        error,
        ResolveError::ConfigTooLarge {
            path: big.clone(),
            from: ConfigSource::Var,
        }
    );
    assert_eq!(
        error.to_string(),
        format!(
            "cannot read the config file {} (from EVENTCTL_CONFIG): larger than the 1 MiB cap",
            big.display()
        )
    );
    assert_eq!(error.exit_code(), ExitCode::USAGE);
}

#[test]
fn a_token_file_over_the_cap_is_an_unauthenticated_error() {
    let Ok(dir) = TempDir::new() else {
        panic!("cannot create a temp dir");
    };
    let big = dir.path().join("big-token");
    let Ok(cap) = usize::try_from(MAX_LOCAL_READ_BYTES) else {
        panic!("the cap does not fit usize");
    };
    let written = std::fs::write(&big, vec![b'x'; cap + 1]);
    assert!(written.is_ok(), "cannot write {}", big.display());
    let config = dir.path().join("config.yaml");
    let config_text = "current-context: e2e-a
contexts:
  e2e-a:
    broker: http://127.0.0.1:9
    auth:
      kind: static-bearer
      token-file: big-token
    identity:
      subject: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa
      tenant: 11111111-1111-1111-1111-111111111111
";
    let written = std::fs::write(&config, config_text);
    assert!(written.is_ok(), "cannot write {}", config.display());
    let Some(config_path) = config.to_str() else {
        panic!("the temp path {} is not UTF-8", config.display());
    };
    let env = bare_env(&[("EVENTCTL_CONFIG", config_path)]);

    let error = ContextResolver::new(env)
        .resolve(&Flags::default())
        .expect_err("a token file over the cap resolved");

    assert_eq!(
        error,
        ResolveError::Credential(SignInError::Oversize {
            origin: TokenSource::File(dir.path().join("big-token")),
        })
    );
    assert_eq!(
        error.to_string(),
        format!(
            "no credential: token file {} is larger than the 1 MiB cap",
            big.display()
        )
    );
    assert_eq!(error.exit_code(), ExitCode::UNAUTHENTICATED);
}
