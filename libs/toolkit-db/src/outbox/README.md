# Transactional Outbox

Reliable async message production with per-partition ordering guarantees.
Supports PostgreSQL, MySQL/MariaDB, and SQLite.

Four-stage pipeline: enqueue (inside your transaction, then flush the returned
handle after commit) -> sequencer (assigns per-partition sequence numbers) ->
processor (calls your handler) -> vacuum (GC). Two processing modes: transactional (exactly-once) and
leased (at-least-once with lease-based locking and framework-managed
cancellation).

## Usage

Default usage keeps the existing `toolkit_outbox_*` tables:

```rust
run_migrations_for_testing(&db, outbox_migrations()).await?;

let handle = Outbox::builder(db)
    .queue("orders", Partitions::of(4))
    .leased(OrderHandler { client })
    .start().await?;
```

### Custom table prefix

Use the same prefix for migrations and the runtime builder. The prefix creates
a complete independent table family by appending fixed suffixes such as
`_body`, `_partitions`, `_incoming`, `_outgoing`, and `_dead_letters`.

```rust
run_migrations_for_testing(
    &db,
    outbox_migrations_with_prefix("mini_chat_outbox")?,
).await?;

let handle = Outbox::builder(db)
    .table_prefix("mini_chat_outbox")?
    .queue("orders", Partitions::of(4))
    .leased(OrderHandler { client })
    .start().await?;
```

Changing the prefix points the outbox at a different table family. It does not
rename tables or move existing rows. To move data between prefixes, drain or
migrate the rows explicitly.

Prefixes are validated before SQL is generated: they must be non-empty ASCII
identifiers, start with a letter, contain only letters, digits, and underscores,
and stay short enough that derived table and index names fit common backend
identifier limits. Schema-qualified input such as `public.outbox`, quoting,
spaces, semicolons, and other punctuation are rejected. Table and index names
are SQL identifiers, so they cannot be bound as query parameters; only validated
identifiers are interpolated, while queue names, payloads, partition IDs, lease
IDs, limits, and filters remain SQL parameters.

At runtime, the validated table names and detected backend are compiled once
into an internal `OutboxStatements` catalog. Fixed-shape SQL is reused from that
catalog instead of being rebuilt through default table-name replacement on every
operation. Dynamic SQL is still built for runtime-cardinality cases such as
multi-row inserts and `IN (...)` lists.

Queue registration initializes metadata atomically. On PostgreSQL, MySQL and
MariaDB its transaction uses `READ COMMITTED` so active processors cannot leave
it reading an old repeatable-read snapshot. This applies only to registration, not to the
connection's default isolation. When binary logging is enabled on MySQL or
MariaDB, configure `ROW` or `MIXED`; statement-only logging does not support
these read-committed writes.

For MySQL, migrations also create `<prefix>_body_id_sequence` and
`<prefix>_incoming_id_sequence`. Batch enqueue reserves body IDs first and
incoming IDs second by locking the singleton row with `SELECT ... FOR UPDATE`,
advancing `next_id`, then inserting rows with explicit IDs. On MySQL-compatible
clusters such as Percona XtraDB Cluster/Galera, retry the whole transaction on
deadlock, serialization, or certification-conflict errors.

### Single-message handler (leased)

```rust
struct OrderHandler {
    client: HttpClient,
}

#[async_trait]
impl LeasedMessageHandler for OrderHandler {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        let order: Order = match serde_json::from_slice(&msg.payload) {
            Ok(o) => o,
            Err(e) => return MessageResult::Reject(format!("bad payload: {e}")),
        };
        match self.client.post(&warehouse_url).json(&order).send().await {
            Ok(resp) if resp.status().is_success() => MessageResult::Ok,
            Ok(_) | Err(_) => MessageResult::Retry,
        }
    }
}

let handle = Outbox::builder(db)
.profile(OutboxProfile::low_latency())
.queue("orders", Partitions::of(4))
.leased(OrderHandler { client })
.start().await?;
```

### Transactional handler (exactly-once with DB writes)

```rust
struct AuditHandler;

#[async_trait]
impl TransactionalMessageHandler for AuditHandler {
    async fn handle(
        &self,
        txn: &dyn ConnectionTrait,
        msg: &OutboxMessage,
        _cancel: CancellationToken,
    ) -> HandlerResult {
        // DB writes here are atomic with the ack
        if let Err(e) = audit_log::ActiveModel { payload: Set(msg.payload.clone()), .. }
            .insert(txn).await
        {
            return HandlerResult::Retry { reason: format!("insert failed: {e}") };
        }
        HandlerResult::Success
    }
}

let handle = Outbox::builder(db)
.queue("audit", Partitions::of(2))
.transactional(AuditHandler)
.start().await?;
```

