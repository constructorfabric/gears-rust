//! Restart policy for supervised `OoP` child processes (Profile 2).
//!
//! The [`LocalProcessBackend`](super::LocalProcessBackend) restarts a child
//! that exits without being asked to. [`RestartPolicy`] is the operator's
//! configuration (`gears.<name>.runtime.execution.restart`);
//! `RestartTracker` applies it to the exits of one child and is pure, so
//! the decision is tested without processes or clocks.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Upper bound of [`RestartPolicy::max_restarts`]: it also bounds the restart
/// times the backend keeps per child.
pub const MAX_RESTARTS_LIMIT: u32 = 1_000;

/// How a Profile 2 backend restarts a child that exited unexpectedly.
///
/// Any exit the backend did not request is unexpected, a zero exit code
/// included: a gear process is meant to run until it is stopped. Restart `n`
/// (counting from 0) within the last `window_secs` waits
/// `min(initial_backoff_ms * 2^n, max_backoff_ms)`. Once `max_restarts`
/// restarts fall inside the window, the backend gives the child up: it stays
/// down, and the host stays in rotation but reports itself degraded. A child
/// that stays up for a whole window starts again from the initial backoff.
///
/// The backend keeps the child's instance id across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestartPolicy {
    /// Restarts allowed within `window_secs`, at most [`MAX_RESTARTS_LIMIT`].
    /// `0` means no restarts: the first unexpected exit gives the child up.
    pub max_restarts: u32,
    /// Sliding window, in seconds, over which `max_restarts` is counted. It
    /// must exceed the summed backoff of `max_restarts` restarts, or a crash
    /// loop could never fill it and be given up.
    pub window_secs: u64,
    /// Delay before the first restart in a window, in milliseconds.
    pub initial_backoff_ms: u64,
    /// Upper bound of the doubling delay, in milliseconds.
    pub max_backoff_ms: u64,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            window_secs: 60,
            initial_backoff_ms: 500,
            max_backoff_ms: 30_000,
        }
    }
}

impl RestartPolicy {
    /// A policy that never restarts: the first unexpected exit gives the
    /// child up.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            max_restarts: 0,
            ..Self::default()
        }
    }

    /// Reject values that cannot describe a restart schedule.
    ///
    /// # Errors
    /// When `max_restarts` exceeds [`MAX_RESTARTS_LIMIT`], or restarts are
    /// allowed and the window or initial backoff is zero, `max_backoff_ms` is
    /// below `initial_backoff_ms`, or the backoffs of `max_restarts` restarts
    /// add up to the window or more (the child could never be given up).
    pub fn validate(&self) -> Result<(), String> {
        if self.max_restarts > MAX_RESTARTS_LIMIT {
            return Err(format!(
                "restart.max_restarts ({}) must not exceed {MAX_RESTARTS_LIMIT}",
                self.max_restarts
            ));
        }
        if self.max_restarts == 0 {
            return Ok(());
        }
        if self.window_secs == 0 {
            return Err("restart.window_secs must be greater than 0".to_owned());
        }
        // A zero delay would restart a child killed by a terminal Ctrl+C
        // before the host's own shutdown begins.
        if self.initial_backoff_ms == 0 {
            return Err("restart.initial_backoff_ms must be greater than 0".to_owned());
        }
        if self.max_backoff_ms < self.initial_backoff_ms {
            return Err(format!(
                "restart.max_backoff_ms ({}) must not be below restart.initial_backoff_ms ({})",
                self.max_backoff_ms, self.initial_backoff_ms
            ));
        }
        // The `max_restarts` restarts are at least their backoffs apart: if
        // those exceed the window, it never holds them all and a crash-looping
        // child is restarted forever instead of given up.
        let total_backoff_ms = (0..self.max_restarts).fold(0u64, |total, n| {
            total.saturating_add(u64::try_from(self.backoff(n).as_millis()).unwrap_or(u64::MAX))
        });
        if total_backoff_ms >= self.window_secs.saturating_mul(1_000) {
            return Err(format!(
                "restart.window_secs ({}) must exceed the total backoff of {} restarts \
                 ({total_backoff_ms} ms), or a crash-looping child is never given up; \
                 raise window_secs or lower max_restarts or the backoff",
                self.window_secs, self.max_restarts
            ));
        }
        Ok(())
    }

    fn window(&self) -> Duration {
        Duration::from_secs(self.window_secs)
    }

    /// Delay before restart `n` (from 0) within the window.
    fn backoff(&self, n: u32) -> Duration {
        let factor = 1u64.checked_shl(n).unwrap_or(u64::MAX);
        Duration::from_millis(
            self.initial_backoff_ms
                .saturating_mul(factor)
                .min(self.max_backoff_ms),
        )
    }
}

