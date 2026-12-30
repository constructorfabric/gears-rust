//! The phase 1 schema as data (DESIGN §3.7).
//!
//! Tables are described once, with logical column types, and the same
//! description produces the DDL of `PostgreSQL`, `MySQL`/`MariaDB` and `SQLite`. The
//! only place where the backends differ on purpose is the index DDL: a
//! partial index has a second form for `MySQL` and `MariaDB`, which have no
//! partial indexes (DESIGN §3.7 *Partial indexes on `MySQL`/MariaDB*).
//!
//! What this version does **not** do: the history tables (`ring: true`) are
//! created unpartitioned on every backend, with `ring_slot` as a column of
//! the primary key. Creating them as `PARTITION BY LIST (ring_slot)` needs
//! the number of slots, which is configuration, and the `ToolKit` migration
//! helper for partition rings (`ToolKit` issue 5481). Until that helper exists
//! a slot is recycled with a bounded `DELETE … WHERE ring_slot = ?`, the form
//! the design gives for `SQLite`.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

/// Logical type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    /// UUID.
    Uuid,
    /// Timestamp with microseconds, in UTC.
    Ts,
    /// 16-bit integer; also used for enum codes.
    Small,
    /// 32-bit integer.
    Int,
    /// 64-bit integer.
    Big,
    /// Boolean.
    Bool,
    /// Text of at most this many characters.
    Str(u32),
    /// ASCII text of at most this many characters, used in index keys.
    Ascii(u32),
    /// Text without a length limit in the database.
    Text,
    /// Payload in its stored form (see `infra::storage::payload`).
    Blob,
    /// Fixed-length binary value, such as a hash.
    Bin(u32),
    /// Small JSON document owned by the engine.
    Json,
}

/// Default value of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Def {
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
}

/// One column.
#[derive(Debug, Clone, Copy)]
pub struct Col {
    /// Column name.
    pub name: &'static str,
    /// Logical type.
    pub ty: Ty,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
    /// Default value, if any.
    pub default: Option<Def>,
}

/// A column that is never `NULL`.
const fn c(name: &'static str, ty: Ty) -> Col {
    Col {
        name,
        ty,
        nullable: false,
        default: None,
    }
}

/// A column that may be `NULL`.
const fn n(name: &'static str, ty: Ty) -> Col {
    Col {
        name,
        ty,
        nullable: true,
        default: None,
    }
}

/// A column that is never `NULL` and has a default.
const fn d(name: &'static str, ty: Ty, default: Def) -> Col {
    Col {
        name,
        ty,
        nullable: false,
        default: Some(default),
    }
}

/// One index. `filter` makes it a partial index on `PostgreSQL` and `SQLite`;
/// `mysql_columns` is then the key of the plain index used on `MySQL`/MariaDB.
#[derive(Debug, Clone, Copy)]
pub struct Idx {
    /// Index name; the table of a `_retained` twin gets its own suffix.
    pub name: &'static str,
    /// Key columns.
    pub columns: &'static [&'static str],
    /// Predicate of the partial index.
    pub filter: Option<&'static str>,
    /// Key columns on `MySQL`/MariaDB when they differ.
    pub mysql_columns: Option<&'static [&'static str]>,
}

const fn ix(name: &'static str, columns: &'static [&'static str]) -> Idx {
    Idx {
        name,
        columns,
        filter: None,
        mysql_columns: None,
    }
}

const fn partial(
    name: &'static str,
    columns: &'static [&'static str],
    filter: &'static str,
) -> Idx {
    Idx {
        name,
        columns,
        filter: Some(filter),
        mysql_columns: None,
    }
}

const fn partial_mysql(
    name: &'static str,
    columns: &'static [&'static str],
    filter: &'static str,
    mysql_columns: &'static [&'static str],
) -> Idx {
    Idx {
        name,
        columns,
        filter: Some(filter),
        mysql_columns: Some(mysql_columns),
    }
}

