//! An in-memory `GraphStoreV1`, the conformance suite's second
//! implementation.
//!
//! It exists so the trait's obligations are asserted against something other
//! than the code that motivated them: a change to the contract that only the
//! `PostgreSQL` store can satisfy fails here. It is deliberately simple —
//! correctness of the *obligations*, not of a database.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use async_trait::async_trait;
use graph_storage_sdk::models::Direction;
use graph_storage_sdk::models::{
    AdjacencyEntry, AdjacencySide, AdmissionBasis, ComponentReadiness, DeleteOutcome,
    DeleteRequest, DeletionGeneration, EdgeKey, EdgeView, ElementEnvelope, GraphRevision,
    GtsTypeId, IngestOutcome, IngestRequest, ItemError, ItemFamily, ItemOutcome, NodeId, NodeKey,
    NodeRow, NodeView, OffboardingCounts, OffboardingFailure, OnExisting, Page, ProjectionRequest,
    ReadSnapshot, RegisteredType, SchemaDiagnostic, SearchMode, SearchRequest, SearchResponse,
    SourceNamespaceOwner, StoreCapabilities, Subject, TenantId, TenantOffboarding, TopologyPage,
    TopologyRequest, TypeChange, TypeChangeState, TypeIdSet, TypeOutcome, TypeQuery, TypeRecord,
    TypeRegistration, TypeRegistrationOptions,
};
use graph_storage_sdk::plugin_api::{
    EdgesAmongPage, EdgesAmongQuery, EmbeddingPlan, EmbeddingState, GraphStoreError, GraphStoreV1,
    NodeEdgesPage, NodeEdgesQuery, NodeRef, StoreCtx, VectorArm,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::embedding::{PlannedVector, StoredVector, VectorOutcome, decide_vector};
use crate::domain::tally::IngestTally;
use crate::domain::{evolution, identity, ontology, ownership, projection};

#[derive(Clone)]
struct FakeNode {
    id: i64,
    key: String,
    type_id: String,
    name: Option<String>,
    /// The searchable text, composed by the *same* function the built-in
    /// store composes it with. The fake used to match on the name alone, so
    /// a type declaring `full_text_search` paths was searchable on one
    /// implementation and not the other — and the suite could not see it,
    /// because no case searched for text that lived in a payload.
    search_text: String,
    payload: Option<serde_json::Value>,
    /// The real vector, not a flag: the fake serves an actual cosine arm, so
    /// the acceptance test -- a document retrieved by its own text -- runs
    /// against both implementations rather than only the one with a database.
    embedding: Option<Vec<f32>>,
    /// `None` marks a vector that must not rank: absent, or stale.
    embedding_epoch: Option<i64>,
    embedding_input_hash: Option<String>,
    version: i64,
    deleted: bool,
    /// The audit envelope's storage. The fake tracks it for real rather than
    /// reporting a constant: an envelope only one implementation fills in is
    /// an envelope the conformance suite cannot see -- the same lesson the
    /// endpoint-constraint episode taught earlier in this prototype.
    audit: FakeAudit,
}

#[derive(Clone)]
struct FakeEdge {
    /// Allocated from the counter node ids come from, so edges are ordered
    /// by insertion as the built-in store's `bigserial` orders them -- the
    /// order the edge listing pages in.
    id: i64,
    key: String,
    type_id: String,
    src: i64,
    dst: i64,
    discriminator: Option<String>,
    payload: Option<serde_json::Value>,
    /// 1 on insert, advanced by every write that changes the edge.
    version: i64,
    deleted: bool,
    /// The scope whose declared snapshot this edge belongs to, as
    /// `(attribute, value)`, when a scoped batch wrote it.
    ///
    /// A replacement converges on edges by *ownership*, not by where their
    /// endpoints happen to be: an edge between two nodes of this scope may
    /// have been declared by a different producer under a different scope,
    /// and endpoint membership cannot tell the two apart. `None` means no
    /// scope has declared this edge, and a replacement leaves it alone
    /// unless one of its endpoints is departing.
    scope: Option<(String, String)>,
    audit: FakeAudit,
}

/// What `fr-audit-envelope` asks a store to remember per element: the last
/// writer of each of the three verbs, and when.
#[derive(Clone)]
struct FakeAudit {
    created_at: OffsetDateTime,
    created_by: Subject,
    updated_at: OffsetDateTime,
    updated_by: Subject,
    deleted_at: Option<OffsetDateTime>,
    deleted_by: Option<Subject>,
}

impl FakeAudit {
    fn created(subject: &Subject) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            created_at: now,
            created_by: subject.clone(),
            updated_at: now,
            updated_by: subject.clone(),
            deleted_at: None,
            deleted_by: None,
        }
    }

    fn updated(&mut self, subject: &Subject) {
        self.updated_at = OffsetDateTime::now_utc();
        self.updated_by = subject.clone();
        self.deleted_at = None;
        self.deleted_by = None;
    }

    fn tombstoned(&mut self, subject: &Subject) {
        self.deleted_at = Some(OffsetDateTime::now_utc());
        self.deleted_by = Some(subject.clone());
    }

    /// `version` is the node's stored version, `None` for an edge.
    fn envelope(
        &self,
        key: String,
        tenant_id: Uuid,
        version: Option<i64>,
        revision: GraphRevision,
    ) -> ElementEnvelope {
        ElementEnvelope {
            tenant_id,
            key,
            created_at: self.created_at,
            created_by: self.created_by.clone(),
            updated_at: self.updated_at,
            updated_by: self.updated_by.clone(),
            deleted_at: self.deleted_at,
            deleted_by: self.deleted_by.clone(),
            version,
            graph_revision: revision,
        }
    }
}

#[derive(Clone)]
struct Receipt {
    request_hash: String,
    epoch: i64,
    outcome: IngestOutcome,
}

/// One scope's fence: who owns it, the highest generation it has accepted,
/// and the content hash that generation carried. The owner is here because
/// the scope's canonical identity includes it (Concurrent Ingest Protocol,
/// rule 3) — a boundary only one implementation carries is a boundary the
/// conformance suite cannot see.
#[derive(Clone)]
struct FakeScope {
    owner_producer: String,
    generation: i64,
    request_hash: String,
}

#[derive(Default)]
struct Tenant {
    types: BTreeMap<String, TypeRecord>,
    /// Source namespace -> the producer principal bound to it. The fake
    /// carries the ownership boundary for the same reason it carries the
    /// others: a boundary only one implementation enforces is a boundary the
    /// conformance suite cannot see.
    namespaces: BTreeMap<String, SourceNamespaceOwner>,
    /// The resolved `index` kinds per registered type, what the projection
    /// admits payload paths against (mirrors `gts_type.effective_traits`'s
    /// `index_kinds` on the built-in store).
    index_kinds: BTreeMap<String, BTreeMap<String, ontology::ScalarKind>>,
    nodes: Vec<FakeNode>,
    edges: Vec<FakeEdge>,
    revision: i64,
    /// Keyed by `(producer principal, idempotency key)`: the key is
    /// tenant- and producer-scoped, so two producers choosing the same
    /// string are two logical requests.
    receipts: BTreeMap<(String, String), Receipt>,
    scopes: BTreeMap<(String, String), FakeScope>,
    /// Snapshots taken by `begin_read`: a full copy, which is what makes this
    /// implementation able to honour the one-snapshot obligation the
    /// `PostgreSQL` store currently cannot.
    snapshots: BTreeMap<Uuid, Box<TenantData>>,
}

#[derive(Clone, Default)]
struct TenantData {
    nodes: Vec<FakeNode>,
    edges: Vec<FakeEdge>,
    revision: i64,
}

pub struct FakeGraphStore {
    epoch: i64,
    tenants: Mutex<Tenants>,
    /// Internal ids are unique across the whole store, not per tenant, like
    /// the `PostgreSQL` sequence they stand in for. Per-tenant counters would
    /// hand two tenants the same id, and a case that hydrates by a foreign id
    /// -- the surface where a missing tenant predicate does not show up as a
    /// key collision -- would then be asserting nothing.
    next_id: std::sync::atomic::AtomicI64,
    /// Longest admitted derivation chain, in segments; the platform posture
    /// (3) unless a test raises it, exactly like `ontology_max_chain_depth`.
    max_chain_depth: usize,
    /// Report `snapshots = false`, and refuse to hand one out.
    declines_snapshots: bool,
    /// How much each revision read advances the answer, standing in for a
    /// tenant being written to by somebody else.
    drift_per_revision_read: i64,
    /// How many revision reads have happened, so the drift accumulates.
    revision_reads: std::sync::atomic::AtomicI64,
    /// Rows handed back by `hydrate_nodes`, across every call. Read by tests
    /// that bound how much a read fetches, which nothing about the answer
    /// itself can show.
    rows_hydrated: std::sync::atomic::AtomicU64,
    /// Calls to `hydrate_nodes`: a read that hydrates in pieces is bounded
    /// in round trips as well as in rows.
    hydrate_calls: std::sync::atomic::AtomicU64,
    /// What `node_types` answers: the types, `Unsupported` as a store that
    /// never implemented the optional method would, or a failure.
    node_types_answer: NodeTypesAnswer,
    /// How `phantom_types` was asked, and whether it fails.
    phantom_reads: PhantomReads,
    /// A tenant whose deletion steps fail: the one failure the worker's
    /// handling of a stuck deletion needs.
    failing_offboarding: Mutex<Option<FailingOffboarding>>,
    /// What `capabilities().offboarding` declares; without it, every
    /// offboarding method refuses, as the trait's defaults do.
    offboarding: bool,
    /// Offboarding calls refused for want of the capability: the gear asks
    /// such a store none.
    refused_offboarding: std::sync::atomic::AtomicU64,
    /// Reads of every fenced tenant, and how they go: the in-memory set's
    /// cases need a store that is slow or fails.
    fence_reads: FenceReads,
}

/// How often [`FakeGraphStore`] was asked for phantom types, and whether it
/// fails to say.
#[derive(Debug, Default)]
struct PhantomReads {
    count: std::sync::atomic::AtomicU64,
    failing: bool,
}

/// How [`FakeGraphStore`] answers `all_fenced_tenant_ids`.
#[derive(Debug, Default)]
struct FenceReads {
    count: std::sync::atomic::AtomicU64,
    failing: std::sync::atomic::AtomicBool,
    delay: Mutex<std::time::Duration>,
}

/// A tenant whose deletion steps fail once its first `succeed_first` have run.
#[derive(Clone, Copy, Debug)]
struct FailingOffboarding {
    tenant: Uuid,
    /// Steps that still run before the failures start.
    succeed_first: u64,
    /// Steps that failed.
    attempts: u64,
}

/// Every tenant's data, and the offboarding records that outlive it, under
/// one lock: a write and a fence are ordered as on the built-in store, and
/// there is no second lock to take in the wrong order. A write reaches a
/// tenant's data only through [`Tenants::writable`], which refuses a fenced
/// tenant; reads go to `by_id`.
#[derive(Default)]
struct Tenants {
    by_id: BTreeMap<Uuid, Tenant>,
    offboardings: BTreeMap<Uuid, TenantOffboarding>,
}

impl Tenants {
    /// A tenant's data to write to, created on first use, or `TenantFenced`.
    /// The caller holds the lock, so no fence can land between this check
    /// and the write.
    fn writable(&mut self, tenant: Uuid) -> Result<&mut Tenant, GraphStoreError> {
        if self.offboardings.contains_key(&tenant) {
            return Err(GraphStoreError::TenantFenced { tenant });
        }
        Ok(self.by_id.entry(tenant).or_default())
    }
}

/// The three things `node_types` can answer, so a test can see the service
/// take each of them apart.
#[derive(Clone, Copy, Debug)]
enum NodeTypesAnswer {
    Typed,
    Unsupported,
    Failing,
}

