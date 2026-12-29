use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::metrics::Tally;
use super::prioritizer::SharedPrioritizer;
use super::types::OutboxMessageId;

/// The result of enqueuing one or more messages: the ids that were written and
/// the partitions they landed in, carried together with the means to wake the
/// sequencers once the rows that were written are durable.
///
/// Enqueue does **not** mark the partitions dirty - that would be a race: a
/// sequencer can claim the partition, find nothing committed, and clear the
/// dirty flag before the commit lands, leaving the rows for the cold
/// reconciler. A wake is one of two things:
///
/// - **live** - the enqueue ran outside a toolkit transaction (on a
///   connection, a legacy `SecureTx`, or a transaction the toolkit does not
///   collect for). The rows are already durable, and the caller fires the wake
///   by hand with [`fire`](Self::fire) once its unit of work is done;
///   [`discard`](Self::discard) drops it unfired.
/// - **deferred** - the enqueue ran on a toolkit transaction, which collects
///   the wake and fires it after its own commit. The handle still reports
///   `ids`/`partitions`, but its `fire()` is a no-op and its `Drop` logs
///   nothing; `discard()` cancels that wake's fire at commit. Dropping a
///   deferred handle unfired is safe: the commit hook has the wake. The
///   collector is task-local: an enqueue on the transaction from a
///   `tokio::spawn`ed task stays live (a spawned task does not see the
///   collector; `join!`/`select!` on the same task do), and the caller fires
///   that wake by hand after the commit as before.
///
/// Several enqueues performed in one unit of work combine with `+` (or `+=`)
/// into a single handle, so the live parts are fired once; each deferred part
/// still fires at its own transaction's commit:
///
/// ```ignore
/// let mut wake = Wake::empty();
/// wake += outbox.enqueue(tx, first).await?;
/// wake += outbox.enqueue(tx, second).await?;
/// // ... commit tx ... (the deferred parts fire here)
/// wake.fire(); // no-op for a transaction's enqueues; fires conn enqueues
/// ```
#[must_use = "a Wake wakes no sequencer until its live part is fired or its transaction commits"]
pub struct Wake {
    ids: Vec<OutboxMessageId>,
    /// Every part's partitions, for reporting.
    partitions: Vec<i64>,
    /// `None` before the pipeline has started (no prioritizer installed), for
    /// an empty wake, or for a deferred part - the live part of a deferred
    /// enqueue is held by its transaction's commit collector; `fire` is then a
    /// no-op.
    prioritizer: Option<Arc<SharedPrioritizer>>,
    /// The live part's own partitions: the only ones [`fire`](Self::fire)
    /// marks dirty. A deferred part's partitions stay out of here - firing
    /// them by hand would wake a sequencer for rows its transaction has not
    /// committed yet.
    live_partitions: Vec<i64>,
    /// The cancel flags of this handle's deferred parts: one per enqueue this
    /// handle carries whose wake a toolkit transaction fires at its commit.
    /// `discard` sets them so the commit collector skips those wakes.
    deferred: Vec<Arc<AtomicBool>>,
    /// Which queue each run of the live part's `ids` was enqueued to, for the
    /// metrics: `fire` counts them as committed, whether or not the pipeline
    /// has started. A deferred part's tally is its commit collector's, so no
    /// message is counted by both. Zero-sized without the `otel` feature.
    tally: Tally,
}

impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wake")
            .field("ids", &self.ids)
            .field("partitions", &self.partitions)
            .field("live", &self.live_partitions)
            .field("started", &self.prioritizer.is_some())
            .field("deferred", &self.deferred.len())
            .field("counted_runs", &self.tally.runs())
            .finish()
    }
}

impl Wake {
    /// A wake that carries no work; [`fire`](Self::fire) is a no-op.
    ///
    /// This is the accumulation seed, the value a zero-enqueue path returns, and
    /// the only public constructor available to out-of-crate implementors of a
    /// trait that returns `Wake` (the real constructor is crate-private).
    /// It is deliberately not a `Default`: an empty wake is a meaningful
    /// construction, not a trivial zero value.
    pub fn empty() -> Self {
        Self {
            ids: Vec::new(),
            partitions: Vec::new(),
            prioritizer: None,
            live_partitions: Vec::new(),
            deferred: Vec::new(),
            tally: Tally::none(),
        }
    }

