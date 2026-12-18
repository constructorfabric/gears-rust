//! Unit tests of the type and topic query building and row selection.

use std::sync::Arc;

use event_broker_sdk::api::EventBrokerApi;
use event_broker_sdk::models::{EventType, Page};
use event_broker_sdk::{
    EventBrokerError, EventTypeQuery, GtsIdPattern, GtsInstanceId, GtsTypeId, Topic,
};
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;

use super::{
    TopicFilter, ValidateRun, event_type_query, rows_of_topic, topic_query, validate_lines,
    validate_one,
};
use crate::exit::ExitCode;
use crate::output::TypeRow;
use crate::produce::event_input::{EventDefaults, ProduceScope};
use crate::produce::type_directory::tests::AnsweringBroker;

const DEMO_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.other.topic.v1");
const GREETING_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~");
const SPREAD_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.demo.spread.v1~");
const OTHER_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~cf.core.other.pinged.v1~");

/// The row `rows_of_topic` builds for one event type.
const GREETING_ROW: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"a type","partition_key":"/id","allowed_subject_types":["gts.cf.core.demo.subject.v1~"]}"#;
const SPREAD_ROW: &str = r#"{"id":"gts.cf.core.events.event.v1~cf.core.demo.spread.v1~","topic":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1","description":"a type","partition_key":"/id","allowed_subject_types":["gts.cf.core.demo.subject.v1~"]}"#;

fn topic(id: &str) -> Topic {
    let Ok(id) = GtsInstanceId::try_new(id) else {
        panic!("the topic id does not parse");
    };
    Topic {
        id,
        description: "a topic".to_owned(),
        retention: None,
    }
}

fn event_type(id: &str, topic: &str) -> EventType {
    let Ok(id) = GtsTypeId::try_new(id) else {
        panic!("the type id does not parse");
    };
    let Ok(topic) = GtsInstanceId::try_new(topic) else {
        panic!("the topic id does not parse");
    };
    let Ok(pattern) = GtsIdPattern::try_new("gts.cf.core.demo.subject.v1~") else {
        panic!("the subject-type pattern does not parse");
    };
    EventType {
        id,
        topic,
        description: Some("a type".to_owned()),
        allowed_subject_types: vec![pattern],
        partition_key: "/id".to_owned(),
        data_schema: serde_json::json!({ "type": "string" }),
    }
}

/// The rows as one JSON array, the way `type list` prints them; a row that
/// cannot be serialized is a broken internal invariant.
fn rows_json(rows: &[TypeRow]) -> String {
    let Ok(text) = serde_json::to_string(rows) else {
        panic!("the rows do not serialize");
    };
    text
}

#[test]
fn rows_of_topic_lists_the_types_of_one_topic_in_broker_order() {
    let types = [
        event_type(GREETING_TYPE, DEMO_TOPIC),
        event_type(OTHER_TYPE, OTHER_TOPIC),
        event_type(SPREAD_TYPE, DEMO_TOPIC),
    ];

    let rows = rows_of_topic(&types, &topic(DEMO_TOPIC));

    assert_eq!(rows_json(&rows), format!("[{GREETING_ROW},{SPREAD_ROW}]"));
}

/// The full query the filter builds, field by field: the query structs carry
/// no `PartialEq` and the SDK is out of scope.
fn assert_event_type_query(
    query: Option<EventTypeQuery>,
    limit: Option<u32>,
    cursor: Option<&str>,
    ids: &[GtsTypeId],
    topics: &[GtsInstanceId],
) {
    let Some(query) = query else {
        panic!("the filter built no query");
    };
    assert_eq!(query.limit, limit);
    assert_eq!(query.cursor.as_deref(), cursor);
    assert_eq!(query.ids.as_slice(), ids);
    assert_eq!(query.topics.as_slice(), topics);
}

#[test]
fn the_topic_filter_with_no_topic_queries_every_type() {
    assert_event_type_query(TopicFilter::All.query(), None, None, &[], &[]);
}

#[test]
fn the_topic_filter_queries_one_parsed_topic_s_types() {
    let Ok(topic) = GtsInstanceId::try_new(DEMO_TOPIC) else {
        panic!("the topic id does not parse");
    };

    assert_event_type_query(
        TopicFilter::Topic(DEMO_TOPIC.to_owned()).query(),
        None,
        None,
        &[],
        &[topic],
    );
}

