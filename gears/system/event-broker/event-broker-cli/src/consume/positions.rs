//! The positions a `consume` run starts reading from.

use chrono::{DateTime, Utc};

/// Where one `consume` run starts reading, as one `--from` value names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPosition {
    /// The partition's retention floor.
    Earliest,
    /// Only events the broker admits after the run's seek (the default).
    Latest,
    /// The first event the broker stored at or after this instant, by
    /// storage time, never by the producer's `occurred_at`.
    At(DateTime<Utc>),
    /// The last offset already processed on one partition: delivery begins
    /// after it.
    Exact {
        /// The partition the offset names.
        partition: u32,
        /// The last offset already processed, never negative.
        offset: i64,
    },
}

/// Why one `--from` value was refused. Names the flag and the accepted
/// forms, never the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "--from takes start, end, @RFC3339, @-DURATION (for example @-15m) or P:N, \
     where P:N is the last offset already processed on partition P"
)]
pub struct PositionError;

/// Parses one `--from` value against `now`, which the `@-DURATION` form is
/// measured from.
///
/// # Errors
///
/// [`PositionError`] when the value names none of the accepted forms.
pub fn parse_position(value: &str, now: DateTime<Utc>) -> Result<StartPosition, PositionError> {
    match value {
        "start" => Ok(StartPosition::Earliest),
        "end" => Ok(StartPosition::Latest),
        _ => parse_offset_or_instant(value, now),
    }
}

/// The forms past the two words: `@RFC3339`, `@-DURATION` and `P:N`.
fn parse_offset_or_instant(
    value: &str,
    now: DateTime<Utc>,
) -> Result<StartPosition, PositionError> {
    if let Some(rest) = value.strip_prefix("@-") {
        let duration = parse_duration(rest)?;
        return Ok(StartPosition::At(now - duration));
    }
    if let Some(rest) = value.strip_prefix('@') {
        let at = DateTime::parse_from_rfc3339(rest)
            .map_err(|_| PositionError)?
            .to_utc();
        return Ok(StartPosition::At(at));
    }
    if let Some((partition, offset)) = value.split_once(':') {
        let partition = partition.parse::<u32>().map_err(|_| PositionError)?;
        let offset = offset.parse::<i64>().map_err(|_| PositionError)?;
        if offset < 0 {
            return Err(PositionError);
        }
        return Ok(StartPosition::Exact { partition, offset });
    }
    Err(PositionError)
}

/// The duration `text` names: one or more `<number><unit>` segments with the
/// units `ms`, `s`, `m`, `h` and `d`, summed.
///
/// # Errors
///
/// [`PositionError`] when a segment is empty, malformed or names an unknown
/// unit, or the sum overflows.
pub fn parse_duration(text: &str) -> Result<chrono::Duration, PositionError> {
    if text.is_empty() {
        return Err(PositionError);
    }
    let mut total = chrono::Duration::zero();
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            return Err(PositionError);
        }
        let (count, tail) = rest.split_at(digits);
        let count = count.parse::<i64>().map_err(|_| PositionError)?;
        let unit = tail
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        let (unit, rest_next) = tail.split_at(unit);
        let millis = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return Err(PositionError),
        };
        let segment =
            chrono::Duration::milliseconds(count.checked_mul(millis).ok_or(PositionError)?);
        total = total.checked_add(&segment).ok_or(PositionError)?;
        rest = rest_next;
    }
    Ok(total)
}

#[cfg(test)]
#[path = "positions_tests.rs"]
mod tests;
