//! How a `consume` run's end maps to its exit code, its stderr line and the
//! failure `main` reports.

use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::CanonicalError;

use super::run::ConsumeEnd;
use crate::exit::{BrokerFailure, CliError, ExitCode, StdoutWriteError};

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

    /// The failure this end reports, for `main`'s shape decision: a `-o
    /// json` run writes its object, a plain run its `Display` line. `None`
    /// for the ends that report no failure: a signal, the idle and count
    /// outcomes, a run the SDK ended without one, and a prepare failure
    /// (`main` reports that error before this reading).
    #[must_use]
    pub fn error(&self) -> Option<CliError> {
        self.reading().2
    }

    /// The exit code, the stderr line and the failure of the end, in one
    /// table so the three cannot drift apart: the line and the object's
    /// detail are the same sentence.
    fn reading(&self) -> (ExitCode, Option<String>, Option<CliError>) {
        match self {
            Self::Signal(signal) => (ExitCode::signal(*signal), None, None),
            Self::Idle {
                printed,
                requested: Some(requested),
            } => (
                ExitCode::IDLE_BEFORE_COUNT,
                Some(format!(
                    "--idle-timeout reached after {printed} of {requested} events"
                )),
                None,
            ),
            Self::Idle {
                requested: None, ..
            } => (ExitCode::SUCCESS, None, None),
            Self::Count | Self::OutputClosed(std::io::ErrorKind::BrokenPipe) => {
                (ExitCode::SUCCESS, None, None)
            }
            // A closed stdout that failed another way leaves the same line
            // any command's stdout failure leaves.
            Self::OutputClosed(kind) => {
                let failure = CliError::Output(StdoutWriteError::new(std::io::Error::from(*kind)));
                (
                    failure.exit_code(),
                    Some(failure.to_string()),
                    Some(failure),
                )
            }
            // A run the SDK ended without a cancel and without a failure
            // (cannot happen) and a panicked task are a failure.
            Self::RunEnded {
                result: Ok(Ok(())) | Err(_),
                ..
            } => (ExitCode::FAILURE, None, None),
            Self::RunEnded {
                result: Ok(Err(error)),
                cause,
            } => {
                let failure = cause_failure(error, *cause);
                (
                    failure.exit_code(),
                    Some(failure.to_string()),
                    Some(failure),
                )
            }
            Self::PrepareFailed(error) => (error.exit_code(), None, None),
        }
    }
}

/// The failure a run the SDK ended with `error` reports. An exhausted run
/// reads its cause (`last_error`): a refused token and an unreachable broker
/// say what happened instead of their category, every other cause reads its
/// own category, and an exhaustion with no cause reads as an unavailable
/// broker. A bare refusal (a first JOIN, a `start()` error) reads itself by
/// category.
pub(super) fn cause_failure(error: &EventBrokerError, cause: CauseContext) -> CliError {
    let by_category = |error: &EventBrokerError| CliError::from(error.clone());
    match error {
        EventBrokerError::SubscriptionRecoveryExhausted { last_error, .. } => {
            match last_error.as_deref() {
                Some(cause_error @ EventBrokerError::Transport(_)) => CliError::Broker(
                    BrokerFailure::from(cause_error.clone()).with_detail(transport_line(cause)),
                ),
                Some(
                    cause_error @ EventBrokerError::Other {
                        canonical: CanonicalError::Unauthenticated { .. },
                    },
                ) => CliError::Broker(
                    BrokerFailure::from(cause_error.clone()).with_detail(token_line(cause)),
                ),
                Some(cause_error) => by_category(cause_error),
                None => by_category(error),
            }
        }
        EventBrokerError::Transport(_) => {
            CliError::Broker(BrokerFailure::from(error.clone()).with_detail(transport_line(cause)))
        }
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

#[cfg(test)]
#[path = "run_end_tests.rs"]
mod tests;
