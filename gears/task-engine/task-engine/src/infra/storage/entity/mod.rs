//! `SeaORM` entities, one per table of the schema.
//!
//! The `_retained` twin of a history table has the same columns as the table
//! itself and is read and written through the same model.

pub mod background_state;
pub mod concurrency_slot;
pub mod dedup;
pub mod dependency;
pub mod event;
pub mod queue_hold;
pub mod ring_state;
pub mod task;
pub mod task_entry;
pub mod task_notes;
pub mod task_result;
pub mod task_state;
pub mod tenant_concurrency_slot;
pub mod tenant_queue_backlog;
pub mod tenant_wait_counter;
pub mod timer;
pub mod wait_condition;
pub mod worker_session;

/// Every entity module with the table it maps, for tests.
#[cfg(test)]
pub(crate) const ENTITY_TABLES: &[&str] = &[
    "te_background_state",
    "te_concurrency_slots",
    "te_dedup",
    "te_dependencies",
    "te_events",
    "te_queue_holds",
    "te_ring_state",
    "te_tasks",
    "te_task_entries",
    "te_task_notes",
    "te_task_results",
    "te_task_state",
    "te_tenant_concurrency_slots",
    "te_tenant_queue_backlog",
    "te_tenant_wait_counters",
    "te_timers",
    "te_wait_conditions",
    "te_worker_sessions",
];
