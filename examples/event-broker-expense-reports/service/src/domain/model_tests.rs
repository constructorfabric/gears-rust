//! The bounds of a report request's amounts.

use std::time::{Duration, SystemTime};

use uuid::uuid;

use super::{AmountField, Amounts, AmountsCents, ReportCursor, ReportPage};
use crate::domain::ReportsError;

/// Each amount from 1 to 1,000,000 cents passes; below or above, negative or
/// past `u32`, the first amount out of bounds is named, travel before meals.
#[test]
fn amounts_from_one_to_a_million_cents_pass_and_others_name_their_field() {
    let cases = [
        ((1, 1), Ok((1, 1))),
        ((1_000_000, 1_000_000), Ok((1_000_000, 1_000_000))),
        ((0, 1), Err(AmountField::TravelCents)),
        ((1_000_001, 1), Err(AmountField::TravelCents)),
        ((-1, 1), Err(AmountField::TravelCents)),
        ((4_294_967_296, 1), Err(AmountField::TravelCents)),
        // 2^32 + 1, past `u32`: a wrapping cast would read it as 1.
        ((4_294_967_297, 1), Err(AmountField::TravelCents)),
        ((1, 0), Err(AmountField::MealsCents)),
        ((1, 1_000_001), Err(AmountField::MealsCents)),
        ((1, -1), Err(AmountField::MealsCents)),
        ((0, 0), Err(AmountField::TravelCents)),
    ];
    for ((travel_cents, meals_cents), expected) in cases {
        let checked = Amounts::new(AmountsCents {
            travel_cents,
            meals_cents,
        })
        .map(|amounts| (amounts.travel_cents(), amounts.meals_cents()))
        .map_err(|error| match error {
            ReportsError::AmountOutOfRange { field } => field,
            other => panic!("({travel_cents}, {meals_cents}): {other}"),
        });
        assert_eq!(
            ((travel_cents, meals_cents), checked),
            ((travel_cents, meals_cents), expected)
        );
    }
}

/// A page holds from 1 to 20 reports, from the newest or before a position;
/// any other limit, zero and negative ones included, is refused as `limit`.
#[test]
fn a_page_holds_from_one_to_twenty_reports() {
    let position = ReportCursor::new(
        SystemTime::UNIX_EPOCH + Duration::from_nanos(1_764_756_672_123_456_789),
        uuid!("0193a1b2-0000-7000-8000-000000000001").into(),
    );
    let cases = [
        (1, Ok(1)),
        (20, Ok(20)),
        (0, Err("limit")),
        (21, Err("limit")),
        (-1, Err("limit")),
    ];
    for (limit, expected) in cases {
        let refused = |error| match error {
            ReportsError::LimitOutOfRange => "limit",
            other => panic!("{limit}: {other}"),
        };
        let newest = ReportPage::newest(limit).map_err(refused);
        assert_eq!(
            (limit, newest.map(|page| (page.limit(), page.position()))),
            (limit, expected.map(|rows| (rows, None)))
        );
        let before = ReportPage::before(limit, position).map_err(refused);
        assert_eq!(
            (limit, before.map(|page| (page.limit(), page.position()))),
            (limit, expected.map(|rows| (rows, Some(position))))
        );
    }
}