    /// Build a wake for a freshly enqueued set of messages.
    pub(crate) fn new(
        ids: Vec<OutboxMessageId>,
        partitions: Vec<i64>,
        prioritizer: Option<Arc<SharedPrioritizer>>,
    ) -> Self {
        Self {
            ids,
            live_partitions: partitions.clone(),
            partitions,
            prioritizer,
            deferred: Vec::new(),
            tally: Tally::none(),
        }
    }

    /// Attribute the carried messages to the queues `tally` names, whose
    /// metrics count them when the wake fires or, for a deferred wake, when its
    /// transaction commits.
    pub(crate) fn counted(mut self, tally: Tally) -> Self {
        self.tally = tally;
        self
    }

    /// Split a live wake for deferral: the live part becomes a [`DeferredEntry`]
    /// the transaction's commit collector fires after the commit, and the
    /// returned handle keeps the reporting fields and the `cancelled` flag that
    /// cancels that entry.
    pub(crate) fn into_deferred(mut self, cancelled: Arc<AtomicBool>) -> (DeferredEntry, Self) {
        // Drain in place rather than move fields out: Wake implements Drop, so
        // a partial move is disallowed.
        let tally = std::mem::take(&mut self.tally);
        let entry = DeferredEntry {
            // The handle keeps the ids for reporting; the collector needs its
            // own only when there is something to count (never without `otel`).
            counted_ids: if tally.runs() == 0 {
                Vec::new()
            } else {
                self.ids.clone()
            },
            tally,
            prioritizer: self.prioritizer.take(),
            partitions: self.partitions.clone(),
            cancelled: Arc::clone(&cancelled),
        };
        let handle = Self {
            ids: std::mem::take(&mut self.ids),
            partitions: std::mem::take(&mut self.partitions),
            prioritizer: None,
            live_partitions: Vec::new(),
            deferred: vec![cancelled],
            tally: Tally::none(),
        };
        (entry, handle)
    }

    /// The ids of the enqueued messages, in enqueue order.
    #[must_use]
    pub fn ids(&self) -> &[OutboxMessageId] {
        &self.ids
    }

    /// The partitions the enqueued messages landed in.
    #[must_use]
    pub fn partitions(&self) -> &[i64] {
        &self.partitions
    }

    /// Mark the live part's partitions dirty, then wake the sequencers.
    ///
    /// Only a live part has anything to fire here: call this after the unit of
    /// work that produced it is durable - for a connection enqueue, right away;
    /// for a legacy `SecureTx`, after that transaction commits. The deferred
    /// parts of a toolkit transaction's enqueues are not fired here; the
    /// transaction fires them after its own commit. Wakes nothing when the
    /// pipeline has not started or nothing live was carried.
    ///
    /// Firing is also what the metrics (feature `otel`) take as the live part's
    /// commit: its messages are counted as enqueued, and their lags are
    /// measured from this instant. Fire right after the commit: a sequencer
    /// that takes the rows first (woken by another wake, or by the reconciler)
    /// finds no stamp, so the message gets no sequencing lag, and its delivery
    /// lag starts at the row's timestamp. On rollback,
    /// [`discard`](Self::discard) instead: firing would count messages that do
    /// not exist and keep commit stamps for them.
    pub fn fire(mut self) {
        std::mem::take(&mut self.tally).fire(&self.ids);
        let Some(prioritizer) = self.prioritizer.take() else {
            return;
        };
        for partition_id in std::mem::take(&mut self.live_partitions) {
            prioritizer.push_dirty(partition_id);
        }
        prioritizer.wake_sequencers();
    }

    /// Deliberately drop without firing - the rollback path, where the rows
    /// were never committed and must not wake a sequencer. Marks the wake
    /// handled so [`Drop`] stays silent, and cancels this handle's deferred
    /// parts so the transaction that collected them skips their fire at commit.
    ///
    /// The metrics (feature `otel`) do not count a discarded live part. A
    /// discarded deferred part wakes nothing, but if its transaction commits
    /// all the same its messages are durable, so they are counted and stamped
    /// then; if the transaction rolls back they are not.
    pub fn discard(mut self) {
        for flag in self.deferred.drain(..) {
            flag.store(true, Ordering::Release);
        }
        self.prioritizer = None;
        self.live_partitions.clear();
        self.partitions.clear();
        self.tally = Tally::none();
    }
}

