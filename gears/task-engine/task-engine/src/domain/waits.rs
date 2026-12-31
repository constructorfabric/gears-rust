//! Wait groups: what a parked task waits for, and when it goes on.
//!
//! p1 enables the timer kind. The other kinds are refused by name, so a
//! worker never parks a task on a condition nobody will resolve.

use task_engine_sdk::wait::{WaitGroup, WaitSpec};
use task_engine_sdk::{WaitMode, WaitTimeoutAction};
use time::OffsetDateTime;
use toolkit_macros::domain_model;

use crate::domain::error::DomainError;

/// The longest name of a wait condition, in characters: the size of its
/// column.
pub const KEY_MAX_CHARS: usize = 128;

/// A checked wait group, as the store parks a task on it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Park {
    /// How the conditions combine.
    pub mode: WaitMode,
    /// The resume times of the timer conditions, in the order given.
    pub resume_at: Vec<OffsetDateTime>,
    /// The name the worker gave each of these conditions, in the same
    /// order; `None` for a condition without a name.
    pub keys: Vec<Option<String>>,
    /// When the group times out, and what the task does then.
    pub timeout: Option<(OffsetDateTime, WaitTimeoutAction)>,
}

impl Park {
    /// Checks a wait group of a worker.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for an empty group, too many conditions, an
    /// unknown mode or timeout action, a name that is empty or too long,
    /// or a kind of a later phase
    /// (`FEATURE_NOT_AVAILABLE`, naming the kind).
    pub fn check(group: &WaitGroup, max_conditions: usize) -> Result<Self, DomainError> {
        if group.conditions.is_empty() {
            return Err(DomainError::invalid(
                "conditions",
                "must have at least one condition",
            ));
        }
        if group.conditions.len() > max_conditions {
            return Err(DomainError::invalid(
                "conditions",
                format!("must have at most {max_conditions} conditions"),
            ));
        }
        if let Some(kind) = group.later_phase_kinds().first() {
            return Err(DomainError::not_available(
                "conditions",
                &format!("the {} wait condition", kind.as_str()),
            ));
        }
        if group.mode.code().is_none() {
            return Err(DomainError::invalid("mode", "must be all or any"));
        }
        if let Some(timeout) = &group.timeout
            && timeout.action.code().is_none()
        {
            return Err(DomainError::invalid(
                "timeout.action",
                "must be fail or resume",
            ));
        }
        for key in group.conditions.iter().filter_map(|c| c.key.as_deref()) {
            let length = key.chars().count();
            if length == 0 || length > KEY_MAX_CHARS {
                return Err(DomainError::invalid(
                    "conditions.key",
                    format!("must be 1 to {KEY_MAX_CHARS} characters"),
                ));
            }
            // A control character (the NUL above all) is text that not
            // every database stores.
            if key.chars().any(char::is_control) {
                return Err(DomainError::invalid(
                    "conditions.key",
                    "must not contain control characters",
                ));
            }
        }
        let timers = || {
            group
                .conditions
                .iter()
                .filter_map(|condition| match &condition.spec {
                    WaitSpec::Timer { resume_at } => Some((*resume_at, condition.key.clone())),
                    _ => None,
                })
        };
        Ok(Self {
            mode: group.mode,
            resume_at: timers().map(|(resume_at, _)| resume_at).collect(),
            keys: timers().map(|(_, key)| key).collect(),
            timeout: group.timeout.map(|timeout| (timeout.at, timeout.action)),
        })
    }

    /// When the engine has to look at the group first.
    #[must_use]
    pub fn first_due(&self) -> Option<OffsetDateTime> {
        next_due(&self.resume_at, self.timeout.map(|(at, _)| at))
    }
}

/// The earliest of the pending resume times and the timeout.
#[must_use]
pub fn next_due(
    pending: &[OffsetDateTime],
    timeout_at: Option<OffsetDateTime>,
) -> Option<OffsetDateTime> {
    pending.iter().copied().chain(timeout_at).min()
}

/// Where a wait group stands.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The group is met: the task goes on.
    Met,
    /// The group was not met in time.
    TimedOut(WaitTimeoutAction),
    /// The task keeps waiting.
    Pending,
}

/// What the engine knows about a wait group when it looks at it.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupFacts {
    /// How the conditions combine.
    pub mode: WaitMode,
    /// Conditions that are met.
    pub satisfied: usize,
    /// Conditions that are still open.
    pub pending: usize,
    /// The timeout of the group.
    pub timeout: Option<(OffsetDateTime, WaitTimeoutAction)>,
}

/// Decides a wait group as of `now`. A group that is met at the moment its
/// timeout passes counts as met.
#[must_use]
pub fn verdict(facts: &GroupFacts, now: OffsetDateTime) -> Verdict {
    let met = match facts.mode {
        WaitMode::Any => facts.satisfied > 0,
        // `all`, and a mode this version does not know: wait for everything.
        _ => facts.pending == 0,
    };
    if met || facts.pending == 0 {
        return Verdict::Met;
    }
    match facts.timeout {
        Some((at, action)) if at <= now => Verdict::TimedOut(action),
        _ => Verdict::Pending,
    }
}

#[cfg(test)]
#[path = "waits_tests.rs"]
mod waits_tests;
