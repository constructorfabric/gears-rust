//! The claim protocol on the gear's database.
//!
//! One attempt runs in one transaction and never locks a task row before a
//! counter row:
//!
//! 1. candidates are read in claim order, without locks, under the caller's
//!    scope, and a slot plan drops what cannot fit;
//! 2. counter rows are taken in their fixed order with guarded updates, so
//!    a limit is checked by the statement that takes the slot;
//! 3. task rows are taken in ascending identifier with an update guarded by
//!    `state = queued`: at most one claim wins a task;
//! 4. what was reserved for tasks that were lost is given back, on rows the
//!    transaction already holds.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, EntityTrait, FromQueryResult, Order, QueryFilter,
    QuerySelect,
};
use serde_json::json;
use task_engine_sdk::{Assignment, QueueOrder, TaskEventType, TaskState, Urgency};
use time::{Duration, OffsetDateTime};
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureUpdateExt, secure_insert};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::counters::{self, BacklogKey, Slot};
use super::entity::{queue_hold, task_state, worker_session};
use super::finalize::Leaving;
use super::task_store::SqlTaskStore;
use super::timers;
use super::waits;
use crate::config::TaskEngineConfig;
use crate::domain::authz::{TaskScopes, untenanted_scope};
use crate::domain::dispatch::{
    Candidate, ClaimRound, QueuePlan, RoundOutcome, SESSION_ACTIVE, SlotPlan, slot_keys,
};
use crate::domain::error::DepthDimension;
use crate::domain::events::{Actor, NewEvent};
use crate::domain::ids;
use crate::domain::repos::{ClaimStore, Ending, StoreError};
use crate::domain::slots;
use crate::domain::tasks::model::TaskRecord;
use crate::domain::timers::TimerKind;
use crate::infra::publisher::Events;

/// A candidate with the slots planned for it.
struct Pick {
    /// Position in claim order.
    order: usize,
    candidate: Candidate,
    slots: Vec<Slot>,
}

/// What one attempt knows while it picks candidates.
struct Planning<'a> {
    round: &'a ClaimRound,
    plan: SlotPlan,
    picks: Vec<Pick>,
    seen: HashSet<Uuid>,
    skipped_for_capacity: bool,
    rows_read: u32,
    /// Rows of `rows_read` that do not count against `claim_scan_rows_max`:
    /// rows of a tenant the pass then left out of its reads by name.
    rows_spared: u32,
    probes: u32,
    cursors: HashMap<Uuid, Uuid>,
    /// Candidates planned beyond what the claim wants, to take when another
    /// claim was first on a planned one.
    spare: usize,
}

/// Code of the error a task ends with when its stored payload cannot be
/// read.
pub const UNREADABLE_TASK: &str = "UNREADABLE_TASK";

/// The most critical tasks one attempt gets from the database after the
/// first read of each queue. The first read is as long as the claim wants.
/// More is read only by a claim that still lacks tasks it wants, from a
/// queue that left a task out because its tenant is at its limit.
///
/// This bounds the rows that come back, not the rows the database steps
/// over: a further read leaves out the tenants found full, and the
/// database walks past their critical tasks in the index to do so.
const CRITICAL_MORE_ROWS_MAX: u32 = 256;

/// The fewest rows of such a further read, so that a claim for one task
/// does not ask the database once per task it leaves out.
const CRITICAL_PAGE_MIN: u32 = 32;

/// The most tenants a read of one queue leaves out by name: the list is
/// sent with every further read of the queue.
///
/// A read of critical tasks that finds one more full tenant reads no
/// further in that queue: each tenant it meets costs a read of its counter,
/// and that pass has no other bound on the tenants it meets. A `fifo` pass
/// reads on, inside its row budget, and drops the tasks of further full
/// tenants after it read them.
const FULL_TENANTS_MAX: usize = 32;

/// Which limit kept a task from being planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Full {
    /// The queue: no task of it can be taken by this claim.
    Queue,
    /// The tenant of the task, in this queue.
    Tenant,
    /// Neither: the task was not planned for another reason.
    Neither,
}

/// Why the plan has no slot for a task of `tenant` in `queue`.
fn full_of(plan: &SlotPlan, queue: &QueuePlan, tenant: Uuid) -> Full {
    let mut full = Full::Neither;
    for key in slot_keys(queue, tenant) {
        if plan.has_room(key) {
            continue;
        }
        if key.tenant.is_none() {
            return Full::Queue;
        }
        full = Full::Tenant;
    }
    full
}

/// The critical tasks of one queue, as one attempt reads them.
struct CriticalStream<'a> {
    queue: &'a QueuePlan,
    /// Read and not looked at yet, oldest first.
    ahead: VecDeque<Candidate>,
    /// The last task read: the next read starts behind it.
    after: Option<(OffsetDateTime, Uuid)>,
    /// Tenants at their limit in this queue: their tasks are not read.
    full_tenants: Vec<Uuid>,
    /// Whether the queue may have more critical tasks to read.
    open: bool,
    /// Whether a task of the queue was left out because its tenant is at
    /// its limit: the reason to read on.
    left_out: bool,
}

impl<'a> CriticalStream<'a> {
    fn of(queue: &'a QueuePlan) -> Self {
        Self {
            queue,
            ahead: VecDeque::new(),
            after: None,
            full_tenants: Vec::new(),
            open: true,
            left_out: false,
        }
    }

