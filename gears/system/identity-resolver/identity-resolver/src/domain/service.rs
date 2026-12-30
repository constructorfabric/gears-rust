//! What one viewer may see of users, from the selected plugin.

use std::sync::Arc;
use std::time::Duration;

use identity_resolver_sdk::{
    GetUsersRequest, GetUsersResponse, InvalidRecord, IsUserInTenantRequest,
    IsUserInTenantResponse, require_viewer,
};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use super::plugin::SelectedPlugin;
use super::ports::{Operation, ResolverMetrics};

/// The identity resolver behind both bindings.
///
/// It refuses a request without a viewer or with wrong ids, and gives the plugin each
/// id once. It passes the context of the viewer on as it is: the plugin decides what
/// the viewer may see. An answer with a record of another tenant, one that nobody
/// asked for or one that is there twice is refused as a whole.
#[domain_model]
pub struct Service {
    plugin: SelectedPlugin,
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
#[path = "service_tests.rs"]
mod service_tests;
