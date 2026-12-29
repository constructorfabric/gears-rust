//! In-memory pull-based task queue.
//!
//! Ported from the reference implementation's `scheduler/src/queue.rs`. A sync
//! session is orchestrated entirely in memory: tasks live only for the
//! duration of one run and are never persisted (DESIGN §4 "tasks are NOT
//! persisted"). Re-running a sync rebuilds the work set from scratch, relying
//! on the HTTP cache and the durable change-detection state to skip unchanged
//! work.
//!
//! Workers pull work via [`TaskQueue::claim_next_task_in`]; there are no
//! leases, heartbeats, or crash recovery, which is what PRD
//! `cpt-cf-github-mirror-fr-session-resume` asks for: recovery granularity is
//! the repository phase, not the task. A process that dies mid-phase loses its
//! queue, and the next run re-derives the work from the sweep watermark, the
//! stored `ETag`s and the fingerprint gate rather than from a persisted task
//! row. Operations are O(1) or O(log n): enqueue de-duplicates through a key
//! index, pending tasks are held in a per-`(session, phase, lane)` ordered
//! index so a claim never scans the work set, and each phase's enqueued total
//! is counted as tasks arrive rather than recounted on demand.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use strum::IntoEnumIterator as _;
use tokio::sync::Notify;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::task::{ExtractionTask, Lane, NewTask, RunIdentity, TaskKind, TaskPhase, TaskStatus};

/// Idempotency key: a task is unique per `(session, kind, entity_id)`. The
/// session already belongs to exactly one tenant, so tenancy
/// is carried by the key without a separate column.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DedupKey {
    run: RunIdentity,
    kind: TaskKind,
    entity_id: Option<String>,
    attempt: u32,
}

impl DedupKey {
    fn of(task: &NewTask) -> Self {
        Self {
            run: task.run,
            kind: task.kind,
            entity_id: task.entity_id.clone(),
            attempt: task.attempt,
        }
    }
}

/// Ordering key within one `(session, phase)` pending bucket.
///
/// Claim order is `priority DESC, created_at ASC`; `neg_priority` makes a
/// higher priority sort first under `BTreeMap`'s ascending order, and `id` is
/// a uniqueness tie-breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OrderKey {
    neg_priority: i64,
    created_at: DateTime<Utc>,
    id: Uuid,
}

impl OrderKey {
    fn of(task: &ExtractionTask) -> Self {
        Self {
            neg_priority: -i64::from(task.priority.0),
            created_at: task.created_at,
            id: task.id,
        }
    }
}

type BucketKey = (Uuid, TaskPhase);

/// A pending bucket holds one lane of one phase, so claiming from a lane is a
/// lookup rather than a walk of everything the phase has pending.
type LaneKey = (Uuid, TaskPhase, Lane);

#[derive(Debug, Default)]
struct Inner {
    by_id: HashMap<Uuid, ExtractionTask>,
    dedup: HashMap<DedupKey, Uuid>,
    pending: HashMap<LaneKey, BTreeMap<OrderKey, Uuid>>,
    running: HashMap<BucketKey, u64>,
    /// Tasks ever enqueued per phase. Only ever grows: it is the denominator
    /// the progress estimate divides by.
    enqueued: HashMap<BucketKey, u64>,
    failed: HashMap<Uuid, u64>,
}

#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskCounts {
    pub pending: u64,
    pub running: u64,
    pub done: u64,
    pub failed: u64,
}

impl Inner {
    fn lane_key(task: &ExtractionTask) -> LaneKey {
        (task.run.session_id, task.kind.phase(), Lane::of(task.kind))
    }

    fn drop_pending(&mut self, key: LaneKey, order: &OrderKey) {
        if let Some(bucket) = self.pending.get_mut(&key) {
            bucket.remove(order);
            if bucket.is_empty() {
                self.pending.remove(&key);
            }
        }
    }

    fn pending_in(&self, session_id: Uuid, phase: TaskPhase) -> u64 {
        Lane::ALL
            .into_iter()
            .filter_map(|lane| self.pending.get(&(session_id, phase, lane)))
            .map(|bucket| u64::try_from(bucket.len()).unwrap_or(u64::MAX))
            .sum()
    }
}

