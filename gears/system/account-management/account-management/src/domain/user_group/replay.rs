//! Replay of keyed requests: a client may repeat a request with the same
//! `Idempotency-Key` and gets the first answer again.
//!
//! The repository looks the key up and stores the answer inside the
//! transaction of the change, see [`crate::domain::user_group::repo`]. A
//! refusal is not stored, so a refused request can be repeated with its key.

use account_management_sdk::{UserGroup, UserGroupDeletion, UserGroupDeletionOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::Duration;
use toolkit_macros::domain_model;
use toolkit_security::crypto::hash::Sha256;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::deletion::model::{GroupDeletion, RETRY_AFTER_SECS};

/// How long an answer is kept.
pub const ANSWER_LIFETIME: Duration = Duration::hours(24);

/// The longest `Idempotency-Key`.
const MAX_KEY_CHARS: usize = 255;

/// A request with an `Idempotency-Key`. Together with the tenant, `caller`,
/// `method`, `target_path` and `key` find the stored answer.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIdentity {
    /// The subject and its home tenant own the key. The type of the subject is
    /// stored for information.
    pub caller: AuditActor,
    pub method: &'static str,
    /// From [`collection_path`], [`group_path`] or [`member_path`], so that
    /// REST and the SDK name the same request.
    pub target_path: String,
    pub key: String,
    /// SHA-256 over the method, the path, the body and the expected version.
    /// A key that comes back with another hash was reused.
    pub payload_hash: [u8; 32],
}

impl RequestIdentity {
    /// # Errors
    ///
    /// [`DomainError::Validation`] when `key` does not have 1 to 255 visible
    /// ASCII characters.
    pub fn new(
        caller: AuditActor,
        method: &'static str,
        target_path: String,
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
        let request = to_json(&(method, &target_path, body, expected_version))?;
        let payload_hash = Sha256::digest(canonical(&request).to_string());
        Ok(Self {
            caller,
            method,
            target_path,
            key,
            payload_hash,
        })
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

/// The path of the user groups of a tenant.
#[must_use]
pub fn collection_path(tenant_id: Uuid) -> String {
    format!("/account-management/v1/tenants/{tenant_id}/user-groups")
}

/// The path of one user group.
#[must_use]
pub fn group_path(tenant_id: Uuid, group_id: Uuid) -> String {
    format!("{}/{group_id}", collection_path(tenant_id))
}

/// The path of the deletion of a user group, where a client reads its outcome.
#[must_use]
pub fn deletion_path(tenant_id: Uuid, operation_id: Uuid) -> String {
    format!("/account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}")
}

/// The path of one member of a user group.
#[must_use]
pub fn member_path(tenant_id: Uuid, group_id: Uuid, user_id: Uuid) -> String {
    format!("{}/members/{user_id}", group_path(tenant_id, group_id))
}

/// The `ETag` of a group with this version.
#[must_use]
pub fn group_etag(version: i64) -> String {
    format!("\"{version}\"")
}

/// A successful answer as REST sends it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAnswer {
    pub status: u16,
    pub etag: Option<String>,
    pub location: Option<String>,
    /// The `Retry-After` in seconds.
    pub retry_after: Option<u32>,
    pub body: Option<Value>,
    /// The deletion of a group that the answer is about. It has a column of its
    /// own, and a client sees it only in the address of a deletion that is not
    /// over.
    #[serde(skip)]
    pub deletion: Option<Uuid>,
}

impl StoredAnswer {
    /// The answer to the creation of `group`.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when the group cannot be written as JSON.
    pub fn created(group: &UserGroup) -> Result<Self, DomainError> {
        Ok(Self {
            status: 201,
            location: Some(group_path(group.tenant_id, group.id)),
            ..Self::changed(group)?
        })
    }

    /// The answer to a change of `group`.
    ///
    /// # Errors
    ///
    /// As on [`Self::created`].
    pub fn changed(group: &UserGroup) -> Result<Self, DomainError> {
        let mut body = to_json(group)?;
        // REST carries the version in the ETag only.
        if let Some(fields) = body.as_object_mut() {
            fields.remove("version");
        }
        Ok(Self {
            etag: Some(group_etag(group.version)),
            body: Some(body),
            ..Self::empty(200)
        })
    }

