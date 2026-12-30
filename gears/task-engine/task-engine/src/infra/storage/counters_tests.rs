use sea_orm::{ColumnTrait, Condition, EntityTrait};
use time::OffsetDateTime;
use toolkit_db::secure::SecureEntityExt;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::*;
use crate::test_support::engine::engine;

fn code(dimension: DepthDimension) -> i16 {
    dimension.code().expect("a counted set")
}

#[test]
fn a_move_writes_the_two_counters_in_the_order_of_their_keys() {
    let queued = code(DepthDimension::QueueTenant);
    let deferred = code(DepthDimension::TenantDeferred);
    assert!(queued < deferred, "the queued set sorts first");

    // A pause leaves the queued set: the row it leaves comes first.
    assert!(!enters_first(queued, deferred));
    // A resume, or a timer that puts a task into its queue, leaves the
    // deferred set: the row it enters comes first. Both moves take the
    // queued row before the deferred one, so they cannot wait for each
    // other in a circle.
    assert!(enters_first(deferred, queued));
}

/// The used places of a tenant: (queued, deferred).
async fn used(conn: &impl DBRunner, tenant: Uuid) -> (i32, i32) {
    use tenant_queue_backlog::Column;
    let rows = tenant_queue_backlog::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(Condition::all().add(Column::OwnerTenantId.eq(tenant)))
        .all(conn)
        .await
        .expect("the counters");
    let of = |dimension: DepthDimension| {
        rows.iter()
            .filter(|row| row.dimension_code == code(dimension))
            .map(|row| row.used)
            .sum()
    };
    (
        of(DepthDimension::QueueTenant),
        of(DepthDimension::TenantDeferred),
    )
}

#[tokio::test]
async fn a_move_between_the_sets_keeps_both_counters_right_in_both_directions() {
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let all = AccessScope::allow_all();
    let now = OffsetDateTime::now_utc();
    let (tenant, queue) = (Uuid::new_v4(), Uuid::new_v4());
    let place = |dimension| BacklogPlace {
        dimension,
        tenant,
        queue,
        limit: 10,
        max_shards: 1,
        spread: 0,
        guarded: true,
    };
    let key = |dimension, shard: Option<i16>| {
        shard.and_then(|shard| BacklogKey::of(dimension, tenant, queue, shard))
    };

    // A task enters its queue.
    let queued = take_backlog(&conn, &all, place(DepthDimension::QueueTenant), now)
        .await
        .expect("a place");
    assert!(queued.is_some());
    assert_eq!(used(&conn, tenant).await, (1, 0));

    // It is paused: out of the queued set, into the deferred one.
    let deferred = move_backlog(
        &conn,
        &all,
        key(DepthDimension::QueueTenant, queued),
        place(DepthDimension::TenantDeferred),
        now,
    )
    .await
    .expect("moved");
    assert!(deferred.is_some());
    assert_eq!(used(&conn, tenant).await, (0, 1));

    // It is resumed: the other way round.
    let queued = move_backlog(
        &conn,
        &all,
        key(DepthDimension::TenantDeferred, deferred),
        place(DepthDimension::QueueTenant),
        now,
    )
    .await
    .expect("moved back");
    assert!(queued.is_some());
    assert_eq!(used(&conn, tenant).await, (1, 0));

    // A task that had no counted place only takes one.
    let second = move_backlog(
        &conn,
        &all,
        None,
        place(DepthDimension::TenantDeferred),
        now,
    )
    .await
    .expect("a place");
    assert!(second.is_some());
    assert_eq!(used(&conn, tenant).await, (1, 1));
}

#[test]
fn the_place_of_a_walk_over_the_counters_reads_back_as_it_was_written() {
    use super::super::retention::{cursor_of, cursor_text};
    use crate::domain::repos::{CounterKind, CounterRef};

    let places = [
        (
            CounterKind::Backlog,
            CounterRef::Backlog {
                tenant: Uuid::new_v4(),
                dimension: code(DepthDimension::TenantDeferred),
                queue: Uuid::nil(),
                shard: 7,
            },
        ),
        (
            CounterKind::QueueSlots,
            CounterRef::QueueSlots {
                queue: Uuid::new_v4(),
                shard: 0,
            },
        ),
        (
            CounterKind::TenantQueueSlots,
            CounterRef::TenantQueueSlots {
                tenant: Uuid::new_v4(),
                queue: Uuid::new_v4(),
                shard: 3,
            },
        ),
    ];
    for (kind, place) in places {
        let text = cursor_text(&place);
        assert!(text.len() <= 255, "it fits the column");
        assert_eq!(cursor_of(kind, &text), Some(place));
    }
    // A place of another kind, or no place at all, starts the walk anew.
    let slots = cursor_text(&places[1].1);
    assert_eq!(cursor_of(CounterKind::Backlog, &slots), None);
    assert_eq!(cursor_of(CounterKind::QueueSlots, "not a place"), None);
    assert_eq!(cursor_of(CounterKind::QueueSlots, ""), None);
}