### Enqueue (inside a business transaction)

A submission is built, not constructed as a literal: everything checkable
without the database is checked while it is built, so a rejected submission has
issued no statement.

Enqueue is atomic with your business logic, but it does **not** wake the
sequencer on its own: it returns a `Wake` that must be flushed *after*
the transaction commits. `outbox::in_transaction` owns that contract — it runs
the closure in a transaction and flushes the handle only if the commit succeeds,
so no call site holds a handle across the commit boundary:

```rust
let outbox = handle.outbox();

// Enqueue inside the closure and hand the resulting handle back; in_transaction
// flushes it after the commit. Several enqueues in one unit of work combine
// with `+=` into a single handle.
outbox::in_transaction(&db, |txn| Box::pin(async move {
    let mut pending = outbox.enqueue(txn, Record::to("orders", partition)
        .payload(payload, "application/json")
        .build()?).await?;

    // A batch states the queue and the payload type once:
    wake += outbox.enqueue_batch(txn, Records::to("orders")
        .payload_type("application/json")
        .push(0, first)
        .push(1, second)
        .push_with_type(2, legacy, "application/vnd.legacy+json")
        .build()?).await?;

    Ok(((), wake))
})).await?;
```

A batch is all-or-nothing: one entity that breaks a rule rejects the whole
submission, and nothing is written.

### Multi-queue with tuning

```rust
let handle = Outbox::builder(db)
.profile(OutboxProfile::high_throughput())
.sequencer_tuning(WorkerTuning::sequencer_high_throughput().batch_size(500))
.vacuum_tuning(WorkerTuning::vacuum().idle_interval(Duration::from_secs(300)))
.queue("orders", Partitions::of(16))
.leased(OrderHandler { client: client.clone() })
.queue("notifications", Partitions::of(4))
.leased(NotifyHandler { client })
.lease(LeaseConfig {
duration: Duration::from_secs(60),
headroom: Duration::from_secs(5),
})
.start().await?;

// Graceful shutdown
handle.stop().await;
```

---

## Traces: being told when a batch is done

Submit a batch under a trace, and the outbox tells you once every entity in it
has reached a terminal state - handler success or permanent rejection. The
batch is the unit: you are told once, not per message.

```rust
// Subscribe before the transaction commits. A completion cannot precede that
// commit, so registering first means nothing can be missed.
let waiting = outbox.subscribe("import-2026-09-08")?;

// in_transaction flushes after the commit, so the sequencer wakes promptly -
// otherwise completion would wait on the cold reconciler.
outbox::in_transaction(&db, |txn| Box::pin(async move {
    orders_repo.insert(txn, &orders).await?;
    let pending = outbox.enqueue_batch(txn, Records::to("orders")
        .payload_type("application/json")
        .trace("import-2026-09-08")
        .push(0, first)
        .push(1, second)
        .build()?).await?;
    Ok(((), wake))
})).await?;

match waiting.completion().await {
    Some(outcome) if outcome.is_clean() => info!(entities = outcome.entities, "all delivered"),
    Some(outcome) => warn!(failures = outcome.failures, "batch finished with failures"),
    // This process can no longer answer - it was stopped, for instance.
    // The trace row still can; see `trace_status` below.
    None => {}
}
```

Dropping the subscription releases it and issues no statement. A trace is
optional per submission: a batch that names none records nothing and costs
nothing.

The trace is your own id and must be unique per batch - use a UUID or similar.
The outbox does not detect or resolve collisions: if two live batches share a
trace, completion delivery and retry reporting cannot tell them apart, so one
batch finishing can resolve the other's subscriber. Keeping traces unique is the
caller's responsibility.

### The completion goes to the instance that submitted it

Any instance may process the work, because partitions are leased rather than
owned. Only the instance that submitted the batch is told. Two marks make that
work, with two different owners:

| mark | who sets it | means |
|---|---|---|
| `completed_at` | whichever instance acks the last entity | the work is done |
| `notified_at` | only the submitting instance | you have been told |

When the submitting instance is also the one that finishes the work - the
common case, and every single-instance deployment - the ack delivers the
completion itself and no notification query runs at all. Otherwise the
submitter collects it, and an instance with nothing outstanding issues no query
either.

There is nothing to configure for this. Each running outbox generates its own
identity, which only has to be unique among *running* processes: a restarted
process holds no subscription for a completion to be delivered to, so a stable
name would buy nothing. Mail addressed to a process that is gone is collected
by the sweep, and a restarted process asks `trace_status` instead.

