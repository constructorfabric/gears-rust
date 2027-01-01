//! The three plugin contracts of the graph-storage gateway.
//!
//! The gear is a stateless gateway over a pluggable store: every byte it
//! serves comes from a [`GraphStoreV1`] implementation behind the port, and
//! the built-in `PostgreSQL` store is registered exactly as an external plugin
//! would be. `GraphEngineV1` serves traversal expansion;
//! `EmbeddingProviderV1` turns text into vectors.
//!
//! An implementation that cannot provide an obligation declares the
//! corresponding capability absent and returns `Unsupported` from the
//! affected method. It never implements a weaker version — a silently
//! weakened guarantee is worse than an absent capability, because the gear
//! can route around the second and not the first.

use async_trait::async_trait;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use toolkit_security::AccessScope;

use crate::models::{
    ComponentReadiness, DeleteOutcome, DeleteRequest, DeletionGeneration, Direction, EdgeKey,
    EdgeRef, EdgeView, EmbeddingSpaceId, EngineCapabilities, GraphRevision, GtsTypeId, HopBudget,
    IngestOutcome, IngestRequest, ItemError, LabelAssignment, LabelFilter, LabelId, LabelRecord,
    LabelSpec, NodeCount, NodeId, NodeKey, NodeRow, NodeView, Page, ProjectionRequest,
    PurgeOptions, PurgeOutcome, ReadSnapshot, RegisteredType, RemainingBudget, RevisionOutcome,
    SearchRequest, SearchResponse, SourceNamespaceOwner, StoreCapabilities, Subject, TenantId,
    TenantOffboarding, TopologyPage, TopologyRequest, TruncationReason, TypeIdSet, TypeQuery,
    TypeRecord, TypeRegistration, TypeRegistrationOptions,
};

/// Per-call context. The compiled scope is mandatory, not optional:
/// authorization has to reach inside the statements (a search arm applies it
/// before ranking and LIMIT), so it cannot be a filter the gear applies to
/// whatever the plugin returns.
///
/// `scope` living here rather than in a per-method argument is what makes the
/// request-level decline possible: an implementation inspects the compiled
/// scope it is about to serve and may answer `ScopeUnservable` instead of a
/// result, which the gateway resolves by falling back. It is a routing
/// signal, not a failure, and it never reaches the caller.
pub struct StoreCtx<'a> {
    pub tenant: TenantId,
    pub scope: &'a AccessScope,
    /// The acting subject, stamped onto the audit envelope of every element a
    /// write in this call creates, updates or tombstones (`fr-audit-envelope`).
    pub subject: Subject,
    /// Present when the call participates in a compound read that must
    /// observe one graph state (Read Consistency Contract).
    pub snapshot: Option<&'a ReadSnapshot>,
    /// What is left of the operation's absolute deadline.
    pub budget: RemainingBudget,
    pub cancel: CancellationToken,
}

/// Store-side failure vocabulary. The gear normalizes these into canonical
/// errors before they cross the public boundary; no vendor text survives.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GraphStoreError {
    /// Request-level decline: this implementation cannot serve the compiled
    /// scope. Routed by the gateway, never surfaced to the caller directly.
    #[error("scope unservable: {reason}")]
    ScopeUnservable { reason: String },
    /// The capability is declared absent for this store.
    #[error("unsupported: {what}")]
    Unsupported { what: &'static str },
    /// Per-item validation failures; the batch committed nothing.
    #[error("{} item(s) failed validation", items.len())]
    Validation { items: Vec<ItemError> },
    /// Same-key different-type ingest, expected-version mismatch, or an
    /// equal-generation replacement with different content.
    #[error("conflict: {reason}")]
    Conflict { reason: String },
    /// An edge's `expected_version` that does not match the stored edge:
    /// re-read it and retry with the version it has now. Distinct from
    /// `Conflict` so a caller can tell "somebody wrote this since you read
    /// it" from a refusal no re-read will change. A node's mismatch stays
    /// `Conflict` (`CAS_CONFLICT`), which existing clients already match on.
    #[error("version mismatch: {reason}")]
    VersionMismatch { reason: String },
    /// A node key that a soft delete still holds: it can be neither written
    /// nor linked to until the node is purged. Distinct from `Conflict` so a
    /// producer can skip or purge the key without reading prose.
    #[error("node key tombstoned: {reason}")]
    NodeKeyTombstoned { node_key: String, reason: String },
    /// Serialization failure under concurrent ingest; retry unchanged.
    #[error("serialization failure")]
    Serialization,
    /// Older source generation for a scope; drop the stale run.
    #[error("stale generation: recorded {recorded}, offered {offered}")]
    StaleGeneration { recorded: i64, offered: i64 },
    /// Idempotency key reused with a different request.
    #[error("idempotency key reused with a different request")]
    IdempotencyMismatch,
    /// Receipt expired (or from a previous source epoch); reconcile first.
    #[error("idempotency receipt expired")]
    IdempotencyExpired,
    /// Unauthorized or unknown resource — indistinguishable by contract.
    #[error("not found")]
    NotFound,
    /// A documented hard bound was exceeded.
    #[error("limit exceeded: {what}")]
    LimitExceeded { what: String },
    /// A write under a source namespace bound to another producer principal.
    ///
    /// Deliberately **not** `NotFound`: everywhere else a denial is
    /// indistinguishable from absence (anti-enumeration), but here the caller
    /// named a namespace whose owner is a fact about the tenant, not about
    /// them, and telling them it does not exist would send them to create it.
    /// DESIGN § Error Model maps this to `permission_denied` /
    /// `SOURCE_NAMESPACE_FORBIDDEN`, "never retry; request ownership
    /// transfer".
    #[error("source namespace `{namespace}` is owned by another producer")]
    SourceNamespaceForbidden { namespace: String },
    /// The query itself is malformed — an unknown filter field, an
    /// unparseable cursor, an ordering the store cannot serve. Distinct from
    /// `LimitExceeded`: nothing here is about a bound, and telling a caller
    /// "reduce the value" when they named a field that does not exist sends
    /// them the wrong way.
    #[error("invalid query: {what}")]
    InvalidQuery { what: String },
    /// Durable corruption detected; operator action.
    #[error("store corrupt: {reason}")]
    Corrupt { reason: String },
    #[error("store unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("deadline exceeded")]
    Deadline,
    #[error("cancelled")]
    Cancelled,
    /// The tenant is being offboarded: nothing may be written for it any
    /// more. Never retry.
    #[error("tenant {tenant} is fenced for offboarding")]
    TenantFenced { tenant: TenantId },
    /// Unexpected failure; details stay in access-controlled logs.
    #[error("internal store error: {0}")]
    Internal(String),
}

