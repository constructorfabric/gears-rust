//! Error types for the distributed-lease primitive.
//!
//! These are deliberately free of any gear's domain taxonomy: a consuming gear
//! maps [`CoordError`] / [`AckError`] onto its own error type at the call site
//! (e.g. `LeaseHeld` → "a run is already in progress"). That is the one place
//! the AM original differs — it carried a `From<CoordError> for DomainError`;
//! a shared crate cannot, so the mapping lives with the consumer.

use toolkit_db::{HasRetrySource, RetrySource};

/// Result of an acquire / renew / release call against a lease row.
///
/// `LeaseHeld` is the "another worker already holds this gate" outcome surfaced
/// by the acquire/steal path; `LeaseLost` is the "you used to hold it but a
/// peer stole it (or your TTL lapsed)" outcome surfaced by `renew` and by
/// [`super::guard::LeaseGuard::with_ack_in_tx`]'s fence UPDATE.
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
            Self::Db(error) => error.retry_source(),
            Self::LeaseHeld | Self::LeaseLost => None,
        }
    }
}

/// Outcome envelope for [`super::guard::LeaseGuard::with_ack_in_tx`].
///
/// Work errors delegate retry classification to [`HasRetrySource`].
///
/// `LeaseLost` is **never** retried — re-running under a stolen lease cannot
/// succeed and would commit work against the new holder's slot.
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
            Self::Db(error) => error.retry_source(),
            Self::Work(error) => error.retry_source(),
            Self::LeaseLost => None,
        }
    }
}
