//! The task history in `te_events`.

use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, Order};
use task_engine_sdk::TaskEventType;
use toolkit_db::secure::{
    DBRunner, ScopeError, SecureEntityExt, secure_insert, secure_insert_many,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::event;
use super::payload::{self, PayloadError};
use crate::config::{RingConfig, TaskEngineConfig};
use crate::domain::events::{Actor, EventRecord, NewEvent};
use crate::domain::slots;
use crate::infra::publisher::{Events, PublishError, Publisher};

/// An event that cannot be written or read.
#[derive(Debug, thiserror::Error)]
pub enum EventLogError {
    /// The event type has no stable code: it is `Unknown`.
    #[error("an event of an unknown type cannot be written")]
    UnknownType,
    /// The details of the event are larger than a payload may be.
    #[error("event details are {size} bytes, above the limit of {limit}")]
    TooLarge {
        /// Size of the details, in bytes of JSON.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// The cursor was not produced by this engine.
    #[error("the cursor is not valid")]
    InvalidCursor,
    /// The stored details cannot be read.
    #[error(transparent)]
    Payload(#[from] PayloadError),
    /// The event could not be handed to the Event Broker's outbox.
    #[error(transparent)]
    Publish(#[from] PublishError),
    /// The database refused the statement, or the scope does not allow it.
    #[error(transparent)]
    Scope(#[from] ScopeError),
}

/// One page of a task's history.
#[derive(Debug, Clone, PartialEq)]
pub struct EventPage {
    /// The events, oldest first.
    pub events: Vec<EventRecord>,
    /// Cursor of the next page; `None` on the last page.
    pub next_cursor: Option<String>,
    /// The size of a page this one was read with.
    pub limit: u32,
}

/// Writes and reads the task history.
#[derive(Debug, Clone)]
pub struct EventLog {
    ring: RingConfig,
    compression_threshold: usize,
    max_payload: usize,
    page_default: u64,
    page_max: u64,
    events: Events,
}

/// Page size of a history read that names none.
const DEFAULT_PAGE: u64 = 50;

fn to_usize(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl EventLog {
    /// A history that follows the configuration and publishes nothing.
    #[must_use]
    pub fn new(config: &TaskEngineConfig) -> Self {
        Self::with_events(config, Events::none())
    }

    /// A history that follows the configuration and sends its events to
    /// `events`.
    #[must_use]
    pub fn with_events(config: &TaskEngineConfig, events: Events) -> Self {
        let page_max = u64::from(config.events_page_max.max(1));
        Self {
            ring: config.retention.ring.clone(),
            compression_threshold: to_usize(config.compression_threshold_bytes),
            max_payload: to_usize(config.max_payload_size_bytes),
            page_default: DEFAULT_PAGE.min(page_max),
            page_max,
            events,
        }
    }

    /// A new identifier in the order of the history: for an event, or
    /// for another row of a task that is listed by its identifier.
    #[must_use]
    pub fn next_id(&self) -> Uuid {
        self.events.next_id()
    }

    /// Writes one event. Call it with the connection of the transaction that
    /// makes the change, so the event exists exactly when the change does.
    ///
    /// # Errors
    ///
    /// Returns an error when the type is unknown, the details are too large,
    /// the tenant of the event is outside `scope`, or the database fails.
    pub async fn append<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        event: NewEvent,
    ) -> Result<EventRecord, EventLogError> {
        let (row, record) = self.row(event)?;
        secure_insert::<event::Entity>(row, scope, conn).await?;
        self.publish(conn, scope, &record).await?;
        Ok(record)
    }

    /// Writes several events with one statement, in the given order. Use it
    /// where one transaction changes many tasks, such as a batch claim.
    ///
    /// # Errors
    ///
    /// As [`EventLog::append`]; nothing is written when one event is refused.
    pub async fn append_many<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        events: Vec<NewEvent>,
    ) -> Result<Vec<EventRecord>, EventLogError> {
        let mut rows = Vec::with_capacity(events.len());
        let mut records = Vec::with_capacity(events.len());
        for event in events {
            let (row, record) = self.row(event)?;
            rows.push(row);
            records.push(record);
        }
        secure_insert_many::<event::Entity>(rows, scope, conn).await?;
        for record in &records {
            self.publish(conn, scope, record).await?;
        }
        Ok(records)
    }

    /// The stored row of an event, and the event as a reader sees it.
    fn row(&self, event: NewEvent) -> Result<(event::ActiveModel, EventRecord), EventLogError> {
        let code = event.event_type.code().ok_or(EventLogError::UnknownType)?;
        let json = payload::to_json_bytes(&event.data)?;
        if json.len() > self.max_payload {
            return Err(EventLogError::TooLarge {
                size: json.len(),
                limit: self.max_payload,
            });
        }
        let id = self.events.next_id();
        // All rows of one task are in the slot of the task; an event that
        // belongs to no task is in the slot of its own identifier.
        let ring_slot = slots::ring_slot(event.task_id.unwrap_or(id), &self.ring)
            .or_else(|| slots::ring_slot(id, &self.ring))
            .unwrap_or(0);
        let row = event::ActiveModel {
            id: Set(id),
            ring_slot: Set(ring_slot),
            task_id: Set(event.task_id),
            event_type_code: Set(i16::from(code)),
            actor_identity: Set(event.actor.to_stored()),
            payload: Set(payload::encode(&json, self.compression_threshold)?),
            owner_tenant_id: Set(event.tenant_id),
            timestamp: Set(event.at),
        };
        let record = EventRecord {
            id,
            task_id: event.task_id,
            tenant_id: event.tenant_id,
            event_type: event.event_type,
            actor: event.actor,
            data: event.data,
            at: event.at,
        };
        Ok((row, record))
    }

    /// Hands a written event to the broker's outbox, if events are published.
    async fn publish<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        record: &EventRecord,
    ) -> Result<(), EventLogError> {
        if let Some(publisher) = self.events.publisher() {
            let queue = self.queue_of(conn, scope, publisher, record).await?;
            publisher.enqueue(conn, record, queue.as_deref()).await?;
            let ended = matches!(
                record.event_type,
                TaskEventType::TaskCompleted
                    | TaskEventType::TaskFailed
                    | TaskEventType::TaskCancelled
                    | TaskEventType::TaskDeadLettered
            );
            if ended && let Some(task_id) = record.task_id {
                publisher.forget(task_id);
            }
        }
        Ok(())
    }

    /// The queue of the task of an event, as its GTS identifier. It is in
    /// the first event of the task; the publisher remembers it.
    async fn queue_of<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        publisher: &Publisher,
        record: &EventRecord,
    ) -> Result<Option<std::sync::Arc<str>>, EventLogError> {
        let Some(task_id) = record.task_id else {
            return Ok(None);
        };
        if let Some(queue) = publisher.queue_of(task_id) {
            return Ok(Some(queue));
        }
        let queue = if record.event_type == TaskEventType::TaskCreated {
            queue_in(&record.data)
        } else {
            let created = TaskEventType::TaskCreated.code().map_or(0, i16::from);
            let mut filter = Condition::all()
                .add(event::Column::TaskId.eq(task_id))
                .add(event::Column::EventTypeCode.eq(created));
            if let Some(slot) = slots::ring_slot(task_id, &self.ring) {
                filter = filter.add(event::Column::RingSlot.eq(slot));
            }
            let first = event::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(filter)
                .order_by(event::Column::Id, Order::Asc)
                .limit(1)
                .all(conn)
                .await?;
            match first.first() {
                Some(row) => queue_in(&self.read(row)?.data),
                None => None,
            }
        };
        Ok(queue.map(|queue| {
            publisher.remember(task_id, &queue);
            std::sync::Arc::from(queue)
        }))
    }

    /// Reads one page of a task's history, oldest first.
    ///
    /// `limit` is cut to the configured maximum; `None` takes the default.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor is not valid, a stored event cannot
    /// be read, or the database fails.
    pub async fn list<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<EventPage, EventLogError> {
        let limit = limit
            .map_or(self.page_default, u64::from)
            .clamp(1, self.page_max);
        let mut filter = Condition::all().add(event::Column::TaskId.eq(task_id));
        if let Some(slot) = slots::ring_slot(task_id, &self.ring) {
            filter = filter.add(event::Column::RingSlot.eq(slot));
        }
        if let Some(cursor) = cursor {
            let after = Uuid::parse_str(cursor).map_err(|_| EventLogError::InvalidCursor)?;
            filter = filter.add(event::Column::Id.gt(after));
        }
        let rows = event::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(filter)
            .order_by(event::Column::Id, Order::Asc)
            .limit(limit + 1)
            .all(conn)
            .await?;
        let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
        let has_more = rows.len() > page_len;
        let events = rows
            .into_iter()
            .take(page_len)
            .map(|row| self.read(&row))
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = has_more
            .then(|| events.last().map(|last| last.id.simple().to_string()))
            .flatten();
        Ok(EventPage {
            events,
            next_cursor,
            limit: u32::try_from(limit).unwrap_or(u32::MAX),
        })
    }

    fn read(&self, row: &event::Model) -> Result<EventRecord, EventLogError> {
        let event_type = u8::try_from(row.event_type_code)
            .map_or(TaskEventType::Unknown, TaskEventType::from_code);
        Ok(EventRecord {
            id: row.id,
            task_id: row.task_id,
            tenant_id: row.owner_tenant_id,
            event_type,
            actor: Actor::from_stored(&row.actor_identity),
            data: payload::decode_value(&row.payload, self.max_payload)?,
            at: row.timestamp,
        })
    }
}

fn queue_in(data: &serde_json::Value) -> Option<String> {
    data.get("queue")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
#[path = "event_log_tests.rs"]
mod event_log_tests;