/// In-memory pull-based task queue. Cheaply cloneable: the indexed state is
/// shared behind an `Arc<Mutex<_>>`.
#[domain_model]
#[derive(Debug, Clone, Default)]
pub struct TaskQueue {
    inner: Arc<Mutex<Inner>>,
    seeded: Arc<Notify>,
}

impl TaskQueue {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Idempotently insert a new task: a second enqueue of the same
    /// `(session, kind, entity_id)` is a no-op.
    pub fn enqueue_task(&self, task: &NewTask) {
        let mut inner = self.lock();
        let key = DedupKey::of(task);
        if inner.dedup.contains_key(&key) {
            return;
        }
        let row = ExtractionTask {
            id: Uuid::new_v4(),
            run: task.run,
            kind: task.kind,
            entity_id: task.entity_id.clone(),
            priority: task.priority,
            attempt: task.attempt,
            retries: 0,
            status: TaskStatus::Pending,
            created_at: Utc::now(),
        };
        inner
            .pending
            .entry(Inner::lane_key(&row))
            .or_default()
            .insert(OrderKey::of(&row), row.id);
        *inner
            .enqueued
            .entry((row.run.session_id, row.kind.phase()))
            .or_insert(0) += 1;
        inner.dedup.insert(key, row.id);
        inner.by_id.insert(row.id, row);
        drop(inner);
        self.seeded.notify_one();
    }

    /// Wait until a task is queued, so a runner with nothing to claim wakes
    /// as soon as an Indexing task seeds new work.
    // cancel-safe: `RepoPhaseRunner::drain` drops this future when a task finishes first. A
    // wake-up is not lost: `notify_one` keeps its permit for the next call when nobody waits.
    // One kept permit is enough because a queue has one runner, which claims until it is empty.
    pub async fn task_seeded(&self) {
        self.seeded.notified().await;
    }

    /// Claim the highest-priority pending task whose phase is one of `phases`,
    /// moving it to `Running`.
    ///
    /// Phases are tried in ascending weight order, so an earlier phase is
    /// always preferred; within a phase, `priority DESC, created_at ASC`.
    /// Returns `None` when no task in any of the given phases is claimable.
    #[must_use]
    pub fn claim_next_task_in(
        &self,
        session_id: Uuid,
        phases: &[TaskPhase],
    ) -> Option<ExtractionTask> {
        self.claim(session_id, phases, None)
    }

    /// Claim only from `lane`, so one family cannot starve another.
    #[must_use]
    pub fn claim_next_task_in_lane(
        &self,
        session_id: Uuid,
        phases: &[TaskPhase],
        lane: Lane,
    ) -> Option<ExtractionTask> {
        self.claim(session_id, phases, Some(lane))
    }

    fn claim(
        &self,
        session_id: Uuid,
        phases: &[TaskPhase],
        lane: Option<Lane>,
    ) -> Option<ExtractionTask> {
        let mut inner = self.lock();

        let (lane_key, order, id) = TaskPhase::iter()
            .filter(|phase| phases.contains(phase))
            .find_map(|phase| {
                Lane::ALL
                    .into_iter()
                    .filter(|candidate| lane.is_none_or(|wanted| wanted == *candidate))
                    .filter_map(|candidate| {
                        let key: LaneKey = (session_id, phase, candidate);
                        let (order, id) = inner.pending.get(&key)?.iter().next()?;
                        Some((key, *order, *id))
                    })
                    .min_by_key(|(_, order, _)| *order)
            })?;

        let bucket_key: BucketKey = (session_id, lane_key.1);
        inner.drop_pending(lane_key, &order);
        let running_count: &mut u64 = inner.running.entry(bucket_key).or_insert(0);
        *running_count += 1;

        let task = inner.by_id.get_mut(&id)?;
        task.status = TaskStatus::Running;
        Some(task.clone())
    }

    #[must_use]
    pub fn next_pending_entity_ids(
        &self,
        session_id: Uuid,
        kind: TaskKind,
        limit: usize,
    ) -> Vec<String> {
        let inner = self.lock();
        let Some(bucket) = inner
            .pending
            .get(&(session_id, kind.phase(), Lane::of(kind)))
        else {
            return Vec::new();
        };
        bucket
            .values()
            .filter_map(|id| inner.by_id.get(id))
            .filter(|task| task.kind == kind)
            .filter_map(|task| task.entity_id.clone())
            .take(limit)
            .collect()
    }