/// `type list` prints the empty list an unknown topic string selects, with
/// no request.
#[test]
fn a_topic_filter_that_names_no_topic_instance_id_queries_nothing() {
    assert!(
        TopicFilter::Topic("not-a-gts-id".to_owned())
            .query()
            .is_none()
    );
}

#[test]
fn event_type_query_selects_one_type_by_id() {
    let Ok(type_id) = GtsTypeId::try_new(GREETING_TYPE) else {
        panic!("the type id does not parse");
    };

    assert_event_type_query(event_type_query(GREETING_TYPE), None, None, &[type_id], &[]);
}

/// `type describe` answers with the not-found the broker's own list would
/// produce.
#[test]
fn event_type_query_of_an_id_that_is_not_a_type_id_is_none() {
    assert!(event_type_query("not-a-gts-id").is_none());
    // An instance id (no trailing `~`) is not a type id either.
    assert!(event_type_query(DEMO_TOPIC).is_none());
}

#[test]
fn topic_query_selects_one_topic_by_id() {
    let Ok(topic) = GtsInstanceId::try_new(DEMO_TOPIC) else {
        panic!("the topic id does not parse");
    };

    let query = topic_query(DEMO_TOPIC);
    let Some(query) = query else {
        panic!("the id built no query");
    };
    assert_eq!(query.limit, None);
    assert_eq!(query.cursor, None);
    assert_eq!(query.ids.as_slice(), &[topic]);
}

/// `topic describe` answers with the local not-found.
#[test]
fn topic_query_of_an_id_that_is_not_an_instance_id_is_none() {
    assert!(topic_query("not-a-gts-id").is_none());
    // A type id (trailing `~`) is not an instance id either.
    assert!(topic_query(GREETING_TYPE).is_none());
}

/// The payload schema the validate tests fix verbatim: the `amount` member
/// must be a string.
fn amount_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["amount"],
        "properties": { "amount": { "type": "string" } }
    })
}

/// The event type `id` names, with the payload schema the validate tests fix.
fn amount_type(id: &str) -> EventType {
    let mut event_type = event_type(id, DEMO_TOPIC);
    event_type.data_schema = amount_schema();
    event_type
}

/// The page the validate doubles answer a type read with: `items`, one page,
/// no cursor.
fn page_of(items: Vec<EventType>) -> Page<EventType> {
    Page {
        items,
        next_cursor: None,
        prev_cursor: None,
        limit: 50,
    }
}

/// The tenant the bodies' absent `subject_tenant` is filled with.
const TENANT: &str = "00000000-0000-0000-0000-000000000002";
/// The subject an absent `subject_owner` would be filled with.
const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";

/// The defaults the validate bodies' absent members are filled from.
fn defaults() -> EventDefaults {
    EventDefaults {
        subject_tenant: TENANT.parse().expect("a fixed uuid"),
        subject_owner: SUBJECT.parse().expect("a fixed uuid"),
        scope: ProduceScope::AsGiven,
    }
}

/// The `type validate` run these tests drive: the double as its broker.
fn validate_run(broker: &Arc<AnsweringBroker>) -> ValidateRun {
    let api: Arc<dyn EventBrokerApi> = broker.clone();
    ValidateRun::new(api, SecurityContext::anonymous(), defaults())
}

/// The single-form body the validate tests check: a valid event of the
/// greeting type, with the data member the cases vary.
fn amount_body(data: &str) -> String {
    format!(
        concat!(
            r#"{{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","#,
            r#""subject":"r-1","subject_type":"gts.cf.core.demo.subject.v1~","#,
            r#""data":{data}}}"#
        ),
        data = data,
    )
}

/// The pipe line the local-refusal test feeds: a body carrying a
/// broker-stamped member.
const REFUSAL_LINE: &str = concat!(
    r#"{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","#,
    r#""subject":"r-1","subject_type":"gts.cf.core.demo.subject.v1~","partition":3}"#
);

/// A failing row names the jsonschema pointer and keyword, never the value
/// the raw error text carries, and fails the run with 7.
#[tokio::test]
async fn validate_names_the_failing_pointer_not_the_value() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(vec![amount_type(
        GREETING_TYPE,
    )])));
    let mut out = Vec::new();

    // The raw jsonschema error for the planted value carries it; the row
    // below must not reproduce that leak.
    let validator = jsonschema::validator_for(&amount_schema()).expect("the schema compiles");
    let raw: Vec<String> = validator
        .iter_errors(&serde_json::json!({ "amount": 42 }))
        .map(|error| error.to_string())
        .collect();
    assert!(
        raw.iter().any(|text| text.contains("42")),
        "the raw error text: {raw:?}"
    );

    let Err(error) = validate_one(
        &amount_body("{\"amount\":42}"),
        &mut out,
        validate_run(&broker),
    )
    .await
    else {
        panic!("a failing row did not fail the run");
    };

    assert_eq!(error.exit_code(), ExitCode::INVALID);
    let stdout = String::from_utf8(out).expect("utf-8 rows");
    assert_eq!(
        stdout,
        "{\"line\":1,\"valid\":false,\"pointer\":\"/data/amount\",\"keyword\":\"type\"}\n"
    );
    assert!(
        !stdout.contains("42"),
        "the row carries the value: {stdout}"
    );
}

