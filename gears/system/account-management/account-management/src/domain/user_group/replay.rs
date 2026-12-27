//! Replay of keyed requests: a client may repeat a request with the same
//! `Idempotency-Key` and gets the first answer again.
//!
//! The repository looks the key up and stores the answer inside the
//! transaction of the change, see [`crate::domain::user_group::repo`]. A
//! refusal is not stored, so a refused request can be repeated with its key.
//!
//! What is stored says nothing about REST. Whoever sends an answer builds the first
//! and the repeated one from the same value.

use account_management_sdk::UserGroup;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::Duration;
use toolkit_macros::domain_model;
use toolkit_security::crypto::hash::Sha256;
use uuid::Uuid;

use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::user_group::audit::{AuditActor, Operation};
use crate::domain::user_group::deletion::model::DeletionResult;

/// How long an answer is kept.
pub const ANSWER_LIFETIME: Duration = Duration::hours(24);

/// The longest `Idempotency-Key`.
const MAX_KEY_CHARS: usize = 255;

/// A change that a request can have a key for, with the ids that the request names
/// beside its tenant.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyedOperation {
    CreateGroup,
    RenameGroup(Uuid),
    DeleteGroup(Uuid),
    AddMember { group_id: Uuid, user_id: Uuid },
    RemoveMember { group_id: Uuid, user_id: Uuid },
}

impl KeyedOperation {
    /// The name of the operation, as in its audit lines.
    #[must_use]
    pub const fn name(self) -> &'static str {
        let operation = match self {
            Self::CreateGroup => Operation::CreateGroup,
            Self::RenameGroup(_) => Operation::RenameGroup,
            Self::DeleteGroup(_) => Operation::DeleteGroup,
            Self::AddMember { .. } => Operation::AddMember,
            Self::RemoveMember { .. } => Operation::RemoveMember,
        };
        operation.as_str()
    }

    /// The ids as one text. It is empty for a creation, because AM issues the id.
    #[must_use]
    pub fn target(self) -> String {
        match self {
            Self::CreateGroup => String::new(),
            Self::RenameGroup(group_id) | Self::DeleteGroup(group_id) => group_id.to_string(),
            Self::AddMember { group_id, user_id } | Self::RemoveMember { group_id, user_id } => {
                format!("{group_id}/{user_id}")
            }
        }
    }
}

/// The `Idempotency-Key` of a request, with a hash of what the request asks for.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestKey {
    pub key: String,
    /// The one in the hash.
    operation: KeyedOperation,
    /// SHA-256 over the operation, the body and the expected version. A key that
    /// comes back with another hash was reused.
    pub payload_hash: [u8; 32],
}

impl RequestKey {
    /// # Errors
    ///
    /// [`DomainError::Validation`] when `key` does not have 1 to 255 visible
    /// ASCII characters.
    pub fn new(
        operation: KeyedOperation,
        key: String,
        body: &impl Serialize,
        expected_version: Option<i64>,
    ) -> Result<Self, DomainError> {
        // One byte per character, because everything else is refused.
        if !(1..=MAX_KEY_CHARS).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(DomainError::Validation {
                detail: format!(
                    "Idempotency-Key must have 1 to {MAX_KEY_CHARS} visible ASCII characters"
                ),
            });
        }
        let request = (operation.name(), operation.target(), body, expected_version);
        let request = serde_json::to_value(&request).map_err(|err| {
            DomainError::internal(format!("a user group request cannot be written: {err}"))
        })?;
        let payload_hash = Sha256::digest(canonical(&request).to_string());
        Ok(Self {
            key,
            operation,
            payload_hash,
        })
    }

    /// The request of `caller` that has this key. `operation` is the one that the key
    /// was made for, because the hash covers it.
    #[must_use]
    pub fn of(self, caller: AuditActor, operation: KeyedOperation) -> RequestIdentity {
        debug_assert_eq!(self.operation, operation, "a key belongs to one operation");
        RequestIdentity {
            caller,
            operation,
            key: self.key,
            payload_hash: self.payload_hash,
        }
    }
}

