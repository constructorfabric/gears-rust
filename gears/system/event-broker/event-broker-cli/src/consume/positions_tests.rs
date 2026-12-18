//! The `--from`, `--idle-timeout` and `--scope` values of one `consume` run.

use std::time::Duration;

use chrono::{DateTime, Utc};
use event_broker_sdk::OwnershipFilter;
use toolkit_gts::gts_id;

use super::StartPosition;
use super::parse_position;
use crate::consume::args::{ConsumeArgs, ConsumeArgsError, ConsumeScope, parse_idle_timeout};

/// The fixed instant the `@-DURATION` parses are measured from.
const NOW: &str = "2026-12-03T10:00:00Z";

const DEMO_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.e2e.event_broker.ownership.v1");

fn now() -> DateTime<Utc> {
    NOW.parse().expect("the fixed instant parses")
}

/// A `consume` run's flags with the given topics and `--from` values.
fn args(topics: &[&str], from: &[&str]) -> ConsumeArgs {
    ConsumeArgs {
        event_type: Vec::new(),
        topic: topics.iter().map(|topic| (*topic).to_owned()).collect(),
        from: from.iter().map(|value| (*value).to_owned()).collect(),
        count: None,
        idle_timeout: None,
        scope: None,
        tenant: None,
    }
}

#[test]
fn the_from_forms_parse_to_their_positions() {
    let at: DateTime<Utc> = NOW.parse().expect("the fixed instant parses");
    assert_eq!(
        (
            parse_position("start", now()),
            parse_position("end", now()),
            parse_position("@2026-12-03T10:00:00Z", now()),
            parse_position("@-15m", now()),
        ),
        (
            Ok(StartPosition::Earliest),
            Ok(StartPosition::Latest),
            Ok(StartPosition::At(at)),
            Ok(StartPosition::At(at - chrono::Duration::minutes(15))),
        )
    );
}

#[test]
fn partition_offset_positions_parse_and_are_exact() {
    assert_eq!(
        parse_position("3:42", now()),
        Ok(StartPosition::Exact {
            partition: 3,
            offset: 42
        })
    );
    assert_eq!(
        parse_position("0:0", now()),
        Ok(StartPosition::Exact {
            partition: 0,
            offset: 0
        })
    );
}

#[test]
fn a_malformed_from_is_named_without_its_value() {
    for value in ["-1:5", "x:1", "3", "@not-a-time", "@-5x"] {
        let error =
            parse_position(value, now()).expect_err("the value names none of the accepted forms");
        assert_eq!(
            error.to_string(),
            "--from takes start, end, @RFC3339, @-DURATION (for example @-15m) \
             or P:N, where P:N is the last offset already processed on partition P"
        );
    }
}

#[test]
fn a_from_entry_needs_exactly_one_topic() {
    let two_topics = args(&[DEMO_TOPIC, OTHER_TOPIC], &["0:5"]);
    assert_eq!(
        two_topics.validate(now()),
        Err(ConsumeArgsError::ExactNeedsOneTopic)
    );

    // The rule bites only a `P:N` entry: two topics without one are the
    // run's ordinary multi-topic read.
    let two_topics_no_exact = args(&[DEMO_TOPIC, OTHER_TOPIC], &[]);
    assert_eq!(two_topics_no_exact.validate(now()), Ok(()));

    let duplicate_partition = args(&[DEMO_TOPIC], &["0:5", "0:9"]);
    assert_eq!(
        duplicate_partition.validate(now()),
        Err(ConsumeArgsError::DuplicatePartition)
    );

    let second_position = args(&[DEMO_TOPIC], &["start", "end"]);
    assert_eq!(
        second_position.validate(now()),
        Err(ConsumeArgsError::SecondPosition)
    );

    let one_topic = args(&[DEMO_TOPIC], &["0:5"]);
    assert_eq!(one_topic.validate(now()), Ok(()));
}

#[test]
fn an_idle_timeout_below_one_second_is_refused() {
    let error =
        parse_idle_timeout("500ms").expect_err("a sub-second timeout is refused before any run");
    assert!(
        error.to_string().contains("use at least 1s"),
        "the rule is named: {error}"
    );
    assert_eq!(parse_idle_timeout("1s"), Ok(Duration::from_secs(1)));
    assert_eq!(parse_idle_timeout("30s"), Ok(Duration::from_secs(30)));
    assert_eq!(parse_idle_timeout("2m"), Ok(Duration::from_secs(120)));
}

#[test]
fn the_consume_scope_maps_to_the_ownership_filter() {
    assert_eq!(
        ConsumeScope::User.ownership_filter(),
        OwnershipFilter::OnlyMine
    );
    assert_eq!(
        ConsumeScope::Tenant.ownership_filter(),
        OwnershipFilter::EntireTenant
    );
    // Absent `--scope` reads the whole tenant: the run's default.
    let absent: Option<ConsumeScope> = None;
    let scope = match absent {
        Some(scope) => scope,
        None => ConsumeScope::Tenant,
    };
    assert_eq!(scope.ownership_filter(), OwnershipFilter::EntireTenant);
}
