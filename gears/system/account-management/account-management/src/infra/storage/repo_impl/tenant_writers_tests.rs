#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use super::TenantWriters;
use crate::domain::error::DomainError;

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test(start_paused = true)]
async fn a_writer_too_many_waits_and_then_fails() {
    let writers = TenantWriters::new(2, WAIT);
    let first = writers.turn(TENANT).await.expect("a free turn");
    let _second = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let err = writers.turn(TENANT).await.expect_err("no turn in time");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(start.elapsed(), WAIT);
    drop(first);
    let _third = writers.turn(TENANT).await.expect("the first turn is over");
    assert_eq!(start.elapsed(), WAIT, "without another wait");
}

#[tokio::test(start_paused = true)]
async fn a_waiting_writer_gets_the_next_turn() {
    let writers = TenantWriters::new(1, WAIT);
    let first = writers.turn(TENANT).await.expect("a free turn");

    let (second, ()) = tokio::join!(writers.turn(TENANT), async {
        tokio::time::sleep(WAIT / 2).await;
        drop(first);
    });

    assert!(second.is_ok(), "{second:?}");
}

#[tokio::test(start_paused = true)]
async fn the_writers_of_one_tenant_do_not_stop_another() {
    let writers = TenantWriters::new(1, WAIT);
    let _busy = writers.turn(TENANT).await.expect("a free turn");
    let start = Instant::now();

    let _other = writers.turn(OTHER_TENANT).await.expect("a free turn");

    assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The map must not grow with every tenant that ever had a writer.
#[tokio::test]
async fn a_tenant_without_a_writer_is_forgotten() {
    let writers = TenantWriters::new(1, WAIT);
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
    let writers = Arc::new(TenantWriters::new(1, WAIT));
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

/// A writer that is dropped in the middle of its change, by a timeout for
/// example, gives its turn back.
#[tokio::test(start_paused = true)]
async fn a_dropped_running_writer_ends_its_turn() {
    let writers = Arc::new(TenantWriters::new(1, WAIT));
    let (entered, running) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn({
        let writers = Arc::clone(&writers);
        async move {
            let _turn = writers.turn(TENANT).await.expect("a free turn");
            entered.send(()).expect("the test listens");
            std::future::pending::<()>().await;
        }
    });
    running.await.expect("the writer has its turn");
    let start = Instant::now();

    writer.abort();

    let _next = writers.turn(TENANT).await.expect("a free turn");
    assert_eq!(start.elapsed(), Duration::ZERO);
}
