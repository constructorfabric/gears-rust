//! What one node knows about queued work, so a claim that can get nothing
//! asks no database.
//!
//! The index is a hint (ADR-0020). It decides whether a claim is worth a
//! claim round, never who gets a task: a wrong "empty" delays a claim until
//! the next look, a wrong "ready" costs one round that takes nothing.
//!
//! An entry is the answer for one queue as one access scope sees it. Workers
//! with the same scope share it, so the database is asked once per queue,
//! scope and interval, however many of them claim.
//!
//! Beside the entries of the scopes, the index keeps one answer per queue
//! for the queue as a whole: whether it holds a queued task of anybody. A
//! queue that holds none is empty for every scope, so an idle queue costs
//! one read per interval, however many scopes ask. That answer comes only
//! from a read of the whole queue, never from the round of a worker, also
//! not of a worker that sees every tenant: what a round found depends on
//! the worker too.
//!
//! The entry also keeps the place of that scope in the turn of the tenants
//! of a `round_robin` queue. The turn belongs to a scope: workers that see
//! other tenants walk another ring, and must not move this one.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

/// What a queue holds for one scope.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// A queued task was seen: a claim round is worth it.
    Ready,
    /// No queued task was seen.
    Empty,
    /// Queued tasks were seen, and a concurrency limit kept all of them.
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    queue_id: Uuid,
    scope: u64,
}

#[derive(Debug)]
struct Entry {
    /// The scope itself: two scopes with one hash never share an answer.
    scope: AccessScope,
    /// The answer, when it was read, and the signal count it was read at.
    known: Option<(Readiness, Instant, u64)>,
    /// One look at the database per entry at a time.
    gate: Arc<tokio::sync::Mutex<()>>,
    asked: Instant,
    /// The tenant the claims of this scope served last in the queue.
    served: Option<Uuid>,
}

/// What is known about a queue as a whole.
#[derive(Debug)]
struct Whole {
    /// Whether a queued task was seen, when, and at which signal count.
    known: Option<(bool, Instant, u64)>,
    /// One look at the database per queue at a time.
    gate: Arc<tokio::sync::Mutex<()>>,
    asked: Instant,
}

/// The ready index of one engine instance.
#[domain_model]
#[derive(Debug)]
pub struct ReadyIndex {
    entries: Mutex<HashMap<Key, Entry>>,
    /// The answers for whole queues, by queue.
    queues: Mutex<HashMap<Uuid, Whole>>,
    fresh_for: Duration,
    most: usize,
}

fn key(queue_id: Uuid, scope: &AccessScope) -> Key {
    // The text of a scope is the same for equal scopes built the same way.
    // A different text for an equal scope only costs a second entry.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    format!("{scope:?}").hash(&mut hasher);
    Key {
        queue_id,
        scope: hasher.finish(),
    }
}

