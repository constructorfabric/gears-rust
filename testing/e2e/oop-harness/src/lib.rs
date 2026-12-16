//! Shared multi-process test harness for out-of-process (`OoP`) topologies.
//!
//! The crate owns everything that is not specific to one gear: choosing the
//! executables under test, allocating loopback ports, spawning and supervising
//! child processes, capturing their logs, polling readiness with a bounded
//! deadline, describing a [`topology`] of several executables, and the scenario
//! [`matrix`] every out-of-process unit runs. A gear keeps only its own
//! configuration and assertions in a thin layer on top. See the crate `README.md`
//! for the extension recipe.
//!
//! The helpers poll with a deadline instead of sleeping for a fixed time.
//! Listening on loopback, on addresses from [`ports`], is a convention for the
//! configs a gear passes in; the crate does not check it.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "a test-support crate: every fallible helper returns `anyhow::Result` with context"
)]

pub mod binary;
pub mod directory;
pub mod failure;
pub mod flight_control;
pub mod home;
pub mod matrix;
pub mod poll;
pub mod ports;
pub mod process;
pub mod readiness;
pub mod topology;

pub use home::Home;
pub use process::{Process, ProcessOptions};
pub use topology::{Context, NodeSpec, Running, Topology};
