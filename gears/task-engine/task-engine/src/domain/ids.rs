//! Identifiers the engine creates.
//!
//! Tasks, events and entries get UUID v7 identifiers. Inside one process the
//! identifiers made here are **strictly increasing in their first 64 bits**:
//! the 48-bit millisecond time, then a 12-bit counter. A history can
//! therefore be ordered, and its position numbered, by the first half of the
//! identifier alone. When more than 4,096 identifiers are made in one
//! millisecond, the time part runs ahead of the clock instead of repeating.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

/// The last position handed out: `millis << 12 | counter`.
static LAST: AtomicU64 = AtomicU64::new(0);

const COUNTER_BITS: u32 = 12;
const COUNTER_MASK: u64 = (1 << COUNTER_BITS) - 1;
const MILLIS_MASK: u64 = (1 << 48) - 1;

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn next_position(last_position: &AtomicU64, now_millis: u64) -> u64 {
    let floor = (now_millis & MILLIS_MASK) << COUNTER_BITS;
    let mut last = last_position.load(Ordering::Relaxed);
    loop {
        let next = floor.max(last.saturating_add(1));
        match last_position.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

/// A new UUID v7 that is greater than every identifier this process made
/// before. Its time is the clock of the node.
#[must_use]
pub fn next_v7() -> Uuid {
    at_position(next_position(&LAST, now_millis()))
}

/// A new UUID v7 at the time `now_millis`, greater than every identifier
/// made with the same `last` before. For identifiers whose order must
/// hold between nodes: the caller gives a time all nodes agree on.
#[must_use]
pub fn next_v7_after(last: &AtomicU64, now_millis: u64) -> Uuid {
    at_position(next_position(last, now_millis))
}

/// The identifier of a position: its time and counter, then random bits.
fn at_position(position: u64) -> Uuid {
    let millis = (position >> COUNTER_BITS) & MILLIS_MASK;
    let counter = position & COUNTER_MASK;
    // The second half is random; a v4 identifier already carries the variant
    // bits there.
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    let version_and_counter = 0x7000 | u16::try_from(counter).unwrap_or(0);
    bytes[6..8].copy_from_slice(&version_and_counter.to_be_bytes());
    Uuid::from_bytes(bytes)
}

/// Position of a UUID v7 made by [`next_v7`]: its time and counter as one
/// number. It grows with every identifier and has gaps.
#[must_use]
pub fn position_of(id: Uuid) -> u64 {
    let (high, _) = id.as_u64_pair();
    // Drop the 4 version bits that sit between the time and the counter.
    ((high >> 16) << COUNTER_BITS) | (high & COUNTER_MASK)
}

#[cfg(test)]
#[path = "ids_tests.rs"]
mod ids_tests;
