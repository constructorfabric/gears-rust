//! Domain service for the tenant resolver gear.
//!
//! Plugin discovery is lazy: resolved on first API call after
//! types-registry is ready. The dedicated role (`rest.enabled`) selects in
//! `post_init` instead ([`Service::await_selection`]), before it serves.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tenant_resolver_sdk::error::{check_answered_tenants, check_tenant_not_found};
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions,
    GetTenantResponse, GetTenantsRequest, GetTenantsResponse, IsAncestorOptions,
    IsAncestorResponse, TenantId, TenantResolverPluginBackend, TenantResolverPluginSpecV1,
    TenantStatus, validate_descendants_options,
};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::plugins::{GtsPluginSelector, choose_registered_plugin_instance, is_discovery_outage};
use toolkit::telemetry::ThrottledLog;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;
use tracing::info;
use types_registry_sdk::{
    GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};

use super::error::{DomainError, normalize_backend_error};

/// Throttle interval for unavailable plugin warnings.
const UNAVAILABLE_LOG_THROTTLE: Duration = Duration::from_secs(10);

/// Start-up error when the process stops before a plugin is selected.
const SELECTION_CANCELLED: &str = "the tenant resolver stopped before a plugin was selected";

/// First and longest wait between start-up selection attempts.
const SELECTION_RETRY_MIN: Duration = Duration::from_secs(1);
const SELECTION_RETRY_MAX: Duration = Duration::from_secs(10);

/// Bounds cold catalogue listing and concurrent selection waits, including REST
/// page retries. Expiry returns a retryable registry outage without caching.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(30);

/// Tenant resolver service.
///
/// Discovers plugins via types-registry and delegates API calls. It validates
/// a request before the plugin sees it, turns a plugin's error into the
/// documented categories with fixed text ([`normalize_backend_error`]) and
/// traces request parameters without recording cursor contents.
///
/// The answer never depends on the caller: any authenticated platform workload
/// may read any tenant (V1). Only request spans use the caller label.
#[domain_model]
pub struct Service {
    hub: Arc<ClientHub>,
    vendor: String,
    /// Shared selector for plugin instance IDs.
    selector: GtsPluginSelector,
    /// Throttle for plugin unavailable warnings.
    unavailable_log_throttle: ThrottledLog,
    /// Throttle for failed plugin selections: every request repeats them.
    selection_log_throttle: ThrottledLog,
    /// Throttle for plugin errors turned into `Internal`.
    backend_log_throttle: ThrottledLog,
}

