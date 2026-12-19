//! `eventctl type` with `--source registry|both`, driven as a process against
//! an httpmock registry (the tenant plane) and, for the join, an httpmock
//! broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets, then asserts the exit code, stdout and stderr whole.
//! The registry mocks require the `Authorization` header with the planted
//! bearer, so the list tests also prove the call is authenticated.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;
use toolkit_gts::gts_id;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

/// The tenant-plane list route the registry client calls (`TENANT_BASE_PATH`
/// plus `/entities`); the platform plane is a different path and must not be
/// used.
const REGISTRY_PATH: &str = "/types-registry/v2/entities";
const BATCH_GET_PATH: &str = "/types-registry/v2/entities:batchGet";
const BEARER: &str = "Bearer cli-test-token";

const PINGED_ID: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~");
const SPREAD_ID: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.demo.spread.v1~");
const NOBODYS_ID: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.nobody.pinged.v1~");
const NOT_AN_ID: &str = "not-a-gts-id";

/// The registered schemas as the registry serves them on the tenant plane.
const PINGED_ENTITY: &str = r#"{"gts_id":"gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~","gts_uuid":"11111111-1111-4111-8111-111111111111","kind":"type_schema","lifecycle_status":"active","ownership":"context_tenant","content":{"type":"object"},"resolved_schema":{"type":["object","null"]},"effective_traits":{"partition_key":"/subject_tenant","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#;
const SPREAD_ENTITY: &str = r#"{"gts_id":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","gts_uuid":"22222222-2222-4222-8222-222222222222","kind":"type_schema","lifecycle_status":"active","ownership":"global","content":{"type":"string"},"resolved_schema":{"type":"string"},"effective_traits":{"partition_key":"/id","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#;

/// The registered schema the registry serves for one `type describe`: the
/// list row's fields plus `origin`, `effective_traits_schema` and
/// `provenance`.
const PINGED_ENTITY_FULL: &str = r#"{"gts_id":"gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~","gts_uuid":"11111111-1111-4111-8111-111111111111","kind":"type_schema","lifecycle_status":"active","ownership":"context_tenant","origin":{"type":"managed","resource_version":7,"created_at":"2026-12-01T10:00:00Z","updated_at":"2026-12-02T09:30:00Z"},"content":{"type":"object"},"resolved_schema":{"type":["object","null"]},"effective_traits":{"partition_key":"/subject_tenant","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"},"effective_traits_schema":{"type":"object"},"provenance":{"compatibility_check_skipped":false}}"#;

/// The registry rows as `type list --source registry` prints them: the
/// registry's field names, the JSON documents as served.
const PINGED_ROW: &str = r#"{"type_id":"gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~","lifecycle_status":"active","ownership":"context_tenant","content":{"type":"object"},"resolved_schema":{"type":["object","null"]},"effective_traits":{"partition_key":"/subject_tenant","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#;
const SPREAD_ROW: &str = r#"{"type_id":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","lifecycle_status":"active","ownership":"global","content":{"type":"string"},"resolved_schema":{"type":"string"},"effective_traits":{"partition_key":"/id","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#;

/// `type describe --source registry` of the pinged type: the list row's
/// fields plus `type_uuid`, `origin`, `effective_traits_schema` and
/// `provenance`.
const PINGED_DETAIL: &str = concat!(
    r#"{"type_id":"gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~","lifecycle_status":"active","ownership":"context_tenant","content":{"type":"object"},"resolved_schema":{"type":["object","null"]},"effective_traits":{"partition_key":"/subject_tenant","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"},"#,
    r#""type_uuid":"11111111-1111-4111-8111-111111111111","origin":{"created_at":"2026-12-01T10:00:00Z","resource_version":7,"type":"managed","updated_at":"2026-12-02T09:30:00Z"},"effective_traits_schema":{"type":"object"},"provenance":{"compatibility_check_skipped":false}}"#
);

