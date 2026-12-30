use std::collections::HashSet;

use serde_json::json;
use task_engine_sdk::gts::{DEAD_LETTER_QUEUE, DEFAULT_QUEUE};
use task_engine_sdk::{
    NewTask, PageRequest, Reason, TaskEngineError, TaskEventType, TaskState, Urgency,
};

use super::*;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};
use crate::test_support::queues::{FIFO, LIMITED, seed};

fn claim_from(queues: &[&str], max_tasks: u32) -> ClaimRequest {
    ClaimRequest {
        queues: queues.iter().map(|queue| (*queue).to_owned()).collect(),
        max_tasks,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    }
}

fn new_task(key: &str, queue: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": key}))
        .idempotency_key(key)
        .queue(queue)
}

/// Creates a task and returns its identifier.
async fn create(engine: &Engine, ctx: &SecurityContext, key: &str, queue: &str) -> Uuid {
    engine
        .tasks
        .create(ctx, new_task(key, queue))
        .await
        .expect("created")
        .task()
        .id
}

async fn ids(engine: &Engine, ctx: &SecurityContext, request: ClaimRequest) -> Vec<Uuid> {
    let claimed = engine.claims.claim(ctx, request).await.expect("claimed");
    claimed.claims.iter().map(|claim| claim.task.id).collect()
}

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

#[tokio::test]
async fn a_queued_task_is_claimed_once_with_a_lease() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;

    let claimed = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 5))
        .await
        .expect("claimed");
    assert_eq!(claimed.domain.as_str(), "default");
    assert_eq!(claimed.claims.len(), 1);
    let claim = &claimed.claims[0];
    assert_eq!(claim.task.id, task_id);
    assert_eq!(claim.task.state, TaskState::Claimed);
    assert_eq!(claim.task.attempt, 1);
    assert_eq!(claim.task.input, Some(json!({"report_id": "a"})));
    let assignment = claim.task.assignment.as_ref().expect("assigned");
    assert_eq!(
        (assignment.assignee_subject, assignment.worker_id.as_str()),
        (ctx.subject_id(), "worker-1")
    );
    assert_eq!(claim.lease.task_id, task_id);
    assert_eq!((claim.lease.attempt, claim.lease.lease_epoch), (1, 1));
    assert_eq!(Some(claim.lease.session_id), claimed.session_id);
    assert!(!claim.lease.lease_token.is_nil());
    assert!(claim.lease.deadline > OffsetDateTime::now_utc());
    assert!(!claim.lease.is_lost());

    // The task is taken: the next claim finds nothing, and readers see it claimed.
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 5))
            .await
            .is_empty()
    );
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Claimed);
    let history = engine
        .tasks
        .events(
            &ctx,
            task_id,
            PageRequest {
                cursor: None,
                limit: None,
            },
        )
        .await
        .expect("history");
    let types: Vec<_> = history.items.iter().map(|event| event.event_type).collect();
    assert_eq!(
        types,
        vec![TaskEventType::TaskCreated, TaskEventType::TaskClaimed]
    );
    // The history never carries the lease token.
    assert!(
        !history.items[1]
            .data
            .to_string()
            .contains(&claim.lease.lease_token.to_string())
    );
}

#[tokio::test]
async fn a_fifo_queue_gives_critical_first_then_priority_then_age() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let old = create(&engine, &ctx, "old", FIFO).await;
    let newer = create(&engine, &ctx, "newer", FIFO).await;
    let mut important = new_task("important", FIFO);
    important.priority = Some(1);
    let important = engine
        .tasks
        .create(&ctx, important)
        .await
        .expect("created")
        .task()
        .id;
    let mut urgent = new_task("urgent", FIFO);
    urgent.urgency = Urgency::Critical;
    urgent.priority = Some(900);
    let urgent = engine
        .tasks
        .create(&ctx, urgent)
        .await
        .expect("created")
        .task()
        .id;

    assert_eq!(
        ids(&engine, &ctx, claim_from(&[FIFO], 1)).await,
        vec![urgent]
    );
    assert_eq!(
        ids(&engine, &ctx, claim_from(&[FIFO], 2)).await,
        vec![important, old]
    );
    assert_eq!(
        ids(&engine, &ctx, claim_from(&[FIFO], 2)).await,
        vec![newer]
    );
}

#[tokio::test]
async fn a_round_robin_queue_serves_tenants_in_turn() {
    let engine = engine().await;
    let (busy, quiet) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[busy.subject_tenant_id(), quiet.subject_tenant_id()]);
    let mut busy_tasks = HashSet::new();
    for n in 0..6 {
        busy_tasks.insert(create(&engine, &busy, &format!("b{n}"), DEFAULT_QUEUE).await);
    }
    let quiet_first = create(&engine, &quiet, "q0", DEFAULT_QUEUE).await;
    let quiet_second = create(&engine, &quiet, "q1", DEFAULT_QUEUE).await;

    // The busy tenant came first and has three times the backlog, yet the
    // quiet tenant gets every second task until it has none left.
    let worker = tenant_user();
    let first = ids(&engine, &worker, claim_from(&[DEFAULT_QUEUE], 4)).await;
    assert_eq!(first.len(), 4);
    let from_quiet: Vec<Uuid> = first
        .iter()
        .copied()
        .filter(|id| !busy_tasks.contains(id))
        .collect();
    assert_eq!(from_quiet, vec![quiet_first, quiet_second]);
    let rest = ids(&engine, &worker, claim_from(&[DEFAULT_QUEUE], 10)).await;
    assert_eq!(rest.len(), 4);
    assert!(rest.iter().all(|id| busy_tasks.contains(id)));
}

#[tokio::test]
async fn single_claims_on_a_round_robin_queue_reach_every_tenant() {
    // The default queue is `round_robin` and has no limits, so every round
    // reads 8 spare candidates behind the one it wants. The tenant cursor
    // must stay at the tenant that was served, not behind the spares: with
    // three tenants a cursor behind the spares came back to the same tenant
    // on every claim and the other two got nothing.
    let engine = engine().await;
    let tenants = [tenant_user(), tenant_user(), tenant_user()];
    let tenant_ids: Vec<Uuid> = tenants
        .iter()
        .map(SecurityContext::subject_tenant_id)
        .collect();
    engine.pdp.also_allow(&tenant_ids);
    let mut owner_of = std::collections::HashMap::new();
    for (index, tenant) in tenants.iter().enumerate() {
        for n in 0..3 {
            let id = create(&engine, tenant, &format!("t{index}-{n}"), DEFAULT_QUEUE).await;
            owner_of.insert(id, index);
        }
    }
    let worker = tenant_user();

    let mut served = Vec::new();
    for _ in 0..9 {
        let taken = ids(&engine, &worker, claim_from(&[DEFAULT_QUEUE], 1)).await;
        assert_eq!(taken.len(), 1);
        served.push(owner_of[&taken[0]]);
    }

    // Every turn of three claims serves each tenant once.
    for turn in served.chunks(3) {
        let mut turn = turn.to_vec();
        turn.sort_unstable();
        assert_eq!(turn, vec![0, 1, 2], "served in the order {served:?}");
    }
}

#[tokio::test]
async fn concurrency_limits_are_exact() {
    let engine = engine().await;
    seed(&engine.registry);
    let (first, second) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[first.subject_tenant_id(), second.subject_tenant_id()]);
    for n in 0..4 {
        create(&engine, &first, &format!("f{n}"), LIMITED).await;
        create(&engine, &second, &format!("s{n}"), LIMITED).await;
    }
    let worker = tenant_user();
    // Three at once for the queue, two for one tenant.
    let claimed = engine
        .claims
        .claim(&worker, claim_from(&[LIMITED], 10))
        .await
        .expect("claimed");
    assert_eq!(claimed.claims.len(), 3);
    let mut per_tenant: HashMap<Uuid, u32> = HashMap::new();
    for claim in &claimed.claims {
        *per_tenant.entry(claim.task.owner_tenant_id).or_default() += 1;
    }
    assert!(
        per_tenant.values().all(|count| *count <= 2),
        "{per_tenant:?}"
    );

    // Work is left, but no slot: the worker is told to come back.
    let error = engine
        .claims
        .claim(&worker, claim_from(&[LIMITED], 10))
        .await
        .expect_err("full");
    assert!(
        matches!(error, DomainError::ConcurrencyLimit { .. }),
        "{error:?}"
    );
    let wire = TaskEngineError::from(error);
    assert_eq!(
        (wire.status_code(), Reason::of(&wire)),
        (429, Some(Reason::ConcurrencyLimit))
    );
    // A queue without limits is not affected.
    create(&engine, &first, "other", DEFAULT_QUEUE).await;
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED, DEFAULT_QUEUE], 10))
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn a_claimed_task_leaves_the_queue_depth() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    assert!(
        engine
            .tasks
            .create(&ctx, new_task("b", DEFAULT_QUEUE))
            .await
            .is_err()
    );
    assert_eq!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .len(),
        1
    );
    // The place in the queue is free again.
    create(&engine, &ctx, "b", DEFAULT_QUEUE).await;
}

