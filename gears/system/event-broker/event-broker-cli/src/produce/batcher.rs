//! The pipe form's batching: cuts the stream of built events into batches the
//! broker accepts.

use std::time::Duration;

use event_broker_sdk::{EventV1, GtsTypeId};

use crate::produce::type_directory::BatchKey;

/// One event with the number of the pipe line it was read from.
#[derive(Debug)]
pub struct NumberedEvent {
    /// The line the event was read from.
    pub line: u64,
    /// The built event.
    pub event: EventV1,
}

/// One closed batch: its events in line order and the line range they came
/// from.
#[derive(Debug)]
pub struct Batch {
    events: Vec<EventV1>,
    first_line: u64,
    last_line: u64,
}

impl Batch {
    /// The batch's events, ready for one `publish_batch` call.
    #[must_use]
    pub fn events(&self) -> &[EventV1] {
        &self.events
    }

    /// The line the batch's first event came from.
    #[must_use]
    pub fn first_line(&self) -> u64 {
        self.first_line
    }

    /// The line the batch's last event came from.
    #[must_use]
    pub fn last_line(&self) -> u64 {
        self.last_line
    }
}

/// Cuts a stream of events into batches the broker accepts: at most
/// [`Batcher::MAX_EVENTS`] events and [`Batcher::MAX_BATCH_ENCODED_BYTES`]
/// encoded bytes per batch, one [`BatchKey`] per batch, and at most
/// [`Batcher::LINGER`] from an open batch's first event.
#[derive(Debug)]
pub struct Batcher {
    open: Vec<NumberedEvent>,
    key: BatchKey,
    encoded_bytes: usize,
    /// When the open batch's first event arrived; read only while a batch is
    /// open.
    opened_at: tokio::time::Instant,
}

impl Default for Batcher {
    fn default() -> Self {
        Self::new()
    }
}

impl Batcher {
    /// The most events one batch may carry: the broker's `max_size`
    /// (`gears/system/event-broker/event-broker/src/config/model.rs:375`).
    pub const MAX_EVENTS: usize = 100;

    /// The most encoded bytes one batch request may carry: the broker's
    /// `max_payload_bytes`
    /// (`gears/system/event-broker/event-broker/src/config/model.rs:376`).
    pub const MAX_BATCH_ENCODED_BYTES: usize = 1_048_576;

    /// How long an open batch waits for more events before it goes out,
    /// measured from its first event, so a steady stream cannot hold one
    /// batch open.
    pub const LINGER: Duration = Duration::from_millis(100);

    /// An empty batcher.
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: Vec::new(),
            // Never read: `push` sets the key before a batch opens, and the
            // cut rules read it only on a non-empty batch.
            key: BatchKey::Unresolved(GtsTypeId::new("")),
            encoded_bytes: 0,
            opened_at: tokio::time::Instant::now(),
        }
    }

    /// Adds one event; returns the batch it closed, if any. A batch closes
    /// before an event whose [`BatchKey`] differs from the open batch's key,
    /// before the 101st event, and before the open batch's encoded bytes plus
    /// this event's would pass [`MAX_BATCH_ENCODED_BYTES`].
    pub fn push(&mut self, key: BatchKey, event: NumberedEvent) -> Option<Batch> {
        // `data` is part of the encoded event, so this measure keeps the
        // request body under the broker's limit. An event that cannot be
        // measured (no `serde_json::Value` payload can) takes the whole
        // budget and so goes out alone.
        let size = event.event.encoded_len().unwrap_or(usize::MAX);
        let closed = if !self.open.is_empty()
            && (self.key != key
                || self.open.len() >= Self::MAX_EVENTS
                || self.encoded_bytes.saturating_add(size) > Self::MAX_BATCH_ENCODED_BYTES)
        {
            self.close()
        } else {
            None
        };
        if self.open.is_empty() {
            self.key = key;
            self.opened_at = tokio::time::Instant::now();
            self.encoded_bytes = 0;
        }
        self.encoded_bytes = self.encoded_bytes.saturating_add(size);
        self.open.push(event);
        closed
    }

    /// The instant the open batch must go out: its first event's arrival plus
    /// [`Batcher::LINGER`]; `None` while no batch is open.
    #[must_use]
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        if self.open.is_empty() {
            return None;
        }
        Some(self.opened_at + Self::LINGER)
    }

    /// Closes the open batch for the run's end: `None` when no batch is open.
    pub fn flush(&mut self) -> Option<Batch> {
        self.close()
    }

    /// Closes the open batch; `None` when it is empty.
    fn close(&mut self) -> Option<Batch> {
        let events = std::mem::take(&mut self.open);
        let first_line = events.first()?.line;
        let last_line = events.last()?.line;
        Some(Batch {
            events: events.into_iter().map(|numbered| numbered.event).collect(),
            first_line,
            last_line,
        })
    }
}

#[cfg(test)]
#[path = "batcher_tests.rs"]
mod tests;
