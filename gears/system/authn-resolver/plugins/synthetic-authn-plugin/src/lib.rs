//! Synthetic `AuthN` Resolver Plugin
//!
//! An `AuthN` resolver plugin for load tests. The bearer token itself names
//! the tenant and the subject, so the server needs no list of tokens.
//!
//! Do not use it in production: a token is not a secret.
//!
//! ## Configuration
//!
//! ```yaml
//! gears:
//!   synthetic-authn-plugin:
//!     config:
//!       token_prefix: perf
//! ```
//!
//! ## The token
//!
//! `<token_prefix>.<tenant id>.<subject id>`, both ids as UUIDs.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::SyntheticAuthNPlugin;
