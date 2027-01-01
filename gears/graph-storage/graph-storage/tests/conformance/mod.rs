#![allow(clippy::expect_used, clippy::unwrap_used)]

//! The `GraphStoreV1` conformance suite.
//!
//! Per ADR-0001 point 5 the *suite* is the deliverable, not the trait: a
//! contract term nobody checks is a comment. Every case here runs against
//! **both** implementations — the built-in `PostgreSQL` store and the in-memory
//! fake — so a change only one of them can satisfy fails rather than passes
//! quietly. That is also why the fake exists at all.
//!
//! The five obligations, in the order DESIGN § 3.3 lists them, and what this
//! suite does about each:
//!
//! 1. batch atomicity across nodes, edges and the idempotency record —
//!    asserted;
//! 2. single-writer serialization per scope identity — asserted by
//!    `two_replacements_of_one_scope_serialize`, which races two replacements
//!    of one scope on a multi-threaded runtime. It was listed here as *not*
//!    asserted for as long as it was unmet: writing the case found the fence
//!    was a read-decide-write and let the loser's lower generation win;
//! 3. monotonic generation fencing under that serialization — asserted;
//! 4. a node with a live incident edge is never removed alone — asserted;
//! 5. one snapshot across every arm of one read — asserted on the fake, which
//!    honours it, and asserted as *declined* on the built-in store, which
//!    does not (see `the_built_in_store_declines_the_snapshot_obligation`).

use std::time::Duration;

use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
use graph_storage::infra::embedding::fake::FakeEmbeddingProvider;
use std::collections::BTreeMap;

use graph_storage_sdk::models::{
    DeleteRequest, Direction, EdgeSpec, HopBudget, IngestOptions, IngestRequest, ItemFamily,
    NodeId, NodeSpec, ProjectionRequest, PurgeOptions, ReadSnapshot, RemainingBudget, ReplaceScope,
    SearchMode, SearchRequest, Subject, TypeRegistration,
};
use graph_storage_sdk::plugin_api::{
    EmbeddingPlan, ExpandRequest, GraphEngineV1, GraphStoreError, GraphStoreV1, StoreCtx,
};
use tokio_util::sync::CancellationToken;
use toolkit_security::AccessScope;
use uuid::Uuid;

/// Producer types the suite registers on top of the base ontology.
pub const OWNED: &str = "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.thing.v1~";
/// An edge type that admits only owned nodes at either end — the constraint
/// that gives the endpoint check something to refuse.
pub const OWNED_ONLY: &str =
    "gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~acme.gs._.owned_link.v1~";
pub const OWNED_FAMILY: &str = "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~";
/// A node type from a different family, which `OWNED_ONLY` must refuse.
pub const REFERENCE: &str =
    "gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~acme.gs._.mirror.v1~";
pub const LINK: &str = "gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~acme.gs._.link.v1~";
/// An analysis edge: a conclusion, which a re-import must never remove.
pub const ANALYSIS: &str =
    "gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~acme.gs._.introduced_by.v1~";

/// Ingest through the real Embedding Coordinator, as the domain service does.
///
/// The suite calls this rather than `GraphStoreV1::ingest` directly so every
/// case exercises the composed-and-embedded path: the store's vector
/// bookkeeping is then covered by cases that were never written about vectors
/// at all, which is exactly where a divergence between two implementations
/// hides.
pub async fn ingest_batch(
    store: &(impl GraphStoreV1 + ?Sized),
    ctx: &StoreCtx<'_>,
    request: IngestRequest,
) -> Result<graph_storage_sdk::models::IngestOutcome, GraphStoreError> {
    let plan = plan_for(store, ctx, &request).await;
    store.ingest(ctx, request, plan).await
}

/// The provider every conformance run uses: deterministic, so a document's
/// own text retrieves it at distance zero on either implementation.
pub fn provider() -> std::sync::Arc<dyn graph_storage_sdk::plugin_api::EmbeddingProviderV1> {
    std::sync::Arc::new(FakeEmbeddingProvider::new(DIMENSION))
}

pub fn coordinator() -> EmbeddingCoordinator {
    EmbeddingCoordinator::new(provider(), SpaceState::Active { epoch: EPOCH }, 8 * 1024)
}

/// Vector width the suite runs under. Not a free choice: the built-in store's
/// column is `VECTOR(n)` for the width the schema was migrated with, and it
/// refuses anything else. The fake accepts any width, so a suite that picked
/// its own would pass there and fail on the first real server.
pub const DIMENSION: u32 = graph_storage::infra::store::ingest::migrated_embedding_dimension();

/// The epoch the suite writes and reads under. Arbitrary but non-default on
/// purpose: a store that ignored the plan and stamped, say, 1 would still
/// satisfy a suite that used 1.
pub const EPOCH: i64 = 42;

async fn plan_for(
    store: &(impl GraphStoreV1 + ?Sized),
    ctx: &StoreCtx<'_>,
    request: &IngestRequest,
) -> EmbeddingPlan {
    // The type records, resolved as the domain service resolves them, and read
    // through the same shared function: two copies of this is how the
    // service's own wiring came to be covered by nothing.
    let mut records: std::collections::BTreeMap<String, graph_storage_sdk::models::TypeRecord> =
        std::collections::BTreeMap::new();
    for node in &request.nodes {
        if !records.contains_key(&node.type_id)
            && let Ok(record) = store.get_type(ctx, &node.type_id).await
        {
            records.insert(node.type_id.clone(), record);
        }
    }
    plan_with(store, ctx, request, &coordinator()).await
}

/// `plan_for` with a caller-supplied coordinator, so a case can watch what its
/// provider is asked to embed.
async fn plan_with(
    store: &(impl GraphStoreV1 + ?Sized),
    ctx: &StoreCtx<'_>,
    request: &IngestRequest,
    coordinator: &EmbeddingCoordinator,
) -> EmbeddingPlan {
    let mut records: std::collections::BTreeMap<String, graph_storage_sdk::models::TypeRecord> =
        std::collections::BTreeMap::new();
    for node in &request.nodes {
        if !records.contains_key(&node.type_id)
            && let Ok(record) = store.get_type(ctx, &node.type_id).await
        {
            records.insert(node.type_id.clone(), record);
        }
    }
    // What the store already holds, read as the domain service reads it, so
    // the skip decision is exercised against both implementations.
    let keys: Vec<String> = request.nodes.iter().map(|n| n.node_key.clone()).collect();
    let current = store
        .embedding_state(ctx, &keys)
        .await
        .expect("embedding state is readable");
    let nodes = coordinator
        .plan(
            &request.nodes,
            request.options.embed.unwrap_or(true),
            |node| graph_storage::domain::embedding::declared_paths(&records, node),
            &current,
            RemainingBudget::starting_now(Duration::from_secs(30)),
            CancellationToken::new(),
        )
        .await
        .expect("the deterministic provider always embeds");
    EmbeddingPlan {
        epoch: Some(EPOCH),
        nodes,
    }
}

/// The deterministic provider, counting what it is asked to embed.
pub struct CountingProvider {
    inner: FakeEmbeddingProvider,
    calls: std::sync::Mutex<Vec<Vec<String>>>,
}

impl CountingProvider {
    pub fn new() -> Self {
        Self {
            inner: FakeEmbeddingProvider::new(DIMENSION),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Every batch of inputs the provider was handed, in order.
    pub fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Default for CountingProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl graph_storage_sdk::plugin_api::EmbeddingProviderV1 for CountingProvider {
    fn embedding_space(&self) -> &graph_storage_sdk::models::EmbeddingSpaceId {
        self.inner.embedding_space()
    }

    fn dimension(&self) -> u32 {
        self.inner.dimension()
    }

    async fn embed(
        &self,
        req: graph_storage_sdk::plugin_api::EmbedRequest,
    ) -> Result<
        graph_storage_sdk::plugin_api::EmbedResponse,
        graph_storage_sdk::plugin_api::EmbeddingProviderError,
    > {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(req.inputs.clone());
        }
        self.inner.embed(req).await
    }

    async fn health(&self) -> Result<(), graph_storage_sdk::plugin_api::EmbeddingProviderError> {
        self.inner.health().await
    }
}

/// A re-ingest embeds only what changed. The first batch embeds every
/// node; an identical second batch reaches the provider with nothing; a third
/// batch that changes one node's text embeds that node alone — and the
/// untouched node still ranks, because the store preserved its vector.
///
/// Asserted through the store's own `embedding_state`, so a store that
/// reported the wrong hash or epoch would show up here as extra provider
/// calls rather than as a silently slower sync.
pub async fn an_unchanged_re_ingest_embeds_nothing(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    let provider = std::sync::Arc::new(CountingProvider::new());
    let coordinator = EmbeddingCoordinator::new(
        std::sync::Arc::clone(&provider)
            as std::sync::Arc<dyn graph_storage_sdk::plugin_api::EmbeddingProviderV1>,
        SpaceState::Active { epoch: EPOCH },
        8 * 1024,
    );
    let run = |nodes: Vec<NodeSpec>| async {
        let request = batch(nodes, Vec::new());
        let plan = plan_with(store, &ctx, &request, &coordinator).await;
        store
            .ingest(&ctx, request, plan)
            .await
            .expect("the batch commits")
    };

    let first = run(vec![
        summarized("same", "Same", "text that stays"),
        summarized("moves", "Moves", "text before the change"),
    ])
    .await;
    assert_eq!(first.counts.nodes_inserted, 2);
    assert_eq!(provider.calls().len(), 1, "one call for the first batch");
    assert_eq!(provider.calls()[0].len(), 2, "both nodes embedded");

    let second = run(vec![
        summarized("same", "Same", "text that stays"),
        summarized("moves", "Moves", "text before the change"),
    ])
    .await;
    assert_eq!(
        second.counts.nodes_unchanged, 2,
        "an identical batch converges"
    );
    assert_eq!(
        provider.calls().len(),
        1,
        "an unchanged batch must not reach the provider: {:?}",
        provider.calls()
    );

    let third = run(vec![
        summarized("same", "Same", "text that stays"),
        summarized("moves", "Moves", "text after the change"),
    ])
    .await;
    assert_eq!(third.counts.nodes_updated, 1);
    assert_eq!(third.counts.nodes_unchanged, 1);
    let calls = provider.calls();
    assert_eq!(calls.len(), 2, "only the changed node embeds: {calls:?}");
    assert_eq!(calls[1].len(), 1, "one input, not the batch: {calls:?}");
    assert!(
        calls[1][0].contains("text after the change"),
        "the changed text is what embeds: {calls:?}"
    );

    // The preserved vector still ranks, and the new one describes the new text.
    let hits = search_vector(store, &ctx, "Same text that stays", EPOCH).await;
    assert_eq!(hits.first().map(String::as_str), Some("same"), "{hits:?}");
    let hits = search_vector(store, &ctx, "Moves text after the change", EPOCH).await;
    assert_eq!(hits.first().map(String::as_str), Some("moves"), "{hits:?}");
}

/// The registration batch every case starts from: the base ontology plus one
/// producer node type and one producer edge type.
pub fn ontology_batch() -> Vec<TypeRegistration> {
    let mut batch: Vec<TypeRegistration> = graph_storage::domain::ontology::BASE_SCHEMAS
        .iter()
        .map(|(type_id, raw)| TypeRegistration {
            type_id: (*type_id).to_owned(),
            schema: serde_json::from_str(raw).expect("base schema parses"),
        })
        .collect();

    batch.push(TypeRegistration {
        type_id: OWNED.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{OWNED}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": {
                "full_text_search": ["/name"],
                "vector_search": ["/payload/summary"]
            },
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" }
            ]
        }),
    });
    batch.push(TypeRegistration {
        type_id: LINK.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{LINK}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~" }
            ]
        }),
    });
    batch
}

pub fn node(key: &str, name: &str) -> NodeSpec {
    NodeSpec {
        node_key: key.to_owned(),
        type_id: OWNED.to_owned(),
        name: Some(name.to_owned()),
        ..NodeSpec::default()
    }
}

pub fn edge(src: &str, dst: &str) -> EdgeSpec {
    EdgeSpec {
        type_id: LINK.to_owned(),
        src_node_key: src.to_owned(),
        dst_node_key: dst.to_owned(),
        ..EdgeSpec::default()
    }
}

pub fn batch_of(nodes: Vec<NodeSpec>, edges: Vec<EdgeSpec>) -> IngestRequest {
    batch(nodes, edges)
}

pub fn batch(nodes: Vec<NodeSpec>, edges: Vec<EdgeSpec>) -> IngestRequest {
    IngestRequest {
        nodes,
        edges,
        options: IngestOptions::default(),
        replace_scope: None,
        idempotency_key: None,
    }
}

/// The subject every obligation writes as, unless it deliberately writes as
/// someone else. Fixed rather than random so an envelope assertion can name
/// the value it expects.
pub const WRITER: Uuid = uuid::uuid!("11111111-1111-1111-1111-111111111111");

/// The subject type that subject carries, so the optional half of the pair is
/// exercised rather than left `None` on every path.
pub const WRITER_TYPE: &str = "gts.cf.core.security.subject_user.v1~";

#[must_use]
pub fn writer() -> Subject {
    Subject {
        subject_id: WRITER,
        subject_type: Some(WRITER_TYPE.to_owned()),
    }
}

/// Build a per-call context. Tests own the scope explicitly so an assertion
/// about isolation is an assertion about the store, not about a PDP.
pub fn ctx<'a>(
    tenant: Uuid,
    scope: &'a AccessScope,
    snapshot: Option<&'a ReadSnapshot>,
) -> StoreCtx<'a> {
    ctx_as(tenant, scope, snapshot, writer())
}

/// The same, writing as a named subject -- what an envelope obligation needs
/// to tell one writer's mark from another's.
pub fn ctx_as<'a>(
    tenant: Uuid,
    scope: &'a AccessScope,
    snapshot: Option<&'a ReadSnapshot>,
    subject: Subject,
) -> StoreCtx<'a> {
    StoreCtx {
        tenant,
        scope,
        subject,
        snapshot,
        budget: RemainingBudget::starting_now(Duration::from_secs(30)),
        cancel: CancellationToken::new(),
    }
}

// ---------------------------------------------------------------------------
// The obligations
// ---------------------------------------------------------------------------

/// Obligation 1. A batch that fails partway leaves no node, no edge and no
/// idempotency record — the failure is injected by an edge naming a type that
/// is not registered, *after* several valid nodes.
pub async fn batch_atomicity(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let before = store.revision(&ctx).await.expect("revision reads");

    let mut doomed = batch(
        vec![node("atomic-1", "one"), node("atomic-2", "two")],
        vec![edge("atomic-1", "atomic-2")],
    );
    "gts.acme.unregistered._.nope.v1~".clone_into(&mut doomed.edges[0].type_id);
    doomed.idempotency_key = Some("atomic-key".to_owned());

    let error = ingest_batch(store, &ctx, doomed)
        .await
        .expect_err("an unregistered edge type must fail the batch");
    assert!(
        matches!(error, GraphStoreError::Validation { .. }),
        "expected a validation failure, got {error}"
    );

    // Nothing from the batch survived — not the nodes that were valid, and
    // not the receipt, which would otherwise make the retry a replay of a
    // batch that never committed.
    for key in ["atomic-1", "atomic-2"] {
        let found = store.get_node(&ctx, &key.to_owned(), 10).await;
        assert!(
            matches!(found, Err(GraphStoreError::NotFound)),
            "`{key}` must not exist after a failed batch"
        );
    }
    let after = store.revision(&ctx).await.expect("revision reads");
    assert_eq!(before, after, "a failed batch must not move the revision");

    let retry = {
        let mut request = batch(vec![node("atomic-1", "one")], Vec::new());
        request.idempotency_key = Some("atomic-key".to_owned());
        request
    };
    let outcome = ingest_batch(store, &ctx, retry)
        .await
        .expect("the retry commits");
    assert!(
        !outcome.replayed,
        "the failed batch must not have left a receipt to replay"
    );
}

/// Obligation 3. An older source generation is rejected; an equal generation
/// with different content conflicts; an equal generation with identical
/// content is a replay.
pub async fn generation_fencing(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let replace = |generation: i64, name: &str| IngestRequest {
        nodes: vec![node("fenced", name)],
        replace_scope: Some(ReplaceScope {
            attribute: "repository".to_owned(),
            value: "acme/thing".to_owned(),
            generation,
        }),
        ..IngestRequest::default()
    };

    ingest_batch(store, &ctx, replace(5, "at five"))
        .await
        .expect("generation 5 commits");

    let stale = ingest_batch(store, &ctx, replace(4, "at four"))
        .await
        .expect_err("an older generation must be refused");
    assert!(
        matches!(
            stale,
            GraphStoreError::StaleGeneration {
                recorded: 5,
                offered: 4
            }
        ),
        "expected stale-generation fencing, got {stale}"
    );

    let divergent = ingest_batch(store, &ctx, replace(5, "different at five"))
        .await
        .expect_err("an equal generation with different content must conflict");
    assert!(
        matches!(divergent, GraphStoreError::Conflict { .. }),
        "expected a conflict, got {divergent}"
    );

    ingest_batch(store, &ctx, replace(6, "at six"))
        .await
        .expect("a newer generation commits");
}

/// Obligation 4. Deleting a node tombstones its incident edges in the same
/// transaction — a node never disappears while an edge still points at it.
pub async fn no_orphan_edges(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("orphan-a", "a"), node("orphan-b", "b")],
            vec![edge("orphan-a", "orphan-b")],
        ),
    )
    .await
    .expect("the batch commits");

    let outcome = store
        .soft_delete(&ctx, DeleteRequest::Node("orphan-a".to_owned()))
        .await
        .expect("the delete succeeds");
    assert_eq!(outcome.tombstoned_nodes, 1);
    assert_eq!(
        outcome.tombstoned_edges, 1,
        "the incident edge must be tombstoned with its node"
    );

    // The surviving endpoint no longer reports the edge.
    let survivor = store
        .get_node(&ctx, &"orphan-b".to_owned(), 10)
        .await
        .expect("the other endpoint still exists");
    assert!(
        survivor.adjacency.is_empty(),
        "a tombstoned edge must not appear in adjacency: {:?}",
        survivor.adjacency
    );
}

/// The revision a fresh tenant reports agrees with the one its first write
/// records: an epoch of zero on the read side would make every receipt read as
/// belonging to a previous epoch, and therefore expired, from the first retry.
pub async fn a_fresh_tenant_reports_a_usable_revision(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    let before = store.revision(&ctx).await.expect("revision reads");
    assert_eq!(before.revision, 0, "a fresh tenant has committed nothing");
    assert!(
        before.source_epoch > 0,
        "the epoch must be a real timeline identifier, not a default zero"
    );

    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    let outcome = ingest_batch(store, &ctx, batch(vec![node("first", "first")], Vec::new()))
        .await
        .expect("the batch commits");
    assert_eq!(
        outcome.revision.source_epoch, before.source_epoch,
        "the write path and the read path must agree on the epoch"
    );
    assert_eq!(outcome.revision.revision, before.revision + 1);
}

/// Idempotency: a recorded key replays without touching state, and the same
/// key with different content is refused rather than silently re-executed.
pub async fn idempotency(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let request = || {
        let mut request = batch(vec![node("idem-1", "one")], Vec::new());
        request.idempotency_key = Some("idem-key".to_owned());
        request
    };

    let first = ingest_batch(store, &ctx, request())
        .await
        .expect("first commits");
    assert!(!first.replayed);
    assert_eq!(first.counts.nodes_inserted, 1);

    let second = ingest_batch(store, &ctx, request())
        .await
        .expect("retry replays");
    assert!(second.replayed, "a recorded key must replay");
    assert_eq!(
        second.revision, first.revision,
        "a replay reports the revision the original committed"
    );

    let mut divergent = batch(vec![node("idem-1", "different")], Vec::new());
    divergent.idempotency_key = Some("idem-key".to_owned());
    let error = ingest_batch(store, &ctx, divergent)
        .await
        .expect_err("the same key with different content must be refused");
    assert!(
        matches!(error, GraphStoreError::IdempotencyMismatch),
        "expected an idempotency mismatch, got {error}"
    );
}

/// The other half of the idempotency contract: without a key there is no
/// contract.
///
/// The key is optional, and an ingest that omits it reads no receipt and
/// writes none, so a retry is a fresh logical request. This pins that, because
/// the documentation used to read as though every ingest were protected.
///
/// It also pins why the gap is easy to miss: an *identical* keyless retry
/// still converges, because convergence is a property of the write path rather
/// than of the receipt. So the retry looks harmless here and the missing
/// protection shows only where a re-run is not naturally convergent -- a batch
/// that replaces a scope removes what it does not re-declare, and running that
/// twice is not running it once.
pub async fn a_keyless_retry_is_a_new_request(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let request = || {
        let request = batch(vec![node("keyless-1", "one")], Vec::new());
        assert!(
            request.idempotency_key.is_none(),
            "this case is about the absence of a key"
        );
        request
    };

    let first = ingest_batch(store, &ctx, request())
        .await
        .expect("first commits");
    assert!(!first.replayed);
    assert_eq!(first.counts.nodes_inserted, 1);

    let second = ingest_batch(store, &ctx, request())
        .await
        .expect("the retry is accepted");
    assert!(
        !second.replayed,
        "without a key there is no receipt to replay: the write path runs again"
    );
    assert_eq!(
        second.revision, first.revision,
        "and yet an identical batch still converges -- the revision does not \
         advance, which is what makes the missing protection easy to miss"
    );
}

/// Convergence: re-ingesting an identical batch changes nothing, and the
/// revision advances **if and only if** stored state actually changed.
pub async fn convergent_replay(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let request = || {
        batch(
            vec![node("conv-a", "a"), node("conv-b", "b")],
            vec![edge("conv-a", "conv-b")],
        )
    };

    let first = ingest_batch(store, &ctx, request())
        .await
        .expect("first commits");
    assert_eq!(first.counts.nodes_inserted, 2);
    assert_eq!(first.counts.edges_inserted, 1);

    let second = ingest_batch(store, &ctx, request())
        .await
        .expect("second commits");
    assert_eq!(second.counts.nodes_unchanged, 2, "nothing changed");
    assert_eq!(second.counts.edges_unchanged, 1);
    assert_eq!(
        second.revision, first.revision,
        "a convergent replay must not move the revision"
    );
}

/// An edge type constrains what its endpoints may be, and the constraint is
/// enforced where DESIGN says it is: inside the ingest transaction.
///
/// `fr-type-constraints` and PRD § 9 both name this rejection. The constraint
/// is a GTS *pattern*, resolved by the platform matcher — a base identifier
/// admits every type derived from it, which is why the default
/// (`…node.v1~`) constrains nothing, and a family identifier admits only its
/// own descendants, which is what gives the check teeth.
pub async fn endpoint_constraints_are_enforced(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    let mut batch = ontology_batch();
    batch.push(TypeRegistration {
        type_id: OWNED_ONLY.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{OWNED_ONLY}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": { "src_types": [OWNED_FAMILY], "dst_types": [OWNED_FAMILY] },
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~" }]
        }),
    });
    batch.push(TypeRegistration {
        type_id: REFERENCE.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{REFERENCE}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~" }]
        }),
    });
    store
        .register_types(&ctx, batch)
        .await
        .expect("ontology registers");

    let mirror = NodeSpec {
        node_key: "sys:repo:42".to_owned(),
        type_id: REFERENCE.to_owned(),
        payload: Some(serde_json::json!({
            "source": { "system": "sys", "kind": "repo", "native_id": "42" }
        })),
        ..NodeSpec::default()
    };
    ingest_batch(
        store,
        &ctx,
        batch_of(vec![node("owned-1", "one"), mirror], Vec::new()),
    )
    .await
    .expect("both nodes commit");

    // Owned -> owned is admitted.
    ingest_batch(
        store,
        &ctx,
        batch_of(
            Vec::new(),
            vec![EdgeSpec {
                type_id: OWNED_ONLY.to_owned(),
                src_node_key: "owned-1".to_owned(),
                dst_node_key: "owned-1".to_owned(),
                ..EdgeSpec::default()
            }],
        ),
    )
    .await
    .expect("an edge between admitted endpoints commits");

    // Owned -> reference is not.
    let error = ingest_batch(
        store,
        &ctx,
        batch_of(
            Vec::new(),
            vec![EdgeSpec {
                type_id: OWNED_ONLY.to_owned(),
                src_node_key: "owned-1".to_owned(),
                dst_node_key: "sys:repo:42".to_owned(),
                ..EdgeSpec::default()
            }],
        ),
    )
    .await
    .expect_err("an endpoint the edge type does not admit must be refused");

    let GraphStoreError::Validation { items } = error else {
        panic!("expected a per-item validation failure, got {error}");
    };
    let item = items.first().expect("one item error");
    assert_eq!(item.pointer.as_deref(), Some("/dst_node_key"));
    assert!(
        item.message.contains("does not admit"),
        "the error names what was refused: {}",
        item.message
    );
}

/// A phantom endpoint is admitted at edge time and checked when it becomes
/// concrete — the Phantom Materialization Contract, rule 3.
///
/// An edge may name a node the producer has not sent yet; the store stands a
/// phantom in its place. A phantom has no concrete type, so the endpoint
/// constraint cannot be evaluated then — which is exactly why materialization
/// must evaluate it, or the constraint would be trivially evadable by sending
/// the edge first.
pub async fn materializing_a_phantom_revalidates_its_edges(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    let mut batch = ontology_batch();
    batch.push(TypeRegistration {
        type_id: OWNED_ONLY.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{OWNED_ONLY}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": { "src_types": [OWNED_FAMILY], "dst_types": [OWNED_FAMILY] },
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~" }]
        }),
    });
    batch.push(TypeRegistration {
        type_id: REFERENCE.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{REFERENCE}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{
                "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~"
            }]
        }),
    });
    store
        .register_types(&ctx, batch)
        .await
        .expect("ontology registers");

    // The destination does not exist yet: a phantom stands in, and the edge
    // commits because a phantom carries no type to check.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_of(
            vec![node("owned-1", "one")],
            vec![EdgeSpec {
                type_id: OWNED_ONLY.to_owned(),
                src_node_key: "owned-1".to_owned(),
                dst_node_key: "sys:repo:9".to_owned(),
                ..EdgeSpec::default()
            }],
        ),
    )
    .await
    .expect("an edge to an absent node stands up a phantom");
    assert_eq!(
        outcome.counts.phantoms_created, 1,
        "the absent endpoint became a phantom"
    );

    // Materializing it as a type the edge does not admit is refused: the check
    // deferred at edge time comes due here.
    let error = ingest_batch(
        store,
        &ctx,
        batch_of(
            vec![NodeSpec {
                node_key: "sys:repo:9".to_owned(),
                type_id: REFERENCE.to_owned(),
                payload: Some(serde_json::json!({
                    "source": { "system": "sys", "kind": "repo", "native_id": "9" }
                })),
                ..NodeSpec::default()
            }],
            Vec::new(),
        ),
    )
    .await
    .expect_err("materialization must revalidate the edges the phantom accumulated");
    let GraphStoreError::Validation { items } = error else {
        panic!("expected a per-item validation failure, got {error}");
    };
    let item = items.first().expect("one item error");
    assert_eq!(item.family, ItemFamily::Node);
    // The reference-node identity rule would refuse a wrong key here too, and
    // it is a node-family violation just the same. Name the edge, or this case
    // passes without the revalidation ever running — the key above satisfies
    // the identity rule precisely so that it cannot.
    assert!(
        item.message.contains("would leave edge"),
        "the refusal must come from the incident edge: {}",
        item.message
    );

    // Materializing it as an admitted type is accepted.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_of(vec![node("sys:repo:9", "late")], Vec::new()),
    )
    .await
    .expect("an admitted concrete type materializes the phantom");
    assert_eq!(
        outcome.counts.phantoms_materialized, 1,
        "the phantom became concrete"
    );
}

/// Tenancy: two tenants owning the same node key see only their own row, and
/// neither can reach the other's through any read path.
pub async fn tenant_isolation(store: &dyn GraphStoreV1, one: Uuid, two: Uuid) {
    let scope_one = AccessScope::for_tenant(one);
    let scope_two = AccessScope::for_tenant(two);

    for (tenant, scope, name) in [
        (one, &scope_one, "tenant one"),
        (two, &scope_two, "tenant two"),
    ] {
        let ctx = self::ctx(tenant, scope, None);
        store
            .register_types(&ctx, ontology_batch())
            .await
            .expect("ontology registers");
        ingest_batch(
            store,
            &ctx,
            batch(vec![node("colliding-key", name)], Vec::new()),
        )
        .await
        .expect("the batch commits");
    }

    // The colliding key is the trap: a leak shows up as the *other* tenant's
    // name, which a "did I get a row back" assertion would not catch.
    let view_one = store
        .get_node(
            &self::ctx(one, &scope_one, None),
            &"colliding-key".to_owned(),
            10,
        )
        .await
        .expect("tenant one sees its node");
    assert_eq!(view_one.name.as_deref(), Some("tenant one"));

    let view_two = store
        .get_node(
            &self::ctx(two, &scope_two, None),
            &"colliding-key".to_owned(),
            10,
        )
        .await
        .expect("tenant two sees its node");
    assert_eq!(view_two.name.as_deref(), Some("tenant two"));

    // A projection under one tenant returns exactly one row for that key.
    let page = store
        .project_table(
            &self::ctx(one, &scope_one, None),
            ProjectionRequest::default(),
        )
        .await
        .expect("projection succeeds");
    let matching = page
        .items
        .iter()
        .filter(|row| row.node_key == "colliding-key")
        .count();
    assert_eq!(matching, 1, "one tenant, one row: {:?}", page.items);
}

/// Tombstone visibility: a deleted node is absent from every read path, and
/// its key cannot be reused before a purge.
pub async fn tombstones_are_invisible(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(store, &ctx, batch(vec![node("gone", "here")], Vec::new()))
        .await
        .expect("the batch commits");
    store
        .soft_delete(&ctx, DeleteRequest::Node("gone".to_owned()))
        .await
        .expect("the delete succeeds");

    assert!(
        matches!(
            store.get_node(&ctx, &"gone".to_owned(), 10).await,
            Err(GraphStoreError::NotFound)
        ),
        "a tombstoned node must read as absent"
    );
    assert!(
        store
            .resolve_node_ids(&ctx, &["gone".to_owned()])
            .await
            .expect("resolution succeeds")
            .is_empty(),
        "a tombstoned node must not resolve"
    );
    let page = store
        .project_table(&ctx, ProjectionRequest::default())
        .await
        .expect("projection succeeds");
    assert!(
        !page.items.iter().any(|row| row.node_key == "gone"),
        "a tombstoned node must not appear in a projection"
    );

    let error = ingest_batch(store, &ctx, batch(vec![node("gone", "back")], Vec::new()))
        .await
        .expect_err("a tombstoned key is not reusable before purge");
    assert!(
        matches!(&error, GraphStoreError::NodeKeyTombstoned { node_key, .. } if node_key == "gone"),
        "expected the tombstoned key, got {error}"
    );
}

/// Anti-enumeration: an unauthorized read is indistinguishable from a
/// nonexistent one — both answer `NotFound`, never `PermissionDenied`.
pub async fn denied_is_indistinguishable_from_absent(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(vec![node("private", "secret")], Vec::new()),
    )
    .await
    .expect("the batch commits");

    let denied = AccessScope::deny_all();
    let denied_ctx = self::ctx(tenant, &denied, None);

    let existing = store.get_node(&denied_ctx, &"private".to_owned(), 10).await;
    let absent = store
        .get_node(&denied_ctx, &"never-existed".to_owned(), 10)
        .await;
    assert!(
        matches!(existing, Err(GraphStoreError::NotFound))
            && matches!(absent, Err(GraphStoreError::NotFound)),
        "a denied row and an absent row must answer identically"
    );
}

/// Search scoping: the arms apply the scope inside the statement, so a denied
/// caller ranks nothing rather than ranking and then filtering.
pub async fn search_is_scoped(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(vec![node("searchable", "findable thing")], Vec::new()),
    )
    .await
    .expect("the batch commits");

    let request = || SearchRequest {
        mode: SearchMode::Lexical,
        query: Some("findable".to_owned()),
        arm_limit: 10,
        limit: 10,
        type_patterns: Vec::new(),
    };

    let hits = store
        .search(&ctx, request(), None)
        .await
        .expect("search succeeds");
    assert!(
        hits.hits.iter().any(|hit| hit.node_key == "searchable"),
        "the node must be findable by its own name: {:?}",
        hits.hits
    );

    let denied = AccessScope::deny_all();
    let denied_hits = store
        .search(&self::ctx(tenant, &denied, None), request(), None)
        .await
        .expect("search succeeds under a denying scope");
    assert!(
        denied_hits.hits.is_empty(),
        "a denying scope must rank nothing: {:?}",
        denied_hits.hits
    );
}

// ---------------------------------------------------------------------------
// Vector search
// ---------------------------------------------------------------------------

/// Query the vector arm the way the domain service does: embed the text with
/// the same provider ingest used, and rank only the active epoch.
pub async fn search_vector(
    store: &(impl GraphStoreV1 + ?Sized),
    ctx: &StoreCtx<'_>,
    text: &str,
    epoch: i64,
) -> Vec<String> {
    let query_vector = coordinator()
        .embed_query(
            text,
            RemainingBudget::starting_now(Duration::from_secs(30)),
            CancellationToken::new(),
        )
        .await
        .expect("the deterministic provider always embeds");
    store
        .search(
            ctx,
            SearchRequest {
                mode: SearchMode::Vector,
                query: Some(text.to_owned()),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
            Some(graph_storage_sdk::plugin_api::VectorArm {
                query_vector,
                epoch,
            }),
        )
        .await
        .expect("search succeeds")
        .hits
        .into_iter()
        .map(|hit| hit.node_key)
        .collect()
}

pub fn summarized(key: &str, name: &str, summary: &str) -> NodeSpec {
    NodeSpec {
        node_key: key.to_owned(),
        type_id: OWNED.to_owned(),
        name: Some(name.to_owned()),
        payload: Some(serde_json::json!({ "summary": summary })),
        ..NodeSpec::default()
    }
}

/// ADR-0005's own acceptance test: "a document ingested and then queried with
/// its own text ranks first in the vector arm".
pub async fn a_document_is_retrieved_by_its_own_text(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                summarized("doc-1", "Hardcoded credential", "in the deploy script"),
                summarized("doc-2", "Unrelated", "something else entirely"),
            ],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");

    // The text the node itself composes: its name plus the payload path its
    // type declares vectorizable.
    let hits = search_vector(
        store,
        &ctx,
        "Hardcoded credential in the deploy script",
        EPOCH,
    )
    .await;
    assert_eq!(
        hits.first().map(String::as_str),
        Some("doc-1"),
        "a document must rank first for its own text: {hits:?}"
    );
}

