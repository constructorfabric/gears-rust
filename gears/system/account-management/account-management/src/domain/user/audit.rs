//! The audit lines about the deletion of a user, on the `am.events` target.
//!
//! Each of them belongs to a change of the record of the deletion. So it is written
//! after the commit, by whoever has made the change, a request or the sweep. It names
//! who asked for the deletion, also when that request got its answer long ago.

use uuid::Uuid;

use crate::domain::after_commit::{AfterCommit, CommitOutcome};
use crate::domain::user_group::audit::RequestedBy;

/// The provider has confirmed that the user is gone.
pub(super) const CONFIRMED: &str = "user_deprovision_confirmed";
/// Nothing is left to do.
pub(super) const DEPROVISIONED: &str = "user_deprovisioned";
/// The provider still has the user, and the deletion is forgotten.
pub(super) const WITHDRAWN: &str = "user_deprovision_withdrawn";

/// The line about `event`. It has `actor="system"` in the place of a person when the
/// record does not name one: a release without that column has written it.
pub(super) fn line(
    event: &'static str,
    tenant_id: Uuid,
    user_id: Uuid,
    requested_by: Option<RequestedBy>,
    text: &'static str,
) -> AfterCommit {
    Box::new(move |commit: CommitOutcome| {
        let by = requested_by.as_ref();
        tracing::info!(
            target: "am.events",
            event,
            tenant_id = %tenant_id,
            user_id = %user_id,
            actor = by.is_none().then_some("system"),
            actor_uuid = by.map(|by| tracing::field::display(by.actor.subject_id)),
            correlation_id = by.and_then(|by| by.correlation_id.as_deref()),
            outcome = commit.as_str(),
            "{text}"
        );
    })
}
