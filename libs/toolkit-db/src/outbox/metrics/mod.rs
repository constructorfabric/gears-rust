//! OpenTelemetry metrics of the outbox pipeline.
//!
//! With the `otel` feature, every outbox records them, with no code in the
//! gear that uses it: the instruments come from the global meter provider (OTLP
//! in a gear) unless the builder is given a meter, and with no provider
//! installed every instrument is a no-op. Without the feature the outbox
//! records nothing: its metrics are a zero-sized stub, it runs no gauge sampler
//! and keeps no commit clock. The toolkit's `otel` feature turns this one on.
//!
//! The names and attribute keys below are always compiled, so a dashboard or a
//! test can name them without the feature. They follow the toolkit's
//! OpenTelemetry style: dotted names, counters without a `_total` suffix
//! (a Prometheus exporter adds it), UCUM units. The attribute keys are plain
//! words rather than `messaging.*` keys: an outbox is not a messaging system's
//! client, and the keys are the agreed dashboard labels. Every attribute is a
//! closed set: [`attr::OUTBOX`] is the table prefix, [`attr::QUEUE`] a
//! registered queue or `_unregistered`, and the others take the values in their modules. No
//! partition, message, tenant or payload value is ever an attribute.
//!
//! The outbox README lists what each metric means, its cost and its series
//! budget.

#[cfg(feature = "otel")]
mod otel;
#[cfg(feature = "otel")]
pub(crate) use otel::{GaugeSampler, OutboxMetrics, QueueMetrics, Tally};

#[cfg(not(feature = "otel"))]
mod off;
#[cfg(not(feature = "otel"))]
pub(crate) use off::{OutboxMetrics, QueueMetrics, Tally};

/// Instrumentation scope of the outbox's default meter: the crate's package
/// name.
pub const SCOPE: &str = "cf-gears-toolkit-db";

/// Instrument names.
pub mod names {
    /// Messages enqueued, counted at their commit: by the toolkit transaction
    /// that commits them, or when a live wake fires. By
    /// [`OUTBOX`](super::attr::OUTBOX) and [`QUEUE`](super::attr::QUEUE).
    /// Counter, `{message}`.
    pub const ENQUEUED: &str = "toolkit.outbox.enqueued";
    /// Messages whose handler outcome committed, by queue and
    /// [`RESULT`](super::attr::RESULT). Counter, `{message}`.
    pub const HANDLED: &str = "toolkit.outbox.handled";
    /// Messages moved to the dead-letter table, by queue. Counter,
    /// `{message}`.
    pub const DEAD_LETTERED: &str = "toolkit.outbox.dead_lettered";
    /// Leases that expired before the ack and that another processor took, by
    /// queue. Counter, `{lease}`.
    pub const LEASE_LOST: &str = "toolkit.outbox.lease_lost";
    /// Failed passes of a background worker, by
    /// [`WORKER`](super::attr::WORKER). Counter, `{error}`.
    pub const WORKER_ERRORS: &str = "toolkit.outbox.worker_errors";
    /// Lag samples that had no commit stamp, by queue and
    /// [`LAG`](super::attr::LAG). Counter, `{sample}`.
    pub const LAG_UNSTAMPED: &str = "toolkit.outbox.lag_unstamped";
    /// Handled messages that the vacuum deleted, by
    /// [`OUTBOX`](super::attr::OUTBOX). Counter, `{message}`.
    pub const VACUUMED: &str = "toolkit.outbox.vacuumed";
    /// From the commit of an enqueue to the commit of the handler's `ok`, by
    /// queue and [`CLOCK`](super::attr::CLOCK). Histogram, `s`.
    pub const DELIVERY_LAG: &str = "toolkit.outbox.delivery_lag";
    /// From the commit of an enqueue to the commit of its sequence number, by
    /// queue. Histogram, `s`.
    pub const SEQUENCING_LAG: &str = "toolkit.outbox.sequencing_lag";
    /// One handler call, by queue and [`RESULT`](super::attr::RESULT).
    /// Histogram, `s`.
    pub const HANDLER_DURATION: &str = "toolkit.outbox.handler_duration";
    /// Messages handed to one handler call, by queue. Histogram, `{message}`.
    pub const BATCH_SIZE: &str = "toolkit.outbox.batch_size";
    /// Messages that wait in a stage, capped, by queue and
    /// [`STAGE`](super::attr::STAGE). Gauge, `{message}`.
    pub const PENDING: &str = "toolkit.outbox.pending";
    /// How long the oldest message of a stage has waited in it, by queue and
    /// stage. Gauge, `s`.
    pub const OLDEST_PENDING_AGE: &str = "toolkit.outbox.oldest_pending_age";
    /// Open dead letters, capped, by queue. Gauge, `{message}`.
    pub const DEAD_LETTERS: &str = "toolkit.outbox.dead_letters";
    /// How long ago the oldest open dead letter failed, by queue. Gauge, `s`.
    pub const OLDEST_DEAD_LETTER_AGE: &str = "toolkit.outbox.oldest_dead_letter_age";
    /// Partitions whose next message waits for a retry, by queue. Gauge,
    /// `{partition}`.
    pub const RETRYING_PARTITIONS: &str = "toolkit.outbox.retrying_partitions";
    /// How long the oldest message that waits for a retry has been sequenced,
    /// by queue. Gauge, `s`.
    pub const OLDEST_RETRY_AGE: &str = "toolkit.outbox.oldest_retry_age";
}