/// The `vector_search` trait is what decides the input, so a value at a
/// declared path must reach the vector. If it did not, the two documents below
/// would embed identically and the query could not tell them apart.
pub async fn a_declared_path_reaches_the_vector(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                summarized("same-1", "Same name", "first summary"),
                summarized("same-2", "Same name", "second summary"),
            ],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");

    let hits = search_vector(store, &ctx, "Same name second summary", EPOCH).await;
    assert_eq!(
        hits.first().map(String::as_str),
        Some("same-2"),
        "two nodes sharing a name are told apart only by the declared path: {hits:?}"
    );
}

/// `embed = false` with unchanged content preserves the vector: a
/// metadata-only re-sync must not cost a re-embedding pass, and must not empty
/// the vector arm either.
pub async fn a_skipped_re_ingest_preserves_the_vector(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let spec = || summarized("keep", "Kept", "unchanged text");
    ingest_batch(store, &ctx, batch(vec![spec()], Vec::new()))
        .await
        .expect("the first batch commits");

    let mut skipped = batch(vec![spec()], Vec::new());
    skipped.options.embed = Some(false);
    ingest_batch(store, &ctx, skipped)
        .await
        .expect("the skipped batch commits");

    let hits = search_vector(store, &ctx, "Kept unchanged text", EPOCH).await;
    assert_eq!(
        hits.first().map(String::as_str),
        Some("keep"),
        "a skipped re-ingest must keep the vector, not clear it: {hits:?}"
    );
}

/// `embed = false` with *changed* content leaves the vector stale: it stays
/// stored, so re-embedding can replace it, but it stops ranking. "A stored
/// vector can never rank content that is no longer stored."
pub async fn a_stale_vector_stops_ranking_but_the_node_stays(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![summarized("drift", "Drifting", "the original text")],
            Vec::new(),
        ),
    )
    .await
    .expect("the first batch commits");
    assert_eq!(
        search_vector(store, &ctx, "Drifting the original text", EPOCH)
            .await
            .first()
            .map(String::as_str),
        Some("drift"),
        "precondition: the node ranks for its own text before it drifts"
    );

    let mut changed = batch(
        vec![summarized("drift", "Drifting", "an entirely new text")],
        Vec::new(),
    );
    changed.options.embed = Some(false);
    ingest_batch(store, &ctx, changed)
        .await
        .expect("the skipped batch commits");

    let hits = search_vector(store, &ctx, "Drifting the original text", EPOCH).await;
    assert!(
        !hits.iter().any(|key| key == "drift"),
        "a vector describing text the node no longer carries must not rank: {hits:?}"
    );

    // Only the vector arm loses it. The node is present as ever.
    let view = store
        .get_node(&ctx, &"drift".to_owned(), 10)
        .await
        .expect("the node is still readable");
    assert_eq!(view.node_key, "drift");
    assert!(
        view.has_embedding,
        "the vector is kept for re-embedding, only barred from ranking"
    );
}

/// Vectors of another epoch were produced by another model. They must not be
/// ranked against this query, however similar the numbers look.
pub async fn only_the_active_epoch_ranks(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![summarized("epochal", "Epochal", "written under one epoch")],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");

    let text = "Epochal written under one epoch";
    assert_eq!(
        search_vector(store, &ctx, text, EPOCH)
            .await
            .first()
            .map(String::as_str),
        Some("epochal"),
        "precondition: the node ranks under the epoch it was written with"
    );
    assert!(
        search_vector(store, &ctx, text, EPOCH + 1).await.is_empty(),
        "a vector of another epoch must not rank"
    );
}

/// `fr-audit-envelope`: the envelope records the subject that performed each
/// verb, not merely the subject that created the element.
///
/// Written against two different writers on purpose. A store that stamps the
/// caller on creation but forgets it on update passes every single-writer
/// assertion, and the question the envelope exists to answer -- *who touched
/// this last* -- is exactly the one it then gets wrong.
pub async fn the_envelope_records_the_subject_of_each_verb(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let author = ctx(tenant, &scope, None);
    let editor_subject = editor();
    let editor = ctx_as(tenant, &scope, None, editor_subject.clone());

    seed_one_audited_node(store, &author).await;

    let created = envelope_of(store, &author).await;
    assert_eq!(created.key, "audited", "the envelope keys the element");
    assert_eq!(created.tenant_id, tenant, "the envelope carries the tenant");
    assert_eq!(created.created_by, writer(), "the creator is recorded");
    assert_eq!(
        created.updated_by,
        writer(),
        "a fresh element's last writer is its creator"
    );
    assert!(
        created.deleted_at.is_none() && created.deleted_by.is_none(),
        "a live element carries no tombstone"
    );

    // A second subject rewrites it. Creation must not move; the update must.
    ingest_batch(
        store,
        &editor,
        batch(vec![node("audited", "second")], Vec::new()),
    )
    .await
    .expect("the second batch commits");

    let updated = envelope_of(store, &author).await;
    assert_eq!(
        updated.created_by,
        writer(),
        "an update must not rewrite who created the element"
    );
    assert_eq!(
        updated.created_at, created.created_at,
        "an update must not move the creation time"
    );
    assert_eq!(
        updated.updated_by, editor_subject,
        "the last writer is the subject that performed the update"
    );
}

/// `fr-audit-envelope` on the projection, where it is also the only carrier of
/// the observed revision: the page wrapper is the platform's
/// `toolkit_odata::Page`, which has no member for one.
pub async fn a_projection_row_carries_the_envelope(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let author = ctx(tenant, &scope, None);
    let editor_subject = editor();
    let editor = ctx_as(tenant, &scope, None, editor_subject.clone());

    seed_one_audited_node(store, &author).await;
    ingest_batch(
        store,
        &editor,
        batch(vec![node("audited", "second")], Vec::new()),
    )
    .await
    .expect("the second batch commits");

    let page = store
        .project_table(&author, ProjectionRequest::default())
        .await
        .expect("projection succeeds");
    let row = page
        .items
        .iter()
        .find(|row| row.node_key == "audited")
        .expect("the node is projected");
    assert_eq!(
        row.envelope.updated_by, editor_subject,
        "the projection reports the same last writer as the node read"
    );
    assert!(
        row.envelope.graph_revision.revision > 0,
        "the projection reports its observed revision on the element"
    );
}

/// The subject an envelope obligation writes as when it needs a *second*
/// writer. Carries no subject type, which is the case the optional half of the
/// pair exists for: an automation is not a user.
fn editor() -> Subject {
    Subject {
        subject_id: uuid::uuid!("22222222-2222-2222-2222-222222222222"),
        subject_type: None,
    }
}

async fn seed_one_audited_node(store: &dyn GraphStoreV1, author: &StoreCtx<'_>) {
    store
        .register_types(author, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        author,
        batch(vec![node("audited", "first")], Vec::new()),
    )
    .await
    .expect("the batch commits");
}

async fn envelope_of(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
) -> graph_storage_sdk::models::ElementEnvelope {
    store
        .get_node(ctx, &"audited".to_owned(), 10)
        .await
        .expect("the node reads")
        .envelope
}

// ---------------------------------------------------------------------------
// Payload projection: the `index` trait reaching `$filter` / `$orderby`
// ---------------------------------------------------------------------------

/// A producer type declaring three payload paths -- a string, a number and a
/// nested integer -- as filterable and orderable.
pub const INDEXED: &str =
    "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.ticket.v1~";

fn indexed_type() -> TypeRegistration {
    TypeRegistration {
        type_id: INDEXED.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{INDEXED}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": {
                "index": ["/payload/severity", "/payload/score", "/payload/loc/line"],
                "full_text_search": ["/name"]
            },
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
                { "type": "object", "properties": { "payload": {
                    "type": "object",
                    "properties": {
                        "severity": { "type": "string", "enum": ["low", "high"] },
                        "score": { "type": "number" },
                        "loc": { "type": "object", "properties": {
                            "line": { "type": "integer" } } },
                        "meta": { "type": "object" }
                    }
                } } }
            ]
        }),
    }
}

fn ticket(key: &str, severity: &str, score: Option<f64>, line: i64) -> NodeSpec {
    let mut payload = serde_json::json!({
        "severity": severity,
        "loc": { "line": line }
    });
    if let Some(score) = score {
        payload["score"] = serde_json::json!(score);
    }
    NodeSpec {
        node_key: key.to_owned(),
        type_id: INDEXED.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(payload),
        ..NodeSpec::default()
    }
}

/// The five tickets every payload case starts from.
async fn seed_tickets(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    let mut batch_types = ontology_batch();
    batch_types.push(indexed_type());
    store
        .register_types(ctx, batch_types)
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        ctx,
        batch(
            vec![
                ticket("t1", "high", Some(9.5), 10),
                ticket("t2", "low", Some(3.0), 20),
                ticket("t3", "high", Some(1.0), 30),
                ticket("t4", "high", None, 40),
                ticket("t5", "low", Some(7.0), 50),
            ],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");
}

pub fn projection(
    types: &[&str],
    filter: &str,
    order: &[(&str, toolkit_odata::SortDir)],
) -> ProjectionRequest {
    let mut query = toolkit_odata::ODataQuery::new();
    if !filter.is_empty() {
        let parsed = toolkit_odata::parse_filter_string(filter).expect("filter parses");
        query = query.with_filter(parsed.into_expr());
    }
    query = query.with_order(toolkit_odata::ODataOrderBy(
        order
            .iter()
            .map(|(field, dir)| toolkit_odata::OrderKey {
                field: (*field).to_owned(),
                dir: *dir,
            })
            .collect(),
    ));
    ProjectionRequest {
        type_set: (!types.is_empty()).then(|| {
            graph_storage_sdk::models::TypeIdSet(types.iter().map(|t| (*t).to_owned()).collect())
        }),
        query,
    }
}

fn keys(page: &toolkit_odata::Page<graph_storage_sdk::models::NodeRow>) -> Vec<String> {
    page.items.iter().map(|row| row.node_key.clone()).collect()
}

/// A path the selected type declares in its `index` trait filters and orders
/// the projection, with the kind its schema gives it: strings compare as
/// text, numbers as numbers, a nested pointer reaches its leaf, and a row
/// missing the ordered attribute sorts last in either direction.
pub async fn a_declared_payload_path_filters_and_orders_the_projection(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    use toolkit_odata::SortDir;
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_tickets(store, &ctx).await;

    let page = store
        .project_table(
            &ctx,
            projection(
                &[INDEXED],
                "payload/severity eq 'high'",
                &[("payload/score", SortDir::Desc)],
            ),
        )
        .await
        .expect("projection succeeds");
    assert_eq!(
        keys(&page),
        vec!["t1", "t3", "t4"],
        "high tickets by score descending, the scoreless one last"
    );

    let page = store
        .project_table(
            &ctx,
            projection(
                &[INDEXED],
                "payload/score gt 2",
                &[("payload/score", SortDir::Asc)],
            ),
        )
        .await
        .expect("projection succeeds");
    assert_eq!(
        keys(&page),
        vec!["t2", "t5", "t1"],
        "a numeric comparison, not a textual one ('9.5' < '3.0' as text)"
    );

    let page = store
        .project_table(
            &ctx,
            projection(
                &[INDEXED],
                "payload/loc/line ge 30 and payload/severity in ('low', 'high')",
                &[("payload/loc/line", SortDir::Desc)],
            ),
        )
        .await
        .expect("projection succeeds");
    assert_eq!(
        keys(&page),
        vec!["t5", "t4", "t3"],
        "a nested path, ordered"
    );

    let page = store
        .project_table(
            &ctx,
            projection(&[INDEXED], "", &[("payload/score", SortDir::Asc)]),
        )
        .await
        .expect("projection succeeds");
    assert_eq!(
        keys(&page),
        vec!["t3", "t2", "t5", "t1", "t4"],
        "ascending too puts the missing attribute last"
    );
}

/// A payload path nobody declared is refused with the alternatives named,
/// and a payload path without a type set is refused because there is nothing
/// to read the declarations from.
pub async fn an_undeclared_payload_path_is_refused_naming_the_alternatives(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_tickets(store, &ctx).await;

    let error = store
        .project_table(&ctx, projection(&[INDEXED], "payload/nope eq 'x'", &[]))
        .await
        .expect_err("an undeclared path is refused");
    let GraphStoreError::InvalidQuery { what } = &error else {
        panic!("expected InvalidQuery, got {error:?}");
    };
    assert!(what.contains("payload/nope"), "{what}");
    assert!(
        what.contains("payload/severity"),
        "names the alternatives: {what}"
    );

    let error = store
        .project_table(&ctx, projection(&[], "payload/severity eq 'high'", &[]))
        .await
        .expect_err("a payload path without a type set is refused");
    let GraphStoreError::InvalidQuery { what } = &error else {
        panic!("expected InvalidQuery, got {error:?}");
    };
    assert!(what.contains("type_pattern"), "{what}");

    let error = store
        .project_table(&ctx, projection(&[INDEXED], "payload/score eq 'high'", &[]))
        .await
        .expect_err("a literal of the wrong kind is refused");
    assert!(
        matches!(error, GraphStoreError::InvalidQuery { .. }),
        "{error:?}"
    );
}

/// An `index` path that lands on an object, or nowhere, fails registration:
/// there is no scalar to compare, so an index over it would serve no query.
pub async fn an_index_path_onto_a_non_scalar_is_refused_at_registration(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let mut doomed = indexed_type();
    doomed.schema["x-gts-traits"]["index"] = serde_json::json!(["/payload/meta"]);
    let error = store
        .register_types(&ctx, vec![doomed])
        .await
        .expect_err("an object path is refused");
    let GraphStoreError::Validation { items } = &error else {
        panic!("expected Validation, got {error:?}");
    };
    assert!(
        items[0].message.contains("not a scalar"),
        "{}",
        items[0].message
    );
}

/// A domain hierarchy mirrored into the chain, on a store that admits it: the
/// intermediate types register, a pattern on the intermediate selects the
/// leaf, and an `index` declared on the intermediate admits a filter over the
/// leaf's rows.
pub async fn a_deeper_chain_registers_and_its_ancestor_admits_the_leaf(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    let managed = format!("{OWNED_FAMILY}test.dm.core.managed_object.v1~");
    let document = format!("{managed}test.dm.core.document.v1~");
    let requirement = format!("{document}test.dm.sdlc.requirement.v1~");

    let intermediate = |id: &str,
                        parent: &str,
                        abstract_: bool,
                        traits: serde_json::Value,
                        props: serde_json::Value| {
        let mut schema = serde_json::json!({
            "$id": format!("gts://{id}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": traits,
            "type": "object",
            "allOf": [
                { "$ref": format!("gts://{parent}") },
                { "type": "object", "properties": { "payload": {
                    "type": "object", "properties": props } } }
            ]
        });
        if abstract_ {
            schema["x-gts-abstract"] = serde_json::json!(true);
        }
        TypeRegistration {
            type_id: id.to_owned(),
            schema,
        }
    };

    let mut batch_types = ontology_batch();
    batch_types.push(intermediate(
        &managed,
        OWNED_FAMILY,
        true,
        serde_json::json!({ "index": ["/payload/status"], "full_text_search": ["/name"] }),
        serde_json::json!({ "status": { "type": "string" } }),
    ));
    batch_types.push(intermediate(
        &document,
        &managed,
        true,
        serde_json::json!({}),
        serde_json::json!({ "url": { "type": "string" } }),
    ));
    batch_types.push(intermediate(
        &requirement,
        &document,
        false,
        serde_json::json!({}),
        serde_json::json!({ "priority": { "type": "integer" } }),
    ));
    let records = store
        .register_types(&ctx, batch_types)
        .await
        .expect("a five-segment chain registers when the deployment admits it");
    let leaf = records
        .iter()
        .find(|r| r.type_id == requirement)
        .expect("the leaf is registered");
    assert_eq!(leaf.effective_traits.family.as_deref(), Some("owned"));
    assert_eq!(leaf.effective_traits.index, vec!["/payload/status"]);

    let selected = store
        .resolve_type_set(&ctx, &[format!("{managed}*")])
        .await
        .expect("patterns resolve");
    assert!(selected.contains(&requirement), "{selected:?}");
    assert!(selected.contains(&document), "{selected:?}");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                NodeSpec {
                    node_key: "r1".to_owned(),
                    type_id: requirement.clone(),
                    name: Some("r1".to_owned()),
                    payload: Some(serde_json::json!({ "status": "approved", "priority": 1 })),
                    ..NodeSpec::default()
                },
                NodeSpec {
                    node_key: "r2".to_owned(),
                    type_id: requirement.clone(),
                    name: Some("r2".to_owned()),
                    payload: Some(serde_json::json!({ "status": "draft", "priority": 2 })),
                    ..NodeSpec::default()
                },
            ],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");

    let page = store
        .project_table(
            &ctx,
            projection(&[requirement.as_str()], "payload/status eq 'approved'", &[]),
        )
        .await
        .expect("a path inherited from the intermediate filters the leaf");
    assert_eq!(keys(&page), vec!["r1"]);
}

/// Seed the tickets and hand back a projection over them — for the cases
/// that only one implementation can run.
#[allow(dead_code)]
pub async fn projection_seeded(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    order: &[(&str, toolkit_odata::SortDir)],
) -> ProjectionRequest {
    seed_tickets(store, ctx).await;
    projection(&[INDEXED], "", order)
}

// --- type evolution (registering a changed schema in place) -----------------

/// The deck's worked example, as a registrable type: the `requirement` a PM
/// edits four times in a week.
pub const EVOLVING: &str =
    "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.requirement.v1~";

/// One revision of that type.
///
/// The payload level is **closed**. That is the whole difference between a
/// model whose optional-field edits are provably compatible and one whose are
/// not: at an open level the previous definition already accepted any value
/// under the new property's name, so declaring it narrows the accepted set
/// (gts sec 4.4) and the checker reports `incompatible`. Measured over the
/// Studio domain model as the exporter emits it today, that is 188 of 188 node
/// types.
pub fn requirement_revision(
    properties: &serde_json::Value,
    required: &[&str],
    index: &[&str],
) -> TypeRegistration {
    TypeRegistration {
        type_id: EVOLVING.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{EVOLVING}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": {
                "index": index,
                "full_text_search": ["/name"],
                // Declared so the migration cases can assert what a rewritten
                // payload does to the vector composed from it.
                "vector_search": ["/payload/statement"]
            },
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
                { "type": "object", "properties": { "payload": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": properties.clone(),
                    "required": required
                } } }
            ]
        }),
    }
}

pub fn requirement_properties(
    status_values: &[&str],
    with_owner: bool,
    urgency: bool,
) -> serde_json::Value {
    let mut properties = serde_json::json!({
        "key": { "type": "string" },
        "statement": { "type": "string" },
        "status": { "type": "string", "enum": status_values }
    });
    properties[if urgency { "urgency" } else { "priority" }] = serde_json::json!({
        "type": "string"
    });
    if with_owner {
        properties["owner"] = serde_json::json!({ "type": "string" });
    }
    properties
}

/// Model v7: what the graph already holds 10 000 of.
pub fn requirement_v1() -> TypeRegistration {
    requirement_revision(
        &requirement_properties(&["proposed", "approved"], false, false),
        &["key", "statement"],
        &["/payload/status"],
    )
}

pub fn requirement(key: &str, status: &str) -> NodeSpec {
    NodeSpec {
        node_key: key.to_owned(),
        type_id: EVOLVING.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(serde_json::json!({
            "key": key,
            "statement": format!("the system shall {key}"),
            "status": status,
            "priority": "normal"
        })),
        ..NodeSpec::default()
    }
}

/// Register v1 and three requirements against it.
async fn seed_requirements(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>, statuses: &[&str]) {
    let mut types = ontology_batch();
    types.push(requirement_v1());
    store
        .register_types(ctx, types)
        .await
        .expect("the ontology registers");
    let nodes = statuses
        .iter()
        .enumerate()
        .map(|(index, status)| requirement(&format!("r{index}"), status))
        .collect();
    ingest_batch(store, ctx, batch(nodes, Vec::new()))
        .await
        .expect("the requirements commit");
}

pub fn update_options() -> graph_storage_sdk::models::TypeRegistrationOptions {
    graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: false,
        dry_run: false,
        migrations: Vec::new(),
    }
}

/// Edits 1 and 2 of the deck's four: a new optional property and a widened
/// enum. Both are proved compatible from the schemas alone, so the update
/// reads no row, keeps the identifier, and the stored objects stay exactly
/// where they were — which is the whole product complaint answered.
pub async fn a_backward_compatible_change_updates_the_type_in_place(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved", "proposed"]).await;

    let edited = requirement_revision(
        &requirement_properties(&["proposed", "approved", "blocked"], true, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let registered = store
        .register_types_with(&ctx, vec![edited], update_options())
        .await
        .expect("a backward-compatible change is admitted in place");

    let updated = registered
        .iter()
        .find(|item| item.record.type_id == EVOLVING)
        .expect("the edited type is reported");
    assert_eq!(
        updated.outcome,
        graph_storage_sdk::models::TypeOutcome::Updated
    );
    assert_eq!(
        updated.basis,
        Some(graph_storage_sdk::models::AdmissionBasis::SchemaProved),
        "no row may be read for a change the schemas prove"
    );
    assert_eq!(updated.record.revision, 2, "the retained revision advances");
    let change = updated.change.as_ref().expect("the verdict is reported");
    assert_eq!(change.state.as_str(), "compatible");
    assert_eq!(change.rows, None, "a proved change counts no rows");

    // The identifier is the same one, so the objects are still there.
    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is still registered under its own id");
    assert_eq!(stored.revision, 2);
    for key in ["r0", "r1", "r2"] {
        store
            .get_node(&ctx, &key.to_owned(), 10)
            .await
            .unwrap_or_else(|error| panic!("`{key}` must survive the type update: {error}"));
    }

    // And what the new definition admits, ingest now admits.
    let mut blocked = requirement("r3", "blocked");
    blocked.payload = Some(serde_json::json!({
        "key": "r3",
        "statement": "the system shall block",
        "status": "blocked",
        "priority": "normal",
        "owner": "ada"
    }));
    ingest_batch(store, &ctx, batch(vec![blocked], Vec::new()))
        .await
        .expect("a payload the new definition admits ingests");
}

/// Edit 3, the rename. Refused — and the refusal says where.
pub async fn an_incompatible_change_is_refused_with_its_location(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed"]).await;

    let renamed = requirement_revision(
        &requirement_properties(&["proposed", "approved"], false, true),
        &["key", "statement"],
        &["/payload/status"],
    );
    let error = store
        .register_types_with(&ctx, vec![renamed], update_options())
        .await
        .expect_err("a rename cannot be admitted in place");
    let GraphStoreError::Conflict { reason } = error else {
        panic!("a refused change is a conflict, not {error:?}");
    };
    assert!(
        reason.contains("$.payload"),
        "the refusal must name the offending schema location: {reason}"
    );
    assert!(
        reason.contains("priority") || reason.contains("urgency"),
        "and the property that moved: {reason}"
    );

    // Nothing was written.
    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1);
}

/// The evolving requirement with a payload property that references the
/// provenance attribute — a sibling family, never an ancestor.
fn referencing_revision(
    with_owner: bool,
    without_priority: bool,
    required: &[&str],
) -> TypeRegistration {
    let mut properties = requirement_properties(&["proposed", "approved"], with_owner, false);
    properties["origin"] = serde_json::json!({
        "$ref": format!("gts://{}", graph_storage_sdk::gts::PROVENANCE_ATTRIBUTE_TYPE)
    });
    if without_priority && let Some(map) = properties.as_object_mut() {
        map.remove("priority");
    }
    requirement_revision(&properties, required, &["/payload/status"])
}

/// A `$ref` to a type outside the chain does not stop the comparison: adding an
/// optional property to a closed payload is still proved compatible.
pub async fn a_type_referencing_a_non_ancestor_gains_an_optional_property(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(referencing_revision(false, false, &["key", "statement"]));
    store
        .register_types(&ctx, types)
        .await
        .expect("the type registers");

    let registered = store
        .register_types_with(
            &ctx,
            vec![referencing_revision(true, false, &["key", "statement"])],
            update_options(),
        )
        .await
        .expect("an optional property is admitted on a type with a non-ancestor reference");
    let updated = registered
        .iter()
        .find(|item| item.record.type_id == EVOLVING)
        .expect("the edited type is reported");
    assert_eq!(
        updated.basis,
        Some(graph_storage_sdk::models::AdmissionBasis::SchemaProved)
    );
    assert_eq!(updated.record.revision, 2);
}

/// The same type still refuses what is not backward compatible: a removed
/// property and a new required one.
pub async fn a_type_referencing_a_non_ancestor_still_refuses_a_breaking_change(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(referencing_revision(true, false, &["key", "statement"]));
    store
        .register_types(&ctx, types)
        .await
        .expect("the type registers");

    let breaking = [
        referencing_revision(true, true, &["key", "statement"]),
        referencing_revision(true, false, &["key", "statement", "owner"]),
    ];
    for candidate in breaking {
        let error = store
            .register_types_with(&ctx, vec![candidate], update_options())
            .await
            .expect_err("a breaking change is refused");
        assert!(
            matches!(error, GraphStoreError::Conflict { .. }),
            "a refused change is a conflict, not {error:?}"
        );
    }
    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1);
}

/// Without `on_existing: update` the gear answers exactly what it always
/// answered. A caller that does not ask for the new behaviour does not get it.
pub async fn a_changed_schema_is_still_a_conflict_by_default(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed"]).await;

    let compatible = requirement_revision(
        &requirement_properties(&["proposed", "approved"], true, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let error = store
        .register_types(&ctx, vec![compatible])
        .await
        .expect_err("the default mode rejects any changed schema");
    assert!(
        matches!(error, GraphStoreError::Conflict { .. }),
        "{error:?}"
    );
}

/// The question the architect's loop actually asks: what would this edit cost?
/// The dry run answers for a whole batch at once and writes nothing.
pub async fn a_dry_run_reports_every_verdict_and_writes_nothing(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved"]).await;

    let dry = graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: true,
        dry_run: true,
        migrations: Vec::new(),
    };

    let compatible = requirement_revision(
        &requirement_properties(&["proposed", "approved"], true, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let reported = store
        .register_types_with(&ctx, vec![compatible], dry.clone())
        .await
        .expect("a dry run never fails on a refusal");
    let change = reported[0]
        .change
        .as_ref()
        .expect("a dry run always reports the verdict");
    assert_eq!(change.state.as_str(), "compatible");
    assert!(change.admissible);
    assert!(!change.migration_required);
    assert_eq!(
        change.forward, "incompatible",
        "an added property is exactly where the two directions disagree, and a \
         producer has to hear it"
    );

    let renamed = requirement_revision(
        &requirement_properties(&["proposed", "approved"], false, true),
        &["key", "statement"],
        &["/payload/status"],
    );
    let reported = store
        .register_types_with(&ctx, vec![renamed], dry)
        .await
        .expect("a dry run reports a refusal rather than raising it");
    let change = reported[0]
        .change
        .as_ref()
        .expect("a dry run always reports the verdict");
    assert_eq!(change.state.as_str(), "incompatible");
    assert!(!change.admissible);
    assert!(change.migration_required);
    assert!(
        change
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.location == "$.payload"),
        "{:?}",
        change.diagnostics
    );

    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1, "a dry run writes nothing");
}

/// A row-reading pass is bounded by its ceiling, for a write and for a dry
/// run alike: the write is refused naming the key, the dry run reports the
/// refusal as a diagnostic and admits nothing.
///
/// Run against a store whose `type_update_max_rows` is below the rows seeded
/// here (three), which only the built-in store can be configured to. The
/// ceiling is held twice on that store -- against a count before the scan and
/// per batch during it -- and this case is what both are held to, so a count
/// that goes stale under a concurrent ingest is caught by the scan on the
/// same assertion.
// Called from the `PostgreSQL` lane only: the fake has no ceiling to set.
#[allow(dead_code)]
pub async fn a_pass_over_the_ceiling_is_refused_and_a_dry_run_reports_it(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "proposed", "proposed"]).await;

    let narrowed = requirement_revision(
        &requirement_properties(&["proposed"], false, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let options = graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: true,
        dry_run: false,
        migrations: Vec::new(),
    };
    let refused = store
        .register_types_with(&ctx, vec![narrowed.clone()], options.clone())
        .await
        .expect_err("three rows over a ceiling of two are not re-validated");
    let GraphStoreError::LimitExceeded { what } = refused else {
        panic!("a ceiling is a limit, got {refused:?}");
    };
    assert!(
        what.contains("type_update_max_rows") && what.contains("3 live rows"),
        "the refusal names the key and the count: {what}"
    );

    let reported = store
        .register_types_with(
            &ctx,
            vec![narrowed],
            graph_storage_sdk::models::TypeRegistrationOptions {
                dry_run: true,
                ..options
            },
        )
        .await
        .expect("a dry run reports the refusal rather than raising it");
    let change = reported[reported.len() - 1]
        .change
        .as_ref()
        .expect("a dry run always reports the verdict");
    assert!(!change.admissible, "over the ceiling nothing is admitted");
    assert!(
        change
            .diagnostics
            .iter()
            .any(|d| d.finding == "row_ceiling_exceeded" && d.message.contains("3 live rows")),
        "{:?}",
        change.diagnostics
    );
    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1, "neither attempt wrote");
}

/// A narrowed enum is not backward compatible — the old definition accepted
/// `approved` and the new one does not. But if no stored row ever used it, the
/// change is safe *for this graph*, and the gear holds the rows to prove it.
///
/// The two grounds are never conflated: this one reports `data_backed` with
/// the number of rows it read.
pub async fn a_change_the_schemas_cannot_prove_is_admitted_when_the_rows_fit(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "proposed", "proposed"]).await;

    let narrowed = requirement_revision(
        &requirement_properties(&["proposed"], false, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let options = graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: true,
        dry_run: false,
        migrations: Vec::new(),
    };
    let registered = store
        .register_types_with(&ctx, vec![narrowed.clone()], options)
        .await
        .expect("rows that all fit admit the change");
    let updated = &registered[registered.len() - 1];
    assert_eq!(
        updated.basis,
        Some(graph_storage_sdk::models::AdmissionBasis::DataBacked { rows_validated: 3 }),
        "the admission is a claim about the rows, and says how many"
    );
    let change = updated.change.as_ref().expect("the verdict is reported");
    assert_eq!(change.state.as_str(), "incompatible");
    assert!(
        change.admissible,
        "not provable from the schemas, still admitted from the rows"
    );

    // Without the flag the same change is refused: the data-backed ground is
    // opt-in, never a relaxation of the default.
    let mut types = ontology_batch();
    types.push(requirement_v1());
    store
        .register_types_with(&ctx, types, update_options())
        .await
        .expect("restoring the wider enum is itself compatible");
    let error = store
        .register_types_with(&ctx, vec![narrowed], update_options())
        .await
        .expect_err("without `revalidate` the gear fails closed");
    assert!(
        matches!(error, GraphStoreError::Conflict { .. }),
        "{error:?}"
    );
}

/// The same narrowing, with one row that contradicts it. Refused, naming the
/// row — a caller fixes the data or writes a migration, and either way knows
/// which objects are in the way.
pub async fn a_change_the_stored_rows_contradict_is_refused_naming_them(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved"]).await;

    let narrowed = requirement_revision(
        &requirement_properties(&["proposed"], false, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let options = graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: true,
        dry_run: false,
        migrations: Vec::new(),
    };
    let error = store
        .register_types_with(&ctx, vec![narrowed], options)
        .await
        .expect_err("a row that the candidate refuses refuses the candidate");
    let GraphStoreError::Validation { items } = error else {
        panic!("an offending row is a validation failure, not {error:?}");
    };
    assert!(
        items.iter().any(|item| item.message.contains("r1")),
        "the refusal must name the row in the way: {items:?}"
    );

    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1, "a refused update writes nothing");
}

