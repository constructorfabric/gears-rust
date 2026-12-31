use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    Claim, ClaimRequest, DetailLevel, NewTask, PageRequest, SearchOrder, SearchQuery, Task,
    TaskEngineError, TaskResult, TaskResultCode, TaskState,
};
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::TaskEngineConfig;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};

async fn create(engine: &Engine, ctx: &SecurityContext, key: &str, priority: i32) -> Task {
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key);
    task.priority = Some(priority);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

async fn claim(engine: &Engine, ctx: &SecurityContext) -> Claim {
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
    assert_eq!(claims.len(), 1, "one task is ready");
    let claim = claims.remove(0);
    engine.work.start(ctx, &claim.lease).await.expect("started");
    claim
}

async fn finish(engine: &Engine, ctx: &SecurityContext) -> Uuid {
    let claim = claim(engine, ctx).await;
    let done = TaskResult {
        code: TaskResultCode::Success,
        output: Some(json!({"pages": 3})),
        error: None,
        warnings: Vec::new(),
    };
    engine
        .work
        .complete(ctx, &claim.lease, done)
        .await
        .expect("completed");
    claim.lease.task_id
}

fn query(filter: &str) -> SearchQuery {
    SearchQuery {
        filter: (!filter.is_empty()).then(|| filter.to_owned()),
        ..SearchQuery::default()
    }
}

async fn ids(engine: &Engine, ctx: &SecurityContext, query: SearchQuery) -> Vec<Uuid> {
    let page = engine.tasks.search(ctx, query).await.expect("a page");
    page.items.iter().map(|task| task.id).collect()
}

fn status(error: DomainError) -> u16 {
    TaskEngineError::from(error).status_code()
}

/// Five tasks of one tenant, oldest first: two completed (priority 1 and
/// 2), one running (3), two queued (4 and 5).
async fn five(engine: &Engine, ctx: &SecurityContext) -> Vec<Uuid> {
    let mut created = Vec::new();
    for (key, priority) in [("a", 1), ("b", 2), ("c", 3), ("d", 4), ("e", 5)] {
        created.push(create(engine, ctx, key, priority).await.id);
    }
    assert_eq!(finish(engine, ctx).await, created[0]);
    assert_eq!(finish(engine, ctx).await, created[1]);
    assert_eq!(claim(engine, ctx).await.lease.task_id, created[2]);
    created
}

#[tokio::test]
async fn a_search_finds_the_callers_tasks_newest_first() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let other = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let created = five(&engine, &ctx).await;
    let foreign = create(&engine, &other, "x", 1).await.id;
    let newest_first: Vec<Uuid> = created.iter().rev().copied().collect();

    assert_eq!(ids(&engine, &ctx, query("")).await, newest_first);
    assert_eq!(ids(&engine, &other, query("")).await, vec![foreign]);

    let found = |filter: &'static str| ids(&engine, &ctx, query(filter));
    assert_eq!(
        found("state eq 'queued'").await,
        vec![created[4], created[3]]
    );
    assert_eq!(
        found("state eq 'completed'").await,
        vec![created[1], created[0]]
    );
    assert_eq!(
        found("state in ('running', 'completed')").await,
        vec![created[2], created[1], created[0]]
    );
    assert_eq!(found("not (state eq 'queued')").await.len(), 3);
    assert_eq!(found("priority ge 2 and priority lt 5").await.len(), 3);
    assert_eq!(found("state eq 'queued' or priority eq 1").await.len(), 3);
    // Tasks a worker holds, and tasks that were never taken.
    assert_eq!(found("assignee eq 'worker-1'").await.len(), 3);
    assert_eq!(
        found("assignee eq null").await,
        vec![created[4], created[3]]
    );
    assert_eq!(found("assignee eq 'worker-9'").await, Vec::<Uuid>::new());
    // Queues and types are named as the registry names them.
    let by_type = format!("type eq '{EXPORT_TYPE}' and queue eq '{DEFAULT_QUEUE}'");
    assert_eq!(ids(&engine, &ctx, query(&by_type)).await.len(), 5);
    assert_eq!(
        found("type eq 'gts.cf.core.tasks.task.v1~acme.app.jobs.nope.v1~'").await,
        Vec::<Uuid>::new()
    );
    assert_eq!(found("created_at ge 2020-01-01T00:00:00Z").await.len(), 5);
    assert_eq!(
        found("created_at lt 2020-01-01T00:00:00Z").await,
        Vec::<Uuid>::new()
    );

    let error = engine
        .tasks
        .search(&ctx, query("tags eq 'x'"))
        .await
        .expect_err("not a field");
    assert_eq!(status(error), 400);
}

