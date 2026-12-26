//! Static plugin of the identity resolver: users and groups from the
//! configuration.
//!
//! It is for development and tests. The groups change only with a restart, and
//! whoever can write the configuration can put anybody into any group.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::StaticIdentityPlugin;