/// An accepted update moves the tenant's graph revision.
///
/// The Read Consistency Contract's promise is that two reads at one revision
/// cannot observe different content, and an updated type changes what a read
/// answers: the projection admits a path it refused, and ingest validates
/// against a different schema. A label attach carries the same obligation for
/// the same reason. A `created` type changes no existing read, and registration
/// has never moved the counter for one — so this case pins the difference
/// rather than only the bump.
pub async fn an_accepted_type_update_advances_the_graph_revision(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed"]).await;

    let before = store
        .revision(&ctx)
        .await
        .expect("the tenant reports a revision");

    // Registering the same batch again converges: nothing moves.
    let mut types = ontology_batch();
    types.push(requirement_v1());
    store
        .register_types_with(&ctx, types, update_options())
        .await
        .expect("an identical re-registration converges");
    let unchanged = store
        .revision(&ctx)
        .await
        .expect("the tenant reports a revision");
    assert_eq!(
        unchanged.revision, before.revision,
        "a convergent re-registration must leave the revision alone"
    );

    let edited = requirement_revision(
        &requirement_properties(&["proposed", "approved", "blocked"], false, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    store
        .register_types_with(&ctx, vec![edited], update_options())
        .await
        .expect("a wider enum is admitted in place");
    let after = store
        .revision(&ctx)
        .await
        .expect("the tenant reports a revision");
    assert!(
        after.revision > before.revision,
        "an accepted update changes what a read answers, so it must fence the \
         revision: {} -> {}",
        before.revision,
        after.revision
    );
}

/// Declaring a new `index` path changes no constraint on any instance, so the
/// comparison proves it compatible and the path becomes filterable at once —
/// without recreating the type, and without touching a row.
///
/// This is also the fix for a wart the prototype hit: before updates existed,
/// a re-registration converged and left the *stored* trait resolution as it
/// was, so a type registered by an older build kept a resolution without
/// `index_kinds` and the only remedy was to recreate the database.
pub async fn a_new_index_path_becomes_filterable_without_recreating_the_type(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    use toolkit_odata::SortDir;
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved"]).await;

    // `priority` is declared in the schema but not in the `index` trait, so
    // the projection refuses it — the catalogue owes callers that refusal.
    store
        .project_table(
            &ctx,
            projection(
                &[EVOLVING],
                "payload/priority eq 'normal'",
                &[("node_key", SortDir::Asc)],
            ),
        )
        .await
        .expect_err("an undeclared path is refused before the update");

    let widened = requirement_revision(
        &requirement_properties(&["proposed", "approved"], false, false),
        &["key", "statement"],
        &["/payload/status", "/payload/priority"],
    );
    let registered = store
        .register_types_with(&ctx, vec![widened], update_options())
        .await
        .expect("declaring another index path constrains no instance");
    let updated = &registered[registered.len() - 1];
    assert_eq!(
        updated.outcome,
        graph_storage_sdk::models::TypeOutcome::Updated
    );
    let change = updated.change.as_ref().expect("the verdict is reported");
    assert_eq!(change.state.as_str(), "compatible");
    let index_change = change
        .traits_changed
        .iter()
        .find(|change| change.trait_name == "index")
        .expect("the moved trait is reported even though the schemas agree");
    assert_eq!(index_change.added, vec!["/payload/priority".to_owned()]);
    assert!(index_change.removed.is_empty());

    let page = store
        .project_table(
            &ctx,
            projection(
                &[EVOLVING],
                "payload/priority eq 'normal'",
                &[("node_key", SortDir::Asc)],
            ),
        )
        .await
        .expect("the newly declared path filters at once");
    assert_eq!(keys(&page), vec!["r0".to_owned(), "r1".to_owned()]);
}

// --- payload migrations ------------------------------------------------------

fn migration(
    type_id: &str,
    steps: Vec<graph_storage_sdk::models::MigrationStep>,
) -> graph_storage_sdk::models::MigrationSpec {
    graph_storage_sdk::models::MigrationSpec {
        type_id: type_id.to_owned(),
        steps,
    }
}

fn migrating_options(
    migrations: Vec<graph_storage_sdk::models::MigrationSpec>,
) -> graph_storage_sdk::models::TypeRegistrationOptions {
    graph_storage_sdk::models::TypeRegistrationOptions {
        on_existing: graph_storage_sdk::models::OnExisting::Update,
        revalidate: false,
        dry_run: false,
        migrations,
    }
}

/// The deck's third edit, end to end: the rename that the compatibility check
/// refuses on its own becomes one request that moves the type **and** the data.
///
/// The assertion that matters is the last one. A rename admitted without moving
/// the data leaves every query on the new name returning nothing, which is the
/// failure mode `data_backed` cannot see; here the projection over
/// `payload/urgency` finds the rows.
pub async fn a_migration_moves_the_data_with_the_type(store: &dyn GraphStoreV1, tenant: Uuid) {
    use toolkit_odata::SortDir;
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved", "proposed"]).await;

    let renamed = requirement_revision(
        &requirement_properties(&["proposed", "approved"], false, true),
        &["key", "statement"],
        &["/payload/status", "/payload/urgency"],
    );
    let registered = store
        .register_types_with(
            &ctx,
            vec![renamed],
            migrating_options(vec![migration(
                EVOLVING,
                vec![graph_storage_sdk::models::MigrationStep::Rename {
                    from: "/payload/priority".to_owned(),
                    to: "/payload/urgency".to_owned(),
                }],
            )]),
        )
        .await
        .expect("a rename with a migration is admitted");

    let updated = registered
        .iter()
        .find(|item| item.record.type_id == EVOLVING)
        .expect("the migrated type is reported");
    assert_eq!(
        updated.outcome,
        graph_storage_sdk::models::TypeOutcome::Updated
    );
    assert_eq!(
        updated.basis,
        Some(graph_storage_sdk::models::AdmissionBasis::Migrated {
            rows_scanned: 3,
            rows_rewritten: 3,
        }),
        "the report says what was read and what was changed, separately"
    );

    // The data moved, not just the schema.
    let node = store
        .get_node(&ctx, &"r0".to_owned(), 10)
        .await
        .expect("the migrated node reads");
    let payload = node.payload.expect("the node has a payload");
    assert_eq!(payload.get("urgency"), Some(&serde_json::json!("normal")));
    assert!(
        payload.get("priority").is_none(),
        "the old property is gone, not duplicated: {payload}"
    );

    let page = store
        .project_table(
            &ctx,
            projection(
                &[EVOLVING],
                "payload/urgency eq 'normal'",
                &[("node_key", SortDir::Asc)],
            ),
        )
        .await
        .expect("the renamed path filters");
    assert_eq!(
        keys(&page),
        vec!["r0".to_owned(), "r1".to_owned(), "r2".to_owned()],
        "a rename that moved the data answers queries on the new name"
    );
}

/// A migration is only as good as its steps, and the gear checks them against
/// the rows rather than taking the caller's word: the plan below renames into a
/// property the candidate declares as an integer, so every row fails and
/// nothing at all is written.
pub async fn a_migration_that_leaves_rows_invalid_is_refused_naming_them(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed", "approved"]).await;

    let mut properties = requirement_properties(&["proposed", "approved"], false, true);
    properties["urgency"] = serde_json::json!({ "type": "integer" });
    let retyped = requirement_revision(&properties, &["key", "statement"], &["/payload/status"]);

    let error = store
        .register_types_with(
            &ctx,
            vec![retyped],
            migrating_options(vec![migration(
                EVOLVING,
                vec![graph_storage_sdk::models::MigrationStep::Rename {
                    from: "/payload/priority".to_owned(),
                    to: "/payload/urgency".to_owned(),
                }],
            )]),
        )
        .await
        .expect_err("a plan whose result does not validate is refused");
    let GraphStoreError::Validation { items } = error else {
        panic!("an invalid row after a migration is a validation failure, not {error:?}");
    };
    assert!(
        items.iter().any(|item| item.message.contains("r0")),
        "the refusal names the row it could not migrate: {items:?}"
    );

    // Nothing was written: not the type, and not the rows.
    let stored = store
        .get_type(&ctx, &EVOLVING.to_owned())
        .await
        .expect("the type is untouched");
    assert_eq!(stored.revision, 1);
    let node = store
        .get_node(&ctx, &"r0".to_owned(), 10)
        .await
        .expect("the node reads");
    let payload = node.payload.expect("the node has a payload");
    assert_eq!(payload.get("priority"), Some(&serde_json::json!("normal")));
}

/// A migration needs a schema change to migrate towards. Without one this
/// endpoint would be a payload-editing API wearing a type registration's
/// clothes — a different feature, with a different authorization story.
pub async fn a_migration_without_a_schema_change_is_refused(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed"]).await;

    let error = store
        .register_types_with(
            &ctx,
            vec![requirement_v1()],
            migrating_options(vec![migration(
                EVOLVING,
                vec![graph_storage_sdk::models::MigrationStep::Drop {
                    path: "/payload/priority".to_owned(),
                }],
            )]),
        )
        .await
        .expect_err("a migration against an unchanged schema is refused");
    assert!(
        matches!(error, GraphStoreError::InvalidQuery { .. }),
        "{error:?}"
    );
}

/// Every write records who made it and moves the row's compare-and-set target;
/// a migration is a write. Without the version bump a producer holding the
/// pre-migration value would overwrite the migrated row and undo the migration
/// in silence, and without the subject the row would claim its last writer was
/// the producer.
pub async fn a_migration_stamps_its_writer_and_moves_the_version(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let producer = ctx(tenant, &scope, None);
    seed_requirements(store, &producer, &["proposed"]).await;

    // The version is not on any read surface, so the property is asserted the
    // way a producer would meet it: an ingest carrying the pre-migration
    // version must be refused once the migration has moved the row.
    let stale_cas = {
        let mut spec = requirement("r0", "proposed");
        spec.expected_version = Some(1);
        spec
    };

    let migrator = ctx_as(tenant, &scope, None, editor());
    let filled = requirement_revision(
        &requirement_properties(&["proposed", "approved"], true, false),
        &["key", "statement", "owner"],
        &["/payload/status"],
    );
    store
        .register_types_with(
            &migrator,
            vec![filled],
            migrating_options(vec![migration(
                EVOLVING,
                vec![graph_storage_sdk::models::MigrationStep::Default {
                    path: "/payload/owner".to_owned(),
                    value: serde_json::json!("unassigned"),
                }],
            )]),
        )
        .await
        .expect("a default fills the newly required field");

    let after = store
        .get_node(&producer, &"r0".to_owned(), 10)
        .await
        .expect("the node reads");
    assert_eq!(
        after.payload.expect("payload")["owner"],
        serde_json::json!("unassigned")
    );
    let error = ingest_batch(store, &producer, batch(vec![stale_cas], Vec::new()))
        .await
        .expect_err("the migration moved the row, so the producer's version is stale");
    assert!(
        matches!(error, GraphStoreError::Conflict { .. }),
        "a stale expected_version after a migration is a conflict, not {error:?}"
    );
    assert_eq!(
        after.envelope.updated_by,
        editor(),
        "the row records the subject that migrated it, not the producer"
    );

    // The stored vector was made from text this row no longer has, so it must
    // stop ranking until something re-embeds it.
    let state = store
        .embedding_state(&producer, &["r0".to_owned()])
        .await
        .expect("the embedding state reads");
    let state = state
        .first()
        .and_then(Clone::clone)
        .expect("the row's embedding state is reported");
    assert!(
        state.vector_epoch.is_none(),
        "the type composes its embedding input from the payload, so a rewritten \
         payload leaves the vector stale rather than silently wrong: {state:?}"
    );
}

// --- source-namespace ownership ----------------------------------------------

/// A second producer, with its own principal.
fn producer_b() -> Subject {
    Subject {
        subject_id: uuid::uuid!("33333333-3333-3333-3333-333333333333"),
        subject_type: Some("gts.cf.core.security.subject_service.v1~".to_owned()),
    }
}

/// A reference node under `system`, keyed the way the identity rule requires.
fn mirror_node(system: &str, native_id: &str) -> NodeSpec {
    NodeSpec {
        node_key: format!("{system}:repo:{native_id}"),
        type_id: REFERENCE.to_owned(),
        payload: Some(serde_json::json!({
            "source": { "system": system, "kind": "repo", "native_id": native_id }
        })),
        ..NodeSpec::default()
    }
}

async fn seed_reference_ontology(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    let mut batch = ontology_batch();
    batch.push(TypeRegistration {
        type_id: REFERENCE.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{REFERENCE}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~" }]
        }),
    });
    store
        .register_types(ctx, batch)
        .await
        .expect("the ontology registers");
}

/// An unclaimed namespace is claimed by the producer that first writes it, so
/// a single-producer deployment needs no setup — and the claim is visible,
/// because an ownership boundary nobody can read is one nobody can operate.
pub async fn a_source_namespace_is_claimed_by_its_first_writer(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_reference_ontology(store, &ctx).await;

    assert!(
        store
            .list_source_namespaces(&ctx)
            .await
            .expect("the registry reads")
            .is_empty(),
        "nothing is claimed before anything is written"
    );

    ingest_batch(
        store,
        &ctx,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect("the first writer claims the namespace");

    let claimed = store
        .list_source_namespaces(&ctx)
        .await
        .expect("the registry reads");
    assert_eq!(claimed.len(), 1, "{claimed:?}");
    assert_eq!(claimed[0].namespace, "sys");
    assert_eq!(
        claimed[0].owner_principal,
        writer().principal(),
        "the namespace is bound to the principal that wrote it"
    );
    assert!(claimed[0].previous_owner.is_none());

    // The same producer keeps writing it, including a second object.
    ingest_batch(
        store,
        &ctx,
        batch(vec![mirror_node("sys", "43")], Vec::new()),
    )
    .await
    .expect("the owner keeps writing its own namespace");
}

/// The boundary, and the reason it exists: the identity triple that makes two
/// producers converge on one object would otherwise let a generic `write`
/// permission overwrite the projection another source maintains. Refused for
/// an update exactly as for an insert — an overwrite is the case that matters.
pub async fn writing_under_another_producers_namespace_is_forbidden(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let owner = ctx(tenant, &scope, None);
    seed_reference_ontology(store, &owner).await;
    ingest_batch(
        store,
        &owner,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect("the owner claims the namespace");

    let intruder = ctx_as(tenant, &scope, None, producer_b());

    // A new object under someone else's namespace.
    let error = ingest_batch(
        store,
        &intruder,
        batch(vec![mirror_node("sys", "99")], Vec::new()),
    )
    .await
    .expect_err("another producer may not write this namespace");
    assert!(
        matches!(&error, GraphStoreError::SourceNamespaceForbidden { namespace } if namespace == "sys"),
        "a namespace denial is its own error, not a not-found: {error:?}"
    );

    // And an overwrite of the owner's existing object.
    let error = ingest_batch(
        store,
        &intruder,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect_err("an update is re-authorized against the owner, not only an insert");
    assert!(
        matches!(error, GraphStoreError::SourceNamespaceForbidden { .. }),
        "{error:?}"
    );

    // Nothing of the intruder's batch landed.
    assert!(
        store
            .get_node(&owner, &"sys:repo:99".to_owned(), 10)
            .await
            .is_err(),
        "a refused batch commits nothing"
    );
}

/// Ownership moves one way only: through the administrative flow. Afterwards
/// the new owner writes and the old one is refused, and the row says who moved
/// it and from whom — the audit trail of the one act that can move a boundary.
pub async fn a_transfer_moves_the_namespace_and_records_who_moved_it(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let first = ctx(tenant, &scope, None);
    seed_reference_ontology(store, &first).await;
    ingest_batch(
        store,
        &first,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect("the first producer claims the namespace");

    let admin = ctx_as(tenant, &scope, None, editor());
    let moved = store
        .transfer_source_namespace(&admin, "sys", &producer_b().principal())
        .await
        .expect("the administrative flow moves the namespace");
    assert_eq!(moved.owner_principal, producer_b().principal());
    assert_eq!(
        moved.previous_owner.as_deref(),
        Some(writer().principal().as_str()),
        "the row records whom it was taken from"
    );
    assert_eq!(
        moved.transferred_by.as_ref(),
        Some(&editor()),
        "and who took it"
    );

    // The new owner writes; the previous one no longer can.
    let second = ctx_as(tenant, &scope, None, producer_b());
    ingest_batch(
        store,
        &second,
        batch(vec![mirror_node("sys", "50")], Vec::new()),
    )
    .await
    .expect("the new owner writes the namespace");
    let error = ingest_batch(
        store,
        &first,
        batch(vec![mirror_node("sys", "51")], Vec::new()),
    )
    .await
    .expect_err("the previous owner is refused after the transfer");
    assert!(
        matches!(error, GraphStoreError::SourceNamespaceForbidden { .. }),
        "{error:?}"
    );

    // The rows the first producer created still say it created them: the
    // registry moved, provenance did not.
    store
        .get_node(&second, &"sys:repo:42".to_owned(), 10)
        .await
        .expect("the object it created is still there, and readable by the new owner");
}

/// `source` in an owned node's payload is a payload field, not a boundary: it
/// claims nothing, and it authorizes nothing.
pub async fn an_owned_nodes_source_field_claims_no_namespace(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_reference_ontology(store, &ctx).await;

    let mut owned = node("owned-1", "one");
    owned.payload = Some(serde_json::json!({
        "source": { "system": "sys", "kind": "repo", "native_id": "42" }
    }));
    ingest_batch(store, &ctx, batch(vec![owned], Vec::new()))
        .await
        .expect("an owned node with a source-shaped payload is just a payload");

    assert!(
        store
            .list_source_namespaces(&ctx)
            .await
            .expect("the registry reads")
            .is_empty(),
        "an owned node claims no namespace"
    );

    // And the namespace is still free for the producer that does own it.
    let other = ctx_as(tenant, &scope, None, producer_b());
    ingest_batch(
        store,
        &other,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect("the reference producer claims a namespace no owned node took");
}

// --- readiness ----------------------------------------------------------------

/// The matrix's aggregate rule, and the one row that contradicts it.
///
/// `fr-readiness` is per capability, not one boolean: a component is healthy,
/// degraded or unhealthy, and only *some* states take the gear out of service.
/// The embedding-space row is the case worth pinning — it is `unhealthy` and
/// the gear stays ready, because a mismatch blocks the vector arms and nothing
/// else. A conformance case rather than a unit test because the probe is the
/// store's, and the two stores must answer the same shape.
pub async fn readiness_reports_every_capability_and_only_some_block_service(
    store: &dyn GraphStoreV1,
) {
    use graph_storage_sdk::models::{ComponentReadiness, Readiness, ReadinessState};

    let rows = store.probe_readiness().await;
    let named: Vec<&str> = rows.iter().map(|row| row.component.as_str()).collect();
    assert!(
        named.contains(&graph_storage_sdk::models::DATABASE),
        "every store answers for its own storage: {named:?}"
    );
    for row in &rows {
        match row.state {
            graph_storage_sdk::models::ReadinessState::Healthy => assert!(
                row.problem.is_none(),
                "a healthy component names no problem: {row:?}"
            ),
            _ => assert!(
                row.problem.is_some() && row.recovery.is_some(),
                "a non-healthy component names its problem and what it waits on: {row:?}"
            ),
        }
    }

    let space_mismatch = ComponentReadiness::new(
        graph_storage_sdk::models::EMBEDDING_SPACE,
        ReadinessState::Unhealthy,
        "stored vectors belong to another space",
        "vector and hybrid search",
        "re-embed",
    );
    assert!(
        Readiness::of(vec![space_mismatch.clone()]).ready,
        "an embedding-space mismatch blocks the vector arms and leaves the gear ready"
    );
    let database_down = ComponentReadiness::new(
        graph_storage_sdk::models::DATABASE,
        ReadinessState::Unhealthy,
        "unreachable",
        "everything",
        "connectivity",
    );
    assert!(
        !Readiness::of(vec![space_mismatch, database_down]).ready,
        "an unreachable database admits no traffic at all"
    );
}

// --- scope replacement: the removal half --------------------------------------

/// A scope-managed node under `repository = acme/infra`.
fn scoped_node(key: &str, repository: &str) -> NodeSpec {
    NodeSpec {
        node_key: key.to_owned(),
        type_id: OWNED.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(serde_json::json!({ "repository": repository })),
        ..NodeSpec::default()
    }
}

fn replacing(generation: i64) -> ReplaceScope {
    ReplaceScope {
        attribute: "repository".to_owned(),
        value: "acme/infra".to_owned(),
        generation,
    }
}

fn batch_replacing(nodes: Vec<NodeSpec>, edges: Vec<EdgeSpec>, generation: i64) -> IngestRequest {
    IngestRequest {
        replace_scope: Some(replacing(generation)),
        ..batch(nodes, edges)
    }
}

/// PRD § 9 criterion 2, the half that was missing: a re-import is the whole of
/// its scope, so what it no longer names is gone.
///
/// Removal is a hard delete rather than a tombstone, and the second half of
/// this case is why: a tombstoned key is not reusable before purge, so
/// tombstoning here would make the *next* import of the same object a
/// conflict — the opposite of what a replacement is for.
pub async fn scope_replacement_removes_what_the_batch_no_longer_names(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("in-scope-1", "acme/infra"),
                scoped_node("in-scope-2", "acme/infra"),
                scoped_node("elsewhere", "acme/web"),
            ],
            Vec::new(),
            1,
        ),
    )
    .await
    .expect("the first snapshot lands");

    // The second snapshot names only one of them.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![scoped_node("in-scope-1", "acme/infra")], Vec::new(), 2),
    )
    .await
    .expect("the second snapshot lands");
    assert_eq!(
        outcome.counts.scope_removed_nodes, 1,
        "exactly the one the batch stopped naming"
    );

    store
        .get_node(&ctx, &"in-scope-1".to_owned(), 10)
        .await
        .expect("what the batch re-supplied stays");
    assert!(
        store
            .get_node(&ctx, &"in-scope-2".to_owned(), 10)
            .await
            .is_err(),
        "what it no longer names is gone"
    );
    store
        .get_node(&ctx, &"elsewhere".to_owned(), 10)
        .await
        .expect("another scope is untouched: membership is the payload attribute");

    // The removed key is reusable at once: a hard delete, not a tombstone.
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("in-scope-1", "acme/infra"),
                scoped_node("in-scope-2", "acme/infra"),
            ],
            Vec::new(),
            3,
        ),
    )
    .await
    .expect("a later import re-adds the same key");
}

/// An empty replacement is the scope's erasure: a snapshot that names nothing
/// removes every node and every static edge of the scope, and nothing of
/// another. A consumer that erases one subject's data does it this way rather
/// than by tombstoning, so the contract is pinned here, not inferred from the
/// general case. What it does *not* remove -- a node a live analysis edge
/// still references -- is the case below.
pub async fn an_empty_replacement_removes_the_whole_scope(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("subject-a", "acme/infra"),
                scoped_node("subject-b", "acme/infra"),
                scoped_node("someone-else", "acme/web"),
            ],
            vec![edge("subject-a", "subject-b")],
            1,
        ),
    )
    .await
    .expect("the snapshot lands");

    let outcome = ingest_batch(store, &ctx, batch_replacing(Vec::new(), Vec::new(), 2))
        .await
        .expect("an empty snapshot is a valid replacement");
    assert_eq!(
        (
            outcome.counts.scope_removed_nodes,
            outcome.counts.scope_removed_edges
        ),
        (2, 1),
        "both nodes and their static edge are removed"
    );
    for gone in ["subject-a", "subject-b"] {
        assert!(
            store.get_node(&ctx, &gone.to_owned(), 10).await.is_err(),
            "`{gone}` is gone"
        );
    }
    store
        .get_node(&ctx, &"someone-else".to_owned(), 10)
        .await
        .expect("another scope is untouched");
}

/// The other half of criterion 2, and the principle behind it
/// (`principle-provenance-survives-resync`): a re-import removes what it
/// re-derives and never what was concluded about it.
pub async fn scope_replacement_preserves_analysis_edges_and_their_endpoints(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: ANALYSIS.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{ANALYSIS}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~" }]
        }),
    });
    store
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");

    // Two scoped nodes, one static edge between them, and one analysis edge
    // carrying provenance.
    let analysis = EdgeSpec {
        type_id: ANALYSIS.to_owned(),
        src_node_key: "concluded-about".to_owned(),
        dst_node_key: "also-concluded".to_owned(),
        payload: Some(serde_json::json!({
            "provenance": {
                "produced_by": {
                    "subject_id": "00000000-0000-0000-0000-0000000000aa",
                    "subject_type": "gts.cf.core.security.subject_service.v1~"
                },
                "method": "static-analysis"
            }
        })),
        ..EdgeSpec::default()
    };
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("concluded-about", "acme/infra"),
                scoped_node("also-concluded", "acme/infra"),
                scoped_node("plain", "acme/infra"),
            ],
            vec![edge("concluded-about", "plain"), analysis],
            1,
        ),
    )
    .await
    .expect("the first snapshot lands");

    // A snapshot that names none of them.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![scoped_node("kept", "acme/infra")], Vec::new(), 2),
    )
    .await
    .expect("the second snapshot lands");

    // `plain` had only a static edge, so both it and the edge go.
    assert!(
        store.get_node(&ctx, &"plain".to_owned(), 10).await.is_err(),
        "a node held only by static content is removed with it"
    );
    assert!(
        outcome.counts.scope_removed_edges >= 1,
        "the static edge is removed: {:?}",
        outcome.counts
    );

    // The two endpoints of the analysis edge stay, and so does the edge.
    let src = store
        .get_node(&ctx, &"concluded-about".to_owned(), 10)
        .await
        .expect("an endpoint of an analysis edge survives the re-import");
    store
        .get_node(&ctx, &"also-concluded".to_owned(), 10)
        .await
        .expect("and so does the other one");
    assert!(
        src.adjacency
            .iter()
            .any(|entry| entry.edge_type_id == ANALYSIS),
        "the conclusion itself survives: {:?}",
        src.adjacency
    );
}

/// A snapshot converges on its edges, not only on its nodes.
///
/// The removal used to be reckoned entirely through nodes: an edge went only
/// when one of its endpoints was stale. So an edge the producer stopped
/// declaring while re-supplying both of its endpoints was never stale, never
/// removed, and stayed visible for good -- and replaying the same snapshot
/// could not repair it, because the replay is what keeps the endpoints alive.
/// Traversal and search kept serving a relationship the source had deleted.
///
/// Parallel edges have the same shape: dropping one of several edges that
/// differ only by `discriminator` leaves both endpoints and every sibling in
/// place, so nothing about the nodes says anything happened.
pub async fn scope_replacement_removes_an_edge_whose_endpoints_remain(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: ANALYSIS.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{ANALYSIS}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~" }]
        }),
    });
    store
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");

    let parallel = |discriminator: &str| EdgeSpec {
        discriminator: Some(discriminator.to_owned()),
        ..edge("left", "right")
    };
    let conclusion = EdgeSpec {
        type_id: ANALYSIS.to_owned(),
        src_node_key: "left".to_owned(),
        dst_node_key: "right".to_owned(),
        payload: Some(serde_json::json!({
            "provenance": {
                "produced_by": {
                    "subject_id": "00000000-0000-0000-0000-0000000000aa",
                    "subject_type": "gts.cf.core.security.subject_service.v1~"
                },
                "method": "static-analysis"
            }
        })),
        ..EdgeSpec::default()
    };
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("left", "acme/infra"),
                scoped_node("right", "acme/infra"),
            ],
            vec![
                edge("left", "right"),
                parallel("second"),
                parallel("third"),
                conclusion,
            ],
            1,
        ),
    )
    .await
    .expect("the first snapshot lands");

    // The second snapshot keeps both nodes and one of the three static edges.
    // Nothing about the nodes changes, so the node reckoning sees no work.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("left", "acme/infra"),
                scoped_node("right", "acme/infra"),
            ],
            vec![parallel("second")],
            2,
        ),
    )
    .await
    .expect("the second snapshot lands");

    assert_eq!(
        outcome.counts.scope_removed_nodes, 0,
        "no node departs, which is exactly why this case exists"
    );
    assert_eq!(
        outcome.counts.scope_removed_edges, 2,
        "the undeclared static edge and the undeclared parallel one go: {:?}",
        outcome.counts
    );

    let left = store
        .get_node(&ctx, &"left".to_owned(), 10)
        .await
        .expect("both endpoints were re-supplied and stay");
    store
        .get_node(&ctx, &"right".to_owned(), 10)
        .await
        .expect("both endpoints were re-supplied and stay");

    let statics = static_discriminators(store, &ctx, &left.adjacency).await;
    assert_eq!(
        statics,
        vec![Some("second".to_owned())],
        "only the re-declared edge survives: {:?}",
        left.adjacency
    );

    assert!(
        left.adjacency
            .iter()
            .any(|entry| entry.edge_type_id == ANALYSIS),
        "an analysis edge is a conclusion, not part of the declared snapshot, \
         so omitting it does not delete it: {:?}",
        left.adjacency
    );
}

/// An edge belongs to the scope that declared it, and no other may take it.
///
/// The companion case below proves one scope's replacement leaves another's
/// edges alone -- and could not see this, because each scope there declares
/// an edge of its own: different discriminators, different keys, no collision
/// to resolve. The question this asks is what happens when the keys *are* the
/// same.
///
/// The answer used to be that ownership followed whoever wrote last. A second
/// scope re-declaring the edge took it, and from then on the first scope's
/// replacement no longer removed it while the second one's did -- the producer
/// that lost it was told nothing, and found out only when its own snapshot
/// stopped converging. That is the union state the scope registry already
/// refuses for a whole scope, so an edge answers the same way.
pub async fn an_edge_is_not_taken_from_the_scope_that_declared_it(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    // Both nodes satisfy both scope attributes, so either scope may speak
    // about them -- which is what makes the collision reachable at all.
    let shared = |key: &str| NodeSpec {
        node_key: key.to_owned(),
        type_id: OWNED.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(serde_json::json!({
            "repository": "acme/infra",
            "component": "auth",
        })),
        ..NodeSpec::default()
    };
    // One edge, one key: no discriminator to tell two declarations apart.
    let contested = || edge("first", "second");

    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![shared("first"), shared("second")],
            vec![contested()],
            1,
        ),
    )
    .await
    .expect("the repository scope declares the edge");

    let stolen = ingest_batch(
        store,
        &ctx,
        IngestRequest {
            replace_scope: Some(ReplaceScope {
                attribute: "component".to_owned(),
                value: "auth".to_owned(),
                generation: 1,
            }),
            ..batch(vec![shared("first"), shared("second")], vec![contested()])
        },
    )
    .await
    .expect_err("the component scope may not take it");
    assert!(
        matches!(stolen, GraphStoreError::Conflict { .. }),
        "a contested edge is a conflict the caller can act on, not a silent \
         transfer: {stolen:?}"
    );

    // And the edge is still the first scope's: its replacement removes it,
    // which is the observable half of ownership.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![shared("first"), shared("second")], Vec::new(), 2),
    )
    .await
    .expect("the owner re-declares itself without the edge");
    assert_eq!(
        outcome.counts.scope_removed_edges, 1,
        "the edge left with the scope that still owned it: {:?}",
        outcome.counts
    );
}

/// Two scopes may share endpoint nodes, and neither may remove the other's
/// edges.
///
/// This is why the edge carries the scope that declared it rather than being
/// reckoned about through its endpoints. Membership is a payload attribute,
/// and one node can satisfy two of them -- a repository *and* a component --
/// so "every edge between nodes of this scope" is not a description of what
/// this scope declared. It is a description of what happens to be nearby.
pub async fn one_replacement_does_not_take_another_scopes_edges(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    // Both nodes carry both attributes, so both scopes own both nodes.
    let shared = |key: &str| NodeSpec {
        node_key: key.to_owned(),
        type_id: OWNED.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(serde_json::json!({
            "repository": "acme/infra",
            "component": "auth",
        })),
        ..NodeSpec::default()
    };
    let by_component =
        |nodes: Vec<NodeSpec>, edges: Vec<EdgeSpec>, generation: i64| IngestRequest {
            replace_scope: Some(ReplaceScope {
                attribute: "component".to_owned(),
                value: "auth".to_owned(),
                generation,
            }),
            ..batch(nodes, edges)
        };
    let from_repository = EdgeSpec {
        discriminator: Some("declared-by-repository".to_owned()),
        ..edge("one", "two")
    };
    let from_component = EdgeSpec {
        discriminator: Some("declared-by-component".to_owned()),
        ..edge("one", "two")
    };

    ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![shared("one"), shared("two")], vec![from_repository], 1),
    )
    .await
    .expect("the repository scope declares its edge");
    ingest_batch(
        store,
        &ctx,
        by_component(vec![shared("one"), shared("two")], vec![from_component], 1),
    )
    .await
    .expect("the component scope declares its own");

    // The repository scope now re-declares itself with no edges at all.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![shared("one"), shared("two")], Vec::new(), 2),
    )
    .await
    .expect("the repository scope re-declares itself");

    assert_eq!(
        outcome.counts.scope_removed_edges, 1,
        "it removes its own edge and only its own: {:?}",
        outcome.counts
    );

    let one = store
        .get_node(&ctx, &"one".to_owned(), 10)
        .await
        .expect("the shared node stays");
    let surviving = static_discriminators(store, &ctx, &one.adjacency).await;
    assert_eq!(
        surviving,
        vec![Some("declared-by-component".to_owned())],
        "the other scope's edge is untouched: {:?}",
        one.adjacency
    );
}

/// The discriminators of the static edges an adjacency names, sorted.
///
/// Adjacency carries the edge key rather than the discriminator, so the edge
/// itself has to be read to tell two parallel edges apart -- which is also a
/// small check that the two surfaces name edges the same way.
async fn static_discriminators(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    adjacency: &[graph_storage_sdk::models::AdjacencyEntry],
) -> Vec<Option<String>> {
    let mut found = Vec::new();
    for entry in adjacency.iter().filter(|e| e.edge_type_id == LINK) {
        let view = store
            .get_edge(ctx, &entry.edge_key)
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "adjacency names edge `{}`, which reads: {error}",
                    entry.edge_key
                )
            });
        found.push(view.discriminator);
    }
    found.sort();
    found
}

/// Obligation 2 of the store contract, which the suite's header has claimed
/// since the beginning with no case behind it: two concurrent replacements of
/// one scope serialize rather than union.
///
/// The assertion holds whichever of them reaches the fence first, and that is
/// the point. If the higher generation lands first, the lower one is refused
/// as stale; if the lower lands first, the higher one's removal takes what it
/// wrote. Either way the scope ends up holding exactly one snapshot — never
/// both — and the recorded generation is the higher one.
pub async fn two_replacements_of_one_scope_serialize(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    // Two *tasks*, not two futures joined on one. `tokio::join!` polls both on
    // the same task, so whatever runtime flavour the test asks for, one of
    // them can run its whole fence-check-and-write path before the other is
    // polled at all — which is the sequential case, and the sequential case
    // passes whether the fence is a lock or three unguarded statements. Two
    // spawned tasks on a multi-threaded runtime can genuinely be inside the
    // store at once; the barrier holds them until both are ready to enter, so
    // they start together rather than one ingest after another.
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let replace = |generation: i64, key: &'static str| {
        let store = std::sync::Arc::clone(&store);
        let gate = std::sync::Arc::clone(&gate);
        tokio::spawn(async move {
            let scope = AccessScope::for_tenant(tenant);
            let ctx = ctx(tenant, &scope, None);
            let request =
                batch_replacing(vec![scoped_node(key, "acme/infra")], Vec::new(), generation);
            gate.wait().await;
            ingest_batch(store.as_ref(), &ctx, request).await
        })
    };
    let higher_task = replace(2, "from-higher");
    let lower_task = replace(1, "from-lower");
    let first = higher_task.await.expect("the task does not panic");
    let second = lower_task.await.expect("the task does not panic");

    assert!(
        first.is_ok(),
        "the higher generation is never the one refused: {first:?}"
    );
    if let Err(error) = &second {
        assert!(
            matches!(error, GraphStoreError::StaleGeneration { .. }),
            "a loser is refused as stale, not as something else: {error:?}"
        );
    }

    store
        .get_node(&reader, &"from-higher".to_owned(), 10)
        .await
        .expect("the higher generation's content is what remains");
    assert!(
        store
            .get_node(&reader, &"from-lower".to_owned(), 10)
            .await
            .is_err(),
        "the two snapshots never union: the lower generation's node is not there"
    );

    // And the fence records the higher generation, so a replay of the lower
    // one is refused from now on.
    let error = ingest_batch(
        store.as_ref(),
        &reader,
        batch_replacing(vec![scoped_node("from-lower", "acme/infra")], Vec::new(), 1),
    )
    .await
    .expect_err("the recorded generation is the higher one");
    assert!(
        matches!(
            error,
            GraphStoreError::StaleGeneration {
                recorded: 2,
                offered: 1
            }
        ),
        "{error:?}"
    );
}