/// One table.
#[derive(Debug, Clone, Copy)]
pub struct TableSpec {
    /// Table name.
    pub name: &'static str,
    /// Columns, in order.
    pub columns: &'static [Col],
    /// Primary key columns.
    pub primary_key: &'static [&'static str],
    /// Secondary indexes.
    pub indexes: &'static [Idx],
    /// Whether this is a history table of the ring. Such a table has a
    /// `ring_slot` column and a `_retained` twin with the same columns.
    pub ring: bool,
}

/// A table to create: a spec under its final name.
#[derive(Debug, Clone)]
pub struct NamedTable {
    /// Final table name.
    pub name: String,
    /// The description.
    pub spec: &'static TableSpec,
    /// Whether this is the `_retained` twin of a ring table.
    pub retained: bool,
}

// Stable codes used in index predicates. They repeat the contract's codes
// (`task_engine_sdk::enums`) because a predicate is SQL text; a test checks
// that they agree.
/// `TaskState::Scheduled`.
pub const STATE_SCHEDULED: u8 = 1;
/// `TaskState::Queued`.
pub const STATE_QUEUED: u8 = 2;
/// `Urgency::Critical`.
pub const URGENCY_CRITICAL: u8 = 0;
/// `TaskState::Claimed`.
pub const STATE_CLAIMED: u8 = 5;
/// `TaskState::Running`.
pub const STATE_RUNNING: u8 = 6;
/// `WaitKind::Event`.
pub const WAIT_KIND_EVENT: u8 = 2;
/// `WaitConditionState::Pending`.
pub const WAIT_STATE_PENDING: u8 = 1;
/// Timer status `claimed` (`pending` = 1, `claimed` = 2, `completed` = 3).
pub const TIMER_STATUS_CLAIMED: u8 = 2;

const UUID: Ty = Ty::Uuid;
const TS: Ty = Ty::Ts;
const SMALL: Ty = Ty::Small;
const INT: Ty = Ty::Int;
const BIG: Ty = Ty::Big;
const BOOL: Ty = Ty::Bool;
const BLOB: Ty = Ty::Blob;
const JSON: Ty = Ty::Json;

/// Immutable task data, written once at creation.
const TE_TASKS: TableSpec = TableSpec {
    name: "te_tasks",
    columns: &[
        c("id", UUID),
        c("ring_slot", SMALL),
        c("type_id", UUID),
        c("type_revision", Ty::Str(64)),
        c("queue_id", UUID),
        c("owner_tenant_id", UUID),
        n("owner_id", UUID),
        c("created_by", UUID),
        n("created_by_type", Ty::Str(256)),
        n("name", Ty::Str(1024)),
        n("name_set_by", UUID),
        n("name_set_at", TS),
        n("idempotency_key", Ty::Str(256)),
        d("cancellable", BOOL, Def::Bool(true)),
        n("parent_task_id", UUID),
        d("wait_for_children", BOOL, Def::Bool(false)),
        d("propagate_cancel", BOOL, Def::Bool(true)),
        c("input", BLOB),
        n("retry_policy_json", JSON),
        n("timeouts_json", JSON),
        n("sla_deadline", TS),
        c("authority_json", JSON),
        n("license_json", JSON),
        c("created_at", TS),
    ],
    primary_key: &["id", "ring_slot"],
    indexes: &[
        ix("ix_te_tasks_parent", &["parent_task_id"]),
        ix("ix_te_tasks_type", &["type_id"]),
        ix("ix_te_tasks_slot", &["ring_slot"]),
    ],
    ring: true,
};

