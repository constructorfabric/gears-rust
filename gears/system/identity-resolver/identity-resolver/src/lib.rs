//! Identity Resolver gear.
//!
//! `IdentityResolverApi` gives what one viewer may see of users: the records with their
//! names, and whether a user belongs to a tenant. The answers come from a plugin that the
//! gear selects by vendor through the types registry. So a deployment can keep its users
//! anywhere.
//!
//! The gear provides the contract in `ClientHub`, the place where a gear gets the client
//! of a contract. With `rest.enabled` it also serves the contract to other processes.
//! Without the routes, its client in `ClientHub` can also be one for a resolver in
//! another process.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;
pub mod infra;
