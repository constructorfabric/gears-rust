//! Checks of the schema that run the same way on every database.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::disallowed_methods,
    reason = "test code; it reads the rows over a plain connection to check the schema itself"
)]

use std::collections::HashMap;
use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseBackend, DatabaseConnection,
    EntityTrait, PaginatorTrait, Statement,
};
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use task_engine::domain::dispatch::{Budgets, ClaimRound, QueuePlan, RoundOutcome};
use task_engine::domain::events::Actor;
use task_engine::domain::repos::claim::claim_tx;
use task_engine::domain::repos::{BackgroundStore, Outcome, ScanRules, TimerClaim};
use task_engine::domain::repos::{ClaimStore, Ending, Fence, Requeue, WorkStore};
use task_engine::domain::timers::LeaseEndCause;
use task_engine::domain::waits::Park;
use task_engine::infra::storage::background_store::SqlBackgroundStore;
use task_engine::infra::storage::claim_store::SqlClaimStore;
use task_engine::infra::storage::entity::{
    concurrency_slot, dedup, dependency, event, queue_hold, ring_state, task, task_entry,
    task_notes, task_result, task_state, tenant_concurrency_slot, tenant_queue_backlog,
    tenant_wait_counter, timer, wait_condition, worker_session,
};
use task_engine::infra::storage::migrations::{Migrator, schema};
use task_engine::infra::storage::payload;
use task_engine::infra::storage::work_store::SqlWorkStore;
use task_engine_sdk::{CancelMode, QueueOrder, TaskResultCode, WaitConditionState, WaitMode};
use time::OffsetDateTime;
use toolkit_db::Db;
use toolkit_db::migration_runner::run_migrations_for_testing;
use uuid::Uuid;

/// A time with microseconds, the precision every backend must keep.
fn micros(seconds: i64, micros: i128) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(seconds) * 1_000_000_000 + micros * 1_000)
        .expect("a valid time")
}

/// Applies the migrations, then checks tables, indexes and round trips.
pub async fn check_schema(db: &Db, conn: &DatabaseConnection) {
    run_migrations_for_testing(db, Migrator::migrations())
        .await
        .expect("the migrations apply");
    // A second run finds nothing to do.
    run_migrations_for_testing(db, Migrator::migrations())
        .await
        .expect("a second run is a no-op");

    every_table_exists(conn).await;
    every_index_exists(conn).await;
    every_entity_reads(conn).await;
    a_task_round_trips(conn).await;
    small_tables_round_trip(conn).await;
}

async fn every_table_exists(conn: &DatabaseConnection) {
    let backend = conn.get_database_backend();
    for table in schema::all_tables() {
        let quoted = if backend == DatabaseBackend::MySql {
            format!("`{}`", table.name)
        } else {
            format!("\"{}\"", table.name)
        };
        conn.query_one_raw(Statement::from_string(
            backend,
            format!("SELECT COUNT(*) FROM {quoted}"),
        ))
        .await
        .unwrap_or_else(|e| panic!("table {} is missing: {e}", table.name));
    }
}

/// `(index name, definition or column list)` of every index in the schema.
async fn indexes(conn: &DatabaseConnection) -> Vec<(String, String)> {
    let backend = conn.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Postgres => {
            "SELECT indexname AS name, indexdef AS def FROM pg_indexes \
             WHERE schemaname = current_schema()"
        }
        DatabaseBackend::MySql => {
            "SELECT index_name AS name, \
             CAST(GROUP_CONCAT(column_name ORDER BY seq_in_index SEPARATOR ',') AS CHAR) AS def \
             FROM information_schema.statistics WHERE table_schema = DATABASE() \
             GROUP BY table_name, index_name"
        }
        _ => "SELECT name, COALESCE(sql, '') AS def FROM sqlite_master WHERE type = 'index'",
    };
    conn.query_all_raw(Statement::from_string(backend, sql.to_owned()))
        .await
        .expect("the catalog is readable")
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "name").expect("name"),
                row.try_get::<String>("", "def").expect("def"),
            )
        })
        .collect()
}

async fn every_index_exists(conn: &DatabaseConnection) {
    let backend = conn.get_database_backend();
    let found = indexes(conn).await;
    for table in schema::all_tables() {
        for index in table.spec.indexes {
            let name = schema::index_name(&table.name, index);
            let Some((_, def)) = found.iter().find(|(n, _)| *n == name) else {
                panic!("index {name} is missing");
            };
            match (backend, index.filter, index.mysql_columns) {
                (DatabaseBackend::MySql, _, Some(columns)) => {
                    assert_eq!(*def, columns.join(","), "{name}");
                }
                (DatabaseBackend::MySql, _, None) => {
                    assert_eq!(*def, index.columns.join(","), "{name}");
                }
                (_, Some(_), _) => assert!(def.to_uppercase().contains("WHERE"), "{name}: {def}"),
                (_, None, _) => assert!(!def.to_uppercase().contains("WHERE"), "{name}: {def}"),
            }
        }
    }
}

async fn every_entity_reads(conn: &DatabaseConnection) {
    macro_rules! reads {
        ($($module:ident),+ $(,)?) => {$(
            $module::Entity::find()
                .count(conn)
                .await
                .unwrap_or_else(|e| panic!("{} does not read: {e}", stringify!($module)));
        )+};
    }
    reads!(
        concurrency_slot,
        dedup,
        dependency,
        event,
        queue_hold,
        ring_state,
        task,
        task_entry,
        task_notes,
        task_result,
        task_state,
        tenant_concurrency_slot,
        tenant_queue_backlog,
        tenant_wait_counter,
        timer,
        wait_condition,
        worker_session,
    );
}

async fn a_task_round_trips(conn: &DatabaseConnection) {
    let tenant = Uuid::new_v4();
    let created_at = micros(1_800_000_000, 123_456);
    let large = json!({ "items": (0..500).map(|i| json!({"index": i, "text": "an item of the input"})).collect::<Vec<_>>() });
    let large_stored = payload::encode_value(&large, 1024).expect("encodes");
    assert!(payload::is_compressed(&large_stored));
    let small = json!({"greeting": "hello", "n": 1});
    let small_stored = payload::encode_value(&small, 1024).expect("encodes");
    assert!(!payload::is_compressed(&small_stored));

    for (stored, value) in [(large_stored, large), (small_stored, small)] {
        let id = Uuid::now_v7();
        let model = task::Model {
            id,
            ring_slot: 3,
            type_id: Uuid::new_v4(),
            type_revision: "1".to_owned(),
            queue_id: Uuid::new_v4(),
            owner_tenant_id: tenant,
            owner_id: None,
            created_by: Uuid::new_v4(),
            created_by_type: Some("user".to_owned()),
            name: Some("Nightly export \u{2014} \u{591c}\u{9593}".to_owned()),
            name_set_by: None,
            name_set_at: None,
            idempotency_key: Some("key-1".to_owned()),
            cancellable: true,
            parent_task_id: None,
            wait_for_children: false,
            propagate_cancel: true,
            input: stored.clone(),
            retry_policy_json: Some(
                json!({"max_retries": 3, "backoff": {"kind": "fixed", "delay_ms": 500}}),
            ),
            timeouts_json: None,
            sla_deadline: Some(created_at),
            authority_json: json!({"mode": "creator_verified", "checks": []}),
            license_json: None,
            created_at,
        };
        task::ActiveModel::from(model.clone())
            .reset_all()
            .insert(conn)
            .await
            .expect("the task is written");
        let read = task::Entity::find_by_id((id, 3_i16))
            .one(conn)
            .await
            .expect("the task is read")
            .expect("the task exists");
        // Byte-exact payload, value-exact JSON, microsecond-exact time.
        assert_eq!(read, model);
        assert_eq!(read.input, stored);
        assert_eq!(
            payload::decode_value(&read.input, 1 << 20).expect("decodes"),
            value
        );

        // The state row takes its defaults from the schema.
        task_state::ActiveModel {
            task_id: Set(id),
            owner_tenant_id: Set(tenant),
            queue_id: Set(model.queue_id),
            type_id: Set(model.type_id),
            created_by: Set(model.created_by),
            owner_id: Set(model.owner_id),
            created_at: Set(created_at),
            state_code: Set(2),
            bg_slot: Set(17),
            updated_at: Set(created_at),
            ..Default::default()
        }
        .insert(conn)
        .await
        .expect("the state is written");
        let state = task_state::Entity::find_by_id(id)
            .one(conn)
            .await
            .expect("the state is read")
            .expect("the state exists");
        assert_eq!(state.urgency_code, 1);
        assert_eq!(
            (state.priority, state.attempt, state.retry_count),
            (0, 0, 0)
        );
        assert_eq!((state.revision, state.lease_epoch), (0, 0));
        assert!(!state.cancel_requested && !state.resume_pending && !state.parent_limited);
        assert_eq!(state.context, None);
        assert_eq!(state.progress_json, None);
        assert_eq!(state.session_id, None);
        assert_eq!(state.created_at, created_at);
    }
}