/// Every update of a node advances its version by one, whoever else is
/// writing.
///
/// `version` is the only optimistic-concurrency token this gear hands a
/// caller, and it was advanced the same way the graph revision was: read the
/// row, add one in Rust, write the number back. Two ingests of one node both
/// read `N`; the second waits on the row lock and then writes its own stale
/// `N + 1`. Two distinct states then share a version, so an
/// `expected_version` that should have failed passes -- the caller is told
/// its read was current when the node had moved under it.
///
/// The version is not readable, only comparable, so that is how this asks:
/// after eight updates on top of the first write, exactly `9` is accepted.
/// Under the old arithmetic fewer increments land and `9` is refused.
///
/// Against a store that serializes whole ingests -- the in-memory one takes
/// one lock for the entire call -- the concurrency here is structural rather
/// than real, and the case proves the counting instead. The race itself is
/// exercised on `PostgreSQL`.
pub async fn every_update_of_a_node_advances_its_version(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    const WRITERS: usize = 8;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    let revise = |name: &str| batch(vec![node("versioned", name)], Vec::new());
    ingest_batch(store.as_ref(), &reader, revise("first"))
        .await
        .expect("the node is created at version 1");

    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut tasks = Vec::with_capacity(WRITERS);
    for index in 0..WRITERS {
        let store = std::sync::Arc::clone(&store);
        let gate = std::sync::Arc::clone(&gate);
        tasks.push(tokio::spawn(async move {
            let scope = AccessScope::for_tenant(tenant);
            let ctx = ctx(tenant, &scope, None);
            // A distinct name each, so every one of them is a real update
            // rather than a convergent replay that changes nothing.
            let request = batch(
                vec![node("versioned", &format!("revision-{index}"))],
                Vec::new(),
            );
            gate.wait().await;
            ingest_batch(store.as_ref(), &ctx, request).await
        }));
    }
    for task in tasks {
        task.await
            .expect("the task does not panic")
            .expect("the update commits");
    }

    // One create plus eight updates is version nine: the read says so, and
    // the store accepts a write offering exactly that.
    let expected = i64::try_from(WRITERS + 1).expect("the writer count fits an i64");
    let read = store
        .get_node(&reader, &"versioned".to_owned(), 1)
        .await
        .expect("the node reads");
    assert_eq!(
        read.envelope.version,
        Some(expected),
        "the read reports the version"
    );
    let mut probe = batch(vec![node("versioned", "probe")], Vec::new());
    probe.nodes[0].expected_version = Some(expected);
    ingest_batch(store.as_ref(), &reader, probe)
        .await
        .unwrap_or_else(|error| {
            panic!(
                "after one create and {WRITERS} updates the version is {}: {error}",
                WRITERS + 1
            )
        });
}

/// Two writers offering the same expected version: exactly one of them wins.
///
/// The check used to be a branch above the statement -- read the row, compare,
/// then write -- which is two moments with a concurrent ingest fitting between
/// them. Both writers could read the same version, both could pass the
/// comparison, and both could write. The comparison is in the statement now,
/// so the loser matches no rows and is told.
pub async fn two_writers_with_one_expected_version_do_not_both_win(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store.as_ref(),
        &reader,
        batch(vec![node("contested", "first")], Vec::new()),
    )
    .await
    .expect("the node is created at version 1");

    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let attempt = |name: &'static str| {
        let store = std::sync::Arc::clone(&store);
        let gate = std::sync::Arc::clone(&gate);
        tokio::spawn(async move {
            let scope = AccessScope::for_tenant(tenant);
            let ctx = ctx(tenant, &scope, None);
            let mut request = batch(vec![node("contested", name)], Vec::new());
            request.nodes[0].expected_version = Some(1);
            gate.wait().await;
            ingest_batch(store.as_ref(), &ctx, request).await
        })
    };
    // Both spawned before either is awaited. Awaiting the first here would
    // leave it waiting at a barrier for a participant that does not exist
    // yet, which is a hang rather than a failure -- the shape this suite's
    // other races already use for that reason.
    let first_task = attempt("from-one");
    let second_task = attempt("from-two");
    let first = first_task.await.expect("the task does not panic");
    let second = second_task.await.expect("the task does not panic");

    let winners = usize::from(first.is_ok()) + usize::from(second.is_ok());
    assert_eq!(
        winners, 1,
        "one writer holds version 1 and the other does not: {first:?} / {second:?}"
    );
}

/// Two concurrent updates of one type never share a revision.
///
/// `revision` is the type's own fencing token: a read at the previous revision
/// could refuse a filter the new definition admits, so a consumer caching by
/// it must never see two different definitions under one number. The update
/// used to read `revision`, compute `N + 1` in Rust and write that literal
/// filtered on the row id alone -- the same read-compute-write already fixed
/// for the graph revision and for `node.version`, and left in place here. Two
/// registrations both reading `N` both wrote `N + 1`, and one accepted change
/// went unaccounted for.
///
/// The invariant is arithmetic and so does not depend on who wins: the
/// revision advances exactly once per accepted update. Both attempts offer the
/// same widening, so whichever lands second finds its schema already stored
/// and converges without advancing anything -- one `Updated`, one revision.
/// Under the old code a lost update reported `Updated` as well, and the count
/// and the revision stopped agreeing.
pub async fn two_type_updates_do_not_share_one_revision(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(requirement_v1());
    store
        .register_types(&reader, types)
        .await
        .expect("the ontology registers");

    let before = store
        .get_type(&reader, &EVOLVING.to_owned())
        .await
        .expect("the type is readable")
        .revision;

    // A widened enum: compatible from the schemas alone, so both attempts are
    // admissible and neither needs to read a row.
    let widened = || {
        requirement_revision(
            &requirement_properties(&["proposed", "approved", "done"], false, false),
            &["key", "statement"],
            &["/payload/status"],
        )
    };

    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let attempt = || {
        let store = std::sync::Arc::clone(&store);
        let gate = std::sync::Arc::clone(&gate);
        let registration = widened();
        tokio::spawn(async move {
            let scope = AccessScope::for_tenant(tenant);
            let ctx = ctx(tenant, &scope, None);
            gate.wait().await;
            store
                .register_types_with(&ctx, vec![registration], update_options())
                .await
        })
    };
    // Spawned before either is awaited, as the other races here are.
    let first_task = attempt();
    let second_task = attempt();
    let first = first_task.await.expect("the task does not panic");
    let second = second_task.await.expect("the task does not panic");

    let updates: usize = [&first, &second]
        .into_iter()
        .map(|outcome| match outcome {
            Ok(registered) => registered
                .iter()
                .filter(|r| r.outcome == graph_storage_sdk::models::TypeOutcome::Updated)
                .count(),
            // A compare-and-set loser is a conflict, which is an answer and
            // not a failure of this case.
            Err(GraphStoreError::Conflict { .. }) => 0,
            Err(other) => panic!("unexpected refusal: {other}"),
        })
        .sum();

    let after = store
        .get_type(&reader, &EVOLVING.to_owned())
        .await
        .expect("the type is readable")
        .revision;

    let advanced = usize::try_from(after - before).expect("a revision never goes backwards");
    assert_eq!(
        advanced, updates,
        "the revision advances once per accepted update: {updates} update(s) took it from \
         {before} to {after}"
    );
}

/// A delete racing an upsert of the same node: the answer is one of two, and
/// the row agrees with it.
///
/// `upsert_node` reads the row, sees no tombstone, and then writes. Those are
/// two moments, and a `soft_delete` that commits between them used to leave
/// the check passed and the write unguarded -- the update matched on id alone,
/// so it rewrote a row that was by then a tombstone and answered `Updated`.
/// The filter is in the statement now, so the loser matches nothing.
///
/// **What this case proves, and what carries the rest.** It drives the new
/// write-time branch under real contention and pins that the branch answers
/// correctly: the only refusal available here is the tombstone conflict, and
/// after either outcome the key reads as gone.
///
/// The window is genuinely reached. The two tombstone refusals word
/// themselves differently on purpose -- the pre-read check says a key "is
/// tombstoned", the write-time filter says it "was tombstoned while this write
/// was being prepared" -- and a measured run of sixteen rounds against
/// `PostgreSQL` 19 produced both, along with rounds the upsert simply won.
/// Every round that reported the second wording is a round the old code would
/// have answered `Updated` on, having rewritten a row that was already a
/// tombstone.
///
/// The assertions still do not *require* the window to be hit, because
/// requiring it would be a flake on a machine that schedules differently. That
/// is the one thing this case leaves to construction rather than to evidence,
/// and construction covers it: the filter is in the statement, so the
/// guarantee is a property of the SQL rather than of an interleaving. Forcing
/// the window would need a hook holding `upsert_node` between its read and its
/// write, and the store has none; the content of a tombstoned row cannot be
/// read back to reconstruct the order either, since a tombstone reads as
/// `NotFound`.
pub async fn a_delete_racing_an_upsert_leaves_no_rewritten_tombstone(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    // Sixteen rounds rather than one: the window is narrow, and a single
    // round would mostly exercise the two orderings that were never in
    // question -- the delete landing wholly before the read, or wholly after
    // the write.
    for round in 0..16 {
        let key = format!("raced-{round}");
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(vec![node(&key, "before")], Vec::new()),
        )
        .await
        .expect("the node is created");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let writer = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let key = key.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                ingest_batch(
                    store.as_ref(),
                    &ctx,
                    batch(vec![node(&key, "after")], Vec::new()),
                )
                .await
            })
        };
        let deleter = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let key = key.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                store.soft_delete(&ctx, DeleteRequest::Node(key)).await
            })
        };
        // Both spawned before either is awaited, for the reason the other
        // races in this file spell out: awaiting the first leaves it at a
        // barrier nobody else has reached.
        let upserted = writer.await.expect("the writer task does not panic");
        let removal = deleter.await.expect("the deleter task does not panic");
        removal.expect("the delete succeeds whichever order it lands in");

        match upserted {
            Ok(_) => {}
            Err(GraphStoreError::NodeKeyTombstoned { ref node_key, .. }) => {
                assert_eq!(*node_key, key);
            }
            Err(other) => panic!("unexpected refusal for {key}: {other}"),
        }

        assert!(
            matches!(
                store.get_node(&reader, &key, 0).await,
                Err(GraphStoreError::NotFound)
            ),
            "whichever way the race went, the key is tombstoned afterwards: {key}"
        );
    }
}

/// The edge half of the delete-versus-upsert race, and it answers the
/// opposite way on purpose.
///
/// A tombstoned node key is not reusable before purge, so `upsert_node`
/// refuses it and its write filters on `deleted_at IS NULL`. An edge is the
/// other decision: re-asserting a relationship that was deleted brings it
/// back, and `upsert_edge` clears `deleted_at` as part of the update. The two
/// paths look alike enough that the node's filter is the obvious thing to
/// copy across, and copying it would turn every legitimate re-assertion of a
/// deleted edge into a conflict -- silently, since a tombstoned edge reads as
/// absent and the producer would see only a refusal it could never clear.
///
/// So this case pins the difference rather than the similarity. The
/// sequential half states the contract outright; the raced half puts the
/// delete and the upsert in the same window the node case uses and requires
/// that no ordering of them produces a tombstone refusal.
pub async fn a_deleted_edge_is_revived_by_the_next_upsert(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    // A payload, so a re-assertion is an update rather than the convergent
    // no-op an identical body would be.
    let linking = |note: &str| EdgeSpec {
        payload: Some(serde_json::json!({ "note": note })),
        ..edge("link-a", "link-b")
    };

    ingest_batch(
        store.as_ref(),
        &reader,
        batch(
            vec![node("link-a", "a"), node("link-b", "b")],
            vec![linking("first")],
        ),
    )
    .await
    .expect("the edge is created");

    let key = store
        .get_node(&reader, &"link-a".to_owned(), 10)
        .await
        .expect("the endpoint reads")
        .adjacency
        .first()
        .expect("the edge is adjacent")
        .edge_key
        .clone();

    store
        .soft_delete(&reader, DeleteRequest::Edge(key.clone()))
        .await
        .expect("the edge is tombstoned");
    assert!(
        store.get_edge(&reader, &key).await.is_err(),
        "a tombstoned edge reads as absent"
    );

    ingest_batch(
        store.as_ref(),
        &reader,
        batch(Vec::new(), vec![linking("again")]),
    )
    .await
    .expect("re-asserting a deleted relationship revives it, it is not a conflict");
    assert!(
        store.get_edge(&reader, &key).await.is_ok(),
        "the revived edge reads live again"
    );

    // And the same thing with the two in one window. Sixteen rounds for the
    // reason the node case gives: one round mostly lands the two orderings
    // that were never in question.
    for round in 0..16 {
        store
            .soft_delete(&reader, DeleteRequest::Edge(key.clone()))
            .await
            .expect("the edge is tombstoned again");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let writer = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let spec = linking(&format!("round-{round}"));
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                ingest_batch(store.as_ref(), &ctx, batch(Vec::new(), vec![spec])).await
            })
        };
        let deleter = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let key = key.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                store.soft_delete(&ctx, DeleteRequest::Edge(key)).await
            })
        };
        // Both spawned before either is awaited: awaiting the first leaves it
        // at a barrier nobody else has reached.
        let upserted = writer.await.expect("the writer task does not panic");
        deleter
            .await
            .expect("the deleter task does not panic")
            .expect("the delete succeeds whichever order it lands in");

        match upserted {
            Ok(_) => {}
            Err(GraphStoreError::Conflict { ref reason }) => assert!(
                !reason.contains("tombstone"),
                "an edge is revived rather than refused, got: {reason}"
            ),
            Err(other) => panic!("unexpected refusal in round {round}: {other}"),
        }

        // Whichever way the round went, the key is still usable: the store
        // converges on the next assertion rather than needing a purge first.
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(Vec::new(), vec![linking("settled")]),
        )
        .await
        .expect("the edge is assertable after the race");
        assert!(
            store.get_edge(&reader, &key).await.is_ok(),
            "round {round} left the edge unreachable"
        );
    }
}

/// One node is tombstoned once, however many deletes race for it.
///
/// The delete read the row live and then wrote by id alone, so two deletes
/// that both read before either committed both wrote: the second overwrote
/// the first's `deleted_at` and audit envelope, and both answered
/// `tombstoned_nodes: 1` for a single row. The count is what a producer
/// reconciles against and the envelope is who the audit trail names, so both
/// were wrong at once -- and the revision advanced twice for one change.
///
/// The write is now a compare-and-set on `deleted_at IS NULL`. A delete that
/// finds the row already gone settles as the no-op rule 3 of the Soft Delete
/// Contract calls for, rather than reporting a write it did not make: a
/// producer retrying a delete whose response was lost cannot tell "already
/// deleted" from "deleted by me", and must not be told the difference.
pub async fn two_deletes_of_one_node_tombstone_it_once(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    // Three incident edges, so the edge half of the answer is checked too: a
    // node's delete takes its edges with it, and the loser of the race must
    // neither tombstone them a second time nor report edges it did not write.
    const INCIDENT: usize = 3;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    for round in 0..16 {
        let key = format!("deleted-twice-{round}");
        let neighbours: Vec<String> = (0..INCIDENT)
            .map(|index| format!("neighbour-{round}-{index}"))
            .collect();
        let mut nodes = vec![node(&key, "here")];
        nodes.extend(neighbours.iter().map(|n| node(n, n)));
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(nodes, neighbours.iter().map(|n| edge(&key, n)).collect()),
        )
        .await
        .expect("the node and its edges are created");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let deleter = |()| {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let key = key.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                store.soft_delete(&ctx, DeleteRequest::Node(key)).await
            })
        };
        // Both spawned before either is awaited: awaiting the first leaves it
        // at a barrier nobody else has reached.
        let first = deleter(());
        let second = deleter(());
        let first = first
            .await
            .expect("the task does not panic")
            .expect("a delete racing another is not a failure");
        let second = second
            .await
            .expect("the task does not panic")
            .expect("a delete racing another is not a failure");

        assert_eq!(
            first.tombstoned_nodes + second.tombstoned_nodes,
            1,
            "round {round}: one row, so one tombstone between the two deletes"
        );
        assert_eq!(
            first.tombstoned_edges + second.tombstoned_edges,
            INCIDENT as u64,
            "round {round}: each incident edge is tombstoned once and reported once"
        );
        for neighbour in &neighbours {
            let adjacency = store
                .get_node(&reader, neighbour, 10)
                .await
                .unwrap_or_else(|error| panic!("round {round}: {neighbour} reads: {error}"))
                .adjacency;
            assert!(
                adjacency.is_empty(),
                "round {round}: the edge to {neighbour} went with the node"
            );
        }
        assert!(
            matches!(
                store.get_node(&reader, &key, 0).await,
                Err(GraphStoreError::NotFound)
            ),
            "round {round}: the node is gone afterwards"
        );
    }
}

/// Two batches that name the same new endpoint both land.
///
/// A phantom is materialized behind the caller's back: the batch named an
/// endpoint that did not exist and the gear created it. So two producers
/// whose edges reference the same not-yet-ingested node are both right, and
/// neither of them asked for that row. A plain insert made one of them lose
/// a unique violation, reported as a conflict on the whole batch -- which
/// for an edge batch of any size means discarding thousands of valid edges
/// over a node nothing in the request mentioned, with no way for the
/// producer to predict the collision or avoid it.
pub async fn two_batches_naming_one_new_endpoint_both_land(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    for round in 0..16 {
        let shared = format!("shared-endpoint-{round}");
        let sources = [format!("src-a-{round}"), format!("src-b-{round}")];
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(sources.iter().map(|k| node(k, k)).collect(), Vec::new()),
        )
        .await
        .expect("the two source nodes exist");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let writers: Vec<_> = sources
            .iter()
            .map(|src| {
                let store = std::sync::Arc::clone(&store);
                let gate = std::sync::Arc::clone(&gate);
                let spec = edge(src, &shared);
                tokio::spawn(async move {
                    let scope = AccessScope::for_tenant(tenant);
                    let ctx = ctx(tenant, &scope, None);
                    gate.wait().await;
                    ingest_batch(store.as_ref(), &ctx, batch(Vec::new(), vec![spec])).await
                })
            })
            .collect();

        for (index, writer) in writers.into_iter().enumerate() {
            writer
                .await
                .expect("the writer task does not panic")
                .unwrap_or_else(|error| {
                    panic!(
                        "round {round}, writer {index}: an endpoint both batches name is \
                         not a conflict either of them can act on: {error}"
                    )
                });
        }

        // One phantom, not two, and both edges hang off it.
        let endpoint = store
            .get_node(&reader, &shared, 10)
            .await
            .unwrap_or_else(|error| panic!("round {round}: the phantom endpoint reads: {error}"));
        assert_eq!(
            endpoint.adjacency.len(),
            2,
            "round {round}: both edges name the one materialized endpoint"
        );
    }
}

/// A scope whose replaced content is edges alone still converges.
///
/// Edge ownership is recorded on the edge row itself -- the scope attribute
/// and value it was declared under -- and is not derived from any node type
/// being scope-managed. So a producer whose scope names its nodes through a
/// type that is not managed still owns the edges it declares under that
/// scope, and a replacement that stops declaring one must remove it.
///
/// The endpoints here are of a type that opts out of scope management, so
/// no node of the scope can ever be stale and the node half of the
/// replacement has nothing to do; the edge half still does.
pub async fn an_edge_only_scope_drops_the_edges_it_stops_declaring(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    const UNMANAGED: &str =
        "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.unmanaged.v1~";

    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: UNMANAGED.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{UNMANAGED}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": { "scope_managed": false },
            "type": "object",
            "allOf": [
                { "$ref": format!("gts://{OWNED_FAMILY}") }
            ]
        }),
    });
    store
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");

    let endpoint = |key: &str| NodeSpec {
        node_key: key.to_owned(),
        type_id: UNMANAGED.to_owned(),
        name: Some(key.to_owned()),
        payload: Some(serde_json::json!({ "repository": "acme/infra" })),
        ..NodeSpec::default()
    };
    let endpoints = || vec![endpoint("edge-only-a"), endpoint("edge-only-b")];

    ingest_batch(
        store,
        &ctx,
        batch_replacing(endpoints(), vec![edge("edge-only-a", "edge-only-b")], 1),
    )
    .await
    .expect("the scope's first declaration commits");
    assert_eq!(
        store
            .get_node(&ctx, &"edge-only-a".to_owned(), 10)
            .await
            .expect("the endpoint reads")
            .adjacency
            .len(),
        1,
        "the declared edge is there"
    );

    // The same scope re-declared without the edge.
    ingest_batch(store, &ctx, batch_replacing(endpoints(), Vec::new(), 2))
        .await
        .expect("the replacement commits");
    assert!(
        store
            .get_node(&ctx, &"edge-only-a".to_owned(), 10)
            .await
            .expect("the endpoint still reads -- it is not managed, so it is not removed")
            .adjacency
            .is_empty(),
        "an edge the scope stopped declaring is gone, whatever its endpoints' type"
    );
}

/// A replacement does not delete a node that an ordinary ingest moved out of
/// the scope while the replacement was deciding.
///
/// The replacement reads the scope's members, decides which ones its batch no
/// longer names, and removes them. An ordinary ingest that changes a member's
/// scope attribute -- moving it out of the scope -- can commit between the
/// read and the removal. Both serial orders leave that node in the graph:
/// ingest-then-replace never sees it as a member, and replace-then-ingest
/// deletes it and the ingest writes it back. So whichever order the two land
/// in, a node the ingest reported writing must still be there; an interleaving
/// that loses it is a successful write the caller was told about and does not
/// have.
///
/// The ingest may instead be refused -- the replacement removed the row first
/// and the ingest's write found nothing -- and that is honest: it did not
/// claim a write it did not make.
pub async fn a_replacement_does_not_delete_what_an_ingest_moved_out_of_its_scope(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    const ROUNDS: usize = 32;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    let mut lost = Vec::new();
    for round in 0..ROUNDS {
        let generation = i64::try_from(round).expect("a handful of rounds") * 2 + 1;
        let moving = format!("moving-{round}");
        let staying = format!("staying-{round}");
        ingest_batch(
            store.as_ref(),
            &reader,
            batch_replacing(
                vec![
                    scoped_node(&moving, "acme/infra"),
                    scoped_node(&staying, "acme/infra"),
                ],
                Vec::new(),
                generation,
            ),
        )
        .await
        .expect("the scope's first declaration commits");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let replacer = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let staying = staying.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                // Names only `staying`, so `moving` is stale by this batch.
                ingest_batch(
                    store.as_ref(),
                    &ctx,
                    batch_replacing(
                        vec![scoped_node(&staying, "acme/infra")],
                        Vec::new(),
                        generation + 1,
                    ),
                )
                .await
            })
        };
        let mover = {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let moving = moving.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                // An ordinary ingest that takes the node out of the scope.
                ingest_batch(
                    store.as_ref(),
                    &ctx,
                    batch(vec![scoped_node(&moving, "acme/elsewhere")], Vec::new()),
                )
                .await
            })
        };
        let replacement = replacer.await.expect("the replacer does not panic");
        let ingest = mover.await.expect("the mover does not panic");
        replacement.expect("the replacement commits whichever order it lands in");

        if ingest.is_ok() && store.get_node(&reader, &moving, 0).await.is_err() {
            lost.push(round);
        }
    }
    assert!(
        lost.is_empty(),
        "an ingest reported writing a node that the concurrent replacement then \
         deleted, in rounds {lost:?} of {ROUNDS}: a successful write was lost"
    );
}

/// Two mutations of one tenant never share a revision.
///
/// The counter carries the Read Consistency Contract's central promise: a
/// revision advances if and only if stored state changed, so two reads at one
/// revision cannot observe different content. A read-compute-write breaks it
/// without breaking anything visible at the call site -- both ingests answer
/// success, both answer the same number, and the consumer that keyed a cache
/// or an event stream on it never learns that the second change happened.
///
/// Written as two spawned tasks for the same reason the scope race is: two
/// futures joined on one task cannot be inside the store at once, and the
/// sequential interleaving passes whether the increment is atomic or not.
pub async fn every_committed_mutation_gets_its_own_revision(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    /// Eight writers, not two. Two is enough to describe the race and not
    /// enough to lose it: the losing interleaving needs the second
    /// transaction to read the counter before the first commits, and with two
    /// transactions that window is a few milliseconds of one ingest. Eight
    /// released together from one barrier overlap reliably -- with the
    /// read-compute-write in place this case reported five distinct
    /// revisions for eight commits.
    ///
    /// On a store that serializes the whole of `ingest` under one lock the
    /// overlap cannot happen at all, and the case proves the arithmetic
    /// rather than the race. Which store does which is recorded where each
    /// harness wires this in.
    const WRITERS: usize = 8;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
    let mut tasks = Vec::with_capacity(WRITERS);
    for index in 0..WRITERS {
        let store = std::sync::Arc::clone(&store);
        let gate = std::sync::Arc::clone(&gate);
        tasks.push(tokio::spawn(async move {
            let scope = AccessScope::for_tenant(tenant);
            let ctx = ctx(tenant, &scope, None);
            // A distinct row each, so none is a convergent replay and every
            // one of them is obliged to advance the counter.
            let key = format!("rev-{index}");
            let request = batch(vec![node(&key, &key)], Vec::new());
            gate.wait().await;
            ingest_batch(store.as_ref(), &ctx, request).await
        }));
    }

    let mut revisions = Vec::with_capacity(WRITERS);
    for task in tasks {
        let outcome = task
            .await
            .expect("the task does not panic")
            .expect("the ingest commits");
        revisions.push(outcome.revision.revision);
    }

    let distinct: std::collections::BTreeSet<i64> = revisions.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        WRITERS,
        "every committed state gets its own revision, but {WRITERS} commits answered \
         {revisions:?}"
    );

    // The counter is a high-water mark, not merely a set of different
    // numbers: a later mutation is above all of them.
    let later = ingest_batch(
        store.as_ref(),
        &reader,
        batch(vec![node("rev-last", "last")], Vec::new()),
    )
    .await
    .expect("a later ingest commits");
    let highest = distinct.iter().copied().next_back().unwrap_or(0);
    assert!(
        later.revision.revision > highest,
        "the revision is monotonic: {} follows {highest}",
        later.revision.revision
    );

    // The other half of "if and only if": a replay that changes nothing
    // leaves the counter where it is.
    let replay = ingest_batch(
        store.as_ref(),
        &reader,
        batch(vec![node("rev-last", "last")], Vec::new()),
    )
    .await
    .expect("the convergent replay is accepted");
    assert_eq!(
        replay.revision.revision, later.revision.revision,
        "a batch that changed nothing does not advance the revision"
    );
}

// ---------------------------------------------------------------------------
// Both node families and both edge families, and the edge read
// ---------------------------------------------------------------------------

/// The ontology criterion 1 of PRD § 9 asks for, registered once: owned nodes,
/// reference nodes, static edges and analysis edges.
async fn seed_both_families(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    let mut batch = ontology_batch();
    for (type_id, base) in [
        (
            REFERENCE,
            "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~",
        ),
        (
            ANALYSIS,
            "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~",
        ),
    ] {
        batch.push(TypeRegistration {
            type_id: type_id.to_owned(),
            schema: serde_json::json!({
                "$id": format!("gts://{type_id}"),
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "allOf": [{ "$ref": base }]
            }),
        });
    }
    store
        .register_types(ctx, batch)
        .await
        .expect("the ontology registers");
}

/// An analysis edge with the provenance its family requires.
fn analysis_edge(src: &str, dst: &str, method: &str) -> EdgeSpec {
    EdgeSpec {
        type_id: ANALYSIS.to_owned(),
        src_node_key: src.to_owned(),
        dst_node_key: dst.to_owned(),
        payload: Some(serde_json::json!({
            "provenance": {
                "produced_by": {
                    "subject_id": "00000000-0000-0000-0000-0000000000aa",
                    "subject_type": "gts.cf.core.security.subject_service.v1~"
                },
                "method": method
            }
        })),
        ..EdgeSpec::default()
    }
}

/// Everything the read surfaces say about a set of nodes and every edge
/// incident to them, in a form two runs can be compared by.
///
/// Timestamps are included deliberately: "byte-identical state" is the
/// criterion, and an upsert that rewrote an unchanged row would move
/// `updated_at` while leaving every value the same.
async fn readable_state(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    keys: &[&str],
) -> serde_json::Value {
    let mut nodes = Vec::new();
    let mut edge_keys: Vec<String> = Vec::new();
    for key in keys {
        let view = store
            .get_node(ctx, &(*key).to_owned(), 50)
            .await
            .unwrap_or_else(|error| panic!("`{key}` is readable: {error}"));
        edge_keys.extend(view.adjacency.iter().map(|entry| entry.edge_key.clone()));
        nodes.push(serde_json::json!({
            "key": view.node_key,
            "type": view.type_id,
            "name": view.name,
            "payload": view.payload,
            "created_at": view.envelope.created_at.to_string(),
            "updated_at": view.envelope.updated_at.to_string(),
        }));
    }
    edge_keys.sort();
    edge_keys.dedup();

    let mut edges = Vec::new();
    for key in &edge_keys {
        // The key came from an adjacency entry, so the edge read must find
        // it: the two surfaces name edges the same way or one of them is
        // unusable from the other.
        let view = store
            .get_edge(ctx, key)
            .await
            .unwrap_or_else(|error| panic!("adjacency names edge `{key}`, which reads: {error}"));
        edges.push(serde_json::json!({
            "key": view.edge_key,
            "type": view.edge_type_id,
            "src": view.src,
            "dst": view.dst,
            "discriminator": view.discriminator,
            "payload": view.payload,
            "created_at": view.envelope.created_at.to_string(),
            "updated_at": view.envelope.updated_at.to_string(),
        }));
    }
    serde_json::json!({ "nodes": nodes, "edges": edges })
}

/// Criterion 1 of PRD § 9, end to end: a producer registers an ontology,
/// ingests one batch holding owned nodes, reference nodes and both edge
/// families, and re-runs the identical batch to the same graph.
///
/// The reference node is keyed by its full source triple and the analysis
/// edge carries provenance -- the two rules that make those families what
/// they are -- and both are read back rather than assumed from the counts.
pub async fn both_node_families_and_both_edge_families_round_trip(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_both_families(store, &ctx).await;

    let mirror = mirror_node("scm", "7");
    let mirror_key = mirror.node_key.clone();
    assert_eq!(
        mirror_key, "scm:repo:7",
        "the reference key is the source triple, not the native id (ADR-0002)"
    );
    let request = || {
        batch(
            vec![node("owned-a", "a"), node("owned-b", "b"), mirror.clone()],
            vec![
                edge("owned-a", "owned-b"),
                edge("owned-b", &mirror_key),
                analysis_edge("owned-a", &mirror_key, "static-analysis"),
            ],
        )
    };

    let first = ingest_batch(store, &ctx, request())
        .await
        .expect("the mixed batch commits");
    assert_eq!(first.counts.nodes_inserted, 3, "{:?}", first.counts);
    assert_eq!(first.counts.edges_inserted, 3, "{:?}", first.counts);

    let keys = ["owned-a", "owned-b", mirror_key.as_str()];
    let after_first = readable_state(store, &ctx, &keys).await;

    // The reference node comes back with the identity it was keyed by, and
    // the analysis edge with the provenance its family requires.
    let reference = store
        .get_node(&ctx, &mirror_key, 50)
        .await
        .expect("the reference node reads");
    assert_eq!(reference.type_id, REFERENCE);
    assert_eq!(
        reference.payload.as_ref().and_then(|p| p.get("source")),
        Some(&serde_json::json!({
            "system": "scm", "kind": "repo", "native_id": "7"
        })),
        "the source triple survives the round trip intact"
    );
    let analysis_key = reference
        .adjacency
        .iter()
        .find(|entry| entry.edge_type_id == ANALYSIS)
        .map(|entry| entry.edge_key.clone())
        .expect("the analysis edge is incident to the reference node");
    let analysis = store
        .get_edge(&ctx, &analysis_key)
        .await
        .expect("the analysis edge reads as an element");
    assert_eq!(
        analysis
            .payload
            .as_ref()
            .and_then(|p| p.pointer("/provenance/method"))
            .and_then(serde_json::Value::as_str),
        Some("static-analysis"),
        "an analysis edge's provenance is readable, not merely accepted"
    );
    assert_eq!(
        (analysis.src, analysis.dst),
        ("owned-a".to_owned(), mirror_key.clone())
    );

    // The same batch again: nothing inserted, nothing rewritten, nothing
    // moved -- including the timestamps.
    let second = ingest_batch(store, &ctx, request())
        .await
        .expect("the identical batch commits again");
    assert_eq!(second.counts.nodes_unchanged, 3, "{:?}", second.counts);
    assert_eq!(second.counts.edges_unchanged, 3, "{:?}", second.counts);
    assert_eq!(
        second.revision, first.revision,
        "an identical re-run leaves the revision where it was"
    );
    assert_eq!(
        readable_state(store, &ctx, &keys).await,
        after_first,
        "the graph a re-run leaves behind is the graph the first run left"
    );
}