/// What to do after an unexpected exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartDecision {
    /// Restart after `delay`; `attempt` counts restarts in the window, from 1.
    Restart {
        /// Backoff to wait before the respawn.
        delay: Duration,
        /// Restarts in the current window, this one included, from 1.
        attempt: u32,
    },
    /// The budget is spent: `restarts` restarts already fell inside the window.
    GiveUp {
        /// Restarts that fell inside the window before giving up.
        restarts: u32,
    },
}

/// Applies a [`RestartPolicy`] to the exits of one child.
#[derive(Debug)]
pub(crate) struct RestartTracker {
    policy: RestartPolicy,
    /// When each restart inside the window was decided, oldest first.
    restarts: VecDeque<Instant>,
}

impl RestartTracker {
    /// `max_restarts` is clamped to [`MAX_RESTARTS_LIMIT`]; `restarts` never
    /// holds more than `max_restarts` entries.
    pub(crate) fn new(mut policy: RestartPolicy) -> Self {
        policy.max_restarts = policy.max_restarts.min(MAX_RESTARTS_LIMIT);
        Self {
            policy,
            restarts: VecDeque::new(),
        }
    }

    /// The policy in effect, after clamping.
    pub(crate) fn policy(&self) -> &RestartPolicy {
        &self.policy
    }

