//! Single-Tenant Resolver Plugin
//!
//! Zero-configuration plugin for single-tenant deployments. It serves exactly
//! one tenant, taken from its configuration: active, the root (no parent), not
//! self-managed. Any other id does not exist. Nothing is taken from the
//! caller's context.
//!
//! ## Behavior
//!
//! - `get_tenant`: the configured tenant; a tenant `NotFound` for any other id
//! - `get_root_tenant`: the configured tenant
//! - `get_tenants`: the configured tenant when requested and matching the
//!   status filter; other ids are omitted
//! - `get_ancestors`: no ancestors (the tenant is the root)
//! - `get_descendants`: no descendants
//! - `is_ancestor`: `false` for the tenant itself; a tenant `NotFound` for any
//!   other id (the ancestor reported first)
//!
//! ## Configuration
//!
//! Optional. When omitted the plugin uses these defaults:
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
