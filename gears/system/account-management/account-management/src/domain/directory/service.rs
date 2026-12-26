//! `DirectoryService`: the users, the groups and the tenant of a user, as one
//! viewer may see them.
//!
//! Contract: `docs/user-groups/features/feature-identity-directory.md`. Other gears
//! ask the Identity Resolver, and [`crate::identity_plugin`] answers there with this
//! service.
//!
//! Every question goes the same way:
//!
//! 1. The policy decides on the action in the tenant, before anything is read.
//! 2. The tenant must be active and in the scope of the viewer.
//! 3. The users come from the identity provider, with one point read for each. The
//!    groups come from the database, and the scope of the viewer filters them.
//!
//! A tenant that is not there, one that is not active and one that the viewer may
//! not see give the same refusal, [`DomainError::CrossTenantDenied`]. Otherwise the
//! error would say which tenants there are.
//!
//! A record that is not in the answer is missing or hidden, and nothing else. So one
//! failed read fails the whole question.
//!
//! For a question that fails the service leaves one line in the log, with the tenant,
//! the number of ids, the kind of the failure and the reason. It is a warning for an
//! outage and an error for everything else. Nothing about a user is in it. A refusal
//! leaves none.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use account_management_sdk::{IdpUser, IdpUserOperationFailure};
use authz_resolver_sdk::PolicyEnforcer;
use futures::stream::{self, StreamExt, TryStreamExt};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::authz::authz_scope;
use crate::domain::error::DomainError;
use crate::domain::tenant::TenantContext;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user::point_read::{PARALLEL_READS, PointReadFailure, UserPointRead};
use crate::domain::user::service as user;
use crate::domain::user_group::model::UserGroupModel;
use crate::domain::user_group::repo::UserGroupRepo;
use crate::domain::user_group::service::{pep as group_pep, require_active_tenant};

/// The time for one question, from the policy to the last read. It is below the five
/// seconds that the Identity Resolver waits by default, so that AM ends the question
/// and says why.
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(4);

/// Answers the questions of a viewer about users and groups. See the module docs.
#[domain_model]
pub struct DirectoryService {
    users: UserPointRead,
    tenants: Arc<dyn TenantRepo>,
    groups: Arc<dyn UserGroupRepo>,
    enforcer: PolicyEnforcer,
}

impl DirectoryService {
    #[must_use]
    pub fn new(
        users: UserPointRead,
        tenants: Arc<dyn TenantRepo>,
        groups: Arc<dyn UserGroupRepo>,
        enforcer: PolicyEnforcer,
    ) -> Self {
        Self {
            users,
            tenants,
            groups,
            enforcer,
        }
    }

    /// The users of the tenant with these ids, each one once. A user whom the
    /// identity provider does not know there is left out.
    ///
    /// The policy decides about the tenant and not about a single user, so a viewer
    /// sees all users of the tenant or none.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the viewer may not list the users of
    ///   this tenant, or there is no such active tenant.
    /// * [`DomainError::RegistryRefusedCaller`] with `Unauthenticated` when the types
    ///   registry does not accept the credential of the viewer.
    /// * [`DomainError::ServiceUnavailable`] and [`DomainError::IdpUnavailable`] when
    ///   a later question can have an answer.
    /// * [`DomainError::Internal`] when the identity provider has no point read or has
    ///   a record that it cannot vouch for, and for a database error that AM cannot
    ///   classify.
    pub async fn users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_ids: BTreeSet<Uuid>,
    ) -> Result<Vec<IdpUser>, DomainError> {
        let asked = user_ids.len();
        let answer = async {
            let action = user::pep::actions::LIST;
            let tenant = self.tenant_with_users(ctx, action, tenant_id).await?;
            let read = |user_id| self.users.read(ctx, &tenant, user_id);
            let mut reads = stream::iter(user_ids)
                .map(read)
                .buffer_unordered(PARALLEL_READS);
            let mut found = Vec::with_capacity(asked);
            // The first failure ends the question and drops the reads that still run.
            while let Some(user) = reads.try_next().await? {
                found.extend(user);
            }
            Ok(found)
        };
        in_time("get_users", tenant_id, asked, answer).await
    }

    /// The groups of the tenant with these ids that the viewer may see, in any state.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the viewer may not read groups of
    ///   this tenant, or there is no such active tenant.
    /// * [`DomainError::ServiceUnavailable`] when a later question can have an answer.
    /// * [`DomainError::Internal`] when a stored group cannot be read.
    pub async fn groups(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_ids: BTreeSet<Uuid>,
    ) -> Result<Vec<UserGroupModel>, DomainError> {
        let answer = async {
            let scope = authz_scope(
                &self.enforcer,
                ctx,
                &group_pep::USER_GROUP,
                group_pep::actions::READ,
                tenant_id,
                None,
                |request| request,
            )
            .await
            .map_err(Failure::because("policy"))?;
            // Without it an unknown tenant would be an empty answer for a viewer
            // whose scope covers more than one tenant.
            require_active_tenant(&*self.tenants, &scope, tenant_id)
                .await
                .map_err(Failure::of_tenant)?;
            let groups = self.groups.find_many(&scope, tenant_id, &group_ids).await;
            groups.map_err(Failure::because("database"))
        };
        in_time("get_groups", tenant_id, group_ids.len(), answer).await
    }

    /// Whether the identity provider has the user in the tenant now. Only its
    /// explicit "not found" is `false`.
    ///
    /// The answer says whether a person exists. So it needs a right of its own, and
    /// the refusal comes before anybody looks for the user.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::users`], with the right to verify the tenant of a user.
    pub async fn is_user_in_tenant(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<bool, DomainError> {
        let answer = async {
            let action = user::pep::actions::TENANT_VERIFY;
            let tenant = self.tenant_with_users(ctx, action, tenant_id).await?;
            Ok(self.users.read(ctx, &tenant, user_id).await?.is_some())
        };
        in_time("is_user_in_tenant", tenant_id, 1, answer).await
    }

    /// The tenant, if the viewer may do `action` with its users.
    async fn tenant_with_users(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
    ) -> Result<TenantContext, Failure> {
        let scope = user::authorize(&self.enforcer, ctx, action, tenant_id)
            .await
            .map_err(Failure::because("policy"))?;
        let tenant = self.users.resolve_tenant(ctx, &scope, tenant_id).await;
        tenant.map_err(Failure::of_tenant)
    }
}

