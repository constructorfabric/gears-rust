#![allow(clippy::expect_used, clippy::unwrap_used)]

//! The domain service, end to end over the in-memory store.
//!
//! The conformance suite calls `GraphStoreV1` directly, which is the point of
//! it: the store contract must hold whoever calls it. But everything between
//! the API edge and that trait -- authorization, admission bounds, ontology
//! resolution, the embedding coordinator's wiring, error mapping -- was
//! reached by no test at all, and it is the layer a REST request actually
//! goes through.

/// The suite's fixtures, reused here: the same ontology and the same node
/// and edge helpers, so a service case and a store case describe the same
/// graph. Only part of it is used from this binary, hence the allowance.
#[allow(dead_code)]
mod conformance;
mod support;

use std::sync::Arc;

use graph_storage::config::GraphStorageConfig;
use graph_storage::domain::error::DomainError;
use graph_storage::infra::fake_store::FakeGraphStore;
use graph_storage_sdk::models::{
    DeleteEdgeOptions, NeighborhoodRequest, NodeEdgesRequest, NodeSpec, OnExisting, PurgeOptions,
    SearchMode, SearchRequest, TraverseRequest, TruncationReason, TypeQuery,
    TypeRegistrationOptions,
};
use support::Harness;

// ---------------------------------------------------------------------------
// Ontology
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_ontology_registers_and_reads_back_through_the_service() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let registered = harness
        .services
        .register_types(&ctx, conformance::ontology_batch())
        .await
        .expect("the ontology registers");
    assert!(
        registered.len() >= 2,
        "every submitted type is reported: {}",
        registered.len()
    );

    let record = harness
        .services
        .get_type(&ctx, &conformance::OWNED.to_owned())
        .await
        .expect("the producer type reads back");
    assert_eq!(record.type_id, conformance::OWNED);
    assert_eq!(
        record.effective_traits.family.as_deref(),
        Some("owned"),
        "traits are merged down the chain, not read off the leaf"
    );

    let page = harness
        .services
        .list_types(&ctx, TypeQuery::default())
        .await
        .expect("types list");
    assert!(
        page.items
            .iter()
            .any(|item| item.type_id == conformance::OWNED),
        "the list carries what was registered"
    );
}

#[tokio::test]
async fn a_schema_outside_its_declared_chain_is_refused_by_the_service() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let orphan = graph_storage_sdk::models::TypeRegistration {
        type_id: "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.orphan.v1~"
            .to_owned(),
        schema: serde_json::json!({
            "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.orphan.v1~",
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [{ "$ref": "gts://gts.nobody.registered.this.v1~" }]
        }),
    };
    let error = harness
        .services
        .register_types(&ctx, vec![orphan])
        .await
        .expect_err("a schema that cannot compile is refused at registration");
    let rendered = error.to_string();
    assert!(
        matches!(
            error,
            DomainError::Validation { .. } | DomainError::InvalidArgument { .. }
        ),
        "expected a validation failure, got {rendered}"
    );
}

// ---------------------------------------------------------------------------
// Ingest, and the bounds in front of it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_ingest_goes_through_authorization_admission_and_the_coordinator() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let outcome = harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("a", "first"),
                    conformance::node("b", "second"),
                ],
                vec![conformance::edge("a", "b")],
            ),
        )
        .await
        .expect("the batch commits");
    assert_eq!(outcome.counts.nodes_inserted, 2);
    assert_eq!(outcome.counts.edges_inserted, 1);
    assert!(outcome.revision.revision > 0, "the revision advanced");

    let view = harness
        .services
        .get_node(&ctx, &"a".to_owned(), None)
        .await
        .expect("the node reads back");
    assert!(
        view.has_embedding,
        "the service ran the batch through the embedding coordinator, not around it"
    );
}

#[tokio::test]
async fn a_batch_over_the_node_bound_is_refused_before_any_validation() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let too_many = (0..=harness.services.config().ingest_max_nodes)
        .map(|i| conformance::node(&format!("n{i}"), "x"))
        .collect();

    let error = harness
        .services
        .ingest(&ctx, conformance::batch(too_many, Vec::new()))
        .await
        .expect_err("the bound is enforced");
    match error {
        DomainError::LimitExceeded { what } => assert!(
            what.contains("ingest_max_nodes"),
            "the refusal names the bound it enforced: {what}"
        ),
        other => panic!("expected a limit refusal, got {other}"),
    }
}

#[tokio::test]
async fn an_unregistered_type_fails_the_item_not_the_request() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let mut node = conformance::node("unknown-type", "x");
    node.type_id =
        "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.nope.v1~".to_owned();
    let error = harness
        .services
        .ingest(&ctx, conformance::batch(vec![node], Vec::new()))
        .await
        .expect_err("an unregistered type is refused");
    match error {
        DomainError::Validation { items } => {
            assert_eq!(items.len(), 1, "one item, one error: {items:?}");
        }
        other => panic!("expected per-item validation errors, got {other}"),
    }
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_read_path_answers_through_the_service() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("read-a", "findable alpha"),
                    conformance::node("read-b", "findable beta"),
                ],
                vec![conformance::edge("read-a", "read-b")],
            ),
        )
        .await
        .expect("the batch commits");

    // Node read, with the adjacency the edge created.
    let node = harness
        .services
        .get_node(&ctx, &"read-a".to_owned(), Some(5))
        .await
        .expect("the node reads");
    assert_eq!(node.adjacency.len(), 1);

    // Edge read, addressed by the key the node read handed out.
    let edge = harness
        .services
        .get_edge(&ctx, &node.adjacency[0].edge_key)
        .await
        .expect("the edge reads");
    assert_eq!((edge.src.as_str(), edge.dst.as_str()), ("read-a", "read-b"));

    // Projection.
    let page = harness
        .services
        .project_nodes(&ctx, &[], toolkit_odata::ODataQuery::default())
        .await
        .expect("the projection answers");
    assert_eq!(page.items.len(), 2, "both rows: {:?}", page.items);

    // Search.
    let hits = harness
        .services
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Lexical,
                query: Some("findable".to_owned()),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
        )
        .await
        .expect("search answers");
    assert_eq!(hits.hits.len(), 2, "both documents rank: {:?}", hits.hits);

    // Revision.
    let revision = harness
        .services
        .revision(&ctx)
        .await
        .expect("revision reads");
    assert!(revision.revision > 0);
}

#[tokio::test]
async fn a_read_bound_is_refused_rather_than_clamped() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let over = harness.services.config().node_read_max_adjacency + 1;
    let error = harness
        .services
        .get_node(&ctx, &"anything".to_owned(), Some(over))
        .await
        .expect_err("an adjacency limit above the ceiling is refused");
    assert!(
        matches!(error, DomainError::LimitExceeded { .. }),
        "expected a limit refusal, got {error}"
    );

    // A search mode that needs text and was given none is an inconsistent
    // combination (`LIMIT_COMBINATION`), not a breached bound: the two carry
    // different canonical reasons, and a client matches on the reason.
    let error = harness
        .services
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Hybrid,
                query: None,
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
        )
        .await
        .expect_err("a search without text is refused");
    assert!(
        matches!(error, DomainError::LimitCombination { .. }),
        "expected a limit-combination refusal, got {error}"
    );
}

// ---------------------------------------------------------------------------
// Traversal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_traversal_walks_hops_and_a_neighborhood_answers_from_a_root() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("hop-a", "a"),
                    conformance::node("hop-b", "b"),
                    conformance::node("hop-c", "c"),
                ],
                vec![
                    conformance::edge("hop-a", "hop-b"),
                    conformance::edge("hop-b", "hop-c"),
                ],
            ),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["hop-a".to_owned()],
                depth: 2,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");
    let mut keys: Vec<String> = walked.nodes.iter().map(|n| n.node_key.clone()).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["hop-a".to_owned(), "hop-b".to_owned(), "hop-c".to_owned()],
        "two hops reach the whole chain"
    );
    assert_eq!(
        walked.seeds,
        vec!["hop-a".to_owned()],
        "the answer says which seeds it actually started from"
    );

    // A seed the caller cannot see is absent from the echo, exactly as it is
    // absent from every other read: the walk answers about the seeds that
    // survived authorization, and says which those were.
    let partly = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec![
                    "hop-a".to_owned(),
                    "hop-a".to_owned(),
                    "never-existed".to_owned(),
                ],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");
    assert_eq!(
        partly.seeds,
        vec!["hop-a".to_owned()],
        "duplicates collapse and an unknown seed is absent, not an error"
    );

    let around = harness
        .services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: "hop-b".to_owned(),
                depth: 1,
                node_budget: Some(10),
                include_phantoms: false,
                direction: None,
                include_edge_payload: false,
            },
        )
        .await
        .expect("the neighborhood answers");
    assert_eq!(
        around.nodes.len(),
        3,
        "one hop around the middle reaches both sides: {:?}",
        around.nodes.iter().map(|n| &n.node_key).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_traversal_outside_its_bounds_is_refused() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let over_depth = harness.services.config().traversal_max_depth + 1;
    for (request, what) in [
        (
            TraverseRequest {
                seeds: Vec::new(),
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: None,
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
            "a traversal with no seed",
        ),
        (
            TraverseRequest {
                seeds: vec!["x".to_owned()],
                depth: over_depth,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: None,
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
            "a depth above the ceiling",
        ),
    ] {
        assert!(
            harness.services.traverse(&ctx, request).await.is_err(),
            "{what} must be refused"
        );
    }
}

// ---------------------------------------------------------------------------
// Deletes, operations, and the denying PDP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_delete_tombstones_the_node_and_its_edge_together() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("del-a", "a"),
                    conformance::node("del-b", "b"),
                ],
                vec![conformance::edge("del-a", "del-b")],
            ),
        )
        .await
        .expect("the batch commits");

    let outcome = harness
        .services
        .delete_node(&ctx, &"del-a".to_owned())
        .await
        .expect("the delete succeeds");
    assert_eq!(outcome.tombstoned_nodes, 1);
    assert_eq!(
        outcome.tombstoned_edges, 1,
        "an incident edge follows the node in the same transaction"
    );
    assert!(
        harness
            .services
            .get_node(&ctx, &"del-a".to_owned(), None)
            .await
            .is_err(),
        "a tombstoned node is absent from the read"
    );
}

#[tokio::test]
async fn readiness_answers_without_a_caller() {
    let harness = Harness::allowed();
    let readiness = harness.services.readiness().await;
    assert!(
        !readiness.components.is_empty(),
        "readiness names its components"
    );
}

/// An embedding-space mismatch is reported on its own row and leaves the gear
/// ready.
///
/// The Readiness Matrix, the PRD and ADR-0004 all say so, and the review asked
/// whether readiness reports it at all; nothing held either half. Both halves
/// matter: a row that stayed healthy would hide vector search being refused,
/// and an aggregate that went unready would take lexical search, ingest,
/// traversal and reads out over a capability they do not depend on.
#[tokio::test]
async fn an_embedding_space_mismatch_is_unhealthy_and_leaves_the_gear_ready() {
    use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
    use graph_storage_sdk::models::{EMBEDDING_SPACE, ReadinessState};

    let blocked = EmbeddingCoordinator::new(conformance::provider(), SpaceState::Blocked, 8 * 1024);
    let harness = Harness::with_coordinator(Arc::new(support::AllowInOwnTenant), blocked);
    let readiness = harness.services.readiness().await;

    let space = readiness
        .components
        .iter()
        .find(|row| row.component == EMBEDDING_SPACE)
        .expect("the embedding space has a row");
    assert_eq!(space.state, ReadinessState::Unhealthy, "{space:?}");
    assert!(
        space
            .blocked
            .as_deref()
            .is_some_and(|what| what.contains("EMBEDDING_SPACE_MISMATCH")),
        "the row names what it refuses: {space:?}"
    );
    assert!(
        readiness.ready,
        "a space mismatch blocks vector search, not the gear: {readiness:?}"
    );

    // The same service with an active space reports the row healthy -- the
    // difference is the space and nothing else.
    let healthy = Harness::allowed().services.readiness().await;
    let row = healthy
        .components
        .iter()
        .find(|row| row.component == EMBEDDING_SPACE)
        .expect("the embedding space has a row");
    assert_eq!(row.state, ReadinessState::Healthy, "{row:?}");
}

/// The readiness route answers anyone who can reach it, so a row says what is
/// wrong in fixed words and leaves what the dependency said to the log. A
/// provider's error names its endpoint; the row must not repeat it.
#[tokio::test]
async fn a_readiness_row_does_not_repeat_what_a_failing_dependency_said() {
    use async_trait::async_trait;
    use graph_storage::domain::embedding::{EmbeddingCoordinator, SpaceState};
    use graph_storage::infra::embedding::fake::FakeEmbeddingProvider;
    use graph_storage_sdk::models::{EMBEDDING_PROVIDER, EmbeddingSpaceId, ReadinessState};
    use graph_storage_sdk::plugin_api::{
        EmbedRequest, EmbedResponse, EmbeddingProviderError, EmbeddingProviderV1,
    };

    const INTERNAL: &str = "https://embeddings.internal.example:8443/v1/embeddings";

    /// The fake, except that its health check fails the way a remote one
    /// does: naming where it was calling.
    struct Unreachable(FakeEmbeddingProvider);

    #[async_trait]
    impl EmbeddingProviderV1 for Unreachable {
        fn embedding_space(&self) -> &EmbeddingSpaceId {
            self.0.embedding_space()
        }
        fn dimension(&self) -> u32 {
            self.0.dimension()
        }
        async fn embed(&self, req: EmbedRequest) -> Result<EmbedResponse, EmbeddingProviderError> {
            self.0.embed(req).await
        }
        async fn health(&self) -> Result<(), EmbeddingProviderError> {
            Err(EmbeddingProviderError::Unavailable {
                reason: format!("{INTERNAL}: connection refused"),
            })
        }
    }

    let provider = Arc::new(Unreachable(FakeEmbeddingProvider::new(
        conformance::DIMENSION,
    )));
    let coordinator = EmbeddingCoordinator::new(
        provider,
        SpaceState::Active {
            epoch: conformance::EPOCH,
        },
        8 * 1024,
    );
    let harness = Harness::with_coordinator(Arc::new(support::AllowInOwnTenant), coordinator);
    let readiness = harness.services.readiness().await;

    let row = readiness
        .components
        .iter()
        .find(|row| row.component == EMBEDDING_PROVIDER)
        .expect("the provider has a row");
    assert_eq!(row.state, ReadinessState::Degraded, "{row:?}");
    let said = format!("{readiness:?}");
    assert!(
        !said.contains("embeddings.internal.example") && !said.contains("connection refused"),
        "readiness repeats what the provider said: {row:?}"
    );
}

/// Asking what a type change costs needs read; making the change still needs
/// administration.
///
/// That split is why the preview is an operation of its own rather than a
/// flag on registration (DESIGN § "Asking what an edit costs is its own
/// operation"): a producer team learns whether a change would be admitted
/// before it asks an ontology administrator to make it. The preview here
/// re-validates stored rows, as it does by default, so it reads data as well
/// as schemas -- and still needs nothing beyond read.
#[tokio::test]
async fn a_type_preview_needs_read_and_the_change_it_previews_still_needs_admin() {
    use graph_storage::infra::fake_store::FakeGraphStore;

    let store = Arc::new(FakeGraphStore::new());
    let administrator = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig::default(),
    );
    let admin_ctx = administrator.ctx();
    administrator.seed_ontology(&admin_ctx).await;

    let mut producer = Harness::configured_over(
        store,
        Arc::new(support::ReadOnly),
        GraphStorageConfig::default(),
    );
    producer.tenant = administrator.tenant;
    let producer_ctx = producer.ctx();
    let candidate = conformance::ontology_batch();

    let verdicts = producer
        .services
        .type_compatibility(&producer_ctx, candidate.clone(), true, Vec::new())
        .await
        .expect("a preview is a read, and read is what this caller holds");
    assert!(!verdicts.is_empty(), "the preview answers for each type");

    let refused = producer
        .services
        .register_types(&producer_ctx, candidate)
        .await
        .expect_err("making the change is still administration");
    assert_eq!(
        refused,
        DomainError::AccessDenied,
        "the refusal is a permission refusal, got {refused}"
    );
}