/// The key of the one edge incident to a node, as the node read names it.
/// Going through adjacency rather than re-deriving the hash is deliberate:
/// the two surfaces have to agree on how an edge is addressed.
async fn only_incident_edge_key(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    node_key: &str,
) -> String {
    store
        .get_node(ctx, &node_key.to_owned(), 10)
        .await
        .unwrap_or_else(|error| panic!("`{node_key}` reads: {error}"))
        .adjacency
        .first()
        .unwrap_or_else(|| panic!("`{node_key}` has an incident edge"))
        .edge_key
        .clone()
}

/// `fr-audit-envelope` asks for the envelope on every node **and edge** a read
/// surface returns. Until the edge read existed the edge half was unassertable
/// (`fr-audit-envelope`): the columns were written by every
/// ingest path and read by nothing.
pub async fn an_edge_read_carries_the_envelope(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let author = ctx(tenant, &scope, None);
    let editor_subject = editor();
    let editor = ctx_as(tenant, &scope, None, editor_subject.clone());
    seed_both_families(store, &author).await;

    ingest_batch(
        store,
        &author,
        batch(
            vec![node("env-src", "src"), node("env-dst", "dst")],
            vec![analysis_edge("env-src", "env-dst", "first")],
        ),
    )
    .await
    .expect("the batch commits");

    let key = only_incident_edge_key(store, &author, "env-src").await;

    let created = store
        .get_edge(&author, &key)
        .await
        .expect("the edge reads")
        .envelope;
    assert_eq!(
        created.key, key,
        "an edge has no producer-authored key, so the envelope carries the derived one"
    );
    assert_eq!(created.tenant_id, tenant);
    assert_eq!(created.created_by, writer(), "the creator is recorded");
    assert_eq!(created.updated_by, writer());
    assert!(created.deleted_at.is_none() && created.deleted_by.is_none());
    assert!(
        created.graph_revision.revision > 0,
        "the edge read reports the revision it observed"
    );

    // A second producer re-asserts the same relationship with different
    // content. The edge is rewritten, not versioned, so `updated_by` answers
    // the question the audit trail is for: who claimed it last.
    ingest_batch(
        store,
        &editor,
        batch(
            Vec::new(),
            vec![analysis_edge("env-src", "env-dst", "second")],
        ),
    )
    .await
    .expect("the re-assertion commits");
    let updated = store
        .get_edge(&author, &key)
        .await
        .expect("the edge still reads")
        .envelope;
    assert_eq!(updated.created_by, writer(), "creation is not rewritten");
    assert_eq!(updated.created_at, created.created_at);
    assert_eq!(
        updated.updated_by, editor_subject,
        "the last producer to assert the relationship is the one recorded"
    );

    tombstoned_and_unknown_edges_read_alike(store, &author, &key).await;
}

/// A tombstoned edge is absent from the read, like every other read path
/// (Soft Delete Contract), and so is a key that never existed -- the same
/// answer, because denied and nonexistent are indistinguishable.
async fn tombstoned_and_unknown_edges_read_alike(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    key: &str,
) {
    store
        .soft_delete(ctx, DeleteRequest::Edge(key.to_owned()))
        .await
        .expect("the edge is tombstoned");
    assert!(
        store.get_edge(ctx, &key.to_owned()).await.is_err(),
        "a tombstoned edge is not returned by the edge read"
    );
    assert!(
        store
            .get_edge(ctx, &"no-such-edge".to_owned())
            .await
            .is_err(),
        "an unknown key answers the same way"
    );
}

/// The induced authorized subgraph, on the edge read: an edge is a statement
/// about two nodes, so seeing it while an endpoint is hidden would leak the
/// connectivity the node read refuses to.
pub async fn an_edge_whose_endpoint_is_hidden_is_not_readable(
    store: &dyn GraphStoreV1,
    one: Uuid,
    two: Uuid,
) {
    let scope_one = AccessScope::for_tenant(one);
    let ctx_one = ctx(one, &scope_one, None);
    seed_both_families(store, &ctx_one).await;
    ingest_batch(
        store,
        &ctx_one,
        batch(
            vec![node("iso-src", "src"), node("iso-dst", "dst")],
            vec![edge("iso-src", "iso-dst")],
        ),
    )
    .await
    .expect("the batch commits under the first tenant");
    let key = only_incident_edge_key(store, &ctx_one, "iso-src").await;

    let scope_two = AccessScope::for_tenant(two);
    let ctx_two = ctx(two, &scope_two, None);
    assert!(
        store.get_edge(&ctx_two, &key).await.is_err(),
        "another tenant's edge key reads as absent"
    );

    // And the endpoint half of the rule, within one tenant: tombstone one
    // endpoint and the edge stops being readable even though its own row is
    // the one the tombstone did not touch.
    store
        .soft_delete(&ctx_one, DeleteRequest::Node("iso-dst".to_owned()))
        .await
        .expect("the endpoint is tombstoned");
    assert!(
        store.get_edge(&ctx_one, &key).await.is_err(),
        "an edge with an invisible endpoint is not an edge the caller may see"
    );
}

// ---------------------------------------------------------------------------
// One adversarial fixture, every read surface
// ---------------------------------------------------------------------------

/// Seed one tenant with the trap: a node under a key the *other* tenant also
/// owns, a node only this tenant owns, an edge between them, and text both
/// tenants' nodes share so no search arm can tell them apart by content.
async fn seed_trap(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>, only: &str) {
    store
        .register_types(ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        ctx,
        batch(
            vec![
                summarized("shared-key", "findable thing", "a shared summary"),
                summarized(only, "findable thing", "a shared summary"),
            ],
            vec![edge("shared-key", only)],
        ),
    )
    .await
    .expect("the trap commits");
}

/// `nfr-tenant-zero-leak` on every read surface the store port exposes, under
/// one fixture built to expose a leak rather than to be absent from one.
///
/// Each assertion names what it would have seen had the surface leaked, and
/// the other tenant's fixture is asserted to exist first: a guard test whose
/// trap quietly stopped being seeded passes for as long as nobody looks.
pub async fn no_read_surface_answers_with_another_tenants_rows(
    store: &dyn GraphStoreV1,
    one: Uuid,
    two: Uuid,
) {
    let ours_scope = AccessScope::for_tenant(one);
    let theirs_scope = AccessScope::for_tenant(two);
    let ours = ctx(one, &ours_scope, None);
    let theirs = ctx(two, &theirs_scope, None);
    seed_trap(store, &ours, "ours-only").await;
    seed_trap(store, &theirs, "theirs-only").await;

    // Precondition. Everything below asserts an absence, and an absence is
    // only evidence when the thing being looked for exists somewhere.
    let their_node = store
        .get_node(&theirs, &"theirs-only".to_owned(), 10)
        .await
        .expect("the other tenant's fixture exists");
    assert_eq!(their_node.adjacency.len(), 1, "with its edge");
    let their_id = store
        .resolve_node_ids(&theirs, &["theirs-only".to_owned()])
        .await
        .expect("resolution succeeds")
        .first()
        .expect("their key resolves")
        .1;

    the_node_read_stays_inside(store, &ours).await;
    resolution_and_hydration_stay_inside(store, &ours, their_id).await;
    the_projection_stays_inside(store, &ours).await;
    both_search_arms_stay_inside(store, &ours).await;
    topology_and_embedding_state_stay_inside(store, &ours).await;
}

/// The colliding key is ours, the other tenant's own key is not reachable,
/// and adjacency does not cross the boundary either.
async fn the_node_read_stays_inside(store: &dyn GraphStoreV1, ours: &StoreCtx<'_>) {
    let shared = store
        .get_node(ours, &"shared-key".to_owned(), 10)
        .await
        .expect("we see our own node");
    assert!(
        shared
            .adjacency
            .iter()
            .all(|entry| entry.neighbor_key == "ours-only"),
        "adjacency crossed the tenant boundary: {:?}",
        shared.adjacency
    );
    assert!(
        store
            .get_node(ours, &"theirs-only".to_owned(), 10)
            .await
            .is_err(),
        "another tenant's key must read as absent"
    );
}

/// Key resolution, where unknown and unauthorized are alike absent, and
/// hydration by internal id, which bypasses keys entirely -- the surface
/// where a missing tenant predicate would not show up as a key collision.
async fn resolution_and_hydration_stay_inside(
    store: &dyn GraphStoreV1,
    ours: &StoreCtx<'_>,
    their_id: graph_storage_sdk::models::NodeId,
) {
    let resolved = store
        .resolve_node_ids(ours, &["shared-key".to_owned(), "theirs-only".to_owned()])
        .await
        .expect("resolution succeeds");
    assert_eq!(
        resolved
            .iter()
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>(),
        vec!["shared-key".to_owned()],
        "resolution admitted a key that is not ours"
    );

    let hydrated = store
        .hydrate_nodes(ours, &[their_id])
        .await
        .expect("hydration succeeds");
    assert!(
        hydrated.is_empty(),
        "another tenant's internal id hydrated: {hydrated:?}"
    );
}

async fn the_projection_stays_inside(store: &dyn GraphStoreV1, ours: &StoreCtx<'_>) {
    let page = store
        .project_table(ours, ProjectionRequest::default())
        .await
        .expect("projection succeeds");
    let projected: Vec<String> = page.items.iter().map(|row| row.node_key.clone()).collect();
    assert!(
        projected.iter().any(|key| key == "ours-only"),
        "the projection must carry our own rows: {projected:?}"
    );
    assert_no_foreign_keys(&projected, "the projection");
}

/// Both arms, under text the two tenants share: a leak cannot hide behind
/// ranking, because it shows up as the other tenant's key or as two hits for
/// the colliding one.
async fn both_search_arms_stay_inside(store: &dyn GraphStoreV1, ours: &StoreCtx<'_>) {
    let lexical = store
        .search(
            ours,
            SearchRequest {
                mode: SearchMode::Lexical,
                query: Some("findable".to_owned()),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
            None,
        )
        .await
        .expect("search succeeds")
        .hits
        .into_iter()
        .map(|hit| hit.node_key)
        .collect::<Vec<_>>();
    assert!(
        lexical.contains(&"ours-only".to_owned()),
        "the lexical arm must find our own text first: {lexical:?}"
    );
    assert_no_foreign_keys(&lexical, "the lexical arm");

    let vector = search_vector(store, ours, "a shared summary", EPOCH).await;
    assert!(
        vector.contains(&"ours-only".to_owned()),
        "the vector arm must find our own text first: {vector:?}"
    );
    assert_no_foreign_keys(&vector, "the vector arm");
}

/// Topology is the widest surface of all -- it exists to hand a whole graph
/// to the analytics gear, so a missing predicate here hands over two -- and
/// embedding state decides what gets embedded, so a foreign key reading as
/// *known* would make the coordinator skip work it owes.
async fn topology_and_embedding_state_stay_inside(store: &dyn GraphStoreV1, ours: &StoreCtx<'_>) {
    let request = || graph_storage_sdk::models::TopologyRequest {
        cursor: None,
        page_size: Some(100),
    };
    if store.capabilities().topology {
        let topology = store
            .load_topology(ours, request())
            .await
            .expect("topology loads");
        let keys: Vec<String> = topology.nodes.iter().map(|(key, _)| key.clone()).collect();
        assert!(
            keys.contains(&"ours-only".to_owned()),
            "the topology must carry our own nodes: {keys:?}"
        );
        assert_no_foreign_keys(&keys, "the topology");
        for edge in &topology.edges {
            assert!(
                edge.src != "theirs-only" && edge.dst != "theirs-only",
                "the topology leaked an edge: {edge:?}"
            );
        }
    } else {
        // A store that declares the capability absent is not excused, it is
        // held to the other half of the contract: refuse, never approximate.
        assert!(
            matches!(
                store.load_topology(ours, request()).await,
                Err(GraphStoreError::Unsupported { .. })
            ),
            "a store without the topology capability must refuse it"
        );
    }

    let states = store
        .embedding_state(ours, &["theirs-only".to_owned()])
        .await
        .expect("embedding state reads");
    assert_eq!(
        states,
        vec![None],
        "another tenant's vector state is not ours"
    );
}

fn assert_no_foreign_keys(keys: &[String], what: &str) {
    assert!(
        !keys.iter().any(|key| key == "theirs-only"),
        "{what} returned another tenant's row: {keys:?}"
    );
    assert_eq!(
        keys.iter()
            .filter(|key| key.as_str() == "shared-key")
            .count(),
        usize::from(keys.iter().any(|key| key == "shared-key")),
        "{what} returned the colliding key more than once: {keys:?}"
    );
}

// ---------------------------------------------------------------------------
// Evolving an edge type
// ---------------------------------------------------------------------------

/// An edge type that carries a payload, at a given revision of its schema.
///
/// `closed` closes the payload level, which is what lets a widening be proved
/// from the schemas alone; open payloads make every added property a
/// narrowing (gts 4.4) and send the change to the row-reading grounds.
fn weighted_edge(properties: &[&str], closed: bool) -> TypeRegistration {
    let mut payload_properties = serde_json::Map::new();
    for name in properties {
        payload_properties.insert((*name).to_owned(), serde_json::json!({ "type": "string" }));
    }
    let mut payload = serde_json::json!({
        "type": "object",
        "properties": payload_properties,
    });
    if closed {
        payload["additionalProperties"] = serde_json::json!(false);
    }
    TypeRegistration {
        type_id: LINK.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{LINK}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~" },
                { "type": "object", "properties": { "payload": payload } }
            ]
        }),
    }
}

fn weighted(src: &str, dst: &str, weight: &str) -> EdgeSpec {
    EdgeSpec {
        type_id: LINK.to_owned(),
        src_node_key: src.to_owned(),
        dst_node_key: dst.to_owned(),
        payload: Some(serde_json::json!({ "weight": weight })),
        ..EdgeSpec::default()
    }
}

/// Neither a write nor a delete goes through at version 1 of an edge that
/// has moved past it.
async fn a_stale_edge_version_is_refused(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    edge_key: String,
) {
    let stale = EdgeSpec {
        expected_version: Some(1),
        ..weighted("edge-a", "edge-b", "heavy")
    };
    let write = ingest_batch(store, ctx, batch(Vec::new(), vec![stale])).await;
    let delete = store
        .soft_delete(
            ctx,
            DeleteRequest::EdgeAtVersion {
                edge_key,
                expected_version: 1,
            },
        )
        .await;
    assert!(
        matches!(write, Err(GraphStoreError::VersionMismatch { .. })),
        "{write:?}"
    );
    assert!(
        matches!(delete, Err(GraphStoreError::VersionMismatch { .. })),
        "{delete:?}"
    );
}

/// Type evolution over an **edge** type: the grounds that read rows read edge
/// rows too.
///
/// Every evolution case until this one updated a node type, so the edge half
/// of the data-backed and migrated grounds -- counting edges, re-validating
/// them against the candidate, rewriting their payloads, rebuilding the
/// instance from its endpoints -- was implemented and never run.
pub async fn an_edge_type_evolves_over_its_own_rows(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.retain(|registration| registration.type_id != LINK);
    types.push(weighted_edge(&["weight"], false));
    store
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("edge-a", "a"), node("edge-b", "b")],
            vec![weighted("edge-a", "edge-b", "heavy")],
        ),
    )
    .await
    .expect("the edge commits");

    // Declaring a second property narrows an open payload, so the schemas
    // cannot prove it. The rows can: the one live edge has no `label` and
    // nothing about it contradicts the candidate.
    let registered = store
        .register_types_with(
            &ctx,
            vec![weighted_edge(&["weight", "label"], false)],
            graph_storage_sdk::models::TypeRegistrationOptions {
                revalidate: true,
                ..update_options()
            },
        )
        .await
        .expect("the rows admit what the schemas could not prove");
    let admitted = registered.first().expect("one type, one verdict");
    assert!(
        matches!(
            admitted.basis,
            Some(graph_storage_sdk::models::AdmissionBasis::DataBacked { rows_validated: 1 })
        ),
        "admitted on the edge row it actually read: {:?}",
        admitted.basis
    );

    // And the migrated ground, on edges: rename the payload field, move the
    // data with it, and refuse if any edge would not satisfy the candidate.
    let renamed = store
        .register_types_with(
            &ctx,
            vec![weighted_edge(&["cost", "label"], false)],
            migrating_options(vec![migration(
                LINK,
                vec![graph_storage_sdk::models::MigrationStep::Rename {
                    from: "/payload/weight".to_owned(),
                    to: "/payload/cost".to_owned(),
                }],
            )]),
        )
        .await
        .expect("the migration runs over the edge rows");
    let moved = renamed.first().expect("one type, one verdict");
    assert!(
        matches!(
            moved.basis,
            Some(graph_storage_sdk::models::AdmissionBasis::Migrated {
                rows_scanned: 1,
                rows_rewritten: 1
            })
        ),
        "one edge scanned, one rewritten: {:?}",
        moved.basis
    );

    // The data moved with the type: the edge read is what proves it, because
    // a rename admitted without rewriting leaves the old name in the row.
    let edge_key = only_incident_edge_key(store, &ctx, "edge-a").await;
    let payload = store
        .get_edge(&ctx, &edge_key)
        .await
        .expect("the edge reads")
        .payload
        .expect("it carries a payload");
    assert_eq!(
        payload.pointer("/cost").and_then(serde_json::Value::as_str),
        Some("heavy"),
        "the value moved to the new name: {payload}"
    );
    assert!(
        payload.pointer("/weight").is_none(),
        "and the old name is gone: {payload}"
    );

    // The rewrite moved the version, so whoever read the edge before it
    // cannot write the old content back, nor delete what they did not see.
    assert_eq!(edge_version(store, &ctx, &edge_key).await, Some(2));
    a_stale_edge_version_is_refused(store, &ctx, edge_key).await;
}

// ---------------------------------------------------------------------------
// Identity under upsert, and per-item outcomes
// ---------------------------------------------------------------------------

/// A second concrete node type, for the one transition upsert must refuse.
pub const OTHER_THING: &str =
    "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.other_thing.v1~";

pub fn other_thing_type() -> TypeRegistration {
    TypeRegistration {
        type_id: OTHER_THING.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{OTHER_THING}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" }
            ]
        }),
    }
}

/// A concrete node's type is immutable under upsert (`fr-stable-identity`,
/// Concurrent Ingest Protocol rule 1): the same key offered under another
/// concrete type is a *conflict*, not a schema violation. The payload may be
/// perfectly valid under the new type; what is wrong is the identity claim,
/// and a client that matches on `CAS_CONFLICT` must be told so. The only
/// permitted transition is phantom materialization, covered separately.
pub async fn a_same_key_ingest_may_not_change_the_type(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut ontology = ontology_batch();
    ontology.push(other_thing_type());
    store
        .register_types(&ctx, ontology)
        .await
        .expect("ontology registers");

    ingest_batch(store, &ctx, batch(vec![node("fixed-1", "one")], vec![]))
        .await
        .expect("first commits");

    let moved = NodeSpec {
        type_id: OTHER_THING.to_owned(),
        ..node("fixed-1", "one")
    };
    let refused = ingest_batch(store, &ctx, batch(vec![moved], vec![])).await;
    assert!(
        matches!(refused, Err(GraphStoreError::Conflict { .. })),
        "a same-key type change is a conflict, got {refused:?}"
    );

    let view = store
        .get_node(&ctx, &"fixed-1".to_owned(), 10)
        .await
        .expect("the node is untouched");
    assert_eq!(view.type_id, OWNED, "the refused batch changed nothing");
}

/// `options.report_per_item` answers with one outcome per item of the batch,
/// in batch order — the convergence-observability lever DESIGN § 3.3 names,
/// and off by default so a producer that only wants the counts pays nothing.
///
/// Batch order, not write order: a store may write in key order (the
/// built-in one does, so overlapping batches cannot deadlock), and the
/// batches below are deliberately not in key order.
pub async fn per_item_outcomes_follow_the_batch_order(store: &dyn GraphStoreV1, tenant: Uuid) {
    use graph_storage_sdk::models::ItemOutcome as O;

    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");

    let silent = ingest_batch(
        store,
        &ctx,
        batch(vec![node("pi-a", "a"), node("pi-b", "b")], vec![]),
    )
    .await
    .expect("seed commits");
    assert!(
        silent.per_item_nodes.is_none() && silent.per_item_edges.is_none(),
        "per-item outcomes are opt-in"
    );

    // One of each outcome the nodes can have (bar materialization), and an
    // edge whose far endpoint becomes a phantom — a phantom is not an item of
    // the batch, so it shows in the counts and not in the list.
    let mut told = batch(
        vec![
            node("pi-c", "c"),
            node("pi-a", "a"),
            node("pi-b", "b, renamed"),
        ],
        vec![edge("pi-a", "pi-b"), edge("pi-b", "pi-d")],
    );
    told.options.report_per_item = true;
    let first = ingest_batch(store, &ctx, told.clone())
        .await
        .expect("reported batch commits");
    assert_eq!(
        first.per_item_nodes.as_deref(),
        Some(&[O::Inserted, O::Unchanged, O::Updated][..])
    );
    assert_eq!(
        first.per_item_edges.as_deref(),
        Some(&[O::Inserted, O::Inserted][..])
    );
    assert_eq!(first.counts.phantoms_created, 1);
    assert_eq!(
        (
            first.counts.nodes_unchanged,
            first.counts.nodes_updated,
            first.counts.nodes_inserted,
            first.counts.edges_inserted,
        ),
        (1, 1, 1, 2),
        "the counts are the same record as the list"
    );

    let again = ingest_batch(store, &ctx, told)
        .await
        .expect("convergent replay commits");
    assert_eq!(
        again.per_item_nodes.as_deref(),
        Some(&[O::Unchanged, O::Unchanged, O::Unchanged][..])
    );
    assert_eq!(
        again.per_item_edges.as_deref(),
        Some(&[O::Unchanged, O::Unchanged][..])
    );

    // Edges stored under a derived key, so their key order is unrelated to
    // the request's: existing and new ones alternate, and a list replayed in
    // any other order than the request's breaks the alternation.
    let ring = |n: usize| -> Vec<EdgeSpec> {
        (0..n)
            .map(|i| edge(&format!("pi-r{i}"), &format!("pi-r{}", (i + 1) % n)))
            .collect()
    };
    ingest_batch(store, &ctx, batch(Vec::new(), ring(6)))
        .await
        .expect("the existing edges commit");
    let mut mixed = batch(Vec::new(), Vec::new());
    for (old, new) in ring(6).into_iter().zip(
        ring(7)
            .into_iter()
            .skip(6)
            .chain((0..5).map(|i| edge(&format!("pi-r{i}"), &format!("pi-r{}", i + 2)))),
    ) {
        mixed.edges.push(old);
        mixed.edges.push(new);
    }
    mixed.options.report_per_item = true;
    let interleaved = ingest_batch(store, &ctx, mixed)
        .await
        .expect("the interleaved batch commits");
    assert_eq!(
        interleaved.per_item_edges.as_deref(),
        Some(
            &(0..6)
                .flat_map(|_| [O::Unchanged, O::Inserted])
                .collect::<Vec<_>>()[..]
        ),
        "the edge outcomes are in the order the batch listed them"
    );

    // Materialization is the fourth node outcome, and it is per item too.
    let mut materialize = batch(vec![node("pi-d", "d, at last")], vec![]);
    materialize.options.report_per_item = true;
    let last = ingest_batch(store, &ctx, materialize)
        .await
        .expect("materialization commits");
    assert_eq!(last.per_item_nodes.as_deref(), Some(&[O::Materialized][..]));
    assert_eq!(last.per_item_edges.as_deref(), Some(&[][..]));
    assert_eq!(last.counts.phantoms_materialized, 1);
}

/// A scope belongs to the producer that claimed it, and an idempotency key is
/// that producer's alone.
///
/// Both halves come from the Concurrent Ingest Protocol: rule 3 makes the
/// scope's canonical identity `(tenant, owning producer, attribute, value)`,
/// and rule 2 makes the idempotency key tenant- *and* producer-scoped. Both
/// columns existed from the first migration and both were written empty, so
/// the checks around them passed vacuously: any writer could replace any
/// other's scope — deleting rows it had never seen, which is exactly the union
/// state rule 3 exists to prevent — and two producers that happened to choose
/// the same key string had one namespace between them.
pub async fn a_scope_and_an_idempotency_key_belong_to_their_producer(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let first = ctx(tenant, &scope, None);
    let second = ctx_as(tenant, &scope, None, producer_b());
    store
        .register_types(&first, ontology_batch())
        .await
        .expect("the ontology registers");

    // The first producer claims the scope by replacing it.
    ingest_batch(
        store,
        &first,
        batch_replacing(vec![scoped_node("own-1", "acme/infra")], vec![], 1),
    )
    .await
    .expect("the first producer claims the scope");

    // The second cannot replace it, whatever generation it offers: a higher
    // generation is not a claim, and no retry makes it right.
    for generation in [2, 7] {
        let refused = ingest_batch(
            store,
            &second,
            batch_replacing(vec![scoped_node("own-2", "acme/infra")], vec![], generation),
        )
        .await;
        assert!(
            matches!(refused, Err(GraphStoreError::Conflict { .. })),
            "generation {generation} from another producer is a conflict, got {refused:?}"
        );
    }

    // And it removed nothing on the way out.
    let kept = store
        .get_node(&first, &"own-1".to_owned(), 10)
        .await
        .expect("the owner's row is untouched");
    assert_eq!(kept.node_key, "own-1");
    assert!(
        store
            .get_node(&first, &"own-2".to_owned(), 10)
            .await
            .is_err(),
        "the refused batch wrote nothing"
    );

    // The owner still owns it and can carry it forward.
    ingest_batch(
        store,
        &first,
        batch_replacing(vec![scoped_node("own-3", "acme/infra")], vec![], 2),
    )
    .await
    .expect("the owner replaces its own scope");

    // One key string, two producers, two logical requests: the second is not
    // a replay of the first, and each producer's own retry still is.
    let keyed = |name: &str| IngestRequest {
        idempotency_key: Some("shared-key".to_owned()),
        ..batch(vec![node("keyed", name)], vec![])
    };
    let mine = ingest_batch(store, &first, keyed("first"))
        .await
        .expect("the first producer's batch commits");
    assert!(!mine.replayed);
    let replay = ingest_batch(store, &first, keyed("first"))
        .await
        .expect("the same producer's identical retry replays");
    assert!(replay.replayed, "a producer's own retry is a replay");

    // The other producer's *different* request under the same key is not a
    // mismatch against a receipt that was never theirs.
    let theirs = ingest_batch(store, &second, keyed("second"))
        .await
        .expect("another producer's batch under the same key is its own request");
    assert!(
        !theirs.replayed,
        "one producer's receipt must not answer another's request"
    );
}

// ---------------------------------------------------------------------------
// Type-family filtering, and the hybrid arms
// ---------------------------------------------------------------------------

/// A GTS pattern selects a family, and one that selects nothing selects
/// nothing.
///
/// `fr-type-filtering` puts the same pattern vocabulary on every search mode
/// and on traversal, resolved through the platform matcher so that a bare
/// family identifier already covers everything derived from it. None of it
/// had a test: nothing anywhere passed a non-empty `type_patterns` to search
/// or an edge-type pattern to a hop, so the whole surface rested on the
/// resolver being called correctly somewhere out of sight.
///
/// The last assertion is the one worth having. An empty pattern list means
/// "no filter"; a list that resolves to no registered type means "no type",
/// and the two must not collapse — treating an unmatched pattern as an absent
/// filter answers a narrowing request with the widest possible answer.
pub async fn a_type_pattern_narrows_search_and_a_hop(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut ontology = ontology_batch();
    ontology.push(other_thing_type());
    store
        .register_types(&ctx, ontology)
        .await
        .expect("the ontology registers");

    // One whole word both names carry, because a real text-search engine
    // matches lexemes and not substrings: a query of "widg" finds neither of
    // them on PostgreSQL, however well it works against an in-memory
    // `contains`.
    let other = |key: &str, name: &str| NodeSpec {
        type_id: OTHER_THING.to_owned(),
        ..node(key, name)
    };
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                node("pat-thing", "widget alpha"),
                other("pat-other", "widget beta"),
            ],
            vec![],
        ),
    )
    .await
    .expect("both types commit");

    let search = |patterns: Vec<String>| SearchRequest {
        mode: SearchMode::Lexical,
        query: Some("widget".to_owned()),
        arm_limit: 10,
        limit: 10,
        type_patterns: patterns,
    };
    let keys = |response: graph_storage_sdk::models::SearchResponse| {
        let mut keys: Vec<String> = response.hits.into_iter().map(|hit| hit.node_key).collect();
        keys.sort();
        keys
    };

    // The leaf identifier selects its own type.
    let leaf = store
        .search(&ctx, search(vec![OWNED.to_owned()]), None)
        .await
        .expect("search succeeds");
    assert_eq!(keys(leaf), vec!["pat-thing".to_owned()]);

    // The family identifier covers every type derived from it, with no
    // wildcard spelled by the caller — the implicit derived-type coverage the
    // platform matcher already carries.
    let family = store
        .search(&ctx, search(vec![OWNED_FAMILY.to_owned()]), None)
        .await
        .expect("search succeeds");
    assert_eq!(
        keys(family),
        vec!["pat-other".to_owned(), "pat-thing".to_owned()],
        "an owned-node family pattern covers both leaves"
    );

    // A pattern nothing is registered under selects nothing.
    let unmatched = store
        .search(
            &ctx,
            search(vec![
                "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.absent.v1~"
                    .to_owned(),
            ]),
            None,
        )
        .await
        .expect("search succeeds");
    assert!(
        unmatched.hits.is_empty(),
        "a pattern that matches no registered type must not widen to every type: {:?}",
        unmatched.hits
    );

    // The same vocabulary on a hop: `resolve_type_set` is what both surfaces
    // narrow through, so the assertion is on the resolution the engine is
    // handed.
    let resolved = store
        .resolve_type_set(&ctx, &[LINK.to_owned()])
        .await
        .expect("the edge pattern resolves");
    assert!(
        resolved.contains(LINK),
        "the static-edge leaf resolves to itself"
    );
    assert!(
        !resolved.contains(OWNED),
        "an edge pattern admits no node type"
    );
    let nothing = store
        .resolve_type_set(
            &ctx,
            &["gts.cf.core.graph.edge.v1~acme.gs._.absent.v1~".to_owned()],
        )
        .await
        .expect("an unmatched edge pattern resolves");
    assert!(
        nothing.is_empty(),
        "an unmatched pattern resolves to the empty set, not to every type"
    );
}

/// Hybrid search runs both arms independently and fuses them, and a document
/// both arms find outranks one only a single arm found.
///
/// `fr-hybrid-search` fixes reciprocal rank fusion with each arm's own rank
/// reported per hit. The fusion had a unit test over the built-in store's
/// private helper and the fake carried a second copy of the same arithmetic,
/// with nothing holding the two to the same answer — and no test ran a hybrid
/// search against either store. The two implementations are the thing the
/// conformance suite exists to keep honest.
pub async fn hybrid_search_fuses_both_arms(store: &impl GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    // `both` carries the query text in its name — which this type declares as
    // its `full_text_search` path, so the lexical arm finds it — and as the
    // whole of its embedding input, which is what puts it first in the vector
    // arm. `unembedded` carries the text in its name and is ingested with
    // `embed: false`, so it has no vector at all: the single-arm case, which
    // a fixture of embedded nodes cannot produce, because a
    // nearest-neighbour scan ranks every row that has a current vector, near
    // or far.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                summarized(
                    "both",
                    "quarterly revenue report",
                    "quarterly revenue report",
                ),
                summarized("far", "unrelated title", "unrelated prose"),
            ],
            vec![],
        ),
    )
    .await
    .expect("the batch commits");
    assert_eq!(outcome.counts.nodes_inserted, 2);

    let unembedded = IngestRequest {
        options: graph_storage_sdk::models::IngestOptions {
            embed: Some(false),
            ..graph_storage_sdk::models::IngestOptions::default()
        },
        ..batch(
            vec![summarized(
                "unembedded",
                "quarterly revenue report",
                "no vector for this one",
            )],
            vec![],
        )
    };
    ingest_batch(store, &ctx, unembedded)
        .await
        .expect("the unembedded node commits");

    let query = "quarterly revenue report";
    let query_vector = coordinator()
        .embed_query(
            query,
            RemainingBudget::starting_now(Duration::from_secs(30)),
            CancellationToken::new(),
        )
        .await
        .expect("the deterministic provider always embeds");
    let response = store
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Hybrid,
                query: Some(query.to_owned()),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
            Some(graph_storage_sdk::plugin_api::VectorArm {
                query_vector,
                // The suite's epoch, not a literal 1: the fixture is
                // deliberately non-default so a hard-coded epoch ranks
                // nothing and says so.
                epoch: EPOCH,
            }),
        )
        .await
        .expect("the hybrid search answers");

    let keys: Vec<&str> = response
        .hits
        .iter()
        .map(|hit| hit.node_key.as_str())
        .collect();
    assert_eq!(
        keys.first(),
        Some(&"both"),
        "the document both arms found ranks first: {:?}",
        response
            .hits
            .iter()
            .map(|hit| (&hit.node_key, hit.score, hit.arms.len()))
            .collect::<Vec<_>>()
    );
    assert!(
        keys.contains(&"unembedded"),
        "a hit the lexical arm alone found is still a hit: {keys:?}"
    );

    // Each hit says which arms found it and at what rank, which is what makes
    // a fused score inspectable rather than a number to trust.
    let both = response
        .hits
        .iter()
        .find(|hit| hit.node_key == "both")
        .expect("the shared hit is present");
    assert_eq!(both.arms.len(), 2, "found by both arms: {:?}", both.arms);
    assert!(
        both.arms.iter().all(|arm| arm.rank >= 1),
        "ranks are one-based: {:?}",
        both.arms
    );
    let single = response
        .hits
        .iter()
        .find(|hit| hit.node_key == "unembedded")
        .expect("the unembedded hit is present");
    assert_eq!(
        single.arms.len(),
        1,
        "a node with no vector is found by the lexical arm only: {:?}",
        single.arms
    );
    assert!(
        both.score > single.score,
        "two arms outrank one: {} vs {}",
        both.score,
        single.score
    );

    // Every hit carries the revision the read observed, like every compound
    // read.
    assert!(response.revision.revision > 0);
}

