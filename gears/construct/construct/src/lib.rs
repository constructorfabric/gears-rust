//! Construct Gear Implementation
//!
//! The public API is defined in `construct_sdk` and re-exported here.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
pub use construct_sdk::{ConstructClientV1, RecordOutcome};

toolkit_gts::declare_gts_inventory!();

pub mod gear;
pub use gear::ConstructGear;

#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod domain;
#[doc(hidden)]
pub mod infra;

mod gts;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod test_support;
