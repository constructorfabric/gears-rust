use std::time::Duration;

use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::gts::{DEFAULT_QUEUE, ENTRY_NOTE};
use task_engine_sdk::{
    ClaimRequest, NewEntry, NewTask, NotesUpdate, PageRequest, Task, TaskEngineError, TaskResult,
    TaskResultCode, TaskState,
};
use time::OffsetDateTime;
use toolkit_db::secure::SecureUpdateExt;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::CleanupReport;
use crate::config::{TaskEngineConfig, TaskTypeOverride};
use crate::domain::error::DomainError;
use crate::infra::storage::entity::tenant_queue_backlog;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with, task_type_document};

const SHORT_KEPT: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.short_kept.v1~";

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

async fn create(engine: &Engine, ctx: &SecurityContext, task_type: &str, key: &str) -> Task {
    let task = NewTask::new(task_type, json!({"report_id": key})).idempotency_key(key);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

/// Runs the oldest ready task to its end, with an entry and notes.
async fn finish(engine: &Engine, ctx: &SecurityContext) -> Uuid {
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let mut claims = engine
        .claims
        .claim(ctx, request)
        .await
        .expect("claimed")
        .claims;
    let lease = claims.remove(0).lease;
    engine.work.start(ctx, &lease).await.expect("started");
    let entry = NewEntry {
        entry_type: ENTRY_NOTE.to_owned(),
        data: json!({"text": "done"}),
    };
    engine
        .work
        .add_entry(ctx, &lease, entry)
        .await
        .expect("an entry");
    let notes = NotesUpdate {
        text: "checked".to_owned(),
        expected_version: 0,
    };
    engine
        .tasks
        .set_notes(ctx, lease.task_id, notes)
        .await
        .expect("notes");
    let done = TaskResult {
        code: TaskResultCode::Success,
        output: None,
        error: None,
        warnings: Vec::new(),
    };
    engine
        .work
        .complete(ctx, &lease, done)
        .await
        .expect("completed");
    lease.task_id
}

fn days(count: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::days(count)
}

async fn cleanup(engine: &Engine, at: OffsetDateTime) -> CleanupReport {
    engine.background.cleanup(at).await.expect("a cleanup")
}

fn gone(result: Result<Task, DomainError>) -> bool {
    result.is_err_and(|error| TaskEngineError::from(error).status_code() == 404)
}

#[tokio::test]
async fn an_ended_task_is_removed_when_its_retention_is_over() {
    let engine = engine().await;
    engine.registry.seed(
        SHORT_KEPT,
        task_type_document(
            SHORT_KEPT,
            &json!({"type": "object"}),
            &json!({"retention_days": 2}),
        ),
    );
    let ctx = tenant_user();
    let short = create(&engine, &ctx, SHORT_KEPT, "short").await.id;
    let long = create(&engine, &ctx, EXPORT_TYPE, "long").await.id;
    assert_eq!(finish(&engine, &ctx).await, short);
    assert_eq!(finish(&engine, &ctx).await, long);

    // Nothing is old enough yet.
    assert_eq!(cleanup(&engine, days(1)).await.tasks_removed, 0);
    assert!(engine.tasks.get(&ctx, short).await.is_ok());

    // The type with a short retention goes first, with all that was kept
    // about it.
    assert_eq!(cleanup(&engine, days(3)).await.tasks_removed, 1);
    assert!(gone(engine.tasks.get(&ctx, short).await));
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    assert!(
        engine
            .tasks
            .entries(&ctx, short, page.clone())
            .await
            .is_err()
    );
    assert!(engine.tasks.events(&ctx, short, page).await.is_err());
    assert!(engine.tasks.notes(&ctx, short).await.is_err());
    assert!(engine.tasks.get(&ctx, long).await.is_ok());

    // The default retention is 180 days after the end.
    assert_eq!(cleanup(&engine, days(179)).await.tasks_removed, 0);
    assert_eq!(cleanup(&engine, days(181)).await.tasks_removed, 1);
    assert!(gone(engine.tasks.get(&ctx, long).await));
    assert_eq!(cleanup(&engine, days(181)).await, CleanupReport::default());
}

#[tokio::test]
async fn a_task_that_never_ends_is_ended_at_the_hard_limit() {
    let engine = engine().await;
    let ctx = tenant_user();
    let stuck = create(&engine, &ctx, EXPORT_TYPE, "stuck").await.id;

    let early = cleanup(&engine, days(364)).await;
    assert_eq!(early.tasks_ended, 0);
    let late = cleanup(&engine, days(366)).await;
    assert_eq!(late.tasks_ended, 1);
    let ended = engine.tasks.get(&ctx, stuck).await.expect("read");
    assert_eq!(ended.state, TaskState::Cancelled);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::ForciblyCancelled)
    );
    // Its place in the queue is free again: nothing is left to correct.
    assert_eq!(corrected(&engine).await, 0);
}

