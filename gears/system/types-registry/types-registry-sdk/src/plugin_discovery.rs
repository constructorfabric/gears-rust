//! Discovery of every plugin of one contract (`plugin-discovery`).
//!
//! Two steps, for contracts where there is no vendor selection and every
//! registered instance participates (hooks, guards); for picking a single
//! plugin by vendor and priority see `toolkit::plugins::choose_plugin_instance`.
//!
//! 1. [`list_plugin_instances`] lists every `PluginV1<P>` instance in the
//!    platform types registry, matched by GTS rules and sorted by id.
//! 2. [`plugin_client`] resolves one listed instance to the scoped `ClientHub`
//!    client registered under its id, checking its document first.
//!
//! Keeping the steps apart lets a caller act on the listing before resolving
//! anything — for instance record which plugins it must keep consulting —
//! and decide itself how a failure to resolve one instance affects the rest.
//!
//! Nothing is cached: callers list and resolve on every use, so the relative
//! init order of the host and the plugins' gears does not matter.
//!
//! The listing is a platform read (types-registry SPEC §8.4): which plugins
//! exist is a process-wide fact, not something the caller who triggered the
//! work is entitled to see or narrow.
//!
//! Callers should fail rather than skip a plugin that cannot be resolved,
//! because a skipped plugin silently stops doing its job.
//! [`PluginDiscoveryError`] tells the caller whether waiting can fix the
//! cause.

use std::sync::Arc;
use std::time::Duration;

use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit_security::PlatformSecurityContext;

use crate::{
    GtsId, GtsIdPattern, Instance, ListEntitiesRequest, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt,
};

/// Why a plugin could not be listed or resolved.
///
/// Each variant carries a human-readable detail for the caller to put in its
/// own error type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginDiscoveryError {
    /// Time can fix the cause: the registry is unavailable or slow, or an
    /// instance has no scoped client yet (its gear is typically still
    /// starting). A later attempt can succeed.
    #[error("{0}")]
    Unavailable(String),
    /// Time cannot fix the cause: an instance without its document, one that
    /// does not parse as `PluginV1<P>`, one whose content id disagrees with
    /// its registry id, or a spec type id that is not a valid pattern. This is
    /// a broken deployment or broken data and must reach an operator.
    #[error("{0}")]
    Malformed(String),
}

/// Every registered `PluginV1<P>` instance, in instance-id order so the
/// outcome is deterministic. Documents are returned as listed; resolve each
/// with [`plugin_client`].
///
/// The registry is asked for the pattern of `P`'s type id under `budget`. The
/// answer is filtered again by GTS matching rather than a string prefix: the
/// pattern `…plugin.v1~` also matches compatible minor versions such as
/// `…plugin.v1.0~…`, which a `starts_with` would drop silently, and it guards
/// against a registry that ignores the pattern.
///
/// # Errors
///
/// [`PluginDiscoveryError::Unavailable`] on a registry error or a registry
/// that gives no answer within `budget`; [`PluginDiscoveryError::Malformed`]
/// when `P`'s type id is not a valid pattern.
pub async fn list_plugin_instances<P: gts::GtsSchema>(
    registry: &dyn PlatformTypesRegistryApi,
    budget: Duration,
) -> Result<Vec<Instance>, PluginDiscoveryError> {
    let type_id = <P as gts::GtsSchema>::TYPE_ID;
    // Built from the spec's own static type id, so a rejection is a defect in
    // the spec, not a passing condition.
    let pattern = GtsIdPattern::try_new(type_id).map_err(|err| {
        PluginDiscoveryError::Malformed(format!(
            "plugin spec type id {type_id} is not a valid pattern: {err}"
        ))
    })?;
    let ctx = PlatformSecurityContext::outbound_marker();
    let listing = registry.list_instances(&ctx, ListEntitiesRequest::matching(pattern.clone()));
    let mut instances = match tokio::time::timeout(budget, listing).await {
        Ok(Ok(instances)) => instances,
        Ok(Err(err)) => {
            return Err(PluginDiscoveryError::Unavailable(format!(
                "types-registry unavailable: {err}"
            )));
        }
        Err(_elapsed) => {
            return Err(PluginDiscoveryError::Unavailable(format!(
                "types-registry gave no answer within {budget:?}"
            )));
        }
    };
    instances.retain(|instance| {
        GtsId::try_new(instance.id.as_ref()).is_ok_and(|id| id.matches_pattern(&pattern))
    });
    instances.sort_by(|a, b| a.id.as_ref().cmp(b.id.as_ref()));
    Ok(instances)
}

/// The scoped `C` client of one instance listed by [`list_plugin_instances`].
///
/// The instance must carry a document that parses as `PluginV1<P>` with an
/// `id` equal to its registry id, and must have a client registered under
/// [`ClientScope::gts_id`]. `C` must be the client contract `P` stands for;
/// the types do not enforce the pairing.
///
/// # Errors
///
/// [`PluginDiscoveryError::Unavailable`] when no scoped client is registered
/// under the instance id; [`PluginDiscoveryError::Malformed`] when the
/// document is missing, does not parse, or names another id.
pub fn plugin_client<P, C>(
    hub: &ClientHub,
    instance: &Instance,
) -> Result<Arc<C>, PluginDiscoveryError>
where
    P: for<'de> gts::GtsDeserialize<'de> + gts::GtsSchema,
    C: ?Sized + Send + Sync + 'static,
{
    let gts_id = &instance.id;
    // The typed list helper asks for documents, so an instance without one is
    // a registry defect, not an empty plugin.
    let document = instance.content.as_ref().ok_or_else(|| {
        PluginDiscoveryError::Malformed(format!(
            "plugin instance {gts_id} came without its document"
        ))
    })?;
    let content: PluginV1<P> = serde_json::from_value(document.clone()).map_err(|err| {
        PluginDiscoveryError::Malformed(format!("plugin instance {gts_id} does not parse: {err}"))
    })?;
    if content.id.as_ref() != gts_id.as_ref() {
        return Err(PluginDiscoveryError::Malformed(format!(
            "plugin instance {gts_id} carries mismatched content id {}",
            content.id.as_ref()
        )));
    }
    hub.try_get_scoped::<C>(&ClientScope::gts_id(gts_id))
        .ok_or_else(|| {
            PluginDiscoveryError::Unavailable(format!(
                "plugin instance {gts_id} is registered but has no scoped client"
            ))
        })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "plugin_discovery_tests.rs"]
mod plugin_discovery_tests;
