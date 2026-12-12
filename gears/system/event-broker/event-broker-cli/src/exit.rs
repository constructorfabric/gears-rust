//! How a run ends: its exit code and the error line it writes to stderr.

use serde::Serialize;

use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContextBuildError;

use crate::context::ResolveError;
use crate::produce::event_input::InputError;
use crate::signals::Signal;

/// The process exit code a script branches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitCode(i32);

impl ExitCode {
    /// The command did what it was asked, or stdout's reader stopped reading.
    pub const SUCCESS: Self = Self(0);
    /// `internal`, `unknown`, `data_loss`, `cancelled`, or a local failure
    /// (an output that cannot be written, or a `produce` pipe read that
    /// failed).
    pub const FAILURE: Self = Self(1);
    /// Bad flags or a missing or invalid local setting.
    pub const USAGE: Self = Self(2);
    /// `unauthenticated`, or no credential to send.
    pub const UNAUTHENTICATED: Self = Self(3);
    /// `permission_denied`.
    pub const PERMISSION_DENIED: Self = Self(4);
    /// `not_found`.
    pub const NOT_FOUND: Self = Self(5);
    /// `already_exists`, `aborted`, `failed_precondition`.
    pub const CONFLICT: Self = Self(6);
    /// `invalid_argument`, `out_of_range`.
    pub const INVALID: Self = Self(7);
    /// `service_unavailable`, `deadline_exceeded`, `resource_exhausted`, or
    /// no answer from the broker at all.
    pub const UNAVAILABLE: Self = Self(8);
    /// `unimplemented`.
    pub const UNIMPLEMENTED: Self = Self(9);
    /// A `consume --count` run whose idle timeout reached before the count.
    pub const IDLE_BEFORE_COUNT: Self = Self(10);

    /// Ended by `signal`: 128 plus its number (130 SIGINT, 143 SIGTERM, 129
    /// SIGHUP).
    #[must_use]
    pub const fn signal(signal: Signal) -> Self {
        Self(128 + signal.number())
    }

    /// The numeric code passed to `std::process::exit`.
    #[must_use]
    pub const fn code(self) -> i32 {
        self.0
    }
}

/// One line for stderr: `eventctl: <text>`, or `eventctl debug: <text>` for
/// a `--debug` line.
pub struct StderrLine<'a> {
    prefix: &'static str,
    text: &'a dyn std::fmt::Display,
}

impl<'a> StderrLine<'a> {
    /// The line that says `text`.
    #[must_use]
    pub const fn new(text: &'a dyn std::fmt::Display) -> Self {
        Self {
            prefix: "eventctl: ",
            text,
        }
    }

    /// The line that says `text`, prefixed `eventctl debug: `: the one line a
    /// `--debug` call writes.
    #[must_use]
    pub const fn debug(text: &'a dyn std::fmt::Display) -> Self {
        Self {
            prefix: "eventctl debug: ",
            text,
        }
    }

    /// The line that says `text` with no prefix at all: the shape a `-o json`
    /// run's failure takes, where the `eventctl: ` prefix has no place.
    #[must_use]
    pub const fn bare(text: &'a dyn std::fmt::Display) -> Self {
        Self { prefix: "", text }
    }

    /// Writes the line to stderr. A failed write is dropped: the exit code is
    /// the one channel left, and it stays the run's own.
    pub fn write(&self) {
        use std::io::Write;
        writeln!(std::io::stderr().lock(), "{}{}", self.prefix, self.text).ok();
    }
}

impl std::fmt::Debug for StderrLine<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StderrLine")
            .field(&format_args!("{}", self.text))
            .finish()
    }
}

/// The canonical category of a broker error: its name and its exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Category {
    name: &'static str,
    exit: ExitCode,
}

impl Category {
    /// The category's name, as the canonical error vocabulary spells it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The exit code a run that failed with this category ends with.
    #[must_use]
    pub const fn exit_code(&self) -> ExitCode {
        self.exit
    }

    const fn new(name: &'static str, exit: ExitCode) -> Self {
        Self { name, exit }
    }
}

