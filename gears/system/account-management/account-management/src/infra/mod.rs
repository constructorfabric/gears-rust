//! Infrastructure layer for Account Management.
//!
//! Houses the DB-error converter and the SeaORM-backed storage adapter
//! (entities, migrations, repository implementation), the Resource Group
//! SDK adapter that backs the built-in soft-delete ownership probe, the
//! dispatcher that asks every registered tenant-lifecycle hook after it,
//! the GTS Types Registry adapter that backs the tenant-type
//! compatibility barrier, and the dev / test [`idp::NoopIdpProvider`]
//! fallback that the gear wires when no
//! [`account_management_sdk::IdpPluginClient`] plugin is
//! registered in `ClientHub`. [`retirement`] is the background task that ends
//! deletions which have stopped on the way.

pub mod canonical_mapping;
pub mod error_conv;
pub(crate) mod hook_discovery;
pub mod idp;
pub mod lease;
pub mod metrics;
pub mod principal_lifecycle;
pub mod retirement;
pub mod rg;
pub mod sdk_error_mapping;
pub mod storage;
pub mod tenant_lifecycle;
pub mod types_registry;
pub mod user_group;
