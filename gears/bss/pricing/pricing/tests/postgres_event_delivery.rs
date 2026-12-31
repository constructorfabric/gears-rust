//! D-576 on native Postgres, where writers run side by side: the producer is bound while a
//! transaction of the gear is open, and while two replicas write. `src/infra/delivery_tests.rs`
//! holds the rest through the gear itself, on `SQLite`, which admits one writer at a time.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod pg_support;
use bss_pricing::{
    api::rest::authoring::AuthoringState,
    infra::{
        delivery::doubles::root_tenant_resolver,
        events::{self, PLAN_SUBJECT_TYPE, PlanRevisionPublished, TOPIC},
    },
    module::BssPricingGear,
};
use event_broker::test_support::EventBrokerHarness;
use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
use event_broker_sdk::{GtsInstanceId, Sequence, api::EventBrokerApi};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::Notify;
use toolkit::gts_publication::GtsPublicationCapability;
use toolkit_db::legacy::{DBProvider, TxConfig};
use toolkit_db::{ConnectOpts, DbError};
use types_registry::testing::TestRegistry;
use uuid::Uuid;

/// The partitions the broker gives the topic.
const PARTITIONS: u32 = 8;
/// A bound far above what a delivery takes and below every idle period of the outbox.
const SOON: Duration = Duration::from_secs(20);

/// Neither gear needs configuration to publish its event contract.
struct NoConfig;
impl toolkit::ConfigProvider for NoConfig {
    fn get_gear_config(&self, _: &str) -> Option<&serde_json::Value> {
        None
    }
}

/// The event-broker gear in process, over a registry that admitted what this gear declares.
async fn broker() -> EventBrokerHarness {
    let registry = TestRegistry::new(&["gts.cf.toolkit.authz.permission.v1~"])
        .await
        .unwrap();
    let gears: [&dyn GtsPublicationCapability; 2] = [
        &event_broker::module::EventBrokerModule::default(),
        &BssPricingGear::default(),
    ];
    for gear in gears {
        let manifest = gear.descriptor().build_gts_manifest(&NoConfig).unwrap();
        registry.publish_manifest(&manifest).await.unwrap();
    }
    EventBrokerHarness::builder()
        .with_types_registry_client(registry.platform(), &[(TOPIC, PARTITIONS)])
        .build()
        .await
}

/// One replica of the gear's state over `pg`, with a pool of its own.
async fn replica(pg: &pg_support::Pg) -> Arc<AuthoringState> {
    let db = toolkit_db::connect_db(
        &pg.url(true),
        ConnectOpts {
            max_conns: Some(8),
            min_conns: Some(1),
            ..ConnectOpts::default()
        },
    )
    .await
    .unwrap();
    let hub = Arc::new(toolkit::ClientHub::new());
    hub.register::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>(Arc::new(
        root_tenant_resolver(),
    ));
    Arc::new(AuthoringState::new(DBProvider::new(db), hub).await.unwrap())
}

/// Commit revision `rev_no` of a plan of `tenant`. The transaction tells `written` once the event is
/// written, and commits after `go`.
async fn publish(
    state: &AuthoringState,
    tenant: Uuid,
    rev_no: i32,
    gate: Option<(Arc<Notify>, Arc<Notify>)>,
) {
    events::transaction::<(), DbError, _, _>(
        &state.db.db(),
        &state.outbox,
        TxConfig::default(),
        |_| None,
        move |tx, outbox| {
            let gate = gate.clone();
            Box::pin(async move {
                let event = PlanRevisionPublished {
                    tenant_id: tenant,
                    plan_id: tenant,
                    revision_id: tenant,
                    rev_no,
                    book_id: tenant,
                    superseded_revision_id: None,
                    unit_id: tenant,
                    actor_ref: tenant,
                };
                let now = time::OffsetDateTime::now_utc();
                events::enqueue(&outbox, tx, &event, PLAN_SUBJECT_TYPE, now)
                    .await
                    .expect("the event is enqueued");
                if let Some((written, go)) = gate {
                    written.notify_one();
                    go.notified().await;
                }
                Ok(())
            })
        },
    )
    .await
    .unwrap();
}