### Being told when a batch is stuck

A subscription is one channel of state: `InFlight`, `Retrying` while a handler
keeps failing one entity, and finally `Completed`. `completion()` awaits just
the result; `next()` yields every change, so you hear about retries while the
batch is in flight:

```rust
let mut sub = outbox.subscribe("import-2026-09-08")?;
while let Some(state) = sub.next().await {
    match state {
        TraceState::Retrying { attempts, last_error, .. } =>
            warn!(attempts, error = ?last_error, "import is stuck"),
        TraceState::Completed(outcome) => { handle(outcome); break; }
        TraceState::InFlight => {} // moving again
    }
}
```

Or hand a callback to `watch_trace` (completion only) or `watch_trace_events`
(every state); both run on a spawned task and return a `TraceWatch` guard that
stops the watch when dropped:

```rust
let _guard = outbox.watch_trace("import-2026-09-08", |outcome| match outcome {
    Some(o) if o.is_clean() => info!("done"),
    Some(o)                 => warn!(failures = o.failures, "done with failures"),
    None                    => { /* process gone; read trace_status */ }
})?;
```

The outbox decides nothing about what a retry means, which is the point - a
batch retrying for ten seconds against a rate-limited API is healthy, and the
same batch retrying for an hour is not.

Following state changes is what makes an instance look for retries. A caller
that only awaits the completion never does, and an instance whose callers all do
that issues no retry query at all.

### Asking instead of waiting

The trace row outlives both the messages it describes and the process that
submitted them, so it is also the durable answer after a restart:

```rust
if let Some(status) = outbox.trace_status(&conn, "import-2026-09-08").await? {
    if status.is_retrying() {
        // A batch stuck retrying rather than merely slow: `attempts`,
        // `retrying_since` and `last_error` say why and for how long.
        warn!(attempts = status.attempts, since = ?status.retrying_since, "import stuck");
    }
}
```

`retrying_since` keeps the *first* retry time rather than the latest attempt, so
what you read is how long it has been stuck. Progress clears it.

Which entities failed is answerable too: a dead letter carries the trace it
belonged to, so the failures of one batch can be listed without deserializing
any payload.

### Trace rows are collected when they are finished

The sweep reads **one table**: liveness comes from the trace row's own fields,
so a five-minute background sweep never touches the body or dead-letter tables.

| condition | action |
|---|---|
| delivered, no failures, past `retention` | collected |
| completed but never collected, past `orphan_after` | collected: the owner is evidently gone |
| delivered **with** failures, past `leftover_after` | collected: a dead letter outlives the delivery it failed, so its trace has to outlive the dead letter |
| never completed, past `leftover_after` | collected |

The last rule is worth knowing about: a trace whose handler has been retrying
for longer than `leftover_after` is collected even though its messages still
exist, and `trace_status` then answers `None` for it. The window is seven days
by default, so this means a handler that has made no progress for a week. The
messages themselves are untouched - only the notification aid is.

## Metrics

With the `otel` feature of `toolkit-db`, every outbox records OpenTelemetry
metrics. The toolkit's own `otel` feature turns this feature on, so a gear
needs no code for them: `start()` takes the global meter provider, which the
gear's telemetry setup installs (OTLP). With no provider installed, or with
`opentelemetry.metrics.enabled = false`, every instrument is a no-op and the
outbox runs no gauge query. To send the metrics to a different provider, give
the builder a meter:

```rust
let handle = Outbox::builder(db)
    .meter(provider.meter("orders"))            // default: the global provider
    .gauge_interval(Duration::from_secs(30))    // default 30s, at least 1s; Duration::ZERO = no gauges
    .queue("orders", Partitions::of(4))
    .leased(OrderHandler { client })
    .start().await?;
```

Without the feature, the outbox records nothing. It runs no gauge sampler and
keeps no commit clock, and the builder has no `meter()` method.
`gauge_interval()` is still there, and does nothing.

**Set up telemetry before `start()`.** `start()` reads the global meter
provider once. A provider that is installed after `start()` does not get the
outbox's metrics. The toolkit's bootstrap installs the provider before the
gears start.

The default meter's instrumentation scope is `cf-gears-toolkit-db`. The names
follow the toolkit's OpenTelemetry style: dotted, counters without `_total`,
UCUM units. The Prometheus column shows the name that an OTLP-to-Prometheus
translation gives (it adds `_total` to counters and the unit suffix
`_seconds`). The names, the label keys and the closed label values are
constants in `toolkit_db::outbox::metrics` (`SCOPE`, `names`, `attr`). The
label keys are plain words, not `messaging.*` keys: an outbox is not the client
of a messaging system, and these are the agreed dashboard labels.

