#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::*;

#[test]
fn a_trial_is_1_to_365_days_or_1_to_72_hours() {
    for (token_of, unit, longest) in [("day", TrialUnit::Day, 365), ("hour", TrialUnit::Hour, 72)] {
        assert_eq!(token(unit), token_of);
        for count in [1, longest] {
            assert_eq!(
                offer(token_of, i64::from(count)),
                Ok(TrialOffer { unit, count })
            );
        }
        for count in [0, -1, i64::from(longest) + 1, i64::MIN, i64::MAX] {
            assert_eq!(
                offer(token_of, count).unwrap_err().code,
                "TRIAL_COUNT_INVALID",
                "{count} {token_of}"
            );
        }
    }
}

#[test]
fn a_unit_is_day_or_hour_exactly() {
    for unit in ["", "days", "Day", " day", "month", "week"] {
        assert_eq!(offer(unit, 1).unwrap_err().code, "TRIAL_UNIT_INVALID");
    }
}