#[tokio::test]
async fn racing_claims_never_share_a_task() {
    let engine = Arc::new(engine().await);
    let ctx = tenant_user();
    let mut created = HashSet::new();
    for n in 0..12 {
        created.insert(create(&engine, &ctx, &format!("t{n}"), DEFAULT_QUEUE).await);
    }
    let mut handles = Vec::new();
    for worker in 0..6 {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 4);
            request.worker_id = format!("worker-{worker}");
            engine.claims.claim(&ctx, request).await.expect("claimed")
        }));
    }
    let mut taken = Vec::new();
    let mut tokens = HashSet::new();
    for handle in handles {
        for claim in handle.await.expect("joined").claims {
            taken.push(claim.task.id);
            tokens.insert(claim.lease.lease_token);
        }
    }
    assert_eq!(taken.len(), 12, "every task is claimed");
    assert_eq!(
        taken.iter().copied().collect::<HashSet<_>>(),
        created,
        "and none twice"
    );
    assert_eq!(tokens.len(), 12);
}

#[tokio::test]
async fn a_waiting_claim_wakes_when_a_task_arrives() {
    let engine = Arc::new(engine().await);
    let ctx = tenant_user();
    let parked = {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(20);
            let started = Instant::now();
            let claimed = engine.claims.claim(&ctx, request).await.expect("claimed");
            (claimed.claims.len(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    create(&engine, &ctx, "late", DEFAULT_QUEUE).await;
    let (count, waited) = parked.await.expect("joined");
    assert_eq!(count, 1);
    assert!(waited < Duration::from_secs(10), "woke after {waited:?}");

    // Without work the claim answers empty after its wait, not before.
    let mut request = claim_from(&[DEFAULT_QUEUE], 1);
    request.wait = Duration::from_millis(300);
    let started = Instant::now();
    assert!(ids(&engine, &ctx, request).await.is_empty());
    assert!(started.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn a_worker_only_gets_what_its_scope_allows() {
    let engine = engine().await;
    let (owner, stranger) = (tenant_user(), tenant_user());
    let task_id = create(&engine, &owner, "a", DEFAULT_QUEUE).await;
    // A worker of another tenant sees no work in the shared queue.
    assert!(
        ids(&engine, &stranger, claim_from(&[DEFAULT_QUEUE], 5))
            .await
            .is_empty()
    );
    assert_eq!(
        ids(&engine, &owner, claim_from(&[DEFAULT_QUEUE], 5)).await,
        vec![task_id]
    );

    engine.pdp.refuse("claim");
    let error = engine
        .claims
        .claim(&owner, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect_err("refused");
    assert_eq!(error, DomainError::Denied);
}

#[tokio::test]
async fn bad_claims_are_refused() {
    let engine = engine().await;
    let ctx = tenant_user();
    let field = |error: DomainError| match error {
        DomainError::Invalid { field, .. } => field,
        other => panic!("expected a refused field, got {other:?}"),
    };
    let claim = |request: ClaimRequest| engine.claims.claim(&ctx, request);

    assert_eq!(
        field(claim(claim_from(&[], 1)).await.expect_err("refused")),
        "queues"
    );
    assert_eq!(
        field(
            claim(claim_from(&[DEAD_LETTER_QUEUE], 1))
                .await
                .expect_err("refused")
        ),
        "queues"
    );
    let unknown = "gts.cf.core.tasks.queue.v1~acme.app.nope.v1";
    assert_eq!(
        field(claim(claim_from(&[unknown], 1)).await.expect_err("refused")),
        "queues"
    );
    assert_eq!(
        field(
            claim(claim_from(&[DEFAULT_QUEUE], 0))
                .await
                .expect_err("refused")
        ),
        "max_tasks"
    );
    assert_eq!(
        field(
            claim(claim_from(&[DEFAULT_QUEUE], 10_000))
                .await
                .expect_err("refused")
        ),
        "max_tasks"
    );
    let mut bad_worker = claim_from(&[DEFAULT_QUEUE], 1);
    bad_worker.worker_id = "has space".to_owned();
    assert_eq!(
        field(claim(bad_worker).await.expect_err("refused")),
        "worker_id"
    );
    let mut other_domain = claim_from(&[DEFAULT_QUEUE], 1);
    other_domain.domain = Some(DomainId("eu".to_owned()));
    let error = claim(other_domain).await.expect_err("refused");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::TaskDomainMismatch)
    );
    // Naming a queue twice is the same as naming it once.
    assert!(
        claim(claim_from(&[DEFAULT_QUEUE, DEFAULT_QUEUE], 1))
            .await
            .is_ok()
    );
    // The same queue named very often is still one queue.
    let repeated = vec![DEFAULT_QUEUE; 10_000];
    assert!(claim(claim_from(&repeated, 1)).await.is_ok());
}

#[tokio::test]
async fn a_very_long_queue_list_is_refused_before_any_lookup() {
    let engine = engine().await;
    let ctx = tenant_user();
    // 200,000 distinct names: comparing each with all the others would be
    // 2 * 10^10 comparisons. The walk stops at the first name over the limit.
    let names: Vec<String> = (0..200_000)
        .map(|n| format!("gts.cf.core.tasks.queue.v1~acme.app.q{n}.v1"))
        .collect();
    let request = ClaimRequest {
        queues: names,
        ..claim_from(&[], 1)
    };
    let asked_before = engine.pdp.seen().len();
    let started = Instant::now();

    let error = engine
        .claims
        .claim(&ctx, request)
        .await
        .expect_err("refused");

    assert!(
        matches!(&error, DomainError::Invalid { field, .. } if field == "queues"),
        "got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    // Refused before the decision point or the registry was asked.
    assert_eq!(engine.pdp.seen().len(), asked_before);
}

/// A catalog that answers as the registry of the engine does, except that
/// it cannot give the name of a task type while `down` is set.
struct NamelessCatalog {
    inner: Arc<dyn Catalog>,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Catalog for NamelessCatalog {
    async fn task_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<crate::domain::catalog::TaskTypeSettings>, CatalogError> {
        self.inner.task_type(ctx, id).await
    }

    async fn queue(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<QueueSettings>, CatalogError> {
        self.inner.queue(ctx, id).await
    }

    async fn task_type_name(
        &self,
        ctx: &SecurityContext,
        uuid: Uuid,
    ) -> Result<String, CatalogError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CatalogError::Unavailable("the registry is down".to_owned()));
        }
        self.inner.task_type_name(ctx, uuid).await
    }

    async fn queue_name(&self, ctx: &SecurityContext, uuid: Uuid) -> Result<String, CatalogError> {
        self.inner.queue_name(ctx, uuid).await
    }

    async fn queues(&self, ctx: &SecurityContext) -> Result<Vec<Arc<QueueSettings>>, CatalogError> {
        self.inner.queues(ctx).await
    }

    async fn entry_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<crate::domain::catalog::EntryTypeSettings>, CatalogError> {
        self.inner.entry_type(ctx, id).await
    }
}

#[tokio::test]
async fn a_committed_claim_is_answered_when_the_registry_gives_no_type_name() {
    use crate::infra::publisher::Events;
    use crate::infra::storage::claim_store::SqlClaimStore;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "k1", DEFAULT_QUEUE).await;
    let catalog = Arc::new(NamelessCatalog {
        inner: engine.catalog.clone(),
        down: std::sync::atomic::AtomicBool::new(true),
    });
    let claims = ClaimService::new(
        Arc::clone(&engine.db),
        Arc::new(SqlClaimStore::with_events(&engine.config, Events::none())),
        catalog.clone(),
        Authorizer::new(engine.pdp.clone()),
        Arc::clone(&engine.config),
        Arc::clone(&engine.signals),
    );

    // The round commits and the registry then fails: the worker must still
    // get the lease, or nobody could ever use it.
    let claimed = claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("the claim is answered");

    assert_eq!(claimed.claims.len(), 1);
    let claim = &claimed.claims[0];
    assert_eq!(claim.task.id, task);
    assert!(!claim.lease.lease_token.is_nil());
    assert!(claimed.session_id.is_some_and(|session| !session.is_nil()));
    // The stored task is claimed with the token the worker was given.
    let stored = engine.tasks.get(&ctx, task).await.expect("read");
    assert_eq!(stored.state, TaskState::Claimed);

    // With the registry back, the same lease works.
    catalog.down.store(false, Ordering::SeqCst);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("the lease the worker got is the lease of the task");
}

/// The rows of the worker sessions.
async fn sessions(engine: &Engine) -> Vec<crate::infra::storage::entity::worker_session::Model> {
    use sea_orm::EntityTrait;
    use toolkit_db::secure::SecureEntityExt;

    use crate::domain::authz::{EngineScopeReason, engine_scope};
    use crate::infra::storage::entity::worker_session;

    let conn = engine.db.conn().expect("connection");
    worker_session::Entity::find()
        .secure()
        .scope_with(&engine_scope(EngineScopeReason::Dispatch))
        .all(&conn)
        .await
        .expect("sessions")
}

#[tokio::test]
async fn a_claim_and_a_heartbeat_say_how_often_the_worker_must_beat() {
    // A third of the lease of the session, in whole seconds.
    for (lease_secs, every_secs) in [(30, 10), (12, 4)] {
        let config = crate::config::TaskEngineConfig {
            task_types: vec![crate::config::TaskTypeOverride {
                pattern: EXPORT_TYPE.to_owned(),
                timeouts: crate::config::TypeTimeoutsOverride {
                    heartbeat_timeout_secs: Some(lease_secs),
                    ..crate::config::TypeTimeoutsOverride::default()
                },
                ..crate::config::TaskTypeOverride::default()
            }],
            ..crate::config::TaskEngineConfig::default()
        };
        let engine = engine_with(config).await;
        let ctx = tenant_user();
        create(&engine, &ctx, "a", DEFAULT_QUEUE).await;

        let claimed = engine
            .claims
            .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .expect("claimed");
        let every = Some(Duration::from_secs(every_secs));
        assert_eq!(
            claimed.heartbeat_interval, every,
            "a lease of {lease_secs} s"
        );
        let session = claimed.session_id.expect("a session");
        let lease = &claimed.claims[0].lease;
        let beat = engine
            .work
            .heartbeat(&ctx, &claimed.domain, session, &[lease])
            .await
            .expect("alive");
        assert_eq!(beat.heartbeat_interval, every);
        // A claim that takes nothing names no session, and no pace.
        let mut again = claim_from(&[DEFAULT_QUEUE], 1);
        again.session_id = Some(session);
        let nothing = engine.claims.claim(&ctx, again).await.expect("empty");
        assert_eq!(
            (nothing.session_id, nothing.heartbeat_interval),
            (None, None)
        );
        // Three of them are the lease the engine counts.
        let left = beat.session_deadline - time::OffsetDateTime::now_utc();
        assert!(
            left <= time::Duration::seconds(i64::from(lease_secs))
                && left > time::Duration::seconds(i64::from(lease_secs) - 5),
            "{left} of a lease of {lease_secs} s"
        );
    }
}

#[tokio::test]
async fn a_session_is_reused_while_it_is_live() {
    let engine = engine().await;
    let ctx = tenant_user();
    for key in ["a", "b", "c", "d"] {
        create(&engine, &ctx, key, DEFAULT_QUEUE).await;
    }
    let first = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("claimed");
    let session = first.session_id.expect("the first task opens a session");
    let mut again = claim_from(&[DEFAULT_QUEUE], 1);
    again.session_id = Some(session);
    let second = engine.claims.claim(&ctx, again).await.expect("claimed");
    assert_eq!(second.session_id, Some(session));
    // Tasks claimed in a session carry its identifier.
    assert_eq!(second.claims[0].lease.session_id, session);
    assert_eq!(sessions(&engine).await.len(), 1);

    // A session of another worker, or an unknown one, is replaced by a new one.
    let mut other_worker = claim_from(&[DEFAULT_QUEUE], 1);
    other_worker.session_id = Some(session);
    other_worker.worker_id = "worker-2".to_owned();
    let other = engine
        .claims
        .claim(&ctx, other_worker)
        .await
        .expect("claimed");
    assert_eq!(other.claims.len(), 1);
    assert!(other.session_id.is_some());
    assert_ne!(other.session_id, Some(session));
    let mut unknown = claim_from(&[DEFAULT_QUEUE], 1);
    unknown.session_id = Some(Uuid::new_v4());
    let opened = engine.claims.claim(&ctx, unknown).await.expect("claimed");
    assert_eq!(opened.claims.len(), 1);
    assert_ne!(opened.session_id, Some(session));
    assert_ne!(opened.session_id, other.session_id);
    assert_eq!(sessions(&engine).await.len(), 3);
}

// ---------------------------------------------------------------- idle claims

#[tokio::test]
async fn a_claim_that_gets_nothing_opens_no_session() {
    let engine = engine().await;
    let ctx = tenant_user();

    let empty = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("answered");

    assert!(empty.claims.is_empty());
    assert_eq!(empty.session_id, None);
    assert!(sessions(&engine).await.is_empty());

    // Not even when the worker names a session that does not exist.
    let mut named = claim_from(&[DEFAULT_QUEUE], 1);
    named.session_id = Some(Uuid::new_v4());
    let empty = engine.claims.claim(&ctx, named).await.expect("answered");
    assert_eq!(empty.session_id, None);
    assert!(sessions(&engine).await.is_empty());

    // The first task opens it.
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let claimed = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("claimed");
    let rows = sessions(&engine).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(Some(rows[0].session_id), claimed.session_id);
    assert_eq!(
        (rows[0].worker_subject, rows[0].worker_id.as_str()),
        (ctx.subject_id(), "worker-1")
    );
}

#[tokio::test]
async fn idle_claims_of_one_scope_ask_the_database_once() {
    let engine = engine().await;
    let ctx = tenant_user();

    // The first claim asks whether the queue has work.
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    let after_first = engine.claims.load();
    assert_eq!((after_first.probes, after_first.rounds), (1, 0));

    // A thousand more, from many worker processes, ask nothing.
    for worker in 0..1_000 {
        let mut request = claim_from(&[DEFAULT_QUEUE], 1);
        request.worker_id = format!("worker-{worker}");
        assert!(ids(&engine, &ctx, request).await.is_empty());
    }
    let after = engine.claims.load();
    assert_eq!((after.probes, after.rounds), (1, 0));
    assert_eq!(after.requests, 1_001);
    assert!(sessions(&engine).await.is_empty());
}

#[tokio::test]
async fn a_new_task_ends_the_idle_answer_at_once() {
    let engine = engine().await;
    let ctx = tenant_user();
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );

    // The answer "empty" is one poll interval good, but a task created on
    // this node makes it stale.
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;

    assert_eq!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1)).await,
        vec![task_id]
    );
}