    /// The place of the oldest task not looked at yet in the order of
    /// the claim: oldest first, whatever the queue.
    fn head(&self) -> Option<(OffsetDateTime, Uuid)> {
        self.ahead
            .front()
            .map(|head| (head.created_at, head.task_id))
    }

    /// How many rows the next read asks for, if one is due: the first is
    /// as long as the claim wants, a further one comes out of `more`.
    /// `lacking` says that the claim has fewer tasks than it wants.
    fn page(&self, want: u32, more: u32, lacking: bool) -> Option<u32> {
        if !self.open || !self.ahead.is_empty() {
            return None;
        }
        if self.after.is_none() {
            return Some(want);
        }
        // A claim that has what it wants, or a queue that left nothing
        // out, costs no read more than before: spare candidates come
        // only from what was read anyway.
        if !lacking || !self.left_out {
            return None;
        }
        let page = std::cmp::min(std::cmp::max(want, CRITICAL_PAGE_MIN), more);
        (page > 0).then_some(page)
    }

    /// The critical tasks not read yet, without those of full tenants.
    fn filter(&self) -> Condition {
        use task_state::Column;
        let mut filter = Condition::all().add(Column::UrgencyCode.eq(critical()));
        if let Some((created_at, task_id)) = self.after {
            // The first condition says nothing the second does not; it is
            // the one a database starts its index scan from.
            filter = filter.add(Column::CreatedAt.gte(created_at)).add(
                Condition::any().add(Column::CreatedAt.gt(created_at)).add(
                    Condition::all()
                        .add(Column::CreatedAt.eq(created_at))
                        .add(Column::TaskId.gt(task_id)),
                ),
            );
        }
        if !self.full_tenants.is_empty() {
            filter = filter.add(Column::OwnerTenantId.is_not_in(self.full_tenants.clone()));
        }
        filter
    }

    /// Takes in the rows of a read that asked for `page` of them.
    fn take_in(&mut self, rows: Vec<Candidate>, page: u32) {
        self.open = u32::try_from(rows.len()).unwrap_or(u32::MAX) >= page;
        if let Some(last) = rows.last() {
            self.after = Some((last.created_at, last.task_id));
        }
        self.ahead.extend(rows);
    }

    /// Notes why a task of `tenant` was not planned: a queue at its limit
    /// gives nothing more to this claim, and a tenant at its limit is left
    /// out of the next reads.
    fn note_full(&mut self, plan: &SlotPlan, tenant: Uuid) {
        match full_of(plan, self.queue, tenant) {
            Full::Queue => {
                self.open = false;
                self.ahead.clear();
            }
            Full::Tenant if !self.full_tenants.contains(&tenant) => {
                self.left_out = true;
                if self.full_tenants.len() < FULL_TENANTS_MAX {
                    self.full_tenants.push(tenant);
                } else {
                    // What is read already is still looked at.
                    self.open = false;
                }
            }
            Full::Tenant | Full::Neither => {}
        }
    }
}

/// The most spare candidates of one attempt.
///
/// Claims that arrive together read the same head of a queue, and only one
/// of them gets each task. With spares, the others take the next tasks in
/// the same transaction instead of running the whole attempt again. A spare
/// holds no concurrency slot, so only queues without limits have them: a
/// slot reserved for a spare would look like a full queue to other claims.
const SPARE_PICKS: usize = 8;

impl Planning<'_> {
    fn want(&self) -> usize {
        usize::try_from(self.round.want).unwrap_or(usize::MAX)
    }

    fn full(&self) -> bool {
        self.picks.len() >= self.want().saturating_add(self.spare)
    }

    /// The rows that count against `claim_scan_rows_max`.
    fn rows_counted(&self) -> u32 {
        self.rows_read.saturating_sub(self.rows_spared)
    }
}

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

fn critical() -> i16 {
    Urgency::Critical.code().map_or(0, i16::from)
}

/// The urgency of every task that is not critical.
///
/// The ordered reads name it with `=`, never with "not critical": the
/// dispatch indexes have the urgency before the columns of the order, so
/// only an equality lets the database read the rows in order and stop at
/// the limit. With `<>` it reads and sorts the whole backlog of the queue.
/// A new urgency needs its own pass, or a list here.
fn normal() -> i16 {
    Urgency::Normal.code().map_or(1, i16::from)
}

/// The depth counter shard a queued candidate is counted in.
fn queued_key(candidate: &Candidate) -> Option<BacklogKey> {
    BacklogKey::of(
        DepthDimension::QueueTenant,
        candidate.tenant_id,
        candidate.queue_id,
        candidate.backlog_shard?,
    )
}

/// The columns of a queued task a claim plans with. A candidate read never
/// loads the payloads of the row.
#[derive(Debug, FromQueryResult)]
struct CandidateRow {
    task_id: Uuid,
    owner_tenant_id: Uuid,
    queue_id: Uuid,
    priority: i32,
    created_at: OffsetDateTime,
    backlog_shard: Option<i16>,
    resume_pending: bool,
}

#[allow(clippy::needless_pass_by_value, reason = "used as a map function")]
fn candidate(row: CandidateRow) -> Candidate {
    Candidate {
        task_id: row.task_id,
        tenant_id: row.owner_tenant_id,
        queue_id: row.queue_id,
        priority: row.priority,
        created_at: row.created_at,
        backlog_shard: row.backlog_shard,
        resume_pending: row.resume_pending,
    }
}

/// The claim protocol and worker sessions over the gear's database.
#[derive(Debug, Clone)]
pub struct SqlClaimStore {
    tasks: SqlTaskStore,
}