### Labels

All labels are closed sets. No partition, message, tenant or payload value is
ever a label.

| label | values |
|---|---|
| `outbox` | the table prefix, `toolkit_outbox` by default |
| `queue` | a registered queue name |
| `result` | `ok`, `retry`, `reject` |
| `stage` | `incoming` (not yet sequenced), `outgoing` (sequenced, not yet handled) |
| `worker` | `sequencer`, `processor`, `vacuum`, `reconciler`, `notifier`, `retry_reporter`, `trace_sweeper`, `sampler` |
| `lag` | `sequencing`, `delivery` |

**Series budget.** One queue makes at most 99 Prometheus series on each
instance: 8 counter series, 83 histogram series (two lags with 14 series each,
`handler_duration` with 3 × 14 and `batch_size` with 13) and 8 gauge series.
Each outbox adds at most 8 `worker_errors` series. For example, 5 queues on 3
instances make at most 5 × 99 × 3 + 8 × 3 = 1,509 series.

### Counters and histograms

These are always recorded. An update is one lookup in the queue's cached series
and one instrument call. The lags also keep a commit stamp per message (see
below).

| OpenTelemetry name | Prometheus name | type, unit | labels | meaning |
|---|---|---|---|---|
| `toolkit.outbox.enqueued` | `toolkit_outbox_enqueued_total` | counter, messages | `outbox`, `queue` | Messages enqueued, counted on the instance that fires the wake, when it fires after the commit. A wake that is discarded is not counted. |
| `toolkit.outbox.handled` | `toolkit_outbox_handled_total` | counter, messages | `outbox`, `queue`, `result` | Messages whose handler outcome committed, counted on the instance that handled them. In a leased batch, each message counts separately: a message rejected inside a batch counts as `reject`, and the messages before it count as `ok`. A retried batch counts every retried message once per attempt. |
| `toolkit.outbox.dead_lettered` | `toolkit_outbox_dead_lettered_total` | counter, messages | `outbox`, `queue` | Messages moved to the dead-letter table. |
| `toolkit.outbox.lease_lost` | `toolkit_outbox_lease_lost_total` | counter, leases | `outbox`, `queue` | Leases that expired before the ack. Their batch is delivered again. |
| `toolkit.outbox.worker_errors` | `toolkit_outbox_worker_errors_total` | counter, errors | `outbox`, `worker` | Failed passes of a background worker, and the failures that a worker logs and absorbs: a sequencer partition, a reconciler discovery, a partition that a vacuum pass cannot drain, a queue that a gauge sample cannot read. Each failure counts once. |
| `toolkit.outbox.lag_unstamped` | `toolkit_outbox_lag_unstamped_total` | counter, samples | `outbox`, `queue`, `lag` | Messages that had no commit stamp: for `sequencing`, a message that got no sequencing lag; for `delivery`, a delivery lag measured from the row's timestamp. |
| `toolkit.outbox.delivery_lag` | `toolkit_outbox_delivery_lag_seconds` | histogram, s | `outbox`, `queue` | From the commit of the enqueue to the commit of the handler's `ok`. One value per message. |
| `toolkit.outbox.sequencing_lag` | `toolkit_outbox_sequencing_lag_seconds` | histogram, s | `outbox`, `queue` | From the commit of the enqueue to the commit of its sequence number. Only for messages with a commit stamp. |
| `toolkit.outbox.handler_duration` | `toolkit_outbox_handler_duration_seconds` | histogram, s | `outbox`, `queue`, `result` | One handler call. `result` is what the call answered, recorded before its ack commits; the ack can still fail or lose its lease. A call that is dropped at the lease deadline or at shutdown counts as `retry`. |
| `toolkit.outbox.batch_size` | `toolkit_outbox_batch_size` | histogram, messages | `outbox`, `queue` | Messages given to one handler call. |

The lag and duration buckets are 5 ms, 25 ms, 100 ms, 250 ms, 500 ms, 1 s,
2.5 s, 10 s, 1 min, 5 min and 1 h. The batch-size buckets are 1, 2, 5, 10, 25,
50, 100, 250, 500 and 1000.

**Do not alert on `enqueued` minus `handled`.** Each instance counts the
messages it enqueued and the messages it handled, and these are often not the
same messages. A retried message also counts once per attempt. So the
difference can be negative, on one instance or in a short window. To see a
backlog, use the `pending` gauges.

