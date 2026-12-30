use serde_json::json;
use time::OffsetDateTime;

use super::*;
use crate::test_support::inmem_provider;

fn log() -> EventLog {
    EventLog::new(&TaskEngineConfig::default())
}

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000 + seconds).expect("a valid time")
}

fn event(task: Uuid, tenant: Uuid, event_type: TaskEventType, n: i64) -> NewEvent {
    NewEvent {
        task_id: Some(task),
        tenant_id: tenant,
        event_type,
        actor: Actor::Engine,
        data: json!({"n": n}),
        at: at(n),
    }
}

#[tokio::test]
async fn an_event_is_written_and_read_back() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, tenant, subject) = (Uuid::now_v7(), Uuid::new_v4(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    let written = log()
        .append(
            &conn,
            &scope,
            NewEvent {
                task_id: Some(task),
                tenant_id: tenant,
                event_type: TaskEventType::TaskCreated,
                actor: Actor::Subject(subject),
                data: json!({"queue": "default", "priority": 100}),
                at: at(0),
            },
        )
        .await
        .expect("written");
    assert_eq!(written.id.get_version_num(), 7);

    let page = log()
        .list(&conn, &scope, task, None, None)
        .await
        .expect("read");
    assert_eq!(page.events, vec![written.clone()]);
    assert_eq!(page.next_cursor, None);

    let shown = written
        .clone()
        .into_task_event()
        .expect("it belongs to a task");
    assert_eq!(shown.task_id, task);
    assert_eq!(shown.actor, Some(subject));
    assert_eq!(shown.event_type, TaskEventType::TaskCreated);
    assert_eq!(shown.sequence, written.sequence());
    assert_eq!(shown.data, json!({"queue": "default", "priority": 100}));
}

#[tokio::test]
async fn the_history_is_paged_in_the_order_of_writing() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, other, tenant) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    let log = log();
    let mut written = Vec::new();
    for n in 0..7 {
        written.push(
            log.append(
                &conn,
                &scope,
                event(task, tenant, TaskEventType::TaskQueued, n),
            )
            .await
            .expect("ok"),
        );
        // Events of another task do not show up in this task's history.
        log.append(
            &conn,
            &scope,
            event(other, tenant, TaskEventType::TaskQueued, n),
        )
        .await
        .expect("ok");
    }
    assert!(
        written
            .windows(2)
            .all(|pair| pair[0].sequence() < pair[1].sequence())
    );

    let mut read = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = log
            .list(&conn, &scope, task, cursor.as_deref(), Some(3))
            .await
            .expect("read");
        assert!(page.events.len() <= 3);
        read.extend(page.events);
        pages += 1;
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(read, written);

    // A page that ends exactly at the last event has no next cursor.
    let page = log
        .list(&conn, &scope, task, None, Some(7))
        .await
        .expect("read");
    assert_eq!((page.events.len(), page.next_cursor), (7, None));
    // The limit is cut to the configured maximum, and zero is one.
    let page = log
        .list(&conn, &scope, task, None, Some(0))
        .await
        .expect("read");
    assert_eq!(page.events.len(), 1);
    let page = log
        .list(&conn, &scope, task, None, Some(100_000))
        .await
        .expect("read");
    assert_eq!(page.events.len(), 7);
}

