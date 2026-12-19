//! `EventInput` and `into_event`: what a body is refused for, and what the
//! built event holds.

use std::error::Error as _;

use chrono::{DateTime, TimeZone, Utc};
use event_broker_sdk::GtsTypeId;
use toolkit_gts::gts_id;
use uuid::Uuid;

use super::{DEFAULT_SOURCE, EventDefaults, EventInput, ProduceScope};
use crate::exit::{CliError, ExitCode};

/// The event type id the bodies in these tests carry.
const TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");
/// The subject type id the bodies in these tests carry.
const SUBJECT_TYPE: &str = gts_id!("gts.example.finance.report.subject.v1~");
/// The subject the bodies in these tests carry.
const SUBJECT: &str = "r-1";
/// The fixed event id the full body names.
const ID: &str = "0193abcd-0000-7000-8000-000000000001";
/// The fixed `occurred_at` the full body names.
const INSTANT: &str = "2026-12-03T10:00:00Z";
/// The tenant the defaults carry.
const TENANT: &str = "11111111-1111-1111-1111-111111111111";
/// The caller's subject, the owner `--scope user` fills.
const OWNER: &str = "22222222-2222-2222-2222-222222222222";
/// A tenant a body's own `subject_tenant` names.
const OTHER_TENANT: &str = "33333333-3333-3333-3333-333333333333";

/// The full body: the three required members, the fixed id and instant, and
/// data.
fn full_body() -> String {
    format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","id":"{ID}","occurred_at":"{INSTANT}","data":{{"amount":12}}}}"#
    )
}

/// The body with the three required members and nothing else.
fn minimal_body() -> String {
    format!(r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}"}}"#)
}

/// The UUID `text` names.
fn uuid(text: &str) -> Uuid {
    let Ok(uuid) = Uuid::try_parse(text) else {
        panic!("{text} is not a UUID");
    };
    uuid
}

/// The instant `2026-12-03T10:00:00Z`.
fn fixed_instant() -> DateTime<Utc> {
    let Some(instant) = Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).single() else {
        panic!("2026-12-03T10:00:00Z is not an instant");
    };
    instant
}

/// The instant the minted `occurred_at` must come after.
fn instant_floor() -> DateTime<Utc> {
    let Some(instant) = Utc.with_ymd_and_hms(2026, 12, 3, 0, 0, 0).single() else {
        panic!("2026-12-03T00:00:00Z is not an instant");
    };
    instant
}

/// The defaults `scope` names, with the fixed tenant and owner.
fn defaults(scope: ProduceScope) -> EventDefaults {
    EventDefaults {
        subject_tenant: uuid(TENANT),
        subject_owner: uuid(OWNER),
        scope,
    }
}

#[test]
fn absent_members_are_filled_and_present_ones_kept() {
    let Ok(input) = EventInput::parse(&full_body()) else {
        panic!("the full body is refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("the full body does not build");
    };

    assert_eq!(
        event.event_type(),
        &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
    );
    assert_eq!(event.id(), uuid(ID));
    assert_eq!(event.occurred_at(), fixed_instant());
    assert_eq!(event.source(), Some(DEFAULT_SOURCE));
    assert_eq!(event.subject_tenant(), uuid(TENANT));
    assert_eq!(event.subject(), SUBJECT);
    assert_eq!(
        event.subject_type(),
        &GtsTypeId::try_new(SUBJECT_TYPE)
            .unwrap_or_else(|_| panic!("{SUBJECT_TYPE} is not a GTS type id"))
    );
    assert_eq!(event.subject_owner(), None);
    assert_eq!(event.data(), Some(&serde_json::json!({"amount": 12})));
    assert_eq!(event.trace_parent(), None);
    assert_eq!(event.partition(), None);
    assert_eq!(event.sequence(), None);
    assert_eq!(event.sequence_time(), None);
    // `EventMeta` carries no `PartialEq`; absence is asserted as a method.
    assert!(event.meta().is_none());
}

#[test]
fn a_minimal_body_builds_with_minted_id_and_instant() {
    // Only the required members: the builder mints the id and the instant.
    let Ok(input) = EventInput::parse(&minimal_body()) else {
        panic!("the minimal body is refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("the minimal body does not build");
    };

    assert_ne!(event.id(), Uuid::nil());
    assert!(event.occurred_at() > instant_floor());
    assert!(event.occurred_at() <= Utc::now());
    assert_eq!(event.source(), Some(DEFAULT_SOURCE));
    assert_eq!(event.subject_tenant(), uuid(TENANT));
    assert_eq!(event.subject(), SUBJECT);
    assert_eq!(
        event.subject_type(),
        &GtsTypeId::try_new(SUBJECT_TYPE)
            .unwrap_or_else(|_| panic!("{SUBJECT_TYPE} is not a GTS type id"))
    );
    assert_eq!(event.subject_owner(), None);
    assert_eq!(event.data(), None);
}

#[test]
fn a_missing_type_is_refused() {
    let Err(error) = EventInput::parse(
        r#"{"subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~"}"#,
    ) else {
        panic!("a body without type was accepted");
    };

    assert!(error.to_string().contains("`type`"));
    assert!(!error.to_string().contains("subject_type"));
}

#[test]
fn a_missing_subject_is_refused() {
    let Ok(input) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject_type":"{SUBJECT_TYPE}"}}"#
    )) else {
        panic!("a body with type and subject_type was refused");
    };
    let Err(error) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("a body without subject built an event");
    };

    assert!(error.to_string().contains("`subject`"));
    assert!(!error.to_string().contains("subject_type"));
}

