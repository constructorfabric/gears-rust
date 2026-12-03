//! The loadgen's one error type, and the process exit codes.

use event_broker_sdk::EventBrokerError;

/// Exit code for a phase file or command line the loadgen refuses before it
/// sends anything.
pub const EXIT_REFUSED: u8 = 2;

/// Exit code for a failure after the phase file was accepted.
pub const EXIT_FAILED: u8 = 1;

/// Exit code for a run that SIGINT or SIGTERM stopped, after it wrote its
/// report: 128 + 2, what a shell reports for Ctrl-C.
pub const EXIT_INTERRUPTED: u8 = 130;

/// Everything the loadgen can fail with.
#[derive(Debug, thiserror::Error)]
pub enum LoadgenError {
    /// The phase file asks for something the thin slice does not run yet.
    #[error("phase {field} {value} is not supported yet (#4356 step 2, loadgen depth)")]
    Unsupported { field: String, value: String },

    /// The phase file's values contradict each other.
    #[error("phase file invalid: {0}")]
    Invalid(String),

    /// The phase file is not valid JSON for a phase.
    #[error("phase file invalid: {0}")]
    PhaseJson(#[from] serde_json::Error),

    /// The phase file could not be read.
    #[error("reading phase file {path}: {source}")]
    ReadPhase {
        path: String,
        source: std::io::Error,
    },

    /// `--replica` names no replica of `--replicas`.
    #[error("--replica {replica} must be below --replicas {replicas}")]
    InvalidReplica { replica: u32, replicas: u32 },

    /// A producer label outside `[A-Za-z0-9-]{1,64}`.
    #[error("producer label '{0}' must match [A-Za-z0-9-]{{1,64}}")]
    InvalidLabel(String),

    /// The report could not be encoded or written.
    #[error("writing report {path}: {detail}")]
    WriteReport { path: String, detail: String },

    /// The broker client could not be built.
    #[error("broker client: {0}")]
    Client(#[from] EventBrokerError),
}

impl LoadgenError {
    /// The process exit code for this error: [`EXIT_REFUSED`] for a refused
    /// phase file or command line, [`EXIT_FAILED`] otherwise.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Unsupported { .. }
            | Self::Invalid(_)
            | Self::PhaseJson(_)
            | Self::ReadPhase { .. }
            | Self::InvalidReplica { .. } => EXIT_REFUSED,
            Self::InvalidLabel(_) | Self::WriteReport { .. } | Self::Client(_) => EXIT_FAILED,
        }
    }
}

/// How a run that got as far as writing its report ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunEnd {
    /// A producer or consumer task panicked, so its report is lost.
    pub task_failed: bool,
    /// SIGINT or SIGTERM stopped the run.
    pub interrupted: bool,
}

impl RunEnd {
    /// The process exit code: [`EXIT_FAILED`] when a task panicked, even in an
    /// interrupted run, since the report misses that task;
    /// [`EXIT_INTERRUPTED`] when a signal stopped the run; 0 otherwise.
    #[must_use]
    pub fn exit_code(self) -> u8 {
        if self.task_failed {
            EXIT_FAILED
        } else if self.interrupted {
            EXIT_INTERRUPTED
        } else {
            0
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
