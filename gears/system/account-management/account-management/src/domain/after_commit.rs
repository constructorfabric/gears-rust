//! What follows a change in the store, whether or not somebody still waits for
//! it.

use toolkit_macros::domain_model;

/// What the domain does when its change is committed. For an audit line above
/// all: a transaction goes on when its caller goes away, and then nobody else
/// could write who has asked for the change.
///
/// The store calls it once, after the commit, and only if this very call has made
/// the change. So there is no line about a transaction that was rolled back, and
/// no second one about a change that somebody else has made already.
///
/// It is also called when the answer to the COMMIT got lost, with
/// [`CommitOutcome::Unknown`]. The change may be there then, and a repetition
/// that finds it leaves no line.
///
/// It is not called when the process ends between the commit and the call.
pub type AfterCommit = Box<dyn FnOnce(CommitOutcome) + Send>;

/// What is known about a change after its COMMIT.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The change was made.
    Done,
    /// The change may have been made: the database gave no answer.
    Unknown,
}

impl CommitOutcome {
    /// The `outcome` of a line on `am.events`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "ok",
            Self::Unknown => "unknown",
        }
    }
}