impl Default for FakeGraphStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeGraphStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: 1,
            tenants: Mutex::new(Tenants::default()),
            next_id: std::sync::atomic::AtomicI64::new(0),
            max_chain_depth: 3,
            declines_snapshots: false,
            drift_per_revision_read: 0,
            revision_reads: std::sync::atomic::AtomicI64::new(0),
            rows_hydrated: std::sync::atomic::AtomicU64::new(0),
            hydrate_calls: std::sync::atomic::AtomicU64::new(0),
            node_types_answer: NodeTypesAnswer::Typed,
            phantom_reads: PhantomReads::default(),
            failing_offboarding: Mutex::new(None),
            offboarding: true,
            refused_offboarding: std::sync::atomic::AtomicU64::new(0),
            fence_reads: FenceReads::default(),
        }
    }

    /// A store that never implemented `node_types`: the trait's default,
    /// `Unsupported`, which a filtered read has to work without.
    #[must_use]
    pub fn without_node_types() -> Self {
        Self {
            node_types_answer: NodeTypesAnswer::Unsupported,
            ..Self::new()
        }
    }

    /// A store whose `node_types` fails outright, which is not the same
    /// thing as one that cannot say.
    #[must_use]
    pub fn failing_node_types() -> Self {
        Self {
            node_types_answer: NodeTypesAnswer::Failing,
            ..Self::new()
        }
    }

    /// A store that cannot say which types are phantoms: its `phantom_types`
    /// fails.
    #[must_use]
    pub fn failing_phantom_types() -> Self {
        Self {
            phantom_reads: PhantomReads {
                failing: true,
                ..PhantomReads::default()
            },
            ..Self::new()
        }
    }

    /// Reads of phantom types so far.
    #[must_use]
    pub fn phantom_type_reads(&self) -> u64 {
        self.phantom_reads
            .count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A store that does not declare offboarding, as one built before it
    /// would.
    #[must_use]
    pub fn without_offboarding() -> Self {
        Self {
            offboarding: false,
            ..Self::new()
        }
    }

    /// Make every deletion step for `tenant` fail as `Unavailable`.
    pub fn fail_offboarding_of(&self, tenant: Uuid) {
        self.fail_offboarding_of_after(tenant, 0);
    }

    /// Let `steps` deletion steps of `tenant` run, then fail every later
    /// one, as [`Self::fail_offboarding_of`] does.
    pub fn fail_offboarding_of_after(&self, tenant: Uuid, steps: u64) {
        if let Ok(mut failing) = self.failing_offboarding.lock() {
            *failing = Some(FailingOffboarding {
                tenant,
                succeed_first: steps,
                attempts: 0,
            });
        }
    }

    /// How many deletion steps failed for the failing tenant.
    #[must_use]
    pub fn failed_offboarding_attempts(&self) -> u64 {
        self.failing_offboarding
            .lock()
            .ok()
            .and_then(|failing| failing.map(|failing| failing.attempts))
            .unwrap_or(0)
    }

    /// How many times every fenced tenant was read.
    #[must_use]
    pub fn fence_reads(&self) -> u64 {
        self.fence_reads
            .count
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Make every read of the fenced tenants fail, or answer again.
    pub fn fail_fence_reads(&self, failing: bool) {
        self.fence_reads
            .failing
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make every read of the fenced tenants take `delay` first.
    pub fn delay_fence_reads(&self, delay: std::time::Duration) {
        if let Ok(mut held) = self.fence_reads.delay.lock() {
            *held = delay;
        }
    }

    /// How many offboarding calls this store refused because it does not
    /// declare offboarding.
    #[must_use]
    pub fn refused_offboarding_calls(&self) -> u64 {
        self.refused_offboarding
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Refuse an offboarding call when the store does not declare it.
    fn offboards(&self) -> Result<(), GraphStoreError> {
        if self.offboarding {
            Ok(())
        } else {
            self.refused_offboarding
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(GraphStoreError::Unsupported {
                what: "tenant offboarding",
            })
        }
    }

    /// How many times `hydrate_nodes` has been called so far.
    #[must_use]
    pub fn hydrate_calls(&self) -> u64 {
        self.hydrate_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many rows `hydrate_nodes` has returned so far.
    #[must_use]
    pub fn rows_hydrated(&self) -> u64 {
        self.rows_hydrated
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A store shaped like the built-in one: it declares `snapshots = false`
    /// and means it.
    ///
    /// The fake honours the snapshot obligation, which is exactly why it
    /// could not catch a service that ignored the declaration -- the handle
    /// worked, so nothing downstream noticed it was being asked for under
    /// false pretences. `drift` makes each revision read answer that many
    /// higher, standing in for a tenant being written to while a walk runs:
    /// forcing that interleaving for real is a race, and a race is not a
    /// test.
    #[must_use]
    pub fn declining_snapshots(drift: i64) -> Self {
        Self {
            declines_snapshots: true,
            drift_per_revision_read: drift,
            ..Self::new()
        }
    }

    /// Admit chains up to `depth` segments, as a deployment raising
    /// `ontology_max_chain_depth` would.
    #[must_use]
    pub fn with_max_chain_depth(mut self, depth: usize) -> Self {
        self.max_chain_depth = depth;
        self
    }

    fn revision_of(&self, tenant: &Tenant) -> GraphRevision {
        GraphRevision {
            source_epoch: self.epoch,
            revision: tenant.revision,
        }
    }
}

fn snapshot_data(tenant: &Tenant) -> TenantData {
    TenantData {
        nodes: tenant.nodes.clone(),
        edges: tenant.edges.clone(),
        revision: tenant.revision,
    }
}

/// Whether the compiled scope admits this call's tenant at all.
///
/// The fake models only the coarse decision — deny-all, allow-all, and the
/// tenant arm — because that is what the obligations turn on. Anything finer
/// belongs to a real store's statement, and a fake that pretended otherwise
/// would let a scoping bug pass here and fail in production.
fn scope_admits(scope: &toolkit_security::AccessScope, tenant: Uuid) -> bool {
    if scope.matches_nothing() {
        return false;
    }
    if scope.is_unconstrained() {
        return true;
    }
    let tenants = scope.all_uuid_values_for(toolkit_security::pep_properties::OWNER_TENANT_ID);
    tenants.is_empty() || tenants.contains(&tenant)
}

/// Read the rows a call should see: the snapshot's copy when one is carried,
/// the live rows otherwise.
fn visible<'a>(tenant: &'a Tenant, ctx: &StoreCtx<'_>) -> (&'a [FakeNode], &'a [FakeEdge], i64) {
    if let Some(snapshot) = ctx.snapshot
        && let Some(data) = tenant.snapshots.get(&snapshot.id)
    {
        return (&data.nodes, &data.edges, data.revision);
    }
    (&tenant.nodes, &tenant.edges, tenant.revision)
}

#[async_trait]
impl GraphStoreV1 for FakeGraphStore {
    fn capabilities(&self) -> StoreCapabilities {
        StoreCapabilities {
            scope_replace: true,
            snapshots: !self.declines_snapshots,
            // A real cosine arm over the stored vectors, not a stub.
            vector_search: true,
            labels: false,
            chunks: false,
            topology: false,
            offboarding: self.offboarding,
        }
    }

    async fn register_types_with(
        &self,
        ctx: &StoreCtx<'_>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, GraphStoreError> {
        if let Some(duplicate) =
            ontology::duplicate_type_id(batch.iter().map(|r| r.type_id.as_str()))
        {
            return Err(GraphStoreError::InvalidQuery {
                what: format!(
                    "`{duplicate}` is registered twice in one batch; a batch is one act and \
                     cannot name a type twice"
                ),
            });
        }
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        // A dry run writes nothing, so it has nothing to fence.
        let tenant = if options.dry_run {
            tenants.by_id.entry(ctx.tenant).or_default()
        } else {
            tenants.writable(ctx.tenant)?
        };

        // Atomic: analyze and decide everything before storing anything.
        let mut prepared = Vec::new();
        for registration in &batch {
            let chain = ontology::ancestors(&registration.type_id);
            let mut ancestors: Vec<(String, serde_json::Value)> = Vec::new();
            for ancestor in &chain[..chain.len().saturating_sub(1)] {
                let schema = batch
                    .iter()
                    .find(|r| &r.type_id == ancestor)
                    .map(|r| r.schema.clone())
                    .or_else(|| tenant.types.get(ancestor).map(|t| t.schema.clone()))
                    .ok_or_else(|| {
                        validation(
                            0,
                            ItemFamily::Node,
                            &registration.type_id,
                            &format!("ancestor `{ancestor}` is not registered"),
                        )
                    })?;
                ancestors.push((ancestor.clone(), schema));
            }
            let refs: Vec<&serde_json::Value> =
                ancestors.iter().map(|(_, schema)| schema).collect();
            let descriptor = ontology::analyze(
                &registration.type_id,
                &registration.schema,
                &refs,
                self.max_chain_depth,
            )
            .map_err(|error| {
                validation(
                    0,
                    ItemFamily::Node,
                    &registration.type_id,
                    &error.to_string(),
                )
            })?;

            // Compiled here for the same reason the built-in store compiles
            // it here: an unresolvable `$ref` is a type that can never admit
            // an instance, and the registration is where that is actionable.
            {
                let mut chain: Vec<(String, serde_json::Value)> = ancestors.clone();
                chain.push((descriptor.type_id.clone(), descriptor.schema.clone()));
                ontology::ChainValidator::compile(&descriptor.schema, chain).map_err(|error| {
                    validation(0, ItemFamily::Node, &descriptor.type_id, &error.to_string())
                })?;
            }

            if let Some(spec) = options.migration_for(&descriptor.type_id)
                && !tenant.types.contains_key(&descriptor.type_id)
            {
                return Err(GraphStoreError::InvalidQuery {
                    what: format!(
                        "the migration for `{}` has nothing to migrate: the type is not \
                         registered yet, so it holds no rows",
                        spec.type_id
                    ),
                });
            }
            let decided = match tenant.types.get(&descriptor.type_id).cloned() {
                None => Decided {
                    outcome: TypeOutcome::Created,
                    basis: None,
                    change: fresh_change(&descriptor.type_id),
                    revision: 1,
                    created_at: OffsetDateTime::now_utc(),
                    rewrites: Vec::new(),
                },
                Some(existing) => {
                    decide_existing(tenant, &existing, &descriptor, &ancestors, &options)?
                }
            };

            let kinds: BTreeMap<String, ontology::ScalarKind> = descriptor
                .index_paths
                .iter()
                .map(|p| (p.pointer.clone(), p.kind))
                .collect();
            prepared.push((
                TypeRecord {
                    type_id: descriptor.type_id,
                    type_uuid: descriptor.type_uuid,
                    kind: descriptor.kind,
                    is_abstract: descriptor.is_abstract,
                    schema: descriptor.schema,
                    effective_traits: descriptor.effective_traits,
                    created_at: decided.created_at,
                    revision: decided.revision,
                },
                kinds,
                decided,
            ));
        }

        let mut out = Vec::with_capacity(prepared.len());
        for (record, kinds, decided) in prepared {
            if !options.dry_run && decided.outcome != TypeOutcome::Unchanged {
                tenant.types.insert(record.type_id.clone(), record.clone());
                tenant.index_kinds.insert(record.type_id.clone(), kinds);
                // Validated above, written here: a migrated payload lands with
                // the same three marks the built-in store gives it — the new
                // version, the acting subject, and a stale vector.
                for rewrite in &decided.rewrites {
                    match rewrite.family {
                        ItemFamily::Node => {
                            if let Some(node) =
                                tenant.nodes.iter_mut().find(|n| n.key == rewrite.key)
                            {
                                node.payload = Some(rewrite.payload.clone());
                                node.version += 1;
                                // Only a type that composes its embedding
                                // input from the payload can have been made
                                // stale by rewriting it; clearing the epoch
                                // otherwise would re-embed the whole type for
                                // nothing.
                                if !record.effective_traits.vector_search.is_empty() {
                                    node.embedding_epoch = None;
                                }
                                node.audit.updated(&ctx.subject);
                            }
                        }
                        ItemFamily::Edge => {
                            if let Some(edge) =
                                tenant.edges.iter_mut().find(|e| e.key == rewrite.key)
                            {
                                edge.payload = Some(rewrite.payload.clone());
                                edge.version += 1;
                                edge.audit.updated(&ctx.subject);
                            }
                        }
                    }
                }
                if decided.outcome == TypeOutcome::Updated {
                    // What a read answers has changed, so the revision has to
                    // move — the same obligation a label attach carries
                    // (ADR-0006). A `created` type changes no existing read.
                    tenant.revision += 1;
                }
            }
            out.push(RegisteredType {
                record,
                outcome: decided.outcome,
                basis: decided.basis,
                change: Some(decided.change),
            });
        }
        Ok(out)
    }

    async fn probe_readiness(&self) -> Vec<ComponentReadiness> {
        // An in-memory store has no database to be unreachable and no
        // migrations to be pending.
        vec![ComponentReadiness::healthy(
            graph_storage_sdk::models::DATABASE,
        )]
    }

    async fn list_source_namespaces(
        &self,
        ctx: &StoreCtx<'_>,
    ) -> Result<Vec<SourceNamespaceOwner>, GraphStoreError> {
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        Ok(tenants
            .by_id
            .get(&ctx.tenant)
            .map(|tenant| tenant.namespaces.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn transfer_source_namespace(
        &self,
        ctx: &StoreCtx<'_>,
        namespace: &str,
        owner_principal: &str,
    ) -> Result<SourceNamespaceOwner, GraphStoreError> {
        if owner_principal.trim().is_empty() {
            return Err(GraphStoreError::InvalidQuery {
                what: "a transfer needs the principal to transfer to".to_owned(),
            });
        }
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.writable(ctx.tenant)?;
        let now = OffsetDateTime::now_utc();
        let previous = tenant
            .namespaces
            .get(namespace)
            .map(|row| row.owner_principal.clone());
        let row = SourceNamespaceOwner {
            namespace: namespace.to_owned(),
            owner_principal: owner_principal.to_owned(),
            claimed_at: tenant
                .namespaces
                .get(namespace)
                .map_or(now, |row| row.claimed_at),
            previous_owner: previous.filter(|owner| owner != owner_principal),
            transferred_at: Some(now),
            transferred_by: Some(ctx.subject.clone()),
        };
        tenant.namespaces.insert(namespace.to_owned(), row.clone());
        Ok(row)
    }

    async fn get_type(
        &self,
        ctx: &StoreCtx<'_>,
        id: &GtsTypeId,
    ) -> Result<TypeRecord, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Err(GraphStoreError::NotFound);
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        tenants
            .by_id
            .get(&ctx.tenant)
            .and_then(|t| t.types.get(id).cloned())
            .ok_or(GraphStoreError::NotFound)
    }

    async fn list_types(
        &self,
        ctx: &StoreCtx<'_>,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, GraphStoreError> {
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(Page {
                items: Vec::new(),
                next_cursor: None,
                revision: GraphRevision {
                    source_epoch: self.epoch,
                    revision: 0,
                },
            });
        };
        let (items, next_cursor) = catalogue_page(tenant, &query);
        Ok(Page {
            items,
            next_cursor,
            revision: self.revision_of(tenant),
        })
    }

    async fn resolve_type_set(
        &self,
        ctx: &StoreCtx<'_>,
        patterns: &[String],
    ) -> Result<TypeIdSet, GraphStoreError> {
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(TypeIdSet::default());
        };
        Ok(TypeIdSet(
            tenant
                .types
                .keys()
                .filter(|id| ontology::matches_any_pattern(id, patterns).unwrap_or(false))
                .cloned()
                .collect(),
        ))
    }

    async fn ingest(
        &self,
        ctx: &StoreCtx<'_>,
        req: IngestRequest,
        embedding: EmbeddingPlan,
    ) -> Result<IngestOutcome, GraphStoreError> {
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.writable(ctx.tenant)?;
        let request_hash = identity::ingest_request_hash(&req);

        // Tenant- *and* producer-scoped, as the protocol says: two producers
        // in one tenant that happen to choose the same key are two logical
        // requests, not a retry of one.
        let producer = ctx.subject.principal();
        if let Some(key) = &req.idempotency_key
            && let Some(receipt) = tenant.receipts.get(&(producer.clone(), key.clone()))
        {
            if receipt.request_hash != request_hash {
                return Err(GraphStoreError::IdempotencyMismatch);
            }
            if receipt.epoch != self.epoch {
                return Err(GraphStoreError::IdempotencyExpired);
            }
            let mut outcome = receipt.outcome.clone();
            outcome.replayed = true;
            return Ok(outcome);
        }

        if let Some(replace) = &req.replace_scope {
            fence(tenant, &producer, replace, &request_hash)?;
        }

        // The ownership boundary, before any working copy is taken: a
        // reference node names its source namespace in its own payload, and a
        // payload proves nothing about who may speak for it. Claims land in the
        // registry here, so a batch that is later refused for any other reason
        // has still not handed anyone a namespace it did not have — the claim
        // and the write commit together, as they do in the built-in store's
        // transaction.
        let writer = ctx.subject.principal();
        let mut claims: Vec<(String, SourceNamespaceOwner)> = Vec::new();
        for spec in &req.nodes {
            let family = tenant
                .types
                .get(&spec.type_id)
                .and_then(|record| record.effective_traits.family.clone());
            let namespace = match ownership::namespace_of(family.as_deref(), spec.payload.as_ref())
                .map_err(|error| {
                    validation(0, ItemFamily::Node, &spec.type_id, &error.to_string())
                })? {
                ownership::Namespaced::None => continue,
                ownership::Namespaced::Under(namespace) => namespace.to_owned(),
            };
            let held = tenant
                .namespaces
                .get(&namespace)
                .map(|row| row.owner_principal.clone())
                .or_else(|| {
                    claims
                        .iter()
                        .find(|(name, _)| name == &namespace)
                        .map(|(_, row)| row.owner_principal.clone())
                });
            match ownership::decide(held.as_deref(), &writer) {
                ownership::Claim::Allowed => {}
                ownership::Claim::Forbidden => {
                    return Err(GraphStoreError::SourceNamespaceForbidden { namespace });
                }
                ownership::Claim::Take => claims.push((
                    namespace.clone(),
                    SourceNamespaceOwner {
                        namespace,
                        owner_principal: writer.clone(),
                        claimed_at: OffsetDateTime::now_utc(),
                        previous_owner: None,
                        transferred_at: None,
                        transferred_by: None,
                    },
                )),
            }
        }

        // Which types a replacement may remove, read before the working
        // copies take their borrows. `scope_managed` defaults to true and a
        // type that turns it off is never removed by another producer's
        // re-sync; only `static` edges are re-derived by one.
        let managed_node_types: BTreeSet<String> = tenant
            .types
            .values()
            .filter(|record| {
                record.kind == graph_storage_sdk::models::TypeKind::Node
                    && record.effective_traits.scope_managed
            })
            .map(|record| record.type_id.clone())
            .collect();
        let static_edge_types: BTreeSet<String> = tenant
            .types
            .values()
            .filter(|record| record.effective_traits.family.as_deref() == Some("static"))
            .map(|record| record.type_id.clone())
            .collect();

        // Working copies: written back only once the whole batch succeeded, so
        // a partway failure leaves nothing.
        let mut nodes = tenant.nodes.clone();
        let mut edges = tenant.edges.clone();
        let mut next_id = self.next_id.load(std::sync::atomic::Ordering::SeqCst);
        let mut tally = IngestTally::new(req.options.report_per_item);
        let mut changed = false;

        let mut state = BatchState {
            next_id: &mut next_id,
            tally: &mut tally,
            subject: &ctx.subject,
        };
        for (index, spec) in req.nodes.iter().enumerate() {
            let decided = embedding.nodes.get(index).ok_or_else(|| {
                GraphStoreError::Internal(format!(
                    "embedding plan covers {} nodes; the batch has {}",
                    embedding.nodes.len(),
                    req.nodes.len()
                ))
            })?;
            // Resolved before the borrow `apply_node` takes, and from the same
            // shared decision the built-in store uses: a vector state that only
            // one implementation gets right is one the suite cannot see.
            let vector = plan_vector(
                nodes.iter().find(|n| n.key == spec.node_key),
                PlannedVector {
                    decided,
                    active_epoch: embedding.epoch,
                },
            );
            changed |= apply_node(tenant, &mut nodes, &edges, &mut state, index, spec, vector)?;
        }
        for (index, spec) in req.edges.iter().enumerate() {
            changed |= apply_edge(
                tenant,
                &mut nodes,
                &mut edges,
                &mut state,
                index,
                spec,
                &EdgeDeclaration {
                    create_phantoms: req.options.create_phantoms.unwrap_or(true),
                    scope: req
                        .replace_scope
                        .as_ref()
                        .map(|replace| (replace.attribute.clone(), replace.value.clone())),
                },
            )?;
        }

        // Scope replacement, after the batch's own writes: a node the batch
        // re-supplied is by definition still in the scope. Static edges go
        // first, then only those nodes nothing references any more — a node
        // an analysis edge still points at stays, because the conclusion
        // drawn about it survives the re-import of the thing it was drawn
        // about.
        if let Some(replace) = &req.replace_scope {
            changed |= replace_scope(
                ScopeReplacement {
                    nodes: &mut nodes,
                    edges: &mut edges,
                    managed_node_types: &managed_node_types,
                    static_edge_types: &static_edge_types,
                    types: &tenant.types,
                },
                &req,
                replace,
                &mut tally,
            );
        }
        tenant.nodes = nodes;
        tenant.edges = edges;
        self.next_id
            .store(next_id, std::sync::atomic::Ordering::SeqCst);
        for (namespace, row) in claims {
            tenant.namespaces.insert(namespace, row);
        }
        if changed {
            tenant.revision += 1;
        }
        if let Some(replace) = &req.replace_scope {
            let key = (replace.attribute.clone(), replace.value.clone());
            // An unowned scope is claimed by its first writer, as a source
            // namespace is.
            let owner_producer = tenant
                .scopes
                .get(&key)
                .map(|scope| scope.owner_producer.clone())
                .filter(|owner| !owner.is_empty())
                .unwrap_or_else(|| producer.clone());
            tenant.scopes.insert(
                key,
                FakeScope {
                    owner_producer,
                    generation: replace.generation,
                    request_hash: request_hash.clone(),
                },
            );
        }

        let (counts, per_item_nodes, per_item_edges) = tally.into_parts();
        let outcome = IngestOutcome {
            revision: self.revision_of(tenant),
            replayed: false,
            counts,
            per_item_nodes,
            per_item_edges,
        };
        if let Some(key) = &req.idempotency_key {
            tenant.receipts.insert(
                (producer, key.clone()),
                Receipt {
                    request_hash,
                    epoch: self.epoch,
                    outcome: outcome.clone(),
                },
            );
        }
        Ok(outcome)
    }

    async fn soft_delete(
        &self,
        ctx: &StoreCtx<'_>,
        req: DeleteRequest,
    ) -> Result<DeleteOutcome, GraphStoreError> {
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.writable(ctx.tenant)?;

        let (req, expected_version) = match req {
            DeleteRequest::EdgeAtVersion {
                edge_key,
                expected_version,
            } => (DeleteRequest::Edge(edge_key), Some(expected_version)),
            req => (req, None),
        };
        let (nodes, edges) = match req {
            DeleteRequest::Node(key) => {
                let Some(index) = tenant.nodes.iter().position(|n| n.key == key && !n.deleted)
                else {
                    // Rule 3 of the Soft Delete Contract: deleting an
                    // already-tombstoned row is a no-op, not an absence. A
                    // key that was never here still reads as absent.
                    let tombstoned = tenant.nodes.iter().any(|n| n.key == key);
                    return settle_no_op(self, tenant, tombstoned);
                };
                let id = tenant.nodes[index].id;
                let mut tombstoned = 0u64;
                for edge in &mut tenant.edges {
                    if !edge.deleted && (edge.src == id || edge.dst == id) {
                        edge.deleted = true;
                        edge.version += 1;
                        edge.audit.tombstoned(&ctx.subject);
                        tombstoned += 1;
                    }
                }
                tenant.nodes[index].deleted = true;
                tenant.nodes[index].audit.tombstoned(&ctx.subject);
                (1u64, tombstoned)
            }
            // Taken apart above.
            DeleteRequest::EdgeAtVersion { edge_key: key, .. } | DeleteRequest::Edge(key) => {
                let Some(position) = tenant.edges.iter().position(|e| e.key == key && !e.deleted)
                else {
                    let tombstoned = tenant.edges.iter().any(|e| e.key == key);
                    return settle_no_op(self, tenant, tombstoned);
                };
                // An edge is a statement about two nodes: tombstoning it needs
                // both endpoints visible, the rule the edge read follows.
                let (src, dst) = (tenant.edges[position].src, tenant.edges[position].dst);
                let visible = |id: i64| tenant.nodes.iter().any(|n| n.id == id && !n.deleted);
                if !(visible(src) && visible(dst)) {
                    return Err(GraphStoreError::NotFound);
                }
                let stored = tenant.edges[position].version;
                if let Some(expected) = expected_version
                    && expected != stored
                {
                    return Err(GraphStoreError::VersionMismatch {
                        reason: format!(
                            "expected version {expected} of edge `{key}`, stored version is \
                             {stored}"
                        ),
                    });
                }
                let edge = &mut tenant.edges[position];
                edge.deleted = true;
                edge.version += 1;
                edge.audit.tombstoned(&ctx.subject);
                (0u64, 1u64)
            }
        };

        tenant.revision += 1;
        Ok(DeleteOutcome {
            revision: self.revision_of(tenant),
            tombstoned_nodes: nodes,
            tombstoned_edges: edges,
        })
    }

    async fn purge_node(
        &self,
        ctx: &StoreCtx<'_>,
        key: NodeKey,
        options: graph_storage_sdk::models::PurgeOptions,
    ) -> Result<graph_storage_sdk::models::PurgeOutcome, GraphStoreError> {
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.writable(ctx.tenant)?;
        // Live or tombstoned, as the built-in store: both hold the key.
        let Some(position) = tenant.nodes.iter().position(|n| n.key == key) else {
            return Ok(graph_storage_sdk::models::PurgeOutcome {
                revision: self.revision_of(tenant),
                purged_nodes: 0,
                purged_edges: 0,
            });
        };
        if let Some(expected) = options.expected_created_at
            && tenant.nodes[position].audit.created_at != expected
        {
            return Err(crate::infra::store::purge::another_instance(
                &key,
                expected,
                tenant.nodes[position].audit.created_at,
            ));
        }
        if options.only_tombstoned && !tenant.nodes[position].deleted {
            return Err(live_under_only_tombstoned(&key));
        }
        let id = tenant.nodes[position].id;
        let before = tenant.edges.len();
        tenant.edges.retain(|edge| edge.src != id && edge.dst != id);
        let purged_edges = (before - tenant.edges.len()) as u64;
        tenant.nodes.remove(position);
        tenant.revision += 1;
        Ok(graph_storage_sdk::models::PurgeOutcome {
            revision: self.revision_of(tenant),
            purged_nodes: 1,
            purged_edges,
        })
    }

    async fn purge_scope_batch(
        &self,
        ctx: &StoreCtx<'_>,
        attribute: &str,
        value: &serde_json::Value,
        max_nodes: u32,
    ) -> Result<graph_storage_sdk::models::PurgeScopeOutcome, GraphStoreError> {
        if !crate::infra::store::scope::plain(attribute) {
            return Err(GraphStoreError::InvalidQuery {
                what: format!("scope attribute `{attribute}` is not a plain payload field name"),
            });
        }
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.writable(ctx.tenant)?;
        // Membership as the built-in store asks it: the payload contains the
        // attribute as that value, of that JSON type.
        let member = |node: &FakeNode| {
            node.payload
                .as_ref()
                .and_then(|payload| payload.get(attribute))
                .is_some_and(|stored| same_scalar(stored, value))
        };
        // Live members first, then tombstoned ones, as the built-in store
        // reads them.
        let mut ids: Vec<i64> = Vec::new();
        for tombstoned in [false, true] {
            ids.extend(
                tenant
                    .nodes
                    .iter()
                    .filter(|node| node.deleted == tombstoned && member(node))
                    .map(|node| node.id),
            );
        }
        ids.truncate(max_nodes as usize);
        let complete = ids.len() < max_nodes as usize;
        let doomed: std::collections::BTreeSet<i64> = ids.into_iter().collect();
        let edges_before = tenant.edges.len();
        tenant
            .edges
            .retain(|edge| !doomed.contains(&edge.src) && !doomed.contains(&edge.dst));
        let purged_edges = (edges_before - tenant.edges.len()) as u64;
        let nodes_before = tenant.nodes.len();
        tenant.nodes.retain(|node| !doomed.contains(&node.id));
        let purged_nodes = (nodes_before - tenant.nodes.len()) as u64;
        if purged_nodes + purged_edges > 0 {
            tenant.revision += 1;
        }
        Ok(graph_storage_sdk::models::PurgeScopeOutcome {
            revision: self.revision_of(tenant),
            purged_nodes,
            purged_edges,
            complete,
        })
    }

    async fn begin_read(&self, ctx: &StoreCtx<'_>) -> Result<ReadSnapshot, GraphStoreError> {
        assert!(
            !self.declines_snapshots,
            "a caller asked for a snapshot from a store that declares it has none; \
             the declaration is the contract, not a hint"
        );
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants.by_id.entry(ctx.tenant).or_default();
        let id = Uuid::now_v7();
        let data = snapshot_data(tenant);
        let revision = self.revision_of(tenant);
        tenant.snapshots.insert(id, Box::new(data));
        Ok(ReadSnapshot { id, revision })
    }

    async fn end_read(&self, snapshot: ReadSnapshot) -> Result<(), GraphStoreError> {
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        for tenant in tenants.by_id.values_mut() {
            tenant.snapshots.remove(&snapshot.id);
        }
        Ok(())
    }

    async fn revision(&self, ctx: &StoreCtx<'_>) -> Result<GraphRevision, GraphStoreError> {
        let drift = self.drift_per_revision_read
            * self
                .revision_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let observed = tenants.by_id.get(&ctx.tenant).map_or(
            GraphRevision {
                source_epoch: self.epoch,
                revision: 0,
            },
            |t| self.revision_of(t),
        );
        Ok(GraphRevision {
            revision: observed.revision + drift,
            ..observed
        })
    }

    async fn get_node(
        &self,
        ctx: &StoreCtx<'_>,
        key: &NodeKey,
        adjacency_limit: u32,
    ) -> Result<NodeView, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Err(GraphStoreError::NotFound);
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants
            .by_id
            .get(&ctx.tenant)
            .ok_or(GraphStoreError::NotFound)?;
        let (nodes, edges, revision) = visible(tenant, ctx);
        let node = nodes
            .iter()
            .find(|n| &n.key == key && !n.deleted)
            .ok_or(GraphStoreError::NotFound)?;

        let by_id: BTreeMap<i64, &FakeNode> = nodes
            .iter()
            .filter(|n| !n.deleted)
            .map(|n| (n.id, n))
            .collect();
        let mut adjacency = Vec::new();
        let mut truncated = false;
        // The bound applies per direction, as in the built-in store: a node
        // with many incoming edges still shows all of its outgoing ones. A
        // neighbour the caller cannot see takes its slot and is then absent,
        // which is also what the built-in store does.
        let mut taken = [0u32; 2];
        for edge in edges.iter().filter(|e| !e.deleted) {
            let (side, other, slot) = if edge.src == node.id {
                (AdjacencySide::Outgoing, edge.dst, 0)
            } else if edge.dst == node.id {
                (AdjacencySide::Incoming, edge.src, 1)
            } else {
                continue;
            };
            if taken[slot] >= adjacency_limit {
                truncated = true;
                continue;
            }
            taken[slot] += 1;
            let Some(neighbour) = by_id.get(&other) else {
                continue;
            };
            adjacency.push(AdjacencyEntry {
                edge_key: edge.key.clone(),
                edge_type_id: edge.type_id.clone(),
                side,
                neighbor_key: neighbour.key.clone(),
                neighbor_type_id: neighbour.type_id.clone(),
                discriminator: edge.discriminator.clone(),
            });
        }
        Ok(view_of(
            node,
            ctx.tenant,
            GraphRevision {
                source_epoch: self.epoch,
                revision,
            },
            adjacency,
            truncated,
        ))
    }

    async fn list_node_edges(
        &self,
        ctx: &StoreCtx<'_>,
        query: &NodeEdgesQuery,
    ) -> Result<NodeEdgesPage, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Err(GraphStoreError::NotFound);
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants
            .by_id
            .get(&ctx.tenant)
            .ok_or(GraphStoreError::NotFound)?;
        let (nodes, edges, revision) = visible(tenant, ctx);
        let live: BTreeMap<i64, &FakeNode> = nodes
            .iter()
            .filter(|n| !n.deleted)
            .map(|n| (n.id, n))
            .collect();
        let node = live
            .values()
            .find(|n| n.key == query.node_key)
            .ok_or(GraphStoreError::NotFound)?;
        let mut scanned: Vec<&FakeEdge> = edges
            .iter()
            .filter(|e| !e.deleted)
            .filter(|e| match query.direction {
                Direction::Outgoing => e.src == node.id,
                Direction::Incoming => e.dst == node.id,
                Direction::Either => e.src == node.id || e.dst == node.id,
            })
            .filter(|e| query.after.is_none_or(|after| e.id > after))
            .filter(|e| {
                query
                    .edge_types
                    .as_ref()
                    .is_none_or(|set| set.contains(&e.type_id))
            })
            .filter(|e| {
                query.discriminators.is_empty()
                    || e.discriminator
                        .as_ref()
                        .is_some_and(|d| query.discriminators.contains(d))
            })
            .collect();
        scanned.sort_by_key(|e| e.id);
        let limit = query.limit.max(1) as usize;
        let more = scanned.len() > limit;
        scanned.truncate(limit);
        let next_after = if more {
            scanned.last().map(|e| e.id)
        } else {
            None
        };
        let observed = GraphRevision {
            source_epoch: self.epoch,
            revision,
        };
        let items = scanned
            .into_iter()
            .filter_map(|edge| {
                let src = live.get(&edge.src)?;
                let dst = live.get(&edge.dst)?;
                Some(EdgeView {
                    edge_key: edge.key.clone(),
                    edge_type_id: edge.type_id.clone(),
                    src: src.key.clone(),
                    dst: dst.key.clone(),
                    discriminator: edge.discriminator.clone(),
                    payload: edge.payload.clone(),
                    envelope: edge.audit.envelope(
                        edge.key.clone(),
                        ctx.tenant,
                        Some(edge.version),
                        observed,
                    ),
                })
            })
            .collect();
        Ok(NodeEdgesPage {
            items,
            next_after,
            revision: observed,
        })
    }

    async fn get_edge(
        &self,
        ctx: &StoreCtx<'_>,
        key: &EdgeKey,
    ) -> Result<EdgeView, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Err(GraphStoreError::NotFound);
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let tenant = tenants
            .by_id
            .get(&ctx.tenant)
            .ok_or(GraphStoreError::NotFound)?;
        let (nodes, edges, revision) = visible(tenant, ctx);
        let edge = edges
            .iter()
            .find(|e| &e.key == key && !e.deleted)
            .ok_or(GraphStoreError::NotFound)?;
        // Both endpoints visible or the edge is not: the same induced-subgraph
        // rule the PostgreSQL store applies.
        let endpoint = |id: i64| nodes.iter().find(|n| n.id == id && !n.deleted);
        let (Some(src), Some(dst)) = (endpoint(edge.src), endpoint(edge.dst)) else {
            return Err(GraphStoreError::NotFound);
        };
        Ok(EdgeView {
            edge_key: edge.key.clone(),
            edge_type_id: edge.type_id.clone(),
            src: src.key.clone(),
            dst: dst.key.clone(),
            discriminator: edge.discriminator.clone(),
            payload: edge.payload.clone(),
            envelope: edge.audit.envelope(
                edge.key.clone(),
                ctx.tenant,
                Some(edge.version),
                GraphRevision {
                    source_epoch: self.epoch,
                    revision,
                },
            ),
        })
    }

    async fn hydrate_nodes(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[NodeId],
    ) -> Result<Vec<NodeView>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(Vec::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(Vec::new());
        };
        let (nodes, _, revision) = visible(tenant, ctx);
        let revision = GraphRevision {
            source_epoch: self.epoch,
            revision,
        };
        let views: Vec<NodeView> = ids
            .iter()
            .filter_map(|id| nodes.iter().find(|n| n.id == *id && !n.deleted))
            .map(|n| view_of(n, ctx.tenant, revision, Vec::new(), false))
            .collect();
        self.rows_hydrated
            .fetch_add(views.len() as u64, std::sync::atomic::Ordering::Relaxed);
        self.hydrate_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(views)
    }

    async fn listed_edge_payloads(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, serde_json::Value>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(BTreeMap::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(BTreeMap::new());
        };
        let (_, edges, _) = visible(tenant, ctx);
        Ok(edges
            .iter()
            .filter(|e| !e.deleted && ids.contains(&e.id))
            .map(|e| {
                (
                    e.id,
                    e.payload.clone().unwrap_or_else(|| serde_json::json!({})),
                )
            })
            .collect())
    }

    async fn node_refs(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[NodeId],
    ) -> Result<Vec<NodeRef>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(Vec::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(Vec::new());
        };
        let (nodes, _, _) = visible(tenant, ctx);
        Ok(nodes
            .iter()
            .filter(|n| !n.deleted && ids.contains(&n.id))
            .map(|n| NodeRef {
                node_key: n.key.clone(),
                type_id: n.type_id.clone(),
            })
            .collect())
    }

    async fn list_edges_among(
        &self,
        ctx: &StoreCtx<'_>,
        query: &EdgesAmongQuery,
    ) -> Result<EdgesAmongPage, GraphStoreError> {
        let empty = |revision| EdgesAmongPage {
            items: Vec::new(),
            more: false,
            revision: GraphRevision {
                source_epoch: self.epoch,
                revision,
            },
        };
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(empty(0));
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(empty(0));
        };
        let (nodes, edges, revision) = visible(tenant, ctx);
        let named: BTreeMap<i64, &str> = nodes
            .iter()
            .filter(|n| !n.deleted && query.node_keys.contains(&n.key))
            .map(|n| (n.id, n.key.as_str()))
            .collect();
        let mut items: Vec<(i64, graph_storage_sdk::models::EdgeRef)> = edges
            .iter()
            .filter(|e| !e.deleted && query.after.is_none_or(|after| e.id > after))
            .filter(|e| {
                query
                    .edge_types
                    .as_ref()
                    .is_none_or(|set| set.contains(&e.type_id))
            })
            .filter(|e| {
                query.discriminators.is_empty()
                    || e.discriminator
                        .as_ref()
                        .is_some_and(|d| query.discriminators.contains(d))
            })
            .filter_map(|e| {
                Some((
                    e.id,
                    graph_storage_sdk::models::EdgeRef {
                        edge_key: e.key.clone(),
                        edge_type_id: e.type_id.clone(),
                        src: (*named.get(&e.src)?).to_owned(),
                        dst: (*named.get(&e.dst)?).to_owned(),
                        discriminator: e.discriminator.clone(),
                        payload: None,
                    },
                ))
            })
            .collect();
        items.sort_by_key(|(id, _)| *id);
        let limit = query.limit.max(1) as usize;
        let more = items.len() > limit;
        items.truncate(limit);
        Ok(EdgesAmongPage {
            items,
            more,
            ..empty(revision)
        })
    }

    async fn phantom_types(
        &self,
        ctx: &StoreCtx<'_>,
        type_ids: &[GtsTypeId],
    ) -> Result<std::collections::BTreeSet<GtsTypeId>, GraphStoreError> {
        self.phantom_reads
            .count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.phantom_reads.failing {
            return Err(GraphStoreError::Unavailable {
                reason: "phantom_types is failing, as this test asked".to_owned(),
            });
        }
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(std::collections::BTreeSet::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(std::collections::BTreeSet::new());
        };
        Ok(type_ids
            .iter()
            .filter(|id| {
                tenant.types.get(*id).is_some_and(|record| {
                    record.effective_traits.family.as_deref() == Some("phantom")
                })
            })
            .cloned()
            .collect())
    }

    async fn node_types(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[NodeId],
    ) -> Result<Vec<(NodeId, GtsTypeId)>, GraphStoreError> {
        match self.node_types_answer {
            NodeTypesAnswer::Typed => {}
            NodeTypesAnswer::Unsupported => {
                return Err(GraphStoreError::Unsupported { what: "node_types" });
            }
            NodeTypesAnswer::Failing => {
                return Err(GraphStoreError::Unavailable {
                    reason: "node_types is failing, as this test asked".to_owned(),
                });
            }
        }
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(Vec::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(Vec::new());
        };
        let (nodes, _, _) = visible(tenant, ctx);
        Ok(ids
            .iter()
            .filter_map(|id| nodes.iter().find(|n| n.id == *id && !n.deleted))
            .map(|n| (n.id, n.type_id.clone()))
            .collect())
    }

    async fn search(
        &self,
        ctx: &StoreCtx<'_>,
        req: SearchRequest,
        vector: Option<VectorArm>,
    ) -> Result<SearchResponse, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(SearchResponse {
                truncated: None,
                hits: Vec::new(),
                revision: GraphRevision {
                    source_epoch: self.epoch,
                    revision: 0,
                },
            });
        }
        // Substring matching, not a text-search engine: enough to assert that
        // scoping and revision stamping hold on every arm. The vector arm, by
        // contrast, is real cosine over the stored vectors -- the acceptance
        // test (a document retrieved by its own text) has to mean the same
        // thing here as against the database.
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Err(GraphStoreError::NotFound);
        };
        let (nodes, _, revision) = visible(tenant, ctx);
        // The caller's type filter, resolved through the platform matcher as
        // `resolve_type_set` does — a pattern list that resolves to nothing
        // admits nothing, which is not the same as an absent filter.
        let admitted: Option<BTreeSet<String>> = if req.type_patterns.is_empty() {
            None
        } else {
            Some(
                tenant
                    .types
                    .values()
                    .filter(|record| {
                        ontology::matches_any_pattern(&record.type_id, &req.type_patterns)
                            .unwrap_or(false)
                    })
                    .map(|record| record.type_id.clone())
                    .collect(),
            )
        };
        let live: Vec<&FakeNode> = nodes
            .iter()
            .filter(|n| !n.deleted)
            .filter(|n| {
                admitted
                    .as_ref()
                    .is_none_or(|types| types.contains(&n.type_id))
            })
            .collect();

        let lexical: Vec<&FakeNode> =
            if matches!(req.mode, SearchMode::Lexical | SearchMode::Hybrid) {
                let needle = req.query.clone().unwrap_or_default().to_lowercase();
                live.iter()
                    .copied()
                    .filter(|n| needle.is_empty() || n.search_text.to_lowercase().contains(&needle))
                    .take(req.arm_limit as usize)
                    .collect()
            } else {
                Vec::new()
            };

        let ranked: Vec<&FakeNode> = match &vector {
            Some(arm) if matches!(req.mode, SearchMode::Vector | SearchMode::Hybrid) => {
                // Only current vectors rank: a vector of another epoch came
                // from another model, and one whose input changed carries no
                // epoch at all.
                let mut scored: Vec<(f64, &FakeNode)> = live
                    .iter()
                    .copied()
                    .filter(|n| n.embedding_epoch == Some(arm.epoch))
                    .filter_map(|n| {
                        n.embedding
                            .as_ref()
                            .map(|stored| (cosine_distance(stored, &arm.query_vector), n))
                    })
                    .collect();
                scored.sort_by(|a, b| {
                    a.0.partial_cmp(&b.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.1.id.cmp(&b.1.id))
                });
                scored
                    .into_iter()
                    .map(|(_, n)| n)
                    .take(req.arm_limit as usize)
                    .collect()
            }
            _ => Vec::new(),
        };

        Ok(SearchResponse {
            truncated: None,
            hits: fuse_arms(&lexical, &ranked, req.limit as usize),
            revision: GraphRevision {
                source_epoch: self.epoch,
                revision,
            },
        })
    }

    async fn project_table(
        &self,
        ctx: &StoreCtx<'_>,
        req: ProjectionRequest,
    ) -> Result<toolkit_odata::Page<NodeRow>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(toolkit_odata::Page {
                items: Vec::new(),
                page_info: empty_page_info(),
            });
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Err(GraphStoreError::NotFound);
        };
        let (selected, revision) = listed(tenant, ctx, &req)?;
        let limit = req.query.limit.unwrap_or(200);
        let with_payload = projection::selects_payload(&req.query);

        let items = selected
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .map(|n| NodeRow {
                envelope: n.audit.envelope(
                    n.key.clone(),
                    ctx.tenant,
                    Some(n.version),
                    GraphRevision {
                        source_epoch: self.epoch,
                        revision,
                    },
                ),
                node_key: n.key.clone(),
                type_id: n.type_id.clone(),
                name: n.name.clone(),
                payload: with_payload.then(|| n.payload.clone()).flatten(),
            })
            .collect();
        Ok(toolkit_odata::Page {
            items,
            page_info: toolkit_odata::page::PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit,
            },
        })
    }

    async fn count_table(
        &self,
        ctx: &StoreCtx<'_>,
        req: ProjectionRequest,
        max: u64,
    ) -> Result<graph_storage_sdk::models::NodeCount, GraphStoreError> {
        let revision_of = |revision| GraphRevision {
            source_epoch: self.epoch,
            revision,
        };
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(graph_storage_sdk::models::NodeCount {
                count: 0,
                capped: false,
                revision: revision_of(0),
            });
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Err(GraphStoreError::NotFound);
        };
        let (selected, revision) = listed(tenant, ctx, &req)?;
        let seen = selected.len() as u64;
        Ok(graph_storage_sdk::models::NodeCount {
            count: seen.min(max),
            capped: seen > max,
            revision: revision_of(revision),
        })
    }

    async fn load_topology(
        &self,
        _ctx: &StoreCtx<'_>,
        _req: TopologyRequest,
    ) -> Result<TopologyPage, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "topology" })
    }

    async fn resolve_node_ids(
        &self,
        ctx: &StoreCtx<'_>,
        keys: &[NodeKey],
    ) -> Result<Vec<(NodeKey, NodeId)>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(Vec::new());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(Vec::new());
        };
        let (nodes, _, _) = visible(tenant, ctx);
        Ok(keys
            .iter()
            .filter_map(|key| {
                nodes
                    .iter()
                    .find(|n| &n.key == key && !n.deleted)
                    .map(|n| (key.clone(), n.id))
            })
            .collect())
    }

    async fn embedding_state(
        &self,
        ctx: &StoreCtx<'_>,
        keys: &[NodeKey],
    ) -> Result<Vec<Option<EmbeddingState>>, GraphStoreError> {
        if !scope_admits(ctx.scope, ctx.tenant) {
            return Ok(keys.iter().map(|_| None).collect());
        }
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(keys.iter().map(|_| None).collect());
        };
        let (nodes, _, _) = visible(tenant, ctx);
        Ok(keys
            .iter()
            .map(|key| {
                nodes
                    .iter()
                    .find(|n| &n.key == key && !n.deleted)
                    .map(|n| EmbeddingState {
                        input_hash: n.embedding_input_hash.clone(),
                        vector_epoch: if n.embedding.is_some() {
                            n.embedding_epoch
                        } else {
                            None
                        },
                    })
            })
            .collect())
    }

    async fn fence_tenant(
        &self,
        ctx: &StoreCtx<'_>,
        deletion_generation: Option<DeletionGeneration>,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        self.offboards()?;
        let tenant = ctx.tenant;
        if tenant.is_nil() {
            return Err(GraphStoreError::InvalidQuery {
                what: "the nil tenant holds the deployment's own state and cannot be offboarded"
                    .to_owned(),
            });
        }
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        Ok(tenants
            .offboardings
            .entry(tenant)
            .or_insert_with(|| TenantOffboarding {
                tenant_id: tenant,
                deletion_generation,
                fenced_at: OffsetDateTime::now_utc(),
                completed_at: None,
                removed: OffboardingCounts::default(),
                failures: 0,
                last_failure: None,
            })
            .clone())
    }

    async fn tenant_offboarding(
        &self,
        ctx: &StoreCtx<'_>,
    ) -> Result<Option<TenantOffboarding>, GraphStoreError> {
        self.offboards()?;
        Ok(self
            .tenants
            .lock()
            .map_err(|_| poisoned())?
            .offboardings
            .get(&ctx.tenant)
            .cloned())
    }

    async fn fenced_tenants(&self, ctx: &StoreCtx<'_>) -> Result<Vec<TenantId>, GraphStoreError> {
        self.offboards()?;
        Ok(self
            .tenants
            .lock()
            .map_err(|_| poisoned())?
            .offboardings
            .values()
            .filter(|record| !record.is_complete() && scope_admits(ctx.scope, record.tenant_id))
            .map(|record| record.tenant_id)
            .collect())
    }

    async fn all_fenced_tenant_ids(&self) -> Result<Vec<TenantId>, GraphStoreError> {
        self.offboards()?;
        self.fence_reads
            .count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let delay = *self.fence_reads.delay.lock().map_err(|_| poisoned())?;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self
            .fence_reads
            .failing
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(GraphStoreError::Unavailable {
                reason: "a failure the test asked for".to_owned(),
            });
        }
        Ok(self
            .tenants
            .lock()
            .map_err(|_| poisoned())?
            .offboardings
            .keys()
            .copied()
            .collect())
    }

    async fn offboard_step(
        &self,
        tenant: TenantId,
        batch: std::num::NonZeroU64,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        self.offboards()?;
        if let Some(failing) = self
            .failing_offboarding
            .lock()
            .map_err(|_| poisoned())?
            .as_mut()
            .filter(|failing| failing.tenant == tenant)
        {
            if failing.succeed_first > 0 {
                failing.succeed_first -= 1;
            } else {
                failing.attempts += 1;
                return Err(GraphStoreError::Unavailable {
                    reason: "a failure the test asked for".to_owned(),
                });
            }
        }
        let batch = usize::try_from(batch.get()).unwrap_or(usize::MAX);
        let mut guard = self.tenants.lock().map_err(|_| poisoned())?;
        let Tenants {
            by_id,
            offboardings,
        } = &mut *guard;
        let record = offboardings
            .get_mut(&tenant)
            .ok_or(GraphStoreError::NotFound)?;
        if record.is_complete() {
            return Ok(record.clone());
        }
        // One kind per step and at most `batch` rows of it, in the built-in
        // store's order, so a test sees the deletion take the same steps on
        // either store.
        let removed = by_id.get_mut(&tenant).map(|data| {
            if !data.edges.is_empty() {
                let n = data.edges.len().min(batch);
                data.edges.drain(..n);
                counted(|counts| counts.edges = n as u64)
            } else if !data.nodes.is_empty() {
                let n = data.nodes.len().min(batch);
                data.nodes.drain(..n);
                counted(|counts| counts.nodes = n as u64)
            } else if !data.types.is_empty() {
                let gone: Vec<String> = data.types.keys().take(batch).cloned().collect();
                for id in &gone {
                    data.types.remove(id);
                    data.index_kinds.remove(id);
                }
                counted(|counts| counts.types = gone.len() as u64)
            } else if !data.scopes.is_empty() {
                let gone: Vec<_> = data.scopes.keys().take(batch).cloned().collect();
                for key in &gone {
                    data.scopes.remove(key);
                }
                counted(|counts| counts.scopes = gone.len() as u64)
            } else if !data.receipts.is_empty() {
                let gone: Vec<_> = data.receipts.keys().take(batch).cloned().collect();
                for key in &gone {
                    data.receipts.remove(key);
                }
                counted(|counts| counts.receipts = gone.len() as u64)
            } else if !data.namespaces.is_empty() {
                let gone: Vec<_> = data.namespaces.keys().take(batch).cloned().collect();
                for key in &gone {
                    data.namespaces.remove(key);
                }
                counted(|counts| counts.namespaces = gone.len() as u64)
            } else {
                // The revision and the snapshots are left: the tenant's
                // metadata, which goes with its entry below.
                counted(|counts| counts.meta = 1)
            }
        });
        if removed.is_some_and(|counts| counts.meta > 0) {
            by_id.remove(&tenant);
        }
        match removed {
            Some(counts) => record.removed.add(&counts),
            None => record.completed_at = Some(OffsetDateTime::now_utc()),
        }
        record.failures = 0;
        record.last_failure = None;
        Ok(record.clone())
    }

    async fn record_offboarding_failure(
        &self,
        tenant: TenantId,
        error: &GraphStoreError,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        self.offboards()?;
        let mut tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let record = tenants
            .offboardings
            .get_mut(&tenant)
            .ok_or(GraphStoreError::NotFound)?;
        record.failures = record.failures.saturating_add(1);
        record.last_failure = Some(OffboardingFailure {
            class: error.class().to_owned(),
            at: OffsetDateTime::now_utc(),
        });
        Ok(record.clone())
    }

    async fn pending_offboardings(&self) -> Result<Vec<TenantOffboarding>, GraphStoreError> {
        self.offboards()?;
        let tenants = self.tenants.lock().map_err(|_| poisoned())?;
        let mut pending: Vec<TenantOffboarding> = tenants
            .offboardings
            .values()
            .filter(|record| !record.is_complete())
            .cloned()
            .collect();
        pending.sort_by_key(|record| record.fenced_at);
        Ok(pending)
    }
}