    pub fn complete_task(&self, task_id: Uuid) {
        self.finish_task(task_id, TaskStatus::Done);
    }

    /// The failure reason is logged at the call site.
    pub fn fail_task(&self, task_id: Uuid) {
        self.finish_task(task_id, TaskStatus::Failed);
    }

    fn finish_task(&self, task_id: Uuid, status: TaskStatus) {
        let mut inner = self.lock();
        let Some(task) = inner.by_id.get(&task_id).cloned() else {
            return;
        };
        let bucket_key: BucketKey = (task.run.session_id, task.kind.phase());
        match task.status {
            TaskStatus::Running => {
                if let Some(count) = inner.running.get_mut(&bucket_key) {
                    *count = count.saturating_sub(1);
                }
            }
            TaskStatus::Pending => {
                inner.drop_pending(Inner::lane_key(&task), &OrderKey::of(&task));
            }
            TaskStatus::Done | TaskStatus::Failed => {}
        }
        if status == TaskStatus::Failed
            && matches!(task.status, TaskStatus::Pending | TaskStatus::Running)
        {
            *inner.failed.entry(task.run.session_id).or_insert(0) += 1;
        }
        if let Some(stored) = inner.by_id.get_mut(&task_id) {
            stored.status = status;
        }
    }

    #[must_use]
    pub fn status_counts(&self, session_id: Uuid) -> TaskCounts {
        let inner = self.lock();
        let per_phase = |counts: &HashMap<BucketKey, u64>| -> u64 {
            TaskPhase::iter()
                .filter_map(|phase| counts.get(&(session_id, phase)))
                .sum()
        };
        let pending = TaskPhase::iter()
            .map(|phase| inner.pending_in(session_id, phase))
            .sum();
        let running = per_phase(&inner.running);
        let failed = inner.failed.get(&session_id).copied().unwrap_or(0);
        let done = per_phase(&inner.enqueued)
            .saturating_sub(pending)
            .saturating_sub(running)
            .saturating_sub(failed);
        TaskCounts {
            pending,
            running,
            done,
            failed,
        }
    }

    /// Pending tasks for `session_id` across all phases.
    #[must_use]
    pub fn pending_count(&self, session_id: Uuid) -> u64 {
        let inner = self.lock();
        TaskPhase::iter()
            .map(|phase| inner.pending_in(session_id, phase))
            .sum()
    }

    /// Tasks of `phase` still to be processed: pending plus running.
    #[must_use]
    pub fn remaining_count_for_phase(&self, session_id: Uuid, phase: TaskPhase) -> u64 {
        let inner = self.lock();
        let running = inner
            .running
            .get(&(session_id, phase))
            .copied()
            .unwrap_or(0);
        inner.pending_in(session_id, phase) + running
    }

    /// Every task of `phase` ever enqueued for `session_id`, whatever its state.
    #[must_use]
    pub fn count_for_phase(&self, session_id: Uuid, phase: TaskPhase) -> u64 {
        self.lock()
            .enqueued
            .get(&(session_id, phase))
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "a panic in these tests is the failure report"
)]
mod tests {
    use super::*;
    use crate::domain::sync::task::{Entity, RunIdentity, TaskPriority};

    fn all_phases() -> Vec<TaskPhase> {
        TaskPhase::iter().collect()
    }

    fn discovery_task(session: Uuid) -> NewTask {
        NewTask {
            run: RunIdentity {
                session_id: session,
                tenant_id: Uuid::nil(),
            },
            kind: TaskKind::Discover,
            entity_id: None,
            priority: TaskPriority::NORMAL,
            attempt: 0,
        }
    }

    fn refinement_task(session: Uuid, entity_id: &str, priority: TaskPriority) -> NewTask {
        NewTask {
            run: RunIdentity {
                session_id: session,
                tenant_id: Uuid::nil(),
            },
            kind: TaskKind::Refine(Entity::Issue),
            entity_id: Some(entity_id.to_owned()),
            priority,
            attempt: 0,
        }
    }

