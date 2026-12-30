//! The writer and the read against graph storage's own service over its
//! in-memory store: real type registration, schema validation, compare-and-set,
//! idempotency receipts and soft delete. A scripted wrapper around that client
//! loses answers, fails, hangs or holds calls where a case needs it.

use std::collections::{BTreeSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use graph_storage::config::GraphStorageConfig;
use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
use graph_storage::domain::local_client::GraphStorageLocalClient;
use graph_storage::domain::service::GraphServices;
use graph_storage::infra::embedding::fake::FakeEmbeddingProvider;
use graph_storage::infra::fake_store::{FakeGraphEngine, FakeGraphStore};
use graph_storage_sdk::GraphStorageClientV1;
use graph_storage_sdk::models::{
    DeleteOutcome, EdgeKey, EdgeSpec, GraphRevision, GtsTypeId, IngestOutcome, IngestRequest,
    NeighborhoodRequest, NodeKey, NodeRow, NodeSpec, NodeView, Page, RegisteredType, SearchRequest,
    SearchResponse, TraversalResponse, TraverseRequest, TruncationReason, TypeQuery, TypeRecord,
    TypeRegistration, TypeRegistrationOptions,
};
use serde_json::{Value, json};
use tokio::sync::Barrier;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_canonical_errors::resource_error;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

use super::reader::{GraphProfileSource, MAX_FACTS, MAX_PROFILE_NODES};
use super::root::{FirstGeneration, PayloadCounter, Root, root_key};
use super::types::GraphTypes;
use super::writer::{
    DEFAULT_ATTEMPTS, FactRemoval, GraphPlanWriter, SoftDelete, WriterPorts, pauses, resendable,
};
use super::{DEFAULT_CALL_TIMEOUT, graph_error};
use crate::domain::error::DomainError;
use crate::domain::plan::{Change, NodeKey as FactKey, Origin, Plan, Property, Step};
use crate::domain::planner::processing::{PlanWriter, ProfileSource, Written};
use crate::domain::profile::{Category, Profile};
use crate::domain::profile_read::{OriginKind, StoredFact, StoredProfiles};
use crate::domain::subject_settings::SubjectKey;
use crate::test_support::{add_value, by_a_person, connector_plan, replace_property};

/// Builds the canonical errors graph storage answers with.
#[resource_error(gts_id!("cf.construct.test.graph.v1~"))]
struct GraphTestError;

/// Admits every call, scoped to the caller's own tenant, like a real PDP.
struct AllowInOwnTenant;

#[async_trait]
impl AuthZResolverApi for AllowInOwnTenant {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tenant = request
            .subject
            .properties
            .get("tenant_id")
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .unwrap_or_else(Uuid::nil);
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        [tenant],
                    ))],
                }],
                ..Default::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// Graph storage's real service over its in-memory store.
fn graph_storage() -> Arc<dyn GraphStorageClientV1> {
    graph_storage_with(GraphStorageConfig::default())
}

/// [`graph_storage`] with its configuration.
fn graph_storage_with(config: GraphStorageConfig) -> Arc<dyn GraphStorageClientV1> {
    let store = Arc::new(FakeGraphStore::new());
    let engine = Arc::new(FakeGraphEngine::new(Arc::clone(&store)));
    let embedding = EmbeddingCoordinator::new(
        Arc::new(FakeEmbeddingProvider::new(384)),
        SpaceState::Active { epoch: 1 },
        8 * 1024,
    );
    let services = Arc::new(GraphServices::new(
        config.validated().expect("the configuration is valid"),
        store,
        engine,
        PolicyEnforcer::new(Arc::new(AllowInOwnTenant)),
        embedding,
    ));
    Arc::new(GraphStorageLocalClient::new(services))
}

/// Construct's processing identity in one tenant.
fn construct_in(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant)
        .build()
        .unwrap()
}

// --- A scripted graph storage ---------------------------------------------

/// What one ingest does.
enum Ingest {
    /// Hand it to graph storage.
    Forward,
    /// Hand it to graph storage, then lose the answer.
    LoseAnswer,
    /// Fail without reaching graph storage.
    Fail(fn() -> CanonicalError),
    /// Never answer.
    Hang,
    /// Hand this other write to graph storage, then fail without reaching it:
    /// another write lands while this one's result is unknown.
    Compete(Box<IngestRequest>),
}

fn unavailable() -> CanonicalError {
    CanonicalError::service_unavailable().create()
}

fn aborted(reason: &str) -> CanonicalError {
    GraphTestError::aborted("aborted")
        .with_reason(reason)
        .create()
}

fn throttled() -> CanonicalError {
    GraphTestError::resource_exhausted("too many requests")
        .with_quota_violation("ingest", "rate limit")
        .create()
}

fn serialization() -> CanonicalError {
    aborted("SERIALIZATION")
}

fn cas_conflict() -> CanonicalError {
    aborted("CAS_CONFLICT")
}

/// Graph storage that does, per ingest, what the case scripts, and otherwise
/// passes every call through.
pub(super) struct Scripted {
    inner: Arc<dyn GraphStorageClientV1>,
    ingests: Mutex<VecDeque<Ingest>>,
    ingest_calls: AtomicU32,
    keys: Mutex<Vec<Option<String>>>,
    /// Holds every ingest until the given number of them wait, so writes that
    /// read the same profile both reach the compare-and-set.
    hold_ingests: Mutex<Option<Arc<Barrier>>>,
    /// The time of every ingest, in the order they were sent.
    sent_at: Mutex<Vec<tokio::time::Instant>>,
    /// Every traversal asked for.
    reads: Mutex<Vec<TraverseRequest>>,
    /// Marks every traversal as cut short for this reason.
    cut_reads: Mutex<Option<TruncationReason>>,
    /// Marks this many of the next traversals as seeing more than one graph
    /// state.
    torn_reads: AtomicU32,
    /// Gives every traversed edge this type instead of its own.
    retype_edges: Mutex<Option<String>>,
    hang_reads: AtomicBool,
    registrations: AtomicU32,
    fail_next_registration: AtomicBool,
    conflict_next_registration: AtomicBool,
    /// Every node listing asked for.
    listings: Mutex<Vec<toolkit_odata::ODataQuery>>,
    /// Rows added to every node listing.
    extra_rows: Mutex<Vec<NodeRow>>,
    /// The cursor every node listing names for its next page.
    next_cursor: Mutex<Option<String>>,
    /// Fails every edge delete.
    pub(super) fail_edge_deletes: AtomicBool,
}

impl Scripted {
    pub(super) fn over(inner: Arc<dyn GraphStorageClientV1>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            ingests: Mutex::default(),
            ingest_calls: AtomicU32::new(0),
            keys: Mutex::default(),
            hold_ingests: Mutex::default(),
            sent_at: Mutex::default(),
            reads: Mutex::default(),
            cut_reads: Mutex::default(),
            torn_reads: AtomicU32::new(0),
            retype_edges: Mutex::default(),
            hang_reads: AtomicBool::new(false),
            registrations: AtomicU32::new(0),
            fail_next_registration: AtomicBool::new(false),
            conflict_next_registration: AtomicBool::new(false),
            listings: Mutex::default(),
            extra_rows: Mutex::default(),
            next_cursor: Mutex::default(),
            fail_edge_deletes: AtomicBool::new(false),
        })
    }

    fn script(&self, ingests: impl IntoIterator<Item = Ingest>) {
        self.ingests.lock().unwrap().extend(ingests);
    }

    fn hold_ingests(&self, writers: usize) {
        *self.hold_ingests.lock().unwrap() = Some(Arc::new(Barrier::new(writers)));
    }
}

#[async_trait]
impl GraphStorageClientV1 for Scripted {
    async fn register_types_with(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, CanonicalError> {
        self.registrations.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_registration.swap(false, Ordering::SeqCst) {
            return Err(unavailable());
        }
        if self
            .conflict_next_registration
            .swap(false, Ordering::SeqCst)
        {
            return Err(cas_conflict());
        }
        self.inner.register_types_with(ctx, batch, options).await
    }
    async fn count_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<graph_storage_sdk::models::NodeCount, CanonicalError> {
        self.inner.count_nodes(ctx, type_patterns, query).await
    }
    async fn get_type(
        &self,
        ctx: &SecurityContext,
        type_id: &GtsTypeId,
    ) -> Result<TypeRecord, CanonicalError> {
        self.inner.get_type(ctx, type_id).await
    }
    async fn list_types(
        &self,
        ctx: &SecurityContext,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, CanonicalError> {
        self.inner.list_types(ctx, query).await
    }
    async fn ingest(
        &self,
        ctx: &SecurityContext,
        request: IngestRequest,
    ) -> Result<IngestOutcome, CanonicalError> {
        self.ingest_calls.fetch_add(1, Ordering::SeqCst);
        self.sent_at
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        self.keys
            .lock()
            .unwrap()
            .push(request.idempotency_key.clone());
        let hold = self.hold_ingests.lock().unwrap().clone();
        if let Some(barrier) = hold {
            barrier.wait().await;
        }
        let step = self
            .ingests
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ingest::Forward);
        match step {
            Ingest::Forward => self.inner.ingest(ctx, request).await,
            Ingest::LoseAnswer => {
                let _committed = self.inner.ingest(ctx, request).await;
                Err(unavailable())
            }
            Ingest::Fail(error) => Err(error()),
            Ingest::Compete(other) => {
                self.inner
                    .ingest(ctx, *other)
                    .await
                    .expect("the other write lands");
                Err(unavailable())
            }
            Ingest::Hang => std::future::pending().await,
        }
    }
    async fn delete_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
    ) -> Result<DeleteOutcome, CanonicalError> {
        self.inner.delete_node(ctx, node_key).await
    }
    async fn delete_edge(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
    ) -> Result<DeleteOutcome, CanonicalError> {
        if self.fail_edge_deletes.load(Ordering::SeqCst) {
            return Err(unavailable());
        }
        self.inner.delete_edge(ctx, edge_key).await
    }
    async fn get_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
        adjacency_limit: Option<u32>,
    ) -> Result<NodeView, CanonicalError> {
        self.inner.get_node(ctx, node_key, adjacency_limit).await
    }
    async fn project_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<NodeRow>, CanonicalError> {
        self.listings.lock().unwrap().push(query.clone());
        let scripted_next = self.next_cursor.lock().unwrap().is_some();
        if scripted_next && query.cursor.is_some() {
            // The page after a scripted cursor: the last, and empty.
            return Ok(toolkit_odata::Page {
                items: Vec::new(),
                page_info: toolkit_odata::PageInfo {
                    next_cursor: None,
                    prev_cursor: None,
                    limit: query.limit.unwrap_or_default(),
                },
            });
        }
        let mut page = self.inner.project_nodes(ctx, type_patterns, query).await?;
        page.items
            .extend(self.extra_rows.lock().unwrap().iter().cloned());
        if let Some(next) = self.next_cursor.lock().unwrap().clone() {
            page.page_info.next_cursor = Some(next);
        }
        Ok(page)
    }
    async fn search(
        &self,
        ctx: &SecurityContext,
        request: SearchRequest,
    ) -> Result<SearchResponse, CanonicalError> {
        self.inner.search(ctx, request).await
    }
    async fn traverse(
        &self,
        ctx: &SecurityContext,
        request: TraverseRequest,
    ) -> Result<TraversalResponse, CanonicalError> {
        self.reads.lock().unwrap().push(request.clone());
        if self.hang_reads.load(Ordering::SeqCst) {
            return std::future::pending().await;
        }
        let mut response = self.inner.traverse(ctx, request).await?;
        if let Some(reason) = *self.cut_reads.lock().unwrap() {
            response.truncated = Some(reason);
        }
        if self
            .torn_reads
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            response.consistent_snapshot = false;
        }
        if let Some(type_id) = self.retype_edges.lock().unwrap().clone() {
            for edge in &mut response.edges {
                edge.edge_type_id.clone_from(&type_id);
            }
        }
        Ok(response)
    }
    async fn neighborhood(
        &self,
        ctx: &SecurityContext,
        request: NeighborhoodRequest,
    ) -> Result<TraversalResponse, CanonicalError> {
        self.inner.neighborhood(ctx, request).await
    }
    async fn revision(&self, ctx: &SecurityContext) -> Result<GraphRevision, CanonicalError> {
        self.inner.revision(ctx).await
    }
}

