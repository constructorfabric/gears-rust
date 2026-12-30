//! The task type of the example.

use serde_json::{Value, json};
use task_engine_sdk::gts::TASK_TYPE;
use toolkit_gts::gts_id;

/// The type: "export a report".
pub const EXPORT_REPORT: &str = gts_id!("cf.core.tasks.task.v1~cf.examples.reports.export.v1~");

/// The schema of [`EXPORT_REPORT`].
///
/// A task type is the base task type plus the shape of its own `input`.
/// The engine checks the input of every new task against it.
///
/// `x-gts-traits` holds the settings of the type. The example retries a
/// failed attempt two times and gives one attempt two minutes.
#[must_use]
pub fn export_report_schema() -> Value {
    json!({
        "$id": format!("gts://{EXPORT_REPORT}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "Exports a report: counts its rows and returns a checksum.",
        "type": "object",
        "allOf": [
            {"$ref": format!("gts://{TASK_TYPE}")},
            {
                "type": "object",
                "properties": {
                    "input": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "report_id": {
                                "description": "The report to export.",
                                "type": "string",
                                "minLength": 1,
                                "maxLength": 128
                            },
                            "rows": {
                                "description": "How many rows the report has.",
                                "type": "integer",
                                "minimum": 0,
                                "maximum": 1_000_000
                            }
                        },
                        "required": ["report_id"]
                    }
                }
            }
        ],
        "x-gts-traits": {
            "retry_policy": {
                "max_retries": 2,
                "strategy": "fixed",
                "base_interval_secs": 2,
                "max_interval_secs": 10
            },
            "timeouts": {"execution_timeout_secs": 120}
        }
    })
}