/// Columns that the live and the terminal task state share.
macro_rules! shared_state_columns {
    () => {
        [
            c("owner_tenant_id", UUID),
            c("queue_id", UUID),
            c("type_id", UUID),
            // Who created the task and who owns it, as `te_tasks` has
            // them. They are kept here too, so that a policy for the
            // creator or the owner can limit a search and a claim: both
            // choose tasks by a read of this table alone.
            c("created_by", UUID),
            n("owner_id", UUID),
            d("urgency_code", SMALL, Def::Int(1)),
            d("priority", INT, Def::Int(0)),
            c("created_at", TS),
            c("state_code", SMALL),
            d("cancel_requested", BOOL, Def::Bool(false)),
            n("pause_root_id", UUID),
            n("paused_at", TS),
            n("paused_by", UUID),
            n("pause_reason", Ty::Str(256)),
            d("attempt", INT, Def::Int(0)),
            d("retry_count", INT, Def::Int(0)),
            d("liveness_requeues", INT, Def::Int(0)),
            d("revision", BIG, Def::Int(0)),
            d("payload_bytes", INT, Def::Int(0)),
            n("context", BLOB),
            n("output", BLOB),
            n("result_code", SMALL),
            n("error_json", BLOB),
            n("warnings_json", BLOB),
            n("assignee_subject", UUID),
            n("assignee", Ty::Ascii(128)),
            n("parent_task_id", UUID),
            n("max_active_children", INT),
            d("parent_limited", BOOL, Def::Bool(false)),
            n("held_reason", SMALL),
            n("claimed_at", TS),
            n("lease_token", UUID),
            d("lease_epoch", BIG, Def::Int(0)),
            n("deleted_at", TS),
            n("deleted_by", UUID),
            n("trash_root_id", UUID),
            n("superseded_by", UUID),
            n("dead_lettered_from", UUID),
            n("progress_json", JSON),
            c("updated_at", TS),
        ]
    };
}

const SHARED_STATE: [Col; 40] = shared_state_columns!();

const fn concat<const A: usize, const B: usize, const C: usize, const N: usize>(
    first: [Col; A],
    second: [Col; B],
    third: [Col; C],
) -> [Col; N] {
    assert!(A + B + C == N, "the lengths must add up");
    let mut all = [c("", Ty::Bool); N];
    let mut i = 0;
    while i < A {
        all[i] = first[i];
        i += 1;
    }
    while i < A + B {
        all[i] = second[i - A];
        i += 1;
    }
    while i < N {
        all[i] = third[i - A - B];
        i += 1;
    }
    all
}

const TASK_STATE_COLUMNS: [Col; 54] = concat(
    [c("task_id", UUID)],
    SHARED_STATE,
    [
        c("bg_slot", SMALL),
        n("run_after", TS),
        n("session_id", UUID),
        n("handoff_until", TS),
        n("assignment_deadline", TS),
        n("execution_deadline", TS),
        d("resume_pending", BOOL, Def::Bool(false)),
        n("queue_slot_shard", SMALL),
        n("type_slot_shard", SMALL),
        n("tenant_queue_slot_shard", SMALL),
        n("tenant_type_slot_shard", SMALL),
        n("backlog_shard", SMALL),
        // When the worker made the report in `progress_json`: a report is
        // written only over an earlier one, whichever node writes it.
        n("progress_at", TS),
    ],
);

const TASK_RESULT_COLUMNS: [Col; 45] = concat(
    [c("task_id", UUID), c("ring_slot", SMALL)],
    SHARED_STATE,
    [
        c("terminal_at", TS),
        n("purge_after", TS),
        n("predecessors", JSON),
    ],
);

