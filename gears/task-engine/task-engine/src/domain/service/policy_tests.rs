//! Policies that limit **many tasks**: a search and a claim under a policy
//! for the creator, the owner, one task type, one queue, or the holder
//! (DESIGN §3.3 Authorization Model, *Many tasks*).

use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    CancelMode, CancelRequest, Claim, ClaimRequest, NewTask, PageRequest, SearchOrder, SearchQuery,
    Task, TaskEventType, TaskResult, TaskResultCode, TaskState,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::catalog::Catalog;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, task_type_document};
use crate::test_support::queues::{FIFO, seed};

/// A second task type.
const IMPORT_TYPE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.import.v1~";

/// A test engine with two task types and two queues.
async fn two_types() -> Engine {
    let engine = engine().await;
    engine.registry.seed(
        IMPORT_TYPE,
        task_type_document(IMPORT_TYPE, &json!({"type": "object"}), &json!({})),
    );
    seed(&engine.registry);
    engine
}

async fn create(engine: &Engine, ctx: &SecurityContext, task: NewTask) -> Task {
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

fn export(key: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key)
}

fn import(key: &str) -> NewTask {
    NewTask::new(IMPORT_TYPE, json!({})).idempotency_key(key)
}

fn claim_of(queue: &str) -> ClaimRequest {
    ClaimRequest {
        queues: vec![queue.to_owned()],
        max_tasks: 10,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    }
}

async fn claim(engine: &Engine, ctx: &SecurityContext, queue: &str) -> Vec<Claim> {
    engine
        .claims
        .claim(ctx, claim_of(queue))
        .await
        .expect("claimed")
        .claims
}

/// The tasks a search finds, and what a count says.
async fn found(engine: &Engine, ctx: &SecurityContext, order: SearchOrder) -> Vec<Uuid> {
    let query = || SearchQuery {
        order,
        ..SearchQuery::default()
    };
    let page = engine.tasks.search(ctx, query()).await.expect("a search");
    assert!(page.next_cursor.is_none(), "one page");
    let ids: Vec<Uuid> = page.items.iter().map(|task| task.id).collect();
    // A count has no order. A search by the end of a task finds ended
    // tasks only, so its count is asked with the filter that names them.
    let ended = "state in ('completed', 'failed', 'cancelled', 'dead_lettered')";
    let counting = SearchQuery {
        filter: (order == SearchOrder::FinishedDesc).then(|| ended.to_owned()),
        ..SearchQuery::default()
    };
    let counted = engine.tasks.count(ctx, counting).await.expect("a count");
    assert_eq!(
        counted.count,
        ids.len() as u64,
        "the count is the count of what the search finds"
    );
    ids
}

async fn listed(engine: &Engine, ctx: &SecurityContext) -> Vec<Uuid> {
    let mut ids = found(engine, ctx, SearchOrder::CreatedDesc).await;
    ids.sort();
    ids
}

fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort();
    ids
}

async fn event_types(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Vec<TaskEventType> {
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    engine
        .tasks
        .events(ctx, task_id, page)
        .await
        .expect("events")
        .items
        .into_iter()
        .map(|event| event.event_type)
        .collect()
}

#[tokio::test]
async fn a_policy_for_owners_shows_a_search_the_tasks_of_the_caller_and_no_other() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let colleague = ctx_of(Uuid::new_v4(), tenant);

    // Two tasks of the creator, one of them ended, and one of a colleague
    // in the same tenant.
    let live = create(&engine, &creator, export("live")).await;
    let ended = create(&engine, &creator, export("ended")).await;
    engine
        .tasks
        .cancel(
            &creator,
            ended.id,
            CancelRequest {
                mode: CancelMode::Requested,
                reason: None,
            },
        )
        .await
        .expect("cancelled");
    let theirs = create(&engine, &colleague, export("theirs")).await;
    assert_eq!(
        listed(&engine, &creator).await,
        sorted(vec![live.id, ended.id, theirs.id]),
        "without the policy both read the whole tenant"
    );

    // "The tasks the caller created."
    engine.pdp.limit_to_caller("created_by");
    assert_eq!(
        listed(&engine, &creator).await,
        sorted(vec![live.id, ended.id]),
        "unfinished and ended tasks alike"
    );
    assert_eq!(listed(&engine, &colleague).await, vec![theirs.id]);
    // The other sort order reads the ended tasks only.
    assert_eq!(
        found(&engine, &creator, SearchOrder::FinishedDesc).await,
        vec![ended.id]
    );
    assert!(
        found(&engine, &colleague, SearchOrder::FinishedDesc)
            .await
            .is_empty()
    );
    // A caller's own filter narrows what the policy gives, and never
    // widens it.
    let queued = SearchQuery {
        filter: Some("state eq 'queued'".to_owned()),
        ..SearchQuery::default()
    };
    let page = engine
        .tasks
        .search(&creator, queued)
        .await
        .expect("a search");
    assert_eq!(
        page.items.iter().map(|task| task.id).collect::<Vec<_>>(),
        vec![live.id]
    );
    // A subject of the tenant that created nothing finds nothing, and
    // gets no error.
    let newcomer = ctx_of(Uuid::new_v4(), tenant);
    assert!(listed(&engine, &newcomer).await.is_empty());
}

