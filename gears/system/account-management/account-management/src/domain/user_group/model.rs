//! Value types of a user group.

use account_management_sdk::UserGroup;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::domain::error::{DomainError, UserGroupConflictReason};

/// Characters (not bytes) a group name may have after trimming.
pub const MAX_NAME_CHARS: usize = 255;

/// The longest text that is composed. It is enough for [`MAX_NAME_CHARS`] letters in
/// any form.
const MAX_RAW_BYTES: usize = 4 * 1024;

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

impl UserGroupModel {
    /// Refuse a caller who has read another version of the group.
    ///
    /// # Errors
    ///
    /// [`DomainError::UserGroupPreconditionFailed`] when the group does not have
    /// `expected_version`.
    pub fn demand_version(&self, expected_version: i64) -> Result<(), DomainError> {
        if self.version != expected_version {
            return Err(DomainError::UserGroupPreconditionFailed {
                detail: format!(
                    "user group {} has version {}, not {expected_version}",
                    self.id, self.version
                ),
            });
        }
        Ok(())
    }

    /// Refuse a change to a group that is being deleted.
    ///
    /// # Errors
    ///
    /// [`DomainError::UserGroupConflict`] with `GROUP_DELETING`.
    pub fn refuse_deleting(&self) -> Result<(), DomainError> {
        if self.state == UserGroupState::Deleting {
            return Err(DomainError::UserGroupConflict {
                reason: UserGroupConflictReason::GroupDeleting,
                detail: format!("user group {} is being deleted", self.id),
            });
        }
        Ok(())
    }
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
        // Every field by its name, so that a new one cannot be forgotten.
        let UserGroupModel {
            tenant_id,
            id,
            name,
            state,
            version,
            membership_revision: _,
            created_at,
            updated_at,
        } = group;
        Self::new(id, tenant_id, name)
            .with_state(state.into())
            .with_version(version)
            .with_created_at(created_at)
            .with_updated_at(updated_at)
    }
}

/// A group to create. The caller issues `id`.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUserGroup {
    pub tenant_id: Uuid,
    pub id: Uuid,
    pub name: GroupName,
}

/// A change to a group. `None` keeps the current value.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserGroupPatch {
    pub name: Option<GroupName>,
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

/// The name of a group in the form that is stored. Only [`Self::normalize`] makes
/// one, so no caller can forget a rule.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupName(String);

impl GroupName {
    /// Compose and trim a name. Without the composed form a tenant could have two
    /// groups with names that nobody can tell apart.
    ///
    /// The result has 1 to [`MAX_NAME_CHARS`] characters, and a reader sees at least
    /// one of them. It has no control character (`PostgreSQL` cannot store U+0000)
    /// and none that hides something from the reader.
    ///
    /// # Errors
    ///
    /// [`DomainError::Validation`] when the name breaks one of these rules. The
    /// detail does not repeat the name.
    pub fn normalize(raw: &str) -> Result<Self, DomainError> {
        if raw.len() > MAX_RAW_BYTES {
            return Err(too_long());
        }
        let composed = compose(raw);
        let name = composed.trim();
        if name.chars().any(char::is_control) {
            return Err(refused("must not contain control characters"));
        }
        if name.chars().any(hides) {
            return Err(refused(
                "must not contain invisible characters or controls of the text direction",
            ));
        }
        if !name.chars().any(is_visible) {
            return Err(refused("must have a visible character"));
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(too_long());
        }
        Ok(Self(name.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The form that is unique in a tenant: two names that differ only in case, or in
    /// characters that leave nothing to see, have the same key. Those characters stay in
    /// the name, because emoji, flags and Japanese names need some of them.
    ///
    /// It does not cover letters of different alphabets that look alike.
    ///
    /// The lowercase form is composed again: some capital letters have no composed
    /// form, and lowercasing leaves such a letter in two characters. Two characters
    /// with an unseen one between them can have a composed form too.
    ///
    /// It is computed here and not with the `lower()` of the database, because
    /// that function covers only ASCII on `SQLite`.
    #[must_use]
    pub fn key(&self) -> String {
        let seen: String = self.0.chars().filter(|c| !is_unseen(*c)).collect();
        // Trimmed again: there can have been a space before an unseen character at the end.
        compose(&seen.trim().to_lowercase())
    }
}

fn refused(why: &str) -> DomainError {
    DomainError::Validation {
        detail: format!("user group name {why}"),
    }
}

fn too_long() -> DomainError {
    refused(&format!("must have at most {MAX_NAME_CHARS} characters"))
}

/// Whether the character makes a name look like another one. The controls of the text
/// direction (`Bidi_Control` in Unicode) change the order in which it is read. The
/// zero width space, the word joiner, the byte order mark and the soft hyphen are not
/// seen, and no language needs them in a name.
const fn hides(c: char) -> bool {
    matches!(
        c,
        '\u{61c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200b}'
            | '\u{2060}'
            | '\u{feff}'
            | '\u{ad}'
    )
}

/// Whether a reader sees the character if it stands alone.
fn is_visible(c: char) -> bool {
    !is_unseen(c) && !c.is_whitespace()
}

/// Whether the character leaves nothing to see. These are what Unicode calls
/// `Default_Ignorable_Code_Point`, and the Braille pattern without a dot.
const fn is_unseen(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "model_tests.rs"]
mod model_tests;