async fn small_tables_round_trip(conn: &DatabaseConnection) {
    let tenant = Uuid::new_v4();
    let now = micros(1_800_000_500, 999_999);
    let key: Vec<u8> = (0..32).collect();
    dedup::ActiveModel {
        owner_tenant_id: Set(tenant),
        dedup_key: Set(key.clone()),
        task_id: Set(Uuid::now_v7()),
        request_hash: Set(Some(vec![0xFF; 32])),
        window: Set(3),
        created_at: Set(now),
        expires_at: Set(None),
    }
    .insert(conn)
    .await
    .expect("the identity is written");
    let read = dedup::Entity::find_by_id((tenant, key.clone()))
        .one(conn)
        .await
        .expect("the identity is read")
        .expect("the identity exists");
    assert_eq!(read.dedup_key, key);
    assert_eq!(read.request_hash, Some(vec![0xFF; 32]));
    // The key is unique within the tenant.
    let again = dedup::ActiveModel {
        owner_tenant_id: Set(tenant),
        dedup_key: Set(key),
        task_id: Set(Uuid::now_v7()),
        request_hash: Set(None),
        window: Set(3),
        created_at: Set(now),
        expires_at: Set(None),
    }
    .insert(conn)
    .await;
    assert!(
        again.is_err(),
        "a second holder of the same key must be refused"
    );

    let queue = Uuid::new_v4();
    queue_hold::ActiveModel {
        queue_id: Set(queue),
        reason: Set(Some("maintenance".to_owned())),
        held_by: Set(Some("operator".to_owned())),
        held_by_tenant_id: Set(Some(tenant)),
        held_at: Set(Some(now)),
        until: Set(None),
        ..Default::default()
    }
    .insert(conn)
    .await
    .expect("the hold is written");
    let hold = queue_hold::Entity::find_by_id(queue)
        .one(conn)
        .await
        .expect("the hold is read")
        .expect("the hold exists");
    assert_eq!(hold.held_total_ms, 0);
    assert_eq!(hold.held_at, Some(now));

    let condition = Uuid::now_v7();
    wait_condition::ActiveModel {
        id: Set(condition),
        task_id: Set(Uuid::now_v7()),
        kind_code: Set(3),
        state_code: Set(1),
        on_timeout_code: Set(1),
        mode_code: Set(1),
        input_schema: Set(Some(json!({"type": "object", "required": ["answer"]}))),
        input_prompt: Set(Some("Approve?".to_owned())),
        owner_tenant_id: Set(tenant),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(conn)
    .await
    .expect("the condition is written");
    let read = wait_condition::Entity::find_by_id(condition)
        .one(conn)
        .await
        .expect("the condition is read")
        .expect("the condition exists");
    assert_eq!(
        read.input_schema,
        Some(json!({"type": "object", "required": ["answer"]}))
    );
    assert_eq!(read.event_consume_filter, None);
    assert_eq!(read.eval_failures, 0);

    let note_task = Uuid::now_v7();
    task_notes::ActiveModel {
        task_id: Set(note_task),
        ring_slot: Set(0),
        owner_tenant_id: Set(tenant),
        text: Set("x".repeat(4096)),
        notes_owner: Set(Uuid::new_v4()),
        notes_owner_type: Set(None),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(conn)
    .await
    .expect("the notes are written");
    let notes = task_notes::Entity::find_by_id((note_task, 0_i16))
        .one(conn)
        .await
        .expect("the notes are read")
        .expect("the notes exist");
    assert_eq!(notes.version, 1);
    assert_eq!(notes.text.len(), 4096);
}

use task_engine::config::TaskEngineConfig;
use task_engine::domain::authz::TaskScopes;
use task_engine::domain::catalog::RetrySettings;
use task_engine::domain::catalog::resolve::EffectiveSettings;
use task_engine::domain::error::{DepthDimension, DomainError};
use task_engine::domain::ids;
use task_engine::domain::repos::{
    Cancel, Created, EntryDraft, NotesWrite, Pause, Reenqueue, StoreError, TaskStore, Unpause,
};
use task_engine::domain::tasks::model::{DepthReservation, TaskDraft};
use task_engine::infra::storage::task_store::SqlTaskStore;
use task_engine_sdk::{BackoffKind, TaskState, Urgency};
use toolkit_db::DBProvider;
use toolkit_security::AccessScope;

/// What the task store checks share.
struct StoreFixture {
    provider: DBProvider<DomainError>,
    store: SqlTaskStore,
    tenant: Uuid,
    scope: AccessScope,
    queue_id: Uuid,
    now: OffsetDateTime,
}

impl StoreFixture {
    fn new(db: &Db) -> Self {
        let tenant = Uuid::new_v4();
        Self {
            provider: DBProvider::new(db.clone()),
            store: SqlTaskStore::new(&TaskEngineConfig::default()),
            tenant,
            scope: AccessScope::for_tenants(vec![tenant]),
            queue_id: Uuid::new_v4(),
            now: OffsetDateTime::now_utc()
                .replace_nanosecond(0)
                .expect("a valid time"),
        }
    }

    fn draft(&self, key: u8, limit: u64) -> TaskDraft {
        TaskDraft {
            id: ids::next_v7(),
            tenant_id: self.tenant,
            owner_id: None,
            created_by: Uuid::new_v4(),
            created_by_type: Some("user".to_owned()),
            type_id: Uuid::new_v4(),
            type_revision: "1".to_owned(),
            queue_id: self.queue_id,
            name: Some("a task".to_owned()),
            idempotency_key: format!("key-{key}"),
            dedup_key: [key; 32],
            request_hash: [7; 32],
            cancellable: true,
            propagate_cancel: true,
            input: json!({"text": "x".repeat(10_000), "n": key}),
            input_bytes: 10_020,
            urgency: Urgency::Normal,
            priority: 100,
            state: TaskState::Queued,
            run_after: None,
            sla_deadline: None,
            settings: EffectiveSettings {
                queue_timeout_secs: None,
                assignment_timeout_secs: 30,
                execution_timeout_secs: 600,
                lease_secs: 60,
                lifetime_timeout_secs: Some(86_400),
                retry: RetrySettings {
                    max_retries: 3,
                    max_liveness_requeues: 20,
                    strategy: BackoffKind::Exponential,
                    base_interval_secs: 5,
                    max_interval_secs: 300,
                    jitter_factor: 0.2,
                    non_retryable_codes: vec!["BAD_INPUT".to_owned()],
                },
                retention_days: 30,
                priority: 100,
                registered: false,
                worker_lost_ends: false,
                worker_cancel: false,
            },
            authority: json!({"mode": "worker", "verdicts": []}),
            depth: DepthReservation {
                dimension: DepthDimension::QueueTenant,
                limit,
            },
            event_data: json!({"state": "queued"}),
            now: self.now,
        }
    }
}

/// Exercises the task store on a migrated database: a create, a replay of
/// the same identity, an exact depth limit, and reads under a tenant scope.
/// These are the statements whose SQL differs most between backends
/// (insert that ignores a conflict, guarded counter update, binary columns).
pub async fn check_task_store(db: &Db) {
    let fixture = StoreFixture::new(db);
    let first = check_create_and_replay(&fixture).await;
    check_depth_limit(&fixture).await;
    check_counts_and_scopes(&fixture, first).await;
    check_claim(&fixture).await;
    check_work(&fixture).await;
    check_background(&fixture).await;
    check_register(db).await;
    check_racing_claims(db).await;
}

/// Claims that pick the same tasks at the same time leave the depth counter
/// exact. A claim that lost a task must not give back a place it never
/// took: the counter would grow, and the late change of its row would make
/// the claims wait for each other.
async fn check_racing_claims(db: &Db) {
    use sea_orm::{ColumnTrait, QueryFilter};
    use toolkit_db::secure::SecureEntityExt;

    const TASKS: u8 = 6;
    let fixture = StoreFixture::new(db);
    let claims = SqlClaimStore::new(&TaskEngineConfig::default());
    let conn = fixture.provider.conn().expect("a connection");
    for wave in 0..5_u8 {
        for key in 0..TASKS {
            fixture
                .store
                .create(
                    &conn,
                    &fixture.scope,
                    &AccessScope::allow_all(),
                    &fixture.draft(wave * TASKS + key, u64::from(TASKS)),
                )
                .await
                .expect("the queue has room: its counter is exact");
        }
        let round = |worker: u8| ClaimRound {
            queues: vec![QueuePlan {
                queue_id: fixture.queue_id,
                order: QueueOrder::Fifo,
                global_limit: 0,
                tenant_limit: 0,
            }],
            want: u32::from(TASKS),
            worker_subject: Uuid::new_v4(),
            worker_id: format!("racer-{wave}-{worker}"),
            session_id: None,
            session_lease_secs: 60,
            default_assignment_secs: 30,
            budgets: Budgets {
                page: 10,
                rows_max: 100,
                probes_max: 100,
                counter_shards: 8,
            },
            tenant_cursors: HashMap::new(),
            now: fixture.now,
        };
        let racers = (0..4_u8).map(|worker| claim_round(&fixture, &claims, round(worker)));
        let mut won = 0;
        for outcome in futures_util::future::join_all(racers).await {
            // A round that the database stopped took nothing.
            won += outcome.map_or(0, |outcome| outcome.won.len());
        }
        // What the racers left is taken now, one round after another.
        for worker in 10..20_u8 {
            if won == usize::from(TASKS) {
                break;
            }
            won += claim_round(&fixture, &claims, round(worker))
                .await
                .expect("a round")
                .won
                .len();
        }
        assert_eq!(
            won,
            usize::from(TASKS),
            "wave {wave}: every task is taken once"
        );
        let counted: i64 = tenant_queue_backlog::Entity::find()
            .filter(tenant_queue_backlog::Column::OwnerTenantId.eq(fixture.tenant))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .all(&conn)
            .await
            .expect("the counters")
            .iter()
            .map(|row| i64::from(row.used))
            .sum();
        assert_eq!(
            counted, 0,
            "wave {wave}: the queue is empty, and its counter says so"
        );
    }
}

/// A register: the task is written running and held, in a session of its
/// own, under the guarded slot counters; a full queue refuses it whole.
async fn check_register(db: &Db) {
    use task_engine::domain::tasks::model::Registration;

    // A queue of its own: the counters of the other checks do not count.
    let fixture = StoreFixture::new(db);
    let engine = AccessScope::allow_all();
    let registration = |worker: &str| Registration {
        worker_id: worker.to_owned(),
        session_id: ids::next_v7(),
        lease_token: Uuid::new_v4(),
        global_limit: 0,
        tenant_limit: 1,
    };
    let running = |key| {
        let mut draft = fixture.draft(key, 0);
        draft.state = TaskState::Running;
        draft.settings.registered = true;
        draft.settings.worker_lost_ends = true;
        draft
    };
    let register = |draft: TaskDraft, registration: Registration| {
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        let engine = engine.clone();
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                store
                    .register(tx, &scope, &engine, &draft, &registration)
                    .await
                    .map_err(DomainError::from)
            })
        })
    };

    let first = running(101);
    let held = registration("runner-1");
    let created = register(first.clone(), held.clone())
        .await
        .expect("registered");
    let Created::New(record) = created else {
        panic!("the first register must write the task");
    };
    assert_eq!(record.state, TaskState::Running);
    assert_eq!(
        (record.attempt, record.lease_token),
        (1, Some(held.lease_token))
    );
    let conn = fixture.provider.conn().expect("a connection");
    let session = fixture
        .store
        .held_session(&conn, &engine, first.id, fixture.now)
        .await
        .expect("read")
        .expect("the task has its session");
    assert_eq!(session.session_id, held.session_id);
    assert_eq!(
        session.lease_until,
        fixture.now + time::Duration::seconds(i64::from(first.settings.lease_secs))
    );
    // It is in no queue.
    assert_eq!(
        fixture
            .store
            .queued_count(&conn, &engine, Some(fixture.queue_id))
            .await
            .expect("a count"),
        0
    );

    // The same identity again writes nothing.
    let again = register(running(101), registration("runner-1"))
        .await
        .expect("answered");
    assert!(matches!(again, Created::Duplicate { task_id, .. } if task_id == first.id));

    // The tenant's one slot is taken: the next register is refused and
    // leaves nothing behind.
    let second = running(102);
    let refused = register(second.clone(), registration("runner-2")).await;
    assert!(
        matches!(refused, Err(DomainError::ConcurrencyLimit { .. })),
        "{refused:?}"
    );
    let conn = fixture.provider.conn().expect("a connection");
    assert!(
        fixture
            .store
            .find(&conn, &fixture.scope, second.id)
            .await
            .expect("read")
            .is_none()
    );
}

/// The claim protocol: order, the guarded counters, the guarded take.
async fn check_claim(fixture: &StoreFixture) {
    let claims = SqlClaimStore::new(&TaskEngineConfig::default());
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let session_id = claims
        .open_session(&conn, worker, "worker-1", 60, fixture.now)
        .await
        .expect("a session");
    let live = claims
        .session_is_live(&conn, session_id, worker, "worker-1", fixture.now)
        .await
        .expect("read");
    assert!(live);
    // Three tasks are queued in the fixture's queue; two may run at once.
    let round = ClaimRound {
        queues: vec![QueuePlan {
            queue_id: fixture.queue_id,
            order: QueueOrder::Fifo,
            global_limit: 2,
            tenant_limit: 2,
        }],
        want: 5,
        worker_subject: worker,
        worker_id: "worker-1".to_owned(),
        session_id: Some(session_id),
        session_lease_secs: 60,
        default_assignment_secs: 30,
        budgets: Budgets {
            page: 2,
            rows_max: 100,
            probes_max: 100,
            counter_shards: 8,
        },
        tenant_cursors: HashMap::new(),
        now: fixture.now,
    };
    check_claim_limits(fixture, &claims, &round).await;
    check_claim_drain(fixture, &claims, &round).await;
    check_claim_critical(fixture, &claims, &round).await;
    check_claim_fifo(fixture, &claims, &round).await;
    check_claim_policy(fixture, &claims, &round).await;
    check_claim_rollback(fixture, &claims, round).await;
}

/// A scope of the fixture's tenant with more limits of a policy: each is
/// on a column of the live and of the ended task rows.
fn policy_scope(fixture: &StoreFixture, limits: &[(&str, Uuid)]) -> AccessScope {
    use toolkit_security::{ScopeConstraint, ScopeFilter, pep_properties};

    let mut filters = vec![ScopeFilter::in_uuids(
        pep_properties::OWNER_TENANT_ID,
        vec![fixture.tenant],
    )];
    for (property, value) in limits {
        filters.push(ScopeFilter::in_uuids(*property, vec![*value]));
    }
    AccessScope::single(ScopeConstraint::new(filters))
}

/// Limits of a policy that cover no queued task of the round's queue:
/// nothing is taken, and the cheap look says so. A queued task has no
/// holder, and the tasks of these checks have no owner.
async fn check_claim_policy_gives_nothing(
    fixture: &StoreFixture,
    claims: &SqlClaimStore,
    round: &ClaimRound,
) {
    let conn = fixture.provider.conn().expect("a connection");
    let queue_id = round.queues[0].queue_id;
    for nothing in [
        ("created_by", Uuid::new_v4()),
        ("type_id", Uuid::new_v4()),
        ("queue_id", Uuid::new_v4()),
        ("owner_id", Uuid::new_v4()),
        ("assignee_subject", Uuid::new_v4()),
        ("id", Uuid::new_v4()),
    ] {
        let scope = policy_scope(fixture, &[nothing]);
        let looked = claims
            .has_queued(&conn, &scope, queue_id)
            .await
            .expect("read");
        assert!(!looked, "{}", nothing.0);
        let idle = claim_round_as(fixture, claims, scope, round.clone())
            .await
            .expect("a round");
        assert!(idle.won.is_empty(), "{}", nothing.0);
    }
}

/// A claim under a policy for one creator, one type, an owner or a
/// holder: the read that chooses tasks and the update that takes each
/// are under the policy in full, and the rows around a taken task are
/// found by the tenant.
async fn check_claim_policy(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    let everyone = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let queue_id = Uuid::new_v4();
    let mut drafts = Vec::new();
    for key in 70..73_u8 {
        let mut draft = fixture.draft(key, 10);
        draft.queue_id = queue_id;
        fixture
            .store
            .create(&conn, &fixture.scope, &everyone, &draft)
            .await
            .expect("created");
        drafts.push(draft);
    }
    let mut round = unlimited(round);
    round.queues[0].queue_id = queue_id;
    round.want = 3;
    let won = |outcome: &RoundOutcome| outcome.won.iter().map(|task| task.id).collect::<Vec<_>>();
    let has = |scope: AccessScope| {
        let conn = &conn;
        async move {
            claims
                .has_queued(conn, &scope, queue_id)
                .await
                .expect("read")
        }
    };

    check_claim_policy_gives_nothing(fixture, claims, &round).await;

    // The creator of the last task: the two before it are passed over.
    let by_creator = policy_scope(fixture, &[("created_by", drafts[2].created_by)]);
    assert!(has(by_creator.clone()).await);
    let first = claim_round_as(fixture, claims, by_creator.clone(), round.clone())
        .await
        .expect("a round");
    assert_eq!(won(&first), vec![drafts[2].id]);
    assert_eq!(first.won[0].created_by, drafts[2].created_by);
    assert!(!has(by_creator).await, "its only task is taken");

    // The type of the first task, in its queue.
    let by_type = policy_scope(
        fixture,
        &[("type_id", drafts[0].type_id), ("queue_id", queue_id)],
    );
    let second = claim_round_as(fixture, claims, by_type, round.clone())
        .await
        .expect("a round");
    assert_eq!(won(&second), vec![drafts[0].id]);

    // The task itself.
    let by_id = policy_scope(fixture, &[("id", drafts[1].id)]);
    let third = claim_round_as(fixture, claims, by_id, round.clone())
        .await
        .expect("a round");
    assert_eq!(won(&third), vec![drafts[1].id]);
    // Every taken task has its claim in the history, written under the
    // tenants of the policy.
    for draft in &drafts {
        let (events, _, _) = fixture
            .store
            .events(&conn, &fixture.scope, draft.id, None, None)
            .await
            .expect("the history");
        assert!(
            events
                .iter()
                .any(|event| event.event_type == task_engine_sdk::TaskEventType::TaskClaimed),
            "the claim of {} is in its history",
            draft.id
        );
    }
}