/// The lookup answer the registry serves for one `type describe`.
fn lookup(entity_key: &str, status: &str, entity: &str) -> String {
    if status == "found" {
        format!(
            r#"{{"items":[{{"entity_key":"{entity_key}","status":"found","etag":"\"7\"","entity":{entity}}}]}}"#
        )
    } else {
        format!(r#"{{"items":[{{"entity_key":"{entity_key}","status":"{status}"}}]}}"#)
    }
}

/// One page of registered schemas, holding `items` in the wire form.
fn schemas_page(items: &[&str]) -> String {
    format!(
        "{{\"items\":[{}],\"page_info\":{{\"next_cursor\":null}}}}",
        items.join(",")
    )
}

/// The event types the broker serves, in the wire form.
const PINGED_WIRE: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"A loaded type.","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"partition_key":"/subject_tenant","data_schema":{"type":"object"}}"#;

/// A broker URL nothing listens on: the resolver requires a broker setting,
/// and a read with a registry source never contacts the broker.
const UNREACHED_BROKER: &str = "http://127.0.0.1:9";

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
fn type_list_registry_source_lists_the_registered_schemas() {
    let server = MockServer::start();
    let entities = server.mock(|when, then| {
        when.method("GET")
            .path(REGISTRY_PATH)
            .header("authorization", BEARER)
            .query_param("kind", "type_schema");
        then.status(200)
            .header("content-type", "application/json")
            .body(schemas_page(&[PINGED_ENTITY, SPREAD_ENTITY]));
    });
    let registry = server.base_url();

    let out = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "-o",
            "json",
            "type",
            "list",
            "--source",
            "registry",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), format!("[{PINGED_ROW},{SPREAD_ROW}]\n"));
    assert_eq!(text(&out.stderr), "");
    assert_eq!(entities.calls(), 1);
}

#[test]
fn type_list_both_marks_in_broker() {
    let broker_server = MockServer::start();
    let broker_types = broker_server.mock(|when, then| {
        when.method("GET")
            .path("/event-broker/v1/event-types")
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(format!("{{\"items\":[{PINGED_WIRE}],\"page_info\":{{\"next_cursor\":null,\"prev_cursor\":null,\"limit\":25}}}}"));
    });
    let registry_server = MockServer::start();
    let entities = registry_server.mock(|when, then| {
        when.method("GET")
            .path(REGISTRY_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(schemas_page(&[PINGED_ENTITY, SPREAD_ENTITY]));
    });
    let broker = broker_server.base_url();
    let registry = registry_server.base_url();

    let out = run(
        &[
            "--broker",
            &broker,
            "--registry",
            &registry,
            "-o",
            "json",
            "type",
            "list",
            "--source",
            "both",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!(
            "[{{\"type_id\":\"{PINGED_ID}\",\"lifecycle_status\":\"active\",\"ownership\":\"context_tenant\",\"content\":{{\"type\":\"object\"}},\"resolved_schema\":{{\"type\":[\"object\",\"null\"]}},\"effective_traits\":{{\"partition_key\":\"/subject_tenant\",\"topic\":\"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1\"}},\"in_broker\":true}},{{\"type_id\":\"{SPREAD_ID}\",\"lifecycle_status\":\"active\",\"ownership\":\"global\",\"content\":{{\"type\":\"string\"}},\"resolved_schema\":{{\"type\":\"string\"}},\"effective_traits\":{{\"partition_key\":\"/id\",\"topic\":\"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1\"}},\"in_broker\":false}}]\n"
        )
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(broker_types.calls(), 1);
    assert_eq!(entities.calls(), 1);
}

#[test]
fn type_list_refuses_topic_with_registry_source() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200).body(schemas_page(&[PINGED_ENTITY]));
    });
    let registry = server.base_url();

    for source in ["registry", "both"] {
        let out = run(
            &[
                "--broker",
                UNREACHED_BROKER,
                "--registry",
                &registry,
                "type",
                "list",
                "--topic",
                PINGED_ID,
                "--source",
                source,
            ],
            &valid_env(),
        );

        assert_eq!(out.status.code(), Some(2), "case {source}");
        assert_eq!(text(&out.stdout), "", "case {source}");
        assert_eq!(
            text(&out.stderr),
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"invalid "#,
                r#"setting: --topic filters the broker view; drop --topic or use --source "#,
                r#"broker","resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
            "case {source}"
        );
    }
    assert_eq!(any.calls(), 0);
}

