//! The GTS documents the engine publishes about itself.
//!
//! The documents are the JSON files under `docs/schemas` of the gear: the
//! base types of tasks, queues and entries, the built-in entry kinds, the
//! built-in queues and the engine's permissions. They are embedded at build
//! time, published by the runtime and admitted by the Types Registry before
//! any gear's `init`.
//!
//! The topic of the task events and their event types are published only
//! when event publishing is enabled: they derive from the base types of the
//! Event Broker, which a deployment without the broker does not have.

use serde_json::Value;
use types_registry_sdk::GtsId;

macro_rules! documents {
    ($($path:literal),+ $(,)?) => {
        &[$(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/schemas/", $path))),+]
    };
}

/// The embedded documents. Types come before their derived types and before
/// instances.
const DOCUMENTS: &[&str] = documents![
    "types/gts.cf.core.tasks.task.v1~.schema.json",
    "types/gts.cf.core.tasks.queue.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_note.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_work.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_issue.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_measurement.v1~.schema.json",
    "types/gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_observation.v1~.schema.json",
    "instances/gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1.json",
    "instances/gts.cf.core.tasks.queue.v1~cf.core.tasks.system.v1.json",
    "instances/gts.cf.core.tasks.queue.v1~cf.core.tasks.dead_letter.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.queue_configure.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.queue_read.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_cancel.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_claim.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_create.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_delete.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_expedite.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_lookup.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_pause.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_read.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_resolve.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_retry.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.task_update.v1.json",
    "instances/gts.cf.toolkit.authz.permission.v1~cf.task_engine._.tasks_admin.v1.json",
];

/// The topic of the task events and the event types the engine publishes.
const EVENT_DOCUMENTS: &[&str] = documents![
    "instances/gts.cf.core.events.topic.v1~cf.core.tasks.task_events.v1.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_created.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_queued.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_claimed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_started.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_progressed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_checkpointed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_completed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_failed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_cancel_requested.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_cancelled.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_timed_out.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_retrying.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_dead_lettered.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_reassigned.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_paused.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_unpaused.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_resumed.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.task_waiting.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.wait_condition_set.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.wait_condition_satisfied.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.wait_timed_out.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.sla_breached.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.queue_held.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.queue_released.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.config_updated.v1~.schema.json",
    "types/gts.cf.core.events.event.v1~cf.core.tasks.worker_blacklisted.v1~.schema.json",
];

/// The documents to publish, each with its GTS identifier.
///
/// # Errors
///
/// Returns an error when an embedded document is not JSON or has no valid
/// identifier. A test reads every document, so this cannot happen in a build
/// that passed its tests.
pub fn publication_entities() -> anyhow::Result<Vec<(GtsId, Value)>> {
    identified(DOCUMENTS)
}

/// The topic and the event types to publish when task events are published.
///
/// # Errors
///
/// As [`publication_entities`].
pub fn event_publication_entities() -> anyhow::Result<Vec<(GtsId, Value)>> {
    identified(EVENT_DOCUMENTS)
}

fn identified(documents: &[&str]) -> anyhow::Result<Vec<(GtsId, Value)>> {
    documents
        .iter()
        .map(|text| {
            let document: Value = serde_json::from_str(text)?;
            let id = document
                .get("$id")
                .or_else(|| document.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("a task-engine GTS document has no identifier"))?;
            let id = GtsId::try_new(id.trim_start_matches("gts://"))
                .map_err(|e| anyhow::anyhow!("task-engine GTS identifier {id}: {e}"))?;
            Ok((id, document))
        })
        .collect()
}

#[cfg(test)]
#[path = "gts_tests.rs"]
mod gts_tests;
