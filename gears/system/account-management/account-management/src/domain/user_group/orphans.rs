//! The report of links whose user is gone.
//!
//! A deletion through AM removes the links of the user. But the identity
//! provider can lose a user without AM, and a replica of a release before user
//! groups deletes one without a look at the links. Then the links stay, and an
//! account that gets the same id one day would have the access of the group.
//!
//! Each pass asks the provider about a few linked users. It starts at a random
//! id and goes once around. So in time it meets everybody, and no replica has to
//! know how far another one has come.
//!
//! That needs user ids that are spread over all UUIDs, as the random ones of
//! Keycloak are. Ids that begin with a time lie close together. Then nearly every
//! pass would start before the first of them and check the same users again. For
//! a provider with such ids a pass has to go on where the last one has ended.
//!
//! Nothing is removed. Only the explicit "not found" of the provider counts. A
//! failure ends the pass, because it says nothing about any user.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use types_registry_sdk::PlatformTypesRegistryApi;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{OrphanCheckOutcome, OrphanMetricsPort};
use crate::domain::system_actor::for_orphan_report;
use crate::domain::tenant::TenantContext;
use crate::domain::user::pending_deprovision::PendingDeprovisionRepo;
use crate::domain::user::point_read::UserPointRead;

/// A user of a tenant who is in at least one user group.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkedUser {
    pub tenant_id: Uuid,
    pub user_id: Uuid,
}

/// The read behind [`OrphanReport`].
#[async_trait]
pub trait LinkedUserRepo: Send + Sync {
    /// Up to `limit` linked users, each one once, whatever the number of the
    /// groups. They come in the order of their ids from `start` on, and after the
    /// last id from the first one on, up to `start`.
    ///
    /// A user whose deletion is recorded is not among them: the sweep of
    /// [`crate::domain::user::retirement`] looks after it.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn linked_users(&self, start: Uuid, limit: u64) -> Result<Vec<LinkedUser>, DomainError>;
}

/// See the module docs.
#[domain_model]
pub struct OrphanReport {
    links: Arc<dyn LinkedUserRepo>,
    deletions: Arc<dyn PendingDeprovisionRepo>,
    point_read: UserPointRead,
    /// Resolves the type of a tenant for AM itself: there is no caller.
    types_registry: Arc<dyn PlatformTypesRegistryApi>,
    metrics: Arc<dyn OrphanMetricsPort>,
    /// The most users of a pass. Zero turns the report off.
    batch: u32,
}

/// What a pass has found out so far.
#[domain_model]
#[derive(Default)]
struct Seen {
    present: u64,
    absent: Vec<LinkedUser>,
}

impl OrphanReport {
    #[must_use]
    pub fn new(
        links: Arc<dyn LinkedUserRepo>,
        deletions: Arc<dyn PendingDeprovisionRepo>,
        point_read: UserPointRead,
        types_registry: Arc<dyn PlatformTypesRegistryApi>,
        metrics: Arc<dyn OrphanMetricsPort>,
        batch: u32,
    ) -> Self {
        Self {
            links,
            deletions,
            point_read,
            types_registry,
            metrics,
            batch,
        }
    }

    /// One pass. It ends at `until` at the latest.
    pub async fn run(&self, until: Instant) {
        if self.batch == 0 {
            return;
        }
        let mut seen = Seen::default();
        let pass = tokio::time::timeout_at(until, self.check(&mut seen)).await;
        let failure = pass
            .unwrap_or_else(|_elapsed| Err("the time of the pass was over".to_owned()))
            .err();

        let absent = seen.absent.len() as u64;
        self.count(OrphanCheckOutcome::Present, seen.present);
        self.count(OrphanCheckOutcome::Absent, absent);
        self.count(OrphanCheckOutcome::Failed, failure.is_some().into());
        if absent > 0 {
            tracing::info!(
                target: "am.lifecycle",
                users = absent,
                "members of user groups do not exist in the identity provider any more; their \
                 links stay until somebody removes them"
            );
            tracing::debug!(
                target: "am.lifecycle",
                users = ?seen.absent,
                "the members of user groups that do not exist any more"
            );
        }
        if let Some(reason) = failure {
            tracing::warn!(
                target: "am.lifecycle",
                %reason,
                "the check for members of user groups that do not exist any more has stopped; a \
                 later pass starts elsewhere"
            );
        }
    }

    /// Ask about one user after the other. The error is the reason for the log
    /// why the pass ends before its last user.
    async fn check(&self, seen: &mut Seen) -> Result<(), String> {
        let users = self.links.linked_users(Uuid::new_v4(), self.batch.into());
        let users = users.await.map_err(|err| reason(&err))?;
        // Most deployments have few tenants, so a pass meets the same one often.
        let mut tenants = HashMap::new();
        for user in users {
            let tenant = match tenants.entry(user.tenant_id) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(self.tenant(user.tenant_id).await?),
            };
            let Some((ctx, tenant)) = tenant else {
                continue;
            };
            match self.exists(ctx, tenant, user).await? {
                Some(true) => seen.present += 1,
                Some(false) => seen.absent.push(user),
                None => {}
            }
        }
        Ok(())
    }

    /// What a question about a user of the tenant needs. `None` when the tenant
    /// was deleted meanwhile: the links go with it.
    async fn tenant(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<(SecurityContext, TenantContext)>, String> {
        let tenant = self
            .point_read
            .resolve_tenant_for_cleanup(&*self.types_registry, tenant_id)
            .await;
        match tenant {
            Ok(tenant) => Ok(Some((for_orphan_report(tenant_id), tenant))),
            Err(DomainError::NotFound { .. } | DomainError::Validation { .. }) => Ok(None),
            Err(err) => Err(reason(&err)),
        }
    }

    /// Whether the provider has the user. `None` when the user is being deleted
    /// and the links are about to go.
    async fn exists(
        &self,
        ctx: &SecurityContext,
        tenant: &TenantContext,
        user: LinkedUser,
    ) -> Result<Option<bool>, String> {
        let LinkedUser { tenant_id, user_id } = user;
        let found = self.point_read.read(ctx, tenant, user_id).await;
        // Without the text of the provider, which can name the user.
        let found = found.map_err(|failure| format!("identity provider: {}", failure.kind()))?;
        if found.is_some() {
            return Ok(Some(true));
        }
        // A deletion can have begun since the links were read. Its record comes
        // before the user goes, and outlives this pass.
        let deletion = self.deletions.find(tenant_id, user_id).await;
        let deletion = deletion.map_err(|err| reason(&err))?;
        Ok(deletion.is_none().then_some(false))
    }

    fn count(&self, outcome: OrphanCheckOutcome, number: u64) {
        if number > 0 {
            self.metrics.user_group_orphan_check(outcome, number);
        }
    }
}

fn reason(err: &DomainError) -> String {
    err.for_log().to_string()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "orphans_tests.rs"]
mod orphans_tests;
