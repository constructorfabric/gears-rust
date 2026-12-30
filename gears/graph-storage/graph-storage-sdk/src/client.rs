//! Object-safe client trait registered in `ClientHub`.
//!
//! The in-process path is subject to the same admission limits and the same
//! authorization as REST: identical enforcement through the shared PEP, and
//! the same `CanonicalError` taxonomy (DESIGN § Error Model), so REST and
//! `ClientHub` never classify one failure differently.

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use crate::models::{
    DeleteEdgeOptions, DeleteOutcome, EdgeKey, EdgeRef, EdgeTraversalResponse, EdgeView,
    EdgesAmongRequest, GraphRevision, GtsTypeId, IngestOutcome, IngestRequest, NeighborhoodRequest,
    NodeBatch, NodeCount, NodeEdgesRequest, NodeKey, NodeRow, NodeView, OffboardRequest, Page,
    PurgeOptions, PurgeOutcome, PurgeScopeOutcome, PurgeScopeRequest, RegisteredType,
    SearchRequest, SearchResponse, TenantOffboarding, TraversalResponse, TraverseRequest,
    TypeQuery, TypeRecord, TypeRegistration, TypeRegistrationOptions, TypeRegistrationReport,
};

/// Object-safe client for in-process consumption by other gears (version 1).
///
/// # Errors
///
/// Every method returns the same `CanonicalError` taxonomy the REST surface
/// renders (DESIGN § Error Model), and the same category for the same
/// failure, because both adapters call one service. Documented once here
/// rather than per method: the vocabulary is the contract, and repeating it
/// twelve times would let the copies drift.
///
/// - `invalid_argument` — a malformed request, a per-item schema violation
///   (`SCHEMA_VIOLATION`, addressed by JSON pointer), a request the gear
///   cannot interpret (`INVALID_ARGUMENT`), or two bounds that cannot hold at
///   once (`LIMIT_COMBINATION`).
/// - `out_of_range` (`LIMIT_EXCEEDED`) — a value outside a documented hard
///   range: batch size, depth, page size, an oversized key or query.
/// - `not_found` — the row is absent *or* the caller may not see it. The two
///   are indistinguishable by contract (anti-enumeration), so a client must
///   not read absence as permission to create.
/// - `permission_denied` (`SOURCE_NAMESPACE_FORBIDDEN`) — the one denial that
///   names itself, because the caller wrote under a source namespace another
///   producer owns, and that owner is a fact about the tenant rather than
///   about them.
/// - `aborted` — `CAS_CONFLICT` (a same-key type change, a stale
///   `expected_version`, a scope owned by another producer),
///   `SERIALIZATION`, or `IDEMPOTENCY_MISMATCH`. Re-read and retry.
///   `VERSION_MISMATCH` is an edge's stale `expected_version`.
///   `NODE_KEY_TOMBSTONED` is a write naming a soft-deleted node's key, which
///   is the error's resource name: skip it, or `purge_node` it and write
///   again.
/// - `failed_precondition` — `STALE_GENERATION`, `IDEMPOTENCY_KEY_EXPIRED`,
///   `SCOPE_UNSERVABLE`, `EMBEDDING_SPACE_MISMATCH`. Not retryable unchanged.
///   `TENANT_FENCED`, from any method: the tenant is being offboarded, or a
///   read's scope reaches one that is and cannot be narrowed around it;
///   never retry for that tenant. From offboarding, `TENANT_NOT_DELETED`
///   (the platform has not deleted the tenant) and `TENANT_UNKNOWN` (the
///   platform does not know it).
/// - `unavailable` — a dependency is down: the PDP, the database, the
///   embedding provider. Retry later.
/// - `deadline_exceeded`, `cancelled` — the operation ran out of the budget
///   it started with, or the caller went away.
/// - `unimplemented` — a capability the selected engine or store does not
///   provide (traversal on an engine without it, labels, topology).
/// - `unknown`, `data_loss` — an unexpected internal failure, or detected
///   corruption. Escalate rather than retry.
#[async_trait]
pub trait GraphStorageClientV1: Send + Sync {
    // --- ontology ---------------------------------------------------------