// --- One subject's profile ----------------------------------------------------

pub(super) struct Profiles {
    pub(super) client: Arc<dyn GraphStorageClientV1>,
    pub(super) ctx: SecurityContext,
    pub(super) tenant: Uuid,
    pub(super) subject: Uuid,
}

impl Profiles {
    pub(super) fn new() -> Self {
        let tenant = Uuid::new_v4();
        Self {
            client: graph_storage(),
            ctx: construct_in(tenant),
            tenant,
            subject: Uuid::new_v4(),
        }
    }

    /// Another subject's profile in the same graph storage and tenant.
    pub(super) fn neighbour(&self) -> Self {
        Self {
            client: Arc::clone(&self.client),
            ctx: self.ctx.clone(),
            tenant: self.tenant,
            subject: Uuid::new_v4(),
        }
    }

    pub(super) fn writer_with(
        client: Arc<dyn GraphStorageClientV1>,
        removal: Arc<dyn FactRemoval>,
    ) -> GraphPlanWriter {
        GraphPlanWriter::new(WriterPorts {
            client: Arc::clone(&client),
            types: Arc::new(GraphTypes::new(client)),
            version: Arc::new(PayloadCounter),
            removal,
            generations: Arc::new(FirstGeneration),
            tenants: Arc::new(crate::test_support::MemoryDeletionStore::default()),
        })
    }

    pub(super) fn writer(&self) -> GraphPlanWriter {
        Self::writer_with(
            Arc::clone(&self.client),
            Arc::new(SoftDelete::new(Arc::clone(&self.client))),
        )
    }

    /// A writer over the scripted graph storage; deletes go straight through.
    pub(super) fn scripted_writer(&self, scripted: &Arc<Scripted>) -> GraphPlanWriter {
        Self::writer_with(
            Arc::clone(scripted) as Arc<dyn GraphStorageClientV1>,
            Arc::new(SoftDelete::new(Arc::clone(&self.client))),
        )
    }

    pub(super) fn reader(&self) -> GraphProfileSource {
        GraphProfileSource::new(
            Arc::clone(&self.client),
            Arc::new(PayloadCounter),
            Arc::new(FirstGeneration),
            crate::test_support::no_retention(),
        )
    }

    pub(super) async fn read(&self) -> Profile {
        self.reader()
            .read(&self.ctx, self.tenant, self.subject)
            .await
            .expect("the profile reads")
    }

    pub(super) async fn stored(&self) -> Vec<StoredFact> {
        self.reader()
            .stored(&self.ctx, self.subject_key())
            .await
            .expect("the facts read")
    }

    /// A record's plan for this subject, built on `version`.
    pub(super) fn plan(&self, version: Option<u64>, steps: Vec<Step>) -> Plan {
        let mut plan = connector_plan(steps);
        plan.tenant_id = self.tenant;
        plan.subject_id = self.subject;
        plan.profile_version = version;
        plan
    }

    pub(super) async fn write(&self, version: Option<u64>, steps: Vec<Step>) -> Written {
        self.writer()
            .write(&self.ctx, &self.plan(version, steps))
            .await
            .expect("the write runs")
    }

    /// A write a case starts from; it has to land.
    pub(super) async fn given(&self, version: Option<u64>, steps: Vec<Step>) {
        assert_eq!(self.write(version, steps).await, Written::Stored);
    }

    /// Send `request` to graph storage as it is, past the writer.
    pub(super) async fn ingest_directly(&self, request: IngestRequest) {
        self.client.ingest(&self.ctx, request).await.unwrap();
    }

    pub(super) fn subject_key(&self) -> SubjectKey {
        SubjectKey {
            tenant_id: self.tenant,
            subject_id: self.subject,
        }
    }

    pub(super) async fn root(&self) -> Option<Root> {
        let key = root_key(&self.subject_key());
        match self.client.get_node(&self.ctx, &key.0, None).await {
            Ok(node) => {
                Some(Root::from_payload(&key, self.subject, node.payload.as_ref()).unwrap())
            }
            Err(CanonicalError::NotFound { .. }) => None,
            Err(err) => panic!("root read: {err}"),
        }
    }

    pub(super) async fn is_live(&self, key: &str) -> bool {
        self.client
            .get_node(&self.ctx, &key.to_owned(), None)
            .await
            .is_ok()
    }
}

fn skills(name: &str) -> Value {
    json!({ "name": name })
}

fn add_skill(name: &str) -> Step {
    add_value("project", "project", skills(name))
}

fn key_of(step: &Step) -> String {
    match &step.change {
        Change::AddEntity { key, .. } | Change::ReplaceEntity { key, .. } => key.0.clone(),
        other => panic!("no new key in {other:?}"),
    }
}

fn replace(old: &str, name: &str) -> Step {
    Step {
        entity_kind: "project".to_owned(),
        change: Change::ReplaceEntity {
            old: FactKey(old.to_owned()),
            key: FactKey(format!("construct:{}", Uuid::new_v4())),
            owner: None,
            properties: vec![Property::new("project", skills(name))],
        },
        confidence: Some(0.9),
    }
}

fn remove(old: &str) -> Step {
    Step {
        entity_kind: "project".to_owned(),
        change: Change::RemoveEntity {
            entity: FactKey(old.to_owned()),
        },
        confidence: Some(0.9),
    }
}

fn values(profile: &Profile) -> Vec<(Category, String, Value)> {
    let mut values: Vec<_> = profile
        .facts
        .iter()
        .map(|fact| (fact.category, fact.property.clone(), fact.value.clone()))
        .collect();
    values.sort_by_key(|(_, property, value)| format!("{property}{value}"));
    values
}

fn skill_values(names: &[&str]) -> Vec<(Category, String, Value)> {
    names
        .iter()
        .map(|name| (Category::PROJECT, "project".to_owned(), skills(name)))
        .collect()
}

// --- Writing and reading -----------------------------------------------------

#[tokio::test]
async fn a_subject_without_a_profile_reads_empty() {
    let profiles = Profiles::new();

    assert_eq!(
        profiles.read().await,
        Profile {
            version: None,
            facts: Vec::new(),
            links: Vec::new(),
            marks: Vec::new(),
            candidates: Vec::new(),
        }
    );
}

#[tokio::test]
async fn a_first_plan_creates_the_root_and_reads_back_whole() {
    let profiles = Profiles::new();

    let written = profiles
        .write(
            None,
            vec![
                add_value("me", "me", json!({ "name": "Ada Lovelace" })),
                add_skill("Rust"),
            ],
        )
        .await;

    assert_eq!(written, Written::Stored);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1));
    assert_eq!(
        values(&profile),
        [
            (
                Category::ME,
                "me".to_owned(),
                json!({ "name": "Ada Lovelace" })
            ),
            (Category::PROJECT, "project".to_owned(), skills("Rust")),
        ]
    );
}

#[tokio::test]
async fn a_replace_stores_the_new_fact_and_removes_the_old_in_one_write() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;

    let written = profiles.write(Some(1), vec![replace(&old, "Go")]).await;

    assert_eq!(written, Written::Stored);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(2));
    assert_eq!(values(&profile), skill_values(&["Go"]));
    assert!(
        !profiles.is_live(&old).await,
        "the old fact is soft-deleted"
    );
}

#[tokio::test]
async fn a_removal_that_is_done_drops_off_the_root_on_the_next_write() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    profiles.given(Some(1), vec![replace(&old, "Go")]).await;
    assert_eq!(
        profiles.root().await.unwrap().removals,
        BTreeSet::from([FactKey(old.clone())])
    );

    let written = profiles.write(Some(2), vec![add_skill("Zig")]).await;

    assert_eq!(written, Written::Stored);
    assert!(profiles.root().await.unwrap().removals.is_empty());
    assert_eq!(values(&profiles.read().await), skill_values(&["Go", "Zig"]));
}

#[tokio::test]
async fn a_removed_fact_is_gone_from_the_next_read() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first, add_skill("Go")]).await;

    profiles.given(Some(1), vec![remove(&old)]).await;

    assert_eq!(values(&profiles.read().await), skill_values(&["Go"]));
}

/// A plan of the record `provenance` on `version` that names the stored node `key` again and has no step.
fn restating(profiles: &Profiles, version: u64, key: &str, provenance: &str) -> Plan {
    let mut plan = profiles.plan(Some(version), Vec::new());
    if let Origin::Connector { provenance: p, .. } = &mut plan.origin {
        provenance.clone_into(p);
    }
    plan.restated = vec![FactKey(key.to_owned())];
    plan
}

fn provenances(fact: &StoredFact) -> Vec<&str> {
    fact.sources
        .records
        .iter()
        .map(|record| record.provenance.as_str())
        .collect()
}

#[tokio::test]
async fn a_record_that_names_a_fact_again_adds_itself_to_its_sources_and_changes_nothing_else() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let key = key_of(&first);
    profiles.given(None, vec![first]).await;
    let before = profiles.stored().await.remove(0);
    let writer = profiles.writer();

    let again = restating(&profiles, 1, &key, "chat_engine/thread-42/msg-8");
    let written = writer.write(&profiles.ctx, &again).await.unwrap();
    let repeated = restating(&profiles, 2, &key, "chat_engine/thread-42/msg-8");
    let repeated_written = writer.write(&profiles.ctx, &repeated).await.unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(repeated_written, Written::Stored);
    assert_eq!(
        profiles.read().await.version,
        Some(2),
        "a record the node lists already writes nothing"
    );
    let after = profiles.stored().await.remove(0);
    assert_eq!(
        provenances(&after),
        ["chat_engine/thread-42/msg-7", "chat_engine/thread-42/msg-8"]
    );
    assert!(!after.sources.person_mark);
    assert_eq!(after.learned[..before.learned.len()], before.learned[..]);
    assert_eq!(after.learned.len(), before.learned.len() + 1);
    let unchanged = |fact: &StoredFact| (fact.value.clone(), fact.origin, fact.produced_at);
    assert_eq!(unchanged(&after), unchanged(&before));
}

