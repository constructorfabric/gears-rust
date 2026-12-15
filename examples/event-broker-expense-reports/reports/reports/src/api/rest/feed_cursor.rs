//! Where each consumer of a browser feed starts, and starts again after the
//! broker refuses that start: its `FeedCursor`, the consumer's offset store.
//!
//! The store answers each assigned partition, the first that applies: after
//! the consumer's last commit on it (`Exact`); from the earliest event the
//! broker holds, once the broker refused where it started (`Earliest`); after
//! the sequence the page's cursor line names, on that line's partition
//! (`Exact`); else at the snapshot instant less 5 s (`At`).
//!
//! The broker refuses an `Exact` above a partition's head, or below its floor
//! (the last sequence retention removed: an event after the requested
//! position is gone); on a partition nothing was written to, it refuses any
//! `Exact` but 0, which names nothing read yet. The broker SDK does not report that
//! refusal: it logs it, leaves and joins again. So the store infers it from
//! the order of the SDK's events; a signal for it is asked for in #6087. A
//! partition answered `Exact` stays unconfirmed until a commit for it
//! arrives, and a stream's opening frame commits every assigned partition. A
//! `SubscriptionRejoining` while a partition is unconfirmed means no stream
//! opened after that SEEK: the store drops those partitions' commits and the
//! line's position on them, answers them `Earliest` until their next commit,
//! and the next `load_position` pushes a `cursor_reset` frame into the feed's
//! mailbox before it returns, so the page hears of the reset before any
//! replayed frame.
//!
//! The inference assumes one slot per consumer, the SDK's default
//! parallelism of 1, which the feed keeps: with more slots, one slot's
//! re-JOIN would take another slot's unconfirmed partitions as refused.
//!
//! A reset happens for a fresh broker, a cursor older than retention, a
//! forged cursor, or a false reset: a SEEK that failed for another reason, or
//! a stream that did not open after an accepted SEEK, also resets (an extra
//! replay, no loss). An auto-commit between a SEEK's answer and the next
//! `SubscriptionRejoining` confirms the partition, so a refusal is detected
//! one re-JOIN later. The line's position answers every re-JOIN until the
//! first commit (up to the SDK's 20 s auto-commit interval), each answer
//! unconfirmed again.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use event_broker_sdk::{
    CommitOffset, ConsumerError, ConsumerGroupId, ConsumerRuntimeEvent, ConsumerRuntimeListener,
    GtsInstanceId, OffsetManagerError, OffsetStore, Position, Sequence,
};
use sea_orm::sea_query::prelude::chrono::TimeDelta;
use sea_orm::sea_query::prelude::{DateTime, Utc};
use tokio::sync::mpsc;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::feed::{CursorLine, FeedFrame};

/// How far before the snapshot instant a feed starts. It bounds the clock
/// difference between the api pod, whose clock wrote the snapshot's `as_of`,
/// and the broker, whose clock stamps each event's `sequence_time`, which a
/// start instant is compared with.
const SINCE_MARGIN: TimeDelta = TimeDelta::seconds(5);

/// One of the two consumers of a browser feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedConsumer {
    /// The caller's own ready reports.
    MyReports,
    /// The completions of the caller's tenant.
    TenantActivity,
}

impl FeedConsumer {
    /// The consumer's name, as the feed's groups are described by it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MyReports => "my_reports",
            Self::TenantActivity => "tenant_activity",
        }
    }
}

/// The caller a feed reads as, as its log lines name her.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedCaller {
    /// The caller's tenant.
    pub tenant: Uuid,
    /// The caller.
    pub owner: Uuid,
}

impl From<&SecurityContext> for FeedCaller {
    fn from(ctx: &SecurityContext) -> Self {
        Self {
            tenant: ctx.subject_tenant_id(),
            owner: ctx.subject_id(),
        }
    }
}

/// Where one consumer of a feed starts before it committed anything: the
/// position the page's cursor line names for this consumer, and the snapshot
/// instant the page sent, less [`SINCE_MARGIN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedStart {
    consumer: FeedConsumer,
    at: DateTime<Utc>,
    /// The partition and the sequence the page's cursor line names for this
    /// consumer, if it names one. Kept apart from the store's commits: the
    /// broker has not confirmed it.
    seed: Option<(u32, Sequence)>,
}

impl FeedStart {
    /// The start of `consumer` for a feed whose snapshot was read at `since`
    /// and that resumes from `line` ([`CursorLine::empty`] for a first open).
    /// An instant within [`SINCE_MARGIN`] of the earliest one chrono holds
    /// starts at that earliest one; an RFC 3339 `since` is never that early.
    #[must_use]
    pub fn new(consumer: FeedConsumer, since: DateTime<Utc>, line: &CursorLine) -> Self {
        Self {
            consumer,
            at: since
                .checked_sub_signed(SINCE_MARGIN)
                .unwrap_or(DateTime::<Utc>::MIN_UTC),
            seed: line.position_of(consumer),
        }
    }

    /// The consumer this start is for.
    #[must_use]
    pub const fn consumer(&self) -> FeedConsumer {
        self.consumer
    }
}

/// What one feed consumer's store knows: where each partition starts and
/// which of those starts the broker has not confirmed yet.
#[derive(Debug)]
struct CursorState {
    /// The line's position for this consumer, until the broker refuses it.
    seed: Option<(u32, Sequence)>,
    /// The snapshot instant, already less [`SINCE_MARGIN`].
    since: DateTime<Utc>,
    /// The last offset committed per partition. The store holds one
    /// consumer's commits of one topic in one group, the feed's own, so it
    /// keys them by partition only.
    committed: HashMap<u32, Sequence>,
    /// The partitions answered `Exact` with no commit since.
    unconfirmed: HashSet<u32>,
    /// The partitions whose start the broker refused, read from `Earliest`
    /// until their next commit.
    from_earliest: HashSet<u32>,
    /// Whether the page is owed a `cursor_reset` frame.
    reset_owed: bool,
}