/// Mutable state of the tasks that have not finished.
const TE_TASK_STATE: TableSpec = TableSpec {
    name: "te_task_state",
    columns: &TASK_STATE_COLUMNS,
    primary_key: &["task_id"],
    indexes: &[
        ix(
            "ix_te_task_state_tenant_state",
            &["owner_tenant_id", "state_code", "task_id"],
        ),
        ix(
            "ix_te_task_state_tenant_id",
            &["owner_tenant_id", "task_id"],
        ),
        ix(
            "ix_te_task_state_tenant_dispatch",
            &[
                "queue_id",
                "state_code",
                "urgency_code",
                "owner_tenant_id",
                "priority",
                "created_at",
                "task_id",
            ],
        ),
        // The tenant is the last column so that a `fifo` read which leaves
        // full tenants out can pass over their tasks in the index, without
        // a look at the row of each.
        ix(
            "ix_te_task_state_queue_dispatch",
            &[
                "queue_id",
                "state_code",
                "urgency_code",
                "priority",
                "created_at",
                "task_id",
                "owner_tenant_id",
            ],
        ),
        // The critical tasks of a queue, oldest first: the first read of
        // every claim. Both dispatch indexes have the priority before the
        // age, so without this one the read sorts every queued critical
        // task of the queue. The tenant is the last column so that a read
        // which leaves tenants out can pass over their tasks in the index.
        partial_mysql(
            "ix_te_task_state_critical",
            &["queue_id", "created_at", "task_id", "owner_tenant_id"],
            "state_code = 2 AND urgency_code = 0",
            &[
                "queue_id",
                "state_code",
                "urgency_code",
                "created_at",
                "task_id",
                "owner_tenant_id",
            ],
        ),
        partial(
            "ix_te_task_state_session",
            &["session_id"],
            "session_id IS NOT NULL",
        ),
        partial(
            "ix_te_task_state_handoff",
            &["handoff_until", "bg_slot"],
            "handoff_until IS NOT NULL",
        ),
        partial(
            "ix_te_task_state_assignment_deadline",
            &["assignment_deadline", "bg_slot"],
            "state_code = 5",
        ),
        partial(
            "ix_te_task_state_execution_deadline",
            &["execution_deadline", "bg_slot"],
            "state_code = 6",
        ),
        partial(
            "ix_te_task_state_run_after",
            &["run_after"],
            "state_code = 1",
        ),
        ix(
            "ix_te_task_state_assignee",
            &["assignee_subject", "assignee"],
        ),
        partial(
            "ix_te_task_state_parent",
            &["parent_task_id"],
            "parent_task_id IS NOT NULL",
        ),
        partial_mysql(
            "ix_te_task_state_parent_held",
            &["parent_task_id", "priority", "created_at", "task_id"],
            "held_reason IS NOT NULL",
            &[
                "parent_task_id",
                "held_reason",
                "priority",
                "created_at",
                "task_id",
            ],
        ),
    ],
    ring: false,
};

/// Final state of the tasks that have finished.
const TE_TASK_RESULTS: TableSpec = TableSpec {
    name: "te_task_results",
    columns: &TASK_RESULT_COLUMNS,
    primary_key: &["task_id", "ring_slot"],
    indexes: &[
        ix(
            "ix_te_task_results_tenant_id",
            &["owner_tenant_id", "task_id"],
        ),
        ix(
            "ix_te_task_results_tenant_state",
            &["owner_tenant_id", "state_code", "task_id"],
        ),
        ix(
            "ix_te_task_results_tenant_finished",
            &["owner_tenant_id", "terminal_at", "task_id"],
        ),
        ix("ix_te_task_results_parent", &["parent_task_id"]),
        ix("ix_te_task_results_slot", &["ring_slot", "terminal_at"]),
        ix("ix_te_task_results_purge", &["purge_after"]),
    ],
    ring: true,
};

const TE_TASK_ENTRIES: TableSpec = TableSpec {
    name: "te_task_entries",
    columns: &[
        c("id", UUID),
        c("ring_slot", SMALL),
        c("task_id", UUID),
        c("type_id", UUID),
        c("creator", Ty::Str(256)),
        c("payload", BLOB),
        c("owner_tenant_id", UUID),
        c("created_at", TS),
    ],
    primary_key: &["id", "ring_slot"],
    indexes: &[
        ix("ix_te_entries_task", &["task_id", "created_at", "id"]),
        ix("ix_te_entries_slot", &["ring_slot"]),
    ],
    ring: true,
};

