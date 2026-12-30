//! Deadlines of a task and what the engine does when they pass.
//!
//! Rare, absolute deadlines are durable timers: the start of a scheduled
//! task, the queue timeout, the lifetime timeout and the SLA deadline.
//! Frequent deadlines are columns of the task and are found by scans: the
//! assignment and execution timeouts, and the end of the worker session
//! that keeps the lease alive.

use task_engine_sdk::{BackoffKind, TaskState};
use time::{Duration, OffsetDateTime};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::catalog::RetrySettings;
use crate::domain::catalog::resolve::EffectiveSettings;

/// Stored status of a timer: waits for its time.
pub const TIMER_PENDING: i16 = 1;
/// Stored status of a timer: an instance works on it.
pub const TIMER_CLAIMED: i16 = 2;

/// The kind of a durable timer. The codes are stored; codes of kinds this
/// version does not arm are left free.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimerKind {
    /// The task waited in its queue too long.
    Queue,
    /// The task lived too long, whatever it did.
    Lifetime,
    /// The service-level deadline passed. The task goes on.
    Sla,
    /// The start time of a scheduled task came.
    Scheduled,
    /// Something a waiting task waits for is due: a timer condition, or
    /// the timeout of its wait group.
    Wait,
    /// The grace time of a graceful cancel is over.
    CancelGrace,
}

impl TimerKind {
    /// Every kind this version fires.
    pub const ALL: [Self; 6] = [
        Self::Queue,
        Self::Lifetime,
        Self::Sla,
        Self::Scheduled,
        Self::Wait,
        Self::CancelGrace,
    ];

    /// The stored codes of the kinds this version fires. A timer with
    /// another code was armed by a newer version: this one leaves it
    /// where it is, for an instance that knows what it means.
    #[must_use]
    pub fn known_codes() -> Vec<i16> {
        Self::ALL.iter().map(|kind| kind.code()).collect()
    }

    /// The stored code.
    #[must_use]
    pub const fn code(self) -> i16 {
        match self {
            Self::Queue => 1,
            Self::Lifetime => 5,
            Self::Sla => 6,
            Self::Scheduled => 7,
            Self::Wait => 8,
            Self::CancelGrace => 9,
        }
    }

    /// The kind of a stored code; `None` for a kind this version does not
    /// know.
    #[must_use]
    pub const fn from_code(code: i16) -> Option<Self> {
        match code {
            1 => Some(Self::Queue),
            5 => Some(Self::Lifetime),
            6 => Some(Self::Sla),
            7 => Some(Self::Scheduled),
            8 => Some(Self::Wait),
            9 => Some(Self::CancelGrace),
            _ => None,
        }
    }

    /// The state the task must still be in when the timer fires. Timers
    /// without one survive requeues and stop only when the task ends.
    #[must_use]
    pub const fn expected_state(self) -> Option<TaskState> {
        match self {
            Self::Queue => Some(TaskState::Queued),
            Self::Scheduled => Some(TaskState::Scheduled),
            Self::Wait => Some(TaskState::Waiting),
            Self::Lifetime | Self::Sla | Self::CancelGrace => None,
        }
    }
}

/// A timer to arm.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewTimer {
    /// The task.
    pub task_id: Uuid,
    /// Its tenant.
    pub tenant_id: Uuid,
    /// The kind.
    pub kind: TimerKind,
    /// When it fires.
    pub fires_at: OffsetDateTime,
}

/// A timer whose time came.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueTimer {
    /// The timer.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The stored kind.
    pub kind_code: i16,
    /// The stored state the task must still be in.
    pub expected_state_code: Option<i16>,
}

fn after(at: OffsetDateTime, secs: u32) -> OffsetDateTime {
    at + Duration::seconds(i64::from(secs))
}

/// The timer of the state a task enters: the start of a scheduled task, or
/// the queue timeout of a queued one.
#[must_use]
pub fn entry_timer(
    task_id: Uuid,
    tenant_id: Uuid,
    state: TaskState,
    run_after: Option<OffsetDateTime>,
    settings: Option<&EffectiveSettings>,
    now: OffsetDateTime,
) -> Option<NewTimer> {
    let (kind, fires_at) = match state {
        TaskState::Scheduled => (TimerKind::Scheduled, run_after.unwrap_or(now)),
        TaskState::Queued => {
            let secs = settings?.queue_timeout_secs.filter(|secs| *secs > 0)?;
            (TimerKind::Queue, after(now, secs))
        }
        _ => return None,
    };
    Some(NewTimer {
        task_id,
        tenant_id,
        kind,
        fires_at,
    })
}

