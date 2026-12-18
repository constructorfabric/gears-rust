use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use event_broker_sdk::{
    AssignedPartition, ConsumerGroupId, ConsumerRuntimeEvent, ConsumerRuntimeListener,
    GtsInstanceId, Position, Sequence, SubscriptionId, gts_id,
};
use serde_json::{Value, json};
use toolkit::Healthcheck;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::{Uuid, uuid};

use super::{ReplicaId, TenantReadiness, WorkerReadiness};

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");
const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
const GROUP_A: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000001"));
const GROUP_B: ConsumerGroupId = ConsumerGroupId(uuid!("6b000000-0000-4000-8000-000000000002"));
const SUBSCRIPTION: SubscriptionId = SubscriptionId(uuid!("5a000000-0000-4000-8000-000000000001"));
const REPLICA: &str = "reports-worker-0";

/// How long a test waits on a tenant's join notifier. On the paused clock a
/// notifier holding a permit completes without the clock moving; one without
/// lets this wait run out.
const BOUND: Duration = Duration::from_secs(5);

/// Every event the crate's code logs in this test binary, with the thread
/// that logged it. One subscriber serves the whole process; each test reads
/// only its own thread's lines.
static LOGGED: Mutex<Vec<(ThreadId, Value)>> = Mutex::new(Vec::new());
static INSTALL: Once = Once::new();

/// Records each event's fields as one JSON object, a `Display` or `Debug`
/// field as its text; spans are ignored.
struct Capture;

struct Fields(BTreeMap<String, Value>);

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_owned(), json!(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), json!(value));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_owned(), json!(format!("{value:?}")));
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        let mut object = serde_json::Map::new();
        object.insert("level".to_owned(), json!(event.metadata().level().as_str()));
        object.extend(fields.0);
        LOGGED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((thread::current().id(), Value::Object(object)));
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

/// The lines this thread logged so far. The crate's other test modules read
/// their lines here too: a test binary has one global subscriber.
pub fn logged() -> Vec<Value> {
    INSTALL.call_once(|| {
        tracing::subscriber::set_global_default(Capture)
            .unwrap_or_else(|error| panic!("install the capture subscriber: {error}"));
    });
    let this = thread::current().id();
    LOGGED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(thread, _)| *thread == this)
        .map(|(_, line)| line.clone())
        .collect()
}

fn readiness() -> Arc<WorkerReadiness> {
    // Installs the subscriber before the first line is logged.
    logged();
    let replica = ReplicaId::try_new(REPLICA.to_owned())
        .unwrap_or_else(|error| panic!("a replica id: {error}"));
    Arc::new(WorkerReadiness::new(replica, vec![TENANT_A, TENANT_B]))
}

fn assigned(partitions: &[u32]) -> Vec<AssignedPartition> {
    partitions
        .iter()
        .map(|partition| AssignedPartition {
            topic: GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id"),
            partition: *partition,
        })
        .collect()
}

async fn joined(listener: &TenantReadiness, group: ConsumerGroupId, partitions: &[u32]) {
    let event = ConsumerRuntimeEvent::SubscriptionStarted {
        consumer_group: group,
        subscription: SUBSCRIPTION,
        assigned: assigned(partitions),
    };
    listener
        .on_consumer_event(&event)
        .await
        .unwrap_or_else(|error| panic!("the listener takes {event:?}: {error}"));
}

async fn reassigned(listener: &TenantReadiness, partitions: &[u32]) {
    let event = ConsumerRuntimeEvent::AssignmentChanged {
        subscription: SUBSCRIPTION,
        assigned: assigned(partitions),
    };
    listener
        .on_consumer_event(&event)
        .await
        .unwrap_or_else(|error| panic!("the listener takes {event:?}: {error}"));
}

async fn health(readiness: &WorkerReadiness) -> Value {
    serde_json::to_value(readiness.check().await)
        .unwrap_or_else(|error| panic!("the result serializes: {error}"))
}

fn unhealthy() -> Value {
    json!({ "status": "unhealthy", "message": "waiting for every tenant consumer to join" })
}

fn healthy() -> Value {
    json!({ "status": "healthy", "message": null })
}

fn joined_line(tenant: Uuid, group: ConsumerGroupId, partitions: &str) -> Value {
    json!({
        "level": "INFO",
        "message": "worker joined its group",
        "replica": REPLICA,
        "tenant": tenant.to_string(),
        "group": group.to_string(),
        "partitions": partitions,
    })
}

fn ready_line() -> Value {
    json!({
        "level": "INFO",
        "message": "worker ready: every tenant consumer joined",
        "replica": REPLICA,
        "tenants": format!("{TENANT_A}, {TENANT_B}"),
    })
}

#[tokio::test]
async fn a_worker_is_unhealthy_before_any_tenant_consumer_joined() {
    let readiness = readiness();

    assert_eq!(
        (health(&readiness).await, logged()),
        (unhealthy(), Vec::new())
    );
}

#[tokio::test]
async fn a_worker_with_one_of_two_tenant_consumers_joined_is_still_unhealthy() {
    let readiness = readiness();
    let listener_a = readiness.listener(TENANT_A, GROUP_A);

    joined(&listener_a, GROUP_A, &[3, 0, 1]).await;

    assert_eq!(
        (health(&readiness).await, logged()),
        (unhealthy(), vec![joined_line(TENANT_A, GROUP_A, "0, 1, 3")])
    );
}

