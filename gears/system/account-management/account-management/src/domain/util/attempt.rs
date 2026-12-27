//! What the background sweeps share: one attempt at one piece of unfinished work, the
//! line about a step that has failed, and the age of the oldest piece.
//!
//! Each sweep has its own loop over its records. The two are alike, but they differ in
//! what ends a pass, and a common loop would need more from its caller than it has
//! lines.

use std::time::Duration;

use time::OffsetDateTime;
use tokio::time::Instant;
use toolkit::plugins::{ContainedFailure, call_contained};

use crate::domain::error::DomainError;

/// Go on with one piece of work, until `until` at the latest.
///
/// It can call plugins and the clients of other gears. A panic there is an internal
/// error of this piece. Otherwise it would end the whole sweep, and the same record
/// would be the first one again in the next pass, on every replica.
///
/// # Errors
///
/// * [`DomainError::ServiceUnavailable`] when the time is over.
/// * [`DomainError::Internal`] when the work has panicked.
/// * Any error of `work`.
pub async fn attempt<T>(
    until: Instant,
    work: impl Future<Output = Result<T, DomainError>>,
) -> Result<T, DomainError> {
    let left = until.saturating_duration_since(Instant::now());
    match call_contained(left, work).await {
        Ok(done) => done,
        Err(ContainedFailure::Elapsed) => Err(DomainError::service_unavailable(
            "the sweep has reached its time limit",
        )),
        Err(ContainedFailure::Panicked) => Err(DomainError::internal(
            "the work has panicked; the text of the panic is in the output of the process",
        )),
    }
}

/// Leave a line about a step of a sweep that concerns no single record. `what` says
/// what could not be done.
pub fn report_step(what: &str, err: &DomainError) {
    let error = err.for_log();
    if err.is_transient() {
        tracing::warn!(
            target: "am.lifecycle",
            %error,
            "{what}; a later pass tries again"
        );
    } else {
        tracing::error!(
            target: "am.lifecycle",
            %error,
            "{what}; a later pass tries again, but it can fail until somebody has repaired the \
             cause"
        );
    }
}

/// For how long the oldest piece of unfinished work has been waiting. Zero when there
/// is none, and when the clock of the database, which has set `began`, is ahead.
#[must_use]
pub fn waiting_since(began: Option<OffsetDateTime>) -> Duration {
    let age = began.map(|began| OffsetDateTime::now_utc() - began);
    age.and_then(|age| age.try_into().ok()).unwrap_or_default()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "attempt_tests.rs"]
mod attempt_tests;
