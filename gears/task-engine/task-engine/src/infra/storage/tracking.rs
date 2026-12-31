//! What people and tools follow a task with: its name, notes, entries and
//! progress. None of it changes how the task runs.

use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, Order, QueryFilter};
use serde_json::{Value, json};
use task_engine_sdk::{TaskEntry, TaskEventType, TaskNotes};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureUpdateExt, secure_insert};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::{task, task_entry, task_notes, task_state};
use super::payload;
use super::task_store::SqlTaskStore;
use crate::domain::events::{Actor, NewEvent};
use crate::domain::repos::{EntryDraft, Fence, NotesWrite, ProgressSaved, StoreError, TaskStore};
use crate::domain::slots;
use crate::domain::tasks::model::TaskRecord;

/// Entries in a page when the caller names no size. The most is the
/// setting `entries_page_max`.
const ENTRIES_PAGE_DEFAULT: u64 = 50;

/// Most bytes of JSON stored around the data of an entry: its type
/// identifier, its attempt and the member names.
const ENTRY_WRAPPER_MAX: usize = 4_096;

impl SqlTaskStore {
    fn ring_slot_of(&self, task_id: Uuid) -> Result<i16, StoreError> {
        slots::ring_slot(task_id, &self.ring)
            .ok_or_else(|| StoreError::Failed("the task ID has no ring slot".into()))
    }

