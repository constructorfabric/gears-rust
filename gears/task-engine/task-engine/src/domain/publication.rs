//! Task events as other gears receive them.
//!
//! The history keeps the details of an event in the engine's own words. A
//! published event follows the schema of its event type, which allows no
//! member it does not name. This module writes the published details from
//! the history details; an event type with no published form gives `None`.

use serde_json::{Map, Value, json};
use task_engine_sdk::TaskEventType;
use task_engine_sdk::gts::{QUEUE_TYPE, TASK_TYPE, event_type_id};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use toolkit_macros::domain_model;

use super::events::EventRecord;

/// A task event in its published form.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct Published {
    /// GTS identifier of the event type.
    pub type_id: String,
    /// What the event is about: the task, or the queue for a queue event.
    pub subject: String,
    /// GTS type of the subject.
    pub subject_type: &'static str,
    /// The details, as the schema of the event type asks for them.
    pub data: Value,
}

/// A point in time as published events carry it.
#[must_use]
pub fn timestamp(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

/// The longest free text the schemas allow for a pause reason and a retry
/// reason, in characters.
const SHORT_TEXT: usize = 256;

/// The members of the history details that are published under the same
/// name, by event type.
fn same_name(event_type: TaskEventType) -> &'static [&'static str] {
    use TaskEventType as T;
    match event_type {
        T::TaskCreated => &["task_type", "urgency", "priority"],
        T::TaskQueued | T::TaskClaimed | T::TaskStarted => &["attempt"],
        T::TaskCompleted | T::TaskFailed => &["result_code", "attempt", "error"],
        T::TaskCancelled => &["result_code"],
        T::TaskRetrying => &["attempt", "run_after", "error"],
        T::TaskWaiting | T::WaitConditionSatisfied => &["wait_condition_id", "kind"],
        T::WaitConditionSet => &["wait_condition_id", "kind", "timeout_at", "parked"],
        T::WaitTimedOut => &["wait_condition_id", "on_timeout"],
        T::TaskCancelRequested => &["mode"],
        T::SlaBreached => &["sla_deadline", "breached_at"],
        T::QueueHeld => &["reason"],
        T::QueueReleased => &["held_since"],
        _ => &[],
    }
}

/// Whether events of this type carry who caused them as `actor`.
fn names_actor(event_type: TaskEventType) -> bool {
    use TaskEventType as T;
    !matches!(
        event_type,
        T::TaskCreated
            | T::TaskCancelRequested
            | T::TaskTimedOut
            | T::WaitTimedOut
            | T::SlaBreached
    )
}

/// The task event types the configuration keeps from being published.
///
/// A suppressed event is still written to the history of its task; only
/// the Event Broker does not get it.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suppression {
    types: Vec<TaskEventType>,
}

impl Suppression {
    /// Reads the configured patterns.
    ///
    /// A pattern is the GTS identifier of an event type the engine
    /// publishes, or the start of such identifiers followed by `*`.
    ///
    /// # Errors
    ///
    /// The pattern that names no event type the engine publishes: it is a
    /// typing error, and an event the operator wanted silent would be sent.
    pub fn of(patterns: &[String]) -> Result<Self, String> {
        let known: Vec<(TaskEventType, String)> = TaskEventType::ALL
            .iter()
            .copied()
            .filter(|event_type| is_published(*event_type))
            .filter_map(|event_type| Some((event_type, event_type_id(event_type)?)))
            .collect();
        let mut types = Vec::new();
        for pattern in patterns {
            let mut named = false;
            for (event_type, id) in &known {
                if matches_pattern(pattern, id) {
                    named = true;
                    if !types.contains(event_type) {
                        types.push(*event_type);
                    }
                }
            }
            if !named {
                return Err(format!(
                    "`{pattern}` names no event type the engine publishes"
                ));
            }
        }
        Ok(Self { types })
    }

    /// Whether events of this type are kept from the broker.
    #[must_use]
    pub fn suppresses(&self, event_type: TaskEventType) -> bool {
        self.types.contains(&event_type)
    }

    /// Whether nothing is suppressed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }

    /// The GTS identifiers of the suppressed event types.
    #[must_use]
    pub fn type_ids(&self) -> Vec<String> {
        self.types
            .iter()
            .filter_map(|event_type| event_type_id(*event_type))
            .collect()
    }
}

/// Whether `pattern` names the identifier: it is equal to it, or it ends
/// with `*` and the identifier starts with what stands before.
fn matches_pattern(pattern: &str, id: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => id.starts_with(prefix),
        None => pattern == id,
    }
}