/// One attempt to claim, in its own transaction.
async fn claim_round(
    fixture: &StoreFixture,
    claims: &SqlClaimStore,
    round: ClaimRound,
) -> Result<RoundOutcome, DomainError> {
    claim_round_as(fixture, claims, fixture.scope.clone(), round).await
}

/// A claim round of a worker that may take what `scope` covers.
async fn claim_round_as(
    fixture: &StoreFixture,
    claims: &SqlClaimStore,
    scope: AccessScope,
    round: ClaimRound,
) -> Result<RoundOutcome, DomainError> {
    let claims = claims.clone();
    let scope = TaskScopes::new(scope);
    // The transaction the claim service opens for a round.
    let tx_config = claim_tx(fixture.provider.db().db_engine());
    fixture
        .provider
        .transaction_with_config(tx_config, move |tx| {
            Box::pin(async move {
                claims
                    .claim_once(tx, &scope, &round)
                    .await
                    .map_err(DomainError::from)
            })
        })
        .await
}

fn unlimited(round: &ClaimRound) -> ClaimRound {
    let mut round = round.clone();
    round.queues[0].global_limit = 0;
    round.queues[0].tenant_limit = 0;
    round
}

async fn check_claim_limits(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    let conn = fixture.provider.conn().expect("a connection");
    let first = claim_round(fixture, claims, round.clone())
        .await
        .expect("a round");
    assert_eq!(first.won.len(), 2, "the limit of two is exact");
    assert!(first.skipped_for_capacity, "the third task was passed over");
    assert!(first.won[0].id < first.won[1].id, "oldest first");
    let lease_until = fixture.now + time::Duration::seconds(60);
    assert_eq!(first.lease_until, Some(lease_until));
    for record in &first.won {
        assert_eq!(record.state, TaskState::Claimed);
        assert_eq!((record.attempt, record.lease_epoch), (1, 1));
        assert!(record.lease_token.is_some());
        let stored = fixture
            .store
            .find(&conn, &fixture.scope, record.id)
            .await
            .expect("read")
            .expect("the task exists");
        assert_eq!(stored.state, TaskState::Claimed);
        assert_eq!(stored.lease_token, record.lease_token);
        assert_eq!(stored.assignment, record.assignment);
    }
    // No slot is left: the round takes nothing and says why.
    let second = claim_round(fixture, claims, round.clone())
        .await
        .expect("a round");
    assert!(second.won.is_empty());
    assert!(second.skipped_for_capacity);
}

async fn check_claim_drain(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    let conn = fixture.provider.conn().expect("a connection");
    // Without limits the last task is taken, and then the queue is empty.
    let third = claim_round(fixture, claims, unlimited(round))
        .await
        .expect("a round");
    assert_eq!(third.won.len(), 1);
    let fourth = claim_round(fixture, claims, unlimited(round))
        .await
        .expect("a round");
    assert!(fourth.won.is_empty());
    assert!(!fourth.skipped_for_capacity);
    let count = fixture
        .store
        .queued_count(&conn, &AccessScope::allow_all(), Some(fixture.queue_id))
        .await
        .expect("counted");
    assert_eq!(count, 0);
}

/// A claim reads past the critical tasks of a tenant at its limit and takes
/// the critical task behind them; and places held in a counter shard of an
/// old layout count against the limit of the queue.
async fn check_claim_critical(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    use task_engine::domain::dispatch::SlotKey;
    use task_engine::infra::storage::counters;

    let everyone = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let queue_id = Uuid::new_v4();
    // Four critical tasks of one tenant, then one of another. All were
    // created at the same moment: their identifiers give the order.
    let mut tasks = Vec::new();
    for key in 40..45_u8 {
        let mut draft = fixture.draft(key, 10);
        draft.queue_id = queue_id;
        draft.urgency = Urgency::Critical;
        if key == 44 {
            draft.tenant_id = Uuid::new_v4();
        }
        fixture
            .store
            .create(&conn, &everyone, &everyone, &draft)
            .await
            .expect("created");
        tasks.push(draft.id);
    }
    let mut round = round.clone();
    round.queues[0] = QueuePlan {
        queue_id,
        order: QueueOrder::Fifo,
        global_limit: 0,
        tenant_limit: 2,
    };
    let won = |outcome: RoundOutcome| outcome.won.iter().map(|task| task.id).collect::<Vec<_>>();

    round.want = 2;
    let first = claim_round_as(fixture, claims, everyone.clone(), round.clone())
        .await
        .expect("a round");
    assert_eq!(won(first), tasks[..2], "the oldest two, in order");
    // The tenant is at its limit and its other two are the oldest
    // critical tasks of the queue. A claim for one task reads on.
    round.want = 1;
    let second = claim_round_as(fixture, claims, everyone.clone(), round.clone())
        .await
        .expect("a round");
    assert_eq!(won(second), tasks[4..], "the task behind the full tenant");

    // Two tasks of the queue still run in a shard that its counter had
    // before the limit was lowered to three: one more may start.
    let old_shard = (
        SlotKey {
            tenant: None,
            queue: queue_id,
        },
        5,
    );
    counters::ensure_slot_row(&conn, &everyone, old_shard, 2, fixture.now)
        .await
        .expect("a counter row");
    let held = counters::change_slot(&conn, &everyone, old_shard, 2, 2, fixture.now)
        .await
        .expect("a counter");
    assert!(held);
    round.queues[0].tenant_limit = 0;
    round.queues[0].global_limit = 3;
    round.want = 5;
    let third = claim_round_as(fixture, claims, everyone, round)
        .await
        .expect("a round");
    assert!(third.skipped_for_capacity);
    assert_eq!(won(third), tasks[2..3], "one place is left of the three");
    // The two tasks of the old shard end: their places go back to it.
    let back = counters::change_slot(
        &conn,
        &AccessScope::allow_all(),
        old_shard,
        -2,
        2,
        fixture.now,
    )
    .await
    .expect("a counter");
    assert!(back);
}

/// A `fifo` queue in which one tenant is at its limit with more queued
/// tasks at the head than a claim may read. The claim leaves the tenant
/// out of its further reads and reaches the task behind them; a queue at
/// its own limit costs one read.
async fn check_claim_fifo(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    let everyone = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let queue_id = Uuid::new_v4();
    // Six tasks of one tenant, then one of another, then one more of the
    // first. All were created at the same moment and with one priority:
    // their identifiers give the order.
    let mut tasks = Vec::new();
    for key in 50..58_u8 {
        let mut draft = fixture.draft(key, 10);
        draft.queue_id = queue_id;
        if key == 56 {
            draft.tenant_id = Uuid::new_v4();
        }
        fixture
            .store
            .create(&conn, &everyone, &everyone, &draft)
            .await
            .expect("created");
        tasks.push(draft.id);
    }
    let mut round = round.clone();
    round.queues[0] = QueuePlan {
        queue_id,
        order: QueueOrder::Fifo,
        global_limit: 2,
        tenant_limit: 1,
    };
    round.budgets.page = 2;
    round.budgets.rows_max = 4;
    round.want = 1;
    let won = |outcome: &RoundOutcome| outcome.won.iter().map(|task| task.id).collect::<Vec<_>>();

    let first = claim_round_as(fixture, claims, everyone.clone(), round.clone())
        .await
        .expect("a round");
    assert_eq!(won(&first), tasks[..1], "the oldest task");
    // Five tasks of the full tenant are at the head, and the claim may
    // read four rows.
    let second = claim_round_as(fixture, claims, everyone.clone(), round.clone())
        .await
        .expect("a round");
    assert_eq!(won(&second), tasks[6..7], "the task behind the full tenant");
    assert!(second.skipped_for_capacity);
    assert_eq!(
        second.rows_read, 3,
        "one page of the full tenant, then the one row of the other"
    );
    // Two tasks run, and the queue runs two at once: nothing can be taken,
    // and one page is all that is read.
    round.want = 3;
    let third = claim_round_as(fixture, claims, everyone, round)
        .await
        .expect("a round");
    assert!(third.won.is_empty());
    assert!(third.skipped_for_capacity);
    assert_eq!(third.rows_read, 2, "a full queue ends the read");
}

async fn check_claim_rollback(fixture: &StoreFixture, claims: &SqlClaimStore, round: ClaimRound) {
    let conn = fixture.provider.conn().expect("a connection");
    // An unknown session takes nothing: the whole round is rolled back.
    let late = fixture.draft(9, 10);
    fixture
        .store
        .create(&conn, &fixture.scope, &fixture.scope, &late)
        .await
        .expect("created");
    let mut stale = unlimited(&round);
    stale.session_id = Some(Uuid::new_v4());
    let refused = claim_round(fixture, claims, stale).await;
    assert!(matches!(refused, Err(DomainError::SessionExpired)));
    let untouched = fixture
        .store
        .find(&conn, &fixture.scope, late.id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(untouched.state, TaskState::Queued);
    check_idle_claim(fixture, claims, &round).await;
}

/// The parts of a claim that ADR-0020 adds: the cheap look for queued
/// work, and the session that is opened only when a task is taken.
async fn check_idle_claim(fixture: &StoreFixture, claims: &SqlClaimStore, round: &ClaimRound) {
    let conn = fixture.provider.conn().expect("a connection");
    let has = |scope: AccessScope, queue_id: Uuid| {
        let conn = &conn;
        async move {
            claims
                .has_queued(conn, &scope, queue_id)
                .await
                .expect("read")
        }
    };
    // One task is queued in the fixture's queue, for the fixture's tenant.
    assert!(has(fixture.scope.clone(), fixture.queue_id).await);
    // The look at the queue as a whole, which every scope shares.
    assert!(has(AccessScope::allow_all(), fixture.queue_id).await);
    assert!(!has(AccessScope::allow_all(), Uuid::new_v4()).await);
    assert!(!has(fixture.scope.clone(), Uuid::new_v4()).await);
    assert!(!has(AccessScope::for_tenant(Uuid::new_v4()), fixture.queue_id).await);

    // A round without a session that takes nothing opens none.
    let mut nowhere = unlimited(round);
    nowhere.session_id = None;
    nowhere.queues[0].queue_id = Uuid::new_v4();
    let idle = claim_round(fixture, claims, nowhere)
        .await
        .expect("an empty round");
    assert!(idle.won.is_empty());
    assert_eq!(idle.session_id, None);

    // One that takes a task opens it in the same transaction, for this
    // worker only. The transaction is rolled back: later checks find the
    // task queued.
    let mut first = unlimited(round);
    first.session_id = None;
    first.want = 1;
    let worker = first.worker_subject;
    let now = fixture.now;
    let store = claims.clone();
    let scope = TaskScopes::new(fixture.scope.clone());
    let tx_config = claim_tx(fixture.provider.db().db_engine());
    let undone = fixture
        .provider
        .transaction_with_config(tx_config, move |tx| {
            Box::pin(async move {
                let outcome = store
                    .claim_once(tx, &scope, &first)
                    .await
                    .map_err(DomainError::from)?;
                assert_eq!(outcome.won.len(), 1);
                let session_id = outcome.session_id.expect("the first task opens a session");
                assert!(outcome.lease_until.is_some());
                let live = |name: &'static str| {
                    let store = &store;
                    async move {
                        store
                            .session_is_live(tx, session_id, worker, name, now)
                            .await
                            .map_err(DomainError::from)
                    }
                };
                assert!(live("worker-1").await?);
                assert!(!live("worker-2").await?);
                Err::<(), DomainError>(DomainError::SessionExpired)
            })
        })
        .await;
    assert!(matches!(undone, Err(DomainError::SessionExpired)));
    assert!(has(fixture.scope.clone(), fixture.queue_id).await);
}

