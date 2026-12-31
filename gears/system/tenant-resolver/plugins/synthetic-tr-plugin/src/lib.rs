//! Synthetic Tenant Resolver Plugin
//!
//! A tenant resolver plugin for load tests. It serves one root tenant and any
//! number of child tenants, computed from the id of the root and a count.
//! The configuration has the same size for every number of tenants.
//!
//! Do not use it in production: the tenants are not real.
//!
//! ## Configuration
//!
//! ```yaml
//! gears:
//!   synthetic-tr-plugin:
//!     config:
//!       root_id: "7a5e0000-0000-4000-8000-000000000000"
//!       tenants: 10000
//! ```
//!
//! Child number `n` (from 1 to `tenants`) has the id `root_id + n`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::SyntheticTrPlugin;
