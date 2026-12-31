# Technical Design — Graph Storage

<!-- toc -->

- [1. Architecture Overview](#1-architecture-overview)
  - [1.1 Architectural Vision](#11-architectural-vision)
  - [1.2 Architecture Drivers](#12-architecture-drivers)
  - [1.3 Architecture Layers](#13-architecture-layers)
- [2. Principles & Constraints](#2-principles--constraints)
  - [2.1 Design Principles](#21-design-principles)
  - [2.2 Constraints](#22-constraints)
- [3. Technical Architecture](#3-technical-architecture)
  - [3.1 Domain Model](#31-domain-model)
  - [3.2 Component Model](#32-component-model)
  - [3.3 API Contracts](#33-api-contracts)
  - [3.4 Internal Dependencies](#34-internal-dependencies)
  - [3.5 External Dependencies](#35-external-dependencies)
  - [3.6 Interactions & Sequences](#36-interactions--sequences)
  - [3.7 Database schemas & tables](#37-database-schemas--tables)
- [4. Additional context](#4-additional-context)
  - [Prototype Lineage](#prototype-lineage)
  - [Phantom Materialization Contract](#phantom-materialization-contract)
  - [Concurrent Ingest Protocol](#concurrent-ingest-protocol)
  - [Soft Delete Contract](#soft-delete-contract)
  - [Closed Enum Contract](#closed-enum-contract)
  - [Label Contract](#label-contract)
  - [Authorization Model](#authorization-model)
  - [Read Consistency Contract](#read-consistency-contract)
  - [Tenant Offboarding and Deletion Monotonicity](#tenant-offboarding-and-deletion-monotonicity)
  - [Error Model](#error-model)
  - [Deadlines and Cancellation](#deadlines-and-cancellation)
  - [Readiness Matrix](#readiness-matrix)
  - [Telemetry and Audit Contract](#telemetry-and-audit-contract)
  - [Traversal Backend Sketch](#traversal-backend-sketch)
  - [Plugin Selection and Lifecycle](#plugin-selection-and-lifecycle)
  - [Capacity and Admission Contract](#capacity-and-admission-contract)
  - [Base Ontology Publication](#base-ontology-publication)
- [5. Traceability](#5-traceability)

<!-- /toc -->

## 1. Architecture Overview

### 1.1 Architectural Vision

Graph Storage is a **stateless gateway** over a pluggable store: it holds no graph state of its own, and every byte it serves comes from a `GraphStoreV1` implementation behind the port. It stores one typed, multi-tenant knowledge graph and serves three query shapes over it: lexical/vector/hybrid search, depth-limited traversal, and bounded projections. One store is the source of truth for everything — nodes, edges, chunks, types, vectors, labels, and the graph revision — so consistency, tenancy, and authorization are enforced in exactly one place. The built-in implementation is a single PostgreSQL schema, registered through the same plugin path an external store would use; nothing in the API surface, the authorization model or the error contract depends on it being PostgreSQL. Whole-graph analytics reads that store through a topology-only role from its own gear (graph-analytics ADR-0002).

The design generalizes the `studio-graph-storage` prototype: its data model (typed nodes and edges with GTS contracts, deterministic keys, phantom nodes, static/analysis edge split), its retrieval stack (tsvector + pgvector + RRF fusion, chunk folding), and its analytics surface are carried forward (the last into a separate gear, graph-analytics ADR-0002); its Python-only dependencies (Apache AGE, NetworkX, sentence-transformers) are replaced by decisions recorded in ADR-0001, graph-analytics ADR-0001, and ADR-0004; and platform obligations the prototype deliberately skipped — tenancy, access control, pagination, batched writes, observability — are designed in from the start.

The gear follows the standard ToolKit gear anatomy: an SDK crate exposing a typed client trait and transport-agnostic models, an implementation crate with API/domain/infra layers, and **three** plugin surfaces — graph stores behind `GraphStoreV1` (ADR-0001), graph engines behind `GraphEngineV1` for traversal (ADR-0001), and embedding providers (ADR-0004). The built-in PostgreSQL store and engine are the defaults for the first two and are registered exactly as an external plugin is.

### 1.2 Architecture Drivers

#### Functional Drivers

| Priority | Requirement | Design Response |
|----------|-------------|-----------------|
| `p1` | `cpt-cf-graph-storage-fr-type-registration` | Ontology Registry component validates draft-07 schemas, derives UUIDv5 identifiers via platform GTS, applies batches atomically, rejects conflicting re-registration by default and admits a proved-backward-compatible change under the same identifier when the caller asks for it (ADR-0006) |
| `p1` | `cpt-cf-graph-storage-fr-type-constraints` | Registry enforces abstractness and edge endpoint patterns; Ingest Pipeline validates payloads across the full GTS derivation chain with JSON-pointer error reporting |
| `p2` | `cpt-cf-graph-storage-fr-type-catalog` | Registry read endpoints list and fetch registered types with schemas, constraints, and derived UUIDs |
| `p1` | `cpt-cf-graph-storage-fr-index-admission` | Type registration reserves estimated index footprint and passes per-tenant/global path caps before intent commits; accepted intents run through a bounded tenant-fair DDL queue at background priority (§ Capacity and Admission Contract, ADR-0003) |
| `p1` | `cpt-cf-graph-storage-fr-bulk-ingest` | Ingest Pipeline validates whole batches, writes nodes/edges/chunks with batched statements in one transaction, bumps the tenant graph revision; durable idempotency keys with recorded outcomes make retries after unknown commit results safe (Concurrent Ingest Protocol) |
| `p1` | `cpt-cf-graph-storage-fr-stable-identity` | Producer-supplied node keys unique per tenant; edge keys derived as a hash of type, endpoints, and discriminator; concrete node types immutable under upsert with optional expected-version CAS, endpoint validation under row locks (Concurrent Ingest Protocol) |
| `p1` | `cpt-cf-graph-storage-fr-reference-nodes` | Unified node table; owned/reference semantics carried by GTS base types per ADR-0002; all query components type-agnostic |
| `p2` | `cpt-cf-graph-storage-fr-phantom-nodes` | Ingest Pipeline materializes phantom-typed nodes for dangling edge endpoints; real ingest replaces phantoms in place |
| `p1` | `cpt-cf-graph-storage-fr-edge-provenance` | Provenance attribute type in the base ontology; scope replacement predicate excludes analysis-originated rows |
| `p1` | `cpt-cf-graph-storage-fr-scope-replace` | Declarative replace-scope executed in the ingest transaction: delete static rows of the scope absent from the batch; replacements serialize on the canonical scope identity and carry monotonic source generations (Concurrent Ingest Protocol) |
| `p1` | `cpt-cf-graph-storage-fr-node-read` | Node read path joins node, chunk inventory, and adjacent edges with limits |
| `p2` | `cpt-cf-graph-storage-fr-content-chunking` | Chunker produces deterministic, offset-preserving chunks with location-encoded identifiers; chunks indexed and embedded individually |
| `p2` | `cpt-cf-graph-storage-fr-heavy-content-offload` | Payload size ceiling enforced at ingest; payloads reference file-storage identifiers that the gear never dereferences |
| `p1` | `cpt-cf-graph-storage-fr-embedding-pipeline` | Embedding Coordinator composes search text from vectorized attributes, batches provider calls, preserves vectors on non-embedding upserts |
| `p1` | `cpt-cf-graph-storage-fr-embedding-dim-guard` | Readiness compares the provider-declared embedding-space identity (model, tokenizer, preprocessing/pooling) and dimension against the identity recorded for stored vectors; mismatch reports the embedding-space component `Unhealthy` and blocks vector and hybrid search, while the gear stays ready for everything else (Readiness Matrix); ingest rejects mismatched vector widths |
| `p1` | `cpt-cf-graph-storage-fr-lexical-search` | Lexical arm: web-style tsquery over node and chunk tsvectors with ranked results, snippets, and chunk-to-node folding |
| `p1` | `cpt-cf-graph-storage-fr-vector-search` | Vector arm: provider-embedded query against HNSW cosine indexes over node and chunk vectors, folded to nodes |
| `p1` | `cpt-cf-graph-storage-fr-hybrid-search` | Search Service runs both arms independently and fuses with RRF, reporting per-arm ranks |
| `p1` | `cpt-cf-graph-storage-fr-type-filtering` | GTS family patterns resolved to a set of interned type ids through `GtsIdPattern` and applied as set membership in every search arm; never compiled to SQL text |
| `p1` | `cpt-cf-graph-storage-fr-read-consistency` | Compound reads (hybrid search, traversal + hydration, projections) execute on one repeatable-read snapshot; responses report the observed graph revision; continuation tokens are revision-bound (Read Consistency Contract) |
| `p1` | `cpt-cf-graph-storage-fr-graph-traversal` | Traversal Service expands breadth-first through the GraphQueryPort, one directed hop at a time with per-hop dedup: the two-query scoped hop (incident edges, then the authorized endpoints) on every supported server |
| `p1` | `cpt-cf-graph-storage-fr-neighborhood-projection` | Projection Service returns degree-ordered, budget-truncated neighborhoods with phantom toggle and metric annotations |
| `p1` | `cpt-cf-graph-storage-fr-tabular-projection` | Projection Service serves OData-filtered, paginated node tables over the payload paths a type declares in its `index` trait, plus labels; paged with the platform `CursorV1` |
| `p1` | `cpt-cf-graph-storage-fr-soft-delete` | Tombstone on node and edge; incident edges follow the node in one transaction; every read path and every read-path index filters on it (Soft Delete Contract) |
| `p2` | `cpt-cf-graph-storage-fr-labels` | Per-tenant label registry and assignment table; attach/detach as its own action; label filtering in search, projection and per-hop traversal (Label Contract) |
| `p2` | `cpt-cf-graph-storage-fr-change-events` | `emit_events` trait per type, overridable per GTS pattern by configuration; published through the transactional outbox with the committing revision |
| `p2` | `cpt-cf-graph-storage-fr-analytics-topology` | Read-only role over node keys, typed edge pairs and `gts_type`; payload, vectors and chunks not readable through it (graph-analytics ADR-0002) |
| `p2` | `cpt-cf-graph-storage-fr-metric-annotation` | Projection Service annotates from the analytics gear's revision-keyed cache, or returns unannotated and says so |
| `p1` | `cpt-cf-graph-storage-fr-revision-signal` | Graph revision incremented in the same transaction as any state change, and only then; exposed on both the topology surface and the API |
| `p1` | `cpt-cf-graph-storage-fr-tenant-isolation` | Every entity is tenant-scoped through SecureORM; traversal recursion, search arms, and the analytics topology surface carry the tenant predicate |
| `p1` | `cpt-cf-graph-storage-fr-access-control` | Shared PolicyEnforcer-backed application service for REST and ClientHub; PDP-checked permissions (ontology admin, ingest, query, delete, label attach/detach) declared as GTS instances; resource-level enforcement per the Authorization Model (induced authorized subgraph, arm-level scoping, anti-enumeration) |
| `p1` | `cpt-cf-graph-storage-fr-source-ownership` | Source namespaces bound to producer principals in a tenant-scoped registry; `node.source_namespace` / `node.owner_principal` written once and compared on every upsert; transfer is an audited administrative flow (§ Authorization Model) |
| `p2` | `cpt-cf-graph-storage-fr-tenant-offboarding` | Deletion generation from the control-plane ledger; fence, cancel, delete tenant-keyed state, acknowledge; unreconciled tenants quarantined and readiness withheld (§ Tenant Offboarding and Deletion Monotonicity). Built without the ledger: a platform-confirmed fence, a background deletion and a permanent record |
| `p1` | `cpt-cf-graph-storage-fr-snapshot-identity` | `(source_epoch, graph_revision)` is the snapshot identity in continuation tokens, cache keys, job identity and plugin cursors; epoch rotated before readiness after restore (§ Read Consistency Contract) |
| `p1` | `cpt-cf-graph-storage-fr-audit-envelope` | Gear-assigned envelope (tenant, key, timestamps, tombstone, acting subject per verb) on every element read, read-only on write and described by the OpenAPI schema rather than by the registered GTS type (§ API element envelope) |
| `p1` | `cpt-cf-graph-storage-fr-rest-api` | Versioned REST under `/api/graph-storage/v1` with OpenAPI schemas, RFC-9457 problems, documented limits |
| `p1` | `cpt-cf-graph-storage-fr-sdk-client` | SDK crate with `GraphStorageClientV1` trait registered in ClientHub; local client delegates to domain services |
| `p2` | `cpt-cf-graph-storage-fr-observability` | Structural tracing spans (batch sizes, arm timings, frontier sizes, cache hits) and OTel metrics, including per-limit saturation counters from the Capacity and Admission Contract; payload content never logged |
| `p1` | `cpt-cf-graph-storage-fr-readiness` | Per-capability readiness (DB and migrations, pgvector, registries, embedding provider and identity, engine plugins, dynamic indexes) reported as healthy/degraded/unhealthy with named problems; degraded capabilities reject only their own operations (Readiness Matrix) |

#### NFR Allocation

| Priority | NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|----------|--------|-------------|--------------|-----------------|----------------------|
| `p1` | `cpt-cf-graph-storage-nfr-ingest-throughput` | 10k nodes + 20k edges <= 60 s | Ingest Pipeline, Storage Layer | Batched multi-row statements, single transaction, validation before writes, bounded per-batch memory | Ingest benchmark suite on reference profile |
| `p1` | `cpt-cf-graph-storage-nfr-search-latency` | Hybrid p95 <= 500 ms at 100k nodes | Search Service, Storage Layer | Independent arm queries each using its index (GIN, HNSW), bounded arm limits, fusion in memory | Search benchmarks on seeded reference graph |
| `p1` | `cpt-cf-graph-storage-nfr-traversal-latency` | Depth-3 p95 <= 1 s at 500k edges | Traversal Service, Storage Layer | Composite edge indexes (tenant, src), (tenant, dst); per-hop frontier bounding; node budgets | Traversal benchmarks on seeded reference graph |
| `p2` | `cpt-cf-graph-storage-nfr-analytics-memory` | Topology-only read surface | Storage Layer (grant) | Expose node keys with interned type and typed edge pairs and nothing wider; the read-only role makes payload, `search_text`, embedding and chunk columns unreadable rather than merely unused. Computation ceilings move with the analytics gear (its ADR-0002) | Grant tests: an attempted write and a payload/embedding `SELECT` both fail |
| `p1` | `cpt-cf-graph-storage-nfr-response-bound` | Aggregate response ceilings | Domain admission, all read components | Cumulative payload bytes, edge count, annotation bytes and total serialized bytes bounded before hydration; deterministic truncation at the established ordering, reported in the response | Benchmark at maximum admissible cardinality asserts the ceilings hold |
| `p1` | `cpt-cf-graph-storage-nfr-tenant-fairness` | One tenant cannot starve another | Domain admission, Storage Layer | Global caps alongside per-tenant caps, bounded per-tenant queues with round-robin dispatch, reserved interactive connection share above background work | Saturation test with one heavy and one light tenant asserts the light tenant's p95 stays within a documented factor |
| `p1` | `cpt-cf-graph-storage-nfr-tenant-zero-leak` | Zero cross-tenant results | Storage Layer, all query components | Tenant predicate injected by SecureORM scoping in every query, including every CTE body; no raw unscoped SQL | Adversarial multi-tenant integration tests |
| `p1` | `cpt-cf-graph-storage-nfr-code-coverage` | >= 85% line coverage | All crates | Trait-based ports enable mock-driven unit tests; integration tests against real PostgreSQL | `cargo llvm-cov` in CI |

#### Key ADRs

| ADR ID | Decision | Materialized By |
|--------|----------|-----------------|
| [`cpt-cf-graph-storage-adr-single-postgres-store`](./ADR/0001-cpt-cf-graph-storage-adr-single-postgres-store.md) | Single PostgreSQL 16+ store with pgvector; graph queries behind the GraphQueryPort, served by the two-query hop; Apache AGE not carried into the gear; dedicated traversal mirror as a measured-bottleneck contingency | `cpt-cf-graph-storage-principle-single-source-of-truth`, `cpt-cf-graph-storage-component-traversal-service`, `cpt-cf-graph-storage-component-storage-layer` |
| [`cpt-cf-graph-storage-adr-unified-node-model`](./ADR/0002-cpt-cf-graph-storage-adr-unified-node-model.md) | One typed node model; owned vs. reference semantics via GTS base types; provenance-gated scope replacement | `cpt-cf-graph-storage-principle-reference-not-replica`, `cpt-cf-graph-storage-principle-provenance-survives-resync`, `cpt-cf-graph-storage-component-ontology-registry`, `cpt-cf-graph-storage-component-ingest-pipeline` |
| [`cpt-cf-graph-storage-adr-metadata-partitioning`](./ADR/0003-cpt-cf-graph-storage-adr-metadata-partitioning.md) | Common columns + schema-declared indexed/vectorized attributes + payload ceiling with file-storage offload | `cpt-cf-graph-storage-principle-metadata-only-graph`, `cpt-cf-graph-storage-component-ontology-registry`, `cpt-cf-graph-storage-component-projection-service` |
| [`cpt-cf-graph-storage-adr-embedding-provider`](./ADR/0004-cpt-cf-graph-storage-adr-embedding-provider.md) | Pluggable embedding provider; in-process ONNX default, remote plugin, deterministic fake for CI | `cpt-cf-graph-storage-component-embedding-coordinator`, `cpt-cf-graph-storage-constraint-single-embedding-space` |
| [`cpt-cf-graph-storage-adr-sqlpgq-access`](./ADR/0005-cpt-cf-graph-storage-adr-sqlpgq-access.md) | **Superseded 2026-10-14**: the gear no longer emits SQL/PGQ | `cpt-cf-graph-storage-component-traversal-service`, `cpt-cf-graph-storage-component-storage-layer` |
| [`cpt-cf-graph-storage-adr-type-evolution`](./ADR/0006-cpt-cf-graph-storage-adr-type-evolution.md) | A backward-compatible schema change is admitted under the same GTS identifier (types-registry ADR-0003 direction, the gear's own data-backed second ground, a bounded synchronous migration as the third); a byte-identical re-registration converges, an incompatible change is refused naming its location; asking what an edit costs is its own read-only operation | `cpt-cf-graph-storage-component-ontology-registry`, `cpt-cf-graph-storage-fr-type-registration` |
| [`cpt-cf-graph-storage-adr-types-registry-staging`](./ADR/0007-cpt-cf-graph-storage-adr-types-registry-staging.md) | *Proposed.* Graph types move to the platform types-registry in stages: the base ontology and the permissions are seeded from the inventory now, with no runtime dependency; producer types follow when the registry holds tenant-owned types, and the graph rules when it has validation hooks | `cpt-cf-graph-storage-component-ontology-registry`, `cpt-cf-graph-storage-dbtable-gts-type` |

Two decisions this gear depends on are owned by the `graph-analytics` gear and
recorded in its ADR set: [how metrics are computed and what determinism they
promise](../../graph-analytics/docs/ADR/0001-cpt-cf-graph-analytics-adr-rust-determinism.md),
and [the boundary that makes analytics a separate deployment unit reading this
schema over a read-only role](../../graph-analytics/docs/ADR/0002-cpt-cf-graph-analytics-adr-own-gear-boundary.md).
What this gear owes them is `cpt-cf-graph-storage-fr-analytics-topology`,
`cpt-cf-graph-storage-fr-metric-annotation` and
`cpt-cf-graph-storage-fr-revision-signal`; the DDL, the revision and the grant
stay here.

### 1.3 Architecture Layers

Standard ToolKit gear layering:

```mermaid
flowchart TD
    subgraph SDK["graph-storage-sdk (contract layer)"]
        CLIENT["GraphStorageClientV1 trait + models + canonical errors"]
    end
    subgraph MAIN["graph-storage (implementation crate)"]
        subgraph API["api/rest"]
            REST["OperationBuilder routes, DTOs, RFC-9457 mapping"]
        end
        subgraph DOMAIN["domain"]
            REG["Ontology Registry"]
            ING["Ingest Pipeline"]
            SRCH["Search Service"]
            TRAV["Traversal Service"]
            PROJ["Projection Service"]
            EMB["Embedding Coordinator"]
        end
        subgraph INFRA["infra"]
            STORE["Built-in PostgreSQL store: GraphStoreV1 + GraphEngineV1 impl"]
            FS["file-storage reference handling"]
        end
    end
    PORT{{"GraphStoreV1 / GraphEngineV1 port"}}
    subgraph PLUGINS["plugins (GTS instances, scoped ClientHub clients)"]
        ONNX["onnx-embedding-plugin (default)"]
        REMOTE["remote-embedding-plugin"]
        EXTSTORE["external graph-store plugin"]
        EXTENG["external graph-engine plugin"]
    end
    PG[("PostgreSQL 16+ with pgvector")]

    CLIENT -->|ClientHub local client| DOMAIN
    REST --> DOMAIN
    DOMAIN --> PORT
    PORT --> STORE
    PORT --> EXTSTORE
    PORT --> EXTENG
    EMB --> ONNX
    EMB --> REMOTE
    STORE --> PG
```

The arrow that matters is `DOMAIN --> PORT`. No domain service reaches an entity,
a statement or a connection; the built-in PostgreSQL store sits behind the same
port an external store does, and lives in `infra` only because co-locating the
default avoids a crate boundary — not because it is privileged.

- **SDK crate** (`graph-storage-sdk`): client trait, transport-agnostic models, GTS identifier constants for the base ontology. No serde/HTTP/DB dependencies.
- **API layer**: REST DTOs and handlers only; every route registered through OperationBuilder with authentication and permissions.
- **Domain layer**: the seven services above, expressed over storage ports; no infra types in domain signatures.
- **Infra layer**: the built-in `GraphStoreV1` / `GraphEngineV1` implementation — SeaORM entities with `Scopable` tenancy, repositories generic over `DBRunner`, migrations, traversal SQL — plus the file-storage reference adapter.
- **Plugins**: graph stores, graph engines and embedding providers, each behind its versioned trait and discovered via GTS plugin instances. The built-in store and engine are registered through that same path, so an external implementation replaces them by registration rather than by a code change.

## 2. Principles & Constraints

### 2.1 Design Principles

#### Single Source of Truth

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-single-source-of-truth`

All graph state — nodes, edges, chunks, types, vectors, labels, revisions — lives in one store, reached through one port (`GraphStoreV1`). No mirrors, no dual writes, no derived stores that can drift; a graph engine or an analytics projection is always a rebuildable view of that one source of truth, never a second one. The built-in store is a single PostgreSQL schema and is what every deployment gets by default; the principle is the singularity, not the vendor. ADR: [`cpt-cf-graph-storage-adr-single-postgres-store`](./ADR/0001-cpt-cf-graph-storage-adr-single-postgres-store.md).

#### Everything Is Typed

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-everything-typed`

No node or edge enters the graph without a registered GTS type, and no payload is stored without passing its full derivation-chain validation. The type registry is the contract boundary between independent producers.

#### Reference, Not Replica

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-reference-not-replica`

The graph never becomes a system of record for managed objects owned elsewhere. Reference nodes carry canonical identifiers plus bounded queryable projections; full records are fetched from the owning gear. ADR: [`cpt-cf-graph-storage-adr-unified-node-model`](./ADR/0002-cpt-cf-graph-storage-adr-unified-node-model.md).

#### Metadata-Only Graph

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-metadata-only-graph`

The graph stores what queries need: names, indexed attributes, vectorizable text, bounded content. Heavy content is rejected at the payload ceiling and lives in file storage, referenced by identifier. ADR: [`cpt-cf-graph-storage-adr-metadata-partitioning`](./ADR/0003-cpt-cf-graph-storage-adr-metadata-partitioning.md).

#### Provenance Survives Re-Sync

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-provenance-survives-resync`

Re-importing source data is always safe: scope replacement removes only static content, and live analysis-originated nodes and edges — identified by provenance — persist across it. A *tombstoned* analysis edge incident to a node the replacement removes goes with it: it is a conclusion someone already deleted, and left in place its row would keep the node from leaving and the scope from converging (§ Soft Delete Contract).

#### Tenant-Scoped by Construction

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-tenant-scoped`

Every table carries tenancy and every query path — including traversal SQL and analytics topology loading — goes through SecureORM scoping. There is no unscoped query API in the codebase.

#### Every Query Is Bounded

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-principle-bounded-queries`

Every operation has explicit bounds — batch sizes, result limits, traversal depth, node/edge/byte budgets, deadlines, and per-tenant concurrency — defined by the [Capacity and Admission Contract](#capacity-and-admission-contract). Authoritative enforcement lives in the domain admission layer shared by REST and the ClientHub local client (API-edge validation is a fast-fail projection, never the only guard). Unbounded work is rejected with a canonical resource-exhausted error, never attempted.

### 2.2 Constraints

#### PostgreSQL with pgvector

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-constraint-postgres-pgvector`

The storage backend is PostgreSQL 16 or later with the pgvector extension. SQL/PGQ is not used: every traversal hop is the two-query hop (§ Traversal Backend Sketch), which needs no server capability beyond the schema. No other extensions and no other database engines are supported; the gear does not target multi-engine portability because tsvector, JSONB indexing, and pgvector are load-bearing.

#### GTS Draft-07 Contracts

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-constraint-gts-draft07`

Type schemas are JSON Schema draft-07 with the platform GTS identifier grammar and UUIDv5 derivation (interoperable with the platform Rust GTS implementation). Abstractness and finality use the platform keywords `x-gts-abstract` and `x-gts-final`; family semantics, endpoint constraints, index/full-text/vector declarations and event emission are trait values under the gear's trait schemas (Base Ontology GTS Schemas). The gear registers no extension keyword of its own, and a schema carrying an unknown one is rejected.

#### Gears Platform Integration

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-constraint-gears-platform`

The gear integrates with the CF/Gears runtime: ToolKit gear lifecycle, OperationBuilder routes, SecurityContext, ClientHub registration, SecureORM tenancy, RFC-9457 errors, and platform observability.

#### One Embedding Space per Deployment

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-constraint-single-embedding-space`

Exactly one embedding provider configuration is active per deployment at a time, identified by its full embedding-space identity (model artifact, tokenizer, preprocessing and pooling configuration) — not only its dimension. The identity under which stored vectors were produced is recorded durably; readiness verifies the active provider against it and blocks vector search on mismatch. The vector column dimension is fixed at migration time. Changing the model requires re-embedding. ADR: [`cpt-cf-graph-storage-adr-embedding-provider`](./ADR/0004-cpt-cf-graph-storage-adr-embedding-provider.md).

#### Payload Size Ceiling

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-constraint-payload-ceiling`

Node payloads above the configured ceiling are rejected at ingest. The ceiling is a hard deployment constraint that keeps index maintenance and query latency predictable.

## 3. Technical Architecture

### 3.1 Domain Model

```mermaid
classDiagram
    class GraphType {
        type_uuid: Uuid
        type_id: GtsId
        kind: node | edge | attribute
        type_schema: JsonSchema
        effective_traits: JsonObject
    }
    class Node {
        node_key: String
        tenant: TenantId
        type: GraphType
        name: String
        payload: JsonObject
        search_text: String
        embedding: Vector?
        created_by: Subject
        created_at / updated_at
    }
    class Edge {
        edge_key: String
        tenant: TenantId
        type: GraphType
        src / dst: Node
        payload: JsonObject
        discriminator: String?
    }
    class Chunk {
        chunk_id: String
        node: Node
        content: String
        section: String
        char_start / char_end
        embedding: Vector?
    }
    class Provenance {
        produced_by: Subject
        produced_at: Timestamp
        method: String?
        model: String?
        confidence: f32?
    }
    class GraphRevision {
        tenant: TenantId
        revision: u64
    }
    class MetricResult {
        tenant: TenantId
        revision: u64
        metric: String
        parameters: JsonObject
        payload: JsonObject
    }
    GraphType <|-- Node : validates
    GraphType <|-- Edge : validates
    Node "1" --> "*" Chunk
    Node --> Provenance : analysis nodes
    Edge --> Provenance : analysis edges
    Node "src/dst" <-- Edge
    GraphRevision --> MetricResult : cache key
```

Domain vocabulary follows the PRD glossary. The base ontology published by the gear (owned-node base, reference-node base, phantom type, provenance attribute type, static and analysis edge bases) is part of the domain model: producers derive from it, and the ingest pipeline reads family semantics (owned/reference, static/analysis) from the type hierarchy rather than from per-request flags.

#### Base Ontology GTS Schemas

- [ ] `p1` - **ID**: `cpt-cf-graph-storage-entity-base-ontology`

The gear publishes three abstract bases (node, edge, attribute) and six family
types derived from them. A node or edge producer derives its own types from a
family type, never from a base directly.

Four of the six families are themselves abstract (owned, reference, static,
analysis); the other two are not, and deliberately so — `phantom_node` is final
because the *gear* instantiates it for an unresolved endpoint and nothing
derives from it, and `provenance` is a concrete attribute embedded in analysis
edge payloads. The per-family table below is authoritative on which is which.

**Found while building the prototype.** Attributes have no families: the
attribute base fixes no `family` trait, and `provenance` derives straight from
it. The "derive from a family, never from a base" rule and the required-`family`
rule below are therefore node and edge rules. An implementation that applies
them to attributes rejects the gear's own provenance type.

**What the schema describes — and what it deliberately does not.** A GTS type
here describes the **producer-authored** part of an element: what a producer may
send, what a derived type may extend, and what the gear validates a submission
against. It is not the API schema of the element. The gear-assigned envelope —
tenant, timestamps, acting subjects, soft-delete tombstone, graph revision — is
described by the OpenAPI schema instead, and § API element envelope states it in
one place.

The separation is not stylistic. A GTS type can also be instantiated *statically*
in the types-registry, as a well-known instance that is configuration rather than
runtime state; `created_at` and `updated_by` have no value to carry there, and a
type that declares them forces every such instance to answer a question that does
not apply to it. And the two contracts evolve on different clocks: the envelope
changes when the platform's audit conventions change, the type changes when a
domain does. Binding them into one document couples them.

What remains in the type maps to columns, with `payload` mapping to the JSONB
column — the platform's hybrid storage pattern (`guidelines/GTS.md` §5).

**Chain shape.** `base → family → producer type` is two derivations, which is the
maximum `guidelines/GTS.md` §9 recommends. A vendor extending another vendor's
producer type would be a third level; that is the reason the family layer carries
no fields of its own beyond what the family genuinely requires.

##### Node base

```jsonc
{
  "$id": "gts://gts.cf.core.graph.node.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "x-gts-abstract": true,
  "x-gts-traits-schema": {
    "type": "object",
    "additionalProperties": false,
    "properties": {
      "family":           { "type": "string", "enum": ["owned", "reference", "phantom"] },
      "scope_managed":    { "type": "boolean", "default": true },
      "emit_events":      { "type": "boolean", "default": false },
      "index":            { "type": "array", "items": { "type": "string", "format": "json-pointer" }, "default": [] },
      "full_text_search": { "type": "array", "items": { "type": "string", "format": "json-pointer" }, "default": [] },
      "vector_search":    { "type": "array", "items": { "type": "string", "format": "json-pointer" }, "default": [] }
    },
    "required": ["family"]
  },
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "node_key":   { "type": "string", "minLength": 1, "maxLength": 512 },
    "type":       { "type": "string", "x-gts-type-ref": "/$id" },
    "name":       { "type": "string", "maxLength": 1024 },
    "payload":    { "type": "object", "additionalProperties": true },
    "content":    { "type": "string" }
  },
  "required": ["node_key", "type"]
}
```

`content` is the long-form text that chunking consumes, bounded by
`content_max_bytes`.

**`node_key` is producer-authored, and that is why it is in the type.** An
earlier draft of this base called it `id`, which invited the reading that it is
an identifier the gear mints. It is not: it is a domain key, the same value the
`node.node_key` column stores, and neither a GTS instance identifier
(`guidelines/GTS.md` §2.4 — those are `gts.`-prefixed and built from the type)
nor the gear's internal row id, which never leaves the database.

The gear cannot generate it, for two independent reasons:

- **Re-sync needs a name the producer already has.** A mirror re-ingesting a
  repository names the same commit a month later by the same key and the gear
  upserts one row. Were the key gear-minted, every producer would have to keep a
  `natural key → our id` table for its whole corpus, which is the mapping the
  natural key already is.
- **An edge names an endpoint that may not exist yet.** An analyzer asserts
  `finding → introduced_by → commit:…` before the mirror has ingested that
  commit; the gear materializes a phantom under the key and the real ingest
  replaces it in place (§ Phantom Materialization Contract). A gear-minted id
  cannot name a node that has never been written, so this would become a
  two-phase protocol and `cpt-cf-graph-storage-fr-bulk-ingest` would lose batch
  atomicity.

Request idempotency is a different problem and is solved separately by the
`Idempotency-Key` header: the header makes one call safe to retry, while the key
makes two unrelated calls converge on one node.

That a producer supplies the key does not mean a producer may write any key —
but the lever for that is authorization, not identifier provenance. Keys appear
in every read response, so a gear-minted key would be equally guessable and
equally writable; what refuses the write is the § Authorization Model's source
namespace, where ownership is recorded immutably on first creation and re-checked
on every upsert. Nor would minting keys be neutral: two producers referring to
one upstream object converge on one node precisely because they derive the same
key, which is the behaviour reference nodes exist for.

| Node trait | Default | Meaning |
|---|---|---|
| `family` | required, no default | `owned` / `reference` / `phantom`. Drives which node model applies (ADR-0002). |
| `scope_managed` | `true` | Whether rows of this type are deleted by producer-scoped replacement when absent from the submitted batch. |
| `emit_events` | `false` | Whether CREATE/UPDATE/DELETE events are published for this type. |
| `index` | `[]` | Payload paths admissible in `$filter` and `$orderby`. Each pointer must resolve to a scalar in the type's own schema; one that does not is rejected at registration, and the resolved kind is stored with the type (ADR-0003). Equality is served by the payload GIN in containment form; range and order read the extraction expression — a B-tree per path needs DDL the platform does not yet let a gear run (ADR-0003, § What payload filtering needs from the platform). |
| `full_text_search` | `[]` | Paths composed into the node tsvector. |
| `vector_search` | `[]` | Paths composed into the embedding input. |

`full_text_search` and `vector_search` are separate lists on purpose: they are
different indexes with different costs, and a field worth putting in the tsvector
is frequently the wrong field to embed.

##### Edge base

```jsonc
{
  "$id": "gts://gts.cf.core.graph.edge.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "x-gts-abstract": true,
  "x-gts-traits-schema": {
    "type": "object",
    "additionalProperties": false,
    "properties": {
      "family":      { "type": "string", "enum": ["static", "analysis"] },
      "src_types":   { "type": "array", "minItems": 1,
                       "items": { "type": "string", "x-gts-type-ref": "gts.cf.core.graph.node.v1~" },
                       "default": ["gts.cf.core.graph.node.v1~"] },
      "dst_types":   { "type": "array", "minItems": 1,
                       "items": { "type": "string", "x-gts-type-ref": "gts.cf.core.graph.node.v1~" },
                       "default": ["gts.cf.core.graph.node.v1~"] },
      "emit_events": { "type": "boolean", "default": false }
    },
    "required": ["family", "src_types", "dst_types"]
  },
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "type":          { "type": "string", "x-gts-type-ref": "/$id" },
    "src_node_key":  { "type": "string", "minLength": 1, "maxLength": 512 },
    "dst_node_key":  { "type": "string", "minLength": 1, "maxLength": 512 },
    "discriminator": { "type": "string", "maxLength": 256 },
    "payload":       { "type": "object", "additionalProperties": true }
  },
  "required": ["type", "src_node_key", "dst_node_key"]
}
```

**The edge base declares no key, and the node base declares `node_key`.** The
asymmetry is the rule applied, not an inconsistency: `edge_key` is a hash of
type, endpoints and discriminator, so the gear derives it from fields already in
the submission and a producer has nothing to author. An empty discriminator is
no discriminator: it hashes as an absent one, ingest stores and returns it as
none, and an empty value in a traversal's `edge_discriminators` is refused. It
appears on the API envelope like any other gear-assigned field. `node_key`, by contrast, is the
producer's own name for the thing, and the next section says why the gear cannot
mint it.

**Endpoint constraints are traits, not JSON Schema.** `src_types` and `dst_types`
hold GTS patterns, and JSON Schema cannot express "this string must name a type
derived from that one". The gear resolves each pattern through `GtsIdPattern` and
checks the endpoint's registered type inside the ingest transaction, under the
endpoint locks the Concurrent Ingest Protocol already takes. The default value is
the node base identifier itself: a zero-wildcard GTS pattern already covers
everything derived from it (spec §3.6 implicit derived-type coverage), so
`["gts.cf.core.graph.node.v1~"]` reads as "any node type" without a
wildcard token.

##### Attribute base

```jsonc
{
  "$id": "gts://gts.cf.core.graph.attribute.v1~",
  "$schema": "http://json-schema.org/draft-07/schema#",
  "x-gts-abstract": true,
  "type": "object",
  "additionalProperties": true,
  "properties": {
    "type": { "type": "string", "x-gts-type-ref": "gts.cf.core.graph.attribute.v1~" }
  }
}
```

An attribute is **not a graph element**. It is a reusable schema fragment
embedded *inside* a node's or edge's `payload`, at a pointer the embedding type
declares. It has no row, no identity and no lifetime of its own.

The distinction is easy to lose, so the gear's own analysis scenario spells it
out — an analyzer reports a finding and attributes it to the commit that
introduced it:

```jsonc
{
  "node_key": "finding:acme:SEC-014:a1b2c3",              // ← a Finding: an owned NODE.
  "type": "…owned_node.v1~acme.sec._.finding.v1~",        //   its own row, searchable,
  "payload": { "severity": "high", "rule_id": "SEC-014" } //   traversable, addressable
}
{
  "type": "…analysis_edge.v1~acme.sec._.introduced_by.v1~",  // ← the assertion: an EDGE.
  "src_node_key": "finding:acme:SEC-014:a1b2c3",             //   its own row
  "dst_node_key": "commit:github:acme/infra:a1b2c3",
  "payload": {
    "provenance": {                                          // ← an ATTRIBUTE: a fragment.
      "produced_by": {                                       //   no row, no key; lives and
        "subject_id": "svc:acme-blame-analyzer",             //   dies with the edge above --
        "subject_type": "gts.cf.core.security.subject_service.v1~"
      },
      "method": "git-blame",
      "produced_at": "2026-08-24T09:14:02Z",
      "confidence": 0.82
    }
  }
}
```

The Finding is *what* was found; the edge is the assertion connecting it to a
cause; the provenance is *who says so*. Only the first two are objects a
consumer searches, traverses or addresses by key — which is exactly why the
third is a fragment and not a third element kind.

Provenance is also load-bearing rather than descriptive. What scope replacement
reads to decide whether a producer's re-sync may delete an edge is the edge
type's *family* — `static_edge` is replaceable content, `analysis_edge` is a
conclusion that survives — and a node an analysis edge still points at survives
with it (§ 5.2, `cpt-cf-graph-storage-fr-edge-provenance`). Provenance is what
makes that survival defensible: an analysis edge that nobody claims to have
produced is a conclusion without an author, which is why `analysis_edge`
requires the fragment in the schema rather than by convention. (An earlier draft
had replacement read a `payload.provenance.origin` member; no such member exists
in the attribute, and the family is the more reliable signal since it cannot be
omitted.)

**What the fragment carries, and what it does not.** No envelope: a fragment is
created, updated and deleted with the element embedding it and is only ever read
through that element, so its tenant, its row timestamps and the subject that
wrote it are the element's, reported once on the element's API envelope
(§ API element envelope). Copying them into the fragment would create a second
place they could disagree.

Provenance's `produced_at` and `produced_by` are a different thing and stay.
They record when the *assertion* was made and by whom, which is not when the row
was written or by whom — a person creates a node and an analyzer adds a finding
inside it, and the envelope's `updated_by` names the writer while
`produced_by` names the analyzer. That is domain data a producer authors, so it
belongs in the type; the envelope is gear-assigned, so it does not.

It does carry its own `type`. Today `analysis_edge` pins `payload.provenance` by
`$ref`, so the fragment's type is derivable from the embedding schema — but that
holds only while one attribute type exists. The base exists to be *reusable*,
and reuse means several types embedding fragments at pointers of their own
choosing, at which point a raw payload cannot be interpreted without resolving
the embedding type's schema first. It is producer-authored, like `type` on a node
or an edge, and optional: the pointer the embedding type declares is what selects
the schema to validate against, and it stays authoritative if the two disagree.

It declares **no** traits schema: `index`, `full_text_search` and `vector_search`
are JSON pointers rooted at the instance, so only the embedding node or edge type
knows where the fragment sits and can therefore declare paths into it.

##### Family types

```jsonc
// Owned node — the graph is the system of record. Adds no fields; fixes the family.
{ "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~",
  "x-gts-abstract": true,
  "x-gts-traits": { "family": "owned", "scope_managed": true },
  "type": "object",
  "allOf": [{ "$ref": "gts://gts.cf.core.graph.node.v1~" }] }

// Reference node — projection of an object owned elsewhere. Requires canonical identity.
{ "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~",
  "x-gts-abstract": true,
  "x-gts-traits": { "family": "reference", "scope_managed": true },
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.node.v1~" },
    { "type": "object", "required": ["payload"], "properties": { "payload": {
        "type": "object", "required": ["source"], "properties": { "source": {
          "type": "object", "required": ["system", "kind", "native_id"],
          "properties": {
            "system":    { "type": "string", "minLength": 1 },
            "kind":      { "type": "string", "minLength": 1 },
            "native_id": { "type": "string", "minLength": 1 } } } } } } }
  ] }

// Phantom — created by the gear for an unresolved endpoint. Final: never derived from.
{ "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.phantom_node.v1~",
  "x-gts-final": true,
  "x-gts-traits": { "family": "phantom", "scope_managed": false, "emit_events": false },
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.node.v1~" },
    { "type": "object", "properties": { "payload": { "type": "object", "maxProperties": 0 } } }
  ] }

// Static edge — producer-asserted, replaced by scope re-sync.
{ "$id": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~",
  "x-gts-abstract": true,
  "x-gts-traits": { "family": "static" },
  "type": "object",
  "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~" }] }

// Analysis edge — survives scope re-sync, and therefore must say what produced it.
{ "$id": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~",
  "x-gts-abstract": true,
  "x-gts-traits": { "family": "analysis" },
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.edge.v1~" },
    { "type": "object", "required": ["payload"], "properties": { "payload": {
        "type": "object", "required": ["provenance"], "properties": { "provenance": {
          "$ref": "gts://gts.cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~" } } } } }
  ] }

// Provenance attribute — embedded by every analysis edge, retained across re-sync.
{ "$id": "gts://gts.cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~",
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.attribute.v1~" },
    { "type": "object", "required": ["produced_by", "produced_at"], "properties": {
        "produced_by": { "type": "object", "additionalProperties": false,
                         "required": ["subject_id"],
                         "properties": {
                           "subject_id":   { "type": "string", "minLength": 1 },
                           "subject_type": { "type": "string", "x-gts-type-ref": "gts.*" } } },
        "method":      { "type": "string" },
        "model":       { "type": "string" },
        "produced_at": { "type": "string", "format": "date-time" },
        "confidence":  { "type": "number", "minimum": 0, "maximum": 1 } } }
  ] }
```

| Family | Identifier (chain after `gts.`) | Abstract / final | Traits it fixes |
|---|---|---|---|
| Owned node | `cf.core.graph.node.v1~cf.core.graph.owned_node.v1~` | abstract | `family: owned` |
| Reference node | `…node.v1~cf.core.graph.reference_node.v1~` | abstract | `family: reference` |
| Phantom | `…node.v1~cf.core.graph.phantom_node.v1~` | **final** | `family: phantom`, `scope_managed: false` |
| Static edge | `cf.core.graph.edge.v1~cf.core.graph.static_edge.v1~` | abstract | `family: static` |
| Analysis edge | `…edge.v1~cf.core.graph.analysis_edge.v1~` | abstract | `family: analysis` |
| Provenance attribute | `cf.core.graph.attribute.v1~cf.core.graph.provenance.v1~` | concrete | — |

##### Worked producer example

A Finding owned by the graph, a commit referenced from an SCM, and the analysis
edge attributing one to the other:

```jsonc
// Finding: closes its payload, declares what is indexed, searchable and embedded.
{ "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.sec._.finding.v1~",
  "x-gts-traits": {
    "emit_events": true,
    "index":            ["/payload/severity", "/payload/repository", "/payload/rule_id"],
    "full_text_search": ["/name", "/payload/title", "/payload/description"],
    "vector_search":    ["/payload/title", "/payload/description"]
  },
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~" },
    { "type": "object", "required": ["payload"], "properties": { "payload": {
        "type": "object", "additionalProperties": false,
        "required": ["severity", "rule_id", "title"],
        "properties": {
          "severity":    { "type": "string", "enum": ["low", "medium", "high", "critical"] },
          "repository":  { "type": "string" },
          "rule_id":     { "type": "string" },
          "title":       { "type": "string" },
          "description": { "type": "string" } } } } }
  ] }

// Commit: payload stays open -- see the additionalProperties rule below.
{ "$id": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~acme.scm._.commit.v1~",
  "x-gts-traits": {
    "index":            ["/payload/repository", "/payload/authored_at"],
    "full_text_search": ["/payload/message"]
  },
  "type": "object",
  "allOf": [
    { "$ref": "gts://gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~" },
    { "type": "object", "properties": { "payload": {
        "type": "object", "required": ["repository"], "properties": {
          "repository":  { "type": "string" },
          "message":     { "type": "string" },
          "authored_at": { "type": "string", "format": "date-time" } } } } }
  ] }

// introduced_by: narrows the inherited any-node endpoint default to one pair.
{ "$id": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~acme.sec._.introduced_by.v1~",
  "x-gts-traits": {
    "src_types": ["gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.sec._.finding.v1~"],
    "dst_types": ["gts.cf.core.graph.node.v1~cf.core.graph.reference_node.v1~acme.scm._.commit.v1~"]
  },
  "type": "object",
  "allOf": [{ "$ref": "gts://gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~" }] }
```

Effective traits the registry resolves for `…acme.sec._.finding.v1~`, merged
right-to-left along the chain: `family: owned` and `scope_managed: true` from the
owned-node layer, `emit_events: true` and the three path lists from the leaf, and
nothing from the abstract base, which declares the trait schema but no values.

##### Authoring rules

These are constraints of the type system rather than gear policy; each one was
reproduced against the reference implementation.

1. **Whatever the type is closed around, the base must declare.**
   `additionalProperties: false` at the top level applies to the whole instance,
   so a base that closes itself and omits a field rejects every instance carrying
   it. That is the mechanical reason the split between this type and the API
   schema has to be decided once, at the base: the node base declares `node_key`
   and `type`, the edge base declares `type`, and a validated submission carries
   nothing else at the top level. An element as the *API* returns it is that
   document plus the gear-assigned envelope, and it is validated against the
   OpenAPI schema rather than against this type.
2. **Derived types extend `payload`, nothing else.** The top level is closed by
   the base, so a family or producer type that needs a new field puts it under
   `payload`. This is why reference identity is `payload.source` and not a
   sibling of `name`.
3. **`allOf` branches evaluate independently, so `additionalProperties: false`
   on `payload` is only safe when no ancestor contributes payload members.**
   Finding may close its payload; a type derived from `reference_node` or
   `analysis_edge` may not, because that branch does not see the inherited
   `source` or `provenance` and rejects them. Such a type either leaves `payload`
   open or restates the inherited members alongside its own.
4. **`family` is required and has no default, and that is the enforcement.** A
   node or edge producer deriving straight from its abstract base resolves no
   `family` and the registration fails; deriving from a family type is the only
   way through. The attribute base declares no `family` at all, so this rule
   does not reach attribute types (see the note above § Family types).
5. **Endpoint constraints, index declarations and event emission are trait
   values, not extension keywords.** Their merge semantics along the chain are
   the registry's, already specified and already implemented, so the gear
   registers no extension keyword of its own — `x-gts-abstract` and `x-gts-final`
   are platform keywords (`guidelines/GTS.md` §11).
6. **A registered type stores its resolved traits.** The gear persists the
   chain-resolved trait object next to the schema (`gts_type.effective_traits`)
   so ingest validation, `$filter` admissibility and index provisioning read one
   object per type instead of re-walking the chain per item.

**Found while building the prototype: what this costs an existing producer.**
The `studio-graph-storage` prototype accepted free-form types and interned them
by name, so a producer moving to this ontology changes three things at once, and
none of them fails until registration is attempted:

- **The identifier gains its chain.** `gts.cf.studio.kg.file.v1~` becomes
  `gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~cf.studio.kg.file.v1~`.
  Every stored reference to the old identifier — in a producer's own tables, in
  fixtures, in dashboards — is stale.
- **The schema gains an `allOf`.** A document with no `$ref` to a family has no
  chain to validate an instance against, which is the point of the base
  ontology; it is refused rather than accepted as a root type.
- **Searchable text stops being producer-supplied.** The prototype took a
  `search_text` string per node. Here a type declares which payload paths are
  searchable (`full_text_search`) and the gear composes the text from them, so
  the producer moves that logic into the type and drops the field.

The chain ceiling is a deployment policy, `ontology_max_chain_depth`: the
default 3 keeps the GTS guideline's posture (`guidelines/GTS.md` §9 recommends
two derivations, and the family spends one), and a deployment mirroring a
deeper domain hierarchy raises it. Nothing in the gear depends on the depth —
chain walking, trait resolution, chain validation and pattern matching work on
any length. Two rules follow for intermediate types: they may not close
`payload` (rule 3 above), and trait values replace along the chain rather than
accumulate, so a leaf restating `index` restates all of it.

##### What the gear enforces beyond JSON Schema

| Rule | Why not JSON Schema |
|---|---|
| Endpoint types admissible for an edge | Pattern-over-registered-type is not expressible; resolved via `GtsIdPattern` under the ingest endpoint locks |
| Payload and item size ceilings | Byte budgets, not shape (Capacity and Admission Contract) |
| A concrete node's type is immutable under upsert | A property of the transition, not of one document |
| Phantom materialization | A state transition with incident-edge revalidation |
| `$filter` restricted to `index` paths | Cross-checks a query against a type's traits |

##### Files and verification

The schemas above are kept as registrable files under
[`graph-storage-sdk/schemas/`](../graph-storage-sdk/schemas/), with the worked producer types in
[`graph-storage-sdk/schemas/examples/`](../graph-storage-sdk/schemas/examples/) under the fictional `acme` vendor.
This section is the normative narrative; those files are the same content in the
form the types-registry accepts, so the chain can be validated mechanically
rather than read for correctness:

```bash
gts --path gears/graph-storage/graph-storage-sdk/schemas \
    validate-type-schema --type-id 'gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~'
```

All nine derived schemas pass OP#12 chain validation and the positive and
negative instances behave as specified, checked against `gts-rust` 0.12.0 / GTS
spec v0.13.1. The negative cases exercised, each rejected: a missing required
payload member, an out-of-enum value, an undeclared top-level field, a reference
node without `payload.source`, an analysis edge without `payload.provenance`, a
phantom with a non-empty payload, a type resolving no `family`, a type declaring
a `family` outside the enum, and an attempt to derive from the final phantom
type. The last three are rejected by trait and finality validation rather than
by shape, which is what makes rules 4 and 5 above enforcement rather than
convention.

### 3.2 Component Model

#### Ontology Registry

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-ontology-registry`

##### Why this component exists

Independent producers can only share one graph if a single component owns type registration, schema validation, and the derived-identifier mapping.

##### Responsibility scope

GTS identifier parsing and UUIDv5 derivation; draft-07 schema validation across the full derivation chain; resolution and persistence of the chain-effective trait object per registered type (family, scope management, endpoint constraints, index/full-text/vector paths, event emission — ADR-0003); rejection of a type that resolves no `family` or an out-of-enum trait value; idempotent, conflict-rejecting, batch-atomic registration, plus the in-place update of ADR-0006 (the backward verdict from GTS OP#8, and the re-validation of the type's rows when the caller offers them); type catalog reads exposing effective traits; an in-memory validator cache per registered type chain.

##### Responsibility boundaries

Does not validate instance payloads at query time (ingest does), does not own permission checks (routes do), does not publish the gear's own base types to the platform types-registry at runtime: they are submitted to the `toolkit-gts` inventory, which the registry seeds at its own startup (§ Base Ontology Publication). The gear's type catalogue (`gts_type`) is the one ingest validates against and the authority for producer types until the registry holds tenant-owned types; the gear has no runtime dependency on the registry (`deps = [authz_resolver]`; readiness reports `types_registry` as `not_implemented`), so a producer registers its types with graph-storage only, and deployment has no order beyond authz-resolver. ADR-0007 (`cpt-cf-graph-storage-adr-types-registry-staging`) records the interim and the stages.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-ingest-pipeline` — consumes compiled validator chains
- `cpt-cf-graph-storage-component-projection-service` — reads indexing annotations to admit filters

#### Ingest Pipeline

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-ingest-pipeline`

##### Why this component exists

All writes go through one validated, transactional, idempotent path; ingest correctness is the gear's central invariant.

##### Responsibility scope

Batch validation (payloads against GTS chains, endpoint constraints, payload ceiling, vector dimensions); deterministic edge-key derivation; phantom materialization under the [Phantom Materialization Contract](#phantom-materialization-contract); scope replacement with the analysis-provenance exclusion predicate; batched multi-row writes in one transaction; graph-revision bump; per-item structured errors.

##### Responsibility boundaries

Does not compute embeddings (delegates to the Embedding Coordinator), does not chunk content (delegates to the Chunker), never dereferences file-storage identifiers.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-ontology-registry` — validator chains
- `cpt-cf-graph-storage-component-chunker` — content splitting
- `cpt-cf-graph-storage-component-embedding-coordinator` — vector production
- `cpt-cf-graph-storage-component-storage-layer` — transactional writes

#### Chunker

- [ ] `p2` - **ID**: `cpt-cf-graph-storage-component-chunker`

**Status, found while building the prototype: not built.** Chunking is deferred (`fr-content-chunking`); no `chunk` table is created and the search text is the node's composed text only.

##### Why this component exists

Passage-level retrieval requires deterministic, offset-faithful splitting of long content; chunk identity must encode location so re-ingest is idempotent.

##### Responsibility scope

Deterministic Markdown-aware chunking with size targets and tolerances; location-encoded chunk identifiers; exact raw-text offset preservation (asserted); table and oversized-block handling; content-hash computation for change detection.

##### Responsibility boundaries

Does not embed, index, or persist — it is a pure function from content to chunk sets.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-ingest-pipeline` — sole caller

#### Embedding Coordinator

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-embedding-coordinator`

##### Why this component exists

One component owns the embedding lifecycle so model identity, batching, and dimension guarantees hold across ingest and query paths (ADR-0004).

##### Responsibility scope

Search-text composition from name, vectorized attributes, and bounded content prefix; batched provider calls for node texts and chunks; per-request skip semantics with vector preservation; query-text embedding for the vector arm; exposure of the provider's embedding-space identity and dimension for readiness, and durable recording of the identity under which stored vectors were produced.

##### Responsibility boundaries

Does not implement any model — providers are plugins behind the embedding contract; does not decide which attributes are vectorizable (the schema annotations do).

##### Related components (by ID)

- `cpt-cf-graph-storage-component-ingest-pipeline` — ingest-time embedding
- `cpt-cf-graph-storage-component-search-service` — query-time embedding

#### Search Service

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-search-service`

##### Why this component exists

Hybrid retrieval quality depends on running arms independently and fusing by rank; this component owns arms, fusion, and result provenance. It realizes `cpt-cf-graph-storage-fr-lexical-search`, `cpt-cf-graph-storage-fr-vector-search`, `cpt-cf-graph-storage-fr-hybrid-search` and `cpt-cf-graph-storage-nfr-search-latency`; since ADR-0005 was superseded, this is where hybrid search is designed.

##### Responsibility scope

Lexical arm (web-style tsquery, rank, snippets over nodes and chunks); vector arm (cosine ANN over node and chunk vectors, excluding vectors marked stale); chunk-to-node folding keeping best-chunk provenance; RRF fusion with per-arm rank reporting; GTS family-pattern filters resolved to interned type ids. The caller's resource scope is applied inside every arm before UNION, ranking, and LIMIT — chunks authorize through their parent node — and re-applied to folding, counts, snippets, fusion inputs, pagination, and hydration (Authorization Model); all arms of one request read the same snapshot (Read Consistency Contract).

##### Responsibility boundaries

Does not traverse edges and does not paginate tables (Traversal and Projection do); does not embed text itself.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-embedding-coordinator` — query embedding
- `cpt-cf-graph-storage-component-traversal-service` — consumes search hits as seeds
- `cpt-cf-graph-storage-component-storage-layer` — arm queries

#### Traversal Service

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-traversal-service`

##### Why this component exists

Depth-limited expansion is the graph-native query shape; it needs dedicated, benchmarked, tenant-scoped graph querying with an engine strategy that can evolve (ADR-0001).

##### Responsibility scope

Owns the `GraphQueryPort` — the gear's graph-engine plugin surface (`cpt-cf-graph-storage-contract-graph-engine-plugin`). Engines behind the port declare capabilities (neighborhood, bounded traversal, shortest path, pattern queries, in-engine analytics) and answer undeclared operations with a typed not-implemented error. The default plugin is the built-in PostgreSQL engine, and it is bound to the built-in store rather than to any `GraphStoreV1`: it walks by issuing SQL against that store's own node and edge tables — a hop reads them with two scoped statements, which is what ADR-0001's single store buys — so it cannot serve a store whose rows live elsewhere. A store plugin that keeps its rows elsewhere brings its own engine, or declares traversal unsupported; the two ports are separate so that either can be replaced, not so that any engine composes with any store. It has one execution path, the two-query scoped hop, which needs no platform capability beyond entity queries. Seed resolution (explicit keys and/or hybrid hits); breadth-first expansion treating edges as undirected; per-hop edge-type restriction; output node-type filtering; node/edge budgets with seeds-survive-truncation semantics; hydrated subgraph responses with truncation status. The port accepts the caller's compiled `AccessScope` as a mandatory input and expands only the caller-authorized induced subgraph — seeds authorized before expansion, unauthorized nodes never entering frontiers or visited sets, budgets and truncation computed on authorized rows, hydration under the same scope and snapshot (Authorization Model, Read Consistency Contract); unsupported scope properties fail closed rather than degrading to tenant-only filtering.

##### Responsibility boundaries

Does not rank results (search does), does not order by degree for UI budgets (projection does), never exceeds the system depth maximum. Backend selection is invisible to callers of the port. An external graph engine (ADR-0001 contingency; ArcadeDB is the candidate PoC) joins as another plugin implementing the same contract: it maintains a rebuildable projection of the edge table (PostgreSQL stays the system of record), serves capabilities the built-in engine lacks, and carries explicit tenant-isolation and consistency-lag obligations.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-search-service` — seed source
- `cpt-cf-graph-storage-component-projection-service` — reuses expansion for neighborhoods
- `cpt-cf-graph-storage-component-storage-layer` — edge-table SQL

#### Projection Service

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-projection-service`

##### Why this component exists

Consumers need bounded, renderable views — neighborhood subgraphs for UIs and paginated tables for lists — with predictable truncation.

##### Responsibility scope

Neighborhood projection (depth-bounded expansion, degree-ordered retention within node budgets — the degree comes from the engine, which is the only layer that can count it, § 3.3 — phantom toggle, optional metric annotations); tabular projection (type-family selection, identifier lists, OData filters restricted to the payload paths the type declares in its `index` trait, ordering, pagination, label filtering); rejection of filters on undeclared attributes with the documented error.

##### Responsibility boundaries

Does not define which paths are indexed (the type's `index` trait does), does not compute metrics (annotates from the analytics gear's revision-keyed cache, or returns unannotated and says so).

##### Related components (by ID)

- `cpt-cf-graph-storage-component-traversal-service` — expansion primitive
- `graph-analytics` gear (its ADR-0002) — metric annotations
- `cpt-cf-graph-storage-component-ontology-registry` — filter admissibility

#### Graph Analytics — moved out of this gear

**Moved**: the former Graph Analytics Service component → the `graph-analytics` gear (its ADR-0002), where it is redefined under that gear's own identifiers.

Whole-graph metric computation is no longer a component of this gear. It has its
own deployment unit, its own worker, memory and connection budget, and its own
DESIGN; the algorithm set, canonical input ordering, determinism contracts and
`algorithm_contract_version` defined by graph-analytics ADR-0001 move with it unchanged.

What stays here is the boundary:

- **Topology read surface** — a database role granted `SELECT` on node keys with
  their interned type, typed edge pairs with discriminator, and `gts_type`, all
  excluding tombstoned rows. Payload, `search_text`, embeddings and chunks are
  not readable through it, and it cannot write any graph table. The grant is what
  enforces graph-analytics ADR-0001's topology-only rule; the reading code is not trusted with it.
- **Schema version declaration** — the gear publishes the version its topology
  surface conforms to, so a mismatch is an analytics-side readiness failure
  rather than a runtime error on the first job.
- **Graph revision** — owned here, incremented in the same transaction as any
  change to stored state, read by analytics as its cache key.
- **Metric annotation** — the Projection Service reads the analytics gear's
  cache to annotate projections, only from an entry matching the revision the
  read observed, and returns the projection unannotated (saying so) when the
  gear is absent or holds nothing for that revision.
- **Capability, not degradation** — analytics is unavailable when the graph is
  served by an external graph-engine plugin, because there is no PostgreSQL
  schema to read. That is reported, never approximated.

#### Storage Layer

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-storage-layer`

##### Why this component exists

One infra component owns entities, tenancy scoping, migrations, and the hand-written traversal SQL so that tenant isolation is enforceable and auditable in one place. Since ADR-0001 it is also the built-in implementation of `GraphStoreV1` (`cpt-cf-graph-storage-contract-graph-store-plugin`) rather than the only way to reach data.

##### Responsibility scope

SeaORM entities with `Scopable` tenancy; repositories generic over `DBRunner`; batched insert/upsert statements; the traversal queries with injected tenant predicates; index definitions (composite edge indexes, tsvector GIN, trait-declared payload indexes, HNSW vector indexes, all partial on `deleted_at IS NULL`); migrations including vector dimension; the read-only topology role (graph-analytics ADR-0002); readiness probes.

It implements `GraphStoreV1` and is registered as the default store plugin exactly like an external one. The trait spans ingest, node and edge reads, tombstoning, the four search arms with their fusion inputs, tabular projection, label assignment and the topology surface — search is inside it because a store that could not answer the search API would not be a store for this gear. The obligations the trait states are behavioural, not mechanical: batch atomicity across nodes, edges and the idempotency record; single-writer serialization per scope identity held until durable; generation fencing under that serialization; refusal to remove a node a live edge references; one snapshot across every arm of a read. This implementation satisfies them with transactions, an exclusive scope-registry row lock, a compare-and-set under it, `ON DELETE RESTRICT`, and a repeatable-read snapshot; another implementation may satisfy them differently, and one that cannot satisfy an obligation declares the capability unsupported rather than approximating it.

##### Responsibility boundaries

Contains no business rules; exposes typed ports consumed by domain services. Traversal statements are built exclusively through the secure ORM — entity queries today, and the safe-CTE builder (`with_ctes` / `cte` / `join_cte`, scope embedded in every CTE body) once it lands. The gear never holds a raw executor and never assembles SQL from strings, so the platform's no-raw-SQL policy is preserved by construction rather than by review.

No domain service reaches an entity or a statement except through `GraphStoreV1`: anything that bypasses the port is behaviour no other store can reproduce, so the architecture lint that forbids raw SQL in gear code extends to entity access outside this component. Conformance is demonstrated rather than reviewed — the shared suite runs against this implementation and against an in-memory fake, covering every obligation above plus the resource-scoped adversarial authorization cases, the anti-enumeration cases and the tombstone visibility rules. A change to the trait that only this implementation can satisfy fails on the fake, which is why the fake exists.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-ingest-pipeline`, `cpt-cf-graph-storage-component-search-service`, `cpt-cf-graph-storage-component-traversal-service`, `cpt-cf-graph-storage-component-projection-service` — all data access

#### REST API

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-rest-api`

##### Why this component exists

The HTTP boundary: DTOs, OpenAPI documentation, authentication, permission enforcement, limit validation, and RFC-9457 mapping.

##### Responsibility scope

OperationBuilder route registration under `/api/graph-storage/v1`; DTO validation of all bounds (batch sizes, limits, depths) as the fast-fail projection of the admission contract; permission declaration per operation group (ontology admin, ingest, query, delete, label attach/detach) with decisions delegated to the shared PolicyEnforcer-backed application service (Authorization Model); problem-details mapping from domain errors; readiness endpoint.

##### Responsibility boundaries

No business logic; handlers delegate to domain services and map results.

##### Related components (by ID)

- All domain components — delegation targets
- `cpt-cf-graph-storage-component-local-client` — shares domain service access

#### Local Client

- [x] `p1` - **ID**: `cpt-cf-graph-storage-component-local-client`

##### Why this component exists

In-process consumers (producer and consumer gears) integrate through the ClientHub trait, not HTTP.

##### Responsibility scope

Implements `GraphStorageClientV1` from the SDK crate over the same domain services and the same security context path as REST; registered in ClientHub at gear init.

##### Responsibility boundaries

No behavior differences from REST beyond transport; identical permission checks and identical admission limits apply — the Capacity and Admission Contract is enforced in the shared domain layer, so the in-process path can never bypass a bound that REST enforces.

##### Related components (by ID)

- `cpt-cf-graph-storage-component-rest-api` — behavioral parity requirement

### 3.3 API Contracts

The public surfaces are defined in the PRD as `cpt-cf-graph-storage-interface-rest-api` and `cpt-cf-graph-storage-interface-sdk-client`, with external contracts `cpt-cf-graph-storage-contract-gts-ontology`, `cpt-cf-graph-storage-contract-embedding-provider`, `cpt-cf-graph-storage-contract-graph-engine-plugin`, and `cpt-cf-graph-storage-contract-graph-store-plugin` (the three plugin contracts follow the platform pattern: plugin trait + GTS-registered plugin instances discovered via types-registry and resolved through ClientHub scoped clients). Because the store is pluggable, no PostgreSQL concept appears anywhere in the REST or SDK surface below.

**REST surface** (`/api/graph-storage/v1`, all operations authenticated and permission-checked; the gear registers its routes under `/graph-storage/v1` and the platform runtime serves them under its `/api` prefix):

| Method | Path | Description | Priority |
|---|---|---|---|
| `POST` | `/api/graph-storage/v1/types` | Register a type batch, atomically; `options.on_existing` decides what a changed schema under a registered identifier means (ADR-0006) | p1 |
| `POST` | `/api/graph-storage/v1/types:registerEach` | Register each type of a batch on its own, in batch order: `registered` and `refused` (with the reason an atomic registration gives); `200` whatever was refused | p1 |
| `POST` | `/api/graph-storage/v1/types/compatibility` | What registering this batch would do, without writing: per type the verdicts, the diagnostics with their schema locations, the moved traits, the row count (ADR-0006) | p1 |
| `GET` | `/api/graph-storage/v1/types` | List types; plain query parameters `kind`, `pattern` (GTS identifier pattern), `limit`, `cursor` — not an OData collection (below), and the cursor is a keyset over the identifier rather than `CursorV1` | p1 |
| `GET` | `/api/graph-storage/v1/types/{gts_type_id}` | One type with its schema and effective traits | p1 |
| `GET` | `/api/graph-storage/v1/source-namespaces` | Claimed source namespaces and the producer principal bound to each (`fr-source-ownership`) | p1 |
| `POST` | `/api/graph-storage/v1/source-namespaces/{namespace}/owner` | Transfer a namespace to another principal — the only way one changes hands; ontology administration | p1 |
| `POST` | `/api/graph-storage/v1/ingest` | Nodes and edges in one transaction; options: skip-embedding, phantom control, per-item outcomes, replace scope | p1 |
| `GET` | `/api/graph-storage/v1/revision` | The tenant's current `(source_epoch, graph_revision)` — the cache-invalidation signal (`fr-revision-signal`) | p1 |
| `GET` | `/api/graph-storage/v1/nodes/{node_key}` | Node with payload, chunk inventory and bounded adjacency | p1 |
| `POST` | `/api/graph-storage/v1/nodes:batchGet` | Nodes by a list of keys, in the order asked, with the keys no visible node holds and the keys the response budget left unread | p1 |
| `GET` | `/api/graph-storage/v1/nodes` | Tabular projection (OData) | p1 |
| `GET` | `/api/graph-storage/v1/nodes:count` | How many nodes the projection lists for the same `type_pattern` and `$filter`; exact up to `projection_count_max`, `capped` past it | p1 |
| `DELETE` | `/api/graph-storage/v1/nodes/{node_key}` | Soft-delete a node and its incident edges | p1 |
| `GET` | `/api/graph-storage/v1/edges/{edge_key}` | One edge with its payload and audit envelope | p1 |
| `GET` | `/api/graph-storage/v1/nodes/{node_key}/edges` | A node's edges with payloads and envelopes, a page at a time: `direction`, `edge_type_pattern`, `discriminator` (both repeatable), `limit`, `cursor` -- plain query parameters, as on `/types` | p1 |
| `DELETE` | `/api/graph-storage/v1/edges/{edge_key}` | Soft-delete one edge; `expected_version` deletes it only at that version and answers `VERSION_MISMATCH` otherwise | p1 |
| `POST` | `/api/graph-storage/v1/search` | Lexical, vector or hybrid search | p1 |
| `POST` | `/api/graph-storage/v1/graph/traverse` | Seeded, depth-bounded traversal; `include_edge_payload` returns each edge's payload on its reference | p1 |
| `POST` | `/api/graph-storage/v1/graph/traverse:edges` | The edges of the walk `/graph/traverse` makes for the same body, its nodes left unread and `response_max_bytes` holding edges alone | p1 |
| `POST` | `/api/graph-storage/v1/graph/edges:among` | The edges whose both endpoints are in a set of node keys, a page at a time: `edge_type_patterns`, `discriminators`, `include_edge_payload`, `limit`, `cursor` | p1 |
| `POST` | `/api/graph-storage/v1/scopes:purge` | Remove for good every node whose payload field `attribute` equals `value`, and their edges, in batches; `complete: false` means call again | p1 |
| `POST` | `/api/graph-storage/v1/graph/neighborhood` | Bounded neighborhood projection; `include_edge_payload` as on traversal | p1 |
| `GET`/`POST` | `/api/graph-storage/v1/labels` | List / create tenant labels | p2 |
| `PATCH`/`DELETE` | `/api/graph-storage/v1/labels/{label_id}` | Update / delete a label | p2 |
| `POST`/`DELETE` | `/api/graph-storage/v1/nodes/{node_key}/labels` | Attach / detach labels on a node | p2 |
| `POST`/`DELETE` | `/api/graph-storage/v1/edges/{edge_key}/labels` | Attach / detach labels on an edge | p2 |
| `GET` | `/api/graph-storage/v1/health/ready` | Readiness with named problems | p1 |

Metric computation and job status move to the analytics gear (its ADR-0002); this
surface exposes only the cached metric annotations that projections already
carry.

**Shape decisions.** These are the questions the table above settles, recorded
because each was answerable more than one way:

- **Ingest is one endpoint.** Batch atomicity and endpoint-constraint validation
  under endpoint locks both require nodes and edges in one transaction, so
  splitting them would turn a cross-reference into a two-phase problem.
- **Idempotency travels in the `Idempotency-Key` header**, the platform constant
  `toolkit_http::IDEMPOTENCY_KEY_HEADER`, which the platform retry layer also
  reads to decide whether a request may be retried at all. The canonical request
  hash is computed over the body; the SDK carries the same value as a field.
- **Search and traversal are `POST` with a body; tabular projection is `GET`
  with OData options.** Search is not an OData collection query — it carries
  query text, per-arm limits, seed lists and type patterns — and seed lists
  exceed practical URL length.
- **Per-item outcomes on success are opt-in.** Errors always come back per item
  (index, GTS type, JSON pointer, message); success returns aggregate counts
  unless `options.report_per_item` is set, so a 10,000-item batch does not pay
  for a response nobody reads while convergence stays observable when a producer
  needs it.
- **Adjacency on node read is bounded by a named parameter**, `adjacency_limit`,
  defaulting to `limits.node_read_max_adjacency`, with a truncation flag in the
  response. The bound is **per direction**: outgoing and incoming are each
  limited to it, so a node read returns at most twice the parameter in total.
  A single combined budget would be the wrong instrument here — spent on the
  outgoing side it would hide the incoming one entirely, and the caller could
  not tell a node nothing references from a truncated answer. The startup size
  invariant is sized for both sides accordingly. The adjacency has no cursor;
  a hub's full edge set is the edge listing's (below).
- **A node's edges are listed by keyset over the edge's storage id**
  (`GET /nodes/{node_key}/edges`, `list_node_edges`). A page scans at most
  `limit` incident edges past the cursor and returns those whose both
  endpoints the caller may see -- the edge read's rule -- so a page can be
  short or empty and still carry a cursor; only a null `next_cursor` ends the
  listing. The cursor is `<source_epoch>.<id>.<fingerprint>`, the
  fingerprint an FNV-1a of the node key, the direction and the sorted
  patterns and discriminators as the caller sent them, and a cursor
  presented with any of them changed is refused with `invalid_argument`. A
  cursor from another epoch is refused with `failed_precondition` and reason
  `STALE_CURSOR` (§ Read Consistency Contract): its id names a row on an
  abandoned timeline. The revision is not bound, as the projection's is not
  (below): each page reports the revision it observed. Binding the patterns rather than the
  resolved type set means a type registered between pages does not void the
  cursor; its edges appear on the pages still to come. Each side of the node
  is one ordered statement over `(tenant_id, src_node_id | dst_node_id, id)`
  partial on `deleted_at IS NULL` (migration m0013), merged by id for
  `either`: an `OR` across the two columns cannot use either index for the
  order, and on a stand table of 2 million edges the planner then walked the
  primary key, 120 to 220 ms a page of a 10 000-edge hub, against 0.1 ms per
  side with the index. The page size is `edge_list_max_page`, also the
  default; the listing authorizes as a node read.
- **Edges without their nodes are two reads, not a flag on traversal.** A
  caller that draws relations between nodes it already holds paid for every
  reached node's payload (gears-rust #7031). `traverse_edges` is the same walk
  under the same bounds with no node hydrated, and has a response type without
  a `nodes` member, so an answer that did not read the nodes cannot be taken
  for one that found none. `list_edges_among` does not walk at all: it lists
  the live edges whose both endpoints are in the set, by keyset over the
  edge's storage id like the listing above. Its cursor has the same form, its
  fingerprint covering the set of keys, the patterns and the discriminators,
  each as a set. A key no visible live node holds adds nothing to the answer
  and is not reported. A page is `edges_among_max_page` edges at most and is
  measured against `response_max_bytes`: it ends at the last edge that fits
  and its cursor continues there, which the listing's keyset allows and the
  projection's platform cursor does not. On a stand table of 1.5 million
  edges a page took under 50 ms for sets of 20 to 1 000 nodes, and the
  planner never walked the primary key for the order.
- **A batch read by key reports what it did not answer.** `get_nodes` puts
  every distinct key in exactly one of `nodes`, `missing` and `unread`. An
  unauthorized key is `missing`, like an unknown one; a key past the response
  budget is `unread`, so the caller asks again rather than being refused.
- **A batch may be registered type by type** (gears-rust #5961).
  `POST /types` stays atomic. `POST /types:registerEach`
  (`register_types_each`) registers each type in a transaction of its own and
  reports the refused ones, so one drifted schema does not hold back the rest.
  A batch that reads no stored rows is tried whole first, so with nothing to
  refuse it costs what the atomic form does. An outage, a fence or the deadline
  is an error of the call, never a refused type; what was registered before it
  stays, and a repeat converges.
- **Asking what an edit costs is its own operation.** `POST /types/compatibility`
  could have been a `dry_run` flag on `POST /types`, and was not, for two
  reasons: a dry run is a *read* and should not need the permission a write
  needs to be refused for, and a refusal is its normal answer rather than an
  error — it returns `200` with per-type verdicts where the write path returns
  `409`. It runs the identical admission path, so the two cannot disagree
  (ADR-0006).

**OData binding.** Tabular projection binds all five system query options the
platform accepts (`$filter`, `$orderby`, `$select`, `$top`, `$skiptoken`, with
`cursor` as the alias for `$skiptoken`). Anything else is rejected rather than
ignored. `$select` narrows the rows of the answer, and a listing that does not select
the payload does not read it from the table, unless it is ordered by a payload
path, whose cursor is built from it. It names `node_key`, `type_id`, `name`,
`payload` or `envelope`, or a member of the last two in the platform's dot form
(`payload.owner`); any other name is refused with `SCHEMA_VIOLATION` rather
than answered with empty rows. In `$filter` and `$orderby`, payload attributes are addressed by the same path the type declares in
its `index` trait, in OData path syntax (`payload/severity`, not `severity`), so
one declaration governs the index and the filter surface together. Orderable:
`name`, `created_at`, `updated_at`, and any path in the `index` trait.
Deliberately not filterable in v1: `search_text`, embeddings, chunk contents,
and metric annotations. Continuation tokens are the platform `CursorV1`, which
already carries the filter hash the Read Consistency Contract needs to bind, and
the platform already rejects `cursor` together with `$orderby`.

**Found while building the prototype: the type catalog is not an OData
collection.** An earlier draft had type listing bind `$filter` and `$top`, with
`$filter` carrying the GTS identifier pattern. It cannot: `$filter` denotes a
filter expression over declared columns, the platform extractor parses it as
one, and the architecture lints (`DE0802`, `DE0803`) refuse a hand-rolled
`$`-prefixed parameter precisely to keep that meaning stable. A GTS pattern is
resolved to a set of registered types, not evaluated as an expression, so the
type catalog takes `pattern` and `limit` as ordinary query parameters. Only the
node projection is an OData collection.

Its `cursor` is an ordinary parameter for the same reason: the platform's
`CursorV1` belongs to the OData binding, so the catalogue pages by keyset over
the identifier it already orders by. The GTS pattern is matched in the gear
rather than in the query — an identifier must never reach a `LIKE` — so a page
is *filled* rather than cut: the scan continues past rows the pattern excludes
until the page is full or the catalogue ends. Answering with an empty page and
a continuation token would be a page nobody reads, since the convention every
client follows is to stop when the items are empty. A cursor means only that
more rows may follow, so a continuation may still come back short.

**Found while building the prototype: `CursorV1` cannot be extended with the
revision.** An earlier draft said continuation tokens were "the platform
`CursorV1` extended with the observed graph revision". A gear cannot do that —
`CursorV1` has no revision member and `toolkit_odata::Page` carries only
`items` and `page_info { next_cursor, prev_cursor, limit }`. Using the platform
binding is itself mandatory here, so a gear-local page envelope is not an
alternative. The cursor therefore does not carry the revision — but the
projection still reports it: the revision rides on every row's element
envelope (§ API element envelope), which the platform wrapper does not
constrain. What remains open is the *binding*: a continuation cannot be checked
against the revision it was minted at (§ Read Consistency Contract).

**Versioning policy.** `/v1/` is additive-only: new optional fields, new
endpoints and new enum variants ship without a major bump. Renames, removals,
narrowed enum sets and semantic changes ship as `/v2/`, with `/v1/` retained for
one platform release as the deprecation window.

**SDK client** (`GraphStorageClientV1`): async trait mirroring the same operations with transport-agnostic models and canonical platform errors; registered in ClientHub.

**Error contract**: RFC-9457 problem details; validation failures carry per-item error lists (item index, GTS type, JSON pointer, message).

#### API element envelope

An element on the API is two documents joined: a **gear-assigned envelope**,
identical for every node and every edge and described by the OpenAPI schema, and
the **producer-authored body**, described by the element's GTS type (§ Base
Ontology GTS Schemas). The envelope is read-only on every write surface — a
producer that sends an envelope field has it ignored, not honoured, and never
rejected, so that a document read from the API can be sent back unchanged.

| Envelope field | Node | Edge | Assigned from |
|---|---|---|---|
| `tenant_id` | yes | yes | security context |
| `key` | echoes the producer's `id` | derived hash of type, endpoints, discriminator | ingest |
| `created_at` / `created_by` | yes | yes | first write |
| `updated_at` / `updated_by` | yes | yes | most recent write |
| `deleted_at` / `deleted_by` | yes | yes | soft delete; absent on live elements |
| `version` | yes | yes | the element's stored version, the target of `expected_version` on ingest and on an edge's delete |
| `graph_revision` | yes | yes | the revision the read observed |

`created_by`, `updated_by` and `deleted_by` are **subjects**, not users:
`{ subject_id, subject_type }` in the platform's own vocabulary
(`SecurityContext.subject_id` / `subject_type` — the first a `Uuid`, the second
an optional GTS type identifier such as `gts.cf.core.security.subject_user.v1~`,
which is why the § 3.7 columns are `UUID` and `TEXT`). Most writes into this
gear come from an automation or a service integration rather than a person, so a
`user_id` field would be null on the majority of rows and would need a second
convention beside it for the rest.

**The revision is on the element, not on the response.** Every element of one
read observes the same revision, so carrying it per element duplicates a value.
It is where it has to be: the tabular projection answers inside the platform's
page wrapper, which carries items and cursors and has no member for a revision,
and the wrapper constrains the page rather than the items. Putting
`graph_revision` in the envelope is therefore what lets that path report the
snapshot it observed at all (PRD § `fr-tabular-projection`).

**Both halves of this are reachable.** The envelope is required on every
returned node *and* edge, which needs a surface that returns an edge as an
element: `GET /edges/{edge_key}`, above. Without it the edge columns were
written by every ingest path and read by nothing, so a path that forgot one
would have broken no test — a requirement nothing can observe is a requirement
nothing checks. Topology references stay what they are: `EdgeRef` in a
traversal and `AdjacencyEntry` in a node read carry a key, a type, two
endpoints and the discriminator, and the key is the one the edge read
accepts. The one addition is the payload, which `EdgeRef` carries when the
walk was asked for it (`include_edge_payload`): a consumer that weighs or
labels the edges it draws otherwise read every edge after the walk, one
request each. The payloads are read after the walk and its endpoint
filtering, in pieces the remaining `response_max_bytes` is guaranteed to hold
at `item_max_bytes` apiece -- the pieces node hydration uses -- and charged to
the same budget, so carrying them can cut the answer and report
`response_bytes`. An edge whose payload no longer reads by then (tombstoned
or hidden between the hop and the read) is left out. The envelope stays off
the reference; an edge's envelope is the edge read's and the listing's. The discriminator is on the reference because the key is opaque: a
consumer that stores several relations under one edge type (one verb, told
apart by discriminator) otherwise learns which relation an edge is only by
reading every edge.

**A search hit is a reference too, by the same rule.** `SearchHit` carries a
key, a type, a name, the fused score and each arm's rank — what a ranking is
*about* — and no envelope. A hit is a pointer into a result list rather than
the element itself; the caller reads the node when it wants the element, and
that read carries the envelope. Stating it because the alternative reading of
"every node returned by any read surface" is that a hit list must repeat the
audit envelope of every row it ranks, which would make the common
search-then-open flow pay for it twice.

**A re-asserted edge comes back; a re-ingested node key does not.** Rule 4 of
the Soft Delete Contract makes a tombstoned `node_key` unusable before purge,
because a consumer holds that key and letting it return with different content
would break stable identity silently. An edge key is not held that way: it is
*derived* from the type, the endpoints and the discriminator, so re-ingesting
one is the same producer making the same statement about the same two nodes
again. That revives the tombstoned row rather than conflicting, and the
envelope records who revived it. The rule does not extend to edges, and this
paragraph says so rather than leaving the difference to be discovered.

**An attribute has no envelope of its own.** It is a fragment inside an element's
payload, so its tenant, its timestamps and the subject that wrote it are the
embedding element's, reported once on that element. What is *not* inherited is
who asserted the fragment's content: the subject that wrote a node is regularly
not the subject that produced an analysis attribute inside it — a person creates
the node, an analyzer adds the finding. That actor is domain data, carried by the
`provenance` attribute's `produced_by`, and it is in the GTS type because a
producer authors it.

**Current state here, history in the audit trail.** An element carries the *last*
writer of each verb, not a chain of them. Change history is not stored per row:
mutations emit events through the transactional outbox (`emit_events`, per type)
and are recorded in `ingest_audit`, and reconstructing a timeline is a query over
those rather than a column here (neither is built in this iteration:
`fr-change-events` is deferred and `ingest_audit` is not created). Designing per-element versioning into this gear
would duplicate a platform concern and is out of scope for v1 (PRD § 4.2,
bitemporal versioning).

#### Plugin trait surfaces

The three plugin contracts live in `graph-storage-sdk/src/plugin_api.rs` and are
what an external team implements against, so they are given here as signatures
rather than only as responsibilities. Models are transport-agnostic and errors
are canonical; each trait is `#[async_trait]` and `Send + Sync + 'static`,
following the platform plugin pattern.

One shared type carries what every store and engine call needs, and its shape is
the load-bearing part of these contracts:

```rust
/// Per-call context. The compiled scope is mandatory, not optional:
/// authorization has to reach inside the statements (a search arm applies it
/// before ranking and LIMIT), so it cannot be a filter the gear applies to
/// whatever the plugin returns.
pub struct StoreCtx<'a> {
    pub tenant: TenantId,
    pub scope: &'a AccessScope,
    /// The acting subject, stamped onto the audit envelope of every element a
    /// write in this call creates, updates or tombstones (`fr-audit-envelope`).
    pub subject: Subject,
    /// Present when the call participates in a compound read that must observe
    /// one graph state (Read Consistency Contract).
    pub snapshot: Option<&'a ReadSnapshot>,
    /// What is left of the operation's absolute deadline — never a fresh
    /// timeout, so a slow earlier step shortens this one rather than extending
    /// the total.
    pub budget: RemainingBudget,
    pub cancel: CancellationToken,
}
```

`scope` being in *this* struct rather than in a per-method argument is what makes
the request-level decline possible: an implementation inspects the compiled scope
it is about to serve and may answer `ScopeUnservable` instead of a result, which
the gateway resolves by falling back (§ Plugin Selection and Lifecycle). Every
method below may return it; it is a routing signal, not a failure, and it never
reaches the caller — the caller sees the fallback's answer, or a fail-closed
error if no implementation can serve the scope.

##### `GraphStoreV1`

```rust
#[async_trait]
pub trait GraphStoreV1: Send + Sync + 'static {
    /// What this store provides. Anything absent here is answered
    /// `Unsupported` by the methods below, never approximated.
    fn capabilities(&self) -> StoreCapabilities;

    // --- ontology -------------------------------------------------------
    /// Register a batch atomically. `options.on_existing` decides what a
    /// changed schema under a registered identifier means (ADR-0006);
    /// `options.dry_run` computes every verdict and writes nothing. This is
    /// the required method; `register_types` below is a provided wrapper
    /// under the default options, so one code path decides admission.
    async fn register_types_with(&self, ctx: &StoreCtx<'_>, batch: Vec<TypeRegistration>,
        options: TypeRegistrationOptions) -> Result<Vec<RegisteredType>, GraphStoreError>;
    async fn register_types(&self, ctx: &StoreCtx<'_>, batch: Vec<TypeRegistration>)
        -> Result<Vec<TypeRecord>, GraphStoreError> { /* provided */ }
    async fn get_type(&self, ctx: &StoreCtx<'_>, id: &GtsTypeId)
        -> Result<TypeRecord, GraphStoreError>;
    async fn list_types(&self, ctx: &StoreCtx<'_>, query: TypeQuery)
        -> Result<Page<TypeRecord>, GraphStoreError>;
    /// Resolve GTS patterns (as strings, parsed by the platform matcher) to
    /// the set of registered types they cover, so a caller's type filter and
    /// an authorizing permission's pattern can be intersected on one
    /// representation.
    async fn resolve_type_set(&self, ctx: &StoreCtx<'_>, patterns: &[String])
        -> Result<TypeIdSet, GraphStoreError>;
    /// The rows of the readiness matrix only the store can answer (database,
    /// migrations, traversal backend). Takes no `StoreCtx`: readiness is
    /// reached before authentication.
    async fn probe_readiness(&self) -> Vec<ComponentReadiness>;

    // --- source namespaces (fr-source-ownership) ------------------------
    async fn list_source_namespaces(&self, ctx: &StoreCtx<'_>)
        -> Result<Vec<SourceNamespaceOwner>, GraphStoreError>;
    /// The only way a namespace changes hands; authorized as ontology
    /// administration, not as a write.
    async fn transfer_source_namespace(&self, ctx: &StoreCtx<'_>, namespace: &str,
        owner_principal: &str) -> Result<SourceNamespaceOwner, GraphStoreError>;

    // --- write ----------------------------------------------------------
    /// Nodes, edges and the idempotency record commit together or not at
    /// all. A replay of a recorded key returns `IngestOutcome { replayed: true }`
    /// without touching state. `embedding` carries one entry per node, in
    /// order: the vector to store if this request embedded, and the canonical
    /// hash of its input either way — a store composes and embeds nothing,
    /// so ingest and query cannot diverge (Embedding Coordinator).
    async fn ingest(&self, ctx: &StoreCtx<'_>, req: IngestRequest, embedding: EmbeddingPlan)
        -> Result<IngestOutcome, GraphStoreError>;
    /// Tombstone a node with its incident edges, or a single edge (an edge
    /// only when both endpoints are visible under the scope).
    async fn soft_delete(&self, ctx: &StoreCtx<'_>, req: DeleteRequest)
        -> Result<DeleteOutcome, GraphStoreError>;

    // --- labels ---------------------------------------------------------
    async fn upsert_label(&self, ctx: &StoreCtx<'_>, label: LabelSpec)
        -> Result<LabelRecord, GraphStoreError>;
    async fn delete_label(&self, ctx: &StoreCtx<'_>, id: LabelId)
        -> Result<RevisionOutcome, GraphStoreError>;
    async fn list_labels(&self, ctx: &StoreCtx<'_>)
        -> Result<Vec<LabelRecord>, GraphStoreError>;
    async fn assign_labels(&self, ctx: &StoreCtx<'_>, req: LabelAssignment)
        -> Result<RevisionOutcome, GraphStoreError>;

    // --- read -----------------------------------------------------------
    /// Open a snapshot for a compound read. Every subsequent call carrying it
    /// in `StoreCtx` observes one graph state.
    async fn begin_read(&self, ctx: &StoreCtx<'_>)
        -> Result<ReadSnapshot, GraphStoreError>;
    /// Release a snapshot. Whatever holds it — a transaction, a copy — is held
    /// until this is called, so the gateway calls it on every path out of a
    /// compound read, including the failing ones.
    async fn end_read(&self, snapshot: ReadSnapshot) -> Result<(), GraphStoreError>;
    async fn revision(&self, ctx: &StoreCtx<'_>)
        -> Result<GraphRevision, GraphStoreError>;
    async fn get_node(&self, ctx: &StoreCtx<'_>, key: &NodeKey, adjacency_limit: u32)
        -> Result<NodeView, GraphStoreError>;
    /// One edge as an element. An edge either of whose endpoints the scope
    /// does not admit reads as absent: the authorized graph is the induced
    /// subgraph, and an edge is a statement about two nodes.
    async fn get_edge(&self, ctx: &StoreCtx<'_>, key: &EdgeKey)
        -> Result<EdgeView, GraphStoreError>;
    async fn hydrate_nodes(&self, ctx: &StoreCtx<'_>, ids: &[NodeId])
        -> Result<Vec<NodeView>, GraphStoreError>;
    /// Each live node's type without its row, so a type-filtered read
    /// hydrates only what it returns and charges every row it reads. Optional:
    /// the default is `Unsupported`, and the gear then filters after
    /// hydration -- the same answer, at the cost of rows read and discarded.
    async fn node_types(&self, ctx: &StoreCtx<'_>, ids: &[NodeId])
        -> Result<Vec<(NodeId, GtsTypeId)>, GraphStoreError> { /* Unsupported */ }
    /// One call, not one per arm: the scope must apply inside each arm before
    /// UNION, ranking and LIMIT, and RRF needs each arm's ranks. Exposing the
    /// arms separately would let a caller assemble them in an order that
    /// authorizes correctly and ranks wrongly, or the reverse. `vector` is
    /// the query's embedding, computed by the coordinator with the same
    /// provider ingest used; `None` for a lexical-only search.
    async fn search(&self, ctx: &StoreCtx<'_>, req: SearchRequest, vector: Option<VectorArm>)
        -> Result<SearchResponse, GraphStoreError>;
    /// The platform page (`toolkit_odata::Page`): items and cursors, no
    /// revision — the revision rides on each row's envelope.
    async fn project_table(&self, ctx: &StoreCtx<'_>, req: ProjectionRequest)
        -> Result<toolkit_odata::Page<NodeRow>, GraphStoreError>;
    /// Node keys with their type and typed edge pairs, tombstoned rows
    /// excluded, paged. This is the *capability*; how it is exposed depends on
    /// the store. The intended shape for the built-in PostgreSQL store is the
    /// read-only role the analytics gear queries directly, because
    /// serializing a million-node topology across an API on every
    /// recomputation is the cost graph-analytics ADR-0001 rejected. A store
    /// that cannot expose it declares the capability absent, and analytics is
    /// then unavailable in that deployment (graph-analytics ADR-0002). **The
    /// shipped built-in store declares it absent** — the role and grant are
    /// not built yet (`fr-analytics-topology` is deferred), and the method
    /// answers `Unsupported`.
    async fn load_topology(&self, ctx: &StoreCtx<'_>, req: TopologyRequest)
        -> Result<TopologyPage, GraphStoreError>;

    // --- keys and vectors (added while building) -------------------------
    /// Producer keys to internal ids under the scope; unknown and
    /// unauthorized keys are absent alike (anti-enumeration). What traversal
    /// seeds resolve through.
    async fn resolve_node_ids(&self, ctx: &StoreCtx<'_>, keys: &[NodeKey])
        -> Result<Vec<(NodeKey, NodeId)>, GraphStoreError>;
    /// The stored input hash and current epoch of each key's vector,
    /// index-aligned with `keys`, so the coordinator embeds only what changed.
    async fn embedding_state(&self, ctx: &StoreCtx<'_>, keys: &[NodeKey])
        -> Result<Vec<Option<EmbeddingState>>, GraphStoreError>;
}
```

**Found while building the prototype: the listing above is the shipped trait,
not the first draft.** Building the coordinator moved embedding out of the
store (`ingest` takes an `EmbeddingPlan`, `search` a `VectorArm`), type
evolution made `register_types_with` the required method, and readiness,
source namespaces, key resolution and vector state each needed a method the
first draft did not have. An external `GraphStoreV1` implementation is written
against `graph-storage-sdk::plugin_api`, which is the authority; this listing
is kept in step with it.

The five obligations of `cpt-cf-graph-storage-contract-graph-store-plugin` are
carried by specific methods, and each is asserted by the conformance suite
against both the built-in store and the fake:

| Obligation | Carried by | What the suite asserts |
|---|---|---|
| Batch atomicity across nodes, edges and the idempotency record | `ingest` | A batch failing partway leaves no node, edge or idempotency record |
| Single-writer serialization per scope identity, held until durable | `ingest` with `req.replace_scope` | Two concurrent replacements of one scope serialize rather than union |
| Monotonic generation fencing under that serialization | `ingest` with `req.replace_scope.generation` | An older generation is rejected; an equal one with different content conflicts |
| A node with a live incident edge cannot be removed | `soft_delete` | A node delete tombstones its incident edges, or the call fails; never a node without them |
| One snapshot across every arm of one read | `begin_read` + `StoreCtx::snapshot` | Two arms of one search, and a hydration after it, observe one revision |

An implementation that cannot provide an obligation declares the corresponding
capability absent in `StoreCapabilities` and returns
`GraphStoreError::Unsupported` from the affected method. It does not implement a
weaker version — a silently weakened guarantee is worse than an absent
capability, because the gear can route around the second and not the first.

**Found while building the prototype: the built-in store declines the snapshot
obligation.** A true repeatable-read snapshot needs one transaction held across
the several calls that share it. The secure ORM's transaction API owns its
transaction for the duration of a single closure and the runner is sealed, so a
gear has no way to keep one alive between trait calls — the prototype's
PostgreSQL store therefore declares `snapshots` absent and `begin_read` returns
the revision observed when the read began, with the arms not isolated from a
concurrent commit. This is the mechanism above working as intended rather than
an exception to it: the capability is declared absent instead of approximated,
and the in-memory fake does honour the obligation, so the conformance case still
has a passing implementation and the asymmetry is visible rather than assumed.
Closing it needs a platform API for a caller-held snapshot handle; until then a
deployment that requires cross-arm isolation cannot get it from the built-in
store.

##### `GraphEngineV1`

```rust
#[async_trait]
pub trait GraphEngineV1: Send + Sync + 'static {
    fn capabilities(&self) -> EngineCapabilities;

    /// The (source epoch, graph revision) this engine has applied. The epoch is
    /// a non-reusable timeline identifier, so a projection that survived a
    /// point-in-time restore of the source database is detected rather than
    /// served.
    async fn cursor(&self, ctx: &StoreCtx<'_>) -> Result<EngineCursor, GraphEngineError>;

    /// Directed one-hop expansion of an authorized frontier. Chained by the
    /// caller with per-hop dedup; the engine never expands beyond one hop, so
    /// budgets and authorization are re-evaluated between hops rather than
    /// inside an opaque traversal.
    async fn expand(&self, ctx: &StoreCtx<'_>, req: ExpandRequest)
        -> Result<ExpandResponse, GraphEngineError>;

    /// Declared capabilities only; otherwise `GraphEngineError::Unsupported`.
    async fn shortest_path(&self, ctx: &StoreCtx<'_>, req: ShortestPathRequest)
        -> Result<PathResponse, GraphEngineError>;
    async fn match_pattern(&self, ctx: &StoreCtx<'_>, req: PatternRequest)
        -> Result<PatternResponse, GraphEngineError>;
}

pub struct ExpandRequest {
    pub frontier: Vec<NodeId>,
    pub direction: Direction,          // explicit; there is no "undirected" shorthand
    pub edge_types: Option<TypeIdSet>, // per-hop restriction
    pub discriminators: Option<Vec<String>>, // per-hop restriction; never matches NULL
    pub labels: Option<LabelFilter>,   // per-hop restriction
    pub budget: HopBudget,             // frontier cap and edges scanned
    pub with_degrees: bool,            // fill `degrees` below; costs a second scoped read
}

pub struct ExpandResponse {
    pub reached: Vec<NodeId>,
    pub degrees: Vec<u32>,                   // index-aligned with `reached`; empty unless asked
    pub edges: Vec<EdgeRef>,
    pub truncated: Option<TruncationReason>, // never silent
    pub served_by: HopBackend,               // Pattern | TwoQuery — which path answered
}
```

**Found while building the prototype: the degree a projection ranks by is the
engine's to report.** Degree-ordered retention is what keeps a hub's
neighborhood useful when the node budget cuts it
(`cpt-cf-graph-storage-fr-neighborhood-projection`), and nothing above this
port can compute it: a reached node is an internal id while an `EdgeRef` names
its endpoints by producer key, so joining them costs another read. It also has
to be the neighbour's *own* connectivity rather than the number of edges tying
it to this frontier — at depth one those are all exactly one, so the cheap
count ranks a hub's neighbours arbitrarily, which is the failure the
requirement exists to prevent. Every edge counted has passed the caller's
scope, so this is the degree inside the authorized subgraph (§ Authorization
Model). It is opt-in because it is a second scoped read that a traversal, whose
caller post-processes the whole region, has no use for.

**Found while building the prototype: the caller deduplicates edges, not just
nodes.** `expand` reports the edges it traversed for one frontier, and an edge
is incident to both of its endpoints — so a walk that visits both meets it
twice, once expanding the source and once expanding the destination. Per-hop
node dedup does not remove it, because the two sightings happen on different
hops. The chaining caller therefore keys seen edges as well as seen nodes;
without that, a two-hop walk of `a → b → c` reports `a → b` twice and anything
drawing or counting the result is wrong.

When an engine cannot enforce a scope property it returns
`GraphEngineError::ScopeNotEnforceable` rather than executing with a weaker
predicate. `ExpandResponse` carries `served_by`, the backend that answered.

##### `EmbeddingProviderV1`

```rust
#[async_trait]
pub trait EmbeddingProviderV1: Send + Sync + 'static {
    /// Model artifact and version or hash, tokenizer artifact, preprocessing
    /// and pooling configuration — not just a dimension. Two providers with the
    /// same dimension and different identities produce incomparable vectors,
    /// which is invisible at write time and wrong at query time.
    fn embedding_space(&self) -> &EmbeddingSpaceId;
    fn dimension(&self) -> u32;

    /// Batched, not per item: the batch is where a remote provider's round trip
    /// is amortized, and per-item calls would multiply the deadline problem by
    /// the batch size.
    async fn embed(&self, req: EmbedRequest) -> Result<EmbedResponse, EmbeddingProviderError>;

    async fn health(&self) -> Result<(), EmbeddingProviderError>;
}

pub struct EmbedRequest {
    pub inputs: Vec<String>,
    pub budget: RemainingBudget,
    pub cancel: CancellationToken,
}

pub struct EmbedResponse {
    /// Aligned with `inputs` by index; a provider that cannot return one vector
    /// per input fails the call rather than returning a short vector.
    pub vectors: Vec<Vec<f32>>,
    /// Echoed so a mismatch is caught at use, not only at configuration.
    pub space: EmbeddingSpaceId,
}
```

A provider failure maps to `unavailable` and fails the ingest batch. It is never
downgraded to an unembedded write, because a node that exists without its vector
is invisible to vector search while looking present on every other path.


### 3.4 Internal Dependencies

- `toolkit` (gear macro, lifecycle, OperationBuilder, ClientHub), `toolkit-db`/SecureORM (Scopable entities, DBRunner, SecureTx), `toolkit-gts` (identifier grammar, UUIDv5, schema/instance registration), `toolkit-odata` (tabular projection filtering), `toolkit-canonical-errors` (SDK error surface).
- **Not a dependency of the shipped gear**: scoped CTEs in the secure ORM (`toolkit-db` PR #4584, secure-orm ADR-0001). Every hop is two scoped queries; a single-statement CTE hop is a later option (§ Traversal Backend Sketch).
- Platform gears: authz-resolver (PDP), types-registry (base ontology and permission instances), file-storage (heavy-content references only — the gear stores identifiers, consumers resolve them).

### 3.5 External Dependencies

- PostgreSQL 16+ with pgvector (storage; HNSW cosine indexes).
- ONNX Runtime and a MiniLM-class sentence-embedding model (default embedding plugin), or a remote inference endpoint (alternative plugin), per ADR-0004.

### 3.6 Interactions & Sequences

#### Batch Ingest with Scope Replacement

**ID**: `cpt-cf-graph-storage-seq-ingest-batch`

**Actors**: `cpt-cf-graph-storage-actor-producer-gear`

```
1. Producer calls ingest (nodes, edges, options)        [REST or SDK client]
2. AuthN/AuthZ: ingest permission, tenant scope         [REST API / Local Client]
3. Validate batch: GTS chains, endpoint constraints,    [Ingest Pipeline +
   payload ceiling, key derivation                       Ontology Registry]
4. Chunk long content deterministically; the new set    [Chunker]
   is exact — previous chunks absent from it are
   deleted in the same transaction
5. Compose search texts; batch-embed nodes + chunks     [Embedding Coordinator]
   (skipped when embed=false; existing vectors kept)
6. One transaction:                                     [Storage Layer]
   idempotency-key check (replay recorded outcome if hit)
   + scope lock and generation compare-and-update
   + batched upserts (nodes, edges, chunks; endpoint
     locks per Concurrent Ingest Protocol)
   + phantom materialization
   + scope replacement (static rows only; explicit
     ordered deletes - edges first, then nodes with
     no remaining analysis-originated edge - never
     relying on cascade)
   + graph revision bump only when stored state
     actually changed (a converging no-op replay
     leaves the revision, and metric caches, intact)
   + idempotency record write
7. Return per-item results, phantom list, revision
```


#### Worked Example: One Ingest, End to End

**ID**: `cpt-cf-graph-storage-seq-ingest-worked-example`

The table above says which operations exist; this traces one of them all the way
through, because the questions that decide an implementation — where the
idempotency key lives, which permission is checked, where the scope reaches the
data, what a partial failure looks like — are not answerable from an endpoint
list. Ingest is the richest operation, so it is the one worked out here. Types
are from § 3.1's worked producer example.

**1. The request.** The idempotency key is a header, the platform's
`Idempotency-Key`, so the platform retry layer can see it and decide whether the
request is safely retryable at all; the canonical request hash is computed over
the body. Everything else is body, including scope replacement and its
generation:

The hash is taken over a canonical rendering of that body, not over the bytes
as they arrived. Object members are sorted, and a whole number is folded onto
one spelling, so a producer whose serializer writes `1.0` or `1e2` where an
earlier attempt wrote `1` or `100` still retries the same request rather than
colliding with its own key. A number too large for an `f64` to separate from
its neighbour is left exactly as it was parsed. This makes request identity
deliberately coarser than payload equality — `{"n": 1}` and `{"n": 1.0}` are
one request, while the two stored payloads would not compare equal — which is
the intended direction: a replay answers with the first attempt's recorded
outcome and never applies the second body, so the first spelling to arrive is
the one that persists.

```http
POST /api/graph-storage/v1/ingest
Authorization: Bearer <token>
Idempotency-Key: 2f8a1c04-6d13-4a5b-9e77-c0a1b2d3e4f5
Content-Type: application/json
```
```jsonc
{
  "options": {
    "embed": true,               // false skips embedding; existing vectors are kept, not cleared
    "create_phantoms": true,     // false makes an edge to an unknown key a per-item error
    "report_per_item": false     // aggregate counts on success; errors are always per item
  },
  "replace_scope": {             // omit entirely for an additive ingest
    "attribute": "repository",
    "value": "acme/infra",
    "generation": 4711           // monotonic per scope; an older one is rejected as stale
  },
  "nodes": [
    {
      "node_key": "finding:acme:SEC-014:a1b2c3",
      "type_id": "gts.cf.core.graph.node.v1~cf.core.graph.owned_node.v1~acme.sec._.finding.v1~",
      "name": "Hardcoded credential in deploy script",
      "expected_version": 3,     // optional compare-and-set; a mismatch rejects the batch
      "payload": {
        "severity": "high",
        "rule_id": "SEC-014",
        "repository": "acme/infra",
        "title": "Hardcoded credential",
        "description": "A long-lived token is written into deploy.sh ..."
      }
    }
  ],
  "edges": [
    {
      "type_id": "gts.cf.core.graph.edge.v1~cf.core.graph.analysis_edge.v1~acme.sec._.introduced_by.v1~",
      "src_node_key": "finding:acme:SEC-014:a1b2c3",
      "dst_node_key": "commit:github:acme/infra:a1b2c3",
      "payload": {
        "provenance": {
          "produced_by": { "subject_id": "svc:acme-blame-analyzer" },
          "method": "git-blame",
          "produced_at": "2026-08-24T09:14:02Z",
          "confidence": 0.82
        }
      }
    }
  ]
}
```

The edge carries no `id`: it is derived by the gear from type, endpoints and
discriminator. The commit node is not in this batch — if it has not been
ingested yet it materializes as a phantom, which is why endpoint constraints are
checked against the *materialized* type and not against the request.

**2. Security.** The permission is `write` on ResourceType *graph node*, and
edges authorize through both endpoints (Authorization Model). The decision is
resolved once, from the PDP, for this request — never reused from a previous one
and never skipped because the `(tenant, type)` pair already exists locally.

The PolicyEnforcer-backed application service sits **below** both adapters, not
inside either: the REST handler and the ClientHub local client each build a
SecurityContext and call the same service, so neither owns a permission check.
Nothing differs on the in-process path — same decision, same admission limits,
same error mapping — and REST/ClientHub parity is asserted in the contract
suite rather than assumed. A caller whose PDP decision is, say, *write on
findings in repositories the caller owns* gets a compiled `AccessScope`
expressing that constraint; a constraint that cannot be represented in SQL for
the target entity fails closed rather than degrading to tenant-only filtering.

**3. Where the scope reaches the data.** Not at the edge and not as a
post-filter. The compiled scope is a mandatory input to `GraphStoreV1`, so it is
present in the statements themselves: the endpoint-existence and
endpoint-constraint checks run under it, so an unauthorized endpoint is
indistinguishable from a missing one; the upsert is scoped, so writing outside
the scope is not a rejected statement but an impossible one; and scope
replacement can only delete rows the caller could have written.

**4. Plugins.** Three are involved, and their failure modes differ:

- The **embedding provider** is called once per batch, not per node, with the
  *remaining* deadline budget rather than a fresh timeout — the absolute
  deadline created at admission is what every subsequent step spends from. A
  provider failure maps to `unavailable` (`DEPENDENCY_UNAVAILABLE`) and fails the
  batch; it is never silently downgraded to an unembedded write, because a node
  that exists without its vector is invisible to vector search while looking
  present everywhere else.
- The **store** is `GraphStoreV1`, resolved at gear init through the plugin
  selector; the built-in PostgreSQL store is the default instance and is
  registered exactly like an external one.
- The **graph engine** is not involved in ingest at all. It is selected the same
  way and used by traversal.

**5. Traversal path.** Not exercised by ingest — recorded here because the
question was asked against this example. A read that does traverse takes the
two-query hop whatever the configuration and the caller's scope; every
statement of the hop applies the caller's `AccessScope`.

**6. The response.** Success, with `report_per_item` unset (this is the wire
shape; an earlier draft of this example sketched nested `nodes`/`edges` count
objects and a `phantoms_materialized` key list, which is not what shipped):

```jsonc
{
  "revision": { "source_epoch": 1, "revision": 90412 }, // unchanged if the batch converged without writing
  "replayed": false,               // true when a recorded idempotency receipt answered the call; the revision and counts are then the first commit's, not the graph's now
  "counts": {
    "nodes_inserted": 0, "nodes_updated": 1, "nodes_unchanged": 0,
    "edges_inserted": 1, "edges_updated": 0, "edges_unchanged": 0,
    "phantoms_created": 1,         // the commit node, materialized as a phantom by this edge
    "phantoms_materialized": 0,
    "scope_removed_nodes": 2,      // static content the replacement removed; 0 without replace_scope
    "scope_removed_edges": 5
  },
  "per_item_nodes": null,          // with report_per_item: ["inserted" | "updated" | "unchanged" | "materialized"] per node, in batch order
  "per_item_edges": null           // likewise per edge; both absent on a replayed call (the receipt keeps counts, not lists)
}
```

And a validation failure: the platform's RFC 9457 problem document
(`invalid_argument`, HTTP `400` — the platform maps that category to 400, not
422), with one field violation per failed item. The field names the
collection, the index and the JSON pointer; the reason is the stable
`SCHEMA_VIOLATION`:

```jsonc
{
  "type": "…invalid_argument…",
  "title": "Invalid argument",
  "status": 400,
  "detail": "…",
  "instance": "/api/graph-storage/v1/ingest",
  "trace_id": "0af7651916cd43dd8448eb211c80319c",
  "field_violations": [
    {
      "field": "nodes[0]/payload/severity",
      "description": "\"critical-ish\" is not one of \"low\", \"medium\", \"high\", \"critical\"",
      "reason": "SCHEMA_VIOLATION"
    },
    {
      "field": "edges[0]/payload/provenance/produced_at",
      "description": "required property missing",
      "reason": "SCHEMA_VIOLATION"
    }
  ]
}
```

The item's GTS type is not a separate member of the violation — it is
recoverable from the request at the named index — which is narrower than the
"(item index, GTS type, JSON pointer, message)" § 3.3 promised.

The batch is atomic, so a per-item error list describes what was rejected, never
what was partially applied. Conflicts are a different problem type from
validation — a node upserted with a different type, an expected version that no
longer matches, an idempotency key reused with a different body, a stale scope
generation — so a producer can react mechanically (rebase, drop the stale run,
back off) instead of parsing prose.

#### Hybrid Search

**ID**: `cpt-cf-graph-storage-seq-hybrid-search`

**Actors**: `cpt-cf-graph-storage-actor-data-analyst`, `cpt-cf-graph-storage-actor-consumer-gear`

```
1. Query arrives with type filters and limits
2. Query text embedded via active provider              [Embedding Coordinator]
3. Lexical arm and vector arm run independently         [Search Service]
   (each over nodes UNION chunks, tenant-scoped,
    type-family filters applied in SQL)
4. Chunk hits fold to parent nodes (best chunk kept)
5. RRF fusion; hits report arms and per-arm ranks
6. Ranked nodes returned with snippets and payloads
```

#### UI Neighborhood Exploration

**ID**: `cpt-cf-graph-storage-seq-ui-neighborhood`

**Actors**: `cpt-cf-graph-storage-actor-graph-explorer`

```
1. UI requests neighborhood(node_key, depth<=3, budget)
2. Depth-bounded breadth-first expansion                [Traversal Service]
   (iterative scoped hops, tenant predicate, edge-type filters)
3. Degree-ordered retention within node budget;         [Projection Service]
   phantoms excluded if requested; seeds always kept
4. Optional metric annotations, only from a cache entry   [Projection Service]
   at the revision this read observed; unannotated and
   flagged if the analytics gear is absent (graph-analytics ADR-0002)
5. Subgraph + truncation status returned for rendering
```

#### Soft Delete of a Node

**ID**: `cpt-cf-graph-storage-seq-soft-delete`

**Actors**: `cpt-cf-graph-storage-actor-producer-gear`, `cpt-cf-graph-storage-actor-platform-admin`

```
1. DELETE node(node_key)
2. Authorize delete on the node's scope               [PolicyEnforcer]
3. In one transaction:                                [Ingest Pipeline]
   a. tombstone the node
   b. tombstone every incident edge, analysis included
      (endpoint FKs are ON DELETE RESTRICT; provenance
       rows stay with their edge)
   c. increment the graph revision if anything changed
4. Already-tombstoned -> no-op, revision untouched
5. Vector and full-text entries are left in place;
   the tombstone filter removes the row from every
   result before ranking, reconciliation happens at purge
```

### 3.7 Database schemas & tables

- [x] `p1` - **ID**: `cpt-cf-graph-storage-db-schema`

Single PostgreSQL schema; all tables tenant-scoped; vector dimension fixed by migration and verified at readiness. Index plan: composite edge indexes (tenant, src) / (tenant, dst) / (tenant, gts_edge_type_id); GIN over generated tsvectors; expression/GIN indexes over the payload paths a type declares in its `index` trait; HNSW cosine indexes over embeddings. Every read-path index is partial on `deleted_at IS NULL` (Soft Delete).

The gear creates no property graph: `m0002` is a no-op, and `m0010` drops `kb` from a database that an earlier release created on a PostgreSQL 19 beta.

**Found while building the prototype: which tables the migrations create.** `gts_type`, `node`, `edge`, `source_namespace_owner`, `graph_meta`, `ingest_idempotency`, `scope_registry`, `embedding_space` and `tenant_offboarding`. `chunk`, `label`, `label_assignment` and `ingest_audit` are specified below and not created: chunking, labels and the audit record are deferred (README § Known limitations).

`tenant_id` is the designated partition key and participates in every primary, unique, and foreign-key contract from day one (e.g., nodes are unique on `(tenant_id, node_key)` and edges reference `(tenant_id, node_id)`), so adopting PostgreSQL partitioning at scale is a physical reorganization, not an identity migration (ADR-0001 § scale envelope). `metrics_cache` is written by the analytics gear and its growth is bounded by that gear's retention limits (graph-analytics ADR-0002); this gear reads it for annotation only.

**Found while building the prototype: two PostgreSQL details this schema
depends on.**

- **A RESTRICT refusal reports two different SQLSTATEs by major.** PostgreSQL 18
  gave `ON DELETE RESTRICT` its own code: a refusal arrives as `23001`
  (`restrict_violation`) on 18 and later, and as `23503`
  (`foreign_key_violation`) on 17 and earlier — `NO ACTION` still reports
  `23503` everywhere. The endpoint FKs above are RESTRICT, so a classifier that
  knows only `23503` reports "internal error" on exactly the deployments this
  gear targets. Both codes must classify as a foreign-key violation. This is
  pure PostgreSQL, unrelated to the graph features, and any gear on 18+ with
  RESTRICT keys meets it.
- **The text-search configuration cannot be a bound parameter.**
  `websearch_to_tsquery` takes a `regconfig`, not text, so binding the
  configuration name fails at runtime with "function
  websearch_to_tsquery(text, text) does not exist". The name is a compile-time
  constant shared with the index migration rather than caller data, so it is
  written into the statement while the caller's query text stays bound — which
  is also what keeps the predicate and the GIN index on one expression.

#### Table: gts_type

**ID**: `cpt-cf-graph-storage-dbtable-gts-type`

The gear's per-tenant type catalogue. It exists for two reasons, both
measurable: interning, so every node and edge row carries a 4-byte reference
instead of a 16-byte UUID or a GTS identifier of up to 1024 characters; and the
chain-resolved schema and traits, so a 10,000-item batch validates without a
registry round trip per item. **Today it is the authority for producer types**:
ingest validates against it and producers register with the gear only, because
types-registry holds global entities alone until its P1. The target is the
reverse — the registry authoritative and this table its projection — reached in
the stages of ADR-0007 (`cpt-cf-graph-storage-adr-types-registry-staging`). The base ontology rows are byte-identical to the
schemas the registry seeds from the gear's inventory.

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| id | INTEGER | Interned surrogate; **PK (tenant_id, id)** |
| gts_type_uuid | UUID | Deterministic UUIDv5 of the GTS identifier; **UNIQUE (tenant_id, gts_type_uuid)** |
| gts_type_id | TEXT | GTS identifier, for logs and API responses; **UNIQUE (tenant_id, gts_type_id)** |
| kind | TEXT | node / edge / attribute |
| type_schema | JSONB | The type's draft-07 JSON Schema |
| effective_traits | JSONB | Trait values resolved across the derivation chain (Base Ontology GTS Schemas) |
| created_at | TIMESTAMPTZ | Registration time |
| revision | INTEGER | Which definition of this identifier is in force: `1` until the type is first updated in place, one more per admitted update (ADR-0006, types-registry ADR-0005) |
| updated_at | TIMESTAMPTZ | When the definition last moved; equals `created_at` for a type that was never updated |

**Naming rule.** The interned surrogate is referenced as `gts_<entity>_type_id`
(`node.gts_node_type_id`, `edge.gts_edge_type_id`); the GTS identifier and its
UUID live only in this table and are always prefixed `gts_type_`. A value in a
SQL log is then unambiguous on sight: `gts_node_type_id = 7` is an interned
node-type reference, `gts_type_id = 'gts.cf.…'` is an identifier. `INTEGER`
rather than `SMALLINT` because each registered minor version is its own row, and
32,767 types per tenant is not a ceiling worth discovering in production; at
PostgreSQL row alignment the two are the same size in these tables anyway.

**A row per identifier, revisions within it (ADR-0006).** "Each registered minor
version is its own row" holds per *identifier*: a minor-bearing identifier is
immutable and keeps its own row, while a major-only identifier names a mutable
logical entity (types-registry ADR-0004) whose row carries successive
definitions, counted by `revision`. The retained revisions themselves are not
stored: this is the counter, not the history table ADR-0005 describes.

#### Table: node

**ID**: `cpt-cf-graph-storage-dbtable-node`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| id | BIGINT | Internal id; **PK (tenant_id, id)** |
| node_key | TEXT | Producer-supplied stable key; **UNIQUE (tenant_id, node_key)** |
| gts_node_type_id | INTEGER | **FK (tenant_id, gts_node_type_id) -> gts_type (tenant_id, id)** |
| version | BIGINT | Moves on every write that changes the row; the target of a producer's `expected_version` compare-and-set |
| name | TEXT | Display name |
| payload | JSONB | GTS-validated attributes (ceiling-bounded) |
| search_text | TEXT | Composed vectorizable text |
| search | TSVECTOR generated | Lexical index source |
| embedding | VECTOR(dim) | Node embedding (nullable) |
| embedding_epoch / embedding_input_hash | BIGINT / TEXT | Embedding-space epoch the vector belongs to and the canonical hash of its input (staleness detection) |
| source_namespace | TEXT | Source namespace for reference nodes; `NULL` for owned nodes |
| owner_principal | TEXT | Producer principal that created the row; immutable after insert (§ Authorization Model) |
| created_at / updated_at | TIMESTAMPTZ | Timestamps |
| created_by_subject_id / created_by_subject_type | UUID / TEXT | Subject that first wrote the row (§ API element envelope) |
| updated_by_subject_id / updated_by_subject_type | UUID / TEXT | Subject of the most recent write |
| deleted_at | TIMESTAMPTZ | Soft-delete tombstone; `NULL` for live rows (Soft Delete Contract) |
| deleted_by_subject_id / deleted_by_subject_type | UUID / TEXT | Subject that tombstoned the row; `NULL` while live |

`source_namespace` and `owner_principal` are written once, on insert, and never
by an upsert; the ingest path compares against the registry instead. A companion
`source_namespace_owner` registry table binds namespaces to producer principals
per tenant and is the authority the comparison consults.

#### Table: source_namespace_owner

**ID**: `cpt-cf-graph-storage-dbtable-source-namespace-owner`

Named by the paragraph above and left unspecified in the first draft; the
columns are below. One row per `(tenant, namespace)`, where the namespace is the
`source.system` value of a reference node's identity triple.

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; **PK (tenant_id, namespace)** |
| namespace | TEXT | The `source.system` value the boundary is drawn around |
| owner_principal | TEXT | The producer principal entitled to write it **now** |
| claimed_at | TIMESTAMPTZ | When it was first claimed |
| previous_owner | TEXT | Whom it was taken from, set only by a transfer; `NULL` otherwise |
| transferred_at | TIMESTAMPTZ | When it last changed hands; `NULL` if never |
| transferred_by_subject_id / transferred_by_subject_type | UUID / TEXT | The subject that performed the transfer — the audit of the one act that can move the boundary |

**Why the registry and not `node.owner_principal` is the authority.** The column
records who *created* a row and is immutable, so consulting it would make a
transfer unusable: the new owner could not touch a row the previous one wrote.
The registry answers "who may write this namespace now", the column answers
"who wrote this row", and a transfer changes the first without rewriting the
second. A claim is `INSERT … ON CONFLICT DO UPDATE SET owner_principal =
source_namespace_owner.owner_principal` — a no-op write that takes the row lock,
so two producers claiming one namespace in the same instant serialize and the
loser is told it is forbidden rather than both believing they own it.

#### Table: edge

**ID**: `cpt-cf-graph-storage-dbtable-edge`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| id | BIGINT | Internal id; **PK (tenant_id, id)** |
| edge_key | TEXT | Deterministic hash of type, src, dst, discriminator; **UNIQUE (tenant_id, edge_key)** |
| gts_edge_type_id | INTEGER | **FK (tenant_id, gts_edge_type_id) -> gts_type (tenant_id, id)** |
| discriminator | TEXT | Producer-supplied disambiguator for parallel edges of one type between one pair; part of the `edge_key` derivation; `NULL` when absent |
| src_node_id / dst_node_id | BIGINT | Endpoints; **FK (tenant_id, src/dst_node_id) -> node (tenant_id, id) ON DELETE RESTRICT** — deletion never cascades into edges, so an analysis edge can never be destroyed as a side effect of removing a static node |
| payload | JSONB | GTS-validated attributes incl. provenance |
| created_at / updated_at | TIMESTAMPTZ | Timestamps |
| created_by_subject_id / created_by_subject_type | UUID / TEXT | Subject that first wrote the row (§ API element envelope) |
| updated_by_subject_id / updated_by_subject_type | UUID / TEXT | Subject of the most recent write |
| deleted_at | TIMESTAMPTZ | Soft-delete tombstone; `NULL` for live rows (Soft Delete Contract) |
| deleted_by_subject_id / deleted_by_subject_type | UUID / TEXT | Subject that tombstoned the row; `NULL` while live |

An edge carries the same audit columns as a node. A re-synced static edge is
rewritten rather than versioned, so `updated_by` records the last producer to
assert it — which is the question asked when two producers claim the same
relationship.

#### Table: chunk

**ID**: `cpt-cf-graph-storage-dbtable-chunk`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| id | BIGINT | Internal id; **PK (tenant_id, id)** |
| node_id | BIGINT | Parent node; **FK (tenant_id, node_id) -> node (tenant_id, id)** |
| chunk_id | TEXT | Location-encoded identifier, unique within its parent node; **UNIQUE (tenant_id, node_id, chunk_id)** — identical section and offsets recur across nodes, so chunk identity is scoped to the parent |
| content | TEXT | Chunk text |
| content_hash | TEXT | Change detection |
| section / char_start / char_end | TEXT / INT / INT | Location |
| search | TSVECTOR generated | Lexical index source |
| embedding | VECTOR(dim) | Chunk embedding (nullable) |
| embedding_epoch / embedding_input_hash | BIGINT / TEXT | Embedding-space epoch and canonical input hash (staleness detection) |

#### Table: label

**ID**: `cpt-cf-graph-storage-dbtable-label`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| id | INTEGER | Interned surrogate; **PK (tenant_id, id)** |
| name | TEXT | Label name; **UNIQUE (tenant_id, name)** |
| description | TEXT | Free-form |
| style | JSONB | Display hints (colour, icon) — rendered by clients, never interpreted by the gear |
| applies_to | TEXT | node / edge / both |
| created_at | TIMESTAMPTZ | Registration time |

#### Table: label_assignment

**ID**: `cpt-cf-graph-storage-dbtable-label-assignment`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| label_id | INTEGER | **FK (tenant_id, label_id) -> label (tenant_id, id)** |
| object_kind | TEXT | node / edge |
| object_id | BIGINT | Internal id of the node or edge |
| attached_at | TIMESTAMPTZ | Attachment time |
| attached_by | TEXT | Attaching actor |

**PK (tenant_id, object_kind, object_id, label_id)**, with a secondary index on
`(tenant_id, label_id, object_kind, object_id)` so filtering by label is a range
scan rather than a scan of assignments. The assignment table is deliberately
relational rather than an array column on `node`: attach and detach must not
rewrite the node row, which would churn its tsvector and embedding columns and
make every label change look like a content change to the staleness detector.

#### Table: graph_meta

**ID**: `cpt-cf-graph-storage-dbtable-graph-meta`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope |
| key | TEXT | Meta key; **PK (tenant_id, key)** |
| value | JSONB | Meta value |

Two keys are normative. `graph_revision` is the per-tenant monotonic counter
advanced by every committed mutation. `source_epoch` is the deployment-wide,
non-reusable timeline identifier described in § Read Consistency Contract; it is
rotated by operator action before readiness after a restore or store replacement,
and it pairs with `graph_revision` in every revision-bound identity.

#### Table: ingest_idempotency

**ID**: `cpt-cf-graph-storage-dbtable-ingest-idempotency`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope |
| producer | TEXT | Producer identity (from the security context) |
| idempotency_key | TEXT | Producer-chosen key; **PK (tenant_id, producer, idempotency_key)** |
| request_hash | TEXT | Canonical hash of the ingest request |
| source_epoch | BIGINT | Epoch in force when the original request committed |
| graph_revision | BIGINT | Revision committed by the original request |
| response | JSONB | Recorded outcome returned to identical retries |
| created_at | TIMESTAMPTZ | Retention window anchor |

A receipt whose `source_epoch` is not the current one is treated exactly as an
expired receipt: the retry is `IDEMPOTENCY_KEY_EXPIRED` and requires
reconciliation, never automatic re-execution.

#### Table: scope_registry

**ID**: `cpt-cf-graph-storage-dbtable-scope-registry`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope |
| scope_attribute / scope_value | TEXT / TEXT | Canonical scope identity; **PK (tenant_id, scope_attribute, scope_value)** |
| owner_producer | TEXT | Producer owning this scope: the writing principal, taken from the security context. Empty means unclaimed — the next replacement adopts it, under this row's lock, as a source namespace is claimed by its first writer |
| generation | BIGINT | Highest accepted source generation (fencing) |
| request_hash | TEXT | Hash of the last accepted replacement snapshot |
| updated_at | TIMESTAMPTZ | Last accepted replacement |

Replacement transactions lock this row exclusively. Ordinary ingests do not lock it at all — the platform's secure ORM exposes no row-locking surface, so the shared mode the Concurrent Ingest Protocol describes is not available to them — and what keeps a replacement from undoing a concurrent ordinary write is instead that its removals re-check scope membership in the removing statement (Concurrent Ingest Protocol, point 3).

#### Table: tenant_offboarding

**ID**: `cpt-cf-graph-storage-dbtable-tenant-offboarding`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | The offboarded tenant; **PK** |
| deletion_generation | BIGINT | The generation the call carried, if any; recorded, not checked |
| fenced_at | TIMESTAMPTZ | When the tenant was fenced |
| completed_at | TIMESTAMPTZ | When its last row was removed; NULL while the deletion runs |
| removed | JSONB | Rows removed so far, per kind; a kind this build does not know is kept as written, a value that is not a count is corruption |
| failures | INTEGER | Failed steps in a row; reset by a step that runs |
| last_failure / last_failure_at | TEXT / TIMESTAMPTZ | The error class of the last failed step, and when |

Its presence fences the tenant (§ Tenant Offboarding and Deletion Monotonicity),
so it is never deleted. A partial index on `fenced_at WHERE completed_at IS NULL`
answers the worker's question, which deletions are still running.

#### Table: ingest_audit

**ID**: `cpt-cf-graph-storage-dbtable-ingest-audit`

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope |
| producer | TEXT | Producer identity |
| operation | TEXT | Operation kind (ingest, replace, replay, ...) |
| correlation | TEXT | Opaque request/trace correlation id |
| idempotency_digest / request_hash | TEXT / TEXT | Digest of the idempotency key; canonical request hash |
| scope_digest / generation | TEXT / BIGINT | Scope identity digest and source generation (when applicable) |
| revision_before / revision_after | BIGINT / BIGINT | Graph revision around the mutation |
| counts | JSONB | Per-entity-family inserted/updated/deleted/unchanged/materialized |
| outcome | TEXT | commit / replay / conflict / stale / rollback / problem type |
| created_at | TIMESTAMPTZ | Record time |

Payload-free by construction (Telemetry and Audit Contract); written in the ingest transaction for committed mutations.

#### Table: embedding_space

**ID**: `cpt-cf-graph-storage-dbtable-embedding-space`

| Column | Type | Description |
|--------|------|-------------|
| epoch | BIGINT | Embedding-space epoch; **PK**; a new epoch is opened by a model migration |
| identity_hash | TEXT | Canonical hash of the full identity below; what readiness compares against |
| model_artifact / tokenizer_artifact | TEXT / TEXT | Exact model and tokenizer artifact (name plus version or content hash) |
| preprocessing / pooling / normalization | JSONB | Declared preprocessing, pooling, and normalization configuration |
| dimension | INTEGER | Vector width, cross-checked against the column type |
| state | TEXT | active / migrating / retired |
| created_at / activated_at | TIMESTAMPTZ | Lifecycle timestamps |

A partial unique index on `(tenant_id) WHERE state = 'active'` makes the
one-active-space invariant a database constraint rather than a convention. The
table is deployment-wide in meaning and carries a `tenant_id` column holding the
nil UUID only because every runtime read goes through the scope-enforcing ORM
(the same device `graph_meta` uses).

This is the canonical durable location of the embedding-space identity. `node` and `chunk` carry an `embedding_epoch` column alongside `embedding` and the embedding-input hash: readiness compares the active provider's identity against the epoch its stored vectors reference, similarity search reads only vectors of the active epoch (never absent, stale, or previous-epoch ones), and the re-embedding lifecycle (ADR-0004) writes new-epoch vectors during backfill before an atomic cutover of `state`.

#### Table: analytics_job — moved

Owned by the `graph-analytics` gear (its ADR-0002) along with the metrics cache
table, the job state machine, lease recovery and the ownership tuple. This gear
neither writes nor reads the job table; it reads only the metrics cache, and only
for annotation.

#### Table: metrics_cache — owned by the analytics gear

**ID**: `cpt-cf-graph-storage-dbtable-metrics-cache`

Written only by the `graph-analytics` gear (its ADR-0002) and read here for
projection annotation. Its shape is recorded because this gear reads it and
because the schema lives in one database; its retention, publication rules and
`algorithm_contract_version` semantics belong to that gear.

| Column | Type | Description |
|--------|------|-------------|
| tenant_id | UUID | Tenant scope; part of every key |
| graph_revision | BIGINT | Revision the result was computed at |
| metric | TEXT | Metric name + canonicalized parameters |
| contract_version | INTEGER | Immutable algorithm contract version; **PK (tenant_id, graph_revision, metric, contract_version)** |
| payload | JSONB | Per-node metric values |
| computed_at | TIMESTAMPTZ | Computation time |

## 4. Additional context

### Prototype Lineage

The `studio-graph-storage` prototype validates this design's data model and retrieval stack. Deliberate departures: Apache AGE removed (ADR-0001), NetworkX replaced (graph-analytics ADR-0001), sentence-transformers replaced by the provider contract (ADR-0004), whole-payload GIN indexing replaced by trait-declared indexes (ADR-0003), and row-at-a-time writes replaced by batched statements (`cpt-cf-graph-storage-nfr-ingest-throughput`). Tenancy, access control, and pagination are new platform obligations the prototype did not carry.

### Phantom Materialization Contract

The transition `phantom -> concrete` (a real ingest arriving under a node key currently held by a phantom, `cpt-cf-graph-storage-fr-phantom-nodes`, ADR-0002) is governed by an atomic transition contract:

1. **Identity is preserved.** The phantom and the materialized node are the same row: same node key, same internal identifier. Incident edges are never rewritten, re-keyed, or re-created by the transition.
2. **Eligibility.** A phantom may materialize into any registered, non-abstract node type — the phantom is a typeless placeholder, and materialization is type assignment. The reverse transition (concrete to phantom) never happens; a later ingest that would only create a phantom for an existing concrete key is a no-op against that node.
3. **Incident-edge revalidation.** In the same transaction, every edge incident to the node is revalidated against the concrete type's endpoint constraints (edges attached while the node was a phantom could not be endpoint-checked). Any violation rejects the entire ingest batch with per-item errors naming the offending edges; nothing is mutated. Producers resolve the conflict by fixing the ontology or the batch, never by partial application.
4. **Atomicity.** Type assignment, payload validation, edge revalidation, and the write commit or roll back as one transaction. No intermediate state (typed node with unrevalidated edges, half-assigned payload) is ever observable by concurrent readers.
5. **Concurrency and idempotency.** Materialization serializes on the node row via the per-tenant node-key uniqueness constraint: concurrent phantom creation and materialization (or two concurrent materializations) resolve deterministically — one transaction wins, the other observes the winner's committed state and proceeds as an upsert (or retries on serialization failure). Re-ingesting the same concrete node is a converging no-op.

Consequences for shapes outside the happy path: a second edge referencing the same missing key reuses the existing phantom (no duplicate placeholders); scope replacement treats phantoms as static content (a phantom whose last referencing edge is deleted is subject to the retention policy tracked in PRD § Open Questions).

### Concurrent Ingest Protocol

A single database transaction serializes rows, not intentions: batch-level validation runs against a snapshot, commit outcomes can be lost on the network, and lock acquisition order says nothing about source freshness. The protocol below is what makes the PRD's convergence promises (`cpt-cf-graph-storage-fr-bulk-ingest`, `cpt-cf-graph-storage-fr-stable-identity`, `cpt-cf-graph-storage-fr-scope-replace`) hold under concurrent producers.

**1. Node type conflicts (validate-then-write).** Two concurrently validated batches can declare the same new node key under different concrete types; each validates its own edges against its own assumed type, the node-row upserts serialize, one type wins — and the loser's edges would remain, violating endpoint constraints despite both batches having "passed validation". Therefore: a concrete node's type is immutable under ordinary upsert — a same-key ingest with a different type is a conflict error; the only type transition is phantom materialization under the [Phantom Materialization Contract](#phantom-materialization-contract) (exclusive node lock, atomic incident-edge revalidation). Producers may pass an expected version for compare-and-set updates; endpoint-constraint validation executes inside the ingest transaction holding shared locks on the referenced endpoint nodes, so an endpoint's type cannot change between validation and commit.

**2. Durable idempotency (unknown commit outcomes).** A producer whose connection drops after commit cannot distinguish "failed before commit" from "committed, response lost"; a blind retry can overwrite newer state written in between, and stable keys alone cannot tell a retry of a completed logical request from a new request. Therefore: an ingest **that carries** a tenant- and producer-scoped idempotency key gets one; the gear persists `(key, canonical request hash, committed revision, response)` in the same transaction as the batch. A retry with the same key and hash returns the recorded response without touching graph state; the same key with a different hash is a conflict. Idempotency records are retained for a configurable window (`limits.idempotency_retention`, default 7 days).

The key is optional on the wire and the gear does not supply one. An ingest without a key reads no receipt and writes none, so none of the above applies to it: a retry after a lost response is a new logical request and re-runs the write path, with whatever that implies for the batch's own semantics — a scope replacement, for one, removes what the replacing batch does not re-declare, and running it twice is not the same as running it once. This is the reason the surface takes a key at all, and a producer that retries on timeout has to send one. It is not a gap the gear closes on the producer's behalf: an invented key would be per-process, would not survive the restart that a real retry follows, and would make the receipt table grow without ever serving a replay.

**3. Scope replacement serialization (write skew on sets).** Two concurrent replacements of one scope each read the same snapshot, each deletes rows absent from its own batch, and both commit — producing a union state neither producer submitted. Therefore: a scope has a canonical identity `(tenant, owning producer, scope attribute, scope value)` registered in the scope registry; every replacement takes an exclusive transaction-scoped lock on that identity (locked registry row) held through commit. Ordinary ingests writing into an owned scope were meant to take the same lock in shared mode; they cannot, because the secure ORM offers no row lock, so the protection they need is provided a different way. **A replacement's removals re-check membership at the moment of removal.** Membership is asked as containment, `payload @> {attribute: value}`, which the payload GIN index serves; the path extraction it replaced had no index, and every replacement read the tenant's managed nodes. A replacement reads the scope's members and removes the ones its batch no longer names; an ordinary ingest can move a member out of the scope between that read and the removal, and removing by id alone then deleted a node the ingest had just reported writing — an outcome no serial order produces. So the node removal carries the membership predicate in the statement itself, and PostgreSQL re-evaluates it on the row as the ingest left it, after waiting for its lock: a node that has left the scope stays. Its static edges have already gone by then, removed first because the foreign key requires it, and a surviving node without them is exactly the replace-then-ingest outcome, so the pair still lands in a state a serial order reaches. **The residual, stated rather than implied:** an ordinary ingest that creates a *new* edge to a node a concurrent replacement is removing can lose that edge, or see the replacement refused by the foreign key. Closing it needs a row lock or `UPDATE … RETURNING` from the platform's database layer, neither of which it offers today.

**4. Source ordering (fencing).** Lock order is arrival order, not source order: a stalled generation 10 can acquire the lock after generation 11 committed and overwrite fresh state with stale state, legally. Therefore: every replacement snapshot carries a monotonic source generation; the scope registry stores the highest accepted generation, compared-and-updated atomically under the scope lock. Older generations are rejected with a stale-generation error; an equal generation with an identical request hash replays the recorded outcome; an equal generation with different content is a conflict.

**5. Overlapping batches (lock order).** Two batches that upsert overlapping keys take row locks on the same `node` and `edge` rows, and in request order they take them in different orders and deadlock; on the Studio stand most such batches were killed as `40P01` (gears-rust #5042). Therefore: a batch writes its nodes and the edge endpoints it names but does not carry in one key order — nodes and phantoms together, since they share one key space — then its edges in edge-key order, and bumps the revision last, so every batch takes the locks it shares with another in the same order. Two batches inserting the same new node key, or declaring the same new edge, converge instead of colliding: the second waits for the first (`ON CONFLICT DO NOTHING`), reads its row and writes over it as an update — for an edge, through the same ownership check an existing edge gets — exactly as if the two had run one after the other; an `expected_version: 0` claim, on a node or an edge, is the one that loses. The per-item report stays in request order. A batch can still wait behind another's locks; it is no longer aborted by them.

Conflict and stale-generation rejections are canonical problem types distinct from validation errors and from resource exhaustion, so producers can implement the correct reaction (re-read and rebase, drop the stale run, or back off) mechanically.

### Soft Delete Contract

Deletion is a tombstone, not a row removal. `DELETE` sets `deleted_at`; the row,
its chunks, its labels and its provenance stay in place.

1. **Every read path filters on the tombstone.** Node read, all four search arms,
   chunk folding, traversal frontiers, projections and the analytics topology
   load exclude rows where `deleted_at` is set. This is a predicate on each path
   rather than one place — the reason every read-path index is partial on
   `deleted_at IS NULL`, so the filter costs nothing at scan time.
2. **Deleting a node marks its incident edges deleted in the same transaction**,
   analysis edges included. The endpoint foreign keys are `ON DELETE RESTRICT`,
   so a node cannot leave while edges reference it; a node tombstoned without its
   edges would be unreachable yet still referenced, which is worse than either
   outcome. Provenance rows survive with the edge that carries them.
3. **The revision moves if and only if state changed.** A delete increments the
   tenant's graph revision; deleting an already-deleted row is a no-op that
   leaves it untouched, exactly as a converging ingest replay does.
4. **A tombstoned `node_key` is not reusable before purge.** Re-ingesting it is a
   conflict, not a resurrection: consumers still hold that key, and letting it
   come back with different content and a different type would break the
   stable-identity contract silently. The refusal, of a node write or of an edge
   naming the key as an endpoint, has a reason of its own, `NODE_KEY_TOMBSTONED`,
   and the key as the error's resource name; `purge_node` with
   `only_tombstoned` frees the key.
5. **Vector and full-text indexes are not reconciled at delete time.** The
   tombstone filter removes the row from every result before ranking, so a stale
   index entry can never surface; index maintenance happens at purge.
6. **A tombstoned edge is revived by the next upsert that names it.** This is
   the one place the two kinds differ, and it is a decision, not an omission.
   An edge's key is derived from its endpoints, its type and its discriminator,
   so a producer re-declaring a relationship -- which every scope replacement
   does for its whole snapshot -- would otherwise meet a conflict it cannot
   clear before purge, for a row that reads as absent. Deleting an edge is an
   assertion about now; the fence against re-declaration is the node's (rule 4),
   and deleting the node takes its edges with it (rule 2). Held by
   `a_deleted_edge_is_revived_by_the_next_upsert` against both stores.

**A scope is purged in one call** (gears-rust #7052).
`POST /scopes:purge {attribute, value}` (`purge_scope`, action `purge`) removes
for good every node of one tenant whose payload field `attribute` equals
`value` -- a string, number or boolean, compared with its JSON type -- live or
tombstoned, of any type, and every edge incident to one. It works in batches of
`offboarding_batch` nodes, one fenced transaction each: the members are read,
locked in key order and asked for membership again, so a node that left the
scope meanwhile keeps its edges; then the edges go, then the nodes. It stops
when the scope is empty or the deadline no longer holds two of its slowest
batch, and says which with `complete`; repeating the call continues, and an
empty scope answers zero counts. Unlike a scope replacement it ignores
`scope_managed` and spares no analysis edge. It does not stop writers: a member
ingested while it runs may be left. Held by
`a_scope_purge_batch_removes_members_and_their_edges`,
`a_scope_purge_compares_its_value_with_its_type` and
`a_node_that_leaves_the_scope_during_its_purge_keeps_its_edges`.

**Purge removes for good** (gears-rust #5194). `DELETE /nodes/{node_key}?mode=purge`,
`GraphStorageClientV1::purge_node`, authorized as its own action `purge`, removes
a node -- live or tombstoned -- and every edge incident to it in one transaction:
the edges first, static, analysis, live and tombstoned alike, because the
endpoint foreign keys are `ON DELETE RESTRICT` and an erasure outranks a
conclusion drawn about what it erases; then the node. The edges are deleted in
the node's own tenant, not under the caller's scope, which can name resources
by id (a node's id is not its edges') or carry no tenant constraint at all. The key is free again,
the revision advances once, and a key with no stored node is no change: the
SDK answers `purged_nodes: 0` and REST answers `204` either way, so a retry after
an unknown outcome is answered as the first call was -- **as long as the key is
not written again in between**: a purge frees the key, and a retry finds
whatever node holds it by then. Where keys are reused (a profile root keyed by
subject, a mirror node keyed by its source identity), soft-delete first and
purge with `only_tombstoned` (`PurgeOptions`, `?only_tombstoned=true`): a
tombstoned key cannot be reused, and a live node under it is refused with
`409`, so a late retry meets a conflict instead of erasing a new node. That
still lets a retry erase a later node that was itself soft-deleted in
between; `expected_created_at` (`?expected_created_at=`) closes it, binding
the purge to the node created at that instant -- the envelope's
`created_at`, set at insert and never changed -- and refusing any other node
under the key with `409`, live or tombstoned. It compares timestamps at the
store's precision, taken from the inserting process's clock, and is not a
unique instance identity: two nodes under one key are separated by a purge,
so they match only if a clock ran backwards between them by exactly their
distance. An identity that cannot repeat, for delete and purge alike, is
tracked in [#5944](https://github.com/constructorfabric/gears-rust/issues/5944).
Random keys need neither. An edge another batch
attaches between the two statements makes the node delete fail on the foreign
key, a conflict the caller retries. Purge is the way to erase the tombstones
deletes left: rule 4's key comes back with it, and rule 5's index entries go
with the row. What the gear removes is the rows; dead tuples until `VACUUM`,
WAL and backups follow the deployment's retention, so "gone from all storage
within N days" is a deployment property, not this call's.

**A scope replacement removes tombstoned members too.** A tombstone keeps its
payload, search text and vector, and an empty replacement is the scope's
erasure, so a member deleted before it is removed with the live ones -- the
same rules apply, a live analysis edge still keeps its endpoint. Tombstoned edges
removed with a departing node count in `scope_removed_edges` and move the
revision like any other removal.

Undelete and a retention job that purges tombstones past a configurable window
remain p2; the job needs a window and a key-reuse policy of its own.

### Closed Enum Contract

Several values cross the wire as short lowercase strings: `gts_type.kind`
(`node` / `edge` / `attribute`), readiness states, item and type outcomes,
truncation reasons, search arms and modes, adjacency sides and directions. In
the SDK they are Rust enums; over REST they are plain strings. Three rules
apply to all of them, and a fourth to none of them.

One of them also crosses the storage boundary, and only that one has a
database guardrail: `gts_type.kind` is `TEXT` under a `CHECK` that names the
three spellings. The other five families are never persisted — they are
computed per response and serialized fresh, so what holds their sets closed is
the exhaustive match over a Rust enum and nothing else. The difference matters
when one of these rules asks for a migration: widening the `CHECK` is a step
for `kind` alone, and there is no stored row to migrate for the rest.

**1. A spelling is permanent.** Once a variant has been written to a database or
returned over the wire, its string never changes meaning and is never reused for
a different one. Renaming `attribute` is not a rename, it is a new variant plus
a migration of every stored row; reusing a retired spelling is prohibited
outright, because a row written years earlier -- or a response an integration
recorded years earlier -- carries no version to disambiguate it. There is no numeric form and none will be added: the storage form is the
wire form, so there is nothing to renumber.

**2. Adding a variant is a compatible change; removing or renaming one is
breaking.** An addition to `kind` needs a migration to widen its `CHECK`;
elsewhere there is no schema to widen. Either way it may make a server return a
value an older client has never seen, which rule 3 covers. A
removal or a rename invalidates stored rows and is a breaking change to both the
schema and the API, handled as a version bump rather than a migration.

**3. An unrecognized value is not an error, and is never silently coerced.** A
client reading a value it does not know must either carry it through unchanged
or refuse the specific item, and must not map it onto a variant it does know,
drop it, or treat the response as malformed. The dangerous shape is a client
whose decode falls back to a default: an unknown outcome read as `ok`, or an
unknown readiness read as `ready`, converts a value the server chose into a
value the server denied. Where a strict decode is preferred, the failure has to
name the field and the value rather than report a generic parse error, because
the operator's next question is which variant arrived.

The SDK owns both directions of every spelling in this list — one table per
family generates the encoder and the decoder together, so they cannot drift
apart and the decoder has no place for a default arm to be added. Anything
that needs to read one of these strings, in this repository or in a client
built on the SDK, decodes through that rather than hand-rolling a match: a
refusal naming the enum and the offending value is what a decode of an
unrecognized spelling returns, and a test per family holds it.

**4. These are not extension points.** A deployment does not add its own
variants, and a producer cannot introduce one through a payload. Each set is
closed by the gear's own mapping -- and, for `kind`, by the `CHECK` as well --
deliberately: an
open set would have to be carried through every comparison, index and decision
in this document with no way to say what the new value means.

### Label Contract

**Status, found while building the prototype: specified, not built.** Labels are deferred (`fr-labels`): no label tables are created, the SDK's label methods answer `Unsupported`, and the contract below is the target.

Labels are per-tenant, N:N, and independent of the type system: attaching one
neither re-ingests the object nor changes its GTS type.

- **Two operations, two authorizations.** Registry CRUD is tenant-level
  administration and binds the ontology-administration permission. Attach and
  detach are per-object mutations that are explicitly not ingest, so they bind
  their own action on the object's ResourceType rather than borrowing the ingest
  row of the authorization matrix.
- **Labels are not payload attributes, and cannot be.** `$filter` is admissible
  only over paths a type declares in its `index` trait; traits are type-declared
  while a label is per-object runtime state, so a label modelled inside `payload`
  would be unfilterable by construction. Hence its own table, its own index and
  its own filter surface.
- **Attach and detach bump the graph revision.** Otherwise two reads at the same
  revision could observe different labels, and the Read Consistency Contract's
  promise that a continued read never silently mixes revisions would not hold
  for label-filtered pages.
- **Scope replacement never drops labels.** A label attached out of band survives
  re-sync the same way analysis edges and their provenance do; replacement
  deletes rows absent from the batch, and an assignment is not one of them.
- **Per-hop label restriction is expressible.** Traversal applies its edge-type
  restriction inside hop expansion, so a label restriction joins in the same
  statement — which the single-store rule of ADR-0001 guarantees. Labels
  therefore cannot live in a side store.

Grouping is deliberately not a first-class concept: it is 1:N, and the same node
is routinely interesting in several cuts at once. Community detection stays an
analytics output that clients may group by; anything user-driven is labels.

### Authorization Model

Tenant scoping is the outer wall; the PDP-derived `AccessScope` is the inner, resource-level one, and it confines every path identically for REST and the in-process client.

**Writes are one tenant's: the caller's own, or the target a call names (below).** Without a target, a read is served under the scope the PDP returns, a tenant subtree included: a parent seeing its children is the platform's visibility rule. Every other action — write, delete, admin — is pinned to the caller's own tenant, by intersecting that scope with `owner_tenant_id = subject tenant` (`domain::authz::scope_for`). The write path looks rows up by key under its scope — the upsert's stored row, an edge's endpoints, a replacement's stale set, a delete's target — and under an unpinned `Subtree` scope a parent's write of key K rewrote its child's K, and a parent's replacement of `repository = R` hard-deleted the child's nodes of R, while every row a write inserts is the caller's. Found while integrating with a consumer that runs under tr-authz (2026-09-30).

**A call may name the tenant it is about.** A caller that acts in tenants it is not a subject of — a service with one platform-wide identity, such as Construct — names a target tenant: `?tenant=<uuid>` on every route but readiness, `GraphStorageClientV1::in_tenant(t)` in process (gears-rust #5623). The target follows the platform's explicit-target pattern (`docs/arch/authorization/AUTHZ_USAGE_SCENARIOS.md`, R1/R2/R5/R6): the PDP is asked about the target as the context tenant in `RootOnly` mode with `owner_tenant_id = target`, and decides. A scope that does not name the target on `owner_tenant_id` is a refusal, and a refusal is not found — the same body an unknown tenant or key gets, so a caller learns nothing about tenants it cannot reach. A granted scope is pinned to the target for every action, reads included, so one call never answers rows of two tenants even when the PDP returns the target's subtree. `Authorized.tenant` becomes the target, and every tenant-keyed path below `authorize()` follows it: rows, source namespaces and their owners, the type catalogue, idempotency receipts, admission caps and the revision. The acting subject on the envelope and `node.owner_principal` remain the caller, so a service owns its source namespace separately in each tenant it writes to. Without a target nothing changes. Naming the caller's own tenant is a target like any other: the call is about that tenant alone, so a read leaves out the subtree it would see without one.

*The trade-off is the caller's.* With a target the PDP checks the caller's permission in the target, not the end user's: when a service acts for a signed-in user, the check that the user belongs to the target stays in that service, and one leaked service credential opens every tenant its role is assigned in. Token exchange for a user-and-tenant token (gears-rust #5643) is the migration path; a call that arrives with such a token carries the target as its subject tenant and names no target, so the gear needs no change for it.

**Shared PEP.** Authorization decisions are made once, in a PolicyEnforcer-backed application service invoked by both adapters. REST handlers and the ClientHub local client both pass the caller's SecurityContext into that service; neither adapter owns permission checks. REST/ClientHub authorization-parity tests are part of the contract suite.

**Authorization matrix.** Each operation group binds a ResourceType, an action, and the PDP properties it supports; composition rules define how a node-level constraint reaches dependent entities:

| Operation group | ResourceType | Action | Composition |
|---|---|---|---|
| Types (admin) | graph type (`cf.core.graph.type.v1~`) | admin | none (tenant-level); an update that re-validates stored rows or migrates them also needs graph node write, since rows are data and ontology administration does not authorize data |
| Types: compatibility preview | graph type, and graph node when it re-validates or previews a migration | read | none (tenant-level); a preview writes nothing and reads only what the same permissions already read — schemas through the type catalogue, rows through node reads — which is why it is an operation of its own rather than a flag on registration |
| Source namespaces: list / transfer | graph type | read / admin | none (tenant-level); a transfer is ontology administration, not a write |
| Ingest | graph node | write | edges authorize via both endpoints; chunks via parent node; scope replacement via owned scope; reference nodes additionally authorize against the source-namespace owner |
| Node read | graph node | read | chunks, labels and adjacency via the node's scope; unauthorized key follows the anti-enumeration contract |
| Delete | graph node (+ edge via endpoints) | delete | incident edges follow the node; a caller authorized for the node is authorized for the cascade |
| Purge (a node, a scope) | graph node (+ edge via endpoints) | purge | as delete, and every incident edge goes, analysis edges included. `purge` does not imply `read`, as `delete` does not: an erasure identity need not see the content it erases. The answer discloses only whether a node was stored under the key and how many edges it had; a policy that wants erasers to hold `read` too grants the two together |
| Labels (registry) | graph type | admin | none (tenant-level) — labels are deferred; the row is the intended binding |
| Labels (attach / detach) | graph node, graph edge | label | authorized on the target object, not on the label; distinct from ingest write — deferred with labels; the `label` action and the edge resource are declared and unused |
| Search | graph node | read | resource predicate inside all four arms before UNION/ranking/LIMIT; chunk rows authorize through their parent node; folding, counts, snippets, fusion inputs, pagination, and hydration re-apply the same scope |
| Traversal / projections | graph node (+ edge via endpoints) | read | the caller-authorized induced subgraph, below |

A constraint that cannot be represented in SQL for the target entity fails closed — never degrades to tenant-only filtering. One entity type's compiled scope is never reused for another ResourceType.

**GTS pattern resolution is shared, and never text matching.** Two pattern filters meet over the same type column on one request: the caller's type-family filter and the `resource_type` of the permission that authorized them, which may itself be a GTS wildcard pattern. Both resolve through `GtsIdPattern` — the platform's single definition of the semantics, including the implicit derived-type coverage a bare base identifier already carries — to a set of interned type ids, and the request's effective type set is the intersection of the two sets. No pattern is compiled into SQL text, so there is no `LIKE` escaping surface to get wrong and no second wildcard dialect to drift from the first (`guidelines/GTS.md` §5.1). Admission is the one deliberate exception and is enforced as such: a permission over a pattern must authorize registering a type that does not exist yet, so type registration and ingest match the pattern against the requested identifier directly rather than against the resolved set.

**No path is exempt, and nothing is short-circuited by local state.** The decision for `(caller, ResourceType, action)` is resolved from the PDP on every request — `GET` as well as `POST`, the in-process ClientHub path as well as REST, and again when search or traversal rows are hydrated rather than only when the candidate set is produced. The caches the gear keeps hold schemas, effective traits and interned type ids; none of them holds an authorization decision, and a `(tenant, GTS type)` row already existing locally confers nothing on the caller who asks for it next. The in-memory set of fenced tenants (§ Tenant Offboarding) is local state too, and it only refuses: it is consulted after the PDP decided and never admits what the PDP did not.

**Decision caching.** The gear caches no PDP decision across requests in v1. One decision is resolved per request per `(ResourceType, action)` and reused across that request's own stages — search arms, folding, hydration — so the staleness window is a single request and a revoked grant stops applying on the caller's next call. Cross-request caching is postponed on a dependency, not on effort: a TTL alone buys throughput at the price of a window in which a revoked permission still works, and the platform PEP publishes no invalidation signal to close it. When it is introduced it requires a revocation epoch or decision version from the authorization side, keyed per principal, and its window becomes part of this contract rather than an implementation detail.

**Induced authorized subgraph.** For read paths the authorized graph is: nodes admitted by the caller's scope, and edges whose *both* endpoints are admitted. Traversal expands only within it — seeds (explicit or search-derived) are authorized before expansion, unauthorized nodes never enter frontiers or visited sets, degree ordering, budgets, and truncation are computed on authorized rows only, and hydration runs under the same scope and snapshot. Filtering only the returned nodes would be too late: a path through a hidden node already leaks connectivity.

**Anti-enumeration.** A denied resource is indistinguishable from a nonexistent one: not present in results, counts, truncation flags, or budget consumption; an unauthorized seed behaves exactly like an unknown key.

**Source namespaces are an ownership boundary, not a payload field.** A reference
node's identity is the triple `(source, object kind, native identifier)`
(ADR-0002), and that triple is what makes two producers' references to the same
upstream object converge. Convergence is the point — but it also means that a
generic `write` permission would otherwise let any producer submit *another*
source's triple and overwrite the searchable projection its owner maintains.
`source` appearing inside a validly typed payload proves nothing about who is
entitled to speak for it.

The contract:

- a **source namespace is bound to authenticated producer principals** in a
  tenant-scoped registry; a producer may write reference nodes only under the
  namespaces bound to it;
- the **owner is recorded immutably on first creation** of a node in that
  namespace (`node.source_namespace`, `node.owner_principal`) and is not
  rewritten by later upserts;
- **every update and every phantom materialization re-authorizes against that
  owner**, not merely against the tenant — a mismatch is `permission_denied`,
  reported the same way whatever the caller's other grants;
- **ownership transfer and reconciliation are an explicit administrative flow**
  under the ontology-administration permission; there is no implicit transfer
  by writing.

*Found while building the prototype:* the transfer is audited on the registry
row itself — previous owner, timestamp, acting subject — rather than in
`ingest_audit`, which this iteration does not build. That answers "who moved
this, and from whom" and not "how many times".

An unclaimed namespace is claimed by the first producer that writes it, which
keeps single-producer deployments free of setup while still making the second
writer an authorization decision rather than a silent merge.

**Plugins.** The gear remains the PEP for every engine. The selected graph-engine plugin receives a non-forgeable normalized authorization envelope; capability negotiation declares which authorization predicates the engine can enforce. An engine that cannot enforce the complete scope, holds stale authorization state, or cannot prove the requested revision is failed closed or bypassed for the built-in backend — never widened to tenant scope. The same resource-scoped adversarial suite runs against every backend.

**Analytics.** Whole-tenant analytics and its permission live in the `graph-analytics` gear (its ADR-0002). What this gear owes it is the topology grant and the revision; metric annotation on a projection is authorized as part of the projection read, since an annotation reveals nothing the projection does not already show.

### Read Consistency Contract

**Snapshot identity is `(source_epoch, graph_revision)`, never the revision alone.**
`graph_revision` is a per-tenant counter and a counter can be rewound: a
point-in-time restore of PostgreSQL returns the store to an earlier revision, and
subsequent writes then re-issue revision numbers that already described a
different graph. A check that compares revisions only would accept a token, a
cache entry, or a plugin cursor minted on the abandoned timeline.

`source_epoch` is the timeline identifier that makes the pair unambiguous. It is
owned by this gear, stored in `graph_meta`, never reused, and rotated by operator
action before the gear reports ready after any restore or store replacement.
Every revision-bound identity carries both halves:

| Identity | Carries the pair | Behavior on epoch mismatch |
|---|---|---|
| Pagination / continuation tokens | Yes, inside the opaque token | Typed stale-token error; the caller restarts the query |
| Metric-cache keys and result provenance | Yes, in the key and in the annotation | Entry is not served and is eligible for cleanup |
| Analytics job identity and single-flight | Yes, in the dedup tuple | Old-epoch jobs are quarantined, not resumed; a resubmission is a new job |
| Graph-engine plugin cursors | Yes (§ Plugin Selection and Lifecycle) | Fail closed or route to the built-in engine until rebuild |
| Idempotency receipts | Yes, alongside the committed revision | See below |

After a restore, old-epoch caches and jobs are invalidated or quarantined rather
than served; the gear does not attempt to reconcile them with the new timeline.

**A restore that removes an idempotency receipt makes its key outcome-unknown.**
The producer may hold a key whose original commit is no longer in the store, so a
retry cannot be treated as a fresh request — the graph may or may not contain its
effects depending on where the restore point fell. Such a retry is answered with
`IDEMPOTENCY_KEY_EXPIRED` (`failed_precondition`) exactly as an expired receipt
is: reconcile, then issue a new logical request. Absence of a receipt never
authorizes automatic re-execution, whatever removed it.

A compound read — hybrid search (arms + folding + hydration), traversal plus
hydration, a projection page — executes every statement against one read-only
repeatable-read snapshot. The observed `(source_epoch, graph_revision)` is
captured inside that snapshot and returned in the response; continuation tokens
embed it, and a continuation against a newer revision is answered with the
recorded revision's data when still retained, or a typed stale-token error
otherwise — never a silent mix of revisions.

**Found while building the prototype: two of these are not yet reachable.**

- **A continuation token is not bound to a revision.** The projection's token
  is the platform's `CursorV1`, which has no member a gear can put the revision
  in, and using the platform binding is mandatory for this surface
  (`fr-tabular-projection`). The revision itself *is* reported — on every
  projected row's element envelope, as on every other read surface — so a
  caller can see that two pages observed different revisions; what it cannot
  get is the "recorded revision's data or a typed stale-token error" promised
  above. Until the platform offers a slot in the cursor, a page boundary is a
  possible seam between revisions.
- **The snapshot is per-statement, not per-read, on the built-in store.** See
  § 3.3, where the store declines the snapshot obligation: holding one
  transaction across the calls that make up a compound read is not expressible
  through the secure ORM today. Each statement is individually consistent; the
  arms are not isolated from a commit landing between them.

Both are recorded as platform asks rather than as design changes: the contract
above is what the gear should provide, and both gaps close without changing it.

Metric computation follows the same rule (epoch, revision and topology read from
one snapshot) and publishes conditionally: after computing, the writer re-checks
that the tenant's current `(epoch, revision)` still equals the captured pair and
inserts under a single-flight uniqueness guard; on mismatch the result is
discarded (or recomputed), so a cache entry never claims a graph state whose
topology it did not see. The cache identity additionally carries the immutable
`algorithm_contract_version` (graph-analytics ADR-0001), so a deployment that changes
output-affecting semantics can never serve an old result under new semantics.

### Tenant Offboarding and Deletion Monotonicity

**Status: built without the ledger.** The fence, the deletion and the record of it are built; the deletion generation is recorded and not checked, and reconciliation after a restore is not built, so readiness still reports `TENANT_RECONCILIATION` as `NotImplemented`. The protocol below is the target (`fr-tenant-offboarding`); [What this build does](#what-this-build-does-without-the-ledger) says step by step how far the build goes.

Every byte this gear owns lives inside its PostgreSQL database, which makes
deletion the one operation a restore can undo. Offboard a tenant at epoch `E2`,
restore a backup taken before it, and the tenant's nodes, payloads, vectors,
labels, cached metrics, jobs and idempotency receipts are all back — searchable,
traversable, and indistinguishable from live data. Deletion must therefore be
*monotonic*: once a tenant is deleted it stays deleted across any subsequent
restore, and the gear must be able to tell that it was.

The authority is a **tenant deletion generation** issued by the platform
control-plane lifecycle owner. It is a monotonic per-tenant counter held in a
ledger that is **not** rewound by this gear's PostgreSQL restore — that
independence is the whole mechanism; a generation stored only in the graph
database would be restored along with the data it is meant to invalidate.

This gear's part of the protocol:

1. **Accept the deletion generation.** Offboarding delivers `(tenant, deletion_generation)`.
2. **Fence new work first.** The tenant is marked fenced before anything is
   removed: ingest, reads, traversals, projections and job submissions are
   rejected with `failed_precondition` / `TENANT_FENCED`. Fencing precedes
   deletion so that no in-flight request re-creates rows behind the deleter.
3. **Cancel in-flight work.** Running ingest transactions, index builds,
   backfills, re-embedding, and analytics jobs for that tenant are cancelled
   through the normal cancellation contract.
4. **Delete all tenant-keyed state.** Every table in § 3.7 is keyed by
   `tenant_id`, so deletion is enumerable rather than a search: nodes, edges,
   chunks, labels and assignments, types, scope registry, idempotency records and
   tombstones, audit records, embedding-space rows, and the tenant's entries in
   the analytics gear's caches and job table via that gear's own offboarding
   endpoint.
5. **Acknowledge completion** to the lifecycle owner with the generation that was
   satisfied.
6. **Reconcile before readiness.** At startup — and unconditionally after an
   epoch rotation — the gear reads the ledger and compares each tenant's local
   applied generation with the authoritative one. Any tenant whose local
   generation is behind is **quarantined**: its data is present but fenced and
   unreadable, and deletion is re-executed. The gear reports ready only when no
   tenant remains unreconciled.

Restored data is quarantined by default rather than served pending
reconciliation, because the failure being prevented is exactly the one where the
gear cannot yet tell live data from resurrected data.

The ledger itself is a platform dependency (PRD § 10), not something this gear
defines; what the gear owns is accepting a generation, fencing, deleting,
acknowledging, and refusing to become ready while a generation is unsatisfied.

#### What this build does, without the ledger

**Who may start it, and what has to be true first.** `POST
/graph-storage/v1/tenants/{tenant_id}/offboarding`, or
`GraphStorageClientV1::offboard_tenant`. It needs its own permission,
`tenant_offboard` on the resource `gts.cf.core.graph.tenant.v1~`, which no
other permission implies, and the grant must name the tenant: the PDP is asked
about it as a named tenant in `RootOnly` mode (§ Authorization Model). A refusal
is `not_found`, as for any named tenant. The permission alone does not start a
deletion that cannot be undone. Until the ledger exists, the gear asks the
platform's tenant resolver and goes on only for a tenant whose status is
`Deleted`. A live tenant is refused with `failed_precondition` /
`TENANT_NOT_DELETED`; one the resolver does not know -- never created or
removed for good, which the resolver does not tell apart -- with
`failed_precondition` / `TENANT_UNKNOWN`, since waiting will not change it.
The question is bounded by what is left of the request's deadline; a
deployment with no resolver, one that is down, or one that rejects the gear's
own credential refuses with `unavailable`.
The resolver returns a deleted tenant until account management removes it for
good, and a named-tenant grant still resolves for it in that window. A tenant
already fenced answers its record without asking again. A tenant removed for
good before anyone offboarded it here has no path yet: its graph needs an
operator.

**Which stores.** A store declares offboarding in its capabilities, and one
that does implements every offboarding method; the gear refuses to fence on a
store that does not (`unimplemented`), since it could neither keep the fence nor
delete the rows, and asks such a store nothing about fences. The trait's
defaults refuse with `Unsupported`, so a store that declares the capability and
misses a method fails loudly instead of answering that nobody is fenced. The
conformance suite holds every store to the read path's listings as well as to
the deletion. A client scoped to one tenant refuses to offboard another.

**Step 1, in part.** The call takes an optional `deletion_generation`, which
must be positive (a type that cannot hold anything else), and records it. Nothing checks it: there is no ledger to check
it against. The first call's value stands.

**Step 2, the fence.** A row in `tenant_offboarding` fences its tenant. Every
operation for it answers `failed_precondition` / `TENANT_FENCED` once the policy
has decided, so a caller the policy refuses learns nothing about the tenant.

The request path does not ask the store. A fence is permanent and only ever
added, so each replica holds the set of fenced tenants in memory, and the
gear's background task reads it again from the store every ten seconds, with a
timeout; a fence made on a replica is in its own set at once. A fence made on
another replica is therefore honoured on the read path about ten seconds after
it committed; a write is refused at its commit whatever the set holds (below).
A failed background read keeps the last set, and is logged at `error` once it
keeps failing. A set not read successfully for thirty seconds -- the store
keeps failing, or no background read has run yet -- is not trusted: a request
reads it itself, with the same timeout, and is refused when that fails, so a
stale set never serves for long. A store that does not offboard runs neither
the background read nor the worker.

A read without a named tenant keeps the policy's scope, a parent's subtree
included, so it could reach a child being offboarded. When that scope reaches
beyond the caller's own tenant, it loses the fenced tenants before the store
serves the read. The hierarchy policy lists a subtree's tenants, so it is
narrowed exactly. A scope that cannot be narrowed in memory -- unconstrained,
a subtree resolved in the database, a tenant value that is no UUID -- is
checked against the store under that scope, and refused as `TENANT_FENCED`
while it reaches a deletion under way (the policy enforcer refuses such scopes
before they reach the gear today, so this is a fallback). A write that is
already running when the fence lands must not commit either, or it would
recreate rows behind the deleter. The tenant's revision row is the one
every write already updates when it changes state, so every write transaction
ends by taking that row and then reading the fence, and the fence takes the same
row before it writes itself. Whichever comes first, nothing commits for the
tenant after its fence:

- The write takes the row first. The fence waits, the write sees no fence and
  commits, and its rows are there for the deletion, which starts only after the
  fence committed.
- The fence takes the row first. The write waits, then reads the committed fence
  (a new statement under read committed, so a new snapshot) and rolls back.

A write whose own revision bump took the row already -- an ingest that changed
state, a soft delete, a purge -- only reads the fence again; any other write
takes the row first. A write that fails for a tenant fenced since it started,
on a type the deletion already removed, say, answers `TENANT_FENCED` rather
than what it tripped over. Every write transaction -- ingest, soft delete,
purge, type registration, namespace transfer -- runs inside one wrapper that
does this. One that wrote nothing, such as a replayed ingest, does not take
the row but still reads the fence, so a replica whose set is stale does not
answer it as a success.

The fence itself first reads whether the tenant is fenced already and answers
that record without taking the row: a deletion step holds the record's row
while it removes `graph_meta`, the revision row among it, so a second fence
must not take the two in the opposite order. A tenant not fenced yet has no
step running; the fence takes the row, reads again in case another fence
committed meanwhile, and only then writes. The PostgreSQL conformance lane holds the row open and runs both
orders for ingest, soft delete, purge, type registration and namespace
transfer, races two first fences, and asks for the fence again while the
deletion runs.

**Step 3, not as written.** Nothing is cancelled: a write still running when the
fence lands is refused at its commit instead (step 2), which has the same effect
on the data. This build has no index builds, backfills, re-embedding or analytics
jobs to cancel.

**Step 4.** A worker in every replica (the gear's lifecycle task) removes the
rows of each fenced tenant whose deletion has not finished, in batches of `offboarding_batch` rows (default 1 000) per transaction, with a
pass every `offboarding_interval_secs` (default 10). It works one kind of row
per transaction, in an order the foreign keys admit: edges (their endpoints are
`ON DELETE RESTRICT`), nodes, types, scope registry, idempotency receipts,
source-namespace ownership, then `graph_meta`. Tombstones and nodes still held
by analysis edges go too: an erasure outranks a conclusion. `embedding_space`
holds only nil-tenant rows, and the nil tenant cannot be offboarded. `chunk`,
`label`, `label_assignment` and `ingest_audit` are not in the schema (§ 3.7).
Each step takes the record's row first, so two replicas working on one tenant
run one after the other, and a restart picks the work up again from the store.
Each step is bounded by `offboarding_step_timeout_secs` (default 60) and stops
at shutdown, and a tenant gets at most a thousand steps per pass before the
worker moves on, so one large or stuck tenant does not hold up the others. A
failed step is noted on the record (a failure count and the error's class,
never its message); the tenant then waits the interval doubled per failure, up
to an hour, before it is tried again, and its failures log at `error` from the
fifth on. The note is bounded by the step timeout and stops at shutdown, as a
timed-out step may still hold the record's row. The worker also remembers the
failures it saw itself, so the backoff and the escalation hold when the
database is too sick to take the note. A
record that does not decode is logged at `error` and skipped, never allowed to
stop the other tenants' deletions. Each pass starts at a random pending tenant
and passes are spread by up to a tenth of the interval, so replicas drift
apart; a pass with anything pending logs a summary at `info`. The worker
acts for no caller, so its statements run under scopes it builds for the tenant
rather than one a policy returned; so does the background read of the fenced
tenants, across tenants. Giving both the gear's own service identity is open.

**Step 5, read rather than pushed.** There is no lifecycle owner to notify. The
record's `completed_at` is the acknowledgement, with the rows removed per kind,
and the caller reads it with `GET` on the same path. A non-zero `failures` on it
tells a stuck deletion from a running one. Construct's retention job,
the first caller, asks until it reports `completed`.

**Step 6, not built.** Without the ledger, restoring a backup taken before the
offboarding brings the tenant back, record and all, and nothing notices. That is
the gap the ledger closes, and why readiness keeps `TENANT_RECONCILIATION` as
`NotImplemented`.

**What stays.** The record (`tenant_offboarding`): the tenant's id, the
generation, when it was fenced, when the deletion finished, and the counts. None
of the tenant's content. It is what keeps the tenant fenced after its rows are
gone, so a late write cannot recreate it, and what a repeated call answers.

### Error Model

One authoritative chain classifies every failure: `DomainError -> CanonicalError -> REST Problem` and the same `CanonicalError` on the SDK path. REST and ClientHub never classify the same failure differently; the mapping lives in the domain layer, and adapters only render it.

| Failure | Canonical category | Stable reason | Client disposition |
|---|---|---|---|
| Malformed payload, schema violation, a request the gear cannot interpret, inconsistent limits, a string carrying U+0000 (the store holds no NUL; admission names where it is) | `invalid_argument` | `SCHEMA_VIOLATION` (per-item and query-shape violations), `INVALID_ARGUMENT` (an unknown enumeration value, an unaccepted query option, a malformed migration step), `LIMIT_COMBINATION` (two bounds that cannot hold at once) | Fix the request |
| Value outside a documented hard range (depth, batch size, seed count) | `out_of_range` | `LIMIT_EXCEEDED` | Reduce the value; never retry unchanged |
| Same-key different-type ingest, a node's expected-version mismatch | `aborted` | `CAS_CONFLICT` | Re-read and retry |
| An edge's expected-version mismatch (`EdgeSpec.expected_version`, `DeleteEdgeOptions.expected_version`) | `aborted` | `VERSION_MISMATCH` | Re-read the edge and retry with the version it has now |
| A write naming the key of a soft-deleted node, as a node or as an edge's endpoint | `aborted` | `NODE_KEY_TOMBSTONED`, with the key as the resource name | Skip the key, or purge the node (`only_tombstoned`) and write again; never retry unchanged |
| A payload migration's row rewritten by a concurrent ingest between its read and its compare-and-set write (`infra/store/evolution.rs`) | `aborted` | `CAS_CONFLICT` | The whole pass rolled back -- one transaction, no cursor to resume from -- and the gear does not retry it. Re-submit the same registration; if it conflicts again the type is under live ingest, and a migration is run with that ingest quiesced, as any schema migration is (ADR-0006 § 3). The branch is reached only by a concurrent commit inside one transaction and has no deterministic case (#5012, the interleaving seam) |
| Serialization failure, deadlock or a row lock not granted within the database's `lock_timeout` under concurrent ingest | `aborted` | `SERIALIZATION` | Retry unchanged |
| Older source generation for a scope | `failed_precondition` | `STALE_GENERATION` | Drop the stale run; never retry. The recorded generation is also the whole description of a second violation with subject `recorded_generation`, so a producer resumes from it without parsing the message |
| Idempotency key reused with a different request | `aborted` | `IDEMPOTENCY_MISMATCH` | New logical request |
| Idempotency receipt expired for an uncertain key | `failed_precondition` | `IDEMPOTENCY_KEY_EXPIRED` | Reconcile, then issue a new logical request |
| Transient quota, concurrency, queue, or memory pressure | `resource_exhausted` | `QUEUE_FULL`, `MEMORY_POOL_BUSY`, `TENANT_CONCURRENCY` | Wait for the retry-after hint, then retry |
| Operation exceeded its absolute deadline, or the database's `statement_timeout` ended the statement | `deadline_exceeded` | `DEADLINE` | Retry with a smaller request or later |
| Caller or shutdown cancellation | `cancelled` | `CANCELLED` | Resubmit if still needed |
| Capability not supported by the selected engine | `unimplemented` | `CAPABILITY_UNSUPPORTED` | Do not retry; use another capability |
| No registered implementation can serve the caller's scope shape | `failed_precondition` | `SCOPE_UNSERVABLE` | Never retry unchanged; narrow the scope or query per alternative. Reached only when the fallback chain is exhausted — an ordinary decline is invisible to the caller |
| Dependency unavailable (PDP, types-registry, provider, engine, a database shutting down or out of connections) | `unavailable` | `DEPENDENCY_UNAVAILABLE` | Wait and retry |
| Vector search blocked by embedding-identity mismatch | `failed_precondition` | `EMBEDDING_SPACE_MISMATCH` | Operator action; other operations unaffected |
| Filter on an attribute whose index is not `active` | `failed_precondition` | `INDEX_NOT_ACTIVE` | Drop the filter or wait for the build; never retry unchanged in a loop |
| Write under a source namespace owned by another producer | `permission_denied` | `SOURCE_NAMESPACE_FORBIDDEN` | Never retry; request ownership transfer |
| Tenant fenced by offboarding or pending deletion reconciliation | `failed_precondition` | `TENANT_FENCED` | Never retry; the tenant is being removed |
| Offboarding asked for a tenant the platform has not marked deleted | `failed_precondition` | `TENANT_NOT_DELETED` | Never retry unchanged; the platform deletes the tenant first |
| Offboarding asked for a tenant the platform does not know | `failed_precondition` | `TENANT_UNKNOWN` | Never retry; a tenant removed for good needs an operator |
| Unauthorized or unknown resource | `not_found` | `NOT_FOUND` | Indistinguishable by contract (anti-enumeration) |
| Durable corruption detected | `data_loss` | `PROJECTION_CORRUPT`, `STORE_CORRUPT` | Operator action; never retry |
| Unexpected internal failure | `unknown` | `INTERNAL` | Retry once, then escalate |

Reasons are a stable, published vocabulary; clients never parse human-readable `detail` strings. Transient categories carry a retry-after hint; non-retryable ones explicitly carry none.

**Found while building the prototype: which reasons are actually on the wire.**
The platform's error builders attach a reason only to the categories that carry
a violation or a precondition — `invalid_argument`, `out_of_range`, `aborted`,
`failed_precondition`, `permission_denied`. For `not_found`, `unimplemented`,
`deadline_exceeded`, `cancelled`, `unavailable`, `data_loss` and `unknown` the
builders have no reason slot, so the *category* is the whole of what a client
receives; the reasons listed for them above (`NOT_FOUND`,
`CAPABILITY_UNSUPPORTED`, `DEADLINE`, `CANCELLED`, `DEPENDENCY_UNAVAILABLE`,
`STORE_CORRUPT`, `INTERNAL`) name the meaning and are not a field to match on
until the platform grows one. Separately, `QUEUE_FULL`, `MEMORY_POOL_BUSY`,
`TENANT_CONCURRENCY`, `INDEX_NOT_ACTIVE`, `PROJECTION_CORRUPT` and
`PROJECTION_STALE` belong to features this iteration defers (the admission
layer, the index-activation lifecycle, analytics projections) and are produced
by nothing yet. One reason reaches callers from
the platform rather than this vocabulary: a malformed continuation token on the
projection answers `invalid_argument` / `INVALID_CURSOR` from the OData
extractor.

The category names above are exactly those the platform's `#[resource_error]` macro generates — `aborted`, `already_exists`, `cancelled`, `data_loss`, `deadline_exceeded`, `failed_precondition`, `invalid_argument`, `not_found`, `out_of_range`, `permission_denied`, `resource_exhausted`, `unimplemented`, `unknown`. There is no `internal` category; unexpected failures map to `unknown`.

**Operation applicability.** The table above is the vocabulary; this one says
which of it each public operation may emit, so REST/OpenAPI registration, the
SDK signature and client handling are generated from one source rather than
guessed per route. `✓` means the operation can produce that category; a blank
means it never does, and a client that receives it should treat the response as
a contract violation.

| Operation | `invalid_argument` | `out_of_range` | `permission_denied` / `not_found` | `aborted` | `failed_precondition` | `resource_exhausted` | `deadline_exceeded` / `cancelled` | `unimplemented` | `unavailable` | `data_loss` |
|---|:--:|:--:|:--:|:--:|:--:|:--:|:--:|:--:|:--:|:--:|
| Register types | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | | ✓ | |
| List / get type | ✓ | | ✓ | | | ✓ | ✓ | | ✓ | |
| Ingest | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | | ✓ | ✓ |
| Node read | ✓ | | ✓ | | ✓ | ✓ | ✓ | | ✓ | ✓ |
| Tabular projection | ✓ | ✓ | ✓ | | ✓ | ✓ | ✓ | | ✓ | ✓ |
| Soft delete (node / edge) | ✓ | | ✓ | ✓ | ✓ | ✓ | ✓ | | ✓ | |
| Search | ✓ | ✓ | ✓ | | ✓ | ✓ | ✓ | | ✓ | ✓ |
| Traversal / neighborhood | ✓ | ✓ | ✓ | | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Labels (registry) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | | ✓ | |
| Labels (attach / detach) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | | ✓ | |
| Readiness | | | | | | | | | | |

Notes that the grid cannot carry:

- `failed_precondition` reaches read paths through `EMBEDDING_SPACE_MISMATCH`,
  `INDEX_NOT_ACTIVE` and `TENANT_FENCED`, and write paths additionally through
  `STALE_GENERATION` and `IDEMPOTENCY_KEY_EXPIRED`.
- `unimplemented` is reachable only where a graph-engine plugin is selected and
  a requested capability is not negotiated — traversal today.
- `data_loss` is reachable wherever a read touches a projection or store that
  the gear has detected as corrupt; it is never a client-fixable outcome.
- Readiness reports state in its body and does not fail with a canonical error;
  a not-ready gear answers `503` from the platform health surface, not from this
  matrix.

The same grid drives the analytics gear's own surfaces, which own the `202`
job categories (`graph-analytics` DESIGN § Error Model).

**Atomic batches.** A failed batch always has exactly one outer `CanonicalError`: `invalid_argument` when item validation failed (per-item violations attached), `aborted` for CAS or serialization conflicts, `unavailable` for a dependency outage, `deadline_exceeded`, or `unknown`. Any non-success batch outcome means zero newly committed items and carries neither success counts nor a new graph revision — the sole exception is an idempotency replay, which returns the previously committed outcome.

**Plugins.** Provider and engine failures are normalized by the gear before crossing the public boundary: unsupported capability → `unimplemented`; incompatible version or configuration → `failed_precondition`; timeout → `deadline_exceeded`; cancellation → `cancelled`; throttling or temporary outage → `unavailable` (with retry-after); stale or rebuilding projection → `failed_precondition` (`PROJECTION_STALE`); malformed plugin response or detected projection corruption → `unknown` / `data_loss`. Vendor messages, URLs, status codes, and response bodies are protected diagnostics kept in access-controlled logs with a trace identifier; public `detail`, reason, and context use only Graph Storage vocabulary.

**Asynchronous jobs** (owned by the `graph-analytics` gear, its ADR-0002; the contract is recorded here because the two gears share the error model) have three error surfaces: (1) submission errors before `202` — validation, authorization, admission, dependency — returned immediately as a Problem, no job created; (2) execution errors after `202` — the terminal category, stable reason, safe structured context, and trace identifier are persisted with the job and replayed by the result endpoint, while status returns a failed-job envelope; (3) job-request errors — unknown or unauthorized job (`not_found`, indistinguishable), result requested before completion (`failed_precondition`, `JOB_NOT_COMPLETE`), invalid cancellation (`failed_precondition`), expired result (`not_found`, `JOB_RESULT_EXPIRED`). The SDK exposes the same terminal category and context.

**Route registration.** Each route registers every Problem status its runtime can produce through OperationBuilder — `standard_errors` plus explicit additional responses for the canonical outcomes it can reach (for example `499` cancelled, `501` unsupported capability, `503` dependency unavailable, `504` deadline exceeded). Every route registers its own set, so OpenAPI describes every failure a generated client or gateway can observe. *Found while building the prototype:* the shipped routes register `400`, `401`, `403`, `404`, `409`, `500` and `503`; `501` (traversal on an engine without the capability), `504` and `499` are produced but not described, and `404` is reachable on the `POST` routes too (a denied caller reads as absent) though only the `GET`/`DELETE` routes declare it. A gap between the description and the behaviour, to be closed route by route.

### Deadlines and Cancellation

**One absolute deadline per logical operation.** A deadline is created at admission (from the request or the applicable configured default) and the *remaining* budget is passed to every subsequent step: queue residence, provider and plugin calls, transaction attempts, backoff waits, and publication. A retry never starts when the remaining budget cannot accommodate it, and each per-attempt timeout is bounded by the remaining total. Local backstops (`statement_timeout`, cancellation tokens) remain, but they are floors under the absolute budget, not independent allowances. The same rule governs an accepted `202` job in the analytics gear: it gets its own job deadline, distinct from the submit request's, and the completed HTTP deadline is never reused or extended.

**Cancellation is resolved per phase**, so a cancellation never hides durable work:

- before the transaction begins — cancel and roll back; the client sees `cancelled`;
- once `COMMIT` has been issued and its outcome is unknown — the operation is resolved through the idempotency receipt, and a definite cancellation is never reported while the outcome is unknown;
- after a durable commit or a published job result — success wins even if response delivery was cancelled; the recorded outcome remains retrievable by idempotency key or job identifier;
- for `202` jobs — cancellation and result publication compete through a single persisted terminal-state transition, so exactly one of them wins.

**Found while building the prototype: the deadline is in force, the token is a
seam.** Every request opens with an absolute budget (`deadline_interactive`, or
its class's own deadline, below) and that budget is what actually stops long
work — traversal hops, provider calls and evolution scans all check it. The `CancellationToken` beside
it in `StoreCtx` is threaded through the same call sites and polled by them, but
in this build nothing signals it: no caller-supplied cancellation and no
connection-lifecycle source is wired to it, and the only thing that fires it is
the SDK's own contract test. A REST caller who disconnects still stops the work
— axum drops the handler future, which drops everything it was awaiting — so
the observable behaviour is right for HTTP and the gap is the *cooperative*
path: an in-process `ClientHub` caller cannot ask a running operation to stop
early, and a shutdown cannot interrupt one before its deadline. The seam is
present so that wiring it later is a change at the edges rather than through
every signature.

The same rules apply during shutdown.

**The configured default depends on the operation's class.** Reads get
`deadline_interactive_secs`. Writes (`ingest`, `delete_node`, `delete_edge`,
`purge_node`, and a type registration that revalidates or migrates stored rows)
get `deadline_write_secs`. Administration (a registration that touches only the
catalogue, a source namespace transfer) gets `deadline_admin_secs`. The two
class deadlines are optional, run from 1 to 3 600 seconds, and fall back to the
interactive one, so a deployment that sets neither behaves as before. The class
is decided where the clock starts (`authorize_any`), from the action being
authorized; a dry run asks for `read` and gets the deadline of the registration
it previews, since it does the same work. One deadline did not fit both kinds of work: an embedded ingest of
thousands of nodes on a slow disk outlasted ten seconds and failed with
`deadline_exceeded`, and raising the one deadline for it raised it for every
read too. A deadline past the gateway's own 30 s ceiling serves in-process
callers only: a REST caller is answered by the gateway first.

**Expired idempotency receipts.** **Status, found while building the prototype: specified, not built.** No cleanup runs (`idempotency_retention_days` exists as a key and is read by nothing) and no compact tombstone is written; a receipt lives until the source epoch changes (§ Capacity and Admission Contract, the note under the table; #4874). As specified: retention deletes the recorded response, not the guarantee: a compact tombstone (tenant, producer, key, request hash, committed revision) outlives the full record. A retry whose key matches only a tombstone is answered with `IDEMPOTENCY_KEY_EXPIRED` (`failed_precondition`) — the caller must reconcile and issue a new logical request. Absence of a full response record never by itself grants permission to re-execute an uncertain key.

### Readiness Matrix

Readiness is per capability, not one global boolean: a component is `Healthy`,
`Degraded`, or `Unhealthy`, and only some states take the whole gear out of
service. For every non-healthy state the matrix names three things — what stays
available, the exact canonical rejection for what does not, and how the component
returns to `Healthy`. A degraded component never silently widens behavior.

The matrix is read in two places. The platform's `/readyz` and `/health`,
served by the api-gateway — on a listener of its own when the deployment
separates it — carry one composite check for the gear: `unhealthy` when the
gear is not ready, `degraded` when it is ready with any row degraded or
unhealthy, `healthy` otherwise, with a message that names components and
nothing else. The gear's own `GET /health/ready` carries the rows. Both are
unauthenticated, as orchestrator probes are, so a row's text is written for
every deployment alike: it says what is wrong and what to do, and what a
dependency said — a driver error, a provider's endpoint — goes to the gear's
log instead.

| Component | State | Blocked operations (canonical rejection) | Operations that remain available | Recovery transition |
|---|---|---|---|---|
| Database, migrations | `Unhealthy` — unreachable or migrations unapplied | Everything; gear not ready, no traffic admitted | None | Connectivity restored and migrations applied; probe re-runs on an interval and flips to `Healthy` without restart |
| AuthZ resolver | `Degraded` — elevated latency | Nothing; requests consume more of their deadline | All | Automatic when latency returns below threshold |
| AuthZ resolver | `Unhealthy` — unreachable | Every authenticated data path fails closed, `unavailable` / `DEPENDENCY_UNAVAILABLE`; gear not ready | Unauthenticated health/readiness endpoints only | Automatic on reconnect; no local state to rebuild |
| Types registry | `Unhealthy` — unreachable (from ADR-0007 stage 2) | Registration of new types, `unavailable` / `DEPENDENCY_UNAVAILABLE`; ingest against known types continues from the projection | — | Automatic on reconnect; the projection is re-validated before flipping to `Healthy` |
| Embedding provider | `Degraded` — provider unavailable | Requests with `embed=true`, `unavailable` / `DEPENDENCY_UNAVAILABLE`; vector arms of search omitted with the response saying so | Ingest with `embed=false`, lexical search, traversal, projections, reads | Automatic on provider recovery; vectors missed while degraded are stale by input hash and re-embedded by the normal path |
| Embedding-space identity | `Unhealthy` — active identity ≠ stored identity | Vector and hybrid search, `failed_precondition` / `EMBEDDING_SPACE_MISMATCH` | Lexical search, ingest, traversal, projections, reads — the gear stays ready | Operator runs the re-embedding lifecycle (ADR-0004) to `cutover`; identity match restores the capability automatically at cutover |
| Graph-engine plugin | `Degraded` — stale projection or unprovable cursor | Capabilities unique to the plugin, `unimplemented` / `CAPABILITY_UNSUPPORTED` | Everything routable to the built-in PostgreSQL engine | Plugin acknowledges a rebuild from the current `(source_epoch, graph_revision)`; the gear re-activates it through the activation gate |
| Graph-engine plugin | `Unhealthy` — incompatible version or configured selector matches nothing | Plugin-only capabilities; the gear stays ready and routes to the built-in engine, except when an explicit selector matched nothing, which is a readiness failure | Built-in engine paths | Operator registers a compatible instance or corrects the selector; re-selection follows the deterministic rules |
| Dynamic indexes | `Degraded` — building or backfilling | Filters on the affected attributes, `failed_precondition` / `INDEX_NOT_ACTIVE` | Every other filter, and all non-filter operations | Automatic when the build reaches `active`; queued builds are visible with position and estimate |
| Dynamic indexes | `Unhealthy` — build failed | Filters on the affected attributes, same rejection with a `failed` sub-state | As above; the gear stays ready | Invalid index is dropped and the intent retried under the DDL queue; repeated failure requires operator action and is surfaced as such |
| Tenant reconciliation | `Unhealthy` — a tenant's deletion generation is unsatisfied | All operations for the affected tenant, `failed_precondition` / `TENANT_FENCED`; gear not ready until reconciliation completes | Other tenants are unaffected once reconciliation has finished for them | Deletion re-executed and acknowledged to the lifecycle owner (§ Tenant Offboarding) |
| Metric annotation source | `Degraded` — analytics gear reachable, no entry at this revision | Nothing | Projections served without annotations, saying so | Automatic when the analytics gear publishes an entry at the current pair. Never `Unhealthy`: an optional gear's absence must not take the graph out of service |

The readiness endpoint reports per-component state with named problems and, for
degraded components, the recovery condition being waited on. The aggregate is
ready only when no component *whose failure blocks every operation* is
`Unhealthy` — the embedding-space row above is `Unhealthy` and the gear stays
ready, because a mismatch blocks the vector arms and nothing else, and taking
the graph out of service for it would be worse than the fault. (An earlier draft
said "no component is `Unhealthy`", which that row contradicted; the row is the
specific statement and wins.) Every blocked operation above is rejected with the
canonical category and stable reason from § Error Model — a degraded capability
never returns a partial or best-effort result in place of the rejection.

**Found while building the prototype: what the shipped matrix reports.** Five
rows have no component behind them in this build and are reported as
`not_implemented` rather than as `Healthy` — the authorization-resolver probe
(the platform PEP publishes no health surface), the types registry as a runtime
dependency, dynamic indexes, tenant reconciliation and the metric-annotation
source — so an operator sees what the gear cannot yet say instead of a green
light that means nothing.
And the embedding
provider's outage does not yet degrade hybrid search to its lexical arm as the
row prescribes — a hybrid search whose query cannot be embedded fails
(`unavailable`), which is honest but not the documented behaviour.

### Telemetry and Audit Contract

**Status, found while building the prototype.** The audit record and its `ingest_audit` table are not built, and `fr-observability` is emitted in part: operation duration, items and cuts, payload sizes and pool occupancy (README § Metrics), without arm timings, frontier sizes or a counter per admission limit; the content prohibition below is the rule the shipped logging is written to. The database server's own messages quote the values it was sent, so a failure logs its SQLSTATE and not its message.

Telemetry is deny-by-default for content. Prohibited in logs, spans, metrics, and error attributes — raw or truncated: search/query text, node and edge payloads, chunk and snippet text, composed embedding input, embedding vectors, schema instances, provider request/response bodies, credentials and authorization headers. Permitted: counts, byte sizes, durations, bounded backend/stage/outcome enums, graph revision, and opaque correlation identifiers. Tenant, node, type, scope, and idempotency identifiers never appear in metric labels; they may appear in access-controlled logs and traces only as digests.

Every attempted logical mutation writes a payload-free audit record, linked durably to the ingest transaction for committed mutations (table `ingest_audit`): tenant and producer, operation kind, opaque request/trace correlation, idempotency-key digest and request hash, scope-identity digest and generation where applicable, revision before/after, per-entity-family counts (inserted/updated/deleted/unchanged/materialized), and the terminal outcome (commit, replay, conflict, stale, rollback, or problem type). Sampled traces cannot reconstruct a lost-response replay or a wrong scope replacement after the fact; the audit record can.

### Traversal Backend Sketch

The `GraphQueryPort` is the graph-engine plugin surface (`cpt-cf-graph-storage-contract-graph-engine-plugin`): engines declare capabilities and answer undeclared operations with a typed not-implemented error. The built-in PostgreSQL engine is the default plugin; it implements the port contract (seeds, bounded expansion, per-hop filters, budgets, truncation semantics) with one backend, the two-query hop.

**The two-query hop.** One scoped query over the edge table for the incident edges, then one scoped query over the endpoints, whose authorised result becomes the next frontier. It needs no platform capability beyond entity queries, keeps the walk inside the caller-authorised subgraph by construction, and measured p95 0.37 ms per hop on 200k nodes / 600k edges. Two query-shape rules bind it, both measured and both invisible in the SQL's logical meaning:

- Membership in "either endpoint of an incident edge" must be **one semi-join over the union of the endpoint columns**. The equivalent `id IN (src) OR id IN (dst)` cannot drive an index off two hashed subplans and degrades to a sequential scan of the node table — 15.2 ms against 0.30 ms for the same rows.
- Every statement must be **projected to the columns actually read**. An unprojected query loses the index-only scan and visits the heap for every row — 0.371 ms against 0.079 ms.

`the_hop_and_the_filtered_listing_have_an_index_to_use` checks the hop's plan against a real server. Pruning between hops on the caller side is what keeps expansion proportional to the authorized reachable set.

**A single-statement hop is a later option, not in the gear.** Scoped CTEs (`toolkit-db` PR #4584, secure-orm ADR-0001) let a hop render as one statement. On the development stand it gave the same results as the two-query hop and paid off only on tail latency at a database round trip of 2 ms or more (ADR-0001 addendum).

The full graph-engine evaluation behind this strategy (12-engine scoreboard, FalkorDB/ArcadeDB smoke tests, AGE growth map, mirror-swap contingency triggers) is preserved in [graph-engine-alternatives.md](./graph-engine-alternatives.md).

### Plugin Selection and Lifecycle

**Status, found while building the prototype: specified, not built.** This section is the target contract. The composition root (`gear.rs`) constructs the built-in `PgGraphStore` and `PgGraphEngine` directly and picks the embedding provider by configuration from a closed set; nothing registers a GTS plugin instance, nothing selects through a scoped ClientHub client, and an implementation developed elsewhere has no runtime path to `GraphServices`. The three SDK traits are the ports the built-ins implement, and the only ClientHub registration the gear makes is its own `GraphStorageClientV1`. Runtime registration and selection are tracked as [#4873](https://github.com/constructorfabric/gears-rust/issues/4873); until it lands, replacing a built-in is a code change, and README § Known limitations says so.

The platform baseline (PluginV1, types-registry registration, scoped ClientHub clients) supplies the mechanics; this section owns the Graph Storage-specific contracts, defined separately for graph stores, graph engines and embedding providers:

- **GTS plugin schemas**: three siblings off the platform plugin base — `gts.cf.toolkit.plugins.plugin.v1~cf.core.graph.embedding_provider.v1~`, `gts.cf.toolkit.plugins.plugin.v1~cf.core.graph.graph_engine.v1~` and `gts.cf.toolkit.plugins.plugin.v1~cf.core.graph.graph_store.v1~`. A derived type carries its ancestry in the identifier, as every other gear's plugin does (`…~cf.core.credstore.plugin.v2~`, `…~cf.llmgw.provider.plugin.v1~`). Validated properties — provider/engine identity, declared capabilities and authorization predicates, embedding-space identity or projection characteristics, priority.
- **Versioned SDK traits** (`GraphStoreV1`, `GraphEngineV1`, `EmbeddingProviderV1`) with typed request/result/error models; the schema major maps one-to-one to the trait version, and a registered instance resolves to a scoped ClientHub client of the matching trait version — an incompatible version is a deterministic selection error, never a silent downgrade.
- **Selection**: with no selector configured, the built-in default is used (built-in PostgreSQL store, built-in PostgreSQL engine, in-process ONNX provider); ties break deterministically on (priority, instance id). An **explicitly configured selector that matches nothing compatible never falls back** — it is a deterministic selection error and a readiness failure, because silently substituting a different embedding space or engine semantics would hide a deployment error.
- **Readiness and churn**: a selected plugin participates in readiness; cached selections are invalidated on instance disappearance or re-registration, and re-selection follows the same deterministic rules.
- **Source epoch fencing (graph engines)**: the gear owns a non-reusable source epoch (timeline identifier) paired with the graph revision; a point-in-time restore of PostgreSQL starts a new epoch. Every engine reports its applied (epoch, revision) cursor; on epoch mismatch, revision rewind, or an unprovable cursor the gear fails closed or routes to the built-in backend until the plugin acknowledges a rebuild from the current epoch. The plugin owns projection reset/rebuild mechanics; the gear owns the epoch, the rebuild handoff, the activation gate, and the routing decision.
- **Built-in PostgreSQL engine routing**: the Traversal Service always calls `GraphEngineV1` through the port — never a backend directly — and the gear is to register its own PostgreSQL adapter as the built-in `GraphEngineV1` implementation with a GTS instance and a scoped ClientHub client, exactly like an external plugin (not built: #4873; today the adapter is constructed directly). The adapter itself stays in `graph-storage/src/infra` (no separate crate); what the plugin path adds is uniform registration, selection, capability negotiation, and fallback routing.
- **Built-in PostgreSQL store routing**: identical to the engine rule and stated separately because it is the one most easily assumed away. Domain services call `GraphStoreV1` through the port only; the gear is to register its own PostgreSQL implementation as the built-in store with a GTS instance and a scoped ClientHub client, exactly as an external store would be registered (not built: #4873; today it is constructed directly). It lives in `graph-storage/src/infra` for packaging convenience, not as a privilege — once registration exists, replacing it is a registration change, not a code change.
- **Conformance**: every implementation — real and fake — runs the same contract suite, including the resource-scoped adversarial authorization tests. The suite plus the in-memory fake ship in v1 (ADR-0001 § Decision Outcome point 5), so a trait change only PostgreSQL can satisfy fails on the fake rather than on the first external vendor.

**Two kinds of "cannot serve this", and they resolve differently.** Conflating
them is what makes a pluggable data plane fail confusingly, so they are named
apart:

| | Deployment-level | Request-level |
|---|---|---|
| Question | Can this implementation do X at all? | Can it do X *for this caller's scope*? |
| Declared by | `StoreCapabilities` / `EngineCapabilities` at registration | The implementation, per call |
| Answer | `Unsupported` from the affected method, capability absent from readiness | The request is **declined**, not failed |
| Gateway behavior | An explicitly configured selector that matches nothing **never** silently substitutes — deterministic selection error and a readiness failure | Route to another implementation that can serve it, or to the built-in store; log the declining implementation and the reason |

The request-level case is why capability is not a startup-only property:
whether an implementation can enforce a scope depends on *the caller's
`AccessScope`* — a CTE body, for one, cannot express a scope whose filters reach
beyond tenant — so the same deployment, with the same configuration, can serve
one caller and decline the next.

A decline is therefore a first-class outcome, distinct from an error:
`GraphStoreError::ScopeUnservable` / `GraphEngineError::ScopeUnservable`, carrying
the reason and nothing about the caller. The gateway owns what happens next — it
falls back along a documented order ending at the built-in store, records which
implementation declined and why, and exposes a counter per (implementation,
reason) so a deployment silently running on its fallback is visible rather than
merely slow. A decline never changes the answer: the fallback serves the same
rows under the same scope, or the request fails closed.

What a decline may **not** do is weaken a guarantee. An implementation that
cannot meet an ordering obligation declares the capability unsupported at
registration; it does not decline per request and hope the caller does not
notice, and it never approximates.

### Capacity and Admission Contract

Every bound the gear enforces is a named configuration key with a safe default and a hard range (operators can tune within the range; values outside it are rejected at startup). Defaults are initial spec-level values — benchmarks may adjust them before v1 freeze, within the stated ranges.

| Bound | Config key (`graph-storage.limits.`) | Default | Hard range | Enforced at |
|---|---|---|---|---|
| Ingest batch: nodes | `ingest_max_nodes` | 10,000 | 1 – 50,000 | Admission |
| Ingest batch: edges | `ingest_max_edges` | 20,000 | 1 – 100,000 | Admission |
| REST request body | `rest_max_body_bytes` | 32 MiB | 1 – 128 MiB | REST edge |
| Node payload size | `payload_max_bytes` | 64 KiB | 1 KiB – 1 MiB | Admission (ADR-0003 ceiling) |
| Producer key or node name | `identifier_max_bytes` | 2 KiB | 64 B – 64 KiB | Admission, per node key, name, edge endpoint and discriminator on ingest; and per identifier a caller hands any other call — traversal seeds and neighbourhood root, node and edge keys on reads and deletes, type ids and type patterns, source namespace and owner. A longer one names nothing ingest could have stored. The 64 B floor still fits an edge key, a SHA-256 in hex |
| Search query text | `search_query_max_bytes` | 8 KiB | 64 B – 1 MiB | Admission |
| Node content size | `content_max_bytes` | 2 MiB | 64 KiB – 16 MiB | Admission |
| Total size of one node or edge (envelope + name + payload + content) | `item_max_bytes` | 256 KiB | 4 KiB – 4 MiB | Admission, per item |
| Adjacency returned on node read, **per direction** (outgoing and incoming are bounded separately, so one read returns at most twice this) | `node_read_max_adjacency` | 100 | 1 – 1,000 | Admission |
| Labels attached to one node or edge | `labels_max_per_object` | 32 | 1 – 256 | Admission |
| Labels in a tenant's registry | `labels_max_per_tenant` | 1,000 | 10 – 100,000 | Admission |
| Traversal depth, and neighborhood depth with it — one ceiling for both bounded walks. The latency NFR is measured at depth 3 only; deeper is admitted and bounded by the node, frontier, edge-scan and deadline limits, with no latency promise (PRD `nfr-traversal-latency`) | `traversal_max_depth` | 5 | 1 – 8 | Admission |
| Traversal node budget | `traversal_max_nodes` | 1,000 per request, 10,000 hard | 1 – 10,000 | Admission + per hop |
| Traversal frontier per hop | `traversal_max_frontier` | 10,000 | 100 – 100,000 | Engine, per hop |
| Traversal edges scanned | `traversal_max_edges_scanned` | 100,000 | 1 – 10,000,000 | Engine, **per hop** (see below) |
| Search arm limit | `search_max_arm_limit` | 50 | 1 – 500 | Admission |
| Projection page size | `projection_max_page` | 200 | 1 – 1,000 | Admission |
| Edge listing page size, and its default | `edge_list_max_page` | 200 | 1 – 1,000 | Admission; sized against `response_max_bytes` at startup as the projection page is |
| Keys one read over a set of nodes names (`get_nodes`, `list_edges_among`) | `node_batch_max` | 1,000 | 1 – 10,000 | Admission |
| Edges among a set of nodes, page size, and its default | `edges_among_max_page` | 1,000 | 1 – 10,000 | Admission; a page is cut at `response_max_bytes` with a cursor |
| Rows a listing count counts exactly | `projection_count_max` | 10,000 | 1 – 1,000,000 | Store; past it the count is the ceiling with `capped` |
| Interactive statement deadline | `deadline_interactive` | 10 s | 1 – 60 s | DB `statement_timeout` + cancellation token |
| Write deadline | `deadline_write_secs` | the interactive one | 1 – 3,600 s | Request budget, checked between steps |
| Administration deadline | `deadline_admin_secs` | the interactive one | 1 – 3,600 s | Request budget, checked between steps |
| Per-tenant concurrent ingest batches | `tenant_max_ingest` | 4 | 1 – 64 | Admission |
| Per-tenant concurrent queries | `tenant_max_queries` | 32 | 1 – 1,024 | Admission |
| Cumulative hydrated payload bytes in one response | `response_max_payload_bytes` | 16 MiB | 256 KiB – 128 MiB | Domain, before hydration |
| Total serialized response bytes | `response_max_bytes` | 32 MiB | 1 – 256 MiB | Domain, before serialization |
| Edges returned in one response | `response_max_edges` | 20,000 | 100 – 200,000 | Domain, before hydration |
| Snippet, chunk-provenance and annotation bytes | `response_max_annotation_bytes` | 2 MiB | 64 KiB – 32 MiB | Domain, before hydration |
| Global concurrent ingest batches | `global_max_ingest` | 32 | 1 – 512 | Global admission |
| Global concurrent queries | `global_max_queries` | 256 | 1 – 8,192 | Global admission |
| DB connections reserved for interactive reads | `interactive_reserved_connections` | 25 % of the pool | 0 – 75 % | Global admission |
| Registered types per tenant | `types_max_per_tenant` | 500 | 10 – 20,000 | Type registration |
| Indexed payload paths per tenant | `indexed_paths_max_per_tenant` | 50 | 0 – 1,000 | Type registration |
| Indexed payload paths deployment-wide | `indexed_paths_max_global` | 5,000 | 0 – 100,000 | Type registration |
| Retained old-version indexes per path | `index_retained_versions` | 1 | 0 – 5 | Retirement |
| Pending index/backfill jobs per tenant | `ddl_max_pending_per_tenant` | 4 | 1 – 64 | DDL queue admission |
| Concurrently running index builds (deployment) | `ddl_max_running` | 1 | 1 – 8 | DDL queue dispatch |
| Estimated index build disk footprint | `ddl_max_estimated_bytes` | 32 GiB | 1 – 1,024 GiB | DDL queue admission |
| Idempotency record retention | `idempotency_retention_days` | 7 days | 1 – 90 days | Background cleanup -- **not built**: the key exists and is read by no cleanup, so receipts expire only with the source epoch (#4874) |

The analytics ceilings, job deadline, global memory pool, queue depth and metric-cache retention bounds move to the `graph-analytics` gear with the computation (graph-analytics ADR-0002); they are configuration of a different deployment unit, which is the point of the split.

`item_max_bytes` exists because the per-field ceilings do not compose: a producer can stay inside `payload_max_bytes` and `content_max_bytes` on every field and still push a multi-megabyte object by filling all of them at once, and `rest_max_body_bytes` only bounds the batch. It is part of the public API contract, not an internal guard, and is documented on the ingest endpoint alongside the batch bounds.

Enforcement is layered, and the authoritative layer is shared:

1. **REST edge** — DTO validation and body-size caps as a fast-fail projection of the contract; never the only guard.
2. **Domain admission layer** — the authoritative check, executed identically for REST handlers and the ClientHub local client; nothing reaches storage or an engine backend without passing it. Per-tenant concurrency gates live here.
3. **Execution backstops** — database `statement_timeout`, cooperative cancellation tokens on long computations, and per-hop/cumulative budget checks inside the traversal engines.

Rejections are classified by cause, not by the fact that a limit was involved: a value outside a documented hard range is `out_of_range` (backoff can never make it valid), a malformed or internally inconsistent combination of limits is `invalid_argument`, and only transient quota, concurrency, queue, or memory pressure is `resource_exhausted` (retryable, with a retry-after hint); termination by time or cancellation is `deadline_exceeded` or `cancelled`. The Error Model section defines the client disposition for each class.

Every rejection carries the limit name, the configured bound, and the requested value in structured context. Every limit exposes a saturation counter (rejections) and a high-watermark gauge, so capacity pressure is visible in telemetry before it becomes an incident (`cpt-cf-graph-storage-fr-observability`), including idempotency-record retention and cleanup-lag gauges.

**Found while building the prototype: which rows the shipped gear enforces.**
`ingest_max_nodes`, `ingest_max_edges`, `payload_max_bytes`, `item_max_bytes`,
`node_read_max_adjacency`, `traversal_max_depth`, `traversal_max_nodes`,
`traversal_max_frontier`, `traversal_max_edges_scanned`, `search_max_arm_limit`,
`projection_max_page`, `edge_list_max_page`, `node_batch_max`, `edges_among_max_page` and the interactive deadline are configuration keys with
the defaults above; four hard ranges differ from the table, deliberately —
`traversal_max_frontier` admits 1 (a test needs a frontier of one),
`traversal_max_edges_scanned` runs to 10,000,000, `deadline_interactive_secs`
to 300 (the gateway's own 30 s ceiling is the binding one, ADR-0006) and
`idempotency_retention_days` to 365. `embedding_input_max_bytes` (8 KiB,
64 B – 256 KiB) bounds the composed embedding input and is not in the table
above. It is an upper bound on what is *sent* to a provider, not on what a
vector *represents*: every provider has a window of its own, and the
narrower of the two decides. The in-process ONNX provider embeds at most
`max_tokens` tokens and, for the `MiniLM` artifacts it targets, the
tokenizer fixes the sequence at 128 — roughly 500 to 700 characters of
English — so with the default models the byte limit is never what cuts,
and text past the window is not represented in the vector at all. That cut
is not silent at the configuration level: the window and its truncation
rule (`max_tokens`, `truncation: longest_first`) are part of the recorded
embedding-space identity, so two deployments that embed differently
cannot share a space. It is not reported per request — the provider
contract returns no truncation signal — so a producer whose vectorized
fields run long should put what should rank first, first. A remote
provider's window is its model's, and is not visible to the gear. `traversal_max_edges_scanned` is applied per hop rather than
cumulatively: each hop's scan is bounded, the walk's total is not. A hop that
reaches the bound reports `EdgeScanCap` — it reads one row past the budget to
know, then discards it — so a partial subgraph is no longer indistinguishable
from a whole one. A cumulative budget across the walk is what the table's
"cumulative" describes and is not built. The `content_*`, `labels_*`, `tenant_max_*`,
`global_max_*`, `interactive_reserved_connections`, `response_max_*`,
`types_max_per_tenant`, `indexed_paths_*` and `ddl_*` rows belong to deferred
features (content, labels, the admission layer, aggregate response bounds, the
index lifecycle) and have no key yet; `idempotency_retention_days` exists as a
key and is read by no cleanup, so receipts expire only with the source epoch.

**Seed admission.** Because every seed survives truncation, the seed set is bounded before expansion begins: after authorization and deduplication, a request whose distinct authorized seeds exceed the effective node budget is rejected with `out_of_range` (naming the seed count and the budget) rather than silently exceeding the budget. Seeds are ordered deterministically by node key, and the response reports the admitted seed count alongside truncation metadata.

**Aggregate response bounds.** Per-item ceilings do not compose into a bounded
response: 10,000 nodes each within `payload_max_bytes` is roughly 625 MiB before
adjacency, returned edges, chunk provenance, snippets and metric annotations are
counted. The four `response_max_*` bounds above are therefore enforced on the
aggregate, in the domain layer, **before hydration** — the result set is
deterministically truncated or paginated at the ordering the query already
established, and the response reports the truncation rather than discovering the
limit while serializing. REST and the ClientHub local client are bound by the
same numbers, because the bound protects the process, not the transport.

**Fairness across shared pools.** Per-tenant limits bound what one tenant may
*start*; they do not bound what one tenant may *hold*. A tenant staying inside
`tenant_max_queries` can still occupy every database connection, and admitted
work from many tenants meets again in the same pools. The contract therefore has
three parts:

1. **Global caps alongside per-tenant caps** (`global_max_ingest`,
   `global_max_queries`) — the admission layer holds both, so the sum of
   per-tenant allowances can exceed capacity without over-committing it.
2. **Bounded per-tenant queues with tenant-fair dispatch.** Each tenant has its
   own bounded queue; the dispatcher serves queues round-robin over tenants with
   at least one waiting request, so service is proportional to the number of
   active tenants rather than to the number of requests one tenant submits.
   A full tenant queue is `resource_exhausted` / `TENANT_CONCURRENCY` with a
   retry-after hint; a full global pool is `QUEUE_FULL`.
3. **Reserved interactive capacity.** `interactive_reserved_connections` keeps a
   share of the connection pool unavailable to background work — index builds,
   backfills, re-embedding, cleanup — so an operator-triggered migration cannot
   starve user-facing reads. Background work runs at the lowest dispatch priority
   and yields its slot at chunk boundaries.

Dequeue is FIFO within a tenant queue. A cancelled or deadline-expired request is
removed from its queue without occupying a dispatch slot, and the caller sees
`cancelled` or `deadline_exceeded` rather than a late execution. Analytics has
its own pools in the `graph-analytics` gear (its ADR-0002) under the same three
rules; this section governs ingest, queries, provider calls, index builds and
re-embedding inside this gear.

**Index and DDL admission — specified, not built.** Nothing below this
paragraph exists in the gear: there is no DDL queue, no capacity reservation,
no index-activation lifecycle and no `ddl_*` configuration key, and a declared
`index` path is filterable the moment it is declared (PRD
`cpt-cf-graph-storage-fr-index-admission`, still unchecked; ADR-0003's two
platform asks, still unraised). It is written out because the shape of the
admission is the decision, and because the first thing anyone building it will
need is the reason each bound exists. Read it as the design it is, not as a
description of this build.

Authorization to register a type is not a resource
bound: an ontology administrator acting entirely within permission can publish
type versions whose accepted `index`, `full_text_search` and `vector_search`
traits each commit durable index intent, launch `CREATE INDEX CONCURRENTLY` and
scan the whole table. Left unbounded that starves the shared PostgreSQL instance
for every tenant. Registration therefore passes capacity admission before index
intent is committed:

- the per-tenant and deployment-wide caps on registered types and indexed paths
  above are checked at registration; exceeding one is `resource_exhausted` naming
  the bound, not a silently queued build;
- the estimated build footprint (row count × indexed path cardinality × index
  kind) is compared against `ddl_max_estimated_bytes` and against free space,
  and capacity is **reserved before the intent row commits** — an intent that
  cannot be built is never accepted;
- accepted intents enter a durable, tenant-fair DDL queue bounded by
  `ddl_max_pending_per_tenant`, dispatched at most `ddl_max_running` at a time
  deployment-wide, at background priority under the interactive reservation;
- old-version indexes are retained per `index_retained_versions` during
  migration and retired afterwards, so a stream of type versions cannot
  accumulate indexes indefinitely;
- when the shared budget is exhausted the queue applies backpressure —
  registrations are rejected with a retry-after hint rather than accepted into
  an unbounded backlog.

Filters remain admissible only against `active` annotations (ADR-0003), so
queued or building intent never admits a filter that would become a sequential
scan.

### Base Ontology Publication

The SDK submits the base ontology defined in § 3.1 (Base Ontology GTS
Schemas) — the three abstract bases and the six family types — and the schema
of the type catalogue's authorization resource (`gts.cf.core.graph.type.v1~`,
which is not part of the ontology) to the `toolkit-gts` inventory
(`graph_storage_sdk::gts`), as the other gears publish their type schemas: the
ontology is the public contract producers derive from, and a process that links
only the SDK publishes it too. The gear submits its permission instances (one
`AuthzPermissionV1` per resource and action the PEP checks: node read, write,
delete and purge; type read and admin; tenant offboard; `src/gts.rs`). Every permission's resource
type is therefore in the registry, which the policy-engine requires of a policy
naming it without a wildcard. types-registry seeds the inventory at its own startup,
so producers can derive types and administrators can grant permissions before
any runtime registration happens, and the gear makes no call to the registry.
The submitted schemas are the same embedded documents the gear validates
against; `tests/types_registry.rs` seeds the real registry with them and reads
them back byte-identical, because one entry the registry refused would stop its
startup and the platform's. Registration is idempotent
for byte-identical schemas; a schema change to a base type is a new GTS version,
never an in-place edit, because producer types are already derived from the
existing one.

**Found while building the prototype: publication happens twice, in two
registries, at two moments.** The paragraph above describes the platform
types-registry, which is what producers browse. The gear also keeps its own
per-tenant projection of the types it validates against (`gts_type`, § 3.7), and
that copy cannot be written at startup: it is per tenant, and the tenants are
not known then. It is published on a tenant's **first type registration**, with
whichever base schemas that tenant is missing prepended to the caller's own
batch, so ancestors and descendants commit together.

Without that, the first registration a producer ever attempts fails on an
ancestor nobody registered — and it fails for the producer, not for the gear,
which is the wrong place for the error to appear. Deferring to first use rather
than seeding at startup also means a tenant that never touches the graph carries
no rows, and a tenant created later still finds its ancestors.

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
