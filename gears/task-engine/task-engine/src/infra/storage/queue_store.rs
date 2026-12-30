//! [`QueueStore`] over the gear's database.

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::{TaskEventType, TaskState};
use toolkit_db::secure::{DBRunner, ScopeError, SecureEntityExt, SecureInsertExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::{queue_hold, task_state};
use super::event_log::EventLog;
use crate::config::TaskEngineConfig;
use crate::domain::authz::untenanted_scope;
use crate::domain::events::{Actor, NewEvent};
use crate::domain::publication::timestamp;
use crate::domain::repos::{HoldChange, HoldRecord, QueueStore, StoreError};
use crate::infra::publisher::Events;

/// The states an unfinished task can be in.
const UNFINISHED: [TaskState; 7] = [
    TaskState::Scheduled,
    TaskState::Queued,
    TaskState::Claimed,
    TaskState::Running,
    TaskState::Waiting,
    TaskState::Paused,
    TaskState::Blocked,
];

/// [`QueueStore`] over the gear's database.
#[derive(Debug, Clone)]
pub struct SqlQueueStore {
    log: EventLog,
}

impl SqlQueueStore {
    /// A store that follows the configuration.
    #[must_use]
    pub fn new(config: &TaskEngineConfig) -> Self {
        Self::with_events(config, Events::none())
    }

    /// A store that follows the configuration and sends its events to
    /// `events`.
    #[must_use]
    pub fn with_events(config: &TaskEngineConfig, events: Events) -> Self {
        Self {
            log: EventLog::with_events(config, events),
        }
    }

    async fn row<C: DBRunner>(
        conn: &C,
        queue_id: Uuid,
    ) -> Result<Option<queue_hold::Model>, StoreError> {
        Ok(queue_hold::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(Condition::all().add(queue_hold::Column::QueueId.eq(queue_id)))
            .one(conn)
            .await?)
    }

    /// Makes the row of a queue if it has none. The row is made once and
    /// kept: it carries the time the queue was held in all.
    ///
    /// Two callers can come here at once. The insert leaves a row that is
    /// there alone and reports no error: an insert that fails would end
    /// the whole transaction of the caller on `PostgreSQL`.
    async fn ensure_row<C: DBRunner>(conn: &C, queue_id: Uuid) -> Result<(), StoreError> {
        let row = queue_hold::ActiveModel {
            queue_id: Set(queue_id),
            reason: Set(None),
            held_by: Set(None),
            held_by_tenant_id: Set(None),
            held_at: Set(None),
            until: Set(None),
            held_total_ms: Set(0),
        };
        let inserted = queue_hold::Entity::insert(row.clone())
            .secure()
            .scope_with_model(&untenanted_scope(), &row)?
            .on_conflict_raw(
                OnConflict::column(queue_hold::Column::QueueId)
                    .do_nothing_on([queue_hold::Column::QueueId])
                    .to_owned(),
            )
            .exec(conn)
            .await;
        match inserted {
            // `RecordNotInserted`: the row was there already.
            Ok(_) | Err(ScopeError::Db(DbErr::RecordNotInserted)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn note<C: DBRunner>(
        &self,
        conn: &C,
        own: &AccessScope,
        change: &HoldChange,
        event_type: TaskEventType,
        held_since: Option<time::OffsetDateTime>,
    ) -> Result<(), StoreError> {
        self.log
            .append(
                conn,
                own,
                NewEvent {
                    task_id: None,
                    tenant_id: change.tenant_id,
                    event_type,
                    actor: Actor::Subject(change.subject),
                    data: json!({
                        "queue_id": change.queue_id,
                        "queue": change.queue,
                        "reason": change.reason,
                        "held_since": held_since.map(timestamp),
                    }),
                    at: change.now,
                },
            )
            .await?;
        Ok(())
    }
}

#[async_trait]
impl QueueStore for SqlQueueStore {
    async fn hold_of<C: DBRunner>(
        &self,
        conn: &C,
        queue_id: Uuid,
    ) -> Result<Option<HoldRecord>, StoreError> {
        let Some(row) = Self::row(conn, queue_id).await? else {
            return Ok(None);
        };
        Ok(row.held_at.map(|held_at| HoldRecord {
            held_at,
            held_by: row
                .held_by
                .as_deref()
                .and_then(|subject| Uuid::parse_str(subject).ok())
                .unwrap_or_default(),
            reason: row.reason.unwrap_or_default(),
        }))
    }

    async fn hold<C: DBRunner>(
        &self,
        conn: &C,
        own: &AccessScope,
        change: &HoldChange,
    ) -> Result<bool, StoreError> {
        use queue_hold::Column;

        Self::ensure_row(conn, change.queue_id).await?;
        let held = queue_hold::Entity::update_many()
            .col_expr(Column::HeldAt, Expr::value(Some(change.now)))
            .col_expr(
                Column::HeldBy,
                Expr::value(Some(change.subject.to_string())),
            )
            .col_expr(Column::HeldByTenantId, Expr::value(Some(change.tenant_id)))
            .col_expr(Column::Reason, Expr::value(Some(change.reason.clone())))
            .col_expr(
                Column::Until,
                Expr::value(Option::<time::OffsetDateTime>::None),
            )
            .filter(
                Condition::all()
                    .add(Column::QueueId.eq(change.queue_id))
                    .add(Column::HeldAt.is_null()),
            )
            .secure()
            .scope_with(&untenanted_scope())
            .exec(conn)
            .await?;
        if held.rows_affected == 0 {
            return Ok(false);
        }
        self.note(conn, own, change, TaskEventType::QueueHeld, None)
            .await?;
        Ok(true)
    }

    async fn release<C: DBRunner>(
        &self,
        conn: &C,
        own: &AccessScope,
        change: &HoldChange,
    ) -> Result<bool, StoreError> {
        use queue_hold::Column;

        let Some(row) = Self::row(conn, change.queue_id).await? else {
            return Ok(false);
        };
        let Some(held_at) = row.held_at else {
            return Ok(false);
        };
        let held_ms =
            i64::try_from((change.now - held_at).whole_milliseconds().max(0)).unwrap_or(i64::MAX);
        let released = queue_hold::Entity::update_many()
            .col_expr(
                Column::HeldAt,
                Expr::value(Option::<time::OffsetDateTime>::None),
            )
            .col_expr(Column::HeldBy, Expr::value(Option::<String>::None))
            .col_expr(Column::HeldByTenantId, Expr::value(Option::<Uuid>::None))
            .col_expr(Column::Reason, Expr::value(Option::<String>::None))
            .col_expr(
                Column::HeldTotalMs,
                Expr::value(row.held_total_ms.saturating_add(held_ms)),
            )
            .filter(
                Condition::all()
                    .add(Column::QueueId.eq(change.queue_id))
                    .add(Column::HeldAt.eq(held_at)),
            )
            .secure()
            .scope_with(&untenanted_scope())
            .exec(conn)
            .await?;
        if released.rows_affected == 0 {
            return Ok(false);
        }
        self.note(
            conn,
            own,
            change,
            TaskEventType::QueueReleased,
            Some(held_at),
        )
        .await?;
        Ok(true)
    }

    async fn states<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
    ) -> Result<Vec<(TaskState, u64)>, StoreError> {
        use task_state::Column;

        let mut counts = Vec::new();
        for state in UNFINISHED {
            let Some(code) = state.code() else {
                continue;
            };
            let count = task_state::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(
                    Condition::all()
                        .add(Column::QueueId.eq(queue_id))
                        .add(Column::StateCode.eq(i16::from(code))),
                )
                .count(conn)
                .await?;
            if count > 0 {
                counts.push((state, count));
            }
        }
        Ok(counts)
    }
}

#[cfg(test)]
#[path = "queue_store_tests.rs"]
mod queue_store_tests;