#[tokio::test]
async fn another_tenant_sees_nothing_and_writes_nothing() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, tenant, stranger) = (Uuid::now_v7(), Uuid::new_v4(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    let strangers_scope = AccessScope::for_tenants(vec![stranger]);
    let log = log();
    log.append(
        &conn,
        &scope,
        event(task, tenant, TaskEventType::TaskCreated, 0),
    )
    .await
    .expect("ok");

    let page = log
        .list(&conn, &strangers_scope, task, None, None)
        .await
        .expect("read");
    assert!(page.events.is_empty());
    let refused = log
        .append(
            &conn,
            &strangers_scope,
            event(task, tenant, TaskEventType::TaskCancelled, 1),
        )
        .await;
    assert!(matches!(refused, Err(EventLogError::Scope(_))));
    let page = log
        .list(&conn, &scope, task, None, None)
        .await
        .expect("read");
    assert_eq!(page.events.len(), 1);
}

#[tokio::test]
async fn large_details_are_compressed_and_too_large_ones_refused() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, tenant) = (Uuid::now_v7(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    let log = log();
    let mut large = event(task, tenant, TaskEventType::TaskFailed, 0);
    large.data = json!({"message": "x".repeat(20_000)});
    let written = log.append(&conn, &scope, large).await.expect("written");
    let page = log
        .list(&conn, &scope, task, None, None)
        .await
        .expect("read");
    assert_eq!(page.events, vec![written]);

    let mut too_large = event(task, tenant, TaskEventType::TaskFailed, 1);
    too_large.data = json!({"message": "x".repeat(70_000)});
    let refused = log.append(&conn, &scope, too_large).await;
    assert!(matches!(
        refused,
        Err(EventLogError::TooLarge { limit: 65_536, .. })
    ));
}

#[tokio::test]
async fn bad_input_is_an_error() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, tenant) = (Uuid::now_v7(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    let refused = log()
        .append(
            &conn,
            &scope,
            event(task, tenant, TaskEventType::Unknown, 0),
        )
        .await;
    assert!(matches!(refused, Err(EventLogError::UnknownType)));
    let refused = log()
        .list(&conn, &scope, task, Some("not-a-cursor"), None)
        .await;
    assert!(matches!(refused, Err(EventLogError::InvalidCursor)));
}

#[tokio::test]
async fn an_engine_event_without_a_task_is_kept_out_of_task_histories() {
    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenants(vec![tenant]);
    let written = log()
        .append(
            &conn,
            &scope,
            NewEvent {
                task_id: None,
                tenant_id: tenant,
                event_type: TaskEventType::QueueHeld,
                actor: Actor::Engine,
                data: json!({"queue": "default"}),
                at: at(0),
            },
        )
        .await
        .expect("written");
    assert_eq!(written.clone().into_task_event(), None);
    assert_eq!(
        Actor::from_stored(&written.actor.to_stored()),
        Actor::Engine
    );
    let page = log()
        .list(&conn, &scope, written.id, None, None)
        .await
        .expect("read");
    assert!(page.events.is_empty());
}

#[tokio::test]
async fn events_are_numbered_by_the_clock_of_the_engine() {
    use std::sync::Arc;

    use crate::domain::clock::{Clock, Reading};
    use crate::domain::slots::created_at_millis;

    let db = inmem_provider().await;
    let conn = db.conn().expect("a connection");
    let (task, tenant) = (Uuid::now_v7(), Uuid::new_v4());
    let scope = AccessScope::for_tenants(vec![tenant]);
    // The clock of this node is two hours ahead of the database.
    let clock = Arc::new(Clock::node());
    let asked_at = OffsetDateTime::now_utc();
    assert!(clock.correct(&Reading {
        asked_at,
        round_trip: std::time::Duration::ZERO,
        database: asked_at - time::Duration::hours(2),
    }));
    let events = Events::none().with_clock(Arc::clone(&clock));
    let log = EventLog::with_events(&TaskEngineConfig::default(), events);

    let millis_of = |moment: OffsetDateTime| {
        u64::try_from(moment.unix_timestamp_nanos().div_euclid(1_000_000)).expect("after 1970")
    };
    let before = millis_of(clock.now());
    let written = log
        .append(
            &conn,
            &scope,
            event(task, tenant, TaskEventType::TaskCreated, 0),
        )
        .await
        .expect("written");
    let other = log.next_id();
    let after = millis_of(clock.now());
    for id in [written.id, other] {
        let at = created_at_millis(id).expect("a v7 identifier");
        assert!(at >= before && at <= after, "{before} <= {at} <= {after}");
    }
    assert!(written.id < other);
    // Without a clock of the engine the identifiers have the time of the
    // node: two hours later.
    let plain = EventLog::new(&TaskEngineConfig::default()).next_id();
    assert!(created_at_millis(plain).expect("a v7 identifier") > after + 3_600_000);
}