#[tokio::test]
async fn the_namespace_surface_lists_and_transfers() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    assert!(
        harness
            .services
            .list_source_namespaces(&ctx)
            .await
            .expect("the list answers")
            .is_empty(),
        "nothing is claimed before anything is written"
    );

    // Assigning a namespace nobody has written under yet is a claim made on
    // someone's behalf -- the same administrative act, recorded the same way,
    // which is what lets an operator reserve a namespace before its producer
    // first runs.
    let assigned = harness
        .services
        .transfer_source_namespace(&ctx, "unclaimed", "mirror-gear")
        .await
        .expect("an unclaimed namespace can be pre-assigned");
    assert_eq!(assigned.owner_principal, "mirror-gear");
    assert_eq!(assigned.previous_owner, None, "there was no previous owner");
    assert!(
        assigned.transferred_by.is_some(),
        "the administrative act records who performed it"
    );

    let moved = harness
        .services
        .transfer_source_namespace(&ctx, "unclaimed", "other-gear")
        .await
        .expect("and then handed on");
    assert_eq!(moved.previous_owner.as_deref(), Some("mirror-gear"));

    let listed = harness
        .services
        .list_source_namespaces(&ctx)
        .await
        .expect("the list answers");
    assert_eq!(listed.len(), 1, "the boundary is visible: {listed:?}");
    assert_eq!(listed[0].owner_principal, "other-gear");

    // A principal is compared to the writer's exactly, and a writer's never
    // carries surrounding whitespace or a control character. Accepting one
    // would report a successful transfer and leave the namespace writable by
    // nobody, so it is refused -- and the owner on record is untouched.
    for stranded in ["other-gear ", " other-gear", "other-gear\n"] {
        let error = harness
            .services
            .transfer_source_namespace(&ctx, "unclaimed", stranded)
            .await
            .expect_err("a principal no writer could equal is not a transfer");
        assert!(
            matches!(error, DomainError::InvalidQuery { .. }),
            "{stranded:?} must be refused as invalid, got {error:?}"
        );
    }

    let after = harness
        .services
        .list_source_namespaces(&ctx)
        .await
        .expect("the list answers");
    assert_eq!(
        after[0].owner_principal, "other-gear",
        "a refused transfer leaves the owner where it was"
    );
}

#[tokio::test]
async fn an_unauthorized_transfer_answers_the_same_whatever_it_was_given() {
    // The shape checks on this method used to run before `authorize`, so a
    // caller with no ADMIN could tell a malformed namespace (`400
    // invalid_argument`) from a well-formed one (`404` via the denial) and
    // read the format rule out of the difference. Authorization decides
    // first now, and the answer no longer varies with an input this caller was
    // never entitled to submit.
    let harness = Harness::denied();
    let ctx = harness.ctx();

    let mut refusals = Vec::new();
    for (namespace, principal) in [
        ("github", "mirror-gear"),     // both well-formed
        ("git\nhub", "mirror-gear"),   // a namespace the shape check rejects
        ("  github  ", "mirror-gear"), // and another
        ("github", "mirror-gear "),    // a principal the shape check rejects
    ] {
        let refused = harness
            .services
            .transfer_source_namespace(&ctx, namespace, principal)
            .await
            .expect_err("a denied caller never transfers anything");
        refusals.push(std::mem::discriminant(&refused));
    }

    assert!(
        refusals.windows(2).all(|pair| pair[0] == pair[1]),
        "every refusal must be the same variant, whatever the input looked like"
    );
}

#[tokio::test]
async fn a_denying_pdp_stops_every_surface_before_the_store() {
    let harness = Harness::denied();
    let ctx = harness.ctx();

    let refusals = [
        harness
            .services
            .register_types(&ctx, conformance::ontology_batch())
            .await
            .err(),
        harness
            .services
            .ingest(&ctx, conformance::batch(Vec::new(), Vec::new()))
            .await
            .err(),
        harness
            .services
            .get_node(&ctx, &"x".to_owned(), None)
            .await
            .err(),
        harness.services.get_edge(&ctx, &"x".to_owned()).await.err(),
        harness
            .services
            .project_nodes(&ctx, &[], toolkit_odata::ODataQuery::default())
            .await
            .err(),
        harness.services.revision(&ctx).await.err(),
        harness
            .services
            .delete_node(&ctx, &"x".to_owned())
            .await
            .err(),
    ];
    for refusal in refusals {
        assert!(
            matches!(refusal, Some(DomainError::AccessDenied)),
            "a denied caller must be refused by the PEP, got {refusal:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The in-process client
// ---------------------------------------------------------------------------

/// The `ClientHub` client is the other entrance to the same building.
///
/// DESIGN says the in-process path is subject to the same admission and the
/// same authorization as REST because it goes through the same services --
/// a claim worth an assertion, since the cheap way to write a local client
/// is to reach past them.
#[tokio::test]
async fn the_local_client_answers_like_the_service_and_is_bounded_like_it() {
    use graph_storage::domain::local_client::GraphStorageLocalClient;
    use graph_storage_sdk::GraphStorageClientV1;

    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let client = GraphStorageLocalClient::new(std::sync::Arc::clone(&harness.services));

    client
        .register_types(&ctx, conformance::ontology_batch())
        .await
        .expect("the ontology registers in-process");
    let outcome = client
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("local-a", "findable one"),
                    conformance::node("local-b", "findable two"),
                ],
                vec![conformance::edge("local-a", "local-b")],
            ),
        )
        .await
        .expect("the batch commits in-process");
    assert_eq!(outcome.counts.nodes_inserted, 2);

    let node = client
        .get_node(&ctx, &"local-a".to_owned(), None)
        .await
        .expect("the node reads");
    assert_eq!(node.adjacency.len(), 1);
    let edge_key = node.adjacency[0].edge_key.clone();

    assert_eq!(
        client
            .get_type(&ctx, &conformance::OWNED.to_owned())
            .await
            .expect("the type reads")
            .type_id,
        conformance::OWNED
    );
    assert!(
        !client
            .list_types(&ctx, TypeQuery::default())
            .await
            .expect("types list")
            .items
            .is_empty()
    );
    assert_eq!(
        client
            .project_nodes(&ctx, &[], toolkit_odata::ODataQuery::default())
            .await
            .expect("the projection answers")
            .items
            .len(),
        2
    );
    assert_eq!(
        client
            .search(
                &ctx,
                SearchRequest {
                    mode: SearchMode::Lexical,
                    query: Some("findable".to_owned()),
                    arm_limit: 10,
                    limit: 10,
                    type_patterns: Vec::new(),
                },
            )
            .await
            .expect("search answers")
            .hits
            .len(),
        2
    );
    assert_eq!(
        client
            .traverse(
                &ctx,
                TraverseRequest {
                    seeds: vec!["local-a".to_owned()],
                    depth: 1,
                    edge_type_patterns: Vec::new(),
                    node_type_patterns: Vec::new(),
                    max_nodes: Some(10),
                    direction: None,
                    edge_discriminators: Vec::new(),
                    include_edge_payload: false,
                },
            )
            .await
            .expect("the traversal answers")
            .nodes
            .len(),
        2
    );
    assert!(
        !client
            .neighborhood(
                &ctx,
                NeighborhoodRequest {
                    root: "local-a".to_owned(),
                    depth: 1,
                    node_budget: Some(10),
                    include_phantoms: false,
                    direction: None,
                    include_edge_payload: false,
                },
            )
            .await
            .expect("the neighborhood answers")
            .nodes
            .is_empty()
    );
    assert!(
        client
            .revision(&ctx)
            .await
            .expect("revision reads")
            .revision
            > 0,
        "the in-process path reports the same revision surface"
    );

    // The same bound, refused the same way -- and rendered as a canonical
    // error, because that is what an in-process caller receives.
    let over = harness.services.config().node_read_max_adjacency + 1;
    let refused = client
        .get_node(&ctx, &"local-a".to_owned(), Some(over))
        .await
        .expect_err("the in-process path is bounded too");
    assert_eq!(
        refused.status_code(),
        400,
        "the same refusal, rendered through the same mapping: {refused:?}"
    );

    let deleted = client
        .delete_edge(&ctx, &edge_key)
        .await
        .expect("the edge is deleted in-process");
    assert_eq!(deleted.tombstoned_edges, 1);
    assert_eq!(
        client
            .delete_node(&ctx, &"local-a".to_owned())
            .await
            .expect("the node is deleted in-process")
            .tombstoned_nodes,
        1
    );
}

/// No new work starts once the deadline is gone.
///
/// Every request opens with an absolute budget and, until now, only the
/// embedding and type-evolution loops ever looked at it. A traversal whose
/// ten seconds elapsed on its first hop went on issuing the rest; a
/// producer-sized ingest went on issuing tens of thousands of statements
/// inside one transaction, holding one connection from a pool the whole
/// tenant shares. The client had stopped waiting either way.
///
/// A zero budget is the deadline already gone, which is the state every
/// expired request passes through -- and the only one a test can be in
/// deterministically, since waiting for a real ten seconds to elapse is a
/// test that measures the machine.
#[tokio::test]
async fn no_new_work_starts_after_the_budget_is_spent() {
    let expired = GraphStorageConfig {
        deadline_interactive_secs: 0,
        ..GraphStorageConfig::default()
    };
    // The bound is one second, so the config has to be built past its own
    // validation -- which is the point: this state is not configurable, it is
    // what every request becomes on its way out.
    assert!(
        expired.validate().is_err(),
        "a zero deadline is not a configuration anyone can set"
    );

    // A PDP that counts, so the claim in this test's name is one the test can
    // fail on. Asserting the returned variant alone cannot: a deadline check
    // moved below `authorize` still answers `Deadline`, and the round trip it
    // wasted would be invisible.
    let pdp = Arc::new(support::CountingPdp::default());
    let harness = Harness::configured(
        Arc::clone(&pdp) as Arc<dyn authz_resolver_sdk::api::AuthZResolverApi>,
        expired,
    );
    let ctx = harness.ctx();

    // No fixture, and that is the assertion: the refusal happens before the
    // policy call and therefore before anything looks at data, so a read of a
    // key that was never written answers `deadline_exceeded` rather than
    // `not_found`. Seeding would not be possible under this config anyway --
    // a registration is an operation too, and it is refused for the same
    // reason.
    let refused = harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![conformance::node("late-a", "a")], Vec::new()),
        )
        .await
        .expect_err("an ingest does not start under a spent budget");
    assert_eq!(
        refused,
        DomainError::Deadline,
        "expected a deadline refusal, got {refused}"
    );

    let refused = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["late-a".to_owned()],
                depth: 2,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect_err("a compound read does not start under a spent budget");
    assert_eq!(
        refused,
        DomainError::Deadline,
        "expected a deadline refusal, got {refused}"
    );

    let search = harness.services.search(
        &ctx,
        SearchRequest {
            mode: SearchMode::Lexical,
            query: Some("anything".to_owned()),
            arm_limit: 10,
            limit: 10,
            type_patterns: Vec::new(),
        },
    );
    let reads: Vec<(&str, DomainError)> = vec![
        (
            "get_node",
            harness
                .services
                .get_node(&ctx, &"late-a".to_owned(), Some(10))
                .await
                .expect_err("get_node does not start"),
        ),
        ("search", search.await.expect_err("search does not start")),
        (
            "list_types",
            harness
                .services
                .list_types(&ctx, TypeQuery::default())
                .await
                .expect_err("the catalogue does not start"),
        ),
        (
            "project_nodes",
            harness
                .services
                .project_nodes(&ctx, &[], toolkit_odata::ODataQuery::default())
                .await
                .expect_err("the projection does not start"),
        ),
        (
            "revision",
            harness
                .services
                .revision(&ctx)
                .await
                .expect_err("the revision read does not start"),
        ),
        (
            "neighborhood",
            harness
                .services
                .neighborhood(
                    &ctx,
                    NeighborhoodRequest {
                        root: "late-a".to_owned(),
                        depth: 1,
                        node_budget: Some(10),
                        include_phantoms: false,
                        direction: None,
                        include_edge_payload: false,
                    },
                )
                .await
                .expect_err("the neighborhood does not start"),
        ),
    ];
    for (what, error) in reads {
        assert_eq!(
            error,
            DomainError::Deadline,
            "{what} must refuse a spent deadline, got {error}"
        );
    }

    // The claim this case is named for. Every call above returned `Deadline`,
    // which it would have done just as well with the check below the policy
    // call -- so the variant is not the assertion. This is: the PDP was never
    // asked, because no work starts once the budget is spent.
    assert_eq!(
        pdp.calls(),
        0,
        "the policy decision point must not be reached by a request that is already over \
         its deadline"
    );
}

/// Keeps what the service hands its metrics port.
#[derive(Default)]
struct Recorder(
    std::sync::Mutex<Vec<graph_storage::domain::metrics::Observation>>,
    std::sync::Mutex<Vec<(graph_storage::domain::metrics::Element, u64)>>,
);

impl graph_storage::domain::metrics::GraphMetrics for Recorder {
    fn record(&self, observation: &graph_storage::domain::metrics::Observation) {
        self.0.lock().expect("not poisoned").push(*observation);
    }

    fn payload(&self, element: graph_storage::domain::metrics::Element, bytes: u64) {
        self.1.lock().expect("not poisoned").push((element, bytes));
    }
}

/// An operation its caller stopped waiting for is recorded, once, as
/// abandoned -- and one that answered is not recorded a second time.
///
/// The policy never answers, so the operation is certainly in flight when its
/// future is dropped, as the router drops a handler past the gateway timeout.
#[tokio::test]
async fn an_operation_its_caller_dropped_is_observed_as_abandoned() {
    use graph_storage::domain::metrics::{GraphMetrics, Operation, Outcome};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::NeverAnswers),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        harness.services.revision(&ctx),
    )
    .await;
    assert!(waited.is_err(), "the policy never answers");

    let seen = recorder.0.lock().expect("not poisoned").clone();
    assert_eq!(seen.len(), 1, "recorded once: {seen:?}");
    assert_eq!(
        (seen[0].operation, seen[0].outcome),
        (Operation::Revision, Outcome::Abandoned)
    );
    // Well under the timeout, whose clock starts before the operation's.
    assert!(seen[0].elapsed >= std::time::Duration::from_millis(10));
}

/// A panic drops the operation's future as well, and is not mistaken for a
/// caller that left.
#[tokio::test]
async fn an_operation_that_panicked_is_observed_as_panicked() {
    use graph_storage::domain::metrics::{GraphMetrics, Operation, Outcome};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::Panics),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    let services = Arc::clone(&harness.services);
    tokio::spawn(async move { services.revision(&ctx).await })
        .await
        .expect_err("the policy panics");

    let seen = recorder.0.lock().expect("not poisoned").clone();
    assert_eq!(seen.len(), 1, "recorded once: {seen:?}");
    assert_eq!(
        (seen[0].operation, seen[0].outcome),
        (Operation::Revision, Outcome::Panicked)
    );
}

/// An accepted batch records each payload's size under its element, and an
/// element without a payload records none.
#[tokio::test]
async fn an_accepted_batchs_payload_sizes_are_observed_by_element() {
    use graph_storage::domain::metrics::{Element, GraphMetrics};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::AllowInOwnTenant),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let node = conformance::summarized("sized", "sized", "twelve bytes");
    let mut edge = conformance::edge("sized", "bare");
    edge.payload = Some(serde_json::json!({}));
    let size =
        |payload: &serde_json::Value| serde_json::to_vec(payload).expect("serializes").len() as u64;
    let expected = vec![
        (Element::Node, size(node.payload.as_ref().expect("given"))),
        (Element::Edge, 2),
    ];

    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![node, conformance::node("bare", "bare")], vec![edge]),
        )
        .await
        .expect("the batch commits");

    assert_eq!(*recorder.1.lock().expect("not poisoned"), expected);
}

/// The size of a payload is recorded before the ceiling is applied, so the
/// one past `payload_max_bytes` can be read off the histogram.
#[tokio::test]
async fn a_refused_payloads_size_is_observed() {
    use graph_storage::domain::metrics::{Element, GraphMetrics, Operation, Outcome};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::AllowInOwnTenant),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    let ceiling = GraphStorageConfig::default().payload_max_bytes as usize;
    let mut node = conformance::node("wide", "wide");
    let payload = serde_json::json!({ "text": "x".repeat(ceiling) });
    let bytes = serde_json::to_vec(&payload).expect("serializes").len() as u64;
    node.payload = Some(payload);

    harness
        .services
        .ingest(&ctx, conformance::batch(vec![node], Vec::new()))
        .await
        .expect_err("past payload_max_bytes is refused");

    assert_eq!(
        *recorder.1.lock().expect("not poisoned"),
        vec![(Element::Node, bytes)]
    );
    let seen = recorder.0.lock().expect("not poisoned").clone();
    assert_eq!(
        (seen[0].operation, seen[0].outcome),
        (Operation::Ingest, Outcome::LimitExceeded)
    );
}

/// What one observation says, without how long it took.
type Observed = (
    graph_storage::domain::metrics::Operation,
    graph_storage::domain::metrics::Outcome,
    Option<u64>,
    Option<graph_storage::domain::metrics::Cut>,
);

