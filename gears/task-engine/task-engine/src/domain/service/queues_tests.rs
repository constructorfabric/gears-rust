use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{ClaimRequest, NewTask, QueueKind, Reason, TaskEngineError, TaskState};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine};
use crate::test_support::queues::{LIMITED, seed};

async fn create(engine: &Engine, ctx: &SecurityContext, key: &str) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

async fn claim(engine: &Engine, ctx: &SecurityContext) -> Result<usize, (u16, Option<Reason>)> {
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    match engine.claims.claim(ctx, request).await {
        Ok(claimed) => Ok(claimed.claims.len()),
        Err(error) => Err(status(error)),
    }
}

fn status(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

#[tokio::test]
async fn a_queue_shows_the_callers_tasks_by_state() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let other = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    for key in ["a", "b", "c"] {
        create(&engine, &ctx, key).await;
    }
    create(&engine, &other, "x").await;
    assert_eq!(claim(&engine, &ctx).await, Ok(1));

    let queue = engine
        .queues
        .get(&ctx, DEFAULT_QUEUE)
        .await
        .expect("a queue");
    assert_eq!(queue.id, DEFAULT_QUEUE);
    assert_eq!(queue.kind, QueueKind::Standard);
    assert_eq!((queue.depth, queue.running), (2, 1));
    let mut states: Vec<_> = queue
        .states
        .iter()
        .map(|count| (count.state, count.count))
        .collect();
    states.sort_by_key(|(_, count)| *count);
    assert_eq!(
        states,
        vec![(TaskState::Claimed, 1), (TaskState::Queued, 2)]
    );
    assert!(queue.hold.is_none());
    // Another tenant sees its own tasks only.
    let theirs = engine
        .queues
        .get(&other, DEFAULT_QUEUE)
        .await
        .expect("a queue");
    assert_eq!((theirs.depth, theirs.running), (1, 0));

    // The list holds every queue of the platform, with its limits.
    let listed = engine.queues.list(&ctx).await.expect("queues");
    let ids: Vec<&str> = listed.iter().map(|queue| queue.id.as_str()).collect();
    assert!(
        ids.contains(&DEFAULT_QUEUE) && ids.contains(&LIMITED),
        "{ids:?}"
    );
    let limited = listed
        .iter()
        .find(|queue| queue.id == LIMITED)
        .expect("the limited queue");
    assert_eq!(limited.max_concurrency, Some(3));
    assert_eq!(limited.max_concurrency_per_tenant, Some(2));
    assert_eq!(limited.depth, 0);

    let error = engine
        .queues
        .get(&ctx, "gts.cf.core.tasks.queue.v1~acme.app.queues.nope.v1")
        .await
        .expect_err("no such queue");
    assert_eq!(status(error).0, 404);
}

#[tokio::test]
async fn a_held_queue_gives_no_task_until_it_is_released() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    create(&engine, &ctx, "a").await;

    let held = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "database maintenance".to_owned())
        .await
        .expect("held");
    let first = held.hold.expect("a hold");
    assert_eq!(first.held_by, ctx.subject_id());
    assert_eq!(first.reason, "database maintenance");
    // A second hold changes nothing: the first one stays.
    let second = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "another reason".to_owned())
        .await
        .expect("held");
    assert_eq!(second.hold.expect("a hold").reason, "database maintenance");

    // Tasks still enter the queue, and none leaves it.
    create(&engine, &ctx, "b").await;
    assert_eq!(claim(&engine, &ctx).await, Ok(0));
    assert_eq!(
        engine
            .queues
            .get(&ctx, DEFAULT_QUEUE)
            .await
            .expect("a queue")
            .depth,
        2
    );

    let released = engine
        .queues
        .release(&ctx, DEFAULT_QUEUE, "maintenance done".to_owned())
        .await
        .expect("released");
    assert!(released.hold.is_none());
    assert_eq!(claim(&engine, &ctx).await, Ok(1));
    // Releasing again changes nothing.
    engine
        .queues
        .release(&ctx, DEFAULT_QUEUE, String::new())
        .await
        .expect("released");
}

#[tokio::test]
async fn holding_a_queue_needs_the_right_to_configure_it() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    engine.pdp.refuse("configure");
    let error = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "no".to_owned())
        .await
        .expect_err("not allowed");
    assert_eq!(status(error), (403, None));
    // A caller of no operator tenant that may not configure queues gets
    // the same answer: who the operator tenants are is asked only after
    // the decision point allowed, so the answer tells such a caller
    // nothing about them.
    let outsider = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let error = engine
        .queues
        .hold(&outsider, DEFAULT_QUEUE, "no".to_owned())
        .await
        .expect_err("not allowed");
    assert_eq!(status(error), (403, None));
    assert!(
        engine
            .queues
            .get(&ctx, DEFAULT_QUEUE)
            .await
            .expect("a queue")
            .hold
            .is_none()
    );
    engine.pdp.allow_again();
    let error = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "x".repeat(5_000))
        .await
        .expect_err("too long");
    assert_eq!(status(error).0, 400);
}

