//! Complete facts about users and groups: the direct groups of a user, and the state of a
//! group.

use std::sync::Arc;
use std::time::Duration;

use identity_resolver_sdk::models::{InvalidGroupSet, InvalidGroupState};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, IdentityResolverPluginBackend, IdentityResolverPluginSpecV1,
};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;

use super::error::normalize_plugin_error;
use super::plugin::{PluginContract, SelectedPlugin};
use super::ports::{Operation, Outcome, ResolverMetrics};

/// `IdentityResolverApi`, supplied by a plugin.
#[domain_model]
pub struct Resolver;

impl PluginContract for Resolver {
    type Spec = IdentityResolverPluginSpecV1;
    type Backend = dyn IdentityResolverPluginBackend;
    const NAME: &'static str = "identity resolver";
    const VENDOR_SETTING: &'static str = "vendor";

    fn normalize(err: &CanonicalError) -> (Outcome, CanonicalError) {
        normalize_plugin_error(err)
    }
}

/// The identity resolver behind both bindings.
///
/// It refuses a request with a nil id, asks the [`SelectedPlugin`], and refuses an
/// answer that breaks the contract. The answer never depends on the caller.
#[domain_model]
pub struct Service {
    plugin: SelectedPlugin<Resolver>,
}

impl Service {
    /// A resolver that asks the plugin of `vendor`. See [`SelectedPlugin::new`].
    #[must_use]
    pub fn new(
        hub: Arc<ClientHub>,
        vendor: String,
        plugin_timeout: Duration,
        metrics: Arc<dyn ResolverMetrics>,
    ) -> Self {
        Self {
            plugin: SelectedPlugin::new(hub, vendor, plugin_timeout, metrics),
        }
    }

    /// See [`SelectedPlugin::plugins_are_bound`].
    pub fn plugins_are_bound(&self) {
        self.plugin.plugins_are_bound();
    }

    /// See [`SelectedPlugin::await_selection`].
    ///
    /// # Errors
    ///
    /// The reason why no plugin can be selected, or that `cancel` came first.
    pub async fn await_selection(&self, cancel: &CancellationToken) -> anyhow::Result<()> {
        self.plugin.await_selection(cancel).await
    }

    /// The direct groups of a user.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil id, and those of [`SelectedPlugin::call`]. A set
    /// with more ids than the maximum, with a nil id or with a repeated one breaks the
    /// contract.
    #[tracing::instrument(skip_all, fields(operation = "get_direct_group_ids"))]
    pub async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        self.plugin
            .call(
                Operation::GetDirectGroupIds,
                req.validate(),
                |plugin| async move { plugin.get_direct_group_ids(ctx, req).await },
                |answer| answer.check().map_err(InvalidGroupSet::as_str),
            )
            .await
    }

    /// The state of a group, and whether its provider has marked it as one for roles.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil id, and those of [`SelectedPlugin::call`]. An absent
    /// group with the mark for roles breaks the contract.
    #[tracing::instrument(skip_all, fields(operation = "get_group_state"))]
    pub async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        self.plugin
            .call(
                Operation::GetGroupState,
                req.validate(),
                |plugin| async move { plugin.get_group_state(ctx, req).await },
                |answer| answer.check().map_err(InvalidGroupState::as_str),
            )
            .await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