#[tokio::test]
async fn an_idempotency_key_is_free_again_after_its_window() {
    let engine = engine().await;
    let ctx = tenant_user();
    let first = create(&engine, &ctx, EXPORT_TYPE, "monthly").await.id;
    assert_eq!(finish(&engine, &ctx).await, first);
    // Inside the window the key still names the first task.
    assert_eq!(cleanup(&engine, days(6)).await.keys_removed, 0);
    assert_eq!(
        create(&engine, &ctx, EXPORT_TYPE, "monthly").await.id,
        first
    );

    assert_eq!(cleanup(&engine, days(8)).await.keys_removed, 1);
    let second = create(&engine, &ctx, EXPORT_TYPE, "monthly").await.id;
    assert_ne!(second, first);
    // The key of an unfinished task is never removed.
    assert_eq!(cleanup(&engine, days(30)).await.keys_removed, 0);
}

/// One check of the counters: how many were wrong.
async fn corrected(engine: &Engine) -> u64 {
    engine
        .background
        .reconcile_counters(OffsetDateTime::now_utc())
        .await
        .expect("a check of the counters")
}

/// Somebody breaks the counters of queued tasks: each counts 40 too many.
/// Returns how many counters there are.
async fn break_counters(engine: &Engine) -> u64 {
    use tenant_queue_backlog::Column;
    let conn = engine.db.conn().expect("a connection");
    let broken = tenant_queue_backlog::Entity::update_many()
        .col_expr(Column::Used, Expr::col(Column::Used).add(40))
        .filter(sea_orm::Condition::all())
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    broken.rows_affected
}

#[tokio::test]
async fn a_counter_that_drifted_is_corrected() {
    let engine = engine().await;
    let ctx = tenant_user();
    for key in ["a", "b", "c"] {
        create(&engine, &ctx, EXPORT_TYPE, key).await;
    }
    assert_eq!(corrected(&engine).await, 0);

    assert!(break_counters(&engine).await > 0);
    assert!(corrected(&engine).await > 0);
    assert_eq!(corrected(&engine).await, 0);

    // The counter counts again: three tasks leave, none is left.
    for _ in 0..3 {
        finish(&engine, &ctx).await;
    }
    assert_eq!(corrected(&engine).await, 0);
}

/// An engine that checks two counters of a kind at a time, with one
/// queued task for each of five tenants: five counters of queued tasks.
async fn five_counters() -> Engine {
    let mut config = TaskEngineConfig::default();
    config.retention.cleanup_batch_size = 2;
    let engine = engine_with(config).await;
    for _ in 0..5 {
        create(&engine, &tenant_user(), EXPORT_TYPE, "a").await;
    }
    engine
}

/// Marks three of the counters as written at `at`, as every create, claim
/// and end of a task of their tenants does.
async fn use_three_counters(engine: &Engine, at: OffsetDateTime) {
    use sea_orm::ColumnTrait;
    use tenant_queue_backlog::Column;
    use toolkit_db::secure::SecureEntityExt;

    let conn = engine.db.conn().expect("a connection");
    let all = AccessScope::allow_all();
    let busy: Vec<Uuid> = tenant_queue_backlog::Entity::find()
        .secure()
        .scope_with(&all)
        .order_by(Column::OwnerTenantId, sea_orm::Order::Desc)
        .limit(3)
        .all(&conn)
        .await
        .expect("the counters")
        .into_iter()
        .map(|row| row.owner_tenant_id)
        .collect();
    tenant_queue_backlog::Entity::update_many()
        .col_expr(Column::UpdatedAt, Expr::value(at))
        .filter(sea_orm::Condition::all().add(Column::OwnerTenantId.is_in(busy)))
        .secure()
        .scope_with(&all)
        .exec(&conn)
        .await
        .expect("an update");
}

#[tokio::test]
async fn every_counter_has_its_turn_however_often_the_others_are_written() {
    let engine = five_counters().await;
    assert_eq!(break_counters(&engine).await, 5);

    // Three checks of two counters each reach all five, although three of
    // the counters are written again before every check. A check that
    // took the counters nobody wrote for the longest time would look at
    // the same two every time.
    let start = OffsetDateTime::now_utc();
    let mut fixed = 0;
    for pass in 0..3 {
        let at = start + time::Duration::minutes(pass);
        use_three_counters(&engine, at + time::Duration::seconds(1)).await;
        fixed += engine
            .background
            .reconcile_counters(at)
            .await
            .expect("a check");
    }
    assert_eq!(fixed, 5);

    // After the last counter the walk starts again at the first.
    assert_eq!(break_counters(&engine).await, 5);
    assert_eq!(corrected(&engine).await, 2);
}

