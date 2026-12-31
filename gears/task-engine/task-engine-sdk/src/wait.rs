//! Wait conditions.
//!
//! The model has all four kinds from the start. p1 enables the timer kind; the
//! engine rejects the others with `FEATURE_NOT_AVAILABLE` until their phase.

use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::enums::{WaitConditionState, WaitKind, WaitMode, WaitTimeoutAction};

/// The most conditions one wait group may have.
pub const MAX_CONDITIONS_PER_GROUP: usize = 16;

/// What a condition waits for.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitSpec {
    /// Resume at a time (p1).
    Timer {
        /// When to resume.
        resume_at: OffsetDateTime,
    },
    /// Resume when a matching event arrives (p2).
    Event {
        /// GTS identifier of the event type.
        event_type: String,
        /// The subject the event must have.
        subject: Option<String>,
        /// A match expression on the event (p3).
        expression: Option<String>,
    },
    /// Resume when someone answers (p2).
    Input {
        /// A JSON schema the answer must match.
        schema: Option<Value>,
        /// A text for the person who answers.
        prompt: Option<String>,
    },
    /// Resume when the task has no child that is not terminal (p2).
    Children,
    /// A condition of a newer engine that this version of the SDK cannot
    /// read. It is only ever received: the engine refuses a wait group that
    /// holds one.
    Unknown,
}

impl WaitSpec {
    /// The kind of this condition.
    #[must_use]
    pub const fn kind(&self) -> WaitKind {
        match self {
            Self::Timer { .. } => WaitKind::Timer,
            Self::Event { .. } => WaitKind::Event,
            Self::Input { .. } => WaitKind::Input,
            Self::Children => WaitKind::Children,
            Self::Unknown => WaitKind::Unknown,
        }
    }
}

/// One condition of a wait group.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitCondition {
    /// A name the worker chooses to tell the conditions of a group apart.
    pub key: Option<String>,
    /// What to wait for.
    pub spec: WaitSpec,
}

/// What happens when a wait group is not met in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitTimeout {
    /// When the group times out.
    pub at: OffsetDateTime,
    /// What the task does then.
    pub action: WaitTimeoutAction,
}

/// The conditions a task is parked on.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitGroup {
    /// How the conditions combine.
    pub mode: WaitMode,
    /// The conditions; at most [`MAX_CONDITIONS_PER_GROUP`].
    pub conditions: Vec<WaitCondition>,
    /// The timeout of the group.
    pub timeout: Option<WaitTimeout>,
}

impl WaitGroup {
    /// A group with one timer condition.
    #[must_use]
    pub fn timer(resume_at: OffsetDateTime) -> Self {
        Self {
            mode: WaitMode::All,
            conditions: vec![WaitCondition {
                key: None,
                spec: WaitSpec::Timer { resume_at },
            }],
            timeout: None,
        }
    }

    /// The kinds this group uses that p1 does not enable.
    #[must_use]
    pub fn later_phase_kinds(&self) -> Vec<WaitKind> {
        let mut kinds: Vec<WaitKind> = Vec::new();
        for condition in &self.conditions {
            let kind = condition.spec.kind();
            if kind != WaitKind::Timer && !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds
    }
}

/// A stored wait condition.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitConditionInfo {
    /// The condition ID.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The name the worker chose.
    pub key: Option<String>,
    /// The kind.
    pub kind: WaitKind,
    /// The state.
    pub state: WaitConditionState,
    /// What it waits for.
    pub spec: WaitSpec,
    /// The data that met the condition: the event, or the answer.
    pub resolved_data: Option<Value>,
    /// Who answered, for an input condition.
    pub resolved_by: Option<Uuid>,
    /// When the condition was met.
    pub resolved_at: Option<OffsetDateTime>,
    /// When the condition was set.
    pub created_at: OffsetDateTime,
}
