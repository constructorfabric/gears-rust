//! Helpers of the unit tests.
#![allow(clippy::expect_used, reason = "test code")]

use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, Db, DbError, connect_db};

use crate::infra::storage::migrations;

/// An in-memory `SQLite` database with the schema of the gear.
pub async fn inmem_db() -> Db {
    let opts = ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db("sqlite::memory:", opts)
        .await
        .expect("an in-memory database");
    run_migrations_for_testing(&db, migrations::all())
        .await
        .expect("the migrations apply");
    db
}

/// A provider over [`inmem_db`].
pub async fn inmem_provider() -> DBProvider<DbError> {
    DBProvider::new(inmem_db().await)
}

/// A policy decision point for tests.
pub mod pdp {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use authz_resolver_sdk::{
        AuthZResolverApi, BarrierMode, Constraint, EqPredicate, EvaluationBatchRequest,
        EvaluationBatchResponse, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
        InPredicate, Predicate, TenantMode,
    };
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_security::{PlatformSecurityContext, pep_properties};
    use uuid::Uuid;

    /// One decision request as the decision point saw it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Seen {
        /// The action name.
        pub action: String,
        /// The resource type.
        pub resource_type: String,
        /// The resource identifier.
        pub resource_id: Option<Uuid>,
        /// The resource properties, as `name=value`, sorted.
        pub properties: Vec<String>,
        /// The properties the engine said a constraint may be on.
        pub supported: Vec<String>,
        /// Whether the engine asked for constraints.
        pub require_constraints: bool,
        /// The tenant the question is asked for, when the engine named one:
        /// the tenant, whether only that tenant is meant (`root_only`), and
        /// whether barriers are respected.
        pub tenant_context: Option<(Uuid, bool, bool)>,
    }

    /// How [`TestPdp`] answers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        /// Allow, limited to the tenant of the subject.
        OwnTenant,
        /// Allow, with no constraint at all: a plain "yes".
        Plain,
        /// Refuse everything.
        Deny,
        /// Fail, as an unreachable decision point does.
        Fail,
        /// Fail, as a decision point with a fault of its own does.
        Broken,
    }

    /// A decision point that limits every caller to its own tenant, refuses
    /// the actions it was told to refuse, and records what it was asked.
    pub struct TestPdp {
        mode: Mutex<Mode>,
        refused: Mutex<Vec<String>>,
        refused_queues: Mutex<Vec<String>>,
        shared: Mutex<Vec<Uuid>>,
        not_shared: Mutex<Vec<String>>,
        elsewhere: Mutex<Vec<String>>,
        names_queue: std::sync::atomic::AtomicBool,
        limits: Mutex<Vec<(String, serde_json::Value)>>,
        in_flight: std::sync::atomic::AtomicUsize,
        most_in_flight: std::sync::atomic::AtomicUsize,
        seen: Mutex<Vec<Seen>>,
    }

    impl TestPdp {
        /// A decision point in the given mode.
        pub fn new(mode: Mode) -> Self {
            Self {
                mode: Mutex::new(mode),
                refused: Mutex::new(Vec::new()),
                refused_queues: Mutex::new(Vec::new()),
                shared: Mutex::new(Vec::new()),
                not_shared: Mutex::new(Vec::new()),
                elsewhere: Mutex::new(Vec::new()),
                names_queue: std::sync::atomic::AtomicBool::new(false),
                limits: Mutex::new(Vec::new()),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                most_in_flight: std::sync::atomic::AtomicUsize::new(0),
                seen: Mutex::new(Vec::new()),
            }
        }

        /// Limits every permit by one more property of the resource, as a
        /// policy for owners, for one task type or for one queue does: the
        /// permit holds only where `property` is `value`.
        pub fn limit(&self, property: &str, value: impl Into<serde_json::Value>) {
            self.limits
                .lock()
                .expect("not poisoned")
                .push((property.to_owned(), value.into()));
        }

        /// Limits every permit to the resources on which `property` is the
        /// subject that asks: a policy for the creator of a task
        /// (`created_by`), its owner (`owner_id`) or its worker
        /// (`assignee_subject`).
        pub fn limit_to_caller(&self, property: &str) {
            self.limits
                .lock()
                .expect("not poisoned")
                .push((property.to_owned(), serde_json::Value::Null));
        }

        /// Takes back [`TestPdp::limit`] and [`TestPdp::limit_to_caller`].
        pub fn unlimited(&self) {
            self.limits.lock().expect("not poisoned").clear();
        }

        /// Most requests that were being answered at the same time.
        pub fn most_at_once(&self) -> usize {
            self.most_in_flight
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Changes how the decision point answers from now on.
        pub fn set_mode(&self, mode: Mode) {
            *self.mode.lock().expect("not poisoned") = mode;
        }

        /// Refuses one action from now on.
        pub fn refuse(&self, action: &str) {
            self.refused
                .lock()
                .expect("not poisoned")
                .push(action.to_owned());
        }

        /// Refuses every request about this queue from now on, as a policy
        /// that gives a subject some queues only does.
        pub fn refuse_queue(&self, queue: &str) {
            self.refused_queues
                .lock()
                .expect("not poisoned")
                .push(queue.to_owned());
        }

        /// Lets every caller act in these tenants as well as in its own,
        /// as a platform worker that serves several tenants does.
        pub fn also_allow(&self, tenants: &[Uuid]) {
            self.shared
                .lock()
                .expect("not poisoned")
                .extend_from_slice(tenants);
        }

        /// Keeps one action to the caller's own tenant, whatever
        /// [`TestPdp::also_allow`] gave: a subject that may read and retry
        /// in another tenant, and create only in its own.
        pub fn own_tenant_only_for(&self, action: &str) {
            self.not_shared
                .lock()
                .expect("not poisoned")
                .push(action.to_owned());
        }

        /// Allows one action in a tenant that is not the caller's, and in
        /// no other: a policy that gives the action, and not here.
        pub fn elsewhere_only_for(&self, action: &str) {
            self.elsewhere
                .lock()
                .expect("not poisoned")
                .push(action.to_owned());
        }

        /// Limits every permit of a request that names a queue to that
        /// queue, as a decision point that repeats what it was asked does.
        pub fn name_the_queue(&self) {
            self.names_queue
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        /// Takes back what [`TestPdp::also_allow`] gave.
        pub fn only_own_tenant(&self) {
            self.shared.lock().expect("not poisoned").clear();
        }

        /// Stops refusing the actions named with [`TestPdp::refuse`].
        pub fn allow_again(&self) {
            self.refused.lock().expect("not poisoned").clear();
        }

        /// Every request so far.
        pub fn seen(&self) -> Vec<Seen> {
            self.seen.lock().expect("not poisoned").clone()
        }
    }

    #[async_trait]
    impl AuthZResolverApi for TestPdp {
        async fn evaluate(
            &self,
            _ctx: PlatformSecurityContext,
            request: EvaluationRequest,
        ) -> Result<EvaluationResponse, CanonicalError> {
            let mut properties: Vec<String> = request
                .resource
                .properties
                .iter()
                .map(|(name, value)| format!("{name}={}", value.as_str().unwrap_or_default()))
                .collect();
            properties.sort();
            self.seen.lock().expect("not poisoned").push(Seen {
                action: request.action.name.clone(),
                resource_type: request.resource.resource_type.clone(),
                resource_id: request.resource.id,
                properties,
                supported: request.context.supported_properties.clone(),
                require_constraints: request.context.require_constraints,
                tenant_context: request.context.tenant_context.as_ref().and_then(|asked| {
                    asked.root_id.map(|root| {
                        (
                            root,
                            asked.mode == TenantMode::RootOnly,
                            asked.barrier_mode == BarrierMode::Respect,
                        )
                    })
                }),
            });
            // A real decision point answers over the network: requests that
            // are asked together are in flight together.
            {
                use std::sync::atomic::Ordering;
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_in_flight.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            let mode = *self.mode.lock().expect("not poisoned");
            let refused = self
                .refused
                .lock()
                .expect("not poisoned")
                .contains(&request.action.name)
                || request
                    .resource
                    .properties
                    .get(crate::domain::authz::PROP_QUEUE_ID)
                    .and_then(|value| value.as_str())
                    .is_some_and(|queue| {
                        self.refused_queues
                            .lock()
                            .expect("not poisoned")
                            .iter()
                            .any(|refused| refused == queue)
                    });
            let foreign = request
                .resource
                .properties
                .get(pep_properties::OWNER_TENANT_ID)
                .and_then(|value| value.as_str())
                .zip(
                    request
                        .subject
                        .properties
                        .get("tenant_id")
                        .and_then(|value| value.as_str()),
                )
                .is_some_and(|(of_resource, of_subject)| {
                    of_resource != of_subject
                        && !self
                            .shared
                            .lock()
                            .expect("not poisoned")
                            .iter()
                            .any(|extra| extra.to_string() == of_resource)
                });
            match mode {
                Mode::Fail => Err(CanonicalError::service_unavailable()
                    .with_detail("the decision point is not reachable")
                    .create()),
                Mode::Broken => {
                    Err(CanonicalError::internal("a fault of the decision point").create())
                }
                // As the tenant-tree decision point does: one resource of
                // a tenant the subject is not of is refused, not scoped.
                Mode::OwnTenant | Mode::Plain if request.resource.id.is_some() && foreign => {
                    Ok(EvaluationResponse {
                        decision: false,
                        context: EvaluationResponseContext::default(),
                    })
                }
                Mode::Deny => Ok(EvaluationResponse {
                    decision: false,
                    context: EvaluationResponseContext::default(),
                }),
                // As the tenant-tree decision point does: a request that
                // names one resource must say whose resource it is.
                Mode::OwnTenant | Mode::Plain
                    if request.resource.id.is_some()
                        && !request
                            .resource
                            .properties
                            .contains_key(pep_properties::OWNER_TENANT_ID) =>
                {
                    Ok(EvaluationResponse {
                        decision: false,
                        context: EvaluationResponseContext::default(),
                    })
                }
                Mode::OwnTenant | Mode::Plain if refused => Ok(EvaluationResponse {
                    decision: false,
                    context: EvaluationResponseContext::default(),
                }),
                Mode::Plain => Ok(EvaluationResponse {
                    decision: true,
                    context: EvaluationResponseContext::default(),
                }),
                Mode::OwnTenant => {
                    let tenant = request
                        .subject
                        .properties
                        .get("tenant_id")
                        .and_then(|value| value.as_str())
                        .and_then(|text| Uuid::parse_str(text).ok());
                    let own_only = self
                        .not_shared
                        .lock()
                        .expect("not poisoned")
                        .contains(&request.action.name);
                    let elsewhere = self
                        .elsewhere
                        .lock()
                        .expect("not poisoned")
                        .contains(&request.action.name);
                    let shared = if own_only || elsewhere {
                        Vec::new()
                    } else {
                        self.shared.lock().expect("not poisoned").clone()
                    };
                    // A tenant no caller of a test is in.
                    let tenant = if elsewhere {
                        Some(Uuid::from_u128(0xE15E_0000_0000_4000_8000_0000_0000_0001))
                    } else {
                        tenant
                    };
                    let asked_queue = request
                        .resource
                        .properties
                        .get(crate::domain::authz::PROP_QUEUE_ID)
                        .filter(|_| self.names_queue.load(std::sync::atomic::Ordering::SeqCst))
                        .map(|queue| {
                            Predicate::Eq(EqPredicate {
                                property: crate::domain::authz::PROP_QUEUE_ID.to_owned(),
                                value: queue.clone(),
                            })
                        });
                    // `Null` stands for the subject that asks.
                    let caller = serde_json::Value::String(request.subject.id.to_string());
                    let equal = |(property, value): &(String, serde_json::Value)| {
                        Predicate::Eq(EqPredicate {
                            property: property.clone(),
                            value: if value.is_null() {
                                caller.clone()
                            } else {
                                value.clone()
                            },
                        })
                    };
                    let limits = self.limits.lock().expect("not poisoned").clone();
                    let constraints = tenant
                        .map(|id| Constraint {
                            predicates: std::iter::once(Predicate::In(InPredicate::new(
                                pep_properties::OWNER_TENANT_ID,
                                std::iter::once(id).chain(shared),
                            )))
                            .chain(limits.iter().map(equal))
                            .chain(asked_queue)
                            .collect(),
                        })
                        .into_iter()
                        .collect();
                    Ok(EvaluationResponse {
                        decision: true,
                        context: EvaluationResponseContext {
                            constraints,
                            ..Default::default()
                        },
                    })
                }
            }
        }

        async fn evaluate_batch(
            &self,
            ctx: PlatformSecurityContext,
            request: EvaluationBatchRequest,
        ) -> Result<EvaluationBatchResponse, CanonicalError> {
            authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, request).await
        }
    }
}

/// A security context of a subject in a tenant.
pub fn ctx_of(subject: uuid::Uuid, tenant: uuid::Uuid) -> toolkit_security::SecurityContext {
    toolkit_security::SecurityContext::builder()
        .subject_id(subject)
        .subject_tenant_id(tenant)
        .build()
        .expect("a valid context")
}

/// A task engine over an in-memory database, a test registry and a test
/// decision point.
pub mod engine {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use types_registry_sdk::testing_platform::MockTypesRegistry;

    use super::pdp::{Mode, TestPdp};
    use crate::config::TaskEngineConfig;
    use crate::domain::authz::Authorizer;
    use crate::domain::repos::Leadership;
    use crate::domain::service::{
        BackgroundService, ClaimService, DbProvider, QueueService, TaskService, WorkService,
    };
    use crate::domain::signals::Signals;
    use crate::infra::catalog::RegistryCatalog;
    use crate::infra::gts::publication_entities;
    use crate::infra::publisher::Events;
    use crate::infra::storage::background_store::SqlBackgroundStore;
    use crate::infra::storage::claim_store::SqlClaimStore;
    use crate::infra::storage::queue_store::SqlQueueStore;
    use crate::infra::storage::task_store::SqlTaskStore;
    use crate::infra::storage::work_store::SqlWorkStore;

    /// The operator tenant of every test engine: its subjects may hold and
    /// release queues.
    pub const OPERATOR_TENANT: uuid::Uuid =
        uuid::Uuid::from_u128(0x0a0b_0c0d_0000_4000_8000_0000_0000_0001);

    /// A task type of the tests: its input needs a `report_id`.
    pub const EXPORT_TYPE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.export.v1~";

    /// The document of a task type derived from the base task type.
    pub fn task_type_document(id: &str, input: &Value, traits: &Value) -> Value {
        json!({
            "$id": format!("gts://{id}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                {"$ref": "gts://gts.cf.core.tasks.task.v1~"},
                {"type": "object", "properties": {"input": input}}
            ],
            "x-gts-traits": traits
        })
    }

    /// A registry with everything the engine publishes and [`EXPORT_TYPE`].
    pub fn registry() -> Arc<MockTypesRegistry> {
        let registry = Arc::new(MockTypesRegistry::new());
        for (id, document) in publication_entities().expect("the documents are valid") {
            registry.seed(id.as_ref(), document);
        }
        let input = json!({
            "type": "object",
            "properties": {"report_id": {"type": "string", "minLength": 1}},
            "required": ["report_id"]
        });
        registry.seed(
            EXPORT_TYPE,
            task_type_document(EXPORT_TYPE, &input, &json!({})),
        );
        registry
    }

    /// A single instance: it works on every background shard.
    pub struct EveryShard;

    #[async_trait::async_trait]
    impl Leadership for EveryShard {
        async fn held(&self, shards: u16) -> Vec<u16> {
            (0..shards).collect()
        }
    }

    /// The parts of a test engine.
    #[allow(dead_code, reason = "not every test file uses every part")]
    pub struct Engine {
        /// The task service.
        pub tasks: TaskService<SqlTaskStore>,
        /// The claim service.
        pub claims: ClaimService<SqlClaimStore>,
        /// The worker service.
        pub work: WorkService<SqlWorkStore>,
        /// The queue operations.
        pub queues: QueueService<SqlQueueStore>,
        /// The background work; a test runs its rounds by hand.
        pub background: BackgroundService<SqlBackgroundStore>,
        /// The decision point.
        pub pdp: Arc<TestPdp>,
        /// The registry.
        pub registry: Arc<MockTypesRegistry>,
        /// The database.
        pub db: Arc<DbProvider>,
        /// The wake-ups of the parked claims of this node.
        pub signals: Arc<Signals>,
        /// The database handle, to start another node on it.
        pub raw_db: toolkit_db::Db,
        /// The store.
        pub store: Arc<SqlTaskStore>,
        /// The configuration.
        pub config: Arc<TaskEngineConfig>,
        /// Task types, queues and entry types.
        pub catalog: Arc<RegistryCatalog>,
    }

    impl Engine {
        /// Another engine instance on the same database, with its own
        /// signals and its own ready index: what happens here is not
        /// signalled there.
        pub fn other_node(&self) -> Engine {
            engine_on((*self.config).clone(), self.raw_db.clone(), Events::none())
        }

        /// Marks `places` of the limit of a queue as held in one shard
        /// of its counter: what tasks hold that were claimed while the
        /// counter had another shard layout.
        pub async fn hold_places(&self, queue: &str, shard: i16, places: i32) {
            use crate::domain::catalog::Catalog;
            use crate::domain::dispatch::SlotKey;
            use crate::infra::storage::counters;

            let ctx = super::ctx_of(uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            let queue = self.catalog.queue(&ctx, queue).await.expect("the queue");
            let key = SlotKey {
                tenant: None,
                queue: queue.uuid,
            };
            let engine = toolkit_security::AccessScope::allow_all();
            let conn = self.db.conn().expect("a connection");
            let now = time::OffsetDateTime::now_utc();
            counters::ensure_slot_row(&conn, &engine, (key, shard), places, now)
                .await
                .expect("a counter row");
            let held = counters::change_slot(&conn, &engine, (key, shard), places, places, now)
                .await
                .expect("a counter");
            assert!(held, "the places are held");
        }

        /// How many ready signals the queue got on this node so far. The
        /// first call makes the node listen to the queue, as a claim does:
        /// a signal for a queue nobody listens to is not counted.
        pub async fn ready_signals(&self, queue: &str) -> u64 {
            use crate::domain::catalog::Catalog;

            let ctx = super::ctx_of(uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
            let queue = self.catalog.queue(&ctx, queue).await.expect("the queue");
            self.signals.queue(queue.uuid).generation()
        }

        /// The engine as the REST handlers receive it.
        pub fn into_state(self) -> Arc<crate::gear::State> {
            let gate = Arc::new(crate::domain::gate::Gate::new(&self.config.admission));
            Arc::new(crate::gear::State {
                config: self.config,
                signals: self.signals,
                gate,
                hub: Arc::new(toolkit::client_hub::ClientHub::new()),
                db: self.db,
                catalog: self.catalog,
                authorizer: Authorizer::new(self.pdp),
                tasks: Arc::new(self.tasks),
                claims: Arc::new(self.claims),
                work: Arc::new(self.work),
                queues: Arc::new(self.queues),
                background: Arc::new(self.background),
            })
        }
    }

    /// A test engine with the given configuration.
    pub async fn engine_with(config: TaskEngineConfig) -> Engine {
        engine_on(config, super::inmem_db().await, Events::none())
    }

    /// A test engine over `db` that sends its events to `events`.
    pub fn engine_on(mut config: TaskEngineConfig, db: toolkit_db::Db, events: Events) -> Engine {
        config.queue_holds.operator_tenant_ids.push(OPERATOR_TENANT);
        let raw_db = db.clone();
        let db = Arc::new(DbProvider::new(db));
        let registry = registry();
        let pdp = Arc::new(TestPdp::new(Mode::OwnTenant));
        let config = Arc::new(config);
        let store = Arc::new(SqlTaskStore::with_events(&config, events.clone()));
        let catalog = Arc::new(RegistryCatalog::new(
            registry.clone(),
            config.trust_limits.clone(),
        ));
        let signals = Arc::new(Signals::new());
        let progress = Arc::new(crate::domain::progress::ProgressCache::default());
        let tasks = TaskService::new(
            Arc::clone(&db),
            Arc::clone(&store),
            catalog.clone(),
            Authorizer::new(pdp.clone()),
            Arc::clone(&config),
            Arc::clone(&signals),
            Arc::clone(&progress),
        );
        let claims = ClaimService::new(
            Arc::clone(&db),
            Arc::new(SqlClaimStore::with_events(&config, events.clone())),
            catalog.clone(),
            Authorizer::new(pdp.clone()),
            Arc::clone(&config),
            Arc::clone(&signals),
        );
        let work = WorkService::new(
            Arc::clone(&db),
            Arc::new(SqlWorkStore::with_events(&config, events.clone())),
            catalog.clone(),
            Authorizer::new(pdp.clone()),
            Arc::clone(&config),
            Arc::clone(&signals),
            Arc::clone(&progress),
        );
        let queues = QueueService::new(
            Arc::clone(&db),
            Arc::new(SqlQueueStore::with_events(&config, events.clone())),
            catalog.clone(),
            Authorizer::new(pdp.clone()),
            Arc::clone(&config),
            Arc::clone(&signals),
        );
        let background = BackgroundService::new(
            Arc::clone(&db),
            Arc::new(SqlBackgroundStore::with_events(&config, events)),
            Arc::new(EveryShard),
            Arc::clone(&config),
            Arc::clone(&signals),
        );
        Engine {
            tasks,
            claims,
            work,
            queues,
            background,
            pdp,
            registry,
            db,
            signals,
            raw_db,
            store,
            config,
            catalog,
        }
    }

    /// A test engine with the default configuration.
    pub async fn engine() -> Engine {
        engine_with(TaskEngineConfig::default()).await
    }
}

/// Queues of the tests.
pub mod queues {
    use serde_json::json;
    use types_registry_sdk::testing_platform::MockTypesRegistry;

    /// A `fifo` queue without limits.
    pub const FIFO: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.fifo.v1";
    /// A `round_robin` queue: 3 tasks at once, 2 per tenant.
    pub const LIMITED: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.limited.v1";

    /// Adds [`FIFO`] and [`LIMITED`] to the registry.
    pub fn seed(registry: &MockTypesRegistry) {
        registry.seed(
            FIFO,
            json!({"id": FIFO, "tenant_fairness": "fifo", "default_priority": 100}),
        );
        registry.seed(
            LIMITED,
            json!({
                "id": LIMITED,
                "global_concurrency_limit": 3,
                "per_tenant_concurrency_limit": 2,
                "default_priority": 100
            }),
        );
    }
}
