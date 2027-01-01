//! The measured face of [`GraphServices`]: every public data operation
//! records one [`Observation`] -- its outcome, its latency, the items it
//! carried or returned, and the bound that cut it short -- and then answers
//! what the unmeasured operation answered.
//!
//! One wrapper per operation, here rather than inside each body, so the
//! operations keep reading as what they do and the measurement cannot
//! change an answer: a wrapper only looks at the result it passes on.

use std::future::Future;
use std::time::Instant;

use graph_storage_sdk::models::{
    DeleteEdgeOptions, DeleteOutcome, EdgeKey, EdgeRef, EdgeTraversalResponse, EdgeView,
    EdgesAmongRequest, GraphRevision, GtsTypeId, IngestOutcome, IngestRequest, NeighborhoodRequest,
    NodeBatch, NodeCount, NodeEdgesRequest, NodeKey, NodeRow, NodeView, Page, PurgeOptions,
    PurgeOutcome, RegisteredType, SearchRequest, SearchResponse, SourceNamespaceOwner,
    TraversalResponse, TraverseRequest, TruncationReason, TypeQuery, TypeRecord, TypeRegistration,
    TypeRegistrationOptions,
};

use super::GraphServices;
use crate::domain::authz::Call;
use crate::domain::error::DomainError;
use crate::domain::metrics::{Cut, GraphMetrics, Observation, Operation, Outcome};

/// What an answer says about its size and its cut.
struct Shape {
    items: Option<u64>,
    cut: Option<Cut>,
}

impl Shape {
    const NONE: Self = Self {
        items: None,
        cut: None,
    };

    fn items(count: usize) -> Self {
        Self {
            items: Some(count as u64),
            cut: None,
        }
    }

    fn walk(response: &TraversalResponse) -> Self {
        Self {
            items: Some(response.nodes.len() as u64),
            cut: response.truncated.map(Cut::Traversal),
        }
    }
}

/// Records an operation as [`Outcome::Abandoned`] unless it is disarmed first.
///
/// A caller that stops waiting drops the operation's future, and nothing
/// after its last `await` runs -- so without this the slowest operations, the
/// ones a gateway gave up on, are exactly the ones no histogram shows. A
/// panic unwinds through here too, and is recorded as what it is.
struct UnlessAnswered<'a> {
    metrics: &'a dyn GraphMetrics,
    op: Operation,
    carried: Option<u64>,
    started: Instant,
    answered: bool,
}

impl Drop for UnlessAnswered<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.metrics.record(&Observation {
                operation: self.op,
                outcome: if std::thread::panicking() {
                    Outcome::Panicked
                } else {
                    Outcome::Abandoned
                },
                elapsed: self.started.elapsed(),
                items: self.carried,
                cut: None,
            });
        }
    }
}

impl GraphServices {
    /// Run `operation`, record it, answer its result.
    ///
    // cancel-safe: dropping it drops `operation` and records `Abandoned`. For
    // a read that is all; a write rolls back unless its COMMIT was already in
    // flight, so `Abandoned` says nothing about whether it landed.
    async fn observed<T>(
        &self,
        op: Operation,
        carried: Option<usize>,
        operation: impl Future<Output = Result<T, DomainError>>,
        shape: impl FnOnce(&T) -> Shape,
    ) -> Result<T, DomainError> {
        let carried = carried.map(|count| count as u64);
        let mut guard = UnlessAnswered {
            metrics: self.metrics.as_ref(),
            op,
            carried,
            started: Instant::now(),
            answered: false,
        };
        let result = operation.await;
        guard.answered = true;
        let elapsed = guard.started.elapsed();
        let answered = result.as_ref().map_or(Shape::NONE, shape);
        self.metrics.record(&Observation {
            operation: op,
            outcome: Outcome::of(&result),
            elapsed,
            // What the request carried, when it says; otherwise what the
            // answer returned.
            items: carried.or(answered.items),
            cut: answered.cut,
        });
        result
    }

