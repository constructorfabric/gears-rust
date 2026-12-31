//! Wake-ups between calls on one node.
//!
//! A signal is a hint: it makes a parked claim look again sooner. Nothing
//! depends on it arriving, because every parked claim also looks again on a
//! timer.
//!
//! Signals are kept per queue. Work in one queue wakes nobody who waits on
//! another, and does not make what the node knows about the other queues
//! stale (the ready index, ADR-0020).
//!
//! One ready task wakes one parked claim (DESIGN §3.2 Signal System). A
//! claim that was woken and may not take the task passes the wake-up on, a
//! bounded number of times.
//!
//! A signal of this node is also kept for the other nodes: the relay
//! (`infra::ready_relay`) takes the queues that were signalled here and
//! tells the cluster, and brings in the signals of the other nodes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use toolkit_macros::domain_model;
use uuid::Uuid;

/// The parked claims that a signal without a task count wakes: the
/// background work says "something became ready in this queue" once per
/// round, for any number of tasks.
const WAKE_UNKNOWN: usize = 8;

/// How many times one signal is passed on by claims that were woken and may
/// not take the task (the task of another tenant). After that the claims
/// that stay parked find the task on their timer.
const PASSES_PER_SIGNAL: u32 = 32;

/// The signals of one queue.
#[domain_model]
#[derive(Debug, Default)]
pub struct QueueSignal {
    ready: Notify,
    /// Counts the ready signals: what a node knew before a signal is stale.
    generation: AtomicU64,
    /// How many times the last signal may still be passed on.
    passes: AtomicU32,
}

impl QueueSignal {
    /// A wait for the next ready signal of the queue. Enable it before the
    /// check it guards, so a signal between the check and the wait is not
    /// lost.
    pub fn ready(&self) -> Notified<'_> {
        self.ready.notified()
    }

    /// The number of ready signals of the queue so far. What was read from
    /// the database at one count is not trusted at a later one (the ready
    /// index).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The woken claim may not take what the signal was about: the next
    /// parked claim is woken in its place. Does nothing once the signal was
    /// passed on [`PASSES_PER_SIGNAL`] times, so a task that no parked claim
    /// may take does not keep the claims of the queue awake.
    pub fn pass_on(&self) {
        let left = self
            .passes
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        if left.is_ok() {
            self.ready.notify_one();
        }
    }

    /// The woken claim took all it may hold and the queue may have more:
    /// one more parked claim is woken. The chain ends at the first claim
    /// that finds nothing.
    pub fn more(&self) {
        self.ready.notify_one();
    }

    /// `tasks` became ready: so many parked claims are woken, not more.
    fn signal(&self, tasks: usize) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.passes.store(PASSES_PER_SIGNAL, Ordering::SeqCst);
        for _ in 0..tasks {
            self.ready.notify_one();
        }
    }
}

/// The signals of one engine instance.
#[domain_model]
#[derive(Debug, Default)]
pub struct Signals {
    /// One entry per queue that was claimed from or signalled on this node.
    queues: Mutex<HashMap<Uuid, Arc<QueueSignal>>>,
    /// Queues signalled on this node that the other nodes were not told
    /// about yet. Filled only while a relay runs.
    untold: Mutex<HashSet<Uuid>>,
    relayed: AtomicBool,
    tell: Notify,
    stop: Notify,
    stopping: AtomicBool,
}

impl Signals {
    /// New signals with no waiter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The signals of a queue.
    #[must_use]
    pub fn queue(&self, queue_id: Uuid) -> Arc<QueueSignal> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(queues.entry(queue_id).or_default())
    }

    /// A task of the queue became ready to claim on this node, or one of
    /// its concurrency slots was freed: one parked claim is woken, and the
    /// other nodes are told.
    pub fn task_ready(&self, queue_id: Uuid) {
        self.wake(queue_id, 1);
        if self.relayed.load(Ordering::SeqCst) {
            let new = self
                .untold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(queue_id);
            if new {
                self.tell.notify_one();
            }
        }
    }

    /// Another node said that the queue has work. The node does not say
    /// how much, and its own claims may take it first, so one claim is
    /// woken here; it wakes the next one if it finds more than it may hold.
    pub fn ready_elsewhere(&self, queue_id: Uuid) {
        self.wake(queue_id, 1);
    }

    fn wake(&self, queue_id: Uuid, tasks: usize) {
        // A queue nobody waited on yet has no entry, and needs none: a
        // claim that comes later reads the database before it parks.
        let known = {
            let queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            queues.get(&queue_id).cloned()
        };
        if let Some(queue) = known {
            queue.signal(tasks);
        }
    }

    /// A relay runs from now on: local signals are kept for it.
    pub fn relay_started(&self) {
        self.relayed.store(true, Ordering::SeqCst);
    }

    /// The relay is gone: local signals are no longer kept.
    pub fn relay_stopped(&self) {
        self.relayed.store(false, Ordering::SeqCst);
        self.untold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// A wait for the next queue that the other nodes must be told about.
    pub fn untold(&self) -> Notified<'_> {
        self.tell.notified()
    }

    /// The queues signalled here since the last call, for the relay.
    #[must_use]
    pub fn take_untold(&self) -> Vec<Uuid> {
        let mut untold = self.untold.lock().unwrap_or_else(PoisonError::into_inner);
        untold.drain().collect()
    }

    /// Something became ready and the queue is not known: every queue is
    /// signalled. For the background work, which runs once per round, and
    /// for a relay that lost signals of the other nodes.
    pub fn any_ready(&self) {
        let all: Vec<Arc<QueueSignal>> = {
            let queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
            queues.values().cloned().collect()
        };
        for queue in all {
            queue.signal(WAKE_UNKNOWN);
        }
    }

    /// A wait for [`Signals::stop`]. Enable it before the check it guards.
    pub fn stopped(&self) -> Notified<'_> {
        self.stop.notified()
    }

    /// The node stops: parked claims come back now, and no claim takes a
    /// task from here on.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
    }

    /// Whether the node stops.
    #[must_use]
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
#[path = "signals_tests.rs"]
mod signals_tests;