impl GraphStoreError {
    /// A stable name for the kind of failure, with none of its detail: what
    /// may be recorded where the detail may not, such as the offboarding
    /// record a caller reads.
    #[must_use]
    pub fn class(&self) -> &'static str {
        match self {
            Self::ScopeUnservable { .. } => "scope_unservable",
            Self::Unsupported { .. } => "unsupported",
            Self::Validation { .. } => "validation",
            Self::Conflict { .. } => "conflict",
            Self::VersionMismatch { .. } => "version_mismatch",
            Self::NodeKeyTombstoned { .. } => "node_key_tombstoned",
            Self::Serialization => "serialization",
            Self::StaleGeneration { .. } => "stale_generation",
            Self::IdempotencyMismatch => "idempotency_mismatch",
            Self::IdempotencyExpired => "idempotency_expired",
            Self::NotFound => "not_found",
            Self::LimitExceeded { .. } => "limit_exceeded",
            Self::SourceNamespaceForbidden { .. } => "source_namespace_forbidden",
            Self::InvalidQuery { .. } => "invalid_query",
            Self::Corrupt { .. } => "corrupt",
            Self::Unavailable { .. } => "unavailable",
            Self::Deadline => "deadline",
            Self::Cancelled => "cancelled",
            Self::TenantFenced { .. } => "tenant_fenced",
            Self::Internal(_) => "internal",
        }
    }
}