#[tokio::test]
async fn the_reason_of_a_hold_is_no_longer_than_its_column() {
    use crate::domain::service::queues::HOLD_REASON_MAX_CHARS;

    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    // One character more than the column takes: the caller is told, and
    // the database is not asked to store it.
    let error = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "x".repeat(HOLD_REASON_MAX_CHARS + 1))
        .await
        .expect_err("too long");
    assert_eq!(status(error).0, 400);

    // Characters are counted, not bytes.
    let longest = "\u{e9}".repeat(HOLD_REASON_MAX_CHARS);
    let held = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, longest.clone())
        .await
        .expect("held");
    assert_eq!(held.hold.map(|hold| hold.reason), Some(longest));
    // The reason of a release is only written to the history.
    engine
        .queues
        .release(&ctx, DEFAULT_QUEUE, "x".repeat(HOLD_REASON_MAX_CHARS + 1))
        .await
        .expect("released");
}

#[tokio::test]
async fn only_an_operator_tenant_holds_and_releases_a_queue() {
    let engine = engine().await;
    let operator = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    // A tenant administrator: the decision point allows `configure`, for
    // its own tenant.
    let tenant_admin = ctx_of(Uuid::new_v4(), Uuid::new_v4());

    let error = engine
        .queues
        .hold(&tenant_admin, DEFAULT_QUEUE, "mine".to_owned())
        .await
        .expect_err("a hold stops the queue for every tenant");
    // The caller is told why: it holds `configure`, and that is not enough.
    assert_eq!(status(error), (403, Some(Reason::OperatorTenantRequired)));
    let read = engine
        .queues
        .get(&tenant_admin, DEFAULT_QUEUE)
        .await
        .expect("read");
    assert!(read.hold.is_none());

    engine
        .queues
        .hold(&operator, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    let error = engine
        .queues
        .release(&tenant_admin, DEFAULT_QUEUE, String::new())
        .await
        .expect_err("and so does a release");
    assert_eq!(status(error), (403, Some(Reason::OperatorTenantRequired)));
    let read = engine
        .queues
        .get(&operator, DEFAULT_QUEUE)
        .await
        .expect("read");
    assert!(read.hold.is_some());
}

#[test]
fn a_deployment_names_no_operator_tenant_until_it_is_configured() {
    // Nobody holds a queue by default: every caller is of a tenant that is
    // not in an empty list (the test above).
    let config = crate::config::TaskEngineConfig::default();
    assert!(config.queue_holds.operator_tenant_ids.is_empty());
}

#[tokio::test]
async fn one_queue_is_asked_about_by_its_name_and_not_as_a_resource() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    // The test decision point refuses a request that names a resource and
    // not its tenant, as the decision point that walks the tenant tree
    // does. The engine knows no tenant of a queue.
    engine.queues.get(&ctx, DEFAULT_QUEUE).await.expect("read");
    engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    engine
        .queues
        .release(&ctx, DEFAULT_QUEUE, String::new())
        .await
        .expect("released");
    let seen = engine.pdp.seen();
    assert!(seen.iter().any(|asked| asked.action == "configure"));
    for asked in seen {
        assert_eq!(asked.resource_type, task_engine_sdk::gts::QUEUE_TYPE);
        assert_eq!(asked.resource_id, None);
        assert_eq!(
            asked.properties,
            vec![format!("queue_id={DEFAULT_QUEUE}")],
            "{}",
            asked.action
        );
    }
}

#[tokio::test]
async fn the_right_to_configure_must_hold_in_the_tenant_of_the_caller() {
    // The decision point allows `configure`, in another tenant only. A
    // hold writes no row under that answer, so the engine must decide it.
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    engine.pdp.elsewhere_only_for("configure");
    for hold in [true, false] {
        let refused = if hold {
            engine
                .queues
                .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
                .await
        } else {
            engine
                .queues
                .release(&ctx, DEFAULT_QUEUE, "done".to_owned())
                .await
        };
        assert!(matches!(refused, Err(DomainError::Denied)), "{refused:?}");
    }
    let seen = engine.queues.get(&ctx, DEFAULT_QUEUE).await.expect("read");
    assert!(seen.hold.is_none(), "the queue is not held");

    // With the right in its own tenant the same caller holds the queue.
    let engine = engine_with_operator().await;
    let held = engine
        .queues
        .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    assert_eq!(held.hold.expect("a hold").reason, "maintenance");
}

