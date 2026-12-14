#![cfg(feature = "integration")]
// The doubles, the fixture and the polls are plain helpers, which
// `allow-expect-in-tests` does not reach; a failed expectation there is the
// test failing, as in the sibling PostgreSQL suites.
#![allow(clippy::expect_used, clippy::unwrap_used)]
//! Two replicas of the gear over one `PostgreSQL`, joined by a delivering
//! broker: the Level 2 rows *Two-replica convergence* and *Dropped broadcast*
//! of DESIGN-activation §7.
//!
//! Each replica is a whole `SettingsService`: `init` over its own `ClientHub`,
//! then the managed lifecycle, so the end-of-request publish, the replica's
//! consumer and its cache are the production ones. What the test hosts is the
//! platform around them: the Event Broker (an in-memory `EventBrokerApi` that
//! fans every published event out to each joined group's open stream, with a
//! join barrier and a drop switch), the Types Registry (accepts what is
//! registered, serves the value type), the Tenant Resolver (a root with one
//! child) and the Credential Store the gear's init resolves.
//!
//! Docker required: without it the suite skips, unless
//! `SETTINGS_SERVICE_PG_REQUIRE_DOCKER=1` turns the skip into a failure, as CI
//! sets it. Run via `make test-integration LANE=settings-service-pg` or:
//!
//! ```sh
//! cargo nextest run -p cf-gears-settings-service --features integration --test pg_replica_coherence_test
//! ```

// @cpt-dod:cpt-cf-settings-service-dod-replica-coherence-tests:p1

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cf_gears_settings_service::SettingsService;
use cf_gears_settings_service::domain::category::DomainVisibility;
use cf_gears_settings_service::domain::ports::StepUpOperation;
use cf_gears_settings_service::domain::stepup::USER_SUBJECT_TYPE;
use cf_gears_settings_service::domain::writes::{Change, WriteActor};
use cf_gears_settings_service::infra::storage::migrations::Migrator;
use chrono::Utc;
use event_broker_sdk::models::EventType;
use event_broker_sdk::{
    Ack, AssignedPartition, ConsumerGroup, ConsumerGroupId, ConsumerGroupKind, ConsumerGroupQuery,
    CreateConsumerGroupRequest, EventBrokerApi, EventBrokerError, EventV1, FrameStream,
    IngestOutcome, InterestTenant, JoinRequest, OwnershipFilter, Page, PartitionRange,
    ProducerCursors, ProducerId, ProducerMode, ResetScope, SeekPosition, SeekResult, Sequence,
    StoredPosition, Subscription, SubscriptionAssignment, SubscriptionId, Topic, TopicSegment,
    WireFrame,
};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::api::{SettingsContributionClient, SettingsReaderClient};
use settings_service_sdk::gts::CACHE_INVALIDATE_EVENT_TYPE;
use settings_service_sdk::models::{ContributedDeclaration, GetEffectiveRequest, ScopeClass};
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsResponse, GetTenantsOptions, IsAncestorOptions, TenantId, TenantInfo, TenantRef,
    TenantResolverClient, TenantResolverError, TenantStatus,
};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;
use toolkit::contracts::{RestApiCapability, RunnableCapability};
use toolkit::lifecycle::WithLifecycle;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, DbError, connect_db};
use toolkit_security::SecurityContext;
use types_registry_sdk::testing::MockTypesRegistryClient;
use types_registry_sdk::{
    GtsInstance, GtsTypeId, GtsTypeSchema, InstanceQuery, RegisterResult, TypeSchemaQuery,
    TypesRegistryClient,
};
use uuid::Uuid;

const GEAR: &str = "settings-service";
const STRING_TYPE: &str = "gts.cf.core.settings.type_string.v1~";
const ROOT: Uuid = Uuid::from_u128(0xa0);
const CHILD: Uuid = Uuid::from_u128(0xc1);

/// How long a poll waits for a broadcast to converge a replica: far below the
/// default 30 s `cache_ttl_seconds`, so only the broadcast can explain a pass.
const CONVERGENCE_DEADLINE: Duration = Duration::from_secs(5);

/// The default `cache_ttl_seconds`: how long a warmed entry lives when no
/// broadcast evicts it.
const DEFAULT_TTL: Duration = Duration::from_secs(30);
/// How long a replica gets to join the cache topic.
const JOIN_DEADLINE: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// PostgreSQL fixture
// ---------------------------------------------------------------------------

struct PgFixture {
    _container: ContainerAsync<Postgres>,
    url: String,
}

/// Whether a missing or broken Docker must fail the run rather than skip it.
fn require_docker() -> bool {
    std::env::var_os("SETTINGS_SERVICE_PG_REQUIRE_DOCKER")
        .is_some_and(|v| v != "0" && !v.is_empty())
}

/// Docker is not there: skip locally, fail where a skip would pass vacuously.
fn skip<T>(why: &str) -> Option<T> {
    assert!(!require_docker(), "PostgreSQL replica suite: {why}");
    eprintln!("skipping -- PostgreSQL replica suite: {why}");
    None
}

fn pool() -> ConnectOpts {
    ConnectOpts {
        max_conns: Some(5),
        min_conns: Some(1),
        ..Default::default()
    }
}