/// An operation that answered whole.
fn ok(operation: graph_storage::domain::metrics::Operation, items: Option<u64>) -> Observed {
    let outcome = graph_storage::domain::metrics::Outcome::Ok;
    (operation, outcome, items, None)
}

impl Recorder {
    /// The one observation the last call made, taken out.
    fn take_one(&self, what: &str) -> Observed {
        let seen = std::mem::take(&mut *self.0.lock().expect("not poisoned"));
        assert_eq!(seen.len(), 1, "{what} is recorded once: {seen:?}");
        let one = seen[0];
        (one.operation, one.outcome, one.items, one.cut)
    }
}

/// Every operation on the catalogue is observed once, under its own name,
/// with its outcome and its items.
#[tokio::test]
async fn each_catalogue_operation_is_observed_with_its_outcome_and_items() {
    use graph_storage::domain::metrics::{GraphMetrics, Operation};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::AllowInOwnTenant),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    let services = &harness.services;
    let last = |what: &str| recorder.take_one(what);

    let types = conformance::ontology_batch();
    let submitted = Some(types.len() as u64);
    services
        .type_compatibility(&ctx, types.clone(), false, Vec::new())
        .await
        .expect("the preview answers");
    assert_eq!(
        last("a dry run"),
        ok(Operation::TypeCompatibility, submitted)
    );
    services
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers");
    assert_eq!(
        last("a registration"),
        ok(Operation::RegisterTypes, submitted)
    );
    services
        .get_type(&ctx, &conformance::OWNED.to_owned())
        .await
        .expect("the type reads back");
    assert_eq!(last("get_type"), ok(Operation::GetType, None));
    let page = services
        .list_types(&ctx, TypeQuery::default())
        .await
        .expect("the catalogue answers");
    assert_eq!(
        last("list_types"),
        ok(Operation::ListTypes, Some(page.items.len() as u64))
    );
    services
        .transfer_source_namespace(&ctx, "scm", "producer")
        .await
        .expect("the namespace is assigned");
    assert_eq!(
        last("a transfer"),
        ok(Operation::TransferSourceNamespace, None)
    );
    services
        .list_source_namespaces(&ctx)
        .await
        .expect("the owners are listed");
    assert_eq!(
        last("the owners"),
        ok(Operation::ListSourceNamespaces, Some(1))
    );
}

/// Every operation on the graph is observed once, under its own name, with
/// its outcome, its items and its cut.
#[tokio::test]
async fn each_graph_operation_is_observed_with_its_outcome_items_and_cut() {
    use graph_storage::domain::metrics::{Cut, GraphMetrics, Operation, Outcome};
    use toolkit_odata::ODataQuery;

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::AllowInOwnTenant),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    let services = &harness.services;
    let last = |what: &str| recorder.take_one(what);
    harness.seed_ontology(&ctx).await;
    assert_eq!(last("the seeding").0, Operation::RegisterTypes);

    let mut nodes = vec![conformance::node("hub", "hub")];
    let mut edges = Vec::new();
    for index in 0..3 {
        let leaf = format!("leaf-{index}");
        edges.push(conformance::edge("hub", &leaf));
        nodes.push(conformance::node(&leaf, &leaf));
    }
    services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the batch commits");
    assert_eq!(last("an ingest"), ok(Operation::Ingest, Some(7)));

    services.revision(&ctx).await.expect("the revision reads");
    assert_eq!(last("revision"), ok(Operation::Revision, None));

    let hub = "hub".to_owned();
    services
        .get_node(&ctx, &"nobody".to_owned(), None)
        .await
        .expect_err("an absent key is not found");
    assert_eq!(
        last("a miss"),
        (Operation::GetNode, Outcome::NotFound, None, None)
    );
    let whole = services
        .get_node(&ctx, &hub, None)
        .await
        .expect("the hub reads");
    assert_eq!(last("a read"), ok(Operation::GetNode, Some(3)));
    services
        .get_node(&ctx, &hub, Some(2))
        .await
        .expect("the hub reads");
    assert_eq!(
        last("a cut adjacency"),
        (
            Operation::GetNode,
            Outcome::Ok,
            Some(2),
            Some(Cut::Adjacency)
        )
    );
    services
        .get_nodes(&ctx, &[hub.clone(), "nobody".to_owned()])
        .await
        .expect("the batch reads");
    assert_eq!(last("a batch read"), ok(Operation::GetNodes, Some(1)));
    let edge_key = whole.adjacency[0].edge_key.clone();
    services
        .get_edge(&ctx, &edge_key)
        .await
        .expect("the edge reads");
    assert_eq!(last("get_edge"), ok(Operation::GetEdge, None));
    services
        .list_node_edges(
            &ctx,
            NodeEdgesRequest {
                node_key: hub.clone(),
                direction: None,
                edge_type_patterns: Vec::new(),
                discriminators: Vec::new(),
                limit: Some(2),
                cursor: None,
            },
        )
        .await
        .expect("the edges are listed");
    assert_eq!(
        last("a page of edges"),
        ok(Operation::ListNodeEdges, Some(2))
    );
    services
        .list_edges_among(
            &ctx,
            graph_storage_sdk::models::EdgesAmongRequest {
                node_keys: vec![hub.clone(), whole.adjacency[0].neighbor_key.clone()],
                ..Default::default()
            },
        )
        .await
        .expect("the edges among two nodes are listed");
    assert_eq!(
        last("the edges among nodes"),
        ok(Operation::ListEdgesAmong, Some(1))
    );

    services
        .project_nodes(&ctx, &[], ODataQuery::default())
        .await
        .expect("the projection answers");
    assert_eq!(last("a projection"), ok(Operation::ProjectNodes, Some(4)));
    services
        .count_nodes(&ctx, &[], ODataQuery::default())
        .await
        .expect("the count answers");
    assert_eq!(last("a count"), ok(Operation::CountNodes, None));
    let found = services
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Lexical,
                query: Some("hub".to_owned()),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
        )
        .await
        .expect("the search answers");
    assert_eq!(found.hits.len(), 1, "only the hub is named so");
    assert_eq!(last("a search"), ok(Operation::Search, Some(1)));

    let walked = services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec![hub.clone()],
                depth: 1,
                max_nodes: Some(2),
                ..TraverseRequest::default()
            },
        )
        .await
        .expect("the walk runs");
    let reason = walked
        .truncated
        .expect("two nodes cannot hold a hub and three leaves");
    assert_eq!(
        last("a walk"),
        (
            Operation::Traverse,
            Outcome::Ok,
            Some(walked.nodes.len() as u64),
            Some(Cut::Traversal(reason))
        )
    );
    let edges = services
        .traverse_edges(
            &ctx,
            TraverseRequest {
                seeds: vec![hub.clone()],
                depth: 1,
                max_nodes: Some(2),
                ..TraverseRequest::default()
            },
        )
        .await
        .expect("the edges-only walk runs");
    assert_eq!(
        last("an edges-only walk"),
        (
            Operation::TraverseEdges,
            Outcome::Ok,
            Some(edges.edges.len() as u64),
            Some(Cut::Traversal(reason))
        )
    );
    services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: hub.clone(),
                depth: 1,
                node_budget: None,
                include_phantoms: true,
                direction: None,
                include_edge_payload: false,
            },
        )
        .await
        .expect("the neighbourhood answers");
    assert_eq!(
        last("a neighbourhood"),
        ok(Operation::Neighborhood, Some(4))
    );

    services
        .delete_edge(&ctx, &edge_key, DeleteEdgeOptions::default())
        .await
        .expect("the edge goes");
    assert_eq!(last("delete_edge"), ok(Operation::DeleteEdge, None));
    services
        .delete_node(&ctx, &hub)
        .await
        .expect("the node goes");
    assert_eq!(last("delete_node"), ok(Operation::DeleteNode, None));
    services
        .purge_node(&ctx, &hub, PurgeOptions::default())
        .await
        .expect("the tombstone goes");
    assert_eq!(last("purge_node"), ok(Operation::PurgeNode, None));
}

/// A refused type does not stop the others, its descendants fail with it,
/// and the refusal has the reason an atomic registration gives.
#[tokio::test]
async fn a_refused_type_does_not_stop_the_others() {
    use graph_storage_sdk::models::{TypeOutcome, TypeRegistration, TypeRegistrationOptions};
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let services = &harness.services;
    let node = |name: &str, body: serde_json::Value| {
        let mut schema = conformance::ontology_batch()
            .into_iter()
            .find(|r| r.type_id == conformance::OWNED)
            .expect("the suite's node type")
            .schema;
        let type_id = conformance::OWNED.replace("~acme.gs._.thing", &format!("~acme.gs._.{name}"));
        schema["$id"] = format!("gts://{type_id}").into();
        schema["description"] = body;
        TypeRegistration { type_id, schema }
    };
    services
        .register_types_with(
            &ctx,
            vec![node("drifted", "before".into())],
            TypeRegistrationOptions::default(),
        )
        .await
        .expect("the type registers");

    let mut broken = node("broken", "x".into());
    broken.schema["type"] = serde_json::json!(7);
    let child_of_broken = {
        let type_id = format!("{}acme.gs._.child.v1~", broken.type_id);
        TypeRegistration {
            schema: serde_json::json!({
                "$id": format!("gts://{type_id}"),
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "allOf": [{ "$ref": format!("gts://{}", broken.type_id) }]
            }),
            type_id,
        }
    };
    let batch = vec![
        node("first", "x".into()),
        node("drifted", "after".into()),
        broken.clone(),
        child_of_broken.clone(),
        node("last", "x".into()),
    ];
    let atomic = services
        .register_types_with(&ctx, batch.clone(), TypeRegistrationOptions::default())
        .await;
    assert!(atomic.is_err(), "the atomic form still fails as one");

    let report = services
        .register_types_each(&ctx, batch, TypeRegistrationOptions::default())
        .await
        .expect("a refusal is an answer");
    let registered: Vec<_> = report
        .registered
        .iter()
        .map(|item| (item.record.type_id.as_str(), item.outcome))
        .collect();
    let (first, last) = (node("first", "x".into()), node("last", "x".into()));
    assert_eq!(
        registered,
        [
            (first.type_id.as_str(), TypeOutcome::Created),
            (last.type_id.as_str(), TypeOutcome::Created)
        ]
    );
    let refused: Vec<_> = report
        .refused
        .iter()
        .map(|refusal| (refusal.type_id.clone(), refusal.reason.as_str()))
        .collect();
    assert_eq!(
        refused,
        [
            (node("drifted", "".into()).type_id, "CAS_CONFLICT"),
            (broken.type_id, "SCHEMA_VIOLATION"),
            (child_of_broken.type_id, "INVALID_ARGUMENT"),
        ]
    );
    services
        .get_type(&ctx, &last.type_id)
        .await
        .expect("a type after the refused ones is registered");
}

/// A tenant's first registration carries the base ontology itself, one type
/// of it changed: each type is reported once, in its own turn.
#[tokio::test]
async fn a_base_type_the_caller_sends_is_reported_once() {
    use graph_storage_sdk::models::{TypeOutcome, TypeRegistrationOptions};
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let mut batch = conformance::ontology_batch();
    batch[1].schema["description"] = "not the gear's own text".into();
    let changed = batch[1].type_id.clone();
    let mut broken = batch[batch.len() - 1].clone();
    broken.type_id = broken.type_id.replace(".link.", ".broken.");
    batch.push(broken.clone());
    let sent: Vec<String> = batch.iter().map(|r| r.type_id.clone()).collect();

    let report = harness
        .services
        .register_types_each(&ctx, batch, TypeRegistrationOptions::default())
        .await
        .expect("a refusal is an answer");
    let refused: Vec<_> = report.refused.iter().map(|r| r.type_id.clone()).collect();
    let registered: Vec<_> = report
        .registered
        .iter()
        .map(|item| item.record.type_id.clone())
        .collect();
    assert_eq!(refused, [changed.clone(), broken.type_id.clone()]);
    let expected: Vec<_> = sent
        .into_iter()
        .filter(|id| *id != changed && *id != broken.type_id)
        .collect();
    assert_eq!(registered, expected);
    let own = report.registered.last().expect("the suite's edge type");
    assert_eq!(own.outcome, TypeOutcome::Created);
}

/// What is wrong with the call is an error, not a refused type.
#[tokio::test]
async fn a_registration_per_type_refuses_a_call_that_is_wrong_as_a_whole() {
    use graph_storage_sdk::models::{MigrationSpec, TypeRegistrationOptions};
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let services = &harness.services;
    let batch = conformance::ontology_batch;
    let mut twice = batch();
    twice.extend(batch());
    let dry = TypeRegistrationOptions {
        dry_run: true,
        ..TypeRegistrationOptions::default()
    };
    let stray = TypeRegistrationOptions {
        migrations: vec![MigrationSpec {
            type_id: "nobody".to_owned(),
            steps: Vec::new(),
        }],
        ..TypeRegistrationOptions::default()
    };
    for (what, batch, options) in [
        ("twice", twice, TypeRegistrationOptions::default()),
        ("dry run", batch(), dry),
        ("stray migration", batch(), stray),
    ] {
        let refused = services.register_types_each(&ctx, batch, options).await;
        assert!(
            matches!(refused, Err(DomainError::InvalidArgument { .. })),
            "{what}: {refused:?}"
        );
    }
    let empty = services
        .register_types_each(&ctx, Vec::new(), TypeRegistrationOptions::default())
        .await
        .expect("an empty batch registers nothing");
    assert_eq!(
        empty,
        graph_storage_sdk::models::TypeRegistrationReport::default()
    );
}

/// A scope purge is one observed operation, however many batches it took.
#[tokio::test]
async fn a_scope_purge_is_observed_once() {
    use graph_storage::domain::metrics::{GraphMetrics, Operation, Outcome};

    let recorder = Arc::new(Recorder::default());
    let harness = Harness::metered(
        Arc::new(support::AllowInOwnTenant),
        Arc::clone(&recorder) as Arc<dyn GraphMetrics>,
    );
    let ctx = harness.ctx();
    harness
        .services
        .purge_scope(
            &ctx,
            graph_storage_sdk::models::PurgeScopeRequest {
                attribute: "project".to_owned(),
                value: "p1".into(),
            },
        )
        .await
        .expect("an empty scope is not an error");
    let seen = recorder.take_one("a scope purge");
    assert_eq!((seen.0, seen.1), (Operation::PurgeScope, Outcome::Ok));
}

/// A write runs under `deadline_write_secs` and a registration under
/// `deadline_admin_secs`, not under the interactive deadline.
///
/// The interactive deadline is spent (zero, past validation, as above), so
/// any call still running under it is refused before it starts: what goes
/// through is exactly what the per-class deadlines govern, and a read on the
/// same service is still refused.
#[tokio::test]
async fn writes_and_registrations_run_under_their_own_deadlines() {
    // A graph to work on, written with every deadline at its default; then one
    // class at a time is given time and every other is given none.
    let store = Arc::new(FakeGraphStore::new());
    let seeded = Harness::over(Arc::clone(&store), Arc::new(support::AllowInOwnTenant));
    seeded.seed_ontology(&seeded.ctx()).await;
    let only = |write: u64, admin: u64| {
        let mut harness = Harness::configured_over(
            Arc::clone(&store),
            Arc::new(support::AllowInOwnTenant),
            GraphStorageConfig {
                deadline_interactive_secs: 0,
                deadline_write_secs: Some(write),
                deadline_admin_secs: Some(admin),
                ..GraphStorageConfig::default()
            },
        );
        harness.tenant = seeded.tenant;
        harness
    };
    let key = "timely".to_owned();
    let one = || conformance::batch(vec![conformance::node("timely", "t")], Vec::new());
    let types = conformance::ontology_batch;

    let writes = only(60, 0);
    let ctx = writes.ctx();
    let services = &writes.services;
    services.ingest(&ctx, one()).await.expect("ingest writes");
    services
        .delete_node(&ctx, &key)
        .await
        .expect("a delete writes");
    services
        .purge_node(&ctx, &key, PurgeOptions::default())
        .await
        .expect("a purge writes");
    for refused in [
        services.get_node(&ctx, &key, None).await.err(),
        services.register_types(&ctx, types()).await.err(),
        services
            .type_compatibility(&ctx, types(), false, Vec::new())
            .await
            .err(),
    ] {
        assert_eq!(refused, Some(DomainError::Deadline));
    }

    let administration = only(0, 60);
    let ctx = administration.ctx();
    let services = &administration.services;
    services
        .register_types(&ctx, types())
        .await
        .expect("a registration administers");
    services
        .type_compatibility(&ctx, types(), false, Vec::new())
        .await
        .expect("and its preview has the same time");
    services
        .transfer_source_namespace(&ctx, "scm", "producer")
        .await
        .expect("a transfer administers");
    for refused in [
        services.ingest(&ctx, one()).await.err(),
        services.delete_node(&ctx, &key).await.err(),
        services
            .purge_node(&ctx, &key, PurgeOptions::default())
            .await
            .err(),
        // Revalidating reads and rewrites the rows, which is a write's work,
        // and so is previewing it.
        services
            .register_types_with(
                &ctx,
                types(),
                TypeRegistrationOptions {
                    on_existing: OnExisting::Update,
                    revalidate: true,
                    ..TypeRegistrationOptions::default()
                },
            )
            .await
            .err(),
        services
            .type_compatibility(&ctx, types(), true, Vec::new())
            .await
            .err(),
    ] {
        assert_eq!(refused, Some(DomainError::Deadline));
    }

    let both = only(60, 60);
    both.services
        .type_compatibility(&both.ctx(), types(), true, Vec::new())
        .await
        .expect("a revalidating preview runs under the two of them, not a read's");
}

