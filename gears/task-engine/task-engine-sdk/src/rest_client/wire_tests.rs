//! What the client sends to an engine and reads from its answers.

use std::time::Duration;

use serde_json::json;
use uuid::Uuid;

use super::{BeatWire, PageWire, WaitWire, claim, whole_secs};
use crate::enums::WaitKind;
use crate::lease::ClaimRequest;
use crate::wait::{WaitGroup, WaitSpec};

fn beat(body: &str) -> crate::HeartbeatOutcome {
    serde_json::from_str::<BeatWire>(body)
        .expect("a heartbeat answer")
        .decode()
}

#[test]
fn a_heartbeat_answer_says_how_often_to_beat() {
    let outcome = beat(
        r#"{"session_deadline": "2026-01-01T00:00:30Z", "heartbeat_interval_secs": 10, "leases": []}"#,
    );
    assert_eq!(outcome.heartbeat_interval, Some(Duration::from_secs(10)));
}

#[test]
fn a_heartbeat_answer_of_an_engine_that_names_no_interval_is_still_read() {
    // An engine that is older than the client does not send the field. A
    // client that asked for it would read no heartbeat answer at all, and
    // its worker would give every task up when the session ran out.
    let outcome = beat(r#"{"session_deadline": "2026-01-01T00:00:30Z", "leases": []}"#);
    assert_eq!(outcome.heartbeat_interval, None);
    assert!(outcome.leases.is_empty());
}

fn page(body: &str) -> Result<crate::Page<u16>, serde_json::Error> {
    serde_json::from_str::<PageWire<u8>>(body).map(|page| page.decode(u16::from))
}

#[test]
fn a_page_is_the_page_of_the_platform() {
    let more = page(
        r#"{"items": [1, 2], "page_info": {"next_cursor": "next", "prev_cursor": null, "limit": 2}}"#,
    )
    .expect("a page");
    assert_eq!(more.items, [1, 2]);
    assert_eq!(more.next_cursor.as_deref(), Some("next"));
    assert_eq!(more.limit, 2);

    // The last page names no next one, with the field or without it.
    for body in [
        r#"{"items": [3], "page_info": {"next_cursor": null, "prev_cursor": null, "limit": 2}}"#,
        r#"{"items": [3], "page_info": {"limit": 2}}"#,
    ] {
        let last = page(body).expect("a page");
        assert_eq!(
            (last.items, last.next_cursor, last.limit),
            (vec![3], None, 2)
        );
    }
}

#[test]
fn an_answer_that_is_no_page_of_the_platform_is_not_read_as_a_last_page() {
    // The page of an engine before this one had the cursor next to the
    // items. Read with a default for what is missing, it would look like
    // a last page: a caller would stop after the first page and miss the
    // rest, with no error.
    for body in [
        r#"{"items": [1, 2], "next_cursor": "next"}"#,
        r#"{"items": [1, 2]}"#,
        r#"{"items": [1, 2], "page_info": {"next_cursor": "next"}}"#,
        r#"{"page_info": {"next_cursor": null, "limit": 2}}"#,
    ] {
        assert!(page(body).is_err(), "{body}");
    }
}

#[test]
fn a_short_time_does_not_become_no_time() {
    assert_eq!(whole_secs(Duration::ZERO), 0);
    assert_eq!(whole_secs(Duration::from_millis(1)), 1);
    assert_eq!(whole_secs(Duration::from_secs(2)), 2);
    assert_eq!(whole_secs(Duration::from_millis(2_001)), 3);
    assert_eq!(whole_secs(Duration::MAX), u64::MAX);
    let body = claim(&ClaimRequest {
        queues: Vec::new(),
        max_tasks: 1,
        wait: Duration::from_millis(200),
        worker_id: "w".to_owned(),
        domain: None,
        session_id: None,
    });
    assert_eq!(body["wait_secs"], json!(1));
}

fn decoded(kind: &str) -> WaitSpec {
    let wire: WaitWire = serde_json::from_value(json!({
        "id": Uuid::new_v4(),
        "task_id": Uuid::new_v4(),
        "kind": kind,
        "state": "pending",
        "created_at": "2026-01-01T00:00:00Z",
    }))
    .expect("a condition");
    wire.decode().spec
}

#[test]
fn a_wait_kind_of_a_newer_engine_is_not_taken_for_another() {
    assert_eq!(decoded("children"), WaitSpec::Children);
    assert_eq!(decoded("moon-phase"), WaitSpec::Unknown);
    // A timer without its time says nothing about when.
    assert_eq!(decoded("timer"), WaitSpec::Unknown);
    // A group with it is refused, not armed as something else.
    let mut group = WaitGroup::timer(time::OffsetDateTime::UNIX_EPOCH);
    group.conditions[0].spec = WaitSpec::Unknown;
    assert_eq!(group.later_phase_kinds(), [WaitKind::Unknown]);
}
