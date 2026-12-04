//! How a `consume` run's end maps to its exit code and stderr line.

use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::CanonicalError;

use super::run::ConsumeEnd;
use crate::exit::{BrokerFailure, Category, ExitCode};

/// What a run-end cause's reading needs about the run: whether the token is
/// past its `expires_at`, and whether the credential renews by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CauseContext {
    /// The identity's token claims named an `expires_at` that is already
    /// past. A token read from the settings (an opaque bearer) never reads
    /// as expired.
    pub token_expired: bool,
    /// The credential renews by itself, so a cause that reads as a transport
    /// failure can be the renewal's failure, not only the broker's.
    pub client_credentials: bool,
}

/// The line an exhausted run whose token the broker refused leaves.
const REFUSED_TOKEN: &str = "the broker refused the token (revoked?)";

/// The line an exhausted run whose token is past its `expires_at` leaves: a
/// password sign-in cannot renew a running consume until the token provider
/// reaches the consumer (#6171).
const EXPIRED_TOKEN: &str = "the access token expired during consume; password sign-in cannot \
                             renew a running consume until #6171; use a client-credentials \
                             context or a longer token lifetime";

/// The line a transport failure leaves: nothing answered the broker.
const UNREACHABLE: &str = "the broker could not be reached";

/// What a client-credentials run adds to [`UNREACHABLE`]: its own renewal
/// can be the failure, and `auth login` tells which one it was.
const IDP_UNREACHABLE: &str =
    " or the identity provider stopped issuing tokens; `eventctl auth login` tells which";

impl ConsumeEnd {
    /// The exit code this end leaves the run with.
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        self.reading().0
    }

    /// The stderr line this end leaves, without the `eventctl: ` prefix that
    /// [`crate::exit::StderrLine`] writes; `None` when the end leaves none.
    #[must_use]
    pub fn line(&self) -> Option<String> {
        self.reading().1
    }

    /// The exit code and stderr line of the end, in one table so the two
    /// cannot drift apart.
    fn reading(&self) -> (ExitCode, Option<String>) {
        match self {
            Self::Signal(signal) => (ExitCode::signal(*signal), None),
            Self::Idle {
                printed,
                requested: Some(requested),
            } => (
                ExitCode::IDLE_BEFORE_COUNT,
                Some(format!(
                    "--idle-timeout reached after {printed} of {requested} events"
                )),
            ),
            Self::Idle {
                requested: None, ..
            } => (ExitCode::SUCCESS, None),
            Self::Count | Self::OutputClosed(std::io::ErrorKind::BrokenPipe) => {
                (ExitCode::SUCCESS, None)
            }
            // A closed stdout that failed another way leaves the same line
            // any command's stdout failure leaves.
            Self::OutputClosed(kind) => (
                ExitCode::FAILURE,
                Some(format!("cannot write the output: {kind}")),
            ),
            // A run the SDK ended without a cancel and without a failure
            // (cannot happen) and a panicked task are a failure.
            Self::RunEnded {
                result: Ok(Ok(())) | Err(_),
                ..
            } => (ExitCode::FAILURE, None),
            Self::RunEnded {
                result: Ok(Err(error)),
                cause,
            } => cause_reading(error, *cause),
            Self::PrepareFailed(error) => (error.exit_code(), None),
        }
    }
}

/// The exit code and stderr line a run the SDK ended with `error` leaves.
/// An exhausted run reads its cause (`last_error`): a refused token and an
/// unreachable broker say what happened instead of their category, every
/// other cause reads its own category, and an exhaustion with no cause reads
/// as an unavailable broker. A bare refusal (a first JOIN, a `start()`
/// error) reads itself by category.
pub(super) fn cause_reading(
    error: &EventBrokerError,
    cause: CauseContext,
) -> (ExitCode, Option<String>) {
    let by_category = |error: &EventBrokerError| {
        (
            broker_exit(error),
            Some(BrokerFailure::from(error.clone()).to_string()),
        )
    };
    match error {
        EventBrokerError::SubscriptionRecoveryExhausted { last_error, .. } => {
            match last_error.as_deref() {
                Some(EventBrokerError::Transport(_)) => {
                    (ExitCode::UNAVAILABLE, Some(transport_line(cause)))
                }
                Some(EventBrokerError::Other {
                    canonical: CanonicalError::Unauthenticated { .. },
                }) => (ExitCode::UNAUTHENTICATED, Some(token_line(cause))),
                Some(cause_error) => by_category(cause_error),
                None => by_category(error),
            }
        }
        EventBrokerError::Transport(_) => (ExitCode::UNAVAILABLE, Some(transport_line(cause))),
        _ => by_category(error),
    }
}

/// The line an exhausted run whose token was refused leaves: the renewal
/// limit when the token is past its `expires_at`, the refusal otherwise.
fn token_line(cause: CauseContext) -> String {
    if cause.token_expired {
        EXPIRED_TOKEN.to_owned()
    } else {
        REFUSED_TOKEN.to_owned()
    }
}

/// The line a transport failure leaves: the broker, plus the identity
/// provider for a credential that renews by itself.
fn transport_line(cause: CauseContext) -> String {
    if cause.client_credentials {
        format!("{UNREACHABLE}{IDP_UNREACHABLE}")
    } else {
        UNREACHABLE.to_owned()
    }
}

/// The exit code the failure's canonical category ends a run with: every
/// cause of a run-end failure reads its own category, whatever its detail.
fn broker_exit(error: &EventBrokerError) -> ExitCode {
    let canonical = CanonicalError::from(error.clone());
    Category::from(&canonical).exit_code()
}

#[cfg(test)]
#[path = "run_end_tests.rs"]
mod tests;