/// A container with the gear's schema applied once, as a stand's first start
/// applies it; both replicas then find nothing outstanding.
async fn pg_fixture() -> Option<PgFixture> {
    let request = test_containers::postgres()
        .with_env_var("POSTGRES_PASSWORD", "pass")
        .with_env_var("POSTGRES_USER", "user")
        .with_env_var("POSTGRES_DB", "settings");
    let container = match request.start().await {
        Ok(container) => container,
        Err(e) => {
            return skip(&format!(
                "could not start a PostgreSQL container via testcontainers ({e}); install or \
                 start Docker to run this for real"
            ));
        }
    };
    let port = match container.get_host_port_ipv4(5432).await {
        Ok(port) => port,
        Err(e) => {
            return skip(&format!(
                "the container started but its port could not be resolved ({e}); is Docker \
                 healthy?"
            ));
        }
    };
    let url = format!("postgres://user:pass@127.0.0.1:{port}/settings");
    let db = connect_db(&url, pool())
        .await
        .expect("the toolkit connects to the container");
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .expect("the chain applies on an empty database");
    Some(PgFixture {
        _container: container,
        url,
    })
}

// ---------------------------------------------------------------------------
// The delivering broker double
// ---------------------------------------------------------------------------

type FrameResult = Result<WireFrame, EventBrokerError>;

/// One joined subscription: where its deliveries go and the tenant it asked for.
struct Joined {
    tenant: Uuid,
    /// The interest reads only events that name the joiner as their owner (the
    /// broker's default): an event with no owner is never delivered to it.
    owned_only: bool,
    deliveries: UnboundedSender<FrameResult>,
}

/// What the broker keeps and what it was asked, behind one lock.
#[derive(Default)]
struct BrokerState {
    groups: Vec<ConsumerGroupId>,
    subscriptions: HashMap<SubscriptionId, Joined>,
    pending: HashMap<SubscriptionId, tokio::sync::mpsc::UnboundedReceiver<FrameResult>>,
    published: Vec<EventV1>,
    delivered: usize,
    creates: usize,
    joins: usize,
    leaves: usize,
    deletes: usize,
}

/// An in-memory Event Broker that delivers: `publish` hands the event, stamped
/// with its stored position as the consumer reads it, to the open stream of every joined group
/// whose interest names the event's tenant. One group is one replica, so every
/// replica sees every broadcast, which is the fan-out the settings service
/// relies on (the broker has no broadcast mode).
///
/// Matches `EventBrokerApi` of `event-broker-sdk/src/api.rs`: the calls the
/// consumer makes (`create_consumer_group`, `join`, `seek`, `stream`, `leave`,
/// `delete_consumer_group`) and `publish`, which refuses what the broker's
/// ingest refuses (an unpublishable or oversized event); the frame is
/// `WireFrame::Event` carrying the stored `EventV1` (`api.rs`, `WireFrame`).
struct DeliveringBroker {
    state: Mutex<BrokerState>,
    /// While set, `publish` is accepted and discarded: no replica receives it.
    drop_publishes: AtomicBool,
    /// Subscriptions with an open stream: what the join barrier waits on.
    streaming: tokio::sync::watch::Sender<usize>,
    stream_opens: AtomicUsize,
}

impl DeliveringBroker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BrokerState::default()),
            drop_publishes: AtomicBool::new(false),
            streaming: tokio::sync::watch::channel(0).0,
            stream_opens: AtomicUsize::new(0),
        })
    }

    fn drop_publishes(&self, on: bool) {
        self.drop_publishes.store(on, Ordering::SeqCst);
    }

    /// The join barrier: returns once `replicas` subscriptions hold an open
    /// stream, so a publish from now on reaches every one of them.
    async fn await_joined(&self, replicas: usize) {
        let mut rx = self.streaming.subscribe();
        tokio::time::timeout(JOIN_DEADLINE, rx.wait_for(|open| *open >= replicas))
            .await
            .expect("every replica joined the cache topic within the deadline")
            .expect("the barrier stays open");
    }

    /// Forget what was published so far, so a count starts at the write.
    fn forget_published(&self) {
        let mut state = self.state.lock().unwrap();
        state.published.clear();
        state.delivered = 0;
    }

    /// Every event the broker accepted, in order.
    fn published(&self) -> Vec<EventV1> {
        self.state.lock().unwrap().published.clone()
    }

    /// The `cache_invalidate` events published, in order.
    fn cache_invalidations(&self) -> Vec<EventV1> {
        self.state
            .lock()
            .unwrap()
            .published
            .iter()
            .filter(|e| *e.event_type() == CACHE_INVALIDATE_EVENT_TYPE)
            .cloned()
            .collect()
    }

    fn delivered(&self) -> usize {
        self.state.lock().unwrap().delivered
    }

    /// `(created, joined, left, deleted, groups still held)`.
    fn lifecycle(&self) -> (usize, usize, usize, usize, usize) {
        let state = self.state.lock().unwrap();
        (
            state.creates,
            state.joins,
            state.leaves,
            state.deletes,
            state.groups.len(),
        )
    }

    fn open_streams(&self) -> usize {
        *self.streaming.borrow()
    }
}

/// The broker's own check of a `client_agent`, made where the broker makes it:
/// at group creation and at every join. A double that skipped it would accept
/// an alias the real broker refuses.
fn admitted(client_agent: &str) -> Result<(), EventBrokerError> {
    event_broker_sdk::validate::client_agent(client_agent)
        .map_err(|e| EventBrokerError::invalid_text_field(&e))
}

