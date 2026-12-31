//! Tasks whose background step did not succeed, and how long each of
//! them is left alone.
//!
//! A timer or a lease end that fails is tried again, but not at the
//! same pace for ever. A step that was cut off because its statement
//! waited too long still holds its database connection until the
//! database answers; trying the same task in every round would take one
//! more connection each time, from the pool the API calls use. And a
//! step that fails every time must not be tried in every round.
//!
//! So each setback of a task makes the pause before the next try
//! longer, up to a limit. One success clears it.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use time::{Duration, OffsetDateTime};
use toolkit_macros::domain_model;
use uuid::Uuid;

/// Why a step on a task did not succeed.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The task changed under the step, twice in a row.
    Race,
    /// The step failed: a deadlock, a busy database, a task that cannot
    /// be read.
    Error,
    /// The step did not end in time and was cut off.
    CutOff,
}

impl Cause {
    /// The pause after the first setback of this kind.
    const fn first(self) -> Duration {
        match self {
            // The task changed; the next round reads it again.
            Self::Race => Duration::ZERO,
            Self::Error => Duration::seconds(5),
            Self::CutOff => Duration::seconds(60),
        }
    }

    /// The pause after the second setback in a row, which then doubles.
    const fn second(self) -> Duration {
        match self {
            Self::Race => Duration::milliseconds(500),
            Self::Error => Duration::seconds(10),
            Self::CutOff => Duration::seconds(120),
        }
    }

    /// The longest pause. For a race and an error it is the time an
    /// instance may keep a timer anyway.
    const fn longest(self) -> Duration {
        match self {
            Self::Race | Self::Error => Duration::seconds(60),
            Self::CutOff => Duration::seconds(960),
        }
    }

    /// The pause after `times` setbacks in a row.
    fn pause(self, times: u32) -> Duration {
        if times <= 1 {
            return self.first();
        }
        let doublings = (times - 2).min(16);
        let pause = self.second().saturating_mul(1_i32 << doublings);
        pause.min(self.longest())
    }
}

/// When this many tasks wait after a cut-off, no step on any other task
/// is started: each of them may still hold a database connection.
pub const CUT_OFF_TASKS_MAX: usize = 8;

/// The most tasks remembered. Above it, old entries are dropped.
const TRACKED_MAX: usize = 4_096;

/// An entry nobody touched for this long after its pause is dropped.
const STALE_AFTER: Duration = Duration::minutes(30);

#[derive(Debug, Clone, Copy)]
struct Setback {
    times: u32,
    cause: Cause,
    again_at: OffsetDateTime,
}

/// The setbacks of the tasks one instance works on. Kept in memory: an
/// instance that starts, or that takes a shard over, starts afresh.
#[domain_model]
#[derive(Debug, Default)]
pub struct Setbacks {
    tasks: Mutex<HashMap<Uuid, Setback>>,
}

impl Setbacks {
    /// Notes a setback of a task at `now`. Gives the pause before the
    /// next try and how many setbacks the task had in a row.
    pub fn note(&self, task_id: Uuid, cause: Cause, now: OffsetDateTime) -> (Duration, u32) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if tasks.len() >= TRACKED_MAX && !tasks.contains_key(&task_id) {
            tasks.retain(|_, setback| setback.again_at + STALE_AFTER > now);
            if tasks.len() >= TRACKED_MAX {
                return (cause.first(), 1);
            }
        }
        let times = tasks
            .get(&task_id)
            .map_or(1, |setback| setback.times.saturating_add(1));
        let pause = cause.pause(times);
        tasks.insert(
            task_id,
            Setback {
                times,
                cause,
                again_at: now.saturating_add(pause),
            },
        );
        (pause, times)
    }

    /// The task succeeded: its setbacks are forgotten.
    pub fn clear(&self, task_id: Uuid) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if !tasks.is_empty() {
            tasks.remove(&task_id);
        }
    }

    /// How long a step on this task has to wait at `now`, if at all:
    /// for its own pause, or, when [`CUT_OFF_TASKS_MAX`] tasks wait
    /// after a cut-off, for the first of those pauses to end.
    #[must_use]
    pub fn wait(&self, task_id: Uuid, now: OffsetDateTime) -> Option<Duration> {
        let tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if tasks.is_empty() {
            return None;
        }
        if let Some(own) = tasks.get(&task_id)
            && own.again_at > now
        {
            return Some(own.again_at - now);
        }
        let mut cut_off = 0_usize;
        let mut first: Option<Duration> = None;
        for setback in tasks.values() {
            if setback.cause == Cause::CutOff && setback.again_at > now {
                cut_off += 1;
                let left = setback.again_at - now;
                first = Some(first.map_or(left, |first| first.min(left)));
            }
        }
        if cut_off >= CUT_OFF_TASKS_MAX {
            first
        } else {
            None
        }
    }
}

#[cfg(test)]
#[path = "setbacks_tests.rs"]
mod setbacks_tests;
