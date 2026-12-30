//! Dispatch: which queued tasks one claim takes, and inside which limits.
//!
//! The order is decided here and by the candidate reads of the store; the
//! limits are decided by guarded counter updates in the database. This
//! module holds the part that needs no database: the plan of concurrency
//! slots for the candidates of one claim.

use std::collections::{BTreeMap, HashMap};

use task_engine_sdk::QueueOrder;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::tasks::model::{TaskRecord, shard_shares};

/// The one task domain of this version.
pub const DEFAULT_DOMAIN: &str = "default";

/// How often a worker is asked to send the heartbeat of a session with
/// this lease: a third of the lease, so that one heartbeat that is late
/// does not end the session, and at least one second.
#[must_use]
pub fn heartbeat_interval(lease_secs: u32) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(std::cmp::max(lease_secs.div_euclid(3), 1)))
}

/// Stored status of a worker session: it keeps its leases alive.
pub const SESSION_ACTIVE: i16 = 1;
/// Stored status of a worker session: it ended, its leases are lost.
pub const SESSION_EXPIRED: i16 = 2;

/// Stored dimension of a queue-wide concurrency counter.
pub const SLOT_QUEUE_GLOBAL: i16 = 1;
/// Stored dimension of a per-tenant concurrency counter of a queue.
pub const SLOT_QUEUE_TENANT: i16 = 1;

/// A queued task a claim may take.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The task.
    pub task_id: Uuid,
    /// Its tenant.
    pub tenant_id: Uuid,
    /// Its queue.
    pub queue_id: Uuid,
    /// Priority; lower runs first.
    pub priority: i32,
    /// Age.
    pub created_at: OffsetDateTime,
    /// The backlog counter shard the task holds while queued.
    pub backlog_shard: Option<i16>,
    /// Whether the next claim continues an attempt instead of starting one.
    pub resume_pending: bool,
}

/// One queue of a claim.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePlan {
    /// Registry reference of the queue.
    pub queue_id: Uuid,
    /// Order inside the queue.
    pub order: QueueOrder,
    /// Most tasks of the queue that run at once; zero for no limit.
    pub global_limit: u64,
    /// Most tasks of one tenant in the queue that run at once; zero for no
    /// limit.
    pub tenant_limit: u64,
}

/// What bounds the reads of one claim, whatever the depth of the queues.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// Rows per keyset page.
    pub page: u32,
    /// Most rows the `fifo` queues of one claim read together.
    pub rows_max: u32,
    /// Most "next tenant" probes the `round_robin` queues of one claim make
    /// together.
    pub probes_max: u32,
    /// Most shards of one counter.
    pub counter_shards: u16,
}

/// One attempt to claim.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRound {
    /// The queues, in the order this round visits them.
    pub queues: Vec<QueuePlan>,
    /// The most tasks to take.
    pub want: u32,
    /// The subject of the worker.
    pub worker_subject: Uuid,
    /// The name of the worker process.
    pub worker_id: String,
    /// The worker session the leases belong to. `None` opens one, in the
    /// transaction that takes the first task (ADR-0020).
    pub session_id: Option<Uuid>,
    /// Lease length of the session, in seconds.
    pub session_lease_secs: u32,
    /// Assignment timeout of a task whose own setting cannot be read.
    pub default_assignment_secs: u32,
    /// Read budgets.
    pub budgets: Budgets,
    /// Per `round_robin` queue, the tenant served last by this node.
    pub tenant_cursors: HashMap<Uuid, Uuid>,
    /// Time of the round.
    pub now: OffsetDateTime,
}

/// What one attempt to claim did.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RoundOutcome {
    /// The tasks taken, in claim order.
    pub won: Vec<TaskRecord>,
    /// A task was passed over because a concurrency limit is reached.
    pub skipped_for_capacity: bool,
    /// Tasks another transaction took first.
    pub lost_races: u32,
    /// Queued tasks the round chose and could not read. It passed them
    /// over; the caller ends them.
    pub unreadable: Vec<Uuid>,
    /// The session of the tasks taken; `None` when nothing was taken.
    pub session_id: Option<Uuid>,
    /// Until when the session and its leases live without a heartbeat.
    pub lease_until: Option<OffsetDateTime>,
    /// The lease of the session after the round, in seconds.
    pub lease_secs: Option<u32>,
    /// The tenant cursors after the round.
    pub tenant_cursors: HashMap<Uuid, Uuid>,
    /// Candidate rows the `fifo` passes of the round read: what the round
    /// cost the database there.
    pub rows_read: u32,
    /// "Next tenant" probes the `round_robin` passes of the round made.
    pub probes: u32,
    /// The database gave the round up for another writer: nothing was
    /// read or taken, and `lost_races` counts the round.
    pub given_up: bool,
    /// For each task taken that goes on after a wait: the conditions it
    /// waited for, and how each ended.
    pub resolved_waits: HashMap<Uuid, Vec<task_engine_sdk::WaitConditionInfo>>,
}

/// A concurrency counter: of a queue, or of one tenant in a queue.
///
/// The order is the lock order: queue-wide counters first, then per-tenant
/// ones, each sorted. Every transaction takes counter rows in this order
/// and before any task row, so no two transactions can wait for each other.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotKey {
    /// The tenant; `None` for the queue-wide counter.
    pub tenant: Option<Uuid>,
    /// The queue.
    pub queue: Uuid,
}