#[tokio::test]
async fn the_idle_answer_of_one_tenant_does_not_hide_the_work_of_another() {
    let engine = engine().await;
    let idle = tenant_user();
    let busy = tenant_user();
    let task_id = create(&engine, &busy, "a", DEFAULT_QUEUE).await;

    // The queue has work, but none this tenant may see.
    assert!(
        ids(&engine, &idle, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    assert!(
        ids(&engine, &idle, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    assert_eq!(engine.claims.load().rounds, 0);

    assert_eq!(
        ids(&engine, &busy, claim_from(&[DEFAULT_QUEUE], 1)).await,
        vec![task_id]
    );
}

#[tokio::test]
async fn a_task_from_another_node_is_seen_after_the_poll_interval() {
    let config = TaskEngineConfig {
        claim_poll_interval_ms: 50,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );

    // Another node creates the task: this node gets no signal.
    let other = engine.other_node();
    let task_id = create(&other, &ctx, "a", DEFAULT_QUEUE).await;

    // Within the interval the index may still say "empty".
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1)).await,
        vec![task_id]
    );
}

#[tokio::test]
async fn a_parked_claim_on_another_node_gets_the_task_within_the_poll_interval() {
    let config = TaskEngineConfig {
        claim_poll_interval_ms: 50,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let ctx = tenant_user();

    let waiting = {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(10);
            ids(&engine, &ctx, request).await
        })
    };
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(engine.claims.load().parked, 1);
    let probes_while_parked = engine.claims.load().probes;

    let other = engine.other_node();
    let task_id = create(&other, &ctx, "a", DEFAULT_QUEUE).await;

    let claimed = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("woken in time")
        .expect("joined");
    assert_eq!(claimed, vec![task_id]);
    assert_eq!(engine.claims.load().parked, 0);
    // While it waited, it looked once per interval, not more.
    assert!(probes_while_parked <= 4, "{probes_while_parked} probes");
}

#[tokio::test]
async fn many_parked_claims_of_one_scope_cost_one_look_per_interval() {
    let config = TaskEngineConfig {
        claim_poll_interval_ms: 100,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let ctx = tenant_user();

    let mut waiting = Vec::new();
    for worker in 0..200 {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        waiting.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.worker_id = format!("worker-{worker}");
            request.wait = Duration::from_millis(450);
            ids(&engine, &ctx, request).await
        }));
    }
    for claim in waiting {
        assert!(claim.await.expect("joined").is_empty());
    }

    let load = engine.claims.load();
    assert_eq!(load.rounds, 0);
    // 450 ms are at most five intervals of 100 ms, plus the first look.
    assert!(
        load.probes <= 8,
        "{} probes for 200 parked claims",
        load.probes
    );
    assert_eq!(load.parked, 0);
}