fn unsupported() -> EventBrokerError {
    EventBrokerError::Internal("not supported by the delivering broker".to_owned())
}

#[async_trait]
impl EventBrokerApi for DeliveringBroker {
    async fn register_producer(
        &self,
        _: &SecurityContext,
        _: ProducerMode,
        _: &str,
    ) -> Result<ProducerId, EventBrokerError> {
        Err(unsupported())
    }

    async fn publish(
        &self,
        _: &SecurityContext,
        event: &EventV1,
        _: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        event.check_publishable()?;
        event.check_size()?;
        let discard = self.drop_publishes.load(Ordering::SeqCst);
        let mut state = self.state.lock().unwrap();
        state.published.push(event.clone());
        if discard {
            return Ok(IngestOutcome::Accepted);
        }
        let sequence = i64::try_from(state.published.len()).unwrap_or(i64::MAX);
        let mut delivered = 0;
        for joined in state.subscriptions.values() {
            if joined.tenant != event.subject_tenant() {
                continue;
            }
            if joined.owned_only && event.subject_owner().is_none() {
                continue;
            }
            let frame = WireFrame::Event(event.clone().stamp_position(StoredPosition {
                partition: 0,
                sequence: Sequence::assigned(sequence),
                sequence_time: Utc::now(),
            }));
            if joined.deliveries.send(Ok(frame)).is_ok() {
                delivered += 1;
            }
        }
        state.delivered += delivered;
        Ok(IngestOutcome::Persisted)
    }

    async fn publish_batch(
        &self,
        _: &SecurityContext,
        _: &[EventV1],
        _: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        Err(unsupported())
    }

    async fn get_producer_cursors(
        &self,
        _: &SecurityContext,
        _: ProducerId,
    ) -> Result<ProducerCursors, EventBrokerError> {
        Err(unsupported())
    }

    async fn reset_producer_chain(
        &self,
        _: &SecurityContext,
        _: ProducerId,
        _: ResetScope<'_>,
    ) -> Result<(), EventBrokerError> {
        Err(unsupported())
    }

    async fn create_consumer_group(
        &self,
        _: &SecurityContext,
        req: CreateConsumerGroupRequest,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        admitted(&req.client_agent)?;
        let id = ConsumerGroupId::new(Uuid::new_v4());
        let mut state = self.state.lock().unwrap();
        state.creates += 1;
        state.groups.push(id);
        Ok(ConsumerGroup {
            id,
            tenant: ROOT,
            owner_principal: Uuid::nil(),
            kind: ConsumerGroupKind::Anonymous,
            description: None,
            created_at: Utc::now(),
        })
    }

    async fn get_consumer_group(
        &self,
        _: &SecurityContext,
        _: &ConsumerGroupId,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        Err(unsupported())
    }

    async fn list_consumer_groups(
        &self,
        _: &SecurityContext,
        _: ConsumerGroupQuery,
    ) -> Result<Page<ConsumerGroup>, EventBrokerError> {
        Err(unsupported())
    }

    async fn delete_consumer_group(
        &self,
        _: &SecurityContext,
        id: &ConsumerGroupId,
    ) -> Result<(), EventBrokerError> {
        let mut state = self.state.lock().unwrap();
        state.deletes += 1;
        state.groups.retain(|g| g != id);
        Ok(())
    }

    async fn join(
        &self,
        _: &SecurityContext,
        req: JoinRequest,
    ) -> Result<SubscriptionAssignment, EventBrokerError> {
        admitted(&req.client_agent)?;
        let interest = req
            .interests
            .first()
            .ok_or_else(|| EventBrokerError::Internal("a join names no interest".to_owned()))?;
        let (tx, rx) = unbounded_channel();
        let subscription_id = SubscriptionId(Uuid::new_v4());
        let mut state = self.state.lock().unwrap();
        state.joins += 1;
        state.subscriptions.insert(
            subscription_id,
            Joined {
                tenant: match interest.subject_tenant() {
                    InterestTenant::Tenant(tenant) => tenant,
                    InterestTenant::Caller => ROOT,
                },
                owned_only: interest.ownership_filter() == OwnershipFilter::OnlyMine,
                deliveries: tx,
            },
        );
        state.pending.insert(subscription_id, rx);
        Ok(SubscriptionAssignment {
            id: subscription_id,
            topology_version: 1,
            assigned: vec![AssignedPartition {
                topic: interest.topic().clone(),
                partition: 0,
            }],
            unmatched_types: Vec::new(),
        })
    }

    async fn get_subscription(
        &self,
        _: &SecurityContext,
        _: SubscriptionId,
    ) -> Result<Subscription, EventBrokerError> {
        Err(unsupported())
    }

    async fn list_subscriptions(
        &self,
        _: &SecurityContext,
    ) -> Result<Vec<Subscription>, EventBrokerError> {
        Err(unsupported())
    }

    async fn leave(&self, _: &SecurityContext, id: SubscriptionId) -> Result<(), EventBrokerError> {
        let was_open = {
            let mut state = self.state.lock().unwrap();
            state.leaves += 1;
            state.pending.remove(&id);
            state.subscriptions.remove(&id).is_some()
        };
        if was_open {
            self.streaming
                .send_modify(|open| *open = open.saturating_sub(1));
        }
        Ok(())
    }