async fn check_create_and_replay(fixture: &StoreFixture) -> Uuid {
    let (store, scope, now) = (&fixture.store, &fixture.scope, fixture.now);
    let draft = |key, limit| fixture.draft(key, limit);
    // A create writes the task, and it reads back equal.
    let first = draft(1, 2);
    let conn = fixture.provider.conn().expect("a connection");
    let created = store
        .create(&conn, scope, scope, &first)
        .await
        .expect("created");
    let Created::New(record) = created else {
        panic!("the first create must write the task");
    };
    assert_eq!(record.id, first.id);
    assert_eq!(record.input, first.input);
    assert_eq!(record.state, TaskState::Queued);
    assert_eq!(record.settings.as_ref(), Some(&first.settings));
    assert_eq!(record.created_at, now);
    let found = store
        .find(&conn, scope, first.id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(found, *record);

    // The same identity again writes nothing and names the holder.
    let mut replay = draft(1, 2);
    replay.request_hash = [9; 32];
    let again = store
        .create(&conn, scope, scope, &replay)
        .await
        .expect("answered");
    assert_eq!(
        again,
        Created::Duplicate {
            task_id: first.id,
            request_hash: Some(vec![7; 32]),
        }
    );
    assert!(
        store
            .find(&conn, scope, replay.id)
            .await
            .expect("read")
            .is_none()
    );
    first.id
}

async fn check_depth_limit(fixture: &StoreFixture) {
    let (store, scope, provider) = (&fixture.store, &fixture.scope, &fixture.provider);
    let draft = |key, limit| fixture.draft(key, limit);
    let conn = provider.conn().expect("a connection");
    // The depth limit is exact, and a refused create rolls back whole.
    store
        .create(&conn, scope, scope, &draft(2, 2))
        .await
        .expect("the second place");
    let third = draft(3, 2);
    let refused = {
        let store = store.clone();
        let scope = scope.clone();
        let third = third.clone();
        provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .create(tx, &scope, &scope, &third)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
    };
    assert!(
        matches!(
            refused,
            Err(DomainError::DepthLimit {
                dimension: DepthDimension::QueueTenant,
                ..
            })
        ),
        "{refused:?}"
    );
    // Its identity is free again: with room, the same create succeeds.
    let mut retry = third.clone();
    retry.depth.limit = 3;
    assert!(matches!(
        store.create(&conn, scope, scope, &retry).await,
        Ok(Created::New(_))
    ));
    let full = store.create(&conn, scope, scope, &draft(4, 3)).await;
    assert!(matches!(
        full,
        Err(StoreError::DepthLimit(DepthDimension::QueueTenant))
    ));
}

async fn check_counts_and_scopes(fixture: &StoreFixture, first: Uuid) {
    let (store, scope, queue_id) = (&fixture.store, &fixture.scope, fixture.queue_id);
    let conn = fixture.provider.conn().expect("a connection");
    // Counts and scopes.
    let everything = AccessScope::allow_all();
    let count = |queue| store.queued_count(&conn, &everything, Some(queue));
    assert_eq!(count(queue_id).await.expect("counted"), 3);
    assert_eq!(count(Uuid::new_v4()).await.expect("counted"), 0);
    let stranger = AccessScope::for_tenants(vec![Uuid::new_v4()]);
    assert!(
        store
            .find(&conn, &stranger, first)
            .await
            .expect("read")
            .is_none()
    );
    let (events, next, _) = store
        .events(&conn, scope, first, None, None)
        .await
        .expect("history");
    assert_eq!((events.len(), next), (1, None));
    assert!(
        store
            .events(&conn, &stranger, first, None, None)
            .await
            .expect("read")
            .0
            .is_empty()
    );
}

/// Worker writes: start, heartbeat, release, finish, and the slots they free.
async fn check_work(fixture: &StoreFixture) {
    let config = TaskEngineConfig::default();
    let claims = SqlClaimStore::new(&config);
    let work = SqlWorkStore::new(&config);
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let session_id = claims
        .open_session(&conn, worker, "worker-2", 60, fixture.now)
        .await
        .expect("a session");
    // The claim checks left two slots of this queue in use and one task
    // queued. With one more task and a limit of four, both are claimed.
    let extra = fixture.draft(20, 10);
    fixture
        .store
        .create(&conn, &fixture.scope, &fixture.scope, &extra)
        .await
        .expect("created");
    let round = ClaimRound {
        queues: vec![QueuePlan {
            queue_id: fixture.queue_id,
            order: QueueOrder::Fifo,
            global_limit: 4,
            tenant_limit: 4,
        }],
        want: 5,
        worker_subject: worker,
        worker_id: "worker-2".to_owned(),
        session_id: Some(session_id),
        session_lease_secs: 60,
        default_assignment_secs: 30,
        budgets: Budgets {
            page: 10,
            rows_max: 100,
            probes_max: 100,
            counter_shards: 8,
        },
        tenant_cursors: HashMap::new(),
        now: fixture.now,
    };
    let won = claim_round(fixture, &claims, round.clone())
        .await
        .expect("a round")
        .won;
    assert_eq!(won.len(), 2);
    let fence_of = |record: &task_engine::domain::tasks::model::TaskRecord| Fence {
        task_id: record.id,
        lease_token: record.lease_token.expect("a token"),
        subject: worker,
    };
    let (kept, given_back) = (fence_of(&won[0]), fence_of(&won[1]));

    check_work_start_and_beat(fixture, &work, session_id, kept, given_back).await;
    check_work_release(fixture, &work, &claims, &round, given_back).await;
    check_work_finish(fixture, &work, &claims, &round, kept).await;
}

async fn check_work_start_and_beat(
    fixture: &StoreFixture,
    work: &SqlWorkStore,
    session_id: Uuid,
    kept: Fence,
    other: Fence,
) {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let started = work
        .start(&conn, &fixture.scope, &kept, 3_600, fixture.now)
        .await
        .expect("a start")
        .expect("the lease is good");
    assert_eq!(started.state, TaskState::Running);
    let again = work
        .start(&conn, &fixture.scope, &kept, 3_600, fixture.now)
        .await
        .expect("a start")
        .expect("a replay");
    assert_eq!(again.revision, started.revision);
    let stale = Fence {
        lease_token: Uuid::new_v4(),
        ..kept
    };
    let refused = work
        .start(&conn, &fixture.scope, &stale, 3_600, fixture.now)
        .await
        .expect("a start");
    assert!(refused.is_none());

    let beat = work
        .heartbeat(
            &conn,
            &engine,
            session_id,
            kept.subject,
            &[kept, stale, other],
            fixture.now,
        )
        .await
        .expect("a heartbeat")
        .expect("the session is live");
    assert_eq!(beat.lease_until, fixture.now + time::Duration::seconds(60));
    let live: Vec<bool> = beat
        .leases
        .iter()
        .map(|(_, flags)| flags.is_some())
        .collect();
    assert_eq!(live, vec![true, false, true]);
    let stranger = work
        .heartbeat(
            &conn,
            &engine,
            session_id,
            Uuid::new_v4(),
            &[kept],
            fixture.now,
        )
        .await
        .expect("a heartbeat");
    assert!(stranger.is_none());
    let view = work
        .lease_view(&conn, &engine, kept.task_id)
        .await
        .expect("read")
        .expect("the task is live");
    assert!(view.held_by(&kept));
    assert!(!view.held_by(&stale));
}

async fn check_work_release(
    fixture: &StoreFixture,
    work: &SqlWorkStore,
    claims: &SqlClaimStore,
    round: &ClaimRound,
    fence: Fence,
) {
    let requeue = requeue_now(fixture, fence.subject);
    let released = {
        let work = work.clone();
        let scope = fixture.scope.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    work.release(tx, &scope, &scope, &fence, &requeue)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("released")
    };
    assert_eq!(released.record.state, TaskState::Queued);
    assert!(released.slot_freed, "the task held a slot under the limit");
    assert!(released.record.lease_token.is_none());
    assert!(released.record.assignment.is_none());
    // The slot came back: the same task is claimed again under the limit,
    // in the same attempt and with a higher epoch.
    let again = claim_round(fixture, claims, round.clone())
        .await
        .expect("a round")
        .won;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].id, fence.task_id);
    assert_eq!((again[0].attempt, again[0].lease_epoch), (1, 2));
}

async fn check_work_finish(
    fixture: &StoreFixture,
    work: &SqlWorkStore,
    claims: &SqlClaimStore,
    round: &ClaimRound,
    fence: Fence,
) {
    let conn = fixture.provider.conn().expect("a connection");
    let ending = Ending {
        state: TaskState::Completed,
        code: TaskResultCode::Success,
        output: Some(json!({"pages": 3})),
        error: None,
        warnings: Vec::new(),
        actor: Actor::Subject(fence.subject),
        timed_out: None,
        own_cancel: false,
        now: fixture.now,
    };
    let finish = |ending: Ending| {
        let work = work.clone();
        let scope = fixture.scope.clone();
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                work.finish(tx, &scope, &scope, &fence, &ending)
                    .await
                    .map_err(DomainError::from)
            })
        })
    };
    let done = finish(ending.clone()).await.expect("finished");
    assert_eq!(done.record.state, TaskState::Completed);
    assert!(done.slot_freed, "the task held a slot under the limit");
    assert!(done.wakes_claims());
    assert_eq!(done.record.terminal_at, Some(fixture.now));
    let result = done.record.result.expect("a result");
    assert_eq!(result.code, TaskResultCode::Success);
    assert_eq!(result.output, Some(json!({"pages": 3})));
    // The task is read back from its result row, with the token of the
    // lease that finished it.
    let stored = fixture
        .store
        .find(&conn, &fixture.scope, fence.task_id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(stored.state, TaskState::Completed);
    assert_eq!(stored.lease_token, Some(fence.lease_token));
    // A second end finds no live task.
    let twice = finish(ending).await;
    assert!(matches!(twice, Err(DomainError::LeaseLost)));

    // Three slots of four are in use again: one more task fits, the next
    // one does not.
    for key in [21, 22] {
        fixture
            .store
            .create(
                &conn,
                &fixture.scope,
                &AccessScope::allow_all(),
                &fixture.draft(key, 10),
            )
            .await
            .expect("created");
    }
    let last = claim_round(fixture, claims, round.clone())
        .await
        .expect("a round");
    assert_eq!(last.won.len(), 1, "the finished task gave its slot back");
    assert!(last.skipped_for_capacity);
}

const EVERY_SLOT: (i16, i16) = (0, 1023);
const RULES: ScanRules = ScanRules {
    queued_limit: 10,
    deferred_limit: 10,
};

fn timer_claim(token: &str) -> TimerClaim<'_> {
    timer_claim_in(EVERY_SLOT, token)
}

fn timer_claim_in(slots: (i16, i16), token: &str) -> TimerClaim<'_> {
    TimerClaim {
        slots,
        limit: 100,
        token,
        claim_secs: 60,
    }
}

/// One piece of background work on a task, in its own transaction.
async fn end_lease(
    fixture: &StoreFixture,
    background: &SqlBackgroundStore,
    task_id: Uuid,
    cause: LeaseEndCause,
    now: OffsetDateTime,
) -> Outcome {
    let background = background.clone();
    fixture
        .provider
        .transaction(move |tx| {
            Box::pin(async move {
                background
                    .end_lease(tx, &AccessScope::allow_all(), task_id, cause, &RULES, now)
                    .await
                    .map_err(DomainError::from)
            })
        })
        .await
        .expect("a lease end")
}

/// Background work: due timers, silent sessions, missed deadlines.
async fn check_background(fixture: &StoreFixture) {
    let config = TaskEngineConfig::default();
    let background = SqlBackgroundStore::new(&config);
    let task_id = check_scheduled_start(fixture, &background).await;
    check_unknown_timer(fixture, &background, task_id).await;
    check_lost_worker(fixture, &background, task_id).await;
    let failed = check_execution_timeout(fixture, &background).await;
    check_manual_retry(fixture, failed).await;
    check_wait(fixture, &background, failed).await;
    check_tracking(fixture).await;
    check_search(fixture).await;
    check_controls(fixture, failed).await;
    check_queue_hold(fixture).await;
    check_racing_holds(fixture).await;
    check_reconcile_level(fixture).await;
    check_database_clock(fixture, &background).await;
    check_contention(fixture).await;
    check_cleanup(fixture).await;
}

/// A timer that could not be fired is given back. Another instance
/// changes nothing by asking; the one that holds it sets the moment from
/// which any instance takes it again. It ends taken by `node-a` again.
async fn check_timer_given_back(
    fixture: &StoreFixture,
    background: &SqlBackgroundStore,
    timer_id: Uuid,
    own_slot: task_engine::domain::repos::SlotRange,
    start: OffsetDateTime,
) {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let again_at = start + time::Duration::seconds(5);
    background
        .retry_timer(&conn, &engine, timer_id, "node-b", start)
        .await
        .expect("not its timer");
    // Had that been taken, the timer would be free from `start` on.
    let not_freed = background
        .claim_due_timers(
            &conn,
            &engine,
            timer_claim_in(own_slot, "node-b"),
            start + time::Duration::seconds(1),
        )
        .await
        .expect("a scan");
    assert!(
        not_freed.iter().all(|taken| taken.id != timer_id),
        "only the instance that holds a timer gives it back"
    );
    background
        .retry_timer(&conn, &engine, timer_id, "node-a", again_at)
        .await
        .expect("given back");
    let too_early = background
        .claim_due_timers(&conn, &engine, timer_claim("node-b"), again_at)
        .await
        .expect("a scan");
    assert!(too_early.iter().all(|taken| taken.id != timer_id));
    let retaken = background
        .claim_due_timers(
            &conn,
            &engine,
            timer_claim_in(own_slot, "node-a"),
            again_at + time::Duration::seconds(1),
        )
        .await
        .expect("a scan");
    assert!(
        retaken.iter().any(|taken| taken.id == timer_id),
        "a timer that was given back is taken again after its moment"
    );
}

/// A scheduled task is queued by its timer, once.
async fn check_scheduled_start(fixture: &StoreFixture, background: &SqlBackgroundStore) -> Uuid {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let start = fixture.now + time::Duration::seconds(60);
    let mut draft = fixture.draft(30, 10);
    draft.state = TaskState::Scheduled;
    draft.run_after = Some(start);
    draft.depth = DepthReservation {
        dimension: DepthDimension::TenantDeferred,
        limit: 10,
    };
    fixture
        .store
        .create(&conn, &fixture.scope, &fixture.scope, &draft)
        .await
        .expect("created");

    // A range ends with its last slot: a shard whose range is exactly the
    // slot of the task still finds its timer.
    let slot = task_engine::domain::slots::bg_slot(draft.id);
    let own_slot = (slot, slot);
    let early = background
        .claim_due_timers(&conn, &engine, timer_claim("node-a"), fixture.now)
        .await
        .expect("a scan");
    assert!(early.iter().all(|timer| timer.task_id != draft.id));
    let due = background
        .claim_due_timers(&conn, &engine, timer_claim_in(own_slot, "node-a"), start)
        .await
        .expect("a scan");
    let timer = due
        .iter()
        .find(|timer| timer.task_id == draft.id)
        .expect("the start timer is due")
        .clone();
    // Another instance does not get a timer that is taken.
    let other = background
        .claim_due_timers(&conn, &engine, timer_claim("node-b"), start)
        .await
        .expect("a scan");
    assert!(other.iter().all(|taken| taken.id != timer.id));

    check_timer_given_back(fixture, background, timer.id, own_slot, start).await;

    let fire = |token: &'static str| {
        let background = background.clone();
        let timer = timer.clone();
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                background
                    .fire_timer(tx, &AccessScope::allow_all(), &timer, token, &RULES, start)
                    .await
                    .map_err(DomainError::from)
            })
        })
    };
    assert_eq!(
        fire("node-b").await.expect("fired"),
        Outcome::Nothing,
        "not its timer"
    );
    assert_eq!(fire("node-a").await.expect("fired"), Outcome::Ready);
    assert_eq!(
        fire("node-a").await.expect("fired"),
        Outcome::Nothing,
        "fired once"
    );
    let queued = fixture
        .store
        .find(&conn, &fixture.scope, draft.id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(queued.state, TaskState::Queued);
    assert!(queued.run_after.is_none());
    draft.id
}

