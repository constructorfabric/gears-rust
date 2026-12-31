//! P-D-288 through the gear itself: `init`, a broker that comes when it comes, `serve`.
//!
//! The broker is the event-broker gear in process, over the registry that admitted this gear's
//! manifest and under a policy with a tenant tree: it knows the topic and the event types only
//! because the gear declares them, and it takes an event only from a producer whose tenant reaches
//! the event's.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use crate::gear::BssProductsGear;
use crate::infra::broker::{
    APPROVAL_UNIT_SUBJECT_TYPE, ApprovalUnitDecided, ReferenceForceReleased, SKU_SUBJECT_TYPE,
    SkuChanged, SkuPublished, SkuRetired, TOPIC,
};
use crate::infra::events::{self, BrokerEvent, enqueue_typed};
use crate::test_support::{
    FlatInResolver, ROOT_TENANT, TestDsn, at, raw_i64, root_tenant_resolver, test_db_with,
    toolkit_dsn,
};
use event_broker::test_support::{EventBrokerHarness, Grant, PolicyAuthZ, Tenant};
use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
use event_broker_sdk::{GtsInstanceId, Sequence, api::EventBrokerApi};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tenant_resolver_sdk::PlatformTenantResolverApi;
use tokio_util::sync::CancellationToken;
use toolkit::contracts::RestApiCapability as _;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit::{Gear, GearCtx, HealthcheckStatus};
use toolkit_db::legacy::{DBProvider, TxConfig};
use toolkit_db::{ConnectOpts, DbError};
use toolkit_gts::GtsSchema as _;
use types_registry::testing::TestRegistry;
use uuid::Uuid;

/// The gear's producer, as a deployment grants it.
const PRODUCER: Uuid = uuid::uuid!("00000000-0000-0f01-0000-627373702d70");
/// The partitions the broker gives the topic.
const PARTITIONS: u32 = 8;
/// A bound far above what a delivery takes and below every idle period of the outbox.
const SOON: Duration = Duration::from_secs(20);
/// How long a test watches for an event that must not come.
const QUIET: Duration = Duration::from_millis(1500);