#[tokio::test]
async fn a_counter_of_a_tenant_is_written_only_under_a_scope_of_that_tenant() {
    // A request path gives the tenants of its caller for the counters of a
    // tenant (DESIGN §2.1). A wrong tenant in the key of a counter is then
    // stopped by the database layer and not by the caller alone.
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let now = OffsetDateTime::now_utc();
    let (tenant, queue) = (Uuid::new_v4(), Uuid::new_v4());
    let own = AccessScope::for_tenant(tenant);
    let foreign = AccessScope::for_tenant(Uuid::new_v4());
    let place = BacklogPlace {
        dimension: DepthDimension::QueueTenant,
        tenant,
        queue,
        limit: 10,
        max_shards: 1,
        spread: 0,
        guarded: true,
    };

    // The depth counter.
    let refused = take_backlog(&conn, &foreign, place, now).await;
    assert!(
        matches!(refused, Err(StoreError::Scope(_))),
        "the row of another tenant is not made: {refused:?}"
    );
    assert_eq!(used(&conn, tenant).await, (0, 0));
    let shard = take_backlog(&conn, &own, place, now)
        .await
        .expect("a place")
        .expect("a limited set");
    let key = BacklogKey::of(DepthDimension::QueueTenant, tenant, queue, shard).expect("counted");
    change_backlog(&conn, &foreign, key, -1, now)
        .await
        .expect("no error, and no row");
    assert_eq!(used(&conn, tenant).await, (1, 0), "nothing was given back");
    change_backlog(&conn, &own, key, -1, now)
        .await
        .expect("given back");
    assert_eq!(used(&conn, tenant).await, (0, 0));

    // The concurrency slot of the tenant.
    let slot = (
        SlotKey {
            tenant: Some(tenant),
            queue,
        },
        0,
    );
    let refused = ensure_slot_row(&conn, &foreign, slot, 5, now).await;
    assert!(matches!(refused, Err(StoreError::Scope(_))), "{refused:?}");
    ensure_slot_row(&conn, &own, slot, 5, now)
        .await
        .expect("a row");
    assert!(
        !change_slot(&conn, &foreign, slot, 1, 5, now)
            .await
            .expect("no error"),
        "no place is taken under the scope of another tenant"
    );
    assert!(
        super::used(&conn, &foreign, slot.0)
            .await
            .expect("a read")
            .is_empty()
    );
    assert!(
        change_slot(&conn, &own, slot, 1, 5, now)
            .await
            .expect("taken")
    );
    assert_eq!(
        super::used(&conn, &own, slot.0).await.expect("a read"),
        [(0, 1)]
    );
    assert!(
        !release_slots(&conn, &foreign, queue, tenant, None, Some(0), now)
            .await
            .expect("no error"),
        "no place is given back under the scope of another tenant"
    );
    assert_eq!(
        super::used(&conn, &own, slot.0).await.expect("a read"),
        [(0, 1)]
    );
}

#[tokio::test]
async fn the_counter_of_a_whole_queue_has_no_tenant_and_takes_no_scope_of_one() {
    // The queue-wide slots are in a table without a tenant column. The
    // database layer denies every row of such a table to a scope that is
    // limited to tenants, so these statements name their own scope
    // (`untenanted_scope`), whatever the caller gives for the tenant's.
    let engine = engine().await;
    let conn = engine.db.conn().expect("a connection");
    let now = OffsetDateTime::now_utc();
    let queue = Uuid::new_v4();
    let caller = AccessScope::for_tenant(Uuid::new_v4());
    let slot = (
        SlotKey {
            tenant: None,
            queue,
        },
        0,
    );

    ensure_slot_row(&conn, &caller, slot, 2, now)
        .await
        .expect("a row");
    assert!(
        change_slot(&conn, &caller, slot, 1, 2, now)
            .await
            .expect("taken")
    );
    assert_eq!(
        super::used(&conn, &caller, slot.0).await.expect("a read"),
        [(0, 1)]
    );
    assert!(
        change_slot(&conn, &caller, slot, 1, 2, now)
            .await
            .expect("taken")
    );
    assert!(
        !change_slot(&conn, &caller, slot, 1, 2, now)
            .await
            .expect("no error"),
        "the limit of the queue holds"
    );
    assert!(
        release_slots(&conn, &caller, queue, Uuid::new_v4(), Some(0), None, now)
            .await
            .expect("given back")
    );
    assert_eq!(
        super::used(&conn, &caller, slot.0).await.expect("a read"),
        [(0, 1)]
    );
}
