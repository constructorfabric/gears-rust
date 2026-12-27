//! What the answers about the users of a tenant have in common, when they are for
//! one viewer: the check whether the viewer may see them, and the reason why there is
//! no answer.
//!
//! The names on a page of members and the questions of the Identity Resolver both go
//! through [`tenant_with_users`], and their lines in the log have the same tokens for
//! the kind of a failure.

use authz_resolver_sdk::PolicyEnforcer;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::TenantContext;
use crate::domain::user::point_read::{PointReadFailure, UserPointRead};
use crate::domain::user::service::authorize;

/// What has failed. The field `failure` of a line in the log.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The policy could not decide, or it has refused.
    Policy,
    /// The tenant could not be resolved.
    Tenant,
    /// The groups could not be read.
    Database,
    /// The time for the answer is used up.
    Budget,
    /// A read at the identity provider, see [`PointReadFailure::kind`].
    Provider(&'static str),
}

impl FailureKind {
    /// The token in the log.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Tenant => "tenant",
            Self::Database => "database",
            Self::Budget => "budget",
            Self::Provider(kind) => kind,
        }
    }
}

impl From<&PointReadFailure> for FailureKind {
    fn from(failure: &PointReadFailure) -> Self {
        Self::Provider(failure.kind())
    }
}

/// Why a viewer gets no answer.
#[domain_model]
pub struct Failure {
    /// Which step has failed.
    pub kind: FailureKind,
    /// The error of that step.
    pub error: Box<DomainError>,
}

impl Failure {
    /// For `map_err`: the error of the step `kind`.
    pub fn because(kind: FailureKind) -> impl FnOnce(DomainError) -> Self {
        move |error| Self {
            kind,
            error: Box::new(error),
        }
    }
}

/// The tenant, if the viewer in `ctx` may do `action` with its users. These are the
/// checks of [`UserService::get_user`](crate::domain::user::service::UserService::get_user).
///
/// # Errors
///
/// [`FailureKind::Policy`] or [`FailureKind::Tenant`].
pub async fn tenant_with_users(
    users: &UserPointRead,
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    action: &str,
    tenant_id: Uuid,
) -> Result<TenantContext, Failure> {
    let scope = authorize(enforcer, ctx, action, tenant_id)
        .await
        .map_err(Failure::because(FailureKind::Policy))?;
    users
        .resolve_tenant(ctx, &scope, tenant_id)
        .await
        .map_err(Failure::because(FailureKind::Tenant))
}