impl From<&CanonicalError> for Category {
    fn from(error: &CanonicalError) -> Self {
        match error {
            CanonicalError::Cancelled { .. } => Self::new("cancelled", ExitCode::FAILURE),
            CanonicalError::InvalidArgument { .. } => {
                Self::new("invalid_argument", ExitCode::INVALID)
            }
            CanonicalError::DeadlineExceeded { .. } => {
                Self::new("deadline_exceeded", ExitCode::UNAVAILABLE)
            }
            CanonicalError::NotFound { .. } => Self::new("not_found", ExitCode::NOT_FOUND),
            CanonicalError::AlreadyExists { .. } => Self::new("already_exists", ExitCode::CONFLICT),
            CanonicalError::PermissionDenied { .. } => {
                Self::new("permission_denied", ExitCode::PERMISSION_DENIED)
            }
            CanonicalError::ResourceExhausted { .. } => {
                Self::new("resource_exhausted", ExitCode::UNAVAILABLE)
            }
            CanonicalError::FailedPrecondition { .. } => {
                Self::new("failed_precondition", ExitCode::CONFLICT)
            }
            CanonicalError::Aborted { .. } => Self::new("aborted", ExitCode::CONFLICT),
            CanonicalError::OutOfRange { .. } => Self::new("out_of_range", ExitCode::INVALID),
            CanonicalError::Unimplemented { .. } => {
                Self::new("unimplemented", ExitCode::UNIMPLEMENTED)
            }
            CanonicalError::Internal { .. } => Self::new("internal", ExitCode::FAILURE),
            CanonicalError::ServiceUnavailable { .. } => {
                Self::new("service_unavailable", ExitCode::UNAVAILABLE)
            }
            CanonicalError::DataLoss { .. } => Self::new("data_loss", ExitCode::FAILURE),
            CanonicalError::Unauthenticated { .. } => {
                Self::new("unauthenticated", ExitCode::UNAUTHENTICATED)
            }
            // `Unknown`, and any category a later canonical-errors release adds
            // (the enum is non-exhaustive).
            _ => Self::new("unknown", ExitCode::FAILURE),
        }
    }
}

/// A broker call that failed, with the line and exit code it ends the run
/// with.
#[derive(Debug, thiserror::Error)]
#[error("{line}")]
pub struct BrokerFailure {
    line: String,
    exit: ExitCode,
    category: Category,
    status: Option<u16>,
    canonical: Box<CanonicalError>,
    /// The sentence the CLI authored for the failure, when the canonical
    /// detail does not say what happened (a refused token, an unreachable
    /// broker). It is the plain line and the object's detail both, and names
    /// no value the broker sent.
    authored: Option<String>,
    #[source]
    source: Box<EventBrokerError>,
}

impl BrokerFailure {
    /// The exit code from the failure's canonical category.
    #[must_use]
    pub const fn exit_code(&self) -> ExitCode {
        self.exit
    }

    /// The outcome a `--debug` line names: the category's name, with the wire
    /// status when the failure carried one. A transport failure carries none,
    /// so it names the exit-code family: `unavailable`.
    #[must_use]
    pub fn outcome(&self) -> String {
        match self.status {
            Some(status) => format!("{} {status}", self.category.name()),
            None => "unavailable".to_owned(),
        }
    }

    /// The failure's message: the authored sentence when there is one, else a
    /// transport failure's own text (the canonical form drops it), else the
    /// canonical form's detail.
    fn detail(&self) -> &str {
        if let Some(authored) = &self.authored {
            return authored;
        }
        match self.source.as_ref() {
            EventBrokerError::Transport(text) => text,
            _ => self.canonical.detail(),
        }
    }

    /// The broker error the failure was built from, for a caller that
    /// decides on its kind.
    #[must_use]
    pub fn error(&self) -> &EventBrokerError {
        &self.source
    }

    /// The failure whose sentence the CLI wrote itself: `message` replaces
    /// both the plain line and the object's detail, while the category, the
    /// status, the exit code and the resource stay the canonical error's.
    /// A run-cause reading whose sentence says what happened (a refused
    /// token, an unreachable broker) builds it; the sentence names no value
    /// the broker sent, so the no-leak rule holds for both shapes.
    #[must_use]
    pub fn with_detail(mut self, message: impl Into<String>) -> Self {
        let message = message.into();
        self.authored = Some(message.clone());
        self.line = message;
        self
    }
}

