use std::sync::Arc;
use std::time::Duration;

use event_broker_sdk::{
    ConnectionDropReason, ConsumerGroupId, ConsumerRuntimeEvent, ConsumerRuntimeListener,
    SubscriptionId,
};
use tokio::sync::Notify;
use uuid::uuid;

use super::TenantWatch;

const GROUP: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000001"));
const SUBSCRIPTION: SubscriptionId = SubscriptionId(uuid!("5a000000-0000-4000-8000-000000000001"));

/// How long a test waits on the watch's wake notifier. On the paused clock a
/// notifier holding a permit completes without the clock moving; one without
/// lets this wait run out.
const BOUND: Duration = Duration::from_secs(5);

fn rejoining() -> ConsumerRuntimeEvent {
    ConsumerRuntimeEvent::SubscriptionRejoining {
        consumer_group: GROUP,
        previous_subscription: SUBSCRIPTION,
    }
}

fn terminated() -> ConsumerRuntimeEvent {
    ConsumerRuntimeEvent::SubscriptionTerminated {
        subscription: SUBSCRIPTION,
        reason: ConnectionDropReason::StreamTerminated,
    }
}

fn started() -> ConsumerRuntimeEvent {
    ConsumerRuntimeEvent::SubscriptionStarted {
        consumer_group: GROUP,
        subscription: SUBSCRIPTION,
        assigned: Vec::new(),
    }
}

/// Hands `event` to `watch` `times` times, as the consumer's slot does.
async fn send(watch: &TenantWatch, event: &ConsumerRuntimeEvent, times: usize) {
    for _ in 0..times {
        watch
            .on_consumer_event(event)
            .await
            .unwrap_or_else(|error| panic!("the watch takes {event:?}: {error}"));
    }
}

/// Whether `wake` holds a permit, which this takes.
async fn woken(wake: &Notify) -> bool {
    tokio::time::timeout(BOUND, wake.notified()).await.is_ok()
}

#[tokio::test(start_paused = true)]
async fn seven_rejoins_wake_nothing_and_the_eighth_wakes_once() {
    let wake = Arc::new(Notify::new());
    let watch = TenantWatch::new(Arc::clone(&wake));

    send(&watch, &rejoining(), 7).await;
    let after_seven = (woken(&wake).await, watch.rejoins());
    send(&watch, &rejoining(), 1).await;
    let after_eight = (woken(&wake).await, watch.rejoins());
    send(&watch, &rejoining(), 1).await;
    let after_nine = (woken(&wake).await, watch.rejoins());

    assert_eq!(
        (after_seven, after_eight, after_nine),
        ((false, 7), (true, 8), (false, 9))
    );
}

#[tokio::test(start_paused = true)]
async fn a_terminated_stream_starts_the_count_over() {
    let wake = Arc::new(Notify::new());
    let watch = TenantWatch::new(Arc::clone(&wake));

    send(&watch, &rejoining(), 7).await;
    send(&watch, &terminated(), 1).await;
    let after_terminated = watch.rejoins();
    send(&watch, &rejoining(), 7).await;

    assert_eq!(
        (after_terminated, woken(&wake).await, watch.rejoins()),
        (0, false, 7)
    );
}

#[tokio::test(start_paused = true)]
async fn a_subscription_started_does_not_start_the_count_over() {
    let wake = Arc::new(Notify::new());
    let watch = TenantWatch::new(Arc::clone(&wake));

    send(&watch, &rejoining(), 4).await;
    send(&watch, &started(), 1).await;
    send(&watch, &rejoining(), 4).await;

    assert_eq!((woken(&wake).await, watch.rejoins()), (true, 8));
}
