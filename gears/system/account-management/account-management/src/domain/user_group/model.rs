//! Value types of a user group.

use account_management_sdk::UserGroup;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Characters (not bytes) a group name may have after trimming.
pub const MAX_NAME_CHARS: usize = 255;

/// Lifecycle state of a user group.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserGroupState {
    Active,
    /// The group is being deleted. It is still readable and holds its name,
    /// but it accepts no edit.
    Deleting,
}

impl UserGroupState {
    /// The `SMALLINT` encoding of the `user_groups.state` column.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Active => 0,
            Self::Deleting => 1,
        }
    }

    /// Decode `user_groups.state`. `None` for a value outside `{0, 1}`.
    #[must_use]
    pub const fn from_smallint(value: i16) -> Option<Self> {
        match value {
            0 => Some(Self::Active),
            1 => Some(Self::Deleting),
            _ => None,
        }
    }
}

/// A stored user group.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserGroupModel {
    pub tenant_id: Uuid,
    pub id: Uuid,
    pub name: String,
    pub state: UserGroupState,
    /// Starts at 1. Every change of name or state adds one.
    pub version: i64,
    /// Starts at 0. The beginning of a deletion adds one, and that invalidates
    /// every membership addition that is being checked, also if the group stays.
    pub membership_revision: i64,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl From<UserGroupState> for account_management_sdk::UserGroupState {
    fn from(state: UserGroupState) -> Self {
        match state {
            UserGroupState::Active => Self::Active,
            UserGroupState::Deleting => Self::Deleting,
        }
    }
}

impl From<UserGroupModel> for UserGroup {
    fn from(group: UserGroupModel) -> Self {
        Self::new(
            group.id,
            group.tenant_id,
            group.name,
            group.state.into(),
            group.version,
            group.created_at,
            group.updated_at,
        )
    }
}

/// A group to create. The caller issues `id` and passes `name` through
/// [`normalize_group_name`] first.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUserGroup {
    pub tenant_id: Uuid,
    pub id: Uuid,
    pub name: String,
}

/// A change to a group. `None` keeps the current value.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserGroupPatch {
    /// The new name, already passed through [`normalize_group_name`].
    pub name: Option<String>,
}

/// The composed form (Unicode NFC) of a text.
///
/// Unicode can write a letter like `Ä` as one character or as two that look the
/// same. Every name is stored in the composed form, so whatever is compared
/// with a name must have it too.
#[must_use]
pub fn compose(text: &str) -> String {
    text.nfc().collect()
}

/// Bring a group name into the form that is stored: composed and trimmed. Check
/// that it then has 1 to [`MAX_NAME_CHARS`] characters and no control character.
/// `PostgreSQL` cannot store U+0000.
///
/// Without the composed form a tenant could have two groups with names that
/// nobody can tell apart.
///
/// # Errors
///
/// [`DomainError::Validation`] when the name is blank, too long or has a
/// control character. The detail does not repeat the name.
pub fn normalize_group_name(raw: &str) -> Result<String, DomainError> {
    let composed = compose(raw);
    let name = composed.trim();
    if name.is_empty() {
        return Err(DomainError::Validation {
            detail: "user group name must not be blank".to_owned(),
        });
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(DomainError::Validation {
            detail: format!("user group name must have at most {MAX_NAME_CHARS} characters"),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(DomainError::Validation {
            detail: "user group name must not contain control characters".to_owned(),
        });
    }
    Ok(name.to_owned())
}

/// The form of a normalized name that is unique in a tenant: two names that
/// differ only in case have the same key.
///
/// The lowercase form is composed again: some capital letters have no composed
/// form, and lowercasing leaves such a letter in two characters.
///
/// It is computed here and not with the `lower()` of the database, because
/// that function covers only ASCII on `SQLite`.
#[must_use]
pub fn group_name_key(name: &str) -> String {
    compose(&name.to_lowercase())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "model_tests.rs"]
mod model_tests;