impl From<EventBrokerError> for BrokerFailure {
    fn from(source: EventBrokerError) -> Self {
        let canonical = Box::new(CanonicalError::from(source.clone()));
        let category = Category::from(canonical.as_ref());
        // A transport failure means nothing answered, so there is no status;
        // its own text says what failed, which the canonical form drops.
        let status = match &source {
            EventBrokerError::Transport(_) => None,
            _ => Some(canonical.status_code()),
        };
        let failure = Self {
            line: String::new(),
            exit: category.exit_code(),
            category,
            status,
            canonical,
            authored: None,
            source: Box::new(source),
        };
        let detail = failure.detail();
        let line = match failure.status {
            Some(status) => format!("{} ({status}): {detail}", failure.category.name()),
            None => format!("{}: {detail}", failure.category.name()),
        };
        Self { line, ..failure }
    }
}

/// A failed write or flush of stdout.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct StdoutWriteError(std::io::Error);

impl StdoutWriteError {
    /// The failure `error` of a stdout write or flush.
    #[must_use]
    pub const fn new(error: std::io::Error) -> Self {
        Self(error)
    }

    /// Whether stdout's reader went away (a `| head` that stopped reading):
    /// the write failed with `ErrorKind::BrokenPipe`.
    #[must_use]
    pub fn is_closed_reader(&self) -> bool {
        self.0.kind() == std::io::ErrorKind::BrokenPipe
    }
}

