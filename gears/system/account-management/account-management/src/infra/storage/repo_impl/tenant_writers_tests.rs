#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;
use uuid::Uuid;

use super::{TenantWriters, TxError, places};
use crate::domain::error::DomainError;

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
const WAIT: Duration = Duration::from_secs(10);

/// With places for the writers of every tenant.
fn writers(per_tenant: usize) -> TenantWriters {
    TenantWriters::new(per_tenant, 100, WAIT)
}

#[track_caller]
fn assert_can_be_repeated(err: &DomainError) {
    let DomainError::ServiceUnavailable { retry_after, .. } = err else {
        panic!("expected ServiceUnavailable, got {err:?}");
    };
    assert_eq!(*retry_after, Some(WAIT));
}

#[tokio::test(start_paused = true)]
async fn a_writer_too_many_waits_and_then_fails() {
    let writers = writers(2);
    let first = writers.turn(TENANT).await.expect("a free turn");
    let _second = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let err = writers.turn(TENANT).await.expect_err("no turn in time");

    assert_can_be_repeated(&err);
    assert_eq!(start.elapsed(), WAIT);
    drop(first);
    let _third = writers.turn(TENANT).await.expect("the first turn is over");
    assert_eq!(start.elapsed(), WAIT, "without another wait");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_writer_gets_the_next_turn() {
    let writers = writers(1);
    let first = writers.turn(TENANT).await.expect("a free turn");

    let (second, ()) = tokio::join!(writers.turn(TENANT), async {
        tokio::time::sleep(WAIT / 2).await;
        drop(first);
    });

    assert!(second.is_ok(), "{second:?}");
}

#[tokio::test(start_paused = true)]
async fn the_writers_of_one_tenant_do_not_stop_another() {
    let writers = writers(1);
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let _other = writers.turn(OTHER_TENANT).await.expect("a free turn");

    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The map must not grow with every tenant that ever had a writer.
#[tokio::test]
async fn a_tenant_without_a_writer_is_forgotten() {
    let writers = writers(1);
    let busy = writers.turn(TENANT).await.expect("a free turn");
    for _ in 0..100 {
        drop(writers.turn(Uuid::new_v4()).await.expect("a free turn"));
    }

    assert!(writers.tenants.lock().len() <= 2);
    assert!(writers.tenants.lock().contains_key(&TENANT));
    drop(busy);
}

/// A client that hangs up drops its request while it waits. The place in the
/// queue goes with it.
#[tokio::test(start_paused = true)]
async fn an_aborted_writer_leaves_its_place_in_the_queue() {
    let writers = Arc::new(writers(1));
    let first = writers.turn(TENANT).await.expect("a free turn");
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.turn(TENANT).await.map(drop) }
    });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "it waits for its turn");
    waiting.abort();
    assert!(waiting.await.expect_err("aborted").is_cancelled());
    let start = Instant::now();

    drop(first);

    let _second = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// Starts to write, says so, and ends when it is told to.
fn work() -> (
    impl Future<Output = Result<(), TxError>> + Send + 'static,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
) {
    let (entered, begun) = oneshot::channel();
    let (end, ended) = oneshot::channel::<()>();
    let work = async move {
        entered.send(()).expect("the test listens");
        ended.await.expect("the test ends the work");
        Ok(())
    };
    (work, begun, end)
}

/// A timeout or a client that hangs up drops the caller in the middle of its
/// change. The statement in the database goes on, and holds its connection. What
/// belongs to the change is done as well.
#[tokio::test(start_paused = true)]
async fn a_dropped_caller_keeps_its_turn_until_the_work_is_over() {
    let writers = Arc::new(writers(1));
    let (work, begun, end) = work();
    let (told, mut audit) = oneshot::channel();
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        let after_commit = move |(): &()| told.send(()).expect("the test listens");
        async move { writers.run(TENANT, work, after_commit).await }
    });
    begun.await.expect("the work has begun");

    caller.abort();

    assert!(caller.await.expect_err("aborted").is_cancelled());
    let err = writers.turn(TENANT).await.expect_err("the work goes on");
    assert_can_be_repeated(&err);
    audit.try_recv().expect_err("nothing is committed yet");
    end.send(()).expect("nobody has dropped the work");
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
    audit.try_recv().expect("told before the turn was over");
}

#[tokio::test(start_paused = true)]
async fn the_caller_gets_the_result_and_the_turn_is_over() {
    let writers = writers(1);

    let told = Arc::new(Mutex::new(Vec::new()));
    let after_commit = || {
        let told = Arc::clone(&told);
        move |result: &i32| told.lock().push(*result)
    };

    let written = writers.run(TENANT, async { Ok(42) }, after_commit());
    let written = written.await;
    let refused = async { Err(DomainError::TenantHasChildren.into()) };
    let refused = writers.run(TENANT, refused, after_commit()).await;

    assert_eq!(written.expect("the result"), 42);
    assert_eq!(
        *told.lock(),
        [42],
        "nothing about a change that was refused"
    );
    let refused = refused.expect_err("the error of the work");
    assert!(
        matches!(refused, TxError::Domain(DomainError::TenantHasChildren)),
        "{refused:?}"
    );
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The work never begins without a caller.
#[tokio::test(start_paused = true)]
async fn a_caller_that_goes_away_in_the_queue_changes_nothing() {
    let writers = Arc::new(writers(1));
    let first = writers.turn(TENANT).await.expect("a free turn");
    let (work, begun, _end) = work();
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.run(TENANT, work, |()| {}).await }
    });
    tokio::task::yield_now().await;

    waiting.abort();
    drop(first);

    begun.await.expect_err("the work was dropped");
}