#[tokio::test]
async fn pages_follow_each_other_without_gaps() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let created = five(&engine, &ctx).await;

    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = engine
            .tasks
            .search(
                &ctx,
                SearchQuery {
                    page: PageRequest {
                        cursor: cursor.take(),
                        limit: Some(2),
                    },
                    ..SearchQuery::default()
                },
            )
            .await
            .expect("a page");
        pages += 1;
        seen.extend(page.items.iter().map(|task| task.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, created.iter().rev().copied().collect::<Vec<_>>());

    // The order of finish times knows ended tasks only.
    let finished = |cursor: Option<String>| SearchQuery {
        order: SearchOrder::FinishedDesc,
        page: PageRequest {
            cursor,
            limit: Some(1),
        },
        ..SearchQuery::default()
    };
    let first = engine
        .tasks
        .search(&ctx, finished(None))
        .await
        .expect("a page");
    assert_eq!(first.items[0].id, created[1], "the task that ended last");
    let next = first.next_cursor.expect("one more");
    let second = engine
        .tasks
        .search(&ctx, finished(Some(next.clone())))
        .await
        .expect("a page");
    assert_eq!(second.items[0].id, created[0]);
    assert!(second.next_cursor.is_none());

    // A cursor keeps the order of its search: the page after is read in
    // the order of the first page, whatever the request names. Over REST
    // a request cannot name an order next to a cursor at all.
    let other_order = SearchQuery {
        order: SearchOrder::CreatedDesc,
        page: PageRequest {
            cursor: Some(next),
            limit: Some(1),
        },
        ..SearchQuery::default()
    };
    let same = engine
        .tasks
        .search(&ctx, other_order)
        .await
        .expect("the page after");
    assert_eq!(same.items[0].id, created[0], "by the time it ended");
    assert!(same.next_cursor.is_none());

    // No cursor, and a page of no task.
    for page in [
        PageRequest {
            cursor: Some("not-a-cursor".to_owned()),
            limit: None,
        },
        PageRequest {
            cursor: None,
            limit: Some(0),
        },
    ] {
        let query = SearchQuery {
            page,
            ..SearchQuery::default()
        };
        let error = engine.tasks.search(&ctx, query).await.expect_err("refused");
        assert_eq!(status(error), 400);
    }
}