/// The store plugin contract (`cpt-cf-graph-storage-contract-graph-store-plugin`).
///
/// Five obligations are carried by specific methods and asserted by the
/// conformance suite against both the built-in store and the in-memory fake:
/// batch atomicity (`ingest`), single-writer serialization per scope identity
/// (`ingest` + `replace_scope`), monotonic generation fencing
/// (`replace_scope.generation`), no node removed while a live edge references
/// it (`soft_delete`), and one snapshot across every arm of one read
/// (`begin_read`).
#[async_trait]
pub trait GraphStoreV1: Send + Sync + 'static {
    /// What this store provides. Anything absent here is answered
    /// `Unsupported` by the methods below, never approximated.
    fn capabilities(&self) -> StoreCapabilities;

    // --- ontology ---------------------------------------------------------
    /// Register a batch atomically.
    ///
    /// `options.on_existing` decides what a changed schema under a registered
    /// identifier means: `Reject` (the default) conflicts, `Update` admits the
    /// change when it is admissible. A byte-identical re-registration
    /// converges under either. `options.dry_run` computes every verdict and
    /// writes nothing, so a caller can ask what an edit costs before making
    /// it; a dry run therefore reports a refusal in the result rather than as
    /// an error.
    async fn register_types_with(
        &self,
        ctx: &StoreCtx<'_>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, GraphStoreError>;

    /// Register a batch under the default options, keeping only the records.
    ///
    /// Provided, not implemented: one code path decides admission, so the
    /// convenience form cannot drift from the form that carries the options.
    async fn register_types(
        &self,
        ctx: &StoreCtx<'_>,
        batch: Vec<TypeRegistration>,
    ) -> Result<Vec<TypeRecord>, GraphStoreError> {
        let registered = self
            .register_types_with(ctx, batch, TypeRegistrationOptions::default())
            .await?;
        Ok(registered.into_iter().map(|item| item.record).collect())
    }
    async fn get_type(
        &self,
        ctx: &StoreCtx<'_>,
        id: &GtsTypeId,
    ) -> Result<TypeRecord, GraphStoreError>;
    async fn list_types(
        &self,
        ctx: &StoreCtx<'_>,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, GraphStoreError>;
    /// Probe what this store can answer for, without a tenant or a scope.
    ///
    /// Readiness is reached before authentication — the matrix leaves the
    /// health endpoints available when the authorization resolver is down —
    /// so this is the one store call that takes no `StoreCtx`. It reports the
    /// rows only the store can answer: the database and its migrations, and
    /// the traversal backend the server actually provides.
    async fn probe_readiness(&self) -> Vec<ComponentReadiness>;

    // --- source namespaces ------------------------------------------------
    /// The namespaces claimed in this tenant, with the principal bound to
    /// each. A read of the ownership boundary itself, for an operator who has
    /// to answer "who owns this source".
    async fn list_source_namespaces(
        &self,
        ctx: &StoreCtx<'_>,
    ) -> Result<Vec<SourceNamespaceOwner>, GraphStoreError>;

    /// Bind `namespace` to `owner_principal`, recording who moved it.
    ///
    /// The only way a namespace changes hands: writing under someone else's
    /// namespace is refused rather than treated as a claim, so there is no
    /// implicit transfer. The caller is authorized for ontology
    /// administration, not merely for writing.
    async fn transfer_source_namespace(
        &self,
        ctx: &StoreCtx<'_>,
        namespace: &str,
        owner_principal: &str,
    ) -> Result<SourceNamespaceOwner, GraphStoreError>;

    /// Resolve GTS patterns to the set of registered types they cover, so a
    /// caller's type filter and an authorizing permission's pattern can be
    /// intersected on one representation.
    async fn resolve_type_set(
        &self,
        ctx: &StoreCtx<'_>,
        patterns: &[String],
    ) -> Result<TypeIdSet, GraphStoreError>;

    // --- write ------------------------------------------------------------
    /// Nodes, edges and the idempotency record commit together or not at all.
    /// A replay of a recorded key returns `IngestOutcome { replayed: true }`
    /// without touching state.
    ///
    /// `embedding` carries one entry per node of `req`, in order: the vector
    /// to store if this request embedded, and the canonical hash of the text
    /// it was composed from either way. A store does not compose or embed
    /// anything — that is the coordinator's, so that ingest and query cannot
    /// diverge.
    async fn ingest(
        &self,
        ctx: &StoreCtx<'_>,
        req: IngestRequest,
        embedding: EmbeddingPlan,
    ) -> Result<IngestOutcome, GraphStoreError>;
    /// The payloads of the live edges named, keyed by edge key; an edge the
    /// scope does not admit, or that is not stored, is absent from the map.
    ///
    /// Provided as one edge read per key, so a store that predates it keeps
    /// working; the built-in store reads them in one statement per thousand.
    async fn edge_payloads(
        &self,
        ctx: &StoreCtx<'_>,
        keys: &[EdgeKey],
    ) -> Result<std::collections::BTreeMap<EdgeKey, serde_json::Value>, GraphStoreError> {
        let mut found = std::collections::BTreeMap::new();
        for key in keys {
            match self.get_edge(ctx, key).await {
                Ok(view) => {
                    found.insert(
                        key.clone(),
                        view.payload.unwrap_or_else(|| serde_json::json!({})),
                    );
                }
                Err(GraphStoreError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(found)
    }

    /// One page of the live edges incident to the live node `query.node_key`,
    /// in edge-id order after `query.after`, both endpoints visible under the
    /// scope. `NotFound` when the node is not visible.
    ///
    /// Provided as unsupported, so a store that predates it keeps compiling.
    async fn list_node_edges(
        &self,
        ctx: &StoreCtx<'_>,
        query: &NodeEdgesQuery,
    ) -> Result<NodeEdgesPage, GraphStoreError> {
        let _ = (ctx, query);
        Err(GraphStoreError::Unsupported {
            what: "edge listing",
        })
    }

    /// One page of the live edges whose both endpoints are among
    /// `query.node_keys`, in edge-id order after `query.after`, both endpoints
    /// live and visible under the scope. Payloads are not read.
    ///
    /// Provided as unsupported, so a store that predates it keeps compiling.
    async fn list_edges_among(
        &self,
        ctx: &StoreCtx<'_>,
        query: &EdgesAmongQuery,
    ) -> Result<EdgesAmongPage, GraphStoreError> {
        let _ = (ctx, query);
        Err(GraphStoreError::Unsupported {
            what: "listing the edges among nodes",
        })
    }

    /// The payloads of the live edges `list_edges_among` returned, by storage
    /// id; one the store no longer returns is absent.
    ///
    /// By id and not by key: an edge key is unique within one tenant, and a
    /// scope may span several that hold the same relation.
    async fn listed_edge_payloads(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[i64],
    ) -> Result<std::collections::BTreeMap<i64, serde_json::Value>, GraphStoreError> {
        let _ = (ctx, ids);
        Err(GraphStoreError::Unsupported {
            what: "reading the payloads of listed edges",
        })
    }

    /// Tombstone a node with its incident edges, or a single edge.
    async fn soft_delete(
        &self,
        ctx: &StoreCtx<'_>,
        req: DeleteRequest,
    ) -> Result<DeleteOutcome, GraphStoreError>;

    /// Remove a node -- live or tombstoned -- and every edge incident to it,
    /// in one transaction, so its key is free again (gears-rust #5194). A
    /// key with no stored node is no change, not an error; a live node under
    /// `options.only_tombstoned` is a `Conflict`.
    ///
    /// Provided as unsupported, so a store that predates purge keeps
    /// compiling and says so rather than tombstoning instead.
    async fn purge_node(
        &self,
        ctx: &StoreCtx<'_>,
        key: NodeKey,
        options: PurgeOptions,
    ) -> Result<PurgeOutcome, GraphStoreError> {
        let _ = (ctx, key, options);
        Err(GraphStoreError::Unsupported { what: "purge" })
    }

    /// One batch of a scope purge: up to `max_nodes` nodes -- live or
    /// tombstoned -- of the tenant whose payload carries `attribute =
    /// value`, removed in one transaction with every edge incident to them.
    /// `complete` is set when fewer than `max_nodes` were found, so nothing
    /// of the scope is left.
    ///
    /// Provided as unsupported, so a store that predates it keeps compiling.
    async fn purge_scope_batch(
        &self,
        ctx: &StoreCtx<'_>,
        attribute: &str,
        value: &serde_json::Value,
        max_nodes: u32,
    ) -> Result<crate::models::PurgeScopeOutcome, GraphStoreError> {
        let _ = (ctx, attribute, value, max_nodes);
        Err(GraphStoreError::Unsupported {
            what: "scope purge",
        })
    }

    // --- labels -----------------------------------------------------------
    // Labels are deferred: no store in this release provides them and the
    // gear routes nothing to these methods. The slots are in the contract so
    // that labels can arrive as `StoreCapabilities::labels` turning true
    // rather than as a new trait version, and they default to `Unsupported`
    // so that a store which does not provide them — every store today —
    // writes nothing for them. A store that sets the capability overrides
    // all four.
    async fn upsert_label(
        &self,
        _ctx: &StoreCtx<'_>,
        _label: LabelSpec,
    ) -> Result<LabelRecord, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "labels" })
    }
    async fn delete_label(
        &self,
        _ctx: &StoreCtx<'_>,
        _id: LabelId,
    ) -> Result<RevisionOutcome, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "labels" })
    }
    async fn list_labels(&self, _ctx: &StoreCtx<'_>) -> Result<Vec<LabelRecord>, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "labels" })
    }
    async fn assign_labels(
        &self,
        _ctx: &StoreCtx<'_>,
        _req: LabelAssignment,
    ) -> Result<RevisionOutcome, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "labels" })
    }

    // --- read -------------------------------------------------------------
    /// Open a snapshot for a compound read. Every subsequent call carrying it
    /// in `StoreCtx` observes one graph state.
    async fn begin_read(&self, ctx: &StoreCtx<'_>) -> Result<ReadSnapshot, GraphStoreError>;
    /// Close a snapshot opened by `begin_read`, releasing whatever holds it.
    async fn end_read(&self, snapshot: ReadSnapshot) -> Result<(), GraphStoreError>;
    async fn revision(&self, ctx: &StoreCtx<'_>) -> Result<GraphRevision, GraphStoreError>;
    async fn get_node(
        &self,
        ctx: &StoreCtx<'_>,
        key: &NodeKey,
        adjacency_limit: u32,
    ) -> Result<NodeView, GraphStoreError>;
    async fn hydrate_nodes(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[NodeId],
    ) -> Result<Vec<NodeView>, GraphStoreError>;
    /// The type of each live node named, under the caller's scope, without
    /// reading its row: tombstoned, unknown and unauthorized ids are absent
    /// from the answer alike, as they are from `hydrate_nodes`.
    ///
    /// A read that filters its output by type asks this first, so it
    /// hydrates only the rows it will return and charges every row it reads
    /// against its byte budget. Optional: the default answers `Unsupported`,
    /// and the gear then hydrates and filters afterwards, which returns the
    /// same answer at the cost of reading rows it discards.
    ///
    /// The order of the pairs is not part of the contract. The gear keys the
    /// answer by id and never reads it in sequence; the built-in store
    /// answers in whatever order the statement returns, and a store that
    /// preserves the order asked promises nothing more by doing so.
    async fn node_types(
        &self,
        _ctx: &StoreCtx<'_>,
        _ids: &[NodeId],
    ) -> Result<Vec<(NodeId, GtsTypeId)>, GraphStoreError> {
        Err(GraphStoreError::Unsupported { what: "node_types" })
    }
    /// The key and type of each live node named, under the caller's scope:
    /// what an edges-only read needs of the nodes it does not return. The
    /// order is not part of the contract.
    ///
    /// Provided through `hydrate_nodes`, so a store that predates it keeps
    /// working; the built-in store reads the narrow row.
    async fn node_refs(
        &self,
        ctx: &StoreCtx<'_>,
        ids: &[NodeId],
    ) -> Result<Vec<NodeRef>, GraphStoreError> {
        Ok(self
            .hydrate_nodes(ctx, ids)
            .await?
            .into_iter()
            .map(|view| NodeRef {
                node_key: view.node_key,
                type_id: view.type_id,
            })
            .collect())
    }
    /// Which of the named node types are phantom-family: what a read that
    /// excludes phantoms asks before it answers. A type this tenant does not
    /// hold is not one of them.
    ///
    /// Provided as one type read per name, so a store that predates it keeps
    /// working; the built-in store answers in one statement. A failure is an
    /// error, never an empty answer: taken for "none is a phantom" it would
    /// put into the answer the nodes the caller asked to leave out.
    async fn phantom_types(
        &self,
        ctx: &StoreCtx<'_>,
        type_ids: &[GtsTypeId],
    ) -> Result<std::collections::BTreeSet<GtsTypeId>, GraphStoreError> {
        let mut phantom = std::collections::BTreeSet::new();
        for type_id in type_ids {
            match self.get_type(ctx, type_id).await {
                Ok(record) if record.effective_traits.family.as_deref() == Some("phantom") => {
                    phantom.insert(type_id.clone());
                }
                Ok(_) | Err(GraphStoreError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(phantom)
    }
    /// One edge as an element, with its payload and audit envelope
    /// (`fr-audit-envelope`, which asks for the envelope on every node *and
    /// edge* a read surface returns). Scoped like a node read: an edge either
    /// of whose endpoints lies outside the caller's scope reads as absent.
    async fn get_edge(
        &self,
        ctx: &StoreCtx<'_>,
        key: &EdgeKey,
    ) -> Result<EdgeView, GraphStoreError>;
    /// One call, not one per arm: the scope must apply inside each arm before
    /// UNION, ranking and LIMIT, and RRF needs each arm's ranks.
    async fn search(
        &self,
        ctx: &StoreCtx<'_>,
        req: SearchRequest,
        vector: Option<VectorArm>,
    ) -> Result<SearchResponse, GraphStoreError>;
    async fn project_table(
        &self,
        ctx: &StoreCtx<'_>,
        req: ProjectionRequest,
    ) -> Result<toolkit_odata::Page<NodeRow>, GraphStoreError>;
    /// How many rows `project_table` would list for `req`, across all its
    /// pages: the same type set, the same `$filter`, the same scope. Counts
    /// at most `max`; past it the answer is `max` with `capped` set. The
    /// request's ordering, page size and cursor do not apply.
    async fn count_table(
        &self,
        ctx: &StoreCtx<'_>,
        req: ProjectionRequest,
        max: u64,
    ) -> Result<NodeCount, GraphStoreError>;
    /// Node keys with their type and typed edge pairs, tombstoned rows
    /// excluded, paged. A store that cannot expose it declares the capability
    /// absent, and analytics is unavailable in that deployment (ADR-0007).
    async fn load_topology(
        &self,
        ctx: &StoreCtx<'_>,
        req: TopologyRequest,
    ) -> Result<TopologyPage, GraphStoreError>;

    // --- keys -------------------------------------------------------------
    /// Resolve producer keys to internal ids under the caller's scope.
    /// Unknown and unauthorized keys are absent from the answer alike
    /// (anti-enumeration).
    async fn resolve_node_ids(
        &self,
        ctx: &StoreCtx<'_>,
        keys: &[NodeKey],
    ) -> Result<Vec<(NodeKey, NodeId)>, GraphStoreError>;

    // --- embeddings -------------------------------------------------------
    /// What this store already holds of each key's vector, index-aligned with
    /// `keys`: `None` for a key that is unknown, tombstoned or outside the
    /// caller's scope (anti-enumeration, as `resolve_node_ids`).
    ///
    /// The coordinator reads this *before* embedding a batch so a node whose
    /// text has not changed is not embedded again — the difference between a
    /// re-sync that costs what it changes and one that costs a full import.
    /// Read outside the write transaction on purpose: it is an optimization,
    /// and the transaction's own `decide_vector` still settles every state.
    async fn embedding_state(
        &self,
        ctx: &StoreCtx<'_>,
        keys: &[NodeKey],
    ) -> Result<Vec<Option<EmbeddingState>>, GraphStoreError>;

    // --- tenant offboarding -----------------------------------------------
    // A store that declares `capabilities().offboarding` implements all of
    // these, and the gear calls none of them on a store that does not. The
    // provided defaults refuse with `Unsupported`: a store that declares the
    // capability and misses one fails loudly rather than answer "nobody is
    // fenced" and serve a tenant under deletion.

    /// Fence `ctx.tenant`, once: from this call on, every write for it fails
    /// with `TenantFenced`, including one already in flight that has not
    /// committed. Idempotent: a tenant already fenced answers its record
    /// unchanged, and the first `deletion_generation` stands. Every statement
    /// runs under `ctx.scope`, the scope the policy granted for the call.
    async fn fence_tenant(
        &self,
        ctx: &StoreCtx<'_>,
        deletion_generation: Option<DeletionGeneration>,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        let _ = (ctx, deletion_generation);
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    /// `ctx.tenant`'s offboarding record, if it was ever fenced, read under
    /// `ctx.scope`.
    async fn tenant_offboarding(
        &self,
        ctx: &StoreCtx<'_>,
    ) -> Result<Option<TenantOffboarding>, GraphStoreError> {
        let _ = ctx;
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    /// The tenants under `ctx.scope` whose deletion is running: their ids
    /// only, for a read whose scope the gear cannot narrow in memory.
    async fn fenced_tenants(&self, ctx: &StoreCtx<'_>) -> Result<Vec<TenantId>, GraphStoreError> {
        let _ = ctx;
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    /// Every tenant ever fenced, finished or not: their ids only, for the
    /// gear's in-memory set, which the request path checks instead of the
    /// store. Acts for no caller, as the worker's methods below.
    async fn all_fenced_tenant_ids(&self) -> Result<Vec<TenantId>, GraphStoreError> {
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    // The ones below serve the gear's worker, which acts for no caller:
    // they take the tenant rather than a `StoreCtx`.

    /// Remove up to `batch` more of a fenced tenant's rows, in an order the
    /// foreign keys admit, and answer the record with the counts so far. A
    /// step that runs clears the failure count. When nothing is left it
    /// stamps `completed_at`. Safe to run again, and from two places at once:
    /// the steps take turns on the record. A tenant that was never fenced is
    /// `NotFound`.
    async fn offboard_step(
        &self,
        tenant: TenantId,
        batch: std::num::NonZeroU64,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        let _ = (tenant, batch);
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    /// Note on the record that a step for `tenant` failed with `error`, and
    /// answer the record as it now stands, so a caller reading it can tell a
    /// stuck deletion from a running one and the worker can back off.
    async fn record_offboarding_failure(
        &self,
        tenant: TenantId,
        error: &GraphStoreError,
    ) -> Result<TenantOffboarding, GraphStoreError> {
        let _ = (tenant, error);
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }

    /// The records of fenced tenants whose deletion has not finished, oldest
    /// fence first. A record the store cannot read is left out (and the
    /// store says so), rather than failing the list for every tenant.
    async fn pending_offboardings(&self) -> Result<Vec<TenantOffboarding>, GraphStoreError> {
        Err(GraphStoreError::Unsupported {
            what: "tenant offboarding",
        })
    }
}

/// What a store holds of one node's vector, for the coordinator's skip
/// decision. Two facts, because both are needed: a vector is worth keeping
/// only if it was made from the node's *current* text (`input_hash`) and is
/// rankable under the *current* space (`vector_epoch`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddingState {
    /// Hash of the text the stored vector was made from, when a vector is
    /// stored; the hash of the current input otherwise.
    pub input_hash: Option<String>,
    /// The epoch the stored vector is current under. `None` when there is no
    /// vector, or when it is stale.
    pub vector_epoch: Option<i64>,
}

/// Engine-side failure vocabulary.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GraphEngineError {
    /// The engine cannot enforce a property of this scope. The port serves
    /// the request on the fallback hop and logs the reason — a typed error,
    /// never a best-effort weaker predicate.
    #[error("scope not enforceable: {reason}")]
    ScopeNotEnforceable { reason: String },
    #[error("unsupported: {what}")]
    Unsupported { what: &'static str },
    #[error("engine unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("deadline exceeded")]
    Deadline,
    #[error("cancelled")]
    Cancelled,
    #[error("internal engine error: {0}")]
    Internal(String),
}

/// Directed one-hop expansion request. Direction is explicit because the
/// undirected shorthand plans as an all-vertex probe; expansion is a one-hop
/// primitive because multi-hop chain patterns enumerate paths and explode on
/// hubs.
pub struct ExpandRequest {
    pub frontier: Vec<NodeId>,
    pub direction: Direction,
    /// Per-hop restriction, already resolved to registered types.
    pub edge_types: Option<TypeIdSet>,
    /// Per-hop restriction on the edge's discriminator: an edge is followed
    /// only when its discriminator is one of these. `None` follows every
    /// edge; an edge without a discriminator never matches `Some`.
    pub discriminators: Option<Vec<String>>,
    /// Per-hop restriction (labels are deferred; engines may answer
    /// `Unsupported`).
    pub labels: Option<LabelFilter>,
    pub budget: HopBudget,
    /// Ask for `ExpandResponse::degrees` to be filled.
    ///
    /// Off by default because it costs a second scoped read: the edges
    /// incident to the *reached* set, not only to the frontier. A traversal
    /// does not need it — its caller post-processes the whole region — and a
    /// neighborhood projection cannot do without it, because that is what
    /// decides which neighbours of a hub survive the node budget.
    pub with_degrees: bool,
}

pub struct ExpandResponse {
    pub reached: Vec<NodeId>,
    /// Each reached node's degree in the authorized subgraph, index-aligned
    /// with `reached`. Empty unless the request asked for it.
    ///
    /// The engine is the only party that can say: a reached node is an
    /// internal id and an `EdgeRef` names its endpoints by producer key, so
    /// nothing above this port can join the two without another read. Every
    /// edge counted has passed the caller's scope, so this is the degree
    /// *inside the authorized subgraph* and never a global one the caller
    /// cannot see (Authorization Model: "degree ordering, budgets and
    /// truncation are computed on authorized rows only"). It is what lets a
    /// neighborhood projection keep the structural core when a hub exceeds
    /// the node budget (`fr-neighborhood-projection`).
    ///
    /// A count is a lower bound when the hop reports `EdgeScanCap`: the scan
    /// stopped at the budget, so a node may have edges it did not see. The
    /// ranking is then approximate — which the truncation reason says.
    pub degrees: Vec<u32>,
    pub edges: Vec<EdgeRef>,
    /// Never silent.
    pub truncated: Option<TruncationReason>,
    /// Which backend produced this answer.
    pub served_by: HopBackend,
}

/// The hop backends of ADR-0005, as the answer reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HopBackend {
    /// The retired SQL/PGQ hop; no engine reports it. Removed in the next
    /// breaking release of this SDK.
    #[deprecated(note = "the SQL/PGQ hop is retired (gears-rust #5267); no engine reports it")]
    Pattern,
    /// Two scoped queries per hop; always available.
    TwoQuery,
}

/// The engine's applied `(source epoch, graph revision)` position. The epoch
/// is a non-reusable timeline identifier, so a projection that survived a
/// point-in-time restore of the source database is detected rather than
/// served.
pub struct EngineCursor {
    pub revision: GraphRevision,
}

pub struct ShortestPathRequest {
    pub from: NodeId,
    pub to: NodeId,
    pub max_depth: u8,
}

pub struct PathResponse {
    pub nodes: Vec<NodeId>,
    pub edges: Vec<EdgeRef>,
}

/// Declared-capability pattern matching (not shipped by the built-in engine).
pub struct PatternRequest {
    pub pattern: String,
}

pub struct PatternResponse {
    pub rows: Vec<Vec<NodeId>>,
}

/// The traversal-engine plugin contract
/// (`cpt-cf-graph-storage-contract-graph-engine-plugin`).
#[async_trait]
pub trait GraphEngineV1: Send + Sync + 'static {
    fn capabilities(&self) -> EngineCapabilities;

    async fn cursor(&self, ctx: &StoreCtx<'_>) -> Result<EngineCursor, GraphEngineError>;

    /// Directed one-hop expansion of an authorized frontier. Chained by the
    /// caller with per-hop dedup; the engine never expands beyond one hop, so
    /// budgets and authorization are re-evaluated between hops rather than
    /// inside an opaque traversal.
    async fn expand(
        &self,
        ctx: &StoreCtx<'_>,
        req: ExpandRequest,
    ) -> Result<ExpandResponse, GraphEngineError>;

    /// Declared capabilities only; otherwise `GraphEngineError::Unsupported`.
    async fn shortest_path(
        &self,
        ctx: &StoreCtx<'_>,
        req: ShortestPathRequest,
    ) -> Result<PathResponse, GraphEngineError>;
    async fn match_pattern(
        &self,
        ctx: &StoreCtx<'_>,
        req: PatternRequest,
    ) -> Result<PatternResponse, GraphEngineError>;
}

/// What the Embedding Coordinator decided about one node, for the store to
/// write. Index-aligned with `IngestRequest::nodes` — the same convention
/// [`EmbedResponse::vectors`] uses, and for the same reason: any other
/// association would have to be keyed on something a batch may legitimately
/// repeat.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeEmbedding {
    /// The vector, or `None` when this request did not ask for embedding.
    pub vector: Option<Vec<f32>>,
    /// Canonical hash of the text this node embeds from, computed whether or
    /// not it was embedded. It is what tells a later ingest whether a
    /// preserved vector still describes the node — the difference between a
    /// *preserved* vector and a *stale* one.
    pub input_hash: String,
}

impl NodeEmbedding {
    #[must_use]
    pub fn computed(vector: Vec<f32>, input_hash: String) -> Self {
        Self {
            vector: Some(vector),
            input_hash,
        }
    }

    #[must_use]
    pub fn skipped(input_hash: String) -> Self {
        Self {
            vector: None,
            input_hash,
        }
    }
}

/// The vector arm of one search, as the coordinator resolved it.
///
/// Absent when the request asked for no vector arm, or when no comparable
/// embedding space is in force. A store never embeds anything itself: query
/// text and ingest text must go through one provider, and only the
/// coordinator holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorArm {
    pub query_vector: Vec<f32>,
    /// Only vectors of this epoch may be ranked. Vectors of any other epoch,
    /// and vectors whose input has since changed, are not comparable with the
    /// query and must not appear.
    pub epoch: i64,
}

/// What a store lists for one page of a node's edges (`list_node_edges`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeEdgesQuery {
    pub node_key: NodeKey,
    pub direction: Direction,
    /// Registered edge types to keep; `None` keeps every type.
    pub edge_types: Option<TypeIdSet>,
    pub discriminators: Vec<String>,
    /// List edges whose storage id is greater than this one.
    pub after: Option<i64>,
    pub limit: u32,
}

/// One page of a node's edges, and the storage id the next page starts after
/// when there may be more. The page can hold fewer than `limit` edges while
/// more exist: an edge whose other endpoint is hidden is skipped, and the
/// position moves past it.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeEdgesPage {
    pub items: Vec<EdgeView>,
    pub next_after: Option<i64>,
    /// The revision the page observed.
    pub revision: GraphRevision,
}

/// A node by its key and type, without the rest of its row (`node_refs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRef {
    pub node_key: NodeKey,
    pub type_id: GtsTypeId,
}

/// What a store lists for one page of the edges among a set of nodes
/// (`list_edges_among`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgesAmongQuery {
    pub node_keys: Vec<NodeKey>,
    /// Registered edge types to keep; `None` keeps every type.
    pub edge_types: Option<TypeIdSet>,
    pub discriminators: Vec<String>,
    /// List edges whose storage id is greater than this one.
    pub after: Option<i64>,
    pub limit: u32,
}

/// One page of the edges among a set of nodes, each with the storage id a
/// continuation may start after.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgesAmongPage {
    pub items: Vec<(i64, EdgeRef)>,
    /// Whether edges past the last item exist.
    pub more: bool,
    /// The revision the page observed.
    pub revision: GraphRevision,
}