/// Wait for the answer to a question until [`TIME_LIMIT`] is used up, and leave a line
/// if there is none. Dropping `answer` drops the reads in it.
async fn in_time<T>(
    question: &'static str,
    tenant_id: Uuid,
    asked: usize,
    answer: impl Future<Output = Result<T, Failure>>,
) -> Result<T, DomainError> {
    let Failure { kind, error } = match tokio::time::timeout(TIME_LIMIT, answer).await {
        Ok(Ok(answer)) => return Ok(answer),
        Ok(Err(failure)) => failure,
        Err(_elapsed) => {
            let late = "the users or groups could not be read in time";
            Failure::because("budget")(DomainError::service_unavailable(late))
        }
    };
    let reason = error.for_log();
    if is_outage(&error) {
        tracing::warn!(
            target: "am.domain",
            question,
            %tenant_id,
            asked,
            failure = kind,
            %reason,
            "a question of a viewer about users or groups has no answer"
        );
    } else if !is_about_the_viewer(&error) {
        tracing::error!(
            target: "am.domain",
            question,
            %tenant_id,
            asked,
            failure = kind,
            %reason,
            "a question of a viewer about users or groups has no answer, and asking again may \
             not help"
        );
    }
    Err(*error)
}

/// Whether a later question can have an answer.
fn is_outage(err: &DomainError) -> bool {
    use DomainError::{IdpUnavailable, ServiceUnavailable};
    matches!(err, IdpUnavailable { .. } | ServiceUnavailable { .. })
}

/// Whether the viewer may not have an answer. That is no failure.
fn is_about_the_viewer(err: &DomainError) -> bool {
    use DomainError::{CrossTenantDenied, RegistryRefusedCaller};
    matches!(err, CrossTenantDenied { .. } | RegistryRefusedCaller(_))
}

/// Why a question has no answer: the kind of the failure for the log, and the error.
#[domain_model]
struct Failure {
    kind: &'static str,
    error: Box<DomainError>,
}

impl Failure {
    fn because(kind: &'static str) -> impl FnOnce(DomainError) -> Self {
        move |error| Self {
            kind,
            error: Box::new(error),
        }
    }

    /// The tenant cannot be used. The viewer must not learn why it is so, except when
    /// their credential is not accepted.
    fn of_tenant(err: DomainError) -> Self {
        let refused = matches!(
            err,
            DomainError::NotFound { .. }
                | DomainError::Validation { .. }
                | DomainError::RegistryRefusedCaller(CanonicalError::PermissionDenied { .. })
        );
        let err = if refused {
            DomainError::CrossTenantDenied {
                cause: Some(Box::new(err)),
            }
        } else {
            err
        };
        Self::because("tenant")(err)
    }
}

/// The text of the provider stays behind, because it can name the user. No failure of
/// the provider is about the credential of the viewer: it does not tell that apart.
impl From<PointReadFailure> for Failure {
    fn from(failure: PointReadFailure) -> Self {
        let kind = failure.kind();
        let error = match failure {
            PointReadFailure::Provider(IdpUserOperationFailure::Unavailable { .. }) => {
                DomainError::IdpUnavailable {
                    detail: "the identity provider did not answer".to_owned(),
                }
            }
            // It fails in the same way next time.
            _ => DomainError::internal("the identity provider could not read a user"),
        };
        Self::because(kind)(error)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