/// Deleting twice is a no-op the second time, and deleting what was never
/// there is still absence.
///
/// Rule 3 of the Soft Delete Contract says so, and the implementation
/// answered `NotFound` instead — so a producer retrying a delete whose
/// response was lost could not tell "already done" from "never existed",
/// which is the distinction the retry was trying to resolve. The revision is
/// the other half: it moves for the delete that tombstones and stands still
/// for the one that finds the work already done, exactly as a converging
/// ingest replay does.
pub async fn deleting_an_already_tombstoned_row_is_a_no_op(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("gone-a", "a"), node("gone-b", "b")],
            vec![edge("gone-a", "gone-b")],
        ),
    )
    .await
    .expect("the batch commits");

    let edge_key = store
        .get_node(&ctx, &"gone-a".to_owned(), 10)
        .await
        .expect("the node reads")
        .adjacency
        .first()
        .expect("the edge is adjacent")
        .edge_key
        .clone();

    let first = store
        .soft_delete(&ctx, DeleteRequest::Edge(edge_key.clone()))
        .await
        .expect("the edge is tombstoned");
    assert_eq!(first.tombstoned_edges, 1);

    let again = store
        .soft_delete(&ctx, DeleteRequest::Edge(edge_key))
        .await
        .expect("deleting it twice is not a failure");
    assert_eq!(again.tombstoned_edges, 0, "nothing was tombstoned twice");
    assert_eq!(
        again.revision, first.revision,
        "a no-op leaves the revision where it was"
    );

    let node_first = store
        .soft_delete(&ctx, DeleteRequest::Node("gone-a".to_owned()))
        .await
        .expect("the node is tombstoned");
    assert_eq!(node_first.tombstoned_nodes, 1);
    let node_again = store
        .soft_delete(&ctx, DeleteRequest::Node("gone-a".to_owned()))
        .await
        .expect("deleting it twice is not a failure");
    assert_eq!(node_again.tombstoned_nodes, 0);
    assert_eq!(node_again.revision, node_first.revision);

    // A key that was never here is absent, as every other read surface says.
    let never = store
        .soft_delete(&ctx, DeleteRequest::Node("never-existed".to_owned()))
        .await;
    assert!(
        matches!(never, Err(GraphStoreError::NotFound)),
        "a key that never existed is still absent, got {never:?}"
    );
}

/// The type catalogue can be walked page by page.
///
/// It returned a `next_cursor` its own handler refused, and neither store
/// minted one or read one — so a client shown a cursor had nowhere to send it
/// back, and a tenant with more types than one page could not see them all.
/// The token is the last identifier of the page rather than the platform's
/// `CursorV1`, because the catalogue is deliberately not an `OData` collection
/// (DESIGN § 3.3) and a keyset over the ordering column is what it has.
pub async fn the_type_catalogue_pages_through_its_own_cursor(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    let all = store
        .list_types(&ctx, graph_storage_sdk::models::TypeQuery::default())
        .await
        .expect("the catalogue lists");
    assert!(
        all.items.len() > 4,
        "the base ontology alone is more than four types"
    );
    assert!(
        all.next_cursor.is_none(),
        "one page holding everything mints no cursor"
    );

    // Walk it three at a time and rebuild the whole list.
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let page = store
            .list_types(
                &ctx,
                graph_storage_sdk::models::TypeQuery {
                    top: Some(3),
                    cursor: cursor.clone(),
                    ..graph_storage_sdk::models::TypeQuery::default()
                },
            )
            .await
            .expect("the page lists");
        assert!(page.items.len() <= 3, "the page bound is respected");
        seen.extend(page.items.iter().map(|item| item.type_id.clone()));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert!(cursor.is_none(), "the walk terminates");

    let mut whole: Vec<String> = all.items.iter().map(|item| item.type_id.clone()).collect();
    whole.sort();
    let mut walked = seen.clone();
    walked.sort();
    assert_eq!(
        walked, whole,
        "paging sees every type exactly once, and no other"
    );

    // A page narrowed by a pattern is filled, not merely cut. The GTS pattern
    // is matched in Rust rather than in SQL, so a slice of the catalogue can
    // lose every row to it — and answering with an empty page plus a cursor
    // would be a page nobody reads: every client stops when `items` is empty,
    // and would then miss every match beyond the gap. The pattern here admits
    // exactly one type, which sorts after several that it excludes.
    let narrowed = store
        .list_types(
            &ctx,
            graph_storage_sdk::models::TypeQuery {
                top: Some(1),
                pattern: Some(LINK.to_owned()),
                ..graph_storage_sdk::models::TypeQuery::default()
            },
        )
        .await
        .expect("the narrowed page lists");
    assert_eq!(
        narrowed
            .items
            .iter()
            .map(|item| item.type_id.as_str())
            .collect::<Vec<_>>(),
        vec![LINK],
        "the page carries the one matching type rather than an empty slice"
    );
    // A cursor may still come back — it means "there may be more", and rows
    // the pattern excludes do follow. What must hold is that following it
    // terminates and finds nothing further, so the walk neither loops nor
    // hides a match.
    let mut cursor = narrowed.next_cursor;
    let mut further = 0usize;
    for _ in 0..20 {
        let Some(token) = cursor else { break };
        let page = store
            .list_types(
                &ctx,
                graph_storage_sdk::models::TypeQuery {
                    top: Some(1),
                    pattern: Some(LINK.to_owned()),
                    cursor: Some(token),
                    ..graph_storage_sdk::models::TypeQuery::default()
                },
            )
            .await
            .expect("the continuation lists");
        further += page.items.len();
        cursor = page.next_cursor;
    }
    assert_eq!(further, 0, "the one match was on the first page");
    assert!(cursor.is_none(), "the narrowed walk terminates");

    a_match_beyond_the_scan_cap_is_still_reachable(store, &ctx).await;
}

/// A match that lies beyond however many slices one request is willing to read
/// is still reachable.
///
/// The scan is capped so a pattern matching nothing cannot walk a whole
/// catalogue inside one request — and a cap that answered "no cursor" would
/// tell the client it had reached the end, losing every match past that point
/// for good. The page comes back empty and the cursor says where to resume.
async fn a_match_beyond_the_scan_cap_is_still_reachable(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
) {
    /// Sorts after every filler, so a walk of one row per request has to get
    /// past all of them to see it.
    const FAR: &str = "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.zz_far.v1~";

    let mut filler = Vec::new();
    for index in 0..24 {
        let type_id = format!(
            "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.filler_{index:02}.v1~"
        );
        filler.push(TypeRegistration {
            schema: serde_json::json!({
                "$id": format!("gts://{type_id}"),
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "allOf": [
                    { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" }
                ]
            }),
            type_id,
        });
    }
    filler.push(TypeRegistration {
        type_id: FAR.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{FAR}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" }]
        }),
    });
    store
        .register_types(ctx, filler)
        .await
        .expect("the filler types register");

    let mut cursor = None;
    let mut found = false;
    let mut requests = 0usize;
    for _ in 0..60 {
        requests += 1;
        let page = store
            .list_types(
                ctx,
                graph_storage_sdk::models::TypeQuery {
                    top: Some(1),
                    pattern: Some(FAR.to_owned()),
                    cursor: cursor.clone(),
                    ..graph_storage_sdk::models::TypeQuery::default()
                },
            )
            .await
            .expect("the page lists");
        found |= page.items.iter().any(|item| item.type_id == FAR);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert!(
        found,
        "a match beyond the scan cap is still reachable by following the cursor"
    );
    // Reachable is half the contract; the other half is how far one request
    // gets. A pass examines a whole slice and the cursor is set to the last
    // row it examined, so sixteen passes cover sixteen rows per request and
    // the twenty-five types here take three or four. A cursor that recorded
    // the last *matching* row instead, or advanced one row per request, would
    // still find `FAR` inside the sixty-attempt ceiling above and pass — it
    // would just cost twenty-five round trips to do it.
    // Derived, not guessed. A fixed bound is either loose enough to admit
    // the regression it guards against -- five would admit a cursor moving
    // half a slice -- or tight enough to break when the base ontology gains a
    // type. The arithmetic is the contract itself: sixteen passes examine
    // sixteen rows per request, so a catalogue of `total` rows takes
    // `ceil(total / 16)` requests to walk, plus the one that returns the
    // match.
    let total = store
        .list_types(
            ctx,
            graph_storage_sdk::models::TypeQuery {
                top: Some(1_000),
                ..graph_storage_sdk::models::TypeQuery::default()
            },
        )
        .await
        .expect("the catalogue lists")
        .items
        .len();
    // The production constant, not a copy of its value: a second `16` here
    // would let the two drift apart silently, which is the same mistake the
    // derived bound was introduced to avoid one level up.
    let bound = total.div_ceil(graph_storage::infra::store::types::MAX_CATALOGUE_PASSES) + 1;
    assert!(
        requests <= bound,
        "the cursor must advance by the whole examined slice: {requests} requests \
         for {total} types, where {bound} is what advancing a full slice needs"
    );
}

/// A deleted conclusion stops keeping its subject alive.
///
/// The rule that a node an analysis edge points at survives a re-sync is the
/// whole of `principle-provenance-survives-resync` — and it has to stop
/// applying when the conclusion itself has been deleted. Otherwise the row is
/// still there, the endpoint foreign key still refuses to let the node go,
/// and no later replacement can ever remove it: the scope stops converging,
/// silently and for good. The obvious fix, ignoring tombstoned edges when
/// deciding what is still referenced, is worse than the bug — the row would
/// remain and the delete would fail instead. The edges depart with the node.
pub async fn a_deleted_conclusion_stops_pinning_its_endpoint(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: ANALYSIS.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{ANALYSIS}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~" }]
        }),
    });
    store
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");

    // Two scoped nodes and a conclusion drawn about them.
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("pinned", "acme/infra"),
                scoped_node("pinning", "acme/infra"),
            ],
            vec![analysis_edge("pinning", "pinned", "static-analysis")],
            1,
        ),
    )
    .await
    .expect("the scope is imported");

    // The conclusion is withdrawn.
    let edge_key = store
        .get_node(&ctx, &"pinned".to_owned(), 10)
        .await
        .expect("the node reads")
        .adjacency
        .first()
        .expect("the analysis edge is adjacent")
        .edge_key
        .clone();
    store
        .soft_delete(&ctx, DeleteRequest::Edge(edge_key))
        .await
        .expect("the conclusion is deleted");

    // A re-import that names neither node must now remove both. Before this,
    // `pinned` stayed for ever, held by an edge nobody could see.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![scoped_node("kept", "acme/infra")], Vec::new(), 2),
    )
    .await
    .expect("the replacement commits");
    assert_eq!(
        outcome.counts.scope_removed_nodes, 2,
        "both nodes leave: the conclusion that held one of them was deleted"
    );
    for gone in ["pinned", "pinning"] {
        assert!(
            store.get_node(&ctx, &gone.to_owned(), 10).await.is_err(),
            "`{gone}` is gone"
        );
    }

    // And a *live* conclusion still pins its subject, which is the rule this
    // case narrows rather than replaces.
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("live-subject", "acme/infra"),
                scoped_node("live-author", "acme/infra"),
            ],
            vec![analysis_edge(
                "live-author",
                "live-subject",
                "static-analysis",
            )],
            3,
        ),
    )
    .await
    .expect("the second import commits");
    ingest_batch(
        store,
        &ctx,
        batch_replacing(vec![scoped_node("kept", "acme/infra")], Vec::new(), 4),
    )
    .await
    .expect("the replacement commits");
    assert!(
        store
            .get_node(&ctx, &"live-subject".to_owned(), 10)
            .await
            .is_ok(),
        "a live conclusion still keeps its subject"
    );
}

/// A batch that names one type twice is refused, whatever the order.
///
/// A registration batch is one atomic act, so the second entry would be read
/// against the row the first had just written — evolving against a definition
/// that did not exist when the request was made, or conflicting with itself.
/// The outcome would depend on the order the caller happened to list them in,
/// which is not an outcome at all.
pub async fn a_batch_that_names_one_type_twice_is_refused(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);

    let mut batch = ontology_batch();
    let repeated = batch
        .iter()
        .find(|registration| registration.type_id == OWNED)
        .cloned()
        .expect("the producer type is in the batch");
    batch.push(repeated);

    let refused = store.register_types(&ctx, batch).await;
    assert!(
        matches!(refused, Err(GraphStoreError::InvalidQuery { .. })),
        "a duplicate identifier is refused, got {refused:?}"
    );

    // Nothing of the batch was written: the refusal is a refusal, not a
    // partial registration.
    assert!(
        store.get_type(&ctx, &OWNED.to_owned()).await.is_err(),
        "the refused batch registered nothing"
    );

    // The same batch without the repetition registers.
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers once it names each type once");
}

/// A store that declares labels absent refuses every label call as
/// `Unsupported` — the contract's rule for an absent capability — and does so
/// without writing a body of its own for any of the four: they are the
/// trait's defaults, so an implementor that does not provide labels owes
/// nothing for them.
pub async fn a_store_without_labels_refuses_every_label_call(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    use graph_storage_sdk::models::{LabelAppliesTo, LabelAssignment, LabelSpec, LabelTarget};

    assert!(
        !store.capabilities().labels,
        "this case is about a store that declares labels absent"
    );
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    let unsupported = |what: &str, result: Result<(), GraphStoreError>| {
        assert!(
            matches!(result, Err(GraphStoreError::Unsupported { what: "labels" })),
            "{what} must be refused as unsupported labels, got {result:?}"
        );
    };

    let spec = LabelSpec {
        name: "triage".to_owned(),
        description: None,
        style: None,
        applies_to: LabelAppliesTo::Both,
    };
    unsupported(
        "upsert_label",
        store.upsert_label(&ctx, spec).await.map(drop),
    );
    unsupported("delete_label", store.delete_label(&ctx, 1).await.map(drop));
    unsupported("list_labels", store.list_labels(&ctx).await.map(drop));
    let assignment = LabelAssignment {
        target: LabelTarget::Node("p-a".to_owned()),
        attach: vec![1],
        detach: Vec::new(),
    };
    unsupported(
        "assign_labels",
        store.assign_labels(&ctx, assignment).await.map(drop),
    );
}

/// An edge may not name a tombstoned node as an endpoint, with phantom
/// creation on or off.
///
/// The key still occupies its row until purge. Linking to it makes an edge
/// about a node every read calls absent; materializing a phantom over it
/// brings the key back by the back door. Both stores refuse it the way a
/// node re-ingest under a tombstoned key is refused, and write nothing.
pub async fn an_edge_cannot_name_a_tombstoned_endpoint(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(vec![node("dead", "dead"), node("alive", "alive")], vec![]),
    )
    .await
    .expect("the nodes commit");
    store
        .soft_delete(&ctx, DeleteRequest::Node("dead".to_owned()))
        .await
        .expect("the node is tombstoned");
    let before = store.revision(&ctx).await.expect("the revision reads");

    for create_phantoms in [true, false] {
        let mut request = batch(vec![], vec![edge("alive", "dead")]);
        request.options.create_phantoms = Some(create_phantoms);
        let refused = ingest_batch(store, &ctx, request).await;
        assert!(
            matches!(&refused, Err(GraphStoreError::NodeKeyTombstoned { .. })),
            "create_phantoms={create_phantoms}: an edge to a tombstoned endpoint must be a \
             conflict naming it, got {refused:?}"
        );
    }

    assert_eq!(
        store.revision(&ctx).await.expect("the revision reads"),
        before,
        "the refused batches wrote nothing"
    );
    let alive = store
        .get_node(&ctx, &"alive".to_owned(), 10)
        .await
        .expect("the live endpoint still reads");
    assert!(
        alive.adjacency.is_empty(),
        "no edge was written to the tombstoned endpoint: {:?}",
        alive.adjacency
    );
    assert!(
        matches!(
            store.get_node(&ctx, &"dead".to_owned(), 10).await,
            Err(GraphStoreError::NotFound)
        ),
        "the tombstoned node was not brought back as a phantom"
    );
}

/// `node_types` answers each live node's type, and nothing for a tombstoned
/// or unknown id -- the same visibility `hydrate_nodes` has, so a read that
/// filters on it first returns what a filter after hydration would.
pub async fn node_types_answers_the_live_nodes_it_is_asked_about(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("typed-a", "a"), node("typed-gone", "gone")],
            vec![edge("typed-a", "typed-ghost")],
        ),
    )
    .await
    .expect("the batch commits");
    let ids: std::collections::BTreeMap<String, i64> = store
        .resolve_node_ids(
            &ctx,
            &[
                "typed-a".to_owned(),
                "typed-gone".to_owned(),
                "typed-ghost".to_owned(),
            ],
        )
        .await
        .expect("the keys resolve")
        .into_iter()
        .collect();
    store
        .soft_delete(&ctx, DeleteRequest::Node("typed-gone".to_owned()))
        .await
        .expect("the node is tombstoned");

    let asked: Vec<i64> = ["typed-a", "typed-gone", "typed-ghost"]
        .iter()
        .map(|key| ids[*key])
        .chain(std::iter::once(i64::MAX))
        .collect();
    let answered: std::collections::BTreeMap<i64, String> = store
        .node_types(&ctx, &asked)
        .await
        .expect("both stores answer node_types")
        .into_iter()
        .collect();

    assert_eq!(
        answered.get(&ids["typed-a"]).map(String::as_str),
        Some(OWNED)
    );
    assert!(
        answered
            .get(&ids["typed-ghost"])
            .is_some_and(|type_id| type_id != OWNED),
        "the phantom answers its own type: {answered:?}"
    );
    assert_eq!(
        answered.len(),
        2,
        "no tombstoned or unknown id answers: {answered:?}"
    );
}

/// A node's delete racing a delete of one of its own edges tombstones every
/// edge once and reports each once, between the two answers.
///
/// A node's delete tombstones its incident edges in its own transaction; a
/// concurrent edge delete may reach one of them first. Whichever order the
/// store serializes them in, the edge is one row, so one tombstone and one
/// report -- neither counted by both, nor by neither.
pub async fn a_node_delete_racing_its_edge_delete_counts_every_edge_once(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    const INCIDENT: usize = 3;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    for round in 0..16 {
        let key = format!("hub-{round}");
        let neighbours: Vec<String> = (0..INCIDENT)
            .map(|index| format!("spoke-{round}-{index}"))
            .collect();
        let mut nodes = vec![node(&key, "hub")];
        nodes.extend(neighbours.iter().map(|n| node(n, n)));
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(nodes, neighbours.iter().map(|n| edge(&key, n)).collect()),
        )
        .await
        .expect("the hub and its edges are created");
        let raced_edge = store
            .get_node(&reader, &neighbours[0], 10)
            .await
            .expect("the spoke reads")
            .adjacency
            .first()
            .expect("the spoke has its edge")
            .edge_key
            .clone();

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let spawn = |request: DeleteRequest| {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                store.soft_delete(&ctx, request).await
            })
        };
        let node_delete = spawn(DeleteRequest::Node(key.clone()));
        let edge_delete = spawn(DeleteRequest::Edge(raced_edge));
        let node_delete = node_delete
            .await
            .expect("the task does not panic")
            .expect("a node delete racing an edge delete is not a failure");
        let edge_delete = edge_delete
            .await
            .expect("the task does not panic")
            .expect("an edge delete racing its node's delete is not a failure");

        assert_eq!(
            node_delete.tombstoned_nodes, 1,
            "round {round}: the hub is tombstoned"
        );
        assert_eq!(
            edge_delete.tombstoned_nodes, 0,
            "round {round}: an edge delete takes no node"
        );
        assert!(
            edge_delete.tombstoned_edges <= 1,
            "round {round}: an edge delete tombstones its one edge at most"
        );
        assert_eq!(
            node_delete.tombstoned_edges + edge_delete.tombstoned_edges,
            INCIDENT as u64,
            "round {round}: each incident edge is tombstoned once and reported once \
             (node delete {}, edge delete {})",
            node_delete.tombstoned_edges,
            edge_delete.tombstoned_edges
        );
        for neighbour in &neighbours {
            let adjacency = store
                .get_node(&reader, neighbour, 10)
                .await
                .unwrap_or_else(|error| panic!("round {round}: {neighbour} reads: {error}"))
                .adjacency;
            assert!(
                adjacency.is_empty(),
                "round {round}: no edge to {neighbour} survives"
            );
        }
    }
}

/// Two scopes racing to claim one unowned edge leave it with exactly one of
/// them, and tell the other.
///
/// An edge first written by an unscoped ingest is unowned, and the first
/// scoped batch to name it claims it. The guard against taking an owned edge
/// reads ownership before it writes, so two scopes that both read the edge
/// unowned before either commits were both admitted, and whichever wrote
/// second overwrote the first's mark: the loser's later replacement no longer
/// removed the edge, the winner's did, and neither was told. The claim is a
/// compare-and-set on the ownership that was read now, so the write that
/// matched nothing answers the conflict a known owner answers.
///
/// Sixteen rounds behind a barrier, on a fresh pair of scopes each. On a
/// store that serializes `ingest` under one lock the window cannot open, and
/// the case proves that both routes -- read the owner, or lose the write --
/// answer with one owner and one conflict.
pub async fn two_scopes_racing_to_claim_an_unowned_edge_leave_it_with_one(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    for round in 0..16 {
        let repository = format!("acme/infra-{round}");
        let component = format!("auth-{round}");
        // Both nodes satisfy both scope attributes, so either scope may
        // declare the edge between them.
        let shared = |key: &str| NodeSpec {
            node_key: key.to_owned(),
            type_id: OWNED.to_owned(),
            name: Some(key.to_owned()),
            payload: Some(serde_json::json!({
                "repository": repository,
                "component": component,
            })),
            ..NodeSpec::default()
        };
        let (first, second) = (format!("first-{round}"), format!("second-{round}"));
        // An unscoped ingest: the edge exists and nobody owns it.
        ingest_batch(
            store.as_ref(),
            &reader,
            batch(
                vec![shared(&first), shared(&second)],
                vec![edge(&first, &second)],
            ),
        )
        .await
        .expect("the unowned edge is created");

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let claim = |attribute: &'static str, value: String| {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let batch = IngestRequest {
                replace_scope: Some(ReplaceScope {
                    attribute: attribute.to_owned(),
                    value,
                    generation: 1,
                }),
                ..batch(
                    vec![shared(&first), shared(&second)],
                    vec![edge(&first, &second)],
                )
            };
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                gate.wait().await;
                ingest_batch(store.as_ref(), &ctx, batch).await
            })
        };
        let by_repository = claim("repository", repository.clone());
        let by_component = claim("component", component.clone());
        let by_repository = by_repository.await.expect("the task does not panic");
        let by_component = by_component.await.expect("the task does not panic");

        let (winner, loser) = match (&by_repository, &by_component) {
            (Ok(_), Err(loser)) => (("repository", repository.clone()), loser),
            (Err(loser), Ok(_)) => (("component", component.clone()), loser),
            (Ok(_), Ok(_)) => panic!(
                "round {round}: both scopes were told they claimed the edge; the \
                 second claim overwrote the first and nobody was told"
            ),
            (Err(repository), Err(component)) => panic!(
                "round {round}: neither scope claimed the edge: {repository:?} / \
                 {component:?}"
            ),
        };
        assert!(
            matches!(loser, GraphStoreError::Conflict { .. }),
            "round {round}: the scope that lost the claim is told a conflict it can act \
             on: {loser:?}"
        );

        // The winner owns it: its next replacement without the edge removes
        // it, which is the observable half of ownership.
        let outcome = ingest_batch(
            store.as_ref(),
            &reader,
            IngestRequest {
                replace_scope: Some(ReplaceScope {
                    attribute: winner.0.to_owned(),
                    value: winner.1,
                    generation: 2,
                }),
                ..batch(vec![shared(&first), shared(&second)], Vec::new())
            },
        )
        .await
        .expect("the owner re-declares itself without the edge");
        assert_eq!(
            outcome.counts.scope_removed_edges, 1,
            "round {round}: the edge left with the scope that won the claim: {:?}",
            outcome.counts
        );
    }
}

/// A node ingested under a new key is a different node, and the edges of the
/// old one stay with the old one.
///
/// `fr-stable-identity`: there is no re-key operation. An edge's key is
/// derived from its endpoints' keys, so an edge declared against the old key
/// names the old node, and nothing moves it when the producer starts keying
/// the same object differently. The old node is not tombstoned by that
/// either; retiring it is a delete the producer issues.
pub async fn an_edge_does_not_follow_a_node_ingested_under_a_new_key(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("old-key", "the object"), node("other", "other")],
            vec![edge("old-key", "other")],
        ),
    )
    .await
    .expect("the object and its edge are created");
    // The same object, as the producer now keys it: a new node, not a new
    // version of the old one.
    ingest_batch(
        store,
        &ctx,
        batch(vec![node("new-key", "the object")], Vec::new()),
    )
    .await
    .expect("the re-keyed object is created");

    let old = store
        .get_node(&ctx, &"old-key".to_owned(), 10)
        .await
        .expect("the old key still names its node");
    let new = store
        .get_node(&ctx, &"new-key".to_owned(), 10)
        .await
        .expect("the new key names a node of its own");
    assert_eq!(
        old.adjacency.len(),
        1,
        "the edge stays with the node it was declared against: {:?}",
        old.adjacency
    );
    assert!(
        new.adjacency.is_empty(),
        "nothing followed the object to its new key: {:?}",
        new.adjacency
    );
    let other = store
        .get_node(&ctx, &"other".to_owned(), 10)
        .await
        .expect("the neighbour reads");
    let neighbours: Vec<&str> = other
        .adjacency
        .iter()
        .map(|entry| entry.neighbor_key.as_str())
        .collect();
    assert_eq!(
        neighbours,
        ["old-key"],
        "the neighbour still sees the old node, and only it"
    );
}

/// `expected_version` on a key with no node: zero is "there must be none"
/// and holds; anything else names a row that is not there and is a conflict.
///
/// A stored version is 1 or more, so `Some(0)` is the one conditional a
/// producer can make without a version to read back, and it is how a key is
/// claimed exactly once. `Some(3)` on an absent key used to insert quietly:
/// the only compare-and-set token this gear offers passed against a version
/// that never existed.
pub async fn an_expected_version_on_an_absent_key_is_a_conflict_unless_it_is_zero(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    let mut claim = node("fresh", "fresh");
    claim.expected_version = Some(0);
    let outcome = ingest_batch(store, &ctx, batch(vec![claim], Vec::new()))
        .await
        .expect("zero on an absent key is the claim it is meant to be");
    assert_eq!(outcome.counts.nodes_inserted, 1, "{:?}", outcome.counts);

    let mut wrong = node("absent", "absent");
    wrong.expected_version = Some(3);
    let refused = ingest_batch(store, &ctx, batch(vec![wrong], Vec::new()))
        .await
        .expect_err("an expectation of version 3 names a row that is not there");
    assert!(
        matches!(&refused, GraphStoreError::Conflict { reason } if reason.contains("no node is stored")),
        "the refusal says the row is absent: {refused:?}"
    );
    assert!(
        store.get_node(&ctx, &"absent".to_owned(), 1).await.is_err(),
        "nothing was inserted under the refused expectation"
    );

    let mut again = node("fresh", "fresh");
    again.expected_version = Some(0);
    let refused = ingest_batch(store, &ctx, batch(vec![again], Vec::new()))
        .await
        .expect_err("zero on an existing key is a conflict: the key is taken");
    assert!(
        matches!(&refused, GraphStoreError::Conflict { reason } if reason.contains("stored version is 1")),
        "{refused:?}"
    );
}

/// Two writers claiming one key with `expected_version: Some(0)` -- exactly
/// one gets it, and the other is told.
///
/// This is how a producer claims a version number across replicas without a
/// lock and without a read: both try to create the same key under "there
/// must be none", and the compare-and-set in the statement decides. Sixteen
/// barrier rounds; on a store that serializes `ingest` the second writer reads
/// the first's row and the case proves the arithmetic.
pub async fn two_creators_with_expected_version_zero_do_not_both_win(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    for round in 0..16 {
        let key = format!("claim-{round}");
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let creator = |name: &'static str| {
            let store = std::sync::Arc::clone(&store);
            let gate = std::sync::Arc::clone(&gate);
            let key = key.clone();
            tokio::spawn(async move {
                let scope = AccessScope::for_tenant(tenant);
                let ctx = ctx(tenant, &scope, None);
                let mut spec = node(&key, name);
                spec.expected_version = Some(0);
                gate.wait().await;
                ingest_batch(store.as_ref(), &ctx, batch(vec![spec], Vec::new())).await
            })
        };
        // Both are spawned before either is awaited: the barrier is for two,
        // and a creator awaited alone waits at it for a partner that never
        // starts.
        let (left, right) = (creator("left"), creator("right"));
        let left = left.await.expect("the task does not panic");
        let right = right.await.expect("the task does not panic");
        let won = [left.is_ok(), right.is_ok()]
            .into_iter()
            .filter(|ok| *ok)
            .count();
        assert_eq!(
            won, 1,
            "round {round}: exactly one creator claims the key; left {left:?}, right {right:?}"
        );
        let loser = match (left, right) {
            (Err(loser), Ok(_)) | (Ok(_), Err(loser)) => loser,
            other => panic!("round {round}: one winner was asserted above, got {other:?}"),
        };
        assert!(
            matches!(loser, GraphStoreError::Conflict { .. }),
            "round {round}: the loser is told a conflict it can act on: {loser:?}"
        );
        store
            .get_node(&reader, &key, 1)
            .await
            .expect("the winner's node is there");
    }
}

/// A registration batch is one act: one conflicting type registers nothing,
/// in whichever order the batch names it, and the refusal names the type.
///
/// `fr-type-registration` requires batch atomicity. A producer registering
/// its whole ontology before the first write meets this when one type has
/// drifted: the answer is `on_existing: update` for a compatible drift, or
/// a batch without the drifted type, and this case is what that producer
/// can rely on either way.
pub async fn a_batch_with_one_conflicting_type_registers_none_and_names_it(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_requirements(store, &ctx, &["proposed"]).await;

    let conflicting = requirement_revision(
        &requirement_properties(&["proposed", "approved"], true, false),
        &["key", "statement"],
        &["/payload/status"],
    );
    let newcomer_id =
        "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.newcomer.v1~";
    let newcomer = || TypeRegistration {
        type_id: newcomer_id.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{newcomer_id}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
                { "type": "object", "properties": { "payload": {
                    "type": "object",
                    "properties": { "note": { "type": "string" } }
                } } }
            ]
        }),
    };

    for (label, batch) in [
        ("conflict first", vec![conflicting.clone(), newcomer()]),
        ("conflict last", vec![newcomer(), conflicting.clone()]),
    ] {
        let refused = store
            .register_types(&ctx, batch)
            .await
            .expect_err("one changed schema refuses the batch");
        assert!(
            matches!(&refused, GraphStoreError::Conflict { reason } if reason.contains(EVOLVING)),
            "{label}: the refusal names the drifted type: {refused:?}"
        );
        let absent = store
            .get_type(&ctx, &newcomer_id.to_owned())
            .await
            .expect_err("the newcomer was in a refused batch and is not registered");
        assert!(
            matches!(absent, GraphStoreError::NotFound),
            "{label}: nothing of a refused batch is registered: {absent:?}"
        );
    }
}

/// A replacement removes only what carries its attribute: a node of a
/// scope-managed type whose payload does not name the scope is not the
/// scope's, and stays.
///
/// Membership is the payload field `attribute = value`, not the type and not
/// the batch: a producer whose nodes do not carry the attribute sees a
/// replacement remove nothing, which is this case's second half, and the
/// reason "`replace_scope` does nothing" is a payload without the field.
pub async fn a_replacement_leaves_alone_what_does_not_carry_its_attribute(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");

    // One node in the scope, one of the same type with no `repository` at all.
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                scoped_node("in-scope", "acme/infra"),
                node("unscoped", "unscoped"),
            ],
            Vec::new(),
        ),
    )
    .await
    .expect("both nodes are created by an ordinary ingest");

    // A replacement that names neither: the unscoped node is not the scope's
    // to remove; the in-scope one is.
    let outcome = ingest_batch(store, &ctx, batch_replacing(Vec::new(), Vec::new(), 1))
        .await
        .expect("an empty replacement commits");
    assert_eq!(
        outcome.counts.scope_removed_nodes, 1,
        "only the node carrying the attribute is the scope's: {:?}",
        outcome.counts
    );
    assert!(
        store
            .get_node(&ctx, &"in-scope".to_owned(), 1)
            .await
            .is_err(),
        "the scope's node is gone"
    );
    store
        .get_node(&ctx, &"unscoped".to_owned(), 1)
        .await
        .expect("a node without the attribute is left alone by every replacement");
}

// ---------------------------------------------------------------------------
// Direction, discriminator and version on reads (gears-rust #5239, #5240,
// #5529)
// ---------------------------------------------------------------------------

