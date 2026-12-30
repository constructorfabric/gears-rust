use time::OffsetDateTime;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::*;
use crate::test_support::engine::engine;

fn change(queue_id: Uuid, now: OffsetDateTime) -> HoldChange {
    HoldChange {
        queue_id,
        queue: "a-queue".to_owned(),
        reason: "maintenance".to_owned(),
        subject: Uuid::new_v4(),
        tenant_id: Uuid::new_v4(),
        now,
    }
}

#[tokio::test]
async fn the_row_of_a_queue_that_is_there_is_left_alone_without_an_error() {
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let all = AccessScope::allow_all();
    let queue = Uuid::new_v4();

    // Two holds of one queue come at the same time: both find no row and
    // both make one. The second one must not fail, because a statement
    // that fails ends the whole transaction on `PostgreSQL`.
    SqlQueueStore::ensure_row(&conn, queue)
        .await
        .expect("the first row");
    SqlQueueStore::ensure_row(&conn, queue)
        .await
        .expect("the row is there: no error");
    let rows = queue_hold::Entity::find()
        .secure()
        .scope_with(&all)
        .filter(Condition::all().add(queue_hold::Column::QueueId.eq(queue)))
        .all(&conn)
        .await
        .expect("the rows");
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn a_hold_keeps_what_the_row_of_its_queue_remembers() {
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let all = AccessScope::allow_all();
    let store = SqlQueueStore::new(&engine.config);
    let queue = Uuid::new_v4();
    let start = OffsetDateTime::now_utc();

    assert!(
        store
            .hold(&conn, &all, &change(queue, start))
            .await
            .expect("held")
    );
    let end = start + time::Duration::seconds(30);
    assert!(
        store
            .release(&conn, &all, &change(queue, end))
            .await
            .expect("released")
    );
    // The second hold finds the row and must not make it anew: the time
    // the queue was held in all stays.
    assert!(
        store
            .hold(&conn, &all, &change(queue, end))
            .await
            .expect("held again")
    );
    let row = SqlQueueStore::row(&conn, queue)
        .await
        .expect("a read")
        .expect("the row");
    assert_eq!(row.held_total_ms, 30_000);
    assert_eq!(row.reason.as_deref(), Some("maintenance"));
    // A queue that is held is not held again.
    assert!(
        !store
            .hold(&conn, &all, &change(queue, end))
            .await
            .expect("no change")
    );
}

#[tokio::test]
async fn the_event_of_a_hold_is_written_only_in_the_tenant_of_its_scope() {
    // A hold belongs to its queue and to no tenant; its event is written
    // in the tenant of the caller, under a scope of that tenant. The
    // database layer stops an event with another tenant.
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let store = SqlQueueStore::new(&engine.config);
    let now = OffsetDateTime::now_utc();

    let wrong = change(Uuid::new_v4(), now);
    let foreign = AccessScope::for_tenant(Uuid::new_v4());
    let refused = store.hold(&conn, &foreign, &wrong).await;
    assert!(matches!(refused, Err(StoreError::Scope(_))), "{refused:?}");

    let right = change(Uuid::new_v4(), now);
    let own = AccessScope::for_tenant(right.tenant_id);
    assert!(store.hold(&conn, &own, &right).await.expect("held"));
    // The hold itself is read without a scope of any tenant.
    let seen = store
        .hold_of(&conn, right.queue_id)
        .await
        .expect("a read")
        .expect("held");
    assert_eq!(seen.reason, "maintenance");
    assert!(store.release(&conn, &own, &right).await.expect("released"));
}