#[tokio::test]
async fn a_policy_for_the_owner_subject_shows_a_search_the_tasks_a_caller_owns() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let owner = ctx_of(Uuid::new_v4(), tenant);

    let mut for_owner = export("owned");
    for_owner.owner_id = Some(owner.subject_id());
    let with_owner = create(&engine, &creator, for_owner).await;
    let unowned = create(&engine, &creator, export("unowned")).await;

    engine.pdp.limit_to_caller("owner_id");
    assert_eq!(listed(&engine, &owner).await, vec![with_owner.id]);
    // The creator owns neither: a task without an owner subject is owned
    // by nobody.
    assert!(listed(&engine, &creator).await.is_empty());
    engine.pdp.unlimited();
    assert_eq!(
        listed(&engine, &creator).await,
        sorted(vec![with_owner.id, unowned.id])
    );
}

#[tokio::test]
async fn a_policy_for_one_type_or_one_queue_limits_a_search() {
    let engine = two_types().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let exported = create(&engine, &ctx, export("a")).await;
    let imported = create(&engine, &ctx, import("b")).await;
    let in_fifo = create(&engine, &ctx, export("c").queue(FIFO)).await;

    // A type and a queue, as the decision point names them: by their GTS
    // identifiers.
    engine.pdp.limit("type_id", IMPORT_TYPE);
    assert_eq!(listed(&engine, &ctx).await, vec![imported.id]);
    engine.pdp.unlimited();
    engine.pdp.limit("queue_id", FIFO);
    assert_eq!(listed(&engine, &ctx).await, vec![in_fifo.id]);
    engine.pdp.unlimited();
    // Both at once: all limits of one permit must hold.
    engine.pdp.limit("type_id", EXPORT_TYPE);
    engine.pdp.limit("queue_id", DEFAULT_QUEUE);
    assert_eq!(listed(&engine, &ctx).await, vec![exported.id]);
    engine.pdp.unlimited();

    // By the registry reference the rows keep.
    let reference = engine
        .catalog
        .task_type(&ctx, IMPORT_TYPE)
        .await
        .expect("the type")
        .uuid;
    engine.pdp.limit("type_id", reference.to_string());
    assert_eq!(listed(&engine, &ctx).await, vec![imported.id]);
    engine.pdp.unlimited();

    // A type the registry does not know, and a pattern: no task, and no
    // error. A policy is never obeyed in part.
    for unknown in [
        "gts.cf.core.tasks.task.v1~acme.app.jobs.unknown.v1~",
        "gts.cf.core.tasks.task.v1~acme.app.jobs.*",
    ] {
        engine.pdp.limit("type_id", unknown);
        assert!(listed(&engine, &ctx).await.is_empty(), "{unknown}");
        engine.pdp.unlimited();
    }
}

#[tokio::test]
async fn a_policy_for_the_holder_shows_a_worker_the_tasks_it_holds() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let worker = ctx_of(Uuid::new_v4(), tenant);
    let first = create(&engine, &creator, export("first")).await;
    create(&engine, &creator, export("second")).await;
    let mut request = claim_of(DEFAULT_QUEUE);
    request.max_tasks = 1;
    let held = engine
        .claims
        .claim(&worker, request)
        .await
        .expect("claimed")
        .claims;
    assert_eq!(held[0].task.id, first.id);

    engine.pdp.limit_to_caller("assignee_subject");
    assert_eq!(listed(&engine, &worker).await, vec![first.id]);
    assert!(listed(&engine, &creator).await.is_empty());
    // A queued task has no holder: a claim under such a limit takes
    // nothing, and is no error.
    assert!(claim(&engine, &worker, DEFAULT_QUEUE).await.is_empty());
}