    fn lane_task(session: Uuid, tenant: Uuid, entity: Entity, entity_id: &str) -> NewTask {
        NewTask {
            run: RunIdentity {
                session_id: session,
                tenant_id: tenant,
            },
            kind: TaskKind::Refine(entity),
            entity_id: Some(entity_id.to_owned()),
            priority: TaskPriority::NORMAL,
            attempt: 0,
        }
    }

    #[test]
    fn the_same_task_for_two_tenants_is_kept_apart() {
        let session = Uuid::new_v4();
        let queue = TaskQueue::new();
        let one = lane_task(session, Uuid::new_v4(), Entity::Issue, "11");
        let other = lane_task(session, Uuid::new_v4(), Entity::Issue, "11");

        queue.enqueue_task(&one);
        queue.enqueue_task(&other);

        assert_eq!(
            queue.count_for_phase(session, TaskPhase::Refinement),
            2,
            "two tenants asking for the same issue must not collapse into one task"
        );
    }

    #[test]
    fn status_counts_follow_each_task_from_pending_to_done_or_failed() {
        let session = Uuid::new_v4();
        let queue = TaskQueue::new();
        for id in ["1", "2", "3", "4"] {
            queue.enqueue_task(&refinement_task(session, id, TaskPriority::NORMAL));
        }
        assert_eq!(
            queue.status_counts(session),
            TaskCounts {
                pending: 4,
                ..TaskCounts::default()
            }
        );

        let first = queue
            .claim_next_task_in(session, &all_phases())
            .expect("a pending task must be claimable");
        let second = queue
            .claim_next_task_in(session, &all_phases())
            .expect("a pending task must be claimable");
        assert_eq!(
            queue.status_counts(session),
            TaskCounts {
                pending: 2,
                running: 2,
                ..TaskCounts::default()
            }
        );

        queue.complete_task(first.id);
        queue.fail_task(second.id);
        assert_eq!(
            queue.status_counts(session),
            TaskCounts {
                pending: 2,
                running: 0,
                done: 1,
                failed: 1,
            }
        );
    }

    #[test]
    fn a_task_finished_twice_is_counted_once() {
        let session = Uuid::new_v4();
        let queue = TaskQueue::new();
        queue.enqueue_task(&discovery_task(session));
        let task = queue
            .claim_next_task_in(session, &all_phases())
            .expect("the discovery task must be claimable");

        queue.fail_task(task.id);
        queue.fail_task(task.id);

        assert_eq!(
            queue.status_counts(session),
            TaskCounts {
                failed: 1,
                ..TaskCounts::default()
            }
        );
    }

    #[test]
    fn status_counts_of_another_session_are_zero() {
        let queue = TaskQueue::new();
        queue.enqueue_task(&discovery_task(Uuid::new_v4()));

        assert_eq!(queue.status_counts(Uuid::new_v4()), TaskCounts::default());
    }

    #[test]
    fn the_same_task_for_one_tenant_is_enqueued_once() {
        let session = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let queue = TaskQueue::new();

        queue.enqueue_task(&lane_task(session, tenant, Entity::Issue, "11"));
        queue.enqueue_task(&lane_task(session, tenant, Entity::Issue, "11"));

        assert_eq!(queue.count_for_phase(session, TaskPhase::Refinement), 1);
    }

    #[test]
    fn a_lane_claim_only_takes_its_own_family() {
        let session = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let queue = TaskQueue::new();
        queue.enqueue_task(&lane_task(session, tenant, Entity::PullRequest, "13"));
        queue.enqueue_task(&lane_task(session, tenant, Entity::Issue, "11"));

        let claimed = queue
            .claim_next_task_in_lane(session, &[TaskPhase::Refinement], Lane::Issue)
            .expect("the issue lane has work");

        assert_eq!(claimed.kind, TaskKind::Refine(Entity::Issue));
    }

    #[test]
    fn an_empty_lane_claims_nothing() {
        let session = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let queue = TaskQueue::new();
        queue.enqueue_task(&lane_task(session, tenant, Entity::Issue, "11"));

        assert!(
            queue
                .claim_next_task_in_lane(session, &[TaskPhase::Refinement], Lane::PullRequest)
                .is_none()
        );
    }