/// Whether the engine publishes events of this type.
fn is_published(event_type: TaskEventType) -> bool {
    use TaskEventType as T;
    matches!(
        event_type,
        T::TaskCreated
            | T::TaskQueued
            | T::TaskClaimed
            | T::TaskStarted
            | T::TaskCompleted
            | T::TaskFailed
            | T::TaskCancelled
            | T::TaskTimedOut
            | T::TaskRetrying
            | T::TaskWaiting
            | T::TaskResumed
            | T::WaitConditionSet
            | T::WaitConditionSatisfied
            | T::WaitTimedOut
            | T::TaskCancelRequested
            | T::TaskPaused
            | T::TaskUnpaused
            | T::SlaBreached
            | T::QueueHeld
            | T::QueueReleased
    )
}

fn short(text: &str) -> String {
    text.chars().take(SHORT_TEXT).collect()
}

/// The deadline that ended a task, as the schema names it; `None` for a
/// deadline the schema has no name for (the timeout of a wait, which has an
/// event of its own).
pub(crate) fn timeout_type(deadline: &str) -> Option<&'static str> {
    match deadline.strip_suffix("_timeout").unwrap_or(deadline) {
        "queue" => Some("queue"),
        "assignment" => Some("assignment"),
        "execution" => Some("execution"),
        // The lease of the worker session ended because its heartbeats
        // stopped: the history names the lease, the schema the heartbeat.
        "heartbeat" | "lease_expired" => Some("heartbeat"),
        "lifetime" => Some("lifetime"),
        // The worker lost the right to work on the task.
        "claim_revoked" => Some("claim_revoked"),
        _ => None,
    }
}

/// Adds the members whose published name or form differs from the history.
/// `None` when the event has no published form after all.
fn add_special(event: &EventRecord, actor: &str, out: &mut Map<String, Value>) -> Option<()> {
    use TaskEventType as T;
    let text = |name: &str| event.data.get(name).and_then(Value::as_str);
    match event.event_type {
        T::TaskCreated => {
            out.insert("created_by".to_owned(), json!(actor));
            out.insert("initial_state".to_owned(), json!(text("state")?));
        }
        T::TaskQueued => {
            // The history says more about why a task is queued than the
            // schema lets through.
            if let Some(reason @ ("released" | "reenqueued")) = text("reason") {
                out.insert("reason".to_owned(), json!(reason));
            }
        }
        T::TaskClaimed | T::TaskStarted => {
            out.insert("assignee".to_owned(), json!(text("worker_id")?));
            out.insert("assignee_subject".to_owned(), json!(actor));
        }
        T::TaskTimedOut => {
            let kind = timeout_type(text("deadline")?)?;
            out.insert("timeout_type".to_owned(), json!(kind));
            out.insert("result_code".to_owned(), json!("timed_out"));
        }
        T::TaskCancelRequested => {
            out.insert("requested_by".to_owned(), json!(actor));
        }
        T::TaskPaused | T::TaskUnpaused => {
            if let Some(reason) = text("reason").filter(|reason| !reason.is_empty()) {
                out.insert("reason".to_owned(), json!(short(reason)));
            }
        }
        _ => {}
    }
    Some(())
}

/// The published form of an event.
///
/// `queue` is the GTS identifier of the queue of the task, when it is known;
/// a queue event carries its queue in its own details. `None` when the event
/// type is not published, or the event lacks what its schema requires.
#[must_use]
pub fn published(event: &EventRecord, queue: Option<&str>) -> Option<Published> {
    if !is_published(event.event_type) {
        return None;
    }
    let type_id = event_type_id(event.event_type)?;
    let actor = event.actor.to_stored();
    let mut out = Map::new();
    let (subject, subject_type) = if let Some(task_id) = event.task_id {
        out.insert("task_id".to_owned(), json!(task_id));
        if let Some(queue) = queue {
            out.insert("queue".to_owned(), json!(queue));
        }
        (task_id.to_string(), TASK_TYPE)
    } else {
        let queue = event.data.get("queue").and_then(Value::as_str)?;
        out.insert("queue".to_owned(), json!(queue));
        (queue.to_owned(), QUEUE_TYPE)
    };
    if names_actor(event.event_type) {
        out.insert("actor".to_owned(), json!(actor));
    }
    for name in same_name(event.event_type) {
        if let Some(value) = event.data.get(*name).filter(|value| !value.is_null()) {
            out.insert((*name).to_owned(), value.clone());
        }
    }
    add_special(event, &actor, &mut out)?;
    Some(Published {
        type_id,
        subject,
        subject_type,
        data: Value::Object(out),
    })
}

#[cfg(test)]
#[path = "publication_tests.rs"]
mod publication_tests;