/// The `(tenant, revision)` pairs the broker holds, each partition in its order, once it holds
/// `enough` or [`SOON`] runs out, and a second later, when nothing may have followed.
async fn delivered(broker: &EventBrokerHarness, enough: usize) -> Vec<(Uuid, i64)> {
    async fn stored(broker: &EventBrokerHarness) -> Vec<(Uuid, i64)> {
        let mut all = Vec::new();
        for partition in 0..PARTITIONS {
            let at = TopicPartition::new(
                GtsInstanceId::try_new(TOPIC).unwrap(),
                Partition::new(partition),
            );
            let events = broker
                .backend()
                .read(&at, Sequence::NONE, 1024, Wait::No)
                .await
                .unwrap();
            all.extend(events.into_iter().map(|event| {
                let rev_no = event.data.unwrap()["revNo"].as_i64().unwrap();
                (event.subject_tenant, rev_no)
            }));
        }
        all
    }
    let start = std::time::Instant::now();
    while stored(broker).await.len() < enough && start.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    stored(broker).await
}

/// The transaction began on the interim arm and commits after the producer is bound, into the
/// queue the producer drains. The outbox moves no row past an open writer of the partition, so
/// its event keeps its place before the ones the bound producer wrote meanwhile.
#[tokio::test]
#[ignore = "needs the Postgres harness"]
async fn a_transaction_open_while_the_producer_is_bound_keeps_its_event_and_its_place() {
    let pg = pg_support::Pg::applied().await;
    let state = replica(&pg).await;
    let tenant = Uuid::new_v4();
    let (written, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let open = tokio::spawn({
        let (state, gate) = (state.clone(), (written.clone(), go.clone()));
        async move { publish(&state, tenant, 1, Some(gate)).await }
    });
    written.notified().await;

    let broker = broker().await;
    state.hub.register::<dyn EventBrokerApi>(broker.broker());
    assert!(state.delivery.try_bind().await.unwrap());
    publish(&state, tenant, 2, None).await;
    assert_eq!(
        delivered(&broker, 0).await,
        [],
        "nothing passes the open transaction"
    );
    go.notify_one();
    open.await.unwrap();
    publish(&state, tenant, 3, None).await;

    assert_eq!(
        delivered(&broker, 3).await,
        [(tenant, 1), (tenant, 2), (tenant, 3)]
    );
    state.delivery.stop().await;
}

/// Two replicas write for three tenants each while they bind one after the other. Each event is
/// delivered once, and each tenant's in the order of its commits.
#[tokio::test]
#[ignore = "needs the Postgres harness"]
async fn two_replicas_that_write_while_they_bind_deliver_each_event_once_and_in_order() {
    const EACH: i32 = 40;
    let pg = pg_support::Pg::applied().await;
    let replicas = [replica(&pg).await, replica(&pg).await];
    let broker = broker().await;
    let mut tenants = Vec::new();
    let mut writers = Vec::new();
    for state in &replicas {
        for _ in 0..3 {
            let (state, tenant) = (state.clone(), Uuid::new_v4());
            tenants.push(tenant);
            writers.push(tokio::spawn(async move {
                for rev_no in 1..=EACH {
                    publish(&state, tenant, rev_no, None).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }));
        }
    }
    for state in &replicas {
        tokio::time::sleep(Duration::from_millis(100)).await;
        state.hub.register::<dyn EventBrokerApi>(broker.broker());
        assert!(state.delivery.try_bind().await.unwrap());
    }
    for writer in writers {
        writer.await.unwrap();
    }
    // One replica is left, and one more event wakes the partition: a row one replica sequences
    // while the other holds the lease would wait for the idle poll.
    let [first, last] = replicas;
    first.delivery.stop().await;
    let final_tenant = Uuid::new_v4();
    publish(&last, final_tenant, 1, None).await;

    let total = tenants.len() * usize::try_from(EACH).unwrap() + 1;
    let mut by_tenant: BTreeMap<Uuid, Vec<i64>> = BTreeMap::new();
    for (tenant, rev_no) in delivered(&broker, total).await {
        by_tenant.entry(tenant).or_default().push(rev_no);
    }
    let expected: Vec<i64> = (1..=i64::from(EACH)).collect();
    for tenant in tenants {
        assert_eq!(by_tenant.remove(&tenant).unwrap_or_default(), expected);
    }
    assert_eq!(by_tenant, BTreeMap::from([(final_tenant, vec![1])]));
    last.delivery.stop().await;
}