impl Drop for Wake {
    /// A wake that carried live work but was neither fired nor discarded means
    /// rows were written and no sequencer woken, so delivery waits for the cold
    /// reconciler. `fire` and `discard` clear the wake, so this fires only on
    /// a genuine leak. A deferred part never warns: its commit collector holds
    /// the live part.
    fn drop(&mut self) {
        if self.prioritizer.is_some() && !self.live_partitions.is_empty() {
            tracing::warn!(
                messages = self.ids.len(),
                partitions = ?self.live_partitions,
                "Wake dropped unhandled: any committed rows wait for the cold \
                 reconciler. fire() after commit, discard() on rollback."
            );
        }
    }
}

impl std::ops::AddAssign for Wake {
    fn add_assign(&mut self, mut rhs: Self) {
        // Drain rhs in place rather than move its fields out: Wake now
        // implements Drop, so a partial move is disallowed. Emptied, rhs drops
        // as a no-op.
        self.tally
            .append(std::mem::take(&mut rhs.tally), self.ids.len());
        self.ids.append(&mut rhs.ids);
        self.partitions.append(&mut rhs.partitions);
        self.live_partitions.append(&mut rhs.live_partitions);
        // Keep partitions distinct, exactly as enqueue_batch does: several
        // enqueues into one partition within a unit of work must mark it dirty
        // once, not once per message. ids are left as-is - every message is a
        // distinct row.
        self.partitions.sort_unstable();
        self.partitions.dedup();
        self.live_partitions.sort_unstable();
        self.live_partitions.dedup();
        // Deferred parts ride along: each keeps its own cancel flag and fires at
        // its own transaction's commit, so they neither merge nor hit the
        // different-outbox assert below - that assert guards the live part only.
        self.deferred.append(&mut rhs.deferred);
        if let Some(rhs_prioritizer) = rhs.prioritizer.take() {
            match &self.prioritizer {
                // A wake carries exactly one prioritizer, and fire wakes only
                // that one. Merging handles from two different outboxes would
                // silently drop rhs's prioritizer and leave its partitions for
                // the cold reconciler, so this is a hard error in release too,
                // not a debug-only guard.
                Some(lhs) => assert!(
                    Arc::ptr_eq(lhs, &rhs_prioritizer),
                    "combining Wakes from different outboxes"
                ),
                None => self.prioritizer = Some(rhs_prioritizer),
            }
        }
    }
}

impl std::ops::Add for Wake {
    type Output = Self;

    fn add(mut self, rhs: Self) -> Self {
        self += rhs;
        self
    }
}

/// The live part of one deferred enqueue, held by its transaction's commit
/// collector until the commit decides whether it fires.
pub struct DeferredEntry {
    /// The outbox pipeline the enqueue ran against; `None` before it started,
    /// in which case the entry has nothing to wake.
    prioritizer: Option<Arc<SharedPrioritizer>>,
    /// The distinct partitions to mark dirty.
    partitions: Vec<i64>,
    /// Set by the handle's `discard()` to cancel this entry's fire at commit.
    /// It cancels the wake alone: the commit makes the rows durable either way,
    /// so the metrics count them either way.
    cancelled: Arc<AtomicBool>,
    /// Which queue each run of `counted_ids` was enqueued to, for the metrics.
    tally: Tally,
    /// The enqueued ids, for `tally`; empty when it counts nothing.
    counted_ids: Vec<OutboxMessageId>,
}

/// The wakes one transaction attempt collected from its enqueues. The
/// transaction fires them after a successful commit and discards them on every
/// other exit; entries from different outboxes keep their own prioritizer, so
/// one transaction may enqueue into several outboxes.
#[derive(Default)]
pub struct OnCommit {
    /// Which transaction these entries belong to: the address of its
    /// `DatabaseTransaction`. Only enqueues on that exact transaction defer
    /// here; any other runner's wake stays live.
    tx_addr: usize,
    entries: Vec<DeferredEntry>,
}

impl OnCommit {
    /// A collector for the transaction at `tx_addr`.
    pub(crate) fn new(tx_addr: usize) -> Self {
        Self {
            tx_addr,
            entries: Vec::new(),
        }
    }

