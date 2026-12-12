//! The metrics without the `otel` feature: the same calls as `otel.rs`, on
//! zero-sized types, each doing nothing. The pipeline calls them
//! unconditionally and the compiler removes them; there is no meter, no
//! sampler and no commit clock.
#![allow(
    clippy::unused_self,
    clippy::unnecessary_wraps,
    reason = "a stub keeps the signatures of the methods it stands in for"
)]

use toolkit_taskward::WorkerBuilder;

use super::super::batch::Rejection;
use super::super::handler::{HandlerResult, OutboxMessage};
use super::super::types::OutboxMessageId;
use super::super::workers::vacuum::VacuumReport;
use super::Worker;

/// No metrics: nothing to record.
pub struct OutboxMetrics;

impl OutboxMetrics {
    /// No instruments.
    #[must_use]
    pub const fn new(_prefix: &str) -> Self {
        Self
    }

    /// No series for the queue.
    #[must_use]
    pub const fn register(&self, _queue: &str, _partition_ids: &[i64]) -> QueueMetrics {
        QueueMetrics
    }

    /// Every partition has the same empty series.
    #[must_use]
    pub const fn partition(&self, _partition_id: i64) -> Option<QueueMetrics> {
        Some(QueueMetrics)
    }

    /// The empty series.
    #[must_use]
    pub const fn processor_partition(&self, _partition_id: i64) -> QueueMetrics {
        QueueMetrics
    }

    /// Counts nothing.
    pub const fn worker_error(&self, _worker: Worker) {}

    /// The builder as it is: no listener to add.
    #[must_use]
    pub const fn listen<P>(&self, builder: WorkerBuilder<P>, _worker: Worker) -> WorkerBuilder<P> {
        builder
    }

    /// The builder as it is: no listener to add.
    #[must_use]
    pub const fn listen_vacuum(
        &self,
        builder: WorkerBuilder<VacuumReport>,
    ) -> WorkerBuilder<VacuumReport> {
        builder
    }
}

/// No series.
#[derive(Debug, Clone)]
pub struct QueueMetrics;

/// No clock is read when a handler call starts.
#[derive(Clone, Copy)]
pub struct CallStart;

impl QueueMetrics {
    /// Records nothing.
    pub fn sequenced(
        &self,
        _partition_id: i64,
        _first_seq: i64,
        _incoming: impl ExactSizeIterator<Item = i64>,
    ) {
    }

    /// Reads no clock.
    #[must_use]
    pub const fn call_started(&self) -> CallStart {
        CallStart
    }

    /// Records nothing.
    pub fn handler_call(
        &self,
        _started: CallStart,
        _batch: usize,
        _result: Option<&HandlerResult>,
    ) {
    }

    /// Counts nothing.
    pub const fn acked_batch(&self, _msgs: &[OutboxMessage], _result: &HandlerResult) {}

    /// Counts nothing.
    pub const fn acked_leased(
        &self,
        _msgs: &[OutboxMessage],
        _result: &HandlerResult,
        _processed: u32,
        _rejections: &[Rejection],
    ) {
    }

    /// Counts nothing.
    pub const fn lease_lost(&self) {}
}

/// Nothing to count when a wake fires.
#[derive(Default)]
pub struct Tally;

impl Tally {
    /// Nothing to count.
    #[must_use]
    pub const fn none() -> Self {
        Self
    }

    /// Nothing to count.
    #[must_use]
    pub const fn of(_queue: &QueueMetrics, _messages: usize) -> Self {
        Self
    }

    /// No runs.
    #[must_use]
    pub const fn runs(&self) -> usize {
        0
    }

    /// Nothing to add.
    pub const fn append(&mut self, _rhs: Self, _offset: usize) {}

    /// Counts nothing.
    pub const fn fire(self, _ids: &[OutboxMessageId]) {}
}
