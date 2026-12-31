//! Error types for the AM-local lease primitive.

use toolkit_db::{HasRetrySource, RetrySource};

use crate::domain::error::DomainError;

/// Result of an acquire / renew / release call against a lease row.
///
/// `LeaseHeld` is the per-design "another worker already holds this
/// gate" outcome surfaced by the steal path; `LeaseLost` is the
/// "you used to hold it but a peer stole it" outcome surfaced by
/// `renew` and by `with_ack_in_tx`'s fence SELECT.
#[derive(Debug, thiserror::Error)]
pub enum CoordError {
    #[error("lease already held by another worker")]
    LeaseHeld,
    #[error("lease was lost (taken over) before this call could complete")]
    LeaseLost,
    #[error(transparent)]
    Db(#[from] toolkit_db::DbError),
}

impl HasRetrySource for CoordError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self {
            Self::Db(e) => e.retry_source(),
            Self::LeaseHeld | Self::LeaseLost => None,
        }
    }
}

impl From<CoordError> for DomainError {
    /// Lift a coordinator-level lease error into the domain taxonomy.
    ///
    /// * `LeaseHeld` → [`DomainError::IntegrityCheckInProgress`] —
    ///   a contender sees this code when a peer already holds the
    ///   lease; same shape REST/SDK callers receive.
    /// * `LeaseLost` → [`DomainError::IntegrityCheckLeaseLost`] —
    ///   distinct code so dashboards can split mid-flight takeover
    ///   from "peer already running" without overloading either.
    /// * `Db(_)` → routes through the canonical
    ///   [`From<toolkit_db::DbError> for DomainError`] ladder.
    fn from(err: CoordError) -> Self {
        match err {
            CoordError::LeaseHeld => DomainError::IntegrityCheckInProgress,
            CoordError::LeaseLost => DomainError::IntegrityCheckLeaseLost,
            CoordError::Db(db) => DomainError::from(db),
        }
    }
}

/// Outcome envelope for [`crate::infra::lease::LeaseGuard::with_ack_in_tx`].
///
/// Work failures delegate retry classification to the caller's error type.
///
/// `LeaseLost` is **never** retried — re-running under a stolen
/// lease cannot succeed and would commit work against the new
/// holder's slot.
#[derive(Debug, thiserror::Error)]
pub enum AckError<E> {
    #[error("lease was lost before the fenced commit could complete")]
    LeaseLost,
    #[error(transparent)]
    Work(E),
    #[error(transparent)]
    Db(#[from] toolkit_db::DbError),
}

impl<E: HasRetrySource> HasRetrySource for AckError<E> {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self {
            Self::Db(e) => e.retry_source(),
            Self::Work(e) => e.retry_source(),
            Self::LeaseLost => None,
        }
    }
}