#[tokio::test]
async fn a_claim_above_the_parked_cap_is_answered_at_once() {
    let config = TaskEngineConfig {
        claim_idle_retry_after_secs: 10,
        claim_parked_max: 2,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let ctx = tenant_user();

    let mut waiting = Vec::new();
    for _ in 0..2 {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        waiting.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(2);
            engine.claims.claim(&ctx, request).await.expect("answered")
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.claims.load().parked, 2);

    let mut third = claim_from(&[DEFAULT_QUEUE], 1);
    third.wait = Duration::from_secs(30);
    let started = Instant::now();
    let answer = engine.claims.claim(&ctx, third).await.expect("answered");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(answer.claims.is_empty());
    let wait = answer.retry_after.expect("told when to come back");
    assert!(
        (Duration::from_secs(8)..=Duration::from_secs(12)).contains(&wait),
        "{wait:?}"
    );

    // The parked claims waited their time: they may claim again at once.
    for claim in waiting {
        let answer = claim.await.expect("joined");
        assert!(answer.claims.is_empty());
        assert_eq!(answer.retry_after, None);
    }
}

#[tokio::test]
async fn an_empty_answer_without_waiting_says_when_to_come_back() {
    let engine = engine().await;
    let ctx = tenant_user();

    let mut seen = HashSet::new();
    for _ in 0..50 {
        let answer = engine
            .claims
            .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .expect("answered");
        let wait = answer.retry_after.expect("told when to come back");
        // Five seconds, 20% more or less.
        assert!(
            (Duration::from_secs(4)..=Duration::from_secs(6)).contains(&wait),
            "{wait:?}"
        );
        seen.insert(wait);
    }
    // Not one wave: the answers are spread.
    assert!(seen.len() > 10, "{} different waits", seen.len());

    // A claim that got a task is told nothing.
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let claimed = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("claimed");
    assert_eq!(claimed.retry_after, None);
}

#[tokio::test]
async fn no_advice_is_given_when_it_is_turned_off() {
    let config = TaskEngineConfig {
        claim_idle_retry_after_secs: 0,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let answer = engine
        .claims
        .claim(&tenant_user(), claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("answered");
    assert_eq!(answer.retry_after, None);
}

#[tokio::test]
async fn a_queue_at_its_limit_is_answered_from_memory_until_a_slot_is_free() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    for key in ["a", "b", "c"] {
        create(&engine, &ctx, key, LIMITED).await;
    }
    // The queue lets one tenant run two tasks at once.
    let first = engine
        .claims
        .claim(&ctx, claim_from(&[LIMITED], 2))
        .await
        .expect("claimed");
    assert_eq!(first.claims.len(), 2);

    // The third task waits for a slot: the first such claim runs a round…
    let limited = engine.claims.claim(&ctx, claim_from(&[LIMITED], 1)).await;
    assert!(matches!(limited, Err(DomainError::ConcurrencyLimit { .. })));
    let after_first = engine.claims.load();

    // …and the next ones are refused without one.
    for _ in 0..20 {
        let limited = engine.claims.claim(&ctx, claim_from(&[LIMITED], 1)).await;
        assert!(matches!(limited, Err(DomainError::ConcurrencyLimit { .. })));
    }
    let after = engine.claims.load();
    assert_eq!(
        (after.probes, after.rounds),
        (after_first.probes, after_first.rounds)
    );

    // A freed slot is a signal: the next claim looks again and wins.
    let lease = first.claims.into_iter().next().expect("one").lease;
    engine
        .work
        .release(&ctx, &lease, task_engine_sdk::ReleaseRequest::default())
        .await
        .expect("released");
    assert_eq!(ids(&engine, &ctx, claim_from(&[LIMITED], 2)).await.len(), 1);
}

/// The p1 scale target (PRD §6.1 Capacity): 10,000 clients, 1,000 tasks
/// running at the same time. What it proves is the shape of the cost: the
/// database is asked per tenant and per task, not per client.
#[tokio::test]
async fn ten_thousand_clients_and_a_thousand_running_tasks() {
    const TENANTS: usize = 100;
    const WORKERS_PER_TENANT: usize = 100;
    const TASKS_PER_TENANT: usize = 10;
    let engine = engine_with(TaskEngineConfig {
        // One look per entry for the whole test: the cost is then exact.
        claim_poll_interval_ms: 600_000,
        ..TaskEngineConfig::default()
    })
    .await;
    // Every client is its own subject; a hundred of them share a tenant.
    let clients: Vec<Vec<SecurityContext>> = (0..TENANTS)
        .map(|_| {
            let tenant = Uuid::new_v4();
            (0..WORKERS_PER_TENANT)
                .map(|_| ctx_of(Uuid::new_v4(), tenant))
                .collect()
        })
        .collect();
    let all = || clients.iter().flatten();

    // 1. Ten thousand clients ask, and there is no work.
    for ctx in all() {
        assert!(
            ids(&engine, ctx, claim_from(&[DEFAULT_QUEUE], 1))
                .await
                .is_empty()
        );
    }
    let idle = engine.claims.load();
    assert_eq!(idle.requests, 10_000);
    // One read for the whole queue: it is empty for every tenant.
    assert_eq!((idle.probes, idle.rounds), (1, 0));
    assert!(sessions(&engine).await.is_empty());

    // 2. A thousand tasks, ten per tenant.
    let mut created = HashSet::new();
    for tenant in &clients {
        for task in 0..TASKS_PER_TENANT {
            created.insert(create(&engine, &tenant[0], &format!("t{task}"), DEFAULT_QUEUE).await);
        }
    }
    assert_eq!(created.len(), 1_000);

    // 3. Every client asks once more: a thousand of them get a task each.
    let mut leases = Vec::new();
    for ctx in all() {
        let answer = engine
            .claims
            .claim(ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .expect("answered");
        for claim in answer.claims {
            leases.push((ctx.clone(), claim.lease));
        }
    }
    let taken: HashSet<Uuid> = leases.iter().map(|(_, lease)| lease.task_id).collect();
    assert_eq!(leases.len(), 1_000);
    assert_eq!(taken, created, "every task was claimed, and once");
    // One session per client that holds a task, and none for the other 9,000.
    assert_eq!(sessions(&engine).await.len(), 1_000);

    let busy = engine.claims.load();
    // A round per task taken, and per tenant one round that found the
    // queue empty for it. The other 8,900 claims asked nothing.
    assert_eq!(busy.rounds - idle.rounds, 1_100);
    // One read for the queue, which has work now, and one per tenant.
    assert!(busy.probes - idle.probes <= 101, "{busy:?}");

    // 4. The thousand tasks run at the same time.
    for (ctx, lease) in &leases {
        let task = engine.work.start(ctx, lease).await.expect("started");
        assert_eq!(task.state, TaskState::Running);
    }

    // 5. While they run, ten thousand more check-ins cost nothing.
    for ctx in all() {
        assert!(
            ids(&engine, ctx, claim_from(&[DEFAULT_QUEUE], 1))
                .await
                .is_empty()
        );
    }
    let after = engine.claims.load();
    assert_eq!(after.requests, 30_000);
    assert_eq!((after.probes, after.rounds), (busy.probes, busy.rounds));
    assert_eq!(sessions(&engine).await.len(), 1_000);
}

#[tokio::test]
async fn concurrent_claims_with_a_stale_index_never_take_a_task_twice() {
    let engine = Arc::new(engine().await);
    let ctx = tenant_user();
    let mut created = HashSet::new();
    for key in 0..20 {
        created.insert(create(&engine, &ctx, &format!("t{key}"), DEFAULT_QUEUE).await);
    }

    let mut claims = Vec::new();
    for worker in 0..60 {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        claims.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.worker_id = format!("worker-{worker}");
            ids(&engine, &ctx, request).await
        }));
    }
    let mut taken = Vec::new();
    for claim in claims {
        taken.extend(claim.await.expect("joined"));
    }

    let distinct: HashSet<Uuid> = taken.iter().copied().collect();
    assert_eq!(distinct.len(), taken.len(), "a task was claimed twice");
    assert!(distinct.is_subset(&created));
    // Whatever the index said to the claims that lost: nothing is lost.
    let rest = ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 20)).await;
    assert_eq!(distinct.len() + rest.len(), 20);
}

#[tokio::test]
async fn several_queues_are_served_in_rotation() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let mut in_default = HashSet::new();
    for n in 0..3 {
        in_default.insert(create(&engine, &ctx, &format!("d{n}"), DEFAULT_QUEUE).await);
        create(&engine, &ctx, &format!("f{n}"), FIFO).await;
    }
    // One task per claim: the claims alternate between the two queues
    // instead of emptying one first.
    let mut from_default = 0;
    for _ in 0..4 {
        let taken = ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE, FIFO], 1)).await;
        assert_eq!(taken.len(), 1);
        from_default += usize::from(in_default.contains(&taken[0]));
    }
    assert_eq!(from_default, 2);
}

#[tokio::test]
async fn a_node_that_stops_hands_out_no_more_work() {
    let engine = Arc::new(engine().await);
    let ctx = tenant_user();
    let parked = {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(20);
            let started = Instant::now();
            let claimed = engine.claims.claim(&ctx, request).await.expect("answered");
            (claimed.claims.len(), started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    engine.claims.stop_taking_claims();

    // The claim that waited comes back at once, empty.
    let (count, waited) = parked.await.expect("joined");
    assert_eq!(count, 0);
    assert!(
        waited < Duration::from_secs(10),
        "came back after {waited:?}"
    );

    // Work that arrives now stays queued for another node.
    let task_id = create(&engine, &ctx, "late", DEFAULT_QUEUE).await;
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    let task = engine.tasks.get(&ctx, task_id).await.expect("the task");
    assert_eq!(task.state, TaskState::Queued);
}

#[test]
fn a_round_that_lost_a_race_says_nothing_about_its_queues() {
    use crate::domain::dispatch::RoundOutcome;
    use crate::domain::ready::Readiness;

    let nothing_there = RoundOutcome::default();
    assert_eq!(super::found_by(&nothing_there), Some(Readiness::Empty));

    let at_the_limit = RoundOutcome {
        skipped_for_capacity: true,
        ..RoundOutcome::default()
    };
    assert_eq!(super::found_by(&at_the_limit), Some(Readiness::Blocked));

    // Another claim took the chosen task. The queue may hold more, so the
    // index must not be told that it is empty or full.
    for skipped_for_capacity in [false, true] {
        let lost = RoundOutcome {
            skipped_for_capacity,
            lost_races: 1,
            ..RoundOutcome::default()
        };
        assert_eq!(super::found_by(&lost), None);
    }
}

#[tokio::test]
async fn a_worker_gets_no_task_from_a_queue_it_may_not_claim() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let allowed = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    create(&engine, &ctx, "b", FIFO).await;
    // The worker may claim, but not from FIFO.
    engine.pdp.refuse_queue(FIFO);

    for queues in [&[FIFO][..], &[DEFAULT_QUEUE, FIFO][..]] {
        let refused = engine.claims.claim(&ctx, claim_from(queues, 5)).await;
        assert!(matches!(refused, Err(DomainError::Denied)), "{queues:?}");
    }
    let claimed = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 5))
        .await
        .expect("claimed");
    let taken: Vec<Uuid> = claimed.claims.iter().map(|claim| claim.task.id).collect();
    assert_eq!(taken, vec![allowed]);

    // Every claim decision names its queue, and the worker's later calls
    // name the queue and the type of the task.
    let queue_of = |queue: &str| format!("queue_id={queue}");
    let seen = engine.pdp.seen();
    let claims: Vec<_> = seen.iter().filter(|seen| seen.action == "claim").collect();
    assert!(!claims.is_empty());
    assert!(claims.iter().all(|seen| {
        seen.properties.contains(&queue_of(DEFAULT_QUEUE))
            || seen.properties.contains(&queue_of(FIFO))
    }));
    let before = seen.len();
    engine
        .work
        .start(&ctx, &claimed.claims[0].lease)
        .await
        .expect("started");
    let seen = engine.pdp.seen();
    let start = seen[before..]
        .iter()
        .find(|seen| seen.action == "claim")
        .expect("the start asked for the right to work on the task");
    assert!(start.properties.contains(&queue_of(DEFAULT_QUEUE)));
    assert!(start.properties.contains(&format!("type_id={EXPORT_TYPE}")));
    // A worker call is about one task: the task is named, as its own type,
    // with its tenant and its holder.
    assert_eq!(start.resource_id, Some(allowed));
    assert_eq!(start.resource_type, EXPORT_TYPE);
    for property in [
        format!("owner_tenant_id={}", ctx.subject_tenant_id()),
        format!("assignee_subject={}", ctx.subject_id()),
    ] {
        assert!(start.properties.contains(&property), "{property}");
    }
    // A claim is about many tasks: none is named.
    assert!(claims.iter().all(|seen| seen.resource_id.is_none()));
}