/// A batch read answers in the order asked, each key once, and names the
/// keys it did not find.
#[tokio::test]
async fn a_batch_read_keeps_the_order_asked_and_reports_the_missing() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("a", "a"),
                    conformance::node("b", "b"),
                    conformance::node("c", "c"),
                ],
                Vec::new(),
            ),
        )
        .await
        .expect("the batch commits");
    harness
        .services
        .delete_node(&ctx, &"b".to_owned())
        .await
        .expect("b is deleted");

    let keys: Vec<String> = ["c", "nobody", "a", "b", "c"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let batch = harness
        .services
        .get_nodes(&ctx, &keys)
        .await
        .expect("the batch reads");
    let found: Vec<&str> = batch.nodes.iter().map(|n| n.node_key.as_str()).collect();
    assert_eq!(
        found,
        vec!["c", "a"],
        "found, in the order asked, each once"
    );
    assert_eq!(
        batch.missing,
        vec!["nobody".to_owned(), "b".to_owned()],
        "unknown and tombstoned alike, in the order asked"
    );
    assert!(batch.unread.is_empty(), "nothing left unread");
    assert!(
        batch.nodes.iter().all(|n| n.adjacency.is_empty()),
        "adjacency is not read"
    );

    let empty = harness
        .services
        .get_nodes(&ctx, &[])
        .await
        .expect("an empty batch is an empty answer");
    assert_eq!(empty, graph_storage_sdk::models::NodeBatch::default());
}

/// A batch past `node_batch_max` is refused, not cut.
#[tokio::test]
async fn a_batch_past_its_ceiling_is_refused() {
    let small = GraphStorageConfig {
        node_batch_max: 2,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    let keys: Vec<String> = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
    let refused = harness
        .services
        .get_nodes(&ctx, &keys)
        .await
        .expect_err("three keys exceed a ceiling of two");
    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "got {refused}"
    );
}

/// A batch that reaches `response_max_bytes` answers what fits and lists
/// the rest as unread, in order, so the caller can ask again.
#[tokio::test]
async fn a_batch_cut_by_the_response_budget_lists_the_rest_as_unread() {
    let tight = GraphStorageConfig {
        response_max_bytes: 4 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), tight);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let filler = "w".repeat(1_500);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };
    let keys: Vec<String> = (0..5).map(|index| format!("fat-{index}")).collect();
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(keys.iter().map(|key| fat(key)).collect(), Vec::new()),
        )
        .await
        .expect("the batch commits");

    let batch = harness
        .services
        .get_nodes(&ctx, &keys)
        .await
        .expect("the batch reads");
    assert_eq!(batch.nodes.len(), 2, "two nodes of ~1.5 KiB fit in 4 KiB");
    assert_eq!(batch.unread, keys[2..].to_vec(), "the rest, in order");
    assert!(batch.missing.is_empty());
}

/// A scope purge removes the scope's nodes, live and tombstoned, and every
/// edge incident to them, in batches, and leaves every other node.
#[tokio::test]
async fn a_scope_purge_removes_the_scope_and_only_the_scope() {
    let small_batches = GraphStorageConfig {
        offboarding_batch: 2,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small_batches);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let in_project = |key: &str, project: &str| NodeSpec {
        payload: Some(serde_json::json!({ "project": project })),
        ..conformance::node(key, key)
    };
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    in_project("p1-a", "p1"),
                    in_project("p1-b", "p1"),
                    in_project("p1-c", "p1"),
                    in_project("p2-a", "p2"),
                ],
                vec![
                    conformance::edge("p1-a", "p1-b"),
                    conformance::edge("p1-c", "p2-a"),
                ],
            ),
        )
        .await
        .expect("the batch commits");
    harness
        .services
        .delete_node(&ctx, &"p1-c".to_owned())
        .await
        .expect("a tombstoned member is purged too");

    let request = || graph_storage_sdk::models::PurgeScopeRequest {
        attribute: "project".to_owned(),
        value: "p1".into(),
    };
    let outcome = harness
        .services
        .purge_scope(&ctx, request())
        .await
        .expect("the purge runs");
    assert_eq!(outcome.purged_nodes, 3, "three members, in batches of two");
    assert_eq!(outcome.purged_edges, 2, "each edge incident to a member");
    assert!(outcome.complete, "nothing of the scope is left");

    for key in ["p1-a", "p1-b", "p1-c"] {
        let gone = harness
            .services
            .get_node(&ctx, &key.to_owned(), None)
            .await
            .expect_err("a purged node is gone");
        assert_eq!(gone, DomainError::NotFound, "{key}");
    }
    let kept = harness
        .services
        .get_node(&ctx, &"p2-a".to_owned(), Some(10))
        .await
        .expect("a node of another scope stays");
    assert!(
        kept.adjacency.is_empty(),
        "its edge to a member went with it"
    );
    // The key is free again, as after a node purge.
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![in_project("p1-c", "p1")], Vec::new()),
        )
        .await
        .expect("a purged key can be written again");

    let again = harness
        .services
        .purge_scope(&ctx, request())
        .await
        .expect("a repeat runs");
    assert_eq!((again.purged_nodes, again.complete), (1, true));
    let empty = harness
        .services
        .purge_scope(&ctx, request())
        .await
        .expect("an empty scope is not an error");
    assert_eq!(
        (empty.purged_nodes, empty.purged_edges, empty.complete),
        (0, 0, true)
    );
}

/// A scope attribute that is not a plain field name is the caller's mistake.
#[tokio::test]
async fn a_scope_purge_refuses_an_attribute_that_is_not_a_field_name() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let refused = harness
        .services
        .purge_scope(
            &ctx,
            graph_storage_sdk::models::PurgeScopeRequest {
                attribute: "a'; drop".to_owned(),
                value: "x".into(),
            },
        )
        .await
        .expect_err("refused");
    assert!(
        matches!(refused, DomainError::InvalidQuery { .. }),
        "got {refused}"
    );
    for value in [
        serde_json::json!(null),
        serde_json::json!(["p1"]),
        serde_json::json!({"a": 1}),
    ] {
        let refused = harness
            .services
            .purge_scope(
                &ctx,
                graph_storage_sdk::models::PurgeScopeRequest {
                    attribute: "project".to_owned(),
                    value: value.clone(),
                },
            )
            .await
            .expect_err("not a scalar");
        let status = toolkit_canonical_errors::CanonicalError::from(refused).status_code();
        assert_eq!(status, 400, "{value}");
    }
}

/// A store that declares it has no snapshots is taken at its word.
///
/// The declaration existed and the service ignored it: it opened a handle
/// anyway, threaded it through every arm, and stamped the answer with the
/// handle's revision. So `snapshots = false` protected nobody, and the
/// response named a graph state it had never existed at -- which no consumer
/// can detect and every revision-keyed cache would believe.
///
/// The fake honours the obligation, which is exactly why it could not catch
/// this before: its handle worked, so nothing downstream noticed it was being
/// asked for under false pretences. `declining_snapshots` panics if asked.
#[tokio::test]
async fn a_store_without_snapshots_is_not_asked_for_one() {
    let store = Arc::new(FakeGraphStore::declining_snapshots(0));
    let harness = Harness::over(store, Arc::new(support::AllowInOwnTenant));
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![conformance::node("s-a", "a"), conformance::node("s-b", "b")],
                vec![conformance::edge("s-a", "s-b")],
            ),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["s-a".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers without a snapshot");

    assert_eq!(walked.nodes.len(), 2, "the walk still works: {walked:?}");
    assert!(
        walked.consistent_snapshot,
        "nothing was written while it ran, so the arms agree even without a snapshot"
    );
}

/// A walk that spanned a commit says so rather than stamping a revision it
/// never existed at.
#[tokio::test]
async fn a_walk_that_spans_a_commit_is_reported_as_inconsistent() {
    // One revision per read, which is what a tenant being written to by
    // somebody else looks like from here. Forcing that interleaving against a
    // real store is a race, and a race asserts nothing on the run where it
    // does not happen.
    let store = Arc::new(FakeGraphStore::declining_snapshots(1));
    let harness = Harness::over(store, Arc::new(support::AllowInOwnTenant));
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![conformance::node("d-a", "a")], Vec::new()),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["d-a".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");

    assert!(
        !walked.consistent_snapshot,
        "the revision moved under the walk, and the answer says so"
    );
}

/// A traversal stops at the byte budget and says so.
///
/// Traversal is the one read whose count ceiling cannot stand in for a size
/// ceiling: `traversal_max_nodes` elements of `item_max_bytes` each is
/// gigabytes at the hard limits, and every number in that is legal. So it
/// measures while it hydrates, and the cut is reported rather than silent --
/// a short answer that claimed to be complete is the failure mode worth
/// avoiding, because the caller cannot tell it from a small graph.
#[tokio::test]
async fn a_traversal_stops_at_the_byte_budget_and_reports_it() {
    let small = GraphStorageConfig {
        response_max_bytes: 4 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // Four nodes in a chain, each carrying more than a quarter of the budget.
    let filler = "z".repeat(1_500);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![fat("b-a"), fat("b-b"), fat("b-c"), fat("b-d")],
                vec![
                    conformance::edge("b-a", "b-b"),
                    conformance::edge("b-b", "b-c"),
                    conformance::edge("b-c", "b-d"),
                ],
            ),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["b-a".to_owned()],
                depth: 3,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                // Well inside the node budget: the count is not what stops it.
                max_nodes: Some(100),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");

    assert!(
        walked.nodes.len() < 4,
        "the budget cut the answer short: {} nodes",
        walked.nodes.len()
    );
    assert_eq!(
        walked.truncated,
        Some(TruncationReason::ResponseBytes),
        "and the cut is reported as a byte budget rather than a node budget"
    );

    // Every edge still names two nodes that came back, so a caller drawing
    // the result has no line to nothing.
    let returned: std::collections::BTreeSet<&str> =
        walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    for edge in &walked.edges {
        assert!(
            returned.contains(edge.src.as_str()) && returned.contains(edge.dst.as_str()),
            "the edge filter follows the byte cut: {edge:?} against {returned:?}"
        );
    }
}

/// A projection page is refused rather than trimmed when it hydrates past the
/// budget.
///
/// The opposite of what traversal does, and the cursor is why. The
/// continuation token is minted for the rows the statement returned, so
/// dropping rows behind it and handing it back would make the client resume
/// past rows it never saw. Losing rows silently is worse than a refusal the
/// caller can act on by asking for fewer.
#[tokio::test]
async fn an_oversized_projection_page_is_refused_rather_than_trimmed() {
    let small = GraphStorageConfig {
        response_max_bytes: 4 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "p".repeat(1_500);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![fat("p-a"), fat("p-b"), fat("p-c"), fat("p-d")],
                Vec::new(),
            ),
        )
        .await
        .expect("the batch commits");

    let refused = harness
        .services
        .project_nodes(&ctx, &[], toolkit_odata::ODataQuery::default())
        .await
        .expect_err("the page hydrates past the budget");
    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "expected a bound refusal, got {refused}"
    );
    assert!(
        refused.to_string().contains("response_max_bytes") && refused.to_string().contains("$top"),
        "the refusal names the bound and what to do about it: {refused}"
    );
}

/// A search hit list is cut at the budget and says so.
#[tokio::test]
async fn an_oversized_hit_list_is_cut_and_reported() {
    let small = GraphStorageConfig {
        // Smaller than the names below add up to, larger than one of them.
        response_max_bytes: 1_024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // Names are caller-controlled text and travel on every hit, so they are
    // what a hit costs once the ranking stopped reading payloads.
    let long = "s".repeat(400);
    let nodes: Vec<NodeSpec> = (0..6)
        .map(|i| conformance::node(&format!("hit-{i}"), &format!("{long}-{i}")))
        .collect();
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, Vec::new()))
        .await
        .expect("the batch commits");

    let found = harness
        .services
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Lexical,
                query: Some(long.clone()),
                arm_limit: 50,
                limit: 50,
                type_patterns: Vec::new(),
            },
        )
        .await
        .expect("the search answers");

    assert!(
        found.hits.len() < 6,
        "the budget cut the list: {} hits",
        found.hits.len()
    );
    assert_eq!(
        found.truncated,
        Some(TruncationReason::ResponseBytes),
        "and a short list says why, since a small graph looks the same"
    );
}

/// The edges are charged to the budget rather than carried for free.
///
/// The first version measured the nodes and appended the edges afterwards,
/// which is a budget on half the answer -- and on the half that grows
/// fastest, since a dense neighbourhood has many more edges than nodes and
/// each carries up to five caller-controlled strings.
///
/// The seed invariant is asserted here too, but it is not what this case
/// proves. Seeds are hydrated at the front of the list, so a cut reaches one
/// only when the seeds do not fit at all -- which is
/// `seeds_that_cannot_fit_the_budget_are_refused`, and that case does fail
/// without the exemption.
#[tokio::test]
async fn the_byte_budget_charges_the_edges_too() {
    /// The star's leaves. Enough of them that the edges outweigh the nodes,
    /// which is the whole point of the fixture.
    const LEAVES: usize = 8;

    // A star with small nodes: every node fits comfortably, so whatever the
    // budget cuts is the edges and only the edges. A chain of fat nodes
    // cannot show this -- there the node cut removes endpoints and the edge
    // filter drops their edges as a consequence, which looks identical from
    // the outside whether or not the edges were ever charged.
    // Nine small nodes are a few hundred bytes; eight edges are more, because
    // an edge carries two keys and two GTS identifiers while a node carries
    // one of each and no adjacency (traversal hydration does not fill it).
    let small = GraphStorageConfig {
        response_max_bytes: 1_536,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let mut nodes = vec![conformance::node("hub", "hub")];
    let mut edges = Vec::new();
    for index in 0..LEAVES {
        let leaf = format!("leaf-{index}");
        edges.push(conformance::edge("hub", &leaf));
        nodes.push(conformance::node(&leaf, &leaf));
    }
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["hub".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(100),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");

    let returned: std::collections::BTreeSet<&str> =
        walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    for seed in &walked.seeds {
        assert!(
            returned.contains(seed.as_str()),
            "a seed the answer names is a seed the answer contains: {seed} not in {returned:?}"
        );
    }
    assert_eq!(
        walked.nodes.len(),
        LEAVES + 1,
        "every node fits, so the nodes are not what the budget cut: {returned:?}"
    );
    assert!(
        walked.edges.len() < LEAVES,
        "the edges are what it cut, which is only possible if they were \
         charged: {} of {LEAVES}",
        walked.edges.len()
    );
    assert_eq!(
        walked.truncated,
        Some(TruncationReason::ResponseBytes),
        "and the cut is reported"
    );
    for edge in &walked.edges {
        assert!(
            returned.contains(edge.src.as_str()) && returned.contains(edge.dst.as_str()),
            "an edge names two returned nodes: {edge:?}"
        );
    }
}

/// An edge's discriminator is charged with the rest of the edge.
///
/// Two stars of the same shape under one budget: the plain one fits whole,
/// and the one whose edges carry long discriminators does not. The edges
/// return the discriminator on `EdgeRef`, so a budget that left it out
/// would answer both stars whole and the response would outgrow the bound
/// it reports.
#[tokio::test]
async fn the_byte_budget_charges_an_edges_discriminator() {
    const LEAVES: usize = 8;
    // About 2 KiB for the plain star, 4 KiB with the discriminators: the
    // budget sits between, a kilobyte from each.
    let budget = GraphStorageConfig {
        response_max_bytes: 3 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), budget);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // The base edge schema caps a discriminator at 256 characters.
    let long = "d".repeat(256);
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for hub in ["plain", "tagged"] {
        nodes.push(conformance::node(hub, hub));
        for index in 0..LEAVES {
            let leaf = format!("{hub}-{index}");
            nodes.push(conformance::node(&leaf, &leaf));
            edges.push(graph_storage_sdk::models::EdgeSpec {
                discriminator: (hub == "tagged").then(|| long.clone()),
                ..conformance::edge(hub, &leaf)
            });
        }
    }
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the batch commits");

    let walk = |seed: &str| TraverseRequest {
        seeds: vec![seed.to_owned()],
        depth: 1,
        edge_type_patterns: Vec::new(),
        node_type_patterns: Vec::new(),
        max_nodes: Some(100),
        direction: None,
        edge_discriminators: Vec::new(),
        include_edge_payload: false,
    };
    let plain = harness
        .services
        .traverse(&ctx, walk("plain"))
        .await
        .expect("the plain star answers");
    assert_eq!(
        (plain.edges.len(), plain.truncated),
        (LEAVES, None),
        "the fixture: without discriminators the star fits the budget whole"
    );
    let tagged = harness
        .services
        .traverse(&ctx, walk("tagged"))
        .await
        .expect("the tagged star answers");
    assert_eq!(
        tagged.truncated,
        Some(TruncationReason::ResponseBytes),
        "{LEAVES} discriminators of {} bytes are charged to the budget",
        long.len()
    );
    assert!(tagged.edges.len() < LEAVES, "{} edges", tagged.edges.len());
}

/// Seeds that do not fit are a refusal, not a silent short answer.
///
/// Seeds are exempt from the cut, so when they alone exceed the budget there
/// is no honest truncation left to make: answering would break the promise
/// the exemption exists to keep.
#[tokio::test]
async fn seeds_that_cannot_fit_the_budget_are_refused() {
    let tiny = GraphStorageConfig {
        response_max_bytes: 2 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), tiny);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "w".repeat(1_500);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![fat("s-1"), fat("s-2")], Vec::new()),
        )
        .await
        .expect("the batch commits");

    let refused = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["s-1".to_owned(), "s-2".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(10),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect_err("two seeds larger than the budget cannot be answered");
    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "expected a bound refusal, got {refused}"
    );
    assert!(
        refused.to_string().contains("the seeds alone"),
        "the refusal says which part did not fit: {refused}"
    );
}

