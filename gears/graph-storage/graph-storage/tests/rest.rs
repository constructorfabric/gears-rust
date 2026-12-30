#![allow(clippy::expect_used, clippy::unwrap_used)]

//! The REST surface, through the router the gear actually registers.
//!
//! The route test in `api::rest::routes` asserts that every operation
//! registers its schemas; nothing asserted that a request reaching one comes
//! back as the documented document. These cases send real HTTP through the
//! real router -- the handlers, the DTO conversions and the canonical error
//! mapping included -- with the platform's authentication layer stood in for
//! by an injected `SecurityContext`, which is what that layer produces.

#[allow(dead_code)]
mod conformance;
mod support;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use graph_storage::api::rest::routes::register_routes;
use support::Harness;
use tower::ServiceExt;

/// Registers nothing: what is under test here is the traffic, not the
/// schemas (`every_route_registers_its_schemas` covers those).
struct NoopRegistry;

impl toolkit::api::OpenApiRegistry for NoopRegistry {
    fn register_operation(&self, _spec: &toolkit::api::OperationSpec) {}

    fn ensure_schema_raw(
        &self,
        name: &str,
        _schemas: Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) -> String {
        name.to_owned()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

const BASE: &str = "/graph-storage/v1";

struct Stand {
    router: Router,
    harness: Harness,
}

impl Stand {
    fn new(harness: Harness) -> Self {
        let router = register_routes(Router::new(), &NoopRegistry, Arc::clone(&harness.services))
            // What the platform's authentication middleware would have put
            // there. Injected rather than mocked at the transport level: the
            // handlers take it as an extension, and that is the seam.
            .layer(axum::Extension(harness.ctx()));
        Self { router, harness }
    }

    async fn call(&self, request: Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("the body reads");
        let body = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
        };
        (status, body)
    }

    async fn get(&self, path: &str) -> (StatusCode, serde_json::Value) {
        self.call(
            Request::builder()
                .uri(format!("{BASE}{path}"))
                .body(Body::empty())
                .expect("a valid request"),
        )
        .await
    }

    async fn post(&self, path: &str, body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
        self.call(
            Request::builder()
                .method("POST")
                .uri(format!("{BASE}{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("a valid request"),
        )
        .await
    }

    async fn delete(&self, path: &str) -> (StatusCode, serde_json::Value) {
        self.call(
            Request::builder()
                .method("DELETE")
                .uri(format!("{BASE}{path}"))
                .body(Body::empty())
                .expect("a valid request"),
        )
        .await
    }
}

/// Register the ontology over HTTP, which is also the first assertion: the
/// gear's own base types go in through the same endpoint a producer uses.
async fn seed(stand: &Stand) {
    let types: Vec<serde_json::Value> = conformance::ontology_batch()
        .into_iter()
        .map(|registration| {
            serde_json::json!({
                "type_id": registration.type_id,
                "schema": registration.schema,
            })
        })
        .collect();
    let (status, body) = stand
        .post("/types", &serde_json::json!({ "types": types }))
        .await;
    assert_eq!(status, StatusCode::OK, "registration failed: {body}");
}

fn ingest_body() -> serde_json::Value {
    serde_json::json!({
        "nodes": [
            {"node_key": "rest-a", "type_id": conformance::OWNED, "name": "findable alpha"},
            {"node_key": "rest-b", "type_id": conformance::OWNED, "name": "findable beta"}
        ],
        "edges": [
            {"type_id": conformance::LINK, "src_node_key": "rest-a", "dst_node_key": "rest-b"}
        ]
    })
}

/// The byte bounds are the domain's, so REST answers them the same way the
/// in-process client does.
///
/// Worth asserting at this level rather than inferring it: the finding that
/// prompted these bounds pointed out that a gateway body cap, wherever one
/// exists, is not the gear's admission -- and a `ClientHub` caller has no
/// gateway in front of it at all. Both paths reach the same check because it
/// lives below both, and this is where that stops being a claim.
#[tokio::test]
async fn an_oversized_batch_is_refused_over_rest_with_the_bound_named() {
    let small = graph_storage::config::GraphStorageConfig {
        ingest_max_bytes: 16 * 1024,
        ..graph_storage::config::GraphStorageConfig::default()
    };
    let stand = Stand::new(Harness::configured(
        std::sync::Arc::new(support::AllowInOwnTenant),
        small,
    ));
    seed(&stand).await;

    let filler = "x".repeat(2 * 1024);
    let nodes: Vec<serde_json::Value> = (0..32)
        .map(|index| {
            serde_json::json!({
                "node_key": format!("rest-fat-{index}"),
                "type_id": conformance::OWNED,
                "payload": { "note": filler },
            })
        })
        .collect();

    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({ "nodes": nodes, "edges": [] }),
        )
        .await;
    // `out_of_range`, not a server error and not a validation error: a value
    // outside a documented hard range is something backoff can never make
    // valid, which is the distinction the error model draws.
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an over-budget batch is a limit refusal: {body}"
    );
    assert_eq!(
        body["context"]["field_violations"][0]["reason"], "LIMIT_EXCEEDED",
        "{body}"
    );
    assert!(
        body.to_string().contains("ingest_max_bytes"),
        "the refusal names the bound it hit: {body}"
    );
}

#[tokio::test]
async fn the_batch_read_answers_found_missing_and_unread() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, batch) = stand
        .post(
            "/nodes:batchGet",
            &serde_json::json!({ "node_keys": ["rest-b", "nobody", "rest-a"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    let found: Vec<&str> = batch["nodes"]
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|n| n["node_key"].as_str())
        .collect();
    assert_eq!(found, vec!["rest-b", "rest-a"], "{batch}");
    assert_eq!(batch["missing"], serde_json::json!(["nobody"]), "{batch}");
    assert_eq!(batch["unread"], serde_json::json!([]), "{batch}");
}

#[tokio::test]
async fn the_write_and_read_endpoints_answer_the_documented_documents() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;

    let (status, body) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["counts"]["nodes_inserted"], 2, "{body}");
    assert_eq!(body["counts"]["edges_inserted"], 1, "{body}");

    // Node read: payload, adjacency and the envelope, in one document.
    let (status, node) = stand.get("/nodes/rest-a").await;
    assert_eq!(status, StatusCode::OK, "{node}");
    assert_eq!(node["node_key"], "rest-a");
    assert_eq!(
        node["adjacency"].as_array().map(Vec::len),
        Some(1),
        "{node}"
    );
    assert_eq!(node["envelope"]["key"], "rest-a", "{node}");
    assert!(
        node["envelope"]["graph_revision"]["revision"].as_i64() > Some(0),
        "the envelope carries the observed revision: {node}"
    );

    // Edge read, addressed by the key the node read handed out.
    let edge_key = node["adjacency"][0]["edge_key"]
        .as_str()
        .expect("the adjacency entry names its edge")
        .to_owned();
    let (status, edge) = stand.get(&format!("/edges/{edge_key}")).await;
    assert_eq!(status, StatusCode::OK, "{edge}");
    assert_eq!(edge["src"], "rest-a");
    assert_eq!(edge["dst"], "rest-b");
    assert_eq!(edge["envelope"]["key"], edge_key, "{edge}");

    // Projection.
    let (status, page) = stand.get("/nodes?limit=10").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().map(Vec::len), Some(2), "{page}");

    // Search.
    let (status, hits) = stand
        .post(
            "/search",
            &serde_json::json!({"mode": "lexical", "query": "findable", "limit": 10}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{hits}");
    assert_eq!(hits["hits"].as_array().map(Vec::len), Some(2), "{hits}");

    // Traversal and neighborhood.
    let (status, walked) = stand
        .post(
            "/graph/traverse",
            &serde_json::json!({"seeds": ["rest-a"], "depth": 1}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{walked}");
    assert_eq!(
        walked["nodes"].as_array().map(Vec::len),
        Some(2),
        "{walked}"
    );

    let (status, around) = stand
        .post(
            "/graph/neighborhood",
            &serde_json::json!({"root": "rest-a", "depth": 1}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{around}");

    // Ontology reads.
    let (status, types) = stand.get("/types").await;
    assert_eq!(status, StatusCode::OK, "{types}");
    let (status, one) = stand.get(&format!("/types/{}", conformance::OWNED)).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["type_id"], conformance::OWNED);

    // Deletes, and the tombstone the next read observes.
    let (status, deleted) = stand.delete("/nodes/rest-a").await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["tombstoned_nodes"], 1, "{deleted}");
    let (status, _) = stand.get("/nodes/rest-a").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a tombstoned node is gone");
}

#[tokio::test]
async fn readiness_is_reachable_without_a_caller_and_names_its_components() {
    let stand = Stand::new(Harness::allowed());
    let (status, body) = stand.get("/health/ready").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE,
        "readiness answers one way or the other, got {status}: {body}"
    );
    assert!(
        body["components"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "the matrix's rows are on the answer: {body}"
    );
}

#[tokio::test]
async fn the_namespace_endpoints_list_and_transfer() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;

    let (status, listed) = stand.get("/source-namespaces").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["items"].as_array().map(Vec::len), Some(0));

    let (status, moved) = stand
        .post(
            "/source-namespaces/mirror/owner",
            &serde_json::json!({"owner_principal": "mirror-gear"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["owner_principal"], "mirror-gear");

    let (_, listed) = stand.get("/source-namespaces").await;
    assert_eq!(
        listed["items"].as_array().map(Vec::len),
        Some(1),
        "{listed}"
    );
}

#[tokio::test]
async fn a_dry_run_compatibility_check_answers_without_writing() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;

    let changed = serde_json::json!({
        "type_id": conformance::OWNED,
        "schema": {
            "$id": format!("gts://{}", conformance::OWNED),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": {
                "full_text_search": ["/name"],
                "vector_search": ["/payload/summary"]
            },
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
                { "type": "object", "properties": {
                    "payload": { "type": "object", "properties": {
                        "summary": { "type": "string" }
                    }}
                }}
            ]
        }
    });
    let (status, verdicts) = stand
        .post(
            "/types/compatibility",
            &serde_json::json!({ "types": [changed] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{verdicts}");
    let verdict = verdicts["items"]
        .as_array()
        .and_then(|rows| rows.first().cloned())
        .expect("one verdict per submitted type");
    assert!(
        verdict["change"].is_object(),
        "the verdict says what the change is: {verdict}"
    );
}

#[tokio::test]
async fn a_refusal_comes_back_as_a_problem_document_with_its_reason() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;

    // A bound, refused rather than clamped: `out_of_range`.
    let over = stand.harness.services.config().node_read_max_adjacency + 1;
    let (status, problem) = stand
        .get(&format!("/nodes/rest-a?adjacency_limit={over}"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert!(
        problem["detail"].is_string() || problem["title"].is_string(),
        "the refusal is an RFC-9457 problem document: {problem}"
    );

    // A search mode that needs text and was given none: an argument error,
    // which is a different reason from a breached bound.
    let (status, problem) = stand
        .post("/search", &serde_json::json!({"mode": "hybrid"}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");

    // An unknown node: absent, never "denied", so an unauthorized key and a
    // nonexistent one are indistinguishable from outside.
    let (status, _) = stand.get("/nodes/never-existed").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A denied caller gets the *absent* answer, not a forbidden one.
///
/// That is the documented posture and not an accident of mapping: telling a
/// caller "you may not see this" confirms the thing exists, so denied and
/// nonexistent answer identically (DESIGN, anti-enumeration). The case pins
/// it because the obvious "fix" is to return 403 and it would be a leak.
#[tokio::test]
async fn a_denied_caller_cannot_tell_denial_from_absence() {
    let stand = Stand::new(Harness::denied());
    for (status, body) in [
        stand.post("/ingest", &ingest_body()).await,
        stand.get("/nodes/rest-a").await,
        stand.get("/nodes").await,
    ] {
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
}

#[tokio::test]
async fn the_remaining_endpoints_answer_too() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, _) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK);

    // The revision surface.
    let (status, revision) = stand.get("/revision").await;
    assert_eq!(status, StatusCode::OK, "{revision}");
    assert!(revision["revision"].as_i64() > Some(0), "{revision}");

    // Delete one edge, leaving both its endpoints.
    let (_, node) = stand.get("/nodes/rest-a").await;
    let edge_key = node["adjacency"][0]["edge_key"]
        .as_str()
        .expect("the edge key")
        .to_owned();
    // A condition the edge does not meet refuses, and one it cannot have is
    // not a condition.
    let (status, stale) = stand
        .delete(&format!("/edges/{edge_key}?expected_version=7"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert!(stale.to_string().contains("VERSION_MISMATCH"), "{stale}");
    let (status, zero) = stand
        .delete(&format!("/edges/{edge_key}?expected_version=0"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{zero}");

    let (status, deleted) = stand
        .delete(&format!("/edges/{edge_key}?expected_version=1"))
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["tombstoned_edges"], 1, "{deleted}");
    let (status, _) = stand.get("/nodes/rest-b").await;
    assert_eq!(status, StatusCode::OK, "the endpoints outlive the edge");

    // Types, narrowed by kind, and one type by identifier.
    let (status, page) = stand.get("/types?kind=node").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page["items"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|row| row["kind"] == "node")),
        "the filter is applied, not ignored: {page}"
    );

    // A kind the server does not know is refused by name, never quietly
    // read as one it does: a catalog filtered by the wrong kind answers
    // confidently with the wrong rows, and the caller cannot tell.
    for unknown in ["nodes", "Node", "relation", ""] {
        let (status, refused) = stand.get(&format!("/types?kind={unknown}")).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "`{unknown}` is not a type kind: {refused}"
        );
        assert!(
            refused.to_string().contains(unknown) || unknown.is_empty(),
            "the refusal names the value it was given: {refused}"
        );
    }
}

/// Registering a changed schema under a registered identifier: refused by
/// default, admitted with `on_existing: update` when it is backward
/// compatible. The two calls differ only in the option, which is the point.
#[tokio::test]
async fn an_existing_identifier_is_a_conflict_by_default_and_updatable_on_request() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;

    let widened = serde_json::json!({
        "type_id": conformance::OWNED,
        "schema": {
            "$id": format!("gts://{}", conformance::OWNED),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "x-gts-traits": {
                "full_text_search": ["/name"],
                "vector_search": ["/payload/summary"]
            },
            "type": "object",
            "allOf": [
                { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
                { "type": "object", "properties": {
                    "payload": { "type": "object", "properties": {
                        "summary": { "type": "string" }
                    }}
                }}
            ]
        }
    });

    let (status, refused) = stand
        .post("/types", &serde_json::json!({ "types": [widened] }))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a different schema under a registered identifier is a conflict: {refused}"
    );

    // `update` alone is not enough either, and for a reason worth pinning:
    // the payload is an open model, so declaring `summary` *narrows* what it
    // accepts (gts section 4.4) and the schemas cannot prove the change safe.
    // What admits it is `revalidate` -- a claim about the stored rows, made
    // by reading them.
    let (status, still_refused) = stand
        .post(
            "/types",
            &serde_json::json!({
                "types": [widened],
                "options": { "on_existing": "update" }
            }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an open model cannot prove this one: {still_refused}"
    );

    let (status, updated) = stand
        .post(
            "/types",
            &serde_json::json!({
                "types": [widened],
                "options": { "on_existing": "update", "revalidate": true }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated[0]["outcome"], "updated", "{updated}");
    assert_eq!(
        updated[0]["admission_basis"], "data_backed",
        "the answer says on what ground it was admitted: {updated}"
    );
    assert_eq!(
        updated[0]["rows_validated"], 0,
        "and how many rows that ground rests on: {updated}"
    );
}

/// The read-surface fields the domain-model query needs (gears-rust #5239,
/// #5240, #5529) reach the wire: a direction and a discriminator filter on the
/// walk, the discriminator on every edge reference, and the node's version in
/// its envelope.
#[tokio::test]
async fn a_walk_takes_a_direction_and_discriminators_and_reads_name_them() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [
                    {"node_key": "dir-a", "type_id": conformance::OWNED},
                    {"node_key": "dir-b", "type_id": conformance::OWNED}
                ],
                "edges": [
                    {"type_id": conformance::LINK, "src_node_key": "dir-a",
                     "dst_node_key": "dir-b", "discriminator": "uses"},
                    {"type_id": conformance::LINK, "src_node_key": "dir-a",
                     "dst_node_key": "dir-b", "discriminator": "advances"}
                ]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let walk = |direction: &str, discriminators: &[&str]| {
        serde_json::json!({
            "seeds": ["dir-b"], "depth": 1,
            "direction": direction, "edge_discriminators": discriminators
        })
    };
    let (status, outgoing) = stand.post("/graph/traverse", &walk("outgoing", &[])).await;
    assert_eq!(status, StatusCode::OK, "{outgoing}");
    assert_eq!(
        outgoing["edges"].as_array().map(Vec::len),
        Some(0),
        "{outgoing}"
    );

    let (status, incoming) = stand
        .post("/graph/traverse", &walk("incoming", &["uses"]))
        .await;
    assert_eq!(status, StatusCode::OK, "{incoming}");
    assert_eq!(
        incoming["edges"].as_array().map(Vec::len),
        Some(1),
        "{incoming}"
    );
    assert_eq!(incoming["edges"][0]["discriminator"], "uses", "{incoming}");
    assert_eq!(incoming["edges"][0]["src"], "dir-a", "{incoming}");

    let (status, around) = stand
        .post(
            "/graph/neighborhood",
            &serde_json::json!({"root": "dir-b", "depth": 1, "direction": "outgoing"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{around}");
    assert_eq!(
        around["nodes"].as_array().map(Vec::len),
        Some(1),
        "only the root: {around}"
    );

    let (status, problem) = stand.post("/graph/traverse", &walk("sideways", &[])).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown direction is refused: {problem}"
    );

    let (status, node) = stand.get("/nodes/dir-a").await;
    assert_eq!(status, StatusCode::OK, "{node}");
    assert_eq!(node["envelope"]["version"], 1, "{node}");
    let mut named: Vec<&str> = node["adjacency"]
        .as_array()
        .expect("adjacency is a list")
        .iter()
        .filter_map(|entry| entry["discriminator"].as_str())
        .collect();
    named.sort_unstable();
    assert_eq!(named, vec!["advances", "uses"], "{node}");

    let edge_key = node["adjacency"][0]["edge_key"]
        .as_str()
        .expect("an edge key");
    let (status, edge) = stand.get(&format!("/edges/{edge_key}")).await;
    assert_eq!(status, StatusCode::OK, "{edge}");
    assert_eq!(
        edge["envelope"]["version"], 1,
        "an edge's envelope carries its own version: {edge}"
    );
}

/// An empty discriminator is no discriminator: the edge key already hashed
/// the two alike, and now the edge reads back with none, whichever form came
/// first. A filter value `""` could then match nothing, so it is refused.
#[tokio::test]
async fn an_empty_discriminator_is_stored_as_none_and_refused_as_a_filter() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let edge = |discriminator: Option<&str>| {
        let mut edge = serde_json::json!({
            "type_id": conformance::LINK, "src_node_key": "empty-a", "dst_node_key": "empty-b"
        });
        if let Some(value) = discriminator {
            edge["discriminator"] = serde_json::json!(value);
        }
        edge
    };
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [
                    {"node_key": "empty-a", "type_id": conformance::OWNED},
                    {"node_key": "empty-b", "type_id": conformance::OWNED}
                ],
                "edges": [edge(Some(""))]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = stand
        .post("/ingest", &serde_json::json!({"edges": [edge(None)]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, node) = stand.get("/nodes/empty-a").await;
    assert_eq!(status, StatusCode::OK, "{node}");
    let adjacency = node["adjacency"].as_array().expect("adjacency is a list");
    assert_eq!(adjacency.len(), 1, "one identity, one edge: {node}");
    assert!(
        adjacency[0]["discriminator"].is_null(),
        "read back with none: {node}"
    );

    let (status, problem) = stand
        .post(
            "/graph/traverse",
            &serde_json::json!({"seeds": ["empty-a"], "depth": 1, "edge_discriminators": [""]}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an empty filter value is refused: {problem}"
    );
}

/// `GET /nodes:count` answers the listing's total, and refuses the options a
/// count has no use for rather than ignoring them (#5108 point 1, #5529
/// item 2).
#[tokio::test]
async fn a_listing_has_a_count_beside_it() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, counted) = stand.get("/nodes:count").await;
    assert_eq!(status, StatusCode::OK, "{counted}");
    assert_eq!(counted["count"], 2, "{counted}");
    assert_eq!(counted["capped"], false, "{counted}");
    assert!(
        counted["revision"]["revision"].as_i64() > Some(0),
        "{counted}"
    );

    let (status, problem) = stand.get("/nodes:count?$orderby=node_key").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a count has no order: {problem}"
    );
    let (status, problem) = stand.get("/nodes:count?limit=5").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "nor a page size: {problem}"
    );
}

/// The count is a custom method, not a path segment, so no node key loses
/// its path to it: a node keyed `count` is read and deleted at
/// `/nodes/count` like any other. A static `/nodes/count` route took the
/// whole path, every method included -- a `DELETE` answered 405 and never
/// reached the node.
#[tokio::test]
async fn a_node_keyed_count_is_read_and_deleted_by_its_path() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let body = serde_json::json!({
        "nodes": [{"node_key": "count", "type_id": conformance::OWNED, "name": "keyed count"}]
    });
    let (status, answer) = stand.post("/ingest", &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let (status, node) = stand.get("/nodes/count").await;
    assert_eq!(status, StatusCode::OK, "{node}");
    assert_eq!(node["node_key"], "count", "{node}");

    let (status, answer) = stand.delete("/nodes/count").await;
    assert!(status.is_success(), "{status}: {answer}");
    let (status, gone) = stand.get("/nodes/count").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
}

/// Purge over REST: `only_tombstoned` answers `409` for a live node and
/// purges it once soft-deleted; a purge answers `204` with no body.
#[tokio::test]
async fn a_purge_of_tombstones_only_is_refused_for_a_live_node_over_rest() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [{"node_key": "rest-purged", "type_id": conformance::OWNED}]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, problem) = stand
        .delete("/nodes/rest-purged?mode=purge&only_tombstoned=true")
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "a live node: {problem}");
    let (status, _) = stand.get("/nodes/rest-purged").await;
    assert_eq!(status, StatusCode::OK, "and it is still there");

    let (status, body) = stand.delete("/nodes/rest-purged").await;
    assert_eq!(status, StatusCode::OK, "soft delete: {body}");
    let (status, body) = stand
        .delete("/nodes/rest-purged?mode=purge&only_tombstoned=true")
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [{"node_key": "rest-purged", "type_id": conformance::OWNED}]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the key is free again: {body}");

    // Bound to a creation instant: another instant is refused, this one
    // purges.
    let (status, node) = stand.get("/nodes/rest-purged").await;
    assert_eq!(status, StatusCode::OK, "{node}");
    let created_at = node["envelope"]["created_at"]
        .as_str()
        .expect("the envelope names its creation")
        .to_owned();
    let (status, problem) = stand
        .delete("/nodes/rest-purged?mode=purge&expected_created_at=2000-01-01T00:00:00Z")
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "another instant: {problem}");
    let (status, body) = stand
        .delete(&format!(
            "/nodes/rest-purged?mode=purge&expected_created_at={}",
            created_at.replace('+', "%2B")
        ))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "its own instant: {body}");
}

/// A purge precondition on a soft delete is refused, not ignored: the caller
/// that sent it meant to bind the delete to one node, and a soft delete would
/// have taken whichever node holds the key.
#[tokio::test]
async fn a_purge_precondition_without_mode_purge_is_refused() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [{"node_key": "rest-soft", "type_id": conformance::OWNED}]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for query in [
        "only_tombstoned=true",
        "expected_created_at=2026-11-01T10:00:00Z",
        "mode=soft&only_tombstoned=true",
    ] {
        let (status, problem) = stand.delete(&format!("/nodes/rest-soft?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {problem}");
    }
    let (status, node) = stand.get("/nodes/rest-soft").await;
    assert_eq!(status, StatusCode::OK, "the node is still live: {node}");
    let (status, problem) = stand.delete("/nodes/rest-soft?mode=sideways").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown mode: {problem}"
    );
}

