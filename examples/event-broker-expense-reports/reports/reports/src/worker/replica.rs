//! This worker pod's id, as `reports.handled_by` stores it and the worker's
//! lines name it.

use std::fmt;

/// The id of one worker pod: 1 to [`ReplicaId::MAX_LEN`] bytes, so it always
/// fits `reports.handled_by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaId(String);

impl ReplicaId {
    /// The most bytes an id holds: the length of `reports.handled_by`.
    pub const MAX_LEN: usize = 64;

    /// The id `id`, checked against the column it is stored in.
    ///
    /// # Errors
    ///
    /// [`ReplicaIdError::Empty`] for an empty `id`;
    /// [`ReplicaIdError::TooLong`] for one longer than [`Self::MAX_LEN`]
    /// bytes. Neither quotes the id.
    pub fn try_new(id: String) -> Result<Self, ReplicaIdError> {
        if id.is_empty() {
            return Err(ReplicaIdError::Empty);
        }
        if id.len() > Self::MAX_LEN {
            return Err(ReplicaIdError::TooLong { len: id.len() });
        }
        Ok(Self(id))
    }

    /// The id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ReplicaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a value cannot be a replica id. The text follows the name of where the
/// value came from (`REPLICA_ID is empty; ..`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplicaIdError {
    #[error(
        "is empty; a replica id is 1 to {} bytes, the length of reports.handled_by",
        ReplicaId::MAX_LEN
    )]
    Empty,
    #[error(
        "is {len} bytes; a replica id is 1 to {} bytes, the length of reports.handled_by",
        ReplicaId::MAX_LEN
    )]
    TooLong { len: usize },
}

#[cfg(test)]
#[path = "replica_tests.rs"]
mod replica_tests;