    /// Register types, or with `options.dry_run` report what registering
    /// them would do (recorded as `type_compatibility`).
    pub async fn register_types_with(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<Vec<RegisteredType>, DomainError> {
        let op = if options.dry_run {
            Operation::TypeCompatibility
        } else {
            Operation::RegisterTypes
        };
        let carried = batch.len();
        self.observed(
            op,
            Some(carried),
            self.register_types_with_unobserved(call, batch, options),
            |_| Shape::NONE,
        )
        .await
    }

    /// Register each type of a batch on its own, reporting the refused ones.
    /// Recorded as one `register_types`, a success whatever was refused.
    pub async fn register_types_each(
        &self,
        call: impl Into<Call<'_>>,
        batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions,
    ) -> Result<graph_storage_sdk::models::TypeRegistrationReport, DomainError> {
        let carried = batch.len();
        self.observed(
            Operation::RegisterTypes,
            Some(carried),
            self.register_types_each_unobserved(call, batch, options),
            |_| Shape::NONE,
        )
        .await
    }

    /// One registered type by its GTS id.
    pub async fn get_type(
        &self,
        call: impl Into<Call<'_>>,
        type_id: &GtsTypeId,
    ) -> Result<TypeRecord, DomainError> {
        self.observed(
            Operation::GetType,
            None,
            self.get_type_unobserved(call, type_id),
            |_| Shape::NONE,
        )
        .await
    }

    /// A page of the registered types the query selects; recorded with its rows.
    pub async fn list_types(
        &self,
        call: impl Into<Call<'_>>,
        query: TypeQuery,
    ) -> Result<Page<TypeRecord>, DomainError> {
        self.observed(
            Operation::ListTypes,
            None,
            self.list_types_unobserved(call, query),
            |page| Shape::items(page.items.len()),
        )
        .await
    }

    /// The source namespaces claimed in this tenant, with their owners.
    ///
    /// A read of the ownership boundary, authorized as a type-catalogue read:
    /// it says who may write a namespace, not what is stored under it.
    pub async fn list_source_namespaces(
        &self,
        call: impl Into<Call<'_>>,
    ) -> Result<Vec<SourceNamespaceOwner>, DomainError> {
        self.observed(
            Operation::ListSourceNamespaces,
            None,
            self.list_source_namespaces_unobserved(call),
            |owners| Shape::items(owners.len()),
        )
        .await
    }

    /// Move a namespace to another producer principal.
    ///
    /// Ontology administration, not write: transferring a namespace is
    /// deciding who may speak for a source, which is an administrative act
    /// even though its effect is felt on the write path
    /// (`fr-source-ownership`, DESIGN § Authorization Model).
    pub async fn transfer_source_namespace(
        &self,
        call: impl Into<Call<'_>>,
        namespace: &str,
        owner_principal: &str,
    ) -> Result<SourceNamespaceOwner, DomainError> {
        self.observed(
            Operation::TransferSourceNamespace,
            None,
            self.transfer_source_namespace_unobserved(call, namespace, owner_principal),
            |_| Shape::NONE,
        )
        .await
    }

    /// Ingest a batch; its items are its nodes and edges.
    pub async fn ingest(
        &self,
        call: impl Into<Call<'_>>,
        request: IngestRequest,
    ) -> Result<IngestOutcome, DomainError> {
        let carried = request.nodes.len() + request.edges.len();
        self.observed(
            Operation::Ingest,
            Some(carried),
            self.ingest_unobserved(call, request),
            |_| Shape::NONE,
        )
        .await
    }

    /// Soft-delete a node and its incident edges in one transaction.
    pub async fn delete_node(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
    ) -> Result<DeleteOutcome, DomainError> {
        self.observed(
            Operation::DeleteNode,
            None,
            self.delete_node_unobserved(call, node_key),
            |_| Shape::NONE,
        )
        .await
    }

    /// Remove a node and every edge incident to it for good (gears-rust
    /// #5194). Authorized as `purge`, pinned to one tenant like every write.
    pub async fn purge_node(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
        options: PurgeOptions,
    ) -> Result<PurgeOutcome, DomainError> {
        self.observed(
            Operation::PurgeNode,
            None,
            self.purge_node_unobserved(call, node_key, options),
            |_| Shape::NONE,
        )
        .await
    }

    /// Remove for good every node of the caller's tenant whose payload
    /// carries `attribute = value`, and every edge incident to one, in
    /// batches of `offboarding_batch` nodes, one transaction each.
    pub async fn purge_scope(
        &self,
        call: impl Into<Call<'_>>,
        request: graph_storage_sdk::models::PurgeScopeRequest,
    ) -> Result<graph_storage_sdk::models::PurgeScopeOutcome, DomainError> {
        self.observed(
            Operation::PurgeScope,
            None,
            self.purge_scope_unobserved(call, request),
            |_| Shape::NONE,
        )
        .await
    }

    /// Soft-delete one edge, under `options`' condition if it has one.
    pub async fn delete_edge(
        &self,
        call: impl Into<Call<'_>>,
        edge_key: &EdgeKey,
        options: DeleteEdgeOptions,
    ) -> Result<DeleteOutcome, DomainError> {
        self.observed(
            Operation::DeleteEdge,
            None,
            self.delete_edge_unobserved(call, edge_key, options),
            |_| Shape::NONE,
        )
        .await
    }

    /// Read a node; a cut adjacency is recorded as an `adjacency` cut.
    pub async fn get_node(
        &self,
        call: impl Into<Call<'_>>,
        node_key: &NodeKey,
        adjacency_limit: Option<u32>,
    ) -> Result<NodeView, DomainError> {
        self.observed(
            Operation::GetNode,
            None,
            self.get_node_unobserved(call, node_key, adjacency_limit),
            |view| Shape {
                items: Some(view.adjacency.len() as u64),
                cut: view.adjacency_truncated.then_some(Cut::Adjacency),
            },
        )
        .await
    }

    /// The nodes named by `node_keys`, in the order asked, with the keys no
    /// visible live node holds and the keys the response budget left unread
    /// ([`NodeBatch`]).
    ///
    /// The keys resolve to ids in one read, and the ids hydrate in pieces of
    /// at most 256 that the remaining
    /// `response_max_bytes` is guaranteed to hold at `item_max_bytes` apiece,
    /// so a batch of large nodes is cut at the budget and reports the rest as
    /// unread rather than being read whole and refused. Not one snapshot: a
    /// node deleted between the two reads is reported missing.
    pub async fn get_nodes(
        &self,
        call: impl Into<Call<'_>>,
        node_keys: &[NodeKey],
    ) -> Result<NodeBatch, DomainError> {
        self.observed(
            Operation::GetNodes,
            None,
            self.get_nodes_unobserved(call, node_keys),
            |batch| Shape {
                items: Some(batch.nodes.len() as u64),
                cut: (!batch.unread.is_empty())
                    .then_some(Cut::Traversal(TruncationReason::ResponseBytes)),
            },
        )
        .await
    }

    /// One edge with its payload and envelope.
    ///
    /// Authorized as a node read: the authorization table gives edges no
    /// resource of their own -- an edge is reachable through its endpoints
    /// (DESIGN § Authorization Model), and the store refuses one whose
    /// endpoints the scope does not admit.
    pub async fn get_edge(
        &self,
        call: impl Into<Call<'_>>,
        edge_key: &EdgeKey,
    ) -> Result<EdgeView, DomainError> {
        self.observed(
            Operation::GetEdge,
            None,
            self.get_edge_unobserved(call, edge_key),
            |_| Shape::NONE,
        )
        .await
    }

    /// One page of the edges incident to a node, both endpoints visible.
    ///
    /// The page is `request.limit` edges at most, by default and at most
    /// `edge_list_max_page`; the cursor is bound to the node, the direction
    /// and the filters, and refused under any other.
    pub async fn list_node_edges(
        &self,
        call: impl Into<Call<'_>>,
        request: NodeEdgesRequest,
    ) -> Result<Page<EdgeView>, DomainError> {
        self.observed(
            Operation::ListNodeEdges,
            None,
            self.list_node_edges_unobserved(call, request),
            |page| Shape::items(page.items.len()),
        )
        .await
    }

    /// One page of the edges whose both endpoints are among the named nodes;
    /// recorded with its edges.
    pub async fn list_edges_among(
        &self,
        call: impl Into<Call<'_>>,
        request: EdgesAmongRequest,
    ) -> Result<Page<EdgeRef>, DomainError> {
        self.observed(
            Operation::ListEdgesAmong,
            None,
            self.list_edges_among_unobserved(call, request),
            |page| Shape::items(page.items.len()),
        )
        .await
    }

    /// A page of the tabular projection over declared `index` paths; recorded
    /// with its rows.
    pub async fn project_nodes(
        &self,
        call: impl Into<Call<'_>>,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<toolkit_odata::Page<NodeRow>, DomainError> {
        self.observed(
            Operation::ProjectNodes,
            None,
            self.project_nodes_unobserved(call, type_patterns, query),
            |page| Shape::items(page.items.len()),
        )
        .await
    }

    /// How many nodes `project_nodes` lists for the same `type_patterns` and
    /// `$filter`, across all its pages; exact up to `projection_count_max`.
    pub async fn count_nodes(
        &self,
        call: impl Into<Call<'_>>,
        type_patterns: &[String],
        query: toolkit_odata::ODataQuery,
    ) -> Result<NodeCount, DomainError> {
        self.observed(
            Operation::CountNodes,
            None,
            self.count_nodes_unobserved(call, type_patterns, query),
            |_| Shape::NONE,
        )
        .await
    }

    /// Lexical, vector or hybrid search; recorded with its hits and any cut.
    pub async fn search(
        &self,
        call: impl Into<Call<'_>>,
        request: SearchRequest,
    ) -> Result<SearchResponse, DomainError> {
        self.observed(
            Operation::Search,
            None,
            self.search_unobserved(call, request),
            |response| Shape {
                items: Some(response.hits.len() as u64),
                cut: response.truncated.map(Cut::Traversal),
            },
        )
        .await
    }

    /// The tenant's current graph revision.
    pub async fn revision(&self, call: impl Into<Call<'_>>) -> Result<GraphRevision, DomainError> {
        self.observed(
            Operation::Revision,
            None,
            self.revision_unobserved(call),
            |_| Shape::NONE,
        )
        .await
    }

    /// A bounded walk from seeds; recorded with the nodes it reached and the
    /// reason it was cut, if it was.
    pub async fn traverse(
        &self,
        call: impl Into<Call<'_>>,
        request: TraverseRequest,
    ) -> Result<TraversalResponse, DomainError> {
        self.observed(
            Operation::Traverse,
            None,
            self.traverse_unobserved(call, request),
            Shape::walk,
        )
        .await
    }

    /// The edges of [`Self::traverse`]'s walk, with the nodes left unread;
    /// recorded with its edges.
    pub async fn traverse_edges(
        &self,
        call: impl Into<Call<'_>>,
        request: TraverseRequest,
    ) -> Result<EdgeTraversalResponse, DomainError> {
        self.observed(
            Operation::TraverseEdges,
            None,
            self.traverse_edges_unobserved(call, request),
            |response| Shape {
                items: Some(response.edges.len() as u64),
                cut: response.truncated.map(Cut::Traversal),
            },
        )
        .await
    }

    /// The bounded neighbourhood of one root; recorded like `traverse`.
    pub async fn neighborhood(
        &self,
        call: impl Into<Call<'_>>,
        request: NeighborhoodRequest,
    ) -> Result<TraversalResponse, DomainError> {
        self.observed(
            Operation::Neighborhood,
            None,
            self.neighborhood_unobserved(call, request),
            Shape::walk,
        )
        .await
    }
}
