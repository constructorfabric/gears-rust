//! Identity Resolver gear.
//!
//! It has two contracts, and the answers of each come from a plugin that it selects
//! by vendor through the types registry. So a deployment can keep its users and groups
//! anywhere.
//!
//! - `IdentityResolverApi` gives complete facts to services of the platform: the direct
//!   groups of a user, and the state of a group.
//! - `IdentityDirectoryApi` gives what one viewer may see: users and groups with their
//!   names.
//!
//! The gear provides both in `ClientHub`, the place where a gear gets the client of a
//! contract. It can also serve each of them to other processes: the first one with
//! `rest.enabled`, the second one with `rest.directory_enabled`. Neither needs the other.
//! Without the routes of the second one, its client in `ClientHub` can also be one for
//! another process.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;
pub mod infra;