/// Seeds that fit are not evicted by their own bytes counted twice.
///
/// The precheck sums the seeds into `spent` to decide whether the request is
/// answerable at all, and the truncation pass then walked the whole node list
/// -- seeds included -- adding every node's bytes to that same running total.
/// Each seed was therefore charged twice, and a traversal whose seeds
/// comfortably fit could still drop one: the response would name a seed it
/// did not contain, which is exactly what the exemption exists to prevent.
///
/// Six fat seeds against a budget with room for all of them and no room for
/// twice that. Under the double count the second pass is over budget before
/// it has even finished the seeds.
#[tokio::test]
async fn a_seed_is_not_evicted_by_its_own_bytes_counted_twice() {
    const SEEDS: usize = 6;

    let measured = GraphStorageConfig {
        response_max_bytes: 12 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), measured);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "z".repeat(1_500);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };
    let keys: Vec<String> = (0..SEEDS).map(|index| format!("seed-{index}")).collect();
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(keys.iter().map(|k| fat(k)).collect(), Vec::new()),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: keys.clone(),
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(100),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the seeds fit the budget, so the traversal answers");

    let returned: std::collections::BTreeSet<&str> =
        walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    for seed in &keys {
        assert!(
            returned.contains(seed.as_str()),
            "every seed that fit must be in the answer: {seed} missing from {returned:?}"
        );
    }
    assert_eq!(
        walked.nodes.len(),
        SEEDS,
        "the seeds are the whole answer here: {returned:?}"
    );
}

/// What a traversal reads is bounded by its byte budget, not by its node
/// count.
///
/// The walk returns up to `traversal_max_nodes` ids and the answer keeps a
/// prefix of them that fits `response_max_bytes`. Hydrating every id first
/// and measuring afterwards made the database send, and the process hold,
/// every row the walk reached -- a thousand quarter-megabyte nodes is 256 MB
/// read to answer inside a 64 MiB budget -- whatever the answer kept.
///
/// A hub with a hundred fat leaves against a budget that holds a handful of
/// them. The answer is the same as it always was; what is asserted is how
/// much of the walk had to be read to produce it.
#[tokio::test]
async fn a_traversal_reads_what_its_budget_can_hold_and_not_the_whole_walk() {
    const LEAVES: usize = 100;

    let store = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let budgeted = GraphStorageConfig {
        response_max_bytes: 12 * 1024,
        // A row ceiling in proportion to the rows here, so a piece is sized
        // by the budget rather than falling back to one row at a time.
        item_max_bytes: 2 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        budgeted,
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "q".repeat(1_500);
    let mut nodes = vec![conformance::node("hub", "hub")];
    let mut edges = Vec::new();
    for index in 0..LEAVES {
        let leaf = format!("fat-{index}");
        edges.push(conformance::edge("hub", &leaf));
        nodes.push(NodeSpec {
            payload: Some(serde_json::json!({ "note": filler })),
            ..conformance::node(&leaf, &leaf)
        });
    }
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the batch commits");

    let before = store.rows_hydrated();
    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["hub".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(1_000),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");
    let read = store.rows_hydrated() - before;

    assert_eq!(
        walked.truncated,
        Some(TruncationReason::ResponseBytes),
        "the budget is what cut the answer, or this proves nothing about it"
    );
    let returned = walked.nodes.len() as u64;
    assert!(
        returned > 1 && returned < (LEAVES as u64),
        "the answer is a handful of leaves, not none and not all: {returned}"
    );
    // The seed, the rows kept, and at most one piece past them: the piece
    // is sized so the remaining budget holds it, so crossing the budget
    // costs what one piece read and never the rest of the walk.
    let piece = budgeted_piece(12 * 1024, 2 * 1024);
    assert!(
        read <= returned + piece,
        "read {read} rows to return {returned} out of a walk of {}; the reads \
         should stop within one piece ({piece}) of the budget",
        LEAVES + 1
    );
}

/// A seed set that does not fit the budget is refused having read about what
/// the budget holds, not every seed.
///
/// Seeds survive truncation, so a seed set over the budget has no honest
/// answer and is refused. It used to be read in one call first -- up to
/// `traversal_max_nodes` full rows -- and measured afterwards.
#[tokio::test]
async fn a_seed_set_over_the_budget_is_refused_before_it_is_read_in_full() {
    const SEEDS: usize = 40;

    let store = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let budgeted = GraphStorageConfig {
        response_max_bytes: 12 * 1024,
        item_max_bytes: 2 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        budgeted,
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "q".repeat(1_500);
    let keys: Vec<String> = (0..SEEDS)
        .map(|index| format!("fat-seed-{index}"))
        .collect();
    let nodes = keys
        .iter()
        .map(|key| NodeSpec {
            payload: Some(serde_json::json!({ "note": filler })),
            ..conformance::node(key, key)
        })
        .collect();
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, Vec::new()))
        .await
        .expect("the batch commits");

    let before = store.rows_hydrated();
    let refused = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: keys,
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: Vec::new(),
                max_nodes: Some(1_000),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect_err("forty seeds of 1.5 KB do not fit a 12 KB budget");
    // The test engine resolves a hop by hydrating its frontier, so it reads
    // each seed once to expand it -- a cost of the double, not of the
    // service, which the PostgreSQL engine does not pay. What is left is what
    // the service read to answer.
    let read = store.rows_hydrated() - before - SEEDS as u64;

    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "the refusal is a bound: {refused}"
    );
    // Every seed row is over 1.5 KB, so the budget holds at most eight; the
    // reads stop at the one that crosses it.
    let holds: u64 = (12_u64 * 1024).div_euclid(1_500);
    assert!(
        read <= holds + 1,
        "read {read} of {SEEDS} seed rows to refuse a budget that holds {holds}"
    );
}

/// Near the budget, a walk whose remaining nodes are mostly filtered out
/// stays a handful of round trips, not one per node.
///
/// A piece is as many rows as the remaining budget holds, so once seeds have
/// spent most of it a piece is one row. A row the type filter then drops is
/// never charged, the budget never moves, and the next piece is one row
/// again: fifty filtered neighbours were fifty separate reads. The filter now
/// runs on the types before anything is hydrated.
#[tokio::test]
async fn a_filtered_walk_near_its_budget_does_not_hydrate_row_by_row() {
    const SEEDS: usize = 6;
    const PHANTOMS: usize = 50;

    let store = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let budgeted = GraphStorageConfig {
        response_max_bytes: 12 * 1024,
        item_max_bytes: 2 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        budgeted,
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // Six seeds of 1.5 KB leave less than one `item_max_bytes` of the 12 KB
    // budget, so every piece after them is one row.
    let filler = "q".repeat(1_500);
    let seeds: Vec<String> = (0..SEEDS).map(|index| format!("near-{index}")).collect();
    let nodes = seeds
        .iter()
        .map(|key| NodeSpec {
            payload: Some(serde_json::json!({ "note": filler })),
            ..conformance::node(key, key)
        })
        .collect();
    // Fifty neighbours of the first seed, all phantoms: the walk reaches
    // them, and a filter on the seeds' own type drops every one.
    let edges = (0..PHANTOMS)
        .map(|index| conformance::edge(&seeds[0], &format!("ghost-{index}")))
        .collect();
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the batch commits");

    let before = store.hydrate_calls();
    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: seeds.clone(),
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: vec![conformance::OWNED.to_owned()],
                max_nodes: Some(1_000),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");
    let calls = store.hydrate_calls() - before;

    let mut returned: Vec<String> = walked.nodes.iter().map(|n| n.node_key.clone()).collect();
    returned.sort();
    let mut expected = seeds;
    expected.sort();
    assert_eq!(
        returned, expected,
        "the answer is the seeds; every phantom is filtered"
    );
    // One for the test engine's hop, which hydrates its frontier, and the
    // seeds in the pieces the budget holds. Nothing for the fifty phantoms.
    assert!(
        calls <= 3,
        "{calls} hydrate calls for a walk of {SEEDS} seeds and {PHANTOMS} filtered neighbours"
    );
}

/// A star of `seed` and `nodes` owned neighbours plus one phantom, hydrated
/// four rows at a time.
async fn a_star_read_in_pieces(
    store: graph_storage::infra::fake_store::FakeGraphStore,
    nodes: usize,
) -> (
    Arc<graph_storage::infra::fake_store::FakeGraphStore>,
    Harness,
) {
    let store = Arc::new(store);
    let harness = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig {
            item_max_bytes: 4 * 1024,
            response_max_bytes: 16 * 1024,
            ..GraphStorageConfig::default()
        },
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let near: Vec<String> = (0..nodes).map(|index| format!("near-{index}")).collect();
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                near.iter()
                    .map(|key| conformance::node(key, key))
                    .chain(std::iter::once(conformance::node("seed", "seed")))
                    .collect(),
                near.iter()
                    .map(|key| conformance::edge("seed", key))
                    .chain(std::iter::once(conformance::edge("seed", "ghost")))
                    .collect(),
            ),
        )
        .await
        .expect("the batch commits");
    (store, harness)
}

fn around_the_seed(include_phantoms: bool) -> graph_storage_sdk::models::NeighborhoodRequest {
    graph_storage_sdk::models::NeighborhoodRequest {
        root: "seed".to_owned(),
        depth: 1,
        include_phantoms,
        ..Default::default()
    }
}

/// Which types are phantoms is asked at most once per walk, however many
/// pieces its nodes hydrate in, and not at all by a walk that keeps phantoms
/// (gears-rust #7048).
#[tokio::test]
async fn phantom_types_are_asked_once_per_walk_and_only_to_exclude_them() {
    let (store, harness) =
        a_star_read_in_pieces(graph_storage::infra::fake_store::FakeGraphStore::new(), 12).await;
    let ctx = harness.ctx();

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["seed".to_owned()],
                depth: 1,
                ..TraverseRequest::default()
            },
        )
        .await
        .expect("the traversal answers");
    assert_eq!(walked.nodes.len(), 14, "a traversal keeps the phantom");
    let kept = harness
        .services
        .neighborhood(&ctx, around_the_seed(true))
        .await
        .expect("the neighborhood answers");
    assert_eq!(kept.nodes.len(), 14, "the phantom was asked for");
    assert_eq!(store.phantom_type_reads(), 0, "nothing to exclude");

    let excluded = harness
        .services
        .neighborhood(&ctx, around_the_seed(false))
        .await
        .expect("the neighborhood answers");
    assert_eq!(excluded.nodes.len(), 13, "the phantom is left out");
    assert_eq!(store.phantom_type_reads(), 1, "one read for the walk");
}

/// A store that cannot say which types are phantoms fails the read that
/// excludes them. Its failure was taken for "none is", and the answer then
/// carried the phantoms the caller had asked to leave out.
#[tokio::test]
async fn a_failed_phantom_lookup_fails_the_read_that_needs_it() {
    let (_, harness) = a_star_read_in_pieces(
        graph_storage::infra::fake_store::FakeGraphStore::failing_phantom_types(),
        2,
    )
    .await;
    let ctx = harness.ctx();

    let refused = harness
        .services
        .neighborhood(&ctx, around_the_seed(false))
        .await
        .expect_err("the phantoms cannot be told apart");
    assert!(
        matches!(refused, DomainError::Unavailable { .. }),
        "the store's own failure: {refused}"
    );
    harness
        .services
        .neighborhood(&ctx, around_the_seed(true))
        .await
        .expect("a read that keeps phantoms does not need to know");
}

/// A node-type filter takes the edges of the nodes it removes with it.
///
/// The filter narrows the returned nodes (`fr-graph-traversal`: "node-type
/// filtering of returned nodes"), and an edge is a statement about two nodes:
/// one that names a filtered-out node draws a line to nothing and says the
/// node exists, which is what the filter was asked not to say.
#[tokio::test]
async fn a_type_filter_drops_the_edges_of_the_nodes_it_filters() {
    let store = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let harness = Harness::configured_over(
        Arc::clone(&store),
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig::default(),
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // `kept` is owned like the seed; `ghost` exists only as a phantom
    // endpoint, so a filter on the owned type removes it.
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("seed", "seed"),
                    conformance::node("kept", "kept"),
                ],
                vec![
                    conformance::edge("seed", "kept"),
                    conformance::edge("seed", "ghost"),
                ],
            ),
        )
        .await
        .expect("the batch commits");

    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["seed".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: vec![conformance::OWNED.to_owned()],
                max_nodes: Some(1_000),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the traversal answers");

    let mut returned: Vec<&str> = walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    returned.sort_unstable();
    assert_eq!(returned, ["kept", "seed"], "the phantom is filtered");
    let edges: Vec<(&str, &str)> = walked
        .edges
        .iter()
        .map(|edge| (edge.src.as_str(), edge.dst.as_str()))
        .collect();
    assert_eq!(
        edges,
        [("seed", "kept")],
        "the edge to the filtered phantom goes with it; only the edge between two \
         returned nodes stays"
    );
}

/// A store that cannot answer `node_types` is served by hydrating and
/// filtering afterwards; one that fails to answer is not.
///
/// The trait makes the method optional and its default answers
/// `Unsupported`, which the walk takes as "hydrate everything and filter
/// after". Any other failure is a failure of the read and is carried to the
/// caller: reading it as "cannot say" would turn a store outage into a
/// slower answer, and the two arms are next to each other in the service.
#[tokio::test]
async fn a_filtered_walk_survives_a_store_without_node_types_and_not_one_that_fails_them() {
    async fn walk(
        store: graph_storage::infra::fake_store::FakeGraphStore,
    ) -> Result<Vec<String>, DomainError> {
        let store = Arc::new(store);
        let harness = Harness::configured_over(
            Arc::clone(&store),
            Arc::new(support::AllowInOwnTenant),
            GraphStorageConfig::default(),
        );
        let ctx = harness.ctx();
        harness.seed_ontology(&ctx).await;
        harness
            .services
            .ingest(
                &ctx,
                conformance::batch(
                    vec![
                        conformance::node("seed", "seed"),
                        conformance::node("kept", "kept"),
                    ],
                    vec![
                        conformance::edge("seed", "kept"),
                        conformance::edge("seed", "ghost"),
                    ],
                ),
            )
            .await
            .expect("the batch commits");
        let walked = harness
            .services
            .traverse(
                &ctx,
                TraverseRequest {
                    seeds: vec!["seed".to_owned()],
                    depth: 1,
                    edge_type_patterns: Vec::new(),
                    node_type_patterns: vec![conformance::OWNED.to_owned()],
                    max_nodes: Some(1_000),
                    direction: None,
                    edge_discriminators: Vec::new(),
                    include_edge_payload: false,
                },
            )
            .await?;
        let mut keys: Vec<String> = walked.nodes.into_iter().map(|n| n.node_key).collect();
        keys.sort_unstable();
        Ok(keys)
    }

    let answered = walk(graph_storage::infra::fake_store::FakeGraphStore::without_node_types())
        .await
        .expect("a store that cannot say the types is hydrated and filtered instead");
    assert_eq!(
        answered,
        ["kept", "seed"],
        "the filter still applies, after hydration"
    );

    let failed = walk(graph_storage::infra::fake_store::FakeGraphStore::failing_node_types())
        .await
        .expect_err("a store that fails to answer fails the walk");
    assert!(
        failed.to_string().contains("node_types is failing"),
        "the caller is told the store's failure, not served a slower answer: {failed}"
    );
}