/// Attribute keys, and the values of the closed ones.
pub mod attr {
    /// The outbox's table prefix, so two gears' queues of one name stay apart.
    pub const OUTBOX: &str = "outbox";
    /// The registered queue name; `_unregistered` for a partition whose queue
    /// this instance did not register.
    pub const QUEUE: &str = "queue";
    /// What the handler answered (see [`result`]).
    pub const RESULT: &str = "result";
    /// Where a pending message waits (see [`stage`]).
    pub const STAGE: &str = "stage";
    /// Which background worker failed (see [`worker`]).
    pub const WORKER: &str = "worker";
    /// Which lag a sample without a commit stamp belongs to (see [`lag`]).
    pub const LAG: &str = "lag";
    /// Which clock a delivery lag starts from (see [`clock`]).
    pub const CLOCK: &str = "clock";

    /// Values of [`RESULT`].
    pub mod result {
        /// Handled.
        pub const OK: &str = "ok";
        /// Delivered again later.
        pub const RETRY: &str = "retry";
        /// Dead-lettered.
        pub const REJECT: &str = "reject";
    }

    /// Values of [`STAGE`].
    pub mod stage {
        /// Enqueued, not yet sequenced.
        pub const INCOMING: &str = "incoming";
        /// Sequenced, not yet handled.
        pub const OUTGOING: &str = "outgoing";
    }

    /// Values of [`WORKER`].
    pub mod worker {
        /// Gives enqueued messages their sequence numbers.
        pub const SEQUENCER: &str = "sequencer";
        /// Runs one partition's handler.
        pub const PROCESSOR: &str = "processor";
        /// Deletes handled messages.
        pub const VACUUM: &str = "vacuum";
        /// Finds partitions that no wake reported.
        pub const RECONCILER: &str = "reconciler";
        /// Delivers trace completions.
        pub const NOTIFIER: &str = "notifier";
        /// Reports traces whose batch is retrying.
        pub const RETRY_REPORTER: &str = "retry_reporter";
        /// Collects finished traces.
        pub const TRACE_SWEEPER: &str = "trace_sweeper";
        /// Samples the gauges.
        pub const SAMPLER: &str = "sampler";
    }

    /// Values of [`LAG`].
    pub mod lag {
        /// [`SEQUENCING_LAG`](crate::outbox::metrics::names::SEQUENCING_LAG).
        pub const SEQUENCING: &str = "sequencing";
        /// [`DELIVERY_LAG`](crate::outbox::metrics::names::DELIVERY_LAG).
        pub const DELIVERY: &str = "delivery";
    }

    /// Values of [`CLOCK`].
    pub mod clock {
        /// The commit stamp, on the clock of the instance that handled the
        /// message: it enqueued and sequenced the message too.
        pub const COMMIT: &str = "commit";
        /// The row's `created_at`, on the database's clock: this instance had
        /// no commit stamp for the message.
        pub const ROW: &str = "row";
    }
}

/// The outbox's background workers, as [`attr::WORKER`] reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "otel"),
    allow(dead_code, reason = "without metrics there is no sampler to name")
)]
pub(crate) enum Worker {
    /// Moves incoming messages to their partitions' sequences.
    Sequencer,
    /// Hands a partition's messages to the handler.
    Processor,
    /// Removes processed messages and their bodies.
    Vacuum,
    /// Finds partitions with work that no wake reported.
    Reconciler,
    /// Turns database notifications into wakes.
    Notifier,
    /// Reports the partitions that wait for a retry.
    RetryReporter,
    /// Ends the traces of handled messages.
    TraceSweeper,
    /// Reads the gauges from the database.
    Sampler,
}