#[tokio::test]
async fn a_step_on_a_fact_the_record_names_again_wins_over_adding_the_record() {
    let profiles = Profiles::new();
    let rust = add_skill("Rust");
    let go = add_skill("Go");
    let (rust_key, go_key) = (key_of(&rust), key_of(&go));
    profiles.given(None, vec![rust, go]).await;
    let mut plan = restating(&profiles, 1, &rust_key, "chat_engine/thread-42/msg-8");
    plan.restated.push(FactKey(go_key.clone()));
    plan.steps = vec![
        remove(&rust_key),
        Step {
            entity_kind: "project".to_owned(),
            change: Change::ReplaceEntity {
                old: FactKey(go_key.clone()),
                key: FactKey(go_key.clone()),
                owner: None,
                properties: vec![Property::new("project", skills("Golang"))],
            },
            confidence: Some(0.9),
        },
    ];

    // The removed node stays in graph storage, so a write of it would show.
    let broken = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(BrokenRemoval));

    let written = broken.write(&profiles.ctx, &plan).await.unwrap();

    assert_eq!(written, Written::Stored);
    let removed = profiles
        .client
        .get_node(&profiles.ctx, &rust_key, None)
        .await
        .unwrap();
    assert_eq!(
        removed.payload.unwrap()["learned"],
        json!([{
            "tool": "connector-a",
            "message": "chat_engine/thread-42/msg-7",
            "record": { "connector": "connector-a", "provenance": "chat_engine/thread-42/msg-7", "version": "v1" },
        }]),
        "the removed node is not written"
    );
    let stored = profiles.stored().await;
    assert_eq!(stored.len(), 1, "the removed fact is not read");
    assert_eq!(stored[0].value, skills("Golang"));
    assert_eq!(
        provenances(&stored[0]),
        ["chat_engine/thread-42/msg-7", "chat_engine/thread-42/msg-8"]
    );
}

#[tokio::test]
async fn a_plan_built_on_an_older_profile_conflicts_and_stores_nothing() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;

    let stale_new_subject = profiles.write(None, vec![add_skill("Go")]).await;
    let stale_version = profiles.write(Some(7), vec![add_skill("Go")]).await;

    assert_eq!(stale_new_subject, Written::Conflict);
    assert_eq!(stale_version, Written::Conflict);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1));
    assert_eq!(profile.facts.len(), 1);
}

/// Two writes that both read `version` and both reach the ingest: the root's
/// compare-and-set lets only one land.
async fn two_writes_at_once(profiles: &Profiles, version: Option<u64>) -> [Written; 2] {
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.hold_ingests(2);
    let (one, two) = (
        profiles.scripted_writer(&scripted),
        profiles.scripted_writer(&scripted),
    );
    let (go, zig) = (
        profiles.plan(version, vec![add_skill("Go")]),
        profiles.plan(version, vec![add_skill("Zig")]),
    );

    let (first, second) = tokio::join!(
        one.write(&profiles.ctx, &go),
        two.write(&profiles.ctx, &zig)
    );

    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        2,
        "both writes reached the ingest"
    );
    let mut outcomes = [first.unwrap(), second.unwrap()];
    outcomes.sort_by_key(|written| *written == Written::Conflict);
    outcomes
}

#[tokio::test]
async fn two_plans_on_the_same_profile_never_both_land() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;

    let outcomes = two_writes_at_once(&profiles, Some(1)).await;

    assert_eq!(outcomes, [Written::Stored, Written::Conflict]);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(2));
    assert_eq!(profile.facts.len(), 2, "one plan only");
}

#[tokio::test]
async fn two_first_writes_create_the_root_once() {
    let profiles = Profiles::new();

    let outcomes = two_writes_at_once(&profiles, None).await;

    assert_eq!(outcomes, [Written::Stored, Written::Conflict]);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1));
    assert_eq!(profile.facts.len(), 1, "one plan only");
}

#[tokio::test]
async fn a_root_written_outside_construct_refuses_every_write_as_a_defect() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    // Someone else changes the root but not its counter: graph storage's
    // version moves to 2, the counter stays at 1.
    let unchanged = Root {
        removals: BTreeSet::from([FactKey("construct:elsewhere".to_owned())]),
        marks: Vec::new(),
        candidates: Vec::new(),
    }
    .payload(profiles.subject, &PayloadCounter, 1)
    .unwrap();
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![NodeSpec {
                node_key: root_key(&profiles.subject_key()).0,
                type_id: construct_sdk::gts::PROFILE_ROOT_TYPE.to_owned(),
                name: None,
                payload: Some(unchanged),
                expected_version: Some(1),
            }],
            ..IngestRequest::default()
        })
        .await;

    for attempt in 0..2 {
        let written = profiles
            .writer()
            .write(
                &profiles.ctx,
                &profiles.plan(Some(1), vec![add_skill("Go")]),
            )
            .await;
        match written {
            Err(DomainError::Internal(msg)) => assert!(
                msg.contains(&root_key(&profiles.subject_key()).0),
                "names the root: {msg}"
            ),
            other => panic!("attempt {attempt}: {other:?}"),
        }
    }
    assert_eq!(profiles.read().await.facts.len(), 1, "nothing landed");
}

#[tokio::test]
async fn a_new_fact_whose_key_is_held_is_a_defect_and_stores_nothing() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let plan = profiles.plan(Some(1), vec![add_skill("Go")]);
    // Someone else holds the key the plan's new fact claims.
    let held = super::fact::fact_node(
        &plan,
        &plan.steps[0],
        time::OffsetDateTime::now_utc(),
        crate::domain::profile::profile_schema(),
        &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
        None,
    )
    .unwrap()
    .unwrap();
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![held],
            ..IngestRequest::default()
        })
        .await;

    let written = profiles.writer().write(&profiles.ctx, &plan).await;

    match written {
        Err(DomainError::Internal(msg)) => {
            assert!(msg.contains("a key a new fact claims"), "{msg}");
        }
        other => panic!("{other:?}"),
    }
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1));
    assert_eq!(values(&profile), skill_values(&["Rust"]));
}

// --- Roots that are not Construct's ----------------------------------------------