const TE_EVENTS: TableSpec = TableSpec {
    name: "te_events",
    columns: &[
        c("id", UUID),
        c("ring_slot", SMALL),
        n("task_id", UUID),
        c("event_type_code", SMALL),
        c("actor_identity", Ty::Str(256)),
        c("payload", BLOB),
        c("owner_tenant_id", UUID),
        c("timestamp", TS),
    ],
    primary_key: &["id", "ring_slot"],
    indexes: &[
        ix("ix_te_events_task", &["task_id", "id"]),
        ix("ix_te_events_slot", &["ring_slot"]),
    ],
    ring: true,
};

const TE_TASK_NOTES: TableSpec = TableSpec {
    name: "te_task_notes",
    columns: &[
        c("task_id", UUID),
        c("ring_slot", SMALL),
        c("owner_tenant_id", UUID),
        c("text", Ty::Text),
        c("notes_owner", UUID),
        n("notes_owner_type", Ty::Str(256)),
        c("updated_at", TS),
        d("version", INT, Def::Int(1)),
    ],
    primary_key: &["task_id", "ring_slot"],
    indexes: &[ix("ix_te_task_notes_slot", &["ring_slot"])],
    ring: true,
};

const TE_WAIT_CONDITIONS: TableSpec = TableSpec {
    name: "te_wait_conditions",
    columns: &[
        c("id", UUID),
        c("task_id", UUID),
        c("kind_code", SMALL),
        c("state_code", SMALL),
        c("on_timeout_code", SMALL),
        c("mode_code", SMALL),
        n("condition_key", Ty::Str(128)),
        n("timer_resume_at", TS),
        n("event_type", Ty::Ascii(512)),
        n("event_subject_id", Ty::Ascii(512)),
        n("event_subject_type", Ty::Ascii(512)),
        n("event_consume_filter", JSON),
        n("event_match_expression", Ty::Text),
        n("input_schema", JSON),
        n("input_prompt", Ty::Text),
        n("resolved_payload", BLOB),
        n("timeout_at", TS),
        n("parked_at", TS),
        c("owner_tenant_id", UUID),
        c("created_at", TS),
        n("resolved_at", TS),
        n("resolved_by", Ty::Str(256)),
        d("eval_failures", SMALL, Def::Int(0)),
    ],
    primary_key: &["id"],
    indexes: &[
        ix("ix_te_waits_task", &["task_id"]),
        partial_mysql(
            "ix_te_waits_event_subject",
            &["event_type", "owner_tenant_id", "event_subject_id"],
            "kind_code = 2 AND state_code = 1",
            &[
                "state_code",
                "event_type",
                "owner_tenant_id",
                "event_subject_id",
            ],
        ),
        partial_mysql(
            "ix_te_waits_timeout",
            &["timeout_at"],
            "state_code = 1",
            &["state_code", "timeout_at"],
        ),
    ],
    ring: false,
};

const TE_TIMERS: TableSpec = TableSpec {
    name: "te_timers",
    columns: &[
        c("id", UUID),
        c("task_id", UUID),
        c("owner_tenant_id", UUID),
        c("timer_type_code", SMALL),
        c("bg_slot", SMALL),
        c("fires_at", TS),
        n("expected_state_code", SMALL),
        c("status_code", SMALL),
        n("claimed_by", Ty::Str(128)),
        n("claim_until", TS),
        n("held_base_ms", BIG),
        n("cascade_kind", SMALL),
        n("cascade_generation", TS),
        n("cascade_after_task_id", UUID),
        c("created_at", TS),
    ],
    primary_key: &["id"],
    indexes: &[
        ix(
            "ix_te_timers_pending_fires",
            &["status_code", "fires_at", "bg_slot"],
        ),
        partial_mysql(
            "ix_te_timers_claim_until",
            &["claim_until"],
            "status_code = 2",
            &["status_code", "claim_until"],
        ),
        ix("ix_te_timers_task", &["task_id"]),
    ],
    ring: false,
};