impl ReadyIndex {
    /// An index whose answers are good for `fresh_for`, with at most `most`
    /// entries.
    #[must_use]
    pub fn new(fresh_for: Duration, most: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            queues: Mutex::new(HashMap::new()),
            fresh_for,
            most: most.max(1),
        }
    }

    /// How long an answer is good.
    #[must_use]
    pub fn fresh_for(&self) -> Duration {
        self.fresh_for
    }

    /// The answer for the queue, if one was read at signal count
    /// `generation` and is not too old.
    #[must_use]
    pub fn look(&self, queue_id: Uuid, scope: &AccessScope, generation: u64) -> Option<Readiness> {
        self.looked(queue_id, scope, generation)
            .map(|(readiness, _)| readiness)
    }

    /// The answer for the queue as [`Self::look`] gives it, and how long it
    /// is still good.
    #[must_use]
    pub fn looked(
        &self,
        queue_id: Uuid,
        scope: &AccessScope,
        generation: u64,
    ) -> Option<(Readiness, Duration)> {
        // The key is made from the text of the scope, which can be long:
        // not under the lock.
        let key = key(queue_id, scope);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.get_mut(&key)?;
        if entry.scope != *scope {
            return None;
        }
        entry.asked = Instant::now();
        let (readiness, at, read_at) = entry.known?;
        let left = self.fresh_for.checked_sub(at.elapsed())?;
        (read_at == generation && !left.is_zero()).then_some((readiness, left))
    }

    /// Whether the queue as a whole holds a queued task, if that was read
    /// at signal count `generation` and is not too old.
    #[must_use]
    pub fn queue_has_work(&self, queue_id: Uuid, generation: u64) -> Option<bool> {
        self.queue_looked(queue_id, generation)
            .map(|(has_work, _)| has_work)
    }

    /// The answer for the queue as a whole as [`Self::queue_has_work`]
    /// gives it, and how long it is still good.
    #[must_use]
    pub fn queue_looked(&self, queue_id: Uuid, generation: u64) -> Option<(bool, Duration)> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        let whole = queues.get_mut(&queue_id)?;
        whole.asked = Instant::now();
        let (has_work, at, read_at) = whole.known?;
        let left = self.fresh_for.checked_sub(at.elapsed())?;
        (read_at == generation && !left.is_zero()).then_some((has_work, left))
    }

    /// The gate of the queue as a whole: hold it while reading the
    /// database, so that claims of all scopes that arrive together read
    /// once.
    #[must_use]
    pub fn queue_gate(&self, queue_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&Self::whole(&mut queues, self.most, queue_id).gate)
    }

    /// Records whether a read of the whole queue at signal count
    /// `generation` saw a queued task.
    pub fn note_queue(&self, queue_id: Uuid, has_work: bool, generation: u64) {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        let whole = Self::whole(&mut queues, self.most, queue_id);
        whole.known = Some((has_work, Instant::now(), generation));
    }

    fn whole(queues: &mut HashMap<Uuid, Whole>, most: usize, queue_id: Uuid) -> &mut Whole {
        if !queues.contains_key(&queue_id) && queues.len() >= most {
            // Full: the queues nobody asked about for longest go first.
            let mut by_age: Vec<(Uuid, Instant)> = queues
                .iter()
                .map(|(queue_id, whole)| (*queue_id, whole.asked))
                .collect();
            by_age.sort_by_key(|(_, asked)| *asked);
            for (old, _) in by_age.into_iter().take(most.div_ceil(8)) {
                queues.remove(&old);
            }
        }
        queues.entry(queue_id).or_insert_with(|| Whole {
            known: None,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            asked: Instant::now(),
        })
    }

    /// The gate of the entry: hold it while reading the database, so that
    /// claims that arrive together read once.
    #[must_use]
    pub fn gate(&self, queue_id: Uuid, scope: &AccessScope) -> Arc<tokio::sync::Mutex<()>> {
        let key = key(queue_id, scope);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&Self::entry(&mut entries, self.most, key, scope).gate)
    }

    /// Records what was read at signal count `generation`.
    pub fn note(&self, queue_id: Uuid, scope: &AccessScope, readiness: Readiness, generation: u64) {
        let key = key(queue_id, scope);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = Self::entry(&mut entries, self.most, key, scope);
        entry.known = Some((readiness, Instant::now(), generation));
    }

    /// The tenant the claims of this scope served last in the queue, for a
    /// `round_robin` queue: the next claim of the scope starts behind it.
    /// `None` when no such claim is remembered; the claim then starts at
    /// the first tenant.
    #[must_use]
    pub fn served(&self, queue_id: Uuid, scope: &AccessScope) -> Option<Uuid> {
        let key = key(queue_id, scope);
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.get(&key)?;
        (entry.scope == *scope).then_some(entry.served).flatten()
    }

    /// Remembers the tenant a claim of this scope served last in the queue.
    pub fn serve(&self, queue_id: Uuid, scope: &AccessScope, tenant: Uuid) {
        let key = key(queue_id, scope);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        Self::entry(&mut entries, self.most, key, scope).served = Some(tenant);
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether the index has no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn entry<'a>(
        entries: &'a mut HashMap<Key, Entry>,
        most: usize,
        key: Key,
        scope: &AccessScope,
    ) -> &'a mut Entry {
        let other_scope = entries.get(&key).is_some_and(|entry| entry.scope != *scope);
        if other_scope {
            entries.remove(&key);
        }
        if !entries.contains_key(&key) && entries.len() >= most {
            // Full: the entries nobody asked about for longest go first.
            let mut by_age: Vec<(Key, Instant)> = entries
                .iter()
                .map(|(key, entry)| (key.clone(), entry.asked))
                .collect();
            by_age.sort_by_key(|(_, asked)| *asked);
            for (old, _) in by_age.into_iter().take(most.div_ceil(8)) {
                entries.remove(&old);
            }
        }
        entries.entry(key).or_insert_with(|| Entry {
            scope: scope.clone(),
            known: None,
            gate: Arc::new(tokio::sync::Mutex::new(())),
            asked: Instant::now(),
            served: None,
        })
    }
}

#[cfg(test)]
#[path = "ready_tests.rs"]
mod ready_tests;