#[tokio::test]
async fn a_root_key_held_by_another_type_is_a_defect() {
    let profiles = Profiles::new();
    // The subject's types are registered in the tenant, by their prefix.
    GraphTypes::new(Arc::clone(&profiles.client) as Arc<dyn GraphStorageClientV1>)
        .ensure(
            &profiles.ctx,
            profiles.subject,
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();
    // A fact node under the subject's root key.
    let plan = profiles.plan(None, vec![add_skill("Rust")]);
    let mut node = super::fact::fact_node(
        &plan,
        &plan.steps[0],
        time::OffsetDateTime::now_utc(),
        crate::domain::profile::profile_schema(),
        &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
        None,
    )
    .unwrap()
    .unwrap();
    node.node_key = root_key(&profiles.subject_key()).0;
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![node],
            ..IngestRequest::default()
        })
        .await;

    let read = profiles
        .reader()
        .read(&profiles.ctx, profiles.tenant, profiles.subject)
        .await;

    match read {
        Err(DomainError::Internal(msg)) => assert!(msg.contains("held by a node of type"), "{msg}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_has_fact_edge_to_a_node_of_no_person_type_is_a_defect() {
    let profiles = Profiles::new();
    let other = profiles.neighbour();
    other.given(None, vec![add_skill("Rust")]).await;
    profiles.given(None, vec![add_skill("Go")]).await;
    profiles
        .ingest_directly(IngestRequest {
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: root_key(&profiles.subject_key()).0,
                dst_node_key: root_key(&other.subject_key()).0,
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;

    let read = profiles
        .reader()
        .read(&profiles.ctx, profiles.tenant, profiles.subject)
        .await;

    match read {
        Err(DomainError::Internal(msg)) => assert!(msg.contains("no node kind"), "{msg}"),
        other => panic!("{other:?}"),
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn the_application_read_leaves_out_a_fact_it_cannot_read_and_serves_the_rest() {
    let profiles = Profiles::new();
    let other = profiles.neighbour();
    other.given(None, vec![add_skill("Rust")]).await;
    profiles.given(None, vec![add_skill("Go")]).await;
    let foreign = root_key(&other.subject_key()).0;
    profiles
        .ingest_directly(IngestRequest {
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: root_key(&profiles.subject_key()).0,
                dst_node_key: foreign.clone(),
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;

    let stored = profiles.stored().await;

    let [fact] = stored.as_slice() else {
        panic!("only the readable fact, got {stored:?}");
    };
    assert_eq!(fact.value, skills("Go"));
    assert!(logs_contain("cannot be read"));
    assert!(logs_contain(&foreign), "the log names the node");
}

#[tokio::test]
async fn the_subjects_read_fails_on_a_fact_it_cannot_read_instead_of_leaving_it_out() {
    use crate::domain::profile_writes::SubjectProfiles as _;

    let profiles = Profiles::new();
    let other = profiles.neighbour();
    other.given(None, vec![add_skill("Rust")]).await;
    profiles.given(None, vec![add_skill("Go")]).await;
    profiles
        .ingest_directly(IngestRequest {
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: root_key(&profiles.subject_key()).0,
                dst_node_key: root_key(&other.subject_key()).0,
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;

    let read = profiles
        .reader()
        .facts(&profiles.ctx, profiles.subject_key())
        .await;

    assert!(
        matches!(read, Err(DomainError::Internal(_))),
        "the subject must see, export and delete every fact: {read:?}"
    );
}

/// A fact stored before the linked schema: one of the four fixed person types, on the root's has-fact edge.
async fn given_a_legacy_fact(profiles: &Profiles, kind: &str) -> String {
    let key = format!("construct:{}:legacy-{kind}", profiles.subject);
    // The type id a current kind has, with the old `person.<kind>` in place of the person's prefix and kind.
    let current = Category::PROJECT.type_id(&construct_sdk::linked_schema::SchemaPrefix::of(
        profiles.subject,
    ));
    let (base, _) = current.split_once("cf.construct.").unwrap();
    let type_id = format!("{base}cf.construct.person.{kind}.v1~");
    assert!(construct_sdk::linked_schema::Schema::is_legacy_node_type(
        &type_id
    ));
    // The store holds the type, as it did when the fact was written: a project's schema under the old id.
    let project = current_types(profiles.subject)
        .into_iter()
        .find(|registration| registration.type_id == current)
        .unwrap();
    let schema =
        serde_json::from_str(&project.schema.to_string().replace(&current, &type_id)).unwrap();
    profiles
        .client
        .register_types(
            &profiles.ctx,
            vec![TypeRegistration {
                type_id: type_id.clone(),
                schema,
            }],
        )
        .await
        .unwrap();
    // What a writer stored then: the payload of a current fact node.
    let plan = profiles.plan(None, vec![add_skill("Rust")]);
    let legacy_payload = super::fact::fact_node(
        &plan,
        &plan.steps[0],
        time::OffsetDateTime::now_utc(),
        crate::domain::profile::profile_schema(),
        &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
        None,
    )
    .unwrap()
    .unwrap()
    .payload;
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![NodeSpec {
                node_key: key.clone(),
                type_id,
                name: None,
                payload: legacy_payload,
                expected_version: None,
            }],
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: root_key(&profiles.subject_key()).0,
                dst_node_key: key.clone(),
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;
    key
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_fact_stored_before_the_linked_schema_is_no_defect_and_new_facts_are_still_stored() {
    use crate::domain::profile_writes::SubjectProfiles as _;

    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Go")]).await;
    let mut legacy = Vec::new();
    for kind in ["identity", "role", "skill", "preference"] {
        legacy.push(given_a_legacy_fact(&profiles, kind).await);
    }

    // The planner's read does not fail on them, so a write lands.
    let version = profiles.read().await.version;
    profiles.given(version, vec![add_skill("Rust")]).await;

    // The application read serves the live facts and logs no defect per legacy fact.
    let stored = profiles.stored().await;
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert!(!logs_contain("cannot be read"));

    // The subject sees the legacy nodes as orphans, so it can forget them.
    let read = profiles
        .reader()
        .facts(&profiles.ctx, profiles.subject_key())
        .await
        .unwrap();
    assert_eq!(read.facts.len(), 2);
    let mut orphans: Vec<_> = read.orphans.iter().map(|o| o.node_key.0.clone()).collect();
    orphans.sort();
    legacy.sort();
    assert_eq!(orphans, legacy);

    // The profile read counts them, so a profile of only such facts is not taken for an empty one.
    use crate::domain::profile_read::StoredProfiles as _;
    let unshown = profiles
        .reader()
        .unshown(&profiles.ctx, profiles.subject_key())
        .await
        .unwrap();
    assert_eq!(unshown, 4);
}

#[tokio::test]
async fn forgetting_the_facts_stored_before_the_linked_schema_removes_them_and_keeps_the_live_ones()
{
    use crate::domain::profile_read::StoredProfiles as _;
    use crate::domain::profile_writes::{SubjectProfiles as _, add_orphan_removals, removals};

    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Go")]).await;
    for kind in ["identity", "role", "skill", "preference"] {
        given_a_legacy_fact(&profiles, kind).await;
    }
    let read = profiles
        .reader()
        .facts(&profiles.ctx, profiles.subject_key())
        .await
        .unwrap();
    assert_eq!(read.orphans.len(), 4);

    let mut forget = removals(
        profiles.subject_key(),
        read.version,
        &[],
        Origin::Subject {
            subject: profiles.subject,
        },
    );
    add_orphan_removals(&mut forget, &read.orphans);
    let written = profiles
        .writer()
        .write(&profiles.ctx, &forget)
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    let after = profiles
        .reader()
        .facts(&profiles.ctx, profiles.subject_key())
        .await
        .unwrap();
    assert!(after.orphans.is_empty(), "{:?}", after.orphans);
    assert_eq!(after.facts.len(), 1);
    assert_eq!(
        profiles
            .reader()
            .unshown(&profiles.ctx, profiles.subject_key())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn the_subjects_read_serves_the_live_facts_with_the_version() {
    use crate::domain::profile_writes::SubjectProfiles as _;

    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Go")]).await;

    let read = profiles
        .reader()
        .facts(&profiles.ctx, profiles.subject_key())
        .await
        .unwrap();

    let [fact] = read.facts.as_slice() else {
        panic!("one fact, got {read:?}");
    };
    assert_eq!(fact.value, skills("Go"));
    assert!(read.version.is_some());
}

// --- Removals ------------------------------------------------------------------

/// A removal that cannot run.
struct BrokenRemoval;

#[async_trait]
impl FactRemoval for BrokenRemoval {
    async fn remove(&self, _ctx: &SecurityContext, _key: &FactKey) -> Result<(), DomainError> {
        Err(DomainError::Unavailable("graph storage is down".to_owned()))
    }
}

#[tokio::test]
async fn a_removal_that_fails_stays_listed_and_a_later_write_finishes_it() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    let broken = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(BrokenRemoval));

    let written = broken
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![replace(&old, "Go")]),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);

    assert!(profiles.is_live(&old).await, "the soft delete did not run");
    assert_eq!(
        profiles.root().await.unwrap().removals,
        BTreeSet::from([FactKey(old.clone())])
    );
    assert_eq!(
        values(&profiles.read().await),
        skill_values(&["Go"]),
        "a listed fact is not read"
    );

    profiles.given(Some(2), vec![add_skill("Zig")]).await;

    assert!(!profiles.is_live(&old).await, "the later write finished it");
}

#[tokio::test]
async fn a_listed_key_that_is_not_a_fact_of_the_root_is_never_deleted() {
    let profiles = Profiles::new();
    let other = profiles.neighbour();
    let theirs = add_skill("Rust");
    let their_key = key_of(&theirs);
    other.given(None, vec![theirs]).await;
    profiles.given(None, vec![add_skill("Go")]).await;
    // Someone else rewrites this subject's root to list the other subject's fact.
    let root = root_key(&profiles.subject_key());
    let planted = Root {
        removals: BTreeSet::from([FactKey(their_key.clone())]),
        marks: Vec::new(),
        candidates: Vec::new(),
    }
    .payload(profiles.subject, &PayloadCounter, 2)
    .unwrap();
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![NodeSpec {
                node_key: root.0.clone(),
                type_id: construct_sdk::gts::PROFILE_ROOT_TYPE.to_owned(),
                name: None,
                payload: Some(planted),
                expected_version: Some(1),
            }],
            ..IngestRequest::default()
        })
        .await;

    profiles.given(Some(2), vec![add_skill("Zig")]).await;

    assert!(
        other.is_live(&their_key).await,
        "the other subject's fact stays"
    );
    assert!(profiles.root().await.unwrap().removals.is_empty());
}

#[tokio::test]
async fn a_soft_delete_of_a_fact_already_removed_is_done() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let key = key_of(&first);
    profiles.given(None, vec![first]).await;
    let removal = SoftDelete::new(Arc::clone(&profiles.client));

    let key = FactKey(key);
    removal.remove(&profiles.ctx, &key).await.unwrap();
    let again = removal.remove(&profiles.ctx, &key).await;

    assert!(again.is_ok(), "{again:?}");
    assert!(!profiles.is_live(&key.0).await);
}

#[tokio::test]
async fn a_soft_delete_of_a_fact_graph_storage_does_not_hold_fails_and_names_it() {
    let profiles = Profiles::new();

    let removed = SoftDelete::new(Arc::clone(&profiles.client))
        .remove(
            &profiles.ctx,
            &FactKey("construct:never-written".to_owned()),
        )
        .await;

    match removed {
        Err(DomainError::Internal(msg)) => {
            assert!(msg.contains("construct:never-written"), "{msg}");
        }
        other => panic!("{other:?}"),
    }
}

/// Removes nothing and fails after counting the keys it was asked for.
#[derive(Default)]
struct CountingBrokenRemoval {
    asked: AtomicU32,
}

#[async_trait]
impl FactRemoval for CountingBrokenRemoval {
    async fn remove(&self, _ctx: &SecurityContext, _key: &FactKey) -> Result<(), DomainError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Err(DomainError::Unavailable("graph storage is down".to_owned()))
    }
}

#[tokio::test]
async fn the_cleanup_stops_at_the_first_failed_removal_and_every_key_stays_listed() {
    let profiles = Profiles::new();
    let (rust, go) = (add_skill("Rust"), add_skill("Go"));
    let mut keys = [key_of(&rust), key_of(&go)];
    keys.sort();
    profiles.given(None, vec![rust, go]).await;
    let removal = Arc::new(CountingBrokenRemoval::default());
    let writer = Profiles::writer_with(
        Arc::clone(&profiles.client),
        Arc::clone(&removal) as Arc<dyn FactRemoval>,
    );

    let written = writer
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![remove(&keys[0]), remove(&keys[1])]),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(
        removal.asked.load(Ordering::SeqCst),
        1,
        "no removal after a failed one"
    );
    assert_eq!(
        profiles.root().await.unwrap().removals,
        keys.iter().cloned().map(FactKey).collect::<BTreeSet<_>>()
    );
    assert!(profiles.read().await.facts.is_empty());
}

#[tokio::test]
async fn a_node_with_an_edge_into_the_root_is_not_read_as_a_fact() {
    let profiles = Profiles::new();
    let other = profiles.neighbour();
    let theirs = add_skill("Rust");
    let their_key = key_of(&theirs);
    other.given(None, vec![theirs]).await;
    profiles.given(None, vec![add_skill("Go")]).await;
    // An edge of the has-fact type from the other subject's fact to this root:
    // the traversal walks it backwards, and it reaches the other fact.
    profiles
        .ingest_directly(IngestRequest {
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: their_key,
                dst_node_key: root_key(&profiles.subject_key()).0,
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;

    let profile = profiles.read().await;

    assert_eq!(values(&profile), skill_values(&["Go"]));
}

#[tokio::test]
async fn a_node_reached_by_an_edge_of_another_type_is_not_read_as_a_fact() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Go")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    // The traversal's pattern also matches types derived from has-fact.
    *scripted.retype_edges.lock().unwrap() = Some(format!(
        "{}cf.construct.test.derived.v1~",
        construct_sdk::gts::HAS_FACT_TYPE
    ));

    let profile = GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    )
    .read(&profiles.ctx, profiles.tenant, profiles.subject)
    .await
    .unwrap();

    assert_eq!(profile.version, Some(1));
    assert!(profile.facts.is_empty(), "{profile:?}");
}

/// A removal that never answers.
struct HangingRemoval;

#[async_trait]
impl FactRemoval for HangingRemoval {
    async fn remove(&self, _ctx: &SecurityContext, _key: &FactKey) -> Result<(), DomainError> {
        std::future::pending().await
    }
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_cleanup_that_runs_out_of_time_leaves_every_key_listed_and_the_write_stored() {
    let profiles = Profiles::new();
    let (rust, go) = (add_skill("Rust"), add_skill("Go"));
    let mut keys = [key_of(&rust), key_of(&go)];
    keys.sort();
    profiles.given(None, vec![rust, go]).await;
    let timeout = Duration::from_secs(1);
    let writer = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(HangingRemoval))
        .with_timeout(timeout);
    let started = tokio::time::Instant::now();

    let written = writer
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![remove(&keys[0]), remove(&keys[1])]),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    let waited = started.elapsed();
    assert!(waited >= timeout && waited < timeout * 2, "{waited:?}");
    assert_eq!(
        profiles.root().await.unwrap().removals,
        keys.iter().cloned().map(FactKey).collect::<BTreeSet<_>>()
    );
    assert!(logs_contain("the cleanup ran out of the call timeout"));
}

#[tokio::test]
async fn a_plan_that_removes_a_fact_not_in_its_profile_is_refused() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;

    let result = profiles
        .writer()
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![remove("construct:unknown")]),
        )
        .await;

    assert!(
        matches!(result, Err(DomainError::Internal(_))),
        "{result:?}"
    );
    assert_eq!(profiles.read().await.version, Some(1));
}