impl SqlClaimStore {
    /// A store that follows the configuration.
    #[must_use]
    pub fn new(config: &TaskEngineConfig) -> Self {
        Self::with_events(config, Events::none())
    }

    /// A store that follows the configuration and sends its events to
    /// `events`.
    #[must_use]
    pub fn with_events(config: &TaskEngineConfig, events: Events) -> Self {
        Self {
            tasks: SqlTaskStore::with_events(config, events),
        }
    }

    /// What the tasks of a round that go on with an attempt waited for in
    /// it, and how each wait ended, by task. A task goes on with its attempt
    /// after a wait, and also after a worker gave it back: that worker did
    /// not finish what the wait was for. One read for all such tasks, and
    /// none when the round took only tasks that start an attempt.
    async fn resolved_waits<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        picks: impl Iterator<Item = &Pick>,
        won: &[(usize, TaskRecord)],
    ) -> Result<HashMap<Uuid, Vec<task_engine_sdk::WaitConditionInfo>>, StoreError> {
        let waited: HashSet<Uuid> = picks
            .filter(|pick| pick.candidate.resume_pending)
            .map(|pick| pick.candidate.task_id)
            .collect();
        let resumed: Vec<Uuid> = won
            .iter()
            .map(|(_, record)| record.id)
            .filter(|task_id| waited.contains(task_id))
            .collect();
        waits::of_tasks(conn, scope, &resumed).await
    }

    /// Queued tasks of one queue, in the given order.
    async fn queued<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
        extra: Condition,
        order: &[task_state::Column],
        limit: u64,
    ) -> Result<Vec<Candidate>, StoreError> {
        let filter = Condition::all()
            .add(task_state::Column::QueueId.eq(queue_id))
            .add(task_state::Column::StateCode.eq(code(TaskState::Queued)))
            .add(extra);
        let mut select = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(filter);
        for column in order {
            select = select.order_by(*column, Order::Asc);
        }
        let rows = select
            .limit(limit)
            .project_all(conn, |query| {
                use task_state::Column;
                query
                    .select_only()
                    .columns([
                        Column::TaskId,
                        Column::OwnerTenantId,
                        Column::QueueId,
                        Column::Priority,
                        Column::CreatedAt,
                        Column::BacklogShard,
                        Column::ResumePending,
                    ])
                    .into_model::<CandidateRow>()
            })
            .await?;
        Ok(rows.into_iter().map(candidate).collect())
    }

    /// Plans a candidate: `true` when it became a pick.
    async fn consider<C: DBRunner>(
        conn: &C,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
        queue: &QueuePlan,
        candidate: Candidate,
    ) -> Result<bool, StoreError> {
        if !planning.seen.insert(candidate.task_id) {
            return Ok(false);
        }
        let keys = slot_keys(queue, candidate.tenant_id);
        for key in &keys {
            if !planning.plan.knows(*key) {
                let used = counters::used(conn, counted, *key).await?;
                let limit = if key.tenant.is_some() {
                    queue.tenant_limit
                } else {
                    queue.global_limit
                };
                let shards = planning.round.budgets.counter_shards;
                planning.plan.load(*key, limit, shards, &used);
            }
        }
        // The identifier ends in random bits: claims spread over the shards.
        let spread = usize::from(candidate.task_id.as_bytes()[15]);
        let Some(shards) = planning.plan.take(&keys, spread) else {
            planning.skipped_for_capacity = true;
            return Ok(false);
        };
        planning.picks.push(Pick {
            order: planning.picks.len(),
            candidate,
            slots: keys.into_iter().zip(shards).collect(),
        });
        Ok(true)
    }

    /// Critical tasks first, oldest first across the queues of the claim.
    ///
    /// Each queue gives its oldest critical tasks, as many as the claim
    /// wants, and the claim takes the oldest of all queues each time. When
    /// a task cannot be taken because its tenant or its queue is at its
    /// limit, the claim reads on in that queue: behind the tasks of a
    /// tenant that is full there may be a critical task of a tenant that
    /// is not, and no other pass reads critical tasks.
    async fn critical_pass<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
        queues: &[QueuePlan],
    ) -> Result<(), StoreError> {
        let mut streams: Vec<CriticalStream<'_>> = queues.iter().map(CriticalStream::of).collect();
        let mut more = CRITICAL_MORE_ROWS_MAX;
        while !planning.full() {
            let lacking = planning.picks.len() < planning.want();
            for stream in &mut streams {
                Self::read_critical(conn, scope, stream, planning.round.want, lacking, &mut more)
                    .await?;
            }
            let Some(stream) = streams
                .iter_mut()
                .filter(|stream| !stream.ahead.is_empty())
                .min_by_key(|stream| stream.head())
            else {
                break;
            };
            let Some(head) = stream.ahead.pop_front() else {
                break;
            };
            let tenant = head.tenant_id;
            if !Self::consider(conn, counted, planning, stream.queue, head).await? {
                stream.note_full(&planning.plan, tenant);
            }
        }
        Ok(())
    }

    /// Reads the next critical tasks of a queue when the claim has looked
    /// at all it read before.
    async fn read_critical<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        stream: &mut CriticalStream<'_>,
        want: u32,
        lacking: bool,
        more: &mut u32,
    ) -> Result<(), StoreError> {
        let Some(page) = stream.page(want, *more, lacking) else {
            return Ok(());
        };
        if stream.after.is_some() {
            *more = more.saturating_sub(page);
        }
        let order = [task_state::Column::CreatedAt, task_state::Column::TaskId];
        let rows = Self::queued(
            conn,
            scope,
            stream.queue.queue_id,
            stream.filter(),
            &order,
            u64::from(page),
        )
        .await?;
        stream.take_in(rows, page);
        Ok(())
    }

    /// A `fifo` queue: priority, then age.
    ///
    /// The pass reads at most `claim_scan_rows_max` rows. Tasks that cannot
    /// be taken must not use that up, or a tenant at its limit with a long
    /// backlog at the head of the queue would keep every other tenant from
    /// its tasks (DESIGN §4.6 "Capacity skips stay local"):
    ///
    /// - a tenant found at its limit is left out of the next reads of the
    ///   queue by name, so the rows that come back are rows of tenants the
    ///   claim has not found full; the rows of the page that showed it are
    ///   not counted, since no later read brings rows of that tenant (at
    ///   most `FULL_TENANTS_MAX` pages are read on top of the limit);
    /// - a queue at its own limit ends the pass: nothing of it can be
    ///   taken, whatever is read.
    async fn fifo_pass<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
        queue: &QueuePlan,
    ) -> Result<(), StoreError> {
        use task_state::Column;
        let budgets = planning.round.budgets;
        let order = [Column::Priority, Column::CreatedAt, Column::TaskId];
        let mut after: Option<(i32, OffsetDateTime, Uuid)> = None;
        let mut full_tenants: Vec<Uuid> = Vec::new();
        'pages: while !planning.full() && planning.rows_counted() < budgets.rows_max {
            let mut filter = Condition::all().add(Column::UrgencyCode.eq(normal()));
            if !full_tenants.is_empty() {
                filter = filter.add(Column::OwnerTenantId.is_not_in(full_tenants.clone()));
            }
            if let Some((priority, created_at, task_id)) = after {
                filter = filter.add(
                    Condition::any()
                        .add(Column::Priority.gt(priority))
                        .add(
                            Condition::all()
                                .add(Column::Priority.eq(priority))
                                .add(Column::CreatedAt.gt(created_at)),
                        )
                        .add(
                            Condition::all()
                                .add(Column::Priority.eq(priority))
                                .add(Column::CreatedAt.eq(created_at))
                                .add(Column::TaskId.gt(task_id)),
                        ),
                );
            }
            let remaining = budgets.rows_max - planning.rows_counted();
            let page = u64::from(std::cmp::max(std::cmp::min(budgets.page, remaining), 1));
            let rows = Self::queued(conn, scope, queue.queue_id, filter, &order, page).await?;
            let read = rows.len();
            let named_before = full_tenants.len();
            let tenants: Vec<Uuid> = rows.iter().map(|row| row.tenant_id).collect();
            planning.rows_read += u32::try_from(read).unwrap_or(u32::MAX);
            let mut queue_full = false;
            for row in rows {
                after = Some((row.priority, row.created_at, row.task_id));
                if planning.full() {
                    break;
                }
                let tenant = row.tenant_id;
                if full_tenants.contains(&tenant) {
                    // Read before its tenant was found full.
                    continue;
                }
                if Self::consider(conn, counted, planning, queue, row).await? {
                    continue;
                }
                match full_of(&planning.plan, queue, tenant) {
                    Full::Queue => {
                        queue_full = true;
                        break;
                    }
                    Full::Tenant if full_tenants.len() < FULL_TENANTS_MAX => {
                        full_tenants.push(tenant);
                    }
                    Full::Tenant | Full::Neither => {}
                }
            }
            // The rows of the tenants this page showed to be full.
            let named = &full_tenants[named_before..];
            let spared = tenants
                .iter()
                .filter(|tenant| named.contains(tenant))
                .count();
            planning.rows_spared += u32::try_from(spared).unwrap_or(u32::MAX);
            if queue_full {
                break 'pages;
            }
            if u64::try_from(read).unwrap_or(u64::MAX) < page {
                break;
            }
        }
        Ok(())
    }

    /// A `round_robin` queue: one task per tenant in turn; inside a tenant,
    /// priority then age.
    async fn round_robin_pass<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
        queue: &QueuePlan,
    ) -> Result<(), StoreError> {
        use task_state::Column;
        let budgets = planning.round.budgets;
        let mut cursor = planning.cursors.get(&queue.queue_id).copied();
        // The cursor the next claim starts after: the last tenant that was
        // offered a place the claim wants. Spare candidates are read past
        // it and normally not taken, so they must not move it: a cursor
        // behind the spares skips their tenants, and with few tenants it
        // comes round to the same one every time.
        let want = planning.want();
        let mut served = cursor;
        // The first tenant of a stretch in which no task was picked. Meeting
        // it again means a whole turn gave nothing.
        let mut dry_since: Option<Uuid> = None;
        let mut offered: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        let mut saturated: HashSet<Uuid> = HashSet::new();
        while !planning.full() && planning.probes < budgets.probes_max {
            planning.probes += 1;
            let mut next = Condition::all().add(Column::UrgencyCode.eq(normal()));
            if let Some(cursor) = cursor {
                next = next.add(Column::OwnerTenantId.gt(cursor));
            }
            let found = Self::queued(
                conn,
                scope,
                queue.queue_id,
                next,
                &[Column::OwnerTenantId],
                1,
            )
            .await?;
            let Some(tenant) = found.first().map(|row| row.tenant_id) else {
                if cursor.is_none() {
                    break;
                }
                // Past the last tenant: start again at the first.
                cursor = None;
                continue;
            };
            cursor = Some(tenant);
            if dry_since == Some(tenant) {
                break;
            }
            let served_before = served;
            if planning.picks.len() < want {
                served = Some(tenant);
            }
            let mut picked = false;
            if !saturated.contains(&tenant) {
                let seen = offered.entry(tenant).or_default();
                let mut own = Condition::all()
                    .add(Column::UrgencyCode.eq(normal()))
                    .add(Column::OwnerTenantId.eq(tenant));
                if !seen.is_empty() {
                    own = own.add(Column::TaskId.is_not_in(seen.clone()));
                }
                let order = [Column::Priority, Column::CreatedAt, Column::TaskId];
                let head = Self::queued(conn, scope, queue.queue_id, own, &order, 1).await?;
                if let Some(head) = head.into_iter().next() {
                    seen.push(head.task_id);
                    picked = Self::consider(conn, counted, planning, queue, head).await?;
                    if !picked && full_of(&planning.plan, queue, tenant) == Full::Queue {
                        // The queue has no free slot: no tenant gets a
                        // task of it in this claim, so the other tenants
                        // are not asked. This tenant was offered nothing
                        // and keeps its turn.
                        served = served_before;
                        break;
                    }
                    if !picked {
                        // The tenant has no free slot: its backlog is not
                        // read further in this claim.
                        saturated.insert(tenant);
                    }
                }
            }
            if picked {
                dry_since = None;
            } else if dry_since.is_none() {
                dry_since = Some(tenant);
            }
        }
        if let Some(served) = served {
            planning.cursors.insert(queue.queue_id, served);
        }
        Ok(())
    }

    /// Takes the planned slots with guarded updates and returns the picks
    /// that got every slot they need, plus what was reserved and is unused.
    async fn reserve<C: DBRunner>(
        conn: &C,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
    ) -> Result<(Vec<Pick>, BTreeMap<Slot, u32>), StoreError> {
        let now = planning.round.now;
        let mut wanted: BTreeMap<Slot, u32> = BTreeMap::new();
        for pick in &planning.picks {
            for slot in &pick.slots {
                *wanted.entry(*slot).or_default() += 1;
            }
        }
        // BTreeMap order is the lock order of the counters.
        let mut left: BTreeMap<Slot, u32> = BTreeMap::new();
        for (slot, wanted) in wanted {
            let share = i32::try_from(planning.plan.share(slot.0, slot.1)).unwrap_or(i32::MAX);
            counters::ensure_slot_row(conn, counted, slot, share, now).await?;
            let mut places = std::cmp::min(i32::try_from(wanted).unwrap_or(i32::MAX), share);
            while places > 0
                && !counters::change_slot(conn, counted, slot, places, share, now).await?
            {
                // Another claim took room since the plan was read.
                places -= 1;
            }
            left.insert(slot, u32::try_from(places).unwrap_or(0));
        }
        let mut surviving = Vec::new();
        for pick in std::mem::take(&mut planning.picks) {
            let granted = pick
                .slots
                .iter()
                .all(|slot| left.get(slot).copied().unwrap_or(0) > 0);
            if granted {
                for slot in &pick.slots {
                    if let Some(places) = left.get_mut(slot) {
                        *places -= 1;
                    }
                }
                surviving.push(pick);
            } else {
                planning.skipped_for_capacity = true;
            }
        }
        Ok((surviving, left))
    }

    /// The record of a queued task; `None` when its stored form cannot be
    /// read.
    ///
    /// One such task must not fail the claim, or it would block its queue
    /// for every worker. It is passed over like a task another claim took,
    /// and the others are taken.
    fn readable(
        &self,
        (task, live): (super::entity::task::Model, task_state::Model),
    ) -> Option<TaskRecord> {
        let task_id = task.id;
        match self.tasks.live_record(task, live) {
            Ok(record) => Some(record),
            Err(error) => {
                // Not louder: every round that meets the task comes here.
                // The service that ends the task reports it.
                tracing::debug!(
                    %task_id,
                    %error,
                    "task-engine passed over a queued task it cannot read"
                );
                None
            }
        }
    }

    /// Takes one task row, as it was read at `record`. `None` when another
    /// transaction was first, or changed the task since it was read.
    async fn take<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        round: &ClaimRound,
        session_id: Uuid,
        pick: &Pick,
        mut record: TaskRecord,
    ) -> Result<Option<TaskRecord>, StoreError> {
        use task_state::Column;
        let task_id = pick.candidate.task_id;
        let assignment_secs = record
            .settings
            .as_ref()
            .map_or(round.default_assignment_secs, |settings| {
                settings.assignment_timeout_secs
            });
        let shard_of = |tenant: bool| {
            pick.slots
                .iter()
                .find(|(key, _)| key.tenant.is_some() == tenant)
                .map(|(_, shard)| *shard)
        };
        let lease_token = Uuid::new_v4();
        let new_attempt = i32::from(!pick.candidate.resume_pending);
        let taken = task_state::Entity::update_many()
            .col_expr(Column::StateCode, Expr::value(code(TaskState::Claimed)))
            .col_expr(
                Column::AssigneeSubject,
                Expr::value(Some(round.worker_subject)),
            )
            .col_expr(Column::Assignee, Expr::value(Some(round.worker_id.clone())))
            .col_expr(Column::SessionId, Expr::value(Some(session_id)))
            .col_expr(Column::ClaimedAt, Expr::value(Some(round.now)))
            .col_expr(
                Column::AssignmentDeadline,
                Expr::value(Some(
                    round.now + Duration::seconds(i64::from(assignment_secs)),
                )),
            )
            .col_expr(Column::Attempt, Expr::col(Column::Attempt).add(new_attempt))
            .col_expr(Column::ResumePending, Expr::value(false))
            .col_expr(Column::LeaseToken, Expr::value(Some(lease_token)))
            .col_expr(Column::LeaseEpoch, Expr::col(Column::LeaseEpoch).add(1))
            .col_expr(Column::QueueSlotShard, Expr::value(shard_of(false)))
            .col_expr(Column::TenantQueueSlotShard, Expr::value(shard_of(true)))
            .col_expr(Column::BacklogShard, Expr::value(Option::<i16>::None))
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(round.now))
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    // The guard: at most one claim finds the task queued.
                    .add(Column::StateCode.eq(code(TaskState::Queued)))
                    .add(Column::ResumePending.eq(pick.candidate.resume_pending))
                    // The row is still the one the record was built from.
                    .add(Column::Revision.eq(record.revision)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if taken.rows_affected == 0 {
            return Ok(None);
        }
        record.state = TaskState::Claimed;
        record.attempt += u32::from(!pick.candidate.resume_pending);
        record.lease_epoch += 1;
        record.lease_token = Some(lease_token);
        record.revision += 1;
        record.updated_at = round.now;
        record.assignment = Some(Assignment {
            assignee_subject: round.worker_subject,
            worker_id: round.worker_id.clone(),
            claimed_at: round.now,
            lease_epoch: record.lease_epoch,
        });
        Ok(Some(record))
    }

    /// The queues of the round that are not on hold.
    async fn open_queues<C: DBRunner>(
        conn: &C,
        round: &ClaimRound,
    ) -> Result<Vec<QueuePlan>, StoreError> {
        let ids: Vec<Uuid> = round.queues.iter().map(|queue| queue.queue_id).collect();
        let held: HashSet<Uuid> = queue_hold::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(
                Condition::all()
                    .add(queue_hold::Column::QueueId.is_in(ids))
                    .add(queue_hold::Column::HeldAt.is_not_null()),
            )
            .all(conn)
            .await?
            .into_iter()
            .filter(|hold| hold.until.is_none_or(|until| until > round.now))
            .map(|hold| hold.queue_id)
            .collect();
        Ok(round
            .queues
            .iter()
            .filter(|queue| !held.contains(&queue.queue_id))
            .cloned()
            .collect())
    }
}

