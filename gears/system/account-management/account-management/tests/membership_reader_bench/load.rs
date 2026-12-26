use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::membership_reader::load::{offer, planned_calls};

const MILLISECOND: Duration = Duration::from_millis(1);

#[test]
fn the_rate_and_the_time_give_the_number_of_calls() {
    assert_eq!(planned_calls(500, Duration::from_secs(4)), 2_000);
    assert_eq!(planned_calls(3, 500 * MILLISECOND), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_gets_its_number_and_its_result_back() {
    let calls = offer(1_000, 50 * MILLISECOND, |number| async move { number });
    let results = calls.await.unwrap().into_iter().map(|call| call.result);
    assert!(results.eq(0..50));
}

/// The first answer takes 200 ms and blocks the others. 20 calls were planned in
/// that time. A client that waits for its answers would report one slow call.
#[tokio::test(flavor = "multi_thread")]
async fn one_slow_answer_shows_in_every_call_that_had_to_wait_for_it() {
    let server = Arc::new(Mutex::new(()));
    let calls = offer(100, 300 * MILLISECOND, move |number| {
        let server = Arc::clone(&server);
        async move {
            let _busy = server.lock().await;
            if number == 0 {
                tokio::time::sleep(200 * MILLISECOND).await;
            }
        }
    });

    let calls = calls.await.unwrap();

    assert_eq!(calls.len(), 30);
    let slow = calls.iter().filter(|call| call.latency >= 90 * MILLISECOND);
    assert!(slow.count() >= 10);
    // The later a call was planned, the less it had to wait.
    assert!(calls[0].latency > calls[5].latency);
    assert!(calls[5].latency > calls[15].latency);
}

/// The calls start on time although no answer has come yet.
#[tokio::test(flavor = "multi_thread")]
async fn the_rate_does_not_depend_on_the_answers() {
    let begin = Instant::now();
    let calls = offer(200, 100 * MILLISECOND, move |_| async move {
        let started = begin.elapsed();
        tokio::time::sleep(300 * MILLISECOND).await;
        started
    });

    let calls = calls.await.unwrap();

    assert_eq!(calls.len(), 20);
    assert!(calls.iter().all(|call| call.latency >= 300 * MILLISECOND));
    let last = calls.iter().map(|call| call.result).max().unwrap();
    assert!(
        last < 280 * MILLISECOND,
        "the last call started after {last:?}"
    );
}
