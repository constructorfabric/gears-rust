//! What the creator of a task was proved to be allowed to do (PRD §5.11
//! Creator authority).
//!
//! A worker acts with its own identity, never with the creator's token. So
//! the engine proves at creation that the creator may do what the task will
//! do: for every check of the task type it reads the resource the input
//! names and asks the decision point, with the creator's own context,
//! whether the creator may do the action on it. The answers are kept on the
//! task and count for a limited time.

use serde_json::{Value, json};
use time::OffsetDateTime;
use toolkit_macros::domain_model;

use crate::domain::catalog::{Authority, AuthorityMode, CreatorCheck};
use crate::domain::error::DomainError;

/// One thing the creator was proved to be allowed to do.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// GTS type of the resource.
    pub resource_type: String,
    /// The resource, as the input names it.
    pub resource_id: String,
    /// The action.
    pub action: String,
}

/// The record of the creator's authority that a task carries.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityRecord {
    /// Whether the creator was checked at all.
    pub mode: AuthorityMode,
    /// What was proved, in the order of the checks of the type.
    pub verdicts: Vec<Verdict>,
    /// When it was proved.
    pub checked_at: OffsetDateTime,
    /// Until when it counts; `None` when nothing was checked.
    pub verified_until: Option<OffsetDateTime>,
    /// How long a proof counts, in seconds.
    pub age_secs: u32,
}

fn mode_name(mode: AuthorityMode) -> &'static str {
    match mode {
        AuthorityMode::CreatorVerified => "creator_verified",
        AuthorityMode::Worker => "worker",
    }
}

impl AuthorityRecord {
    /// The record of a task whose checks passed at `now`. With no verdicts
    /// there is nothing that can grow old.
    #[must_use]
    pub fn new(
        mode: AuthorityMode,
        verdicts: Vec<Verdict>,
        now: OffsetDateTime,
        age_secs: u32,
    ) -> Self {
        let verified_until =
            (!verdicts.is_empty()).then(|| now + time::Duration::seconds(i64::from(age_secs)));
        Self {
            mode,
            verdicts,
            checked_at: now,
            verified_until,
            age_secs,
        }
    }

    /// The same proof, given again at `now`.
    #[must_use]
    pub fn renewed(&self, now: OffsetDateTime) -> Self {
        Self::new(self.mode, self.verdicts.clone(), now, self.age_secs)
    }

    /// Whether the proof is too old to act on.
    #[must_use]
    pub fn expired(&self, now: OffsetDateTime) -> bool {
        self.verified_until.is_some_and(|until| until <= now)
    }

    /// The stored form.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let verdicts: Vec<Value> = self
            .verdicts
            .iter()
            .map(|verdict| {
                json!({
                    "resource_type": verdict.resource_type,
                    "resource_id": verdict.resource_id,
                    "action": verdict.action,
                })
            })
            .collect();
        json!({
            "mode": mode_name(self.mode),
            "verdicts": verdicts,
            "checked_at": self.checked_at.unix_timestamp(),
            "verified_until": self.verified_until.map(OffsetDateTime::unix_timestamp),
            "age_secs": self.age_secs,
        })
    }

    /// Reads the stored form. A record this version cannot read is a
    /// record with nothing proved that never grows old.
    #[must_use]
    pub fn from_json(stored: &Value) -> Self {
        let mode = match stored.get("mode").and_then(Value::as_str) {
            Some("worker") => AuthorityMode::Worker,
            _ => AuthorityMode::CreatorVerified,
        };
        let text = |item: &Value, name: &str| {
            item.get(name)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let verdicts = stored
            .get("verdicts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| Verdict {
                        resource_type: text(item, "resource_type"),
                        resource_id: text(item, "resource_id"),
                        action: text(item, "action"),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let time = |name: &str| {
            stored
                .get(name)
                .and_then(Value::as_i64)
                .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
        };
        Self {
            mode,
            verdicts,
            checked_at: time("checked_at").unwrap_or(OffsetDateTime::UNIX_EPOCH),
            verified_until: time("verified_until"),
            age_secs: stored
                .get("age_secs")
                .and_then(Value::as_u64)
                .and_then(|age| u32::try_from(age).ok())
                .unwrap_or(0),
        }
    }
}

/// What the checks of a task type ask about one input: one question per
/// check, in declaration order. A type in `worker` mode asks nothing.
///
/// # Errors
///
/// [`DomainError::Invalid`] when the input does not name a resource where a
/// check expects one.
pub fn questions(authority: &Authority, input: &Value) -> Result<Vec<Verdict>, DomainError> {
    if authority.mode == AuthorityMode::Worker {
        return Ok(Vec::new());
    }
    authority
        .checks
        .iter()
        .map(|check| question(check, input))
        .collect()
}

fn question(check: &CreatorCheck, input: &Value) -> Result<Verdict, DomainError> {
    let named = input
        .pointer(&check.source)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let Some(resource_id) = named else {
        return Err(DomainError::invalid(
            format!("input{}", check.source),
            "must name the resource the task works on",
        ));
    };
    Ok(Verdict {
        resource_type: check.resource_type.clone(),
        resource_id: resource_id.to_owned(),
        action: check.action.clone(),
    })
}

#[cfg(test)]
#[path = "authority_tests.rs"]
mod authority_tests;
