//! The free trial of a plan revision (D-570). Its length is the one authored value: a unit and a
//! count. Its meaning is a rule, stated on [`bss_pricing_sdk::acceptance::TrialKind::FreePeriod`].
use super::RuleError;
use bss_pricing_sdk::read::{TrialOffer, TrialUnit};

/// The longest trial in days. The columns' CHECK repeats it.
pub const MAX_DAYS: u32 = 365;
/// The longest trial in hours. The columns' CHECK repeats it.
pub const MAX_HOURS: u32 = 72;

/// The stored and wire token of a unit.
#[must_use]
pub const fn token(unit: TrialUnit) -> &'static str {
    match unit {
        TrialUnit::Day => "day",
        TrialUnit::Hour => "hour",
    }
}
/// A trial length as authored or stored: a unit's token, and a count from 1 to the unit's maximum.
/// # Errors
/// `TRIAL_UNIT_INVALID` for any other unit; `TRIAL_COUNT_INVALID` for a count outside its bounds.
pub fn offer(unit: &str, count: i64) -> Result<TrialOffer, RuleError> {
    let (unit, longest) = match unit {
        "day" => (TrialUnit::Day, MAX_DAYS),
        "hour" => (TrialUnit::Hour, MAX_HOURS),
        _ => return Err(RuleError::new("TRIAL_UNIT_INVALID")),
    };
    u32::try_from(count)
        .ok()
        .filter(|count| (1..=longest).contains(count))
        .map(|count| TrialOffer { unit, count })
        .ok_or(RuleError::new("TRIAL_COUNT_INVALID"))
}

#[cfg(test)]
#[path = "trial_tests.rs"]
mod trial_tests;