/// Counts with one kind set: `OffboardingCounts` is non-exhaustive.
fn counted(set: impl FnOnce(&mut OffboardingCounts)) -> OffboardingCounts {
    let mut counts = OffboardingCounts::default();
    set(&mut counts);
    counts
}

/// The rows a projection lists, in its order, and the revision it observed:
/// one selection for the listing and its count, so the two cannot disagree.
fn listed<'t>(
    tenant: &'t Tenant,
    ctx: &StoreCtx<'_>,
    req: &ProjectionRequest,
) -> Result<(Vec<&'t FakeNode>, i64), GraphStoreError> {
    let (nodes, _, revision) = visible(tenant, ctx);
    let selected: Vec<&FakeNode> = nodes
        .iter()
        .filter(|n| !n.deleted)
        .filter(|n| {
            req.type_set
                .as_ref()
                .is_none_or(|set| set.contains(&n.type_id))
        })
        .collect();

    // Column-only filter and ordering are the platform's on the real
    // store, and the fake answers the unfiltered page for them. A payload
    // path is this gear's own rule, so the fake evaluates the shared plan
    // -- the admissibility check and the semantics it implies are then
    // asserted against both implementations (ADR-0003).
    let selected: Vec<&FakeNode> = if projection::mentions_payload(&req.query) {
        let admitted = req.type_set.as_ref().map(|set| {
            let kinds: Vec<BTreeMap<String, ontology::ScalarKind>> = set
                .0
                .iter()
                .map(|type_id| tenant.index_kinds.get(type_id).cloned().unwrap_or_default())
                .collect();
            projection::admitted_paths(&kinds)
        });
        let plan = projection::plan(&req.query, admitted.as_ref())
            .map_err(|error| GraphStoreError::InvalidQuery { what: error.0 })?;
        if req.query.cursor.is_some() {
            return Err(GraphStoreError::InvalidQuery {
                what: "the in-memory store does not page a payload projection".to_owned(),
            });
        }
        let mut rows: Vec<&FakeNode> = selected
            .into_iter()
            .filter(|n| plan.filter.as_ref().is_none_or(|p| eval::holds(p, n)))
            .collect();
        rows.sort_by(|a, b| eval::order(&plan, a, b));
        rows
    } else {
        selected
    };
    Ok((selected, revision))
}