#[test]
fn a_missing_subject_type_is_refused() {
    let Ok(input) = EventInput::parse(&format!(r#"{{"type":"{TYPE}","subject":"{SUBJECT}"}}"#))
    else {
        panic!("a body with type and subject was refused");
    };
    let Err(error) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("a body without subject_type built an event");
    };

    assert!(error.to_string().contains("`subject_type`"));
    assert!(!error.to_string().contains("`subject`"));
}

#[test]
fn a_read_only_partition_is_refused() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","partition":3}}"#
    )) else {
        panic!("a body with partition was accepted");
    };

    assert!(error.to_string().contains("`partition`"));
    assert_eq!(CliError::from(error).exit_code(), ExitCode::INVALID);
}

#[test]
fn a_read_only_sequence_is_refused() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","sequence":7}}"#
    )) else {
        panic!("a body with sequence was accepted");
    };

    assert!(error.to_string().contains("`sequence`"));
    assert_eq!(CliError::from(error).exit_code(), ExitCode::INVALID);
}

#[test]
fn a_read_only_sequence_time_is_refused() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","sequence_time":"2026-12-03T10:00:00Z"}}"#
    )) else {
        panic!("a body with sequence_time was accepted");
    };

    assert!(error.to_string().contains("`sequence_time`"));
    assert_eq!(CliError::from(error).exit_code(), ExitCode::INVALID);
}

#[test]
fn a_meta_member_is_refused() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","meta":{{"version":1}}}}"#
    )) else {
        panic!("a body with meta was accepted");
    };

    assert!(error.to_string().contains("`meta`"));
    assert_eq!(CliError::from(error).exit_code(), ExitCode::INVALID);
}

#[test]
fn an_unknown_member_is_refused() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","extra":1}}"#
    )) else {
        panic!("a body with an unknown member was accepted");
    };

    assert!(error.to_string().contains("`extra`"));
}

#[test]
fn a_mistyped_member_is_named_without_its_value() {
    let Err(error) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":4242424242,"subject_type":"{SUBJECT_TYPE}"}}"#
    )) else {
        panic!("a body with a numeric subject was accepted");
    };

    assert!(error.to_string().contains("`subject`"));
    assert!(!error.to_string().contains("4242424242"));
    let Some(source) = error.source() else {
        panic!("the mistyped member keeps the parse error as its source");
    };
    assert!(source.to_string().contains("4242424242"));
}

#[test]
fn an_unparsable_type_id_is_refused() {
    let Err(error) = EventInput::parse(
        r#"{"type":"not-a-gts-id","subject":"r-1","subject_type":"gts.example.finance.report.subject.v1~"}"#,
    ) else {
        panic!("a body with a non-GTS type was accepted");
    };

    assert!(error.to_string().contains("`type`"));
    assert!(!error.to_string().contains("not-a-gts-id"));
}

#[test]
fn scope_tenant_refuses_a_subject_owner() {
    let Ok(input) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","subject_owner":"{OWNER}"}}"#
    )) else {
        panic!("a body with subject_owner was refused");
    };
    let Err(error) = input.into_event(&defaults(ProduceScope::Tenant)) else {
        panic!("scope tenant built an event with a subject_owner");
    };

    assert!(error.to_string().contains("`subject_owner`"));
}

#[test]
fn scope_user_fills_an_absent_subject_owner_from_the_identity() {
    let Ok(input) = EventInput::parse(&minimal_body()) else {
        panic!("the minimal body is refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::User)) else {
        panic!("scope user did not build an event");
    };

    assert_eq!(event.subject_owner(), Some(uuid(OWNER)));
}

#[test]
fn a_present_subject_owner_is_kept_without_a_scope() {
    let Ok(input) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","subject_owner":"{OWNER}"}}"#
    )) else {
        panic!("a body with subject_owner was refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("a body with subject_owner did not build an event");
    };

    assert_eq!(event.subject_owner(), Some(uuid(OWNER)));
}

#[test]
fn a_tenant_flag_fills_an_absent_subject_tenant() {
    let Ok(input) = EventInput::parse(&minimal_body()) else {
        panic!("the minimal body is refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("the minimal body does not build");
    };

    assert_eq!(event.subject_tenant(), uuid(TENANT));
}

#[test]
fn a_present_subject_tenant_is_kept() {
    let Ok(input) = EventInput::parse(&format!(
        r#"{{"type":"{TYPE}","subject":"{SUBJECT}","subject_type":"{SUBJECT_TYPE}","subject_tenant":"{OTHER_TENANT}"}}"#
    )) else {
        panic!("a body with subject_tenant was refused");
    };
    let Ok(event) = input.into_event(&defaults(ProduceScope::AsGiven)) else {
        panic!("a body with subject_tenant did not build an event");
    };

    assert_eq!(event.subject_tenant(), uuid(OTHER_TENANT));
}

#[test]
fn invalid_json_syntax_is_refused() {
    let Err(error) = EventInput::parse("neither json nor an event") else {
        panic!("a non-JSON body was accepted");
    };

    assert_eq!(error.to_string(), "the event body is not valid JSON");
}
