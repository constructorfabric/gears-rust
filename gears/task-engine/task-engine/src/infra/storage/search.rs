//! Search of tasks (DESIGN §3.3 Search Parameters).
//!
//! A task is in one of two tables: unfinished tasks in `te_task_state`,
//! ended tasks in `te_task_results`. Both carry the fields a search may
//! filter on, so a search reads each table by an index and merges the two
//! results. Task identifiers are UUID v7, so their order is the order of
//! creation.

use std::cmp::Reverse;
use std::collections::HashMap;

use sea_orm::{ColumnTrait, Condition, EntityTrait, Order, Value};
use toolkit_db::secure::{DBRunner, SecureEntityExt};
use uuid::Uuid;

use super::entity::{task, task_result, task_state};
use super::task_store::SqlTaskStore;
use crate::domain::authz::TaskScopes;
use crate::domain::repos::StoreError;
use crate::domain::search::{Cursor, Field, Filter, Op, Operand, SearchPlan};
use crate::domain::tasks::model::TaskRecord;

/// The columns of one table that a search filters on.
#[derive(Clone, Copy)]
struct Columns<C: ColumnTrait> {
    id: C,
    state: C,
    queue: C,
    task_type: C,
    urgency: C,
    priority: C,
    assignee: C,
    created_at: C,
}

const LIVE: Columns<task_state::Column> = Columns {
    id: task_state::Column::TaskId,
    state: task_state::Column::StateCode,
    queue: task_state::Column::QueueId,
    task_type: task_state::Column::TypeId,
    urgency: task_state::Column::UrgencyCode,
    priority: task_state::Column::Priority,
    assignee: task_state::Column::Assignee,
    created_at: task_state::Column::CreatedAt,
};

const ENDED: Columns<task_result::Column> = Columns {
    id: task_result::Column::TaskId,
    state: task_result::Column::StateCode,
    queue: task_result::Column::QueueId,
    task_type: task_result::Column::TypeId,
    urgency: task_result::Column::UrgencyCode,
    priority: task_result::Column::Priority,
    assignee: task_result::Column::Assignee,
    created_at: task_result::Column::CreatedAt,
};

impl<C: ColumnTrait> Columns<C> {
    fn of(&self, field: Field) -> C {
        match field {
            Field::State => self.state,
            Field::Queue => self.queue,
            Field::Type => self.task_type,
            Field::Urgency => self.urgency,
            Field::Priority => self.priority,
            Field::Assignee => self.assignee,
            Field::CreatedAt => self.created_at,
        }
    }

    fn condition(&self, filter: &Filter) -> Condition {
        match filter {
            Filter::All => Condition::all(),
            Filter::And(left, right) => Condition::all()
                .add(self.condition(left))
                .add(self.condition(right)),
            Filter::Or(left, right) => Condition::any()
                .add(self.condition(left))
                .add(self.condition(right)),
            Filter::Not(inner) => Condition::all().add(self.condition(inner)).not(),
            Filter::Compare { field, op, operand } => {
                let column = self.of(*field);
                let Some(value) = stored(operand) else {
                    return match op {
                        Op::Ne => Condition::all().add(column.is_not_null()),
                        _ => Condition::all().add(column.is_null()),
                    };
                };
                Condition::all().add(match op {
                    Op::Eq => column.eq(value),
                    Op::Ne => column.ne(value),
                    Op::Gt => column.gt(value),
                    Op::Ge => column.gte(value),
                    Op::Lt => column.lt(value),
                    Op::Le => column.lte(value),
                })
            }
            Filter::In { field, operands } => {
                Condition::all().add(self.of(*field).is_in(operands.iter().filter_map(stored)))
            }
        }
    }

    /// The filter and the range the caller asked for.
    fn asked(&self, plan: &SearchPlan) -> Condition {
        let mut condition = Condition::all().add(self.condition(&plan.filter));
        if let Some(from) = plan.window.from {
            condition = condition.add(self.created_at.gte(from));
        }
        if let Some(to) = plan.window.to {
            condition = condition.add(self.created_at.lte(to));
        }
        if let Some(Cursor::Created(after)) = plan.cursor {
            condition = condition.add(self.id.lt(after));
        }
        condition
    }
}