    /// Register a batch of GTS types, atomically, under `options` -- the same
    /// options `POST /types` takes.
    ///
    /// `on_existing: Update` admits a changed schema under a registered
    /// identifier when the change is admissible (ADR-0006): backward
    /// compatible, or -- with `revalidate` -- contradicted by no stored row,
    /// or carried by a migration. That is how a type registered before its
    /// consumers knew which paths to filter on gains an `index` declaration.
    /// `dry_run` computes every verdict and writes nothing, and reports a
    /// refusal in the result rather than as an error. Each item says what
    /// happened to its type (`TypeOutcome`) and on what ground.
    ///
    /// The batch stays atomic: one refused type registers none
    /// ([`Self::register_types_each`] registers the others).
    async fn register_types_with(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, CanonicalError>;

    /// Register each type of a batch on its own: a refused type is reported
    /// and the others are registered. The REST surface has it as
    /// `POST /types:registerEach`.
    ///
    /// Types are taken in batch order, so an ancestor goes before its
    /// descendants; the descendants of a refused new type are refused with
    /// it. A refusal is about one type. What concerns the whole call -- a
    /// permission, a type named twice, an outage, the deadline -- is an
    /// error, and types registered before it stay registered; repeating the
    /// call is safe, since an identical registration converges.
    ///
    /// `options.dry_run` is refused: `register_types_with` already reports a
    /// dry run per type. The provided implementation refuses as
    /// `unimplemented`.
    async fn register_types_each(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<TypeRegistrationReport, CanonicalError> {
        let _ = (ctx, batch, options);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support registration per type",
        ))
    }

    /// Register a batch of GTS types, atomically, under the default options.
    /// Byte-identical re-registration converges; a different schema for a
    /// registered identifier conflicts.
    ///
    /// Provided, not implemented: one path decides admission, so this form
    /// cannot drift from the one that carries the options.
    async fn register_types(
        &self,
        ctx: &SecurityContext,
        batch: Vec<TypeRegistration>,
    ) -> Result<Vec<TypeRecord>, CanonicalError> {
        let registered = self
            .register_types_with(ctx, batch, TypeRegistrationOptions::default())
            .await?;
        Ok(registered.into_iter().map(|item| item.record).collect())
    }

    async fn get_type(
        &self,
        ctx: &SecurityContext,
        type_id: &GtsTypeId,
    ) -> Result<TypeRecord, CanonicalError>;

    /// One page of the type catalogue.
    ///
    /// **Continue while `next_cursor` is `Some`, even when `items` is empty.**
    /// This endpoint does not follow the common "stop when the page is empty"
    /// convention. A `pattern` is applied after rows are read, and the scan
    /// gives up its pass after a bounded number of rows; when no row in that
    /// pass matches, the answer is an empty page carrying the cursor to resume
    /// from. An empty page therefore means "nothing here yet", not "nothing
    /// left" -- only a `next_cursor` of `None` means that. A client that stops
    /// on the empty page silently drops every match beyond it, which is most
    /// likely exactly where a selective pattern finds them.
    async fn list_types(
        &self,
        ctx: &SecurityContext,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, CanonicalError>;

    // --- write ------------------------------------------------------------

    /// Apply one atomic ingest batch. `request.idempotency_key` carries the
    /// same value the REST path reads from the `Idempotency-Key` header.
    ///
    /// The key is optional, and it is what makes a retry safe after an unknown
    /// commit outcome -- the case where the batch committed and the response
    /// was lost. With a key, an identical retry returns the recorded outcome
    /// and touches no graph state; the same key with a different request is a
    /// conflict. **Without one, none of that happens**: no receipt is read and
    /// none is written, so a retry is a new logical request that re-runs the
    /// write path. That is not always harmless -- a batch that replaces a scope
    /// removes what it does not re-declare, and running it twice is not the
    /// same as running it once. A producer that retries on timeout should send
    /// a key.
    async fn ingest(
        &self,
        ctx: &SecurityContext,
        request: IngestRequest,
    ) -> Result<IngestOutcome, CanonicalError>;

    /// Soft-delete a node together with its incident edges.
    async fn delete_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
    ) -> Result<DeleteOutcome, CanonicalError>;

    /// Soft-delete one edge.
    async fn delete_edge(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
    ) -> Result<DeleteOutcome, CanonicalError>;