const TE_DEPENDENCIES: TableSpec = TableSpec {
    name: "te_dependencies",
    columns: &[
        c("task_id", UUID),
        c("predecessor_id", UUID),
        c("owner_tenant_id", UUID),
        c("mode_code", SMALL),
        c("on_failure_code", SMALL),
        c("link_state_code", SMALL),
    ],
    primary_key: &["task_id", "predecessor_id"],
    indexes: &[ix(
        "ix_te_deps_predecessor",
        &["owner_tenant_id", "predecessor_id"],
    )],
    ring: false,
};

const TE_CONCURRENCY_SLOTS: TableSpec = TableSpec {
    name: "te_concurrency_slots",
    columns: &[
        c("dimension_code", SMALL),
        c("scope_id", UUID),
        d("shard", SMALL, Def::Int(0)),
        c("limit_value", INT),
        d("used", INT, Def::Int(0)),
        c("updated_at", TS),
    ],
    primary_key: &["dimension_code", "scope_id", "shard"],
    indexes: &[],
    ring: false,
};

const TE_TENANT_CONCURRENCY_SLOTS: TableSpec = TableSpec {
    name: "te_tenant_concurrency_slots",
    columns: &[
        c("owner_tenant_id", UUID),
        c("dimension_code", SMALL),
        c("scope_id", UUID),
        d("shard", SMALL, Def::Int(0)),
        c("limit_value", INT),
        d("used", INT, Def::Int(0)),
        c("updated_at", TS),
    ],
    primary_key: &["owner_tenant_id", "dimension_code", "scope_id", "shard"],
    indexes: &[],
    ring: false,
};

const TE_TENANT_QUEUE_BACKLOG: TableSpec = TableSpec {
    name: "te_tenant_queue_backlog",
    columns: &[
        c("owner_tenant_id", UUID),
        c("dimension_code", SMALL),
        c("queue_id", UUID),
        d("shard", SMALL, Def::Int(0)),
        c("limit_value", INT),
        d("used", INT, Def::Int(0)),
        c("updated_at", TS),
    ],
    primary_key: &["owner_tenant_id", "dimension_code", "queue_id", "shard"],
    indexes: &[],
    ring: false,
};

const TE_TENANT_WAIT_COUNTERS: TableSpec = TableSpec {
    name: "te_tenant_wait_counters",
    columns: &[
        c("owner_tenant_id", UUID),
        c("dimension_code", SMALL),
        c("scope_id", UUID),
        c("limit_value", INT),
        d("used", INT, Def::Int(0)),
        c("updated_at", TS),
    ],
    primary_key: &["owner_tenant_id", "dimension_code", "scope_id"],
    indexes: &[],
    ring: false,
};

/// Creation identities. Phase 1 uses it for caller idempotency keys.
const TE_DEDUP: TableSpec = TableSpec {
    name: "te_dedup",
    columns: &[
        c("owner_tenant_id", UUID),
        c("dedup_key", Ty::Bin(32)),
        c("task_id", UUID),
        n("request_hash", Ty::Bin(32)),
        c("window", SMALL),
        c("created_at", TS),
        n("expires_at", TS),
    ],
    primary_key: &["owner_tenant_id", "dedup_key"],
    indexes: &[
        ix("ix_te_dedup_task", &["task_id"]),
        ix("ix_te_dedup_expires", &["expires_at"]),
    ],
    ring: false,
};

const TE_QUEUE_HOLDS: TableSpec = TableSpec {
    name: "te_queue_holds",
    columns: &[
        c("queue_id", UUID),
        n("reason", Ty::Str(1024)),
        n("held_by", Ty::Str(256)),
        n("held_by_tenant_id", UUID),
        n("held_at", TS),
        n("until", TS),
        d("held_total_ms", BIG, Def::Int(0)),
    ],
    primary_key: &["queue_id"],
    indexes: &[],
    ring: false,
};

