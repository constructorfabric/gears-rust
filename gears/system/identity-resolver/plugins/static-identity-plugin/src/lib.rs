//! Static plugin of the identity resolver: users from the configuration.
//!
//! It is for development and tests. The users change only with a restart, and
//! whoever can write the configuration can give anybody any name.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::StaticIdentityPlugin;