/// A store that inherits the trait's default `node_types` -- the case of an
/// external or older store -- is served the same way as one that says
/// `Unsupported` itself.
///
/// `FakeGraphStore::without_node_types` reconstructs the default's answer;
/// this double omits the method, so the default body is what the walk meets,
/// and a default that quietly changed (to an empty answer, say) fails here.
#[tokio::test]
async fn a_store_that_inherits_the_default_node_types_is_hydrated_and_filtered() {
    let fake = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let harness = Harness::configured_over_store(
        Arc::new(support::without_node_types::StoreWithoutNodeTypes(
            Arc::clone(&fake),
        )),
        fake,
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig::default(),
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("seed", "seed"),
                    conformance::node("kept", "kept"),
                ],
                vec![
                    conformance::edge("seed", "kept"),
                    conformance::edge("seed", "ghost"),
                ],
            ),
        )
        .await
        .expect("the batch commits");
    let walked = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["seed".to_owned()],
                depth: 1,
                edge_type_patterns: Vec::new(),
                node_type_patterns: vec![conformance::OWNED.to_owned()],
                max_nodes: Some(1_000),
                direction: None,
                edge_discriminators: Vec::new(),
                include_edge_payload: false,
            },
        )
        .await
        .expect("the default answer is `Unsupported`, and the walk hydrates and filters");
    let mut keys: Vec<&str> = walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["kept", "seed"], "the filter applies after hydration");
}

/// Through the same inherited default, the phantom toggle is applied after
/// hydration: a neighborhood that excludes phantoms and names no type filter
/// still drops the phantom neighbour.
///
/// The traverse case above excludes the phantom by type, so a broken phantom
/// toggle would hide behind the type filter there. This one has no type
/// filter, and only the toggle can drop `ghost`.
#[tokio::test]
async fn a_store_that_inherits_the_default_node_types_still_excludes_phantoms() {
    use graph_storage_sdk::models::NeighborhoodRequest;

    let fake = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
    let harness = Harness::configured_over_store(
        Arc::new(support::without_node_types::StoreWithoutNodeTypes(
            Arc::clone(&fake),
        )),
        fake,
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig::default(),
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::node("seed", "seed"),
                    conformance::node("kept", "kept"),
                ],
                vec![
                    conformance::edge("seed", "kept"),
                    conformance::edge("seed", "ghost"),
                ],
            ),
        )
        .await
        .expect("the batch commits");
    let walked = harness
        .services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: "seed".to_owned(),
                depth: 1,
                node_budget: None,
                include_phantoms: false,
                direction: None,
                include_edge_payload: false,
            },
        )
        .await
        .expect("the neighborhood answers through the inherited default");
    let mut keys: Vec<&str> = walked.nodes.iter().map(|n| n.node_key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["kept", "seed"],
        "the phantom is dropped by the toggle alone; nothing else filters here"
    );
    // And the edge that named it goes with it: an edge to an excluded node
    // would say the node exists, which is what the toggle asked not to say.
    let edges: Vec<(&str, &str)> = walked
        .edges
        .iter()
        .map(|edge| (edge.src.as_str(), edge.dst.as_str()))
        .collect();
    assert_eq!(
        edges,
        [("seed", "kept")],
        "no edge names the excluded phantom"
    );
}

/// How many rows one piece asks for when the whole budget remains -- the
/// widest a piece can be.
fn budgeted_piece(budget: u64, item_ceiling: u64) -> u64 {
    budget.div_euclid(item_ceiling).max(1)
}

/// A batch is bounded by its total size, not only by its counts.
///
/// Every per-item check can pass for a request no process survives: fifty
/// thousand elements each just under the item ceiling is gigabytes, and the
/// count limit, the payload limit and the identifier limit all say yes. The
/// admission comment claimed no oversized work was ever started; for one item
/// that was true and for a batch it was not.
#[tokio::test]
async fn a_batch_is_bounded_by_its_total_size_and_not_only_its_counts() {
    let small = GraphStorageConfig {
        // Room for a handful of the payloads below, not for all of them.
        ingest_max_bytes: 16 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let filler = "x".repeat(2 * 1024);
    let fat = |key: &str| NodeSpec {
        payload: Some(serde_json::json!({ "note": filler })),
        ..conformance::node(key, key)
    };

    // Each one of these is far inside every per-item bound.
    harness
        .services
        .ingest(&ctx, conformance::batch(vec![fat("one")], Vec::new()))
        .await
        .expect("one item of this size is ordinary");

    let many: Vec<NodeSpec> = (0..32).map(|i| fat(&format!("many-{i}"))).collect();
    let refused = harness
        .services
        .ingest(&ctx, conformance::batch(many, Vec::new()))
        .await
        .expect_err("the sum of them is not");
    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "expected a bound refusal, got {refused}"
    );
    assert!(
        refused.to_string().contains("ingest_max_bytes"),
        "the refusal names the bound it hit: {refused}"
    );
}

/// An element is bounded as a whole, not only field by field.
#[tokio::test]
async fn an_element_is_bounded_as_a_whole() {
    let small = GraphStorageConfig {
        item_max_bytes: 4_096,
        payload_max_bytes: 4_096,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // A payload just inside `payload_max_bytes`, plus a name and keys, is an
    // item outside `item_max_bytes` -- which is the gap between bounding the
    // largest field and bounding the element.
    let node = NodeSpec {
        payload: Some(serde_json::json!({ "note": "y".repeat(4_000) })),
        ..conformance::node("whole", &"n".repeat(200))
    };
    let refused = harness
        .services
        .ingest(&ctx, conformance::batch(vec![node], Vec::new()))
        .await
        .expect_err("the element as a whole is over the ceiling");
    assert!(
        refused.to_string().contains("item_max_bytes"),
        "the refusal names the bound it hit: {refused}"
    );
}

/// The strings a caller controls are bounded like everything else.
///
/// `payload_max_bytes` bounded the payload and nothing bounded `node_key` or
/// `name`, which are the cheaper fields to abuse: both are stored in indexed
/// columns and both come back on every later read of the row, so the cost of
/// an oversized one is paid by every consumer for as long as the node lives.
/// The same for a search query, which the lexical arm parses and the vector
/// arm embeds.
#[tokio::test]
async fn the_caller_controlled_strings_are_bounded() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let bound = harness.services.config().identifier_max_bytes as usize;
    let long = "k".repeat(bound + 1);

    let refused = harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![conformance::node(&long, "fine")], vec![]),
        )
        .await
        .expect_err("an oversized node_key is refused");
    assert!(
        matches!(refused, DomainError::LimitExceeded { .. }),
        "expected a bound refusal, got {refused}"
    );

    let refused = harness
        .services
        .ingest(
            &ctx,
            conformance::batch(vec![conformance::node("fine", &long)], vec![]),
        )
        .await
        .expect_err("an oversized name is refused");
    assert!(matches!(refused, DomainError::LimitExceeded { .. }));

    // The idempotency key is the same kind of string and the most durable of
    // them: it is the primary key of the retry record, kept until the expiry
    // protocol lands (#4874) and read on every retry.
    let mut batch = conformance::batch(vec![conformance::node("fine", "fine")], vec![]);
    batch.idempotency_key = Some(long.clone());
    let refused = harness
        .services
        .ingest(&ctx, batch)
        .await
        .expect_err("an oversized idempotency_key is refused");
    assert!(matches!(refused, DomainError::LimitExceeded { .. }));

    // A discriminator filter is held to the bound ingest holds a
    // discriminator to: a longer value can match no stored edge.
    let refused = harness
        .services
        .traverse(
            &ctx,
            TraverseRequest {
                seeds: vec!["fine".to_owned()],
                depth: 1,
                edge_discriminators: vec![long.clone()],
                ..TraverseRequest::default()
            },
        )
        .await
        .expect_err("an oversized edge discriminator is refused");
    assert!(matches!(refused, DomainError::LimitExceeded { .. }));

    // The catalogue page bound is enforced in the same place, which is what
    // makes it enforced for every caller: REST passes its `limit` query
    // parameter straight through, so a guard at the edge would be a guard the
    // in-process client does not have.
    let over = harness.services.config().projection_max_page + 1;
    let refused = harness
        .services
        .list_types(
            &ctx,
            TypeQuery {
                top: Some(over),
                ..TypeQuery::default()
            },
        )
        .await
        .expect_err("an oversized catalogue page is refused");
    assert!(matches!(refused, DomainError::LimitExceeded { .. }));

    let query = "q".repeat(harness.services.config().search_query_max_bytes as usize + 1);
    let refused = harness
        .services
        .search(
            &ctx,
            SearchRequest {
                mode: SearchMode::Lexical,
                query: Some(query),
                arm_limit: 10,
                limit: 10,
                type_patterns: Vec::new(),
            },
        )
        .await
        .expect_err("an oversized query is refused");
    assert!(matches!(refused, DomainError::LimitExceeded { .. }));

    // And the ordinary sizes still pass, so the bound is a bound and not a
    // wall.
    harness
        .services
        .ingest(
            &ctx,
            conformance::batch(
                vec![conformance::node("ordinary", "an ordinary name")],
                vec![],
            ),
        )
        .await
        .expect("an ordinary node commits");
}

/// A hub's neighbourhood keeps the structural core when the budget cuts it,
/// not whichever leaves happened to be reached first.
///
/// `fr-neighborhood-projection` asks for retained nodes to be ordered by
/// degree "so truncation keeps the structural core", and the PRD's own
/// alternative flow spells out the case: a dense hub truncates to the
/// *highest-degree* neighbours. Before this, retention was arrival order by
/// internal id — for a UI that can draw 200 of a hub's 5 000 neighbours, 200
/// arbitrary leaves.
///
/// The fixture makes the two orders disagree on purpose. `hub` has six
/// neighbours; the last three by id are the connected ones, so arrival order
/// and degree order are exact opposites and a passing assertion cannot be an
/// accident of insertion order.
#[tokio::test]
async fn a_budgeted_neighborhood_keeps_the_best_connected_neighbours() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    // Ingest order is the id order: leaves first, then the well-connected
    // three, then the far nodes that give them their degree.
    let mut nodes = vec![conformance::node("hub", "hub")];
    for leaf in ["leaf-1", "leaf-2", "leaf-3"] {
        nodes.push(conformance::node(leaf, leaf));
    }
    for core in ["core-1", "core-2", "core-3"] {
        nodes.push(conformance::node(core, core));
    }
    for far in ["far-1", "far-2", "far-3", "far-4", "far-5", "far-6"] {
        nodes.push(conformance::node(far, far));
    }

    let mut edges = Vec::new();
    for neighbour in ["leaf-1", "leaf-2", "leaf-3", "core-1", "core-2", "core-3"] {
        edges.push(conformance::edge("hub", neighbour));
    }
    // Each `core-*` carries two edges of its own; every `leaf-*` has only the
    // one that ties it to the hub.
    for (core, far) in [
        ("core-1", "far-1"),
        ("core-1", "far-2"),
        ("core-2", "far-3"),
        ("core-2", "far-4"),
        ("core-3", "far-5"),
        ("core-3", "far-6"),
    ] {
        edges.push(conformance::edge(core, far));
    }

    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the hub commits");

    // Budget four: the root plus three of its six neighbours.
    let around = harness
        .services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: "hub".to_owned(),
                depth: 1,
                node_budget: Some(4),
                include_phantoms: false,
                direction: None,
                include_edge_payload: false,
            },
        )
        .await
        .expect("the neighborhood answers");

    let mut kept: Vec<String> = around.nodes.iter().map(|n| n.node_key.clone()).collect();
    kept.sort();
    assert_eq!(
        kept,
        vec![
            "core-1".to_owned(),
            "core-2".to_owned(),
            "core-3".to_owned(),
            "hub".to_owned(),
        ],
        "the budget keeps the root and the three connected neighbours, not the leaves"
    );
    assert!(
        around.truncated.is_some(),
        "a truncated neighborhood says so"
    );

    // And the same walk without a binding budget still answers with all of
    // them, so the ordering is a retention rule and not a filter.
    let whole = harness
        .services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: "hub".to_owned(),
                depth: 1,
                node_budget: Some(50),
                include_phantoms: false,
                direction: None,
                include_edge_payload: false,
            },
        )
        .await
        .expect("the neighborhood answers");
    assert_eq!(whole.nodes.len(), 7, "the root and all six neighbours");
    assert!(whole.truncated.is_none());
}

/// Every identifier a caller hands a read, a delete or an administrative
/// call is bounded like the ones an ingest stores.
///
/// Ingest refuses a key longer than `identifier_max_bytes`, so no such key
/// names anything, and a read that carried one into a statement would spend
/// an index probe learning that. The traversal seeds were the case found in
/// review -- counted, never measured -- and the same was true of every other
/// entry point listed here.
#[tokio::test]
async fn every_caller_supplied_identifier_is_bounded_before_it_reaches_the_store() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let limit = GraphStorageConfig::default().identifier_max_bytes as usize;
    let long = "k".repeat(limit + 1);
    let fits = "k".repeat(limit);

    let traverse = |seed: &str, edge: &str, node: &str| TraverseRequest {
        seeds: vec![seed.to_owned()],
        depth: 1,
        edge_type_patterns: if edge.is_empty() {
            Vec::new()
        } else {
            vec![edge.to_owned()]
        },
        node_type_patterns: if node.is_empty() {
            Vec::new()
        } else {
            vec![node.to_owned()]
        },
        max_nodes: Some(10),
        direction: None,
        edge_discriminators: Vec::new(),
        include_edge_payload: false,
    };
    let neighborhood = |root: &str| NeighborhoodRequest {
        root: root.to_owned(),
        depth: 1,
        node_budget: Some(10),
        include_phantoms: false,
        direction: None,
        include_edge_payload: false,
    };
    let search = |pattern: &str| SearchRequest {
        mode: SearchMode::Lexical,
        query: Some("anything".to_owned()),
        arm_limit: 10,
        limit: 10,
        type_patterns: vec![pattern.to_owned()],
    };
    let type_query = |pattern: &str| TypeQuery {
        kind: None,
        pattern: Some(pattern.to_owned()),
        top: Some(10),
        cursor: None,
    };
    let s = &harness.services;

    // Each entry point once with an identifier one byte over the bound, and
    // once exactly at it: the first must be refused as a bound, the second
    // must get past admission to whatever the store answers.
    for (what, over, at) in [
        (
            "traverse seed",
            s.traverse(&ctx, traverse(&long, "", "")).await.err(),
            s.traverse(&ctx, traverse(&fits, "", "")).await.err(),
        ),
        (
            "traverse edge pattern",
            s.traverse(&ctx, traverse("k", &long, "")).await.err(),
            s.traverse(&ctx, traverse("k", &fits, "")).await.err(),
        ),
        (
            "traverse node pattern",
            s.traverse(&ctx, traverse("k", "", &long)).await.err(),
            s.traverse(&ctx, traverse("k", "", &fits)).await.err(),
        ),
        (
            "neighborhood root",
            s.neighborhood(&ctx, neighborhood(&long)).await.err(),
            s.neighborhood(&ctx, neighborhood(&fits)).await.err(),
        ),
        (
            "search type pattern",
            s.search(&ctx, search(&long)).await.err(),
            s.search(&ctx, search(&fits)).await.err(),
        ),
        (
            "type catalogue pattern",
            s.list_types(&ctx, type_query(&long)).await.err(),
            s.list_types(&ctx, type_query(&fits)).await.err(),
        ),
        (
            "get_type",
            s.get_type(&ctx, &long).await.err(),
            s.get_type(&ctx, &fits).await.err(),
        ),
        (
            "get_node",
            s.get_node(&ctx, &long, None).await.err(),
            s.get_node(&ctx, &fits, None).await.err(),
        ),
        (
            "get_edge",
            s.get_edge(&ctx, &long).await.err(),
            s.get_edge(&ctx, &fits).await.err(),
        ),
        (
            "delete_node",
            s.delete_node(&ctx, &long).await.err(),
            s.delete_node(&ctx, &fits).await.err(),
        ),
        (
            "delete_edge",
            s.delete_edge(
                &ctx,
                &long,
                graph_storage_sdk::models::DeleteEdgeOptions::default(),
            )
            .await
            .err(),
            s.delete_edge(
                &ctx,
                &fits,
                graph_storage_sdk::models::DeleteEdgeOptions::default(),
            )
            .await
            .err(),
        ),
        (
            "namespace transfer",
            s.transfer_source_namespace(&ctx, &long, "owner")
                .await
                .err(),
            s.transfer_source_namespace(&ctx, &fits, "owner")
                .await
                .err(),
        ),
        (
            "namespace owner",
            s.transfer_source_namespace(&ctx, "github", &long)
                .await
                .err(),
            s.transfer_source_namespace(&ctx, "github", &fits)
                .await
                .err(),
        ),
    ] {
        assert!(
            matches!(over, Some(DomainError::LimitExceeded { .. })),
            "{what}: an identifier over the bound must be refused as one, got {over:?}"
        );
        assert!(
            !matches!(at, Some(DomainError::LimitExceeded { .. })),
            "{what}: an identifier at the bound must pass admission, got {at:?}"
        );
    }
}

