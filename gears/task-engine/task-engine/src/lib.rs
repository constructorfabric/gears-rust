//! Task Engine gear.
//!
//! Durable tasks with queues, worker leases, retries, waits and a task
//! history. The public contract is the `task-engine-sdk` crate; this crate is
//! the implementation.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![forbid(unsafe_code)]
// The tests drive whole service calls on their own stack. With every feature of
// the workspace on, those futures pass the size limit of the lint.
#![cfg_attr(test, allow(clippy::large_futures))]

// Collects the GTS declarations of this crate for the gear's publication.
toolkit_gts::declare_gts_inventory!();

pub mod gear;
pub use gear::TaskEngine;

#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod domain;
#[doc(hidden)]
pub mod infra;
pub mod telemetry;

#[cfg(test)]
mod test_support;