    /// The answer to a change of a member. It does not say whether the member
    /// was there before.
    #[must_use]
    pub const fn no_content() -> Self {
        Self::empty(204)
    }

    /// The answer to the deletion of a group while it is not over.
    ///
    /// # Errors
    ///
    /// As on [`Self::created`].
    pub fn deletion_accepted(deletion: &GroupDeletion) -> Result<Self, DomainError> {
        let GroupDeletion {
            operation_id,
            tenant_id,
            ..
        } = *deletion;
        Ok(Self {
            location: Some(deletion_path(tenant_id, operation_id)),
            retry_after: Some(RETRY_AFTER_SECS),
            body: Some(to_json(&UserGroupDeletion::from(deletion))?),
            deletion: Some(operation_id),
            ..Self::empty(202)
        })
    }

    /// The answer to the deletion of a group that is gone.
    #[must_use]
    pub fn group_deleted(operation_id: Uuid) -> Self {
        Self {
            deletion: Some(operation_id),
            ..Self::empty(204)
        }
    }

    const fn empty(status: u16) -> Self {
        Self {
            status,
            etag: None,
            location: None,
            retry_after: None,
            body: None,
            deletion: None,
        }
    }

    /// How the deletion of the group stood when the answer was given.
    fn into_deletion(self, group_id: Uuid) -> Option<UserGroupDeletion> {
        let outcome = match self.status {
            202 => UserGroupDeletionOutcome::Pending,
            204 => UserGroupDeletionOutcome::Deleted,
            _ => return None,
        };
        Some(UserGroupDeletion::new(
            self.deletion?,
            group_id,
            outcome,
            None,
        ))
    }

    /// The group that the answer describes.
    fn into_group(self) -> Option<UserGroup> {
        let version: i64 = self.etag?.trim_matches('"').parse().ok()?;
        let mut body = self.body?;
        body.as_object_mut()?
            .insert("version".to_owned(), json!(version));
        serde_json::from_value(body).ok()
    }
}

/// The result of a write that may be a repeated one.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written<T> {
    /// The request was carried out now.
    Fresh(T),
    /// The request was carried out before. This is the answer it got then.
    Replayed(StoredAnswer),
}

impl<T> Written<T> {
    pub fn map<U>(self, convert: impl FnOnce(T) -> U) -> Written<U> {
        match self {
            Self::Fresh(value) => Written::Fresh(convert(value)),
            Self::Replayed(answer) => Written::Replayed(answer),
        }
    }
}

impl Written<UserGroup> {
    /// The group of the answer, for a caller that does not need to know
    /// whether the request was repeated.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when the stored answer holds no group.
    pub fn into_group(self) -> Result<UserGroup, DomainError> {
        match self {
            Self::Fresh(group) => Ok(group),
            Self::Replayed(answer) => answer.into_group().ok_or_else(|| {
                DomainError::internal("the stored answer of a user group request holds no group")
            }),
        }
    }
}

impl Written<GroupDeletion> {
    /// The deletion of the answer to a request about the group `group_id`, for
    /// a caller that does not need to know whether the request was repeated.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when the stored answer names no deletion.
    pub fn into_deletion(self, group_id: Uuid) -> Result<UserGroupDeletion, DomainError> {
        match self {
            Self::Fresh(deletion) => Ok((&deletion).into()),
            Self::Replayed(answer) => answer.into_deletion(group_id).ok_or_else(|| {
                DomainError::internal(
                    "the stored answer to the deletion of a user group names no deletion",
                )
            }),
        }
    }
}

fn to_json(value: &impl Serialize) -> Result<Value, DomainError> {
    serde_json::to_value(value).map_err(|err| {
        DomainError::internal(format!("a user group request cannot be written: {err}"))
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "replay_tests.rs"]
mod replay_tests;