#[tokio::test]
async fn a_page_says_its_size_and_a_cursor_keeps_its_filter() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let created = five(&engine, &ctx).await;
    let asked = |filter: Option<&str>, cursor: Option<String>, limit: Option<u32>| SearchQuery {
        filter: filter.map(str::to_owned),
        page: PageRequest { cursor, limit },
        ..SearchQuery::default()
    };

    // The size the engine read with: the default, or what was asked.
    let all = engine
        .tasks
        .search(&ctx, asked(None, None, None))
        .await
        .expect("a page");
    assert_eq!((all.items.len(), all.limit), (created.len(), 50));
    let unfinished = "state ne 'completed' and state ne 'cancelled'";
    let first = engine
        .tasks
        .search(&ctx, asked(Some(unfinished), None, Some(2)))
        .await
        .expect("a page");
    assert_eq!((first.items.len(), first.limit), (2, 2));
    let next = first.next_cursor.expect("one more");

    // The same filter reads on; the same text with other spaces is the
    // same filter.
    let spaced = "state ne 'completed'  and  state ne 'cancelled'";
    for filter in [unfinished, spaced] {
        let second = engine
            .tasks
            .search(&ctx, asked(Some(filter), Some(next.clone()), Some(2)))
            .await
            .expect("the page after");
        assert_eq!(second.items.len(), 1, "{filter}");
        assert!(second.next_cursor.is_none(), "{filter}");
    }
    // A count has no order and no page: a query that names them counts
    // the same tasks. Over REST a count cannot name them at all, and the
    // two clients must agree.
    let plain = engine
        .tasks
        .count(&ctx, asked(Some(unfinished), None, None))
        .await
        .expect("a count");
    let with_a_page = SearchQuery {
        order: SearchOrder::FinishedDesc,
        ..asked(Some(unfinished), Some(next.clone()), Some(0))
    };
    let counted = engine
        .tasks
        .count(&ctx, with_a_page)
        .await
        .expect("a count");
    assert_eq!((plain.count, counted.count), (3, 3));
    let everything = SearchQuery {
        order: SearchOrder::FinishedDesc,
        ..SearchQuery::default()
    };
    let all_counted = engine.tasks.count(&ctx, everything).await.expect("a count");
    assert_eq!(all_counted.count, 5, "ended and unfinished tasks");

    // No page of nothing in the two other lists either.
    let nothing = || PageRequest {
        cursor: None,
        limit: Some(0),
    };
    let error = engine
        .tasks
        .events(&ctx, created[0], nothing())
        .await
        .expect_err("refused");
    assert_eq!(status(error), 400);
    let error = engine
        .tasks
        .entries(&ctx, created[0], nothing())
        .await
        .expect_err("refused");
    assert_eq!(status(error), 400);

    // Another filter, or none, is another search.
    for filter in [Some("state eq 'queued'"), None] {
        let error = engine
            .tasks
            .search(&ctx, asked(filter, Some(next.clone()), Some(2)))
            .await
            .expect_err("another search");
        assert_eq!(status(error), 400, "{filter:?}");
    }
}

#[tokio::test]
async fn ended_tasks_are_read_inside_the_window_only() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    five(&engine, &ctx).await;
    let now = OffsetDateTime::now_utc();
    let day = time::Duration::days(1);

    // A range in the past holds nothing; it limits unfinished tasks too.
    let past = SearchQuery {
        from: Some(now - 30 * day),
        to: Some(now - day),
        ..SearchQuery::default()
    };
    assert_eq!(ids(&engine, &ctx, past).await, Vec::<Uuid>::new());
    // A range that starts in the future holds nothing either, but
    // unfinished tasks are found when only the default window applies.
    assert_eq!(ids(&engine, &ctx, query("")).await.len(), 5);

    let wide = SearchQuery {
        from: Some(now - 91 * day),
        ..SearchQuery::default()
    };
    let error = engine
        .tasks
        .search(&ctx, wide.clone())
        .await
        .expect_err("too wide");
    assert_eq!(status(error), 400);
    let error = engine.tasks.count(&ctx, wide).await.expect_err("too wide");
    assert_eq!(status(error), 400);
}