impl Service {
    /// Creates a new service with lazy plugin resolution.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, vendor: String) -> Self {
        Self {
            hub,
            vendor,
            selector: GtsPluginSelector::new(),
            unavailable_log_throttle: ThrottledLog::new(UNAVAILABLE_LOG_THROTTLE),
            selection_log_throttle: ThrottledLog::new(UNAVAILABLE_LOG_THROTTLE),
            backend_log_throttle: ThrottledLog::new(UNAVAILABLE_LOG_THROTTLE),
        }
    }

    /// Selects the plugin before the dedicated role serves (`rest.enabled`).
    ///
    /// A mismatch (no plugin for the vendor, an invalid instance, a selected
    /// instance without a bound client) fails start-up with its reason code and
    /// the vendor: plugins bind in `init`, before this check. Only a types
    /// registry outage is retried, with a capped backoff.
    ///
    /// # Errors
    ///
    /// The mismatch, or [`SELECTION_CANCELLED`] when `cancel` fires first:
    /// stopping is not a selection.
    pub async fn await_selection(
        &self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let mut delay = SELECTION_RETRY_MIN;
        loop {
            // Stopping wins over a ready selection: `biased` polls it first,
            // and a selection that completes as the token fires is re-checked.
            let selection = tokio::select! {
                biased;
                () = cancel.cancelled() => anyhow::bail!(SELECTION_CANCELLED),
                selection = self.get_plugin() => selection,
            };
            if cancel.is_cancelled() {
                anyhow::bail!(SELECTION_CANCELLED);
            }
            let Err(err) = selection else {
                return Ok(());
            };
            let reason = err.reason();
            // Plugins bind in `init`, before this check: only the registry can
            // still come.
            if !matches!(err, DomainError::TypesRegistryUnavailable(_)) {
                anyhow::bail!(
                    "the tenant resolver cannot serve: {reason} for vendor '{}' (check \
                     `gears.tenant-resolver.config.vendor` and the linked tenant resolver plugins)",
                    self.vendor
                );
            }
            if self.selection_log_throttle.should_log() {
                tracing::warn!(
                    vendor = %self.vendor,
                    reason,
                    "tenant_resolver: waiting for a tenant resolver plugin before serving"
                );
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => anyhow::bail!(SELECTION_CANCELLED),
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(SELECTION_RETRY_MAX);
        }
    }

    /// The selected plugin, or the canonical refusal: a failed selection is
    /// logged by its reason code and the configured vendor, throttled.
    async fn plugin(
        &self,
        operation: &'static str,
    ) -> Result<Arc<dyn TenantResolverPluginBackend>, CanonicalError> {
        self.get_plugin().await.map_err(|err| {
            let reason = err.reason();
            let canonical = err.into_canonical();
            if self.selection_log_throttle.should_log() {
                tracing::warn!(
                    operation,
                    vendor = %self.vendor,
                    reason,
                    category = canonical.title(),
                    "tenant_resolver: no tenant resolver plugin could be selected"
                );
            }
            canonical
        })
    }

    /// A plugin's error as the caller sees it. Only the category is logged, never
    /// the plugin's text.
    fn backend_failure(
        &self,
        operation: &'static str,
        err: &CanonicalError,
        allowed_missing: &[TenantId],
    ) -> CanonicalError {
        let normalized = check_tenant_not_found(normalize_backend_error(err), allowed_missing);
        if matches!(normalized, CanonicalError::Internal { .. })
            && self.backend_log_throttle.should_log()
        {
            tracing::warn!(
                operation,
                vendor = %self.vendor,
                reason = "plugin_error",
                category = err.title(),
                "tenant_resolver: the plugin failed"
            );
        }
        normalized
    }

    /// Refuses a plugin's answer about a tenant that was not asked for. Only the
    /// operation is logged.
    fn backend_answer(
        &self,
        operation: &'static str,
        asked: &[TenantId],
        answered: impl IntoIterator<Item = TenantId>,
    ) -> Result<(), CanonicalError> {
        check_answered_tenants(asked, answered).inspect_err(|_| {
            if self.backend_log_throttle.should_log() {
                tracing::warn!(
                    operation,
                    vendor = %self.vendor,
                    reason = "wrong_tenant",
                    "tenant_resolver: the plugin answered for a tenant that was not asked for"
                );
            }
        })
    }

    /// Lazily resolves and returns the plugin client.
    async fn get_plugin(&self) -> Result<Arc<dyn TenantResolverPluginBackend>, DomainError> {
        let instance_id = self
            .selector
            .get_or_init_with_timeout(
                DISCOVERY_BUDGET,
                || self.resolve_plugin(),
                DomainError::TypesRegistryUnavailable,
            )
            .await?;
        let scope = ClientScope::gts_id(instance_id.as_ref());

        if let Some(client) = self
            .hub
            .try_get_scoped::<dyn TenantResolverPluginBackend>(&scope)
        {
            Ok(client)
        } else {
            if self.unavailable_log_throttle.should_log() {
                tracing::warn!(
                    plugin_gts_id = %instance_id,
                    vendor = %self.vendor,
                    "Plugin client not registered yet"
                );
            }
            Err(DomainError::PluginUnavailable {
                gts_id: instance_id.to_string(),
                reason: "client not registered yet".into(),
            })
        }
    }

    /// Resolves the plugin instance from types-registry.
    #[tracing::instrument(skip_all, fields(vendor = %self.vendor))]
    async fn resolve_plugin(&self) -> Result<String, DomainError> {
        info!("Resolving tenant resolver plugin");

        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| DomainError::TypesRegistryUnavailable(e.to_string()))?;

        let plugin_type_id = TenantResolverPluginSpecV1::gts_type_id();
        let pattern = GtsIdPattern::try_new(plugin_type_id.as_ref())
            .map_err(|e| DomainError::Internal(format!("plugin discovery pattern: {e}")))?;
        // The helper follows every page and fails on any page's error, so selection never
        // runs over a truncated listing.
        let instances = registry
            .list_instances(
                &PlatformSecurityContext::outbound_marker(),
                ListEntitiesRequest::matching(pattern),
            )
            .await
            .map_err(registry_failure)?;

        // The database keeps the instances of plugins that earlier boots published, also after
        // a plugin is disabled; choose among those whose plugin is registered in this process.
        let gts_id = choose_registered_plugin_instance::<
            TenantResolverPluginSpecV1,
            dyn TenantResolverPluginBackend,
        >(
            &self.hub,
            &self.vendor,
            instances
                .iter()
                .map(|instance| (instance.id.as_ref(), instance.content.as_ref())),
        )?;
        info!(plugin_gts_id = %gts_id, "Selected tenant resolver plugin instance");

        Ok(gts_id)
    }

    /// The tenant `id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound`; selection and plugin failures in their canonical form.
    #[tracing::instrument(skip_all, fields(tenant.id = %id, caller = caller_label(&ctx)))]
    pub async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        const OP: &str = "get_tenant";
        let plugin = self.plugin(OP).await?;
        let response = plugin
            .get_tenant(ctx, id, options)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[id]))?;
        self.backend_answer(OP, &[id], [response.tenant.id])?;
        Ok(response)
    }

    /// The root tenant. The single-root invariant is the plugin's.
    ///
    /// # Errors
    ///
    /// Selection and plugin failures in their canonical form.
    #[tracing::instrument(skip_all, fields(caller = caller_label(&ctx)))]
    pub async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        const OP: &str = "get_root_tenant";
        let plugin = self.plugin(OP).await?;
        plugin
            .get_root_tenant(ctx, options)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[]))
    }

    /// The tenants of `req` that exist.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a request out of bounds; selection and plugin
    /// failures in their canonical form.
    #[tracing::instrument(skip_all, fields(
        ids_count = req.ids.len(),
        status = %status_filter(&req.status),
        caller = caller_label(&ctx),
    ))]
    pub async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        const OP: &str = "get_tenants";
        req.validate()?;
        let asked = req.ids.clone();
        let plugin = self.plugin(OP).await?;
        let response = plugin
            .get_tenants(ctx, req)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[]))?;
        self.backend_answer(OP, &asked, response.tenants.iter().map(|t| t.id))?;
        Ok(response)
    }

    /// The ancestor chain of `id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound`; selection and plugin failures in their canonical form.
    #[tracing::instrument(skip_all, fields(
        tenant.id = %id,
        barrier_mode = barrier_label(options.barrier_mode()),
        caller = caller_label(&ctx),
    ))]
    pub async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        const OP: &str = "get_ancestors";
        let plugin = self.plugin(OP).await?;
        let response = plugin
            .get_ancestors(ctx, id, options)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[id]))?;
        self.backend_answer(OP, &[id], [response.tenant.id])?;
        Ok(response)
    }

    /// One page of the descendants of `id`.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a bad `limit` or cursor; a tenant `NotFound`;
    /// selection and plugin failures in their canonical form.
    #[tracing::instrument(skip_all, fields(
        tenant.id = %id,
        barrier_mode = barrier_label(options.barrier_mode()),
        max_depth = options.max_depth(),
        status = %status_filter(options.status()),
        limit = options.limit(),
        has_cursor = options.cursor().is_some(),
        caller = caller_label(&ctx),
    ))]
    pub async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        const OP: &str = "get_descendants";
        validate_descendants_options(id, &options)?;
        let plugin = self.plugin(OP).await?;
        let page = plugin
            .get_descendants(ctx, id, options)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[id]))?;
        self.backend_answer(OP, &[id], [page.tenant.id])?;
        Ok(page)
    }

    /// Whether `ancestor_id` is an ancestor of `descendant_id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` for either; selection and plugin failures in their
    /// canonical form.
    #[tracing::instrument(skip_all, fields(
        ancestor_id = %ancestor_id,
        descendant_id = %descendant_id,
        barrier_mode = barrier_label(options.barrier_mode()),
        caller = caller_label(&ctx),
    ))]
    pub async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        const OP: &str = "is_ancestor";
        let plugin = self.plugin(OP).await?;
        plugin
            .is_ancestor(ctx, ancestor_id, descendant_id, options)
            .await
            .map_err(|e| self.backend_failure(OP, &e, &[ancestor_id, descendant_id]))
    }
}

