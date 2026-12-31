use std::sync::atomic::{AtomicU32, Ordering};

use super::{CONTENTION_ATTEMPTS, contention_pause, retried};
use crate::domain::error::DomainError;

/// A write the database gives up `given_up` times before it goes through.
fn write(runs: &AtomicU32, given_up: u32) -> Result<u32, DomainError> {
    let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
    if run <= given_up {
        Err(DomainError::Contention)
    } else {
        Ok(run)
    }
}

#[tokio::test]
async fn a_write_the_database_gave_up_runs_again() {
    let runs = AtomicU32::new(0);
    let done = retried(|| async { write(&runs, 2) }).await;
    assert_eq!(done, Ok(3), "the third run went through");
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_write_runs_a_bounded_number_of_times() {
    let runs = AtomicU32::new(0);
    let done = retried(|| async { write(&runs, u32::MAX) }).await;
    assert_eq!(done, Err(DomainError::Contention));
    assert_eq!(runs.load(Ordering::SeqCst), CONTENTION_ATTEMPTS);
}

#[tokio::test]
async fn a_write_that_went_through_or_failed_runs_once() {
    let runs = AtomicU32::new(0);
    assert_eq!(retried(|| async { write(&runs, 0) }).await, Ok(1));
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // An error that is no contention is the answer: the same write would
    // fail the same way.
    let runs = AtomicU32::new(0);
    let refused: Result<u32, DomainError> = retried(|| async {
        runs.fetch_add(1, Ordering::SeqCst);
        Err(DomainError::LeaseLost)
    })
    .await;
    assert_eq!(refused, Err(DomainError::LeaseLost));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[test]
fn the_pause_before_a_further_run_is_short_and_not_the_same_for_every_write() {
    let first: Vec<_> = (0..64).map(|_| contention_pause(1)).collect();
    assert!(first.iter().all(|pause| pause.as_micros() <= 2_000));
    assert!(first.iter().any(|pause| *pause != first[0]));
    assert!(
        (0..64)
            .map(|_| contention_pause(2))
            .all(|pause| pause.as_micros() <= 8_000)
    );
    // However often a write ran, the pause stays bounded.
    assert!(contention_pause(u32::MAX).as_millis() <= 128);
}