#[tokio::test]
async fn one_ready_task_costs_one_claim_round_however_many_claims_wait() {
    // A long poll interval: only the signal can wake a claim in this test.
    let config = TaskEngineConfig {
        claim_poll_interval_ms: 30_000,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let ctx = tenant_user();

    let mut waiting = Vec::new();
    for worker in 0..200 {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        waiting.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.worker_id = format!("worker-{worker}");
            request.wait = Duration::from_millis(1_500);
            ids(&engine, &ctx, request).await
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(engine.claims.load().parked, 200);
    let rounds_before = engine.claims.load().rounds;

    let task = create(&engine, &ctx, "one", DEFAULT_QUEUE).await;

    let mut taken = Vec::new();
    for claim in waiting {
        taken.extend(claim.await.expect("joined"));
    }
    assert_eq!(taken, [task]);
    // The claim that took the task, and the one it woke to look for more.
    // Before, each of the 200 claims ran a round for the one task.
    let rounds = engine.claims.load().rounds - rounds_before;
    assert!(rounds <= 3, "{rounds} claim rounds for one task");
}

#[tokio::test]
async fn a_wake_up_reaches_the_worker_that_may_take_the_task() {
    // A long poll interval: only the signal can wake a claim in this test.
    let config = TaskEngineConfig {
        claim_poll_interval_ms: 30_000,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let park = |ctx: SecurityContext, worker: String| {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.worker_id = worker;
            request.wait = Duration::from_secs(5);
            let started = Instant::now();
            (ids(&engine, &ctx, request).await, started.elapsed())
        })
    };
    // Ten workers of other tenants wait first, so the signal wakes them first.
    let others: Vec<_> = (0..10)
        .map(|worker| park(tenant_user(), format!("other-{worker}")))
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let owner = tenant_user();
    let mine = park(owner.clone(), "mine".to_owned());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(engine.claims.load().parked, 11);

    let task = create(&engine, &owner, "mine", DEFAULT_QUEUE).await;

    let (taken, waited) = mine.await.expect("joined");
    assert_eq!(taken, [task]);
    // Each woken worker that may not take the task wakes the next one.
    assert!(waited < Duration::from_secs(2), "woke after {waited:?}");
    for other in others {
        other.abort();
    }
}

#[tokio::test]
async fn one_subject_parks_no_more_claims_than_its_share() {
    let config = TaskEngineConfig {
        claim_idle_retry_after_secs: 10,
        claim_parked_max: 100,
        claim_parked_max_per_subject: 2,
        ..TaskEngineConfig::default()
    };
    let engine = Arc::new(engine_with(config).await);
    let greedy = tenant_user();

    let mut waiting = Vec::new();
    for _ in 0..2 {
        let engine = Arc::clone(&engine);
        let ctx = greedy.clone();
        waiting.push(tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(2);
            engine.claims.claim(&ctx, request).await.expect("answered")
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.claims.load().parked, 2);

    // The third claim of the same subject is answered at once, and told
    // when to come back. The node has 98 places left.
    let mut third = claim_from(&[DEFAULT_QUEUE], 1);
    third.wait = Duration::from_secs(30);
    let started = Instant::now();
    let answer = engine.claims.claim(&greedy, third).await.expect("answered");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(answer.claims.is_empty());
    assert!(answer.retry_after.is_some());
    assert_eq!(engine.claims.load().parked, 2);

    // Another subject still parks.
    let other = {
        let engine = Arc::clone(&engine);
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_millis(600);
            engine
                .claims
                .claim(&tenant_user(), request)
                .await
                .expect("answered")
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.claims.load().parked, 3);
    assert_eq!(other.await.expect("joined").retry_after, None);

    for claim in waiting {
        claim.await.expect("joined");
    }
    // Every place is given back: the subject parks again.
    assert_eq!(engine.claims.load().parked, 0);
    assert_eq!(engine.claims.parked_by.held_by(greedy.subject_id()), 0);
}

/// An engine whose claims take their permits from a gate of `permits`.
async fn gated(permits: u32) -> (Engine, Arc<Gate>) {
    let mut config = TaskEngineConfig::default();
    config.admission.max_inflight_requests = permits;
    config.admission.acquire_timeout_ms = 30;
    config.admission.retry_after_secs = 7;
    config.claim_poll_interval_ms = 200;
    let gate = Arc::new(Gate::new(&config.admission));
    let mut engine = engine_with(config).await;
    engine.claims = engine.claims.with_gate(Arc::clone(&gate));
    (engine, gate)
}

#[tokio::test]
async fn a_claim_on_a_full_node_is_refused_and_takes_nothing() {
    let (engine, gate) = gated(1).await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;

    // Another request holds the only permit of the node.
    let held = gate.enter().await.expect("a permit");
    let rounds = engine.claims.load().rounds;
    let error = engine
        .claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            error,
            DomainError::Overloaded {
                retry_after_secs: 7
            }
        ),
        "{error:?}"
    );
    assert_eq!(TaskEngineError::from(error).status_code(), 429);
    // The claim did not reach the database.
    assert_eq!(engine.claims.load().rounds, rounds);

    // With a free permit the same claim gets the task, and gives the
    // permit back.
    drop(held);
    let taken = ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1)).await;
    assert_eq!(taken, vec![task_id]);
    assert_eq!(gate.free(), 1);
}

#[tokio::test]
async fn a_parked_claim_holds_no_permit() {
    let (engine, gate) = gated(1).await;
    let engine = Arc::new(engine);
    let ctx = tenant_user();

    let parked = {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(5);
            ids(&engine, &ctx, request).await
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(engine.claims.load().parked, 1);
    // The claim waits, and the only permit of the node is free for the
    // create that gives it its task.
    assert_eq!(gate.free(), 1);
    let permit = gate.enter().await.expect("a permit");
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    drop(permit);
    assert_eq!(parked.await.expect("joined"), vec![task_id]);
    assert_eq!(gate.free(), 1);
}

#[tokio::test]
async fn a_task_that_cannot_be_read_does_not_block_its_queue() {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::infra::storage::entity::task;
    use crate::infra::storage::payload::{CODEC_ZSTD, MAGIC};

    let engine = engine().await;
    let ctx = tenant_user();
    let damaged = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let good = create(&engine, &ctx, "b", DEFAULT_QUEUE).await;
    let later = create(&engine, &ctx, "c", DEFAULT_QUEUE).await;

    // The input of the first task is damaged in the database: it says it
    // is compressed, and what follows is not.
    let mut bytes = MAGIC.to_vec();
    bytes.push(CODEC_ZSTD);
    bytes.extend_from_slice(b"not zstd");
    let conn = engine.db.conn().expect("a connection");
    let written = task::Entity::update_many()
        .col_expr(task::Column::Input, Expr::value(bytes))
        .filter(task::Column::Id.eq(damaged))
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    assert_eq!(written.rows_affected, 1);

    // The claim passes the damaged task over and takes the next one,
    // in place of failing for every worker of the queue.
    let taken = ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1)).await;
    assert_eq!(taken, vec![good]);
    // And the next claim is not stopped by it either.
    let taken = ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 2)).await;
    assert_eq!(taken, vec![later]);

    // The damaged task did not stay in the queue to be met by every
    // later claim: the engine ended it as failed, with an error that
    // says why, and gave its place in the backlog back.
    let queue = engine
        .queues
        .get(&ctx, DEFAULT_QUEUE)
        .await
        .expect("the queue");
    assert_eq!(queue.depth, 0, "nothing is queued any more");
    let result = {
        use toolkit_db::secure::SecureEntityExt;

        use crate::infra::storage::entity::task_result;
        task_result::Entity::find()
            .filter(task_result::Column::TaskId.eq(damaged))
            .secure()
            .scope_with(&toolkit_security::AccessScope::allow_all())
            .one(&conn)
            .await
            .expect("a read")
            .expect("the damaged task has a result row")
    };
    assert_eq!(
        TaskState::from_code(u8::try_from(result.state_code).expect("a state code")),
        TaskState::Failed
    );
    let error = String::from_utf8(result.error_json.expect("an error")).expect("JSON text");
    assert!(error.contains("UNREADABLE_TASK"), "{error}");
}