/// A request with an `Idempotency-Key`. Together with the tenant, `caller`,
/// `operation` and `key` find the stored answer.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIdentity {
    /// The subject and its home tenant own the key. The type of the subject is
    /// stored for information.
    pub caller: AuditActor,
    pub operation: KeyedOperation,
    pub key: String,
    /// See [`RequestKey::payload_hash`].
    pub payload_hash: [u8; 32],
}

impl RequestIdentity {
    /// # Errors
    ///
    /// The errors of [`RequestKey::new`].
    pub fn new(
        caller: AuditActor,
        operation: KeyedOperation,
        key: String,
        body: &impl Serialize,
        expected_version: Option<i64>,
    ) -> Result<Self, DomainError> {
        let key = RequestKey::new(operation, key, body, expected_version)?;
        Ok(key.of(caller, operation))
    }
}

/// The same JSON with the fields of every object in alphabetical order.
///
/// `serde_json` sorts them itself only while no crate of the build turns its
/// `preserve_order` feature on.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_unstable_by_key(|(name, _)| *name);
            let sorted = fields
                .into_iter()
                .map(|(name, value)| (name.clone(), canonical(value)));
            Value::Object(sorted.collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        scalar => scalar.clone(),
    }
}

/// When nobody knows whether a change was made, tell the client that the key of the
/// request answers this. For the requests about user groups: no other request of AM
/// has a key.
#[must_use]
pub fn name_the_key(err: DomainError) -> DomainError {
    let is_unknown = err.unfinished_change() == Some(UnfinishedChange::OutcomeUnknown);
    match err {
        DomainError::ServiceUnavailable {
            detail,
            retry_after,
            cause,
        } if is_unknown => DomainError::ServiceUnavailable {
            detail: format!(
                "{detail}. A request that had an `Idempotency-Key` can be sent again with the \
                 same key"
            ),
            retry_after,
            cause,
        },
        other => other,
    }
}

/// What a request was told when it had carried its change out.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredAnswer {
    /// The group as it was after its creation or its change.
    Group(UserGroup),
    /// The member was added or removed. It does not say whether the user was a
    /// member before.
    Member,
    Deletion(DeletionResult),
}

impl StoredAnswer {
    /// The answer to a creation or a change of a group.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when it is the answer to another request.
    pub fn into_group(self) -> Result<UserGroup, DomainError> {
        match self {
            Self::Group(group) => Ok(group),
            other => Err(other.is_not("a group")),
        }
    }

    /// The answer to a change of a member.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when it is the answer to another request.
    pub fn into_member(self) -> Result<(), DomainError> {
        match self {
            Self::Member => Ok(()),
            other => Err(other.is_not("a member")),
        }
    }

    /// The answer to the deletion of a group.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when it is the answer to another request.
    pub fn into_deletion(self) -> Result<DeletionResult, DomainError> {
        match self {
            Self::Deletion(result) => Ok(result),
            other => Err(other.is_not("the deletion of a group")),
        }
    }

    /// The name of the group stays out of the text.
    fn is_not(&self, expected: &str) -> DomainError {
        let found = match self {
            Self::Group(_) => "a group",
            Self::Member => "a member",
            Self::Deletion(_) => "the deletion of a group",
        };
        DomainError::internal(format!(
            "the stored answer to a request about {expected} is about {found}"
        ))
    }
}

/// The result of a write that may be a repeated one.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written<T> {
    /// The request was carried out now.
    Fresh(T),
    /// The request was carried out before. This is what it was told then.
    Replayed(T),
}

impl<T> Written<T> {
    /// The answer, for a caller that does not need to know whether the request was
    /// repeated.
    pub fn into_inner(self) -> T {
        match self {
            Self::Fresh(answer) | Self::Replayed(answer) => answer,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "replay_tests.rs"]
mod replay_tests;
