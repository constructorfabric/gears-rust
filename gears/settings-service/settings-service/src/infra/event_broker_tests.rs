#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use event_broker_sdk::models::EventType;
use event_broker_sdk::{
    Ack, ConsumerGroup, ConsumerGroupId, ConsumerGroupQuery, CreateConsumerGroupRequest,
    EventBrokerApi, EventBrokerError, EventV1, FrameStream, IngestOutcome, JoinRequest, Page,
    PartitionRange, ProducerCursors, ProducerId, ProducerMode, ResetScope, SeekPosition,
    SeekResult, Subscription, SubscriptionAssignment, SubscriptionId, Topic, TopicSegment,
};
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{Backoff, EventBrokerClient};
use crate::domain::activation::testing::{LogBuf, capture, logged};
use crate::domain::activation::{ActivationPairs, NotificationGateway};
use crate::domain::coherence::testing::CountingMetrics;
use crate::domain::coherence::{
    BroadcastContext, BroadcastGateway, BroadcastMetrics, BroadcastSink, ChangeOutcome,
    CoherencePublisher, PublishError, TenantKeys,
};
use crate::domain::error::DomainError;
use crate::domain::platform_scope::PlatformScope;
use crate::domain::resolution::scope_class;
use crate::infra::broadcast::build_broadcasts;
use crate::infra::event_schemas::CacheInvalidation;
use crate::infra::service_identity::service_principal;
use crate::test_support::event_broker_stubs::event_broker_impl;

// ---------------------------------------------------------------------------
// Doubles
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Mode {
    Accept,
    Refuse,
    Stall,
    /// Accept each publish after this long.
    Slow(Duration),
    /// Refuse each publish for a missing grant.
    Deny,
}

/// A broker that accepts, refuses or stalls every publish; the rest is refused.
struct ScriptedBroker {
    mode: Mutex<Mode>,
    published: Mutex<Vec<(SecurityContext, EventV1, Ack)>>,
}

impl ScriptedBroker {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            published: Mutex::new(Vec::new()),
        })
    }
}

fn unsupported() -> EventBrokerError {
    EventBrokerError::Internal("not supported by the scripted broker".to_owned())
}

event_broker_impl! {
    impl EventBrokerApi for ScriptedBroker {
        async fn publish(
            &self,
            ctx: &SecurityContext,
            event: &EventV1,
            ack: Ack,
        ) -> Result<IngestOutcome, EventBrokerError> {
            let mode = *self.mode.lock().unwrap();
            match mode {
                Mode::Refuse => return Err(unsupported()),
                Mode::Stall => std::future::pending::<()>().await,
                Mode::Slow(delay) => tokio::time::sleep(delay).await,
                Mode::Deny => {
                    return Err(EventBrokerError::Unauthorized {
                        detail: "no produce grant".to_owned(),
                    });
                }
                Mode::Accept => {}
            }
            self.published
                .lock()
                .unwrap()
                .push((ctx.clone(), event.clone(), ack));
            Ok(IngestOutcome::Accepted)
        }
    }
    unsupported: [
        register_producer, publish_batch, get_producer_cursors, reset_producer_chain,
        create_consumer_group, get_consumer_group, list_consumer_groups, delete_consumer_group,
        join, get_subscription, list_subscriptions, leave,
        stream, seek, list_topics, list_topic_segments,
        list_event_types,
    ]
}

/// A scope that fails a scripted number of times, then answers.
struct ScriptedScope {
    failures: AtomicUsize,
    asked: AtomicUsize,
    root: Uuid,
}

#[async_trait]
impl PlatformScope for ScriptedScope {
    async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let failed = self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if failed {
            Err(DomainError::Unavailable {
                detail: "tenant resolver down".to_owned(),
            })
        } else {
            Ok(self.root)
        }
    }
}

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

const ROOT: Uuid = Uuid::from_u128(0xa0);

struct Fixture {
    hub: Arc<ClientHub>,
    scope: Arc<ScriptedScope>,
    client: Arc<EventBrokerClient>,
}

fn fixture(scope_failures: usize, timeout: Duration) -> Fixture {
    let hub = Arc::new(ClientHub::new());
    let scope = Arc::new(ScriptedScope {
        failures: AtomicUsize::new(scope_failures),
        asked: AtomicUsize::new(0),
        root: ROOT,
    });
    let client = Arc::new(
        EventBrokerClient::new(
            Arc::clone(&hub),
            Arc::clone(&scope) as Arc<dyn PlatformScope>,
            timeout,
            Uuid::from_u128(0x1d),
        )
        .with_backoff(Backoff::with_steps(
            Duration::from_millis(1),
            Duration::from_millis(8),
        )),
    );
    Fixture { hub, scope, client }
}

fn plain() -> Fixture {
    fixture(0, Duration::from_secs(2))
}

fn plug(f: &Fixture, mode: Mode) -> Arc<ScriptedBroker> {
    let broker = ScriptedBroker::new(mode);
    f.hub
        .register::<dyn EventBrokerApi>(Arc::clone(&broker) as Arc<dyn EventBrokerApi>);
    broker
}

