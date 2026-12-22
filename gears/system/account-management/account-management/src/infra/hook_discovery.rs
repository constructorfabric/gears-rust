//! Discovery of the hooks other gears register with Account Management.
//!
//! AM calls two kinds of hook on every registered instance rather than one
//! vendor-selected plugin: principal-lifecycle hooks
//! ([`crate::infra::principal_lifecycle`]) and tenant-lifecycle hooks
//! ([`crate::infra::tenant_lifecycle`]). Both find their instances the same
//! way, so the listing lives here once.
//!
//! Hooks are resolved on every call, never cached. Deletions are rare, so the
//! extra registry listing costs nothing that matters, and resolving late
//! keeps the relative init order of AM and the hooks' gears irrelevant: a
//! snapshot taken at AM's init could miss a hook whose gear starts later.
//!
//! The listing is a platform read (types-registry SPEC §8.4), like `IdP`
//! plugin selection: which gears hook into AM is a process-wide fact, not
//! something the caller who triggered the deletion is entitled to see or to
//! narrow.

use std::sync::Arc;
use std::time::Duration;

use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    GtsId, GtsIdPattern, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
};

/// Why the hooks of one kind could not be resolved, classified by whether
/// time can fix the cause.
#[derive(Debug)]
pub enum DiscoveryFailure {
    /// The registry is unavailable or slow, or an instance has no scoped
    /// client yet (its gear is typically still starting). A later attempt can
    /// succeed.
    Retryable(String),
    /// An instance that comes without its document, does not parse as a hook
    /// instance, or whose content id disagrees with its registry id. That is
    /// a broken deployment or broken data; retrying alone cannot fix it, so it
    /// must reach an operator. Each caller decides how: as a hard failure of
    /// the operation, or a retryable one plus an alert when the fault is not
    /// about the item being processed.
    Terminal(String),
}

impl std::fmt::Display for DiscoveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(detail) | Self::Terminal(detail) => f.write_str(detail),
        }
    }
}

/// Every registered hook of spec `S`, bound as `C`, in instance-id order so
/// calls are deterministic.
///
/// Fails — rather than skipping — on any hook it cannot reach: a hook that
/// silently stopped being called would leave exactly the orphans hooks exist
/// to remove, or let through a deletion a hook would have refused.
///
/// # Errors
///
/// [`DiscoveryFailure`], classified as documented on its variants.
pub async fn discover_hooks<S, C>(
    hub: &ClientHub,
    registry: &dyn PlatformTypesRegistryApi,
    timeout: Duration,
) -> Result<Vec<(String, Arc<C>)>, DiscoveryFailure>
where
    S: gts::GtsSchema,
    PluginV1<S>: serde::de::DeserializeOwned,
    C: ?Sized + Send + Sync + 'static,
{
    let type_id = <S as gts::GtsSchema>::TYPE_ID;
    // The pattern is built from the spec's own static type id, so a rejection
    // is a defect in this crate, not a passing condition.
    let pattern = GtsIdPattern::try_new(type_id).map_err(|err| {
        DiscoveryFailure::Terminal(format!(
            "hook spec type id {type_id} is not a valid pattern: {err}"
        ))
    })?;
    let ctx = PlatformSecurityContext::outbound_marker();
    let listing = registry.list_instances(&ctx, ListEntitiesRequest::matching(pattern.clone()));
    let mut instances = match tokio::time::timeout(timeout, listing).await {
        Ok(Ok(instances)) => instances,
        Ok(Err(err)) => {
            return Err(DiscoveryFailure::Retryable(format!(
                "types-registry unavailable: {err}"
            )));
        }
        Err(_elapsed) => {
            return Err(DiscoveryFailure::Retryable(format!(
                "types-registry gave no answer within {timeout:?}"
            )));
        }
    };
    // Guard against a registry that ignores the pattern: a foreign instance
    // must not be mistaken for a hook. The guard must apply the registry's own
    // GTS matching, not a string prefix: the pattern `…_hook.v1~` also matches
    // compatible minor versions such as `…_hook.v1.0~…`, which a `starts_with`
    // would drop silently — and a dropped hook is a deletion that skips that
    // hook.
    instances.retain(|instance| {
        GtsId::try_new(instance.id.as_ref()).is_ok_and(|id| id.matches_pattern(&pattern))
    });
    instances.sort_by(|a, b| a.id.as_ref().cmp(b.id.as_ref()));

    let mut hooks = Vec::with_capacity(instances.len());
    for instance in instances {
        let gts_id = instance.id.as_ref().to_owned();
        // The typed list helper asks for documents, so an instance without one
        // is a registry defect, not an empty hook.
        let document = instance.content.ok_or_else(|| {
            DiscoveryFailure::Terminal(format!("hook instance {gts_id} came without its document"))
        })?;
        let content: PluginV1<S> = serde_json::from_value(document).map_err(|err| {
            DiscoveryFailure::Terminal(format!("hook instance {gts_id} does not parse: {err}"))
        })?;
        if content.id.as_ref() != gts_id {
            return Err(DiscoveryFailure::Terminal(format!(
                "hook instance {gts_id} carries mismatched content id {}",
                content.id.as_ref()
            )));
        }
        let hook = hub
            .try_get_scoped::<C>(&ClientScope::gts_id(&gts_id))
            .ok_or_else(|| {
                DiscoveryFailure::Retryable(format!(
                    "hook instance {gts_id} is registered but has no scoped client"
                ))
            })?;
        hooks.push((gts_id, hook));
    }
    Ok(hooks)
}