/// The fake's own engine, so traversal conformance has a second
/// implementation too.
pub struct FakeGraphEngine {
    store: std::sync::Arc<FakeGraphStore>,
}

impl FakeGraphEngine {
    pub fn new(store: std::sync::Arc<FakeGraphStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl graph_storage_sdk::plugin_api::GraphEngineV1 for FakeGraphEngine {
    fn capabilities(&self) -> graph_storage_sdk::models::EngineCapabilities {
        graph_storage_sdk::models::EngineCapabilities::default()
    }

    async fn cursor(
        &self,
        ctx: &StoreCtx<'_>,
    ) -> Result<
        graph_storage_sdk::plugin_api::EngineCursor,
        graph_storage_sdk::plugin_api::GraphEngineError,
    > {
        let revision = GraphStoreV1::revision(self.store.as_ref(), ctx)
            .await
            .map_err(|error| {
                graph_storage_sdk::plugin_api::GraphEngineError::Internal(error.to_string())
            })?;
        Ok(graph_storage_sdk::plugin_api::EngineCursor { revision })
    }

    async fn expand(
        &self,
        ctx: &StoreCtx<'_>,
        req: graph_storage_sdk::plugin_api::ExpandRequest,
    ) -> Result<
        graph_storage_sdk::plugin_api::ExpandResponse,
        graph_storage_sdk::plugin_api::GraphEngineError,
    > {
        use graph_storage_sdk::models::Direction;

        let tenants = self.store.tenants.lock().map_err(|_| {
            graph_storage_sdk::plugin_api::GraphEngineError::Internal("poisoned".into())
        })?;
        let Some(tenant) = tenants.by_id.get(&ctx.tenant) else {
            return Ok(graph_storage_sdk::plugin_api::ExpandResponse {
                reached: Vec::new(),
                degrees: Vec::new(),
                edges: Vec::new(),
                truncated: None,
                served_by: graph_storage_sdk::plugin_api::HopBackend::TwoQuery,
            });
        };
        let (nodes, edges, _) = visible(tenant, ctx);
        let live: BTreeMap<i64, &FakeNode> = nodes
            .iter()
            .filter(|n| !n.deleted)
            .map(|n| (n.id, n))
            .collect();
        let frontier: std::collections::BTreeSet<i64> = req.frontier.iter().copied().collect();

        let mut reached = Vec::new();
        let mut out_edges = Vec::new();
        for edge in edges.iter().filter(|e| !e.deleted) {
            if let Some(set) = &req.edge_types
                && !set.contains(&edge.type_id)
            {
                continue;
            }
            if let Some(wanted) = &req.discriminators
                && !edge
                    .discriminator
                    .as_ref()
                    .is_some_and(|value| wanted.contains(value))
            {
                continue;
            }
            let (Some(src), Some(dst)) = (live.get(&edge.src), live.get(&edge.dst)) else {
                continue;
            };
            let forward = frontier.contains(&edge.src)
                && matches!(req.direction, Direction::Outgoing | Direction::Either);
            let backward = frontier.contains(&edge.dst)
                && matches!(req.direction, Direction::Incoming | Direction::Either);
            if !forward && !backward {
                continue;
            }
            if forward {
                reached.push(edge.dst);
            }
            if backward {
                reached.push(edge.src);
            }
            out_edges.push(graph_storage_sdk::models::EdgeRef {
                edge_key: edge.key.clone(),
                edge_type_id: edge.type_id.clone(),
                src: src.key.clone(),
                dst: dst.key.clone(),
                discriminator: edge.discriminator.clone(),
                payload: None,
            });
        }
        reached.sort_unstable();
        reached.dedup();

        // The reached nodes' own degree in the authorized subgraph, as the
        // built-in engine computes it: a ranking only one implementation
        // gets right is a ranking the conformance suite cannot see.
        let degrees = if req.with_degrees {
            let mut incident: BTreeMap<i64, u32> = BTreeMap::new();
            for edge in edges.iter().filter(|e| !e.deleted) {
                if live.contains_key(&edge.src) && live.contains_key(&edge.dst) {
                    for id in [edge.src, edge.dst] {
                        *incident.entry(id).or_default() += 1;
                    }
                }
            }
            reached
                .iter()
                .map(|id| incident.get(id).copied().unwrap_or(0))
                .collect()
        } else {
            Vec::new()
        };

        Ok(graph_storage_sdk::plugin_api::ExpandResponse {
            reached,
            degrees,
            edges: out_edges,
            truncated: None,
            served_by: graph_storage_sdk::plugin_api::HopBackend::TwoQuery,
        })
    }

    async fn shortest_path(
        &self,
        _ctx: &StoreCtx<'_>,
        _req: graph_storage_sdk::plugin_api::ShortestPathRequest,
    ) -> Result<
        graph_storage_sdk::plugin_api::PathResponse,
        graph_storage_sdk::plugin_api::GraphEngineError,
    > {
        Err(
            graph_storage_sdk::plugin_api::GraphEngineError::Unsupported {
                what: "shortest_path",
            },
        )
    }

    async fn match_pattern(
        &self,
        _ctx: &StoreCtx<'_>,
        _req: graph_storage_sdk::plugin_api::PatternRequest,
    ) -> Result<
        graph_storage_sdk::plugin_api::PatternResponse,
        graph_storage_sdk::plugin_api::GraphEngineError,
    > {
        Err(
            graph_storage_sdk::plugin_api::GraphEngineError::Unsupported {
                what: "match_pattern",
            },
        )
    }
}

fn poisoned() -> GraphStoreError {
    GraphStoreError::Internal("fake store lock is poisoned".into())
}

/// Equality as `jsonb` compares scalars: numbers by value, so `7` is `7.0`.
fn same_scalar(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    left == right
        || matches!((left.as_f64(), right.as_f64()), (Some(l), Some(r)) if l.total_cmp(&r).is_eq())
}

/// What the fake decided about one identifier that is already registered.
struct Decided {
    outcome: TypeOutcome,
    basis: Option<AdmissionBasis>,
    change: TypeChange,
    revision: i32,
    created_at: OffsetDateTime,
    /// Payloads a migration produced, applied by the write loop — the fake
    /// decides with an immutable borrow of the tenant and writes afterwards,
    /// exactly as the built-in store validates before it writes.
    rewrites: Vec<Rewrite>,
}

/// One migrated row, keyed the way a producer names it.
struct Rewrite {
    family: ItemFamily,
    key: String,
    payload: serde_json::Value,
}

fn fresh_change(type_id: &str) -> TypeChange {
    TypeChange {
        type_id: type_id.to_owned(),
        state: TypeChangeState::New,
        backward: "compatible".to_owned(),
        forward: "compatible".to_owned(),
        diagnostics: Vec::new(),
        traits_changed: Vec::new(),
        rows: None,
        rows_rewritten: None,
        levels_not_evolvable_in_place: Vec::new(),
        migration_required: false,
        admissible: true,
    }
}

/// The same rule the built-in store applies, over in-memory rows.
///
/// The fake carries the data-backed ground too, and not as a stub: an
/// admission ground only the `PostgreSQL` store applies is a ground the
/// conformance suite cannot see, which is the lesson the endpoint-constraint
/// episode taught earlier in this prototype.
fn decide_existing(
    tenant: &Tenant,
    existing: &TypeRecord,
    descriptor: &ontology::TypeDescriptor,
    ancestors: &[(String, serde_json::Value)],
    options: &TypeRegistrationOptions,
) -> Result<Decided, GraphStoreError> {
    let update = options.on_existing == OnExisting::Update;
    let traits_changed =
        evolution::traits_diff(&existing.effective_traits, &descriptor.effective_traits);
    let unchanged = |traits_changed: Vec<graph_storage_sdk::models::TraitChange>| Decided {
        outcome: TypeOutcome::Unchanged,
        basis: None,
        change: TypeChange {
            type_id: descriptor.type_id.clone(),
            state: TypeChangeState::Unchanged,
            backward: "compatible".to_owned(),
            forward: "compatible".to_owned(),
            diagnostics: Vec::new(),
            traits_changed,
            rows: None,
            rows_rewritten: None,
            levels_not_evolvable_in_place: Vec::new(),
            migration_required: false,
            admissible: true,
        },
        revision: existing.revision,
        created_at: existing.created_at,
        rewrites: Vec::new(),
    };

    // Byte-identical re-registration converges. The fake stores the resolved
    // traits as a value rather than as JSON, so unlike the built-in store's
    // column it cannot go stale; the diff is still reported.
    if existing.schema == descriptor.schema {
        if options.migration_for(&descriptor.type_id).is_some() {
            return Err(GraphStoreError::InvalidQuery {
                what: format!(
                    "the migration for `{}` has nothing to migrate towards: the candidate \
                     schema is byte-identical to the registered one",
                    descriptor.type_id
                ),
            });
        }
        return Ok(unchanged(traits_changed));
    }

    let comparison = evolution::compare(
        &existing.schema,
        &descriptor.schema,
        ancestors.iter().cloned(),
    )
    .map_err(|error| validation(0, ItemFamily::Node, &descriptor.type_id, &error.to_string()))?;
    let state = comparison.state();
    let mut change = TypeChange {
        type_id: descriptor.type_id.clone(),
        state,
        backward: comparison.backward.as_str().to_owned(),
        forward: comparison.forward.as_str().to_owned(),
        diagnostics: comparison.diagnostics,
        traits_changed,
        rows: None,
        rows_rewritten: None,
        levels_not_evolvable_in_place: comparison.levels_not_evolvable_in_place,
        migration_required: !matches!(state, TypeChangeState::Compatible),
        admissible: false,
    };

    let accepted = |change: TypeChange, basis: AdmissionBasis, rewrites: Vec<Rewrite>| Decided {
        outcome: TypeOutcome::Updated,
        basis: Some(basis),
        change,
        revision: existing.revision.saturating_add(1),
        created_at: existing.created_at,
        rewrites,
    };

    let migration = options.migration_for(&descriptor.type_id);
    match evolution::decide(
        state,
        evolution::Asked {
            update,
            offered: evolution::offered(migration.is_some(), options.revalidate),
        },
    ) {
        evolution::Decision::Refuse => {
            if options.dry_run {
                return Ok(Decided {
                    outcome: TypeOutcome::Unchanged,
                    basis: None,
                    change,
                    revision: existing.revision,
                    created_at: existing.created_at,
                    rewrites: Vec::new(),
                });
            }
            Err(GraphStoreError::Conflict {
                reason: if update {
                    evolution::refusal_reason(&descriptor.type_id, state, &change.diagnostics, 5)
                } else {
                    format!(
                        "type `{}` is already registered with a different schema",
                        descriptor.type_id
                    )
                },
            })
        }
        evolution::Decision::Accept => {
            change.admissible = true;
            Ok(accepted(change, AdmissionBasis::SchemaProved, Vec::new()))
        }
        evolution::Decision::Migrate => {
            let Some(spec) = migration else {
                return Err(GraphStoreError::Internal(
                    "the rule asked for a migration where none was declared".to_owned(),
                ));
            };
            let plan = crate::domain::migration::compile(spec).map_err(|error| {
                GraphStoreError::InvalidQuery {
                    what: error.to_string(),
                }
            })?;
            let mut chain: Vec<(String, serde_json::Value)> = ancestors.to_vec();
            chain.push((descriptor.type_id.clone(), descriptor.schema.clone()));
            let validator =
                ontology::ChainValidator::compile(&descriptor.schema, chain).map_err(|error| {
                    validation(0, ItemFamily::Node, &descriptor.type_id, &error.to_string())
                })?;
            let (scanned, rewrites, failures) =
                migrate_fake(tenant, &descriptor.type_id, &plan, &validator);
            change.rows = Some(scanned);
            change.rows_rewritten = Some(rewrites.len() as u64);
            if failures.is_empty() {
                change.admissible = true;
                let basis = AdmissionBasis::Migrated {
                    rows_scanned: scanned,
                    rows_rewritten: rewrites.len() as u64,
                };
                return Ok(accepted(
                    change,
                    basis,
                    if options.dry_run {
                        Vec::new()
                    } else {
                        rewrites
                    },
                ));
            }
            if !options.dry_run {
                return Err(GraphStoreError::Validation { items: failures });
            }
            for failure in &failures {
                change.diagnostics.push(SchemaDiagnostic {
                    location: failure.pointer.clone().unwrap_or_default(),
                    finding: "row_invalid_after_migration".to_owned(),
                    message: failure.message.clone(),
                });
            }
            Ok(Decided {
                outcome: TypeOutcome::Unchanged,
                basis: None,
                change,
                revision: existing.revision,
                created_at: existing.created_at,
                rewrites: Vec::new(),
            })
        }
        evolution::Decision::Revalidate => {
            let mut chain: Vec<(String, serde_json::Value)> = ancestors.to_vec();
            chain.push((descriptor.type_id.clone(), descriptor.schema.clone()));
            let validator =
                ontology::ChainValidator::compile(&descriptor.schema, chain).map_err(|error| {
                    validation(0, ItemFamily::Node, &descriptor.type_id, &error.to_string())
                })?;
            let rows = rows_of_type(tenant, &descriptor.type_id);
            change.rows = Some(rows);
            let failures = revalidate_fake(tenant, &descriptor.type_id, &validator);
            if failures.is_empty() {
                change.admissible = true;
                return Ok(accepted(
                    change,
                    AdmissionBasis::DataBacked {
                        rows_validated: rows,
                    },
                    Vec::new(),
                ));
            }
            if !options.dry_run {
                return Err(GraphStoreError::Validation { items: failures });
            }
            for failure in &failures {
                change.diagnostics.push(SchemaDiagnostic {
                    location: failure.pointer.clone().unwrap_or_default(),
                    finding: "stored_row_invalid".to_owned(),
                    message: failure.message.clone(),
                });
            }
            Ok(Decided {
                outcome: TypeOutcome::Unchanged,
                basis: None,
                change,
                revision: existing.revision,
                created_at: existing.created_at,
                rewrites: Vec::new(),
            })
        }
    }
}

/// Live rows of one type, nodes and edges alike.
fn rows_of_type(tenant: &Tenant, type_id: &str) -> u64 {
    let nodes = tenant
        .nodes
        .iter()
        .filter(|node| !node.deleted && node.type_id == type_id)
        .count();
    let edges = tenant
        .edges
        .iter()
        .filter(|edge| !edge.deleted && edge.type_id == type_id)
        .count();
    (nodes + edges) as u64
}

/// Apply the plan to every live row of the type in memory, validate the
/// result, and report what would be written.
///
/// The fake carries the migration too, and not as a stub: a ground for
/// admission only the `PostgreSQL` store applies is a ground the conformance
/// suite cannot see.
fn migrate_fake(
    tenant: &Tenant,
    type_id: &str,
    plan: &crate::domain::migration::Plan,
    validator: &ontology::ChainValidator,
) -> (u64, Vec<Rewrite>, Vec<ItemError>) {
    let mut scanned = 0u64;
    let mut rewrites = Vec::new();
    let mut failures = Vec::new();

    for node in tenant
        .nodes
        .iter()
        .filter(|node| !node.deleted && node.type_id == type_id)
    {
        scanned += 1;
        let mut payload = node.payload.clone().unwrap_or(serde_json::Value::Null);
        if payload.is_null() {
            payload = serde_json::json!({});
        }
        let changed = plan.apply(&mut payload);
        let mut instance = serde_json::json!({ "node_key": node.key, "type": type_id });
        if let Some(name) = &node.name {
            instance["name"] = serde_json::json!(name);
        }
        instance["payload"] = payload.clone();
        let violations = validator.validate(&instance);
        if !violations.is_empty() {
            for (pointer, message) in violations {
                failures.push(ItemError {
                    index: usize::try_from(scanned - 1).unwrap_or(usize::MAX),
                    family: ItemFamily::Node,
                    gts_type: Some(type_id.to_owned()),
                    pointer: Some(pointer),
                    message: format!(
                        "node `{}` does not satisfy the candidate after the migration: {message}",
                        node.key
                    ),
                });
            }
            continue;
        }
        if changed {
            rewrites.push(Rewrite {
                family: ItemFamily::Node,
                key: node.key.clone(),
                payload,
            });
        }
    }

    for edge in tenant
        .edges
        .iter()
        .filter(|edge| !edge.deleted && edge.type_id == type_id)
    {
        scanned += 1;
        let mut payload = edge.payload.clone().unwrap_or(serde_json::json!({}));
        let changed = plan.apply(&mut payload);
        let key_of = |id: i64| {
            tenant
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map_or_else(String::new, |node| node.key.clone())
        };
        let mut instance = serde_json::json!({
            "type": type_id,
            "src_node_key": key_of(edge.src),
            "dst_node_key": key_of(edge.dst),
        });
        instance["payload"] = payload.clone();
        let violations = validator.validate(&instance);
        if !violations.is_empty() {
            for (pointer, message) in violations {
                failures.push(ItemError {
                    index: usize::try_from(scanned - 1).unwrap_or(usize::MAX),
                    family: ItemFamily::Edge,
                    gts_type: Some(type_id.to_owned()),
                    pointer: Some(pointer),
                    message: format!(
                        "edge `{}` does not satisfy the candidate after the migration: {message}",
                        edge.key
                    ),
                });
            }
            continue;
        }
        if changed {
            rewrites.push(Rewrite {
                family: ItemFamily::Edge,
                key: edge.key.clone(),
                payload,
            });
        }
    }

    (scanned, rewrites, failures)
}

/// Does every live row of the type validate against the candidate?
fn revalidate_fake(
    tenant: &Tenant,
    type_id: &str,
    validator: &ontology::ChainValidator,
) -> Vec<ItemError> {
    let mut errors = Vec::new();
    for (index, node) in tenant
        .nodes
        .iter()
        .filter(|node| !node.deleted && node.type_id == type_id)
        .enumerate()
    {
        let mut instance = serde_json::json!({ "node_key": node.key, "type": type_id });
        if let Some(name) = &node.name {
            instance["name"] = serde_json::json!(name);
        }
        if let Some(payload) = &node.payload {
            instance["payload"] = payload.clone();
        }
        for (pointer, message) in validator.validate(&instance) {
            errors.push(ItemError {
                index,
                family: ItemFamily::Node,
                gts_type: Some(type_id.to_owned()),
                pointer: Some(pointer),
                message: format!("node `{}`: {message}", node.key),
            });
        }
    }
    for (index, edge) in tenant
        .edges
        .iter()
        .filter(|edge| !edge.deleted && edge.type_id == type_id)
        .enumerate()
    {
        let key_of = |id: i64| {
            tenant
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map_or_else(String::new, |node| node.key.clone())
        };
        let mut instance = serde_json::json!({
            "type": type_id,
            "src_node_key": key_of(edge.src),
            "dst_node_key": key_of(edge.dst),
        });
        if let Some(payload) = &edge.payload {
            instance["payload"] = payload.clone();
        }
        for (pointer, message) in validator.validate(&instance) {
            errors.push(ItemError {
                index,
                family: ItemFamily::Edge,
                gts_type: Some(type_id.to_owned()),
                pointer: Some(pointer),
                message: format!("edge `{}`: {message}", edge.key),
            });
        }
    }
    errors
}

fn validation(index: usize, family: ItemFamily, type_id: &str, message: &str) -> GraphStoreError {
    GraphStoreError::Validation {
        items: vec![ItemError {
            index,
            family,
            gts_type: Some(type_id.to_owned()),
            pointer: None,
            message: message.to_owned(),
        }],
    }
}

fn view_of(
    node: &FakeNode,
    tenant_id: Uuid,
    revision: GraphRevision,
    adjacency: Vec<AdjacencyEntry>,
    truncated: bool,
) -> NodeView {
    NodeView {
        node_key: node.key.clone(),
        type_id: node.type_id.clone(),
        name: node.name.clone(),
        payload: node.payload.clone(),
        has_embedding: node.embedding.is_some(),
        labels: Vec::new(),
        adjacency,
        adjacency_truncated: truncated,
        envelope: node
            .audit
            .envelope(node.key.clone(), tenant_id, Some(node.version), revision),
    }
}

/// Generation fencing on a scope replacement, before anything is written.
/// A delete that found nothing live: a no-op when the row is tombstoned, an
/// absence when the key was never there.
fn settle_no_op(
    store: &FakeGraphStore,
    tenant: &Tenant,
    tombstoned: bool,
) -> Result<DeleteOutcome, GraphStoreError> {
    if !tombstoned {
        return Err(GraphStoreError::NotFound);
    }
    Ok(DeleteOutcome {
        revision: store.revision_of(tenant),
        tombstoned_nodes: 0,
        tombstoned_edges: 0,
    })
}

fn fence(
    tenant: &Tenant,
    producer: &str,
    replace: &graph_storage_sdk::models::ReplaceScope,
    request_hash: &str,
) -> Result<(), GraphStoreError> {
    let key = (replace.attribute.clone(), replace.value.clone());
    let Some(scope) = tenant.scopes.get(&key) else {
        return Ok(());
    };
    if !scope.owner_producer.is_empty() && scope.owner_producer != producer {
        return Err(GraphStoreError::Conflict {
            reason: format!(
                "scope `{}={}` is owned by another producer; a replacement may only be \
                 submitted by its owner",
                replace.attribute, replace.value
            ),
        });
    }
    if replace.generation < scope.generation {
        return Err(GraphStoreError::StaleGeneration {
            recorded: scope.generation,
            offered: replace.generation,
        });
    }
    if replace.generation == scope.generation && scope.request_hash != request_hash {
        return Err(GraphStoreError::Conflict {
            reason: "same source generation with different content".into(),
        });
    }
    Ok(())
}

/// Apply one node spec to the working copy. Returns whether it changed state.
/// The mutable bookkeeping one batch carries from item to item: the id
/// allocator and the running tally. They travel together because every write
/// touches both, and separately they made every `apply_*` signature two
/// parameters longer than it had any reason to be.
struct BatchState<'a> {
    next_id: &'a mut i64,
    tally: &'a mut IngestTally,
    /// The subject stamped on every element this batch writes.
    subject: &'a Subject,
}

/// The vector columns of one fake row, spelled from the shared decision.
struct VectorWrite {
    embedding: Option<Vec<f32>>,
    epoch: Option<i64>,
    input_hash: Option<String>,
}

fn plan_vector(current: Option<&FakeNode>, planned: PlannedVector<'_>) -> VectorWrite {
    let stored = current.map(|row| StoredVector {
        has_vector: row.embedding.is_some(),
        input_hash: row.embedding_input_hash.as_deref(),
    });
    match decide_vector(stored, planned) {
        VectorOutcome::Store {
            vector,
            epoch,
            input_hash,
        } => VectorWrite {
            embedding: Some(vector),
            epoch,
            input_hash: Some(input_hash),
        },
        VectorOutcome::Absent { input_hash } => VectorWrite {
            embedding: None,
            epoch: None,
            input_hash: Some(input_hash),
        },
        VectorOutcome::Preserve => VectorWrite {
            embedding: current.and_then(|row| row.embedding.clone()),
            epoch: current.and_then(|row| row.embedding_epoch),
            input_hash: current.and_then(|row| row.embedding_input_hash.clone()),
        },
        VectorOutcome::Stale => VectorWrite {
            embedding: current.and_then(|row| row.embedding.clone()),
            epoch: None,
            input_hash: current.and_then(|row| row.embedding_input_hash.clone()),
        },
    }
}

fn apply_node(
    tenant: &Tenant,
    nodes: &mut Vec<FakeNode>,
    edges: &[FakeEdge],
    state: &mut BatchState<'_>,
    index: usize,
    spec: &graph_storage_sdk::models::NodeSpec,
    vector: VectorWrite,
) -> Result<bool, GraphStoreError> {
    let record = tenant.types.get(&spec.type_id).ok_or_else(|| {
        validation(
            index,
            ItemFamily::Node,
            &spec.type_id,
            "type is not registered",
        )
    })?;
    if record.is_abstract {
        return Err(validation(
            index,
            ItemFamily::Node,
            &spec.type_id,
            "abstract types cannot be instantiated",
        ));
    }

    let Some(existing) = nodes.iter_mut().find(|n| n.key == spec.node_key) else {
        // `Some(0)` is "there must be none" and holds; any other expectation
        // names a row that is not there (see the built-in store).
        if let Some(expected) = spec.expected_version
            && expected != 0
        {
            return Err(GraphStoreError::Conflict {
                reason: format!(
                    "expected version {expected}, but no node is stored under key `{}`",
                    spec.node_key
                ),
            });
        }
        *state.next_id += 1;
        nodes.push(FakeNode {
            id: *state.next_id,
            key: spec.node_key.clone(),
            type_id: spec.type_id.clone(),
            name: spec.name.clone(),
            search_text: crate::infra::store::ingest::compose_search_text(
                spec.name.as_deref(),
                spec.payload.as_ref(),
                &record.effective_traits.full_text_search,
            ),
            payload: spec.payload.clone(),
            embedding: vector.embedding,
            embedding_epoch: vector.epoch,
            embedding_input_hash: vector.input_hash,
            version: 1,
            deleted: false,
            audit: FakeAudit::created(state.subject),
        });
        return Ok(state.tally.node(&ItemOutcome::Inserted));
    };

    if existing.deleted {
        return Err(GraphStoreError::NodeKeyTombstoned {
            node_key: spec.node_key.clone(),
            reason: format!(
                "node key `{}` is tombstoned and cannot be re-ingested",
                spec.node_key
            ),
        });
    }
    if let Some(expected) = spec.expected_version
        && expected != existing.version
    {
        return Err(GraphStoreError::Conflict {
            reason: format!(
                "expected version {expected}, stored version is {}",
                existing.version
            ),
        });
    }

    let same_type = existing.type_id == spec.type_id;
    if !same_type {
        let was_phantom = tenant
            .types
            .get(&existing.type_id)
            .and_then(|t| t.effective_traits.family.clone())
            .as_deref()
            == Some("phantom");
        if !was_phantom {
            // A conflict, not a validation failure: the payload may be
            // perfectly valid under the new type, and the only permitted
            // transition is phantom materialization.
            return Err(GraphStoreError::Conflict {
                reason: format!(
                    "node `{}` is already registered under type `{}`; a same-key ingest may \
                     not change it",
                    spec.node_key, existing.type_id
                ),
            });
        }
    }

    let vector_unchanged = (
        &existing.embedding,
        existing.embedding_epoch,
        &existing.embedding_input_hash,
    ) == (&vector.embedding, vector.epoch, &vector.input_hash);
    let unchanged = same_type
        && existing.name == spec.name
        && existing.payload == spec.payload
        && vector_unchanged;
    if unchanged {
        return Ok(state.tally.node(&ItemOutcome::Unchanged));
    }

    if !same_type {
        // Rule 3 of the Phantom Materialization Contract: the endpoint check
        // that could not run while this node had no concrete type runs now,
        // against every edge the phantom accumulated meanwhile.
        revalidate_incident_edges(tenant, edges, existing.id, &spec.type_id, index)?;
    }

    existing.type_id.clone_from(&spec.type_id);
    existing.name.clone_from(&spec.name);
    existing.search_text = crate::infra::store::ingest::compose_search_text(
        spec.name.as_deref(),
        spec.payload.as_ref(),
        &record.effective_traits.full_text_search,
    );
    existing.payload.clone_from(&spec.payload);
    existing.embedding = vector.embedding;
    existing.embedding_epoch = vector.epoch;
    existing.embedding_input_hash = vector.input_hash;
    existing.version += 1;
    existing.audit.updated(state.subject);
    Ok(state.tally.node(&if same_type {
        ItemOutcome::Updated
    } else {
        ItemOutcome::Materialized
    }))
}

/// Every edge already incident to a node becoming concrete must still be
/// admissible under the concrete type.
fn revalidate_incident_edges(
    tenant: &Tenant,
    edges: &[FakeEdge],
    node_id: i64,
    concrete_type: &str,
    index: usize,
) -> Result<(), GraphStoreError> {
    for edge in edges.iter().filter(|e| !e.deleted) {
        let Some(record) = tenant.types.get(&edge.type_id) else {
            continue;
        };
        for (is_end, patterns, which) in [
            (
                edge.src == node_id,
                &record.effective_traits.src_types,
                "source",
            ),
            (
                edge.dst == node_id,
                &record.effective_traits.dst_types,
                "destination",
            ),
        ] {
            if !is_end || patterns.is_empty() {
                continue;
            }
            if !ontology::matches_any_pattern(concrete_type, patterns).unwrap_or(false) {
                return Err(GraphStoreError::Validation {
                    items: vec![ItemError {
                        index,
                        family: ItemFamily::Node,
                        gts_type: Some(concrete_type.to_owned()),
                        pointer: Some("/type".to_owned()),
                        message: format!(
                            "materializing this node as `{concrete_type}` would leave edge \
                             `{}` invalid: `{}` does not admit it as a {which} (accepts {})",
                            edge.key,
                            edge.type_id,
                            patterns.join(", ")
                        ),
                    }],
                });
            }
        }
    }
    Ok(())
}

/// Resolve one endpoint in the working copy, creating a phantom when allowed.
fn apply_endpoint(
    tenant: &Tenant,
    nodes: &mut Vec<FakeNode>,
    state: &mut BatchState<'_>,
    index: usize,
    type_id: &str,
    key: &str,
    create_phantoms: bool,
) -> Result<i64, GraphStoreError> {
    if let Some(existing) = nodes.iter().find(|n| n.key == key && !n.deleted) {
        return Ok(existing.id);
    }
    // A tombstoned key keeps its row until purge; an edge may neither link to
    // it nor push a second node under the same key beside it.
    if nodes.iter().any(|n| n.key == key && n.deleted) {
        return Err(GraphStoreError::NodeKeyTombstoned {
            node_key: key.to_owned(),
            reason: format!(
                "edge[{index}] names endpoint `{key}`, which is tombstoned; the key cannot be \
                 linked to or re-ingested before purge"
            ),
        });
    }
    if !create_phantoms {
        return Err(validation(
            index,
            ItemFamily::Edge,
            type_id,
            "an endpoint does not exist and phantom creation is disabled",
        ));
    }
    let phantom_type = tenant
        .types
        .values()
        .find(|t| t.effective_traits.family.as_deref() == Some("phantom"))
        .ok_or_else(|| {
            validation(
                index,
                ItemFamily::Edge,
                type_id,
                "an endpoint does not exist and no phantom type is registered",
            )
        })?;
    *state.next_id += 1;
    nodes.push(FakeNode {
        id: *state.next_id,
        key: key.to_owned(),
        type_id: phantom_type.type_id.clone(),
        name: None,
        search_text: String::new(),
        payload: None,
        embedding: None,
        embedding_epoch: None,
        embedding_input_hash: None,
        version: 1,
        deleted: false,
        // A phantom is brought into being by the edge that named it, so the
        // subject writing that edge is the one recorded here.
        audit: FakeAudit::created(state.subject),
    });
    state.tally.phantom_created();
    Ok(*state.next_id)
}

/// What the batch as a whole says, which one edge spec does not carry.
struct EdgeDeclaration {
    create_phantoms: bool,
    /// The scope this batch declares, when it is a replacement. An edge
    /// written under one belongs to that scope's snapshot and leaves with it.
    scope: Option<(String, String)>,
}

/// Apply one edge spec to the working copy. Returns whether it changed state.
fn apply_edge(
    tenant: &Tenant,
    nodes: &mut Vec<FakeNode>,
    edges: &mut Vec<FakeEdge>,
    state: &mut BatchState<'_>,
    index: usize,
    spec: &graph_storage_sdk::models::EdgeSpec,
    declaration: &EdgeDeclaration,
) -> Result<bool, GraphStoreError> {
    let EdgeDeclaration {
        create_phantoms,
        scope,
    } = declaration;
    let create_phantoms = *create_phantoms;
    let scope = scope.clone();
    let record = tenant.types.get(&spec.type_id).cloned().ok_or_else(|| {
        validation(
            index,
            ItemFamily::Edge,
            &spec.type_id,
            "type is not registered",
        )
    })?;

    let before = state.tally.counts.phantoms_created;
    let src = apply_endpoint(
        tenant,
        nodes,
        state,
        index,
        &spec.type_id,
        &spec.src_node_key,
        create_phantoms,
    )?;
    let dst = apply_endpoint(
        tenant,
        nodes,
        state,
        index,
        &spec.type_id,
        &spec.dst_node_key,
        create_phantoms,
    )?;
    let mut changed = state.tally.counts.phantoms_created > before;

    // Endpoint constraints. A phantom endpoint is skipped: its concrete type
    // is not known yet, and the materialization path revalidates then.
    for (id, patterns, key, pointer) in [
        (
            src,
            &record.effective_traits.src_types,
            &spec.src_node_key,
            "/src_node_key",
        ),
        (
            dst,
            &record.effective_traits.dst_types,
            &spec.dst_node_key,
            "/dst_node_key",
        ),
    ] {
        let Some(endpoint) = nodes.iter().find(|n| n.id == id) else {
            continue;
        };
        let is_phantom = tenant
            .types
            .get(&endpoint.type_id)
            .and_then(|t| t.effective_traits.family.as_deref())
            == Some("phantom");
        if is_phantom || patterns.is_empty() {
            continue;
        }
        let admitted = ontology::matches_any_pattern(&endpoint.type_id, patterns).unwrap_or(false);
        if !admitted {
            return Err(GraphStoreError::Validation {
                items: vec![ItemError {
                    index,
                    family: ItemFamily::Edge,
                    gts_type: Some(spec.type_id.clone()),
                    pointer: Some(pointer.to_owned()),
                    message: format!(
                        "endpoint `{key}` is a `{}`, which `{}` does not admit; this edge \
                         type accepts {}",
                        endpoint.type_id,
                        spec.type_id,
                        patterns.join(", ")
                    ),
                }],
            });
        }
    }

    let edge_key = identity::derive_edge_key(record.type_uuid, spec);
    if let Some(owner) = edges
        .iter()
        .find(|e| e.key == edge_key)
        .and_then(|e| e.scope.as_ref())
        && let Some(declaring) = scope.as_ref()
        && owner != declaring
    {
        return Err(GraphStoreError::Conflict {
            reason: format!(
                "edge `{edge_key}` was declared by scope `{}={}` and may not be \
                 re-declared under `{}={}`; a move between scopes is a \
                 deletion and a re-declaration, not a write",
                owner.0, owner.1, declaring.0, declaring.1
            ),
        });
    }
    fake_edge_version_holds(spec, edges.iter().find(|e| e.key == edge_key), &edge_key)?;
    let outcome = match edges.iter_mut().find(|e| e.key == edge_key) {
        Some(existing) if existing.payload == spec.payload && !existing.deleted => {
            // A convergent replay still claims an edge nobody owns: ownership
            // is bookkeeping about who declared the edge, not content, so the
            // batch stays unchanged and the revision stays put -- the same
            // answer the built-in store gives. Without this, two scopes
            // re-declaring one unowned edge were both told they claimed it,
            // and neither replacement ever removed it.
            if existing.scope.is_none() && scope.is_some() {
                existing.scope.clone_from(&scope);
            }
            ItemOutcome::Unchanged
        }
        Some(existing) => {
            existing.payload.clone_from(&spec.payload);
            existing.deleted = false;
            existing.version += 1;
            // A scoped batch re-asserts ownership; an unscoped one leaves
            // whatever claim is already recorded, because writing an edge is
            // not the same as declaring a snapshot that contains it. What it
            // may not do is take an edge from another scope -- see the
            // built-in store for why that is a conflict rather than a write.
            if scope.is_some() {
                existing.scope.clone_from(&scope);
            }
            existing.audit.updated(state.subject);
            ItemOutcome::Updated
        }
        None => {
            *state.next_id += 1;
            edges.push(FakeEdge {
                id: *state.next_id,
                key: edge_key,
                type_id: spec.type_id.clone(),
                src,
                dst,
                discriminator: spec.discriminator.clone(),
                payload: spec.payload.clone(),
                version: 1,
                deleted: false,
                scope,
                audit: FakeAudit::created(state.subject),
            });
            ItemOutcome::Inserted
        }
    };
    changed |= state.tally.edge(&outcome);
    Ok(changed)
}

/// An edge's `expected_version` against the stored edge, as the built-in
/// store decides it: `Some(0)` needs no live edge, `Some(n)` a live edge at
/// version `n`.
fn fake_edge_version_holds(
    spec: &graph_storage_sdk::models::EdgeSpec,
    stored: Option<&FakeEdge>,
    edge_key: &str,
) -> Result<(), GraphStoreError> {
    let Some(expected) = spec.expected_version else {
        return Ok(());
    };
    let live = stored.filter(|edge| !edge.deleted);
    let holds = match (expected, live) {
        (0, live) => live.is_none(),
        (_, Some(edge)) => edge.version == expected,
        (_, None) => false,
    };
    if holds {
        return Ok(());
    }
    Err(GraphStoreError::VersionMismatch {
        reason: format!(
            "expected version {expected} of edge `{edge_key}`, stored version is {}",
            live.map_or_else(|| "none".to_owned(), |edge| edge.version.to_string())
        ),
    })
}

/// The working copies a scope replacement rewrites, and the types that decide
/// what it may touch.
struct ScopeReplacement<'a> {
    nodes: &'a mut Vec<FakeNode>,
    edges: &'a mut Vec<FakeEdge>,
    managed_node_types: &'a BTreeSet<String>,
    static_edge_types: &'a BTreeSet<String>,
    /// Needed to derive the deterministic key of each declared edge, which is
    /// what tells a re-declared edge from one the producer dropped.
    types: &'a BTreeMap<String, TypeRecord>,
}