fn an_event() -> EventV1 {
    let ctx = BroadcastContext {
        root_tenant: ROOT,
        change_set_id: Uuid::from_u128(0xc5),
        trace_parent: None,
    };
    let touched = [TenantKeys {
        tenant: Uuid::from_u128(0x7e).to_string(),
        keys: vec!["acme.net.proxy".to_owned()],
    }];
    build_broadcasts(&touched, &ctx).remove(0)
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

#[tokio::test]
async fn init_state_is_nothing_resolved_and_nothing_asked() {
    let f = plain();
    assert!(f.client.broker().is_none());
    assert_eq!(f.client.root_tenant(), None);
    assert!(!f.client.state().root_tenant_known);
    assert_eq!(f.scope.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn no_broker_means_not_ready_and_nothing_is_asked() {
    let f = plain();
    assert!(!f.client.resolve_once(&CancellationToken::new()).await);
    assert_eq!(f.scope.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_first_resolution_learns_the_root_tenant() {
    let f = plain();
    plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);

    assert!(f.client.state().root_tenant_known);
    assert_eq!(f.client.root_tenant(), Some(ROOT));
    assert!(f.client.broker().is_some());
}

#[tokio::test]
async fn a_second_resolution_asks_nothing_again() {
    let f = plain();
    plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    assert_eq!(f.scope.asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unavailable_root_tenant_is_not_known_and_is_retried() {
    let f = fixture(1, Duration::from_secs(2));
    plug(&f, Mode::Accept);

    assert!(!f.client.resolve_once(&CancellationToken::new()).await);
    let state = f.client.state();
    assert!(!state.root_tenant_known);
    assert!(f.client.publishing_context().is_none());

    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    assert!(f.client.state().root_tenant_known);
    assert_eq!(f.scope.asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resolution_waits_for_the_broker_to_appear_and_stops_on_cancel() {
    let f = plain();
    let cancel = CancellationToken::new();
    let waiting = {
        let client = Arc::clone(&f.client);
        let cancel = cancel.clone();
        tokio::spawn(async move { client.resolve_until_ready(&cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished(), "idle while no broker is present");
    plug(&f, Mode::Accept);
    assert!(waiting.await.unwrap());

    let g = plain();
    let cancel = CancellationToken::new();
    let waiting = {
        let client = Arc::clone(&g.client);
        let cancel = cancel.clone();
        tokio::spawn(async move { client.resolve_until_ready(&cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    cancel.cancel();
    assert!(!waiting.await.unwrap());
}

// ---------------------------------------------------------------------------
// Backoff
// ---------------------------------------------------------------------------

#[test]
fn the_production_schedule_doubles_from_one_second_to_a_thirty_second_cap() {
    let mut backoff = Backoff::standard();
    let mut ceilings = Vec::new();
    for _ in 0..8 {
        let ceiling = backoff.ceiling();
        let wait = backoff.next();
        assert!(wait <= ceiling, "{wait:?} within {ceiling:?}");
        assert!(
            wait >= ceiling / 2,
            "{wait:?} not below half of {ceiling:?}"
        );
        ceilings.push(ceiling.as_secs());
    }
    assert_eq!(ceilings, [1, 2, 4, 8, 16, 30, 30, 30]);
}

#[test]
fn the_jitter_has_a_floor_at_half_the_ceiling_and_still_spreads() {
    let mut waits = Vec::new();
    for _ in 0..64 {
        let mut backoff = Backoff::standard();
        waits.push(backoff.next());
    }
    assert!(
        waits.iter().all(|w| *w >= Duration::from_millis(500)),
        "no wait is drawn below the floor"
    );
    assert!(waits.iter().all(|w| *w <= Duration::from_secs(1)));
    assert!(waits.iter().any(|w| *w < Duration::from_millis(750)));
    assert!(waits.iter().any(|w| *w > Duration::from_millis(750)));
}

#[test]
fn a_broker_that_ends_every_stream_at_once_is_retried_ever_more_slowly_up_to_the_cap() {
    // Nothing resets the schedule between cycles (no stream proves healthy),
    // so the successive waits' floors rise to half the cap and stay there: the
    // creation rate decays toward one per ~30 s, never a hot loop.
    let mut backoff = Backoff::standard();
    let mut floors = Vec::new();
    let mut total = Duration::ZERO;
    for _ in 0..10 {
        let ceiling = backoff.ceiling();
        let wait = backoff.next();
        assert!(wait >= ceiling / 2 && wait <= ceiling);
        floors.push((ceiling / 2).as_millis());
        total += wait;
    }
    assert_eq!(
        floors,
        [
            500, 1000, 2000, 4000, 8000, 15000, 15000, 15000, 15000, 15000
        ]
    );
    // Ten cycles take at least the sum of the floors: ~91 s, not ~5 s.
    assert!(total >= Duration::from_secs(90), "{total:?}");
}

#[test]
fn a_proven_stream_resets_the_schedule() {
    let mut backoff = Backoff::standard();
    backoff.next();
    backoff.next();
    backoff.reset();
    assert_eq!(backoff.ceiling(), Duration::from_secs(1));
}

#[tokio::test]
async fn a_wait_cycle_ends_early_when_cancelled() {
    let f = plain();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut slow = Backoff::standard();
    assert!(!EventBrokerClient::wait_cycle(&mut slow, &cancel).await);
    let mut fast = f.client.backoff();
    assert!(EventBrokerClient::wait_cycle(&mut fast, &CancellationToken::new()).await);
}

// ---------------------------------------------------------------------------
// Publishing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_accepted_publish_is_ok_and_carries_the_publishing_identity() {
    let f = plain();
    let broker = plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);

    let session = f.client.session().expect("a session");
    session.publish(an_event()).await.expect("accepted");

    let published = broker.published.lock().unwrap();
    assert_eq!(published.len(), 1);
    let ctx = &published[0].0;
    assert_eq!(ctx.subject_tenant_id(), ROOT);
    assert_eq!(ctx.subject_id(), service_principal());
    assert_eq!(ctx.token_scopes(), ["*".to_owned()]);
    assert!(ctx.subject_type().is_some());
    let body: CacheInvalidation =
        serde_json::from_value(published[0].1.data().cloned().unwrap()).unwrap();
    assert_eq!(body.changed_keys, ["acme.net.proxy"]);
    assert_eq!(
        published[0].2,
        Ack::Accepted,
        "a best-effort broadcast waits for the broker's admission, never for storage"
    );
}

#[tokio::test]
async fn the_publishing_context_names_the_root_tenant_once_known() {
    let f = plain();
    assert!(f.client.publishing_context().is_none());
    plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let ctx = f.client.publishing_context().expect("context");
    assert_eq!(ctx.subject_tenant_id(), ROOT);
    assert_eq!(ctx.token_scopes(), ["*".to_owned()]);
}

#[tokio::test]
async fn a_stalled_broker_times_out() {
    let f = fixture(0, Duration::from_millis(30));
    plug(&f, Mode::Stall);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let session = f.client.session().expect("a session");
    let err = session.publish(an_event()).await.unwrap_err();
    assert_eq!(err, PublishError::TimedOut);
}

#[tokio::test]
async fn a_refusing_broker_yields_refused_and_the_client_logs_no_value() {
    let f = plain();
    plug(&f, Mode::Refuse);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    // At `debug`, the level the client logs the refusal at: a capture at the
    // default `info` would hold no line of the client's to look for the key in.
    let buf = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish(),
    );
    let session = f.client.session().expect("a session");
    let err = session.publish(an_event()).await.unwrap_err();
    assert!(matches!(err, PublishError::Refused(ref r) if r.contains("not supported")));
    let log = logged(&buf);
    assert!(
        log.contains("event refused by the broker"),
        "the client's own refusal line is captured: {log}"
    );
    assert!(
        !log.contains("WARN"),
        "the client itself is quiet; the outcome warns once: {log}"
    );
    assert!(
        !log.contains("acme.net.proxy"),
        "no key or value in the log: {log}"
    );
}

#[tokio::test]
async fn without_a_broker_there_is_no_session() {
    let f = plain();
    assert!(f.client.session().is_none());
    assert!(BroadcastGateway::session(f.client.as_ref()).is_none());
}

#[tokio::test]
async fn a_session_has_no_publishing_context_before_the_root_tenant_is_known() {
    let f = fixture(1, Duration::from_secs(2));
    plug(&f, Mode::Accept);
    assert!(!f.client.resolve_once(&CancellationToken::new()).await);
    assert!(f.client.session().is_none());
}

#[tokio::test]
async fn a_broker_that_leaves_the_hub_after_the_session_is_a_refusal_on_the_held_handle() {
    let f = plain();
    let broker = plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);

    let session = f.client.session().expect("a session");
    f.hub.remove::<dyn EventBrokerApi>();
    assert!(f.client.broker().is_none(), "the hub no longer holds it");

    // The request keeps publishing through the handle it took: the broker
    // answers, and no false "no broker" is reported.
    session.publish(an_event()).await.expect("accepted");
    assert_eq!(broker.published.lock().unwrap().len(), 1);
    *broker.mode.lock().unwrap() = Mode::Refuse;
    let err = session.publish(an_event()).await.unwrap_err();
    assert!(
        matches!(err, PublishError::Refused(ref r) if r.contains("not supported")),
        "{err:?}"
    );
}

#[tokio::test]
async fn one_refused_publish_through_the_client_is_exactly_one_warn() {
    let f = plain();
    plug(&f, Mode::Refuse);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let metrics = Arc::new(CountingMetrics::default());
    let hook = CoherencePublisher::new(
        Arc::clone(&f.client) as Arc<dyn BroadcastGateway>,
        Arc::clone(&metrics) as Arc<dyn BroadcastMetrics>,
    );
    let (buf, _guard) = capture();
    // Two tenants: the first publish is refused, the second skipped.
    hook.publish_value_writes(
        [
            ChangeOutcome::value_write(
                "acme.net.proxy",
                Uuid::from_u128(1),
                scope_class::LOCAL,
                true,
            ),
            ChangeOutcome::value_write(
                "acme.net.proxy",
                Uuid::from_u128(2),
                scope_class::LOCAL,
                true,
            ),
        ],
        Uuid::from_u128(0xc5),
        &ActivationPairs::new(),
    )
    .await;
    assert_eq!(metrics.all(), ["failed", "skipped"]);
    let log = logged(&buf);
    assert_eq!(log.matches("WARN").count(), 1, "{log}");
    assert!(
        log.contains("not supported"),
        "the warn names the reason: {log}"
    );
}

// ---------------------------------------------------------------------------
// Cancellation of the awaited calls
// ---------------------------------------------------------------------------

/// A resolver that never answers.
struct HungScope;

#[async_trait]
impl PlatformScope for HungScope {
    async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        std::future::pending().await
    }
}

fn hung_client(scope: Arc<dyn PlatformScope>) -> (Arc<ClientHub>, Arc<EventBrokerClient>) {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn EventBrokerApi>(ScriptedBroker::new(Mode::Accept) as Arc<dyn EventBrokerApi>);
    let client = Arc::new(
        EventBrokerClient::new(
            Arc::clone(&hub),
            scope,
            Duration::from_secs(2),
            Uuid::from_u128(0x1d),
        )
        .with_backoff(Backoff::with_steps(
            Duration::from_millis(1),
            Duration::from_millis(8),
        )),
    );
    (hub, client)
}

async fn ends_within_when_cancelled(client: Arc<EventBrokerClient>) {
    let cancel = CancellationToken::new();
    let waiting = {
        let cancel = cancel.clone();
        tokio::spawn(async move { client.resolve_until_ready(&cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !waiting.is_finished(),
        "parked on the call that never answers"
    );
    cancel.cancel();
    let ready = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("the stop is not held by the call")
        .unwrap();
    assert!(!ready);
}

#[tokio::test]
async fn a_tenant_resolver_that_never_answers_does_not_hold_the_stop() {
    let (_hub, client) = hung_client(Arc::new(HungScope));
    ends_within_when_cancelled(client).await;
}

#[test]
fn the_group_alias_names_the_instance() {
    let f = plain();
    let alias = f.client.group_alias();
    assert_eq!(alias, format!("settings-service/{}", Uuid::from_u128(0x1d)));
    // The broker refuses a `client_agent` outside the User-Agent grammar at
    // group creation and at every join, so the alias is held to its validator.
    event_broker_sdk::validate::client_agent(&alias).expect("the broker admits the alias");
}

// ---------------------------------------------------------------------------
// The activation half
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_notification_gateway_reads_the_clients_state() {
    use crate::domain::activation::NotificationGateway;
    let f = plain();
    assert!(!NotificationGateway::broker_present(f.client.as_ref()));
    assert!(NotificationGateway::session(f.client.as_ref()).is_none());
    plug(&f, Mode::Accept);
    assert!(NotificationGateway::broker_present(f.client.as_ref()));
    // A session needs the root tenant too.
    assert!(NotificationGateway::session(f.client.as_ref()).is_none());
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    assert!(NotificationGateway::session(f.client.as_ref()).is_some());
    assert_eq!(
        NotificationGateway::root_tenant(f.client.as_ref()),
        Some(ROOT)
    );
}

#[tokio::test]
async fn a_notification_is_published_under_the_publishing_identity() {
    use crate::domain::activation::{NotifiedChange, SubscriberTenant};
    let f = plain();
    let broker = plug(&f, Mode::Accept);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let pair = SubscriberTenant {
        subscriber: "gear-x".to_owned(),
        tenant: Uuid::from_u128(0x7e).to_string(),
    };
    let built = crate::infra::broadcast::build_notifications(
        &pair,
        &[NotifiedChange {
            key: "acme.net.proxy".to_owned(),
            change_ref: Uuid::from_u128(1),
            tenant: pair.tenant.clone(),
        }],
        None,
    );
    let session = f.client.session().expect("a session");
    for notification in built {
        session.publish(notification.event).await.expect("accepted");
    }
    let published = broker.published.lock().unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].0.subject_id(), service_principal());
    assert_eq!(
        published[0].0.subject_tenant_id(),
        ROOT,
        "the broker path acts under the root tenant"
    );
}

#[tokio::test]
async fn a_stalled_notification_times_out_once_and_skips_the_requests_remaining_publishes() {
    use crate::domain::activation::testing::{
        FakeScanLock, InMemoryNotificationRepo, RecordingNotifyMetrics,
    };
    use crate::domain::activation::{
        ActivationNotifier, NotificationGateway, NotificationStore, NotifyMetrics, ScanLock,
    };
    // The publish timeout 50 ms, a broker that accepts nothing in time: two
    // pairs of one request cost one timeout.
    let f = fixture(0, Duration::from_millis(50));
    plug(&f, Mode::Stall);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let repo = InMemoryNotificationRepo::new();
    let (t1, t2) = (
        Uuid::from_u128(0xc1).to_string(),
        Uuid::from_u128(0xc2).to_string(),
    );
    repo.add("gear-x", &t1, "acme.net.proxy", Uuid::from_u128(1));
    repo.add("gear-x", &t2, "acme.net.proxy", Uuid::from_u128(2));
    let notifier = Arc::new(ActivationNotifier::new(
        Arc::clone(&repo) as Arc<dyn NotificationStore>,
        Arc::clone(&f.client) as Arc<dyn NotificationGateway>,
        Arc::new(FakeScanLock::default()) as Arc<dyn ScanLock>,
        Arc::new(RecordingNotifyMetrics::default()) as Arc<dyn NotifyMetrics>,
        Duration::from_secs(30),
    ));
    let metrics = Arc::new(CountingMetrics::default());
    let hook = CoherencePublisher::new(
        Arc::clone(&f.client) as Arc<dyn BroadcastGateway>,
        Arc::clone(&metrics) as Arc<dyn BroadcastMetrics>,
    )
    .with_notifier(notifier);
    let mut pairs = ActivationPairs::new();
    pairs.remember([
        crate::domain::activation::SubscriberTenant {
            subscriber: "gear-x".to_owned(),
            tenant: t1.clone(),
        },
        crate::domain::activation::SubscriberTenant {
            subscriber: "gear-x".to_owned(),
            tenant: t2.clone(),
        },
    ]);
    let (buf, _guard) = capture();

    let started = std::time::Instant::now();
    hook.publish_value_writes([], Uuid::from_u128(0xc5), &pairs)
        .await;

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the request paid one timeout, not one per pair"
    );
    let log = logged(&buf);
    assert_eq!(log.matches("WARN").count(), 1, "one warn: {log}");
    assert!(log.contains(&t1) && !log.contains(&t2), "{log}");
    assert_eq!(
        repo.row("gear-x", &t1, "acme.net.proxy")
            .unwrap()
            .last_notified,
        None
    );
    assert_eq!(
        repo.row("gear-x", &t2, "acme.net.proxy")
            .unwrap()
            .last_notified,
        None
    );
}

// ---------------------------------------------------------------------------
// The request's publish budget and the failure memory
// ---------------------------------------------------------------------------

/// A hook over the client and the counter of its broadcast results.
fn hook(f: &Fixture) -> (CoherencePublisher, Arc<CountingMetrics>) {
    let metrics = Arc::new(CountingMetrics::default());
    let hook = CoherencePublisher::new(
        Arc::clone(&f.client) as Arc<dyn BroadcastGateway>,
        Arc::clone(&metrics) as Arc<dyn BroadcastMetrics>,
    );
    (hook, metrics)
}

/// One request that wrote one local key at each of `tenants` tenants: one
/// broadcast per tenant.
async fn request(hook: &CoherencePublisher, tenants: u128) {
    hook.publish_value_writes(
        (1..=tenants).map(|t| {
            ChangeOutcome::value_write(
                "acme.net.proxy",
                Uuid::from_u128(t),
                scope_class::LOCAL,
                true,
            )
        }),
        Uuid::from_u128(0xc5),
        &ActivationPairs::new(),
    )
    .await;
}

fn published(broker: &ScriptedBroker) -> usize {
    broker.published.lock().unwrap().len()
}

#[tokio::test(start_paused = true)]
async fn a_broker_accepting_each_publish_just_inside_the_timeout_costs_the_request_one_budget() {
    // Each publish is accepted 1.5 s in, inside the 2 s timeout: bounded per
    // publish only, four tenants would hold the request for 6 s.
    let f = fixture(0, Duration::from_secs(2));
    let broker = plug(&f, Mode::Slow(Duration::from_millis(1500)));
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let (hook, metrics) = hook(&f);

    let started = tokio::time::Instant::now();
    request(&hook, 4).await;

    assert_eq!(
        started.elapsed(),
        Duration::from_secs(2),
        "the phase ends at the budget"
    );
    assert_eq!(
        metrics.all(),
        ["sent", "skipped", "skipped", "skipped"],
        "the publish in flight at the budget is cut, not failed; the rest are skipped"
    );
    assert_eq!(published(&broker), 1);
    assert!(
        f.client.session().is_some(),
        "a request that ran out of its budget mutes nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn the_budget_covers_the_notifications_on_the_same_session_and_an_exhausted_session_attempts_nothing()
 {
    let f = fixture(0, Duration::from_secs(2));
    let broker = plug(&f, Mode::Slow(Duration::from_millis(1500)));
    assert!(f.client.resolve_once(&CancellationToken::new()).await);

    let session = f.client.session().expect("a session");
    assert!(!session.exhausted());
    session
        .publish(an_event())
        .await
        .expect("accepted at 1.5 s");
    assert_eq!(
        session.publish(an_event()).await.unwrap_err(),
        PublishError::BudgetSpent,
        "cut at the budget, 0.5 s later, not at its own 2 s, after an accepted publish"
    );
    assert!(session.exhausted());
    assert_eq!(published(&broker), 1);

    // The delivery loop's session has no budget across its publishes and
    // ignores the request path's failure memory.
    *broker.mode.lock().unwrap() = Mode::Accept;
    let delivery = NotificationGateway::session(f.client.as_ref()).expect("a delivery session");
    assert!(!delivery.exhausted());
    delivery.publish(an_event()).await.expect("accepted");
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_publish_mutes_the_next_requests_for_the_cooling_window_only() {
    let f = fixture(0, Duration::from_secs(2));
    let broker = plug(&f, Mode::Stall);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let (hook, metrics) = hook(&f);

    request(&hook, 2).await;
    assert_eq!(metrics.all(), ["failed", "skipped"]);

    // The broker is well again, but within the window nothing is attempted.
    *broker.mode.lock().unwrap() = Mode::Accept;
    tokio::time::advance(super::FAILURE_COOLING.saturating_sub(Duration::from_millis(1))).await;
    let started = tokio::time::Instant::now();
    request(&hook, 2).await;
    assert_eq!(started.elapsed(), Duration::ZERO, "no wait at all");
    assert_eq!(metrics.all()[2..], ["skipped", "skipped"]);
    assert!(f.client.session().is_none());
    assert_eq!(published(&broker), 0);

    // After it, the request path publishes again.
    tokio::time::advance(Duration::from_millis(1)).await;
    request(&hook, 2).await;
    assert_eq!(metrics.all()[4..], ["sent", "sent"]);
    assert_eq!(published(&broker), 2);
}

#[tokio::test(start_paused = true)]
async fn a_broker_side_refusal_mutes_the_next_request_and_a_refused_grant_does_not() {
    let f = fixture(0, Duration::from_secs(2));
    let broker = plug(&f, Mode::Deny);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let (hook, metrics) = hook(&f);

    // A missing grant recurs whatever the broker's health: not remembered.
    request(&hook, 1).await;
    *broker.mode.lock().unwrap() = Mode::Accept;
    request(&hook, 1).await;
    assert_eq!(metrics.all(), ["failed", "sent"]);

    // A broker-side failure is.
    *broker.mode.lock().unwrap() = Mode::Refuse;
    request(&hook, 1).await;
    *broker.mode.lock().unwrap() = Mode::Accept;
    request(&hook, 1).await;
    assert_eq!(metrics.all()[2..], ["failed", "skipped"]);
}

#[tokio::test(start_paused = true)]
async fn a_healthy_broker_over_the_request_budget_counts_the_cut_publish_skipped_and_mutes_nothing()
{
    // Each publish is accepted 150 ms in, far inside its own 2 s timeout; the
    // request touched 25 tenants, more than one budget holds. The publish in
    // flight at the budget is the request's running out of time, not the
    // broker's failing.
    let f = fixture(0, Duration::from_secs(2));
    let broker = plug(&f, Mode::Slow(Duration::from_millis(150)));
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let (hook, metrics) = hook(&f);
    let (buf, _guard) = capture();

    let started = tokio::time::Instant::now();
    request(&hook, 25).await;

    assert_eq!(started.elapsed(), Duration::from_secs(2), "one budget");
    let all = metrics.all();
    assert_eq!(all[..13], ["sent"; 13], "{all:?}");
    assert_eq!(all[13..], ["skipped"; 12], "the cut one too: {all:?}");
    assert_eq!(published(&broker), 13);
    let log = logged(&buf);
    assert!(
        !log.contains("broadcast dropped"),
        "no broker failure is reported: {log}"
    );

    // The next request publishes at once: no cooling window was started.
    assert!(
        f.client.session().is_some(),
        "the request path is not muted"
    );
    request(&hook, 1).await;
    assert_eq!(metrics.all()[25..], ["sent"]);
}

#[tokio::test(start_paused = true)]
async fn a_publish_that_exceeds_its_own_timeout_still_mutes_the_request_path() {
    let f = fixture(0, Duration::from_secs(2));
    plug(&f, Mode::Stall);
    assert!(f.client.resolve_once(&CancellationToken::new()).await);

    let session = f.client.session().expect("a session");
    let started = tokio::time::Instant::now();
    assert_eq!(
        session.publish(an_event()).await.unwrap_err(),
        PublishError::TimedOut
    );
    assert_eq!(started.elapsed(), Duration::from_secs(2), "its own timeout");
    assert!(f.client.session().is_none(), "the cooling window runs");
}

#[tokio::test(start_paused = true)]
async fn a_healthy_broker_is_untouched_by_the_budget_and_the_memory() {
    let f = plain();
    let broker = plug(&f, Mode::Slow(Duration::from_millis(100)));
    assert!(f.client.resolve_once(&CancellationToken::new()).await);
    let (hook, metrics) = hook(&f);

    for _ in 0..3 {
        request(&hook, 5).await;
    }

    assert_eq!(metrics.all(), ["sent"; 15]);
    assert_eq!(published(&broker), 15);
}

// ---------------------------------------------------------------------------
// Domain events
// ---------------------------------------------------------------------------

mod domain_events {
    use super::*;
    use crate::domain::ports::{ChangePublisher, ValueEvent};
    use crate::infra::domain_events::{
        BrokerChangePublisher, DomainEventDelivery, STOP_DRAIN, build_domain_event,
    };
    use settings_service_sdk::gts::{
        DECLARATION_REGISTERED_EVENT_TYPE, DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA,
        SECRET_USED_EVENT_TYPE, VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
    };

    const TENANT: Uuid = Uuid::from_u128(0x7e);
    const KEY: &str = "gts.cf.core.settings.setting_type.v1~acme.settings.net.proxy.v1~";

    /// A value type whose value is a map keyed by whatever the caller writes.
    const QUOTA_BY_ADDRESS: &str = "gts.acme.demo.values.quota_by_address.v1~";

    /// A change at [`TENANT`] by an actor of that tenant.
    fn changed() -> ValueEvent {
        ValueEvent::Changed {
            key: KEY.to_owned(),
            tenant_id: TENANT,
            actor: "admin-1".to_owned(),
            actor_tenant: TENANT,
            change_set_id: Uuid::from_u128(0xc5),
        }
    }

    /// A refusal at [`TENANT`] for an actor of that tenant.
    fn failed() -> ValueEvent {
        ValueEvent::ChangeFailed {
            key: KEY.to_owned(),
            tenant_id: TENANT,
            actor: "admin-1".to_owned(),
            actor_tenant: TENANT,
            reason: "validation:value:value_schema".to_owned(),
            change_set_id: Uuid::from_u128(0xc5),
        }
    }

    /// The time an event of these tests was raised at.
    fn raised_at() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    /// A fixture whose broker is plugged and whose root tenant is known.
    async fn ready(mode: Mode) -> (Fixture, Arc<ScriptedBroker>) {
        let f = plain();
        let broker = plug(&f, mode);
        assert!(f.client.resolve_once(&CancellationToken::new()).await);
        (f, broker)
    }

    /// The delivery of a stopping gear: what is queued is published, then the
    /// task ends.
    async fn stop(delivery: DomainEventDelivery) {
        let cancel = CancellationToken::new();
        cancel.cancel();
        delivery.run(cancel).await;
    }

    fn types(broker: &ScriptedBroker) -> Vec<String> {
        let published = broker.published.lock().unwrap();
        published
            .iter()
            .map(|(_, event, _)| event.event_type().to_string())
            .collect()
    }

    #[test]
    fn a_value_event_is_published_under_its_tenant_about_its_key() {
        let event = build_domain_event(&changed(), ROOT, raised_at()).unwrap();
        assert_eq!(*event.event_type(), VALUE_CHANGED_EVENT_TYPE);
        assert_eq!(event.subject_tenant(), TENANT);
        assert_eq!(event.subject(), KEY);
        assert_eq!(*event.subject_type(), DECLARATION_SCHEMA);
        assert_eq!(event.occurred_at(), raised_at());
        assert_eq!(
            event.data().cloned(),
            Some(serde_json::json!({
                "key": KEY,
                "tenant": TENANT.to_string(),
                "actor": "admin-1",
                "change_set_id": Uuid::from_u128(0xc5),
            }))
        );
    }

    #[test]
    fn a_declaration_event_is_published_under_the_root_tenant() {
        let retired = ValueEvent::DeclarationRetired {
            key: KEY.to_owned(),
            actor: "acme-gear".to_owned(),
        };
        let event = build_domain_event(&retired, ROOT, raised_at()).unwrap();
        assert_eq!(*event.event_type(), DECLARATION_RETIRED_EVENT_TYPE);
        assert_eq!(event.subject_tenant(), ROOT);
        assert_eq!(
            event.data().cloned(),
            Some(serde_json::json!({ "key": KEY, "actor": "acme-gear" }))
        );
    }

    #[test]
    fn a_failure_and_a_secret_use_carry_their_reason_and_service_never_a_value() {
        let event = build_domain_event(&failed(), ROOT, raised_at()).unwrap();
        assert_eq!(*event.event_type(), VALUE_CHANGE_FAILED_EVENT_TYPE);
        assert_eq!(event.subject_tenant(), TENANT);
        assert_eq!(
            event.data().cloned(),
            Some(serde_json::json!({
                "key": KEY,
                "tenant": TENANT.to_string(),
                "actor": "admin-1",
                "reason": "validation:value:value_schema",
                "change_set_id": Uuid::from_u128(0xc5),
            }))
        );
        let used = ValueEvent::SecretUsed {
            key: KEY.to_owned(),
            tenant_id: TENANT,
            resolving_service: "svc-1".to_owned(),
            request_id: "rec-1".to_owned(),
        };
        let event = build_domain_event(&used, ROOT, raised_at()).unwrap();
        assert_eq!(*event.event_type(), SECRET_USED_EVENT_TYPE);
        let data = event.data().cloned().unwrap();
        let mut names: Vec<_> = data.as_object().unwrap().keys().cloned().collect();
        names.sort_unstable();
        assert_eq!(names, ["key", "request_id", "resolving_service", "tenant"]);
    }

    /// The upward disclosure boundary at the event: an actor who acted from
    /// another tenant than the event's — an ancestor's administrator writing
    /// below — is not named to the readers of that tenant's events.
    #[test]
    fn an_actor_from_another_tenant_is_withheld_from_both_value_events() {
        let from_above = [
            ValueEvent::Changed {
                key: KEY.to_owned(),
                tenant_id: TENANT,
                actor: "root-admin".to_owned(),
                actor_tenant: ROOT,
                change_set_id: Uuid::from_u128(0xc5),
            },
            ValueEvent::ChangeFailed {
                key: KEY.to_owned(),
                tenant_id: TENANT,
                actor: "root-admin".to_owned(),
                actor_tenant: ROOT,
                reason: "not_authorized".to_owned(),
                change_set_id: Uuid::from_u128(0xc5),
            },
        ];
        for raised in from_above {
            let event = build_domain_event(&raised, ROOT, raised_at()).unwrap();
            assert_eq!(event.subject_tenant(), TENANT);
            let data = event.data().cloned().unwrap();
            assert_eq!(data.get("actor"), None, "{data}");
            assert_eq!(data["actor_withheld"], true, "{data}");
            let wire = serde_json::to_string(&event).unwrap();
            assert!(!wire.contains("root-admin"), "{wire}");
            assert!(!wire.contains(&ROOT.to_string()), "{wire}");
        }
        // Named at its own tenant, with no flag.
        let own = build_domain_event(&changed(), ROOT, raised_at()).unwrap();
        let data = own.data().cloned().unwrap();
        assert_eq!(data["actor"], "admin-1");
        assert_eq!(data.get("actor_withheld"), None, "{data}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_event_is_published_by_the_delivery_under_the_publishing_identity() {
        let (f, broker) = ready(Mode::Accept).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        let cancel = CancellationToken::new();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        publisher.publish(changed()).await;
        // Queued, not published: the publisher called nothing.
        assert!(broker.published.lock().unwrap().is_empty());
        tokio::time::sleep(Duration::from_millis(1)).await;
        {
            let sent = broker.published.lock().unwrap();
            assert_eq!(sent.len(), 1);
            let (ctx, event, ack) = &sent[0];
            assert_eq!(ctx.subject_id(), service_principal());
            assert_eq!(*event.event_type(), VALUE_CHANGED_EVENT_TYPE);
            assert_eq!(*ack, Ack::Accepted);
        }
        cancel.cancel();
        running.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_broker_costs_the_publisher_nothing_and_the_events_arrive_in_order() {
        // Each publish is accepted 1.9 s in, inside the 2 s timeout: awaited
        // by the changes, twenty of them would hold their request for 38 s.
        let (f, broker) = ready(Mode::Slow(Duration::from_millis(1900))).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        let cancel = CancellationToken::new();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        let started = tokio::time::Instant::now();
        for turn in 0..20 {
            publisher
                .publish(if turn % 2 == 0 { changed() } else { failed() })
                .await;
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        tokio::time::sleep(Duration::from_secs(39)).await;
        let expected: Vec<String> = (0..20)
            .map(|turn| {
                if turn % 2 == 0 {
                    VALUE_CHANGED_EVENT_TYPE.to_owned()
                } else {
                    VALUE_CHANGE_FAILED_EVENT_TYPE.to_owned()
                }
            })
            .collect();
        assert_eq!(types(&broker), expected);
        cancel.cancel();
        running.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_broker_fails_each_event_and_never_mutes_the_request_path() {
        let (f, broker) = ready(Mode::Stall).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        let cancel = CancellationToken::new();
        let (buf, _guard): (LogBuf, _) = capture();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        publisher.publish(changed()).await;
        publisher.publish(failed()).await;
        // Two timeouts of 2 s each, one after the other.
        tokio::time::sleep(Duration::from_millis(4100)).await;
        let log = logged(&buf);
        let warned = log
            .lines()
            .filter(|l| l.contains(" WARN ") && l.contains("domain event not published"))
            .count();
        assert_eq!(warned, 2, "{log}");
        assert!(broker.published.lock().unwrap().is_empty());
        // The cache broadcast of the next request is not muted by them.
        assert!(f.client.session().is_some());
        cancel.cancel();
        running.await.unwrap();
    }

    #[tokio::test]
    async fn a_full_queue_drops_the_newest_event_with_one_warn() {
        let (f, broker) = ready(Mode::Accept).await;
        let (publisher, delivery) = BrokerChangePublisher::with_capacity(Arc::clone(&f.client), 1);
        let (buf, _guard): (LogBuf, _) = capture();
        publisher.publish(changed()).await;
        publisher.publish(failed()).await;
        let log = logged(&buf);
        let warned: Vec<&str> = log.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warned.len(), 1, "{log}");
        assert!(warned[0].contains("domain event dropped"), "{log}");
        assert!(warned[0].contains("value_change_failed"), "{log}");
        stop(delivery).await;
        assert_eq!(types(&broker), [VALUE_CHANGED_EVENT_TYPE]);
    }

    /// A batch entry may be refused with a key no envelope can carry as its
    /// `subject`. Its event could never be published, so it is refused when
    /// raised: with one place in the queue, the event raised after it still
    /// has that place.
    #[tokio::test]
    async fn an_event_whose_key_cannot_be_the_subject_takes_no_place_in_the_queue() {
        for key in [
            String::new(),
            " ".repeat(1025),
            "\u{43a}\u{43b}\u{44e}\u{447}".to_owned(),
        ] {
            let (f, broker) = ready(Mode::Accept).await;
            let (publisher, delivery) =
                BrokerChangePublisher::with_capacity(Arc::clone(&f.client), 1);
            let (buf, _guard): (LogBuf, _) = capture();
            publisher
                .publish(ValueEvent::ChangeFailed {
                    key,
                    tenant_id: TENANT,
                    actor: "admin-1".to_owned(),
                    actor_tenant: TENANT,
                    reason: "validation:key:key_format".to_owned(),
                    change_set_id: Uuid::from_u128(0xc5),
                })
                .await;
            publisher.publish(changed()).await;
            let log = logged(&buf);
            let warned: Vec<&str> = log.lines().filter(|l| l.contains(" WARN ")).collect();
            assert_eq!(warned.len(), 1, "{log}");
            assert!(warned[0].contains("its key cannot be the subject"), "{log}");
            assert!(warned[0].contains("value_change_failed"), "{log}");
            stop(delivery).await;
            assert_eq!(types(&broker), [VALUE_CHANGED_EVENT_TYPE]);
        }
    }

    /// What init raises — a declaration a gear published as a type — is raised
    /// before the gear serves and so before the root tenant is known. It waits
    /// for it and is published then, under the root tenant, stamped with the
    /// time it was raised at.
    #[tokio::test(start_paused = true)]
    async fn an_event_raised_before_the_root_tenant_is_known_waits_for_it() {
        let f = plain();
        let broker = plug(&f, Mode::Accept);
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        publisher
            .publish(ValueEvent::DeclarationRegistered {
                key: KEY.to_owned(),
                actor: "acme-gear".to_owned(),
            })
            .await;
        publisher.publish(changed()).await;
        let raised_by = chrono::Utc::now();
        let cancel = CancellationToken::new();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(broker.published.lock().unwrap().is_empty(), "nothing yet");

        assert!(f.client.resolve_once(&CancellationToken::new()).await);
        tokio::time::sleep(Duration::from_millis(1)).await;
        {
            let sent = broker.published.lock().unwrap();
            let seen: Vec<(String, Uuid)> = sent
                .iter()
                .map(|(_, event, _)| (event.event_type().to_string(), event.subject_tenant()))
                .collect();
            assert_eq!(
                seen,
                [
                    (DECLARATION_REGISTERED_EVENT_TYPE.to_owned(), ROOT),
                    (VALUE_CHANGED_EVENT_TYPE.to_owned(), TENANT),
                ]
            );
            assert!(
                sent.iter()
                    .all(|(_, event, _)| event.occurred_at() <= raised_by)
            );
        }
        cancel.cancel();
        running.await.unwrap();
    }

    /// A stop that finds the root tenant still unknown waits for nothing: the
    /// event in hand and the ones behind it are counted and left.
    #[tokio::test(start_paused = true)]
    async fn a_stop_before_the_root_tenant_is_known_counts_what_waited() {
        let f = plain();
        let broker = plug(&f, Mode::Accept);
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        for _ in 0..3 {
            publisher.publish(changed()).await;
        }
        let cancel = CancellationToken::new();
        let (buf, _guard): (LogBuf, _) = capture();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let started = tokio::time::Instant::now();
        cancel.cancel();
        running.await.unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(broker.published.lock().unwrap().is_empty());
        let log = logged(&buf);
        let warned: Vec<&str> = log.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warned.len(), 1, "{log}");
        assert!(warned[0].contains("left unpublished at the stop"), "{log}");
        assert!(warned[0].contains("left=3"), "{log}");
    }

    /// With no broker in the hub nothing waits for a root tenant nobody will
    /// resolve: each event is taken and dropped, so the queue never fills.
    #[tokio::test(start_paused = true)]
    async fn with_no_broker_an_event_is_dropped_without_waiting_for_the_root_tenant() {
        let f = plain();
        let (publisher, delivery) = BrokerChangePublisher::with_capacity(Arc::clone(&f.client), 1);
        let cancel = CancellationToken::new();
        let (buf, _guard): (LogBuf, _) = capture();
        let running = tokio::spawn(delivery.run(cancel.clone()));
        for _ in 0..3 {
            publisher.publish(changed()).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        cancel.cancel();
        running.await.unwrap();
        let log = logged(&buf);
        assert!(!log.contains(" WARN "), "{log}");
    }

    #[tokio::test]
    async fn an_event_queued_while_the_hub_holds_no_broker_is_dropped_quietly() {
        let f = plain();
        let broker = plug(&f, Mode::Accept);
        assert!(f.client.resolve_once(&CancellationToken::new()).await);
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        publisher.publish(changed()).await;
        f.hub.remove::<dyn EventBrokerApi>();
        let (buf, _guard): (LogBuf, _) = capture();
        stop(delivery).await;
        assert!(broker.published.lock().unwrap().is_empty());
        let log = logged(&buf);
        assert!(!log.contains(" WARN "), "{log}");
    }

    #[tokio::test]
    async fn a_refused_event_is_one_warn_and_never_a_failure() {
        let (f, _broker) = ready(Mode::Deny).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        let (buf, _guard): (LogBuf, _) = capture();
        publisher.publish(changed()).await;
        stop(delivery).await;
        let log = logged(&buf);
        let warned: Vec<&str> = log.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warned.len(), 1, "{log}");
        assert!(warned[0].contains("domain event not published"), "{log}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopping_gear_publishes_what_is_queued_within_the_drain_and_counts_the_rest() {
        // Accepted 0.9 s in: two fit the 2 s drain, the third is cut by it and
        // the fourth never starts.
        let (f, broker) = ready(Mode::Slow(Duration::from_millis(900))).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        for _ in 0..4 {
            publisher.publish(changed()).await;
        }
        let (buf, _guard): (LogBuf, _) = capture();
        let started = tokio::time::Instant::now();
        stop(delivery).await;
        assert_eq!(started.elapsed(), STOP_DRAIN);
        assert_eq!(broker.published.lock().unwrap().len(), 2);
        let log = logged(&buf);
        let warned: Vec<&str> = log.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warned.len(), 1, "{log}");
        assert!(warned[0].contains("left unpublished at the stop"), "{log}");
        assert!(warned[0].contains("left=2"), "{log}");
        // The publisher outlives the delivery: a late event is dropped quietly.
        publisher.publish(changed()).await;
        assert!(!logged(&buf).contains("domain event dropped"));
    }

    // -----------------------------------------------------------------------
    // A refusal never enters a tenant the caller only named
    // -----------------------------------------------------------------------

    /// The write path over the broker publisher, for a caller at tenant `c`
    /// of the harness tree; `a` is its sibling.
    struct RefusalRig {
        broker: Arc<ScriptedBroker>,
        delivery: DomainEventDelivery,
        base: crate::test_support::ResolutionHarness,
        coordinator: crate::infra::value_writes::WriteCoordinator,
        actor: crate::domain::writes::WriteActor,
    }

    async fn refusal_rig(step_up: crate::test_support::FixedStepUp) -> RefusalRig {
        use crate::domain::ports::{SecretManager, SecurityMetrics, WriteMetrics};
        use crate::domain::resolution::scope_class;
        use crate::infra::storage::audit_store::AuditStore;
        use crate::test_support::{
            BOOL, RecordingSecrets, RecordingSecurityMetrics, RecordingWriteMetrics,
            ResolutionHarness, resolution_catalogue,
        };

        let (f, broker) = ready(Mode::Accept).await;
        let (publisher, delivery) = BrokerChangePublisher::new(Arc::clone(&f.client));
        let base = ResolutionHarness::new().await;
        base.declare_typed(
            "flag",
            scope_class::CASCADING,
            serde_json::json!(false),
            BOOL,
            "public",
        )
        .await;
        base.declare_typed(
            "quotas",
            scope_class::CASCADING,
            serde_json::json!({}),
            QUOTA_BY_ADDRESS,
            "public",
        )
        .await;
        let writer = Arc::new(crate::domain::writes::ValueWriter::new(
            crate::infra::storage::value_repo::ValueRepo,
            Arc::clone(&base.resolver),
            Arc::new(crate::infra::type_validator::GtsTypeValidator::new(
                resolution_catalogue().with_type(
                    QUOTA_BY_ADDRESS,
                    serde_json::json!({
                        "$id": format!("gts://{QUOTA_BY_ADDRESS}"),
                        "type": "object",
                        "additionalProperties": { "type": "integer" }
                    }),
                ),
            )),
            AuditStore::default(),
            Arc::new(step_up),
            Arc::new(RecordingSecrets::default()) as Arc<dyn SecretManager>,
            crate::infra::storage::pending_secret_repo::PendingSecretRepo,
            Arc::new(publisher) as Arc<dyn ChangePublisher>,
            Arc::new(RecordingWriteMetrics::default()) as Arc<dyn WriteMetrics>,
        ));
        let coordinator = crate::infra::value_writes::WriteCoordinator::new(
            Arc::clone(&base.db),
            writer,
            AuditStore::new(
                Arc::new(RecordingSecurityMetrics::default()) as Arc<dyn SecurityMetrics>
            ),
        );
        let actor = crate::domain::writes::WriteActor {
            ctx: SecurityContext::builder()
                .subject_id(Uuid::new_v4())
                .subject_tenant_id(base.tree.c)
                .subject_type(crate::domain::stepup::USER_SUBJECT_TYPE)
                .build()
                .expect("context"),
            request_id: "req".to_owned(),
            step_up_token: Some(secrecy::SecretString::from("token".to_owned())),
            visibility: crate::domain::category::DomainVisibility::Unrestricted,
        };
        RefusalRig {
            broker,
            delivery,
            base,
            coordinator,
            actor,
        }
    }

    /// Deliver what the refusal queued, then: nothing was published under the
    /// named tenant `a`, and the one `value_change_failed` is the caller's.
    async fn assert_the_refusal_stayed_with_the_caller(rig: RefusalRig) {
        let (a, c) = (rig.base.tree.a, rig.base.tree.c);
        stop(rig.delivery).await;
        let sent = rig.broker.published.lock().unwrap();
        let entered: Vec<String> = sent
            .iter()
            .filter(|(_, event, _)| event.subject_tenant() == a)
            .map(|(_, event, _)| event.event_type().to_string())
            .collect();
        assert!(
            entered.is_empty(),
            "a refusal for a tenant the caller only named entered that tenant: {entered:?}"
        );
        let failed: Vec<Uuid> = sent
            .iter()
            .filter(|(_, event, _)| *event.event_type() == VALUE_CHANGE_FAILED_EVENT_TYPE)
            .map(|(_, event, _)| event.subject_tenant())
            .collect();
        assert_eq!(failed, vec![c], "the refusal belongs to the caller");
    }

    /// A change the gate refuses for a tenant the caller only named must never
    /// publish its failure into that tenant's stream: the gate refused before
    /// the target was authorised, so the named tenant is not the subject of
    /// the refusal. `c` is a sibling of `a`.
    #[tokio::test]
    async fn a_gate_refusal_never_enters_the_tenant_the_caller_only_named() {
        use crate::domain::stepup::StepUpRefusal;
        use crate::test_support::FixedStepUp;

        let rig = refusal_rig(FixedStepUp::refusing(StepUpRefusal::NotConfigured)).await;
        let refused = rig
            .coordinator
            .change(
                &rig.actor,
                &rig.base.key("flag"),
                Some(rig.base.tree.a),
                crate::domain::writes::Change::Set(serde_json::json!(true)),
                Some("absent"),
                crate::domain::ports::StepUpOperation::Set,
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::Unauthorized { .. })),
            "{refused:?}"
        );
        assert_the_refusal_stayed_with_the_caller(rig).await;
    }

    /// The same refusal in a batch: the entry names a tenant outside the
    /// caller's subtree, the gate refuses it, and the entry's failure must not
    /// be published under that tenant either.
    #[tokio::test]
    async fn a_batch_gate_refusal_never_enters_the_tenant_the_caller_only_named() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let outcome = rig
            .coordinator
            .batch(
                &rig.actor,
                vec![crate::infra::value_writes::BatchChange {
                    key: rig.base.key("flag"),
                    tenant: Some(rig.base.tree.a),
                    op: Some("set".to_owned()),
                    value: Some(serde_json::json!(true)),
                    if_match: Some("absent".to_owned()),
                }],
            )
            .await
            .expect("a batch answers per entry");
        assert!(
            matches!(
                outcome.results.first(),
                Some(Err(DomainError::Unauthorized { .. }))
            ),
            "{:?}",
            outcome.results
        );
        assert_the_refusal_stayed_with_the_caller(rig).await;
    }

    /// An entry the surface refused before it was a change carries the tenant
    /// the request body named; that refusal must not enter a tenant the caller
    /// only named either.
    #[tokio::test]
    async fn a_batch_surface_refusal_never_enters_the_tenant_the_caller_only_named() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let outcome = rig
            .coordinator
            .batch_entries(
                &rig.actor,
                vec![Err(crate::infra::value_writes::RefusedEntry {
                    key: "flag".to_owned(),
                    tenant: Some(rig.base.tree.a),
                    error: DomainError::Validation {
                        field: "value".to_owned(),
                        code: crate::field::VALUE_TYPE_MALFORMED,
                        message: "type_malformed".to_owned(),
                    },
                })],
            )
            .await
            .expect("a batch answers per entry");
        assert!(
            matches!(
                outcome.results.first(),
                Some(Err(DomainError::Validation { .. }))
            ),
            "{:?}",
            outcome.results
        );
        assert_the_refusal_stayed_with_the_caller(rig).await;
    }

    /// A clone whose target the gate refuses: the target is one the caller
    /// only named.
    #[tokio::test]
    async fn a_clone_target_refusal_never_enters_the_tenant_the_caller_only_named() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let (a, c) = (rig.base.tree.a, rig.base.tree.c);
        let refused = rig
            .coordinator
            .clone_value(
                &rig.actor,
                &rig.base.key("flag"),
                Some(c),
                Some(a),
                Some("absent"),
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::Unauthorized { .. })),
            "{refused:?}"
        );
        assert_the_refusal_stayed_with_the_caller(rig).await;
    }

    /// A clone whose source the read helper refuses, before any gate runs: the
    /// target is one the caller only named.
    #[tokio::test]
    async fn a_clone_source_refusal_never_enters_the_tenant_the_caller_only_named() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let a = rig.base.tree.a;
        let refused = rig
            .coordinator
            .clone_value(
                &rig.actor,
                &rig.base.key("flag"),
                Some(a),
                Some(a),
                Some("absent"),
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::Unauthorized { .. })),
            "{refused:?}"
        );
        assert_the_refusal_stayed_with_the_caller(rig).await;
    }

    /// The other side of the predicate: a refusal for a descendant the caller
    /// has authority over is still the descendant's.
    #[tokio::test]
    async fn a_refusal_for_a_tenant_the_caller_has_authority_over_is_published_there() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let tree = &rig.base.tree;
        let (root, below) = (tree.root, tree.c);
        let above = crate::domain::writes::WriteActor {
            ctx: SecurityContext::builder()
                .subject_id(Uuid::new_v4())
                .subject_tenant_id(root)
                .subject_type(crate::domain::stepup::USER_SUBJECT_TYPE)
                .build()
                .expect("context"),
            ..rig.actor
        };
        let outcome = rig
            .coordinator
            .batch_entries(
                &above,
                vec![Err(crate::infra::value_writes::RefusedEntry {
                    key: "flag".to_owned(),
                    tenant: Some(below),
                    error: DomainError::Validation {
                        field: "value".to_owned(),
                        code: crate::field::VALUE_TYPE_MALFORMED,
                        message: "type_malformed".to_owned(),
                    },
                })],
            )
            .await
            .expect("a batch answers per entry");
        assert!(matches!(
            outcome.results.first(),
            Some(Err(DomainError::Validation { .. }))
        ));
        stop(rig.delivery).await;
        let sent = rig.broker.published.lock().unwrap();
        let failed: Vec<Uuid> = sent
            .iter()
            .filter(|(_, event, _)| *event.event_type() == VALUE_CHANGE_FAILED_EVENT_TYPE)
            .map(|(_, event, _)| event.subject_tenant())
            .collect();
        assert_eq!(failed, vec![below]);
    }

    // -----------------------------------------------------------------------
    // The reason of a refusal names no part of the submitted value
    // -----------------------------------------------------------------------

    /// A validation failure is positioned by a path into the value, and the
    /// segments of that path are the keys the caller wrote: for a map keyed by
    /// an address, the address. The response tells the caller where its value
    /// failed; the event says only which member of the request and which rule.
    #[tokio::test]
    async fn a_refused_map_entry_never_puts_its_key_into_the_event() {
        let rig = refusal_rig(crate::test_support::FixedStepUp::verified()).await;
        let refused = rig
            .coordinator
            .change(
                &rig.actor,
                &rig.base.key("quotas"),
                None,
                crate::domain::writes::Change::Set(serde_json::json!({
                    "alice@example.com": "not a number",
                })),
                Some("absent"),
                crate::domain::ports::StepUpOperation::Set,
            )
            .await;
        // The caller is told where: the path names the key it wrote.
        match &refused {
            Err(DomainError::Validation { field, .. }) => {
                assert_eq!(field, "value/alice@example.com");
            }
            other => panic!("a validation refusal expected, got {other:?}"),
        }
        stop(rig.delivery).await;
        let sent = rig.broker.published.lock().unwrap();
        let [(_, event, _)] = sent.as_slice() else {
            panic!("one event expected, got {}", sent.len());
        };
        assert_eq!(*event.event_type(), VALUE_CHANGE_FAILED_EVENT_TYPE);
        assert_eq!(
            event.data().unwrap()["reason"],
            format!("validation:value:{}", crate::field::VALUE_SCHEMA)
        );
        let wire = serde_json::to_string(event).unwrap();
        assert!(!wire.contains("alice"), "{wire}");
        assert!(!wire.contains("example.com"), "{wire}");
        assert!(!wire.contains("not a number"), "{wire}");
    }
}
