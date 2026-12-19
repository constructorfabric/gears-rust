//! `eventctl topic describe`, `type list` and `type describe` driven as a
//! process against an httpmock broker.
//!
//! Every case runs the real binary with a cleared environment and only the
//! variables it sets, then asserts the exit code, stdout and stderr whole.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use httpmock::MockServer;
use toolkit_gts::gts_id;

const EVENTCTL: &str = env!("CARGO_BIN_EXE_eventctl");

const TOKEN: &str = "cli-test-token";
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";

const TOPICS_PATH: &str = "/event-broker/v1/topics";
const EVENT_TYPES_PATH: &str = "/event-broker/v1/event-types";
const BEARER: &str = "Bearer cli-test-token";

const DEMO_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const UNKNOWN_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.nobody.topic.v1");
const GREETING_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~");
const UNKNOWN_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.nobody.pinged.v1~");

/// The topic row of the demo topic, as `topic list` and `topic describe`
/// print it.
const DEMO_TOPIC_ROW: &str = r#"{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}"#;

/// The event-type rows as the read verbs print them: the REST field names,
/// no `data_schema`.
const GREETING_ROW: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type for the standalone quickstart.","partition_key":"/subject_tenant","allowed_subject_types":["gts.cf.core.demo.subject.v1~"]}"#;
const SPREAD_ROW: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type partitioned by event id, for multi-partition fan-out.","partition_key":"/id","allowed_subject_types":["gts.cf.core.demo.subject.v1~"]}"#;
const OTHER_ROW: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.other.pinged.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.other.topic.v1","description":"Another topic's type.","partition_key":"/id","allowed_subject_types":["gts.cf.core.demo.subject.v1~"]}"#;

/// `type describe` of the greeting type: the row's fields plus the
/// `data_schema` the broker served.
const GREETING_DETAIL: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type for the standalone quickstart.","partition_key":"/subject_tenant","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"data_schema":{"type":["object","null"]}}"#;

/// The wire rows the broker serves; each carries the `data_schema` the
/// `describe` verbs show.
const GREETING_WIRE: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type for the standalone quickstart.","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"partition_key":"/subject_tenant","data_schema":{"type":["object","null"]}}"#;
const SPREAD_WIRE: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type partitioned by event id, for multi-partition fan-out.","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"partition_key":"/id","data_schema":{"type":"string"}}"#;
const OTHER_WIRE: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.other.pinged.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.other.topic.v1","description":"Another topic's type.","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"partition_key":"/id","data_schema":{"type":"integer"}}"#;

const EMPTY_PAGE: &str =
    r#"{"items":[],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;
const ONE_TOPIC_PAGE: &str = r#"{"items":[{"id":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo stream for the standalone quickstart.","retention":null}],"page_info":{"next_cursor":null,"prev_cursor":null,"limit":25}}"#;

/// The event-type row `type validate` resolves: the greeting id with the
/// payload schema the check runs against.
const VALIDATE_WIRE: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"Demo event type for the standalone quickstart.","allowed_subject_types":["gts.cf.core.demo.subject.v1~"],"partition_key":"/subject_tenant","data_schema":{"type":"object","required":["amount"],"properties":{"amount":{"type":"string"}}}}"#;

/// One page of event types, holding `items` in the wire form.
fn types_page(items: &[&str]) -> String {
    format!(
        "{{\"items\":[{}],\"page_info\":{{\"next_cursor\":null,\"prev_cursor\":null,\"limit\":25}}}}",
        items.join(",")
    )
}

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
fn topic_describe_returns_the_topic_and_its_types() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "topic eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE, SPREAD_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!("{{\"topic\":{DEMO_TOPIC_ROW},\"event_types\":[{GREETING_ROW},{SPREAD_ROW}]}}\n")
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
    assert_eq!(types.calls(), 1);
}

#[test]
fn topic_describe_prints_every_event_type_page() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });
    let page_1 = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "topic eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            )
            .query_param_missing("cursor");
        then.status(200)
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"items":[{GREETING_WIRE}],"page_info":{{"next_cursor":"c1","prev_cursor":null,"limit":1}}}}"#
            ));
    });
    let page_2 = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "topic eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            )
            .query_param("cursor", "c1");
        then.status(200)
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"items":[{SPREAD_WIRE}],"page_info":{{"next_cursor":null,"prev_cursor":"c0","limit":1}}}}"#
            ));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!("{{\"topic\":{DEMO_TOPIC_ROW},\"event_types\":[{GREETING_ROW},{SPREAD_ROW}]}}\n")
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
    assert_eq!(page_1.calls(), 1);
    assert_eq!(page_2.calls(), 1);
}

#[test]
fn topic_describe_exits_5_before_the_event_types_read() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        format!(
            concat!(
                r#"{{"error":{{"category":"not_found","status":null,"code":null,"detail":"no "#,
                r#"topic {0}","resource_type":null,"resource_name":null}}}}"#,
                "\n"
            ),
            DEMO_TOPIC
        )
    );
    assert_eq!(topics.calls(), 1);
    assert_eq!(types.calls(), 0);
}