    /// The live row of a task, if the fence still holds it.
    async fn fenced<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
    ) -> Result<Option<task_state::Model>, StoreError> {
        use task_state::Column;
        Ok(task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(fence.task_id))
                    .add(Column::LeaseToken.eq(fence.lease_token))
                    .add(Column::AssigneeSubject.eq(fence.subject)),
            )
            .one(conn)
            .await?)
    }

    /// Sets or clears the name of a task, live or ended. `None` when the
    /// scope shows no such task.
    pub async fn rename<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        name: Option<&str>,
        subject: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<TaskRecord>, StoreError> {
        use task::Column;
        let renamed = task::Entity::update_many()
            .col_expr(Column::Name, Expr::value(name.map(str::to_owned)))
            .col_expr(Column::NameSetBy, Expr::value(Some(subject)))
            .col_expr(Column::NameSetAt, Expr::value(Some(now)))
            .filter(
                Condition::all()
                    .add(Column::Id.eq(task_id))
                    .add(Column::RingSlot.eq(self.ring_slot_of(task_id)?)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if renamed.rows_affected == 0 {
            return Ok(None);
        }
        let Some(record) = self.find(conn, scope, task_id).await? else {
            return Ok(None);
        };
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(task_id),
                    tenant_id: record.tenant_id,
                    event_type: TaskEventType::TaskRenamed,
                    actor: Actor::Subject(subject),
                    data: json!({"name": name}),
                    at: now,
                },
            )
            .await?;
        Ok(Some(record))
    }

    fn notes_of(row: task_notes::Model) -> TaskNotes {
        TaskNotes {
            text: row.text,
            version: u64::try_from(row.version).unwrap_or(0),
            updated_by: row.notes_owner,
            updated_at: row.updated_at,
        }
    }

    async fn notes_row<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<task_notes::Model>, StoreError> {
        use task_notes::Column;
        Ok(task_notes::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::RingSlot.eq(self.ring_slot_of(task_id)?)),
            )
            .one(conn)
            .await?)
    }

    /// The notes of a task; `None` when nobody wrote any.
    pub async fn notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, StoreError> {
        Ok(self
            .notes_row(conn, scope, task_id)
            .await?
            .map(Self::notes_of))
    }

    /// Writes the notes of a task. The writer names the version it read;
    /// zero for a task without notes.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the notes are at another version: the
    /// caller rolls the transaction back.
    pub async fn set_notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        write: &NotesWrite,
    ) -> Result<TaskNotes, StoreError> {
        use task_notes::Column;
        let ring_slot = self.ring_slot_of(task_id)?;
        let stored = self.notes_row(conn, scope, task_id).await?;
        let stored_version = stored
            .as_ref()
            .map_or(0, |row| u64::try_from(row.version).unwrap_or(0));
        if stored_version != write.expected_version {
            return Err(StoreError::LostRace);
        }
        let version = i32::try_from(stored_version + 1).unwrap_or(i32::MAX);
        if stored.is_some() {
            let written = task_notes::Entity::update_many()
                .col_expr(Column::Text, Expr::value(write.text.clone()))
                .col_expr(Column::NotesOwner, Expr::value(write.subject))
                .col_expr(Column::UpdatedAt, Expr::value(write.now))
                .col_expr(Column::Version, Expr::col(Column::Version).add(1))
                .filter(
                    Condition::all()
                        .add(Column::TaskId.eq(task_id))
                        .add(Column::RingSlot.eq(ring_slot))
                        .add(Column::Version.eq(version - 1)),
                )
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
            if written.rows_affected == 0 {
                return Err(StoreError::LostRace);
            }
        } else {
            let row = task_notes::ActiveModel {
                task_id: Set(task_id),
                ring_slot: Set(ring_slot),
                owner_tenant_id: Set(write.tenant_id),
                text: Set(write.text.clone()),
                notes_owner: Set(write.subject),
                notes_owner_type: Set(None),
                updated_at: Set(write.now),
                version: Set(version),
            };
            secure_insert::<task_notes::Entity>(row, scope, conn).await?;
        }
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(task_id),
                    tenant_id: write.tenant_id,
                    event_type: TaskEventType::TaskNotesUpdated,
                    actor: Actor::Subject(write.subject),
                    // The text itself is not history.
                    data: json!({"version": version, "chars": write.text.chars().count()}),
                    at: write.now,
                },
            )
            .await?;
        Ok(TaskNotes {
            text: write.text.clone(),
            version: u64::try_from(version).unwrap_or(0),
            updated_by: write.subject,
            updated_at: write.now,
        })
    }

    /// The most bytes of JSON the stored form of an entry may have: the
    /// data of the entry up to the payload limit, and what is stored
    /// around it.
    const fn entry_limit(&self) -> usize {
        self.max_payload.saturating_add(ENTRY_WRAPPER_MAX)
    }

    fn entry_of(&self, row: &task_entry::Model) -> Result<TaskEntry, StoreError> {
        // An entry is stored with what the row has no column for, so the
        // stored form is larger than the data the limit was checked on.
        let mut stored = payload::decode_value(&row.payload, self.entry_limit())?;
        let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
        Ok(TaskEntry {
            id: row.id,
            task_id: row.task_id,
            entry_type: text(stored.get("t")).unwrap_or_else(|| row.type_id.to_string()),
            attempt: stored
                .get("a")
                .and_then(Value::as_u64)
                .and_then(|attempt| u32::try_from(attempt).ok())
                .unwrap_or(0),
            data: stored.get_mut("d").map_or(Value::Null, Value::take),
            created_by: Uuid::parse_str(&row.creator).unwrap_or_default(),
            created_at: row.created_at,
        })
    }

    /// Adds an entry to a task the fence holds. `None` when the fence
    /// matches no task.
    pub async fn add_entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        draft: &EntryDraft,
    ) -> Result<Option<TaskEntry>, StoreError> {
        let Some(live) = Self::fenced(conn, scope, fence).await? else {
            return Ok(None);
        };
        let stored = json!({"t": draft.entry_type, "a": live.attempt, "d": draft.data});
        // What cannot be read back is not written.
        let json = payload::to_json_bytes(&stored)?;
        if json.len() > self.entry_limit() {
            return Err(StoreError::TooLarge {
                size: json.len(),
                limit: self.entry_limit(),
            });
        }
        let row = task_entry::ActiveModel {
            id: Set(self.log.next_id()),
            ring_slot: Set(self.ring_slot_of(fence.task_id)?),
            task_id: Set(fence.task_id),
            type_id: Set(draft.type_uuid),
            creator: Set(fence.subject.to_string()),
            payload: Set(payload::encode(&json, self.compression_threshold)?),
            owner_tenant_id: Set(live.owner_tenant_id),
            created_at: Set(draft.now),
        };
        let row = secure_insert::<task_entry::Entity>(row, scope, conn).await?;
        // The answer is what was written: nothing is decoded again, and
        // so nothing can fail after the insert.
        Ok(Some(TaskEntry {
            id: row.id,
            task_id: row.task_id,
            entry_type: draft.entry_type.clone(),
            attempt: u32::try_from(live.attempt).unwrap_or(0),
            data: draft.data.clone(),
            created_by: fence.subject,
            created_at: row.created_at,
        }))
    }

    /// One page of the entries of a task, oldest first.
    ///
    /// # Errors
    ///
    /// [`StoreError::InvalidCursor`] for a cursor the engine did not make.
    pub async fn entries<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<TaskEntry>, Option<String>, u32), StoreError> {
        use task_entry::Column;
        let limit = limit
            .map_or(ENTRIES_PAGE_DEFAULT, u64::from)
            .clamp(1, self.entries_page_max);
        let mut filter = Condition::all()
            .add(Column::TaskId.eq(task_id))
            .add(Column::RingSlot.eq(self.ring_slot_of(task_id)?));
        if let Some(cursor) = cursor {
            let after = Uuid::parse_str(cursor).map_err(|_| StoreError::InvalidCursor)?;
            filter = filter.add(Column::Id.gt(after));
        }
        let rows = task_entry::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(filter)
            .order_by(Column::Id, Order::Asc)
            .limit(limit + 1)
            .all(conn)
            .await?;
        let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
        let has_more = rows.len() > page_len;
        let entries = rows
            .into_iter()
            .take(page_len)
            .map(|row| self.entry_of(&row))
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = has_more
            .then(|| entries.last().map(|last| last.id.simple().to_string()))
            .flatten();
        Ok((
            entries,
            next_cursor,
            u32::try_from(limit).unwrap_or(u32::MAX),
        ))
    }

    /// One entry of a task.
    pub async fn entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<Option<TaskEntry>, StoreError> {
        use task_entry::Column;
        let row = task_entry::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(Column::Id.eq(entry_id))
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::RingSlot.eq(self.ring_slot_of(task_id)?)),
            )
            .one(conn)
            .await?;
        row.map(|row| self.entry_of(&row)).transpose()
    }

    /// Writes a progress report of a task the fence holds. It is no
    /// change of the task itself: its revision stays.
    ///
    /// The report is written only over an earlier one. Each node holds the
    /// reports that came through it and writes them later, so without the
    /// guard a node could put the report it held over a later one that
    /// another node wrote in the meantime, and a task could end with it.
    pub async fn save_progress<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        progress: &Value,
        reported_at: OffsetDateTime,
    ) -> Result<ProgressSaved, StoreError> {
        use task_state::Column;
        let held = || {
            Condition::all()
                .add(Column::TaskId.eq(fence.task_id))
                .add(Column::LeaseToken.eq(fence.lease_token))
                .add(Column::AssigneeSubject.eq(fence.subject))
        };
        let saved = task_state::Entity::update_many()
            .col_expr(Column::ProgressJson, Expr::value(Some(progress.clone())))
            .col_expr(Column::ProgressAt, Expr::value(Some(reported_at)))
            .filter(
                held().add(
                    Condition::any()
                        .add(Column::ProgressAt.is_null())
                        .add(Column::ProgressAt.lt(reported_at)),
                ),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if saved.rows_affected > 0 {
            return Ok(ProgressSaved::Written);
        }
        // Nothing was written: the lease is over, or the task has this
        // report or a later one. The two are told apart, because only
        // the first ends the lease of the caller.
        let still_held = task_state::Entity::find()
            .filter(held())
            .secure()
            .scope_with(scope)
            .one(conn)
            .await?
            .is_some();
        Ok(if still_held {
            ProgressSaved::Superseded
        } else {
            ProgressSaved::NotHeld
        })
    }
}
