//! A contained call returns the result, or reports a timeout or a panic as a
//! value; a timed-out future is dropped.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{ContainedFailure, call_contained};

const BUDGET: Duration = Duration::from_secs(5);

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn returns_the_output() {
    let out = call_contained(BUDGET, async { 7 }).await;

    assert_eq!(out, Ok(7));
}

#[tokio::test(start_paused = true)]
async fn a_future_over_budget_is_dropped_and_reported_elapsed() {
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);

    let out = call_contained(BUDGET, async move {
        let _guard = SetOnDrop(flag);
        std::future::pending::<()>().await;
    })
    .await;

    assert_eq!(out, Err(ContainedFailure::Elapsed));
    assert!(dropped.load(Ordering::SeqCst), "the future must be dropped");
}

#[tokio::test]
async fn a_panic_is_reported_not_propagated() {
    let out = call_contained(BUDGET, async {
        panic!("test future panics on purpose");
    })
    .await;

    assert_eq!(out, Err(ContainedFailure::Panicked));
}