#[test]
fn topic_describe_with_no_types_is_an_empty_list() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(EMPTY_PAGE);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!("{{\"topic\":{DEMO_TOPIC_ROW},\"event_types\":[]}}\n")
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(topics.calls(), 1);
    assert_eq!(types.calls(), 1);
}

#[test]
fn type_list_lists_the_broker_types() {
    let server = MockServer::start();
    let unfiltered = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param_missing("$filter");
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE, SPREAD_WIRE, OTHER_WIRE]));
    });
    let filtered = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "topic eq 'gts.cf.core.events.topic.v1~cf.core.demo.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE, SPREAD_WIRE]));
    });

    let out = run(
        &["--broker", &server.base_url(), "-o", "json", "type", "list"],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!("[{GREETING_ROW},{SPREAD_ROW},{OTHER_ROW}]\n")
    );
    assert_eq!(text(&out.stderr), "");

    let filtered_run = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "type",
            "list",
            "--topic",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(filtered_run.status.code(), Some(0));
    assert_eq!(
        text(&filtered_run.stdout),
        format!("[{GREETING_ROW},{SPREAD_ROW}]\n")
    );
    assert_eq!(text(&filtered_run.stderr), "");
    assert_eq!(unfiltered.calls(), 1);
    assert_eq!(filtered.calls(), 1);
}

#[test]
fn type_list_with_an_unknown_topic_is_an_empty_list() {
    let server = MockServer::start();
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "topic eq 'gts.cf.core.events.topic.v1~cf.core.nobody.topic.v1'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "type",
            "list",
            "--topic",
            UNKNOWN_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "[]\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(types.calls(), 1);
}

#[test]
fn type_describe_returns_the_full_type() {
    let server = MockServer::start();
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "type",
            "describe",
            GREETING_TYPE,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), format!("{GREETING_DETAIL}\n"));
    assert_eq!(text(&out.stderr), "");
    assert_eq!(types.calls(), 1);
}

#[test]
fn type_describe_unknown_id_exits_5() {
    let server = MockServer::start();
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.event.v1~cf.core.nobody.pinged.v1~'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "type",
            "describe",
            UNKNOWN_TYPE,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"not_found","status":404,"code":null,"detail":"no such "#,
            r#"event type","resource_type":"gts.cf.core.events.event_type.v1~","#,
            r#""resource_name":"gts.cf.core.events.event.v1~cf.core.nobody.pinged.v1~"}}"#,
            "\n"
        )
    );
    assert_eq!(types.calls(), 1);
}

#[test]
fn an_unparsable_type_id_exits_5_without_a_broker_request() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "type",
            "describe",
            "not-a-gts-id",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"not_found","status":404,"code":null,"detail":"no such "#,
            r#"event type","resource_type":"gts.cf.core.events.event_type.v1~","#,
            r#""resource_name":"not-a-gts-id"}}"#,
            "\n"
        )
    );
    assert_eq!(any.calls(), 0);
}

#[test]
fn an_unparsable_topic_in_type_list_is_an_empty_list_without_a_broker_request() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "type",
            "list",
            "--topic",
            "not-a-gts-id",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout), "[]\n");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(any.calls(), 0);
}

#[test]
fn an_unparsable_topic_id_exits_5_without_a_broker_request() {
    let server = MockServer::start();
    let any = server.mock(|when, then| {
        when.any_request();
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "topic",
            "describe",
            "not-a-gts-id",
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(5));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"not_found","status":null,"code":null,"detail":"no topic "#,
            r#"not-a-gts-id","resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(any.calls(), 0);
}

#[test]
fn type_list_prints_every_page_as_one_list() {
    let server = MockServer::start();
    let page_1 = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param_missing("cursor");
        then.status(200)
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"items":[{GREETING_WIRE}],"page_info":{{"next_cursor":"c1","prev_cursor":null,"limit":1}}}}"#
            ));
    });
    let page_2 = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param("cursor", "c1");
        then.status(200)
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"items":[{SPREAD_WIRE}],"page_info":{{"next_cursor":null,"prev_cursor":"c0","limit":1}}}}"#
            ));
    });

    let out = run(
        &["--broker", &server.base_url(), "type", "list"],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout),
        format!("[{GREETING_ROW},{SPREAD_ROW}]\n")
    );
    assert_eq!(text(&out.stderr), "");
    assert_eq!(page_1.calls(), 1);
    assert_eq!(page_2.calls(), 1);
}