impl SqlClaimStore {
    /// The candidates of a round, in claim order, with the slot plan: the
    /// critical tasks of all queues first, then each queue in its order.
    /// Every read is under `scope`, the policy of the claim in full.
    async fn candidates<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        counted: &AccessScope,
        planning: &mut Planning<'_>,
        queues: &[QueuePlan],
    ) -> Result<(), StoreError> {
        Self::critical_pass(conn, scope, counted, planning, queues).await?;
        for queue in queues {
            if planning.full() {
                break;
            }
            match queue.order {
                QueueOrder::Fifo => {
                    Self::fifo_pass(conn, scope, counted, planning, queue).await?;
                }
                _ => Self::round_robin_pass(conn, scope, counted, planning, queue).await?,
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ClaimStore for SqlClaimStore {
    async fn end_unreadable<C: DBRunner>(
        &self,
        conn: &C,
        counted: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let ending = Ending {
            state: TaskState::Failed,
            code: task_engine_sdk::TaskResultCode::Error,
            output: None,
            error: Some(task_engine_sdk::TaskError {
                domain: "task-engine".to_owned(),
                code: UNREADABLE_TASK.to_owned(),
                message: "the stored payload of the task cannot be read".to_owned(),
                retryable: false,
                fault: task_engine_sdk::Fault::Task,
                details: None,
            }),
            warnings: Vec::new(),
            actor: Actor::Engine,
            timed_out: None,
            own_cancel: false,
            now,
        };
        let leaving = Leaving {
            task_id,
            fence: None,
            from: &[TaskState::Queued],
        };
        // The rows only: the record of this task is what cannot be built.
        self.tasks
            .end_rows(conn, counted, counted, leaving, &ending)
            .await?;
        Ok(())
    }

    async fn claim_once<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        round: &ClaimRound,
    ) -> Result<RoundOutcome, StoreError> {
        // The policy in full chooses the tasks and takes them: the reads
        // of the queued rows and the guarded update of each. Every other
        // statement names tasks this round took, and has the tenants of
        // the policy (`TaskScopes`): the rows around a task, and the
        // counters of its tenant (DESIGN §2.1).
        let (scope, rows_scope) = (scope.tasks(), scope.rows());
        let counted = rows_scope;
        let queues = Self::open_queues(conn, round).await?;
        let mut planning = Planning {
            round,
            plan: SlotPlan::new(),
            picks: Vec::new(),
            seen: HashSet::new(),
            skipped_for_capacity: false,
            rows_read: 0,
            rows_spared: 0,
            probes: 0,
            cursors: round.tenant_cursors.clone(),
            spare: if queues
                .iter()
                .all(|queue| queue.global_limit == 0 && queue.tenant_limit == 0)
            {
                SPARE_PICKS
            } else {
                0
            },
        };
        let want = planning.want();

        // 1. Candidates in claim order, and the slot plan.
        Self::candidates(conn, scope, counted, &mut planning, &queues).await?;
        let mut outcome = RoundOutcome {
            tenant_cursors: planning.cursors.clone(),
            rows_read: planning.rows_read,
            probes: planning.probes,
            ..RoundOutcome::default()
        };
        if planning.picks.is_empty() {
            outcome.skipped_for_capacity = planning.skipped_for_capacity;
            return Ok(outcome);
        }

        // 2. Counter rows, in their fixed order, before any task row.
        let (picks, mut unused) = Self::reserve(conn, counted, &mut planning).await?;
        let mut backlog: BTreeMap<BacklogKey, i32> = BTreeMap::new();
        for pick in &picks {
            if let Some(key) = queued_key(&pick.candidate) {
                *backlog.entry(key).or_default() += 1;
            }
        }
        // The depth rows are only locked here, in key order. They change in
        // step 4, by the tasks this round really took. A guarded decrement
        // here would do nothing when another claim took the same tasks
        // first: this round would then hold no lock on the row, and would
        // later give back places it never took.
        for key in backlog.keys() {
            counters::change_backlog(conn, counted, *key, 0, round.now).await?;
        }

        // 3. Task rows, in ascending identifier. A round without a session
        // gets its identifier here; its row is written in step 5, and only if
        // a task was taken.
        //
        // Both rows of every pick are read with two statements, whatever
        // the size of the batch; each task row is then taken by its own
        // guarded update. The updates keep one order for all claims: the
        // picks the claim wants in ascending identifier, then spares, and a
        // spare only above every row tried before it. No two claims can
        // wait for each other on task rows.
        let session_id = round.session_id.unwrap_or_else(ids::next_v7);
        let picked: Vec<Uuid> = picks.iter().map(|pick| pick.candidate.task_id).collect();
        let mut rows = SqlTaskStore::live_rows(conn, rows_scope, &picked).await?;
        let (mut wanted, mut spares): (Vec<Pick>, Vec<Pick>) =
            picks.into_iter().partition(|pick| pick.order < want);
        wanted.sort_by_key(|pick| pick.candidate.task_id);
        spares.sort_by_key(|pick| pick.candidate.task_id);
        let mut won: Vec<(usize, TaskRecord)> = Vec::new();
        let mut returned: BTreeMap<BacklogKey, i32> = BTreeMap::new();
        let mut highest_tried: Option<Uuid> = None;
        for (pick, is_spare) in wanted
            .iter()
            .map(|pick| (pick, false))
            .chain(spares.iter().map(|pick| (pick, true)))
        {
            let task_id = pick.candidate.task_id;
            let tried = !is_spare || (won.len() < want && highest_tried < Some(task_id));
            if tried {
                highest_tried = Some(task_id);
                let read = rows.remove(&task_id).map(|row| self.readable(row));
                let unreadable = matches!(read, Some(None));
                let taken = match read.flatten() {
                    Some(record) => {
                        Self::take(conn, scope, round, session_id, pick, record).await?
                    }
                    None => None,
                };
                if let Some(record) = taken {
                    won.push((pick.order, record));
                    continue;
                }
                // Not a lost race: running the round again would only
                // meet the same task again.
                if unreadable {
                    outcome.unreadable.push(task_id);
                } else {
                    outcome.lost_races += 1;
                }
            }
            // Lost, or a spare nobody needed: what was reserved goes back.
            for slot in &pick.slots {
                *unused.entry(*slot).or_default() += 1;
            }
            if let Some(key) = queued_key(&pick.candidate) {
                *returned.entry(key).or_default() += 1;
            }
        }

        // 4. Settle, on rows this transaction already holds.
        for (slot, places) in unused {
            if places > 0 {
                let places = i32::try_from(places).unwrap_or(i32::MAX);
                counters::change_slot(conn, counted, slot, -places, 0, round.now).await?;
            }
        }
        for (key, picked) in backlog {
            let left = picked - returned.get(&key).copied().unwrap_or(0);
            if left > 0 {
                counters::change_backlog(conn, counted, key, -left, round.now).await?;
            }
        }

        // 5. History, then the session that keeps the leases alive.
        won.sort_by_key(|(order, _)| *order);
        // The tasks left their queues: their queue timeouts no longer apply.
        let taken: Vec<Uuid> = won.iter().map(|(_, record)| record.id).collect();
        timers::disarm_many(conn, rows_scope, &taken, TimerKind::Queue).await?;
        // The shortest lease of the tasks taken. A task whose settings
        // cannot be read has the default lease.
        let mut lease_secs: Option<u32> = None;
        let mut events = Vec::with_capacity(won.len());
        for (_, record) in &won {
            let own = record
                .settings
                .as_ref()
                .map_or(round.session_lease_secs, |settings| settings.lease_secs);
            lease_secs = Some(lease_secs.map_or(own, |shortest| std::cmp::min(shortest, own)));
            events.push(NewEvent {
                task_id: Some(record.id),
                tenant_id: record.tenant_id,
                event_type: TaskEventType::TaskClaimed,
                actor: Actor::Subject(round.worker_subject),
                data: json!({
                    "worker_id": round.worker_id,
                    "session_id": session_id,
                    "attempt": record.attempt,
                    "lease_epoch": record.lease_epoch,
                }),
                at: round.now,
            });
        }
        self.tasks
            .event_log()
            .append_many(conn, rows_scope, events)
            .await?;
        // A task that goes on with its attempt brings what it waited for:
        // its handler must tell a wait that was met from one that timed out.
        let picks = wanted.iter().chain(&spares);
        outcome.resolved_waits = Self::resolved_waits(conn, rows_scope, picks, &won).await?;
        let lease_secs = lease_secs.unwrap_or(round.session_lease_secs);
        if !won.is_empty() && round.session_id.is_none() {
            // A new session has the lease of its tasks, also when that is
            // longer than the default: a type may ask for a long lease.
            let lease_until = round.now + Duration::seconds(i64::from(lease_secs));
            let row = worker_session::ActiveModel {
                session_id: Set(session_id),
                worker_subject: Set(round.worker_subject),
                worker_id: Set(round.worker_id.clone()),
                lease_secs: Set(i32::try_from(lease_secs).unwrap_or(i32::MAX)),
                lease_until: Set(lease_until),
                status_code: Set(SESSION_ACTIVE),
                dedicated: Set(false),
                bg_slot: Set(slots::bg_slot(session_id)),
                created_at: Set(round.now),
            };
            secure_insert::<worker_session::Entity>(row, &untenanted_scope(), conn).await?;
            outcome.session_id = Some(session_id);
            outcome.lease_until = Some(lease_until);
            outcome.lease_secs = Some(lease_secs);
        } else if !won.is_empty() {
            use worker_session::Column;
            // The session of this worker, and of nobody else; never the
            // session of a registered task.
            let live = || {
                Condition::all()
                    .add(Column::SessionId.eq(session_id))
                    .add(Column::WorkerSubject.eq(round.worker_subject))
                    .add(Column::WorkerId.eq(round.worker_id.clone()))
                    .add(Column::StatusCode.eq(SESSION_ACTIVE))
                    .add(Column::Dedicated.eq(false))
                    .add(Column::LeaseUntil.gt(round.now))
            };
            let Some(session) = worker_session::Entity::find()
                .secure()
                .scope_with(&untenanted_scope())
                .filter(live())
                .one(conn)
                .await?
            else {
                return Err(StoreError::SessionExpired);
            };
            // A lease of a session never grows.
            let held = u32::try_from(session.lease_secs).unwrap_or(lease_secs);
            let lease_secs = std::cmp::min(lease_secs, std::cmp::max(held, 1));
            let lease_until = round.now + Duration::seconds(i64::from(lease_secs));
            let renewed = worker_session::Entity::update_many()
                .col_expr(Column::LeaseUntil, Expr::value(lease_until))
                // The session follows the shortest lease of its tasks.
                .col_expr(
                    Column::LeaseSecs,
                    Expr::value(i32::try_from(lease_secs).unwrap_or(i32::MAX)),
                )
                .filter(live())
                .secure()
                .scope_with(&untenanted_scope())
                .exec(conn)
                .await?;
            if renewed.rows_affected == 0 {
                return Err(StoreError::SessionExpired);
            }
            outcome.session_id = Some(session_id);
            outcome.lease_until = Some(lease_until);
            outcome.lease_secs = Some(lease_secs);
        }
        outcome.skipped_for_capacity = planning.skipped_for_capacity;
        outcome.won = won.into_iter().map(|(_, record)| record).collect();
        Ok(outcome)
    }

    async fn has_queued<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
    ) -> Result<bool, StoreError> {
        // The urgencies a claim round reads, and no other: the answer is
        // about what a round can take. Naming them also lets the read of
        // a scope seek its tenants in the index of the queue, where the
        // urgency stands before the tenant.
        let claimable =
            Condition::all().add(task_state::Column::UrgencyCode.is_in([critical(), normal()]));
        let found = Self::queued(conn, scope, queue_id, claimable, &[], 1).await?;
        Ok(!found.is_empty())
    }

    async fn open_session<C: DBRunner>(
        &self,
        conn: &C,
        worker_subject: Uuid,
        worker_id: &str,
        lease_secs: u32,
        now: OffsetDateTime,
    ) -> Result<Uuid, StoreError> {
        let session_id = ids::next_v7();
        let row = worker_session::ActiveModel {
            session_id: Set(session_id),
            worker_subject: Set(worker_subject),
            worker_id: Set(worker_id.to_owned()),
            lease_secs: Set(i32::try_from(lease_secs).unwrap_or(i32::MAX)),
            lease_until: Set(now + Duration::seconds(i64::from(lease_secs))),
            status_code: Set(SESSION_ACTIVE),
            dedicated: Set(false),
            bg_slot: Set(slots::bg_slot(session_id)),
            created_at: Set(now),
        };
        secure_insert::<worker_session::Entity>(row, &untenanted_scope(), conn).await?;
        Ok(session_id)
    }

    async fn session_is_live<C: DBRunner>(
        &self,
        conn: &C,
        session_id: Uuid,
        worker_subject: Uuid,
        worker_id: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        use worker_session::Column;
        let found = worker_session::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(
                Condition::all()
                    .add(Column::SessionId.eq(session_id))
                    .add(Column::WorkerSubject.eq(worker_subject))
                    .add(Column::WorkerId.eq(worker_id))
                    .add(Column::StatusCode.eq(SESSION_ACTIVE))
                    // The session of a registered task takes no other task.
                    .add(Column::Dedicated.eq(false))
                    .add(Column::LeaseUntil.gt(now)),
            )
            .one(conn)
            .await?;
        Ok(found.is_some())
    }
}

#[cfg(test)]
#[path = "claim_store_tests.rs"]
mod claim_store_tests;