**Where the lags start.** The database has no portable commit timestamp: a
row's default timestamp is the time of the write, or of the start of its
transaction. The lags therefore start at the instant `Wake::fire()` reports the
commit, which is after the commit by the wake's contract. Call `fire()` right
after the commit. The outbox keeps that instant in memory, as a commit stamp,
until the message is handled. Each queue has its own clock of at most 14,336
stamps (about 0.5 MB when full); the oldest stamps are dropped first.

A message has no stamp when:

- another instance enqueued it, or sequenced it,
- the process restarted after the enqueue,
- its stamp was dropped, because more than about 7,000 to 14,000 newer messages
  of its queue were waiting behind it,
- its wake fired only after the sequencer had taken it (another wake or the
  reconciler woke the sequencer first),
- no metrics collection had run yet: the clock starts with the first
  collection, so with a no-op provider it never runs.

Such a message gets no sequencing lag. Its delivery lag starts at the row's
`created_at`: the time of the write on MySQL and SQLite, and the start of the
enqueuing transaction on PostgreSQL, so it includes the rest of that
transaction. The value compares the database's clock with this process's
clock, so clock skew changes it, and a negative value is recorded as 0. Both
cases count in `lag_unstamped`. So a high `lag_unstamped{lag="sequencing"}`
rate means that the sequencing lag histogram does not show the slowest
messages.

### Gauges

A sampler worker reads the gauges from the database. It wakes every
`gauge_interval` (default 30 s, at least 1 s), after a first delay of up to a
tenth of it, so that instances that start together do not sample together. It
queries the database only when a metrics collection read the gauges after its
last sample. A no-op provider never collects, so it causes no query. Set
`gauge_interval(Duration::ZERO)` to turn the sampler off: then there are no
gauge queries and no gauge series.

| OpenTelemetry name | Prometheus name | type, unit | labels | meaning |
|---|---|---|---|---|
| `toolkit.outbox.pending` | `toolkit_outbox_pending` | gauge, messages | `outbox`, `queue`, `stage` | Messages that wait in the stage. `incoming` is capped at 10,000; `outgoing` is exact. |
| `toolkit.outbox.oldest_pending_age` | `toolkit_outbox_oldest_pending_age_seconds` | gauge, s | `outbox`, `queue`, `stage` | How long the oldest message of the stage has waited in it: from its write for `incoming`, from its sequencing for `outgoing`. 0 when the stage is empty. |
| `toolkit.outbox.dead_letters` | `toolkit_outbox_dead_letters` | gauge, messages | `outbox`, `queue` | Open dead letters (`pending` or `reprocessing`). Capped at 10,000. |
| `toolkit.outbox.oldest_dead_letter_age` | `toolkit_outbox_oldest_dead_letter_age_seconds` | gauge, s | `outbox`, `queue` | Time since the oldest open dead letter failed. 0 when there is none. A replay that fails again sets a new failure time, so the age starts again. |
| `toolkit.outbox.retrying_partitions` | `toolkit_outbox_retrying_partitions` | gauge, partitions | `outbox`, `queue` | Partitions whose next message has a recorded failure and waits for a retry. |
| `toolkit.outbox.oldest_retry_age` | `toolkit_outbox_oldest_retry_age_seconds` | gauge, s | `outbox`, `queue` | Time since the oldest message that waits for a retry was sequenced. 0 when nothing retries. |

**Aggregate the gauges with `max`, not `sum`.** Every instance samples the same
tables and reports the same values, for example
`max by (outbox, queue, stage) (toolkit_outbox_pending)`. The counters and
histograms are per instance, so add them up as usual.

**Counts.** A capped count that reaches the cap reports the cap (10,000), so a
value of 10,000 means "10,000 or more". The count reads the entries of the
queue's partitions in the partition index and stops at the cap. So it does not
read the rest of the backlog, and a queue with few rows does not read the
backlog of another queue. The `outgoing` count is exact and reads no message:
sequence numbers have no gaps, so it is each partition's last sequence number
less its processor's cursor.

**Ages.** An age is the oldest row of each partition, read from the first entry
of an index on that partition, with one probe per partition.

**Query plans.** The statistics of a table where one partition holds the
backlog can lead a planner to a table scan, or to an index that does not start
with the partition, and that walks the backlog. To prevent this, the gauge
queries name the partition index on MySQL (`FORCE INDEX`) and on SQLite
(`INDEXED BY`). PostgreSQL has no index hints, so there each query takes a
range of the partition and orders by the index columns: no other index gives
that order, and an ordered index scan stops at the limit. A test takes the
statistics and then checks the plans on the three databases, for a queue with a
backlog and for an idle queue beside it.

