//! D-576 through the gear itself: `init`, a broker that comes when it comes, `serve`.
//!
//! The broker is the event-broker gear in process, over the registry that admitted this gear's
//! manifest and under a policy with a tenant tree: it knows the topic and the event types only
//! because the gear declares them, and it takes an event only from a producer whose tenant reaches
//! the event's.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::doubles::{ROOT_TENANT, root_tenant_resolver};
use crate::infra::events::{
    self, APPROVAL_UNIT_SUBJECT_TYPE, ApprovalUnitDecided, BrokerEvent, PLAN_SUBJECT_TYPE,
    PRICE_BOOK_SUBJECT_TYPE, PlanRevisionPublished, PricesPublished, PublishedPrice, TOPIC,
};
use crate::infra::reference_events::{
    PLAN_ITEM_SUBJECT_TYPE, PRICE_BOOK_ENTRY_SUBJECT_TYPE, PlanReferenceLost,
    PriceBookEntryReferenceLost,
};
use crate::module::BssPricingGear;
use crate::test_support::TestDsn;
use event_broker::test_support::{EventBrokerHarness, Grant, PolicyAuthZ, Tenant};
use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
use event_broker_sdk::{GtsInstanceId, Sequence, api::EventBrokerApi};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tenant_resolver_sdk::PlatformTenantResolverApi;
use tokio_util::sync::CancellationToken;
use toolkit::contracts::DatabaseCapability as _;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit::{Gear, GearCtx};
use toolkit_db::legacy::{DBProvider, TxConfig};
use toolkit_db::{ConnectOpts, DbError};
use toolkit_gts::GtsSchema as _;
use types_registry::testing::TestRegistry;
use uuid::Uuid;

/// The partitions the broker gives the topic.
const PARTITIONS: u32 = 8;
/// A bound far above what a delivery takes and below every idle period of the outbox.
const SOON: Duration = Duration::from_secs(20);
/// How long a test watches for an event that must not come.
const QUIET: Duration = Duration::from_millis(1500);
const EVENT_TYPES: [&str; 5] = [
    PricesPublished::TYPE_ID,
    PlanRevisionPublished::TYPE_ID,
    ApprovalUnitDecided::TYPE_ID,
    PriceBookEntryReferenceLost::TYPE_ID,
    PlanReferenceLost::TYPE_ID,
];