/// A node's edges over REST: repeated filter keys are honoured, the cursor
/// continues the listing, an unknown option is refused rather than ignored,
/// and a traversal returns edge payloads only when asked.
#[tokio::test]
async fn a_nodes_edges_are_listed_over_rest_and_a_walk_can_carry_their_payloads() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand
        .post(
            "/ingest",
            &serde_json::json!({
                "nodes": [
                    {"node_key": "le-hub", "type_id": conformance::OWNED},
                    {"node_key": "le-a", "type_id": conformance::OWNED},
                    {"node_key": "le-b", "type_id": conformance::OWNED},
                    {"node_key": "le-c", "type_id": conformance::OWNED}
                ],
                "edges": [
                    {"type_id": conformance::LINK, "src_node_key": "le-hub",
                     "dst_node_key": "le-a", "discriminator": "uses",
                     "payload": {"weight": 1}},
                    {"type_id": conformance::LINK, "src_node_key": "le-hub",
                     "dst_node_key": "le-b", "discriminator": "advances",
                     "payload": {"weight": 2}},
                    {"type_id": conformance::LINK, "src_node_key": "le-hub",
                     "dst_node_key": "le-c", "discriminator": "blocks",
                     "payload": {"weight": 3}}
                ]
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, both) = stand
        .get("/nodes/le-hub/edges?discriminator=uses&discriminator=blocks")
        .await;
    assert_eq!(status, StatusCode::OK, "{both}");
    let mut weights: Vec<i64> = both["items"]
        .as_array()
        .expect("items is a list")
        .iter()
        .filter_map(|edge| edge["payload"]["weight"].as_i64())
        .collect();
    weights.sort_unstable();
    assert_eq!(weights, vec![1, 3], "both repeated values apply: {both}");
    assert!(both["next_cursor"].is_null(), "{both}");
    assert!(both["items"][0]["envelope"].is_object(), "{both}");

    let (status, first) = stand.get("/nodes/le-hub/edges?limit=2").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["items"].as_array().map(Vec::len), Some(2), "{first}");
    let cursor = first["next_cursor"].as_str().expect("a second page");
    let (status, second) = stand
        .get(&format!("/nodes/le-hub/edges?limit=2&cursor={cursor}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        second["items"].as_array().map(Vec::len),
        Some(1),
        "{second}"
    );
    assert!(second["next_cursor"].is_null(), "{second}");

    let (status, problem) = stand.get("/nodes/le-hub/edges?sort=weight").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown option is refused: {problem}"
    );
    let (status, missing) = stand.get("/nodes/le-nobody/edges").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");

    let walk = |include: bool| {
        serde_json::json!({
            "seeds": ["le-hub"], "depth": 1, "include_edge_payload": include
        })
    };
    let (status, bare) = stand.post("/graph/traverse", &walk(false)).await;
    assert_eq!(status, StatusCode::OK, "{bare}");
    assert!(
        bare["edges"][0].get("payload").is_none(),
        "no payload member unless asked: {bare}"
    );
    let (status, carried) = stand.post("/graph/traverse", &walk(true)).await;
    assert_eq!(status, StatusCode::OK, "{carried}");
    assert!(
        carried["edges"]
            .as_array()
            .expect("edges is a list")
            .iter()
            .all(|edge| edge["payload"]["weight"].is_i64()),
        "{carried}"
    );
}