#[tokio::test]
async fn a_waiting_claim_is_not_refused_when_the_node_is_busy() {
    let (engine, gate) = gated(1).await;
    let engine = Arc::new(engine);
    let ctx = tenant_user();

    let waiting = {
        let engine = Arc::clone(&engine);
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(5);
            engine.claims.claim(&ctx, request).await
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(engine.claims.load().parked, 1);

    // The node gets busy: another request holds its only permit. A task
    // arrives and wakes the claim, which gets no permit for its look.
    let held = gate.enter().await.expect("a permit");
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    // It was not sent away with `429`: it still waits.
    assert!(!waiting.is_finished(), "the claim was answered too early");
    assert_eq!(engine.claims.load().parked, 1);

    // The node has room again, and the claim gets the task at its next
    // look, without a new request of the worker.
    drop(held);
    let answer = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("answered soon after the permit came free")
        .expect("joined")
        .expect("not refused");
    let taken: Vec<Uuid> = answer.claims.iter().map(|claim| claim.task.id).collect();
    assert_eq!(taken, vec![task_id]);
    assert_eq!(gate.free(), 1);
}

#[tokio::test]
async fn an_answer_from_memory_costs_no_permit() {
    let (engine, gate) = gated(2).await;
    let ctx = tenant_user();
    // The first claim asks the database and remembers that the queue is
    // empty.
    let probes = engine.claims.load().probes;
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    assert_eq!(engine.claims.load().probes, probes + 1);

    // One permit is left, for the check of the next claim. Its look is
    // answered from memory and needs no second one.
    let held = gate.enter().await.expect("a permit");
    assert!(
        ids(&engine, &ctx, claim_from(&[DEFAULT_QUEUE], 1))
            .await
            .is_empty()
    );
    assert_eq!(engine.claims.load().probes, probes + 1);
    drop(held);
}

#[tokio::test]
async fn places_held_in_shards_of_an_old_layout_count_against_the_limit() {
    let engine = engine().await;
    seed(&engine.registry);
    let (first, second) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[first.subject_tenant_id(), second.subject_tenant_id()]);
    for n in 0..2 {
        create(&engine, &first, &format!("f{n}"), LIMITED).await;
        create(&engine, &second, &format!("s{n}"), LIMITED).await;
    }
    // Two tasks of the queue still run in a shard that its counter had
    // before the limit was lowered. The queue lets three run at once.
    engine.hold_places(LIMITED, 5, 2).await;
    let worker = tenant_user();
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 10))
            .await
            .len(),
        1
    );
    let error = engine
        .claims
        .claim(&worker, claim_from(&[LIMITED], 10))
        .await
        .expect_err("full");
    assert!(
        matches!(error, DomainError::ConcurrencyLimit { .. }),
        "{error:?}"
    );
}

fn critical(key: &str, queue: &str) -> NewTask {
    let mut task = new_task(key, queue);
    task.urgency = Urgency::Critical;
    task
}

async fn create_task(engine: &Engine, ctx: &SecurityContext, task: NewTask) -> Uuid {
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

#[tokio::test]
async fn a_critical_task_behind_a_tenant_at_its_limit_is_claimed() {
    let engine = engine().await;
    seed(&engine.registry);
    let (busy, other) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[busy.subject_tenant_id(), other.subject_tenant_id()]);
    // One tenant has five critical tasks, all older than the critical
    // task of the other tenant.
    let mut of_busy = Vec::new();
    for n in 0..5 {
        of_busy.push(create_task(&engine, &busy, critical(&format!("b{n}"), LIMITED)).await);
    }
    let waiting = create_task(&engine, &other, critical("o", LIMITED)).await;
    let worker = tenant_user();
    // The queue lets a tenant run two tasks at once.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 2)).await,
        of_busy[..2]
    );
    // Its other three stay the oldest critical tasks of the queue. A
    // claim for one task reads past them.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 1)).await,
        vec![waiting]
    );
}

#[tokio::test]
async fn critical_tasks_stay_oldest_first_across_queues_when_the_claim_reads_on() {
    let engine = engine().await;
    seed(&engine.registry);
    let (busy, other) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[busy.subject_tenant_id(), other.subject_tenant_id()]);
    let mut of_busy = Vec::new();
    for n in 0..4 {
        of_busy.push(create_task(&engine, &busy, critical(&format!("b{n}"), LIMITED)).await);
    }
    let in_fifo = create_task(&engine, &other, critical("f1", FIFO)).await;
    let in_limited = create_task(&engine, &other, critical("o", LIMITED)).await;
    let last = create_task(&engine, &other, critical("f2", FIFO)).await;
    let worker = tenant_user();
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 2)).await,
        of_busy[..2]
    );
    // The limited queue gives a task of the full tenant first. What it
    // gives after that is younger than the head of the other queue, and
    // is taken after it.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED, FIFO], 2)).await,
        vec![in_fifo, in_limited]
    );
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED, FIFO], 2)).await,
        vec![last]
    );
}

#[tokio::test]
async fn critical_tasks_of_a_queue_at_its_limit_are_answered_with_the_limit() {
    let engine = engine().await;
    seed(&engine.registry);
    // Three tenants, each with more critical tasks than it may run.
    let worker = tenant_user();
    let mut tenants = Vec::new();
    for n in 0..3 {
        let tenant = tenant_user();
        engine.pdp.also_allow(&[tenant.subject_tenant_id()]);
        for task in 0..3 {
            create_task(&engine, &tenant, critical(&format!("t{n}-{task}"), LIMITED)).await;
        }
        tenants.push(tenant);
    }
    // Three run at once in the queue: two of the first tenant and one of
    // the second.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 10))
            .await
            .len(),
        3
    );
    // The queue is full: the claim takes nothing and says so.
    let error = engine
        .claims
        .claim(&worker, claim_from(&[LIMITED], 10))
        .await
        .expect_err("full");
    assert!(
        matches!(error, DomainError::ConcurrencyLimit { .. }),
        "{error:?}"
    );
}

/// A `fifo` queue in which one tenant runs one task at a time.
const FIFO_PER_TENANT: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.fifo_per_tenant.v1";
/// A `fifo` queue that runs one task at a time.
const FIFO_ONE: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.fifo_one.v1";

fn seed_fifo_limits(engine: &Engine) {
    engine.registry.seed(
        FIFO_PER_TENANT,
        json!({
            "id": FIFO_PER_TENANT,
            "tenant_fairness": "fifo",
            "per_tenant_concurrency_limit": 1,
            "default_priority": 100
        }),
    );
    engine.registry.seed(
        FIFO_ONE,
        json!({
            "id": FIFO_ONE,
            "tenant_fairness": "fifo",
            "global_concurrency_limit": 1,
            "default_priority": 100
        }),
    );
}

/// An engine whose claims read 4 rows at a time and at most 8.
async fn engine_with_small_reads() -> Engine {
    engine_with(TaskEngineConfig {
        claim_scan_limit: 4,
        claim_scan_rows_max: 8,
        ..TaskEngineConfig::default()
    })
    .await
}

/// One claim round, run as the service runs it, and where it started.
struct Ran {
    outcome: RoundOutcome,
    queue_id: Uuid,
    /// The tenant the round started behind in the queue, if any.
    started_behind: Option<Uuid>,
}

/// Runs one round for `want` tasks of one queue and keeps nothing of it.
async fn round_of(engine: &Engine, ctx: &SecurityContext, queue: &str, want: u32) -> Ran {
    let request = claim_from(&[queue], want);
    let queues = engine.claims.check(ctx, &request).await.expect("a queue");
    let groups = engine.claims.authorize(ctx, queues).await.expect("allowed");
    let (scope, queues) = &groups[0];
    let queue_id = queues[0].uuid;
    let round = engine
        .claims
        .round(scope.tasks(), queues, &request, ctx.subject_id(), None);
    let started_behind = round.tenant_cursors.get(&queue_id).copied();
    let outcome = engine.claims.run(scope, round).await.expect("a round");
    Ran {
        outcome,
        queue_id,
        started_behind,
    }
}