#[test]
fn type_list_registry_needs_a_registry_setting() {
    let cases = [
        (
            vec![
                "--broker",
                UNREACHED_BROKER,
                "type",
                "list",
                "--source",
                "registry",
            ],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no "#,
                r#"registry: pass --registry, set EVENTCTL_REGISTRY or select a context "#,
                r#"with a registry","resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
        ),
        (
            vec![
                "--broker",
                UNREACHED_BROKER,
                "type",
                "describe",
                PINGED_ID,
                "--source",
                "registry",
            ],
            concat!(
                r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no "#,
                r#"registry: pass --registry, set EVENTCTL_REGISTRY or select a context "#,
                r#"with a registry","resource_type":null,"resource_name":null}}"#,
                "\n"
            ),
        ),
    ];

    for (args, stderr) in cases {
        let out = run(&args, &valid_env());

        assert_eq!(out.status.code(), Some(2), "case {args:?}");
        assert_eq!(text(&out.stdout), "", "case {args:?}");
        assert_eq!(text(&out.stderr), stderr, "case {args:?}");
    }
}

#[test]
fn type_describe_registry_returns_the_full_schema() {
    let server = MockServer::start();
    let lookup_mock = server.mock(|when, then| {
        when.method("POST")
            .path(BATCH_GET_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(lookup(PINGED_ID, "found", PINGED_ENTITY_FULL));
    });
    let registry = server.base_url();

    let out = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "-o",
            "json",
            "type",
            "describe",
            PINGED_ID,
            "--source",
            "registry",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), format!("{PINGED_DETAIL}\n"));
    assert_eq!(text(&out.stderr), "");
    assert_eq!(lookup_mock.calls(), 1);
}

#[test]
fn type_describe_registry_unknown_id_exits_5() {
    let server = MockServer::start();
    let lookup_mock = server.mock(|when, then| {
        when.method("POST")
            .path(BATCH_GET_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(lookup(NOBODYS_ID, "not_found", "{}"));
    });
    let registry = server.base_url();

    let out = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "type",
            "describe",
            NOBODYS_ID,
            "--source",
            "registry",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"not_found","status":404,"code":null,"detail":"No "#,
                r#"Type Schema: {0}","resource_type":"gts.cf.core.types_registry.entity.v1~","#,
                r#""resource_name":"{0}"}}}}"#,
                "\n"
            ),
            NOBODYS_ID
        )
    );
    assert_eq!(lookup_mock.calls(), 1);
}