#[tokio::test(start_paused = true)]
async fn a_panic_of_the_work_reaches_the_caller_and_ends_the_turn() {
    let writers = Arc::new(writers(1));
    let caller = tokio::spawn({
        let writers = Arc::clone(&writers);
        let work = async { panic!("the work is broken") };
        async move { writers.run(TENANT, work, |()| {}).await }
    });

    let panic = caller.await.expect_err("a panic").into_panic();

    assert_eq!(panic.downcast_ref(), Some(&"the work is broken"));
    let start = Instant::now();
    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The request ID and the span.
type Seen = (Option<String>, Option<tracing::span::Id>);

/// The audit events of a deleted user are made inside the transaction, with the
/// id of the request. Its log lines belong to the span of the request.
#[tokio::test]
async fn the_work_knows_the_request_of_its_caller() {
    let writers = writers(1);
    let subscriber = tracing_subscriber::registry();
    let caller = async {
        let span = tracing::Span::current().id();
        let work = async {
            let request_id = toolkit::api::current_request_id();
            Ok((request_id, tracing::Span::current().id()))
        };
        let (tell, told) = oneshot::channel();
        let after_commit = |seen: &Seen| {
            let now = (
                toolkit::api::current_request_id(),
                tracing::Span::current().id(),
            );
            assert_eq!(now, *seen, "the same after the commit");
            tell.send(()).expect("the test listens");
        };
        let seen = writers.run(TENANT, work, after_commit).await;
        told.await.expect("told");
        (span, seen)
    };
    let caller = toolkit::api::with_request_id(Some("req-42".to_owned()), caller);

    let (span, seen) = async { caller.instrument(tracing::info_span!("request")).await }
        .with_subscriber(subscriber)
        .await;

    assert!(span.is_some());
    let seen = seen.expect("the result");
    assert_eq!(seen, (Some("req-42".to_owned()), span));
}

// ---- The limit for all tenants ---------------------------------------------

/// A quarter of the pool, and at least two connections, are for the reads, and
/// three for the audit outbox.
#[test]
fn a_part_of_the_pool_is_left_for_others() {
    for (connections, writers) in [
        (100, 72),
        (20, 12),
        (10, 4),
        (9, 3),
        (8, 3),
        (7, 2),
        (6, 1),
        // Too small for all of them.
        (5, 1),
        (2, 1),
        (1, 1),
        (0, 1),
    ] {
        assert_eq!(places(connections), writers, "{connections} connections");
    }
}

#[tokio::test(start_paused = true)]
async fn the_writers_of_many_tenants_share_the_places_of_the_pool() {
    let writers = TenantWriters::new(2, 3, WAIT);
    let mut busy = Vec::new();
    for tenant in 1..=3 {
        let turn = writers.turn(Uuid::from_u128(tenant)).await;
        busy.push(turn.expect("a free place"));
    }
    let start = Instant::now();

    let err = writers.turn(TENANT).await.expect_err("no place in time");

    assert_can_be_repeated(&err);
    assert_eq!(start.elapsed(), WAIT);
    busy.pop();
    let _next = writers.turn(TENANT).await.expect("a free place");
    assert_eq!(start.elapsed(), WAIT, "without another wait");
}

/// Both waits together take no longer than one alone.
#[tokio::test(start_paused = true)]
async fn the_wait_for_the_tenant_counts_for_the_place_too() {
    let writers = TenantWriters::new(1, 1, WAIT);
    let of_the_tenant = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let (late, _still_busy) = tokio::join!(writers.turn(TENANT), async {
        // Queues for the place before the late writer does, and gets it.
        let other = writers.turn(OTHER_TENANT);
        let (other, ()) = tokio::join!(other, async {
            tokio::time::sleep(WAIT / 2).await;
            drop(of_the_tenant);
        });
        other.expect("the place that is free now")
    });

    assert_can_be_repeated(&late.expect_err("no place in time"));
    assert_eq!(start.elapsed(), WAIT);
}

/// A tenant with many writers must not take the places away from the others by
/// waiting on them.
#[tokio::test(start_paused = true)]
async fn whoever_waits_for_its_tenant_holds_no_place() {
    let writers = Arc::new(TenantWriters::new(1, 2, WAIT));
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let waiting: Vec<_> = (0..5)
        .map(|_| {
            let writers = Arc::clone(&writers);
            tokio::spawn(async move { writers.turn(TENANT).await.map(drop) })
        })
        .collect();
    tokio::task::yield_now().await;
    let start = Instant::now();

    let _other = writers.turn(OTHER_TENANT).await.expect("a free place");

    assert_eq!(start.elapsed(), Duration::ZERO);
    for task in waiting {
        assert!(!task.is_finished());
        task.abort();
    }
}

/// A client that hangs up while it waits for a place gives back its turn in the
/// tenant too.
#[tokio::test(start_paused = true)]
async fn an_aborted_wait_for_a_place_ends_the_turn_in_the_tenant() {
    let writers = Arc::new(TenantWriters::new(1, 1, WAIT));
    let busy = writers.turn(OTHER_TENANT).await.expect("a free place");
    let waiting = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move { writers.turn(TENANT).await.map(drop) }
    });
    tokio::task::yield_now().await;
    waiting.abort();
    assert!(waiting.await.expect_err("aborted").is_cancelled());
    let start = Instant::now();

    drop(busy);

    let _next = writers.turn(TENANT).await.expect("a free turn and place");
    assert_eq!(start.elapsed(), Duration::ZERO);
}
