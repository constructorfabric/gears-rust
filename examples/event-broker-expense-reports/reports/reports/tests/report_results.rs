//! The worker's production wiring on an in-process broker, for two tenants
//! whose requests name one report id: each tenant gets its own report and its
//! own results.

mod common;

use std::sync::Arc;

use event_broker::test_support::{EventBrokerHarness, StaticTypesRegistry};
use event_broker_expense_reports_test_idp::Persona;
use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
use event_broker_sdk::models::Event;
use event_broker_sdk::{
    Ack, EventBrokerApi, EventV1, GtsInstanceId, GtsTypeId, IngestOutcome, Sequence, gts_id,
};
use reports::ReportsGear;
use reports::worker::{ReplicaId, WorkerReadiness, WorkerStart};
use reports_sdk::{ReportRequested, ReportRequestedV1};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::Instant;
use toolkit::contracts::DatabaseCapability;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_security::SecurityContext;
use uuid::{Uuid, uuid};

use common::{
    BOUND, CLIENT_A, CLIENT_B, SignInFixture, TENANT_A, TENANT_B, within, worker_a_secret,
    worker_tenant,
};

const TOPIC: &str = gts_id!("cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");
const REQUESTED: &str = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~");
const READY: &str = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const COMPLETED: &str = gts_id!("cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~");
const REPORT_SUBJECT: &str = gts_id!("fabrikam.finance.reports.report.v1~");
const ACTIVITY_SUBJECT: &str = gts_id!("fabrikam.finance.reports.activity.v1~");

/// The id both tenants use.
const REPORT: Uuid = uuid!("f5300000-0000-4000-8000-0000000000a1");
/// The id of tenant A's last request.
const NEXT: Uuid = uuid!("f5300000-0000-4000-8000-0000000000a2");
/// A user of tenant A.
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
/// A user of tenant B.
const CARA: Uuid = uuid!("11000000-0000-4000-8000-000000000003");

/// One result event: its tenant, type, owner, subject and data.
type ResultEvent = (
    Uuid,
    String,
    Option<Uuid>,
    String,
    Option<serde_json::Value>,
);

/// One `reports` row: tenant, id, owner, then travel, meals and total cents.
type StoredReport = (Uuid, Uuid, Uuid, i64, i64, i64);

/// The example's topic and its three event types, as `reports-sdk` declares
/// them. One partition keeps the requests in the order they are published.
fn catalog() -> StaticTypesRegistry {
    StaticTypesRegistry::of(json!([
        { "id": TOPIC, "partitions": 1 },
        {
            "id": REQUESTED,
            "topic": TOPIC,
            "allowed_subject_types": [REPORT_SUBJECT],
            "partition_key": "/id",
            "data_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["travel_cents", "meals_cents"],
                "properties": {
                    "travel_cents": { "type": "integer", "minimum": 1, "maximum": 1_000_000 },
                    "meals_cents": { "type": "integer", "minimum": 1, "maximum": 1_000_000 },
                },
            },
        },
        {
            "id": READY,
            "topic": TOPIC,
            "allowed_subject_types": [REPORT_SUBJECT],
            "data_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["report_id"],
                "properties": { "report_id": { "type": "string", "format": "uuid" } },
            },
        },
        {
            "id": COMPLETED,
            "topic": TOPIC,
            "allowed_subject_types": [ACTIVITY_SUBJECT],
            "data_schema": {
                "type": ["object", "null"],
                "additionalProperties": false,
                "required": [],
                "properties": {},
            },
        },
    ]))
}

/// A report request published to the broker with an id its publisher chose.
struct Request {
    tenant: Uuid,
    owner: Uuid,
    report: Uuid,
    amounts: ReportRequestedV1,
}

impl Request {
    /// Publishes the request as its owner and returns once it is stored.
    async fn publish(self, broker: &dyn EventBrokerApi) {
        let owner = SecurityContext::builder()
            .subject_tenant_id(self.tenant)
            .subject_id(self.owner)
            .build()
            .unwrap_or_else(|error| panic!("the owner's context should build: {error}"));
        let requested = ReportRequested::builder(self.amounts)
            .subject_tenant(self.tenant)
            .subject_owner(self.owner)
            .subject(self.report.to_string())
            .subject_type_of(GtsTypeId::new(REPORT_SUBJECT))
            .source("report-results-test")
            .build()
            .unwrap_or_else(|error| panic!("the request should build: {error}"));
        let event = EventV1::try_from(&requested)
            .unwrap_or_else(|error| panic!("the request should encode: {error}"));
        let outcome = broker
            .publish(&owner, &event, Ack::Persisted { within: BOUND })
            .await
            .unwrap_or_else(|error| panic!("the broker should take the request: {error}"));
        assert_eq!(outcome, IngestOutcome::Persisted);
    }
}

/// The topic's events in stored order: returns once `count` are stored, or
/// with those stored when [`BOUND`] ends, so a missing event shows in the
/// caller's assert.
async fn stored_events(harness: &EventBrokerHarness, count: usize) -> Vec<Event> {
    let topic = GtsInstanceId::try_new(TOPIC)
        .unwrap_or_else(|error| panic!("the topic id should be valid: {error}"));
    let at = TopicPartition::new(topic, Partition::new(0));
    let backend = harness.backend();
    let deadline = Instant::now() + BOUND;
    let mut events: Vec<Event> = Vec::new();
    while events.len() < count {
        let after = events
            .last()
            .and_then(|event| event.sequence)
            .unwrap_or(Sequence::NONE);
        let left = deadline.saturating_duration_since(Instant::now());
        let more = backend
            .read(&at, after, 100, Wait::For(left))
            .await
            .unwrap_or_else(|error| panic!("the topic should be readable: {error}"));
        if more.is_empty() {
            break;
        }
        events.extend(more);
    }
    events
}