/// A conforming payload gives a valid row and a clean run.
#[tokio::test]
async fn a_valid_payload_exits_0_with_a_valid_row() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(vec![amount_type(
        GREETING_TYPE,
    )])));
    let mut out = Vec::new();

    let Ok(()) = validate_one(
        &amount_body("{\"amount\":\"42\"}"),
        &mut out,
        validate_run(&broker),
    )
    .await
    else {
        panic!("a valid payload did not pass");
    };

    assert_eq!(
        String::from_utf8(out).expect("utf-8 rows"),
        "{\"line\":1,\"valid\":true,\"pointer\":\"\",\"keyword\":null}\n"
    );
}

/// A type the broker does not report is a failing row, the run goes on, and
/// the exit is 7 after one type read.
#[tokio::test]
async fn an_unresolved_type_is_reported_and_fails_the_run() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(Vec::new())));
    let mut out = Vec::new();

    let Err(error) = validate_one(
        &amount_body("{\"amount\":\"42\"}"),
        &mut out,
        validate_run(&broker),
    )
    .await
    else {
        panic!("an unresolved type did not fail the run");
    };

    assert_eq!(error.exit_code(), ExitCode::INVALID);
    assert_eq!(
        String::from_utf8(out).expect("utf-8 rows"),
        "{\"line\":1,\"valid\":false,\"pointer\":\"\",\"keyword\":\"unresolved_type\"}\n"
    );
    assert_eq!(broker.type_calls(), 1);
}

/// A body with no `data` member is valid with nothing to validate, and no
/// type read goes out.
#[tokio::test]
async fn an_event_without_data_is_reported_valid() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(Vec::new())));
    let mut out = Vec::new();

    let Ok(()) = validate_one(&amount_body_missing_data(), &mut out, validate_run(&broker)).await
    else {
        panic!("a body without data did not pass");
    };

    assert_eq!(
        String::from_utf8(out).expect("utf-8 rows"),
        "{\"line\":1,\"valid\":true,\"pointer\":\"\",\"keyword\":null}\n"
    );
    assert_eq!(broker.type_calls(), 0);
}

/// The body the no-data test checks: a valid event with no `data` member.
fn amount_body_missing_data() -> String {
    r#"{"type":"gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~","subject":"r-1","subject_type":"gts.cf.core.demo.subject.v1~"}"#.to_owned()
}

/// A local refusal stops the run the way produce stops: the error line names
/// the member, no row is written for the line, and no type read went out.
#[tokio::test]
async fn a_local_refusal_stops_the_run_like_produce() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(Vec::new())));
    let mut out = Vec::new();

    let lines = std::io::Cursor::new(format!("{REFUSAL_LINE}\n").into_bytes());
    let Err(error) = validate_lines(lines, &mut out, validate_run(&broker)).await else {
        panic!("a refused line did not stop the run");
    };

    assert_eq!(error.exit_code(), ExitCode::INVALID);
    assert!(
        error.to_string().contains("partition"),
        "the line names the member: {error}"
    );
    assert_eq!(out, Vec::<u8>::new());
    assert_eq!(broker.type_calls(), 0);
}

