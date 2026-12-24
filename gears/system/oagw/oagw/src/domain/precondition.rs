//! The write precondition on a stored upstream's or route's revision
//! (ADR-0018 *Conditional Writes*).

use oagw_sdk::Revision;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::error::DomainError;

/// What a write requires of the stored row's revision.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Precondition {
    /// Nothing: the write always applies.
    #[default]
    None,
    /// The row is at one of these revisions; with none, never met (such as
    /// an `If-Match` with only a weak `ETag`).
    AnyOf(Vec<Revision>),
}

impl Precondition {
    /// Refuse a write to a row read at `stored` that this precondition does
    /// not allow. Otherwise, the revision the repository must still find when
    /// it writes: this check alone would miss a write in between.
    ///
    /// # Errors
    ///
    /// [`DomainError::RevisionMismatch`] when the precondition is not met.
    pub fn check(
        &self,
        entity: &'static str,
        id: Uuid,
        stored: Revision,
    ) -> Result<Option<Revision>, DomainError> {
        match self {
            Self::None => Ok(None),
            Self::AnyOf(expected) if expected.contains(&stored) => Ok(Some(stored)),
            Self::AnyOf(_) => Err(DomainError::RevisionMismatch { entity, id }),
        }
    }
}

impl From<Option<Revision>> for Precondition {
    fn from(expected: Option<Revision>) -> Self {
        expected.map_or(Self::None, |r| Self::AnyOf(vec![r]))
    }
}