// --- The size of a profile -------------------------------------------------------

#[tokio::test]
async fn a_full_profile_runs_its_listed_removals_and_then_takes_the_new_fact() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    let broken = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(BrokenRemoval))
        .with_max_facts(2)
        .unwrap();
    let replaced = broken
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![replace(&old, "Go")]),
        )
        .await
        .unwrap();
    assert_eq!(replaced, Written::Stored);
    assert!(profiles.is_live(&old).await, "its delete failed");

    // The listed fact still counts, and its delete still fails.
    let still_full = broken
        .write(
            &profiles.ctx,
            &profiles.plan(Some(2), vec![add_skill("Zig")]),
        )
        .await;
    let written = profiles
        .writer()
        .with_max_facts(2)
        .unwrap()
        .write(
            &profiles.ctx,
            &profiles.plan(Some(2), vec![add_skill("Zig")]),
        )
        .await
        .unwrap();

    assert!(
        matches!(still_full, Err(DomainError::ProfileFull(_))),
        "{still_full:?}"
    );
    assert_eq!(written, Written::Stored);
    assert!(!profiles.is_live(&old).await, "the delete ran first");
    assert_eq!(values(&profiles.read().await), skill_values(&["Go", "Zig"]));
}

#[tokio::test]
async fn a_full_profile_takes_no_new_fact_but_takes_a_removal() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    let writer = profiles.writer().with_max_facts(1).unwrap();

    let added = writer
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;
    let replaced = writer
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![replace(&old, "Go")]),
        )
        .await;
    let removed = writer
        .write(&profiles.ctx, &profiles.plan(Some(1), vec![remove(&old)]))
        .await
        .unwrap();

    assert!(
        matches!(added, Err(DomainError::ProfileFull(_))),
        "{added:?}"
    );
    assert!(
        matches!(replaced, Err(DomainError::ProfileFull(_))),
        "the old fact counts until its delete has run: {replaced:?}"
    );
    assert_eq!(removed, Written::Stored);
    assert!(profiles.read().await.facts.is_empty());
}

#[tokio::test]
async fn a_profile_cut_short_by_the_read_limit_is_full_not_partial() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    *scripted.cut_reads.lock().unwrap() = Some(TruncationReason::NodeBudget);

    let read = GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    )
    .read(&profiles.ctx, profiles.tenant, profiles.subject)
    .await;
    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;

    assert!(matches!(read, Err(DomainError::ProfileFull(_))), "{read:?}");
    assert!(
        matches!(written, Err(DomainError::ProfileFull(_))),
        "{written:?}"
    );
}

#[tokio::test]
async fn a_profile_read_cut_short_for_another_reason_is_internal() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    let reader = GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    );

    for reason in [
        TruncationReason::FrontierCap,
        TruncationReason::EdgeScanCap,
        TruncationReason::ResponseBytes,
    ] {
        *scripted.cut_reads.lock().unwrap() = Some(reason);
        let read = reader
            .read(&profiles.ctx, profiles.tenant, profiles.subject)
            .await;
        assert!(
            matches!(read, Err(DomainError::Internal(_))),
            "{reason:?}: {read:?}"
        );
    }
}

#[tokio::test]
async fn a_read_that_saw_more_than_one_graph_state_is_sent_again() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.torn_reads.store(2, Ordering::SeqCst);

    let read = GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    )
    .read(&profiles.ctx, profiles.tenant, profiles.subject)
    .await
    .unwrap();

    assert_eq!(read.facts.len(), 1);
    assert_eq!(scripted.reads.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_write_whose_reads_never_see_one_graph_state_is_unavailable_and_sends_nothing() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.torn_reads.store(u32::MAX, Ordering::SeqCst);

    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;

    assert!(
        matches!(written, Err(DomainError::Unavailable(_))),
        "{written:?}"
    );
    assert_eq!(scripted.reads.lock().unwrap().len(), 3);
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_profile_read_asks_for_the_root_and_at_most_its_facts() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));

    GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    )
    .read(&profiles.ctx, profiles.tenant, profiles.subject)
    .await
    .unwrap();

    let reads = scripted.reads.lock().unwrap().clone();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].max_nodes, Some(MAX_PROFILE_NODES));
    // The facts one has-fact edge from the root, and the links between them one hop more.
    assert_eq!(reads[0].depth, 2);
    assert!(
        reads[0].include_edge_payload,
        "the links' fields come with the read"
    );
    assert_eq!(reads[0].seeds, [root_key(&profiles.subject_key()).0]);
}

#[tokio::test]
async fn a_profile_at_the_limit_takes_no_new_fact() {
    let profiles = Profiles::new();
    let all: Vec<Step> = (0..MAX_FACTS)
        .map(|n| add_skill(&format!("skill {n}")))
        .collect();
    profiles.given(None, all).await;
    assert_eq!(
        profiles.read().await.facts.len(),
        MAX_FACTS,
        "the whole profile reads"
    );

    let added = profiles
        .writer()
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("one more")]),
        )
        .await;

    assert!(
        matches!(added, Err(DomainError::ProfileFull(_))),
        "{added:?}"
    );
}

#[tokio::test]
async fn a_profile_past_what_one_read_takes_is_full() {
    let profiles = Profiles::new();
    let all: Vec<Step> = (0..MAX_FACTS)
        .map(|n| add_skill(&format!("skill {n}")))
        .collect();
    profiles.given(None, all).await;
    // One more fact on the root, written past the writer's limit.
    let one_more = add_skill("one more");
    let one_more_key = key_of(&one_more);
    let plan = profiles.plan(Some(1), vec![one_more]);
    let node = super::fact::fact_node(
        &plan,
        &plan.steps[0],
        time::OffsetDateTime::now_utc(),
        crate::domain::profile::profile_schema(),
        &construct_sdk::linked_schema::SchemaPrefix::of(plan.subject_id),
        None,
    )
    .unwrap()
    .unwrap();
    profiles
        .ingest_directly(IngestRequest {
            nodes: vec![node],
            edges: vec![EdgeSpec {
                type_id: construct_sdk::gts::HAS_FACT_TYPE.to_owned(),
                src_node_key: root_key(&profiles.subject_key()).0,
                dst_node_key: one_more_key,
                discriminator: None,
                payload: None,
                expected_version: None,
            }],
            ..IngestRequest::default()
        })
        .await;

    let read = profiles
        .reader()
        .read(&profiles.ctx, profiles.tenant, profiles.subject)
        .await;

    assert!(matches!(read, Err(DomainError::ProfileFull(_))), "{read:?}");
    let stored = profiles
        .reader()
        .stored(&profiles.ctx, profiles.subject_key())
        .await;
    assert!(
        matches!(stored, Err(DomainError::ProfileFull(_))),
        "the application read is cut off the same way: {stored:?}"
    );
}

#[test]
fn a_writer_refuses_a_limit_past_what_one_read_takes() {
    let profiles = Profiles::new();

    assert!(profiles.writer().with_max_facts(MAX_FACTS).is_ok());
    assert!(matches!(
        profiles.writer().with_max_facts(MAX_FACTS + 1),
        Err(DomainError::Internal(_))
    ));
}

// --- Retries and timeouts --------------------------------------------------------

#[tokio::test]
async fn a_write_whose_answer_was_lost_is_sent_again_with_its_key_and_lands_once() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::LoseAnswer]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    let keys = scripted.keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2, "sent twice");
    assert!(keys[0].is_some() && keys[0] == keys[1], "with the same key");
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1), "landed once");
    assert_eq!(profile.facts.len(), 1);
}

#[tokio::test]
async fn a_refusal_after_a_send_without_an_answer_replays_the_committed_send() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    // The first send commits but its answer is lost; the resend then loses the
    // compare-and-set to it, as when it missed the first send's receipt.
    scripted.script([Ingest::LoseAnswer, Ingest::Fail(cas_conflict)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(written, Written::Stored, "the receipt answers stored");
    let keys = scripted.keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 3);
    assert!(
        keys.iter().all(|key| key.is_some() && *key == keys[0]),
        "one key"
    );
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1), "landed once");
    assert_eq!(profile.facts.len(), 1);
}

#[tokio::test]
async fn a_refusal_is_replayed_once_at_most() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([
        Ingest::Fail(unavailable),
        Ingest::Fail(cas_conflict),
        Ingest::Fail(cas_conflict),
    ]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;

    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 3);
    // The scripted refusals leave the counter where it was: a defect.
    assert!(
        matches!(written, Err(DomainError::Internal(_))),
        "{written:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_send_that_checks_a_refusal_counts_toward_the_attempts() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([
        Ingest::Fail(unavailable),
        Ingest::Fail(cas_conflict),
        Ingest::Fail(unavailable),
        Ingest::Fail(unavailable),
    ]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(written, Err(DomainError::WriteUnknown(_))),
        "{written:?}"
    );
    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        DEFAULT_ATTEMPTS.get(),
        "sent, refused, checked: the last send"
    );
}

#[tokio::test(start_paused = true)]
async fn a_throttled_send_after_a_send_without_an_answer_leaves_the_result_unknown() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::LoseAnswer, Ingest::Fail(throttled)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(written, Err(DomainError::WriteUnknown(_))),
        "{written:?}"
    );
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        profiles.read().await.version,
        Some(1),
        "the send without an answer was stored"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refusal_on_the_last_send_after_an_unknown_one_stays_unknown() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([
        Ingest::Fail(unavailable),
        Ingest::Fail(unavailable),
        Ingest::Fail(cas_conflict),
    ]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;

    // An earlier send may have landed, and no send is left to check it.
    assert!(
        matches!(written, Err(DomainError::WriteUnknown(_))),
        "{written:?}"
    );
    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        DEFAULT_ATTEMPTS.get()
    );
}

#[tokio::test]
async fn a_replayed_refusal_after_another_write_is_a_conflict() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    // Another write of Construct's moves the counter to 2 while this write's
    // first send fails without committing.
    let other = Root::default()
        .payload(profiles.subject, &PayloadCounter, 2)
        .unwrap();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Compete(Box::new(IngestRequest {
        nodes: vec![NodeSpec {
            node_key: root_key(&profiles.subject_key()).0,
            type_id: construct_sdk::gts::PROFILE_ROOT_TYPE.to_owned(),
            name: None,
            payload: Some(other),
            expected_version: Some(1),
        }],
        ..IngestRequest::default()
    }))]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Conflict);
    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        3,
        "sent, sent again, replayed once"
    );
    assert_eq!(values(&profiles.read().await), skill_values(&["Rust"]));
}