    /// Decide on an unexpected exit, or a failed respawn, observed at `now`.
    pub(crate) fn on_exit(&mut self, now: Instant) -> RestartDecision {
        let window = self.policy.window();
        while self
            .restarts
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            self.restarts.pop_front();
        }
        let recent = u32::try_from(self.restarts.len()).unwrap_or(u32::MAX);
        if recent >= self.policy.max_restarts {
            return RestartDecision::GiveUp { restarts: recent };
        }
        self.restarts.push_back(now);
        RestartDecision::Restart {
            delay: self.policy.backoff(recent),
            attempt: recent + 1,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    fn policy(max_restarts: u32) -> RestartPolicy {
        RestartPolicy {
            max_restarts,
            window_secs: 60,
            initial_backoff_ms: 100,
            max_backoff_ms: 1_000,
        }
    }

    fn delay(decision: RestartDecision) -> Duration {
        match decision {
            RestartDecision::Restart { delay, .. } => delay,
            RestartDecision::GiveUp { .. } => panic!("expected a restart, got {decision:?}"),
        }
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let mut tracker = RestartTracker::new(policy(10));
        let now = Instant::now();
        let delays: Vec<u128> = (0..6)
            .map(|_| delay(tracker.on_exit(now)).as_millis())
            .collect();
        assert_eq!(delays, [100, 200, 400, 800, 1_000, 1_000]);
    }

    #[test]
    fn gives_up_once_the_window_holds_max_restarts() {
        let mut tracker = RestartTracker::new(policy(3));
        let start = Instant::now();
        for attempt in 1..=3 {
            assert!(matches!(
                tracker.on_exit(start + Duration::from_secs(u64::from(attempt))),
                RestartDecision::Restart { attempt: a, .. } if a == attempt
            ));
        }
        assert_eq!(
            tracker.on_exit(start + Duration::from_secs(4)),
            RestartDecision::GiveUp { restarts: 3 }
        );
    }

    #[test]
    fn restarts_older_than_the_window_stop_counting() {
        let mut tracker = RestartTracker::new(policy(2));
        let start = Instant::now();
        delay(tracker.on_exit(start));
        delay(tracker.on_exit(start + Duration::from_secs(30)));
        // The first restart left the window; one remains, so one more fits,
        // at the second step of the backoff.
        assert_eq!(
            delay(tracker.on_exit(start + Duration::from_secs(61))),
            Duration::from_millis(200)
        );
        assert!(matches!(
            tracker.on_exit(start + Duration::from_secs(62)),
            RestartDecision::GiveUp { restarts: 2 }
        ));
    }

    #[test]
    fn a_child_up_for_a_whole_window_starts_from_the_initial_backoff() {
        let mut tracker = RestartTracker::new(policy(10));
        let start = Instant::now();
        for _ in 0..4 {
            delay(tracker.on_exit(start));
        }
        assert_eq!(
            delay(tracker.on_exit(start + Duration::from_secs(60))),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn zero_max_restarts_never_restarts() {
        let mut tracker = RestartTracker::new(RestartPolicy::disabled());
        assert_eq!(
            tracker.on_exit(Instant::now()),
            RestartDecision::GiveUp { restarts: 0 }
        );
    }

    #[test]
    fn a_large_attempt_count_saturates_at_the_cap() {
        let policy = RestartPolicy {
            max_backoff_ms: u64::MAX,
            ..policy(10)
        };
        assert_eq!(policy.backoff(200), Duration::from_millis(u64::MAX));
    }

    #[test]
    fn validation_rejects_unusable_schedules() {
        assert!(RestartPolicy::default().validate().is_ok());
        assert!(RestartPolicy::disabled().validate().is_ok());
        let zero_window = RestartPolicy {
            window_secs: 0,
            ..policy(1)
        };
        assert!(zero_window.validate().unwrap_err().contains("window_secs"));
        let zero_backoff = RestartPolicy {
            initial_backoff_ms: 0,
            ..policy(1)
        };
        assert!(
            zero_backoff
                .validate()
                .unwrap_err()
                .contains("initial_backoff_ms")
        );
        let inverted = RestartPolicy {
            max_backoff_ms: 50,
            ..policy(1)
        };
        assert!(inverted.validate().unwrap_err().contains("max_backoff_ms"));
        let unbounded = RestartPolicy {
            max_restarts: MAX_RESTARTS_LIMIT + 1,
            ..policy(1)
        };
        assert!(unbounded.validate().unwrap_err().contains("max_restarts"));
        let at_limit = RestartPolicy {
            max_restarts: MAX_RESTARTS_LIMIT,
            window_secs: 3_600,
            ..policy(1)
        };
        assert!(at_limit.validate().is_ok());
    }

    /// With the defaults, 5 restarts back off 0.5 + 1 + 2 + 4 + 8 = 15.5 s,
    /// inside the 60 s window; 7 add 16 + 30 s and pass it, so a crash loop
    /// would never fill the window and never be given up.
    #[test]
    fn validation_rejects_a_window_shorter_than_the_backoffs() {
        assert!(RestartPolicy::default().validate().is_ok());
        let six = RestartPolicy {
            max_restarts: 6,
            ..RestartPolicy::default()
        };
        assert!(six.validate().is_ok(), "31.5 s of backoff fits in 60 s");
        let seven = RestartPolicy {
            max_restarts: 7,
            ..RestartPolicy::default()
        };
        let err = seven.validate().unwrap_err();
        assert!(
            err.contains("window_secs (60)") && err.contains("61500 ms"),
            "{err}"
        );
        let wider = RestartPolicy {
            window_secs: 62,
            ..seven
        };
        assert!(wider.validate().is_ok());
    }

    #[test]
    fn config_fields_default_individually() {
        let parsed: RestartPolicy =
            serde_json::from_value(serde_json::json!({ "max_restarts": 2 })).expect("parses");
        assert_eq!(
            parsed,
            RestartPolicy {
                max_restarts: 2,
                ..RestartPolicy::default()
            }
        );
        assert!(
            serde_json::from_value::<RestartPolicy>(serde_json::json!({ "retries": 2 })).is_err(),
            "unknown fields are refused"
        );
    }
}