const TE_WORKER_SESSIONS: TableSpec = TableSpec {
    name: "te_worker_sessions",
    columns: &[
        c("session_id", UUID),
        c("worker_subject", UUID),
        c("worker_id", Ty::Ascii(128)),
        c("lease_secs", INT),
        c("lease_until", TS),
        c("status_code", SMALL),
        d("dedicated", BOOL, Def::Bool(false)),
        c("bg_slot", SMALL),
        c("created_at", TS),
    ],
    primary_key: &["session_id"],
    indexes: &[
        ix(
            "ix_te_sessions_expiry",
            &["status_code", "lease_until", "bg_slot"],
        ),
        ix("ix_te_sessions_worker", &["worker_subject", "worker_id"]),
    ],
    ring: false,
};

/// The ring fence: one row per slot.
const TE_RING_STATE: TableSpec = TableSpec {
    name: "te_ring_state",
    columns: &[
        c("ring_slot", SMALL),
        c("bucket", BIG),
        c("status_code", SMALL),
        c("changed_at", TS),
    ],
    primary_key: &["ring_slot"],
    indexes: &[],
    ring: false,
};

/// What the background work of the engine remembers between two processes:
/// one row per fact, each with the moment it was last true. `value` is
/// what the fact says besides its moment: the place a walk stopped at.
const TE_BACKGROUND_STATE: TableSpec = TableSpec {
    name: "te_background_state",
    columns: &[
        c("name", Ty::Str(128)),
        c("at", TS),
        n("value", Ty::Str(255)),
    ],
    primary_key: &["name"],
    indexes: &[],
    ring: false,
};

/// Every table of phase 1, in creation order.
pub const TABLES: &[TableSpec] = &[
    TE_TASKS,
    TE_TASK_STATE,
    TE_TASK_RESULTS,
    TE_TASK_ENTRIES,
    TE_EVENTS,
    TE_TASK_NOTES,
    TE_WAIT_CONDITIONS,
    TE_TIMERS,
    TE_DEPENDENCIES,
    TE_CONCURRENCY_SLOTS,
    TE_TENANT_CONCURRENCY_SLOTS,
    TE_TENANT_QUEUE_BACKLOG,
    TE_TENANT_WAIT_COUNTERS,
    TE_DEDUP,
    TE_QUEUE_HOLDS,
    TE_WORKER_SESSIONS,
    TE_RING_STATE,
    TE_BACKGROUND_STATE,
];

/// Suffix of the table that holds rows rescued from a recycled slot.
pub const RETAINED_SUFFIX: &str = "_retained";

/// Every table to create: each spec, and after a ring table its `_retained`
/// twin.
#[must_use]
pub fn all_tables() -> Vec<NamedTable> {
    let mut tables = Vec::new();
    for spec in TABLES {
        tables.push(NamedTable {
            name: spec.name.to_owned(),
            spec,
            retained: false,
        });
        if spec.ring {
            tables.push(NamedTable {
                name: format!("{}{RETAINED_SUFFIX}", spec.name),
                spec,
                retained: true,
            });
        }
    }
    tables
}