/// The round of a worker that takes everything queued in the fixture's queue.
fn greedy_round(fixture: &StoreFixture, worker: Uuid, session_id: Uuid) -> ClaimRound {
    ClaimRound {
        queues: vec![QueuePlan {
            queue_id: fixture.queue_id,
            order: QueueOrder::Fifo,
            global_limit: 0,
            tenant_limit: 0,
        }],
        want: 50,
        worker_subject: worker,
        worker_id: "worker-3".to_owned(),
        session_id: Some(session_id),
        session_lease_secs: 60,
        default_assignment_secs: 30,
        budgets: Budgets {
            page: 10,
            rows_max: 100,
            probes_max: 100,
            counter_shards: 8,
        },
        tenant_cursors: HashMap::new(),
        now: fixture.now,
    }
}

/// A session without heartbeats expires and its task goes back.
async fn check_lost_worker(fixture: &StoreFixture, background: &SqlBackgroundStore, task_id: Uuid) {
    let claims = SqlClaimStore::new(&TaskEngineConfig::default());
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let session_id = claims
        .open_session(&conn, worker, "worker-3", 60, fixture.now)
        .await
        .expect("a session");
    let won = claim_round(fixture, &claims, greedy_round(fixture, worker, session_id))
        .await
        .expect("a round")
        .won;
    assert!(won.iter().any(|record| record.id == task_id));

    // In time nothing expires; after the lease the session does.
    let soon = fixture.now + time::Duration::seconds(30);
    let late = fixture.now + time::Duration::seconds(61);
    let none = background
        .expire_sessions(&conn, &engine, EVERY_SLOT, 100, soon)
        .await
        .expect("a scan");
    assert_eq!(none, 0);
    let some = background
        .expire_sessions(&conn, &engine, EVERY_SLOT, 100, late)
        .await
        .expect("a scan");
    assert!(some >= 1);
    let expired = background
        .expired_sessions(&conn, &engine, EVERY_SLOT, 100)
        .await
        .expect("a scan");
    assert!(expired.contains(&session_id));
    let held = background
        .session_tasks(&conn, &engine, session_id, 100)
        .await
        .expect("a scan");
    assert_eq!(held.len(), won.len());
    check_empty_sessions(fixture, background, &claims, session_id).await;
    check_requeue_of_held(fixture, background, session_id, task_id, &held).await;
}

/// Expired sessions that hold no task go in one statement; a session that
/// holds a task, and one that is alive, stay.
async fn check_empty_sessions(
    fixture: &StoreFixture,
    background: &SqlBackgroundStore,
    claims: &SqlClaimStore,
    holding: Uuid,
) {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let late = fixture.now + time::Duration::seconds(61);
    let mut idle = Vec::new();
    for name in ["worker-4", "worker-5"] {
        let session = claims
            .open_session(&conn, Uuid::new_v4(), name, 60, fixture.now)
            .await
            .expect("a session");
        idle.push(session);
    }
    let alive = claims
        .open_session(&conn, Uuid::new_v4(), "worker-6", 60, late)
        .await
        .expect("a session");
    let marked = background
        .expire_sessions(&conn, &engine, EVERY_SLOT, 100, late)
        .await
        .expect("a scan");
    assert_eq!(marked, 2, "the two idle sessions are past their lease");
    let gone = background
        .drop_empty_sessions(&conn, &engine, EVERY_SLOT)
        .await
        .expect("a delete");
    assert!(gone >= 2, "every expired session without a task goes");
    let left = background
        .expired_sessions(&conn, &engine, EVERY_SLOT, 100)
        .await
        .expect("a scan");
    assert!(left.contains(&holding), "a session that holds a task stays");
    assert!(
        idle.iter().all(|session| !left.contains(session)),
        "the idle sessions are gone"
    );
    // The session that is alive was not touched: it expires later, and
    // goes then.
    let much_later = late + time::Duration::seconds(120);
    let marked = background
        .expire_sessions(&conn, &engine, EVERY_SLOT, 100, much_later)
        .await
        .expect("a scan");
    assert!(marked >= 1);
    let left = background
        .expired_sessions(&conn, &engine, EVERY_SLOT, 100)
        .await
        .expect("a scan");
    assert!(left.contains(&alive) && left.contains(&holding));
    let gone = background
        .drop_empty_sessions(&conn, &engine, EVERY_SLOT)
        .await
        .expect("a delete");
    assert!(gone >= 1);
    let left = background
        .expired_sessions(&conn, &engine, EVERY_SLOT, 100)
        .await
        .expect("a scan");
    assert!(!left.contains(&alive) && left.contains(&holding));
}

/// The tasks of an expired session go back, once, and the session goes.
async fn check_requeue_of_held(
    fixture: &StoreFixture,
    background: &SqlBackgroundStore,
    session_id: Uuid,
    task_id: Uuid,
    held: &[Uuid],
) {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let late = fixture.now + time::Duration::seconds(61);
    for held_task in held {
        let outcome = end_lease(
            fixture,
            background,
            *held_task,
            LeaseEndCause::SessionExpired,
            late,
        )
        .await;
        assert!(
            matches!(outcome, Outcome::Ready | Outcome::Deferred),
            "{outcome:?}"
        );
    }
    let back = fixture
        .store
        .find(&conn, &fixture.scope, task_id)
        .await
        .expect("read")
        .expect("the task exists");
    assert!(matches!(
        back.state,
        TaskState::Queued | TaskState::Scheduled
    ));
    assert!(back.lease_token.is_none());
    assert_eq!(back.liveness_requeues, 1);
    // Done twice, it changes nothing.
    let again = end_lease(
        fixture,
        background,
        task_id,
        LeaseEndCause::SessionExpired,
        late,
    )
    .await;
    assert_eq!(again, Outcome::Nothing);
    let left = background
        .session_tasks(&conn, &engine, session_id, 100)
        .await
        .expect("a scan");
    assert!(left.is_empty());
    background
        .drop_session(&conn, &engine, session_id)
        .await
        .expect("dropped");
    let expired = background
        .expired_sessions(&conn, &engine, EVERY_SLOT, 100)
        .await
        .expect("a scan");
    assert!(!expired.contains(&session_id));
}

/// A run past its execution deadline ends as timed out.
async fn check_execution_timeout(fixture: &StoreFixture, background: &SqlBackgroundStore) -> Uuid {
    let config = TaskEngineConfig::default();
    let claims = SqlClaimStore::new(&config);
    let work = SqlWorkStore::new(&config);
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let fresh = fixture.draft(31, 10);
    fixture
        .store
        .create(&conn, &fixture.scope, &fixture.scope, &fresh)
        .await
        .expect("created");
    let session_id = claims
        .open_session(&conn, worker, "worker-3", 60, fixture.now)
        .await
        .expect("a session");
    let won = claim_round(fixture, &claims, greedy_round(fixture, worker, session_id))
        .await
        .expect("a round")
        .won;
    let running = won
        .iter()
        .find(|record| record.id == fresh.id)
        .expect("the new task is claimed");
    let fence = Fence {
        task_id: running.id,
        lease_token: running.lease_token.expect("a token"),
        subject: worker,
    };
    work.start(&conn, &fixture.scope, &fence, 5, fixture.now)
        .await
        .expect("a start")
        .expect("the lease is good");
    let much_later = fixture.now + time::Duration::days(30);
    let overdue = background
        .overdue_tasks(&conn, &engine, EVERY_SLOT, 100, much_later)
        .await
        .expect("a scan");
    assert!(overdue.contains(&(fresh.id, LeaseEndCause::ExecutionTimeout)));
    let outcome = end_lease(
        fixture,
        background,
        fresh.id,
        LeaseEndCause::ExecutionTimeout,
        much_later,
    )
    .await;
    assert_eq!(outcome, Outcome::Ended);
    let ended = fixture
        .store
        .find(&conn, &fixture.scope, fresh.id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    fresh.id
}

/// A failed task goes back into its queue by hand, once.
async fn check_manual_retry(fixture: &StoreFixture, task_id: Uuid) {
    let retry = || {
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        let plan = Reenqueue {
            actor: Actor::Engine,
            queued_limit: 0,
            authority: None,
            now: fixture.now,
        };
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                store
                    .reenqueue(tx, &scope, &scope, task_id, &plan)
                    .await
                    .map_err(DomainError::from)
            })
        })
    };
    let again = retry().await.expect("retried");
    assert_eq!(again.state, TaskState::Queued);
    assert_eq!((again.retry_count, again.liveness_requeues), (0, 0));
    assert!(again.result.is_none());
    assert!(again.lease_token.is_none());
    // The task is live again: a second retry changes nothing.
    assert!(matches!(retry().await, Err(DomainError::LeaseLost)));
    let conn = fixture.provider.conn().expect("a connection");
    let read = fixture
        .store
        .find(&conn, &fixture.scope, task_id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(read.state, TaskState::Queued);
}

/// The plain give-back of a worker.
fn requeue_now(fixture: &StoreFixture, worker: Uuid) -> Requeue {
    Requeue {
        delay_secs: None,
        cause: "released",
        reason: Some("test".to_owned()),
        actor: Actor::Subject(worker),
        liveness_failure: false,
        park: None,
        retry_error: None,
        queued_limit: 10,
        deferred_limit: 10,
        now: fixture.now,
    }
}

/// A running task is parked on a timer and woken by the timer wheel.
async fn check_wait(fixture: &StoreFixture, background: &SqlBackgroundStore, task_id: Uuid) {
    let config = TaskEngineConfig::default();
    let claims = SqlClaimStore::new(&config);
    let work = SqlWorkStore::new(&config);
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let session_id = claims
        .open_session(&conn, worker, "worker-3", 60, fixture.now)
        .await
        .expect("a session");
    let won = claim_round(fixture, &claims, greedy_round(fixture, worker, session_id))
        .await
        .expect("a round")
        .won;
    let running = won
        .iter()
        .find(|record| record.id == task_id)
        .expect("the retried task is claimed");
    let fence = Fence {
        task_id,
        lease_token: running.lease_token.expect("a token"),
        subject: worker,
    };
    work.start(&conn, &fixture.scope, &fence, 3_600, fixture.now)
        .await
        .expect("a start")
        .expect("the lease is good");

    let resume_at = fixture.now + time::Duration::seconds(120);
    let park = Park {
        mode: WaitMode::All,
        resume_at: vec![resume_at],
        keys: vec![Some("report-ready".to_owned())],
        timeout: None,
    };
    let parked = {
        let work = work.clone();
        let scope = fixture.scope.clone();
        let mut requeue = requeue_now(fixture, worker);
        requeue.park = Some(park);
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    work.release(tx, &scope, &scope, &fence, &requeue)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("parked")
    };
    assert_eq!(parked.record.state, TaskState::Waiting);
    assert!(parked.record.lease_token.is_none());
    let conditions = fixture
        .store
        .wait_conditions(&conn, &fixture.scope, task_id)
        .await
        .expect("conditions");
    assert_eq!(conditions.len(), 1);
    assert_eq!(conditions[0].state, WaitConditionState::Pending);
    assert_eq!(conditions[0].key.as_deref(), Some("report-ready"));

    let slot = task_engine::domain::slots::bg_slot(task_id);
    let due = background
        .claim_due_timers(
            &conn,
            &engine,
            timer_claim_in((slot, slot), "node-w"),
            resume_at,
        )
        .await
        .expect("a scan");
    let timer = due
        .iter()
        .find(|timer| timer.task_id == task_id)
        .expect("the wait timer is due")
        .clone();
    let outcome = {
        let background = background.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    background
                        .fire_timer(
                            tx,
                            &AccessScope::allow_all(),
                            &timer,
                            "node-w",
                            &RULES,
                            resume_at,
                        )
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("fired")
    };
    assert_eq!(outcome, Outcome::Ready);
    let back = fixture
        .store
        .find(&conn, &fixture.scope, task_id)
        .await
        .expect("read")
        .expect("the task exists");
    assert_eq!(back.state, TaskState::Queued);
    let conditions = fixture
        .store
        .wait_conditions(&conn, &fixture.scope, task_id)
        .await
        .expect("conditions");
    assert_eq!(conditions[0].state, WaitConditionState::Satisfied);
    assert_eq!(conditions[0].key.as_deref(), Some("report-ready"));
}

