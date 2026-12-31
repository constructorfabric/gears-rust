//! Queues as operators see them: what is in a queue, and a switch to stop
//! and restart its dispatch (PRD §5.19).

use std::sync::Arc;

use task_engine_sdk::{QueueHold, QueueInfo, StateCount, TaskState};
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};

use super::work::MESSAGE_MAX_CHARS;
use super::{DbProvider, retried};
use crate::config::TaskEngineConfig;
use crate::domain::authz::{Authorizer, QueueAction};
use crate::domain::catalog::{Catalog, CatalogError, QueueSettings};
use crate::domain::dispatch::DEFAULT_DOMAIN;
use crate::domain::error::DomainError;
use crate::domain::repos::{HoldChange, QueueStore};
use crate::domain::signals::Signals;

/// Most characters of the reason of a hold: the length of the column
/// that keeps it (`te_queue_holds.reason`).
pub const HOLD_REASON_MAX_CHARS: usize = 1024;

/// Reads queues, and holds and releases them.
#[domain_model]
pub struct QueueService<S: QueueStore + 'static> {
    db: Arc<DbProvider>,
    store: Arc<S>,
    catalog: Arc<dyn Catalog>,
    authorizer: Authorizer,
    config: Arc<TaskEngineConfig>,
    signals: Arc<Signals>,
    /// The time of the engine: the clock of the node, corrected by the
    /// clock of the database.
    clock: Arc<crate::domain::clock::Clock>,
}