    /// Soft-delete one edge under a condition (`DeleteEdgeOptions`). The
    /// delete REST has as `DELETE /edges/{edge_key}?expected_version=n`.
    ///
    /// The provided implementation answers empty options with `delete_edge`
    /// and refuses a condition as `unimplemented` rather than dropping it, so
    /// other implementations of this trait keep compiling.
    async fn delete_edge_with(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
        options: DeleteEdgeOptions,
    ) -> Result<DeleteOutcome, CanonicalError> {
        if options == DeleteEdgeOptions::default() {
            return self.delete_edge(ctx, edge_key).await;
        }
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support a conditional edge delete",
        ))
    }

    /// Remove a node and every edge incident to it for good: the rows are
    /// deleted, not tombstoned, and the key is free again (gears-rust #5194).
    ///
    /// It takes a live node or one already soft-deleted, so the tombstones a
    /// `delete_node` left can be erased afterwards. A key with no stored node
    /// is a success with `purged_nodes: 0`, so a retry after an unknown
    /// outcome does not fail. That retry is safe only while the key cannot
    /// be written again in between: a purge frees the key, and a retry finds
    /// whatever node holds it by then. Where keys are reused, purge with
    /// `options.expected_created_at` -- the node's envelope `created_at` --
    /// which refuses any other node under the key with a conflict;
    /// `options.only_tombstoned` refuses a live one only. Analysis edges go with the node: an erasure
    /// outranks a conclusion. Authorized as its own action, `purge`, not as
    /// `delete`. Dead tuples, WAL and backups follow the deployment's
    /// retention, not this call.
    ///
    /// The provided implementation refuses as `unimplemented`, so other
    /// implementations of this trait keep compiling.
    async fn purge_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
        options: PurgeOptions,
    ) -> Result<PurgeOutcome, CanonicalError> {
        let _ = (ctx, node_key, options);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support purge",
        ))
    }

    /// Remove for good every node whose payload carries `attribute = value`
    /// -- the membership a scope replacement uses, such as a project id --
    /// and every edge incident to one, in batches. The REST surface has it
    /// as `POST /scopes:purge`.
    ///
    /// Authorized as `purge`, in the caller's tenant (or the client's target
    /// tenant). Idempotent: `complete` false means rows are left and another
    /// call continues; a scope with nothing left answers zero counts.
    ///
    /// The provided implementation refuses as `unimplemented`.
    async fn purge_scope(
        &self,
        ctx: &SecurityContext,
        request: PurgeScopeRequest,
    ) -> Result<PurgeScopeOutcome, CanonicalError> {
        let _ = (ctx, request);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support the scope purge",
        ))
    }

    // --- read -------------------------------------------------------------

    /// One live edge with its payload and envelope, when both its endpoints
    /// are visible. The read REST has as `GET /edges/{edge_key}`.
    ///
    /// The provided implementation refuses as `unimplemented`, so other
    /// implementations of this trait keep compiling.
    async fn get_edge(
        &self,
        ctx: &SecurityContext,
        edge_key: &EdgeKey,
    ) -> Result<EdgeView, CanonicalError> {
        let _ = (ctx, edge_key);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support the edge read",
        ))
    }

    /// One page of the edges incident to a node, with payloads and envelopes:
    /// a hub's edges in full, past `node_read_max_adjacency`. Continue with
    /// the page's `next_cursor`.
    ///
    /// The provided implementation refuses as `unimplemented`.
    async fn list_node_edges(
        &self,
        ctx: &SecurityContext,
        request: NodeEdgesRequest,
    ) -> Result<Page<EdgeView>, CanonicalError> {
        let _ = (ctx, request);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support the edge listing",
        ))
    }

    /// One page of the edges whose both endpoints are in `request.node_keys`:
    /// what a caller holding a set of nodes draws between them. Continue with
    /// the page's `next_cursor`. The read REST has as
    /// `POST /graph/edges:among`.
    ///
    /// The provided implementation refuses as `unimplemented`, so other
    /// implementations of this trait keep compiling.
    async fn list_edges_among(
        &self,
        ctx: &SecurityContext,
        request: EdgesAmongRequest,
    ) -> Result<Page<EdgeRef>, CanonicalError> {
        let _ = (ctx, request);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support listing the edges among nodes",
        ))
    }

    /// The nodes named by `node_keys` (at most the deployment's
    /// `node_batch_max`), in the order asked, with payload and envelope and
    /// without adjacency; the keys no visible live node holds are in
    /// `missing`, and the keys the response budget left unread in `unread`.
    /// The read REST has as `POST /nodes:batchGet`.
    ///
    /// A key is unique within one tenant. Under a scope of several tenants
    /// that hold the same key this answers one of them, as `get_node` does,
    /// and the node's `envelope.tenant_id` says which; name a target tenant to
    /// choose.
    ///
    /// One call instead of one `get_node` per key, or a `node_key in (...)`
    /// projection that the `$filter` size limits cut at about a hundred keys.
    ///
    /// The provided implementation refuses as `unimplemented`, so other
    /// implementations of this trait keep compiling.
    async fn get_nodes(
        &self,
        ctx: &SecurityContext,
        node_keys: &[NodeKey],
    ) -> Result<NodeBatch, CanonicalError> {
        let _ = (ctx, node_keys);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support the batch node read",
        ))
    }

    /// Node by key with payload and bounded bidirectional adjacency.
    /// `adjacency_limit = None` uses the configured default.
    async fn get_node(
        &self,
        ctx: &SecurityContext,
        node_key: &NodeKey,
        adjacency_limit: Option<u32>,
    ) -> Result<NodeView, CanonicalError>;

    /// Tabular projection over declared `index` paths, bound to the platform
    /// `OData` options.
    ///
    /// `type_patterns` narrows the projection to the types they resolve to;
    /// the effective set is that intersected with the pattern of the
    /// permission that authorized the request. Empty means every authorized
    /// type. Patterns are resolved by the shared GTS implementation, never
    /// compiled into SQL.
    ///
    /// `$select` names `node_key`, `type_id`, `name`, `payload`, `envelope`, or
    /// a member of the last two with a dot (`payload.owner`); anything else is
    /// refused. A `$select` that does not name `payload` leaves the payloads unread and
    /// every row's `payload` as `None`; the other fields are always filled.
    async fn project_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<NodeRow>, CanonicalError>;

    /// How many nodes `project_nodes` lists for the same `type_patterns` and
    /// `$filter`, across all its pages -- the total a listing shows beside
    /// its page ("1-50 of 3 200").
    ///
    /// Exact up to the deployment's `projection_count_max`; past it the
    /// answer is that ceiling with `capped` set. Only the filter applies: a
    /// `query` carrying `$orderby`, `$top`, a cursor or `$select` is refused
    /// (`INVALID_ARGUMENT`), because a count has no pages.
    async fn count_nodes(
        &self,
        ctx: &SecurityContext,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<NodeCount, CanonicalError>;

    /// Lexical, vector or hybrid search.
    async fn search(
        &self,
        ctx: &SecurityContext,
        request: SearchRequest,
    ) -> Result<SearchResponse, CanonicalError>;

    /// Seeded, depth-bounded traversal.
    async fn traverse(
        &self,
        ctx: &SecurityContext,
        request: TraverseRequest,
    ) -> Result<TraversalResponse, CanonicalError>;

    /// The edges of the walk `traverse` makes for the same request, without
    /// reading the nodes: no node payload is hydrated, and
    /// `response_max_bytes` holds edges alone, so an answer whose nodes would
    /// have crossed it, and lost its edges, comes back whole here. The read REST has as `POST /graph/traverse:edges`.
    ///
    /// The provided implementation refuses as `unimplemented`, so other
    /// implementations of this trait keep compiling.
    async fn traverse_edges(
        &self,
        ctx: &SecurityContext,
        request: TraverseRequest,
    ) -> Result<EdgeTraversalResponse, CanonicalError> {
        let _ = (ctx, request);
        Err(no_target::unimplemented(
            "this GraphStorageClientV1 implementation does not support the edges-only traversal",
        ))
    }

    /// Bounded neighborhood projection.
    async fn neighborhood(
        &self,
        ctx: &SecurityContext,
        request: NeighborhoodRequest,
    ) -> Result<TraversalResponse, CanonicalError>;

    /// The caller-visible `(source_epoch, graph_revision)` identity.
    async fn revision(&self, ctx: &SecurityContext) -> Result<GraphRevision, CanonicalError>;

    // --- tenant offboarding -------------------------------------------------

    /// Start removing everything this gear holds for `tenant`, or continue.
    ///
    /// Only a tenant the platform has marked deleted is accepted
    /// (`failed_precondition` otherwise), and only by a caller granted the
    /// tenant's `offboard` permission, named for that tenant. The first call
    /// fences the tenant -- every other operation for it answers
    /// `failed_precondition` / `TENANT_FENCED` from then on -- and the gear
    /// deletes its rows in the background. The answer is the record as it
    /// stands; a repeated call is safe and answers the same record, done or
    /// not. It cannot be undone.
    ///
    /// The tenant is the argument. On a client scoped with
    /// [`in_tenant`](Self::in_tenant) it must be the scoped tenant, or the
    /// call is refused as `invalid_argument`: an irreversible deletion does
    /// not pick between two tenants it was told about.
    ///
    /// The provided implementation answers `unimplemented`, so an
    /// implementation without offboarding -- a test double, say -- keeps
    /// compiling.
    async fn offboard_tenant(
        &self,
        ctx: &SecurityContext,
        tenant: uuid::Uuid,
        request: OffboardRequest,
    ) -> Result<TenantOffboarding, CanonicalError> {
        let _ = (ctx, tenant, request);
        Err(offboarding_unsupported())
    }

    /// The tenant's offboarding record: `not_found` when it was never
    /// offboarded or the caller may not ask. Same permission, and the same
    /// rule for a scoped client, as [`offboard_tenant`](Self::offboard_tenant).
    async fn tenant_offboarding(
        &self,
        ctx: &SecurityContext,
        tenant: uuid::Uuid,
    ) -> Result<TenantOffboarding, CanonicalError> {
        let _ = (ctx, tenant);
        Err(offboarding_unsupported())
    }

    // --- tenancy ----------------------------------------------------------

    /// A client whose every call is about `tenant` rather than the caller's
    /// own tenant (gears-rust #5623).
    ///
    /// For a caller that acts in tenants it is not a subject of, such as a
    /// service with one platform-wide identity: the PDP is asked whether the
    /// caller may act in `tenant`, a refusal is `not_found` on every method
    /// (the same answer as an unknown tenant), and a granted call reads and
    /// writes `tenant`'s rows alone, reads included -- no answer mixes two
    /// tenants. The acting subject recorded on rows stays the caller. Calling
    /// `in_tenant` on a scoped client replaces its tenant. The caller's own
    /// tenant is a target like any other: a read then leaves out the subtree
    /// it would include without one.
    ///
    /// The provided implementation refuses every call as `unimplemented`, so
    /// an implementation that does not support a target tenant -- a test
    /// double, say -- keeps compiling and never answers for the caller's own
    /// tenant when another one was asked for.
    fn in_tenant(&self, tenant: uuid::Uuid) -> std::sync::Arc<dyn GraphStorageClientV1> {
        let _ = tenant;
        std::sync::Arc::new(no_target::NoTargetTenant)
    }
}