/// The gear's config section.
struct Config(Value);
impl toolkit::config::ConfigProvider for Config {
    fn get_gear_config(&self, _: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn manifest(gear: &dyn GtsPublicationCapability) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(&Config(json!({"config": {}})))
        .unwrap()
}

/// The event-broker gear in process, for a producer of `tenant`'s events. It knows what the
/// manifests it is started over declare.
async fn broker_over(tenant: Uuid, gears: &[&dyn GtsPublicationCapability]) -> EventBrokerHarness {
    let registry = TestRegistry::new(&["gts.cf.toolkit.authz.permission.v1~"])
        .await
        .unwrap();
    for gear in gears {
        registry.publish_manifest(&manifest(*gear)).await.unwrap();
    }
    let mut policy = PolicyAuthZ::new([
        Tenant::root(ROOT_TENANT),
        Tenant::child(tenant, ROOT_TENANT),
    ])
    .unwrap();
    for event_type in [
        SkuPublished::TYPE_ID,
        SkuChanged::TYPE_ID,
        SkuRetired::TYPE_ID,
        ApprovalUnitDecided::TYPE_ID,
        ReferenceForceReleased::TYPE_ID,
    ] {
        policy = policy.with_grant(Grant::new(PRODUCER, event_type, "produce"));
    }
    EventBrokerHarness::builder()
        .with_types_registry_client(registry.platform(), &[(TOPIC, PARTITIONS)])
        .with_policy_enforcer(authz_resolver_sdk::PolicyEnforcer::new(Arc::new(policy)))
        .build()
        .await
}

/// The broker of a deployment that runs this gear.
async fn broker_for(tenant: Uuid) -> EventBrokerHarness {
    broker_over(
        tenant,
        &[
            &event_broker::module::EventBrokerModule::default(),
            &BssProductsGear::default(),
        ],
    )
    .await
}

/// One running replica of the gear.
struct Replica {
    gear: Arc<BssProductsGear>,
    hub: Arc<toolkit::ClientHub>,
    ctx: GearCtx,
    cancel: CancellationToken,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}
impl Replica {
    /// Boot as the runtime does: `init`, then `serve`. No broker is in the hub.
    async fn boot(db: DBProvider<DbError>, tenant: Uuid, config: Value) -> Self {
        let hub = Arc::new(toolkit::ClientHub::new());
        hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(FlatInResolver {
            allowed: tenant,
        }));
        hub.register::<dyn PlatformTenantResolverApi>(Arc::new(root_tenant_resolver()));
        let gear = Arc::new(BssProductsGear::default());
        let cancel = CancellationToken::new();
        let ctx = GearCtx::new(
            "bss-products",
            Uuid::new_v4(),
            Arc::new(Config(json!({ "config": config }))),
            Arc::clone(&hub),
            cancel.clone(),
        )
        .with_db(db)
        .with_gts_publication_manifest_for_test(Arc::new(manifest(&*gear)));
        gear.init(&ctx).await.unwrap();
        let serving = tokio::spawn(Arc::clone(&gear).serve(cancel.clone()));
        Self {
            gear,
            hub,
            ctx,
            cancel,
            serving,
        }
    }
    /// What the event-broker gear does in its REST phase, after every `init`.
    fn register(&self, broker: &EventBrokerHarness) {
        self.hub.register::<dyn EventBrokerApi>(broker.broker());
    }
    fn state(&self) -> Arc<crate::api::rest::ApiState> {
        self.gear.state()
    }
    async fn bound(&self) {
        let start = std::time::Instant::now();
        while !self.state().sink.is_bound() {
            assert!(start.elapsed() < SOON, "the producer is not bound");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    /// Commit `event` in a transaction of the gear's, as a door does.
    async fn commit(&self, event: impl BrokerEvent + Clone + 'static, subject_type: &'static str) {
        let state = self.state();
        events::transaction::<(), DbError, _, _>(
            &state.db.db(),
            &state.sink,
            TxConfig::default(),
            |_| None,
            move |tx, outbox| {
                let event = event.clone();
                Box::pin(async move {
                    enqueue_typed(&outbox, tx, event, subject_type)
                        .await
                        .expect("the event is enqueued");
                    Ok(())
                })
            },
        )
        .await
        .unwrap();
    }
    /// Commit version `n` of a SKU of `tenant`.
    async fn change(&self, tenant: Uuid, n: i64) {
        self.commit(changed(tenant, n), SKU_SUBJECT_TYPE).await;
    }
    async fn stop(self) {
        self.cancel.cancel();
        self.serving.await.unwrap().unwrap();
    }
}

fn changed(tenant: Uuid, version: i64) -> SkuChanged {
    SkuChanged {
        tenant_id: tenant,
        sku_id: tenant,
        changed: vec!["gl_code".to_owned()],
        effective_from: at(9).date(),
        published_version: version,
        actor_ref: tenant,
    }
}

/// Another pool over the database at `dsn`: a second replica has connections of its own.
async fn pool(dsn: &TestDsn) -> DBProvider<DbError> {
    let db = toolkit_db::connect_db(
        &toolkit_dsn(dsn),
        ConnectOpts {
            max_conns: Some(4),
            min_conns: Some(1),
            ..ConnectOpts::default()
        },
    )
    .await
    .unwrap();
    DBProvider::new(db)
}

/// A database of the gear with room for the outbox's workers beside a transaction.
async fn database() -> (DBProvider<DbError>, Uuid, TestDsn) {
    let (db, _, tenant, dsn) = test_db_with(4).await;
    toolkit_db::migration_runner::run_migrations_for_testing(
        &db.db(),
        event_broker_sdk::producer_registration_migrations(),
    )
    .await
    .unwrap();
    (db, tenant, dsn)
}

/// Every event the broker holds on the topic, in the order of each partition.
async fn stored(broker: &EventBrokerHarness) -> Vec<event_broker_sdk::models::Event> {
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
        all.extend(events);
    }
    all
}
/// The SKU versions the broker holds, in its order, once it holds `enough` or `within` runs out.
async fn versions(broker: &EventBrokerHarness, enough: usize, within: Duration) -> Vec<i64> {
    let start = std::time::Instant::now();
    loop {
        let versions: Vec<i64> = stored(broker)
            .await
            .iter()
            .map(|event| {
                event.data.as_ref().unwrap()["publishedVersion"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        if versions.len() >= enough || start.elapsed() >= within {
            return versions;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// The refused passes the queue's processors have recorded.
async fn attempts(dsn: &str) -> i64 {
    raw_i64(
        dsn,
        "SELECT COALESCE(SUM(attempts), 0) AS v FROM bss_products_outbox_processor",
    )
    .await
}
/// The partitions that a processor works on now.
async fn leases(dsn: &str) -> i64 {
    raw_i64(
        dsn,
        "SELECT COUNT(*) AS v FROM bss_products_outbox_processor WHERE locked_by IS NOT NULL",
    )
    .await
}
async fn dead_letters(dsn: &str) -> i64 {
    raw_i64(
        dsn,
        "SELECT COUNT(*) AS v FROM bss_products_outbox_dead_letters",
    )
    .await
}

#[tokio::test]
async fn events_of_before_a_late_broker_are_delivered_first_and_once() {
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db, tenant, json!({})).await;
    for n in 1..=5 {
        gear.change(tenant, n).await;
    }
    assert!(!gear.state().sink.is_bound());

    let broker = broker_for(tenant).await;
    gear.register(&broker);
    // The acts go on while the producer is bound.
    for n in 6..=10 {
        gear.change(tenant, n).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gear.bound().await;
    for n in 11..=15 {
        gear.change(tenant, n).await;
    }

    let expected: Vec<i64> = (1..=15).collect();
    assert_eq!(versions(&broker, 15, SOON).await, expected);
    // Nothing follows: no event was sent twice.
    assert_eq!(versions(&broker, 16, QUIET).await, expected);
    assert_eq!(dead_letters(&dsn).await, 0);
    gear.stop().await;
}

#[tokio::test]
async fn a_gear_without_a_broker_keeps_every_event_for_the_next_start() {
    let (db, tenant, dsn) = database().await;
    // A runtime of its own, over connections of its own: it ends as a process does.
    let process = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let first = dsn.clone();
    let gear = process
        .spawn(async move { Replica::boot(pool(&first).await, tenant, json!({})).await })
        .await
        .unwrap();
    assert!(
        gear.gear.healthcheck(&gear.ctx).is_none(),
        "a deployment that does not require the broker is not judged by it"
    );
    for n in 1..=3 {
        gear.change(tenant, n).await;
    }
    // The processor tries, a second or more apart, and settles nothing. A try is counted when it
    // begins, and it is over when its lease is gone.
    let start = std::time::Instant::now();
    let tried = attempts(&dsn).await;
    while attempts(&dsn).await <= tried || leases(&dsn).await > 0 {
        assert!(start.elapsed() < SOON, "the holding processor does not run");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!gear.serving.is_finished(), "the gear goes on");
    // The process goes away between two tries, without a stop. Its threads are over when the
    // shutdown returns, so nothing of it tries again.
    tokio::task::spawn_blocking(move || process.shutdown_timeout(SOON))
        .await
        .unwrap();
    assert!(gear.serving.await.unwrap_err().is_cancelled());
    let tried = attempts(&dsn).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(attempts(&dsn).await, tried);
    assert_eq!(dead_letters(&dsn).await, 0);

    let next = Replica::boot(db, tenant, json!({})).await;
    let broker = broker_for(tenant).await;
    next.register(&broker);
    assert_eq!(versions(&broker, 3, SOON).await, [1, 2, 3]);
    next.stop().await;
}

/// A broker that is there but does not know the gear's types yet: its specification cache fills
/// after its client is registered. The rows wait; the SDK's processor would send them to the dead
/// letters.
#[tokio::test]
async fn a_broker_that_refuses_the_producer_is_asked_again() {
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db, tenant, json!({})).await;
    gear.change(tenant, 1).await;
    let unaware = broker_over(
        tenant,
        &[&event_broker::module::EventBrokerModule::default()],
    )
    .await;
    gear.register(&unaware);
    tokio::time::sleep(QUIET).await;
    assert!(!gear.state().sink.is_bound());
    gear.change(tenant, 2).await;
    // Gone, and back with what it lacked.
    gear.hub.remove::<dyn EventBrokerApi>();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let broker = broker_for(tenant).await;
    gear.register(&broker);

    assert_eq!(versions(&broker, 2, SOON).await, [1, 2]);
    assert_eq!(dead_letters(&dsn).await, 0);
    gear.stop().await;
}

#[tokio::test]
async fn a_required_broker_keeps_the_instance_not_ready_until_the_producer_is_bound() {
    let (db, tenant, _dsn) = database().await;
    let gear = Replica::boot(db, tenant, json!({"require_broker": true})).await;
    let readiness = gear
        .gear
        .healthcheck(&gear.ctx)
        .expect("require_broker is judged");
    let before = readiness.check().await;
    assert_eq!(before.status, HealthcheckStatus::Unhealthy);
    assert_eq!(before.code.as_deref(), Some("event-broker-unavailable"));

    let broker = broker_for(tenant).await;
    gear.register(&broker);
    gear.bound().await;
    assert_eq!(readiness.check().await.status, HealthcheckStatus::Healthy);
    gear.stop().await;
}

/// Two replicas over one database that find the broker at different times. Both write: each event
/// is delivered once, in the order of the commits.
///
/// A row that one replica sequences while the other holds the partition's lease waits for the next
/// row or for the idle poll, a minute; so the last event comes when one replica is left, and its
/// wake drains whatever waits.
#[tokio::test]
async fn replicas_that_bind_at_different_times_neither_lose_nor_reorder_nor_repeat() {
    let (db, tenant, dsn) = database().await;
    let first = Replica::boot(db, tenant, json!({})).await;
    let later = Replica::boot(pool(&dsn).await, tenant, json!({})).await;
    let broker = broker_for(tenant).await;
    let write = async |versions: std::ops::RangeInclusive<i64>| {
        for n in versions {
            let writer = if n % 2 == 0 { &first } else { &later };
            writer.change(tenant, n).await;
        }
    };
    write(1..=4).await;
    first.register(&broker);
    first.bound().await;
    write(5..=10).await;
    assert!(!later.state().sink.is_bound());
    later.register(&broker);
    later.bound().await;
    write(11..=14).await;

    later.stop().await;
    first.change(tenant, 15).await;

    let expected: Vec<i64> = (1..=15).collect();
    assert_eq!(versions(&broker, 15, SOON).await, expected);
    assert_eq!(versions(&broker, 16, QUIET).await, expected);
    assert_eq!(dead_letters(&dsn).await, 0);
    first.stop().await;
}

/// Each event type passes the schema the gear declares for it, from either arm of the sink: the
/// producer checks it at the enqueue, and the broker again at the publish.
#[tokio::test]
async fn every_event_type_passes_its_declared_schema_from_both_arms() {
    async fn one_of_each(gear: &Replica, tenant: Uuid) {
        let id = Uuid::new_v4();
        gear.commit(
            SkuPublished {
                tenant_id: tenant,
                sku_id: id,
                published_version: 1,
                actor_ref: id,
            },
            SKU_SUBJECT_TYPE,
        )
        .await;
        gear.change(tenant, 2).await;
        gear.commit(
            SkuRetired {
                tenant_id: tenant,
                sku_id: id,
                actor_ref: id,
            },
            SKU_SUBJECT_TYPE,
        )
        .await;
        gear.commit(
            ApprovalUnitDecided {
                tenant_id: tenant,
                unit_id: id,
                kind: "sku_publish".to_owned(),
                state: "approved".to_owned(),
                generation: 1,
                actors: vec![id],
            },
            APPROVAL_UNIT_SUBJECT_TYPE,
        )
        .await;
        gear.commit(
            ReferenceForceReleased {
                tenant_id: tenant,
                sku_id: id,
                reference_id: id,
                owner: "pricing".to_owned(),
                kind: "price_book_entry".to_owned(),
                ref_id: id,
                actor_ref: id,
                reason: "abandoned reservation".to_owned(),
            },
            SKU_SUBJECT_TYPE,
        )
        .await;
    }
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db, tenant, json!({})).await;
    one_of_each(&gear, tenant).await;
    let broker = broker_for(tenant).await;
    gear.register(&broker);
    gear.bound().await;
    one_of_each(&gear, tenant).await;

    let start = std::time::Instant::now();
    while stored(&broker).await.len() < 10 && start.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let types: Vec<String> = stored(&broker)
        .await
        .iter()
        .map(|event| event.event_type.to_string())
        .collect();
    let round = [
        SkuPublished::TYPE_ID,
        SkuChanged::TYPE_ID,
        SkuRetired::TYPE_ID,
        ApprovalUnitDecided::TYPE_ID,
        ReferenceForceReleased::TYPE_ID,
    ];
    assert_eq!(types, [round, round].concat());
    assert_eq!(dead_letters(&dsn).await, 0);
    gear.stop().await;
}
