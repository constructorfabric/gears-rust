//! The time of the engine.
//!
//! A lease, a deadline and a timer are written by the node that handles
//! one call and compared with "now" by the node that handles another.
//! If each node used its own clock, a difference between two clocks
//! would shorten or lengthen every lease by that difference: the tasks
//! of a healthy worker would be given to another one, or the tasks of a
//! dead worker would be recovered late.
//!
//! So every node measures how far its clock is from the clock of the
//! database, and adds that difference to its own clock. All nodes of a
//! domain share one database. Each node is then off the database by
//! half the time its question took at most, and two nodes differ by no
//! more than the sum of that.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use time::{Duration, OffsetDateTime};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::ids;

/// A reading of the database clock whose question took longer than this
/// is used only when it shows that the clock is wrong by more than the
/// reading itself can be: half its round trip.
pub const MAX_ROUND_TRIP: std::time::Duration = std::time::Duration::from_millis(250);

/// One reading of the clock of the database.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// The clock of the node when the database was asked.
    pub asked_at: OffsetDateTime,
    /// How long the answer took.
    pub round_trip: std::time::Duration,
    /// What the database said.
    pub database: OffsetDateTime,
}

/// The clock of one node, corrected by the clock of the database.
///
/// A new clock is the clock of the node. It stays that way where there
/// is nothing to compare with: in a test, and on `SQLite`, where every
/// process that shares the database runs on the same machine.
#[domain_model]
#[derive(Debug, Default)]
pub struct Clock {
    /// Database time minus node time, in microseconds.
    offset_micros: AtomicI64,
    /// The position of the last identifier made by [`Self::next_id`].
    last_id: AtomicU64,
}

impl Clock {
    /// The clock of the node, not corrected.
    #[must_use]
    pub fn node() -> Self {
        Self::default()
    }

    /// The time now, as the database would say it.
    #[must_use]
    pub fn now(&self) -> OffsetDateTime {
        self.at(OffsetDateTime::now_utc())
    }

    /// A new UUID v7 whose time is the time of this clock, greater than
    /// every identifier this clock made before.
    ///
    /// The history of a task is ordered by the identifiers of its events,
    /// and two events of one task can be written by two nodes. With the
    /// time of the node in the identifier, a node whose clock is ahead
    /// would put its event after a later event of the other node.
    #[must_use]
    pub fn next_id(&self) -> Uuid {
        self.id_at(OffsetDateTime::now_utc())
    }

    /// The identifier this clock makes at a moment of the node's clock.
    fn id_at(&self, node: OffsetDateTime) -> Uuid {
        let millis = self.at(node).unix_timestamp_nanos().div_euclid(1_000_000);
        ids::next_v7_after(&self.last_id, u64::try_from(millis).unwrap_or(0))
    }

    /// The time of the database at a moment of the node's clock.
    #[must_use]
    pub fn at(&self, node: OffsetDateTime) -> OffsetDateTime {
        node.saturating_add(self.offset())
    }

    /// How far the clock of the database is ahead of the clock of the
    /// node; negative when it is behind.
    #[must_use]
    pub fn offset(&self) -> Duration {
        Duration::microseconds(self.offset_micros.load(Ordering::Relaxed))
    }

    /// Corrects the clock by a reading. `false` when the reading took
    /// long and does not show that the clock is wrong; the clock then
    /// stays as it was.
    pub fn correct(&self, reading: &Reading) -> bool {
        // The database read its clock somewhere between the question and
        // the answer; the middle is off by half the round trip at most.
        let half = Duration::try_from(reading.round_trip).unwrap_or(Duration::ZERO) / 2;
        let node = reading.asked_at.saturating_add(half);
        let offset = reading.database - node;
        // A slow reading is less exact than the correction the clock
        // has, unless it differs from it by more than its own error. A
        // database that always answers slowly must not turn the
        // correction off.
        if reading.round_trip > MAX_ROUND_TRIP && (offset - self.offset()).abs() <= half {
            return false;
        }
        let micros = i64::try_from(offset.whole_microseconds()).unwrap_or(0);
        self.offset_micros.store(micros, Ordering::Relaxed);
        true
    }
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod clock_tests;
