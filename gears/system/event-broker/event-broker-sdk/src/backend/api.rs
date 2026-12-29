//! The traits a storage backend plugin implements (feature 0007 §2.1, §2.7).

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::append::{AppendRequest, Appended, Dedup};
use super::build::BuildContext;
use super::error::BackendError;
use super::ids::TopicPartition;
use super::provision::{LogClaim, Provisioning, TopicSpec};
use super::read::Wait;
use super::watch::Watch;
use crate::GtsTypeId;
use crate::api::Position;
use crate::models::{Event, PartitionRange, TopicSegment};
use crate::sequence::Sequence;

/// How far the startup work behind [`Backend::start`] has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Phase {
    /// The work goes on: every operation answers `Unavailable`.
    Starting,
    /// The operations can answer.
    Started,
}

/// The trait every storage backend plugin implements.
///
/// The backend owns a topic's log: it picks each event's partition from the
/// event's key and assigns its sequence. Ingest hands events over and learns
/// partition heads afterwards; delivery reads by offset. Retention is the
/// backend's own: it removes expired events on its own schedule from the
/// bounds `provision` handed it, ageing them by `sequence_time` (when it stored
/// them), and the gear never calls into it to sweep.
#[async_trait]
pub trait Backend: Send + Sync {
    /// Creates whatever the backend needs to hold the topic's log and stores
    /// `claim.new` as its log id; compare-and-set per [`LogClaim::check`],
    /// whose error it answers. Called again with the same log id and
    /// [`Replacing::Held`](super::Replacing::Held) when the topic's retention
    /// changes: the backend adopts the new bounds, and one holding nothing
    /// for the topic creates nothing and answers
    /// [`BackendError::NotProvisioned`].
    async fn provision(
        &self,
        topic: &TopicSpec,
        claim: &LogClaim,
    ) -> Result<Provisioning, BackendError>;

    /// Stores the request's events, returning only once every one of them is
    /// durable; exactly once per [`Fence`](super::Fence) unless [`dedup`](Self::dedup)
    /// is [`Dedup::AtLeastOnce`].
    async fn append(&self, request: &AppendRequest<'_>) -> Result<Appended, BackendError>;

    /// What deduplication this backend guarantees; declared once and logged at
    /// startup.
    fn dedup(&self) -> Dedup;

    /// The most events one `append` may carry; ingest never exceeds it.
    fn max_events_per_append(&self) -> usize;

    /// Events of `at` with sequence greater than `offset`, ascending, at most
    /// `max_events`. `Sequence::NONE` reads from the start.
    async fn read(
        &self,
        at: &TopicPartition,
        offset: Sequence,
        max_events: usize,
        wait: Wait,
    ) -> Result<Vec<Event>, BackendError>;

    /// `Exact`, `Earliest`, `Latest`, `At(t)` to the offset a cursor may hold.
    /// `Latest` is the highest sequence ever assigned, never lowered by
    /// removal; [`Sequence::NONE`] when none has been assigned.
    async fn resolve(
        &self,
        at: &TopicPartition,
        position: Position,
    ) -> Result<Sequence, BackendError>;

    /// How head changes are observed: pushed by the medium, or polled.
    fn watch(&self) -> Watch<'_>;

    async fn query(
        &self,
        at: &TopicPartition,
        range: PartitionRange,
    ) -> Result<Vec<TopicSegment>, BackendError>;

    /// Starts this instance's own work - retention, connection upkeep - and
    /// returns without waiting on the medium: an unreachable medium is a
    /// failed operation (`Unavailable`), never a failed start. An error is a
    /// fault no retry fixes. Called once, before the gear serves; operations
    /// before it answer `Unavailable` or succeed. A backend with no work of
    /// its own keeps the default.
    async fn start(&self) -> Result<(), BackendError> {
        Ok(())
    }

    /// Watches how far the startup work behind [`start`](Self::start) has
    /// come. [`Phase::Started`] is published once, after the operations can
    /// answer, and never taken back: not by [`stop`](Self::stop), and not
    /// while the medium is unreachable. The signal stays open for as long as
    /// the backend lives, or closes at `Started`. A backend without startup
    /// work keeps the default.
    fn phase(&self) -> watch::Receiver<Phase> {
        watch::channel(Phase::Started).1
    }

    /// Stops this instance's own work and returns once it has ended: in good
    /// order until `deadline` is cancelled, then at once. Touches no other
    /// instance, even one over the same storage; harmless before `start` and
    /// when called again. The instance is not started again; operations after
    /// it answer `Unavailable` or succeed.
    async fn stop(&self, _deadline: CancellationToken) {}
}

/// Builds backends of one GTS backend type from a registry entry's settings.
#[async_trait]
pub trait Provider: Send + Sync {
    /// The GTS backend type this provider builds, derived from
    /// `gts.cf.core.events.backend.v1~`.
    fn backend_type(&self) -> &GtsTypeId;

    /// Builds one registry entry (feature 0005 §2.1) from the settings beside
    /// its `type` and what the process uses it for, both in `context`.
    ///
    /// Validates the settings; nothing runs and nothing connects until
    /// [`Backend::start`]. An error names the setting and the rule it breaks,
    /// never the setting's value.
    async fn build(&self, context: &BuildContext<'_>) -> Result<Arc<dyn Backend>, BackendError>;
}