/// The embedding decisions of one ingest batch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EmbeddingPlan {
    /// Epoch to stamp new vectors with. `None` means no comparable space is
    /// in force, so no vector may be written or read.
    pub epoch: Option<i64>,
    /// One entry per node of the request, in order.
    pub nodes: Vec<NodeEmbedding>,
}

/// Provider-side failure vocabulary. A provider failure fails the ingest
/// batch; it is never downgraded to an unembedded write.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum EmbeddingProviderError {
    #[error("provider unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("embedding space mismatch")]
    SpaceMismatch,
    #[error("deadline exceeded")]
    Deadline,
    #[error("cancelled")]
    Cancelled,
    #[error("internal provider error: {0}")]
    Internal(String),
}

/// Batched, not per item: the batch is where a remote provider's round trip
/// is amortized.
pub struct EmbedRequest {
    pub inputs: Vec<String>,
    pub budget: RemainingBudget,
    pub cancel: CancellationToken,
}

pub struct EmbedResponse {
    /// Aligned with `inputs` by index; a provider that cannot return one
    /// vector per input fails the call rather than returning a short vector.
    pub vectors: Vec<Vec<f32>>,
    /// Echoed so a mismatch is caught at use, not only at configuration.
    pub space: EmbeddingSpaceId,
}

/// The embedding-provider plugin contract
/// (`cpt-cf-graph-storage-contract-embedding-provider`).
#[async_trait]
pub trait EmbeddingProviderV1: Send + Sync + 'static {
    /// Model artifact, tokenizer artifact, preprocessing and pooling
    /// configuration — not just a dimension.
    fn embedding_space(&self) -> &EmbeddingSpaceId;
    fn dimension(&self) -> u32;

    async fn embed(&self, req: EmbedRequest) -> Result<EmbedResponse, EmbeddingProviderError>;

    async fn health(&self) -> Result<(), EmbeddingProviderError>;
}
