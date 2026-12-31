//! Slots computed from identifiers.
//!
//! Two numbers are computed once from a UUID and never change:
//!
//! - the **ring slot** of a task: the partition of the history tables that
//!   holds every row of the task (ADR-0009). It comes from the creation time
//!   inside the task's UUID v7 identifier;
//! - the **background slot** of a task or a worker session: one of
//!   [`BG_SLOTS`](crate::config::BG_SLOTS) fixed slots; each background shard
//!   owns a range of them (DESIGN §3.8).

use time::OffsetDateTime;
use uuid::Uuid;

use crate::config::{BG_SLOTS, RingConfig};

const MILLIS_PER_DAY: u64 = 86_400_000;

/// Creation time inside a UUID v7, in milliseconds since the Unix epoch.
/// `None` for any other UUID version.
#[must_use]
pub fn created_at_millis(id: Uuid) -> Option<u64> {
    if id.get_version_num() != 7 {
        return None;
    }
    let bytes = id.as_bytes();
    let mut millis = [0_u8; 8];
    millis[2..].copy_from_slice(&bytes[..6]);
    Some(u64::from_be_bytes(millis))
}

/// Time bucket of a moment: whole `bucket_days` periods since the Unix epoch.
#[must_use]
pub fn bucket_of_millis(millis: u64, ring: &RingConfig) -> u64 {
    millis
        .div_euclid(MILLIS_PER_DAY)
        .div_euclid(u64::from(ring.bucket_days.max(1)))
}

/// Time bucket of a moment given as a timestamp. A moment before the Unix
/// epoch is in bucket 0.
#[must_use]
pub fn bucket_of(at: OffsetDateTime, ring: &RingConfig) -> u64 {
    let millis = u64::try_from(at.unix_timestamp_nanos().div_euclid(1_000_000)).unwrap_or(0);
    bucket_of_millis(millis, ring)
}

/// Ring slot of a time bucket.
#[must_use]
pub fn slot_of_bucket(bucket: u64, ring: &RingConfig) -> i16 {
    let slot = bucket % u64::from(ring.ring_slots.max(1));
    i16::try_from(slot).unwrap_or(0)
}

/// Time bucket of a task, from its identifier. `None` when the identifier is
/// not a UUID v7.
#[must_use]
pub fn bucket_of_id(id: Uuid, ring: &RingConfig) -> Option<u64> {
    created_at_millis(id).map(|millis| bucket_of_millis(millis, ring))
}

/// Ring slot of a task, from its identifier. `None` when the identifier is
/// not a UUID v7, so it cannot be an identifier the engine created.
#[must_use]
pub fn ring_slot(id: Uuid, ring: &RingConfig) -> Option<i16> {
    bucket_of_id(id, ring).map(|bucket| slot_of_bucket(bucket, ring))
}

/// Background slot of a task or a worker session, `0..BG_SLOTS`.
///
/// It uses the random tail of the identifier, so tasks created in the same
/// millisecond are spread over the slots.
#[must_use]
pub fn bg_slot(id: Uuid) -> i16 {
    let bytes = id.as_bytes();
    let tail = u16::from_be_bytes([bytes[14], bytes[15]]);
    i16::try_from(tail % BG_SLOTS).unwrap_or(0)
}

/// The background slots one shard owns, as an inclusive range. The slots are
/// divided evenly; the last shard also takes the remainder.
///
/// Returns `None` when `shard` is not below `shards`.
#[must_use]
pub fn bg_slot_range(shard: u16, shards: u16) -> Option<(i16, i16)> {
    if shards == 0 || shards > BG_SLOTS || shard >= shards {
        return None;
    }
    let width = BG_SLOTS.div_euclid(shards);
    let first = shard * width;
    let last = if shard + 1 == shards {
        BG_SLOTS - 1
    } else {
        first + width - 1
    };
    Some((i16::try_from(first).ok()?, i16::try_from(last).ok()?))
}

#[cfg(test)]
#[path = "slots_tests.rs"]
mod slots_tests;