/// A type's schema and a migration step's default are the two JSON documents
/// a caller submits that are not payloads, and they are bounded like one:
/// `payload_max_bytes` refuses them before the schema is analyzed or the
/// default written into every row. The identifiers beside them were bounded already;
/// an unbounded document next to them was the one field admission did not
/// measure.
#[tokio::test]
async fn a_schema_and_a_migration_default_are_bounded_like_an_item() {
    use graph_storage_sdk::models::{
        MigrationSpec, MigrationStep, TypeRegistration, TypeRegistrationOptions,
    };

    let harness = Harness::configured(
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig {
            // Above the base ontology's own schemas (the widest is ~2.5 KiB)
            // and below the documents this case submits.
            payload_max_bytes: 4 * 1024,
            ..GraphStorageConfig::default()
        },
    );
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let type_id = "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.gs._.wide.v1~";
    let schema = |description: &str| {
        serde_json::json!({
            "$id": format!("gts://{type_id}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "description": description,
            "properties": { "payload": { "type": "object" } }
        })
    };

    let refused = harness
        .services
        .register_types(
            &ctx,
            vec![TypeRegistration {
                type_id: type_id.to_owned(),
                schema: schema(&"d".repeat(8 * 1024)),
            }],
        )
        .await
        .expect_err("a schema over payload_max_bytes is refused");
    assert!(
        matches!(&refused, DomainError::LimitExceeded { what } if what.contains("payload_max_bytes") && what.contains("types[0].schema")),
        "the refusal names the bound and the field: {refused}"
    );

    harness
        .services
        .register_types(
            &ctx,
            vec![TypeRegistration {
                type_id: type_id.to_owned(),
                schema: schema("small"),
            }],
        )
        .await
        .expect("a schema inside the bound registers");

    let refused = harness
        .services
        .register_types_with(
            &ctx,
            vec![TypeRegistration {
                type_id: type_id.to_owned(),
                schema: schema("small"),
            }],
            TypeRegistrationOptions {
                on_existing: graph_storage_sdk::models::OnExisting::Update,
                revalidate: false,
                dry_run: false,
                migrations: vec![MigrationSpec {
                    type_id: type_id.to_owned(),
                    steps: vec![MigrationStep::Default {
                        path: "/payload/blob".to_owned(),
                        value: serde_json::Value::String("v".repeat(8 * 1024)),
                    }],
                }],
            },
        )
        .await
        .expect_err("a migration default over payload_max_bytes is refused");
    assert!(
        matches!(&refused, DomainError::LimitExceeded { what } if what.contains("payload_max_bytes") && what.contains("steps[0].value")),
        "the refusal names the bound and the field: {refused}"
    );
}

/// A continuation cursor belongs to the listing that minted it, `$filter`
/// included. Replaying one without its filter used to resume an unfiltered
/// walk at a filtered position and answer an empty page with success, which a
/// caller forwarding only the cursor read as the end of the listing.
#[tokio::test]
async fn a_cursor_is_bound_to_the_filter_it_was_minted_under() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let filter = |text: &str| {
        toolkit_odata::parse_filter_string(text)
            .expect("filter parses")
            .into_expr()
    };
    let minted = toolkit_odata::short_filter_hash(Some(&filter("name eq 'x'")));
    let cursor = |f: Option<String>| toolkit_odata::CursorV1 {
        k: vec!["v:x".to_owned()],
        o: toolkit_odata::SortDir::Asc,
        s: "+node_key".to_owned(),
        f,
        d: "fwd".to_owned(),
    };

    for (case, query) in [
        (
            "minted under a filter, replayed without it",
            toolkit_odata::ODataQuery::new().with_cursor(cursor(minted.clone())),
        ),
        (
            "minted without a filter, replayed with one",
            toolkit_odata::ODataQuery::new()
                .with_filter(filter("name eq 'x'"))
                .with_cursor(cursor(None)),
        ),
        (
            "minted under one filter, replayed under another",
            toolkit_odata::ODataQuery::new()
                .with_filter(filter("name eq 'y'"))
                .with_cursor(cursor(minted.clone())),
        ),
    ] {
        match harness.services.project_nodes(&ctx, &[], query).await {
            Err(DomainError::InvalidArgument { message }) => assert!(
                message.contains("$filter"),
                "{case}: the refusal says which option broke the listing: {message}"
            ),
            other => panic!("{case}: expected an invalid-argument refusal, got {other:?}"),
        }
    }

    // The same filter is the same listing: it is not refused for its cursor.
    let same = toolkit_odata::ODataQuery::new()
        .with_filter(filter("name eq 'x'"))
        .with_cursor(cursor(minted));
    if let Err(DomainError::InvalidArgument { message }) =
        harness.services.project_nodes(&ctx, &[], same).await
    {
        assert!(
            !message.contains("$filter"),
            "the same filter continues its own listing: {message}"
        );
    }
}

/// The same for the selected types: a cursor minted under one `type_pattern`
/// and replayed under another, with the same filter, used to pass both checks
/// and resume the second listing at the first one's position -- a keyset over
/// `node_key` does not know which types it walked. The token's identity is
/// the filter *and* the resolved type set, on both sides of the store
/// boundary, so the replay is refused where a filter change is.
#[tokio::test]
async fn a_cursor_is_bound_to_the_type_set_it_was_minted_under() {
    use graph_storage::domain::admission::listing_identity;
    use graph_storage_sdk::models::TypeIdSet;

    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let owned = TypeIdSet(std::iter::once(conformance::OWNED.to_owned()).collect());
    let cursor = |f: Option<String>| toolkit_odata::CursorV1 {
        k: vec!["v:x".to_owned()],
        o: toolkit_odata::SortDir::Asc,
        s: "+node_key".to_owned(),
        f,
        d: "fwd".to_owned(),
    };
    let minted_under_owned = listing_identity(None, Some(&owned));
    assert!(
        minted_under_owned.is_some(),
        "a type set alone gives the listing an identity"
    );

    for (case, patterns, query) in [
        (
            "minted under one type, replayed under another",
            vec![conformance::REFERENCE.to_owned()],
            toolkit_odata::ODataQuery::new().with_cursor(cursor(minted_under_owned.clone())),
        ),
        (
            "minted under a type, replayed without a pattern",
            Vec::new(),
            toolkit_odata::ODataQuery::new().with_cursor(cursor(minted_under_owned.clone())),
        ),
        (
            "minted without a pattern, replayed under a type",
            vec![conformance::OWNED.to_owned()],
            toolkit_odata::ODataQuery::new().with_cursor(cursor(None)),
        ),
    ] {
        match harness.services.project_nodes(&ctx, &patterns, query).await {
            Err(DomainError::InvalidArgument { message }) => assert!(
                message.contains("type_pattern"),
                "{case}: the refusal names the option that broke the listing: {message}"
            ),
            other => panic!("{case}: expected an invalid-argument refusal, got {other:?}"),
        }
    }

    // The same type set is the same listing, whatever pattern spelled it.
    let same = toolkit_odata::ODataQuery::new().with_cursor(cursor(minted_under_owned));
    if let Err(DomainError::InvalidArgument { message }) = harness
        .services
        .project_nodes(&ctx, &[conformance::OWNED.to_owned()], same)
        .await
    {
        assert!(
            !message.contains("type_pattern"),
            "the same types continue their own listing: {message}"
        );
    }
}

/// `PostgreSQL` stores U+0000 in neither `text` nor `jsonb`. A payload string,
/// key or query carrying one used to reach the statement and fail there as
/// `unknown: internal error`, losing the batch with the cause only in the
/// database server's log (Studio request #7). It is refused at admission now,
/// on every path a caller string takes to the store, and the refusal says
/// where the character is.
#[tokio::test]
async fn a_nul_is_refused_at_admission_and_named_where_it_is() {
    let harness = Harness::allowed();
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;

    let refused = |outcome: Result<_, DomainError>, case: &str, names: &str| match outcome {
        Err(DomainError::InvalidArgument { message }) => assert!(
            message.contains(names) && message.contains("U+0000"),
            "{case}: the refusal names `{names}`: {message}"
        ),
        Err(other) => panic!("{case}: expected an invalid-argument refusal, got {other}"),
        Ok(()) => panic!("{case}: a NUL must not be admitted"),
    };

    let mut nested = conformance::node("n1", "n1");
    nested.payload = Some(serde_json::json!({ "meta": { "tags": ["ok", "bad\u{0}byte"] } }));
    refused(
        harness
            .services
            .ingest(&ctx, conformance::batch(vec![nested], Vec::new()))
            .await
            .map(|_| ()),
        "a nested payload string",
        "node[0] payload/meta/tags/1",
    );

    let mut keyed = conformance::node("n2", "n2");
    keyed.payload = Some(serde_json::json!({ "we\u{0}ird": 1 }));
    refused(
        harness
            .services
            .ingest(&ctx, conformance::batch(vec![keyed], Vec::new()))
            .await
            .map(|_| ()),
        "a payload object key",
        "node[0] payload/we\\u0000ird",
    );

    refused(
        harness
            .services
            .ingest(
                &ctx,
                conformance::batch(vec![conformance::node("n\u{0}3", "n3")], Vec::new()),
            )
            .await
            .map(|_| ()),
        "a node key",
        "node[0] node_key",
    );

    refused(
        harness
            .services
            .search(
                &ctx,
                SearchRequest {
                    mode: SearchMode::Lexical,
                    query: Some("pass\u{0}word".to_owned()),
                    arm_limit: 10,
                    limit: 10,
                    type_patterns: Vec::new(),
                },
            )
            .await
            .map(|_| ()),
        "a search query",
        "query",
    );
}

/// The in-process client takes the registration options REST takes, so a
/// type registered before its consumer knew which paths it filters on can
/// declare them without being recreated (gears-rust #5021, #5529 item 1).
/// The same widened schema without the options is the conflict it always was.
#[tokio::test]
async fn the_local_client_declares_an_index_path_on_a_registered_type() {
    use graph_storage::domain::local_client::GraphStorageLocalClient;
    use graph_storage_sdk::GraphStorageClientV1;
    use graph_storage_sdk::models::TypeOutcome;

    let harness = Harness::allowed();
    let ctx = harness.ctx();
    let client = GraphStorageLocalClient::new(std::sync::Arc::clone(&harness.services));
    let mut types = conformance::ontology_batch();
    types.push(conformance::requirement_v1());
    client
        .register_types(&ctx, types)
        .await
        .expect("the ontology registers in-process");
    client
        .ingest(
            &ctx,
            conformance::batch(
                vec![
                    conformance::requirement("r0", "proposed"),
                    conformance::requirement("r1", "approved"),
                ],
                Vec::new(),
            ),
        )
        .await
        .expect("the requirements commit");

    let by_priority = || {
        conformance::projection(
            &[conformance::EVOLVING],
            "payload/priority eq 'normal'",
            &[("node_key", toolkit_odata::SortDir::Asc)],
        )
        .query
    };
    let patterns = [conformance::EVOLVING.to_owned()];
    client
        .project_nodes(&ctx, &patterns, by_priority())
        .await
        .expect_err("an undeclared path is refused before the update");

    let widened = || {
        conformance::requirement_revision(
            &conformance::requirement_properties(&["proposed", "approved"], false, false),
            &["key", "statement"],
            &["/payload/status", "/payload/priority"],
        )
    };
    let conflict = client
        .register_types(&ctx, vec![widened()])
        .await
        .expect_err("without options a changed schema is still a conflict");
    assert_eq!(
        conflict.status_code(),
        409,
        "the default stays a conflict: {conflict}"
    );

    let registered = client
        .register_types_with(&ctx, vec![widened()], conformance::update_options())
        .await
        .expect("declaring another index path is admitted in-process");
    let updated = registered
        .iter()
        .find(|item| item.record.type_id == conformance::EVOLVING)
        .expect("the type is reported");
    assert_eq!(updated.outcome, TypeOutcome::Updated);

    let page = client
        .project_nodes(&ctx, &patterns, by_priority())
        .await
        .expect("the newly declared path filters at once");
    assert_eq!(page.items.len(), 2, "both requirements match");

    // And the same filter has a total, in-process as over REST.
    let mut unordered = by_priority();
    unordered.order = toolkit_odata::ODataOrderBy(Vec::new());
    let counted = client
        .count_nodes(&ctx, &patterns, unordered)
        .await
        .expect("the count answers in-process");
    assert_eq!((counted.count, counted.capped), (2, false));
    client
        .count_nodes(&ctx, &patterns, by_priority())
        .await
        .expect_err("a count refuses an ordering it cannot apply");
}

// ---------------------------------------------------------------------------
// Edge reads: payloads on traversal, the edge listing
// ---------------------------------------------------------------------------

/// A star of `count` edges out of `edge-hub`, each with a payload naming its
/// far end and padded by `pad` bytes.
async fn seed_weighted_star(harness: &Harness, count: usize, pad: usize) {
    let ctx = harness.ctx();
    harness.seed_ontology(&ctx).await;
    let mut nodes = vec![conformance::node("edge-hub", "hub")];
    let mut edges = Vec::new();
    for i in 0..count {
        let far = format!("edge-far-{i}");
        nodes.push(conformance::node(&far, &far));
        edges.push(graph_storage_sdk::models::EdgeSpec {
            payload: Some(serde_json::json!({ "to": far, "pad": "p".repeat(pad) })),
            ..conformance::edge("edge-hub", &far)
        });
    }
    harness
        .services
        .ingest(&ctx, conformance::batch(nodes, edges))
        .await
        .expect("the star commits");
}

fn star_walk(include_edge_payload: bool) -> TraverseRequest {
    TraverseRequest {
        seeds: vec!["edge-hub".to_owned()],
        depth: 1,
        edge_type_patterns: Vec::new(),
        node_type_patterns: Vec::new(),
        max_nodes: Some(100),
        direction: None,
        edge_discriminators: Vec::new(),
        include_edge_payload,
    }
}

/// The payload rides on each traversed edge only when it was asked for, on
/// traversal and on neighborhood alike.
#[tokio::test]
async fn a_traversal_carries_edge_payloads_only_when_asked() {
    let harness = Harness::allowed();
    seed_weighted_star(&harness, 4, 0).await;
    let ctx = harness.ctx();

    let without = harness
        .services
        .traverse(&ctx, star_walk(false))
        .await
        .expect("the traversal answers");
    assert_eq!(without.edges.len(), 4);
    assert!(
        without.edges.iter().all(|edge| edge.payload.is_none()),
        "no payload unless asked: {:?}",
        without.edges
    );

    let with = harness
        .services
        .traverse(&ctx, star_walk(true))
        .await
        .expect("the traversal answers");
    assert_eq!(with.edges.len(), 4);
    for edge in &with.edges {
        assert_eq!(
            edge.payload.as_ref().and_then(|p| p.get("to")),
            Some(&serde_json::json!(edge.dst)),
            "each edge carries its own payload"
        );
    }

    let around = harness
        .services
        .neighborhood(
            &ctx,
            NeighborhoodRequest {
                root: "edge-hub".to_owned(),
                depth: 1,
                node_budget: None,
                include_phantoms: true,
                direction: None,
                include_edge_payload: true,
            },
        )
        .await
        .expect("the neighborhood answers");
    assert_eq!(around.edges.len(), 4);
    assert!(around.edges.iter().all(|edge| edge.payload.is_some()));
}

