//! The JSON report a loadgen process writes once, at exit.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;
use uuid::Uuid;

use crate::consumer::Ended;
use crate::error::LoadgenError;
use crate::tally::{IntervalSet, TallyReport};

/// One process's report: its producers and its consumer groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub run_id: Uuid,
    pub phase: u32,
    pub replica: u32,
    pub replicas: u32,
    pub producers: Vec<ProducerReport>,
    pub consumers: Vec<ConsumerReport>,
}

/// What one producer sent and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProducerReport {
    pub label: String,
    pub topic: String,
    pub keys: Vec<Uuid>,
    pub requests: u64,
    pub sent_events: u64,
    pub acked: IntervalSet,
    pub unknown: IntervalSet,
    /// Failed requests by error label: the client error's variant name, or
    /// `timeout`.
    pub errors: BTreeMap<String, u64>,
    pub late_sends: u64,
    pub max_lag_ns: u64,
    pub first_send_unix_ns: Option<u64>,
    pub last_ack_unix_ns: Option<u64>,
}

/// What one consumer group received and how it stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConsumerReport {
    pub group: u32,
    /// `None` when creating the group failed.
    pub group_id: Option<String>,
    /// `None` when the JOIN did not happen or failed.
    pub subscription_id: Option<String>,
    pub assigned: Vec<(String, u32)>,
    #[serde(flatten)]
    pub tally: TallyReport,
    pub drained: bool,
    pub ended: Ended,
    pub leave_error: Option<String>,
}

/// Writes `report` to `path` as pretty JSON.
///
/// # Errors
///
/// [`LoadgenError::WriteReport`] when the report cannot be encoded or the file
/// cannot be written.
pub fn write_report(path: &Path, report: &Report) -> Result<(), LoadgenError> {
    let failed = |detail: String| LoadgenError::WriteReport {
        path: path.display().to_string(),
        detail,
    };
    let bytes = serde_json::to_vec_pretty(report).map_err(|err| failed(err.to_string()))?;
    std::fs::write(path, bytes).map_err(|err| failed(err.to_string()))
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