/// Each distinct type is read once: two types answer two reads, a third line
/// of the first type rides the cache, and the three rows pass.
#[tokio::test]
async fn each_distinct_type_is_read_once() {
    let broker = Arc::new(AnsweringBroker::answering_by_id([
        (
            GtsTypeId::try_new(GREETING_TYPE).expect("a fixed type id"),
            page_of(vec![amount_type(GREETING_TYPE)]),
        ),
        (
            GtsTypeId::try_new(SPREAD_TYPE).expect("a fixed type id"),
            page_of(vec![amount_type(SPREAD_TYPE)]),
        ),
    ]));
    let mut out = Vec::new();

    let lines = format!(
        "{}\n{}\n{}\n",
        spread_body(SPREAD_TYPE, "s-1", "{\"amount\":\"42\"}", 1),
        spread_body(GREETING_TYPE, "s-2", "{\"amount\":\"12\"}", 2),
        spread_body(SPREAD_TYPE, "s-3", "{\"amount\":\"7\"}", 3),
    );
    let lines = std::io::Cursor::new(lines.into_bytes());
    let Ok(()) = validate_lines(lines, &mut out, validate_run(&broker)).await else {
        panic!("a run of valid rows did not pass");
    };

    assert_eq!(
        String::from_utf8(out).expect("utf-8 rows"),
        concat!(
            "{\"line\":1,\"valid\":true,\"pointer\":\"\",\"keyword\":null}\n",
            "{\"line\":2,\"valid\":true,\"pointer\":\"\",\"keyword\":null}\n",
            "{\"line\":3,\"valid\":true,\"pointer\":\"\",\"keyword\":null}\n",
        )
    );
    assert_eq!(broker.type_calls(), 2);
}

/// The pipe line the cache test feeds: a valid body of `type`, with the data
/// member and the line number varied.
fn spread_body(type_id: &str, subject: &str, data: &str, line: u64) -> String {
    format!(
        concat!(
            r#"{{"type":"{type_id}","#,
            r#""subject":"{subject}","subject_type":"gts.cf.core.demo.subject.v1~","#,
            r#""id":"0193abcd-0000-7000-8000-00000000000{line}","#,
            r#""data":{data}}}"#
        ),
        type_id = type_id,
        subject = subject,
        line = line,
        data = data,
    )
}

/// A broker error on the type read ends the run by its category: a 403 read
/// exits 4 with the failure line, and no row was written.
#[tokio::test]
async fn a_type_read_error_ends_the_run_by_its_category() {
    let broker = Arc::new(AnsweringBroker::erroring(EventBrokerError::Unauthorized {
        detail: "not allowed to produce this event type".to_owned(),
    }));
    let mut out = Vec::new();

    let Err(error) = validate_one(
        &amount_body("{\"amount\":\"42\"}"),
        &mut out,
        validate_run(&broker),
    )
    .await
    else {
        panic!("a refused type read did not end the run");
    };

    assert_eq!(error.exit_code(), ExitCode::PERMISSION_DENIED);
    assert_eq!(out, Vec::<u8>::new());
    assert_eq!(broker.type_calls(), 1);
}

/// A map-shaped payload schema: every member of `data` must be a string, so
/// a failing row's pointer names a member key taken from the body.
fn map_type(id: &str) -> EventType {
    let mut event_type = event_type(id, DEMO_TOPIC);
    event_type.data_schema = serde_json::json!({
        "type": "object",
        "additionalProperties": { "type": "string" }
    });
    event_type
}

/// A failing row whose pointer names a body key with DEL and the C1 controls
/// CSI (U+009B), OSC (U+009D) and ST (U+009C) carries none of them raw: the
/// row is printed to the caller's terminal.
#[tokio::test]
async fn a_failing_rows_pointer_carries_no_raw_del_or_c1_control() {
    let broker = Arc::new(AnsweringBroker::answering(page_of(vec![map_type(
        GREETING_TYPE,
    )])));
    let mut out = Vec::new();

    let result = validate_one(
        &amount_body(r#"{"a\u007fb\u009b2Kc\u009d0;title\u009c":1}"#),
        &mut out,
        validate_run(&broker),
    )
    .await;

    assert!(result.is_err(), "a failing row fails the run");
    let stdout = String::from_utf8(out).expect("utf-8 rows");
    assert!(
        !stdout.trim_end_matches('\n').chars().any(char::is_control),
        "the row carries no raw control character: {stdout:?}"
    );
    // DEL and the C1 controls are escaped in place, in JSON's own `\u00xx`
    // form, so the row decodes to the same pointer.
    assert_eq!(
        stdout,
        concat!(
            r#"{"line":1,"valid":false,"pointer":"/data/a\u007fb\u009b2Kc\u009d0;title\u009c","#,
            r#""keyword":"type"}"#,
            "\n",
        ),
        "the DEL and C1 controls are escaped in place: {stdout:?}"
    );
    let row: serde_json::Value =
        serde_json::from_str(stdout.trim_end()).expect("the row is still JSON");
    assert_eq!(
        row["pointer"], "/data/a\u{7f}b\u{9b}2Kc\u{9d}0;title\u{9c}",
        "the pointer decodes unchanged"
    );
}