#[toolkit_canonical_errors::resource_error(gts_id!("cf.core.graph.tenant.v1~"))]
struct OffboardingError;

/// What the provided offboarding methods answer.
fn offboarding_unsupported() -> CanonicalError {
    OffboardingError::unimplemented(
        "this GraphStorageClientV1 implementation does not support tenant offboarding",
    )
    .create()
}

// In this file rather than its own: the trait's provided `in_tenant` names
// this type, and the type implements the trait, so two files would depend on
// each other.
mod no_target {
    //! The client `GraphStorageClientV1::in_tenant` returns from an
    //! implementation that does not support a target tenant.
    //!
    //! It refuses every call. Answering for the caller's own tenant instead would
    //! write and read the wrong tenant's rows without a trace, which is the one
    //! outcome a target tenant exists to rule out.

    use async_trait::async_trait;
    use toolkit_canonical_errors::{CanonicalError, resource_error};
    use toolkit_security::SecurityContext;

    use super::GraphStorageClientV1;
    use crate::models::{
        DeleteOutcome, EdgeKey, GraphRevision, GtsTypeId, IngestOutcome, IngestRequest,
        NeighborhoodRequest, NodeCount, NodeKey, NodeRow, NodeView, Page, RegisteredType,
        SearchRequest, SearchResponse, TraversalResponse, TraverseRequest, TypeQuery, TypeRecord,
        TypeRegistration, TypeRegistrationOptions,
    };

