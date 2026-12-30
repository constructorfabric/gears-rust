//! Task Engine example: a gear that declares a task type and runs a worker
//! for it.
//!
//! The gear does three things, and a gear of your own does the same:
//!
//! 1. It declares a task type: a JSON Schema derived from the base task
//!    type, published to the Types Registry when the server starts
//!    ([`gts`]).
//! 2. It writes the work of the type as a [`task_engine_sdk::worker::TaskHandler`]
//!    ([`handler`]).
//! 3. It runs a [`task_engine_sdk::worker::Worker`] with that handler while
//!    the gear runs ([`gear`]).
//!
//! Anyone who may create tasks then creates one of this type, through the
//! SDK or `POST /task-engine/v1/tasks`; the worker picks it up. See
//! `README.md` next to this crate for a run from the command line.

pub mod config;
pub mod gear;
pub mod gts;
pub mod handler;

pub use gear::TaskEngineExample;
