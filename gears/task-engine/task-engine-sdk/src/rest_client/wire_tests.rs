//! What the client reads from the answers of an engine.

use std::time::Duration;

use super::{BeatWire, PageWire};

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