/// A timer of a kind this version does not know (a newer version armed
/// it) is not taken when it is due, not taken over when its claim ran
/// out, and given back, never deleted, by an instance that holds it.
async fn check_unknown_timer(
    fixture: &StoreFixture,
    background: &SqlBackgroundStore,
    task_id: Uuid,
) {
    use sea_orm::ActiveValue::Set;
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use task_engine::domain::timers::{DueTimer, TIMER_CLAIMED, TIMER_PENDING};
    use toolkit_db::secure::{SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert};

    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let slot = task_engine::domain::slots::bg_slot(task_id);
    let fires_at = fixture.now - time::Duration::seconds(3_600);
    let id = Uuid::now_v7();
    let row = timer::ActiveModel {
        id: Set(id),
        task_id: Set(task_id),
        owner_tenant_id: Set(fixture.tenant),
        timer_type_code: Set(12),
        bg_slot: Set(slot),
        fires_at: Set(fires_at),
        expected_state_code: Set(None),
        status_code: Set(TIMER_PENDING),
        claimed_by: Set(None),
        claim_until: Set(None),
        held_base_ms: Set(None),
        cascade_kind: Set(None),
        cascade_generation: Set(None),
        cascade_after_task_id: Set(None),
        created_at: Set(fixture.now),
    };
    secure_insert::<timer::Entity>(row, &engine, &conn)
        .await
        .expect("a timer");
    let conn = &conn;
    let stored = || async move {
        timer::Entity::find()
            .filter(timer::Column::Id.eq(id))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .one(conn)
            .await
            .expect("a read")
            .expect("the timer is still there")
    };
    let taken = |token: &'static str| async move {
        background
            .claim_due_timers(
                conn,
                &AccessScope::allow_all(),
                timer_claim_in((slot, slot), token),
                fixture.now,
            )
            .await
            .expect("a scan")
    };

    assert!(taken("node-a").await.iter().all(|due| due.id != id));
    assert_eq!(stored().await.status_code, TIMER_PENDING);

    // Taken by an instance whose claim ran out.
    timer::Entity::update_many()
        .col_expr(timer::Column::StatusCode, Expr::value(TIMER_CLAIMED))
        .col_expr(timer::Column::ClaimedBy, Expr::value(Some("node-old")))
        .col_expr(
            timer::Column::ClaimUntil,
            Expr::value(Some(fixture.now - time::Duration::seconds(1))),
        )
        .filter(timer::Column::Id.eq(id))
        .secure()
        .scope_with(&engine)
        .exec(conn)
        .await
        .expect("an update");
    assert!(taken("node-a").await.iter().all(|due| due.id != id));
    assert_eq!(stored().await.claimed_by.as_deref(), Some("node-old"));

    let due = DueTimer {
        id,
        task_id,
        kind_code: 12,
        expected_state_code: None,
    };
    let outcome = {
        let background = background.clone();
        let now = fixture.now;
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    background
                        .fire_timer(tx, &AccessScope::allow_all(), &due, "node-old", &RULES, now)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("fired")
    };
    assert_eq!(outcome, Outcome::Nothing);
    let back = stored().await;
    assert_eq!(back.status_code, TIMER_PENDING);
    assert_eq!((back.claimed_by, back.claim_until), (None, None));
    assert_eq!(back.fires_at.unix_timestamp(), fires_at.unix_timestamp());

    // Out of the way of the checks that follow.
    timer::Entity::delete_many()
        .filter(timer::Column::Id.eq(id))
        .secure()
        .scope_with(&engine)
        .exec(conn)
        .await
        .expect("a delete");
}

/// A queued task is paused, resumed and cancelled.
async fn check_controls(fixture: &StoreFixture, task_id: Uuid) {
    let subject = Uuid::new_v4();
    let pause = Pause {
        reason: "test".to_owned(),
        subject,
        deferred_limit: 10,
        now: fixture.now,
    };
    let paused = {
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .pause(tx, &scope, &AccessScope::allow_all(), task_id, &pause)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("paused")
    };
    assert_eq!(paused.state, TaskState::Paused);
    assert_eq!(paused.pause.map(|pause| pause.paused_by), Some(subject));

    let unpause = Unpause {
        reason: "test".to_owned(),
        actor: Actor::Subject(subject),
        queued_limit: 10,
        now: fixture.now,
    };
    let (resumed, ready) = {
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .unpause(tx, &scope, &AccessScope::allow_all(), task_id, &unpause)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("resumed")
    };
    assert!(ready);
    assert_eq!(resumed.state, TaskState::Queued);
    assert!(resumed.pause.is_none());

    let cancel = Cancel {
        mode: CancelMode::Requested,
        reason: None,
        actor: Actor::Subject(subject),
        grace_secs: 60,
        now: fixture.now,
    };
    let cancelled = {
        let store = fixture.store.clone();
        let scope = fixture.scope.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .cancel(tx, &scope, &AccessScope::allow_all(), task_id, &cancel)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("cancelled")
    };
    assert_eq!(cancelled.record.state, TaskState::Cancelled);
    assert!(!cancelled.slot_freed, "no worker held the task");
    assert!(!cancelled.wakes_claims());
    assert_eq!(
        cancelled.record.result.map(|result| result.code),
        Some(TaskResultCode::Cancelled)
    );
}

/// Name, notes, entries and progress of a task a worker holds.
async fn check_tracking(fixture: &StoreFixture) {
    let config = TaskEngineConfig::default();
    let claims = SqlClaimStore::new(&config);
    let work = SqlWorkStore::new(&config);
    let conn = fixture.provider.conn().expect("a connection");
    let worker = Uuid::new_v4();
    let session_id = claims
        .open_session(&conn, worker, "worker-3", 60, fixture.now)
        .await
        .expect("a session");
    let won = claim_round(fixture, &claims, greedy_round(fixture, worker, session_id))
        .await
        .expect("a round")
        .won;
    let held = won.first().expect("a task is claimed");
    let task_id = held.id;
    let fence = Fence {
        task_id,
        lease_token: held.lease_token.expect("a token"),
        subject: worker,
    };
    let stale = Fence {
        lease_token: Uuid::new_v4(),
        ..fence
    };

    check_entries(fixture, &work, &fence, &stale).await;
    check_progress_name_notes(fixture, &work, &fence, &stale).await;

    // The task goes back, so the checks after this one find it queued.
    let requeue = requeue_now(fixture, worker);
    let work_tx = work.clone();
    let scope = fixture.scope.clone();
    fixture
        .provider
        .transaction(move |tx| {
            Box::pin(async move {
                work_tx
                    .release(tx, &scope, &scope, &fence, &requeue)
                    .await
                    .map_err(DomainError::from)
            })
        })
        .await
        .expect("released");
    for other in won.iter().skip(1) {
        let fence = Fence {
            task_id: other.id,
            lease_token: other.lease_token.expect("a token"),
            subject: worker,
        };
        let requeue = requeue_now(fixture, worker);
        let work_tx = work.clone();
        let scope = fixture.scope.clone();
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    work_tx
                        .release(tx, &scope, &scope, &fence, &requeue)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("released");
    }
}

/// Entries of a task: written under a lease, read in pages.
async fn check_entries(fixture: &StoreFixture, work: &SqlWorkStore, fence: &Fence, stale: &Fence) {
    let conn = fixture.provider.conn().expect("a connection");
    let task_id = fence.task_id;
    let draft = EntryDraft {
        entry_type: "gts.cf.core.tasks.entry.v1~acme.app.entries.step.v1~".to_owned(),
        type_uuid: Uuid::new_v4(),
        data: serde_json::json!({"step": 1}),
        now: fixture.now,
    };
    for _ in 0..3 {
        let added = work
            .add_entry(&conn, &fixture.scope, fence, &draft)
            .await
            .expect("an entry")
            .expect("the lease is good");
        assert_eq!(added.entry_type, draft.entry_type);
        assert_eq!(added.data, draft.data);
    }
    let refused = work
        .add_entry(&conn, &fixture.scope, stale, &draft)
        .await
        .expect("an answer");
    assert!(refused.is_none());
    let (page, next, size) = fixture
        .store
        .entries(&conn, &fixture.scope, task_id, None, Some(2))
        .await
        .expect("a page");
    // The store says the size it read with.
    assert_eq!((page.len(), size), (2, 2));
    let (rest, end, _) = fixture
        .store
        .entries(&conn, &fixture.scope, task_id, next.as_deref(), Some(2))
        .await
        .expect("a page");
    assert_eq!((rest.len(), end), (1, None));
    let one = fixture
        .store
        .entry(&conn, &fixture.scope, task_id, page[0].id)
        .await
        .expect("read");
    assert_eq!(one.map(|entry| entry.id), Some(page[0].id));
}

/// Progress of a task: a report is written only over an earlier one.
async fn check_progress(fixture: &StoreFixture, work: &SqlWorkStore, fence: &Fence, stale: &Fence) {
    use task_engine::domain::repos::ProgressSaved;

    let conn = fixture.provider.conn().expect("a connection");
    let task_id = fence.task_id;
    let progress = serde_json::json!({"percent": 40, "stage": "upload"});
    let reported = time::OffsetDateTime::now_utc();
    let saved = work
        .save_progress(&conn, &fixture.scope, fence, &progress, reported)
        .await
        .expect("saved");
    assert_eq!(saved, ProgressSaved::Written);
    let not_saved = work
        .save_progress(&conn, &fixture.scope, stale, &progress, reported)
        .await
        .expect("an answer");
    assert_eq!(not_saved, ProgressSaved::NotHeld);
    // A report is written only over an earlier one. An older report that
    // another node held, and the same report sent again, change nothing
    // and do not end the lease; a later one is written.
    let older = serde_json::json!({"percent": 20, "stage": "read"});
    for (report, made, expected) in [
        (
            &older,
            reported - time::Duration::seconds(5),
            ProgressSaved::Superseded,
        ),
        (&progress, reported, ProgressSaved::Superseded),
    ] {
        let answer = work
            .save_progress(&conn, &fixture.scope, fence, report, made)
            .await
            .expect("an answer");
        assert_eq!(answer, expected);
    }
    let stored = |conn| async move {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        use toolkit_db::secure::SecureEntityExt;
        task_state::Entity::find()
            .filter(task_state::Column::TaskId.eq(task_id))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .one(conn)
            .await
            .expect("read")
            .expect("the task")
            .progress_json
    };
    assert_eq!(stored(&conn).await, Some(progress.clone()));
    let newer = serde_json::json!({"percent": 60, "stage": "upload"});
    let answer = work
        .save_progress(
            &conn,
            &fixture.scope,
            fence,
            &newer,
            reported + time::Duration::seconds(5),
        )
        .await
        .expect("saved");
    assert_eq!(answer, ProgressSaved::Written);
    assert_eq!(stored(&conn).await, Some(newer));
}

/// Progress, name and notes of a task.
async fn check_progress_name_notes(
    fixture: &StoreFixture,
    work: &SqlWorkStore,
    fence: &Fence,
    stale: &Fence,
) {
    check_progress(fixture, work, fence, stale).await;
    let conn = fixture.provider.conn().expect("a connection");
    let task_id = fence.task_id;
    let worker = fence.subject;
    // Name.
    let renamed = fixture
        .store
        .rename(
            &conn,
            &fixture.scope,
            task_id,
            Some("a name"),
            worker,
            fixture.now,
        )
        .await
        .expect("renamed")
        .expect("the task exists");
    assert_eq!(renamed.name.as_deref(), Some("a name"));
    assert_eq!(renamed.progress.map(|progress| progress.percent), Some(60));

    // Notes.
    let write = |text: &str, expected_version| NotesWrite {
        text: text.to_owned(),
        expected_version,
        subject: worker,
        tenant_id: renamed.tenant_id,
        now: fixture.now,
    };
    let first = fixture
        .store
        .set_notes(&conn, &fixture.scope, task_id, &write("one", 0))
        .await
        .expect("written");
    assert_eq!(first.version, 1);
    let second = fixture
        .store
        .set_notes(&conn, &fixture.scope, task_id, &write("two", 1))
        .await
        .expect("written");
    assert_eq!(second.version, 2);
    let stale_write = fixture
        .store
        .set_notes(&conn, &fixture.scope, task_id, &write("three", 1))
        .await;
    assert!(matches!(stale_write, Err(StoreError::LostRace)));
    let stored = fixture
        .store
        .notes(&conn, &fixture.scope, task_id)
        .await
        .expect("read")
        .expect("notes");
    assert_eq!((stored.text.as_str(), stored.version), ("two", 2));
}

