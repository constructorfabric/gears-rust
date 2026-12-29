//! Single-Tenant Resolver Plugin
//!
//! All callers see one active root with no children and no self-management.
//!
//! - `get_tenant` and `get_root_tenant` return the configured tenant.
//! - `get_tenants` returns it only if requested and its status matches. Other ids are
//!   omitted.
//! - Ancestor and descendant lists are empty. `is_ancestor` returns `false` for the root
//!   itself.
//! - Single-tenant and ancestry lookups reject unknown ids with a tenant `NotFound`
//!   (ancestor first).
//!
//! ## Configuration defaults
//!
//! - Vendor: `constructorfabric`
//! - Priority: `1000` (lower than static plugin, so static wins when both are enabled)
//! - `tenant_id`: `toolkit_security::constants::DEFAULT_TENANT_ID`
//! - `name`: `"Default"`
//!
//! A deployment with several tenants uses the static plugin instead.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

pub mod config;
pub mod domain;
pub mod gear;

pub use gear::SingleTenantTrPlugin;