#[tokio::test]
async fn a_worker_is_healthy_once_every_tenant_consumer_joined() {
    let readiness = readiness();
    let (listener_a, listener_b) = (
        readiness.listener(TENANT_A, GROUP_A),
        readiness.listener(TENANT_B, GROUP_B),
    );

    joined(&listener_b, GROUP_B, &[0, 1]).await;
    joined(&listener_a, GROUP_A, &[2]).await;

    assert_eq!(
        (health(&readiness).await, logged()),
        (
            healthy(),
            vec![
                joined_line(TENANT_B, GROUP_B, "0, 1"),
                joined_line(TENANT_A, GROUP_A, "2"),
                ready_line(),
            ]
        )
    );
}

#[tokio::test]
async fn the_ready_line_is_logged_once_even_when_a_tenant_joins_again() {
    let readiness = readiness();
    let (listener_a, listener_b) = (
        readiness.listener(TENANT_A, GROUP_A),
        readiness.listener(TENANT_B, GROUP_B),
    );

    joined(&listener_a, GROUP_A, &[0]).await;
    joined(&listener_b, GROUP_B, &[1]).await;
    joined(&listener_a, GROUP_A, &[0]).await;

    assert_eq!(
        (health(&readiness).await, logged()),
        (
            healthy(),
            vec![
                joined_line(TENANT_A, GROUP_A, "0"),
                joined_line(TENANT_B, GROUP_B, "1"),
                ready_line(),
                joined_line(TENANT_A, GROUP_A, "0"),
            ]
        )
    );
}

#[tokio::test]
async fn an_unchanged_assignment_logs_nothing_and_a_changed_one_logs_its_partitions() {
    let readiness = readiness();
    let listener_a = readiness.listener(TENANT_A, GROUP_A);
    joined(&listener_a, GROUP_A, &[0, 1]).await;

    reassigned(&listener_a, &[1, 0]).await;
    reassigned(&listener_a, &[1]).await;
    reassigned(&listener_a, &[1]).await;

    assert_eq!(
        logged(),
        vec![
            joined_line(TENANT_A, GROUP_A, "0, 1"),
            json!({
                "level": "INFO",
                "message": "partitions reassigned",
                "replica": REPLICA,
                "tenant": TENANT_A.to_string(),
                "group": GROUP_A.to_string(),
                "partitions": "1",
            }),
        ]
    );
}

#[tokio::test]
async fn an_offset_line_names_the_position_the_partition_resumes_from() {
    let readiness = readiness();
    let listener_a = readiness.listener(TENANT_A, GROUP_A);
    let sequence: Sequence =
        serde_json::from_value(json!(41)).unwrap_or_else(|error| panic!("a sequence: {error}"));
    let at = "2026-12-02T10:00:00Z"
        .parse()
        .unwrap_or_else(|error| panic!("an instant: {error}"));
    let positions = [
        Position::Earliest,
        Position::Latest,
        Position::Exact(sequence),
        Position::At(at),
    ];

    for (partition, position) in (0_u32..).zip(positions) {
        let event = ConsumerRuntimeEvent::OffsetLoaded {
            topic: GtsInstanceId::try_new(TOPIC).expect("a valid GTS instance id"),
            partition,
            position,
        };
        listener_a
            .on_consumer_event(&event)
            .await
            .unwrap_or_else(|error| panic!("the listener takes {event:?}: {error}"));
    }

    let line = |partition: u64, position: &str| {
        json!({
            "level": "INFO",
            "message": "resuming partition from the stored offset",
            "replica": REPLICA,
            "tenant": TENANT_A.to_string(),
            "partition": partition,
            "position": position,
        })
    };
    assert_eq!(
        logged(),
        vec![
            line(0, "earliest"),
            line(1, "latest"),
            line(2, "after 41"),
            line(3, "at 2026-12-02T10:00:00+00:00"),
        ]
    );
}

#[tokio::test]
async fn a_forgotten_tenant_is_unhealthy_and_its_next_join_logs_the_ready_line_again() {
    let readiness = readiness();
    let (listener_a, listener_b) = (
        readiness.listener(TENANT_A, GROUP_A),
        readiness.listener(TENANT_B, GROUP_B),
    );
    joined(&listener_a, GROUP_A, &[0]).await;
    joined(&listener_b, GROUP_B, &[1]).await;

    readiness.forget(TENANT_A);
    let forgotten = (
        readiness.has_joined(TENANT_A),
        readiness.has_joined(TENANT_B),
        health(&readiness).await,
    );
    // The partitions it was last seen with are forgotten too: the same
    // partitions are a change.
    reassigned(&listener_a, &[0]).await;
    joined(&listener_a, GROUP_A, &[0]).await;

    assert_eq!(
        (
            forgotten,
            readiness.has_joined(TENANT_A),
            health(&readiness).await,
            logged()
        ),
        (
            (false, true, unhealthy()),
            true,
            healthy(),
            vec![
                joined_line(TENANT_A, GROUP_A, "0"),
                joined_line(TENANT_B, GROUP_B, "1"),
                ready_line(),
                json!({
                    "level": "INFO",
                    "message": "partitions reassigned",
                    "replica": REPLICA,
                    "tenant": TENANT_A.to_string(),
                    "group": GROUP_A.to_string(),
                    "partitions": "0",
                }),
                joined_line(TENANT_A, GROUP_A, "0"),
                ready_line(),
            ]
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_join_recorded_before_the_wait_leaves_a_permit_on_its_tenant_notifier_only() {
    let readiness = readiness();
    let listener_a = readiness.listener(TENANT_A, GROUP_A);
    let (notifier_a, notifier_b) = (
        readiness.join_notifier(TENANT_A),
        readiness.join_notifier(TENANT_B),
    );

    joined(&listener_a, GROUP_A, &[0]).await;
    let woken_a = tokio::time::timeout(BOUND, notifier_a.notified())
        .await
        .is_ok();
    let woken_b = tokio::time::timeout(BOUND, notifier_b.notified())
        .await
        .is_ok();

    assert_eq!((woken_a, woken_b), (true, false));
}
