//! Metrics of the engine.
//!
//! The instruments come from the global `OpenTelemetry` meter, so they cost
//! nothing until the host configures an exporter. Labels are bounded: a
//! state, an outcome or a class, never a tenant, a task or a subject.
//!
//! Counter names have no `_total` suffix: the Prometheus exporter adds it.

use std::sync::LazyLock;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge};
use task_engine_sdk::{Claimed, CreateTaskOutcome, HeartbeatOutcome, LeaseStatus, Task};

use crate::domain::error::DomainError;

struct Instruments {
    created: Counter<u64>,
    claim_requests: Counter<u64>,
    claim_idle: Counter<u64>,
    claim_fruitless: Counter<u64>,
    claimed: Counter<u64>,
    attempts_ended: Counter<u64>,
    leases_lost: Counter<u64>,
    timers_fired: Counter<u64>,
    sessions_expired: Counter<u64>,
    leases_ended: Counter<u64>,
    tasks_removed: Counter<u64>,
    tasks_ended_by_retention: Counter<u64>,
    keys_removed: Counter<u64>,
    counters_corrected: Counter<u64>,
    steps_late: Counter<u64>,
    timers_retried: Counter<u64>,
    clock_offset_ms: Gauge<i64>,
    shed: Counter<u64>,
    events_published: Counter<u64>,
    contention_retries: Counter<u64>,
    database_unreachable: Counter<u64>,
    settings_unreadable: Counter<u64>,
}

static INSTRUMENTS: LazyLock<Instruments> = LazyLock::new(|| {
    let meter = opentelemetry::global::meter("task-engine");
    let counter = |name: &'static str, text: &'static str| {
        meter.u64_counter(name).with_description(text).build()
    };
    Instruments {
        created: counter(
            "te_task_create_requests",
            "Create requests by outcome: created, replayed or rejected",
        ),
        claim_requests: counter(
            "te_claim_requests",
            "Claim requests by outcome: tasks, empty, limited or error",
        ),
        claim_idle: counter(
            "te_claim_idle",
            "Claims answered or parked from the ready index without a claim round: parked, empty, over_cap or blocked",
        ),
        claim_fruitless: counter(
            "te_claim_fruitless",
            "Claim rounds run for a queue the ready index called ready that took nothing",
        ),
        claimed: counter("te_tasks_claimed", "Tasks given to workers"),
        attempts_ended: counter(
            "te_task_attempts_ended",
            "Attempts a worker ended, by the state the task went to",
        ),
        leases_lost: counter(
            "te_leases_lost",
            "Leases a worker found lost, by where it found out",
        ),
        timers_fired: counter("te_timers_fired", "Timers that changed a task"),
        sessions_expired: counter(
            "te_worker_sessions_expired",
            "Worker sessions that stopped sending heartbeats",
        ),
        leases_ended: counter(
            "te_leases_ended",
            "Leases the engine ended because the worker was gone or late",
        ),
        tasks_removed: counter(
            "te_retention_tasks_removed",
            "Ended tasks removed when their retention was over",
        ),
        tasks_ended_by_retention: counter(
            "te_retention_tasks_ended",
            "Unfinished tasks ended because they were older than any retention",
        ),
        keys_removed: counter(
            "te_retention_keys_removed",
            "Idempotency keys removed when their window was over",
        ),
        counters_corrected: counter(
            "te_counters_corrected",
            "Counters that did not match the rows they count; it should stay at zero",
        ),
        steps_late: counter(
            "te_background_steps_late",
            "Steps of the background work that were cut off because they did not end in time, by step",
        ),
        timers_retried: counter(
            "te_timers_retried",
            "Timers that could not be fired and were given back to be taken again, by cause: race or error",
        ),
        clock_offset_ms: meter
            .i64_gauge("te_clock_offset_ms")
            .with_description(
                "Database clock minus the clock of this node, in milliseconds, at the last reading",
            )
            .build(),
        shed: counter(
            "te_admission_shed",
            "Requests refused because the node was at its limit, by class",
        ),
        events_published: counter(
            "te_events_published",
            "Task events handed to the Event Broker's outbox, or left out as invalid, by outcome",
        ),
        contention_retries: counter(
            "te_txn_deadlock_retries",
            "Transactions the database rolled back for another writer and the engine ran again",
        ),
        database_unreachable: counter(
            "te_db_unreachable",
            "Statements and transactions that failed because the database could not be reached",
        ),
        settings_unreadable: counter(
            "te_task_settings_unreadable",
            "Reads of a task whose stored settings could not be decoded; the engine defaults were used",
        ),
    }
});

fn outcome(name: &'static str) -> [KeyValue; 1] {
    [KeyValue::new("outcome", name)]
}

/// A create request ended.
pub fn created(result: &Result<CreateTaskOutcome, DomainError>) {
    let name = match result {
        Ok(CreateTaskOutcome::Created(_)) => "created",
        Ok(_) => "replayed",
        Err(_) => "rejected",
    };
    INSTRUMENTS.created.add(1, &outcome(name));
}