#[tokio::test]
async fn a_tenant_at_its_limit_with_a_long_backlog_keeps_no_other_tenant_from_a_fifo_queue() {
    let engine = engine_with_small_reads().await;
    seed_fifo_limits(&engine);
    let (busy, other) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[busy.subject_tenant_id(), other.subject_tenant_id()]);
    let mut of_busy = Vec::new();
    for n in 0..13 {
        of_busy.push(create(&engine, &busy, &format!("b{n}"), FIFO_PER_TENANT).await);
    }
    let waiting = create(&engine, &other, "o", FIFO_PER_TENANT).await;
    let worker = tenant_user();
    // The tenant runs one task at a time: the first claim takes its oldest.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[FIFO_PER_TENANT], 1)).await,
        of_busy[..1]
    );
    // Twelve of its tasks stay at the head of the queue, and a claim reads
    // at most eight rows. The claim leaves the full tenant out of its
    // further reads and reaches the task of the other tenant.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[FIFO_PER_TENANT], 1)).await,
        vec![waiting]
    );
    // Now both tenants are at their limit: the worker is told so.
    let error = engine
        .claims
        .claim(&worker, claim_from(&[FIFO_PER_TENANT], 1))
        .await
        .expect_err("every tenant is at its limit");
    assert!(
        matches!(error, DomainError::ConcurrencyLimit { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_rows_a_fifo_claim_may_read_are_not_spent_on_a_full_tenant() {
    let engine = engine_with_small_reads().await;
    seed_fifo_limits(&engine);
    let (busy, other) = (tenant_user(), tenant_user());
    engine
        .pdp
        .also_allow(&[busy.subject_tenant_id(), other.subject_tenant_id()]);
    for n in 0..13 {
        create(&engine, &busy, &format!("b{n}"), FIFO_PER_TENANT).await;
    }
    create(&engine, &other, "o", FIFO_PER_TENANT).await;
    let worker = tenant_user();
    assert_eq!(
        ids(&engine, &worker, claim_from(&[FIFO_PER_TENANT], 1))
            .await
            .len(),
        1
    );
    let ran = round_of(&engine, &worker, FIFO_PER_TENANT, 1).await;
    assert_eq!(ran.outcome.won.len(), 1);
    // One page of the full tenant, then the one row of the other tenant.
    assert_eq!(ran.outcome.rows_read, 5);
    assert!(ran.outcome.skipped_for_capacity);
}

#[tokio::test]
async fn a_fifo_queue_at_its_limit_costs_one_read_and_not_all_a_claim_may_read() {
    let engine = engine_with_small_reads().await;
    seed_fifo_limits(&engine);
    let ctx = tenant_user();
    for n in 0..12 {
        create(&engine, &ctx, &format!("t{n}"), FIFO_ONE).await;
    }
    assert_eq!(
        ids(&engine, &ctx, claim_from(&[FIFO_ONE], 1)).await.len(),
        1
    );
    // The queue runs one task at a time, and it runs one. Eleven are
    // queued; a round reads one page of them and stops.
    let ran = round_of(&engine, &ctx, FIFO_ONE, 4).await;
    assert!(ran.outcome.won.is_empty());
    assert!(ran.outcome.skipped_for_capacity);
    assert_eq!(ran.outcome.rows_read, 4);
}

#[tokio::test]
async fn a_round_robin_queue_at_its_limit_asks_one_tenant_and_keeps_its_turn() {
    let engine = engine().await;
    seed(&engine.registry);
    let tenants: Vec<SecurityContext> = (0..5).map(|_| tenant_user()).collect();
    let tenant_ids: Vec<Uuid> = tenants
        .iter()
        .map(SecurityContext::subject_tenant_id)
        .collect();
    engine.pdp.also_allow(&tenant_ids);
    for (index, tenant) in tenants.iter().enumerate() {
        for n in 0..3 {
            create(&engine, tenant, &format!("t{index}-{n}"), LIMITED).await;
        }
    }
    let worker = tenant_user();
    // The queue runs three tasks at once.
    assert_eq!(
        ids(&engine, &worker, claim_from(&[LIMITED], 3)).await.len(),
        3
    );

    let ran = round_of(&engine, &worker, LIMITED, 3).await;
    assert!(ran.outcome.won.is_empty());
    assert!(ran.outcome.skipped_for_capacity);
    // Five tenants have queued tasks, and none of them can get one.
    assert_eq!(ran.outcome.probes, 1);
    // The tenant that was asked got nothing: the turn is still its own.
    assert!(ran.started_behind.is_some());
    assert_eq!(
        ran.outcome.tenant_cursors.get(&ran.queue_id).copied(),
        ran.started_behind
    );
}

/// Claims one task of the default queue.
async fn one(engine: &Engine, worker: &SecurityContext) -> Uuid {
    let taken = ids(engine, worker, claim_from(&[DEFAULT_QUEUE], 1)).await;
    assert_eq!(taken.len(), 1);
    taken[0]
}

#[tokio::test]
async fn a_worker_of_one_tenant_does_not_move_the_turn_of_a_worker_of_many() {
    let engine = engine().await;
    let tenants = [tenant_user(), tenant_user(), tenant_user()];
    let tenant_ids: Vec<Uuid> = tenants
        .iter()
        .map(SecurityContext::subject_tenant_id)
        .collect();
    let mut owner_of = std::collections::HashMap::new();
    for (index, tenant) in tenants.iter().enumerate() {
        for n in 0..4 {
            let id = create(&engine, tenant, &format!("t{index}-{n}"), DEFAULT_QUEUE).await;
            owner_of.insert(id, index);
        }
    }
    let platform = tenant_user();

    engine.pdp.also_allow(&tenant_ids);
    let first = owner_of[&one(&engine, &platform).await];
    // A worker of one of the other tenants, which sees that tenant only,
    // takes a task of its own in between, again and again.
    let own = (first + 1) % 3;
    engine.pdp.only_own_tenant();
    for _ in 0..2 {
        assert_eq!(owner_of[&one(&engine, &tenants[own]).await], own);
    }
    // The platform worker goes on where it was: its next two claims serve
    // the two tenants it has not served yet.
    engine.pdp.also_allow(&tenant_ids);
    let second = owner_of[&one(&engine, &platform).await];
    let third = owner_of[&one(&engine, &platform).await];
    let mut turn = vec![first, second, third];
    turn.sort_unstable();
    assert_eq!(
        turn,
        vec![0, 1, 2],
        "served {first}, {second}, {third} around the claims of tenant {own}"
    );
}

/// A claim store whose rounds the database gives up a number of times, as
/// it does for a deadlock.
struct GivenUp {
    inner: crate::infra::storage::claim_store::SqlClaimStore,
    left: std::sync::atomic::AtomicU32,
    rounds: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl ClaimStore for GivenUp {
    async fn end_unreadable<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        self.inner.end_unreadable(conn, engine, task_id, now).await
    }

    async fn claim_once<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &crate::domain::authz::TaskScopes,
        round: &ClaimRound,
    ) -> Result<RoundOutcome, StoreError> {
        self.rounds.fetch_add(1, Ordering::SeqCst);
        let given_up = self
            .left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if given_up {
            return Err(StoreError::Contention);
        }
        self.inner.claim_once(conn, scope, round).await
    }

    async fn has_queued<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
    ) -> Result<bool, StoreError> {
        self.inner.has_queued(conn, scope, queue_id).await
    }

    async fn open_session<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        worker_subject: Uuid,
        worker_id: &str,
        lease_secs: u32,
        now: OffsetDateTime,
    ) -> Result<Uuid, StoreError> {
        self.inner
            .open_session(conn, worker_subject, worker_id, lease_secs, now)
            .await
    }

    async fn session_is_live<C: toolkit_db::secure::DBRunner>(
        &self,
        conn: &C,
        session_id: Uuid,
        worker_subject: Uuid,
        worker_id: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        self.inner
            .session_is_live(conn, session_id, worker_subject, worker_id, now)
            .await
    }
}

/// The claims of the engine over a store that gives up `given_up` rounds.
fn claims_given_up(engine: &Engine, given_up: u32) -> (ClaimService<GivenUp>, Arc<GivenUp>) {
    let store = Arc::new(GivenUp {
        inner: crate::infra::storage::claim_store::SqlClaimStore::new(&engine.config),
        left: std::sync::atomic::AtomicU32::new(given_up),
        rounds: std::sync::atomic::AtomicU32::new(0),
    });
    let claims = ClaimService::new(
        Arc::clone(&engine.db),
        Arc::clone(&store),
        engine.catalog.clone(),
        Authorizer::new(engine.pdp.clone()),
        Arc::clone(&engine.config),
        Arc::clone(&engine.signals),
    );
    (claims, store)
}

#[tokio::test]
async fn a_round_the_database_gave_up_is_a_lost_race_and_not_an_error() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let (claims, store) = claims_given_up(&engine, 2);

    let claimed = claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("the worker gets no error");
    let taken: Vec<Uuid> = claimed.claims.iter().map(|claim| claim.task.id).collect();
    assert_eq!(taken, vec![task_id], "the third round took the task");
    assert_eq!(store.rounds.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_claim_whose_every_round_is_given_up_ends_empty_after_a_bounded_number_of_rounds() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let (claims, store) = claims_given_up(&engine, u32::MAX);

    let claimed = claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("an empty answer, not an error");
    assert!(claimed.claims.is_empty());
    assert_eq!(store.rounds.load(Ordering::SeqCst), LOST_RACE_ROUNDS + 1);
    // Nothing was taken, and the index of this service was not told that
    // the queue is empty: its next claim finds the task.
    store.left.store(0, Ordering::SeqCst);
    let claimed = claims
        .claim(&ctx, claim_from(&[DEFAULT_QUEUE], 1))
        .await
        .expect("claimed");
    let taken: Vec<Uuid> = claimed.claims.iter().map(|claim| claim.task.id).collect();
    assert_eq!(taken, vec![task_id]);
}

#[tokio::test]
async fn a_waiting_claim_parks_when_the_database_keeps_giving_its_rounds_up() {
    let engine = engine().await;
    let ctx = tenant_user();
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let (claims, store) = claims_given_up(&engine, u32::MAX);

    let mut request = claim_from(&[DEFAULT_QUEUE], 1);
    request.wait = Duration::from_secs(1);
    let claimed = claims.claim(&ctx, request).await.expect("an empty answer");
    assert!(claimed.claims.is_empty());
    // Nine rounds, then the claim parks until it is woken or its time is
    // over, and may try nine more. A claim that went on at once would run
    // about a hundred rounds in this second.
    let rounds = store.rounds.load(Ordering::SeqCst);
    assert!(rounds <= 3 * (LOST_RACE_ROUNDS + 1), "{rounds} rounds");
}