fn caller_label(ctx: &PlatformSecurityContext) -> &str {
    if ctx.is_outbound_marker() {
        "local"
    } else {
        ctx.identity().peer_name()
    }
}

const fn barrier_label(mode: BarrierMode) -> &'static str {
    match mode {
        BarrierMode::Respect => "respect",
        BarrierMode::Ignore => "ignore",
        _ => "unknown",
    }
}

/// Emit the effective set in a fixed order. Repeated query parameters
/// must not grow the span or create different labels for the same filter.
fn status_filter(statuses: &[TenantStatus]) -> impl fmt::Display + '_ {
    fmt::from_fn(move |f| {
        if statuses.is_empty() {
            return f.write_str("all");
        }
        let mut separator = "";
        for status in TenantStatus::ALL {
            if statuses.contains(status) {
                f.write_str(separator)?;
                f.write_str(match status {
                    TenantStatus::Active => "active",
                    TenantStatus::Suspended => "suspended",
                    TenantStatus::Deleted => "deleted",
                    _ => "unknown",
                })?;
                separator = ",";
            }
        }
        Ok(())
    })
}

/// Registry availability failures map to retryable `TypesRegistryUnavailable` (503);
/// malformed pages, credential refusals and contract faults remain internal.
fn registry_failure(error: CanonicalError) -> DomainError {
    if is_discovery_outage(&error) {
        DomainError::TypesRegistryUnavailable(error.to_string())
    } else {
        DomainError::from(error)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