/// Remove the scope's static content that the batch no longer names.
///
/// Static edges first, then only those nodes nothing references any more — a
/// node a *live* analysis edge still points at stays, because the conclusion
/// drawn about it survives the re-import of the thing it was drawn about.
/// Returns whether anything was removed.
fn replace_scope(
    working: ScopeReplacement<'_>,
    req: &IngestRequest,
    replace: &graph_storage_sdk::models::ReplaceScope,
    tally: &mut IngestTally,
) -> bool {
    let ScopeReplacement {
        nodes,
        edges,
        managed_node_types,
        static_edge_types,
        types,
    } = working;
    let written: BTreeSet<&str> = req
        .nodes
        .iter()
        .map(|spec| spec.node_key.as_str())
        .collect();
    // The edges this batch declared, by their deterministic key. An edge the
    // scope owns and this batch did not name is one the producer removed --
    // which is the whole point of a declarative snapshot, and the case the
    // node-only reckoning below could never see: with both endpoints
    // re-supplied nothing was stale, so nothing was removed and the edge
    // stayed visible forever.
    let declared: BTreeSet<String> = req
        .edges
        .iter()
        .filter_map(|spec| {
            let record = types.get(&spec.type_id)?;
            Some(identity::derive_edge_key(record.type_uuid, spec))
        })
        .collect();
    let owner = (replace.attribute.clone(), replace.value.clone());
    let dropped: Vec<i64> = nodes
        .iter()
        // Tombstoned members included: a tombstone keeps its payload and
        // vector, and a replacement is the scope's erasure (gears-rust #5194).
        .filter(|node| {
            managed_node_types.contains(&node.type_id)
                && !written.contains(node.key.as_str())
                && node
                    .payload
                    .as_ref()
                    .and_then(|payload| payload.get(&replace.attribute))
                    .and_then(serde_json::Value::as_str)
                    == Some(replace.value.as_str())
        })
        .map(|node| node.id)
        .collect();

    let before = edges.len();
    edges.retain(|edge| {
        if !static_edge_types.contains(&edge.type_id) {
            // An analysis edge is a conclusion about the content, not a copy
            // of it, and survives the re-import of what it was drawn about.
            return true;
        }
        // Owned by this scope and not re-declared: the producer dropped it.
        let abandoned = edge.scope.as_ref() == Some(&owner) && !declared.contains(&edge.key);
        // Or incident to a node that is itself departing, whoever owns it --
        // the endpoint is going, so the edge cannot stay.
        let orphaned = dropped.contains(&edge.src) || dropped.contains(&edge.dst);
        !(abandoned || orphaned)
    });
    tally.counts.scope_removed_edges = (before - edges.len()) as u64;

    if dropped.is_empty() {
        return tally.counts.scope_removed_edges > 0;
    }

    // A tombstoned edge is a deleted conclusion and must not keep a departing
    // node alive on its behalf; left in place it would make the scope stop
    // converging, permanently. Purged with the node, as the built-in store
    // purges it, and counted with the other removed edges: a row left.
    let before = edges.len();
    edges.retain(|edge| {
        !(edge.deleted && (dropped.contains(&edge.src) || dropped.contains(&edge.dst)))
    });
    tally.counts.scope_removed_edges += (before - edges.len()) as u64;

    let referenced: BTreeSet<i64> = edges.iter().flat_map(|edge| [edge.src, edge.dst]).collect();
    let before = nodes.len();
    nodes.retain(|node| !dropped.contains(&node.id) || referenced.contains(&node.id));
    tally.counts.scope_removed_nodes = (before - nodes.len()) as u64;
    tally.counts.scope_removed_nodes > 0 || tally.counts.scope_removed_edges > 0
}