#[tokio::test]
async fn a_refusal_without_an_unknown_send_is_not_replayed() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Zig")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Fail(cas_conflict)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await;

    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 1);
    assert!(
        matches!(written, Err(DomainError::Internal(_))),
        "{written:?}"
    );
}

#[tokio::test]
async fn a_lost_serialization_race_is_sent_again() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Fail(serialization)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_write_whose_deadline_passed_calls_nothing_and_writes_nothing() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));

    let written = profiles
        .scripted_writer(&scripted)
        .write_by(
            &profiles.ctx,
            &profiles.plan(None, vec![add_skill("Rust")]),
            tokio::time::Instant::now(),
        )
        .await;

    assert!(
        matches!(&written, Err(DomainError::Unavailable(message))
            if message == "graph storage profile write ran out of time; nothing was written"),
        "{written:?}"
    );
    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 0);
    assert!(scripted.reads.lock().unwrap().is_empty());
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 0);
    assert_eq!(profiles.read().await.version, None);
}

#[tokio::test(start_paused = true)]
async fn a_profile_read_that_hangs_past_the_deadline_is_cut_and_writes_nothing() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.hang_reads.store(true, Ordering::SeqCst);
    let started = tokio::time::Instant::now();

    let written = profiles
        .scripted_writer(&scripted)
        .write_by(
            &profiles.ctx,
            &profiles.plan(None, vec![add_skill("Rust")]),
            started + Duration::from_secs(2),
        )
        .await;

    assert!(
        matches!(&written, Err(DomainError::Unavailable(message))
            if message == "graph storage profile write ran out of time; nothing was written"),
        "{written:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(scripted.reads.lock().unwrap().len(), 1);
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 0);
    assert_eq!(profiles.read().await.version, None);
}

#[tokio::test(start_paused = true)]
async fn a_send_the_deadline_cuts_is_not_sent_again_and_its_result_is_unknown() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Hang]);
    let started = tokio::time::Instant::now();

    let written = profiles
        .scripted_writer(&scripted)
        .write_by(
            &profiles.ctx,
            &profiles.plan(None, vec![add_skill("Rust")]),
            started + Duration::from_secs(3),
        )
        .await;

    assert!(
        matches!(&written, Err(DomainError::WriteUnknown(message))
            if message == "graph storage profile write: result unknown after 1 sends: no answer \
                           within 3s; no time is left to send it again"),
        "{written:?}"
    );
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::from_secs(3));
}

#[tokio::test(start_paused = true)]
async fn no_resend_starts_when_its_pause_would_pass_the_deadline() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Fail(unavailable)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write_by(
            &profiles.ctx,
            &profiles.plan(None, vec![add_skill("Rust")]),
            tokio::time::Instant::now() + Duration::from_millis(50),
        )
        .await;

    assert!(
        matches!(&written, Err(DomainError::WriteUnknown(message))
            if message.starts_with("graph storage profile write: result unknown after 1 sends: ")
                && message.ends_with("; no time is left to send it again")),
        "{written:?}"
    );
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 1);
    assert_eq!(profiles.read().await.version, None);
}

#[tokio::test(start_paused = true)]
async fn a_resend_within_the_deadline_keeps_its_key_and_lands_once() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::LoseAnswer]);

    let written = profiles
        .scripted_writer(&scripted)
        .write_by(
            &profiles.ctx,
            &profiles.plan(None, vec![add_skill("Rust")]),
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    let keys = scripted.keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert!(keys[0].is_some() && keys[0] == keys[1], "{keys:?}");
    assert_eq!(profiles.read().await.version, Some(1));
}

#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn the_cleanup_after_a_stored_write_ends_at_the_deadline() {
    let profiles = Profiles::new();
    let rust = add_skill("Rust");
    let key = key_of(&rust);
    profiles.given(None, vec![rust]).await;
    let writer = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(HangingRemoval));
    let started = tokio::time::Instant::now();

    let written = writer
        .write_by(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![remove(&key)]),
            started + Duration::from_secs(2),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert_eq!(
        profiles.root().await.unwrap().removals,
        BTreeSet::from([FactKey(key)])
    );
    assert!(logs_contain("the cleanup ran out of the write's deadline"));
}

#[tokio::test(start_paused = true)]
async fn the_default_writer_sends_three_times_and_waits_ten_seconds_for_each() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Hang, Ingest::Hang, Ingest::Hang]);
    let started = tokio::time::Instant::now();

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(written, Err(DomainError::WriteUnknown(_))),
        "{written:?}"
    );
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 3);
    // Three sends of ten seconds, and pauses of 100 and 200 ms, each with up
    // to as much again.
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(30_300) && waited <= Duration::from_millis(30_600),
        "{waited:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_write_that_stays_unavailable_gives_up_after_its_attempts() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script((0..DEFAULT_ATTEMPTS.get()).map(|_| Ingest::Fail(unavailable)));

    let result = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(result, Err(DomainError::WriteUnknown(_))),
        "{result:?}"
    );
    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        DEFAULT_ATTEMPTS.get()
    );
    assert_eq!(profiles.read().await.version, None);
}

#[tokio::test(start_paused = true)]
async fn a_write_that_never_gets_an_answer_gives_up_after_its_attempts_as_unavailable() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script((0..DEFAULT_ATTEMPTS.get()).map(|_| Ingest::Hang));

    let result = profiles
        .scripted_writer(&scripted)
        .with_timeout(Duration::from_secs(1))
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(result, Err(DomainError::WriteUnknown(_))),
        "{result:?}"
    );
    assert_eq!(
        scripted.ingest_calls.load(Ordering::SeqCst),
        DEFAULT_ATTEMPTS.get()
    );
}

#[tokio::test(start_paused = true)]
async fn the_pause_between_sends_grows_and_carries_up_to_as_much_again() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Fail(unavailable), Ingest::Fail(unavailable)]);

    let written = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    let sent_at = scripted.sent_at.lock().unwrap().clone();
    assert_eq!(sent_at.len(), 3);
    let (first, second) = (sent_at[1] - sent_at[0], sent_at[2] - sent_at[1]);
    let pause = Duration::from_millis(100);
    assert!(first >= pause && first <= pause * 2, "{first:?}");
    assert!(second >= pause * 2 && second <= pause * 4, "{second:?}");
}

#[tokio::test(start_paused = true)]
async fn a_writer_given_one_attempt_sends_once() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Fail(unavailable)]);

    let result = profiles
        .scripted_writer(&scripted)
        .with_attempts(NonZeroU32::MIN)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await;

    assert!(
        matches!(result, Err(DomainError::WriteUnknown(_))),
        "{result:?}"
    );
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_send_without_an_answer_in_time_is_sent_again() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.script([Ingest::Hang]);

    let written = profiles
        .scripted_writer(&scripted)
        .with_timeout(Duration::from_secs(1))
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(scripted.ingest_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_read_without_an_answer_in_time_is_unavailable() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    scripted.hang_reads.store(true, Ordering::SeqCst);

    let started = tokio::time::Instant::now();

    let read = GraphProfileSource::new(
        Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>,
        Arc::new(PayloadCounter),
        Arc::new(FirstGeneration),
        crate::test_support::no_retention(),
    )
    .read(&profiles.ctx, profiles.tenant, profiles.subject)
    .await;

    assert!(matches!(read, Err(DomainError::Unavailable(_))), "{read:?}");
    let waited = started.elapsed();
    assert!(
        waited >= DEFAULT_CALL_TIMEOUT && waited < DEFAULT_CALL_TIMEOUT * 2,
        "the default bound: {waited:?}"
    );
}

#[test]
fn the_pauses_start_at_100_ms_and_double() {
    let first: Vec<Duration> = pauses().take(4).collect();

    assert_eq!(
        first,
        [100, 200, 400, 800].map(Duration::from_millis).to_vec()
    );
}

#[test]
fn only_a_write_that_is_safe_to_send_again_is_resent() {
    assert!(resendable(&serialization()));
    assert!(resendable(&unavailable()));
    assert!(resendable(
        &GraphTestError::deadline_exceeded("slow").create()
    ));
    assert!(
        !resendable(&GraphTestError::unknown("lost").create()),
        "an unknown error says nothing about the write"
    );
    assert!(!resendable(&cas_conflict()));
    assert!(!resendable(&aborted("IDEMPOTENCY_MISMATCH")));
    assert!(!resendable(
        &GraphTestError::invalid_argument()
            .with_field_violation("payload", "refused", "SCHEMA_VIOLATION")
            .create()
    ));
}

#[test]
fn graph_storage_failures_map_to_what_a_caller_can_act_on() {
    assert!(matches!(
        graph_error("call", &unavailable()),
        DomainError::Unavailable(_)
    ));
    assert!(matches!(
        graph_error("call", &GraphTestError::deadline_exceeded("slow").create()),
        DomainError::Unavailable(_)
    ));
    // Construct's own permission is missing: the deployment's defect, not a
    // refusal of the caller.
    assert!(matches!(
        graph_error(
            "call",
            &GraphTestError::permission_denied()
                .with_reason("ACCESS_DENIED")
                .create()
        ),
        DomainError::Internal(_)
    ));
    assert!(matches!(
        graph_error(
            "call",
            &CanonicalError::unauthenticated()
                .with_reason("TOKEN_EXPIRED")
                .create()
        ),
        DomainError::Internal(_)
    ));
    assert!(matches!(
        graph_error("call", &GraphTestError::unknown("lost").create()),
        DomainError::Internal(_)
    ));
    assert!(matches!(
        graph_error(
            "call",
            &GraphTestError::invalid_argument()
                .with_field_violation("payload", "refused", "SCHEMA_VIOLATION")
                .create()
        ),
        DomainError::Internal(_)
    ));
}

// --- Type registration -----------------------------------------------------------

