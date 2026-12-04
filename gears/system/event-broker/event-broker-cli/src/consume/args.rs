//! The flags of one `consume` run, and the refusals decided from them alone.

use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::Args;
use event_broker_sdk::OwnershipFilter;
use uuid::Uuid;

use crate::consume::positions::{PositionError, StartPosition, parse_duration, parse_position};

/// The flags of one `consume` run. At least one of `--type` and `--topic`
/// names what the run reads; both are repeatable and may be combined.
#[derive(Debug, Args)]
#[group(id = "consume_selection", required = true, multiple = true)]
pub struct ConsumeArgs {
    /// The event type to read: each distinct type's topic is resolved with
    /// one filtered read. Repeatable; may be combined with `--topic`.
    #[arg(long = "type", value_name = "TYPE-ID")]
    pub event_type: Vec<String>,
    /// The topic to read, as given: no type read, so a JOIN refusal
    /// surfaces as the broker's own answer. Repeatable.
    #[arg(long, value_name = "TOPIC-ID")]
    pub topic: Vec<String>,
    /// Where the run starts reading: `start`, `end` (default), `@RFC3339`,
    /// `@-DURATION`, or `P:N`, the last offset already processed on
    /// partition `P` of the one topic the run reads. Repeatable; only
    /// `P:N` may repeat.
    #[arg(long, value_name = "POSITION")]
    pub from: Vec<String>,
    /// Stop after `N` printed events.
    #[arg(short = 'n', long, value_name = "N")]
    pub count: Option<u64>,
    /// End the run after `D` without a printed event; at least 1s.
    #[arg(long, value_name = "DURATION")]
    pub idle_timeout: Option<String>,
    /// Whose events the run reads: `user` only the caller's own, `tenant`
    /// every event of the caller's tenant. Default `tenant`.
    #[arg(long, value_enum)]
    pub scope: Option<ConsumeScope>,
    /// The tenant the run reads; else the identity's tenant.
    #[arg(long, value_name = "UUID")]
    pub tenant: Option<Uuid>,
}

/// Why the flags of one `consume` run were refused. Names the flag and the
/// rule, never a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConsumeArgsError {
    /// `--count` names nothing to print.
    #[error("--count must be at least 1: 0 prints nothing by definition")]
    CountZero,
    /// A second `--from` position that is not `P:N`.
    #[error("--from takes at most one position that is not P:N")]
    SecondPosition,
    /// Two `P:N` positions name one partition.
    #[error("--from names one partition more than once")]
    DuplicatePartition,
    /// A `P:N` position with more than one `--type` or `--topic` in the run.
    #[error("--from P:N needs exactly one topic in the run")]
    ExactNeedsOneTopic,
    /// A `--from` value named none of the accepted forms.
    #[error(transparent)]
    Position(#[from] PositionError),
    /// A `--idle-timeout` value that is malformed or below 1 s.
    #[error(transparent)]
    IdleTimeout(#[from] IdleTimeoutError),
}

/// Whose events the run reads, as the `--scope` flag names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ConsumeScope {
    /// Only the caller's own events.
    User,
    /// Every event of the caller's tenant, owned or not.
    Tenant,
}

impl ConsumeScope {
    /// The ownership filter the subscription interest carries for this
    /// scope.
    #[must_use]
    pub const fn ownership_filter(self) -> OwnershipFilter {
        match self {
            Self::User => OwnershipFilter::OnlyMine,
            Self::Tenant => OwnershipFilter::EntireTenant,
        }
    }
}

impl ConsumeArgs {
    /// Refuses the flag values that are wrong on their own, before anything
    /// is sent: a `--count` of 0, a second `--from` position that is not
    /// `P:N`, a duplicate partition, and a `P:N` position when more than one
    /// `--type` or `--topic` names a topic.
    ///
    /// # Errors
    ///
    /// [`ConsumeArgsError`] for the first value that breaks one of the rules
    /// above, or that names none of the accepted `--from` forms.
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), ConsumeArgsError> {
        if self.count == Some(0) {
            return Err(ConsumeArgsError::CountZero);
        }
        let mut exact_partitions = Vec::new();
        let mut base_seen = false;
        for value in &self.from {
            match parse_position(value, now)? {
                StartPosition::Exact { partition, .. } => {
                    if exact_partitions.contains(&partition) {
                        return Err(ConsumeArgsError::DuplicatePartition);
                    }
                    exact_partitions.push(partition);
                }
                StartPosition::Earliest | StartPosition::Latest | StartPosition::At(_) => {
                    if base_seen {
                        return Err(ConsumeArgsError::SecondPosition);
                    }
                    base_seen = true;
                }
            }
        }
        if !exact_partitions.is_empty() && self.event_type.len() + self.topic.len() > 1 {
            return Err(ConsumeArgsError::ExactNeedsOneTopic);
        }
        Ok(())
    }

    /// The idle timeout the run ends on, parsed from `--idle-timeout`.
    ///
    /// # Errors
    ///
    /// [`ConsumeArgsError::IdleTimeout`] when the value is malformed or
    /// below 1 s.
    pub fn idle(&self) -> Result<Option<Duration>, ConsumeArgsError> {
        self.idle_timeout
            .as_deref()
            .map(parse_idle_timeout)
            .transpose()
            .map_err(ConsumeArgsError::from)
    }
}

/// Why a `--idle-timeout` value was refused. Names the flag and the rule,
/// never the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdleTimeoutError {
    /// The value is not a duration the parser reads.
    #[error("--idle-timeout takes a duration like 30s or 2m")]
    Malformed,
    /// The value is below the smallest useful idle timeout.
    #[error("--idle-timeout must use at least 1s")]
    BelowOneSecond,
}

/// Parses one `--idle-timeout` value: a duration of at least 1 s.
///
/// # Errors
///
/// [`IdleTimeoutError`] when the value is malformed or below 1 s.
pub fn parse_idle_timeout(text: &str) -> Result<Duration, IdleTimeoutError> {
    let duration = parse_duration(text).map_err(|_| IdleTimeoutError::Malformed)?;
    if duration < chrono::Duration::seconds(1) {
        return Err(IdleTimeoutError::BelowOneSecond);
    }
    duration.to_std().map_err(|_| IdleTimeoutError::Malformed)
}