/// Tenant A's and tenant B's requests name one report id, then A repeats its
/// own: each tenant has one report under that id and one pair of results.
///
/// A's request for [`NEXT`] comes last. A tenant's requests are handled in
/// order and its results are published in order, so the results of [`NEXT`]
/// are stored only after the repeated request was handled and whatever it
/// published was stored.
#[tokio::test]
async fn one_report_id_used_in_two_tenants_gives_each_its_results() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(catalog())
        .build()
        .await;
    let fixture = SignInFixture::spawn().await;
    let worker_b_secret = Persona::WorkerB
        .client_secret()
        .expect("WorkerB has a client secret");
    let mut identities = Vec::new();
    for tenant in [
        worker_tenant(TENANT_A, CLIENT_A, worker_a_secret()),
        worker_tenant(TENANT_B, CLIENT_B, worker_b_secret),
    ] {
        let mut identity = within(fixture.sign_in().sign_in(&tenant))
            .await
            .expect("the tenant's client should sign in");
        identity.broker = harness.broker();
        identities.push(Arc::new(identity));
    }
    let dir = TempDir::new().expect("a temp dir");
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.path().join("reports.db"))
            .expect("SQLite test path is UTF-8")
    );
    let db = toolkit_db::connect_db(&dsn, toolkit_db::ConnectOpts::default())
        .await
        .expect("connect sqlite");
    run_migrations_for_testing(&db, ReportsGear::default().migrations())
        .await
        .expect("the gear's migrations apply");
    let replica = ReplicaId::try_new("reports-worker-0".to_owned()).expect("a valid replica id");
    let readiness = Arc::new(WorkerReadiness::new(
        replica.clone(),
        vec![TENANT_A, TENANT_B],
    ));
    let worker = within(WorkerStart::new(db, replica, readiness).start(&identities))
        .await
        .expect("the worker should start");

    for (tenant, owner, report, travel_cents, meals_cents) in [
        (TENANT_A, ALICE, REPORT, 12_000, 3_500),
        (TENANT_B, CARA, REPORT, 20_000, 4_000),
        (TENANT_A, ALICE, REPORT, 12_000, 3_500),
        (TENANT_A, ALICE, NEXT, 7_000, 1_000),
    ] {
        let request = Request {
            tenant,
            owner,
            report,
            amounts: ReportRequestedV1 {
                travel_cents,
                meals_cents,
            },
        };
        within(request.publish(harness.broker().as_ref())).await;
    }
    // Four requests, then ready and completed for each of the three reports.
    let events = stored_events(&harness, 10).await;

    within(worker.stop()).await;
    for identity in &identities {
        within(identity.shutdown()).await;
    }

    let mut results: Vec<ResultEvent> = events
        .into_iter()
        .filter(|event| event.event_type != GtsTypeId::new(REQUESTED))
        .map(|event| {
            (
                event.subject_tenant,
                event.event_type.to_string(),
                event.subject_owner,
                event.subject,
                event.data,
            )
        })
        .collect();
    // Stable: each tenant's results stay in stored order.
    results.sort_by_key(|(tenant, ..)| *tenant);
    let ready = |tenant: Uuid, owner: Uuid, report: Uuid| {
        (
            tenant,
            READY.to_owned(),
            Some(owner),
            report.to_string(),
            Some(json!({ "report_id": report })),
        )
    };
    let completed = |tenant: Uuid| {
        (
            tenant,
            COMPLETED.to_owned(),
            None,
            tenant.to_string(),
            Some(json!({})),
        )
    };
    assert_eq!(
        results,
        [
            ready(TENANT_A, ALICE, REPORT),
            completed(TENANT_A),
            ready(TENANT_A, ALICE, NEXT),
            completed(TENANT_A),
            ready(TENANT_B, CARA, REPORT),
            completed(TENANT_B),
        ]
    );

    let conn = sea_orm::Database::connect(&dsn)
        .await
        .expect("connect sqlite");
    let rows: Vec<StoredReport> = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT tenant_id, report_id, owner_id, travel_cents, meals_cents, total_cents \
             FROM reports ORDER BY tenant_id, report_id"
                .to_owned(),
        ))
        .await
        .expect("read reports")
        .iter()
        .map(|row| {
            (
                row.try_get("", "tenant_id").expect("tenant_id"),
                row.try_get("", "report_id").expect("report_id"),
                row.try_get("", "owner_id").expect("owner_id"),
                row.try_get("", "travel_cents").expect("travel_cents"),
                row.try_get("", "meals_cents").expect("meals_cents"),
                row.try_get("", "total_cents").expect("total_cents"),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (TENANT_A, REPORT, ALICE, 12_000, 3_500, 15_500),
            (TENANT_A, NEXT, ALICE, 7_000, 1_000, 8_000),
            (TENANT_B, REPORT, CARA, 20_000, 4_000, 24_000),
        ]
    );
}