    async fn stream(
        &self,
        _: &SecurityContext,
        id: SubscriptionId,
    ) -> Result<FrameStream, EventBrokerError> {
        let rx = self
            .state
            .lock()
            .unwrap()
            .pending
            .remove(&id)
            .ok_or_else(|| EventBrokerError::Internal("no such subscription".to_owned()))?;
        self.stream_opens.fetch_add(1, Ordering::SeqCst);
        self.streaming.send_modify(|open| *open += 1);
        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|frame| (frame, rx)) },
        )))
    }

    async fn seek(
        &self,
        _: &SecurityContext,
        _: SubscriptionId,
        _: i64,
        _: &[SeekPosition],
    ) -> Result<Vec<SeekResult>, EventBrokerError> {
        // Deliveries start at the latest position by construction: a
        // subscription only receives what is published after its join.
        Ok(Vec::new())
    }

    async fn list_topics(
        &self,
        _: &SecurityContext,
        _: event_broker_sdk::TopicQuery,
    ) -> Result<event_broker_sdk::Page<Topic>, EventBrokerError> {
        Err(unsupported())
    }

    async fn list_topic_segments(
        &self,
        _: &SecurityContext,
        _: &str,
        _: u32,
        _: PartitionRange,
    ) -> Result<TopicSegment, EventBrokerError> {
        Err(unsupported())
    }

    async fn list_event_types(
        &self,
        _: &SecurityContext,
        _: event_broker_sdk::EventTypeQuery,
    ) -> Result<event_broker_sdk::Page<EventType>, EventBrokerError> {
        Err(unsupported())
    }
}

// ---------------------------------------------------------------------------
// The platform around the gear: Types Registry, Tenant Resolver
// ---------------------------------------------------------------------------

/// A Types Registry that serves the value type the setting validates against
/// and accepts everything the gear registers (the cache topic and the event
/// type), recording it.
struct RegistryDouble {
    inner: MockTypesRegistryClient,
    registered: Mutex<Vec<Value>>,
}

impl RegistryDouble {
    fn new() -> Arc<Self> {
        let string = GtsTypeSchema::try_new(
            GtsTypeId::new(STRING_TYPE),
            json!({ "$id": format!("gts://{STRING_TYPE}"), "type": "string" }),
            None,
            None,
        )
        .expect("a valid root type");
        Arc::new(Self {
            inner: MockTypesRegistryClient::new().with_type_schemas([string]),
            registered: Mutex::new(Vec::new()),
        })
    }

    fn accept(&self, documents: Vec<Value>) -> Vec<RegisterResult> {
        let mut registered = self.registered.lock().unwrap();
        documents
            .into_iter()
            .map(|document| {
                let id = ["$id", "id"]
                    .iter()
                    .find_map(|field| document.get(field).and_then(Value::as_str))
                    .unwrap_or("unnamed")
                    .trim_start_matches("gts://")
                    .to_owned();
                registered.push(document);
                RegisterResult::Ok { gts_id: id }
            })
            .collect()
    }
}

#[async_trait]
impl TypesRegistryClient for RegistryDouble {
    async fn register(&self, entities: Vec<Value>) -> Result<Vec<RegisterResult>, CanonicalError> {
        Ok(self.accept(entities))
    }

    async fn register_type_schemas(
        &self,
        type_schemas: Vec<Value>,
    ) -> Result<Vec<RegisterResult>, CanonicalError> {
        Ok(self.accept(type_schemas))
    }

    async fn get_type_schema(&self, type_id: &str) -> Result<GtsTypeSchema, CanonicalError> {
        self.inner.get_type_schema(type_id).await
    }

    async fn get_type_schema_by_uuid(
        &self,
        type_uuid: Uuid,
    ) -> Result<GtsTypeSchema, CanonicalError> {
        self.inner.get_type_schema_by_uuid(type_uuid).await
    }

    async fn get_type_schemas(
        &self,
        type_ids: Vec<String>,
    ) -> HashMap<String, Result<GtsTypeSchema, CanonicalError>> {
        self.inner.get_type_schemas(type_ids).await
    }

    async fn get_type_schemas_by_uuid(
        &self,
        type_uuids: Vec<Uuid>,
    ) -> HashMap<Uuid, Result<GtsTypeSchema, CanonicalError>> {
        self.inner.get_type_schemas_by_uuid(type_uuids).await
    }

    async fn list_type_schemas(
        &self,
        query: TypeSchemaQuery,
    ) -> Result<Vec<GtsTypeSchema>, CanonicalError> {
        self.inner.list_type_schemas(query).await
    }

    async fn register_instances(
        &self,
        instances: Vec<Value>,
    ) -> Result<Vec<RegisterResult>, CanonicalError> {
        Ok(self.accept(instances))
    }

    async fn get_instance(&self, id: &str) -> Result<GtsInstance, CanonicalError> {
        self.inner.get_instance(id).await
    }

    async fn get_instance_by_uuid(&self, uuid: Uuid) -> Result<GtsInstance, CanonicalError> {
        self.inner.get_instance_by_uuid(uuid).await
    }

