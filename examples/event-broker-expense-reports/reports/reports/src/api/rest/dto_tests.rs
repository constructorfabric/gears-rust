//! Reading a report request's amounts from a JSON body, and a list page's
//! position from its cursor text.

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use uuid::uuid;

use super::{BodyFieldError, BodyFieldKind, CursorText, QueryFieldError, SubmitReportDto};
use crate::domain::{AmountField, ReportCursor};

/// Each amount must be a member holding a JSON integer, travel checked
/// first; its bounds are not checked here, and an integer above `i64::MAX`
/// reads as `i64::MAX`.
#[test]
fn a_body_names_the_first_missing_or_non_integer_amount() {
    let travel = |kind| {
        Err(BodyFieldError {
            field: AmountField::TravelCents,
            kind,
        })
    };
    let cases: [(Value, Result<SubmitReportDto, BodyFieldError>); 10] = [
        (json!({}), travel(BodyFieldKind::Missing)),
        (
            json!({ "travel_cents": 1 }),
            Err(BodyFieldError {
                field: AmountField::MealsCents,
                kind: BodyFieldKind::Missing,
            }),
        ),
        (
            json!({ "travel_cents": "12000", "meals_cents": 1 }),
            travel(BodyFieldKind::NotWholeNumber),
        ),
        (
            json!({ "travel_cents": null, "meals_cents": 1 }),
            travel(BodyFieldKind::NotWholeNumber),
        ),
        (
            json!({ "travel_cents": 1.5, "meals_cents": 1 }),
            travel(BodyFieldKind::NotWholeNumber),
        ),
        (
            json!({ "travel_cents": true, "meals_cents": 1 }),
            travel(BodyFieldKind::NotWholeNumber),
        ),
        (json!([]), travel(BodyFieldKind::Missing)),
        (
            json!({ "travel_cents": -1, "meals_cents": 2 }),
            Ok(SubmitReportDto {
                travel_cents: -1,
                meals_cents: 2,
            }),
        ),
        (
            json!({ "travel_cents": 18_446_744_073_709_551_615_u64, "meals_cents": 2 }),
            Ok(SubmitReportDto {
                travel_cents: i64::MAX,
                meals_cents: 2,
            }),
        ),
        (
            json!({ "travel_cents": 12000, "meals_cents": 3500 }),
            Ok(SubmitReportDto {
                travel_cents: 12000,
                meals_cents: 3500,
            }),
        ),
    ];
    for (body, expected) in cases {
        let read = SubmitReportDto::try_from(&body);
        assert_eq!((&body, read), (&body, expected));
    }
}

/// The text the api writes for a position parses back to that position, at
/// nanosecond, millisecond and whole-second instants; any other text, a
/// different spelling of the same position included, is refused.
#[test]
fn a_cursor_round_trips_and_anything_else_is_refused() {
    let report = uuid!("0193a1b2-0000-7000-8000-000000000001");
    let at = |nanos| {
        ReportCursor::new(
            SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos),
            report.into(),
        )
    };
    let issued = [
        (
            // Nine digits, but a whole number of 100 ns ticks: `SystemTime` on
            // Windows cannot hold a finer instant, so `...789` would be issued as `...700`.
            at(1_764_756_672_123_456_700),
            "2025-12-03T10:11:12.123456700Z_0193a1b2-0000-7000-8000-000000000001",
        ),
        (
            at(1_764_756_672_120_000_000),
            "2025-12-03T10:11:12.120Z_0193a1b2-0000-7000-8000-000000000001",
        ),
        (
            at(1_764_756_672_000_000_000),
            "2025-12-03T10:11:12Z_0193a1b2-0000-7000-8000-000000000001",
        ),
    ];
    for (cursor, text) in issued {
        let written = String::from(CursorText::from(cursor));
        assert_eq!((cursor, written.as_str()), (cursor, text));
        assert_eq!((text, CursorText::parse(text)), (text, Ok(cursor)));
    }

    let refused = [
        "",
        "abc",
        "_",
        "2025-12-03T10:11:12.123456789Z_",
        "2025-12-03T10:11:12.123456789Z_0193a1b2-0000-7000-8000-00000000000x",
        "2025-13-03T10:11:12.123456789Z_0193a1b2-0000-7000-8000-000000000001",
        "2025-12-03T10:11:12.123456789+00:00_0193a1b2-0000-7000-8000-000000000001",
        "2025-12-03T10:11:12.120000Z_0193a1b2-0000-7000-8000-000000000001",
        "2025-12-03T10:11:12.123456789Z_0193A1B2-0000-7000-8000-000000000001",
        "2025-12-03T10:11:12.123456789Z_0193a1b200007000800000000000000",
        "2025-12-03T10:11:12.123456789Z_0193a1b2-0000-7000-8000-000000000001_",
    ];
    for text in refused {
        assert_eq!(
            (text, CursorText::parse(text)),
            (text, Err(QueryFieldError::BeforeNotCursor))
        );
    }
}
