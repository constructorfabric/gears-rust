//! Wait conditions in `te_wait_conditions`.

use std::collections::HashMap;

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, Order, QueryFilter};
use task_engine_sdk::wait::{WaitConditionInfo, WaitSpec};
use task_engine_sdk::{WaitConditionState, WaitKind, WaitMode, WaitTimeoutAction};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::wait_condition::{self, Column};
use crate::domain::ids;
use crate::domain::repos::StoreError;
use crate::domain::waits::Park;

fn state_code(state: WaitConditionState) -> i16 {
    state.code().map_or(0, i16::from)
}

/// The state of a stored condition.
#[must_use]
pub fn state_of(row: &wait_condition::Model) -> WaitConditionState {
    WaitConditionState::from_code(u8::try_from(row.state_code).unwrap_or(0))
}

/// The mode of the group a stored condition belongs to.
#[must_use]
pub fn mode_of(row: &wait_condition::Model) -> WaitMode {
    WaitMode::from_code(u8::try_from(row.mode_code).unwrap_or(0))
}

/// The timeout of the group a stored condition belongs to.
#[must_use]
pub fn timeout_of(row: &wait_condition::Model) -> Option<(OffsetDateTime, WaitTimeoutAction)> {
    let action = WaitTimeoutAction::from_code(u8::try_from(row.on_timeout_code).unwrap_or(0));
    row.timeout_at.map(|at| (at, action))
}

/// Replaces the wait group of a task. The conditions of an earlier wait
/// are removed: a task has one group at a time.
pub async fn set_group<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
    tenant_id: Uuid,
    park: &Park,
    now: OffsetDateTime,
) -> Result<Vec<Uuid>, StoreError> {
    wait_condition::Entity::delete_many()
        .filter(Condition::all().add(Column::TaskId.eq(task_id)))
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    let code = |code: Option<u8>| code.map_or(0, i16::from);
    let mut conditions = Vec::with_capacity(park.resume_at.len());
    for (index, resume_at) in park.resume_at.iter().enumerate() {
        let id = ids::next_v7();
        conditions.push(id);
        let row = wait_condition::ActiveModel {
            id: Set(id),
            task_id: Set(task_id),
            kind_code: Set(code(WaitKind::Timer.code())),
            state_code: Set(state_code(WaitConditionState::Pending)),
            on_timeout_code: Set(code(
                park.timeout
                    .map_or(WaitTimeoutAction::Fail, |(_, action)| action)
                    .code(),
            )),
            mode_code: Set(code(park.mode.code())),
            condition_key: Set(park.keys.get(index).cloned().flatten()),
            timer_resume_at: Set(Some(*resume_at)),
            event_type: Set(None),
            event_subject_id: Set(None),
            event_subject_type: Set(None),
            event_consume_filter: Set(None),
            event_match_expression: Set(None),
            input_schema: Set(None),
            input_prompt: Set(None),
            resolved_payload: Set(None),
            timeout_at: Set(park.timeout.map(|(at, _)| at)),
            parked_at: Set(Some(now)),
            owner_tenant_id: Set(tenant_id),
            created_at: Set(now),
            resolved_at: Set(None),
            resolved_by: Set(None),
            eval_failures: Set(0),
        };
        secure_insert::<wait_condition::Entity>(row, scope, conn).await?;
    }
    Ok(conditions)
}

/// The conditions of a task, oldest first.
pub async fn rows<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
) -> Result<Vec<wait_condition::Model>, StoreError> {
    Ok(wait_condition::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(Condition::all().add(Column::TaskId.eq(task_id)))
        .order_by(Column::Id, Order::Asc)
        .all(conn)
        .await?)
}

/// The conditions of each of the given tasks as the contract shows them,
/// oldest first: what a task waited for, and how each wait ended. A task
/// without conditions is not in the map.
pub async fn of_tasks<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<WaitConditionInfo>>, StoreError> {
    let mut by_task: HashMap<Uuid, Vec<WaitConditionInfo>> = HashMap::new();
    if task_ids.is_empty() {
        return Ok(by_task);
    }
    let rows = wait_condition::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(Condition::all().add(Column::TaskId.is_in(task_ids.to_vec())))
        .order_by(Column::Id, Order::Asc)
        .all(conn)
        .await?;
    for row in rows {
        by_task.entry(row.task_id).or_default().push(info(row));
    }
    Ok(by_task)
}

/// Removes the conditions of a task that are over: what an attempt waited
/// for says nothing to the next attempt. A condition that is still open
/// stays.
pub async fn forget_ended<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
) -> Result<(), StoreError> {
    let ended = Condition::all()
        .add(Column::TaskId.eq(task_id))
        .add(Column::StateCode.ne(state_code(WaitConditionState::Pending)));
    wait_condition::Entity::delete_many()
        .filter(ended)
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    Ok(())
}

/// Closes open conditions of a task: the given ones, or all of them.
/// Returns how many were still open.
pub async fn close<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
    only: Option<Vec<Uuid>>,
    state: WaitConditionState,
    now: OffsetDateTime,
) -> Result<u64, StoreError> {
    let mut open = Condition::all()
        .add(Column::TaskId.eq(task_id))
        .add(Column::StateCode.eq(state_code(WaitConditionState::Pending)));
    if let Some(only) = only {
        open = open.add(Column::Id.is_in(only));
    }
    let closed = wait_condition::Entity::update_many()
        .col_expr(Column::StateCode, Expr::value(state_code(state)))
        .col_expr(Column::ResolvedAt, Expr::value(Some(now)))
        .filter(open)
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    Ok(closed.rows_affected)
}

/// A stored condition as the contract shows it.
#[must_use]
pub fn info(row: wait_condition::Model) -> WaitConditionInfo {
    let kind = WaitKind::from_code(u8::try_from(row.kind_code).unwrap_or(0));
    let state = state_of(&row);
    let spec = match kind {
        WaitKind::Event => WaitSpec::Event {
            event_type: row.event_type.unwrap_or_default(),
            subject: row.event_subject_id,
            expression: row.event_match_expression,
        },
        WaitKind::Input => WaitSpec::Input {
            schema: row.input_schema,
            prompt: row.input_prompt,
        },
        WaitKind::Children => WaitSpec::Children,
        WaitKind::Timer => WaitSpec::Timer {
            resume_at: row.timer_resume_at.unwrap_or(row.created_at),
        },
        // A kind this version does not know.
        _ => WaitSpec::Unknown,
    };
    WaitConditionInfo {
        id: row.id,
        task_id: row.task_id,
        key: row.condition_key,
        kind,
        state,
        spec,
        resolved_data: None,
        resolved_by: row.resolved_by.and_then(|by| Uuid::parse_str(&by).ok()),
        resolved_at: row.resolved_at,
        created_at: row.created_at,
    }
}
