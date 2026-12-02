//! Unit tests of the type and topic query building and row selection.

use event_broker_sdk::models::EventType;
use event_broker_sdk::{EventTypeQuery, GtsIdPattern, GtsInstanceId, GtsTypeId, Topic};

use super::{TopicFilter, event_type_query, rows_of_topic, topic_query};
use crate::output::TypeRow;

const DEMO_TOPIC: &str = "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1";
const OTHER_TOPIC: &str = "gts.cf.core.events.topic.v1~cf.core.other.topic.v1";
const GREETING_TYPE: &str = "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~";
const SPREAD_TYPE: &str = "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~";
const OTHER_TYPE: &str = "gts.cf.core.events.event.v1~cf.core.other.pinged.v1~";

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