    #[resource_error(gts_id!("cf.core.graph.node.v1~"))]
    struct TargetTenantError;

    /// A client that refuses every call: the provided `in_tenant` of an
    /// implementation that cannot honour a target tenant.
    pub struct NoTargetTenant;

    /// An `unimplemented` answer of the graph node resource, for a provided
    /// method an implementation of the client trait does not override.
    pub fn unimplemented(detail: &str) -> CanonicalError {
        TargetTenantError::unimplemented(detail.to_owned()).create()
    }

    fn refused() -> CanonicalError {
        unimplemented("this GraphStorageClientV1 implementation does not support a target tenant")
    }

    #[async_trait]
    impl GraphStorageClientV1 for NoTargetTenant {
        async fn register_types_with(
            &self,
            _: &SecurityContext,
            _: Vec<TypeRegistration>,
            _: TypeRegistrationOptions,
        ) -> Result<Vec<RegisteredType>, CanonicalError> {
            Err(refused())
        }

        async fn get_type(
            &self,
            _: &SecurityContext,
            _: &GtsTypeId,
        ) -> Result<TypeRecord, CanonicalError> {
            Err(refused())
        }

        async fn list_types(
            &self,
            _: &SecurityContext,
            _: TypeQuery,
        ) -> Result<Page<TypeRecord>, CanonicalError> {
            Err(refused())
        }

