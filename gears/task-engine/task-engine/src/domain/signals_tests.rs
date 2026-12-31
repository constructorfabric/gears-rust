use std::time::Duration;

use uuid::Uuid;

use super::Signals;

#[tokio::test]
async fn a_signal_wakes_the_waiters_of_its_queue_only() {
    let signals = Signals::new();
    let busy = Uuid::now_v7();
    let idle = Uuid::now_v7();
    let busy_queue = signals.queue(busy);
    let idle_queue = signals.queue(idle);
    let woken = busy_queue.ready();
    let asleep = idle_queue.ready();
    tokio::pin!(woken);
    tokio::pin!(asleep);
    woken.as_mut().enable();
    asleep.as_mut().enable();

    signals.task_ready(busy);

    woken.await;
    assert_eq!(busy_queue.generation(), 1);
    // What the node knows about the other queue is still good.
    assert_eq!(idle_queue.generation(), 0);
    let waited = tokio::time::timeout(Duration::from_millis(20), asleep).await;
    assert!(waited.is_err(), "the idle queue was woken");
}

#[tokio::test]
async fn a_signal_without_a_known_queue_reaches_every_queue() {
    let signals = Signals::new();
    let first = signals.queue(Uuid::now_v7());
    let second = signals.queue(Uuid::now_v7());

    signals.any_ready();

    assert_eq!(first.generation(), 1);
    assert_eq!(second.generation(), 1);
}

#[tokio::test]
async fn stopping_wakes_a_waiter() {
    let signals = Signals::new();
    let stopped = signals.stopped();
    tokio::pin!(stopped);
    stopped.as_mut().enable();

    signals.stop();

    stopped.await;
    assert!(signals.stopping());
}

/// How many of the waits are over after a short time.
async fn woken(waits: &mut [std::pin::Pin<Box<tokio::sync::futures::Notified<'_>>>]) -> usize {
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut count = 0;
    for wait in waits.iter_mut() {
        let over =
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_ready()));
        if over.await {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn one_ready_task_wakes_one_parked_claim() {
    let signals = Signals::new();
    let id = Uuid::now_v7();
    let queue = signals.queue(id);
    let mut waits: Vec<_> = (0..5).map(|_| Box::pin(queue.ready())).collect();
    for wait in &mut waits {
        wait.as_mut().enable();
    }

    signals.task_ready(id);
    assert_eq!(woken(&mut waits).await, 1);

    // Two more tasks: two more claims, and the first is not counted twice.
    signals.task_ready(id);
    signals.task_ready(id);
    assert_eq!(woken(&mut waits[1..]).await, 2);
}

#[tokio::test]
async fn a_wake_up_is_passed_on_a_bounded_number_of_times() {
    let signals = Signals::new();
    let id = Uuid::now_v7();
    let queue = signals.queue(id);
    let mut waits: Vec<_> = (0..40).map(|_| Box::pin(queue.ready())).collect();
    for wait in &mut waits {
        wait.as_mut().enable();
    }

    signals.task_ready(id);
    // Each woken claim may not take the task and wakes the next one.
    for _ in 0..40 {
        queue.pass_on();
    }
    // The first claim, and 32 that the signal was passed on to. The other
    // claims stay parked: they look again on their timer.
    assert_eq!(woken(&mut waits).await, 33);

    // A new signal may be passed on again.
    drop(waits);
    let mut waits: Vec<_> = (0..3).map(|_| Box::pin(queue.ready())).collect();
    for wait in &mut waits {
        wait.as_mut().enable();
    }
    signals.task_ready(id);
    queue.pass_on();
    assert_eq!(woken(&mut waits).await, 2);
}

#[tokio::test]
async fn a_full_claim_wakes_the_next_one() {
    let signals = Signals::new();
    let queue = signals.queue(Uuid::now_v7());
    let mut waits: Vec<_> = (0..3).map(|_| Box::pin(queue.ready())).collect();
    for wait in &mut waits {
        wait.as_mut().enable();
    }

    queue.more();

    assert_eq!(woken(&mut waits).await, 1);
    // Nothing became ready: what the node knows is still good.
    assert_eq!(queue.generation(), 0);
}

#[tokio::test]
async fn a_signal_from_another_node_wakes_one_claim_and_is_not_sent_back() {
    let signals = Signals::new();
    let id = Uuid::now_v7();
    let queue = signals.queue(id);
    signals.relay_started();
    let mut waits: Vec<_> = (0..3).map(|_| Box::pin(queue.ready())).collect();
    for wait in &mut waits {
        wait.as_mut().enable();
    }

    signals.ready_elsewhere(id);

    assert_eq!(woken(&mut waits).await, 1);
    assert_eq!(queue.generation(), 1);
    assert!(signals.take_untold().is_empty());
}

#[tokio::test]
async fn local_signals_are_kept_for_the_relay_once_per_queue() {
    let signals = Signals::new();
    let (first, second) = (Uuid::now_v7(), Uuid::now_v7());

    // No relay: nothing is kept, so nothing grows.
    signals.task_ready(first);
    assert!(signals.take_untold().is_empty());

    signals.relay_started();
    for _ in 0..100 {
        signals.task_ready(first);
    }
    signals.task_ready(second);
    let mut untold = signals.take_untold();
    untold.sort();
    assert_eq!(untold, [first, second]);
    assert!(signals.take_untold().is_empty());

    signals.task_ready(first);
    signals.relay_stopped();
    assert!(signals.take_untold().is_empty());
}