#[tokio::test]
async fn a_policy_for_one_type_gives_a_worker_only_tasks_of_that_type() {
    let engine = two_types().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let worker = ctx_of(Uuid::new_v4(), tenant);
    // The task the policy covers stands behind one it does not cover.
    let exported = create(&engine, &creator, export("a")).await;
    let imported = create(&engine, &creator, import("b")).await;
    let later = create(&engine, &creator, export("c")).await;

    engine.pdp.limit("type_id", IMPORT_TYPE);
    let before = engine.pdp.seen().len();
    let mut claims = claim(&engine, &worker, DEFAULT_QUEUE).await;
    assert_eq!(
        claims.iter().map(|claim| claim.task.id).collect::<Vec<_>>(),
        vec![imported.id],
        "the worker asked for ten"
    );
    // The claim was asked about the queue, and offered the type.
    let seen = engine.pdp.seen();
    assert_eq!(seen[before].action, "claim");
    assert!(seen[before].supported.iter().any(|name| name == "type_id"));
    assert!(
        seen[before]
            .properties
            .contains(&format!("queue_id={DEFAULT_QUEUE}"))
    );
    // Nothing more is there for this worker.
    assert!(claim(&engine, &worker, DEFAULT_QUEUE).await.is_empty());

    // The task is claimed in full: its history has the claim, and the
    // worker goes on with it under the same policy.
    let taken = claims.remove(0);
    engine
        .work
        .start(&worker, &taken.lease)
        .await
        .expect("started");
    let done = TaskResult {
        code: TaskResultCode::Success,
        output: Some(json!({})),
        error: None,
        warnings: Vec::new(),
    };
    engine
        .work
        .complete(&worker, &taken.lease, done)
        .await
        .expect("completed");
    engine.pdp.unlimited();
    assert!(
        event_types(&engine, &creator, imported.id)
            .await
            .contains(&TaskEventType::TaskClaimed)
    );
    // The other tasks were not touched, and a worker without the limit
    // takes them in their order.
    for untouched in [exported.id, later.id] {
        let task = engine.tasks.get(&creator, untouched).await.expect("read");
        assert_eq!(task.state, TaskState::Queued);
        assert_eq!(task.attempt, 0);
    }
    let rest = claim(&engine, &worker, DEFAULT_QUEUE).await;
    assert_eq!(
        rest.iter().map(|claim| claim.task.id).collect::<Vec<_>>(),
        vec![exported.id, later.id]
    );
}

#[tokio::test]
async fn a_policy_for_one_creator_gives_a_worker_only_the_tasks_of_that_creator() {
    let engine = two_types().await;
    let tenant = Uuid::new_v4();
    let (first, second) = (
        ctx_of(Uuid::new_v4(), tenant),
        ctx_of(Uuid::new_v4(), tenant),
    );
    let worker = ctx_of(Uuid::new_v4(), tenant);
    // In a `fifo` queue and in a `round_robin` one: every way a claim
    // reads a queue is under the policy.
    for queue in [FIFO, DEFAULT_QUEUE] {
        let of_first = create(&engine, &first, export(&format!("1-{queue}")).queue(queue)).await;
        let of_second = create(&engine, &second, export(&format!("2-{queue}")).queue(queue)).await;

        engine
            .pdp
            .limit("created_by", second.subject_id().to_string());
        let claims = claim(&engine, &worker, queue).await;
        assert_eq!(
            claims.iter().map(|claim| claim.task.id).collect::<Vec<_>>(),
            vec![of_second.id],
            "{queue}"
        );
        // The creator goes to the worker with the task, as always.
        assert_eq!(claims[0].task.created_by, second.subject_id());
        engine.pdp.unlimited();
        let left = engine.tasks.get(&first, of_first.id).await.expect("read");
        assert_eq!(left.state, TaskState::Queued, "{queue}");
    }
}

#[tokio::test]
async fn a_yes_without_any_limit_for_many_tasks_fails_the_call() {
    // A decision point that answers a search or a claim with an
    // unlimited "yes", where the engine asked for limits: the engine
    // cannot use it, and shows and hands out nothing.
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    create(&engine, &ctx, export("a")).await;
    engine.pdp.set_mode(crate::test_support::pdp::Mode::Plain);
    let searched = engine.tasks.search(&ctx, SearchQuery::default()).await;
    assert!(
        matches!(searched, Err(DomainError::Internal(_))),
        "{searched:?}"
    );
    let claimed = engine.claims.claim(&ctx, claim_of(DEFAULT_QUEUE)).await;
    assert!(
        matches!(claimed, Err(DomainError::Internal(_))),
        "{claimed:?}"
    );
}