/// The two edge reads over REST: a walk's edges with no nodes in the answer,
/// and the edges among a set with the cursor on the page.
#[tokio::test]
async fn the_edge_reads_answer_edges_and_no_nodes() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, walked) = stand
        .post(
            "/graph/traverse:edges",
            &serde_json::json!({ "seeds": ["rest-a"], "depth": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{walked}");
    assert_eq!(walked["edges"][0]["dst"], "rest-b", "{walked}");
    assert_eq!(walked["seeds"], serde_json::json!(["rest-a"]), "{walked}");
    assert!(walked.get("nodes").is_none(), "{walked}");

    let (status, among) = stand
        .post(
            "/graph/edges:among",
            &serde_json::json!({ "node_keys": ["rest-a", "rest-b", "nobody"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{among}");
    assert_eq!(among["items"].as_array().map(Vec::len), Some(1), "{among}");
    assert_eq!(among["items"][0]["src"], "rest-a", "{among}");
    assert!(among["next_cursor"].is_null(), "{among}");
}

/// `$select` narrows the rows of the listing. It was accepted, documented and
/// ignored.
#[tokio::test]
async fn select_narrows_the_rows_of_the_projection() {
    let stand = Stand::new(Harness::allowed());
    seed(&stand).await;
    let (status, body) = stand.post("/ingest", &ingest_body()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, page) = stand.get("/nodes?$select=node_key,name").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let mut fields: Vec<&str> = page["items"][0]
        .as_object()
        .expect("a row")
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["name", "node_key"], "{page}");
    assert!(page["page_info"].is_object(), "{page}");

    // A name the row does not have would answer with empty rows.
    for unknown in ["payload/severity", "created_at", "node_key,nmae", "name.x"] {
        let (status, refused) = stand.get(&format!("/nodes?$select={unknown}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{unknown}: {refused}");
        assert!(
            refused.to_string().contains("SCHEMA_VIOLATION"),
            "{unknown}: {refused}"
        );
    }
    for known in ["Payload.weight", "envelope.key,type_id"] {
        let (status, page) = stand.get(&format!("/nodes?$select={known}")).await;
        assert_eq!(status, StatusCode::OK, "{known}: {page}");
    }
}
