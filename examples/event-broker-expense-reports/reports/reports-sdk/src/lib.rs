//! The expense-reports example's event contract: the topic and the three event
//! types that the reports service, its workers and its readers share.
//!
//! The declarations are in `contract.rs`.

// The reports gear publishes this crate's declarations (`reports/reports/src/gear.rs`).
toolkit_gts::declare_gts_inventory!();

mod contract;

pub use contract::{
    ReportCompleted, ReportCompletedV1, ReportReady, ReportReadyV1, ReportRequested,
    ReportRequestedV1,
};

#[cfg(test)]
mod contract_tests;
