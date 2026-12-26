//! What one viewer may see of users and groups.

use std::sync::Arc;
use std::time::Duration;

use identity_resolver_sdk::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse,
    IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1, InvalidRecord,
    IsUserInTenantRequest, IsUserInTenantResponse, require_viewer,
};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use super::error::normalize_directory_plugin_error;
use super::plugin::{PluginContract, SelectedPlugin};
use super::ports::{Operation, Outcome, ResolverMetrics};

/// `IdentityDirectoryApi`, supplied by a plugin.
#[domain_model]
pub struct Directory;

impl PluginContract for Directory {
    type Spec = IdentityDirectoryPluginSpecV1;
    type Backend = dyn IdentityDirectoryPluginBackend;
    const NAME: &'static str = "identity directory";
    const VENDOR_SETTING: &'static str = "directory.vendor";

    fn normalize(err: &CanonicalError) -> (Outcome, CanonicalError) {
        normalize_directory_plugin_error(err)
    }
}

/// The identity directory behind both bindings.
///
/// It refuses a request without a viewer or with wrong ids, and gives the plugin each
/// id once. It passes the context of the viewer on as it is: the plugin decides what
/// the viewer may see. An answer with a record of another tenant, one that nobody
/// asked for or one that is there twice is refused as a whole.
#[domain_model]
pub struct DirectoryService {
    plugin: SelectedPlugin<Directory>,
}

impl DirectoryService {
    /// A directory that asks the plugin of `vendor`. See [`SelectedPlugin::new`].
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

    /// The users of one tenant that the viewer `ctx` may see.
    ///
    /// # Errors
    ///
    /// `Unauthenticated` without a viewer, `InvalidArgument` for wrong ids,
    /// `PermissionDenied` and `Unauthenticated` when the plugin says so, and those of
    /// [`SelectedPlugin::call`].
    #[tracing::instrument(skip_all, fields(operation = "get_users"))]
    pub async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let req = req.without_repeats();
        let asked = req.clone();
        self.plugin
            .call(
                Operation::GetUsers,
                valid,
                |plugin| async move { plugin.get_users(ctx, req).await },
                |answer| answer.check(&asked).map_err(InvalidRecord::as_str),
            )
            .await
    }

    /// The groups of one tenant that the viewer `ctx` may see.
    ///
    /// # Errors
    ///
    /// As [`Self::get_users`].
    #[tracing::instrument(skip_all, fields(operation = "get_groups"))]
    pub async fn get_groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let req = req.without_repeats();
        let asked = req.clone();
        self.plugin
            .call(
                Operation::GetGroups,
                valid,
                |plugin| async move { plugin.get_groups(ctx, req).await },
                |answer| answer.check(&asked).map_err(InvalidRecord::as_str),
            )
            .await
    }

    /// Whether a user belongs to a tenant, for a viewer who may verify that.
    ///
    /// # Errors
    ///
    /// As [`Self::get_users`]. No error is turned into `false`.
    #[tracing::instrument(skip_all, fields(operation = "is_user_in_tenant"))]
    pub async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        self.plugin
            .call(
                Operation::IsUserInTenant,
                require_viewer(&ctx).and_then(|()| req.validate()),
                |plugin| async move { plugin.is_user_in_tenant(ctx, req).await },
                |_| Ok(()),
            )
            .await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "directory_tests.rs"]
mod directory_tests;