/// One page of the type catalogue, as the built-in store builds it.
///
/// Keyset over the identifier — the map is ordered, so "after this
/// identifier" is a range — and the page is *filled* rather than cut: the GTS
/// pattern is matched here rather than in a query, so a slice can lose every
/// row to it, and a page that came back empty with a continuation token is a
/// page every client stops at.
fn catalogue_page(tenant: &Tenant, query: &TypeQuery) -> (Vec<TypeRecord>, Option<String>) {
    let limit = query.top.map_or(usize::MAX, |top| top as usize);
    let mut items: Vec<TypeRecord> = Vec::new();
    let mut next_cursor = None;
    let mut walked = tenant
        .types
        .values()
        .filter(|record| {
            query
                .cursor
                .as_ref()
                .is_none_or(|cursor| &record.type_id > cursor)
        })
        .filter(|record| query.kind.is_none_or(|kind| kind == record.kind))
        .peekable();
    while let Some(record) = walked.next() {
        let admitted = query.pattern.as_ref().is_none_or(|pattern| {
            ontology::matches_any_pattern(&record.type_id, std::slice::from_ref(pattern))
                .unwrap_or(false)
        });
        if admitted {
            items.push(record.clone());
            if items.len() >= limit {
                // A cursor only when something follows it.
                next_cursor = walked.peek().map(|_| record.type_id.clone());
                break;
            }
        }
    }
    (items, next_cursor)
}

