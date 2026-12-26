//! What follows a change in the store, whether or not somebody still waits for
//! it.

/// What the domain does when its change is committed. For an audit line above
/// all: a transaction goes on when its caller goes away, and then nobody else
/// could write who has asked for the change.
///
/// The store calls it once, after the commit, and only if this very call has made
/// the change. So there is no line about a transaction that was rolled back, and
/// no second one about a change that somebody else has made already.
///
/// It is not called when the process ends between the commit and the call, or
/// when the connection is lost during the commit and nobody knows its outcome.
pub type AfterCommit = Box<dyn FnOnce() + Send>;