fn column_def(col: &Col, backend: DatabaseBackend) -> ColumnDef {
    let mysql = backend == DatabaseBackend::MySql;
    let mut def = ColumnDef::new(Alias::new(col.name));
    match col.ty {
        Ty::Uuid => def.uuid(),
        // MySQL's plain `timestamp` keeps whole seconds only.
        Ty::Ts if mysql => def.custom(Alias::new("timestamp(6)")),
        Ty::Ts => def.timestamp_with_time_zone(),
        Ty::Small => def.small_integer(),
        Ty::Int => def.integer(),
        Ty::Big => def.big_integer(),
        Ty::Bool => def.boolean(),
        // Index keys on MySQL are limited to 3,072 bytes; identifiers and
        // event subjects are ASCII, so these columns use one byte a character.
        Ty::Ascii(len) if mysql => {
            def.custom(Alias::new(format!("varchar({len}) character set ascii")))
        }
        Ty::Str(len) | Ty::Ascii(len) => def.string_len(len),
        Ty::Text => def.text(),
        // MySQL's plain `blob` ends at 65,535 bytes, below a full payload.
        Ty::Blob if mysql => def.custom(Alias::new("longblob")),
        Ty::Blob => def.blob(),
        Ty::Bin(len) => def.binary_len(len),
        Ty::Json => def.json_binary(),
    };
    if col.nullable {
        def.null();
    } else {
        def.not_null();
    }
    match col.default {
        Some(Def::Bool(value)) => {
            def.default(value);
        }
        Some(Def::Int(value)) => {
            def.default(value);
        }
        None => {}
    }
    def
}

/// `CREATE TABLE` statement of a table on a backend.
#[must_use]
pub fn create_table(table: &NamedTable, backend: DatabaseBackend) -> TableCreateStatement {
    let mut statement = Table::create();
    statement.table(Alias::new(table.name.as_str()));
    for col in table.spec.columns {
        statement.col(column_def(col, backend));
    }
    let mut primary = Index::create();
    for column in table.spec.primary_key {
        primary.col(Alias::new(*column));
    }
    statement.primary_key(&mut primary);
    statement
}

/// Name of an index on a table; the `_retained` twin of a table has its own
/// index names, because index names are unique in a schema on `PostgreSQL` and
/// `SQLite`.
#[must_use]
pub fn index_name(table: &str, index: &Idx) -> String {
    if table.ends_with(RETAINED_SUFFIX) {
        format!("{}{RETAINED_SUFFIX}", index.name)
    } else {
        index.name.to_owned()
    }
}

fn quote(identifier: &str, backend: DatabaseBackend) -> String {
    if backend == DatabaseBackend::MySql {
        format!("`{identifier}`")
    } else {
        format!("\"{identifier}\"")
    }
}

/// `CREATE INDEX` statement of an index on a backend: the partial form on
/// `PostgreSQL` and `SQLite`, the plain form on `MySQL`/MariaDB.
#[must_use]
pub fn create_index_sql(table: &str, index: &Idx, backend: DatabaseBackend) -> String {
    let mysql = backend == DatabaseBackend::MySql;
    let columns = match index.mysql_columns {
        Some(columns) if mysql => columns,
        _ => index.columns,
    };
    let columns = columns
        .iter()
        .map(|column| quote(column, backend))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!(
        "CREATE INDEX {} ON {} ({columns})",
        quote(&index_name(table, index), backend),
        quote(table, backend),
    );
    if let (Some(filter), false) = (index.filter, mysql) {
        sql.push_str(" WHERE ");
        sql.push_str(filter);
    }
    sql
}

/// Storage parameters of the live tables (DESIGN §3.7 *Live table
/// maintenance*). They exist on `PostgreSQL` only: the live tables work like
/// queues, so vacuum must run by the number of dead rows, not by table size,
/// and `te_task_state` keeps free space in its pages for in-place updates.
#[must_use]
pub fn storage_parameters_sql(backend: DatabaseBackend) -> Vec<String> {
    if backend != DatabaseBackend::Postgres {
        return Vec::new();
    }
    let autovacuum = "autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_threshold = 5000, \
                      autovacuum_vacuum_cost_limit = 2000";
    vec![
        format!("ALTER TABLE te_task_state SET (fillfactor = 80, {autovacuum})"),
        format!("ALTER TABLE te_timers SET ({autovacuum})"),
        format!("ALTER TABLE te_wait_conditions SET ({autovacuum})"),
        format!("ALTER TABLE te_worker_sessions SET ({autovacuum})"),
    ]
}

#[cfg(test)]
#[path = "schema_tests.rs"]
mod schema_tests;