#[tokio::test]
async fn a_count_is_exact_up_to_its_cap() {
    let config = TaskEngineConfig {
        search_max_count: 4,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    five(&engine, &ctx).await;

    let count = |filter: &'static str| engine.tasks.count(&ctx, query(filter));
    let queued = count("state eq 'queued'").await.expect("a count");
    assert_eq!((queued.count, queued.capped), (2, false));
    let unfinished = count("not (state eq 'completed')").await.expect("a count");
    assert_eq!((unfinished.count, unfinished.capped), (3, false));
    let all = count("").await.expect("a count");
    assert_eq!((all.count, all.capped), (4, true));
    let none = count("priority gt 100").await.expect("a count");
    assert_eq!((none.count, none.capped), (0, false));
    let stranger = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    assert_eq!(
        engine
            .tasks
            .count(&stranger, query(""))
            .await
            .expect("a count")
            .count,
        0
    );
}

#[tokio::test]
async fn a_detail_level_decides_what_a_task_carries() {
    let config = TaskEngineConfig {
        search_max_top: 3,
        search_max_top_full: 2,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    five(&engine, &ctx).await;

    let at = |detail: DetailLevel| SearchQuery {
        filter: Some("state eq 'completed'".to_owned()),
        detail,
        page: PageRequest {
            cursor: None,
            limit: Some(100),
        },
        ..SearchQuery::default()
    };
    let short = engine
        .tasks
        .search(&ctx, at(DetailLevel::Short))
        .await
        .expect("a page");
    assert!(
        short
            .items
            .iter()
            .all(|task| task.input.is_none() && task.result.is_none())
    );
    assert!(
        short
            .items
            .iter()
            .all(|task| task.state == TaskState::Completed)
    );
    let long = engine
        .tasks
        .search(&ctx, at(DetailLevel::Long))
        .await
        .expect("a page");
    assert!(
        long.items
            .iter()
            .all(|task| task.input.is_none() && task.result.is_some())
    );
    let full = engine
        .tasks
        .search(&ctx, at(DetailLevel::Full))
        .await
        .expect("a page");
    assert!(
        full.items
            .iter()
            .all(|task| task.input.is_some() && task.result.is_some())
    );

    // A page is never larger than the limit of its detail level.
    let every = |detail: DetailLevel| SearchQuery {
        detail,
        page: PageRequest {
            cursor: None,
            limit: Some(100),
        },
        ..SearchQuery::default()
    };
    let short = engine
        .tasks
        .search(&ctx, every(DetailLevel::Short))
        .await
        .expect("a page");
    assert_eq!(short.items.len(), 3);
    assert!(short.next_cursor.is_some());
    let full = engine
        .tasks
        .search(&ctx, every(DetailLevel::Full))
        .await
        .expect("a page");
    assert_eq!(full.items.len(), 2);
}

#[tokio::test]
async fn a_search_window_without_a_limit_takes_any_range() {
    let config = TaskEngineConfig {
        search_max_window_days: 0,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    five(&engine, &ctx).await;
    let now = OffsetDateTime::now_utc();
    let wide = SearchQuery {
        from: Some(now - time::Duration::days(5_000)),
        ..SearchQuery::default()
    };
    assert_eq!(ids(&engine, &ctx, wide.clone()).await.len(), 5);
    assert_eq!(
        engine.tasks.count(&ctx, wide).await.expect("a count").count,
        5
    );
}

#[tokio::test]
async fn the_operator_widens_the_window_of_one_type() {
    let mut config = TaskEngineConfig::default();
    config.task_types = vec![crate::config::TaskTypeOverride {
        pattern: EXPORT_TYPE.to_owned(),
        search_max_window_days: Some(0),
        ..crate::config::TaskTypeOverride::default()
    }];
    let engine = engine_with(config).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    five(&engine, &ctx).await;
    let from = Some(OffsetDateTime::now_utc() - time::Duration::days(5_000));

    // A search of that type alone may look as far back as it likes.
    let of_type = SearchQuery {
        from,
        ..query(&format!("type eq '{EXPORT_TYPE}' and state eq 'completed'"))
    };
    assert_eq!(ids(&engine, &ctx, of_type).await.len(), 2);
    // A search that can find other types keeps the global limit.
    for filter in [String::new(), format!("type ne '{EXPORT_TYPE}'")] {
        let all = SearchQuery {
            from,
            ..query(&filter)
        };
        let error = engine.tasks.search(&ctx, all).await.expect_err("too wide");
        assert_eq!(status(error), 400);
    }
}
