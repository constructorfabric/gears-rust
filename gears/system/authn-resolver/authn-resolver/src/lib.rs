//! `AuthN` Resolver Gear
//!
//! This gear discovers `AuthN` resolver plugins via types-registry
//! and routes authentication calls to the selected plugin based on vendor configuration.
//!
//! Provides the `AuthNResolverApi` contract, registered
//! in `ClientHub` for consumption by other gears.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;