/// A single-page envelope: the fake never paginates, so neither cursor is set.
fn empty_page_info() -> toolkit_odata::page::PageInfo {
    toolkit_odata::page::PageInfo {
        next_cursor: None,
        prev_cursor: None,
        limit: 0,
    }
}

/// Cosine distance, the same measure pgvector's `<=>` operator serves.
fn cosine_distance(one: &[f32], other: &[f32]) -> f64 {
    let dot: f64 = one
        .iter()
        .zip(other)
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum();
    let norm = |v: &[f32]| -> f64 {
        v.iter()
            .map(|x| f64::from(*x) * f64::from(*x))
            .sum::<f64>()
            .sqrt()
    };
    let (left, right) = (norm(one), norm(other));
    if left == 0.0 || right == 0.0 {
        return 1.0;
    }
    1.0 - dot / (left * right)
}

/// Reciprocal Rank Fusion over the two arms, with the same constant the
/// built-in store uses. Hits report which arms matched and at what rank, so a
/// caller can tell a lexical hit from a semantic one.
fn fuse_arms(
    lexical: &[&FakeNode],
    vector: &[&FakeNode],
    limit: usize,
) -> Vec<graph_storage_sdk::models::SearchHit> {
    use graph_storage_sdk::models::{ArmHit, SearchArm, SearchHit};
    const K: f64 = 60.0;

    let mut order: Vec<i64> = Vec::new();
    let mut fused: BTreeMap<i64, (f64, Vec<ArmHit>, &FakeNode)> = BTreeMap::new();
    for (arm, rows) in [(SearchArm::Lexical, lexical), (SearchArm::Vector, vector)] {
        for (position, node) in rows.iter().enumerate() {
            let rank = u32::try_from(position)
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            let contribution = 1.0 / (K + f64::from(rank));
            let entry = fused
                .entry(node.id)
                .or_insert_with(|| (0.0, Vec::new(), node));
            if entry.1.is_empty() {
                order.push(node.id);
            }
            entry.0 += contribution;
            entry.1.push(ArmHit {
                arm,
                rank,
                score: contribution,
            });
        }
    }

    let mut hits: Vec<SearchHit> = order
        .into_iter()
        .filter_map(|id| fused.get(&id))
        .map(|(score, arms, node)| SearchHit {
            node_key: node.key.clone(),
            type_id: node.type_id.clone(),
            name: node.name.clone(),
            score: *score,
            arms: arms.clone(),
            snippet: None,
        })
        .collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    hits
}