#[tokio::test]
async fn a_claim_reads_its_queues_as_one_when_the_answers_differ_only_by_the_queue() {
    // A decision point that limits each answer to the queue it was asked
    // about. The queues of the claim then have answers that are equal but
    // for that limit, and one claim takes from both; with a scope of its
    // own for each queue, the claim would end at the first queue that has
    // work.
    let engine = two_types().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let worker = ctx_of(Uuid::new_v4(), tenant);
    let in_fifo = create(&engine, &creator, export("a").queue(FIFO)).await;
    let in_default = create(&engine, &creator, export("b")).await;
    engine.pdp.name_the_queue();

    let request = ClaimRequest {
        queues: vec![FIFO.to_owned(), DEFAULT_QUEUE.to_owned()],
        ..claim_of(FIFO)
    };
    let claims = engine
        .claims
        .claim(&worker, request)
        .await
        .expect("claimed")
        .claims;
    assert_eq!(
        sorted(claims.iter().map(|claim| claim.task.id).collect()),
        sorted(vec![in_fifo.id, in_default.id])
    );
    // And each task is of the queue it was asked for.
    for claim in &claims {
        let queue = if claim.task.id == in_fifo.id {
            FIFO
        } else {
            DEFAULT_QUEUE
        };
        assert_eq!(claim.task.queue, queue);
    }
}

#[tokio::test]
async fn a_claim_under_a_policy_that_covers_no_task_does_not_look_for_its_tasks() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    create(&engine, &ctx_of(Uuid::new_v4(), tenant), export("a")).await;
    let worker = ctx_of(Uuid::new_v4(), tenant);
    // No task has a creator of this name: the answer covers nothing.
    engine.pdp.limit("created_by", "nobody");
    let before = engine.claims.load();
    assert!(claim(&engine, &worker, DEFAULT_QUEUE).await.is_empty());
    let after = engine.claims.load();
    // One look at the queue as a whole, which the claims of every scope
    // share; none for this scope, and no round.
    assert_eq!(
        (after.probes - before.probes, after.rounds - before.rounds),
        (1, 0)
    );
}

#[tokio::test]
async fn a_policy_for_one_task_reads_and_writes_its_history() {
    // The history has no column for the task a policy names: `te_events`
    // is scoped by the tenant alone. A limit on the task is decided on
    // the task, or by the row that chooses it, and never reaches the
    // history; a scope with such a limit would find and write no event.
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let one = create(&engine, &ctx, export("one")).await;
    let other = create(&engine, &ctx, export("other")).await;
    engine.pdp.limit("id", one.id.to_string());

    assert_eq!(listed(&engine, &ctx).await, vec![one.id]);
    assert_eq!(
        event_types(&engine, &ctx, one.id).await,
        vec![TaskEventType::TaskCreated]
    );
    // A claim writes the history of the task it takes.
    let claims = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(
        claims.iter().map(|claim| claim.task.id).collect::<Vec<_>>(),
        vec![one.id]
    );
    assert!(
        event_types(&engine, &ctx, one.id)
            .await
            .contains(&TaskEventType::TaskClaimed)
    );
    // A control writes it too.
    let request = CancelRequest {
        mode: CancelMode::Requested,
        reason: None,
    };
    engine
        .tasks
        .cancel(&ctx, one.id, request)
        .await
        .expect("asked to cancel");
    assert!(
        event_types(&engine, &ctx, one.id)
            .await
            .contains(&TaskEventType::TaskCancelRequested)
    );
    // The other task is not the caller's to read.
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    let hidden = engine.tasks.events(&ctx, other.id, page).await;
    assert!(
        matches!(hidden, Err(DomainError::TaskNotFound(_))),
        "{hidden:?}"
    );
}

#[tokio::test]
async fn the_right_to_expedite_must_hold_in_the_tenant_of_the_new_task() {
    // The decision point allows `expedite`, in another tenant only. No
    // row is written under that answer, so the engine must decide it: a
    // "yes" is not enough.
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    engine.pdp.elsewhere_only_for("expedite");

    let mut urgent = export("urgent");
    urgent.urgency = task_engine_sdk::Urgency::Critical;
    let refused = engine.tasks.create(&ctx, urgent.clone()).await;
    assert!(matches!(refused, Err(DomainError::Denied)), "{refused:?}");
    assert!(
        listed(&engine, &ctx).await.is_empty(),
        "nothing was written"
    );

    // A task that is not critical needs no such right.
    let plain = create(&engine, &ctx, export("plain")).await;
    assert_eq!(listed(&engine, &ctx).await, vec![plain.id]);

    // With the right in its own tenant, the critical task is created.
    let engine = engine_again().await;
    let created = create(&engine, &ctx, urgent).await;
    assert_eq!(created.urgency, task_engine_sdk::Urgency::Critical);
}

/// A new engine, with a decision point that has no special answers.
async fn engine_again() -> Engine {
    engine().await
}