        async fn ingest(
            &self,
            _: &SecurityContext,
            _: IngestRequest,
        ) -> Result<IngestOutcome, CanonicalError> {
            Err(refused())
        }

        async fn delete_node(
            &self,
            _: &SecurityContext,
            _: &NodeKey,
        ) -> Result<DeleteOutcome, CanonicalError> {
            Err(refused())
        }

        async fn delete_edge(
            &self,
            _: &SecurityContext,
            _: &EdgeKey,
        ) -> Result<DeleteOutcome, CanonicalError> {
            Err(refused())
        }

        async fn get_node(
            &self,
            _: &SecurityContext,
            _: &NodeKey,
            _: Option<u32>,
        ) -> Result<NodeView, CanonicalError> {
            Err(refused())
        }

        async fn project_nodes(
            &self,
            _: &SecurityContext,
            _: &[String],
            _: toolkit_odata::ODataQuery,
        ) -> Result<toolkit_odata::Page<NodeRow>, CanonicalError> {
            Err(refused())
        }

        async fn count_nodes(
            &self,
            _: &SecurityContext,
            _: &[String],
            _: toolkit_odata::ODataQuery,
        ) -> Result<NodeCount, CanonicalError> {
            Err(refused())
        }

        async fn search(
            &self,
            _: &SecurityContext,
            _: SearchRequest,
        ) -> Result<SearchResponse, CanonicalError> {
            Err(refused())
        }

        async fn traverse(
            &self,
            _: &SecurityContext,
            _: TraverseRequest,
        ) -> Result<TraversalResponse, CanonicalError> {
            Err(refused())
        }

        async fn neighborhood(
            &self,
            _: &SecurityContext,
            _: NeighborhoodRequest,
        ) -> Result<TraversalResponse, CanonicalError> {
            Err(refused())
        }

        async fn revision(&self, _: &SecurityContext) -> Result<GraphRevision, CanonicalError> {
            Err(refused())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A target the implementation cannot honour is refused, never served
        /// for the caller's own tenant.
        #[tokio::test]
        async fn a_target_tenant_an_implementation_cannot_honour_is_refused() {
            let ctx = SecurityContext::anonymous();
            let scoped = NoTargetTenant.in_tenant(uuid::Uuid::from_u128(7));
            let error = scoped.revision(&ctx).await.expect_err("refused");
            assert!(
                format!("{error:?}")
                    .to_lowercase()
                    .contains("unimplemented"),
                "{error:?}"
            );
        }
    }
}