    async fn get_instances(
        &self,
        ids: Vec<String>,
    ) -> HashMap<String, Result<GtsInstance, CanonicalError>> {
        self.inner.get_instances(ids).await
    }

    async fn get_instances_by_uuid(
        &self,
        uuids: Vec<Uuid>,
    ) -> HashMap<Uuid, Result<GtsInstance, CanonicalError>> {
        self.inner.get_instances_by_uuid(uuids).await
    }

    async fn list_instances(
        &self,
        query: InstanceQuery,
    ) -> Result<Vec<GtsInstance>, CanonicalError> {
        self.inner.list_instances(query).await
    }
}

fn tenant_ref(id: Uuid, parent: Option<Uuid>) -> TenantRef {
    TenantRef {
        id: TenantId(id),
        status: TenantStatus::Active,
        tenant_type: None,
        parent_id: parent.map(TenantId),
        self_managed: false,
    }
}

/// The hierarchy fixture: the root tenant and one child under it.
struct TwoLevelTree;

impl TwoLevelTree {
    fn parent_of(id: Uuid) -> Result<Option<Uuid>, TenantResolverError> {
        match id {
            ROOT => Ok(None),
            CHILD => Ok(Some(ROOT)),
            other => Err(TenantResolverError::TenantNotFound {
                tenant_id: TenantId(other),
            }),
        }
    }

    fn info(id: Uuid) -> Result<TenantInfo, TenantResolverError> {
        Ok(TenantInfo {
            id: TenantId(id),
            name: "a tenant".to_owned(),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id: Self::parent_of(id)?.map(TenantId),
            self_managed: false,
        })
    }
}

#[async_trait]
impl TenantResolverClient for TwoLevelTree {
    async fn get_tenant(
        &self,
        _: &SecurityContext,
        id: TenantId,
    ) -> Result<TenantInfo, TenantResolverError> {
        Self::info(id.0)
    }

    async fn get_root_tenant(
        &self,
        _: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        Self::info(ROOT)
    }

    async fn get_tenants(
        &self,
        _: &SecurityContext,
        ids: &[TenantId],
        _: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        Ok(ids.iter().filter_map(|id| Self::info(id.0).ok()).collect())
    }

    async fn get_ancestors(
        &self,
        _: &SecurityContext,
        id: TenantId,
        _: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        let parent = Self::parent_of(id.0)?;
        Ok(GetAncestorsResponse {
            tenant: tenant_ref(id.0, parent),
            ancestors: parent
                .map(|p| vec![tenant_ref(p, None)])
                .unwrap_or_default(),
        })
    }

    async fn get_descendants(
        &self,
        _: &SecurityContext,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        let parent = Self::parent_of(id.0)?;
        let wanted = options.status.is_empty() || options.status.contains(&TenantStatus::Active);
        let descendants = if id.0 == ROOT && wanted {
            vec![tenant_ref(CHILD, Some(ROOT))]
        } else {
            Vec::new()
        };
        Ok(GetDescendantsResponse {
            tenant: tenant_ref(id.0, parent),
            descendants,
        })
    }

    async fn is_ancestor(
        &self,
        _: &SecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        let _ = matches!(options.barrier_mode, BarrierMode::Respect);
        Self::parent_of(ancestor_id.0)?;
        Ok(Self::parent_of(descendant_id.0)? == Some(ancestor_id.0))
    }
}

// ---------------------------------------------------------------------------
// A replica: one `SettingsService`, its hub and its lifecycle
// ---------------------------------------------------------------------------

struct FixedConfig(Value);

/// A policy decision point that allows everything, with no constraints: the
/// routes this suite drives are decided by it.
struct AllowAll;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for AllowAll {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::models::EvaluationResponse, CanonicalError> {
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::models::EvaluationResponseContext::default(),
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        (gear == GEAR).then_some(&self.0)
    }
}

/// The platform the two replicas share: one broker, one registry, one tenant
/// tree. Each replica gets its own `ClientHub` holding the same instances.
struct Platform {
    broker: Arc<DeliveringBroker>,
    registry: Arc<RegistryDouble>,
}

struct Replica {
    gear: Arc<SettingsService>,
    hub: Arc<ClientHub>,
    lifecycle: WithLifecycle<SettingsService>,
    cancel: CancellationToken,
}