/// Edge payloads pay into the response budget: the same walk that fits
/// without them is cut, and says so, once they are carried.
#[tokio::test]
async fn edge_payloads_count_against_the_byte_budget() {
    let small = GraphStorageConfig {
        response_max_bytes: 4 * 1024,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), small);
    // Six edges of ~1.5 KiB payload each: 9 KiB of payload against a 4 KiB
    // budget that the nodes and bare edges fit inside.
    seed_weighted_star(&harness, 6, 1_500).await;
    let ctx = harness.ctx();

    let bare = harness
        .services
        .traverse(&ctx, star_walk(false))
        .await
        .expect("the traversal answers");
    assert_eq!((bare.edges.len(), bare.truncated), (6, None), "fits bare");

    let carried = harness
        .services
        .traverse(&ctx, star_walk(true))
        .await
        .expect("the traversal answers");
    assert!(
        carried.edges.len() < 6 && !carried.edges.is_empty(),
        "the budget cut the edges: {}",
        carried.edges.len()
    );
    assert_eq!(carried.truncated, Some(TruncationReason::ResponseBytes));
    assert_eq!(carried.nodes.len(), 7, "nodes come first and all fit");
}

fn hub_edges(limit: Option<u32>, cursor: Option<String>) -> NodeEdgesRequest {
    NodeEdgesRequest {
        node_key: "edge-hub".to_owned(),
        limit,
        cursor,
        ..NodeEdgesRequest::default()
    }
}

/// The listing pages through a hub with an opaque cursor, and the cursor
/// belongs to the listing that minted it.
#[tokio::test]
async fn a_hubs_edges_page_through_the_service_with_a_bound_cursor() {
    let harness = Harness::allowed();
    seed_weighted_star(&harness, 5, 0).await;
    let ctx = harness.ctx();

    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = harness
            .services
            .list_node_edges(&ctx, hub_edges(Some(2), cursor.take()))
            .await
            .expect("the page answers");
        pages += 1;
        seen.extend(page.items.into_iter().map(|edge| edge.dst));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(pages < 10, "the listing ends");
    }
    seen.sort();
    assert_eq!(pages, 3, "five edges, two a page");
    assert_eq!(
        seen,
        (0..5).map(|i| format!("edge-far-{i}")).collect::<Vec<_>>(),
        "every edge exactly once"
    );

    let first = harness
        .services
        .list_node_edges(&ctx, hub_edges(Some(2), None))
        .await
        .expect("the page answers");
    let minted = first.next_cursor.expect("more than one page");
    let elsewhere = harness
        .services
        .list_node_edges(
            &ctx,
            NodeEdgesRequest {
                direction: Some(graph_storage_sdk::models::Direction::Incoming),
                ..hub_edges(Some(2), Some(minted.clone()))
            },
        )
        .await;
    assert!(
        matches!(elsewhere, Err(DomainError::InvalidArgument { .. })),
        "a cursor replayed under another direction is refused: {elsewhere:?}"
    );
    let filtered = harness
        .services
        .list_node_edges(
            &ctx,
            NodeEdgesRequest {
                discriminators: vec!["x".to_owned()],
                ..hub_edges(Some(2), Some(minted))
            },
        )
        .await;
    assert!(
        matches!(filtered, Err(DomainError::InvalidArgument { .. })),
        "and under another filter: {filtered:?}"
    );
    let garbage = harness
        .services
        .list_node_edges(&ctx, hub_edges(Some(2), Some("not-a-cursor".to_owned())))
        .await;
    assert!(
        matches!(garbage, Err(DomainError::InvalidArgument { .. })),
        "{garbage:?}"
    );
}

/// The page size is bounded by `edge_list_max_page`, which is also the
/// default, and zero is not a page.
#[tokio::test]
async fn the_edge_listing_page_is_bounded_by_configuration() {
    let config = GraphStorageConfig {
        edge_list_max_page: 3,
        ..GraphStorageConfig::default()
    };
    let harness = Harness::configured(Arc::new(support::AllowInOwnTenant), config);
    seed_weighted_star(&harness, 5, 0).await;
    let ctx = harness.ctx();

    let default = harness
        .services
        .list_node_edges(&ctx, hub_edges(None, None))
        .await
        .expect("the default page answers");
    assert_eq!(default.items.len(), 3, "the default is the ceiling");
    assert!(default.next_cursor.is_some());

    for limit in [0, 4] {
        let refused = harness
            .services
            .list_node_edges(&ctx, hub_edges(Some(limit), None))
            .await;
        assert!(
            matches!(refused, Err(DomainError::LimitExceeded { .. })),
            "limit {limit}: {refused:?}"
        );
    }
}

/// The listing's filters are held to traversal's bounds: an over-long
/// pattern, more discriminators than the bound, and an empty discriminator
/// are refused before the store is asked.
#[tokio::test]
async fn the_edge_listing_admits_its_filters_as_traversal_does() {
    let harness = Harness::allowed();
    seed_weighted_star(&harness, 2, 0).await;
    let ctx = harness.ctx();
    let long = "p".repeat(GraphStorageConfig::default().identifier_max_bytes as usize + 1);
    let cases = [
        (
            "an over-long pattern",
            NodeEdgesRequest {
                edge_type_patterns: vec![long],
                ..hub_edges(None, None)
            },
        ),
        (
            "too many discriminators",
            NodeEdgesRequest {
                discriminators: (0..=graph_storage::domain::admission::EDGE_DISCRIMINATORS_MAX)
                    .map(|i| format!("d{i}"))
                    .collect(),
                ..hub_edges(None, None)
            },
        ),
        (
            "an empty discriminator",
            NodeEdgesRequest {
                discriminators: vec![String::new()],
                ..hub_edges(None, None)
            },
        ),
    ];
    for (what, request) in cases {
        let refused = harness.services.list_node_edges(&ctx, request).await;
        assert!(
            matches!(
                refused,
                Err(DomainError::LimitExceeded { .. } | DomainError::InvalidArgument { .. })
            ),
            "{what} is refused: {refused:?}"
        );
    }
}

/// A cursor carries the source epoch it was minted on; one from another
/// epoch -- a timeline a restore abandoned -- is refused as stale rather than
/// resumed at an id the restored store may have given to another edge.
#[tokio::test]
async fn an_edge_cursor_from_another_epoch_is_stale() {
    let harness = Harness::allowed();
    seed_weighted_star(&harness, 3, 0).await;
    let ctx = harness.ctx();
    let first = harness
        .services
        .list_node_edges(&ctx, hub_edges(Some(1), None))
        .await
        .expect("the page answers");
    let minted = first.next_cursor.expect("more than one page");
    let (epoch, rest) = minted.split_once('.').expect("an epoch first");
    let epoch: i64 = epoch.parse().expect("a number");
    assert_eq!(
        epoch, first.revision.source_epoch,
        "the epoch it was minted on"
    );
    let elsewhere = format!("{}.{rest}", epoch + 1);
    let refused = harness
        .services
        .list_node_edges(&ctx, hub_edges(Some(1), Some(elsewhere)))
        .await;
    assert!(
        matches!(refused, Err(DomainError::StaleCursor { .. })),
        "{refused:?}"
    );
    harness
        .services
        .list_node_edges(&ctx, hub_edges(Some(1), Some(minted)))
        .await
        .expect("the cursor from this epoch continues");
}

/// The edges among a set refuse such a cursor as well.
#[tokio::test]
async fn a_cursor_of_edges_among_nodes_from_another_epoch_is_stale() {
    let harness = Harness::allowed();
    seed_weighted_star(&harness, 3, 0).await;
    let ctx = harness.ctx();
    let page = |cursor| graph_storage_sdk::models::EdgesAmongRequest {
        limit: Some(1),
        cursor,
        ..among(&["edge-hub", "edge-far-0", "edge-far-1"])
    };
    let first = harness
        .services
        .list_edges_among(&ctx, page(None))
        .await
        .expect("the page answers");
    let minted = first.next_cursor.expect("more than one page");
    let (epoch, rest) = minted.split_once('.').expect("an epoch first");
    let epoch: i64 = epoch.parse().expect("a number");
    let refused = harness
        .services
        .list_edges_among(&ctx, page(Some(format!("{}.{rest}", epoch + 1))))
        .await;
    assert!(
        matches!(refused, Err(DomainError::StaleCursor { .. })),
        "{refused:?}"
    );
}

// ---------------------------------------------------------------------------
// Edges without nodes, and listings without payloads
// ---------------------------------------------------------------------------

/// `traverse_edges` answers exactly the edges `traverse` does -- under a node
/// filter, a node budget that stops short of nodes an edge already named, and
/// with payloads -- and hydrates nothing of its own. The second store keeps
/// the port's defaults, as one built before these reads would.
#[tokio::test]
async fn an_edges_only_walk_answers_the_edges_of_the_whole_one() {
    for defaults in [false, true] {
        let fake = Arc::new(graph_storage::infra::fake_store::FakeGraphStore::new());
        let store: Arc<dyn graph_storage_sdk::plugin_api::GraphStoreV1> = if defaults {
            Arc::new(support::without_node_types::StoreWithoutNodeTypes(
                Arc::clone(&fake),
            ))
        } else {
            Arc::clone(&fake) as _
        };
        let harness = Harness::configured_over_store(
            store,
            Arc::clone(&fake),
            Arc::new(support::AllowInOwnTenant),
            GraphStorageConfig::default(),
        );
        seed_weighted_star(&harness, 5, 0).await;
        let ctx = harness.ctx();
        // A second hop, and a phantom the node filter drops.
        harness
            .services
            .ingest(
                &ctx,
                conformance::batch(
                    vec![conformance::node("beyond", "beyond")],
                    vec![
                        conformance::edge("edge-far-0", "beyond"),
                        conformance::edge("edge-hub", "ghost"),
                    ],
                ),
            )
            .await
            .expect("the second hop commits");

        let whole = TraverseRequest {
            depth: 2,
            ..star_walk(false)
        };
        let cases = [
            ("whole", whole.clone(), 7, false),
            (
                "filtered",
                TraverseRequest {
                    node_type_patterns: vec![conformance::OWNED.to_owned()],
                    ..whole.clone()
                },
                6,
                true,
            ),
            (
                "cut by the node budget",
                TraverseRequest {
                    max_nodes: Some(3),
                    ..whole.clone()
                },
                2,
                true,
            ),
            (
                "with payloads",
                TraverseRequest {
                    include_edge_payload: true,
                    ..whole
                },
                7,
                false,
            ),
        ];
        for (what, request, expected, reads_nodes) in cases {
            let full = harness
                .services
                .traverse(&ctx, request.clone())
                .await
                .expect("the traversal answers");
            let before = fake.rows_hydrated();
            let edges = harness
                .services
                .traverse_edges(&ctx, request.clone())
                .await
                .expect("the edges-only traversal answers");
            let edges_only = fake.rows_hydrated() - before;
            assert_eq!(edges.edges.len(), expected, "{what}");
            assert_eq!(edges.edges, full.edges, "{what}");
            assert_eq!(edges.seeds, full.seeds, "{what}");
            assert_eq!(edges.truncated, full.truncated, "{what}");
            assert_eq!(edges.revision, full.revision, "{what}");

            // The test engine hydrates its own frontier, so the rows of a
            // full walk over the same engine are the baseline.
            let before = fake.rows_hydrated();
            harness
                .services
                .traverse(&ctx, request)
                .await
                .expect("the traversal answers");
            let hydrated = fake.rows_hydrated() - before;
            if !(defaults && reads_nodes) {
                assert_eq!(
                    hydrated - edges_only,
                    full.nodes.len() as u64,
                    "{what}: the nodes of the answer are what was not read"
                );
            }
        }
    }
}

fn among(keys: &[&str]) -> graph_storage_sdk::models::EdgesAmongRequest {
    graph_storage_sdk::models::EdgesAmongRequest {
        node_keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    }
}

/// The edges among a set are paged to the end, each once, and a cursor
/// continues only the listing that minted it -- the set in any order, the
/// payload toggle either way.
#[tokio::test]
async fn the_edges_among_a_set_are_paged_and_their_cursor_is_bound() {
    use graph_storage_sdk::models::EdgesAmongRequest;

    let harness = Harness::allowed();
    seed_weighted_star(&harness, 5, 0).await;
    let ctx = harness.ctx();
    let keys = [
        "edge-hub",
        "edge-far-0",
        "edge-far-1",
        "edge-far-2",
        "nobody",
    ];

    let first = harness
        .services
        .list_edges_among(
            &ctx,
            EdgesAmongRequest {
                limit: Some(2),
                ..among(&keys)
            },
        )
        .await
        .expect("the first page answers");
    assert_eq!(first.items.len(), 2);
    assert!(first.items.iter().all(|edge| edge.payload.is_none()));
    let cursor = first.next_cursor.expect("a third edge is left");

    let mut reversed = keys;
    reversed.reverse();
    let second = harness
        .services
        .list_edges_among(
            &ctx,
            EdgesAmongRequest {
                limit: Some(2),
                cursor: Some(cursor.clone()),
                include_edge_payload: true,
                ..among(&reversed)
            },
        )
        .await
        .expect("the second page answers");
    assert_eq!(second.next_cursor, None, "the listing is complete");
    let mut far: Vec<&str> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|edge| edge.dst.as_str())
        .collect();
    far.sort_unstable();
    assert_eq!(far, ["edge-far-0", "edge-far-1", "edge-far-2"]);
    assert_eq!(
        second.items[0].payload.as_ref().map(|p| p["to"].clone()),
        Some(serde_json::json!(second.items[0].dst)),
        "the payload was asked for"
    );

    for (what, request) in [
        ("another set", among(&["edge-hub", "edge-far-0"])),
        (
            "another edge type",
            EdgesAmongRequest {
                edge_type_patterns: vec![conformance::LINK.to_owned()],
                ..among(&keys)
            },
        ),
        (
            "another discriminator",
            EdgesAmongRequest {
                discriminators: vec!["d".to_owned()],
                ..among(&keys)
            },
        ),
    ] {
        let refused = harness
            .services
            .list_edges_among(
                &ctx,
                EdgesAmongRequest {
                    cursor: Some(cursor.clone()),
                    ..request
                },
            )
            .await;
        assert!(
            matches!(refused, Err(DomainError::InvalidArgument { .. })),
            "{what}: {refused:?}"
        );
    }
}

/// A page that reaches `response_max_bytes` ends there and its cursor
/// continues after the last edge it carries: nothing is lost or refused.
#[tokio::test]
async fn a_page_of_edges_cut_by_the_response_budget_is_continued() {
    use graph_storage_sdk::models::EdgesAmongRequest;

    let harness = Harness::configured(
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig {
            item_max_bytes: 2 * 1024,
            response_max_bytes: 4 * 1024,
            ..GraphStorageConfig::default()
        },
    );
    seed_weighted_star(&harness, 5, 1_500).await;
    let ctx = harness.ctx();
    let mut request = EdgesAmongRequest {
        include_edge_payload: true,
        ..among(&[
            "edge-hub",
            "edge-far-0",
            "edge-far-1",
            "edge-far-2",
            "edge-far-3",
            "edge-far-4",
        ])
    };
    let mut pages = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let page = harness
            .services
            .list_edges_among(&ctx, request.clone())
            .await
            .expect("the page answers");
        pages.push(page.items.len());
        for edge in page.items {
            assert!(seen.insert(edge.edge_key), "an edge came back twice");
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        request.cursor = Some(cursor);
    }
    assert_eq!(pages, [2, 2, 1], "two payloads of 1.5 KiB fit in 4 KiB");
    assert_eq!(seen.len(), 5);
}

/// The set is held to `node_batch_max` and the page to
/// `edges_among_max_page`, which is also the default.
#[tokio::test]
async fn the_edges_among_a_set_are_bounded_by_configuration() {
    use graph_storage_sdk::models::EdgesAmongRequest;

    let harness = Harness::configured(
        Arc::new(support::AllowInOwnTenant),
        GraphStorageConfig {
            node_batch_max: 4,
            edges_among_max_page: 2,
            ..GraphStorageConfig::default()
        },
    );
    seed_weighted_star(&harness, 4, 0).await;
    let ctx = harness.ctx();
    let four = ["edge-hub", "edge-far-0", "edge-far-1", "edge-far-2"];
    let default = harness
        .services
        .list_edges_among(&ctx, among(&four))
        .await
        .expect("the default page answers");
    assert_eq!(default.items.len(), 2, "the default is the ceiling");
    assert!(default.next_cursor.is_some());

    for (what, request) in [
        ("five keys", among(&["a", "b", "c", "d", "e"])),
        (
            "an empty page",
            EdgesAmongRequest {
                limit: Some(0),
                ..among(&four)
            },
        ),
        (
            "a page past the ceiling",
            EdgesAmongRequest {
                limit: Some(3),
                ..among(&four)
            },
        ),
    ] {
        let refused = harness.services.list_edges_among(&ctx, request).await;
        assert!(
            matches!(refused, Err(DomainError::LimitExceeded { .. })),
            "{what}: {refused:?}"
        );
    }
}
