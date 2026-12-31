//! Tenant Resolver Plugin — in-process query facade over AM-owned
//! `tenants` and `tenant_closure`.
//!
//! Co-located with AM (rather than shipped as a standalone crate) so
//! the plugin can rely on AM-writer invariants directly: transactional
//! `(tenants, tenant_closure)` maintenance, self-row existence, barrier
//! materialization over `(ancestor, descendant]`, and provisioning
//! lifecycle semantics. See `docs/tr-plugin/DESIGN.md` §1.1 for the
//! co-location rationale.
//!
//! The plugin owns no schema, no migration, no cache, and no REST
//! surface. It implements the `TenantResolverPluginBackend` SDK contract
//! and registers a scoped binding in `ClientHub` from
//! [`crate::AccountManagementGear::init`]. Descendant reads seek by
//! absolute path in `tenants` and check barriers in `tenant_closure`. The registry resolves types
//! for the starting tenant and the returned page in a single batch.

mod error_map;
mod plugin_impl;
mod projection;
mod queries;

pub use plugin_impl::PluginImpl;

#[cfg(test)]
mod tests;