#[tokio::test]
async fn the_check_of_the_counters_goes_on_where_another_instance_stopped() {
    use crate::domain::service::background::BackgroundService;
    use crate::infra::storage::background_store::SqlBackgroundStore;
    use crate::test_support::engine::EveryShard;

    let engine = five_counters().await;
    assert_eq!(break_counters(&engine).await, 5);
    assert_eq!(corrected(&engine).await, 2);

    // The instance stops; another one leads the first shard now. It does
    // not look at the first two counters again: the place the walk
    // stopped at is in the database.
    let other = BackgroundService::new(
        std::sync::Arc::clone(&engine.db),
        std::sync::Arc::new(SqlBackgroundStore::new(&engine.config)),
        std::sync::Arc::new(EveryShard),
        std::sync::Arc::clone(&engine.config),
        std::sync::Arc::clone(&engine.signals),
    );
    let now = OffsetDateTime::now_utc();
    assert_eq!(other.reconcile_counters(now).await.expect("a check"), 2);
    assert_eq!(other.reconcile_counters(now).await.expect("a check"), 1);
    assert_eq!(other.reconcile_counters(now).await.expect("a check"), 0);
}

#[tokio::test]
async fn tasks_of_a_type_the_operator_keeps_forever_are_never_removed() {
    let mut config = TaskEngineConfig::default();
    config.retention.hard_retention_days = 0;
    config.task_types = vec![TaskTypeOverride {
        pattern: EXPORT_TYPE.to_owned(),
        retention_days: Some(0),
        ..TaskTypeOverride::default()
    }];
    assert_eq!(config.validate(), Ok(()));
    let engine = engine_with(config).await;
    engine.registry.seed(
        SHORT_KEPT,
        task_type_document(
            SHORT_KEPT,
            &json!({"type": "object"}),
            &json!({"retention_days": 2}),
        ),
    );
    let ctx = tenant_user();
    let short = create(&engine, &ctx, SHORT_KEPT, "short").await.id;
    let kept = create(&engine, &ctx, EXPORT_TYPE, "kept").await.id;
    assert_eq!(finish(&engine, &ctx).await, short);
    assert_eq!(finish(&engine, &ctx).await, kept);

    // A hundred years later only the task with a retention is gone.
    let report = cleanup(&engine, days(36_500)).await;
    assert_eq!(report.tasks_removed, 1);
    assert!(gone(engine.tasks.get(&ctx, short).await));
    let task = engine.tasks.get(&ctx, kept).await.expect("still there");
    assert_eq!(task.state, TaskState::Completed);
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    assert!(
        !engine
            .tasks
            .events(&ctx, kept, page)
            .await
            .expect("its history")
            .items
            .is_empty()
    );
    assert_eq!(cleanup(&engine, days(36_500)).await.tasks_removed, 0);
}

#[tokio::test]
async fn every_task_is_kept_forever_when_the_default_retention_is_off() {
    let mut config = TaskEngineConfig::default();
    config.retention.global_retention_days = 0;
    config.retention.hard_retention_days = 0;
    config.trust_limits.global.max_retention_days = 0;
    config.trust_limits.tenant_owned.max_retention_days = 0;
    assert_eq!(config.validate(), Ok(()));
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let kept = create(&engine, &ctx, EXPORT_TYPE, "kept").await.id;
    assert_eq!(finish(&engine, &ctx).await, kept);
    assert_eq!(cleanup(&engine, days(36_500)).await.tasks_removed, 0);
    assert!(engine.tasks.get(&ctx, kept).await.is_ok());
}

#[tokio::test]
async fn the_age_limit_of_unfinished_tasks_is_its_own_setting() {
    // Shorter than the default.
    let mut config = TaskEngineConfig::default();
    config.retention.max_unfinished_age_days = 10;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let stuck = create(&engine, &ctx, EXPORT_TYPE, "stuck").await.id;
    assert_eq!(cleanup(&engine, days(9)).await.tasks_ended, 0);
    assert_eq!(cleanup(&engine, days(11)).await.tasks_ended, 1);
    let ended = engine.tasks.get(&ctx, stuck).await.expect("read");
    assert_eq!(ended.state, TaskState::Cancelled);

    // Off: a task may stay unfinished for ever.
    let mut config = TaskEngineConfig::default();
    config.retention.max_unfinished_age_days = 0;
    let engine = engine_with(config).await;
    let stuck = create(&engine, &ctx, EXPORT_TYPE, "stuck").await.id;
    assert_eq!(cleanup(&engine, days(36_500)).await.tasks_ended, 0);
    let still = engine.tasks.get(&ctx, stuck).await.expect("read");
    assert_eq!(still.state, TaskState::Queued);
}