/// The timers of a new task that do not depend on its state: the lifetime
/// timeout and the SLA deadline.
#[must_use]
pub fn lifelong_timers(
    task_id: Uuid,
    tenant_id: Uuid,
    sla_deadline: Option<OffsetDateTime>,
    settings: &EffectiveSettings,
    created_at: OffsetDateTime,
) -> Vec<NewTimer> {
    let timer = |kind, fires_at| NewTimer {
        task_id,
        tenant_id,
        kind,
        fires_at,
    };
    let mut timers = Vec::new();
    if let Some(secs) = settings.lifetime_timeout_secs.filter(|secs| *secs > 0) {
        timers.push(timer(TimerKind::Lifetime, after(created_at, secs)));
    }
    if let Some(deadline) = sla_deadline {
        timers.push(timer(TimerKind::Sla, deadline));
    }
    timers
}

/// The delay before try number `n` (1 for the first try after a failure),
/// in seconds, without its random part.
#[must_use]
pub fn backoff_secs(retry: &RetrySettings, n: u32) -> u32 {
    let base = u64::from(retry.base_interval_secs);
    let n = u64::from(n.max(1));
    let delay = match retry.strategy {
        BackoffKind::Linear => base.saturating_mul(n),
        BackoffKind::Exponential => {
            let doublings = u32::try_from(n - 1).unwrap_or(u32::MAX).min(32);
            base.saturating_mul(1_u64 << doublings)
        }
        _ => base,
    };
    let capped = match retry.max_interval_secs {
        0 => delay,
        max => delay.min(u64::from(max)),
    };
    u32::try_from(capped).unwrap_or(u32::MAX)
}

/// The delay with its random part. `chance` is any number; the same
/// number gives the same delay.
#[must_use]
pub fn jittered_secs(delay_secs: u32, jitter_factor: f64, chance: u64) -> u32 {
    if delay_secs == 0 || jitter_factor <= 0.0 {
        return delay_secs;
    }
    // Parts of a thousand of the delay, so the sum stays in integers.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the factor is checked to lie in 0.0..=1.0"
    )]
    let span = (jitter_factor.min(1.0) * 1000.0) as u64;
    let extra = (u64::from(delay_secs) * (chance % (span + 1))).div_euclid(1000);
    u32::try_from(u64::from(delay_secs) + extra).unwrap_or(u32::MAX)
}

/// Why the lease of a task ended without its worker.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseEndCause {
    /// The worker session expired: no heartbeat came in time.
    SessionExpired,
    /// The worker did not start the task in time.
    AssignmentTimeout,
    /// The task ran too long.
    ExecutionTimeout,
}

impl LeaseEndCause {
    /// Name for the history.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionExpired => "lease_expired",
            Self::AssignmentTimeout => "assignment_timeout",
            Self::ExecutionTimeout => "execution_timeout",
        }
    }
}

/// What happens to a task whose lease ended without its worker.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseEnd {
    /// The task goes back to run again, after this many seconds.
    Requeue {
        /// The delay; zero for at once.
        delay_secs: u32,
    },
    /// The task ends as timed out.
    TimedOut {
        /// The cause, for the history.
        cause: LeaseEndCause,
    },
}

/// What a task needs to decide how its lease ends.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LeaseFacts<'a> {
    /// The state: `claimed` or `running`.
    pub state: TaskState,
    /// When the run must be over.
    pub execution_deadline: Option<OffsetDateTime>,
    /// Requeues after a lost lease so far.
    pub liveness_requeues: u32,
    /// The retry policy; `None` when the stored form cannot be read.
    pub retry: Option<&'a RetrySettings>,
    /// The task must not run again after its worker was lost.
    pub worker_lost_ends: bool,
    /// Any number, for the random part of the delay.
    pub chance: u64,
}

/// The one rule for a lease that ended without its worker. The session
/// scan and the deadline scan both use it, so the result does not depend
/// on which of them finds the task first.
///
/// A run that passed its execution deadline is the task's own failure: it
/// ends as timed out and is never tried again. Everything else is a
/// failure of the worker: the task runs again while its budget of such
/// requeues lasts, unless its settings say that a lost worker ends it
/// (`on_worker_lost: end`, and every registered task).
#[must_use]
pub fn lease_end(facts: &LeaseFacts<'_>, cause: LeaseEndCause, now: OffsetDateTime) -> LeaseEnd {
    let overran = facts.state == TaskState::Running
        && facts
            .execution_deadline
            .is_some_and(|deadline| deadline <= now);
    if overran {
        return LeaseEnd::TimedOut {
            cause: LeaseEndCause::ExecutionTimeout,
        };
    }
    if facts.worker_lost_ends {
        return LeaseEnd::TimedOut { cause };
    }
    let budget = facts
        .retry
        .map_or(RetrySettings::DEFAULT_LIVENESS_REQUEUES, |retry| {
            retry.max_liveness_requeues
        });
    // Zero means no limit.
    if budget > 0 && facts.liveness_requeues >= budget {
        return LeaseEnd::TimedOut { cause };
    }
    let delay_secs = facts.retry.map_or(0, |retry| {
        let delay = backoff_secs(retry, facts.liveness_requeues + 1);
        jittered_secs(delay, retry.jitter_factor, facts.chance)
    });
    LeaseEnd::Requeue { delay_secs }
}

#[cfg(test)]
#[path = "timers_tests.rs"]
mod timers_tests;
