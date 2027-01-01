//! Thin load generator for the event-broker perf suite (#4356 step 2):
//! publishes over the REST API, consumes through delivery, and reports
//! correctness tallies per phase.

pub mod clock;
pub mod consumer;
pub mod error;
pub mod phase;
pub mod producer;
pub mod report;
pub mod shapes;
pub mod tally;
pub mod tokens;