    /// Take `wake` into the collector when it was enqueued on this collector's
    /// transaction, replacing it with the caller's deferred handle; a wake from
    /// any other transaction (an outer `DbTx` inside this closure, a legacy
    /// `SecureTx`) is left unchanged and stays live.
    pub(crate) fn defer(&mut self, tx_addr: usize, wake: &mut Wake) {
        if tx_addr != self.tx_addr {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        // Drain `wake` in place rather than move its fields out of the caller's
        // slot: the live part becomes the entry, and the handle keeps the
        // reporting fields and the cancel flag.
        let drained = std::mem::replace(wake, Wake::empty());
        let (entry, handle) = drained.into_deferred(cancelled);
        self.entries.push(entry);
        *wake = handle;
    }

    /// Take ownership of an entry, for tests.
    #[cfg(test)]
    pub(crate) fn push(&mut self, entry: DeferredEntry) {
        self.entries.push(entry);
    }

    /// The transaction committed: count every entry's messages as enqueued and
    /// stamp their commit time, then fire every entry that was not discarded:
    /// mark its partitions dirty against the now-committed rows and wake its
    /// sequencers.
    ///
    /// All the stamps come before the first wake: a sequencer woken for one
    /// entry takes every committed row of the partition, the later entries'
    /// too, and would find those without a stamp.
    pub(crate) fn fire(mut self) {
        for entry in &mut self.entries {
            std::mem::take(&mut entry.tally).fire(&entry.counted_ids);
        }
        for entry in self.entries {
            if entry.cancelled.load(Ordering::Acquire) {
                continue;
            }
            if let Some(prioritizer) = entry.prioritizer {
                for partition_id in entry.partitions {
                    prioritizer.push_dirty(partition_id);
                }
                prioritizer.wake_sequencers();
            }
        }
    }

    /// Cancel every entry: the commit did not succeed, so the rows' fate is
    /// the engine's and none may wake a sequencer - the cold reconciler
    /// delivers whatever the engine kept. Their messages are neither counted
    /// nor stamped.
    pub(crate) fn discard(mut self) {
        for entry in self.entries.drain(..) {
            entry.cancelled.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    fn handle(ids: &[i64], partitions: &[i64], p: Option<Arc<SharedPrioritizer>>) -> Wake {
        Wake::new(
            ids.iter().copied().map(OutboxMessageId).collect(),
            partitions.to_vec(),
            p,
        )
    }

    #[tokio::test]
    async fn fire_marks_partitions_dirty_and_wakes() {
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let notifier = prioritizer.notifier();

        handle(&[1], &[7], Some(Arc::clone(&prioritizer))).fire();

        // The wake left a permit, so notified() resolves immediately.
        tokio::time::timeout(std::time::Duration::from_millis(50), notifier.notified())
            .await
            .expect("fire should wake the sequencers");
        // The partition is now claimable.
        assert_eq!(
            prioritizer.take().expect("dirty partition").partition_id(),
            7
        );
    }

    #[tokio::test]
    async fn fire_with_nothing_to_wake_is_a_noop() {
        // An empty wake that still carries a live prioritizer must wake
        // nothing - it has no partitions to dirty.
        let prioritizer = Arc::new(SharedPrioritizer::new());
        Wake::new(Vec::new(), Vec::new(), Some(Arc::clone(&prioritizer))).fire();
        assert!(
            prioritizer.take().is_none(),
            "firing an empty wake must not mark any partition dirty"
        );

        // And a wake with no prioritizer (before start / the empty seed) must
        // not panic.
        handle(&[1], &[7], None).fire();
        Wake::empty().fire();
    }

    #[tokio::test]
    async fn add_merges_and_one_fire_marks_every_partition_dirty() {
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let combined = Wake::empty() + handle(&[1], &[10], Some(Arc::clone(&prioritizer)));
        let combined = combined + handle(&[2, 3], &[20], Some(Arc::clone(&prioritizer)));

        assert_eq!(
            combined.ids(),
            &[OutboxMessageId(1), OutboxMessageId(2), OutboxMessageId(3)]
        );
        assert_eq!(combined.partitions(), &[10, 20]);

        // The accumulate-then-fire path finalization relies on: one fire of the
        // merged wake must mark every carried partition dirty. (This also
        // proves the empty seed adopted the prioritizer - otherwise fire would
        // be a no-op and nothing would be dirtied.)
        combined.fire();
        let mut dirtied = Vec::new();
        while let Some(guard) = prioritizer.take() {
            dirtied.push(guard.partition_id());
            guard.processed();
        }
        dirtied.sort_unstable();
        assert_eq!(dirtied, [10, 20]);
    }

    #[test]
    fn a_deferred_handle_fires_nothing_and_drops_without_a_warning() {
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let (entry, handle) = handle(&[1], &[7], Some(Arc::clone(&prioritizer)))
            .into_deferred(Arc::new(AtomicBool::new(false)));

        // The live part moved into the collector entry; the handle keeps only the
        // reporting fields and the cancel flag, so it holds no prioritizer - the
        // same inert shape an empty wake takes, which is the shape Drop's warning
        // checks for (dropping it is silent).
        assert!(Arc::ptr_eq(
            entry.prioritizer.as_ref().expect("live part"),
            &prioritizer
        ));
        assert_eq!(entry.partitions, vec![7]);
        assert!(
            handle.prioritizer.is_none(),
            "the handle holds no live part"
        );
        assert_eq!(handle.ids(), &[OutboxMessageId(1)]);
        assert_eq!(handle.partitions(), &[7]);

        handle.fire();
        assert!(
            prioritizer.take().is_none(),
            "a deferred handle's fire() is a no-op"
        );
    }

    #[test]
    fn merging_deferred_handles_keeps_every_cancel_flag() {
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let (entry_a, handle_a) = handle(&[1], &[7], Some(Arc::clone(&prioritizer)))
            .into_deferred(Arc::new(AtomicBool::new(false)));
        let (entry_b, handle_b) = handle(&[2], &[8], Some(Arc::clone(&prioritizer)))
            .into_deferred(Arc::new(AtomicBool::new(false)));

        let mut merged = Wake::empty();
        merged += handle_a;
        merged += handle_b;

        // The collector still holds each enqueue's own live part, not one merged
        // wake: the parts may come from different outboxes.
        assert_eq!(entry_a.partitions, vec![7]);
        assert_eq!(entry_b.partitions, vec![8]);

        merged.discard();
        assert!(
            entry_a.cancelled.load(AtomicOrdering::Acquire)
                && entry_b.cancelled.load(AtomicOrdering::Acquire),
            "discard cancels every merged deferred part"
        );

        let mut collector = OnCommit::default();
        collector.push(entry_a);
        collector.push(entry_b);
        collector.fire();
        assert!(
            prioritizer.take().is_none(),
            "discarded deferred parts fire nothing at commit"
        );
    }

    #[test]
    fn a_merge_fires_the_live_part_on_fire_and_cancels_the_deferred_part_on_discard() {
        // Both merge orders, and both settle paths - fire() and discard() each
        // consume the handle, so one merged handle proves fire and one proves
        // discard.
        for defer_first in [false, true] {
            let prioritizer = Arc::new(SharedPrioritizer::new());
            let (fired_entry, fired_deferred) = handle(&[1], &[7], Some(Arc::clone(&prioritizer)))
                .into_deferred(Arc::new(AtomicBool::new(false)));
            let fired_live = handle(&[2], &[8], Some(Arc::clone(&prioritizer)));

            let mut merged = Wake::empty();
            if defer_first {
                merged += fired_deferred;
                merged += fired_live;
            } else {
                merged += fired_live;
                merged += fired_deferred;
            }

            merged.fire();
            let guard = prioritizer
                .take()
                .expect("the merged handle fires its live part");
            assert_eq!(guard.partition_id(), 8);
            guard.processed();
            assert!(
                prioritizer.take().is_none(),
                "the deferred part is not fired by the handle"
            );
            assert!(
                !fired_entry.cancelled.load(AtomicOrdering::Acquire),
                "fire() leaves the deferred part to the commit"
            );

            let (discarded_entry, discarded_deferred) =
                handle(&[1], &[7], Some(Arc::clone(&prioritizer)))
                    .into_deferred(Arc::new(AtomicBool::new(false)));
            let discarded_live = handle(&[2], &[8], Some(Arc::clone(&prioritizer)));
            let mut merged = Wake::empty();
            if defer_first {
                merged += discarded_deferred;
                merged += discarded_live;
            } else {
                merged += discarded_live;
                merged += discarded_deferred;
            }

            merged.discard();
            assert!(
                discarded_entry.cancelled.load(AtomicOrdering::Acquire),
                "discard() cancels the deferred part"
            );
            assert!(
                prioritizer.take().is_none(),
                "discard() drops the live part unfired"
            );
        }
    }

    #[test]
    fn wake_is_send_and_sync() {
        const fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Wake>();
    }

    #[test]
    fn add_keeps_partitions_distinct() {
        let prioritizer = Arc::new(SharedPrioritizer::new());
        // Two enqueues into the same partition within one unit of work.
        let combined = handle(&[1], &[10], Some(Arc::clone(&prioritizer)))
            + handle(&[2], &[10], Some(prioritizer));

        assert_eq!(
            combined.ids(),
            &[OutboxMessageId(1), OutboxMessageId(2)],
            "every message is a distinct row"
        );
        assert_eq!(
            combined.partitions(),
            &[10],
            "the partition is carried once"
        );
        combined.discard();
    }
}