/// The statements of a search, on the database under test.
async fn check_search(fixture: &StoreFixture) {
    use task_engine::domain::search::{Cursor, Field, Filter, Op, Operand, SearchPlan, Window};

    let conn = fixture.provider.conn().expect("a connection");
    let window = Window {
        ended_from: fixture.now - time::Duration::days(7),
        from: None,
        to: None,
    };
    let listed = TaskScopes::new(fixture.scope.clone());
    let plan = |filter: Filter, by_finish: bool, limit: u64| SearchPlan {
        filter,
        window,
        by_finish,
        cursor: None,
        limit,
    };
    let everything = fixture
        .store
        .search(&conn, &listed, &plan(Filter::All, false, 1_000))
        .await
        .expect("a search");
    assert!(everything.len() >= 2, "live and ended tasks exist by now");
    assert!(
        everything.windows(2).all(|pair| pair[0].id > pair[1].id),
        "newest first, each task once"
    );
    let counted = fixture
        .store
        .count(&conn, &listed, &plan(Filter::All, false, 1_000))
        .await
        .expect("a count");
    assert_eq!(counted, everything.len() as u64);
    let capped = fixture
        .store
        .count(&conn, &listed, &plan(Filter::All, false, 1))
        .await
        .expect("a count");
    assert_eq!(capped, 1);

    // Every kind of condition in one filter.
    let ended_states: Vec<Operand> = everything
        .iter()
        .filter(|record| record.terminal_at.is_some())
        .filter_map(|record| record.state.code())
        .map(|code| Operand::Code(i16::from(code)))
        .collect();
    assert!(!ended_states.is_empty(), "an ended task exists by now");
    let ended_only = Filter::And(
        Box::new(Filter::In {
            field: Field::State,
            operands: ended_states,
        }),
        Box::new(Filter::And(
            Box::new(Filter::Not(Box::new(Filter::Compare {
                field: Field::Priority,
                op: Op::Lt,
                operand: Operand::Number(-5),
            }))),
            Box::new(Filter::Or(
                Box::new(Filter::Compare {
                    field: Field::CreatedAt,
                    op: Op::Ge,
                    operand: Operand::Time(fixture.now - time::Duration::days(1)),
                }),
                Box::new(Filter::Compare {
                    field: Field::Assignee,
                    op: Op::Eq,
                    operand: Operand::Null,
                }),
            )),
        )),
    );
    let ended = fixture
        .store
        .search(&conn, &listed, &plan(ended_only, false, 1_000))
        .await
        .expect("a search");
    let all_ended = everything
        .iter()
        .filter(|record| record.terminal_at.is_some())
        .count();
    assert_eq!(ended.len(), all_ended);

    // The order of finish times, and a page after its first task.
    let by_finish = fixture
        .store
        .search(&conn, &listed, &plan(Filter::All, true, 1_000))
        .await
        .expect("a search");
    assert_eq!(by_finish.len(), all_ended);
    assert!(
        by_finish
            .windows(2)
            .all(|pair| (pair[0].terminal_at, pair[0].id) > (pair[1].terminal_at, pair[1].id))
    );
    let first = by_finish.first().expect("an ended task");
    let after_first = SearchPlan {
        cursor: Some(Cursor::Finished(
            first.terminal_at.expect("it ended"),
            first.id,
        )),
        ..plan(Filter::All, true, 1_000)
    };
    let rest = fixture
        .store
        .search(&conn, &listed, &after_first)
        .await
        .expect("a search");
    assert_eq!(rest.len(), all_ended - 1);
    let after_newest = SearchPlan {
        cursor: Some(Cursor::Created(everything[0].id)),
        ..plan(Filter::All, false, 1_000)
    };
    let older = fixture
        .store
        .search(&conn, &listed, &after_newest)
        .await
        .expect("a search");
    assert_eq!(older.len(), everything.len() - 1);

    check_search_policy(fixture, &everything, window).await;
}

/// A search under a policy that limits tasks by more than the tenant.
/// Each property is a column of the live rows and of the ended rows, and
/// the rows of the tasks found are read by the tenant.
async fn check_search_policy(
    fixture: &StoreFixture,
    everything: &[task_engine::domain::tasks::model::TaskRecord],
    window: task_engine::domain::search::Window,
) {
    use task_engine::domain::search::{Filter, SearchPlan};

    let conn = fixture.provider.conn().expect("a connection");
    let plan = |filter: Filter, by_finish: bool, limit: u64| SearchPlan {
        filter,
        window,
        by_finish,
        cursor: None,
        limit,
    };
    let live_one = everything
        .iter()
        .find(|record| record.terminal_at.is_none())
        .expect("an unfinished task");
    let ended_one = everything
        .iter()
        .find(|record| record.terminal_at.is_some())
        .expect("an ended task");
    for one in [live_one, ended_one] {
        for (property, value) in [
            ("created_by", one.created_by),
            ("type_id", one.type_id),
            ("id", one.id),
        ] {
            let scope = TaskScopes::new(policy_scope(fixture, &[(property, value)]));
            let found = fixture
                .store
                .search(&conn, &scope, &plan(Filter::All, false, 1_000))
                .await
                .expect("a search");
            assert!(found.iter().any(|record| record.id == one.id), "{property}");
            assert!(
                found.iter().all(|record| match property {
                    "created_by" => record.created_by == value,
                    "type_id" => record.type_id == value,
                    _ => record.id == value,
                }),
                "{property}: nothing the policy does not cover"
            );
            let counted = fixture
                .store
                .count(&conn, &scope, &plan(Filter::All, false, 1_000))
                .await
                .expect("a count");
            assert_eq!(counted, found.len() as u64, "{property}");
        }
    }
    let in_queue = TaskScopes::new(policy_scope(fixture, &[("queue_id", fixture.queue_id)]));
    let of_queue = fixture
        .store
        .search(&conn, &in_queue, &plan(Filter::All, false, 1_000))
        .await
        .expect("a search");
    assert_eq!(
        of_queue.len(),
        everything
            .iter()
            .filter(|record| record.queue_id == fixture.queue_id)
            .count()
    );
    assert!(!of_queue.is_empty());
    // An owner nobody has and a holder nobody is: both columns may be
    // empty, and a limit on one matches no task then.
    for nobody in ["owner_id", "assignee_subject", "created_by"] {
        let scope = TaskScopes::new(policy_scope(fixture, &[(nobody, Uuid::new_v4())]));
        let found = fixture
            .store
            .search(&conn, &scope, &plan(Filter::All, false, 1_000))
            .await
            .expect("a search");
        assert!(found.is_empty(), "{nobody}");
        let counted = fixture
            .store
            .count(&conn, &scope, &plan(Filter::All, true, 1_000))
            .await
            .expect("a count");
        assert_eq!(counted, 0, "{nobody}");
    }
}

/// A queue is held twice in ONE transaction. The second hold finds the
/// row of the queue there; if making the row were a statement that fails,
/// `PostgreSQL` would end the transaction and the read after it would
/// fail too.
async fn check_queue_hold(fixture: &StoreFixture) {
    use task_engine::domain::repos::{HoldChange, QueueStore};
    use task_engine::infra::storage::queue_store::SqlQueueStore;

    let queue_id = Uuid::new_v4();
    let now = fixture.now;
    let held = fixture
        .provider
        .transaction(move |tx| {
            Box::pin(async move {
                let store = SqlQueueStore::new(&TaskEngineConfig::default());
                let all = AccessScope::allow_all();
                let change = HoldChange {
                    queue_id,
                    queue: "a-queue".to_owned(),
                    reason: "x".repeat(1_024),
                    subject: Uuid::new_v4(),
                    tenant_id: Uuid::new_v4(),
                    now,
                };
                let first = store.hold(tx, &all, &change).await?;
                let second = store.hold(tx, &all, &change).await?;
                let seen = store.hold_of(tx, queue_id).await?;
                Ok::<_, DomainError>((first, second, seen))
            })
        })
        .await
        .expect("two holds in one transaction");
    assert!(held.0, "the first hold holds the queue");
    assert!(!held.1, "the second changes nothing, and fails nothing");
    // The longest reason the service lets through fits the column.
    assert_eq!(held.2.map(|hold| hold.reason.chars().count()), Some(1_024));
}

/// Two callers hold one queue at the same time, each in its own
/// transaction, and neither finds the row of the queue: the first has
/// made it and not committed yet. The second waits for the first, and
/// then must find the queue held, not an error. A plain insert would
/// fail here with a duplicate key, and on `PostgreSQL` end the
/// transaction of the caller.
///
/// `SQLite` has one writer: the second transaction cannot start to write
/// while the first is open, so there is no such race to check.
async fn check_racing_holds(fixture: &StoreFixture) {
    use task_engine::domain::repos::{HoldChange, QueueStore};
    use task_engine::infra::storage::queue_store::SqlQueueStore;

    if !matches!(fixture.provider.db().db_engine(), "postgres" | "mysql") {
        return;
    }
    let change = HoldChange {
        queue_id: Uuid::new_v4(),
        queue: "a-queue".to_owned(),
        reason: "maintenance".to_owned(),
        subject: Uuid::new_v4(),
        tenant_id: Uuid::new_v4(),
        now: fixture.now,
    };
    let (made, row_is_made) = tokio::sync::oneshot::channel::<()>();
    let (commit, may_commit) = tokio::sync::oneshot::channel::<()>();
    let first = {
        let change = change.clone();
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                let store = SqlQueueStore::new(&TaskEngineConfig::default());
                let held = store.hold(tx, &AccessScope::allow_all(), &change).await?;
                made.send(()).ok();
                // The row is made and the queue held, but nothing is
                // committed until the test says so.
                may_commit.await.ok();
                Ok::<_, DomainError>(held)
            })
        })
    };
    let second = {
        let change = change.clone();
        async move {
            row_is_made.await.ok();
            let racing = fixture.provider.transaction(move |tx| {
                Box::pin(async move {
                    let store = SqlQueueStore::new(&TaskEngineConfig::default());
                    let held = store.hold(tx, &AccessScope::allow_all(), &change).await?;
                    Ok::<_, DomainError>(held)
                })
            });
            // Let the second caller reach the row of the first, then let
            // the first commit.
            let release = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                commit.send(()).ok();
            };
            tokio::join!(racing, release).0
        }
    };
    let (first, second) = tokio::join!(first, second);
    assert!(
        first.expect("the first hold"),
        "the first caller holds the queue"
    );
    assert!(
        !second.expect("the second hold must not fail"),
        "the second caller finds the queue held"
    );
}

/// Two transactions take two counter rows in opposite order, which the
/// lock order of the engine never does. The database gives one of them
/// up, and the engine must know that error from a failure: it is told
/// apart by its text, and each database words it in its own way.
async fn check_contention(fixture: &StoreFixture) {
    use task_engine::domain::dispatch::SlotKey;
    use task_engine::infra::storage::counters;

    if fixture.provider.db().db_engine() == "sqlite" {
        // One writer at a time: two transactions cannot hold a row each.
        return;
    }
    let everyone = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let key = SlotKey {
        tenant: None,
        queue: Uuid::new_v4(),
    };
    for shard in [0, 1] {
        counters::ensure_slot_row(&conn, &everyone, (key, shard), 10, fixture.now)
            .await
            .expect("a counter row");
    }
    let both_hold_one = Arc::new(tokio::sync::Barrier::new(2));
    let take = |first: i16, second: i16| {
        let both_hold_one = Arc::clone(&both_hold_one);
        let everyone = everyone.clone();
        let now = fixture.now;
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                counters::change_slot(tx, &everyone, (key, first), 1, 10, now).await?;
                both_hold_one.wait().await;
                counters::change_slot(tx, &everyone, (key, second), 1, 10, now).await?;
                Ok::<(), DomainError>(())
            })
        })
    };
    let (one, other) = tokio::join!(take(0, 1), take(1, 0));
    let mut given_up = 0;
    for result in [one, other] {
        match result {
            Ok(()) => {}
            Err(DomainError::Contention) => given_up += 1,
            Err(error) => panic!("a deadlock was not known as contention: {error:?}"),
        }
    }
    assert_eq!(given_up, 1, "the database gives up one of the two");
    // The other one took a place in both shards: they go back, so that
    // the counter holds what its queue holds, which is nothing.
    for shard in [0, 1] {
        let back = counters::change_slot(&conn, &everyone, (key, shard), -1, 10, fixture.now)
            .await
            .expect("a counter");
        assert!(back);
    }
}