/// The gear's config section.
struct Config(Value);
impl toolkit::config::ConfigProvider for Config {
    fn get_gear_config(&self, _: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

/// A PDP that is there and never asked: the tests write events, not doors.
struct Unasked;
#[async_trait::async_trait]
impl authz_resolver_sdk::AuthZResolverApi for Unasked {
    async fn evaluate(
        &self,
        _: toolkit_security::PlatformSecurityContext,
        _: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("no door is asked")
    }
    async fn evaluate_batch(
        &self,
        _: toolkit_security::PlatformSecurityContext,
        _: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("no door is asked")
    }
}

fn manifest(gear: &dyn GtsPublicationCapability) -> GtsManifest {
    // No section: the settings types, which need their owner's base, are not published.
    struct NoConfig;
    impl toolkit::config::ConfigProvider for NoConfig {
        fn get_gear_config(&self, _: &str) -> Option<&Value> {
            None
        }
    }
    gear.descriptor().build_gts_manifest(&NoConfig).unwrap()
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
    for event_type in EVENT_TYPES {
        policy = policy.with_grant(Grant::new(
            bss_products_sdk::PRICING_SYSTEM_ACTOR,
            event_type,
            "produce",
        ));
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
            &BssPricingGear::default(),
        ],
    )
    .await
}

/// One running replica of the gear.
struct Replica {
    gear: Arc<BssPricingGear>,
    hub: Arc<toolkit::ClientHub>,
    cancel: CancellationToken,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}
impl Replica {
    /// Boot as the runtime does: `init`, then `serve`. No broker is in the hub.
    async fn boot(db: DBProvider<DbError>) -> Self {
        let hub = Arc::new(toolkit::ClientHub::new());
        hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(Unasked));
        hub.register::<dyn PlatformTenantResolverApi>(Arc::new(root_tenant_resolver()));
        let gear = Arc::new(BssPricingGear::default());
        let cancel = CancellationToken::new();
        let ctx = GearCtx::new(
            "bss-pricing",
            Uuid::new_v4(),
            Arc::new(Config(json!({"config": {}}))),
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
            cancel,
            serving,
        }
    }
    /// What the event-broker gear does in its REST phase, after every `init`.
    fn register(&self, broker: &EventBrokerHarness) {
        self.hub.register::<dyn EventBrokerApi>(broker.broker());
    }
    fn is_bound(&self) -> bool {
        self.gear.state().outbox.is_bound()
    }
    async fn bound(&self) {
        let start = std::time::Instant::now();
        while !self.is_bound() {
            assert!(start.elapsed() < SOON, "the producer is not bound");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    /// Commit `event` in a transaction of the gear's, as a door does.
    async fn commit(&self, event: impl BrokerEvent + Clone + 'static, subject_type: &'static str) {
        let state = self.gear.state();
        events::transaction::<(), DbError, _, _>(
            &state.db.db(),
            &state.outbox,
            TxConfig::default(),
            |_| None,
            move |tx, outbox| {
                let event = event.clone();
                Box::pin(async move {
                    let now = time::OffsetDateTime::now_utc();
                    events::enqueue(&outbox, tx, &event, subject_type, now)
                        .await
                        .expect("the event is enqueued");
                    Ok(())
                })
            },
        )
        .await
        .unwrap();
    }
    /// Commit revision `n` of a plan of `tenant`.
    async fn publish(&self, tenant: Uuid, n: i32) {
        self.commit(revision(tenant, n), PLAN_SUBJECT_TYPE).await;
    }
    async fn stop(self) {
        self.cancel.cancel();
        self.serving.await.unwrap().unwrap();
    }
}

fn revision(tenant: Uuid, rev_no: i32) -> PlanRevisionPublished {
    PlanRevisionPublished {
        tenant_id: tenant,
        plan_id: tenant,
        revision_id: tenant,
        rev_no,
        book_id: tenant,
        superseded_revision_id: None,
        unit_id: tenant,
        actor_ref: tenant,
    }
}

/// A pool over the database at `dsn` with room for the outbox's workers beside a transaction.
/// Writers wait for the write lock, as the gear's database config has them.
async fn pool(dsn: &TestDsn) -> DBProvider<DbError> {
    let db = toolkit_db::connect_db(
        &format!("{dsn}&transaction_mode=immediate"),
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
async fn database() -> (DBProvider<DbError>, Uuid, TestDsn) {
    let dsn = TestDsn::new("pricing-delivery-");
    let db = pool(&dsn).await;
    toolkit_db::migration_runner::run_migrations_for_testing(
        &db.db(),
        BssPricingGear::default().migrations(),
    )
    .await
    .unwrap();
    (db, Uuid::new_v4(), dsn)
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
/// The plan revisions the broker holds, in its order, once it holds `enough` or `within` runs out.
async fn revisions(broker: &EventBrokerHarness, enough: usize, within: Duration) -> Vec<i64> {
    let start = std::time::Instant::now();
    loop {
        let revisions: Vec<i64> = stored(broker)
            .await
            .iter()
            .map(|event| event.data.as_ref().unwrap()["revNo"].as_i64().unwrap())
            .collect();
        if revisions.len() >= enough || start.elapsed() >= within {
            return revisions;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
async fn raw_i64(dsn: &TestDsn, sql: &str) -> i64 {
    use sea_orm::ConnectionTrait as _;
    let raw = sea_orm::Database::connect(dsn).await.unwrap();
    raw.query_one_raw(sea_orm::Statement::from_string(
        sea_orm::DbBackend::Sqlite,
        sql.to_owned(),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "v")
    .unwrap()
}
/// The refused passes the queue's processor has recorded.
async fn attempts(dsn: &TestDsn) -> i64 {
    raw_i64(
        dsn,
        "SELECT COALESCE(SUM(attempts), 0) AS v FROM bss_pricing_outbox_processor",
    )
    .await
}
/// The partitions that a processor works on now.
async fn leases(dsn: &TestDsn) -> i64 {
    raw_i64(
        dsn,
        "SELECT COUNT(*) AS v FROM bss_pricing_outbox_processor WHERE locked_by IS NOT NULL",
    )
    .await
}
async fn dead_letters(dsn: &TestDsn) -> i64 {
    raw_i64(
        dsn,
        "SELECT COUNT(*) AS v FROM bss_pricing_outbox_dead_letters",
    )
    .await
}

#[tokio::test]
async fn events_of_before_a_late_broker_are_delivered_first_and_once() {
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db).await;
    for n in 1..=5 {
        gear.publish(tenant, n).await;
    }
    assert!(!gear.is_bound());

    let broker = broker_for(tenant).await;
    gear.register(&broker);
    // The acts go on while the producer is bound.
    for n in 6..=10 {
        gear.publish(tenant, n).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gear.bound().await;
    for n in 11..=15 {
        gear.publish(tenant, n).await;
    }

    let expected: Vec<i64> = (1..=15).collect();
    assert_eq!(revisions(&broker, 15, SOON).await, expected);
    // Nothing follows: no event was sent twice.
    assert_eq!(revisions(&broker, 16, QUIET).await, expected);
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
        .spawn(async move { Replica::boot(pool(&first).await).await })
        .await
        .unwrap();
    for n in 1..=3 {
        gear.publish(tenant, n).await;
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

    let next = Replica::boot(db).await;
    let broker = broker_for(tenant).await;
    next.register(&broker);
    assert_eq!(revisions(&broker, 3, SOON).await, [1, 2, 3]);
    next.stop().await;
}

/// A broker that is there but does not know the gear's types yet: its specification cache fills
/// after its client is registered. The rows wait; the SDK's processor would send them to the dead
/// letters.
#[tokio::test]
async fn a_broker_that_refuses_the_producer_is_asked_again() {
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db).await;
    gear.publish(tenant, 1).await;
    let unaware = broker_over(
        tenant,
        &[&event_broker::module::EventBrokerModule::default()],
    )
    .await;
    gear.register(&unaware);
    tokio::time::sleep(QUIET).await;
    assert!(!gear.is_bound());
    gear.publish(tenant, 2).await;
    // Gone, and back with what it lacked.
    gear.hub.remove::<dyn EventBrokerApi>();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let broker = broker_for(tenant).await;
    gear.register(&broker);

    assert_eq!(revisions(&broker, 2, SOON).await, [1, 2]);
    assert_eq!(dead_letters(&dsn).await, 0);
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
    let second = pool(&dsn).await;
    let first = Replica::boot(db).await;
    let later = Replica::boot(second).await;
    let broker = broker_for(tenant).await;
    let write = async |revisions: std::ops::RangeInclusive<i32>| {
        for n in revisions {
            let writer = if n % 2 == 0 { &first } else { &later };
            writer.publish(tenant, n).await;
        }
    };
    write(1..=4).await;
    first.register(&broker);
    first.bound().await;
    write(5..=10).await;
    assert!(!later.is_bound());
    later.register(&broker);
    later.bound().await;
    write(11..=14).await;

    later.stop().await;
    first.publish(tenant, 15).await;

    let expected: Vec<i64> = (1..=15).collect();
    assert_eq!(revisions(&broker, 15, SOON).await, expected);
    assert_eq!(revisions(&broker, 16, QUIET).await, expected);
    assert_eq!(dead_letters(&dsn).await, 0);
    first.stop().await;
}

/// Each event type passes the schema the gear declares for it, from either arm of the sink: the
/// producer checks it at the enqueue, and the broker again at the publish. Every optional member
/// is written once with a value and once without.
#[tokio::test]
async fn every_event_type_passes_its_declared_schema_from_both_arms() {
    fn price(id: Uuid, some: bool) -> PublishedPrice {
        PublishedPrice {
            price_id: id,
            price_book_entry_id: id,
            dim_value: some.then(|| "eu".to_owned()),
            effective_from: "2031-03-01".to_owned(),
            effective_to: some.then(|| "2031-04-01".to_owned()),
            eligibility: "all".to_owned(),
            state: some.then(|| "approved".to_owned()),
        }
    }
    async fn one_of_each(gear: &Replica, tenant: Uuid) {
        let id = Uuid::new_v4();
        gear.commit(
            PricesPublished {
                tenant_id: tenant,
                book_id: id,
                unit_id: id,
                prices: vec![price(id, true), price(id, false)],
                actor_ref: id,
            },
            PRICE_BOOK_SUBJECT_TYPE,
        )
        .await;
        for superseded_revision_id in [None, Some(id)] {
            gear.commit(
                PlanRevisionPublished {
                    superseded_revision_id,
                    ..revision(tenant, 1)
                },
                PLAN_SUBJECT_TYPE,
            )
            .await;
        }
        gear.commit(
            ApprovalUnitDecided {
                tenant_id: tenant,
                unit_id: id,
                kind: "prices".to_owned(),
                state: "approved".to_owned(),
                generation: 1,
                actors: vec![id],
            },
            APPROVAL_UNIT_SUBJECT_TYPE,
        )
        .await;
        gear.commit(
            PriceBookEntryReferenceLost {
                tenant_id: tenant,
                price_book_entry_id: id,
                sku_id: id,
                reservation_id: id,
                actor_ref: id,
            },
            PRICE_BOOK_ENTRY_SUBJECT_TYPE,
        )
        .await;
        for reservation_id in [None, Some(id)] {
            gear.commit(
                PlanReferenceLost {
                    tenant_id: tenant,
                    plan_id: id,
                    revision_id: id,
                    item_id: id,
                    sku_id: id,
                    reservation_id,
                    actor_ref: id,
                },
                PLAN_ITEM_SUBJECT_TYPE,
            )
            .await;
        }
    }
    let (db, tenant, dsn) = database().await;
    let gear = Replica::boot(db).await;
    one_of_each(&gear, tenant).await;
    let broker = broker_for(tenant).await;
    gear.register(&broker);
    gear.bound().await;
    one_of_each(&gear, tenant).await;

    let start = std::time::Instant::now();
    while stored(&broker).await.len() < 14 && start.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let types: Vec<String> = stored(&broker)
        .await
        .iter()
        .map(|event| event.event_type.to_string())
        .collect();
    let round = [
        PricesPublished::TYPE_ID,
        PlanRevisionPublished::TYPE_ID,
        PlanRevisionPublished::TYPE_ID,
        ApprovalUnitDecided::TYPE_ID,
        PriceBookEntryReferenceLost::TYPE_ID,
        PlanReferenceLost::TYPE_ID,
        PlanReferenceLost::TYPE_ID,
    ];
    assert_eq!(types, [round, round].concat());
    assert_eq!(dead_letters(&dsn).await, 0);
    gear.stop().await;
}
