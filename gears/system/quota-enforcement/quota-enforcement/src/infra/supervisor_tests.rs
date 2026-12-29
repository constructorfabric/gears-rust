#![allow(clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::keep_running;
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{BackgroundTask, TaskFailure};
use crate::test_support::RecordingMetrics;

const TASK: BackgroundTask = BackgroundTask::CatalogRead;

#[tokio::test(start_paused = true)]
async fn the_pause_doubles_to_its_cap_and_a_long_run_resets_it() {
    let metrics = Arc::new(RecordingMetrics::default());
    let stop = CancellationToken::new();
    let starts = Mutex::new(Vec::new());
    let started_at = Instant::now();
    keep_running(TASK, metrics.clone(), stop.clone(), |stop| {
        let run = {
            let mut starts = starts.lock().expect("starts");
            starts.push(started_at.elapsed().as_secs());
            starts.len()
        };
        async move {
            match run {
                1..=7 => {}
                8 => tokio::time::sleep(Duration::from_secs(30)).await,
                _ => stop.cancel(),
            }
            Ok(())
        }
    })
    .await;
    // Pauses of 1, 2, 4, 8, 16, 30, 30; a run of 30; a pause of 1.
    assert_eq!(
        *starts.lock().expect("starts"),
        [0, 1, 3, 7, 15, 31, 61, 91, 122]
    );
    assert_eq!(metrics.background_failures().len(), 8);
}

#[tokio::test(start_paused = true)]
async fn each_early_end_is_counted_under_its_reason_and_a_clean_stop_is_not() {
    let metrics = Arc::new(RecordingMetrics::default());
    let runs = AtomicUsize::new(0);
    keep_running(TASK, metrics.clone(), CancellationToken::new(), |stop| {
        let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
        assert_ne!(run, 1, "injected panic before the future exists");
        async move {
            assert_ne!(run, 2, "injected panic inside the future");
            match run {
                3 => Err(DomainError::ClusterUnavailable("injected".to_owned())),
                4 => Ok(()),
                _ => {
                    stop.cancel();
                    Err(DomainError::ClusterUnavailable("after the stop".to_owned()))
                }
            }
        }
    })
    .await;
    assert_eq!(
        metrics.background_failures(),
        [
            (TASK, TaskFailure::Panicked),
            (TASK, TaskFailure::Panicked),
            (TASK, TaskFailure::ElectionFailed),
            (TASK, TaskFailure::Returned),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_pause_ends_the_task_at_once() {
    let metrics = Arc::new(RecordingMetrics::default());
    let stop = CancellationToken::new();
    let begun = Instant::now();
    tokio::join!(
        keep_running(TASK, metrics, stop.clone(), |_| async { Ok(()) }),
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop.cancel();
        },
    );
    assert_eq!(begun.elapsed(), Duration::from_millis(500));
}

#[tokio::test(start_paused = true)]
async fn a_task_stopped_before_its_first_run_never_runs() {
    let stop = CancellationToken::new();
    stop.cancel();
    let runs = AtomicUsize::new(0);
    keep_running(TASK, Arc::new(RecordingMetrics::default()), stop, |_| {
        runs.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }
    })
    .await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_panic_after_the_stop_is_not_an_early_end() {
    let metrics = Arc::new(RecordingMetrics::default());
    let stop = CancellationToken::new();
    keep_running(TASK, metrics.clone(), stop, |stop| async move {
        stop.cancel();
        panic!("injected panic after the stop");
    })
    .await;
    assert_eq!(metrics.background_failures(), []);
}

/// A panic payload whose destructor panics too.
struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        panic!("injected panic in the payload's destructor");
    }
}

#[tokio::test(start_paused = true)]
async fn a_panic_payload_that_panics_on_drop_does_not_end_the_supervisor() {
    let metrics = Arc::new(RecordingMetrics::default());
    let runs = AtomicUsize::new(0);
    keep_running(TASK, metrics.clone(), CancellationToken::new(), |stop| {
        let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            if run == 1 {
                std::panic::panic_any(PanicsOnDrop);
            }
            stop.cancel();
            Ok(())
        }
    })
    .await;
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(
        metrics.background_failures(),
        [(TASK, TaskFailure::Panicked)]
    );
}