/// `a → b` twice (discriminators `x` and `y`) and `a → c` with none: the
/// graph every direction and discriminator case below reads.
async fn seed_relations(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    store
        .register_types(ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let related = |dst: &str, discriminator: Option<&str>| EdgeSpec {
        discriminator: discriminator.map(ToOwned::to_owned),
        ..edge("rel-a", dst)
    };
    ingest_batch(
        store,
        ctx,
        batch(
            vec![node("rel-a", "a"), node("rel-b", "b"), node("rel-c", "c")],
            vec![
                related("rel-b", Some("x")),
                related("rel-b", Some("y")),
                related("rel-c", None),
            ],
        ),
    )
    .await
    .expect("the relations commit");
}

async fn hop(
    engine: &dyn GraphEngineV1,
    ctx: &StoreCtx<'_>,
    frontier: Vec<NodeId>,
    direction: Direction,
    discriminators: Option<&[&str]>,
) -> (Vec<NodeId>, Vec<(String, String, Option<String>)>) {
    let response = engine
        .expand(
            ctx,
            ExpandRequest {
                frontier,
                direction,
                edge_types: None,
                discriminators: discriminators
                    .map(|values| values.iter().map(|&v| v.to_owned()).collect()),
                labels: None,
                budget: HopBudget {
                    max_frontier: 100,
                    max_edges_scanned: 1_000,
                },
                with_degrees: false,
            },
        )
        .await
        .expect("the hop runs");
    let mut edges: Vec<(String, String, Option<String>)> = response
        .edges
        .into_iter()
        .map(|e| (e.src, e.dst, e.discriminator))
        .collect();
    edges.sort();
    let mut reached = response.reached;
    reached.sort_unstable();
    (reached, edges)
}

/// A hop follows only the direction it is asked for (the acceptance of
/// gears-rust #5239: edge A → B, from B `Outgoing` finds nothing, `Incoming`
/// finds A, `Either` finds A).
pub async fn a_hop_follows_only_its_direction(
    store: &dyn GraphStoreV1,
    engine: &dyn GraphEngineV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_relations(store, &ctx).await;
    let ids: BTreeMap<String, NodeId> = store
        .resolve_node_ids(&ctx, &["rel-a".into(), "rel-b".into(), "rel-c".into()])
        .await
        .expect("the keys resolve")
        .into_iter()
        .collect();
    let (a, b, c) = (ids["rel-a"], ids["rel-b"], ids["rel-c"]);

    let (reached, edges) = hop(engine, &ctx, vec![b], Direction::Outgoing, None).await;
    assert!(
        reached.is_empty() && edges.is_empty(),
        "nothing leaves b: {edges:?}"
    );

    for direction in [Direction::Incoming, Direction::Either] {
        let (reached, edges) = hop(engine, &ctx, vec![b], direction, None).await;
        assert_eq!(reached, vec![a], "{direction:?} from b reaches a");
        assert_eq!(edges.len(), 2, "{direction:?}: both a → b edges: {edges:?}");
    }

    // Both ends of a → b in the frontier. `Outgoing` scans the edge for its
    // source, and must not carry the walk back to that source as if it had
    // been followed in.
    let (reached, _) = hop(engine, &ctx, vec![a, b], Direction::Outgoing, None).await;
    let mut want = vec![b, c];
    want.sort_unstable();
    assert_eq!(
        reached, want,
        "an outgoing hop reaches only destinations, even when the source is in the frontier"
    );
}

/// A traversed edge says which relation it is, and a hop can be narrowed to
/// some (the acceptance of gears-rust #5240: two edges of one type from A to
/// B with `x` and `y` both come back with their discriminators, and with the
/// filter `x` only the `x` edge does).
pub async fn a_hop_reports_and_filters_discriminators(
    store: &dyn GraphStoreV1,
    engine: &dyn GraphEngineV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_relations(store, &ctx).await;
    let a = store
        .resolve_node_ids(&ctx, &["rel-a".to_owned()])
        .await
        .expect("the key resolves")[0]
        .1;
    let b = store
        .resolve_node_ids(&ctx, &["rel-b".to_owned()])
        .await
        .expect("the key resolves")[0]
        .1;
    let ab = |d: Option<&str>| {
        (
            "rel-a".to_owned(),
            "rel-b".to_owned(),
            d.map(ToOwned::to_owned),
        )
    };
    let ac = ("rel-a".to_owned(), "rel-c".to_owned(), None);

    let (_, edges) = hop(engine, &ctx, vec![a], Direction::Outgoing, None).await;
    assert_eq!(
        edges,
        vec![ab(Some("x")), ab(Some("y")), ac.clone()],
        "every edge carries its own discriminator, and none when it has none"
    );

    let (reached, edges) = hop(engine, &ctx, vec![a], Direction::Outgoing, Some(&["x"])).await;
    assert_eq!(
        edges,
        vec![ab(Some("x"))],
        "the filter keeps the x edge only"
    );
    assert_eq!(reached, vec![b], "and reaches only through it");

    let (reached, edges) = hop(engine, &ctx, vec![a], Direction::Outgoing, Some(&["z"])).await;
    assert!(
        reached.is_empty() && edges.is_empty(),
        "an edge without a discriminator never matches a filter: {edges:?}"
    );

    // The node read names the relation too: it is the same question asked
    // of a node's own edges.
    let view = store
        .get_node(&ctx, &"rel-a".to_owned(), 100)
        .await
        .expect("the node reads");
    let mut adjacency: Vec<(String, Option<String>)> = view
        .adjacency
        .into_iter()
        .map(|entry| (entry.neighbor_key, entry.discriminator))
        .collect();
    adjacency.sort();
    assert_eq!(
        adjacency,
        vec![
            ("rel-b".to_owned(), Some("x".to_owned())),
            ("rel-b".to_owned(), Some("y".to_owned())),
            ("rel-c".to_owned(), None),
        ],
        "the node read's adjacency carries each edge's discriminator"
    );
}

/// Every read that returns a node returns the version `expected_version`
/// compares against, so read → change → write-if-unchanged can be written;
/// an edge read carries the edge's own.
pub async fn a_read_returns_the_version_a_write_compares_against(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_relations(store, &ctx).await;

    let version_of = |view: &graph_storage_sdk::models::NodeView| view.envelope.version;
    let first = store
        .get_node(&ctx, &"rel-a".to_owned(), 10)
        .await
        .expect("the node reads");
    assert_eq!(version_of(&first), Some(1), "a new node is at version 1");

    // Write back on the version just read: accepted, and the read moves.
    let mut update = batch(vec![node("rel-a", "a, renamed")], Vec::new());
    update.nodes[0].expected_version = version_of(&first);
    ingest_batch(store, &ctx, update)
        .await
        .expect("a write on the version just read commits");
    let second = store
        .get_node(&ctx, &"rel-a".to_owned(), 10)
        .await
        .expect("the node reads");
    assert_eq!(version_of(&second), Some(2), "the update advanced it");

    // The same stale version again: refused, because someone wrote between.
    let mut stale = batch(vec![node("rel-a", "a, overwritten")], Vec::new());
    stale.nodes[0].expected_version = version_of(&first);
    assert!(
        ingest_batch(store, &ctx, stale).await.is_err(),
        "a write on a version that moved is refused"
    );

    // The projection row and the traversal hydration are the other two
    // reads a producer edits from.
    let page = store
        .project_table(&ctx, ProjectionRequest::default())
        .await
        .expect("projection succeeds");
    let row = page
        .items
        .iter()
        .find(|row| row.node_key == "rel-a")
        .expect("the node is projected");
    assert_eq!(row.envelope.version, Some(2), "the projection row agrees");
    let id = store
        .resolve_node_ids(&ctx, &["rel-a".to_owned()])
        .await
        .expect("the key resolves")[0]
        .1;
    let hydrated = store
        .hydrate_nodes(&ctx, &[id])
        .await
        .expect("hydration succeeds");
    assert_eq!(hydrated[0].envelope.version, Some(2), "hydration agrees");

    let edge_key = second.adjacency[0].edge_key.clone();
    let edge = store
        .get_edge(&ctx, &edge_key)
        .await
        .expect("the edge reads");
    assert_eq!(
        edge.envelope.version,
        Some(1),
        "an edge carries its own version"
    );
}

/// An edge's `expected_version` is a compare-and-set as a node's is: `0`
/// claims a key with no live edge, `n` writes only over version `n`, a
/// mismatch is `VersionMismatch`, and a tombstoned edge counts as absent.
pub async fn an_edge_write_compares_its_version(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let link = |note: &str, expected: Option<i64>| EdgeSpec {
        payload: Some(serde_json::json!({ "note": note })),
        expected_version: expected,
        ..edge("cas-a", "cas-b")
    };
    let write = |spec: EdgeSpec| ingest_batch(store, &ctx, batch(Vec::new(), vec![spec]));
    let mismatch = |result: Result<_, GraphStoreError>, what: &str| {
        assert!(
            matches!(result, Err(GraphStoreError::VersionMismatch { .. })),
            "{what}: got {result:?}"
        );
    };

    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("cas-a", "a"), node("cas-b", "b")],
            vec![link("one", Some(0))],
        ),
    )
    .await
    .expect("`0` claims a key with no edge");
    let edge_key = store
        .get_node(&ctx, &"cas-a".to_owned(), 10)
        .await
        .expect("the node reads")
        .adjacency[0]
        .edge_key
        .clone();
    assert_eq!(edge_version(store, &ctx, &edge_key).await, Some(1));

    mismatch(write(link("two", Some(0))).await, "`0` over a live edge");
    write(link("two", Some(1)))
        .await
        .expect("a write on the version just read commits");
    assert_eq!(edge_version(store, &ctx, &edge_key).await, Some(2));
    mismatch(write(link("three", Some(1))).await, "a version that moved");
    write(link("two", Some(2)))
        .await
        .expect("an unchanged write on the current version is accepted");
    assert_eq!(
        edge_version(store, &ctx, &edge_key).await,
        Some(2),
        "a write that changes nothing does not advance it"
    );
    mismatch(
        write(EdgeSpec {
            expected_version: Some(1),
            ..edge("cas-b", "cas-a")
        })
        .await,
        "a version of an edge never stored",
    );

    store
        .soft_delete(&ctx, DeleteRequest::Edge(edge_key.clone()))
        .await
        .expect("the edge is tombstoned");
    mismatch(
        write(link("four", Some(2))).await,
        "a version of a deleted edge",
    );
    write(link("four", Some(0)))
        .await
        .expect("`0` revives a tombstoned edge");
    assert_eq!(
        edge_version(store, &ctx, &edge_key).await,
        Some(4),
        "the deletion and the revival each advanced it"
    );
}

/// An edge delete under `expected_version` removes the edge it was read as
/// and refuses one written since; an edge already deleted is the no-op it is
/// without the condition, so a retry succeeds.
pub async fn an_edge_delete_compares_its_version(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let link = |note: &str| EdgeSpec {
        payload: Some(serde_json::json!({ "note": note })),
        ..edge("del-a", "del-b")
    };
    for note in ["one", "two"] {
        let nodes = vec![node("del-a", "a"), node("del-b", "b")];
        ingest_batch(store, &ctx, batch(nodes, vec![link(note)]))
            .await
            .expect("the edge is written");
    }
    let edge_key = store
        .get_node(&ctx, &"del-a".to_owned(), 10)
        .await
        .expect("the node reads")
        .adjacency[0]
        .edge_key
        .clone();
    let at = |expected_version| {
        store.soft_delete(
            &ctx,
            DeleteRequest::EdgeAtVersion {
                edge_key: edge_key.clone(),
                expected_version,
            },
        )
    };

    let stale = at(1).await;
    assert!(
        matches!(stale, Err(GraphStoreError::VersionMismatch { .. })),
        "{stale:?}"
    );
    assert_eq!(edge_version(store, &ctx, &edge_key).await, Some(2));
    let deleted = at(2).await.expect("the version just read is deleted");
    assert_eq!(deleted.tombstoned_edges, 1);
    let again = at(2).await.expect("a retry is a no-op");
    assert_eq!(again.tombstoned_edges, 0);
    assert_eq!(again.revision, deleted.revision);

    let missing = store
        .soft_delete(
            &ctx,
            DeleteRequest::EdgeAtVersion {
                edge_key: "never-stored".to_owned(),
                expected_version: 1,
            },
        )
        .await;
    assert!(
        matches!(missing, Err(GraphStoreError::NotFound)),
        "{missing:?}"
    );
}

/// The version an edge read carries.
async fn edge_version(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>, key: &str) -> Option<i64> {
    store
        .get_edge(ctx, &key.to_owned())
        .await
        .expect("the edge reads")
        .envelope
        .version
}

/// Batches that overlap on keys, written at once, all land (gears-rust
/// #5042).
///
/// Studio's ordinary shape: two syncs of one repository, a sync and a manual
/// edit, two backend replicas. Each writer upserts its own random subset of
/// one shared key pool, in its own order, with edges between the keys it
/// names -- some of them to keys no batch has written yet, which become
/// phantoms -- and a few new edges every writer declares alike. Row locks taken in request order made two such batches lock the
/// same rows in opposite orders, and the server broke the cycle by killing
/// one: most of these batches came back `SERIALIZATION`. A store whose writes
/// lock rows in one canonical order has no cycle to break, so every batch
/// commits and the only waiting is behind a lock, never a retry.
pub async fn overlapping_batches_all_land(store: std::sync::Arc<dyn GraphStoreV1>, tenant: Uuid) {
    const KEYS: usize = 40;
    const WRITERS: usize = 6;
    const ROUNDS: usize = 4;
    const PER_BATCH: usize = 16;

    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");

    // A deterministic shuffle per writer and round: a fixed seed is a
    // reproducible failure, and a different order per writer is the point.
    let anchors = std::iter::once("anchor".to_owned())
        .chain((0..ROUNDS).flat_map(|round| (1..=4).map(move |k| format!("anchor-{round}-{k}"))))
        .map(|key| node(&key, "anchor"))
        .collect();
    ingest_batch(store.as_ref(), &reader, batch(anchors, Vec::new()))
        .await
        .expect("the anchors commit");

    let pick = |writer: usize, round: usize| -> Vec<usize> {
        let mut keys: Vec<usize> = (0..KEYS).collect();
        let mut state = (writer * 7_919 + round * 104_729 + 1) as u64;
        for i in (1..keys.len()).rev() {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let j = usize::try_from(state >> 33).expect("fits") % (i + 1);
            keys.swap(i, j);
        }
        keys.truncate(PER_BATCH);
        keys
    };

    for round in 0..ROUNDS {
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
        // Collected on purpose: every writer must be spawned before any is
        // awaited, or the first waits at the gate for writers never started.
        #[expect(
            clippy::needless_collect,
            reason = "spawning lazily would deadlock the barrier"
        )]
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let store = std::sync::Arc::clone(&store);
                let gate = std::sync::Arc::clone(&gate);
                let keys = pick(writer, round);
                tokio::spawn(async move {
                    let scope = AccessScope::for_tenant(tenant);
                    let ctx = ctx(tenant, &scope, None);
                    let name = |k: usize| format!("pool-{k}");
                    let nodes = keys
                        .iter()
                        .map(|&k| node(&name(k), &format!("w{writer} r{round}")))
                        .collect();
                    // A chain in the writer's own order, plus one edge to a
                    // key outside the pool, which is a phantom until a node
                    // of that key is written -- by nobody, here.
                    let mut edges: Vec<EdgeSpec> = keys
                        .windows(2)
                        .map(|pair| edge(&name(pair[0]), &name(pair[1])))
                        .collect();
                    edges.push(edge(&name(keys[0]), &format!("far-{}", keys[1] % 8)));
                    gate.wait().await;
                    ingest_batch(store.as_ref(), &ctx, batch(nodes, edges)).await
                })
            })
            .collect();
        for (writer, task) in writers.into_iter().enumerate() {
            task.await
                .expect("the writer task does not panic")
                .unwrap_or_else(|error| {
                    panic!(
                        "round {round}, writer {writer}: overlapping batches must not abort \
                         each other: {error}"
                    )
                });
        }
    }

    // Edge-only batches: every writer declares the same new edges between
    // anchors that exist and that no batch writes, so no node lock orders the
    // writers first and two of them race to insert one new edge key.
    for round in 0..ROUNDS {
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(WRITERS));
        #[expect(
            clippy::needless_collect,
            reason = "spawning lazily would deadlock the barrier"
        )]
        let writers: Vec<_> = (0..WRITERS)
            .map(|_| {
                let store = std::sync::Arc::clone(&store);
                let gate = std::sync::Arc::clone(&gate);
                let edges = (1..=4)
                    .map(|k| edge("anchor", &format!("anchor-{round}-{k}")))
                    .collect();
                tokio::spawn(async move {
                    let scope = AccessScope::for_tenant(tenant);
                    let ctx = ctx(tenant, &scope, None);
                    gate.wait().await;
                    ingest_batch(store.as_ref(), &ctx, batch(Vec::new(), edges)).await
                })
            })
            .collect();
        for (writer, task) in writers.into_iter().enumerate() {
            task.await
                .expect("the writer task does not panic")
                .unwrap_or_else(|error| {
                    panic!(
                        "edge round {round}, writer {writer}: one new edge declared by \
                         several batches must not abort any of them: {error}"
                    )
                });
        }
    }
}

/// A count answers how many rows the listing with the same type set and
/// `$filter` holds across all its pages, and says when it stopped counting
/// (gears-rust #5108 point 1, #5529 item 2).
pub async fn a_count_agrees_with_the_listing(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_tickets(store, &ctx).await;
    let count = |filter: &str, max: u64| {
        let request = projection(&[INDEXED], filter, &[]);
        let ctx = &ctx;
        async move {
            store
                .count_table(ctx, request, max)
                .await
                .expect("the count answers")
        }
    };

    let all = count("", 100).await;
    assert_eq!((all.count, all.capped), (5, false), "every ticket");
    assert!(
        all.revision.revision > 0,
        "the count reports what it observed"
    );

    let high = count("payload/severity eq 'high'", 100).await;
    let listed = store
        .project_table(
            &ctx,
            projection(
                &[INDEXED],
                "payload/severity eq 'high'",
                &[("node_key", toolkit_odata::SortDir::Asc)],
            ),
        )
        .await
        .expect("the listing answers");
    assert_eq!(
        high.count,
        listed.items.len() as u64,
        "the count is the listing's length"
    );
    assert_eq!((high.count, high.capped), (3, false));

    assert_eq!(
        count("payload/severity eq 'none'", 100).await.count,
        0,
        "a filter nothing matches counts zero"
    );

    let capped = count("payload/severity eq 'high'", 2).await;
    assert_eq!(
        (capped.count, capped.capped),
        (2, true),
        "past the ceiling the count is the ceiling, and says so"
    );
    let exact = count("payload/severity eq 'high'", 3).await;
    assert_eq!(
        (exact.count, exact.capped),
        (3, false),
        "exactly the ceiling is an exact count"
    );

    // A tombstoned row is not listed, so it is not counted.
    store
        .soft_delete(&ctx, DeleteRequest::Node("t1".to_owned()))
        .await
        .expect("the delete commits");
    assert_eq!(count("payload/severity eq 'high'", 100).await.count, 2);
}

/// The two view reads -- `get_node` and the hydration a traversal ends in --
/// say whether a vector is stored, for a node that has one and a node that
/// has none, and return the node as it was written. On the built-in store
/// both read the presence from the database without fetching the vector.
pub async fn the_view_reads_report_whether_a_vector_is_stored(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![summarized(
                "with-vector",
                "Embedded",
                "a text the provider embeds",
            )],
            Vec::new(),
        ),
    )
    .await
    .expect("the embedded batch commits");
    // A node's name is always embedded, so the node without a vector is the
    // one written with embedding switched off, and nothing stored before it.
    let mut plain = batch(vec![node("without-vector", "Plain")], Vec::new());
    plain.options.embed = Some(false);
    ingest_batch(store, &ctx, plain)
        .await
        .expect("the unembedded batch commits");

    let keys = ["with-vector".to_owned(), "without-vector".to_owned()];
    let ids: Vec<_> = store
        .resolve_node_ids(&ctx, &keys)
        .await
        .expect("the keys resolve")
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    let hydrated = store
        .hydrate_nodes(&ctx, &ids)
        .await
        .expect("hydration succeeds");
    assert_eq!(hydrated.len(), 2, "both nodes hydrate: {hydrated:?}");

    for (key, embedded) in [("with-vector", true), ("without-vector", false)] {
        let view = store
            .get_node(&ctx, &key.to_owned(), 10)
            .await
            .expect("the node is readable");
        assert_eq!(view.has_embedding, embedded, "get_node on {key}");
        let row = hydrated
            .iter()
            .find(|row| row.node_key == key)
            .expect("the node is hydrated");
        assert_eq!(row.has_embedding, embedded, "hydration of {key}");
        assert_eq!(row.name, view.name, "both reads agree on {key}");
        assert_eq!(row.payload, view.payload, "both reads agree on {key}");
        assert_eq!(row.envelope, view.envelope, "both reads agree on {key}");
    }
}

/// A batch may carry one key twice, and each occurrence is written over the
/// one before it, in request order: for a node and for an edge alike. The
/// built-in store reads a batch's stored rows up front (gears-rust #5040);
/// what it read for a key describes the row before the batch, and the
/// second occurrence must be compared with what the first one wrote. Here
/// the second occurrence puts back what was stored, which only that
/// comparison sees as a change.
pub async fn a_key_carried_twice_is_written_twice_in_request_order(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    use graph_storage_sdk::models::ItemOutcome;

    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("twice", "stored name"), node("other", "other")],
            vec![edge("twice", "other")],
        ),
    )
    .await
    .expect("the first batch commits");

    let mut changed = edge("twice", "other");
    changed.payload = Some(serde_json::json!({ "weight": 1 }));
    let mut request = batch(
        vec![
            node("twice", "changed name"),
            node("other", "other"),
            node("twice", "stored name"),
        ],
        vec![changed, edge("twice", "other")],
    );
    request.options.report_per_item = true;
    let outcome = ingest_batch(store, &ctx, request)
        .await
        .expect("the batch commits");

    assert_eq!(
        outcome.per_item_nodes,
        Some(vec![
            ItemOutcome::Updated,
            ItemOutcome::Unchanged,
            ItemOutcome::Updated
        ]),
        "the second occurrence changes what the first one wrote back"
    );
    assert_eq!(
        outcome.per_item_edges,
        Some(vec![ItemOutcome::Updated, ItemOutcome::Updated]),
        "and the same for an edge"
    );

    let view = store
        .get_node(&ctx, &"twice".to_owned(), 10)
        .await
        .expect("the node reads");
    assert_eq!(
        view.name.as_deref(),
        Some("stored name"),
        "the last write wins"
    );
    assert_eq!(
        view.envelope.version,
        Some(3),
        "a stored row and two writes, three versions"
    );
    assert_eq!(view.adjacency.len(), 1, "one edge, written twice");
    let stored = store
        .get_edge(&ctx, &view.adjacency[0].edge_key)
        .await
        .expect("the edge reads");
    // The two stores spell an empty edge payload differently (`{}` and
    // absent); what matters here is that the first write's weight is gone.
    assert_eq!(
        stored.payload.unwrap_or_else(|| serde_json::json!({})),
        serde_json::json!({}),
        "the last write wins"
    );
}

// --- purge (gears-rust #5194) -------------------------------------------------

/// The ontology plus the analysis edge type the purge cases attach.
fn ontology_with_analysis() -> Vec<TypeRegistration> {
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: ANALYSIS.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{ANALYSIS}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~" }]
        }),
    });
    types
}

fn concluded(src: &str, dst: &str) -> EdgeSpec {
    EdgeSpec {
        type_id: ANALYSIS.to_owned(),
        src_node_key: src.to_owned(),
        dst_node_key: dst.to_owned(),
        payload: Some(serde_json::json!({
            "provenance": {
                "produced_by": {
                    "subject_id": "00000000-0000-0000-0000-0000000000aa",
                    "subject_type": "gts.cf.core.security.subject_service.v1~"
                },
                "method": "static-analysis"
            }
        })),
        ..EdgeSpec::default()
    }
}

/// A purge removes the node, its static and its analysis edges, advances the
/// revision once, leaves the node in no read, and frees its key.
pub async fn a_purge_removes_a_node_and_every_edge_and_frees_its_key(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_with_analysis())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![
                summarized("erased", "Erased fact", "a text about the erased fact"),
                node("neighbour", "Neighbour"),
                node("observer", "Observer"),
            ],
            vec![edge("erased", "neighbour"), concluded("observer", "erased")],
        ),
    )
    .await
    .expect("the batch commits");
    let before = store.revision(&ctx).await.expect("revision reads");

    let outcome = store
        .purge_node(&ctx, "erased".to_owned(), PurgeOptions::default())
        .await
        .expect("the purge commits");
    assert_eq!(
        (outcome.purged_nodes, outcome.purged_edges),
        (1, 2),
        "the node and both edges, the analysis edge included"
    );
    assert_eq!(outcome.revision.revision, before.revision + 1, "one change");

    assert!(
        matches!(
            store.get_node(&ctx, &"erased".to_owned(), 10).await,
            Err(GraphStoreError::NotFound)
        ),
        "the node reads as absent"
    );
    let neighbour = store
        .get_node(&ctx, &"neighbour".to_owned(), 10)
        .await
        .expect("the neighbour stays");
    assert!(neighbour.adjacency.is_empty(), "no edge is left behind");
    assert!(
        !search_vector(store, &ctx, "a text about the erased fact", EPOCH)
            .await
            .iter()
            .any(|key| key == "erased"),
        "the vector is gone with the row"
    );

    let mut again = batch(vec![node("erased", "Back again")], Vec::new());
    again.options.report_per_item = true;
    let outcome = ingest_batch(store, &ctx, again)
        .await
        .expect("the key is free");
    assert_eq!(
        outcome.per_item_nodes,
        Some(vec![graph_storage_sdk::models::ItemOutcome::Inserted]),
        "a purged key is inserted anew, not refused as tombstoned"
    );
}

/// A tombstoned node is purged like a live one: the way to erase what soft
/// deletes left behind. Purging what is not stored -- never, or again -- is
/// no change and no error.
pub async fn a_purge_takes_a_tombstone_and_repeats_as_no_change(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("gone", "Gone"), node("peer", "Peer")],
            vec![edge("gone", "peer")],
        ),
    )
    .await
    .expect("the batch commits");
    store
        .soft_delete(&ctx, DeleteRequest::Node("gone".to_owned()))
        .await
        .expect("the soft delete commits");

    let outcome = store
        .purge_node(&ctx, "gone".to_owned(), PurgeOptions::default())
        .await
        .expect("the tombstone is purged");
    assert_eq!(
        (outcome.purged_nodes, outcome.purged_edges),
        (1, 1),
        "the tombstoned node and its tombstoned edge"
    );

    let revision = store.revision(&ctx).await.expect("revision reads");
    for key in ["gone", "never-stored"] {
        let outcome = store
            .purge_node(&ctx, key.to_owned(), PurgeOptions::default())
            .await
            .expect("purging nothing is not an error");
        assert_eq!(
            (outcome.purged_nodes, outcome.purged_edges),
            (0, 0),
            "{key}"
        );
        assert_eq!(outcome.revision, revision, "{key}: no change, no revision");
    }
    let mut again = batch(vec![node("gone", "Back")], Vec::new());
    again.options.report_per_item = true;
    assert_eq!(
        ingest_batch(store, &ctx, again)
            .await
            .expect("the key is free")
            .per_item_nodes,
        Some(vec![graph_storage_sdk::models::ItemOutcome::Inserted])
    );
}

/// An empty replacement is its scope's erasure, and a member soft-deleted
/// before it is erased with the rest: a tombstone keeps its payload and
/// vector, and used to stay for good (gears-rust #5194).
pub async fn a_scope_erasure_removes_its_tombstoned_members(
    store: &impl GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("member", "acme/infra"),
                scoped_node("tombstoned-member", "acme/infra"),
            ],
            Vec::new(),
            1,
        ),
    )
    .await
    .expect("the scope lands");
    store
        .soft_delete(&ctx, DeleteRequest::Node("tombstoned-member".to_owned()))
        .await
        .expect("the member is tombstoned");

    let outcome = ingest_batch(store, &ctx, batch_replacing(Vec::new(), Vec::new(), 2))
        .await
        .expect("the erasure commits");
    assert_eq!(
        outcome.counts.scope_removed_nodes, 2,
        "the live member and the tombstoned one"
    );

    // The key is free only if the row is gone: a tombstone refuses it.
    let mut again = batch(
        vec![scoped_node("tombstoned-member", "acme/other")],
        Vec::new(),
    );
    again.options.report_per_item = true;
    assert_eq!(
        ingest_batch(store, &ctx, again)
            .await
            .expect("the key is free after the erasure")
            .per_item_nodes,
        Some(vec![graph_storage_sdk::models::ItemOutcome::Inserted])
    );
}

/// A replacement whose only removal is a tombstoned edge of a departing
/// node -- the node itself kept by a live analysis edge -- reports that
/// edge and moves the revision: a row left the store (gears-rust #5906).
pub async fn a_tombstoned_edge_a_replacement_removes_is_counted(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_both_families(store, &ctx).await;
    ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("held", "acme/infra"),
                scoped_node("other", "acme/infra"),
                scoped_node("third", "acme/infra"),
            ],
            vec![
                analysis_edge("held", "other", "keeps"),
                analysis_edge("held", "third", "retracted"),
            ],
            1,
        ),
    )
    .await
    .expect("the first snapshot lands");
    let retracted = store
        .get_node(&ctx, &"held".to_owned(), 10)
        .await
        .expect("the node reads")
        .adjacency
        .into_iter()
        .find(|entry| entry.neighbor_key == "third")
        .expect("the edge to `third` is adjacent")
        .edge_key;
    store
        .soft_delete(&ctx, DeleteRequest::Edge(retracted))
        .await
        .expect("the analysis edge is tombstoned");
    let before = store.revision(&ctx).await.expect("the revision reads");

    // `held` departs; its live analysis edge keeps it, and its tombstoned
    // one is removed with nothing else.
    let outcome = ingest_batch(
        store,
        &ctx,
        batch_replacing(
            vec![
                scoped_node("other", "acme/infra"),
                scoped_node("third", "acme/infra"),
            ],
            Vec::new(),
            2,
        ),
    )
    .await
    .expect("the second snapshot lands");
    assert_eq!(
        (
            outcome.counts.scope_removed_nodes,
            outcome.counts.scope_removed_edges
        ),
        (0, 1),
        "the tombstoned edge is the one removal: {:?}",
        outcome.counts
    );
    let after = store.revision(&ctx).await.expect("the revision reads");
    assert!(
        after.revision > before.revision,
        "a removed row moves the revision: {before:?} -> {after:?}"
    );
    assert!(
        store.get_node(&ctx, &"held".to_owned(), 10).await.is_ok(),
        "the live analysis edge keeps its endpoint"
    );
}

/// `only_tombstoned` refuses a live node and leaves it whole, and purges a
/// tombstoned one: the retry-safe form of a purge where a key can be
/// written again (gears-rust #5906).
pub async fn a_purge_of_tombstones_only_refuses_a_live_node(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("reused", "live"), node("reused-peer", "peer")],
            vec![edge("reused", "reused-peer")],
        ),
    )
    .await
    .expect("the batch commits");
    let only = PurgeOptions {
        only_tombstoned: true,
        ..PurgeOptions::default()
    };

    let refused = store.purge_node(&ctx, "reused".to_owned(), only).await;
    assert!(
        matches!(refused, Err(GraphStoreError::Conflict { .. })),
        "a live node is not purged under only_tombstoned: {refused:?}"
    );
    let kept = store
        .get_node(&ctx, &"reused".to_owned(), 10)
        .await
        .expect("the live node stays");
    assert_eq!(kept.adjacency.len(), 1, "and keeps its edge");

    store
        .soft_delete(&ctx, DeleteRequest::Node("reused".to_owned()))
        .await
        .expect("the node is tombstoned");
    let outcome = store
        .purge_node(&ctx, "reused".to_owned(), only)
        .await
        .expect("a tombstone is purged");
    assert_eq!((outcome.purged_nodes, outcome.purged_edges), (1, 1));

    // The key is free again; a new node under it is refused, not erased, by
    // a late retry of the same purge.
    ingest_batch(store, &ctx, batch(vec![node("reused", "new")], Vec::new()))
        .await
        .expect("the key is written again");
    let retried = store.purge_node(&ctx, "reused".to_owned(), only).await;
    assert!(
        matches!(retried, Err(GraphStoreError::Conflict { .. })),
        "a retry meets the new node and leaves it: {retried:?}"
    );
    assert!(store.get_node(&ctx, &"reused".to_owned(), 10).await.is_ok());
}

/// `expected_created_at` binds a purge to one node: the node created at that
/// instant is purged, and a later node under the same key -- live, or
/// soft-deleted as in the retry a review described -- is refused and left
/// whole (gears-rust #5906).
pub async fn a_purge_bound_to_a_creation_instant_leaves_a_later_node_alone(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(store, &ctx, batch(vec![node("bound", "first")], Vec::new()))
        .await
        .expect("the first node commits");
    let first = store
        .get_node(&ctx, &"bound".to_owned(), 10)
        .await
        .expect("the first node reads")
        .envelope
        .created_at;
    let bound = PurgeOptions {
        expected_created_at: Some(first),
        ..PurgeOptions::default()
    };
    let outcome = store
        .purge_node(&ctx, "bound".to_owned(), bound)
        .await
        .expect("the named node is purged");
    assert_eq!(outcome.purged_nodes, 1);

    // Another writer takes the freed key, and the retry arrives late.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    ingest_batch(
        store,
        &ctx,
        batch(vec![node("bound", "second")], Vec::new()),
    )
    .await
    .expect("the key is written again");
    let live = store.purge_node(&ctx, "bound".to_owned(), bound).await;
    assert!(
        matches!(live, Err(GraphStoreError::Conflict { .. })),
        "a later live node is refused: {live:?}"
    );
    store
        .soft_delete(&ctx, DeleteRequest::Node("bound".to_owned()))
        .await
        .expect("the later node is tombstoned");
    let tombstoned = store
        .purge_node(
            &ctx,
            "bound".to_owned(),
            PurgeOptions {
                only_tombstoned: true,
                ..bound
            },
        )
        .await;
    assert!(
        matches!(tombstoned, Err(GraphStoreError::Conflict { .. })),
        "a later tombstone is refused too: {tombstoned:?}"
    );
    let outcome = store
        .purge_node(&ctx, "bound".to_owned(), PurgeOptions::default())
        .await
        .expect("an unbound purge still takes it");
    assert_eq!(
        outcome.purged_nodes, 1,
        "the later node was there all along"
    );
}

// ---------------------------------------------------------------------------
// Edge listing
// ---------------------------------------------------------------------------

/// Every page of one listing, followed to its end.
async fn every_page(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    mut query: graph_storage_sdk::plugin_api::NodeEdgesQuery,
) -> Vec<Vec<graph_storage_sdk::models::EdgeView>> {
    let mut pages = Vec::new();
    loop {
        let page = store
            .list_node_edges(ctx, &query)
            .await
            .expect("the listing answers");
        pages.push(page.items);
        match page.next_after {
            Some(after) => query.after = Some(after),
            None => return pages,
        }
        assert!(pages.len() < 20, "the listing ends");
    }
}

fn listing(
    node_key: &str,
    direction: Direction,
    limit: u32,
) -> graph_storage_sdk::plugin_api::NodeEdgesQuery {
    graph_storage_sdk::plugin_api::NodeEdgesQuery {
        node_key: node_key.to_owned(),
        direction,
        edge_types: None,
        discriminators: Vec::new(),
        after: None,
        limit,
    }
}

