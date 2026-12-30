use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::{DEFAULT_QUEUE, ENTRY_NOTE};
use task_engine_sdk::{
    Claim, ClaimRequest, NewEntry, NewTask, NotesUpdate, PageRequest, Progress, Reason, Task,
    TaskEngineError, TaskEventType, TaskResult, TaskResultCode, TaskState,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::TaskEngineConfig;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

async fn create(engine: &Engine, ctx: &SecurityContext, key: &str) -> Task {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

async fn run(engine: &Engine, ctx: &SecurityContext) -> Claim {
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

fn status(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

fn note(text: &str) -> NewEntry {
    NewEntry {
        entry_type: ENTRY_NOTE.to_owned(),
        data: json!({"text": text}),
    }
}

fn report(percent: u8, stage: &str) -> Progress {
    Progress {
        percent,
        stage: Some(stage.to_owned()),
        ..Progress::default()
    }
}

fn done() -> TaskResult {
    TaskResult {
        code: TaskResultCode::Success,
        output: None,
        error: None,
        warnings: Vec::new(),
    }
}

fn all() -> PageRequest {
    PageRequest {
        cursor: None,
        limit: None,
    }
}

#[tokio::test]
async fn a_worker_records_what_it_did_in_entries() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    let lease = run(&engine, &ctx).await.lease;

    let mut written = Vec::new();
    for text in ["page 1 rendered", "page 2 rendered", "uploaded"] {
        let entry = engine
            .work
            .add_entry(&ctx, &lease, note(text))
            .await
            .expect("added");
        assert_eq!(entry.task_id, task.id);
        assert_eq!(entry.entry_type, ENTRY_NOTE);
        assert_eq!(entry.attempt, 1);
        assert_eq!(entry.created_by, ctx.subject_id());
        written.push(entry.id);
    }

    // Read in pages, oldest first.
    let first = PageRequest {
        cursor: None,
        limit: Some(2),
    };
    let page = engine
        .tasks
        .entries(&ctx, task.id, first)
        .await
        .expect("a page");
    assert_eq!(
        page.items.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        written[..2]
    );
    let rest = PageRequest {
        cursor: page.next_cursor.clone(),
        limit: Some(2),
    };
    assert!(page.next_cursor.is_some());
    let page = engine
        .tasks
        .entries(&ctx, task.id, rest)
        .await
        .expect("a page");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].data, json!({"text": "uploaded"}));
    assert!(page.next_cursor.is_none());

    let one = engine
        .tasks
        .entry(&ctx, task.id, written[0])
        .await
        .expect("one entry");
    assert_eq!(one.data, json!({"text": "page 1 rendered"}));
    let error = engine
        .tasks
        .entry(&ctx, task.id, Uuid::new_v4())
        .await
        .expect_err("no such entry");
    assert_eq!(status(error).0, 404);
    // Another tenant sees neither the task nor its entries.
    let error = engine
        .tasks
        .entries(&tenant_user(), task.id, all())
        .await
        .expect_err("not theirs");
    assert_eq!(status(error).0, 404);

    // The entries stay after the task ended, and no more can be added.
    engine
        .work
        .complete(&ctx, &lease, done())
        .await
        .expect("completed");
    assert_eq!(
        engine
            .tasks
            .entries(&ctx, task.id, all())
            .await
            .expect("a page")
            .items
            .len(),
        3
    );
    let error = engine
        .work
        .add_entry(&ctx, &lease, note("too late"))
        .await
        .expect_err("the lease ended");
    assert_eq!(status(error).1, Some(Reason::LeaseLost));
}

#[tokio::test]
async fn an_entry_that_does_not_fit_its_type_is_refused() {
    let config = TaskEngineConfig {
        max_payload_size_bytes: 1_024,
        max_request_body_bytes: 4_096,
        compression_threshold_bytes: 256,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    let lease = run(&engine, &ctx).await.lease;

    let unknown = NewEntry {
        entry_type: "gts.cf.core.tasks.entry.v1~acme.app.entries.nope.v1~".to_owned(),
        data: json!({}),
    };
    let wrong = NewEntry {
        entry_type: ENTRY_NOTE.to_owned(),
        data: json!({"text": 7}),
    };
    let large = note(&"x".repeat(2_000));
    for (entry, expected) in [(unknown, 400), (wrong, 400), (large, 413)] {
        let error = engine
            .work
            .add_entry(&ctx, &lease, entry)
            .await
            .expect_err("refused");
        assert_eq!(status(error).0, expected);
    }
    assert!(
        engine
            .tasks
            .entries(&ctx, task.id, all())
            .await
            .expect("a page")
            .items
            .is_empty()
    );
    // A refused entry costs the worker nothing.
    engine
        .work
        .add_entry(&ctx, &lease, note("fits"))
        .await
        .expect("added");
}

#[tokio::test]
async fn progress_is_shown_at_once_and_written_now_and_then() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    let lease = run(&engine, &ctx).await.lease;
    assert!(
        engine
            .tasks
            .get(&ctx, task.id)
            .await
            .expect("read")
            .progress
            .is_none()
    );

    // The first report of a lease is written at once.
    engine
        .work
        .progress(&ctx, &lease, report(10, "render"))
        .await
        .expect("taken");
    // The next ones are kept in memory for the flush interval.
    engine
        .work
        .progress(&ctx, &lease, report(55, "upload"))
        .await
        .expect("taken");
    let conn = engine.db.conn().expect("a connection");
    let scope = toolkit_security::AccessScope::allow_all();
    let stored = {
        use crate::domain::repos::TaskStore;
        engine
            .store
            .find(&conn, &scope, task.id)
            .await
            .expect("read")
            .expect("the task exists")
    };
    assert_eq!(stored.progress.map(|progress| progress.percent), Some(10));
    // A reader still gets the latest one.
    let shown = engine.tasks.get(&ctx, task.id).await.expect("read");
    let progress = shown.progress.expect("progress");
    assert_eq!(
        (progress.percent, progress.stage.as_deref()),
        (55, Some("upload"))
    );
    assert!(progress.reported_at.is_some(), "the engine sets the time");

    // A report out of range is refused.
    let error = engine
        .work
        .progress(&ctx, &lease, report(101, "x"))
        .await
        .expect_err("out of range");
    assert_eq!(status(error).0, 400);

    // The last report is written with the end of the task, and is kept.
    engine
        .work
        .complete(&ctx, &lease, done())
        .await
        .expect("completed");
    let ended = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(ended.state, TaskState::Completed);
    assert_eq!(ended.progress.map(|progress| progress.percent), Some(55));
    let error = engine
        .work
        .progress(&ctx, &lease, report(60, "late"))
        .await
        .expect_err("the lease ended");
    assert_eq!(status(error).1, Some(Reason::LeaseLost));
}

#[tokio::test]
async fn a_task_can_be_renamed_at_any_time() {
    let config = TaskEngineConfig {
        name_max_chars: 20,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    assert!(task.name.is_none());

    let named = engine
        .tasks
        .rename(&ctx, task.id, Some("  March report  ".to_owned()))
        .await
        .expect("renamed");
    assert_eq!(named.name.as_deref(), Some("March report"));
    let error = engine
        .tasks
        .rename(&ctx, task.id, Some("x".repeat(21)))
        .await
        .expect_err("too long");
    assert_eq!(status(error).0, 400);
    let error = engine
        .tasks
        .rename(&tenant_user(), task.id, Some("mine".to_owned()))
        .await
        .expect_err("not theirs");
    assert_eq!(status(error).0, 404);

    // Also after the task ended.
    let lease = run(&engine, &ctx).await.lease;
    engine
        .work
        .complete(&ctx, &lease, done())
        .await
        .expect("completed");
    let renamed = engine
        .tasks
        .rename(&ctx, task.id, Some("March report (final)".to_owned()))
        .await
        .expect("renamed");
    assert_eq!(renamed.state, TaskState::Completed);
    assert_eq!(renamed.name.as_deref(), Some("March report (final)"));
    let cleared = engine
        .tasks
        .rename(&ctx, task.id, None)
        .await
        .expect("cleared");
    assert!(cleared.name.is_none());

    // Every rename is in the history.
    let history = engine
        .tasks
        .events(&ctx, task.id, all())
        .await
        .expect("history");
    let rename_events = history
        .items
        .iter()
        .filter(|event| event.event_type == TaskEventType::TaskRenamed)
        .count();
    assert_eq!(rename_events, 3);
}

#[tokio::test]
async fn two_writers_cannot_overwrite_each_others_notes() {
    let config = TaskEngineConfig {
        notes_max_chars: 50,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    assert!(
        engine
            .tasks
            .notes(&ctx, task.id)
            .await
            .expect("read")
            .is_none()
    );

    let write = |text: &str, expected_version| NotesUpdate {
        text: text.to_owned(),
        expected_version,
    };
    let first = engine
        .tasks
        .set_notes(&ctx, task.id, write("call the customer first", 0))
        .await
        .expect("written");
    assert_eq!(first.version, 1);
    assert_eq!(first.updated_by, ctx.subject_id());

    // Two people read version 1; the second write is refused.
    let second = engine
        .tasks
        .set_notes(&ctx, task.id, write("customer called", 1))
        .await
        .expect("written");
    assert_eq!(second.version, 2);
    let error = engine
        .tasks
        .set_notes(&ctx, task.id, write("customer is away", 1))
        .await
        .expect_err("a stale version");
    assert_eq!(status(error), (409, Some(Reason::ConcurrentModification)));
    // The same for somebody who thinks there are no notes yet.
    let error = engine
        .tasks
        .set_notes(&ctx, task.id, write("first!", 0))
        .await
        .expect_err("a stale version");
    assert_eq!(status(error).0, 409);
    let error = engine
        .tasks
        .set_notes(&ctx, task.id, write(&"x".repeat(51), 2))
        .await
        .expect_err("too long");
    assert_eq!(status(error).0, 400);

    let stored = engine
        .tasks
        .notes(&ctx, task.id)
        .await
        .expect("read")
        .expect("notes");
    assert_eq!(
        (stored.text.as_str(), stored.version),
        ("customer called", 2)
    );
    // The history says that the notes changed, not what they say.
    let history = engine
        .tasks
        .events(&ctx, task.id, all())
        .await
        .expect("history");
    let updates: Vec<_> = history
        .items
        .iter()
        .filter(|event| event.event_type == TaskEventType::TaskNotesUpdated)
        .collect();
    assert_eq!(updates.len(), 2);
    assert!(!format!("{:?}", updates[0]).contains("customer"));
}

#[tokio::test]
async fn an_entry_at_the_payload_limit_is_written_and_read_back() {
    let config = TaskEngineConfig {
        max_payload_size_bytes: 1_024,
        max_request_body_bytes: 4_096,
        compression_threshold_bytes: 256,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    let lease = run(&engine, &ctx).await.lease;

    // The data is exactly at the limit: `{"text":"…"}` is 11 bytes around
    // the text. What is stored is larger, by the type and the attempt of
    // the entry, and must still be readable.
    let entry = note(&"x".repeat(1_024 - 11));
    assert_eq!(serde_json::to_vec(&entry.data).expect("JSON").len(), 1_024);
    let written = engine
        .work
        .add_entry(&ctx, &lease, entry.clone())
        .await
        .expect("an entry at the limit is taken");
    assert_eq!(written.task_id, task.id);
    assert_eq!(written.entry_type, ENTRY_NOTE);
    assert_eq!(written.data, entry.data);
    assert_eq!(written.attempt, lease.attempt);
    assert_eq!(written.created_by, ctx.subject_id());

    // The answer of the write is what a reader gets.
    let page = engine
        .tasks
        .entries(&ctx, task.id, all())
        .await
        .expect("the page is readable");
    assert_eq!(page.items, vec![written]);
}

#[tokio::test]
async fn a_page_of_entries_is_no_larger_than_the_setting_allows() {
    let config = TaskEngineConfig {
        entries_page_max: 2,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a").await;
    let lease = run(&engine, &ctx).await.lease;
    for text in ["one", "two", "three"] {
        engine
            .work
            .add_entry(&ctx, &lease, note(text))
            .await
            .expect("added");
    }

    // The caller asks for more than the operator allows.
    let asked = PageRequest {
        cursor: None,
        limit: Some(100),
    };
    let page = engine
        .tasks
        .entries(&ctx, task.id, asked)
        .await
        .expect("a page");
    assert_eq!(page.items.len(), 2);
    assert!(page.next_cursor.is_some(), "the rest is on the next page");
}