**Time resolution.** On PostgreSQL and MySQL the timestamps have
microseconds. On SQLite they have whole seconds, so an age there can be up to
1 s too high. MySQL ages compare Unix times, so the session's time zone does
not change them.

**The retry gauges.** A partition counts as retrying when the processor
recorded a failure for its next message: the batch answered `retry` with no
progress, or a leased batch was stopped at shutdown (its failure reads
`shutting down`, so the gauge rises for a short time at each deploy, until
another instance takes the batch). A leased batch that made progress and then
answered `retry` does not count: its ack moves the cursor past the processed
messages and clears the failure, and the retried rest shows in
`oldest_pending_age{stage="outgoing"}`. `oldest_retry_age` is measured from the
sequencing of the waiting message, so it includes the time that the message
waited before its first attempt.

**Staleness.** A collection reports the last successful sample of each queue,
and only if that sample is younger than three sampling periods (the period is
the longer of `gauge_interval` and the time between two samples). An older
sample is not reported: the series stops, and goes stale in Prometheus, when
sampling fails or stops. The gauges do not repeat an old value. A sample is
taken after one collection and reported by the next one, so a gauge value is up
to one export interval old.

**Cost.** One sample runs eight queries per queue and uses one pooled connection
at a time. An age reads one index entry per partition, the `outgoing` count and
the retry gauges read a few rows per partition (its partition, processor and
next message rows), and a capped count reads at most 10,000 index entries,
whatever the backlog. Over a backlog of 30,000 rows in each table, one sample of
two queues took 2 to 3 ms on SQLite and 10 to 30 ms on PostgreSQL and MySQL in
the tests. With the default 30 s interval and a 60 s export interval, a queue
costs eight queries per minute on each instance. The sampler does not wait for a
maintenance permit, so a busy outbox cannot delay it. Each queue is sampled on
its own: a queue whose sample fails is logged with the gauge and the queue,
counts once in `toolkit_outbox_worker_errors_total{worker="sampler"}`, and keeps
its last sample until that sample is stale. The next queue is sampled all the
same.

**Index.** The second outbox migration, `m002_toolkit_outbox_metrics_indexes`
(with the same `__<prefix>` suffix as the first one for a custom prefix), adds
`idx_<prefix>_dl_open` on the dead-letter table, `(partition_id, status,
failed_at)`. On PostgreSQL it is a partial index on the open statuses. On SQLite
and MySQL it is a plain index, like the other dead-letter indexes. The other
gauges use indexes that the first migration already creates. Run
`outbox_migrations()` or `outbox_migrations_with_prefix()` as before: both now
return the two migrations. Run them with the role that owns the tables.

On PostgreSQL the index is built with a plain `CREATE INDEX` in the migration's
transaction. While it builds, it holds a `SHARE` lock on the dead-letter table,
so new dead letters and replays wait. The build reads the table once and writes
only the open dead letters. For a dead-letter table of millions of rows, run
the migration outside the busy hours. MySQL builds the index in place without
blocking writes. Its `down` puts back the index that the foreign key on
`partition_id` needs, in the statement that drops this one.

## Use-Case Scenarios

### Handler makes a remote HTTP call

The most common case. Implement `LeasedMessageHandler` - one message, one
result. Use `HttpClient` from `cf-gears-toolkit-http` for the outgoing call.

**Cancellation is framework-managed.** The processor drops the handler
future when the lease cancel point is reached (`lease_duration - ack_headroom`),
or `WorkerTuning::stop_grace` (default 5s) after `stop()`, whichever comes
first. Shutdown never waits out the lease. In-flight `HttpClient` calls are
cancelled via drop - hyper closes the connection. The ack still runs after a
drop, so the unfinished message is retried and the partition is released.

```rust
use toolkit_db::outbox::{LeasedMessageHandler, MessageResult, OutboxMessage};
use toolkit_http::HttpClient;

pub struct WebhookHandler {
    client: HttpClient,
    url: String,
}

#[async_trait::async_trait]
impl LeasedMessageHandler for WebhookHandler {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        let event: Event = match serde_json::from_slice(&msg.payload) {
            Ok(e) => e,
            Err(e) => return MessageResult::Reject(format!("bad payload: {e}")),
        };

        // HttpClient handles per-attempt timeout (30s) and retries (3x).
        // The Idempotency-Key header enables POST retry in the retry layer.
        let idempotency_key = format!("{}:{}", msg.partition_id, msg.seq);

        match self.client
            .post(&self.url)
            .header("Idempotency-Key", &idempotency_key)
            .json(&event)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => MessageResult::Ok,
            Ok(_) | Err(_) => MessageResult::Retry,
        }
    }
}
```