#[test]
fn type_describe_registry_bad_id_exits_7() {
    let server = MockServer::start();
    let lookup_mock = server.mock(|when, then| {
        when.method("POST")
            .path(BATCH_GET_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(lookup(PINGED_ID, "found", PINGED_ENTITY_FULL));
    });
    let registry = server.base_url();

    let out = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "type",
            "describe",
            NOT_AN_ID,
            "--source",
            "registry",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"invalid_argument","status":400,"code":null,"#,
            r#""detail":"Request validation failed","resource_type":"gts.cf.core.types_registry.entity.v1~","#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(lookup_mock.calls(), 0);
}

/// The registry list, the registry describe and the joined list, once each
/// in `-o table`, with their whole stdout.
#[test]
fn the_registry_table_forms() {
    let registry_server = MockServer::start();
    let entities = registry_server.mock(|when, then| {
        when.method("GET")
            .path(REGISTRY_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(schemas_page(&[PINGED_ENTITY, SPREAD_ENTITY]));
    });
    let lookup_mock = registry_server.mock(|when, then| {
        when.method("POST")
            .path(BATCH_GET_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(lookup(PINGED_ID, "found", PINGED_ENTITY_FULL));
    });
    let registry = registry_server.base_url();

    let list = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "-o",
            "table",
            "type",
            "list",
            "--source",
            "registry",
        ],
        &valid_env(),
    );
    assert_eq!(list.status.code(), Some(0));
    assert_eq!(
        text(&list.stdout),
        concat!(
            "TYPE_ID                                              LIFECYCLE  OWNERSHIP\n",
            "gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~  active     context_tenant\n",
            "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~  active     global\n",
        )
    );

    let describe = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "-o",
            "table",
            "type",
            "describe",
            PINGED_ID,
            "--source",
            "registry",
        ],
        &valid_env(),
    );
    assert_eq!(describe.status.code(), Some(0));
    assert_eq!(
        text(&describe.stdout),
        concat!(
            "SETTING                  VALUE\n",
            "type_id                  gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~\n",
            "lifecycle_status         active\n",
            "ownership                context_tenant\n",
            "content                  {\"type\":\"object\"}\n",
            "resolved_schema          {\"type\":[\"object\",\"null\"]}\n",
            "effective_traits         {\"partition_key\":\"/subject_tenant\",\"topic\":\"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1\"}\n",
            "type_uuid                11111111-1111-4111-8111-111111111111\n",
            "origin                   {\"created_at\":\"2026-12-01T10:00:00Z\",\"resource_version\":7,\"type\":\"managed\",\"updated_at\":\"2026-12-02T09:30:00Z\"}\n",
            "effective_traits_schema  {\"type\":\"object\"}\n",
            "provenance               {\"compatibility_check_skipped\":false}\n",
        )
    );

    let broker_server = MockServer::start();
    let broker_types = broker_server.mock(|when, then| {
        when.method("GET")
            .path("/event-broker/v1/event-types")
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(format!("{{\"items\":[{PINGED_WIRE}],\"page_info\":{{\"next_cursor\":null,\"prev_cursor\":null,\"limit\":25}}}}"));
    });
    let broker = broker_server.base_url();
    let both = run(
        &[
            "--broker",
            &broker,
            "--registry",
            &registry,
            "-o",
            "table",
            "type",
            "list",
            "--source",
            "both",
        ],
        &valid_env(),
    );
    assert_eq!(both.status.code(), Some(0));
    assert_eq!(
        text(&both.stdout),
        concat!(
            "TYPE_ID                                              IN_BROKER\n",
            "gts.cf.core.events.event.v1~cf.core.demo.pinged.v1~  *\n",
            "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~  -\n",
        )
    );

    assert_eq!(text(&list.stderr), "");
    assert_eq!(text(&describe.stderr), "");
    assert_eq!(text(&both.stderr), "");
    // The registry list serves both the `--source registry` run and the
    // `--source both` run; the describe read is one batchGet.
    assert_eq!(entities.calls(), 2);
    assert_eq!(lookup_mock.calls(), 1);
    assert_eq!(broker_types.calls(), 1);
}

/// A registry throttled behind a gateway, a plain 429 with no `Retry-After`:
/// the run ends as unavailable (exit 8) and the error names no broker
/// resource and no retry hint the registry never gave.
#[test]
fn type_list_registry_throttled_exits_8_without_a_broker_resource() {
    let server = MockServer::start();
    let entities = server.mock(|when, then| {
        when.method("GET")
            .path(REGISTRY_PATH)
            .header("authorization", BEARER);
        then.status(429).body("rate limited");
    });
    let registry = server.base_url();

    let out = run(
        &[
            "--broker",
            UNREACHED_BROKER,
            "--registry",
            &registry,
            "-o",
            "json",
            "type",
            "list",
            "--source",
            "registry",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(8));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"resource_exhausted","status":429,"code":null,"#,
            r#""detail":"the provider is throttling requests","resource_type":null,"#,
            r#""resource_name":null}}"#,
            "\n"
        )
    );
    assert!(entities.calls() >= 1);
}
