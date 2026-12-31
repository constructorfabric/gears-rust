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