impl Replica {
    /// `init` over the shared database with `config` as the gear's section.
    async fn init(pg: &PgFixture, platform: &Platform, config: Value) -> Self {
        let hub = Arc::new(ClientHub::new());
        hub.register::<dyn TypesRegistryClient>(
            Arc::clone(&platform.registry) as Arc<dyn TypesRegistryClient>
        );
        hub.register::<dyn credstore_sdk::CredStoreClientV1>(Arc::new(
            credstore_sdk::test_util::MockCredStoreClient::empty(),
        ));
        // The registry's platform contract, which init compares the setting
        // types of this process with: a registry holding what the gear
        // publishes and nothing of another gear's.
        let platform_registry =
            Arc::new(types_registry_sdk::testing_platform::MockTypesRegistry::new());
        platform_registry.seed_inventory();
        platform_registry.install(&hub);
        hub.register::<dyn TenantResolverClient>(Arc::new(TwoLevelTree));
        hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(AllowAll));
        hub.register::<dyn EventBrokerApi>(Arc::clone(&platform.broker) as Arc<dyn EventBrokerApi>);
        let db = connect_db(&pg.url, pool())
            .await
            .expect("the replica connects to the container");
        let provider: DBProvider<DbError> = DBProvider::new(db);
        let cancel = CancellationToken::new();
        let ctx = GearCtx::new(
            GEAR,
            Uuid::new_v4(),
            Arc::new(FixedConfig(json!({ "config": config }))),
            Arc::clone(&hub),
            cancel.clone(),
        )
        .with_db(provider);
        let gear = Arc::new(SettingsService::default());
        gear.init(&ctx).await.expect("init over a live context");
        let lifecycle = WithLifecycle::from_arc_with_name(Arc::clone(&gear), GEAR);
        Self {
            gear,
            hub,
            lifecycle,
            cancel,
        }
    }

    /// The router the runtime mounts for this replica: the production routes
    /// over the services `init` built.
    fn router(&self) -> axum::Router {
        let ctx = GearCtx::new(
            GEAR,
            Uuid::new_v4(),
            Arc::new(FixedConfig(json!({ "config": {} }))),
            Arc::clone(&self.hub),
            self.cancel.clone(),
        );
        self.gear
            .register_rest(
                &ctx,
                axum::Router::new(),
                &toolkit::api::OpenApiRegistryImpl::new(),
            )
            .expect("the routes register")
    }

    /// Run the managed lifecycle: the replica's consumer starts joining.
    async fn serve(&self) {
        self.lifecycle
            .start(self.cancel.clone())
            .await
            .expect("the lifecycle starts");
    }

    /// Stop through the lifecycle, as the runtime does: the consumer leaves
    /// and deletes its group before this returns.
    async fn stop(&self) {
        self.lifecycle
            .stop(CancellationToken::new())
            .await
            .expect("the lifecycle stops");
    }

    async fn declare(&self, key: &SettingKey, class: ScopeClass, default: &str) {
        let contributions = self
            .hub
            .get::<dyn SettingsContributionClient>()
            .expect("the contribution door is bound");
        let mut declaration =
            ContributedDeclaration::new(key.clone(), STRING_TYPE, json!(default), class);
        declaration.requires_step_up = Some(false);
        let result = contributions
            .register_declarations(
                &SecurityContext::anonymous(),
                "replica-coherence-test".to_owned(),
                vec![declaration],
            )
            .await
            .expect("the declaration registers");
        assert!(result.errors.is_empty(), "refused: {:?}", result.errors);
    }

    /// Write `value` at the root tenant through this replica's writer. Each key
    /// is written once, over no row, so the precondition is the absent tag.
    async fn write_at_root(&self, key: &SettingKey, value: &str) {
        let actor = WriteActor {
            ctx: user_ctx(),
            request_id: "replica-coherence-test".to_owned(),
            step_up_token: None,
            visibility: DomainVisibility::Unrestricted,
        };
        self.gear
            .writes()
            .expect("initialized")
            .change(
                &actor,
                key,
                Some(ROOT),
                Change::Set(json!(value)),
                Some("absent"),
                StepUpOperation::Set,
            )
            .await
            .expect("the write commits");
    }

    /// The effective value this replica serves for `key` at `tenant`.
    async fn read(&self, key: &SettingKey, tenant: Uuid) -> String {
        let scope = if tenant == ROOT {
            "/".to_owned()
        } else {
            format!("/tenants/{tenant}")
        };
        let reader = self
            .hub
            .get::<dyn SettingsReaderClient>()
            .expect("the reader is bound");
        let response = reader
            .get_effective(
                &SecurityContext::anonymous(),
                GetEffectiveRequest {
                    key: key.clone(),
                    scope,
                },
            )
            .await
            .expect("the read resolves");
        response.value.as_str().expect("a string value").to_owned()
    }

    /// Poll until this replica serves `expected`, never sleeping as the
    /// assertion: the deadline bounds the wait, the answer is the check.
    /// Returns how long it took.
    ///
    /// The deadline is absolute and covers the reads themselves: an answer
    /// that arrives after it is a failure, and so is a read that never
    /// returns.
    async fn serves(
        &self,
        key: &SettingKey,
        tenant: Uuid,
        expected: &str,
        deadline: Duration,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        let last = Mutex::new(None::<String>);
        let poll = async {
            loop {
                let seen = self.read(key, tenant).await;
                if seen == expected {
                    return;
                }
                *last.lock().unwrap() = Some(seen);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        // The timeout polls the reads before its timer, so an answer may land
        // with the deadline already past: the elapsed time decides, not it.
        let answered = tokio::time::timeout(deadline, poll).await.is_ok();
        let elapsed = started.elapsed();
        if answered && elapsed <= deadline {
            return Ok(elapsed);
        }
        if answered {
            return Err(format!(
                "served `{expected}` after {elapsed:?}, past the {deadline:?} deadline"
            ));
        }
        let last = last.lock().unwrap().take();
        Err(match last {
            Some(seen) => {
                format!("still serving `{seen}` after {deadline:?}, expected `{expected}`")
            }
            None => format!("no read answered within {deadline:?}, expected `{expected}`"),
        })
    }
}

/// A user of the root tenant.
fn user_ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(ROOT)
        .subject_type(USER_SUBJECT_TYPE)
        .build()
        .expect("a context")
}