    #[test]
    fn every_other_family_falls_into_the_generic_lane() {
        assert_eq!(
            Lane::of(TaskKind::Refine(Entity::PullRequest)),
            Lane::PullRequest
        );
        assert_eq!(Lane::of(TaskKind::Refine(Entity::Issue)), Lane::Issue);
        assert_eq!(Lane::of(TaskKind::Refine(Entity::Commit)), Lane::Generic);
        assert_eq!(
            Lane::of(TaskKind::Refine(Entity::WorkflowRun)),
            Lane::Generic
        );
    }
    #[test]
    fn enqueue_is_idempotent() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        queue.enqueue_task(&discovery_task(session));
        queue.enqueue_task(&discovery_task(session));
        assert_eq!(queue.pending_count(session), 1);
        assert_eq!(queue.count_for_phase(session, TaskPhase::Discovery), 1);
    }

    #[test]
    fn claim_moves_the_task_to_running() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        queue.enqueue_task(&discovery_task(session));

        let task = queue
            .claim_next_task_in(session, &all_phases())
            .expect("claim");
        assert_eq!(task.status, TaskStatus::Running);
        assert_eq!(queue.pending_count(session), 0);
        assert_eq!(
            queue.remaining_count_for_phase(session, TaskPhase::Discovery),
            1
        );

        queue.complete_task(task.id);
        assert_eq!(
            queue.remaining_count_for_phase(session, TaskPhase::Discovery),
            0
        );
    }

    #[test]
    fn claim_on_an_empty_queue_is_none() {
        let queue = TaskQueue::new();
        assert!(
            queue
                .claim_next_task_in(Uuid::new_v4(), &all_phases())
                .is_none()
        );
    }

    #[test]
    fn earlier_phases_are_claimed_first() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        queue.enqueue_task(&refinement_task(session, "42", TaskPriority::NORMAL));
        queue.enqueue_task(&discovery_task(session));

        let first = queue
            .claim_next_task_in(session, &all_phases())
            .expect("first claim");
        assert_eq!(first.kind, TaskKind::Discover);
    }

    #[test]
    fn the_phase_filter_hides_other_phases() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        queue.enqueue_task(&discovery_task(session));

        assert!(
            queue
                .claim_next_task_in(session, &[TaskPhase::Refinement])
                .is_none()
        );
        assert!(
            queue
                .claim_next_task_in(session, &[TaskPhase::Discovery])
                .is_some()
        );
    }

    #[test]
    fn higher_priority_is_claimed_first_within_a_phase() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        queue.enqueue_task(&refinement_task(
            session,
            "closed",
            TaskPriority::CLOSED_ISSUE,
        ));
        queue.enqueue_task(&refinement_task(session, "open", TaskPriority::OPEN_ISSUE));

        let first = queue
            .claim_next_task_in(session, &[TaskPhase::Refinement])
            .expect("claim");
        assert_eq!(first.entity_id.as_deref(), Some("open"));
    }

    #[test]
    fn a_high_priority_repair_is_claimed_before_normal_work() {
        let queue = TaskQueue::new();
        let session = Uuid::new_v4();
        let verify = |number: &str, priority, attempt| NewTask {
            run: RunIdentity {
                session_id: session,
                tenant_id: Uuid::nil(),
            },
            kind: TaskKind::Verify(Entity::PullRequest),
            entity_id: Some(number.to_owned()),
            priority,
            attempt,
        };
        queue.enqueue_task(&verify("12", TaskPriority::NORMAL, 0));
        queue.enqueue_task(&verify("13", TaskPriority::HIGH, 1));

        let first = queue
            .claim_next_task_in(session, &[TaskPhase::Verification])
            .expect("claim");
        assert_eq!(first.entity_id.as_deref(), Some("13"));
    }

    #[test]
    fn sessions_do_not_see_each_other() {
        let queue = TaskQueue::new();
        let mine = Uuid::new_v4();
        queue.enqueue_task(&discovery_task(mine));
        assert!(
            queue
                .claim_next_task_in(Uuid::new_v4(), &all_phases())
                .is_none()
        );
        assert_eq!(queue.count_for_phase(mine, TaskPhase::Discovery), 1);
    }
}