**Idempotency is required.** Leased processing provides at-least-once
delivery. If the lease expires before the ack transaction, the message is
re-delivered. The `Idempotency-Key` header (derived from `partition_id`
and `seq`) also enables `HttpClient` retry for POST/PATCH requests.

### Handler makes multiple sequential calls

When a single message requires several calls (enrich -> transform ->
publish), use `tokio::time::timeout_at` with a shared deadline:

```rust
#[async_trait::async_trait]
impl LeasedMessageHandler for PipelineHandler {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);

        let enriched = match tokio::time::timeout_at(
            deadline,
            self.enrichment_api.enrich(msg),
        ).await {
            Ok(Ok(data)) => data,
            _ => return MessageResult::Retry,
        };

        let transformed = match tokio::time::timeout_at(
            deadline,
            self.transform_api.transform(&enriched),
        ).await {
            Ok(Ok(data)) => data,
            _ => return MessageResult::Retry,
        };

        match tokio::time::timeout_at(
            deadline,
            self.publish_api.publish(&transformed),
        ).await {
            Ok(Ok(())) => MessageResult::Ok,
            _ => MessageResult::Retry,
        }
    }
}
```

`tokio::time::timeout_at` uses an absolute deadline - each call gets the
remaining budget, not a fresh timeout. If enrichment takes 15s, transform
and publish share the remaining 5s.

### Handler processes a batch with chunked API calls

Implement `LeasedHandler` directly for batch/chunked processing. Use
`Batch` for iteration, progress tracking, and remaining lease time:

```rust
use toolkit_db::outbox::{Batch, HandlerResult, LeasedHandler};

#[async_trait::async_trait]
impl LeasedHandler for BulkExportHandler {
    async fn handle(&self, batch: &mut Batch<'_>) -> HandlerResult {
        // should_stop() turns true once the lease budget is spent or the
        // outbox is shutting down; acked chunks are kept, the rest retried.
        while !batch.is_empty() && !batch.should_stop() {
            let chunk = batch.next_chunk(10);
            if chunk.is_empty() {
                break;
            }

            let mut events = Vec::with_capacity(chunk.len());
            for msg in chunk {
                match serde_json::from_slice::<Event>(&msg.payload) {
                    Ok(e) => events.push(e),
                    Err(e) => {
                        return HandlerResult::Reject {
                            reason: format!("bad payload at seq {}: {e}", msg.seq),
                        };
                    }
                }
            }

            // batch.remaining() returns time until the lease cancel point.
            // The handler owns timeout decisions - the framework only
            // exposes facts (remaining time, message count).
            let timeout = batch.remaining() / 3;

            match tokio::time::timeout(timeout, self.api.bulk_send(&events)).await {
                Ok(Ok(())) => batch.ack_chunk(10),
                Ok(Err(e)) if e.is_transient() => {
                    return HandlerResult::Retry { reason: e.to_string() };
                }
                Ok(Err(e)) => {
                    return HandlerResult::Reject { reason: e.to_string() };
                }
                Err(_) => {
                    return HandlerResult::Retry { reason: "chunk timeout".into() };
                }
            }
        }
        HandlerResult::Success
    }
}
```

Chunk ack is all-or-nothing. If a bulk API partially succeeds, do NOT call
`ack_chunk()` - return `Retry` instead. Idempotency handles the duplicate.

### Handler needs fire-and-forget side work

Use `tokio::spawn` when work must survive handler cancellation (e.g.,
best-effort metrics). The spawned task runs independently - it is NOT
cancelled when the handler future is dropped.

```rust
async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
    let event = match serde_json::from_slice(&msg.payload) {
        Ok(e) => e,
        Err(e) => return MessageResult::Reject(format!("bad payload: {e}")),
    };

    // Main work - cancelled if the handler future is dropped.
    if let Err(e) = self.api.send(&event).await {
        return MessageResult::Retry;
    }

    // Fire-and-forget - survives handler cancellation.
    let metrics = self.metrics.clone();
    tokio::spawn(async move {
        if let Err(e) = metrics.record_delivery(&event).await {
            tracing::warn!(error = %e, "fire-and-forget metric failed");
        }
    });

    MessageResult::Ok
}
```

Use `tokio::spawn` only for best-effort side effects (metrics, logging,
notifications). Avoid it for main business logic - spawned tasks have no
lease guarantee and no backpressure.

### Custom lease for slow handlers

Chain `.lease(LeaseConfig { .. })` after `.leased()`. Defaults: 30s
duration, 2s headroom. The handler cancel point fires at
`duration - headroom`:

```rust
use toolkit_db::outbox::LeaseConfig;

Outbox::builder(db)
    .queue("slow-export", partitions)
    .leased(SlowHandler { api })
    .lease(LeaseConfig {
        duration: Duration::from_secs(300),
        headroom: Duration::from_secs(5),
    })
    .start()
    .await?;
```

The headroom reserves time for the ack DB round-trip after the handler
finishes. It is a fixed cost (not a percentage of the lease).

### Error mapping: HTTP status -> MessageResult

**Do not blanket-reject all 4xx.** A 4xx may come from an intermediate
proxy, API gateway, or service mesh sidecar - not the target service.
Only reject when you are confident the error is permanent and caused by
the message payload itself.

| HTTP status           | `MessageResult` | Rationale                                                                |
|-----------------------|-----------------|--------------------------------------------------------------------------|
| 2xx                   | `Ok`            | Success                                                                  |
| 429                   | `Retry`         | Rate limited - `HttpClient` retries this automatically                   |
| 500 / 502 / 503 / 504 | `Retry`         | Server-side transient error                                              |
| 401 / 403             | `Retry`         | Likely transient - token rotation, IAM propagation delay                 |
| 404                   | `Retry`         | Resource may not be provisioned yet (eventual consistency)               |
| 409                   | `Retry`         | Concurrent write conflict                                                |
| 400                   | `Reject`        | Malformed payload - a bug in the producer, will not self-resolve         |
| 422                   | `Reject`        | Validation failure - the payload content is wrong                        |
| 410                   | `Reject`        | Resource explicitly deleted - no point retrying                          |
| Timeout               | `Retry`         | The call may have succeeded server-side - idempotency handles redelivery |
| Transport error       | `Retry`         | Network issue, connection reset                                          |

**When in doubt, `Retry`.** Dead-lettering is permanent - it removes the
message from processing. A retry that succeeds on the next cycle costs
almost nothing. A false reject loses the message until someone manually
replays it from the dead-letter table.

**`Reject` is for bugs, not for infrastructure.** If the remote service
returns an error because of the message content (bad schema, missing
required field, invalid enum value), that is a `Reject` - the message
will never succeed no matter how many times it is retried. Everything
else is infrastructure noise that will resolve itself.

---

## Benchmarks

### Worker Overhead

Infrastructure overhead (scheduling, notifiers, semaphores) with no-op actions.
The worker runtime lives in `toolkit-taskward`, and so does its bench; it needs
no database:

```bash
cargo bench -p cf-gears-toolkit-taskward --bench worker_overhead
```

### Outbox Throughput

End-to-end throughput with per-partition ordering verification.
Requires a database feature flag:

```bash
# SQLite (local, no external DB needed)
cargo bench -p cf-gears-toolkit-db --features sqlite --bench outbox_throughput

# PostgreSQL
cargo bench -p cf-gears-toolkit-db --features pg --bench outbox_throughput -- postgres

# MySQL
cargo bench -p cf-gears-toolkit-db --features mysql --bench outbox_throughput -- mysql
```

### The cost of the metrics

The same benchmark measures the metrics in three variants: with the feature
off, with the feature on and the no-op meter provider (a gear with
`opentelemetry.metrics.enabled = false`), and with an OpenTelemetry SDK
provider that collects every 10 s. `BENCH_FIRE=1` also times `Wake::fire()`
alone for 1 and for 10,000 messages and prints the median, mean and 95th
percentile:

```bash
BENCH_FIRE=1 cargo bench -p cf-gears-toolkit-db --features pg --bench outbox_throughput -- postgres
BENCH_FIRE=1 cargo bench -p cf-gears-toolkit-db --features pg,otel --bench outbox_throughput -- postgres
BENCH_METRICS=sdk BENCH_FIRE=1 cargo bench -p cf-gears-toolkit-db --features pg,otel --bench outbox_throughput -- postgres
```

### Makefile Targets

```bash
make bench-toolkit-db-outbox DB=pg              # PostgreSQL standard
make bench-toolkit-db-outbox DB=pg LONGHAUL=1   # PostgreSQL 1M + 10M messages
make bench-toolkit-db-outbox DB=mysql           # MySQL standard
make bench-toolkit-db-outbox DB=sqlite          # SQLite standard
make bench-toolkit-db-outbox                    # All engines
make bench-toolkit-db-outbox LONGHAUL=1         # All engines, long-haul
```

### Resource-Limited Runs

```bash
systemd-run --user --scope -p MemoryMax=4G -p CPUQuota=200% \
  cargo bench -p cf-gears-toolkit-taskward --bench worker_overhead \
  -- --warm-up-time 1 --measurement-time 3 --sample-size 10
```