/// The clock of the database is read as a moment in UTC, to less than a
/// second, on the backends that have a clock of their own. The engine
/// corrects the clock of each node by it, so a wrong reading (a time in
/// the time zone of the session, a time cut to the second) would move
/// every lease and deadline.
async fn check_database_clock(fixture: &StoreFixture, background: &SqlBackgroundStore) {
    let db_engine = fixture.provider.db().db_engine();
    let conn = fixture.provider.conn().expect("a connection");
    let all = AccessScope::allow_all();
    let mut readings = Vec::new();
    for _ in 0..20 {
        let before = OffsetDateTime::now_utc();
        let read = background
            .database_now(&conn, &all, db_engine)
            .await
            .expect("the clock of the database");
        let Some(database) = read else {
            assert_eq!(db_engine, "sqlite", "only SQLite has no clock of its own");
            return;
        };
        // The database runs on this machine or in a virtual machine on
        // it, whose clock may be a little off. A time in a time zone
        // other than UTC would be off by a quarter of an hour or more.
        let off = (database - before).abs();
        assert!(
            off < time::Duration::minutes(10),
            "{db_engine}: off by {off}"
        );
        readings.push(database);
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    assert!(matches!(db_engine, "postgres" | "mysql"));
    // The clock of a virtual machine is set now and then, and may then
    // go back by a little; it never jumps.
    let step_back = time::Duration::seconds(1);
    assert!(
        readings
            .windows(2)
            .all(|pair| pair[1] >= pair[0] - step_back),
        "{db_engine}: the clock jumps back: {readings:?}"
    );
    // Twenty readings a few milliseconds apart: a clock that is read to
    // the second only would give whole seconds every time.
    assert!(
        readings.iter().any(|at| at.microsecond() != 0),
        "{db_engine}: the clock is read to less than a second"
    );
}

/// The transaction of the check of a counter reads what another
/// transaction committed after its first read. The check counts, takes
/// the row of the counter and counts again; the second count must see
/// what was committed up to the lock. At the level `MySQL` uses by
/// default it would read the picture of the first count, and the check
/// would write an old number over a counter that is right.
///
/// On `SQLite` a transaction holds the one connection that writes, so
/// nothing can be committed beside it.
async fn check_reconcile_level(fixture: &StoreFixture) {
    use task_engine::domain::repos::background::reconcile_tx;
    use task_engine::domain::repos::{HoldChange, QueueStore};
    use task_engine::infra::storage::entity::queue_hold;
    use task_engine::infra::storage::queue_store::SqlQueueStore;
    use toolkit_db::secure::SecureEntityExt;

    let db_engine = fixture.provider.db().db_engine();
    if !matches!(db_engine, "postgres" | "mysql") {
        return;
    }
    let change = HoldChange {
        queue_id: Uuid::new_v4(),
        queue: "a-queue".to_owned(),
        reason: "maintenance".to_owned(),
        subject: Uuid::new_v4(),
        tenant_id: Uuid::new_v4(),
        now: fixture.now,
    };
    let (counted, first_count) = tokio::sync::oneshot::channel::<()>();
    let (committed, other_committed) = tokio::sync::oneshot::channel::<()>();
    let reader = fixture
        .provider
        .transaction_with_config(reconcile_tx(db_engine), move |tx| {
            Box::pin(async move {
                let all = AccessScope::allow_all();
                let rows = || queue_hold::Entity::find().secure().scope_with(&all);
                let before = rows().count(tx).await.map_err(StoreError::from)?;
                counted.send(()).ok();
                other_committed.await.ok();
                let after = rows().count(tx).await.map_err(StoreError::from)?;
                Ok::<_, DomainError>((before, after))
            })
        });
    let writer = async {
        first_count.await.ok();
        let conn = fixture.provider.conn().expect("a connection");
        SqlQueueStore::new(&TaskEngineConfig::default())
            .hold(&conn, &AccessScope::allow_all(), &change)
            .await
            .expect("a row of another transaction");
        committed.send(()).ok();
    };
    let (read, ()) = tokio::join!(reader, writer);
    let (before, after) = read.expect("two counts in one transaction");
    assert_eq!(
        after,
        before + 1,
        "the second count reads what was committed after the first"
    );
}

/// The statements of the daily cleanup, on the database under test. Runs
/// last: it removes what the checks before it made.
async fn check_cleanup(fixture: &StoreFixture) {
    let background = SqlBackgroundStore::new(&TaskEngineConfig::default());
    assert_eq!(
        reconcile_all(fixture, &background).await,
        0,
        "no counter drifted"
    );
    let ended = end_stale_tasks(fixture, &background).await;
    assert_eq!(
        reconcile_all(fixture, &background).await,
        0,
        "ending a task gives its places back"
    );
    purge_expired(fixture, &background, ended).await;

    // Idempotency keys past their window.
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let far = fixture.now + time::Duration::days(10_000);
    background
        .purge_keys(&conn, &engine, far, 1_000)
        .await
        .expect("keys removed");
    let again = background
        .purge_keys(&conn, &engine, far, 1_000)
        .await
        .expect("keys removed");
    assert_eq!(again, 0);
}

/// Compares every counter with its rows; returns how many were wrong.
///
/// The counters are walked as the engine walks them: a few at a time, in
/// the order of their keys, from the place the last step stopped at. A
/// walk that lost or repeated a counter on this backend shows here.
async fn reconcile_all(fixture: &StoreFixture, background: &SqlBackgroundStore) -> u32 {
    use task_engine::domain::repos::CounterKind;

    const STEP: u64 = 3;
    let engine = AccessScope::allow_all();
    let mut seen = Vec::new();
    let mut corrected = 0;
    for kind in CounterKind::ALL {
        // Whatever an earlier walk left: this one starts at the first.
        {
            let conn = fixture.provider.conn().expect("a connection");
            background
                .counters_checked(&conn, &engine, kind, None, fixture.now)
                .await
                .expect("the place of the walk");
        }
        loop {
            let conn = fixture.provider.conn().expect("a connection");
            let counters = background
                .next_counters(&conn, &engine, kind, STEP)
                .await
                .expect("counters");
            let last = counters.last().copied();
            let at_the_end = (counters.len() as u64) < STEP;
            for counter in counters {
                assert!(
                    !seen.contains(&counter),
                    "a counter came twice: {counter:?}"
                );
                seen.push(counter);
                let background = background.clone();
                let now = fixture.now;
                // The transaction the background service opens for it.
                let level = task_engine::domain::repos::background::reconcile_tx(
                    fixture.provider.db().db_engine(),
                );
                let wrong = fixture
                    .provider
                    .transaction_with_config(level, move |tx| {
                        Box::pin(async move {
                            background
                                .reconcile(tx, &AccessScope::allow_all(), &counter, now)
                                .await
                                .map_err(DomainError::from)
                        })
                    })
                    .await
                    .expect("reconciled");
                corrected += u32::from(wrong);
            }
            let resume = if at_the_end { None } else { last };
            background
                .counters_checked(&conn, &engine, kind, resume, fixture.now)
                .await
                .expect("the place of the walk");
            if at_the_end {
                break;
            }
        }
    }
    assert!(!seen.is_empty(), "the checks before this one made counters");
    // Nothing was passed over either: the walk saw as many counters as
    // the three tables hold.
    assert_eq!(seen.len() as u64, counter_rows(fixture).await);
    corrected
}

/// How many counters the reconciliation has to walk.
async fn counter_rows(fixture: &StoreFixture) -> u64 {
    use sea_orm::ColumnTrait;
    use task_engine::domain::dispatch::{SLOT_QUEUE_GLOBAL, SLOT_QUEUE_TENANT};
    use task_engine::infra::storage::entity::{
        concurrency_slot, tenant_concurrency_slot, tenant_queue_backlog,
    };
    use toolkit_db::secure::SecureEntityExt;

    let all = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let backlog = tenant_queue_backlog::Entity::find()
        .secure()
        .scope_with(&all)
        .count(&conn)
        .await
        .expect("a count");
    let queues = concurrency_slot::Entity::find()
        .secure()
        .scope_with(&all)
        .filter(
            sea_orm::Condition::all()
                .add(concurrency_slot::Column::DimensionCode.eq(SLOT_QUEUE_GLOBAL)),
        )
        .count(&conn)
        .await
        .expect("a count");
    let tenants = tenant_concurrency_slot::Entity::find()
        .secure()
        .scope_with(&all)
        .filter(
            sea_orm::Condition::all()
                .add(tenant_concurrency_slot::Column::DimensionCode.eq(SLOT_QUEUE_TENANT)),
        )
        .count(&conn)
        .await
        .expect("a count");
    backlog + queues + tenants
}

/// Ends every unfinished task the engine made, as the hard limit does;
/// returns how many.
async fn end_stale_tasks(fixture: &StoreFixture, background: &SqlBackgroundStore) -> usize {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let far = fixture.now + time::Duration::days(10_000);
    let none = background
        .stale_tasks(&conn, &engine, fixture.now - time::Duration::days(1), 1_000)
        .await
        .expect("stale tasks");
    assert!(none.is_empty(), "no task is a day old");
    let stale = background
        .stale_tasks(&conn, &engine, far, 1_000)
        .await
        .expect("stale tasks");
    // Rows an earlier check wrote by hand are not tasks of the engine.
    let mut tasks = Vec::new();
    for task_id in stale {
        let found = fixture
            .store
            .find(&conn, &fixture.scope, task_id)
            .await
            .expect("read");
        if found.is_some() {
            tasks.push(task_id);
        }
    }
    assert!(!tasks.is_empty(), "unfinished tasks exist by now");
    for task_id in &tasks {
        let task_id = *task_id;
        let background = background.clone();
        let now = fixture.now;
        let ended = fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    background
                        .end_stale(tx, &AccessScope::allow_all(), task_id, now)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("ended");
        assert!(ended);
    }
    let left = background
        .stale_tasks(&conn, &engine, far, 1_000)
        .await
        .expect("stale tasks");
    assert!(left.iter().all(|task_id| !tasks.contains(task_id)));
    tasks.len()
}

/// Removes every ended task past its retention, with all its rows.
async fn purge_expired(fixture: &StoreFixture, background: &SqlBackgroundStore, ended: usize) {
    let engine = AccessScope::allow_all();
    let conn = fixture.provider.conn().expect("a connection");
    let far = fixture.now + time::Duration::days(10_000);
    let not_yet = background
        .expired_tasks(&conn, &engine, fixture.now, 1_000)
        .await
        .expect("expired tasks");
    assert!(not_yet.is_empty());
    let expired = background
        .expired_tasks(&conn, &engine, far, 1_000)
        .await
        .expect("expired tasks");
    assert!(expired.len() >= ended);
    let expected = expired.len() as u64;
    let purge = |now: time::OffsetDateTime| {
        let background = background.clone();
        let expired = expired.clone();
        fixture.provider.transaction(move |tx| {
            Box::pin(async move {
                background
                    .purge_tasks(tx, &AccessScope::allow_all(), &expired, now)
                    .await
                    .map_err(DomainError::from)
            })
        })
    };
    assert_eq!(
        purge(fixture.now).await.expect("purged"),
        0,
        "not expired yet"
    );
    assert_eq!(purge(far).await.expect("purged"), expected);
    assert_eq!(purge(far).await.expect("purged"), 0, "already gone");
    for task_id in &expired {
        let found = fixture
            .store
            .find(&conn, &fixture.scope, *task_id)
            .await
            .expect("read");
        assert!(found.is_none());
    }
}

// ----------------------------------------------------------------- publishing

/// Publishing of task events. Only the `PostgreSQL` and `MySQL` lane runs
/// it; on `SQLite` the unit tests of the publisher cover the same path.
#[allow(
    dead_code,
    reason = "the SQLite schema test includes this file and does not run it"
)]
pub mod publishing {
    use super::*;

    use event_broker::test_support::EventBrokerHarness;
    use event_broker::test_support::type_registry::registry_holding;
    use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
    use event_broker_sdk::{GtsInstanceId, Sequence};
    use task_engine::infra::publisher::{Events, Publisher};
    use task_engine_sdk::gts::{DEFAULT_QUEUE, TASK_EVENTS_TOPIC};

    /// Partitions of the topic in the test broker.
    const TOPIC_PARTITIONS: u32 = 8;

    /// The identifiers and types of the events the broker holds about a task.
    async fn broker_events(broker: &EventBrokerHarness, task_id: Uuid) -> Vec<(Uuid, String)> {
        let mut all = Vec::new();
        for partition in 0..TOPIC_PARTITIONS {
            let at = TopicPartition::new(
                GtsInstanceId::try_new(TASK_EVENTS_TOPIC).expect("a topic"),
                Partition::new(partition),
            );
            let events = broker
                .backend()
                .read(&at, Sequence::NONE, 1024, Wait::No)
                .await
                .expect("the partition is read");
            all.extend(
                events
                    .into_iter()
                    .filter(|event| event.subject == task_id.to_string())
                    .map(|event| (event.id, event.event_type.to_string())),
            );
        }
        all
    }

    /// A create as the task service writes it: its event carries what the
    /// published form needs.
    fn published_draft(fixture: &StoreFixture, key: u8) -> TaskDraft {
        let mut draft = fixture.draft(key, 100);
        draft.event_data = json!({
            "task_type": "gts.cf.core.tasks.task.v1~cf.examples.reports.export.v1~",
            "queue": DEFAULT_QUEUE,
            "state": "queued",
            "urgency": "normal",
            "priority": 100,
        });
        draft
    }

    /// Publishing on a migrated database: the outbox and the producer
    /// registration are created by the migrations, an event enters the outbox
    /// in the transaction of its change, and the broker receives it. A change
    /// that is rolled back publishes nothing.
    pub async fn check_publishing(db: &Db, conn: &DatabaseConnection) {
        run_migrations_for_testing(db, task_engine::infra::storage::migrations::all())
            .await
            .expect("the outbox and registration migrations apply");
        let documents =
            task_engine::infra::gts::event_publication_entities().expect("the documents are valid");
        let (topics, event_types): (Vec<_>, Vec<_>) = documents
            .into_iter()
            .map(|(_, document)| document)
            .partition(|document| document.get("$id").is_none());
        let broker = EventBrokerHarness::builder()
            .with_types_registry_client(
                registry_holding(&topics, &event_types),
                &[(TASK_EVENTS_TOPIC, TOPIC_PARTITIONS)],
            )
            .build()
            .await;
        let config = TaskEngineConfig::default();
        let publisher = Arc::new(Publisher::new());
        let producer = publisher
            .bind(broker.broker(), db.clone(), &config.event_producer)
            .await
            .expect("the producer is bound on this database");
        let mut fixture = StoreFixture::new(db);
        fixture.store = SqlTaskStore::with_events(&config, Events::to(publisher));

        // A committed create reaches the broker with the identifier of its
        // history event.
        let kept = published_draft(&fixture, 201);
        let (store, scope, draft) = (fixture.store.clone(), fixture.scope.clone(), kept.clone());
        fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .create(tx, &scope, &scope, &draft)
                        .await
                        .map(|_| ())
                        .map_err(DomainError::from)
                })
            })
            .await
            .expect("created");
        // A create that is rolled back leaves nothing in the outbox.
        let dropped = published_draft(&fixture, 202);
        let (store, scope, draft) = (
            fixture.store.clone(),
            fixture.scope.clone(),
            dropped.clone(),
        );
        let refused: Result<(), DomainError> = fixture
            .provider
            .transaction(move |tx| {
                Box::pin(async move {
                    store
                        .create(tx, &scope, &scope, &draft)
                        .await
                        .map_err(DomainError::from)?;
                    Err(DomainError::SessionExpired)
                })
            })
            .await;
        assert!(refused.is_err());

        let mut received = Vec::new();
        for _ in 0..200 {
            received = broker_events(&broker, kept.id).await;
            if !received.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(received.len(), 1, "the broker got {received:?}");
        assert_eq!(
            received[0].1,
            "gts.cf.core.events.event.v1~cf.core.tasks.task_created.v1~"
        );
        let history = event::Entity::find()
            .all(conn)
            .await
            .expect("the history is read");
        let written = history
            .iter()
            .find(|row| row.task_id == Some(kept.id))
            .expect("the history holds the event");
        assert_eq!(received[0].0, written.id);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(broker_events(&broker, dropped.id).await.is_empty());
        producer.stop().await;
    }
}