#[tokio::test]
async fn full_tenants_at_the_head_of_a_fifo_queue_do_not_use_up_the_rows_of_a_claim() {
    let engine = engine_with_small_reads().await;
    seed_fifo_limits(&engine);
    let tenants: Vec<SecurityContext> = (0..4).map(|_| tenant_user()).collect();
    let tenant_ids: Vec<Uuid> = tenants
        .iter()
        .map(SecurityContext::subject_tenant_id)
        .collect();
    engine.pdp.also_allow(&tenant_ids);
    // Three tenants with five tasks each, one behind the other, then one
    // task of a fourth.
    let mut first_of = Vec::new();
    for (index, tenant) in tenants.iter().enumerate() {
        let tasks = if index < 3 { 5 } else { 1 };
        for n in 0..tasks {
            let id = create(&engine, tenant, &format!("t{index}-{n}"), FIFO_PER_TENANT).await;
            if n == 0 {
                first_of.push(id);
            }
        }
    }
    let worker = tenant_user();
    // Each claim takes the oldest task it can: one per tenant, since a
    // tenant runs one task at a time. The fourth claim finds three full
    // tenants with four queued tasks each before the task it can take,
    // and may read eight rows that count.
    for (index, first) in first_of.iter().enumerate() {
        assert_eq!(
            ids(&engine, &worker, claim_from(&[FIFO_PER_TENANT], 1)).await,
            vec![*first],
            "the claim number {}",
            index + 1
        );
    }
}

/// An engine whose index answers stay good for the whole test.
async fn engine_that_looks_once() -> Engine {
    engine_with(TaskEngineConfig {
        claim_poll_interval_ms: 600_000,
        ..TaskEngineConfig::default()
    })
    .await
}

#[tokio::test]
async fn an_empty_queue_is_read_once_for_all_scopes_and_a_queue_with_work_once_per_scope() {
    let engine = engine_that_looks_once().await;
    let tenants = [tenant_user(), tenant_user(), tenant_user()];
    let probes = || engine.claims.load().probes;
    let asks = |tenant: usize| ids(&engine, &tenants[tenant], claim_from(&[DEFAULT_QUEUE], 1));

    // Nothing is queued: the first claim reads the queue as a whole, and
    // the claims of the other tenants read nothing.
    for tenant in 0..tenants.len() {
        assert!(asks(tenant).await.is_empty());
    }
    assert_eq!(probes(), 1);

    // One tenant gets a task. The queue has work now, and each tenant
    // that asks is read for itself: who else could tell whose work it is.
    let task_id = create(&engine, &tenants[0], "a", DEFAULT_QUEUE).await;
    assert!(asks(1).await.is_empty());
    assert_eq!(probes(), 3, "the queue, and the second tenant");
    assert!(asks(2).await.is_empty());
    assert_eq!(probes(), 4, "the third tenant; the queue is known");
    assert!(asks(1).await.is_empty());
    assert_eq!(probes(), 4, "its answer is known");
    assert_eq!(asks(0).await, vec![task_id]);
    assert_eq!(probes(), 5, "the first tenant");
    assert_eq!(engine.claims.load().rounds, 1);
}

#[tokio::test]
async fn what_a_worker_of_all_tenants_found_is_not_the_answer_for_the_whole_queue() {
    let engine = engine_that_looks_once().await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let request = claim_from(&[DEFAULT_QUEUE], 1);
    let queue = engine.claims.check(&ctx, &request).await.expect("a queue")[0].uuid;
    let generation = engine.signals.queue(queue).generation();
    // The round of a worker that sees every tenant took nothing, or stood
    // at a limit: that is the answer for its scope. What a round finds
    // depends on the worker too, so it says nothing about the queue.
    for found in [Readiness::Empty, Readiness::Blocked] {
        engine
            .claims
            .ready
            .note(queue, &AccessScope::allow_all(), found, generation);
        assert_eq!(engine.claims.ready.queue_has_work(queue, generation), None);
    }
    // The tenant still gets its own look, and its task.
    assert_eq!(ids(&engine, &ctx, request).await, vec![task_id]);
    assert_eq!(
        engine.claims.ready.queue_has_work(queue, generation),
        Some(true)
    );
}

#[tokio::test]
async fn parked_claims_do_not_all_look_again_at_the_same_moment() {
    let engine = engine().await;
    let poll = Duration::from_millis(1_000);
    let spreads: Vec<Duration> = (0..64).map(|_| engine.claims.spread(poll)).collect();
    assert!(spreads.iter().all(|spread| *spread <= poll / 5));
    let different: HashSet<Duration> = spreads.iter().copied().collect();
    assert!(different.len() > 32, "{} different", different.len());
    // An answer and the longest spread fit into the poll interval: a task
    // made ready on another node reaches a waiting worker inside it.
    let longest = spreads.iter().max().copied().unwrap_or_default();
    assert_eq!(engine.config.claim_poll_interval_ms, 1_000);
    assert!(engine.claims.ready.fresh_for() + longest <= poll);
    assert!(engine.claims.ready.fresh_for() >= poll * 3 / 4);
}

#[tokio::test]
async fn a_parked_claim_looks_again_when_its_answer_runs_out_and_not_a_whole_interval_later() {
    // An answer is good for 1.6 s of the 2 s interval.
    let engine = Arc::new(
        engine_with(TaskEngineConfig {
            claim_poll_interval_ms: 2_000,
            ..TaskEngineConfig::default()
        })
        .await,
    );
    let (first, second) = (tenant_user(), tenant_user());
    let parks = |ctx: &SecurityContext| {
        let (engine, ctx) = (Arc::clone(&engine), ctx.clone());
        tokio::spawn(async move {
            let mut request = claim_from(&[DEFAULT_QUEUE], 1);
            request.wait = Duration::from_secs(20);
            ids(&engine, &ctx, request).await
        })
    };
    // A claim of one tenant reads the queue and parks. One second later a
    // claim of another tenant is answered from that read, and parks too.
    let of_first = parks(&first);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let of_second = parks(&second);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(engine.claims.load().parked, 2);
    assert_eq!(engine.claims.load().probes, 1);

    // Another node gives the second tenant a task; no signal comes here.
    let asked = Instant::now();
    let task_id = create(&engine.other_node(), &second, "a", DEFAULT_QUEUE).await;
    let claimed = tokio::time::timeout(Duration::from_secs(10), of_second)
        .await
        .expect("woken in time")
        .expect("joined");
    assert_eq!(claimed, vec![task_id]);
    // The claim woke when the answer it was given ran out (0.4 to 0.8 s
    // from here), not a whole interval after it parked (1.8 s and more).
    let took = asked.elapsed();
    assert!(took < Duration::from_millis(1_400), "{took:?}");
    of_first.abort();
}

#[tokio::test]
async fn a_worker_that_sees_every_tenant_reads_a_queue_once_and_not_twice() {
    let engine = engine_that_looks_once().await;
    let ctx = tenant_user();
    let request = claim_from(&[DEFAULT_QUEUE], 1);
    let queues = engine.claims.check(&ctx, &request).await.expect("a queue");
    let signals = vec![engine.signals.queue(queues[0].uuid)];
    let everyone = AccessScope::allow_all();
    let look = || async {
        let generations = vec![signals[0].generation()];
        engine
            .claims
            .look(&everyone, &queues, &signals, &generations)
            .await
            .expect("looked")
            .0
    };

    assert_eq!(look().await, vec![Readiness::Empty]);
    assert_eq!(engine.claims.load().probes, 1);
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    // The read of the whole queue is the read of its scope.
    assert_eq!(look().await, vec![Readiness::Ready]);
    assert_eq!(engine.claims.load().probes, 2);
    assert_eq!(look().await, vec![Readiness::Ready]);
    assert_eq!(engine.claims.load().probes, 2);
}

#[test]
fn a_round_that_did_not_end_keeps_the_kind_of_its_error() {
    // A database that could not be reached is not a failure of the engine:
    // the worker is told to come again.
    let unreachable = round_failure(DomainError::DatabaseUnavailable);
    assert!(
        matches!(unreachable, StoreError::Unreachable),
        "{unreachable:?}"
    );
    let answered = DomainError::from(unreachable);
    assert_eq!(answered, DomainError::DatabaseUnavailable);
    assert_eq!(
        task_engine_sdk::TaskEngineError::from(answered).status_code(),
        503
    );
    // The claim opens a new session itself.
    assert!(matches!(
        round_failure(DomainError::SessionExpired),
        StoreError::SessionExpired
    ));
    // A service that is not ready yet is no failure either.
    for what in ["event publishing", "something else"] {
        let waiting = round_failure(DomainError::Unavailable(what.to_owned()));
        assert!(matches!(waiting, StoreError::Unavailable(_)), "{waiting:?}");
        let answered = DomainError::from(waiting);
        assert!(matches!(answered, DomainError::Unavailable(_)));
        assert_eq!(
            task_engine_sdk::TaskEngineError::from(answered).status_code(),
            503
        );
    }
    assert_eq!(
        DomainError::from(round_failure(DomainError::Unavailable(
            "event publishing".to_owned()
        ))),
        DomainError::Unavailable("event publishing".to_owned())
    );
    // Anything else is a failure.
    let failed = round_failure(DomainError::Internal("a broken statement".to_owned()));
    assert!(matches!(failed, StoreError::Failed(_)), "{failed:?}");
    assert!(matches!(
        DomainError::from(failed),
        DomainError::Internal(_)
    ));
}
