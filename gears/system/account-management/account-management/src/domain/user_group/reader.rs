//! `UserGroupReader`: what authorization asks AM about user groups.
//!
//! Contract: `docs/user-groups/features/feature-trusted-reads.md`, and
//! [`PlatformUserGroupReadApi`] for the callers.
//!
//! The caller decides about access, so nobody checks here what it may see, and
//! an answer that is wrong or shortened changes who has access. Everything but a
//! complete answer is an error.
//!
//! The reader has the database and the grant mode of this process, and nothing
//! else. Another gear that it asked could need this answer first.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserGroupId, UserRef};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{
    DependencyMetricsPort, DependencyOp, DependencyOutcome, DependencyTarget,
};
use crate::domain::user_group::grants::{
    GrantAuthority, GrantMode, StoredGrantMode, demand_stored_mode,
};
use crate::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use crate::domain::user_group::model::UserGroupState;

/// The reads behind [`UserGroupReader`]. Each one is a single statement on the
/// primary database.
#[async_trait]
pub trait MembershipReadRepo: Send + Sync {
    /// The groups of the user in the tenant, whatever their state is. At most
    /// `limit` ids, in the order of the id.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        limit: u64,
    ) -> Result<Vec<Uuid>, DomainError>;

    /// The stored grant mode and the state of the group in the tenant, both at
    /// the same moment. Without a stored mode there is no state either.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn principal(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<(Option<StoredGrantMode>, Option<UserGroupState>), DomainError>;
}

/// AM's own [`PlatformUserGroupReadApi`].
#[domain_model]
pub struct UserGroupReader {
    memberships: Arc<dyn MembershipReadRepo>,
    grants: Arc<dyn GrantAuthority>,
    /// The time limit of one call, with the wait for a connection.
    timeout: Duration,
    metrics: Arc<dyn DependencyMetricsPort>,
}

impl UserGroupReader {
    #[must_use]
    pub fn new(
        memberships: Arc<dyn MembershipReadRepo>,
        grants: Arc<dyn GrantAuthority>,
        timeout: Duration,
        metrics: Arc<dyn DependencyMetricsPort>,
    ) -> Self {
        Self {
            memberships,
            grants,
            timeout,
            metrics,
        }
    }

    async fn direct_group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<UserGroupId>, DomainError> {
        self.grants.demand_accepted()?;
        // Not the maximum that this process is configured with: while a higher
        // one is rolled out, another replica already accepts more groups, and
        // here the user would lose all access.
        let ceiling = u64::from(MAX_GROUPS_PER_USER);
        let groups = self
            .memberships
            .group_ids(tenant_id, user_id, ceiling + 1)
            .await?;
        if groups.len() as u64 > ceiling {
            tracing::error!(
                %tenant_id,
                ceiling,
                "a user is in more groups of the tenant than account management supports, and \
                 the groups of this user cannot be read until some links are removed"
            );
            return Err(DomainError::internal(
                "a user is in more user groups than supported",
            ));
        }
        Ok(groups.into_iter().map(UserGroupId).collect())
    }

    async fn can_get_a_role(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        self.grants.demand_accepted()?;
        let (stored, group) = self.memberships.principal(tenant_id, group_id).await?;
        let mode = self.grants.mode();
        demand_stored_mode(mode, stored, tenant_id)?;
        Ok(mode == GrantMode::Required && group == Some(UserGroupState::Active))
    }

    /// Wait for the answer to a question until the time is up, and count how it
    /// ended. Dropping `answer` gives its connection back to the pool, as soon
    /// as the database has ended the statement.
    async fn ask<T>(
        &self,
        question: DependencyOp,
        answer: impl Future<Output = Result<T, DomainError>>,
    ) -> Result<T, CanonicalError> {
        let answer = tokio::time::timeout(self.timeout, answer).await;
        let outcome = match &answer {
            Ok(Ok(_)) => DependencyOutcome::ANSWERED,
            Ok(Err(DomainError::ServiceUnavailable { .. })) => DependencyOutcome::UNAVAILABLE,
            Ok(Err(_)) => DependencyOutcome::INCONSISTENT,
            Err(_elapsed) => DependencyOutcome::TIMEOUT,
        };
        self.metrics
            .dependency_health(question, DependencyTarget::UserGroupReader, Some(outcome));
        let answer = answer.unwrap_or_else(|_elapsed| {
            tracing::warn!(
                question = question.as_str(),
                limit_ms = self.timeout.as_millis(),
                "the user groups could not be read in time, and authorization gets no answer"
            );
            Err(DomainError::service_unavailable(
                "the user groups could not be read in time",
            ))
        });
        answer.map_err(CanonicalError::from)
    }
}

#[async_trait]
impl PlatformUserGroupReadApi for UserGroupReader {
    async fn get_direct_group_ids(
        &self,
        _ctx: &PlatformSecurityContext,
        subject: UserRef,
    ) -> Result<Vec<UserGroupId>, CanonicalError> {
        let groups = self.direct_group_ids(subject.tenant_id.0, subject.user_id.0);
        self.ask(DependencyOp::GetDirectGroupIds, groups).await
    }

    async fn validate_group_principal(
        &self,
        _ctx: &PlatformSecurityContext,
        tenant_id: TenantId,
        group_id: UserGroupId,
    ) -> Result<bool, CanonicalError> {
        let answer = self.can_get_a_role(tenant_id.0, group_id.0);
        self.ask(DependencyOp::ValidateGroupPrincipal, answer).await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "reader_tests.rs"]
mod reader_tests;
