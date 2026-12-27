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
use types_registry_sdk::{PlatformTypesRegistryApi, TypesRegistryApi};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::idp::{UserOperationFailureExt, redact_provider_detail};
use crate::domain::metrics::{AM_DEPENDENCY_HEALTH, MetricKind, emit_metric};
use crate::domain::ports::metrics::{DependencyOp, DependencyOutcome, DependencyTarget};
use crate::domain::tenant::TenantContext;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::resolve::{resolve_active_tenant, resolve_tenant_for_cleanup};

/// The point reads that run at the same time, at most, for a caller that needs many
/// users.
pub(crate) const PARALLEL_READS: usize = 8;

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

    /// As [`Self::resolve_tenant`], for a task of AM itself that finishes what
    /// was started while the tenant was active.
    ///
    /// # Errors
    ///
    /// The errors of [`resolve_tenant_for_cleanup`].
    pub(crate) async fn resolve_tenant_for_cleanup(
        &self,
        types_registry: &dyn PlatformTypesRegistryApi,
        tenant_id: Uuid,
    ) -> Result<TenantContext, DomainError> {
        resolve_tenant_for_cleanup(&*self.tenants, types_registry, tenant_id).await
    }

    /// The user, or `None` when the tenant has no such user. Only the explicit
    /// "not found" of the provider is `None`. Every other failure is an error,
    /// because absence must never be guessed.
    ///
    /// A failure leaves a line in the log. The one about a record that cannot be
    /// vouched for names the user: the provider does not, and somebody has to
    /// correct the record.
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
        match self.read(ctx, tenant, user_id).await {
            Ok(user) => Ok(user),
            Err(PointReadFailure::AnotherRecord(returned)) => {
                tracing::warn!(
                    target: "am.user.audit",
                    tenant_id = %tenant_id,
                    requested_user_id = %user_id,
                    returned_user_id = %returned,
                    "get_user: provider returned a record with another id (plugin contract violation)"
                );
                Err(DomainError::Internal {
                    diagnostic: format!(
                        "get_user: provider returned user {returned} for requested user \
                         {user_id} (plugin contract violation)"
                    ),
                    cause: None,
                })
            }
            Err(PointReadFailure::Provider(
                failure @ IdpUserOperationFailure::InvalidRecord { .. },
            )) => {
                let (digest, len) = redact_provider_detail(failure.detail());
                tracing::error!(
                    target: "am.user.audit",
                    tenant_id = %tenant_id,
                    user_id = %user_id,
                    provider_detail_digest = digest,
                    provider_detail_len = len,
                    "the IdP has a record of this user that it cannot vouch for; its log says \
                     what to correct"
                );
                Err(PointReadFailure::Provider(failure).into_error())
            }
            Err(PointReadFailure::Provider(failure)) => Err(failure.into_domain_error(tenant_id)),
        }
    }

    /// As [`Self::find`], without a line in the log. For a caller that reads
    /// many users and reports the failures together. Every read is counted, also
    /// those of [`Self::find`], except one that the caller drops.
    ///
    /// # Errors
    ///
    /// [`PointReadFailure`] says what went wrong.
    pub(crate) async fn read(
        &self,
        ctx: &SecurityContext,
        tenant: &TenantContext,
        user_id: Uuid,
    ) -> Result<Option<IdpUser>, PointReadFailure> {
        let req = IdpGetUserRequest::new(IdpTenantContext::from(tenant), user_id);
        let read = match self.idp.get_user(ctx, &req).await {
            Ok(user) if user.id == user_id => Ok(Some(user)),
            Ok(user) => Err(PointReadFailure::AnotherRecord(user.id)),
            Err(IdpUserOperationFailure::NotFound { .. }) => Ok(None),
            Err(failure) => Err(PointReadFailure::Provider(failure)),
        };
        // That there is no such user is an answer too.
        let outcome = read
            .as_ref()
            .map_or_else(DependencyOutcome::from, |_| DependencyOutcome::SUCCESS);
        emit_metric(
            AM_DEPENDENCY_HEALTH,
            MetricKind::Counter,
            &[
                ("target", DependencyTarget::Idp.as_str()),
                ("op", DependencyOp::GetUser.as_str()),
                ("outcome", outcome.as_str()),
            ],
        );
        read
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

/// Why a point read gave neither a user nor the answer that there is none.
#[domain_model]
pub(crate) enum PointReadFailure {
    /// The text of the provider is in it. It must not reach a log line or an
    /// answer.
    Provider(IdpUserOperationFailure),
    /// The provider returned the record with this id and not the one that was
    /// asked for.
    AnotherRecord(Uuid),
}

impl PointReadFailure {
    /// A stable token for the log and for the metric.
    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Self::Provider(failure) => failure.as_metric_label(),
            Self::AnotherRecord(_) => "another_record",
        }
    }

    /// The error for a caller that leaves the line in the log itself. It has the
    /// kind of the failure and the digest of the text of the provider.
    pub(crate) fn into_error(self) -> DomainError {
        let kind = self.kind();
        let failure = match self {
            Self::Provider(failure) => failure,
            Self::AnotherRecord(returned) => {
                return DomainError::internal(format!(
                    "the identity provider returned user {returned} for the user (plugin contract \
                     violation)"
                ));
            }
        };
        let (digest, len) = redact_provider_detail(failure.detail());
        let text = format!(
            "the identity provider could not read the user: {kind} (detail redacted; \
             digest=0x{digest:016x} len={len})"
        );
        match failure {
            IdpUserOperationFailure::Unavailable { .. } => {
                DomainError::IdpUnavailable { detail: text }
            }
            _ => DomainError::internal(text),
        }
    }

    /// Whether the read of another user would fail in the same way at the
    /// moment.
    pub(crate) const fn concerns_every_user(&self) -> bool {
        matches!(
            self,
            Self::Provider(
                IdpUserOperationFailure::Unavailable { .. }
                    | IdpUserOperationFailure::UnsupportedOperation { .. }
            )
        )
    }
}