#[tokio::test]
async fn the_types_register_again_after_a_restart_without_conflict() {
    let profiles = Profiles::new();
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    let first = profiles
        .scripted_writer(&scripted)
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();
    assert_eq!(first, Written::Stored);

    // A new writer has an empty registration cache, like a restarted instance.
    let written = profiles
        .scripted_writer(&scripted)
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn registration_is_remembered_per_tenant_and_a_failed_one_is_not() {
    let scripted = Scripted::over(graph_storage());
    let types = GraphTypes::new(Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>);
    let (first, second, third) = (
        construct_in(Uuid::new_v4()),
        construct_in(Uuid::new_v4()),
        construct_in(Uuid::new_v4()),
    );

    types
        .ensure(
            &first,
            first.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();
    types
        .ensure(
            &first,
            first.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();
    types
        .ensure(
            &second,
            second.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();
    scripted
        .fail_next_registration
        .store(true, Ordering::SeqCst);
    let failed = types
        .ensure(
            &third,
            third.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await;
    types
        .ensure(
            &third,
            third.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    assert!(
        matches!(failed, Err(DomainError::Unavailable(_))),
        "{failed:?}"
    );
    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 4);
}

/// Every type the current release registers for the person `subject`: the shared root and edge, then the person's
/// node and link kinds.
fn current_types(subject: Uuid) -> Vec<TypeRegistration> {
    let prefix = construct_sdk::linked_schema::SchemaPrefix::of(subject);
    let shared = construct_sdk::profile_types::graph_types()
        .into_iter()
        .map(|graph_type| TypeRegistration {
            type_id: graph_type.type_id.to_owned(),
            schema: serde_json::from_str(graph_type.schema).unwrap(),
        });
    let own = crate::domain::profile::profile_schema()
        .graph_types(&prefix)
        .into_iter()
        .map(|graph_type| TypeRegistration {
            type_id: graph_type.type_id,
            schema: graph_type.schema,
        });
    shared.chain(own).collect()
}

/// The registry as an earlier release left it: the node types without the
/// `learned` property added since.
fn earlier_person_types(subject: Uuid) -> Vec<TypeRegistration> {
    current_types(subject)
        .into_iter()
        .map(|mut registration| {
            if let Some(Value::Object(properties)) = registration
                .schema
                .pointer_mut("/allOf/1/properties/payload/properties")
            {
                properties.remove("learned");
            }
            registration
        })
        .collect()
}

/// Every type is stored as the current release defines it.
async fn assert_current_types_stored(
    client: &Arc<dyn GraphStorageClientV1>,
    ctx: &SecurityContext,
) {
    for registration in current_types(ctx.subject_id()) {
        let stored = client
            .get_type(ctx, &registration.type_id.parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            stored.schema, registration.schema,
            "{}",
            registration.type_id
        );
    }
}

#[tokio::test]
#[tracing_test::traced_test]
async fn schemas_of_an_earlier_version_are_upgraded_on_registration() {
    let client = graph_storage();
    let tenant = Uuid::new_v4();
    let ctx = construct_in(tenant);
    let earlier = earlier_person_types(ctx.subject_id());
    client.register_types(&ctx, earlier.clone()).await.unwrap();
    let current = current_types(ctx.subject_id());
    let changed = earlier
        .iter()
        .filter(|registered| {
            let now = current
                .iter()
                .find(|now| now.type_id == registered.type_id)
                .unwrap();
            now.schema != registered.schema
        })
        .count();
    assert_eq!(
        changed,
        crate::domain::profile::profile_schema().nodes.len(),
        "the node types differ"
    );

    GraphTypes::new(Arc::clone(&client))
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    assert_current_types_stored(&client, &ctx).await;
    assert!(logs_contain(&tenant.to_string()));
    assert!(logs_contain("graph types upgraded in the tenant"));
}

#[tokio::test]
#[tracing_test::traced_test]
async fn registering_unchanged_schemas_logs_no_upgrade() {
    let client = graph_storage();
    let ctx = construct_in(Uuid::new_v4());
    // The tenant already holds the current schemas, as after a restart.
    GraphTypes::new(Arc::clone(&client))
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    GraphTypes::new(client)
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    assert!(!logs_contain("graph types upgraded in the tenant"));
}

#[tokio::test]
async fn a_registration_sent_again_after_a_lost_race_still_upgrades() {
    let client = graph_storage();
    let ctx = construct_in(Uuid::new_v4());
    client
        .register_types(&ctx, earlier_person_types(ctx.subject_id()))
        .await
        .unwrap();
    let scripted = Scripted::over(Arc::clone(&client));
    scripted
        .conflict_next_registration
        .store(true, Ordering::SeqCst);

    GraphTypes::new(Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>)
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 2);
    assert_current_types_stored(&client, &ctx).await;
}

#[tokio::test]
async fn a_tenant_whose_schema_is_newer_than_the_release_is_refused_and_not_remembered() {
    let client = graph_storage();
    let ctx = construct_in(Uuid::new_v4());
    // A newer release registered a property this one does not know, so this
    // release's schema would remove it.
    let newer: Vec<TypeRegistration> = current_types(ctx.subject_id())
        .into_iter()
        .map(|mut registration| {
            if let Some(Value::Object(properties)) = registration
                .schema
                .pointer_mut("/allOf/1/properties/payload/properties")
            {
                properties.insert(
                    "added_by_a_later_release".to_owned(),
                    json!({ "type": "string" }),
                );
            }
            registration
        })
        .collect();
    client.register_types(&ctx, newer).await.unwrap();
    let scripted = Scripted::over(Arc::clone(&client));
    let types = GraphTypes::new(Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>);

    let first = types
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await;
    let second = types
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await;

    assert!(matches!(first, Err(DomainError::Internal(_))), "{first:?}");
    assert!(
        matches!(second, Err(DomainError::Internal(_))),
        "{second:?}"
    );
    // Graph storage refuses the change as a conflict, so each call sends the
    // batch twice, and the second call asks again: the refusal is not
    // remembered.
    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 4);
    // The refused change left the newer schemas in place, on every type that
    // has payload properties to add one to.
    for registration in current_types(ctx.subject_id()) {
        if registration
            .schema
            .pointer("/allOf/1/properties/payload/properties")
            .is_none()
        {
            continue;
        }
        let stored = client
            .get_type(&ctx, &registration.type_id.parse().unwrap())
            .await
            .unwrap();
        assert!(
            stored
                .schema
                .pointer("/allOf/1/properties/payload/properties/added_by_a_later_release")
                .is_some(),
            "{}",
            registration.type_id
        );
    }
}

#[tokio::test]
async fn a_registration_that_loses_a_race_is_sent_once_more() {
    let scripted = Scripted::over(graph_storage());
    let types = GraphTypes::new(Arc::clone(&scripted) as Arc<dyn GraphStorageClientV1>);
    scripted
        .conflict_next_registration
        .store(true, Ordering::SeqCst);

    let ctx = construct_in(Uuid::new_v4());
    types
        .ensure(
            &ctx,
            ctx.subject_id(),
            crate::domain::profile::profile_schema(),
        )
        .await
        .unwrap();

    assert_eq!(scripted.registrations.load(Ordering::SeqCst), 2);
}

// --- Refused plans ---------------------------------------------------------------

#[tokio::test]
async fn a_value_its_type_refuses_stores_nothing() {
    let profiles = Profiles::new();
    let plan = profiles.plan(
        None,
        vec![
            add_skill("Rust"),
            add_value(
                "project",
                "project",
                json!({ "name": "Go", "level": "guru" }),
            ),
        ],
    );

    let result = profiles.writer().write(&profiles.ctx, &plan).await;

    let Err(DomainError::Internal(message)) = result else {
        panic!("{result:?}");
    };
    // Graph storage's validation error names the value it refused; the
    // message must not carry it on.
    assert!(!message.contains("guru"), "{message}");
    assert_eq!(profiles.read().await.version, None, "nothing landed");
}

#[tokio::test]
async fn graph_storage_that_takes_fewer_nodes_than_a_profile_read_names_its_setting() {
    let profiles = Profiles {
        client: graph_storage_with(GraphStorageConfig {
            traversal_max_nodes: MAX_PROFILE_NODES - 1,
            ..GraphStorageConfig::default()
        }),
        ..Profiles::new()
    };

    let read = profiles
        .reader()
        .read(&profiles.ctx, profiles.tenant, profiles.subject)
        .await;

    let Err(DomainError::Internal(message)) = read else {
        panic!("{read:?}");
    };
    assert!(message.contains("traversal_max_nodes"), "{message}");
}

#[tokio::test]
async fn a_property_change_is_refused_and_stores_nothing() {
    let profiles = Profiles::new();

    let result = profiles
        .writer()
        .write(
            &profiles.ctx,
            &profiles.plan(None, vec![replace_property("project", "project", "Rust")]),
        )
        .await;

    assert!(
        matches!(result, Err(DomainError::Internal(_))),
        "{result:?}"
    );
    assert!(profiles.root().await.is_none());
}

#[tokio::test]
async fn an_empty_plan_writes_nothing() {
    let profiles = Profiles::new();

    let written = profiles.write(None, Vec::new()).await;

    assert_eq!(written, Written::Stored);
    assert!(profiles.root().await.is_none(), "no root for nothing");
}

#[tokio::test]
async fn a_profile_of_another_tenant_than_the_context_is_refused() {
    let profiles = Profiles::new();
    let mut plan = profiles.plan(None, vec![add_skill("Rust")]);
    plan.tenant_id = Uuid::new_v4();

    let written = profiles.writer().write(&profiles.ctx, &plan).await;
    let read = profiles
        .reader()
        .read(&profiles.ctx, plan.tenant_id, profiles.subject)
        .await;

    assert!(
        matches!(written, Err(DomainError::Internal(_))),
        "{written:?}"
    );
    assert!(matches!(read, Err(DomainError::Internal(_))), "{read:?}");
    assert_eq!(profiles.read().await.version, None);
}

#[tokio::test]
async fn a_stored_fact_names_who_it_came_from_and_when() {
    let agent = Uuid::new_v4();
    for (origin, kind) in [
        (None, OriginKind::Connector),
        (Some(Origin::Agent { agent }), OriginKind::Agent),
        (
            Some(Origin::Reviewer {
                reviewer: Uuid::new_v4(),
            }),
            OriginKind::Reviewer,
        ),
        (
            Some(Origin::Administrator {
                administrator: Uuid::new_v4(),
            }),
            OriginKind::Administrator,
        ),
    ] {
        let profiles = Profiles::new();
        let mut plan = profiles.plan(None, vec![add_skill("Rust")]);
        if let Some(origin) = origin {
            plan = match origin {
                Origin::Agent { .. } => {
                    plan.origin = origin;
                    plan
                }
                person => by_a_person(plan, person),
            };
        }

        profiles.writer().write(&profiles.ctx, &plan).await.unwrap();

        let stored = profiles.stored().await;
        let [fact] = stored.as_slice() else {
            panic!("one fact, got {stored:?}");
        };
        assert_eq!(fact.origin, kind);
        assert_eq!(
            (fact.property.as_str(), &fact.value),
            ("project", &skills("Rust"))
        );
        assert!(fact.produced_at.is_some(), "{kind:?}");
        let node = profiles
            .client
            .get_node(&profiles.ctx, &fact.node_key.0, None)
            .await
            .unwrap();
        assert_eq!(
            fact.stored_at, node.envelope.created_at,
            "graph storage's storing time"
        );
    }
}

#[tokio::test]
async fn a_records_fact_was_produced_when_its_record_was_observed() {
    let profiles = Profiles::new();

    profiles
        .writer()
        .write(&profiles.ctx, &profiles.plan(None, vec![add_skill("Rust")]))
        .await
        .unwrap();

    assert_eq!(
        profiles.stored().await[0].produced_at,
        Some(time::OffsetDateTime::UNIX_EPOCH),
        "the plan's observed_at"
    );
}

#[tokio::test]
async fn the_stored_facts_leave_out_one_listed_for_removal_and_a_subject_without_a_root_has_none() {
    let profiles = Profiles::new();
    assert!(profiles.stored().await.is_empty(), "no root yet");
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles
        .writer()
        .write(&profiles.ctx, &profiles.plan(None, vec![first]))
        .await
        .unwrap();
    let broken = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(BrokenRemoval));

    broken
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![replace(&old, "Go")]),
        )
        .await
        .unwrap();

    assert!(profiles.is_live(&old).await, "still stored, but listed");
    let stored = profiles.stored().await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].value, skills("Go"));
}