impl CursorState {
    /// Where `partition` starts now, the first that applies: after its
    /// commit, from the earliest event, after the line's position, at the
    /// snapshot instant.
    fn position_of(&self, partition: u32) -> Position {
        if let Some(&committed) = self.committed.get(&partition) {
            return Position::Exact(committed);
        }
        if self.from_earliest.contains(&partition) {
            return Position::Earliest;
        }
        match self.seed {
            Some((seeded, sequence)) if seeded == partition => Position::Exact(sequence),
            _ => Position::At(self.since),
        }
    }

    /// Takes `offset` for `partition`, keeping the larger of it and an
    /// earlier commit: the SDK commits from its auto-commit timer and from
    /// the positions a stream's frames carry, two tasks, so the store keeps
    /// the larger offset, as the SDK's `InMemoryOffsetManager` does. A commit
    /// confirms the partition's start and ends a reset of it.
    fn commit(&mut self, partition: u32, offset: Sequence) {
        let entry = self.committed.entry(partition).or_insert(offset);
        *entry = (*entry).max(offset);
        self.unconfirmed.remove(&partition);
        self.from_earliest.remove(&partition);
    }

    /// Resets every unconfirmed partition to `Earliest` and returns them,
    /// sorted: their commits and the line's position on them are dropped,
    /// and a `cursor_reset` is owed. Empty, and nothing owed, when no
    /// partition is unconfirmed.
    fn refuse_unconfirmed(&mut self) -> Vec<u32> {
        let mut refused: Vec<u32> = self.unconfirmed.drain().collect();
        refused.sort_unstable();
        for partition in &refused {
            self.committed.remove(partition);
            self.from_earliest.insert(*partition);
        }
        if self
            .seed
            .is_some_and(|(seeded, _)| refused.contains(&seeded))
        {
            self.seed = None;
        }
        self.reset_owed |= !refused.is_empty();
        refused
    }
}

/// The offset store of one feed consumer, and the runtime listener that
/// tells it the broker refused its start: one value, cloned into both roles,
/// over one shared state.
#[derive(Debug, Clone)]
pub struct FeedCursor {
    consumer: FeedConsumer,
    caller: FeedCaller,
    /// The feed's mailbox, which a reset is announced through, in order with
    /// the frames.
    mailbox: mpsc::Sender<FeedFrame>,
    /// A std `Mutex`: no guard is held across an await.
    state: Arc<Mutex<CursorState>>,
}

impl FeedCursor {
    /// A store that has no commit yet and answers `start`; `caller` is named
    /// in its log line, and a reset is announced through `mailbox`.
    #[must_use]
    pub fn new(start: FeedStart, caller: FeedCaller, mailbox: mpsc::Sender<FeedFrame>) -> Self {
        Self {
            consumer: start.consumer,
            caller,
            mailbox,
            state: Arc::new(Mutex::new(CursorState {
                seed: start.seed,
                since: start.at,
                committed: HashMap::new(),
                unconfirmed: HashSet::new(),
                from_earliest: HashSet::new(),
                reset_owed: false,
            })),
        }
    }

    /// The state, also after a panic in another holder: every update leaves
    /// it whole.
    fn state(&self) -> MutexGuard<'_, CursorState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl OffsetStore for FeedCursor {
    /// Where `partition` starts ([`CursorState::position_of`]); an `Exact`
    /// answer is unconfirmed until its next commit. When a reset is owed,
    /// pushes `cursor_reset` into the mailbox first, waiting for a free slot
    /// as the handlers do; a closed mailbox means the feed is closing, and
    /// the answer is the same.
    async fn load_position(
        &self,
        _group: &ConsumerGroupId,
        _topic: &GtsInstanceId,
        partition: u32,
    ) -> Result<Position, OffsetManagerError> {
        let (position, reset_owed) = {
            let mut state = self.state();
            let position = state.position_of(partition);
            if matches!(position, Position::Exact(_)) {
                state.unconfirmed.insert(partition);
            }
            (position, std::mem::take(&mut state.reset_owed))
        };
        if reset_owed {
            self.mailbox
                .send(FeedFrame::CursorReset {
                    consumer: self.consumer,
                })
                .await
                .ok();
        }
        Ok(position)
    }
}

#[async_trait]
impl CommitOffset for FeedCursor {
    async fn commit(
        &self,
        _group: &ConsumerGroupId,
        _topic: &GtsInstanceId,
        partition: u32,
        offset: Sequence,
    ) -> Result<(), OffsetManagerError> {
        self.state().commit(partition, offset);
        Ok(())
    }
}

#[async_trait]
impl ConsumerRuntimeListener for FeedCursor {
    /// On `SubscriptionRejoining`, resets the partitions still unconfirmed:
    /// no stream opened after the SEEK that named them, so the broker
    /// refused it. Logs the reset with the caller, the consumer and the
    /// partitions, never the position. Every other event is ignored.
    async fn on_consumer_event(&self, event: &ConsumerRuntimeEvent) -> Result<(), ConsumerError> {
        let ConsumerRuntimeEvent::SubscriptionRejoining { .. } = event else {
            return Ok(());
        };
        let refused = self.state().refuse_unconfirmed();
        if !refused.is_empty() {
            tracing::info!(
                tenant = %self.caller.tenant,
                owner = %self.caller.owner,
                consumer = self.consumer.name(),
                partitions = ?refused,
                "feed cursor refused by the broker; reading from earliest"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "feed_cursor_tests.rs"]
mod feed_cursor_tests;