/// A claim request ended.
pub fn claimed(result: &Result<Claimed, DomainError>) {
    let name = match result {
        Ok(claimed) if claimed.claims.is_empty() => "empty",
        Ok(claimed) => {
            let tasks = u64::try_from(claimed.claims.len()).unwrap_or(u64::MAX);
            INSTRUMENTS.claimed.add(tasks, &[]);
            "tasks"
        }
        Err(DomainError::ConcurrencyLimit { .. }) => "limited",
        Err(_) => "error",
    };
    INSTRUMENTS.claim_requests.add(1, &outcome(name));
}

/// A worker ended an attempt: completed it, failed it, gave it back or
/// parked it.
pub fn attempt_ended(result: &Result<Task, DomainError>) {
    match result {
        Ok(task) => INSTRUMENTS
            .attempts_ended
            .add(1, &[KeyValue::new("state", task.state.as_str())]),
        Err(DomainError::LeaseLost | DomainError::ClaimRevoked) => {
            INSTRUMENTS
                .leases_lost
                .add(1, &[KeyValue::new("found_at", "report")]);
        }
        Err(_) => {}
    }
}

/// A heartbeat was answered.
pub fn heartbeat(result: &Result<HeartbeatOutcome, DomainError>) {
    let Ok(answer) = result else {
        return;
    };
    let lost = answer
        .leases
        .iter()
        .filter(|lease| matches!(lease.status, LeaseStatus::Lost))
        .count();
    if lost > 0 {
        INSTRUMENTS.leases_lost.add(
            u64::try_from(lost).unwrap_or(u64::MAX),
            &[KeyValue::new("found_at", "heartbeat")],
        );
    }
}

/// One background round ended.
pub fn background_round(timers_fired: u32, sessions_expired: u64, leases_ended: u32) {
    if timers_fired > 0 {
        INSTRUMENTS.timers_fired.add(u64::from(timers_fired), &[]);
    }
    if sessions_expired > 0 {
        INSTRUMENTS.sessions_expired.add(sessions_expired, &[]);
    }
    if leases_ended > 0 {
        INSTRUMENTS.leases_ended.add(u64::from(leases_ended), &[]);
    }
}

/// One cleanup ended.
pub fn cleanup(tasks_removed: u64, tasks_ended: u64, keys_removed: u64) {
    INSTRUMENTS.tasks_removed.add(tasks_removed, &[]);
    INSTRUMENTS.tasks_ended_by_retention.add(tasks_ended, &[]);
    INSTRUMENTS.keys_removed.add(keys_removed, &[]);
}

/// One check of the counters found this many of them wrong.
pub fn counters_corrected(corrected: u64) {
    if corrected > 0 {
        INSTRUMENTS.counters_corrected.add(corrected, &[]);
    }
}

/// A step of the background work did not end in time and was cut off.
pub fn background_step_late(step: &'static str) {
    INSTRUMENTS
        .steps_late
        .add(1, &[KeyValue::new("step", step)]);
}

/// A timer could not be fired and was given back: `race` or `error`.
pub fn timer_retried(cause: &'static str) {
    INSTRUMENTS
        .timers_retried
        .add(1, &[KeyValue::new("cause", cause)]);
}

/// The clock of the database was read: it is this far ahead of the node.
pub fn clock_offset(offset: time::Duration) {
    let millis = i64::try_from(offset.whole_milliseconds()).unwrap_or(i64::MAX);
    INSTRUMENTS.clock_offset_ms.record(millis, &[]);
}

/// A request was refused because the node was at its limit.
pub fn shed(class: &'static str) {
    INSTRUMENTS.shed.add(1, &[KeyValue::new("class", class)]);
}

/// A claim was answered or parked from the ready index, without a claim
/// round: `parked`, `empty`, `over_cap` or `blocked`.
pub fn claim_idle(how: &'static str) {
    INSTRUMENTS.claim_idle.add(1, &outcome(how));
}

/// A claim round was run for a queue the ready index called ready, and it
/// took nothing.
pub fn claim_fruitless() {
    INSTRUMENTS.claim_fruitless.add(1, &[]);
}

/// The database rolled a transaction back for another writer (a deadlock,
/// a serialization failure, a busy `SQLite`) and the engine runs it again.
pub fn contention_retry() {
    INSTRUMENTS.contention_retries.add(1, &[]);
}

/// A statement or a transaction failed because the database could not be
/// reached (no free connection in time, a lost connection, a database that
/// starts or stops).
pub fn database_unreachable() {
    INSTRUMENTS.database_unreachable.add(1, &[]);
}

/// The stored settings of a task could not be read; the task is treated
/// by the defaults of the engine.
pub fn settings_unreadable() {
    INSTRUMENTS.settings_unreadable.add(1, &[]);
}

/// A task event was kept from the broker by the configuration.
pub fn event_suppressed() {
    INSTRUMENTS.events_published.add(1, &outcome("suppressed"));
}

/// A task event was written to the outbox, or left out because its own
/// schema refused it.
pub fn event_published(written: bool) {
    let name = if written { "written" } else { "invalid" };
    INSTRUMENTS.events_published.add(1, &outcome(name));
}