#[tokio::test(start_paused = true)]
async fn a_root_whose_listed_deletes_never_end_stays_and_its_removal_is_unavailable_in_time() {
    use crate::domain::deletion::ProfileRoots;

    let profiles = Profiles::new();
    let rust = add_skill("Rust");
    let key = key_of(&rust);
    profiles.given(None, vec![rust]).await;
    let timeout = Duration::from_secs(1);
    let writer = Profiles::writer_with(Arc::clone(&profiles.client), Arc::new(HangingRemoval))
        .with_timeout(timeout);
    // The removal is written; its delete never ends, so the root lists it.
    assert_eq!(
        writer
            .write(&profiles.ctx, &profiles.plan(Some(1), vec![remove(&key)]))
            .await
            .unwrap(),
        Written::Stored
    );
    let started = tokio::time::Instant::now();

    let err = writer
        .remove_root(&profiles.ctx, profiles.subject_key(), 0)
        .await;

    assert!(
        matches!(&err, Err(DomainError::Unavailable(message)) if message.contains("not deleted within")),
        "{err:?}"
    );
    let waited = started.elapsed();
    assert!(waited >= timeout * 6 && waited < timeout * 7, "{waited:?}");
    assert!(
        profiles.root().await.is_some(),
        "the root stays for the next run"
    );
}

#[tracing_test::traced_test]
#[tokio::test]
async fn the_directory_hands_on_graph_storages_cursor_and_leaves_out_a_root_it_cannot_read() {
    use super::directory::GraphProfileDirectory;
    use crate::domain::deletion::ProfileDirectory;

    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let scripted = Scripted::over(Arc::clone(&profiles.client));
    let listed = profiles
        .client
        .project_nodes(
            &profiles.ctx,
            &[construct_sdk::gts::PROFILE_ROOT_TYPE.to_owned()],
            toolkit_odata::ODataQuery::new(),
        )
        .await
        .unwrap();
    let [root] = listed.items.as_slice() else {
        panic!("one root, got {listed:?}");
    };
    // A root without a payload, and one whose key is another tenant's.
    let foreign_key = format!("construct:{}:root:{}", Uuid::new_v4(), profiles.subject);
    *scripted.extra_rows.lock().unwrap() = vec![
        NodeRow {
            payload: None,
            ..root.clone()
        },
        NodeRow {
            node_key: foreign_key,
            ..root.clone()
        },
    ];
    let cursor = toolkit_odata::CursorV1 {
        k: vec!["next".to_owned()],
        o: toolkit_odata::SortDir::Asc,
        s: "+node_key".to_owned(),
        f: None,
        d: "fwd".to_owned(),
    }
    .encode()
    .unwrap();
    *scripted.next_cursor.lock().unwrap() = Some(cursor.clone());
    let directory = GraphProfileDirectory::new(Arc::clone(&scripted) as _);

    let page = directory.subjects(&profiles.ctx, None).await.unwrap();
    directory
        .subjects(&profiles.ctx, page.next.clone())
        .await
        .unwrap();

    assert_eq!(
        page.subjects,
        [profiles.subject],
        "the bad roots are left out"
    );
    assert_eq!(page.next.as_deref(), Some(cursor.as_str()));
    let asked: Vec<Option<String>> = scripted
        .listings
        .lock()
        .unwrap()
        .iter()
        .map(|query| query.cursor.as_ref().map(|cursor| cursor.encode().unwrap()))
        .collect();
    assert_eq!(
        asked,
        [None, Some(cursor)],
        "the next page starts at the cursor"
    );
    assert!(logs_contain("has no payload"));
    assert!(logs_contain("is not the root of subject"));
}

/// Answers the default schema once, then a schema without links: the person's host changed it during a write.
struct ChangesAfterFirstRead(AtomicU32);

#[async_trait]
impl crate::domain::profile_schema::ProfileSchemas for ChangesAfterFirstRead {
    async fn schema(
        &self,
        _key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<Arc<construct_sdk::linked_schema::Schema>, DomainError> {
        let mut doc = construct_sdk::schema_doc::SchemaDoc::of(
            &construct_sdk::linked_schema::default_schema(),
        );
        if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
            doc.links.clear();
        }
        Ok(Arc::new(doc.build()))
    }
}

#[tokio::test]
async fn a_write_whose_schema_changed_while_it_was_built_stores_nothing_and_conflicts() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let writer = profiles
        .writer()
        .with_schemas(Arc::new(ChangesAfterFirstRead(AtomicU32::new(0))));

    let written = writer
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await
        .expect("the write answers");

    assert!(matches!(written, Written::Conflict), "{written:?}");
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(1), "nothing was stored");
}

/// Answers the default schema without its link kinds: the person's host removed them after a plan was built.
struct WithoutLinks;

#[async_trait]
impl crate::domain::profile_schema::ProfileSchemas for WithoutLinks {
    async fn schema(
        &self,
        _key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<Arc<construct_sdk::linked_schema::Schema>, DomainError> {
        let mut doc = construct_sdk::schema_doc::SchemaDoc::of(
            &construct_sdk::linked_schema::default_schema(),
        );
        doc.links.clear();
        Ok(Arc::new(doc.build()))
    }
}

#[tokio::test]
async fn a_plan_that_adds_a_link_of_a_removed_kind_conflicts_so_that_it_is_planned_again() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let link = Step {
        entity_kind: "works_on".to_owned(),
        change: Change::AddLink {
            kind: "works_on".to_owned(),
            from: FactKey("construct:a".to_owned()),
            to: FactKey("construct:b".to_owned()),
            properties: Vec::new(),
        },
        confidence: Some(0.9),
    };

    let written = profiles
        .writer()
        .with_schemas(Arc::new(WithoutLinks))
        .write(&profiles.ctx, &profiles.plan(Some(1), vec![link]))
        .await
        .expect("a stale plan is a conflict, not an error");

    assert_eq!(written, Written::Conflict);
}

#[tokio::test]
async fn an_orphan_removal_of_a_node_whose_kind_is_back_in_the_schema_conflicts_and_removes_nothing()
 {
    let profiles = Profiles::new();
    let step = add_skill("Rust");
    let key = key_of(&step);
    profiles.given(None, vec![step]).await;
    // The removal was planned while the node's kind was absent from the schema: it names no kind. The writer's schema
    // has the kind again, so the node is a live fact.
    let removal = Step {
        entity_kind: String::new(),
        change: Change::RemoveEntity {
            entity: FactKey(key.clone()),
        },
        confidence: None,
    };

    let written = profiles.write(Some(1), vec![removal]).await;

    assert_eq!(written, Written::Conflict);
    let profile = profiles.read().await;
    assert!(
        profile.facts.iter().any(|fact| fact.node_key.0 == key),
        "the node stays"
    );
}

/// Answers the default schema without its project kind: the person's host removed it after a plan was built.
struct WithoutProjects;

#[async_trait]
impl crate::domain::profile_schema::ProfileSchemas for WithoutProjects {
    async fn schema(
        &self,
        _key: crate::domain::subject_settings::SubjectKey,
    ) -> Result<Arc<construct_sdk::linked_schema::Schema>, DomainError> {
        let mut doc = construct_sdk::schema_doc::SchemaDoc::of(
            &construct_sdk::linked_schema::default_schema(),
        );
        doc.nodes.retain(|kind| kind.name != "project");
        doc.links.clear();
        Ok(Arc::new(doc.build()))
    }
}

#[tokio::test]
async fn a_plan_that_adds_an_entity_of_a_removed_kind_conflicts_so_that_it_is_planned_again() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;

    let written = profiles
        .writer()
        .with_schemas(Arc::new(WithoutProjects))
        .write(
            &profiles.ctx,
            &profiles.plan(Some(1), vec![add_skill("Go")]),
        )
        .await
        .expect("a stale plan is a conflict, not an error");

    assert_eq!(written, Written::Conflict);
}

#[tokio::test]
async fn a_plan_with_only_candidates_is_written_and_read_back_without_showing_them() {
    let profiles = Profiles::new();
    profiles.given(None, vec![add_skill("Rust")]).await;
    let held = crate::domain::profile::Candidate {
        kind: "project".to_owned(),
        key: "orion".to_owned(),
        value: json!({ "name": "Orion" }),
        owner: None,
        signals: vec!["agent/one".to_owned()],
    };
    let mut plan = profiles.plan(Some(1), Vec::new());
    plan.candidates = Some(vec![held.clone()]);

    let written = profiles
        .writer()
        .write(&profiles.ctx, &plan)
        .await
        .expect("the write runs");

    assert_eq!(written, Written::Stored);
    let profile = profiles.read().await;
    assert_eq!(profile.version, Some(2));
    assert_eq!(profile.candidates, vec![held]);
    assert_eq!(values(&profile), skill_values(&["Rust"]));
}

fn held_project(name: &str, owner: Option<&str>) -> crate::domain::profile::Candidate {
    crate::domain::profile::Candidate {
        kind: "project".to_owned(),
        key: name.to_lowercase(),
        value: skills(name),
        owner: owner.map(|owner| FactKey(owner.to_owned())),
        signals: vec!["agent/one".to_owned()],
    }
}

#[tokio::test]
async fn a_persons_forget_drops_the_candidate_of_the_same_name_and_owner_only() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    let same = held_project("Rust", None);
    let other_owner = held_project("Rust", Some("another-owner"));
    let mut hold = profiles.plan(Some(1), Vec::new());
    hold.candidates = Some(vec![same, other_owner.clone()]);
    assert_eq!(
        profiles.writer().write(&profiles.ctx, &hold).await.unwrap(),
        Written::Stored
    );
    let mut forget = profiles.plan(Some(2), vec![remove(&old)]);
    forget.origin = Origin::Subject {
        subject: profiles.subject,
    };

    let written = profiles
        .writer()
        .write(&profiles.ctx, &forget)
        .await
        .unwrap();

    assert_eq!(written, Written::Stored);
    assert_eq!(profiles.read().await.candidates, vec![other_owner]);
}

#[tokio::test]
async fn a_removal_by_another_origin_leaves_the_candidates_alone() {
    let profiles = Profiles::new();
    let first = add_skill("Rust");
    let old = key_of(&first);
    profiles.given(None, vec![first]).await;
    let kept = held_project("Rust", None);
    let mut hold = profiles.plan(Some(1), Vec::new());
    hold.candidates = Some(vec![kept.clone()]);
    profiles.writer().write(&profiles.ctx, &hold).await.unwrap();

    profiles.given(Some(2), vec![remove(&old)]).await;

    assert_eq!(profiles.read().await.candidates, vec![kept]);
}
