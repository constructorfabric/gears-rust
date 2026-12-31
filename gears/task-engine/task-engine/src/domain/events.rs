//! Events of the task history.
//!
//! Every change of a task writes one event, in the transaction that makes
//! the change (PRD §5.10). An event is never changed or removed before the
//! retention of its task ends.

use serde_json::Value;
use task_engine_sdk::{TaskEvent, TaskEventType};
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

/// Who caused an event.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// A subject: a user, a worker or another gear.
    Subject(Uuid),
    /// The engine itself: a timeout, a retry, a cascade.
    Engine,
}

impl Actor {
    /// The stored text of the engine as an actor.
    pub const ENGINE: &'static str = "engine";

    /// The stored form.
    #[must_use]
    pub fn to_stored(self) -> String {
        match self {
            Self::Subject(id) => id.to_string(),
            Self::Engine => Self::ENGINE.to_owned(),
        }
    }

    /// Reads the stored form. Text that is not a subject identifier is the
    /// engine.
    #[must_use]
    pub fn from_stored(stored: &str) -> Self {
        Uuid::parse_str(stored).map_or(Self::Engine, Self::Subject)
    }

    /// The subject, if a subject caused the event.
    #[must_use]
    pub const fn subject(self) -> Option<Uuid> {
        match self {
            Self::Subject(id) => Some(id),
            Self::Engine => None,
        }
    }
}

/// An event to write.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct NewEvent {
    /// The task; `None` for an event of the engine that belongs to no task,
    /// such as a queue hold.
    pub task_id: Option<Uuid>,
    /// Tenant of the task, or of the acting subject for an engine event.
    pub tenant_id: Uuid,
    /// The type.
    pub event_type: TaskEventType,
    /// Who caused it.
    pub actor: Actor,
    /// The details of the event type. Resources are named by type and
    /// identifier only; an event never carries authorization data.
    pub data: Value,
    /// When it happened.
    pub at: OffsetDateTime,
}

/// A written event.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    /// Stable unique identifier (UUID v7). The same identifier travels on the
    /// published event, so consumers can drop duplicates.
    pub id: Uuid,
    /// The task, if the event belongs to one.
    pub task_id: Option<Uuid>,
    /// The tenant.
    pub tenant_id: Uuid,
    /// The type.
    pub event_type: TaskEventType,
    /// Who caused it.
    pub actor: Actor,
    /// The details.
    pub data: Value,
    /// When it happened.
    pub at: OffsetDateTime,
}

impl EventRecord {
    /// Position of the event in the history of its task: it grows with every
    /// event of the task, and has gaps. It is the time and counter of the
    /// identifier.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        crate::domain::ids::position_of(self.id)
    }

    /// The event as the contract shows it; `None` for an event that belongs
    /// to no task.
    #[must_use]
    pub fn into_task_event(self) -> Option<TaskEvent> {
        let sequence = self.sequence();
        Some(TaskEvent {
            id: self.id,
            task_id: self.task_id?,
            sequence,
            event_type: self.event_type,
            actor: self.actor.subject(),
            occurred_at: self.at,
            data: self.data,
        })
    }
}