fn far_ends(pages: &[Vec<graph_storage_sdk::models::EdgeView>], hub: &str) -> Vec<String> {
    let mut ends: Vec<String> = pages
        .iter()
        .flatten()
        .map(|edge| {
            if edge.src == hub {
                edge.dst.clone()
            } else {
                edge.src.clone()
            }
        })
        .collect();
    ends.sort();
    ends
}

/// A hub's edges, a page at a time: every incident edge exactly once across
/// the pages, in the direction asked, narrowed by type and discriminator, each
/// with its payload and envelope; a tombstoned neighbour's edge is gone.
pub async fn a_hubs_edges_are_listed_a_page_at_a_time(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_hub(store, &ctx).await;
    hub_pages_hold_every_edge_once(store, &ctx, tenant).await;
    hub_filters_narrow_the_listing(store, &ctx).await;

    assert!(
        matches!(
            store
                .list_node_edges(&ctx, &listing("nobody", Direction::Either, 3))
                .await,
            Err(GraphStoreError::NotFound)
        ),
        "an unknown node is not found, not an empty listing"
    );

    store
        .soft_delete(&ctx, DeleteRequest::Node("out-1".to_owned()))
        .await
        .expect("a neighbour is tombstoned");
    let after_delete = every_page(store, &ctx, listing("hub", Direction::Either, 100)).await;
    assert_eq!(
        far_ends(&after_delete, "hub"),
        vec!["hub", "in-0", "out-0", "out-2", "out-3", "out-4", "typed-0"],
        "the tombstoned neighbour's edge is no longer listed"
    );
}

async fn seed_hub(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    let mut types = ontology_batch();
    types.push(TypeRegistration {
        type_id: OWNED_ONLY.to_owned(),
        schema: serde_json::json!({
            "$id": format!("gts://{OWNED_ONLY}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~" }
            ]
        }),
    });
    store
        .register_types(ctx, types)
        .await
        .expect("the ontology registers");

    // Five outgoing links, two discriminators between them, each with a
    // payload naming it; one incoming link; one outgoing edge of a second
    // type, and a self-loop. Eight incident edges in all.
    let mut nodes = vec![node("hub", "hub")];
    let mut edges = Vec::new();
    for i in 0..5 {
        let far = format!("out-{i}");
        nodes.push(node(&far, &far));
        edges.push(EdgeSpec {
            discriminator: Some(format!("d{}", i % 2)),
            payload: Some(serde_json::json!({ "i": i })),
            ..edge("hub", &far)
        });
    }
    nodes.push(node("in-0", "in-0"));
    edges.push(edge("in-0", "hub"));
    nodes.push(node("typed-0", "typed-0"));
    edges.push(EdgeSpec {
        type_id: OWNED_ONLY.to_owned(),
        ..edge("hub", "typed-0")
    });
    // A self-loop is incident on both sides and listed once.
    edges.push(EdgeSpec {
        discriminator: Some("self".to_owned()),
        ..edge("hub", "hub")
    });
    ingest_batch(store, ctx, batch(nodes, edges))
        .await
        .expect("the hub commits");
}

async fn hub_pages_hold_every_edge_once(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    tenant: Uuid,
) {
    let pages = every_page(store, ctx, listing("hub", Direction::Either, 3)).await;
    assert_eq!(
        pages.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![3, 3, 2],
        "eight edges, three a page"
    );
    assert_eq!(
        far_ends(&pages, "hub"),
        vec![
            "hub", "in-0", "out-0", "out-1", "out-2", "out-3", "out-4", "typed-0"
        ],
        "every incident edge exactly once, the self-loop too"
    );
    for edge in pages.iter().flatten() {
        if let Some(i) = edge.dst.strip_prefix("out-") {
            let i: i64 = i.parse().expect("an index");
            assert_eq!(
                edge.payload,
                Some(serde_json::json!({ "i": i })),
                "{} carries its own payload",
                edge.edge_key
            );
            assert_eq!(edge.discriminator, Some(format!("d{}", i % 2)));
        }
        assert_eq!(edge.envelope.tenant_id, tenant, "{}", edge.edge_key);
        assert_eq!(edge.envelope.key, edge.edge_key);
    }

    let exact = every_page(store, ctx, listing("hub", Direction::Either, 8)).await;
    assert_eq!(
        exact.len(),
        1,
        "a page that holds the rest ends the listing"
    );

    let outgoing = every_page(store, ctx, listing("hub", Direction::Outgoing, 100)).await;
    assert_eq!(far_ends(&outgoing, "hub").len(), 7, "{outgoing:?}");
    let incoming = every_page(store, ctx, listing("hub", Direction::Incoming, 100)).await;
    assert_eq!(far_ends(&incoming, "hub"), vec!["hub", "in-0"]);
}

async fn hub_filters_narrow_the_listing(store: &dyn GraphStoreV1, ctx: &StoreCtx<'_>) {
    let by_type = every_page(
        store,
        ctx,
        graph_storage_sdk::plugin_api::NodeEdgesQuery {
            edge_types: Some(graph_storage_sdk::models::TypeIdSet(
                std::collections::BTreeSet::from([OWNED_ONLY.to_owned()]),
            )),
            ..listing("hub", Direction::Either, 100)
        },
    )
    .await;
    assert_eq!(far_ends(&by_type, "hub"), vec!["typed-0"]);

    let discriminated = every_page(
        store,
        ctx,
        graph_storage_sdk::plugin_api::NodeEdgesQuery {
            discriminators: vec!["d1".to_owned()],
            ..listing("hub", Direction::Either, 100)
        },
    )
    .await;
    assert_eq!(
        far_ends(&discriminated, "hub"),
        vec!["out-1", "out-3"],
        "an edge without a discriminator never matches a non-empty list"
    );
}

/// The payloads a traversal adds to its edges: the live edges named, and
/// nothing for a key that is unknown or tombstoned.
pub async fn edge_payloads_are_read_for_live_edges_only(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let weighted = |src: &str, dst: &str, weight: i64| EdgeSpec {
        payload: Some(serde_json::json!({ "weight": weight })),
        ..edge(src, dst)
    };
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("p-a", "a"), node("p-b", "b"), node("p-c", "c")],
            vec![weighted("p-a", "p-b", 1), weighted("p-a", "p-c", 2)],
        ),
    )
    .await
    .expect("the batch commits");
    let listed = store
        .list_node_edges(&ctx, &listing("p-a", Direction::Outgoing, 10))
        .await
        .expect("the listing answers")
        .items;
    let key_to = |dst: &str| {
        listed
            .iter()
            .find(|edge| edge.dst == dst)
            .map(|edge| edge.edge_key.clone())
            .expect("the edge is listed")
    };
    let (to_b, to_c) = (key_to("p-b"), key_to("p-c"));

    let found = store
        .edge_payloads(&ctx, &[to_b.clone(), to_c.clone(), "unknown".to_owned()])
        .await
        .expect("the payloads read");
    assert_eq!(
        found,
        BTreeMap::from([
            (to_b.clone(), serde_json::json!({ "weight": 1 })),
            (to_c.clone(), serde_json::json!({ "weight": 2 })),
        ])
    );

    store
        .soft_delete(&ctx, DeleteRequest::Edge(to_c.clone()))
        .await
        .expect("the edge is tombstoned");
    let found = store
        .edge_payloads(&ctx, &[to_b.clone(), to_c])
        .await
        .expect("the payloads read");
    assert_eq!(
        found.keys().collect::<Vec<_>>(),
        vec![&to_b],
        "a tombstoned edge has no payload to return"
    );
}

// ---------------------------------------------------------------------------
// Tenant offboarding
// ---------------------------------------------------------------------------

/// Everything a tenant can leave behind: types, nodes and edges, a
/// tombstone, three idempotency receipts, three replaced scopes and a
/// claimed source namespace. Three of each multi-column key, so a batch of
/// two has to delete several rows by key in one statement.
pub async fn seed_everything(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_reference_ontology(store, &ctx).await;
    let mut keyed = batch(
        vec![node("a", "a"), node("b", "b"), node("c", "c")],
        vec![edge("a", "b"), edge("b", "c")],
    );
    keyed.idempotency_key = Some("offboard-key".to_owned());
    ingest_batch(store, &ctx, keyed)
        .await
        .expect("the graph lands");
    for key in ["k1", "k2"] {
        let mut keyed = batch(vec![node(key, key)], Vec::new());
        keyed.idempotency_key = Some(format!("offboard-{key}"));
        ingest_batch(store, &ctx, keyed)
            .await
            .expect("a keyed batch lands");
    }
    for repository in ["acme/infra", "acme/web", "acme/data"] {
        let mut replacing = batch_replacing(
            vec![scoped_node(&format!("scoped-{repository}"), repository)],
            Vec::new(),
            1,
        );
        if let Some(scope) = replacing.replace_scope.as_mut() {
            repository.clone_into(&mut scope.value);
        }
        ingest_batch(store, &ctx, replacing)
            .await
            .expect("a replaced scope lands");
    }
    ingest_batch(
        store,
        &ctx,
        batch(vec![mirror_node("sys", "42")], Vec::new()),
    )
    .await
    .expect("a namespace is claimed");
    store
        .soft_delete(&ctx, DeleteRequest::Node("c".to_owned()))
        .await
        .expect("a tombstone stays behind");
}

/// The nodes `seed_everything` leaves, tombstone included.
const SEEDED_NODES: [&str; 9] = [
    "a",
    "b",
    "c",
    "k1",
    "k2",
    "scoped-acme/infra",
    "scoped-acme/web",
    "scoped-acme/data",
    "sys:repo:42",
];

/// Fence `tenant` as the gear does: under the tenant's own scope.
pub async fn fence(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
    deletion_generation: Option<i64>,
) -> Result<graph_storage_sdk::models::TenantOffboarding, GraphStoreError> {
    let scope = AccessScope::for_tenant(tenant);
    let generation = deletion_generation.map(|value| {
        graph_storage_sdk::models::DeletionGeneration::new(value).expect("a positive generation")
    });
    store
        .fence_tenant(&ctx(tenant, &scope, None), generation)
        .await
}

/// `tenant`'s offboarding record, read under its own scope.
pub async fn record_of(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) -> Option<graph_storage_sdk::models::TenantOffboarding> {
    let scope = AccessScope::for_tenant(tenant);
    store
        .tenant_offboarding(&ctx(tenant, &scope, None))
        .await
        .expect("the record reads")
}

/// The tenants whose deletion is running.
pub async fn pending_tenants(store: &dyn GraphStoreV1) -> Vec<Uuid> {
    store
        .pending_offboardings()
        .await
        .expect("pending lists")
        .into_iter()
        .map(|record| record.tenant_id)
        .collect()
}

/// Step a fenced tenant's deletion to its end, checking that no step removes
/// more than `batch` rows; answer the record and how many steps it took.
pub async fn offboard_fully(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
    batch: u64,
) -> (graph_storage_sdk::models::TenantOffboarding, usize) {
    let mut before = record_of(store, tenant)
        .await
        .map_or(0, |record| record.removed.total());
    for steps in 1..=500 {
        let record = store
            .offboard_step(tenant, std::num::NonZeroU64::new(batch).expect("a batch"))
            .await
            .expect("a step runs");
        let total = record.removed.total();
        assert!(
            total - before <= batch,
            "step {steps} removed {} rows, more than a batch of {batch}",
            total - before
        );
        before = total;
        if record.is_complete() {
            return (record, steps);
        }
    }
    panic!("the deletion never finished");
}

/// Read at the store, below the gear's fence: nothing of `tenant` is left to
/// find.
async fn assert_nothing_left(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let gone = ctx(tenant, &scope, None);
    for key in SEEDED_NODES {
        assert!(
            matches!(
                store.get_node(&gone, &key.to_owned(), 10).await,
                Err(GraphStoreError::NotFound)
            ),
            "`{key}` is gone"
        );
    }
    let types = store
        .list_types(&gone, graph_storage_sdk::models::TypeQuery::default())
        .await
        .expect("types list");
    assert!(types.items.is_empty(), "no type is left: {:?}", types.items);
    assert!(
        store
            .list_source_namespaces(&gone)
            .await
            .expect("namespaces list")
            .is_empty()
    );
}

/// `other` still has every row, and its revision, as before.
async fn assert_untouched(
    store: &dyn GraphStoreV1,
    other: Uuid,
    before: graph_storage_sdk::models::GraphRevision,
) {
    let other_scope = AccessScope::for_tenant(other);
    let other_ctx = ctx(other, &other_scope, None);
    for key in SEEDED_NODES.into_iter().filter(|key| *key != "c") {
        store
            .get_node(&other_ctx, &key.to_owned(), 10)
            .await
            .unwrap_or_else(|error| panic!("the other tenant's `{key}` stays: {error}"));
    }
    assert_eq!(
        store.revision(&other_ctx).await.expect("revision reads"),
        before
    );
    assert_eq!(
        store
            .list_source_namespaces(&other_ctx)
            .await
            .expect("namespaces list")
            .len(),
        1
    );
}

/// Offboarding removes every row the tenant has -- tombstones, receipts,
/// scopes, namespaces and types included -- in steps of at most a batch,
/// counts each row once, and leaves another tenant exactly as it was.
pub async fn offboarding_removes_every_row_of_the_tenant_and_no_other(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let other = Uuid::now_v7();
    seed_everything(store, tenant).await;
    seed_everything(store, other).await;
    let other_scope = AccessScope::for_tenant(other);
    let other_ctx = ctx(other, &other_scope, None);
    let other_before = store.revision(&other_ctx).await.expect("revision reads");

    fence(store, tenant, Some(3)).await.expect("the fence");
    assert_eq!(pending_tenants(store).await, vec![tenant]);
    let (record, steps) = offboard_fully(store, tenant, 2).await;
    let removed = record.removed;
    assert_eq!(removed.edges, 2, "{removed:?}");
    assert_eq!(removed.nodes, 9, "the tombstone too: {removed:?}");
    assert_eq!(removed.scopes, 3, "{removed:?}");
    assert_eq!(removed.receipts, 3, "{removed:?}");
    assert_eq!(removed.namespaces, 1, "{removed:?}");
    assert!(removed.types > 0 && removed.meta > 0, "{removed:?}");
    assert!(
        steps >= 9,
        "nine nodes and three scopes and receipts take several batches of two: {steps}"
    );
    assert_eq!(
        record
            .deletion_generation
            .map(graph_storage_sdk::models::DeletionGeneration::get),
        Some(3)
    );
    assert!(
        pending_tenants(store).await.is_empty(),
        "a finished deletion is not pending"
    );

    assert_nothing_left(store, tenant).await;
    assert_untouched(store, other, other_before).await;
}

/// A fenced tenant takes no write of any kind, and the record stays after
/// the deletion, so a write after it finished is refused too.
pub async fn a_fenced_tenant_takes_no_write(store: &dyn GraphStoreV1, tenant: Uuid) {
    seed_everything(store, tenant).await;
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    fence(store, tenant, None).await.expect("the fence");

    let refused = |result: Result<(), GraphStoreError>, what: &str| match result {
        Err(GraphStoreError::TenantFenced { tenant: fenced }) => {
            assert_eq!(fenced, tenant, "{what}");
        }
        other => panic!("{what} must be refused as fenced: {other:?}"),
    };
    refused(
        ingest_batch(store, &ctx, batch(vec![node("late", "late")], Vec::new()))
            .await
            .map(drop),
        "an ingest",
    );
    refused(
        store
            .soft_delete(&ctx, DeleteRequest::Node("a".to_owned()))
            .await
            .map(drop),
        "a delete",
    );
    refused(
        store
            .register_types(&ctx, vec![requirement_v1()])
            .await
            .map(drop),
        "a type registration",
    );
    refused(
        store
            .transfer_source_namespace(&ctx, "sys", &producer_b().principal())
            .await
            .map(drop),
        "a namespace transfer",
    );
    refused(
        store
            .purge_node(&ctx, "a".to_owned(), PurgeOptions::default())
            .await
            .map(drop),
        "a purge",
    );

    offboard_fully(store, tenant, 100).await;
    refused(
        ingest_batch(store, &ctx, batch(vec![node("after", "after")], Vec::new()))
            .await
            .map(drop),
        "an ingest after the deletion finished",
    );
    assert!(
        matches!(
            store.get_node(&ctx, &"after".to_owned(), 10).await,
            Err(GraphStoreError::NotFound)
        ),
        "nothing recreated the tenant"
    );
}

/// A tenant never fenced has no record and no step, and the nil tenant,
/// which holds the deployment's own rows, cannot be fenced.
async fn a_tenant_never_fenced_has_no_record_and_the_nil_tenant_none_at_all(
    store: &dyn GraphStoreV1,
) {
    let never = Uuid::now_v7();
    assert_eq!(record_of(store, never).await, None);
    assert!(matches!(
        store
            .offboard_step(never, std::num::NonZeroU64::new(10).expect("a batch"))
            .await,
        Err(GraphStoreError::NotFound)
    ));
    assert!(
        fence(store, Uuid::nil(), None).await.is_err(),
        "the nil tenant cannot be offboarded"
    );
}

/// A failure noted on the record is there for a caller and the worker.
async fn a_noted_failure_is_on_the_record(store: &dyn GraphStoreV1, tenant: Uuid) {
    store
        .record_offboarding_failure(
            tenant,
            &GraphStoreError::Unavailable {
                reason: "down".to_owned(),
            },
        )
        .await
        .expect("a failure is noted");
    let noted = record_of(store, tenant).await.expect("the record");
    assert_eq!(noted.failures, 1);
    assert_eq!(
        noted
            .last_failure
            .as_ref()
            .map(|failure| failure.class.as_str()),
        Some("unavailable")
    );
    let pending = store.pending_offboardings().await.expect("pending lists");
    assert_eq!(pending[0].failures, 1, "the worker sees the failure");
}

/// Fencing twice keeps the first record; a step after the end answers the
/// record unchanged; a tenant never fenced has no record and no step; the
/// nil tenant, which holds the deployment's own rows, is refused; and a
/// noted failure is on the record until a step runs again.
pub async fn offboarding_is_idempotent_and_only_for_a_fenced_tenant(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    a_tenant_never_fenced_has_no_record_and_the_nil_tenant_none_at_all(store).await;

    let first = fence(store, tenant, Some(3)).await.expect("the fence");
    let again = fence(store, tenant, Some(9)).await.expect("a second fence");
    assert_eq!(again, first, "the first fence's record stands");
    assert_eq!(record_of(store, tenant).await, Some(first));

    a_noted_failure_is_on_the_record(store, tenant).await;

    let (done, _) = offboard_fully(store, tenant, 100).await;
    assert_eq!(done.failures, 0, "a step that ran clears the streak");
    assert_eq!(done.last_failure, None);
    assert_eq!(
        store
            .offboard_step(tenant, std::num::NonZeroU64::new(100).expect("a batch"))
            .await
            .expect("a step after the end"),
        done,
        "a finished deletion answers its record unchanged"
    );
    assert_eq!(
        fence(store, tenant, None)
            .await
            .expect("a fence after the end"),
        done
    );
}

/// The read path's listings: a deletion under way is listed under a scope
/// that reaches it and under no other, and every fence is listed for the
/// gear's in-memory set, finished or not. A store that declares offboarding
/// and leaves either out would serve a tenant under deletion.
pub async fn the_fenced_tenants_are_listed_for_the_read_path(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    use toolkit_security::{ScopeConstraint, ScopeFilter, ScopeValue, pep_properties};

    let other = Uuid::now_v7();
    seed_everything(store, tenant).await;
    fence(store, tenant, None).await.expect("the fence");
    let both = AccessScope::from_constraints(vec![ScopeConstraint::new(vec![ScopeFilter::r#in(
        pep_properties::OWNER_TENANT_ID,
        vec![ScopeValue::Uuid(other), ScopeValue::Uuid(tenant)],
    )])]);
    let other_only = AccessScope::for_tenant(other);

    let reached = store
        .fenced_tenants(&ctx(other, &both, None))
        .await
        .expect("the listing reads");
    assert_eq!(
        reached,
        [tenant],
        "a scope that reaches the tenant lists it"
    );
    let not_reached = store
        .fenced_tenants(&ctx(other, &other_only, None))
        .await
        .expect("the listing reads");
    assert!(
        not_reached.is_empty(),
        "a scope that does not reach it lists nothing"
    );
    // The scope the gear asks with when it cannot narrow a read in memory
    // at all: one without constraints reaches every tenant.
    let reached = store
        .fenced_tenants(&ctx(other, &AccessScope::allow_all(), None))
        .await
        .expect("the listing reads");
    assert!(reached.contains(&tenant), "{reached:?}");
    let every = store
        .all_fenced_tenant_ids()
        .await
        .expect("the fences read");
    assert!(
        every.contains(&tenant) && !every.contains(&other),
        "{every:?}"
    );

    offboard_fully(store, tenant, 100).await;
    let running = store
        .fenced_tenants(&ctx(other, &both, None))
        .await
        .expect("the listing reads");
    assert!(
        running.is_empty(),
        "a finished deletion is no longer under way"
    );
    assert!(
        store
            .all_fenced_tenant_ids()
            .await
            .expect("the fences read")
            .contains(&tenant),
        "the fence stays: no write may recreate the tenant"
    );
}

/// `phantom_types` picks the phantom family out of the names it is given and
/// says nothing about a type the tenant does not hold.
pub async fn phantom_types_are_told_from_the_rest(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let phantom = graph_storage_sdk::gts::PHANTOM_NODE_TYPE.to_owned();
    let asked = [OWNED.to_owned(), phantom.clone(), "unregistered".to_owned()];
    assert_eq!(
        store.phantom_types(&ctx, &asked).await.expect("answers"),
        std::collections::BTreeSet::from([phantom])
    );
    assert!(
        store
            .phantom_types(&ctx, &[])
            .await
            .expect("answers")
            .is_empty()
    );
}

fn among(keys: &[&str], limit: u32) -> graph_storage_sdk::plugin_api::EdgesAmongQuery {
    graph_storage_sdk::plugin_api::EdgesAmongQuery {
        node_keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        edge_types: None,
        discriminators: Vec::new(),
        after: None,
        limit,
    }
}

/// The edges among a set of nodes are the live ones with both ends live and
/// named: an edge that leaves the set, a tombstoned edge and an edge of a
/// tombstoned node are not among them; the filters and the position narrow
/// what is left.
pub async fn the_edges_among_a_set_have_both_ends_in_it(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    let named = |src: &str, dst: &str, discriminator: &str| EdgeSpec {
        discriminator: Some(discriminator.to_owned()),
        ..edge(src, dst)
    };
    ingest_batch(
        store,
        &ctx,
        batch(
            ["m-a", "m-b", "m-c", "m-out", "m-gone"]
                .into_iter()
                .map(|key| node(key, key))
                .collect(),
            vec![
                named("m-a", "m-b", "first"),
                named("m-b", "m-c", "second"),
                named("m-c", "m-a", "removed"),
                edge("m-a", "m-out"),
                edge("m-out", "m-b"),
                edge("m-a", "m-gone"),
            ],
        ),
    )
    .await
    .expect("the batch commits");
    let set = ["m-a", "m-b", "m-c", "m-gone", "m-unknown"];
    let before = store
        .list_edges_among(&ctx, &among(&set, 10))
        .await
        .expect("the edges are listed");
    assert_eq!(before.items.len(), 4, "{:?}", before.items);
    let removed = before
        .items
        .iter()
        .find(|(_, edge)| edge.discriminator.as_deref() == Some("removed"))
        .map(|(_, edge)| edge.edge_key.clone())
        .expect("the edge is listed while live");
    for request in [
        DeleteRequest::Edge(removed),
        DeleteRequest::Node("m-gone".to_owned()),
    ] {
        store
            .soft_delete(&ctx, request)
            .await
            .expect("the element is tombstoned");
    }

    let ends = |page: &graph_storage_sdk::plugin_api::EdgesAmongPage| -> Vec<(String, String)> {
        page.items
            .iter()
            .map(|(_, edge)| (edge.src.clone(), edge.dst.clone()))
            .collect()
    };
    let ab = ("m-a".to_owned(), "m-b".to_owned());
    let bc = ("m-b".to_owned(), "m-c".to_owned());
    let all = store
        .list_edges_among(&ctx, &among(&set, 10))
        .await
        .expect("the edges are listed");
    let mut listed = ends(&all);
    listed.sort();
    assert_eq!(listed, [ab.clone(), bc]);
    assert!(!all.more);
    assert!(all.items.iter().all(|(_, edge)| edge.edge_type_id == LINK));

    let first = store
        .list_edges_among(&ctx, &among(&set, 1))
        .await
        .expect("the first page answers");
    assert_eq!(first.items, all.items[..1], "in storage order");
    assert!(first.more, "a second edge is left");
    let rest = store
        .list_edges_among(
            &ctx,
            &graph_storage_sdk::plugin_api::EdgesAmongQuery {
                after: Some(first.items[0].0),
                ..among(&set, 1)
            },
        )
        .await
        .expect("the second page answers");
    assert_eq!(rest.items, all.items[1..]);
    assert!(!rest.more);

    let first_only = store
        .list_edges_among(
            &ctx,
            &graph_storage_sdk::plugin_api::EdgesAmongQuery {
                discriminators: vec!["first".to_owned()],
                ..among(&set, 10)
            },
        )
        .await
        .expect("answers");
    assert_eq!(ends(&first_only), [ab]);
    edges_among_are_narrowed_by_type_and_scope(store, &ctx, &set, &all.items).await;
}

/// The part of the case above about types and tenants: `all` is what `set`
/// lists unfiltered, every edge a `LINK`.
async fn edges_among_are_narrowed_by_type_and_scope(
    store: &dyn GraphStoreV1,
    ctx: &StoreCtx<'_>,
    set: &[&str],
    all: &[(i64, graph_storage_sdk::models::EdgeRef)],
) {
    let of_types = |types: &[&str]| graph_storage_sdk::plugin_api::EdgesAmongQuery {
        edge_types: Some(graph_storage_sdk::models::TypeIdSet(
            types.iter().map(|t| (*t).to_owned()).collect(),
        )),
        ..among(set, 10)
    };
    let linked = store
        .list_edges_among(ctx, &of_types(&[LINK]))
        .await
        .expect("answers");
    assert_eq!(linked.items, all, "the filter keeps the names it read");
    for other in [of_types(&[ANALYSIS]), of_types(&[]), among(&[], 10)] {
        assert!(
            store
                .list_edges_among(ctx, &other)
                .await
                .expect("answers")
                .items
                .is_empty(),
            "{other:?}"
        );
    }

    // Another tenant's caller sees none of it.
    let stranger = Uuid::now_v7();
    let elsewhere = AccessScope::for_tenant(stranger);
    assert!(
        store
            .list_edges_among(&self::ctx(stranger, &elsewhere, None), &among(set, 10))
            .await
            .expect("answers")
            .items
            .is_empty()
    );
}

/// `node_refs` names the live nodes it is asked about, by key and type.
pub async fn node_refs_name_the_live_nodes(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store,
        &ctx,
        batch(
            vec![node("ref-a", "a"), node("ref-gone", "gone")],
            Vec::new(),
        ),
    )
    .await
    .expect("the batch commits");
    let ids: Vec<i64> = store
        .resolve_node_ids(&ctx, &["ref-a".to_owned(), "ref-gone".to_owned()])
        .await
        .expect("the keys resolve")
        .into_iter()
        .map(|(_, id)| id)
        .chain(std::iter::once(i64::MAX))
        .collect();
    store
        .soft_delete(&ctx, DeleteRequest::Node("ref-gone".to_owned()))
        .await
        .expect("the node is tombstoned");
    assert_eq!(
        store.node_refs(&ctx, &ids).await.expect("answers"),
        [graph_storage_sdk::plugin_api::NodeRef {
            node_key: "ref-a".to_owned(),
            type_id: OWNED.to_owned(),
        }]
    );
}

/// `$select` without the payload leaves it out of the rows, and changes
/// neither which rows are listed nor their order -- also when the order is a
/// payload path's.
pub async fn a_listing_returns_the_payload_only_when_selected(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_tickets(store, &ctx).await;
    let by_score = [("payload/score", toolkit_odata::SortDir::Desc)];
    for (types, filter, order) in [
        (&[][..], "", &[][..]),
        (&[INDEXED][..], "payload/severity eq 'high'", &by_score[..]),
    ] {
        let listed = |select: Option<&[&str]>| {
            let mut request = projection(types, filter, order);
            request.query.select =
                select.map(|fields| fields.iter().map(|f| (*f).to_owned()).collect());
            store.project_table(&ctx, request)
        };
        let whole = listed(None).await.expect("the listing answers");
        assert!(whole.items.iter().all(|row| row.payload.is_some()));
        for named in [&["node_key", "Payload"][..], &["payload.score"][..]] {
            let page = listed(Some(named)).await.expect("the listing answers");
            assert_eq!(page.items, whole.items, "{named:?} selects the payload");
        }
        let narrow = listed(Some(&["node_key", "type_id"]))
            .await
            .expect("the listing answers");
        assert_eq!(keys(&narrow), keys(&whole));
        assert!(narrow.items.iter().all(|row| row.payload.is_none()));
        assert_eq!(
            narrow.items.iter().map(|r| &r.type_id).collect::<Vec<_>>(),
            whole.items.iter().map(|r| &r.type_id).collect::<Vec<_>>()
        );
    }
}

/// The cursor of a listing ordered by the payload is built from it, so pages
/// of one that does not return it continue the same order. The fake answers a
/// projection in one page, so only the real store runs this.
#[allow(dead_code)]
pub async fn a_listing_without_payloads_pages_by_one(store: &dyn GraphStoreV1, tenant: Uuid) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    seed_tickets(store, &ctx).await;
    let by_score = [("payload/score", toolkit_odata::SortDir::Desc)];
    let mut request = projection(&[INDEXED], "", &by_score);
    let whole = store
        .project_table(&ctx, request.clone())
        .await
        .expect("the listing answers");
    request.query.select = Some(vec!["node_key".to_owned()]);
    request.query.limit = Some(1);
    let mut paged = Vec::new();
    loop {
        let page = store
            .project_table(&ctx, request.clone())
            .await
            .expect("the page answers");
        assert!(page.items.iter().all(|row| row.payload.is_none()));
        paged.extend(keys(&page));
        assert!(paged.len() <= 5, "the pages repeat: {paged:?}");
        let Some(cursor) = page.page_info.next_cursor else {
            break;
        };
        request.query.cursor =
            Some(toolkit_odata::CursorV1::decode(&cursor).expect("the cursor decodes"));
        request.query.order = toolkit_odata::ODataOrderBy::empty();
    }
    assert_eq!(paged, keys(&whole));
}

/// A scope's value is compared with its JSON type, so a flag such as
/// `_deleted: true` is a scope of its own; numbers compare by value.
pub async fn a_scope_purge_compares_its_value_with_its_type(
    store: &dyn GraphStoreV1,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let ctx = ctx(tenant, &scope, None);
    store
        .register_types(&ctx, ontology_batch())
        .await
        .expect("ontology registers");
    let marked = |key: &str, mark: serde_json::Value| NodeSpec {
        payload: Some(serde_json::json!({ "mark": mark })),
        ..node(key, key)
    };
    let nodes = vec![
        marked("flag", true.into()),
        marked("flag-text", "true".into()),
        marked("number", 7.into()),
        marked("number-decimal", serde_json::json!(7.0)),
        marked("number-text", "7".into()),
    ];
    ingest_batch(store, &ctx, batch(nodes, Vec::new()))
        .await
        .expect("the batch commits");

    for (value, members) in [(serde_json::json!(true), 1), (serde_json::json!(7), 2)] {
        let outcome = store
            .purge_scope_batch(&ctx, "mark", &value, 10)
            .await
            .expect("the purge runs");
        assert_eq!(outcome.purged_nodes, members, "{value}");
    }
    for (key, stays) in [
        ("flag", false),
        ("flag-text", true),
        ("number", false),
        ("number-decimal", false),
        ("number-text", true),
    ] {
        let found = store.get_node(&ctx, &key.to_owned(), 1).await;
        assert_eq!(found.is_ok(), stays, "{key}");
    }
}

/// One of two concurrent writers of an edge holds the version, whether they
/// claim a new edge or change a stored one. The loser is told so.
pub async fn two_edge_writers_with_one_expected_version_do_not_both_win(
    store: std::sync::Arc<dyn GraphStoreV1>,
    tenant: Uuid,
) {
    let scope = AccessScope::for_tenant(tenant);
    let reader = ctx(tenant, &scope, None);
    store
        .register_types(&reader, ontology_batch())
        .await
        .expect("the ontology registers");
    ingest_batch(
        store.as_ref(),
        &reader,
        batch(vec![node("race-a", "a"), node("race-b", "b")], Vec::new()),
    )
    .await
    .expect("the endpoints commit");

    for round in 0..16 {
        for expected in [0, 1] {
            let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let writer = |note: &'static str| {
                let store = std::sync::Arc::clone(&store);
                let gate = std::sync::Arc::clone(&gate);
                tokio::spawn(async move {
                    let scope = AccessScope::for_tenant(tenant);
                    let ctx = ctx(tenant, &scope, None);
                    let spec = EdgeSpec {
                        discriminator: Some(format!("round-{round}")),
                        // Differs from what is stored: an unchanged edge keeps
                        // its version, and both writers would be right.
                        payload: Some(serde_json::json!({ "note": format!("{note}-{expected}") })),
                        expected_version: Some(expected),
                        ..edge("race-a", "race-b")
                    };
                    gate.wait().await;
                    ingest_batch(store.as_ref(), &ctx, batch(Vec::new(), vec![spec])).await
                })
            };
            // Both spawned before either is awaited, as in the node's race.
            let (left, right) = (writer("left"), writer("right"));
            let left = left.await.expect("the task does not panic");
            let right = right.await.expect("the task does not panic");
            match (&left, &right) {
                (Ok(_), Err(loser)) | (Err(loser), Ok(_)) => assert!(
                    matches!(loser, GraphStoreError::VersionMismatch { .. }),
                    "round {round}, version {expected}: {loser:?}"
                ),
                both => panic!("round {round}, version {expected}: one wins, got {both:?}"),
            }
        }
    }
}