fn setting(name: &str) -> SettingKey {
    SettingKey::contributed("cf", "demo", "coherence", name, std::num::NonZeroU32::MIN)
        .expect("a valid key")
}

/// The tenant and keys a `cache_invalidate` event names.
fn named(event: &EventV1) -> (String, Vec<String>) {
    let data = event.data().expect("the event carries a body");
    let tenant = data["tenant"].as_str().expect("a tenant").to_owned();
    let keys = data["changed_keys"]
        .as_array()
        .expect("a key list")
        .iter()
        .map(|k| k.as_str().expect("a key").to_owned())
        .collect();
    (tenant, keys)
}

/// Both replicas are down and each left and deleted its one group.
async fn assert_clean_stop(platform: &Platform, replicas: &[&Replica]) {
    for replica in replicas {
        replica.stop().await;
    }
    let (created, joined, left, deleted, held) = platform.broker.lifecycle();
    assert_eq!(created, replicas.len(), "one group per replica");
    assert_eq!(joined, replicas.len(), "one join per replica");
    assert_eq!(left, replicas.len(), "each replica left its subscription");
    assert_eq!(deleted, replicas.len(), "each replica deleted its group");
    assert_eq!(held, 0, "the broker holds no group after the stop");
    assert_eq!(platform.broker.open_streams(), 0);
}