/// The counters one candidate needs a slot in. A limit of zero needs none.
#[must_use]
pub fn slot_keys(queue: &QueuePlan, tenant: Uuid) -> Vec<SlotKey> {
    let mut keys = Vec::new();
    if queue.global_limit > 0 {
        keys.push(SlotKey {
            tenant: None,
            queue: queue.queue_id,
        });
    }
    if queue.tenant_limit > 0 {
        keys.push(SlotKey {
            tenant: Some(tenant),
            queue: queue.queue_id,
        });
    }
    keys
}

/// What one shard of a concurrency counter may hold now.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardRoom {
    /// The most the shard may hold: the bound of the guarded update.
    pub most: u32,
    /// How many places of that are free.
    pub free: u32,
}

/// What each shard of a concurrency counter may hold now.
///
/// Normally that is its share of the limit. It is less while places are
/// held where the current layout has none: in shards beyond it, after the
/// limit (or `counter_shards`) changed so that there are fewer shards,
/// and above the share of a shard, after the shares became smaller. Those
/// places are still taken, and each is given back to the shard that was
/// recorded for its task when the task ends. Until then the shards that
/// have room give up as much of it, so that the tasks under the counter
/// never number more than its limit.
///
/// The room is given up in the lowest shards first, and a caller may add
/// only to a shard that is free here. Two callers that read the counter at
/// different moments may get different bounds for a shard and both add to
/// it; the limit still holds without a lock on the whole counter, because
/// in every shard below the first one a caller adds to, that caller keeps
/// back all the room it saw, and the places held outside the layout only
/// become fewer (DESIGN §3.7 Shard count changes).
#[must_use]
pub fn shard_room(limit: u64, max_shards: u16, used: &[(i16, i32)]) -> Vec<ShardRoom> {
    let shares = shard_shares(limit, max_shards);
    let mut held = vec![0_u64; shares.len()];
    let mut stray = 0_u64;
    for (shard, used) in used {
        let used = u64::try_from(*used).unwrap_or(0);
        match usize::try_from(*shard).ok().and_then(|at| held.get_mut(at)) {
            Some(held) => *held += used,
            None => stray += used,
        }
    }
    for (held, share) in held.iter().zip(&shares) {
        stray += held.saturating_sub(u64::from(*share));
    }
    shares
        .iter()
        .zip(&held)
        .map(|(share, held)| {
            let free = u64::from(*share).saturating_sub(*held);
            let given_up = free.min(stray);
            stray -= given_up;
            ShardRoom {
                most: share.saturating_sub(u32::try_from(given_up).unwrap_or(u32::MAX)),
                free: u32::try_from(free - given_up).unwrap_or(u32::MAX),
            }
        })
        .collect()
}

/// Room of one counter, per shard.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Room {
    /// The most each shard may hold: see [`shard_room`].
    shares: Vec<u32>,
    /// Places still free in each shard, as far as this claim knows.
    free: Vec<u32>,
}

/// The slot plan of one claim: what the counters looked like when the claim
/// read them, minus what the claim already planned to take.
///
/// The plan only avoids useless work. The guarded update in the database
/// decides whether a slot is really taken.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotPlan {
    rooms: BTreeMap<SlotKey, Room>,
}

impl SlotPlan {
    /// An empty plan.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the counter was read already.
    #[must_use]
    pub fn knows(&self, key: SlotKey) -> bool {
        self.rooms.contains_key(&key)
    }

    /// Whether the counter has a free place, as far as this claim knows.
    /// A counter that was not read counts as free.
    #[must_use]
    pub fn has_room(&self, key: SlotKey) -> bool {
        self.rooms
            .get(&key)
            .is_none_or(|room| room.free.iter().any(|free| *free > 0))
    }

    /// Records a counter: its limit and the places used per shard, the
    /// shards outside the current layout included.
    pub fn load(&mut self, key: SlotKey, limit: u64, max_shards: u16, used: &[(i16, i32)]) {
        let rooms = shard_room(limit, max_shards, used);
        let room = Room {
            shares: rooms.iter().map(|room| room.most).collect(),
            free: rooms.iter().map(|room| room.free).collect(),
        };
        self.rooms.insert(key, room);
    }

    /// The most one shard may hold now: its share of the limit, less
    /// what it gives up for places held outside the layout.
    #[must_use]
    pub fn share(&self, key: SlotKey, shard: i16) -> u32 {
        self.rooms
            .get(&key)
            .and_then(|room| room.shares.get(usize::try_from(shard).ok()?))
            .copied()
            .unwrap_or(0)
    }

    /// Plans one slot in every counter of `keys`, or none at all. Returns
    /// the shard chosen per key. `spread` picks the shard to try first, so
    /// claims spread over the shards.
    pub fn take(&mut self, keys: &[SlotKey], spread: usize) -> Option<Vec<i16>> {
        let mut chosen = Vec::with_capacity(keys.len());
        for key in keys {
            let room = self.rooms.get(key)?;
            let shards = room.free.len();
            let index = (0..shards)
                .map(|step| (spread + step) % shards)
                .find(|index| room.free[*index] > 0)?;
            chosen.push(index);
        }
        for (key, index) in keys.iter().zip(&chosen) {
            if let Some(room) = self.rooms.get_mut(key) {
                room.free[*index] = room.free[*index].saturating_sub(1);
            }
        }
        Some(
            chosen
                .into_iter()
                .map(|index| i16::try_from(index).unwrap_or(0))
                .collect(),
        )
    }
}

/// The queues in the order a round visits them: starting one further than
/// the previous round, so no queue is always first.
#[must_use]
pub fn rotate<T: Clone>(queues: &[T], start: usize) -> Vec<T> {
    if queues.is_empty() {
        return Vec::new();
    }
    let start = start % queues.len();
    queues[start..]
        .iter()
        .chain(&queues[..start])
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod dispatch_tests;