fn stored(operand: &Operand) -> Option<Value> {
    Some(match operand {
        Operand::Code(code) => (*code).into(),
        Operand::Id(id) => (*id).into(),
        Operand::Number(number) => (*number).into(),
        Operand::Text(text) => text.clone().into(),
        Operand::Time(at) => (*at).into(),
        Operand::Null => return None,
    })
}

/// What a search reads of the ended tasks: the filter, the window, and the
/// place in the order of finish times.
fn ended(plan: &SearchPlan) -> Condition {
    let mut condition = ENDED
        .asked(plan)
        .add(task_result::Column::CreatedAt.gte(plan.window.ended_from));
    if let Some(Cursor::Finished(at, id)) = plan.cursor {
        condition = condition.add(
            Condition::any()
                .add(task_result::Column::TerminalAt.lt(at))
                .add(
                    Condition::all()
                        .add(task_result::Column::TerminalAt.eq(at))
                        .add(task_result::Column::TaskId.lt(id)),
                ),
        );
    }
    condition
}

impl SqlTaskStore {
    /// The tasks a search finds, in its order, at most `plan.limit`.
    ///
    /// The live and the ended rows are read under the policy in full: they
    /// have a column for everything a policy may limit tasks by. The
    /// immutable rows of the tasks found are read by their identifiers,
    /// under the tenants of the policy.
    ///
    /// # Errors
    ///
    /// A database failure.
    pub async fn search<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<Vec<TaskRecord>, StoreError> {
        let (scope, rows) = (scope.tasks(), scope.rows());
        let live = if plan.by_finish {
            Vec::new()
        } else {
            task_state::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(LIVE.asked(plan))
                .order_by(task_state::Column::TaskId, Order::Desc)
                .limit(plan.limit)
                .all(conn)
                .await?
        };
        let finished = {
            let query = task_result::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(ended(plan));
            let query = if plan.by_finish {
                query.order_by(task_result::Column::TerminalAt, Order::Desc)
            } else {
                query
            };
            query
                .order_by(task_result::Column::TaskId, Order::Desc)
                .limit(plan.limit)
                .all(conn)
                .await?
        };

        // The immutable part of every task found.
        let ids: Vec<Uuid> = live
            .iter()
            .map(|row| row.task_id)
            .chain(finished.iter().map(|row| row.task_id))
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut tasks: HashMap<Uuid, task::Model> = task::Entity::find()
            .secure()
            .scope_with(rows)
            .filter(Condition::all().add(task::Column::Id.is_in(ids)))
            .all(conn)
            .await?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();

        // A task that ended between the two reads is in both results: the
        // later read, of the ended tasks, is the true one.
        let mut records: Vec<TaskRecord> = Vec::with_capacity(tasks.len());
        for row in finished {
            if let Some(task) = tasks.remove(&row.task_id) {
                records.push(self.finished_record(task, row)?);
            }
        }
        for row in live {
            if let Some(task) = tasks.remove(&row.task_id) {
                records.push(self.live_record(task, row)?);
            }
        }
        if plan.by_finish {
            records.sort_by_key(|record| Reverse((record.terminal_at, record.id)));
        } else {
            records.sort_by_key(|record| Reverse(record.id));
        }
        records.truncate(usize::try_from(plan.limit).unwrap_or(usize::MAX));
        Ok(records)
    }

    /// How many tasks a search finds, counted up to `plan.limit`.
    ///
    /// # Errors
    ///
    /// A database failure.
    pub async fn count<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<u64, StoreError> {
        let scope = scope.tasks();
        let finished = task_result::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(ended(plan))
            .limit(plan.limit)
            .count(conn)
            .await?;
        if plan.by_finish || finished >= plan.limit {
            return Ok(std::cmp::min(finished, plan.limit));
        }
        let live = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(LIVE.asked(plan))
            .limit(plan.limit - finished)
            .count(conn)
            .await?;
        Ok(std::cmp::min(finished + live, plan.limit))
    }
}
