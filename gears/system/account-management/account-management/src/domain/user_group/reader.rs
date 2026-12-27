//! `UserGroupReader`: the direct groups of a user and the state of a group,
//! straight from the primary database.
//!
//! Contract: `docs/user-groups/features/feature-trusted-reads.md`. Authorization
//! asks the Identity Resolver, and [`crate::identity_plugin`] answers there with
//! this reader.
//!
//! Nobody checks here what a caller may see, and an answer that is wrong or
//! shortened changes who has access. Everything but a complete answer is an
//! error.
//!
//! The reader has the database and the grant mode of this process, and nothing
//! else. Another gear that it asked could need this answer first.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use toolkit_macros::domain_model;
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

/// What the reader says about a group that the tenant has.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownGroup {
    pub state: UserGroupState,
    /// Whether the grant mode is `required`: AM adds a member to the group only
    /// after the grant authority has allowed it. The mode is one for the whole
    /// deployment, so all groups have the same value, in every state.
    pub role_assignable: bool,
}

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
    /// the same moment. `None` without a stored mode, and no state when the tenant has
    /// no such group.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn mode_and_state(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<(StoredGrantMode, Option<UserGroupState>)>, DomainError>;
}

/// Answers questions about user groups without a check of the caller.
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

    /// Every group that the user is a member of in the tenant, whatever its state
    /// is, each one once.
    ///
    /// # Errors
    ///
    /// Any error: the groups are not known.
    /// [`DomainError::ServiceUnavailable`] when a later call can succeed: the
    /// grant mode is not accepted yet, or the database is down or too slow.
    pub async fn direct_group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError> {
        let groups = self.read_group_ids(tenant_id, user_id);
        self.ask(DependencyOp::GetDirectGroupIds, tenant_id, groups)
            .await
    }

    /// The group of the tenant, or `None` when the tenant has no group with this
    /// id.
    ///
    /// # Errors
    ///
    /// Any error: nothing is known about the group. As for
    /// [`Self::direct_group_ids`], and [`DomainError::ServiceUnavailable`] also
    /// while another grant mode is stored than the one of this process.
    pub async fn group_state(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<KnownGroup>, DomainError> {
        let group = self.read_group(tenant_id, group_id);
        self.ask(DependencyOp::GetGroupState, tenant_id, group)
            .await
    }

    async fn read_group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError> {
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
            return Err(DomainError::internal(format!(
                "a user is in more than {ceiling} user groups of the tenant, and they cannot be \
                 read until some links are removed"
            )));
        }
        Ok(groups)
    }

    async fn read_group(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<KnownGroup>, DomainError> {
        self.grants.demand_accepted()?;
        let stored = self.memberships.mode_and_state(tenant_id, group_id).await?;
        let mode = self.grants.mode();
        demand_stored_mode(mode, stored.map(|(mode, _)| mode), tenant_id)?;
        let state = stored.and_then(|(_, state)| state);
        Ok(state.map(|state| KnownGroup {
            state,
            role_assignable: mode == GrantMode::Required,
        }))
    }

    /// Wait for the answer to a question until the time is up, and count how it
    /// ended. Dropping `answer` gives its connection back to the pool, as soon
    /// as the database has ended the statement.
    ///
    /// The log has the reason of every `inconsistent` answer, because nobody who
    /// asks gets it. Such an answer comes back each time, until somebody has
    /// repaired the cause.
    async fn ask<T>(
        &self,
        question: DependencyOp,
        tenant_id: Uuid,
        answer: impl Future<Output = Result<T, DomainError>>,
    ) -> Result<T, DomainError> {
        let answer = tokio::time::timeout(self.timeout, answer).await;
        let outcome = match &answer {
            Ok(Ok(_)) => DependencyOutcome::SUCCESS,
            Ok(Err(DomainError::ServiceUnavailable { .. })) => DependencyOutcome::UNAVAILABLE,
            Ok(Err(err)) => {
                tracing::error!(
                    target: "am.domain",
                    question = question.as_str(),
                    %tenant_id,
                    reason = %err.for_log(),
                    "a question about user groups has no answer, and asking again may not help"
                );
                DependencyOutcome::INCONSISTENT
            }
            Err(_elapsed) => DependencyOutcome::TIMEOUT,
        };
        self.metrics
            .dependency_health(question, DependencyTarget::UserGroupReader, Some(outcome));
        answer.unwrap_or_else(|_elapsed| {
            tracing::warn!(
                target: "am.domain",
                question = question.as_str(),
                %tenant_id,
                limit_ms = self.timeout.as_millis(),
                "the user groups could not be read in time, and authorization gets no answer"
            );
            Err(DomainError::service_unavailable(
                "the user groups could not be read in time",
            ))
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "reader_tests.rs"]
mod reader_tests;