impl<S: QueueStore + 'static> QueueService<S> {
    /// A service over the given store.
    #[must_use]
    pub fn new(
        db: Arc<DbProvider>,
        store: Arc<S>,
        catalog: Arc<dyn Catalog>,
        authorizer: Authorizer,
        config: Arc<TaskEngineConfig>,
        signals: Arc<Signals>,
    ) -> Self {
        Self {
            db,
            store,
            catalog,
            authorizer,
            config,
            signals,
            clock: Arc::new(crate::domain::clock::Clock::node()),
        }
    }

    /// The same service on the clock the other services of the node use
    /// ([`Clock`](crate::domain::clock::Clock)). Without it the service
    /// reads the clock of the node.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<crate::domain::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The queues of the platform, with the caller's tasks in each.
    ///
    /// # Errors
    ///
    /// [`DomainError::Denied`]; [`DomainError::Unavailable`] when the
    /// registry cannot be read.
    pub async fn list(&self, ctx: &SecurityContext) -> Result<Vec<QueueInfo>, DomainError> {
        let scope = self.authorizer.queue(ctx, QueueAction::Read, None).await?;
        let queues = self.catalog.queues(ctx).await.map_err(unavailable)?;
        let mut listed = Vec::with_capacity(queues.len());
        for queue in queues {
            listed.push(self.info(&queue, &scope).await?);
        }
        Ok(listed)
    }

    /// One queue, with the caller's tasks in it.
    ///
    /// # Errors
    ///
    /// [`DomainError::QueueNotFound`]; [`DomainError::Denied`].
    pub async fn get(&self, ctx: &SecurityContext, queue: &str) -> Result<QueueInfo, DomainError> {
        let settings = self.settings(ctx, queue).await?;
        let scope = self
            .authorizer
            .queue(ctx, QueueAction::Read, Some(&settings.id))
            .await?;
        self.info(&settings, &scope).await
    }

    /// Holds a queue: tasks still enter it, but no claim takes one until
    /// it is released. Tasks that run go on. Holding a held queue changes
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`DomainError::QueueNotFound`]; [`DomainError::Denied`] without the
    /// queue action `configure`; [`DomainError::OperatorTenantRequired`]
    /// for a caller of a tenant that is not an operator tenant
    /// (`queue_holds.operator_tenant_ids`);
    /// [`DomainError::Invalid`] for a reason that is too long.
    pub async fn hold(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, DomainError> {
        self.switch(ctx, queue, reason, true).await
    }

    /// Releases a held queue: its tasks are offered to workers again.
    /// Releasing a queue that is not held changes nothing.
    ///
    /// # Errors
    ///
    /// As [`QueueService::hold`].
    pub async fn release(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, DomainError> {
        self.switch(ctx, queue, reason, false).await
    }

    async fn switch(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
        hold: bool,
    ) -> Result<QueueInfo, DomainError> {
        // The reason of a hold is kept on the row of the queue; the reason
        // of a release goes to the history only.
        let most = if hold {
            HOLD_REASON_MAX_CHARS
        } else {
            MESSAGE_MAX_CHARS
        };
        if reason.chars().count() > most {
            return Err(DomainError::invalid(
                "reason",
                format!("must be at most {most} characters"),
            ));
        }
        let settings = self.settings(ctx, queue).await?;
        // No statement of a hold is run under this answer, so it is
        // decided here: the right must hold in the tenant the caller acts
        // in, and a "yes" for another tenant is not enough.
        self.authorizer
            .queue_allowed(
                ctx,
                QueueAction::Configure,
                &settings.id,
                ctx.subject_tenant_id(),
            )
            .await?;
        // The decision above is limited to the tenants of the caller, and
        // a hold stops the queue for every tenant. Only a subject of an
        // operator tenant of the deployment may do that (DESIGN §3.3
        // Authorization Model, *Queue hold*). It is asked after the
        // decision point, so a caller without `configure` learns nothing
        // about the operator tenants.
        let operators = &self.config.queue_holds.operator_tenant_ids;
        if !operators.contains(&ctx.subject_tenant_id()) {
            tracing::info!(
                queue = %settings.id,
                operator_tenants = operators.len(),
                "a queue hold or release was refused: the caller may configure queues \
                 and is of no operator tenant (queue_holds.operator_tenant_ids)"
            );
            return Err(DomainError::OperatorTenantRequired);
        }
        let scope = self
            .authorizer
            .queue(ctx, QueueAction::Read, Some(&settings.id))
            .await?;
        let change = HoldChange {
            queue_id: settings.uuid,
            queue: settings.id.clone(),
            reason,
            subject: ctx.subject_id(),
            tenant_id: ctx.subject_tenant_id(),
            now: self.clock.now(),
        };
        let changed = retried(|| {
            let store = Arc::clone(&self.store);
            let change = change.clone();
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    // A hold belongs to the queue, not to a tenant. Its
                    // event is written in the tenant of the caller, under
                    // a scope of that tenant alone.
                    let own = AccessScope::for_tenant(change.tenant_id);
                    let changed = if hold {
                        store.hold(tx, &own, &change).await
                    } else {
                        store.release(tx, &own, &change).await
                    };
                    changed.map_err(DomainError::from)
                })
            })
        })
        .await?;
        if changed && !hold {
            self.signals.task_ready(settings.uuid);
        }
        self.info(&settings, &scope).await
    }

    async fn settings(
        &self,
        ctx: &SecurityContext,
        queue: &str,
    ) -> Result<Arc<QueueSettings>, DomainError> {
        match self.catalog.queue(ctx, queue).await {
            Ok(settings) => Ok(settings),
            Err(error @ CatalogError::Unavailable(_)) => Err(unavailable(error)),
            Err(_) => Err(DomainError::QueueNotFound(queue.to_owned())),
        }
    }

    async fn info(
        &self,
        queue: &QueueSettings,
        scope: &AccessScope,
    ) -> Result<QueueInfo, DomainError> {
        let conn = self.db.conn()?;
        let counts = self.store.states(&conn, scope, queue.uuid).await?;
        let hold = self.store.hold_of(&conn, queue.uuid).await?;
        let count_of = |wanted: &[TaskState]| {
            counts
                .iter()
                .filter(|(state, _)| wanted.contains(state))
                .map(|(_, count)| *count)
                .sum()
        };
        let tenant_depth = self.config.queue_depth.tenant_max_queue_depth;
        Ok(QueueInfo {
            id: queue.id.clone(),
            kind: queue.kind,
            order: queue.order,
            depth: count_of(&[TaskState::Queued]),
            running: count_of(&[TaskState::Claimed, TaskState::Running]),
            max_concurrency: queue.global_concurrency_limit,
            max_concurrency_per_tenant: queue.per_tenant_concurrency_limit,
            max_depth: queue.max_queue_depth,
            max_depth_per_tenant: (tenant_depth > 0).then_some(tenant_depth),
            states: counts
                .iter()
                .map(|(state, count)| StateCount {
                    state: *state,
                    count: *count,
                })
                .collect(),
            hold: hold.map(|hold| QueueHold {
                held_at: hold.held_at,
                held_by: hold.held_by,
                reason: hold.reason,
            }),
            domains: vec![DEFAULT_DOMAIN.to_owned()],
        })
    }
}

fn unavailable(_: CatalogError) -> DomainError {
    DomainError::Unavailable("the types registry".to_owned())
}

#[cfg(test)]
#[path = "queues_tests.rs"]
mod queues_tests;
