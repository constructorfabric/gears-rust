//! The in-memory positions of one `consume` run.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use event_broker_sdk::CommitOffset;
use event_broker_sdk::ConsumerGroupId;
use event_broker_sdk::GtsInstanceId;
use event_broker_sdk::OffsetManagerError;
use event_broker_sdk::OffsetStore;
use event_broker_sdk::Position;
use event_broker_sdk::Sequence;

/// One committed offset, keyed by its consumer group, its topic and the
/// partition.
type CommittedOffsets = HashMap<(ConsumerGroupId, GtsInstanceId, u32), Sequence>;

/// One run's positions, in memory only: answers each assigned partition's
/// start position and remembers the last committed offset, so a re-join
/// after a stream fault resumes where the run stopped. One consumer group
/// per run, so the committed positions are keyed by `(topic, partition)`
/// alone. Nothing is written to disk.
#[derive(Debug)]
pub struct RunOffsets {
    base: Position,
    from_entries: HashMap<(GtsInstanceId, u32), Sequence>,
    committed: Mutex<CommittedOffsets>,
}

impl RunOffsets {
    /// The positions of one run: `base` for partitions with no entry, and
    /// `entries` (from `--from P:N`) for their partitions.
    #[must_use]
    pub fn new(
        base: Position,
        entries: impl IntoIterator<Item = ((GtsInstanceId, u32), Sequence)>,
    ) -> Self {
        Self {
            base,
            from_entries: entries.into_iter().collect(),
            committed: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl OffsetStore for RunOffsets {
    async fn load_position(
        &self,
        group: &ConsumerGroupId,
        topic: &GtsInstanceId,
        partition: u32,
    ) -> Result<Position, OffsetManagerError> {
        let guard = self
            .committed
            .lock()
            .map_err(|_| OffsetManagerError::Internal("mutex poisoned".to_owned()))?;
        if let Some(&stored) = guard.get(&(*group, topic.clone(), partition)) {
            return Ok(Position::Exact(stored));
        }
        drop(guard);
        if let Some(&offset) = self.from_entries.get(&(topic.clone(), partition)) {
            return Ok(Position::Exact(offset));
        }
        Ok(self.base.clone())
    }
}

#[async_trait]
impl CommitOffset for RunOffsets {
    async fn commit(
        &self,
        group: &ConsumerGroupId,
        topic: &GtsInstanceId,
        partition: u32,
        offset: Sequence,
    ) -> Result<(), OffsetManagerError> {
        let mut guard = self
            .committed
            .lock()
            .map_err(|_| OffsetManagerError::Internal("mutex poisoned".to_owned()))?;
        let entry = guard
            .entry((*group, topic.clone(), partition))
            .or_insert(Sequence::NONE);
        *entry = (*entry).max(offset);
        Ok(())
    }
}

#[cfg(test)]
#[path = "run_offsets_tests.rs"]
mod tests;