/// In-memory evaluation of a projection plan over fake nodes.
mod eval {
    use std::cmp::Ordering;

    use toolkit_odata::SortDir;

    use super::FakeNode;
    use crate::domain::ontology::ScalarKind;
    use crate::domain::projection::{CmpOp, FieldRef, Plan, Predicate, Scalar, TextOp};

    /// One field's value on one row, in the field's kind.
    #[derive(Clone, Debug, PartialEq)]
    enum Cell {
        Null,
        Text(String),
        Num(f64),
        Bool(bool),
    }

    fn cell(field: &FieldRef, node: &FakeNode) -> Cell {
        match field {
            FieldRef::NodeKey => Cell::Text(node.key.clone()),
            FieldRef::Name => Cell::Text(node.name.clone().unwrap_or_default()),
            FieldRef::CreatedAt => rfc3339(node.audit.created_at),
            FieldRef::UpdatedAt => rfc3339(node.audit.updated_at),
            FieldRef::Payload { pointer, kind } => {
                let inner = pointer.strip_prefix("/payload").unwrap_or(pointer);
                let Some(value) = node.payload.as_ref().and_then(|p| p.pointer(inner)) else {
                    return Cell::Null;
                };
                match (kind, value) {
                    (ScalarKind::String | ScalarKind::DateTime, serde_json::Value::String(s)) => {
                        Cell::Text(s.clone())
                    }
                    (ScalarKind::Number | ScalarKind::Integer, serde_json::Value::Number(n)) => {
                        n.as_f64().map_or(Cell::Null, Cell::Num)
                    }
                    (ScalarKind::Boolean, serde_json::Value::Bool(b)) => Cell::Bool(*b),
                    _ => Cell::Null,
                }
            }
        }
    }

    fn rfc3339(at: time::OffsetDateTime) -> Cell {
        at.format(&time::format_description::well_known::Rfc3339)
            .map_or(Cell::Null, Cell::Text)
    }

    fn literal(value: &Scalar) -> Cell {
        match value {
            Scalar::Str(s) | Scalar::DateTime(s) => Cell::Text(s.clone()),
            Scalar::Num(n) => n.parse::<f64>().map_or(Cell::Null, Cell::Num),
            Scalar::Bool(b) => Cell::Bool(*b),
        }
    }

    /// SQL three-valued comparison collapsed to "holds": a NULL never holds.
    fn compare(a: &Cell, b: &Cell) -> Option<Ordering> {
        match (a, b) {
            (Cell::Text(x), Cell::Text(y)) => Some(x.cmp(y)),
            (Cell::Num(x), Cell::Num(y)) => x.partial_cmp(y),
            (Cell::Bool(x), Cell::Bool(y)) => Some(x.cmp(y)),
            _ => None,
        }
    }

    pub(super) fn holds(predicate: &Predicate, node: &FakeNode) -> bool {
        match predicate {
            Predicate::Compare { field, op, value } => {
                let Some(ordering) = compare(&cell(field, node), &literal(value)) else {
                    return false;
                };
                match op {
                    CmpOp::Eq => ordering == Ordering::Equal,
                    CmpOp::Ne => ordering != Ordering::Equal,
                    CmpOp::Gt => ordering == Ordering::Greater,
                    CmpOp::Ge => ordering != Ordering::Less,
                    CmpOp::Lt => ordering == Ordering::Less,
                    CmpOp::Le => ordering != Ordering::Greater,
                }
            }
            Predicate::In { field, values } => {
                let actual = cell(field, node);
                values
                    .iter()
                    .any(|v| compare(&actual, &literal(v)) == Some(Ordering::Equal))
            }
            Predicate::Text { field, op, needle } => match cell(field, node) {
                Cell::Text(text) => match op {
                    TextOp::Contains => text.contains(needle.as_str()),
                    TextOp::StartsWith => text.starts_with(needle.as_str()),
                    TextOp::EndsWith => text.ends_with(needle.as_str()),
                },
                _ => false,
            },
            Predicate::And(children) => children.iter().all(|c| holds(c, node)),
            Predicate::Or(children) => children.iter().any(|c| holds(c, node)),
            Predicate::Not(inner) => !holds(inner, node),
        }
    }

    /// The plan's order, nulls last in either direction -- the same rule the
    /// built-in store renders.
    pub(super) fn order(plan: &Plan, a: &FakeNode, b: &FakeNode) -> Ordering {
        for term in &plan.order {
            let (x, y) = (cell(&term.field, a), cell(&term.field, b));
            let ordering = match (&x, &y) {
                (Cell::Null, Cell::Null) => Ordering::Equal,
                (Cell::Null, _) => Ordering::Greater,
                (_, Cell::Null) => Ordering::Less,
                _ => {
                    let natural = compare(&x, &y).unwrap_or(Ordering::Equal);
                    match term.dir {
                        SortDir::Asc => natural,
                        SortDir::Desc => natural.reverse(),
                    }
                }
            };
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    }
}

/// The refusal both stores give a live node under `only_tombstoned`.
fn live_under_only_tombstoned(key: &str) -> GraphStoreError {
    GraphStoreError::Conflict {
        reason: format!(
            "node `{key}` is live and the purge asked for a tombstoned one only; soft-delete \
             it first, or purge without only_tombstoned"
        ),
    }
}

#[cfg(test)]
#[path = "fake_store_tests.rs"]
mod tests;