/// A new engine like the one of [`engine`].
async fn engine_with_operator() -> Engine {
    engine().await
}

/// A queue store whose hold the database gives up a number of times, after
/// the hold was written: as a deadlock at a later statement or at the
/// commit does.
struct GivenUp {
    inner: crate::infra::storage::queue_store::SqlQueueStore,
    left: std::sync::atomic::AtomicU32,
    holds: std::sync::atomic::AtomicU32,
    /// Holds and releases that came with a scope without a limit.
    unlimited: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl crate::domain::repos::QueueStore for GivenUp {
    async fn hold_of<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        queue_id: Uuid,
    ) -> Result<Option<crate::domain::repos::HoldRecord>, crate::domain::repos::StoreError> {
        self.inner.hold_of(conn, queue_id).await
    }

    async fn hold<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        own: &toolkit_security::AccessScope,
        change: &crate::domain::repos::HoldChange,
    ) -> Result<bool, crate::domain::repos::StoreError> {
        use std::sync::atomic::Ordering;

        self.holds.fetch_add(1, Ordering::SeqCst);
        self.seen(own, change);
        let held = self.inner.hold(conn, own, change).await?;
        let given_up = self
            .left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if given_up {
            return Err(crate::domain::repos::StoreError::Contention);
        }
        Ok(held)
    }

    async fn release<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        own: &toolkit_security::AccessScope,
        change: &crate::domain::repos::HoldChange,
    ) -> Result<bool, crate::domain::repos::StoreError> {
        self.seen(own, change);
        self.inner.release(conn, own, change).await
    }

    async fn states<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &toolkit_security::AccessScope,
        queue_id: Uuid,
    ) -> Result<Vec<(TaskState, u64)>, crate::domain::repos::StoreError> {
        self.inner.states(conn, scope, queue_id).await
    }
}

impl GivenUp {
    /// Counts a scope that is not the tenant of the caller alone.
    fn seen(&self, own: &toolkit_security::AccessScope, change: &crate::domain::repos::HoldChange) {
        if *own != toolkit_security::AccessScope::for_tenant(change.tenant_id) {
            self.unlimited
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn the_history_of_a_hold_is_written_under_the_tenant_of_the_caller_alone() {
    use std::sync::atomic::Ordering;

    // The rows of the hold have no tenant, and the store names its own
    // scope for them. What the service gives is for the event of the hold,
    // and that is a row of the caller's tenant (DESIGN §2.1).
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let (queues, store) = queues_given_up(&engine, 0);

    queues
        .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    queues
        .release(&ctx, DEFAULT_QUEUE, "done".to_owned())
        .await
        .expect("released");
    assert_eq!(store.holds.load(Ordering::SeqCst), 1);
    assert_eq!(store.unlimited.load(Ordering::SeqCst), 0);
}

/// The queue service of the engine over a store that gives up `given_up`
/// holds.
fn queues_given_up(
    engine: &Engine,
    given_up: u32,
) -> (
    crate::domain::service::QueueService<GivenUp>,
    std::sync::Arc<GivenUp>,
) {
    use std::sync::Arc;

    let store = Arc::new(GivenUp {
        inner: crate::infra::storage::queue_store::SqlQueueStore::new(&engine.config),
        left: std::sync::atomic::AtomicU32::new(given_up),
        holds: std::sync::atomic::AtomicU32::new(0),
        unlimited: std::sync::atomic::AtomicU32::new(0),
    });
    let queues = crate::domain::service::QueueService::new(
        Arc::clone(&engine.db),
        Arc::clone(&store),
        engine.catalog.clone(),
        crate::domain::authz::Authorizer::new(engine.pdp.clone()),
        Arc::clone(&engine.config),
        Arc::clone(&engine.signals),
    );
    (queues, store)
}

#[tokio::test]
async fn a_write_the_database_gave_up_is_rolled_back_and_run_again() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let (queues, store) = queues_given_up(&engine, 2);

    let held = queues
        .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("the third run went through");
    assert_eq!(store.holds.load(Ordering::SeqCst), 3);
    // Each run that was given up had written the hold. Had it stayed, the
    // third run would have found the queue held and written no history.
    assert_eq!(held.hold.expect("a hold").reason, "maintenance");
}

#[tokio::test]
async fn a_write_the_database_always_gives_up_changes_nothing_and_asks_to_try_again() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let (queues, store) = queues_given_up(&engine, u32::MAX);

    let error = queues
        .hold(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect_err("given up three times");
    assert_eq!(status(error).0, 503);
    assert_eq!(store.holds.load(Ordering::SeqCst), 3);
    let queue = engine.queues.get(&ctx, DEFAULT_QUEUE).await.expect("read");
    assert!(queue.hold.is_none(), "nothing of the three runs stayed");
}
