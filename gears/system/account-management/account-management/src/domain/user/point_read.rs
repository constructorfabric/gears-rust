//! The verified read of one user of a tenant.
//!
//! [`UserPointRead`] is the only proof inside AM that a tenant has a user or
//! does not have it. A listing is none, because a provider may list fewer users
//! than the tenant has. The cost of the read does not depend on the size of the
//! tenant. There is no fallback to a listing: a provider without the point read
//! is reported as such.
//!
//! Nothing is checked about the caller. Whoever uses the read authorizes the
//! operation that it serves: a caller who may delete a user or add one to a
//! group need not be allowed to list users.

use std::sync::Arc;

use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpTenantContext, IdpUser, IdpUserOperationFailure,
};
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use types_registry_sdk::TypesRegistryApi;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::idp::UserOperationFailureExt;
use crate::domain::tenant::TenantContext;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::resolve::resolve_active_tenant;

/// Reads one user through [`IdpPluginClient::get_user`]. See the module docs.
#[domain_model]
#[derive(Clone)]
pub struct UserPointRead {
    tenants: Arc<dyn TenantRepo>,
    idp: Arc<dyn IdpPluginClient>,
    /// Resolves the tenant's mandatory type for the caller of the request.
    types_registry: Arc<dyn TypesRegistryApi>,
}

impl UserPointRead {
    #[must_use]
    pub fn new(
        tenants: Arc<dyn TenantRepo>,
        idp: Arc<dyn IdpPluginClient>,
        types_registry: Arc<dyn TypesRegistryApi>,
    ) -> Self {
        Self {
            tenants,
            idp,
            types_registry,
        }
    }

    /// What the provider must know about an active tenant that `scope` lets the
    /// caller see.
    ///
    /// # Errors
    ///
    /// The errors of [`resolve_active_tenant`].
    pub(crate) async fn resolve_tenant(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        tenant_id: Uuid,
    ) -> Result<TenantContext, DomainError> {
        resolve_active_tenant(&*self.tenants, &*self.types_registry, ctx, scope, tenant_id).await
    }

    /// The user, or `None` when the tenant has no such user. Only the explicit
    /// "not found" of the provider is `None`. Every other failure is an error,
    /// because absence must never be guessed.
    ///
    /// # Errors
    ///
    /// * [`DomainError::IdpUnavailable`] when the provider does not answer.
    /// * [`DomainError::UnsupportedOperation`] when it has no point read.
    /// * [`DomainError::Internal`] when it holds a record that it cannot vouch
    ///   for, or returned a record with another id.
    pub(crate) async fn find(
        &self,
        ctx: &SecurityContext,
        tenant: &TenantContext,
        user_id: Uuid,
    ) -> Result<Option<IdpUser>, DomainError> {
        let tenant_id = tenant.tenant_id;
        let req = IdpGetUserRequest::new(IdpTenantContext::from(tenant), user_id);
        match self.idp.get_user(ctx, &req).await {
            Ok(user) if user.id == user_id => Ok(Some(user)),
            Ok(user) => {
                tracing::warn!(
                    target: "am.user.audit",
                    tenant_id = %tenant_id,
                    requested_user_id = %user_id,
                    returned_user_id = %user.id,
                    "get_user: provider returned a record with another id (plugin contract violation)"
                );
                Err(DomainError::Internal {
                    diagnostic: format!(
                        "get_user: provider returned user {} for requested user {user_id} \
                         (plugin contract violation)",
                        user.id
                    ),
                    cause: None,
                })
            }
            Err(IdpUserOperationFailure::NotFound { .. }) => Ok(None),
            Err(failure) => Err(failure.into_domain_error(tenant_id)),
        }
    }

    /// As [`Self::find`], for a caller that needs the user.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserNotFound`] when the tenant has no such user. A user
    ///   of another tenant and an account that is no user give the same error.
    /// * The errors of [`Self::find`].
    pub(crate) async fn require(
        &self,
        ctx: &SecurityContext,
        tenant: &TenantContext,
        user_id: Uuid,
    ) -> Result<IdpUser, DomainError> {
        self.find(ctx, tenant, user_id)
            .await?
            .ok_or_else(|| DomainError::UserNotFound {
                detail: format!("user {user_id} not found in tenant {}", tenant.tenant_id),
                resource: user_id.to_string(),
            })
    }
}
