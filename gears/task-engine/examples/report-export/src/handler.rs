//! The work of the example task type.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use task_engine_sdk::gts::ENTRY_NOTE;
use task_engine_sdk::worker::{Outcome, Run, TaskHandler};
use task_engine_sdk::{
    Fault, NewEntry, Progress, ReleaseRequest, TaskError, TaskResult, TaskResultCode,
};

/// The steps of one export.
const STEPS: u8 = 5;
/// What one step adds to the progress, in percent.
const PERCENT_PER_STEP: u8 = 20;

/// Exports a report.
///
/// The export is made up: it "reads" the rows in steps and returns a
/// checksum. What matters is how it talks to the engine:
///
/// - it reports progress after each step;
/// - it stops when a cancel is asked for, and says so in its result;
/// - it gives the task back when the worker shuts down;
/// - it fails with an error that tells the engine whether to try again.
#[derive(Debug)]
pub struct ExportReport {
    step_delay: Duration,
}

impl ExportReport {
    /// A handler that pauses `step_delay` after each step.
    #[must_use]
    pub const fn new(step_delay: Duration) -> Self {
        Self { step_delay }
    }
}

fn error(code: &str, message: &str, retryable: bool) -> TaskError {
    TaskError {
        domain: "cf.examples.reports".to_owned(),
        code: code.to_owned(),
        message: message.to_owned(),
        retryable,
        fault: Fault::Task,
        details: None,
    }
}

/// A checksum that is the same on every attempt: a repeated attempt gives
/// the same result.
fn checksum(report_id: &str, rows: u64) -> u64 {
    report_id.bytes().fold(rows, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(u64::from(byte))
    })
}

#[async_trait]
impl TaskHandler for ExportReport {
    async fn run(&self, run: &Run) -> Result<Outcome, TaskError> {
        let input = run.task.input.clone().unwrap_or_default();
        let report_id = input["report_id"].as_str().unwrap_or_default().to_owned();
        let rows = input["rows"].as_u64().unwrap_or(100);

        // The engine checked the input against the schema of the type. A
        // rule the schema cannot say is checked here; the task then fails
        // for good, because another attempt would fail the same way.
        if report_id.starts_with("missing-") {
            return Err(error("REPORT_NOT_FOUND", "there is no such report", false));
        }
        // An error that may pass: the engine tries again by the retry rule
        // of the type. Here the first attempt fails and the next one works.
        if report_id.starts_with("flaky-") && run.lease().attempt == 1 {
            return Err(error("SOURCE_BUSY", "the source is busy", true));
        }

        // A report named `slow-...` takes ten times as long: time enough to
        // cancel it by hand.
        let step_delay = if report_id.starts_with("slow-") {
            self.step_delay * 10
        } else {
            self.step_delay
        };
        for step in 1..=STEPS {
            tokio::select! {
                () = tokio::time::sleep(step_delay) => {}
                // Someone asked to cancel the task: stop and say so.
                () = run.cancel_requested().cancelled() => {
                    return Ok(Outcome::Done(TaskResult {
                        code: TaskResultCode::Cancelled,
                        output: None,
                        error: None,
                        warnings: Vec::new(),
                    }));
                }
                // The worker shuts down: another worker takes the task.
                () = run.stopping().cancelled() => {
                    return Ok(Outcome::Release(ReleaseRequest {
                        delay: None,
                        reason: Some("the worker shuts down".to_owned()),
                    }));
                }
            }
            let progress = Progress {
                percent: step * PERCENT_PER_STEP,
                stage: Some(format!("step {step} of {STEPS}")),
                completed: rows
                    .saturating_mul(u64::from(step))
                    .checked_div(u64::from(STEPS)),
                total: Some(rows),
                ..Progress::default()
            };
            // Progress is a hint. When it cannot be written, the work goes
            // on; a lost lease stops the handler through `run.lost()`.
            if let Err(problem) = run.progress(progress).await {
                tracing::debug!(%problem, "progress was not reported");
            }
        }

        let note = NewEntry {
            entry_type: ENTRY_NOTE.to_owned(),
            data: json!({"text": format!("exported {rows} rows of {report_id}")}),
        };
        if let Err(problem) = run.entry(note).await {
            tracing::debug!(%problem, "the note was not written");
        }
        Ok(Outcome::Done(TaskResult {
            code: TaskResultCode::Success,
            output: Some(json!({
                "report_id": report_id,
                "rows": rows,
                "checksum": checksum(&report_id, rows),
            })),
            error: None,
            warnings: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::checksum;
    use crate::gts::{EXPORT_REPORT, export_report_schema};

    #[test]
    fn a_repeated_attempt_gives_the_same_checksum() {
        assert_eq!(checksum("q3-sales", 1200), checksum("q3-sales", 1200));
        assert_ne!(checksum("q3-sales", 1200), checksum("q4-sales", 1200));
    }

    #[test]
    fn the_task_type_is_derived_from_the_base_task_type() {
        let schema = export_report_schema();
        assert_eq!(schema["$id"], format!("gts://{EXPORT_REPORT}"));
        assert_eq!(
            schema["allOf"][0]["$ref"],
            "gts://gts.cf.core.tasks.task.v1~"
        );
        assert!(types_registry_sdk::GtsId::try_new(EXPORT_REPORT).is_ok());
    }
}