fn platform() -> Platform {
    Platform {
        broker: DeliveringBroker::new(),
        registry: RegistryDouble::new(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// *Two-replica convergence*: after a write on A, B stops serving the old
/// value long before `cache_ttl_seconds` (the default 30 s) could have
/// expired it, for a `local` key at the written tenant and for a `cascading`
/// key at the descendant. Only the broadcast can explain the pass.
#[tokio::test]
async fn a_write_on_one_replica_converges_the_other_within_the_poll_deadline() {
    let Some(pg) = pg_fixture().await else {
        return;
    };
    let platform = platform();
    let a = Replica::init(&pg, &platform, json!({})).await;
    let b = Replica::init(&pg, &platform, json!({})).await;

    let cascading = setting("cascading_flag");
    let local = setting("local_flag");
    a.declare(&cascading, ScopeClass::Cascading, "v0").await;
    a.declare(&local, ScopeClass::Local, "v0").await;

    a.serve().await;
    b.serve().await;
    platform.broker.await_joined(2).await;
    platform.broker.forget_published();

    // Each entry is warmed after the join barrier and immediately before its
    // own write, and the clock starts before that warm read, since the entry
    // is aged from the read's miss: an entry warmed earlier would have aged
    // through both starts and the join, and could expire on its own inside
    // the poll, which the broadcast would then get the credit for.
    let warmed = Instant::now();
    assert_eq!(b.read(&cascading, CHILD).await, "v0");
    a.write_at_root(&cascading, "v1").await;
    let converged = b
        .serves(&cascading, CHILD, "v1", CONVERGENCE_DEADLINE)
        .await
        .expect("B serves the cascading value at the descendant");
    assert!(
        warmed.elapsed() < DEFAULT_TTL,
        "converged {:?} after the warm read began: the entry could have expired by itself",
        warmed.elapsed()
    );

    let warmed = Instant::now();
    assert_eq!(b.read(&local, ROOT).await, "v0");
    a.write_at_root(&local, "v1").await;
    let converged_local = b
        .serves(&local, ROOT, "v1", CONVERGENCE_DEADLINE)
        .await
        .expect("B serves the local value at the written tenant");
    assert!(
        warmed.elapsed() < DEFAULT_TTL,
        "converged {:?} after the warm read began: the entry could have expired by itself",
        warmed.elapsed()
    );
    eprintln!(
        "convergence: cascading {} ms, local {} ms",
        converged.as_millis(),
        converged_local.as_millis()
    );

    // One broadcast per write, under the root tenant, naming the key.
    let broadcasts = platform.broker.cache_invalidations();
    assert_eq!(broadcasts.len(), 2, "one cache_invalidate per write");
    for (event, key) in broadcasts.iter().zip([&cascading, &local]) {
        assert_eq!(
            event.subject_tenant(),
            ROOT,
            "published under the root tenant"
        );
        let (tenant, keys) = named(event);
        assert_eq!(tenant, ROOT.to_string());
        assert_eq!(keys, vec![key.as_str().to_owned()]);
        assert!(
            event.data().unwrap().get("value").is_none(),
            "identifiers only"
        );
    }
    assert!(
        platform.broker.delivered() >= 4,
        "each broadcast reached both replicas"
    );

    assert_clean_stop(&platform, &[&a, &b]).await;
}

/// A restriction is an access decision, which every replica makes afresh on
/// each read and no cache holds: setting and clearing one evicts locally and
/// publishes nothing. Driven through the routes the runtime mounts, on a
/// replica whose end-of-request publish reaches the recording broker — the
/// value write before it is what shows that it does.
#[tokio::test]
async fn a_restriction_set_and_cleared_over_rest_publishes_no_broadcast() {
    use tower::ServiceExt;

    let Some(pg) = pg_fixture().await else {
        return;
    };
    let platform = platform();
    let a = Replica::init(&pg, &platform, json!({})).await;
    let key = setting("restricted_flag");
    a.declare(&key, ScopeClass::Cascading, "v0").await;
    a.serve().await;
    platform.broker.await_joined(1).await;
    platform.broker.forget_published();

    // The recorder is live on this replica: a value write is seen by it.
    a.write_at_root(&key, "v1").await;
    assert_eq!(
        platform.broker.cache_invalidations().len(),
        1,
        "a value write publishes through this broker"
    );
    platform.broker.forget_published();

    let router = a.router();
    let uri = format!(
        "/settings-service/v1/settings/{}/permissions?tenant={CHILD}",
        key.as_str().replace('~', "%7E")
    );
    let request = |method: &str, if_match: &str, body: axum::body::Body| {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(&uri)
            .header("if-match", if_match)
            .header("content-type", "application/json")
            .body(body)
            .expect("a well-formed request");
        request.extensions_mut().insert(user_ctx());
        request
    };

    let set = router
        .clone()
        .oneshot(request(
            "PUT",
            "\"absent\"",
            axum::body::Body::from(json!({ "access": "read_only" }).to_string()),
        ))
        .await
        .expect("the router answers");
    assert_eq!(
        set.status(),
        axum::http::StatusCode::OK,
        "the set is stored"
    );
    let tag = set
        .headers()
        .get("etag")
        .expect("the stored restriction's tag")
        .to_str()
        .expect("a text tag")
        .to_owned();

    let cleared = router
        .oneshot(request("DELETE", &tag, axum::body::Body::empty()))
        .await
        .expect("the router answers");
    assert!(
        cleared.status().is_success(),
        "the clear is stored: {}",
        cleared.status()
    );

    assert!(
        platform.broker.published().is_empty(),
        "neither the set nor the clear published anything: {:?}",
        platform.broker.published()
    );

    assert_clean_stop(&platform, &[&a]).await;
}

/// *Dropped broadcast*: the broker accepts the publish and delivers it to
/// nobody. B still serves the previous value before its TTL elapses and the
/// committed one after it, so `cache_ttl_seconds` alone bounds the staleness.
// @cpt-dod:cpt-cf-settings-service-dod-replica-coherence-ttl-backstop:p1
#[tokio::test]
async fn a_dropped_broadcast_leaves_the_peer_stale_for_at_most_the_ttl() {
    const TTL: Duration = Duration::from_secs(2);
    /// What the TTL may overshoot by before the new value must be served.
    const MARGIN: Duration = Duration::from_secs(2);

    let Some(pg) = pg_fixture().await else {
        return;
    };
    let platform = platform();
    let a = Replica::init(&pg, &platform, json!({})).await;
    let b = Replica::init(
        &pg,
        &platform,
        json!({ "cache_ttl_seconds": TTL.as_secs() }),
    )
    .await;

    let key = setting("dropped_flag");
    let warmup = setting("dropped_warmup");
    a.declare(&key, ScopeClass::Cascading, "v0").await;
    a.declare(&warmup, ScopeClass::Cascading, "w0").await;

    a.serve().await;
    b.serve().await;
    platform.broker.await_joined(2).await;
    // A's write path is warmed by one throwaway write of another key, so the
    // first write the clock below times is not also A's first (connection,
    // statements, the publisher's first broker session). Its broadcast is
    // delivered to both replicas before the counters are reset and the drop
    // switch goes on.
    a.write_at_root(&warmup, "w1").await;
    tokio::time::timeout(CONVERGENCE_DEADLINE, async {
        while platform.broker.delivered() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the warm-up broadcast reached both replicas");
    platform.broker.forget_published();
    platform.broker.drop_publishes(true);

    // The warm read starts B's TTL clock somewhere between `began` and
    // `warmed` — the entry is aged from the read's miss — and the write
    // follows at once. The earliest instant bounds the expiry from below, the
    // latest from above.
    let began = Instant::now();
    assert_eq!(b.read(&key, CHILD).await, "v0");
    let warmed = Instant::now();
    a.write_at_root(&key, "v1").await;

    // Before the TTL: the old value, from B's cache.
    let seen_before = b.read(&key, CHILD).await;
    let elapsed = began.elapsed();
    assert!(
        elapsed < TTL,
        "the warm read, the write and the read took {elapsed:?}, not under the {TTL:?} TTL: \
         the stale read proves nothing"
    );
    assert_eq!(
        seen_before, "v0",
        "B serves the previous value before the TTL"
    );

    // After the TTL plus the margin: the committed value, with no broadcast.
    b.serves(
        &key,
        CHILD,
        "v1",
        (TTL + MARGIN).saturating_sub(warmed.elapsed()),
    )
    .await
    .expect("B serves the new value once its TTL elapsed");
    let converged_after = began.elapsed();
    eprintln!(
        "dropped broadcast: converged {} ms after the warm read began",
        converged_after.as_millis()
    );
    assert!(
        converged_after + Duration::from_millis(100) >= TTL,
        "converged {converged_after:?} after the warm read began, before the {TTL:?} TTL could \
         expire the entry: something delivered the broadcast"
    );

    // The broker saw the publish and discarded it.
    assert_eq!(platform.broker.cache_invalidations().len(), 1);
    assert_eq!(platform.broker.delivered(), 0, "nothing was delivered");

    assert_clean_stop(&platform, &[&a, &b]).await;
}
