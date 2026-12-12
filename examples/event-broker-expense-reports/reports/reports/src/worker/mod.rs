//! The worker role's parts.

mod attempts;
mod group;
mod handler;
mod identity;
mod readiness;
mod replica;
mod reports;
mod start;
mod supervisor;
mod watch;

pub use attempts::{StartAttempts, StartState};
pub use identity::{
    SignInFailure, WorkerIdentity, WorkerIdentityError, WorkerSignIn, WorkerSignInSetupError,
};
pub use readiness::{TenantReadiness, WorkerReadiness};
pub use replica::{ReplicaId, ReplicaIdError};
pub use start::{RunningWorker, WorkerStart, WorkerWiringError};
pub use watch::TenantWatch;

/// The `reports` entity, which the api role's reads query.
pub(crate) use reports::report_row;

/// The test binary's log capture, for the crate's other test modules.
#[cfg(test)]
pub(crate) use readiness::readiness_tests::logged;