#[test]
fn the_table_forms() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE, SPREAD_WIRE, OTHER_WIRE]));
    });

    let list = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "table",
            "type",
            "list",
        ],
        &valid_env(),
    );

    assert_eq!(list.status.code(), Some(0));
    assert_eq!(
        text(&list.stdout),
        concat!(
            "ID                                                     TOPIC                                               DESCRIPTION                                                            PARTITION_KEY\n",
            "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~  gts.cf.core.events.topic.v1~cf.core.demo.topic.v1   Demo event type for the standalone quickstart.                         /subject_tenant\n",
            "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~    gts.cf.core.events.topic.v1~cf.core.demo.topic.v1   Demo event type partitioned by event id, for multi-partition fan-out.  /id\n",
            "gts.cf.core.events.event.v1~cf.core.other.pinged.v1~   gts.cf.core.events.topic.v1~cf.core.other.topic.v1  Another topic's type.                                                  /id\n",
        )
    );

    let describe = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "table",
            "type",
            "describe",
            GREETING_TYPE,
        ],
        &valid_env(),
    );

    assert_eq!(describe.status.code(), Some(0));
    assert_eq!(
        text(&describe.stdout),
        concat!(
            "SETTING                VALUE\n",
            "id                     gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~\n",
            "topic                  gts.cf.core.events.topic.v1~cf.core.demo.topic.v1\n",
            "description            Demo event type for the standalone quickstart.\n",
            "partition_key          /subject_tenant\n",
            "allowed_subject_types  gts.cf.core.demo.subject.v1~\n",
            "data_schema            {\"type\":[\"object\",\"null\"]}\n",
        )
    );

    let topic = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "table",
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(topic.status.code(), Some(0));
    assert_eq!(
        text(&topic.stdout),
        concat!(
            "ID                                                 DESCRIPTION                                 RETENTION\n",
            "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1  Demo stream for the standalone quickstart.  -\n",
            "\n",
            "ID                                                     TOPIC                                              DESCRIPTION                                                            PARTITION_KEY\n",
            "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~  gts.cf.core.events.topic.v1~cf.core.demo.topic.v1  Demo event type for the standalone quickstart.                         /subject_tenant\n",
            "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~    gts.cf.core.events.topic.v1~cf.core.demo.topic.v1  Demo event type partitioned by event id, for multi-partition fan-out.  /id\n",
        )
    );
    assert_eq!(text(&list.stderr), "");
    assert_eq!(text(&describe.stderr), "");
    assert_eq!(text(&topic.stderr), "");
    assert_eq!(topics.calls(), 1);
    assert_eq!(types.calls(), 3);
}

/// `type validate` checks one body's `data` against the type's
/// `data_schema`: a failing payload gives the pointer row on stdout, the
/// failing-run error object on stderr, and exit 7.
#[test]
fn type_validate_names_the_failing_pointer_and_exits_7() {
    let server = MockServer::start();
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER)
            .query_param(
                "$filter",
                "id eq 'gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~'",
            );
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[VALIDATE_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "-o",
            "json",
            "type",
            "validate",
            "--data",
            r#"{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"r-1","subject_type":"gts.cf.core.demo.subject.v1~","data":{"amount":42}}"#,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(7));
    assert_eq!(
        text(&out.stdout),
        "{\"line\":1,\"valid\":false,\"pointer\":\"/data/amount\",\"keyword\":\"type\"}\n"
    );
    assert_eq!(
        text(&out.stderr),
        concat!(
            r#"{"error":{"category":"invalid_argument","status":null,"code":null,"detail":"the "#,
            r#"validation reported a failing event","resource_type":null,"resource_name":null}}"#,
            "\n"
        )
    );
    assert_eq!(types.calls(), 1);
}

/// The elapsed time of a `--debug` line is wall-clock; the lines are checked
/// by their whole shape, with the millisecond value the one free part.
#[test]
fn debug_logs_one_line_per_read() {
    let server = MockServer::start();
    let topics = server.mock(|when, then| {
        when.method("GET")
            .path(TOPICS_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(ONE_TOPIC_PAGE);
    });
    let types = server.mock(|when, then| {
        when.method("GET")
            .path(EVENT_TYPES_PATH)
            .header("authorization", BEARER);
        then.status(200)
            .header("content-type", "application/json")
            .body(types_page(&[GREETING_WIRE]));
    });

    let out = run(
        &[
            "--broker",
            &server.base_url(),
            "--debug",
            "topic",
            "describe",
            DEMO_TOPIC,
        ],
        &valid_env(),
    );

    assert_eq!(out.status.code(), Some(0));
    let stderr = text(&out.stderr);
    let mut lines = stderr.lines();
    let topics_line = lines.next().unwrap_or_else(|| panic!("stderr {stderr}"));
    let types_line = lines
        .next()
        .unwrap_or_else(|| panic!("stderr {stderr} has one line"));
    for (method, line) in [
        ("list_topics", topics_line),
        ("list_event_types", types_line),
    ] {
        let prefix = format!("eventctl debug: {method} 127.0.0.1:");
        assert!(line.starts_with(&prefix), "line {line}");
        let Some((_, elapsed)) = line.rsplit_once(": ok in ") else {
            panic!("line {line} does not name the outcome");
        };
        let Some(millis) = elapsed.strip_suffix("ms") else {
            panic!("line {line} does not end in ms");
        };
        assert!(
            !millis.is_empty() && millis.bytes().all(|byte| byte.is_ascii_digit()),
            "line {line}"
        );
    }
    assert_eq!(lines.next(), None, "stderr {stderr}");
    assert_eq!(topics.calls(), 1);
    assert_eq!(types.calls(), 1);
}