/// Why a run failed. `Display` is the plain stderr line without the
/// `eventctl: ` prefix, and [`Self::error_object`] is the one line a `-o
/// json` run fails with; no variant quotes a credential or an identity value.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    #[error(transparent)]
    Broker(#[from] BrokerFailure),
    /// `topic describe`'s id named no topic the broker lists for the caller:
    /// the topic is not loaded, or the caller may not read it. The id is a
    /// GTS id, so the line names nothing but what the caller typed.
    #[error("not_found: no topic {0}")]
    NotFound(String),
    /// A local refusal of an event body or a `produce` flag: the member and
    /// the rule, never a value from the body.
    #[error(transparent)]
    Input(#[from] InputError),
    /// A `type validate` run whose rows reported a failing event. The rows on
    /// stdout name every failure; this line is only what the exit means.
    #[error("the validation reported a failing event")]
    ValidateMismatch,
    /// A `produce` flag was refused on its own: no `--data`, or an event body
    /// file that cannot be read or is over the cap.
    #[error("{0}")]
    Usage(String),
    /// A `consume` flag value was refused on its own: the flag and the rule
    /// are named, never the value.
    #[error(transparent)]
    ConsumeArgs(#[from] crate::consume::ConsumeArgsError),
    /// `consume --type` named no event type the broker lists for the caller:
    /// the type is not registered, is not loaded yet, or the caller may not
    /// read it, so no topic for the JOIN is known.
    #[error(
        "not registered, not loaded yet (up to 60 s), or not visible to you; \
         use --topic to see the broker's answer to a JOIN"
    )]
    TypeUnresolved,
    #[error("cannot build the security context: {0}")]
    SecurityContext(#[from] SecurityContextBuildError),
    #[error("cannot render the output: {0}")]
    Render(#[from] serde_json::Error),
    /// Writing or flushing stdout failed.
    #[error("cannot write the output: {0}")]
    Output(#[from] StdoutWriteError),
    /// A `produce` pipe read that failed without a refusal to name: stdin
    /// could not be read, or the reader task ended without an answer. The
    /// text says what failed, never a value from the stream.
    #[error("{0}")]
    Reader(String),
}

impl From<EventBrokerError> for CliError {
    fn from(error: EventBrokerError) -> Self {
        Self::Broker(BrokerFailure::from(error))
    }
}

impl CliError {
    /// Whether stdout's reader went away before the output was written
    /// ([`StdoutWriteError::is_closed_reader`]). The run then ends with exit 0
    /// and no stderr line.
    #[must_use]
    pub fn is_closed_stdout(&self) -> bool {
        matches!(self, Self::Output(error) if error.is_closed_reader())
    }

    /// The exit code this failure ends the run with.
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        if self.is_closed_stdout() {
            return ExitCode::SUCCESS;
        }
        match self {
            Self::Resolve(error) => error.exit_code(),
            Self::Broker(failure) => failure.exit_code(),
            Self::NotFound(_) | Self::TypeUnresolved => ExitCode::NOT_FOUND,
            Self::Input(_) | Self::ValidateMismatch => ExitCode::INVALID,
            Self::Usage(_) | Self::ConsumeArgs(_) => ExitCode::USAGE,
            Self::SecurityContext(_) | Self::Render(_) | Self::Output(_) | Self::Reader(_) => {
                ExitCode::FAILURE
            }
        }
    }

    /// The run's error as one JSON line, the object a `-o json` run fails
    /// with: the category, the wire status when the failure carried one, the
    /// detail the plain line carries, and the resource the broker named. A
    /// local error names a category from the CLI's own vocabulary, by the
    /// exit code it ends the run with.
    ///
    /// `code` is always null: the wire problem's `error_code` exists only on
    /// the `Problem` layer, and neither `CanonicalError` nor
    /// `EventBrokerError` retains it, so nothing the CLI holds can fill the
    /// field.
    #[must_use]
    pub fn error_object(&self) -> String {
        let error = match self {
            Self::Broker(failure) => ErrorObject {
                category: failure.category.name().to_owned(),
                status: failure.status,
                code: None,
                detail: failure.detail().to_owned(),
                resource_type: failure.canonical.resource_type().map(str::to_owned),
                resource_name: failure.canonical.resource_name().map(str::to_owned),
            },
            Self::NotFound(id) => ErrorObject {
                category: "not_found".to_owned(),
                status: None,
                code: None,
                detail: format!("no topic {id}"),
                resource_type: None,
                resource_name: None,
            },
            Self::Resolve(resolve) => ErrorObject {
                category: local_category(resolve.exit_code()).to_owned(),
                status: None,
                code: None,
                detail: resolve.to_string(),
                resource_type: None,
                resource_name: None,
            },
            Self::Input(_)
            | Self::Usage(_)
            | Self::ConsumeArgs(_)
            | Self::TypeUnresolved
            | Self::ValidateMismatch => ErrorObject {
                category: local_category(self.exit_code()).to_owned(),
                status: None,
                code: None,
                detail: self.to_string(),
                resource_type: None,
                resource_name: None,
            },
            Self::SecurityContext(_) | Self::Render(_) | Self::Output(_) | Self::Reader(_) => {
                ErrorObject {
                    category: local_category(ExitCode::FAILURE).to_owned(),
                    status: None,
                    code: None,
                    detail: self.to_string(),
                    resource_type: None,
                    resource_name: None,
                }
            }
        };
        // Serialization of this struct cannot fail; the plain line is the
        // fallback if a serde_json change ever makes it.
        serde_json::to_string(&ErrorLine { error }).unwrap_or_else(|_| self.to_string())
    }
}

/// The category name of a local failure, by the exit code it ends the run
/// with: `usage` (2), `unauthenticated` (3), `not_found` (5),
/// `invalid_argument` (7), `internal` (1).
const fn local_category(exit: ExitCode) -> &'static str {
    match exit {
        ExitCode::USAGE => "usage",
        ExitCode::UNAUTHENTICATED => "unauthenticated",
        ExitCode::NOT_FOUND => "not_found",
        ExitCode::INVALID => "invalid_argument",
        _ => "internal",
    }
}

/// The fields of the failure object, in wire order.
#[derive(Debug, Serialize)]
struct ErrorObject {
    category: String,
    status: Option<u16>,
    code: Option<&'static str>,
    detail: String,
    resource_type: Option<String>,
    resource_name: Option<String>,
}

/// The one stderr line: `{"error":{...}}`.
#[derive(Debug, Serialize)]
struct ErrorLine {
    error: ErrorObject,
}

#[cfg(test)]
#[path = "exit_tests.rs"]
mod tests;
