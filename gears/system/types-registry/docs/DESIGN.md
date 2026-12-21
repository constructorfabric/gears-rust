# Technical Design — Types Registry

- [ ] `p1` - **ID**: `cpt-cf-types-registry-design-types-registry`

> Checklist `p1`/`p2` values are specification-item priorities inherited from the DESIGN template, not product delivery phases. Product P1/P2 scope is stated in the PRD and explicitly in this document's prose.

## Table of Contents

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
  - [3.8 Deployment Topology](#38-deployment-topology)
- [4. Additional context](#4-additional-context)
  - [Open questions](#open-questions)
  - [Benchmark profile](#benchmark-profile)
  - [Implementation prerequisites](#implementation-prerequisites)
- [5. Traceability](#5-traceability)

<!-- /toc -->

## 1. Architecture Overview

### 1.1 Architectural Vision

Types Registry is a control plane for type contracts. It owns the identity, definition, evolution, and platform-facing usability of GTS Type Schemas and registered GTS Instances, but none of the runtime objects that conform to them. Consumers use one versioned SDK and REST surface regardless of origin. Managed guarantees are decided entirely from registry-owned state; externally managed definitions are delegated live to their owning Registry Source Plugin and never projected locally. The identifier spaces are disjoint: managed admission enforces the closed boundary, while external sources contractually owe the same rule and their returned content is not parsed to re-enforce it (ADR-0002, ADR-0007, ADR-0011).

A Registry Reference is a deterministic UUID derived from the canonical GTS Identifier and persisted by domain gears in place of the identifier string (ADR-0001). A managed identifier names a logical entity with immutable authored history: a major-only identifier is mutable through retained revisions, while a minor-bearing identifier is admitted once and pins references at that minor. Minor sequences are contiguous; compatibility is enforced across each stable Type Schema major except where a cross-minor waiver is explicitly recorded, while major 0 is exempt and quarantined from stable schemas' resolution closures and derivation chains (ADR-0003, ADR-0004, ADR-0005, ADR-0006, ADR-0015). Revisions retain admission snapshots, while the current-state projection materializes effective artifacts and may change when floating dependencies advance.

Registration and deletion use one asynchronous read/reconcile/conditional-write protocol. Acceptance binds the `Idempotency-Key` to the request fingerprint, persists the operation and candidates with a ToolKit outbox message in one transaction, and returns the operation; a worker performs dependency-aware partial admission and records an outcome for every candidate. Purge is the only mutation outside this path: synchronous, operator-invoked, and disabled by default (ADR-0012, ADR-0013). The read and query shape follows from GTS identity: `chain_ids()` derives hierarchy without graph traversal, managed discovery matches patterns exactly in SQL over stored parsed segments while external results are confirmed by the GTS matcher, and relationships needed for deletion safety and impact analysis are stored as flat managed dependency edges.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-types-registry-fr-id-resolution` | Deterministic Registry References; durable managed forward/reverse mappings and tombstones; federated fallback for unresolved keys. See *Identity & Reference Service* in §3.2. |
| `cpt-cf-types-registry-fr-register-schemas`, `cpt-cf-types-registry-fr-register-instances` | Always-asynchronous read/reconcile/conditional-write with request idempotency, per-candidate outcomes, and dependency-aware partial admission. See *Admission Pipeline* in §3.2 and *Batch admission* in §3.6. |
| `cpt-cf-types-registry-fr-dry-run` | A mode of the same admission operation that runs every check and suppresses the commit. See *Admission Pipeline* in §3.2. |
| `cpt-cf-types-registry-fr-validate-schema-compat` | `BACKWARD` comparison of resolved effective schemas against one baseline, with checker provenance recorded; major 0 and explicit cross-minor waivers follow their separate profiles. See *Compatibility & Evolution Policy* in §3.2. |
| `cpt-cf-types-registry-fr-minor-version-profile` | Per-major choice between mutable major-only identity and a gap-free immutable minor sequence opening at `M.0`; `skip_compatibility_check` waives one cross-minor check and is recorded. See *Compatibility & Evolution Policy* and *Dependency-aware partial admission* in §3.2. |
| `cpt-cf-types-registry-fr-validate-type-derivation` | Identifier-derived chain validation against every managed base under one resolution-closure dialect. See *Compatibility & Evolution Policy* in §3.2. |
| `cpt-cf-types-registry-fr-gts-validation` | All GTS semantics come from `gts-rust`; the managed profile adds Draft-07 and identifier restrictions, while federation does not reinterpret source content. See §2.2, *Admission Pipeline*, and *Compatibility & Evolution Policy* in §3.2. |
| `cpt-cf-types-registry-fr-ref-tracking` | Flat managed dependency edges for derivation, `$ref`, and Instance-to-schema relationships; used for deletion safety and impact analysis. An entity reference (`x-gts-type-ref` / `x-gts-instance-ref`) creates no edge. See *Dependency Graph & Deletion Safety* in §3.2. |
| `cpt-cf-types-registry-fr-type-query-assistance` | Exact managed matching in SQL over stored parsed segments, GTS matcher confirmation of external results, source-major federation, and a bounded complete Registry Reference set. See *Query Assistance & Discovery* in §3.2. |
| `cpt-cf-types-registry-fr-tenant-ownership` | Global or tenant ownership stored on each Managed Entity; tenant visibility follows the directed descendant relation, computed from the subject tenant; `read`/`list` decisions narrow its tenant-owned part by ownership constraints, never widen it; confirmed global-only lookups need no registry decision. Under the proposed ADR-0009 exception, a denied `read` produces a miss for each affected key. A denied `list` stops discovery. See *Visibility Resolver* and *Read authorization* in §3.2. |
| `cpt-cf-types-registry-fr-registration-authority` | Global writes use `PlatformSecurityContext`; tenant creation requires a Region grant per identifier. Tenant revisions and deletions require the corresponding action and a matching owner per target. See *Tenant-plane authorization* and *Platform-plane authorization* in §3.2. |
| `cpt-cf-types-registry-fr-registration-policy` | Closed-by-default creation policy over admitted vendors and tenant ownership, resolved exact-then-longest per parameter before authorization. See *Registration policy* in §3.2. |
| `cpt-cf-types-registry-fr-tenant-availability` | Registry-computed verdict from entity state and the Context Tenant's ancestor chain; P1 requires no dependency-closure traversal. See *Availability Evaluator* in §3.2. |
| `cpt-cf-types-registry-fr-lifecycle` | Managed `ACTIVE`/`DELETED` lifecycle, exact family enumeration, and deletion blocked by registered dependents. See *Dependency Graph & Deletion Safety* in §3.2. |
| `cpt-cf-types-registry-fr-externally-managed-entities` | Live, non-persisted source results validated at the managed–external boundary; typed origin data exposes no external write precondition. See *Federation Router* in §3.2 and *Registry Source Plugin contract* in §3.3. |
| `cpt-cf-types-registry-fr-registry-federation`, `cpt-cf-types-registry-fr-registry-source-routing` | Managed-first resolution followed by deterministic, non-overlapping Source Claims; plugins are read-only and bound to the total federation contract. See *Federation Router* and *Registry Source Plugin registration* in §3.2. |
| `cpt-cf-types-registry-fr-cache-freshness-metadata` | Per-request opaque validators for exact reads, never discovery pages; inputs in §3.3, *What a validator is made of*. |
| `cpt-cf-types-registry-fr-client-cache` | Bounded per-client representation cache with batched conditional revalidation and fail-closed expiry handling. See *The client-side cache* in §3.3. |
| `cpt-cf-types-registry-fr-two-phase-init` | Caller-side reconciliation and concurrent application publication before application initialization; infrastructure serves independently. See *Inventory and startup reconciliation* in §3.3. |
| `cpt-cf-types-registry-fr-validation-hooks` | P2 hook execution and declaration semantics remain open; D1 records the required control-plane type decision. |
| `cpt-cf-types-registry-fr-aliasing` | P2 Alias projection remains open; D2 records the construction decision while PRD question 6 retains chaining and retargeting policy. |
| `cpt-cf-types-registry-fr-tenant-enablement` | P2 adds stored managed enablement as an availability input; external enablement already remains source-owned. ADR-0010 fixes the semantic propagation and the implementation consequence. |
| `cpt-cf-types-registry-fr-casting` | P2 casting uses `gts-rust`; the admissible transition set remains PRD open question 3 and no P1 API is defined here. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-types-registry-nfr-lookup-latency` | Exact lookup p95 < 10 ms | Identity, current-state read, availability | Derived references, keyed current-state joins, SQL availability evaluation, no plugin call on managed reads, and one cached authorization decision per request rather than per entity. | Benchmark profile in §4. |
| `cpt-cf-types-registry-nfr-query-latency` | Bounded search p95 < 100 ms (P2) | Discovery and query assistance | Indexed exact managed filters before the page limit, GTS matching of external results, and bounded source-major federation. | Benchmark profile in §4. |
| `cpt-cf-types-registry-nfr-multi-pod-correctness` | Every pod's first post-commit read sees the mutation | Database, outbox worker, derived caches | One authoritative database, leased outbox dispatch, idempotent guarded commits, and no process-local authority. | Integration tests for duplicate delivery, lease expiry, concurrent family admission, and cross-pod read-after-commit. |
| `cpt-cf-types-registry-nfr-cache-correctness` | No invalidated result accepted as current after the client observes the mutation | SDK client cache | Entity-state validators, projection-aware SDK conditions, fail-closed revalidation, immediate invalidation of committed keys, and bounded freshness for indirectly affected keys. | Integration tests in §3.3, *The client-side cache*. |

#### Key ADRs

| ADR ID | Decision Summary |
|--------|-----------------|
| `cpt-cf-types-registry-adr-storage-identity-query-model` | Domain gears persist an opaque Registry Reference UUID derived deterministically from the exact client-supplied GTS Identifier. |
| `cpt-cf-types-registry-adr-external-source-live-delegation` | Externally managed definitions and tenant state are delegated live to the owning Registry Source Plugin, never projected. |
| `cpt-cf-types-registry-adr-type-schema-evolution-compatibility` | Managed Type Schemas evolve under `BACKWARD` compatibility, compared against one baseline rather than against history, and the guarantee that follows is a statement about a major. |
| `cpt-cf-types-registry-adr-gts-minor-version-identity-evolution` | A major is either one mutable major-only entity or a gap-free sequence of immutable minors opening at `M.0`, chosen by its first member; a minor is the boundary at which references stop floating, and `skip_compatibility_check` waives the cross-minor check. |
| `cpt-cf-types-registry-adr-type-schema-revisions` | Every admitted Type Schema definition is an immutable retained revision with optimistic concurrency on the logical entity. |
| `cpt-cf-types-registry-adr-registered-instance-revisions` | A registered Instance is a mutable logical entity whose every admitted value is an immutable revision bound to the Type Schema revision that validated it. |
| `cpt-cf-types-registry-adr-federated-source-routing-query` | Ordered resolver chain over non-overlapping Source Claims, managed storage first, source-major federated traversal. |
| `cpt-cf-types-registry-adr-managed-version-family-lifecycle` | Several majors of a family may be `ACTIVE`; the registry names no newest member, and managed deprecation is deferred past P1. |
| `cpt-cf-types-registry-adr-tenant-ownership-visibility-authority` | Two ownership scopes; tenant-owned entities visible down the tenant subtree; visibility never implies authority. |
| `cpt-cf-types-registry-adr-tenant-availability-evaluation` | Availability follows the live semantic dependency closure, independently of whether effective artifacts are materialized, and propagates transitively along outgoing edges only. |
| `cpt-cf-types-registry-adr-managed-external-boundary` | The managed–external boundary is closed in both directions; Source Claims are rooted single-segment patterns, plugins are read-only, and a retired Source Claim reserves its space until the plugin is purged. |
| `cpt-cf-types-registry-adr-write-path-admission-protocol` | Read/reconcile/conditional-write, one always-asynchronous acceptance shape, immutable request-key replay on the operation itself, per-candidate optimistic preconditions and outcomes, dependency-aware partial admission, and control-plane records with built-in validators. |
| `cpt-cf-types-registry-adr-platform-purge-of-deleted-entities` | Physical removal exists only as one explicit operator-invoked purge, which releases the GTS Identifier and is disabled by default. |
| `cpt-cf-types-registry-adr-managed-type-schema-dialect-profile` | Managed Type Schemas declare Draft-07 in P1, the dialect is pinned at initial admission, and P2 widening is governed by dialect uniformity across the resolution closure. |
| `cpt-cf-types-registry-adr-major-zero-unstable-profile` | Major 0 marks a Type Schema whose evolution is unenforced; nothing outside the profile may depend on one, and graduation is an ordinary registration of v1. |

### 1.3 Architecture Layers

- [ ] `p2` - **ID**: `cpt-cf-types-registry-tech-layering`

```mermaid
graph TD
    subgraph consumers[Consumers]
        DG[Domain and platform gears]
        OP[Tenant admin / operator / CI]
    end

    SDK[types-registry-sdk — client traits,<br/>models, errors]

    subgraph tr[types-registry gear crate]
        REST[api/rest — DTOs, handlers, routes]
        DOMAIN[domain — admission, resolution, availability,<br/>federation routing, query assistance]
        INFRA[infra — SecureORM storage, gts-rust access,<br/>plugin client adapter, operation store]
    end

    subgraph deps[Platform]
        DB[(Platform database)]
        TRES[tenant-resolver]
        AUTHZ[SecurityContext / PolicyEnforcer]
    end

    RSP[Registry Source Plugins]
    EXT[External Registry Sources]

    OP -->|REST| REST
    DG -->|ClientHub| SDK
    SDK -.->|implemented by| DOMAIN
    REST --> DOMAIN
    DOMAIN --> INFRA
    DOMAIN --> AUTHZ
    INFRA --> DB
    INFRA --> TRES
    INFRA --> RSP
    RSP --> EXT
```

The gear follows the canonical DDD-light layout of [`02_gear_layout_and_sdk_pattern.md`](../../../../docs/toolkit_unified_system/02_gear_layout_and_sdk_pattern.md): a public `types-registry-sdk` crate beside the `types-registry` gear crate, which holds `gear.rs`, `config.rs`, and the three layers below.

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`types-registry-sdk/`) | Public ClientHub contracts (`TypesRegistryApi`, `PlatformTypesRegistryApi`), `…Ext` helpers, models and canonical errors; consumers depend on the contract without the implementation | Rust traits and plain models; no serde, HTTP types or REST DTOs |
| Presentation (`api/rest/`) | Authenticated REST surface for management, discovery, resolution, validation, and operations; DTOs with OpenAPI schemas | Axum via ToolKit `OperationBuilder`, utoipa, RFC-9457 problem details |
| Domain (`domain/`) | Admission and compatibility, revision and concurrency control, identity and reference resolution, dependency and deletion safety, availability evaluation, federation routing, query assistance, built-in control-plane validators | Rust, `gts-rust` for all GTS semantics |
| Infrastructure (`infra/`) | Authoritative persistence, operation and idempotency store, tenant hierarchy client, Registry Source Plugin clients | SeaORM through the secure ORM layer over SQLite / PostgreSQL / MySQL, ToolKit scoped ClientHub, `tenant-resolver` SDK |

Two rules constrain the layering beyond the standard gear structure. All GTS semantics — parsing, canonicalization, pattern matching, reference extraction, resolution, compatibility, content-model classification — come from `gts-rust`, and no layer reimplements or approximates them. `gts-rust` is a pure library and part of this gear's domain vocabulary rather than an infrastructure concern, so the rule is about substance and not about placement: the domain calls it directly. And no authoritative decision is ever taken from process-local state: registry-side caches are derived projections validated against committed tokens; the client cache has the explicit bounded-freshness contract of §3.3.

## 2. Principles & Constraints

### 2.1 Design Principles

#### Authority is local

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-local-authority`

Every authoritative decision about a Managed Entity — admission, deletion, availability, and routing activation — is derived exclusively from registry-owned state. Registry Source Plugins never participate in those decisions; their declared outputs are authoritative, and an unavailable or incomplete external answer fails closed.

The closed boundary removes an unobservable diligence dependency: a plugin that fails to report a dependency is indistinguishable from one that has none, so a managed deletion could otherwise be approved on incomplete evidence.

**ADRs**: `cpt-cf-types-registry-adr-managed-external-boundary`, `cpt-cf-types-registry-adr-external-source-live-delegation`, `cpt-cf-types-registry-adr-federated-source-routing-query`

#### Derive facts, materialize computations

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-derive-not-store`

Facts derivable from authoritative state are not stored as independent authority: this includes the derivation chain, Registry Reference, version ordering, availability, and freshness validators. A verified indexed copy such as `entity.gts_uuid` may materialize a derivation for lookup and collision enforcement without becoming its source of truth. The registry likewise does not recompute facts already carried by identifiers; it exposes exact family enumeration instead of a stored or computed "newest" member.

Expensive computations over a closed, transactionally known input set may be materialized, including effective schemas and dependency projections. A result whose truth depends on state outside registry control is never materialized as authority.

**ADRs**: `cpt-cf-types-registry-adr-managed-version-family-lifecycle`, `cpt-cf-types-registry-adr-storage-identity-query-model`, `cpt-cf-types-registry-adr-tenant-availability-evaluation`

#### Fail closed on incomplete information

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-fail-closed`

Absence of evidence is never evidence of absence. Source unavailability is not `NOT_FOUND`; undecidable compatibility is rejected; unconfirmed external state is not `AVAILABLE`; and a query whose completeness cannot be established fails rather than returning a partial result. The P1 contract exposes no advisory result tier.

**ADRs**: `cpt-cf-types-registry-adr-external-source-live-delegation`, `cpt-cf-types-registry-adr-type-schema-evolution-compatibility`, `cpt-cf-types-registry-adr-tenant-availability-evaluation`, `cpt-cf-types-registry-adr-managed-external-boundary`

#### Identity is permanent

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-permanent-identity`

An admitted GTS Identifier never names a different logical entity. Deletion is terminal and retains both the tombstone and reverse resolution; a retired Source Claim likewise reserves its identifier space. Explicit platform purge is the only exception, because releasing and reusing an identifier reproduces its Registry Reference and can rebind persisted domain data; purge is therefore disabled by default.

**ADRs**: `cpt-cf-types-registry-adr-storage-identity-query-model`, `cpt-cf-types-registry-adr-platform-purge-of-deleted-entities`, `cpt-cf-types-registry-adr-managed-external-boundary`

#### One public vocabulary per concept

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-single-vocabulary`

Each client-visible concept has one public vocabulary. The operation resource is the sole mutation-progress and request-identity contract: operation status reports progress, while per-candidate status reports outcomes, including `unchanged`. There is no pending entity, separate admission-status resource, or synchronous no-op receipt. Conversely, Lifecycle Status, Tenant Enablement State, and Tenant Availability State remain separate because they have different owners and transition independently.

**ADRs**: `cpt-cf-types-registry-adr-write-path-admission-protocol`, `cpt-cf-types-registry-adr-tenant-availability-evaluation`

#### The registry governs contracts, not objects

- [ ] `p2` - **ID**: `cpt-cf-types-registry-principle-contract-not-object`

Types Registry decides what a type contract is, who may see it, and whether a tenant may use it. It never deletes, hides, or rewrites data owned by another gear on the strength of that verdict. An owning gear defines what happens to its runtime objects whose referenced entity became unavailable, and Types Registry supplies only the verdict it needs to decide.

**ADRs**: `cpt-cf-types-registry-adr-tenant-availability-evaluation`, `cpt-cf-types-registry-adr-storage-identity-query-model`

### 2.2 Constraints

#### GTS semantics belong to the platform implementation

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-gts-implementation`

Types Registry does not implement GTS. Parsing, canonicalization, chain derivation, pattern matching and coverage, reference extraction, schema resolution, trait merging, content-model classification, compatibility, and casting all come from `gts-rust`. Any behaviour the registry needs and the implementation lacks is a change request against `gts-rust`, not a local approximation.

The design depends on the behaviours enumerated in §4, *Implementation prerequisites*, rather than on a named library version. In particular, compatibility is accepted-instance-set inclusion and content models are classified on resolved effective schemas.

Managed discovery is the one place GTS matching runs in SQL. `gts-rust` parses both the stored identifier, whose segments admission materializes, and the pattern; the repository compiles the parsed pattern segments into exact predicates over the stored segments, mirroring the implementation's matcher field for field. Differential tests against `GtsId::matches_pattern` on every backend are the contract. External results are still confirmed by the GTS matcher.

**ADRs**: `cpt-cf-types-registry-adr-type-schema-evolution-compatibility`, `cpt-cf-types-registry-adr-managed-external-boundary`

#### Managed Type Schemas are Draft-07 in P1

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-schema-dialect`

Managed Type Schemas MUST declare JSON Schema Draft-07 in P1. The dialect is fixed across every revision and minor member of one major, making the compatibility relation well-defined. Admission validates the top-level declaration synchronously; the value is retained in the authored document and is not stored separately.

This is a correctness constraint rather than a format preference: `resolve_schema_refs` strips non-root `$schema`, and JSON Schema ignores unrecognised keywords, so a mixed-dialect closure can silently lose constraints instead of failing.

Any future widening preserves dialect uniformity across the managed resolution closure: the `$id` chain and `$ref` targets, including references inside `x-gts-traits-schema`, but excluding entity-reference (`x-gts-type-ref` / `x-gts-instance-ref`) targets because they are not inlined. Externally Managed Entities are outside this profile, cannot enter a managed closure, and their returned content is never parsed by the registry.

**ADRs**: `cpt-cf-types-registry-adr-managed-type-schema-dialect-profile`, `cpt-cf-types-registry-adr-type-schema-evolution-compatibility`, `cpt-cf-types-registry-adr-managed-external-boundary`

#### One authoritative database per installation

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-single-installation`

An installation has one authoritative database served by many pods; every guarantee and Dry Run verdict is relative to that database and the deployment configuration in force. Deterministic Registry References provide portability across installations, not shared state or coordination: installations may contain different entities and enforce different input bounds. Compatibility fixtures pin representative `GTS Identifier → UUID` mappings across implementation upgrades.

**ADRs**: `cpt-cf-types-registry-adr-storage-identity-query-model`, `cpt-cf-types-registry-adr-platform-purge-of-deleted-entities`

#### Three database backends

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-multi-backend`

Storage behaves identically on SQLite, PostgreSQL, and MySQL. The repository layer owns explicit identifier-range bounds, the stored-segment pattern compiler, UUID representation, backend-safe set chunking, and compare-and-swap; none leaks into the domain.

Reverse-impact queries use a repository-owned recursive CTE over `dependency`, built with `toolkit-db`'s `SecureCteSelect::recursive_cte` (ADR-0001); no closure or raw query is maintained separately. The CTE uses `UNION`, applies `limits.activation_write_set` as its depth cap, and returns distinct entity IDs for converging paths. Admissions exceeding that set bound are refused; [database.sql](./database.sql) defines the exact query constraints. To guarantee that every traversal allowed by the application bound can complete on `MySQL`, every Types Registry session must have `cte_max_recursion_depth` at least as large as that bound. This is an operational capacity prerequisite over the actual session value, not validation against a vendor default. A shallower traversal can still complete with a lower database limit; if a traversal exhausts it, the ordinary storage error aborts and rolls back the admission transaction.

**ADRs**: `cpt-cf-types-registry-adr-storage-identity-query-model`

#### Types Registry is on every gear's boot path

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-boot-path`

Types Registry becomes ready when its storage and seed set are ready; it never waits for registrants or an expected registration set. The runtime retries application publications concurrently and gates the application gear group until admission (§3.3, *Inventory and startup reconciliation*). Standalone deployments require high availability (§4); replicas share only the database.

**ADRs**: `cpt-cf-types-registry-adr-write-path-admission-protocol`

#### Tenant hierarchy for reads and admission

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-tenant-hierarchy`

A self-managed tenant inherits contracts from its ancestors (ADR-0009). The same barrier restricts which descendants an ancestor can name as Context Tenant. Types Registry selects the `tenant-resolver` mode by purpose.

| Purpose | Call and mode |
|---|---|
| Determine contract visibility for the subject or check dependencies for the candidate owner during admission | `get_ancestors` with `BarrierMode::Ignore`. Include the tenant itself and its full ancestor chain. |
| Verify that a tenant caller may name a different Context Tenant | `is_ancestor` with `BarrierMode::Respect`, subject as ancestor and Context Tenant as descendant. Require platform authorization. |
| Evaluate availability for an authorized Context Tenant | `get_ancestors` with `BarrierMode::Ignore` to include inherited contracts. Reuse the subject chain when the tenants coincide. |

For example, in `T1 → T2 → T3` with self-managed `T2`, contracts owned by `T1` remain visible to `T2` and `T3` subject to their read grants. A tenant caller in `T1` cannot name `T2` or `T3` as Context Tenant. Changing the self-managed flag can change that authorization without changing contract inheritance.

Cache the full chains within the 10 ms lookup budget and include their versions in freshness validators. Global candidates may depend only on global targets and need no hierarchy lookup.

A tenant caller can read confirmed global contracts without a registry PDP decision, including during a PDP outage. A tenant-owned or unresolved key requires a `read` decision, and discovery requires `list` before paging (§3.2). Naming a different Context Tenant still requires the separate authorized ancestry check. Platform reads bypass the tenant PDP. A platform read naming a Context Tenant still needs its availability chain.

**ADRs**: `cpt-cf-types-registry-adr-tenant-ownership-visibility-authority`, `cpt-cf-types-registry-adr-tenant-availability-evaluation`

#### Admitted content is retained without limit

- [ ] `p2` - **ID**: `cpt-cf-types-registry-constraint-unbounded-retention`

Admitted revisions have no TTL and no background sweep. Deleted entities retain both identity and content because domain data may still require the contract; the only physical removal is the explicit platform purge that also releases the identifier and is disabled by default.

The registry does not decide which data classes may be retained under these terms. Content that cannot be retained indefinitely requires a different storage owner or an explicit platform policy outside Types Registry.

**ADRs**: `cpt-cf-types-registry-adr-registered-instance-revisions`, `cpt-cf-types-registry-adr-type-schema-revisions`, `cpt-cf-types-registry-adr-platform-purge-of-deleted-entities`

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: GTS identity and schema semantics through `gts-rust`; plain Rust domain types; SeaORM entities in `infra/storage`.

**Location**: persisted half in [database.sql](./database.sql); the Rust types do not exist yet.

A managed GTS Identifier names a logical entity that is mutable when major-only and immutable when minor-bearing; its admitted content history is immutable in either case (ADR-0004, ADR-0005, ADR-0006). Identity, current state, and history are therefore separate records. Registry References are derived, availability and validators are computed per request, and Externally Managed Entities are never persisted.

#### Core entities

- [ ] `p2` - **ID**: `cpt-cf-types-registry-entity-model`

| Entity | Description | Schema |
|---|---|---|
| Registry Entity | One admitted managed GTS Identifier, of kind Type Schema or registered Instance. Carries identity, ownership, the publisher, lifecycle, and the `resource_version` that write preconditions test. Survives deletion as the tombstone that keeps a previously issued reference resolvable | `entity`, plus the kind-specific current-state row `type_schema` or `instance` |
| Revision | One immutable admitted definition or value, with the specification and implementation versions in force at its admission | `type_schema_revision`, `instance_revision` |
| Version Family | The set of Version Successors of one another, named by the family key of ADR-0004. Holds an ownership scope and nothing else | `version_family` |
| Dependency | A direct edge between two Registry Entities: `$ref`, immediate derivation base, or Instance conformance. An entity-reference (`x-gts-type-ref` / `x-gts-instance-ref`) target is not one. Nothing transitive is stored | `dependency` |
| Operation | One accepted mutation: its scoped request identity, its client-visible progress, and one durable outcome per candidate identifier | `operation`, `operation_item` |
| Registry Source | Where an identifier is authoritative — managed storage, or an External Registry Source behind a claim. Managed storage is implicit; a claim is a projection of a plugin's registered Instance and outlives it as a reservation | `source_claim`, plus the `routing` state row of `coordination_state` |

#### Current state is not a cache of the revision

`type_schema_revision` holds the immutable authored admission snapshot and retains neither effective artifacts nor a dependency-revision vector. `type_schema` holds the artifacts resolved against dependencies current now; a floating dependency may therefore update it without creating a revision or changing `resource_version`. An Instance has no such artifact, so `instance` is the current-revision pointer and nothing more.

Three stored values track change, and each answers a different question:

- `revision_no` starts at 1 for each entity and advances only on a succeeded, non-Dry-Run content update; a minor-bearing Type Schema accepts no update. It keys revision history and binds an Instance revision to the Type Schema revision that validated it. No public operation accepts it (ADR-0005).
- `entity.resource_version` is the write precondition: `1` at creation, incremented by each committed content revision or lifecycle transition — not by `unchanged`, Dry Run, or a dependency refresh. `revision_no` could not serve: a deletion leaves a stale writer's revision number current.
- `type_schema.resolution_fingerprint` is an equality-only SHA-256 digest of the three canonical effective artifacts, and the only one of these values a dependency refresh moves: the dependant's owner keeps a valid precondition while readers and the worker's drift check still see the change. Being a digest, it stays put when a recomputation reproduces the same bytes.

#### Derived values and projections

| Value | Derivation and storage rule |
|---|---|
| Registry Reference (`gts_uuid`) | Derived deterministically from the canonical identifier. A persisted indexed copy supports reverse resolution, and its unique constraint detects identity collisions (ADR-0001). |
| Tenant Availability State | Computed per request from lifecycle, visibility, the Context Tenant's ancestor chain, and live source state where applicable; no single per-entity value exists to store. |
| Freshness validator | Computed per read, never stored server-side; inputs in §3.3, *What a validator is made of*. |
| Per-level content model | Computed from the resolved effective schema during admission as an unpersisted compatibility input; Dry Run reports the level that prevents admission (ADR-0003). |
| Derivation chain | Reconstructed with `chain_ids()`; only the immediate base is projected as a dependency edge so recursive queries can span every edge kind. |
| Unstable profile | Derived from major 0 in the identifier's last segment; no `stability` column is stored, and immutable identity preserves the admission-time quarantine. |
| Major shape and predecessor | Keyed `entity.gts_id` lookups under the family lock: `vM~`/`vM.0~` determine shape and `vM.(n-1)~` determines the predecessor. No shape or highest-minor column is stored. |

#### Externally Managed Entities are not in this model

Externally Managed Entities have no row, projection, or cached identifier. They enter as live results, are validated, and leave; no dependency, derivation, or availability-blocking relationship crosses the boundary (ADR-0011). Managed and external entities share the §3.3 read contract, whose origin variant carries the managed-only `resource_version` and timestamps.

#### Relationships

```mermaid
erDiagram
    VERSION_FAMILY   ||--o{ REGISTRY_ENTITY : "fixes ownership of"
    REGISTRY_ENTITY  ||--o| TYPE_SCHEMA : "current state, if a schema"
    REGISTRY_ENTITY  ||--o| INSTANCE : "current state, if an instance"
    REGISTRY_ENTITY  ||--o{ TYPE_SCHEMA_REVISION : "history"
    REGISTRY_ENTITY  ||--o{ INSTANCE_REVISION : "history"
    TYPE_SCHEMA      }o--|| TYPE_SCHEMA_REVISION : "points at current"
    INSTANCE         }o--|| INSTANCE_REVISION : "points at current"
    INSTANCE_REVISION }o--|| TYPE_SCHEMA_REVISION : "admitted against"
    REGISTRY_ENTITY  ||--o{ DEPENDENCY : "depends on"
    OPERATION        ||--o{ OPERATION_ITEM : "one per candidate"
    OPERATION_ITEM   ||--o| TYPE_SCHEMA_REVISION : "produced"
    OPERATION_ITEM   ||--o| INSTANCE_REVISION : "produced"
    INSTANCE_REVISION ||--o{ SOURCE_CLAIM : "plugin instance projected as"
    ROUTING_STATE    ||--o{ SOURCE_CLAIM : "one generation covers"
```

Four of these carry an invariant worth stating outright, because none of them is enforced by the relationship alone.

**A Version Family fixes ownership before its first member.** Admission creates or locks the family row before admitting a member, preventing concurrent first registrations under different owners. Entity owner columns are a SecureORM projection maintained under that lock because a composite foreign key would not cover the nullable global scope. `publisher_name` is per-entity attribution, fixed once claimed (§3.2, *Publication ordering*); family ownership is write-once and controls visibility.

**An Instance records one Type Schema revision:** the exact revision that admitted its value, on the immutable revision row. The number is not public. Which revision last revalidated the value is not stored, because a schema revision cannot become current while an affected Instance would become invalid (ADR-0005, ADR-0006) and ADR-0015 forbids an Instance on a v0 schema, so a current value is valid against its schema's current revision by invariant rather than by record.

**Every dependency edge has Managed Entities at both ends.** Deletion is decided from direct edges only; a transitive-only dependent does not block because it disappears with the intermediate entity.

**A Source Claim outlives its plugin Instance.** Deletion retires the claim into an identifier-space reservation; only ADR-0013 purge releases it, preventing a managed registration from rebinding previously issued references.

### 3.2 Component Model

The components below are internal modules of one gear with distinct responsibilities, not deployable units — the gear itself runs as its own process and is horizontally scaled, as §3.8 describes. Of everything inside that process, Registry Source Plugins are the only part that may later move out, and §3.3, *Registry Source Plugin contract*, says why that move is a transport change rather than a semantic one.

```mermaid
graph TD
    REST[REST surface] --> WRITE
    REST --> READ
    SDKC[SDK client] --> WRITE
    SDKC --> READ

    subgraph WRITE[Write path]
        ADM[Admission Pipeline]
        COMPAT[Compatibility & Evolution Policy]
        CPV[Control-Plane Validator]
    end

    subgraph READ[Read path]
        IDS[Identity & Reference Service]
        AVAIL[Availability Evaluator]
        QRY[Query Assistance & Discovery]
    end

    VIS[Visibility Resolver]
    DEPS[Dependency Graph & Deletion Safety]
    FED[Federation Router]
    PURGE[Purge Job]

    ADM --> COMPAT
    ADM --> VIS
    ADM --> DEPS
    ADM --> IDS
    ADM --> CPV
    QRY --> FED
    QRY --> IDS
    IDS --> FED
    AVAIL --> DEPS
    AVAIL --> VIS
    READ --> AVAIL
    PURGE --> DEPS
    PURGE --> IDS
    CPV --> FED

    subgraph INFRA[Infrastructure adapters]
        STORE[Registry Storage]
        OPS[Operation Store]
        THC[Tenant Hierarchy Client]
        PLC[Plugin Client Adapter]
    end

    ADM --> OPS
    ADM --> STORE
    READ --> STORE
    DEPS --> STORE
    VIS --> THC
    FED --> PLC
```

#### Admission Pipeline

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-admission-pipeline`

##### Responsibility scope

Every state mutation — initial admission, content revision, lifecycle transition, and control-plane write — passes through this component's ordered checks. Purge is the only exception: it admits nothing, runs synchronously, and re-evaluates deletion preconditions itself (ADR-0013).

The pipeline is the sole writer of entity state. It owns request identity, operation and candidate lifecycle, dry-run commit suppression, dependency ordering, authored-content equality, validation, entity and dependency concurrency guards, revision allocation, and durable per-candidate outcomes. Registration policy and authorization precede identifier availability; the context type selects the tenant or platform plane.

##### Acceptance path

The endpoint has one successful acceptance shape: `202 Accepted` with an operation UUID, never an inline result. Admission is asynchronous because dependent revalidation is intentionally unbounded; P2 hooks may add further long-running work. For registration, the caller first batch-reads its identifiers, compares authored content, and submits missing entities without `expected_resource_version` and updates with the version it observed. Deletion always supplies the positive version observed for the existing entity. Tenant ownership comes from `SecurityContext`; global registration uses `PlatformSecurityContext`.

Separate operations, including requests accepted in sequence, have no execution or completion ordering guarantee. Dependency ordering applies within one batch. Callers needing a dependency across requests must await and inspect the prerequisite operation's results before submitting the dependent request.

Acceptance reads no registry entity state. It decides only from the request,
plane, and startup configuration, so the following checks and refusals are
synchronous:

1. **Envelope and batch size** — refuses more than 100 candidates.
2. **Candidate identifiers and preconditions** — requires canonical GTS Identifiers for registration. Deletions on both planes accept a canonical GTS Identifier or a Registry Reference UUID. Reject duplicates, malformed keys and invalid preconditions before authorization. A positive `expected_resource_version` is mandatory for deletion and distinguishes a revision from a creation in registration.
3. **Registration policy** — for a declared creation, requires the region to admit the candidate's last-segment vendor and, for tenant ownership, `tenant_ownable`; revisions and deletions bypass this gate.
4. **Registration authority** — requires one plane, one operation kind and one ownership scope. A registration batch may mix creations and revisions. Check each declared creation and every required tenant action as specified under *Tenant-plane authorization*. A failed check rejects the whole request. Platform requests use authenticated workload authority and publisher policy.
5. **Managed identifier profile** — for supplied GTS Identifiers, refuses an explicit UUID tail (ADR-0001), and a minor or major 0 in the **last segment** of a registered Instance identifier (ADR-0004, ADR-0015). A minor on a Type Schema identifier is admissible under any prefix.
6. **Declared identity and dialect, Type Schema candidates** — refuses a top-level `$id` that is not exactly the `gts://` URI of the candidate's GTS Identifier (absent, non-string, malformed, or naming another entity), then an absent top-level `$schema`, a value outside the closed Draft-07 spelling set, and a `$schema` below the document root that differs from it (ADR-0014). The set is canonical `http://json-schema.org/draft-07/schema#`, that URI without `#`, and either form under `https`; every accepted form normalizes to the canonical one.
7. **`skip_compatibility_check`, per candidate** — refuses the flag where `allow_compatibility_force` is off, and where the candidate has no cross-minor check to waive: major-only, the first minor of its major, or major 0 (ADR-0004).
8. **Canonicalization and request identity** — canonicalizes each authored schema or Instance value through `gts-rust`, computes the request fingerprint, and resolves the mandatory `Idempotency-Key`.

After acceptance creates the operation, the worker extracts the candidate's
dependency edges and checks ADR-0015 quarantine before loading target
documents. A stable candidate whose immediate derivation base or `$ref`
targets include a major-0 identifier fails as an operation item with
`stable_derives_from_major_zero` or `stable_refs_major_zero`. Independent
batch candidates remain eligible to commit. An entity reference (`x-gts-type-ref` / `x-gts-instance-ref`) is an
instance-value constraint and is outside quarantine in every form. Reusing the extracted
edges keeps this check consistent with dependency ordering and
malformed-reference failures (P0 SPEC §8.1).

Three ordering invariants are load-bearing:

- Steps 3 and 4 precede existence lookup, so a denied action reveals no entity state; policy precedes the PDP because a grant cannot open a closed region.
- Steps 5 and 7 are request-static. Family shape and whether a waived comparison would fail remain worker decisions under the version-family lock.
- The worker's quarantine check covers direct references. The closure
  property follows inductively, with the base case coming from the
  release boundary: the release that introduces the check is the first
  to persist an entity, so no stored edge predates it (ADR-0015).

The request fingerprint covers the canonical body (with deletion keys normalized as in §3.3), operation kind, authorization scope, per-item actions, owner, optimistic preconditions, each `skip_compatibility_check` flag and the request-level `publisher`. The key identifies that request and is scoped to authorization scope, owning tenant, and principal. A matching replay returns the stored operation without reading entity state (`202` while active, `200` when terminal); another fingerprint under the same key returns `409 Conflict`. A new reconciliation uses a new key.

A dry run applies the same checks to the whole batch over one read snapshot and an overlay of prior successful candidates' changes. Entity writes and write-order claims stay virtual. After releasing the snapshot, the worker publishes outcomes in a short transaction. The mode participates in the request fingerprint and is stored on candidate rows for `ck_tr_operation_item_state`. Predictions reserve nothing; §3.3 defines their result fields.

The acceptance transaction inserts the operation and candidates and enqueues an outbox message containing only the operation UUID. Candidate content never enters outbox or dead-letter payloads. Atomic enqueue prevents an undispatchable operation or an orphan message; uniqueness on `(idempotency_scope_hash, idempotency_key)` resolves concurrent acceptance, with the loser returning the winner after request-fingerprint verification.

Authored-content equality is established once by the worker per candidate, by exact comparison of canonical bytes; no content digest is stored. Effective artifacts are excluded because they are projections over current dependencies.

##### Dispatch and the outbox

The leased ToolKit outbox owns multi-pod claiming, lease expiry, retry, and dead letters. Delivery is at least once, so admission-unit commits are idempotent and guarded by operation-item identity, authored equality, unique revisions, and compare-and-swap; outbox lease state is not duplicated in `operation`. The outbox is the only dispatcher: leases redeliver across pods, so no second index re-drives non-terminal work.

On redelivery, the worker returns the stored outcomes of a completed operation without writing anything. For an unfinished operation it reuses each terminal item's outcome (`succeeded`, `unchanged` or `failed`) and processes only `pending` or `running` items.

Overlapping deliveries can both observe an unfinished item. Each outcome update therefore matches the item ID and requires its stored status to still be `pending` or `running`. Entity changes and their successful outcome commit together. If another worker has already recorded a terminal outcome, the losing worker rolls back any changes from that attempt and returns the stored outcome. The same status guard applies when recording a refusal or failing unfinished items after retry exhaustion.

Candidate rejection, including a missing dependency, is acknowledged and stored with
structured details. In-batch dependencies are ordered; cross-request dependencies require
the caller to await the prerequisite.

Only failures that may clear are retried, within `worker.max_delivery_attempts`. Permanent or
exhausted delivery terminalizes undecided items as `system_failure` and acknowledges the
message; a terminalization that does not land is redelivered instead, past the budget too.
A valid admission message is therefore never removed while its operation is
non-terminal, and dead-lettering is reserved for envelopes that name no operation.
Diagnostics contain stable codes and operation IDs, never raw infrastructure or candidate data.

The end-to-end flow this pipeline drives — read, reconcile, submit, dispatch, admit, poll — is `cpt-cf-types-registry-seq-batch-admission` in §3.6.

##### Operation and candidate status

Operation status reports progress only: `pending`, `running`, or `completed`, with `completed` meaning every item is terminal. Per-candidate status carries the outcome: `pending`, `running`, `succeeded`, `unchanged`, or `failed`, keyed by exact GTS Identifier. Outcomes are not aggregated onto the operation (`cpt-cf-types-registry-principle-derive-not-store`).

`succeeded` commits a change (or predicts one in Dry Run); `unchanged` confirms equal authored content without a revision or `resource_version` increment, possibly advancing the publisher stamp; `failed` changes nothing. `superseded` is a failure reason, not a status. Only updates can be `unchanged`; create and delete have no redundant-success branch.

The vocabulary has no cancellation or expiry state. Leases are redelivered, and a stalled operation past its timeout completes with unfinished items `failed`. A dependency-blocked candidate is likewise `failed`, with `blocked_by_dependency` or `blocked_by_predecessor` identifying the cause rather than adding a `blocked` status.

##### Operation retention

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-operation-retention`

A terminal operation is removable when its completion is older than `operation_retention` (§3.8, default **30 days**) and no revision points to one of its items. Age is measured from terminality. Revision foreign keys are `NOT NULL ON DELETE RESTRICT`, so they pin the operation and retain the admitting principal until purge. The sweep tests pinning with indexed anti-joins on both revision tables rather than candidate outcome; dry runs and successful deletions have successful items but no revision.

Deletion cascades to operation items and releases `(idempotency_scope_hash, idempotency_key)`, so a later replay executes afresh:

| Removable class | Why it holds no revision | What a replay does after the sweep |
|---|---|---|
| Dry run | wrote nothing, by construction | nothing, by definition |
| No candidate succeeded | admitted nothing | fails again, or succeeds because the world has since changed |
| Successful deletion | a lifecycle transition creates no content revision | fails `not_active`: it is now a new deletion of a tombstone, refused whichever version it names |
| Revisions removed by a purge | ADR-0013 leaves operation items in place, subject to this ordinary sweep once their revisions no longer pin them | registers a new logical entity under a name purge freed — not a restore of what was released |

The sweep reaches no admitted content, identity, or tombstone and therefore does not weaken ADR-0013. Extending retention to revisions and their pinned operations is D4 in §4.

##### Bounded inputs

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-input-bounds`

Five bounds are deployment configuration (§3.8); the expansion maximum is fixed by the SDK helper. This section fixes their defaults and purpose.

| Input | Default | Purpose |
|---|---:|---|
| Authored document | **256 KB** | Bounds retained input; repository schemas are 3–7 KB typically and 14 KB at most. |
| Resolved document | **1 MB** | Separately bounds derivation expansion, which the authored limit cannot constrain. |
| Resolution closure | **64 documents** | Bounds reference resolution and composition work. This also bounds derivation depth because each level contributes a document. |
| Batch | **100 candidates** | Rejected synchronously before storage. It covers the largest current gear (26 definitions); larger inventories may be split and reconciled. |
| Type-filter expansion | **1000 references** | SDK-owned, not per-deployment: bounds the `expand_type_filter` result, practical to chunk into a consumer's `IN` predicate. |
| Reverse-impact set | **512 entities** | Bounds the entities walked and refreshed by one revision. The largest measured repository set is 27. |

Total dependents and retained revisions remain unbounded, but `limits.activation_write_set` bounds the impact of one admission. Capping total dependents would prevent reuse of shared base types. Revision count does not affect admission cost because ADR-0003 selects one comparison baseline. Per-tenant quotas remain outside this design.

##### Dependency-aware partial admission

The P1 batch mode is **dependency-aware partial admission**, deterministic for one committed baseline:

1. overlay candidate `$ref`, immediate derivation, and Instance conformance edges on the committed graph, then add the implicit predecessor edge below;
2. reject cycles in the combined `$ref` and derivation graph, then process the complete graph in topological order (ADR-0012);
3. treat each candidate as one admission unit;
4. validate outside a long-lived transaction and commit only rechecks and writes, bounded by `limits.activation_write_set`;
5. record a durable outcome for every candidate GTS Identifier.

Independent passing branches commit despite failures elsewhere. In-batch references resolve against the candidate overlay, never a previously committed revision. A failed selected dependency produces `blocked_by_dependency` for everything downstream of it.

For determinism, the graph adds an implicit edge `vM.(n-1)~` → `vM.n~`. It makes a failed lower minor block the higher one as `blocked_by_predecessor`; without it, the higher minor would fail retryably and succeed on the next reconciliation cycle. The edge is acyclic by construction and is not stored in `dependency` (§3.7).

**Checking dependency visibility**

On creation and revision, the worker checks each immediate derivation base, managed `$ref` target, and Instance's conforming Type Schema before using its content. It applies the same check to targets in the batch overlay. Neither `create` nor `update` widens the candidate owner's visibility (ADR-0009).

The Visibility Resolver checks each edge from the dependent owner's perspective. A global candidate can use only global targets. A tenant-owned candidate can also use targets owned by that tenant or any of its ancestors. If the required chain cannot be obtained, admission fails closed. An invisible target yields `dependency_not_found` just like a missing one, even if it is deleted.

Each visible target must be `ACTIVE` and, for a tenant-owned candidate, available to the owning tenant. Checking each direct edge at admission preserves visibility along the entire chain because visibility extends down the tenant tree. Deletion is blocked while a dependant exists, and P1 has no managed tenant enablement override. Together these guarantees let P1 evaluate availability without traversing dependencies on reads (ADR-0010). Entity references (`x-gts-type-ref` and `x-gts-instance-ref`) create no such edge.

**Committing one admission unit**

Outside the transaction, the worker runs parsing, resolution, compatibility, derivation, reference, and dependent-revalidation checks through `gts-rust`, recording the complete reverse-impact identifier set for each updated schema and a revision vector for every correctness-relevant dependency or dependant. That vector contains each entity's `resource_version` and, where effective Type Schema content was consumed, its `resolution_fingerprint`.

For the managed–external boundary, the worker classifies entity-naming `x-gts-type-ref` and `x-gts-instance-ref` values and rejects targets covered by active or retired Source Claims. It loads no target and creates no dependency edge; the commit rechecks the relevant claims.

A registered Instance is rejected when its conforming Type Schema is in the major-0 unstable profile, even though the minor or major marker is in a preceding identifier segment rather than the Instance's own last segment. This is distinct from the stable-reference quarantine: an unstable schema cannot carry a registered Instance because later unchecked evolution would make its current validation record untruthful (ADR-0006, ADR-0015).

The registration commit transaction then:

1. advances the `entity_write_order` row of `types_registry__coordination_state` as its first statement, thereby claiming it for the transaction before any read;
2. acquires family and entity locks in canonical order, verifies ownership and enforces the caller precondition;
3. rebuilds the affected committed-plus-candidate graph, rechecks acyclicity, and compares the reverse-impact set, revision vector, and each direct target's ownership and lifecycle against the validated inputs, retrying boundedly on drift;
4. rechecks active and retired Source Claims for a new managed identifier and any entity-naming `x-gts-type-ref` or `x-gts-instance-ref` target;
5. repeats the predecessor test for each minor-bearing candidate;
6. inserts the immutable revision, replaces the current-state projection, and replaces the entity's dependency edges;
7. refreshes the affected current effective schemas;
8. increments `resource_version` and records the outcome and resulting version.

The three guards cover distinct races:

- The caller's version precondition detects movement of an active target since
  its read; mismatch is terminal per-item `precondition_failed`, with no silent
  rebase. After ownership matches, a deleted target fails `entity_deleted` before comparing
  versions.
  A creation whose identifier is already occupied instead fails per item
  as `already_exists`, including when the existing entity is deleted.
- The reverse-impact set and revision vector detect movement since validation; the worker reloads and revalidates within a bounded retry policy.
- Updating `entity_write_order` serializes every entity-state commit, preventing a dependency edge from appearing between graph validation and commit. A database row binds exclusion to the transaction, unlike a session-scoped advisory lock.
- Canonical family and entity lock ordering prevents deadlocks. Source Claim mutations follow those locks, and the `routing` generation advances last.

Only commit transactions are serialized; validation remains concurrent and outside the transaction. Impact refresh is bounded by `limits.activation_write_set`, and lock timeout is treated as retryable contention. A future graph-generation compare-and-swap may restore parallel commits if measurements justify it.

Deletion follows the same writer order. The worker resolves each key against managed storage under its write claim and checks ownership under the Version Family lock (ADR-0009). On the tenant plane, in addition to the `delete` grant checked at acceptance, the family must have `ownership_scope = TENANT` and `owner_tenant_id = operation.tenant_id`. On the platform plane, deletion requires `ownership_scope = GLOBAL`. An ownership mismatch fails the item just like an absent target (`precondition_failed`), without revealing lifecycle, version, or dependants.

For an authorized target, the worker checks `ACTIVE` status, the positive `expected_resource_version`, and absence of direct registered dependants before atomically marking the entity `DELETED`, incrementing `resource_version`, and recording the outcome. A new deletion of a tombstone fails `not_active` regardless of the supplied version. Replaying the request that deleted it returns that operation instead. A new `$ref`, derivation or conformance edge to a visible tombstone fails `dependency_deleted`, naming the target. A deleted predecessor still serves as a cross-minor baseline, which is no edge. Deleting a Registry Source Plugin also stamps `retired_at` on active claims and advances the `routing` generation last; source unreachability never triggers deletion.

The unique family row is the ownership authority. Creation uses backend-specific insert-if-absent followed by a locked read. If an existing family has a different owner, the worker rejects the creation with `already_exists` before reporting any family-specific diagnostics, even if the proposed version is new. Dry Run applies the same rule to the snapshot. Creation, revision, and deletion all require the owner derived from the request context to match the stored family owner. The entity's owner is only a SecureORM projection and changes while this lock is held.

Under the same lock, ADR-0004's version-stripped family key (`v1~`, `v1.4~`, and `v2~` reach one row) enforces three non-stored rules:

- **Kind** must match the family; read any member through `idx_tr_entity_family`.
- **Shape** is refused by `vM~` existing for a minor-bearing candidate, or `vM.0~` existing for a major-only one.
- **Contiguity** is refused by `vM.(n-1)~` being absent for a candidate with `n > 0`.

Shape and contiguity are keyed lookups, not scans. There is no revision-reservation rule: a minor-bearing entity accepts no content revision.

The commit-time predecessor recheck handles concurrent delete-and-purge: during validation the new candidate does not yet pin its baseline. Absence is retryable, like a not-yet-registered base, and is not a caller-precondition failure. The predecessor is excluded from both the dependency vector and `dependency`; storing that edge would forbid deletion of `v1.0~` while `v1.1~` exists, contrary to ADR-0008.

##### Publication ordering

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-publication-ordering`

Compare-and-swap orders writes, not releases. Publication ordering prevents an older release, restart or queued operation from restoring content published by a newer release.

Each global entity stores the registrant's **publisher stamp**: opaque `publisher_name` and SemVer `publisher_version` (gear name/crate version for ToolKit gears). Platform mutations require `publisher { name, version }`, stored on the operation, included in its fingerprint and read for every candidate. Missing publisher is refused before acceptance. Tenant mutations reject publisher input and store no stamp.

After claiming `entity_write_order`, check the publisher stamp **before** the caller's precondition. A publisher mismatch or lower version ends the attempt. For equal or higher versions, the outcomes below assume that ownership, lifecycle and version checks pass. Only an update of an `ACTIVE` target at the expected resource version can be `unchanged`. A tombstone fails an authorized update with `entity_deleted` before version comparison, even for identical content.

| Incoming `publisher_version` vs stored | Authored content | Outcome |
|---|---|---|
| Lower | any | `failed` with reason `superseded`; nothing written |
| Equal | identical | `unchanged` |
| Equal | different | ordinary admission, CAS and compatibility; content and stamp commit together |
| Higher | identical | `unchanged` plus a metadata-only confirmation of the stamp |
| Higher | different | ordinary admission; content and stamp commit together |

`superseded` carries `stored_version` and `offered_version`. Comparison uses SemVer precedence (prerelease counts, build metadata does not); a different publisher yields `publisher_mismatch`. Under the write-order claim, check the stamp before preconditions and any final refusal, including compatibility or tombstone refusal, and on both `unchanged` paths. Metadata-only confirmation changes no revision, `resource_version`, `updated_at`, artifact or validator, including for minor-bearing Type Schemas (ADR-0004). Failed, refused and dry-run candidates never advance the stamp; deletion commits tombstone and stamp together.

Required publisher metadata prevents unversioned bypasses. Equal-version updates support configuration-built Instances without a rebuild, but differently configured replicas of one release may overwrite each other. Per-entity stamps allow partial admission; older releases may still create identifiers absent from newer publications. Omitting a previously published schema or instance does not delete it.

There is no override of `publisher_version`. Reverting content takes a newer release; a hotfix on an older line is released above the last published version. A rolled-back binary is `superseded`, and the registry is not rewound.

**Registry startup after publisher ordering is enabled.** The same rule covers the registry's control-plane types, ToolKit base types and configured entities. A lower version leaves the item `failed` with reason `superseded`, even for identical content. Before publishing either API, the registry re-reads each such seed from current managed storage through its local client, bypassing the cache. A confirmed `ACTIVE` entity satisfies that seed's startup requirement with a warning and a metric recording the stored and offered versions. The older replica leaves the newer content and stamp intact. Compatibility with the older reader remains a release requirement.

For blocked seeds, follow the [dependent recovery procedure](#inventory-and-startup-reconciliation) through the same local client before publishing either API. A missing or `DELETED` superseded seed fails startup. If verification fails transiently, retry only the read within the original seed deadline. Cancellation, expiry without confirmation, publisher mismatch and other permanent seed failures keep both APIs unpublished. This rule applies to restarts during a rollout and rollbacks between releases that implement publisher ordering.

The stamp is declared, not attested; it coordinates cooperating publishers and grants no authority. P1 binds names through a deployment allow-list over the full validated `PlatformIdentity`; `peer_name()` loses service-account namespace. Unauthorized names are refused before acceptance; one identity may host several publishers, and SPIFFE can attest versions. Pre-stamp rows (empty version, placeholder name) remain **unclaimed** until successful publication or confirmation, without inferring ownership from GTS namespaces. Every database writer must check the stamp.

**Schema authority.** Global validation uses current major-only registry content within cache freshness rules; decoding and serialization remain the consumer’s code. BACKWARD compatibility protects older writers; supporting older readers is the publisher’s release obligation. Pinning a release requires revision-addressed reads or resolved snapshots: immutable authored minors may still resolve moving major-only references.

##### Tenant-plane authorization

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-registration-authority`

Acceptance derives the tenant from `SecurityContext` and the action from the operation kind and each item's declared precondition. No existence lookup is needed. The PDP receives the subject, tenant context and action at step 4, after creation policy has passed. Every tenant write uses `require_constraints: true`. The registry rejects the whole request before storing an operation on denial, evaluation failure, missing or empty constraints, or a scope that cannot authorize the requested action under the rules below.

| Request item | PDP action | Evaluation |
|---|---|---|
| Registration without `expected_resource_version` | `create` | Once per distinct new identifier. Supply the canonical `gts_id` for the Region grant, including for derivations and Version Successors. |
| Registration with a positive version | `update` | Once if the batch contains revisions. Covers only the requesting tenant's entities. |
| Deletion with a positive version | `delete` | Once for the batch, including a one-item `DELETE`. Covers only the requesting tenant's entities, under either key form. |

For example, two creations and three revisions need two `create` decisions and one `update` decision. The request has a single server-derived scope (plane, operation kind and owning tenant). Dry Run requires the same decisions. A Region closing after creation has no effect on `update` or `delete`. The operator-only platform purge is outside this protocol (ADR-0013).

The Region is a GTS pattern, not an equality-only Types Registry attribute. Its persistence belongs to the identity-to-permission binding, whose model [`PERMISSION_GTS_TYPE.md`](../../../../docs/arch/authorization/PERMISSION_GTS_TYPE.md) still defers; this unresolved binding is a P1 implementation prerequisite, not authority delegated to registry storage. A `resource_type` per vendor prefix would not scale. The relation check that permits an ancestor to name a descendant Context Tenant is separate from registry read authorization; result visibility remains governed by ADR-0009.

**Enforcing the write scope across dispatch.** The registry advertises `ownership_scope` and `owner_tenant_id` for all three write actions, plus `gts_id` for `create` only. At acceptance, `PolicyEnforcer` compiles the returned constraints under the [platform enforcement rules](../../../../docs/arch/authorization/DESIGN.md#pep-enforcement). Evaluate the complete scope against `(TENANT, subject_tenant_id)` for `update` and `delete`, adding the exact canonical identifier for each `create`. At least one valid branch must match all its predicates. A grant cannot widen the local ownership boundary.

These are all the resource values on which a P1 write decision can depend. The operation records the authorized plane and tenant, and each item fixes its action through the operation kind and precondition. A creation also records its authorized identifier in `entity_key`. The worker enforces these exact values on every attempt. For creation, validate the actual inserted identifier, ownership scope and owner, including any defaults, inside the transaction. For updates and deletions, constrain the target lookup and mutation to the requesting tenant and `TENANT` scope, including after UUID resolution. Reject any write scope that cannot be enforced from these recorded values. Dry Run applies the same checks to its snapshot.

The worker enforces ownership independently for each revision and deletion before disclosing target state or using it for validation, including for `unchanged` and Dry Run. An absent, global or foreign target yields `precondition_failed` for that tenant item. The commit rechecks ownership under the family lock before lifecycle and version checks. A failed precondition never changes the action. In particular, a missing update target cannot become a creation. Only a declared creation can return `already_exists`.

##### The PDP resource shape

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-pdp-resource-shape`

All five tenant actions use the registry metatype `gts.cf.core.types_registry.entity.v1~` as `resource_type`. Only `create` supplies `resource.properties.gts_id`. Neither `update` nor `delete` sends a resource ID or properties. For `read` and `list`, keys, patterns and scope selectors also stay local. The registry applies the returned ownership constraints as described under *Read authorization*.

Using the registry metatype keeps a permission to update a type contract distinct from a permission to update an object of that type, even when both actions are called `update`.

A creation grant binds an identity to the `create` permission with a GTS Identifier Region predicate, for example `gts.cf.core.types_registry.entity.v1~[gts_id="gts.acme.*"]` ([GTS](https://github.com/GlobalTypeSystem/gts-spec/blob/main/README.md) §3.3). The PDP matches that pattern against the submitted canonical identifier. Registration policy checks the vendor named in the identifier and whether the Region admits tenant ownership. Only the grant ties authority to a specific subject.

Two obligations on the PDP follow. Both belong to the §4 binding prerequisite, because [`PERMISSION_GTS_TYPE.md`](../../../../docs/arch/authorization/PERMISSION_GTS_TYPE.md) settles neither today:

- **Match the Region and preserve the requested equality.** The PDP matches the Region pattern internally. Every branch of a `create` allow must include `eq(gts_id, <canonical candidate identifier>)` alongside policy restrictions. Before compiling or discarding any branch, the registry verifies this exact typed equality on fresh and cached responses (platform rule 12). A missing or mismatched equality rejects the entire response with a generic `403`. The registry never inserts a missing predicate. A wildcard cannot satisfy the equality.
- **A decision resolves no registry state.** `resource.type` and a granted permission identifier are strings the PDP matches. Nothing on the authorization path looks either up here — otherwise a read would authorize by reading, and `cpt-cf-types-registry-constraint-boot-path` puts this gear ahead of every registrant.

The metatype is declared through the ordinary inventory path of §3.3, marked `x-gts-abstract` because nothing conforms to it at runtime: it names a resource class for the permission catalogue, not a wire object. Registration is what lets an administrative view resolve a declared `resource_type`; by the second obligation above, no decision waits on it, so neither the asynchronous admission window nor a purged metatype can close an authorization loop. Kind-specific narrowing would derive from it, which GTS §3.6 implicit derived-type coverage makes additive to grants already issued.

##### Read authorization

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-read-authorization`

On the tenant plane, `read` and `list` constrain tenant-owned entries. Global contracts are readable on both planes, subject to authentication, lifecycle and availability. These rules apply to managed and external results (`cpt-cf-types-registry-fr-tenant-ownership`, `cpt-cf-types-registry-fr-externally-managed-entities`).

Visibility follows the tenant. A scoped third-party token would otherwise see every contract its tenant can see, including types that describe its product's structure. The tenant plane therefore applies the `PolicyEnforcer` per subject (`cpt-cf-adr-two-plane-auth`).

**At most one registry decision per request.** For exact reads, `batchGet` and `batchResolve`, classify managed keys from stored ownership metadata only. Keep this internal lookup separate from the scoped read of tenant content. Never infer ownership from a key, UUID or namespace. For an external result, verify the source response and its ownership assertion before classifying it. Only a request whose every key is confirmed global can skip `read`. Bind classification to the rows or replies actually served. Recheck global ownership in the data query and restart classification if it changes. Never expose a prefetched result, identity or validator before all required checks pass.

If any key is tenant-owned or unresolved, evaluate `read` once before exposing any results. Discovery always evaluates `list` before paging, even when the page ultimately contains only global entries. Both actions require constraints over `ownership_scope` and `owner_tenant_id` (`require_constraints: true`). The PDP governs the tenant-owned part of the catalogue. After a permit, combine the independently readable global rows with the fully scoped tenant rows as follows.

```text
ownership_scope = GLOBAL
OR (ownership_scope = TENANT
    AND owner_tenant_id IN ancestors_inclusive(subject_tenant)
    AND (<the PDP's whole DNF, compiled>))
```

Grouping the whole DNF inside the tenant branch preserves the ancestor check even when a branch constrains only `ownership_scope`. Global rows remain readable.

The block is schematic over logical values; `database.sql` encodes the scope as a smallint and forces `owner_tenant_id` NULL for a global row. The chain comes from the Tenant Hierarchy Client of §3.2 — cached with `BarrierMode::Ignore`, its version in the freshness validator — and the predicate rides `idx_tr_entity_visibility` on `(ownership_scope, owner_tenant_id, lifecycle_status, gts_id)`, whose chunking that file already describes as one global range plus one range per ancestor. Lifecycle is not part of visibility: a deleted entity still resolves, carrying deleted state.

When the registry permits `read`, excluded, invisible and unissued keys all return `not_found`, preserving the four `EntityLookup` states. Even a 500-key `batchGet`, a batch resolution or a discovery page costs at most one registry evaluation (`cpt-cf-types-registry-nfr-lookup-latency`). Managed discovery filters before the page limit, keeping pages full. Federated results pass the same checks in memory before exposure and may yield short pages.

**Keyed reads.** An explicit registry `read` denial (`AccessDenial::Pdp`) or an empty compiled scope (`ScopeMatchesNothing`) stops access to tenant-owned entries. Skip the tenant query and discard any prefetched tenant data. Until the ADR-0009 exception is approved, the platform default for either denial is `403` for the whole request.

**Proposed exception pending [#6776](https://github.com/constructorfabric/gears-rust/issues/6776).** Under this proposal, return the ordinary missing-key response for tenant-owned and unresolved keys, regardless of lifecycle, key spelling or conditional headers. An exact GET returns `404` with the same error body as an absent key. Both batch methods return `200` with per-key `not_found` and retain eligible global results. Never return an identity, `ETag`, `304`, `unchanged` or denial reason for a hidden key.

**Other outcomes.** A denied `list` stops discovery with `403`. If a required decision is unavailable and no valid cached decision exists, fail the whole request with `503`. Missing or empty outer constraints on an allow remain a compilation failure (`500`). Neither error returns partial results. Apply the [platform PEP rules](../../../../docs/arch/authorization/DESIGN.md#pep-enforcement) to malformed responses. Per-key source failures retain their separate batch semantics.

A valid permit may match no tenant-owned entries. For example, `eq(ownership_scope, GLOBAL)` is a nonempty constraint that matches no tenant row. In that case only eligible global entries remain. Keep the default `allow_empty_scope(false)` for point operations. Discovery may use `allow_empty_scope(true)` for the fully scoped tenant query, where an empty scope matches zero tenant rows.

The fence is never PDP-derived: constraints only narrow its tenant-owned branch. A policy can therefore scope one subject's data — a narrowly scoped token kept to global contracts, or to contracts owned by the subject tenant while those owned by its ancestors stay hidden, the shape the §3.3 discovery scope selector offers only as caller intent — but cannot widen it. An ancestor still cannot read a descendant's catalogue, which would take a vantage tenant of its own, capped locally at `descendants_inclusive(subject_tenant)`; ADR-0009 confines cross-boundary access to operator flows — a deletion Dry Run's dependents and purge reports — and no requirement asks for more.

Visibility always uses the **subject tenant's ancestor chain** (`cpt-cf-types-registry-fr-tenant-ownership`). Using a named descendant's chain would expose that descendant's private contracts to its ancestor. Fetch and cache the named Context Tenant's chain whenever a read names one, whatever it selects: its version enters every projection's validator (§3.3, *What a validator is made of*), and selecting `availability` only decides whether the verdict is evaluated (ADR-0010). When the Context Tenant is the subject tenant, the subject chain serves both roles.

`in_tenant_subtree` is not advertised, although it looks like the predicate this gear should take. It requires a `tenant_closure` projection the registry does not hold, and its direction is the opposite of the one needed: it scopes owners downward from a root, while contract visibility runs upward from the subject. `eq` and `in` over the two advertised properties express every restriction above.

**Reads are not Region-scoped in P1.** For `read` and `list`, `gts_id` stays out of `supported_properties` (*The PDP resource shape*): a Region is a prefix match that no standard predicate expresses. P1 therefore cannot say "this third-party token reads only `gts.acme.*`". Adding it takes a prefix predicate in the AuthZ SDK, after which `gts_id` joins the advertised properties and the same compilation applies to exact reads and discovery alike, with no protocol change here.

Cache allow and deny decisions under the platform rules (*Authorization Decision Caching*) to meet `cpt-cf-types-registry-nfr-lookup-latency`. The cache key covers subject and attributes, `token_scopes`, action, resource type, tenant context, supported properties, capabilities (empty for this PEP), `require_constraints` and credential-derived plugin inputs. Skip reuse when equivalence is uncertain. Constraints are entity-independent, so one decision serves all keys with the same inputs. This bounds the process-local authority allowed by §1.3. Cached decisions may delay new or revoked grants only until the earlier of PDP expiry and token expiry.

The SDK sees neither owner IDs nor, over REST, PDP decisions. It can reuse a fresh global snapshot within its representation scope. For tenant-owned entities it needs a registry-confirmed read for the same entity and read context. Discovery supplies no such proof. See [The client-side cache](#the-client-side-cache) for scope and keying, and P0 SPEC C6 for credential equivalence and expiry before reusing PDP-backed answers.

For tenant reads naming a different Context Tenant, pass its ID in `tenant_context.root_id` with `barrier_mode = respect` for policy evaluation. Verify the relation with the PDP-authorized `is_ancestor` call before using the Context Tenant's chain or returning a conditional result. A cached full chain cannot establish permission to cross a barrier. The chain supplies the validator input (§3.3).

Planes divide as everywhere else. A platform gear's startup reconciliation batch-reads under `PlatformSecurityContext` and is exempt; a tenant-plane registrant's reconciliation read sees its tenant-owned entities only under `read`, like any other tenant read, which is why `cpt-cf-types-registry-tech-inventory-registration` step 1 is subject to this subsection.

##### Declared permissions

Five Instances of `gts.cf.toolkit.authz.permission.v1~`, submitted through the same inventory path as any other gear's. Being repository-declared under `gts.cf.*`, each is major-only per *Platform identifiers and the lint* in §3.3:

| Instance identifier | `action` | Evaluated |
|---|---|---|
| `gts.cf.toolkit.authz.permission.v1~cf.types_registry._.entity_create.v1` | `create` | per distinct creation identifier, Region-scoped |
| `gts.cf.toolkit.authz.permission.v1~cf.types_registry._.entity_update.v1` | `update` | once per batch containing revisions, tenant-wide |
| `gts.cf.toolkit.authz.permission.v1~cf.types_registry._.entity_delete.v1` | `delete` | once per deletion batch, tenant-wide |
| `gts.cf.toolkit.authz.permission.v1~cf.types_registry._.entity_read.v1` | `read` | once if any key is tenant-owned or unresolved, skipped for confirmed global-only requests |
| `gts.cf.toolkit.authz.permission.v1~cf.types_registry._.entity_list.v1` | `list` | once per request, constraints over ownership, Region-free in P1 |

P1 read grants constrain ownership. The release gives every authenticated tenant subject baseline `read` and `list` grants with `eq(ownership_scope, TENANT)`, so a gear expanding a type filter sees the user's visible subtree. Effective policy **replaces** this baseline. A subject limited to its own contracts receives only `eq(owner_tenant_id, <its tenant>)`. For global-only discovery the PDP permits `list` with a constraint matching no tenant rows, such as `eq(ownership_scope, GLOBAL)`. The proposed ADR-0009 exception for `read` denials is described in *Read authorization*. Unioning either restriction with the baseline would restore the full visible subtree. The baseline depends on the deferred binding in §4.

Three absences are deliberate. `purge` has no permission because the grant-free platform plane gates it by deployment policy (ADR-0013). `GET /operations/{operation_id}` has none because it returns a request receipt rather than entity state, and its idempotency scope already binds plane, owning tenant, and principal more tightly than a grant would — the enforcer governs the entity-state reads above, not this receipt. Derivation has none because it is a `create` of the derived candidate, bounded by registration policy.

##### Platform-plane authorization

Under `cpt-cf-adr-two-plane-auth`, `PlatformSecurityContext` never reaches the tenant `PolicyEnforcer`; `cpt-cf-adr-platform-plane-auth` makes these handlers AuthZ-exempt. `InternalAuthMiddleware` authenticates the workload using an `X-ToolKit-Internal-Token` service-account token initially and mTLS SPIFFE identity later, producing `PlatformIdentity`.

Consequently, any authenticated platform workload may author, revise, or delete any global entity. `publisher_name` is attribution, not authority. Per-publisher narrowing is registry-side workload policy over the validated `PlatformIdentity` — the allow-list from identity to permitted `publisher_name` values (*Publication ordering*) — never a PDP decision; mutations remain audited. Purge additionally exists only where deployment policy enables it (ADR-0013).

##### Registration policy

Registration policy is a deployment allowlist for **new logical entities**. For each GTS Identifier Region it resolves two independent parameters:

1. Which vendors may appear in the candidate's last identifier segment?
2. May an entity in this region be tenant-owned?

Both default closed: no vendor and no tenant ownership. The only exception is global platform-vendor (`cf`) registration. Policy determines **what** a region admits; the creation grant determines **who** may create there. Policy runs before the PDP and any registry lookup, so a grant cannot open a closed region.

An entry key is an exact canonical GTS Identifier or a GTS pattern with one trailing wildcard on a token boundary. Each entry may define either or both parameters:

| Entry | `allowed_vendors` | `tenant_ownable` | Meaning |
|---|---|---|---|
| `gts.acme.*` | `[acme]` | `true` | Onboard `acme` in its own namespace, including derivations |
| `gts.cf.core.rg.group.v1~*` | `[acme]` | `true` | Let `acme` create tenant-owned derivations of the resource-group type |
| `gts.cf.core.rg.group.v1~` | `[]` | `false` | Keep the base type itself closed |
| `gts.cf.toolkit.plugins.plugin.v1~*` | `["*"]` | `false` | Allow any vendor globally in the plugin region, but not tenant ownership |

The exact entry separates the base type from `…~*`, which also matches that base.

Resolution is per parameter:

1. Find the matching entry with the longest literal prefix that names the parameter. An exact key is more specific than any pattern.
2. Skip matching entries that omit that parameter; a less-specific entry may still provide it.
3. If no entry provides it, use the closed default.

The selected `allowed_vendors` set replaces, rather than extends, a less-specific set. Trailing-only wildcards make matching regions nested, so ties are impossible.

Entries come from the platform release and deployment `registration_policy` (§3.8). At the same key, deployment values override corresponding release parameters; omitted parameters retain their release values. Matching runs after this merge.

Exact keys use equality, not GTS pattern semantics, so a bare Type key governs only the base while `~*` governs its subtree.

The vendor comes from the candidate's last segment, never the caller:

| Candidate | Vendor rule | Ownership rule |
|---|---|---|
| Global, platform vendor (`cf`) | Always admitted | Global by construction |
| Global, any other vendor | Vendor must be in `allowed_vendors` | Global by construction |
| Tenant-owned, including vendor `cf` | Vendor must be in `allowed_vendors` | `tenant_ownable` must be `true` |

The `cf` exception applies only globally; tenant-owned `cf` must be explicit. `allowed_vendors: ["*"]` includes every vendor. Minors inherit their Version Family owner (§3.3), so policy needs no per-minor entries.

The release ships only the closed `gts.*` default. The implicit global `cf` allowance admits platform contracts without opening `gts.cf.*` to other vendors or tenants.

Onboarding another vendor normally requires entries for more than its own namespace. Permissions and plugins declared by its gears live below platform base types, so the deployment must also name the vendor in those regions:

```yaml
"gts.acme.*":                            { allowed_vendors: [acme], tenant_ownable: true }
"gts.cf.toolkit.authz.permission.v1~*":  { allowed_vendors: [acme] }
"gts.cf.toolkit.plugins.plugin.v1~*":    { allowed_vendors: [acme] }
```

These regions do not ship open because `~*` matches both Instances and derived types; a blanket opening would pre-approve third-party extensions. A missing entry refuses the first registration and names the region and parameter. Cross-gear release entries remain D5 in §4.

Policy gates declared creation: absent `expected_resource_version` means creation; present means revision. Revisions and deletions bypass policy, so closing a region blocks new entities without freezing existing ones. Correcting an accidental opening requires deletion and ADR-0013 purge. Policy is not stored on revisions (§3.8).

**The registration commit enforces the declared action.** Under the locks in *Committing one admission unit*, a creation requires an absent identifier. An update requires an existing entity with matching ownership and `resource_version`. A caller cannot use a positive version to create in a closed Region, even if the target disappears before commit.

A policy refusal is a configuration error returned before the PDP. It names the failed region and parameter, differs from invalid identifier and denied grant, and reveals no existence state.

**Four matcher properties this relies on** are pinned by §4, *Implementation prerequisites*:

- `X~*` matches both `X~` and everything derived from it;
- `X~acme.*` requires the `acme` segment and does not match `X~`;
- a trailing wildcard matches derived types and Instances alike;
- a major-only pattern such as `…v1~*` also matches that major's minors, such as `…v1.3~`.

##### Responsibility boundaries

The pipeline sequences checks. Compatibility verdicts come from the Compatibility policy, GTS validity from `gts-rust`, target visibility from the Visibility Resolver, dependency safety from the dependency graph, control-plane invariants from the built-in validator, and authorization from the platform enforcer. It never rewrites a dependent's `$ref` or synthesises a derived type.

##### Related components (by ID)

- `cpt-cf-types-registry-component-compatibility-policy` — calls
- `cpt-cf-types-registry-component-visibility-resolver` — calls for dependency visibility
- `cpt-cf-types-registry-component-dependency-graph` — calls, and writes edges through
- `cpt-cf-types-registry-component-identity-service` — calls for identifier profile and reference allocation
- `cpt-cf-types-registry-component-control-plane-validator` — calls for platform-defined types
- `cpt-cf-types-registry-component-operation-store` — owns data for


#### Compatibility & Evolution Policy

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-compatibility-policy`

##### Responsibility scope

Selects the baseline from the identifier: the entity's current revision for a major-only candidate, or the `ACTIVE` or `DELETED` definition of `vM.(n-1)~` for a minor-bearing one. ADR-0004 contiguity makes the latter a keyed name, not a search, so concurrent admission cannot move it. It compares resolved effective schemas through the document-level compatibility entry point and rejects an indeterminate verdict.

Each admitted revision records the specification version, implementation version, and whether `skip_compatibility_check` waived cross-minor compatibility. Per-level content-model classification is an input to the verdict. ADR-0003 defers reinterpretation if compatibility semantics later change; this component stores those versions but does not read them back, and reads do not publish them. Only the waiver is published, as `provenance.compatibility_check_skipped` on a managed Type Schema.

ADR-0015 exempts candidates whose final segment has major 0: they get no baseline or verdict, although per-level classification is still computed for use when stable dependants are evaluated.

##### Responsibility boundaries

Type Derivation Compatibility belongs to admission-chain validation; set inclusion belongs to the compatibility library. Producer conventions, reader tolerance, casting, and default materialization are not compatibility verdicts.

##### Related components (by ID)

- `cpt-cf-types-registry-component-admission-pipeline` — called by

#### Identity & Reference Service

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-identity-service`

##### Responsibility scope

Derives the reference from the canonical identifier, enforces the managed identity profile — no explicit UUID tail anywhere, a minor admissible on any Type Schema identifier and no configuration that narrows where, and neither a minor nor major 0 in the last segment of a registered Instance one — maintains the durable forward and reverse mapping and its tombstones, and performs forward and reverse resolution: locally for Managed Entities, then through the federation router in deterministic order for references it does not hold. It rejects every collision the registry co-observes, including two results in one operation or an external answer conflicting with a managed mapping; a collision between external sources never co-observed remains ADR-0001's accepted residual.

##### Responsibility boundaries

It resolves identity, not content or usability: the revision returned and the verdict attached to it come from storage and the availability evaluator. It does not decide whether the caller may see the result — it reports what exists, and the visibility resolver decides what may be said about it.

##### Related components (by ID)

- `cpt-cf-types-registry-component-federation-router` — delegates to
- `cpt-cf-types-registry-component-visibility-resolver` — results filtered by

#### Visibility Resolver

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-visibility-resolver`

##### Responsibility scope

Applies the `read` or `list` decision to every read's tenant-owned part, then evaluates the directed descendant relation from the requesting **subject** tenant's ancestor chain, filters every read, discovery, and resolution result by it, and owns the shape of the responses that touch the disclosure boundary: an out-of-scope reverse resolution indistinguishable from an unissued reference, a registration conflict that reveals only that the name is unavailable, and a blocked deletion that reports a count without identities.

##### Responsibility boundaries

For admission, the resolver supplies the ownership and hierarchy check described in *Checking dependency visibility*. The platform enforcer authorizes the operation separately. A visible entity may still be unavailable.

This component owns the read-path half of that split in execution: it obtains required `read` and `list` decisions before exposing results, under `cpt-cf-types-registry-tech-read-authorization`. That subsection sits beside the write-path authorization of the Admission Pipeline so the five actions are specified in one place, but the Admission Pipeline remains the sole writer and evaluates only `create`, `update` and `delete`.

##### Related components (by ID)

- `cpt-cf-types-registry-component-tenant-hierarchy-client` — depends on
- `cpt-cf-types-registry-component-admission-pipeline` — called by
- `cpt-cf-types-registry-component-availability-evaluator` — supplies visibility input to

#### Availability Evaluator

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-availability-evaluator`

##### Responsibility scope

Computes the verdict for one entity and the Context Tenant from the entity's own state and that Context Tenant's ancestor chain; for an Externally Managed Entity, from the live assertions of the owning plugin plus that chain, since no blocking edge crosses the boundary. Owns the reason vocabulary and the rule that identifies the nearest blocking target only when the caller may see it.

##### Responsibility boundaries

It computes and returns; it does not act. It never mutates an entity, filters gear-owned data, or treats unconfirmed external state as available. In P1, ADR-0010 reduces managed availability to the entity's own inputs and requires no dependency traversal. When a future availability input activates semantic propagation, this component traverses authoritative direct edges; no closure is materialized.

##### Related components (by ID)

- `cpt-cf-types-registry-component-dependency-graph` — reads dependency edges from
- `cpt-cf-types-registry-component-visibility-resolver` — depends on
- `cpt-cf-types-registry-component-federation-router` — depends on for external entities

#### Dependency Graph & Deletion Safety

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-dependency-graph`

##### Responsibility scope

Maintains every direct managed-to-managed dependency: `$ref`, Instance conformance, and immediate derivation base.

**Entity references (`x-gts-type-ref` / `x-gts-instance-ref`) are classified, not stored.** Each constrains an Instance value without resolving an entity, so it creates no dependency and does not affect compatibility, quarantine, refresh, availability, or deletion. Managed admission classifies the candidate; Source Claim activation reclassifies current schemas. Both use an exact identifier or a pattern's longest valid identifier prefix only to enforce the managed–external boundary; `gts.*` and the `/$id` pointer name no entity.

Both endpoints are always Managed Entities. Direct rows decide deletion safety. A recursive CTE finds the reverse impact set for a revision; a second edge read supplies the worker's topological ordering, which needs no condensation step because the relation is acyclic (ADR-0012). Dry Run exposes the resulting mutation verdict, so no separate graph API is provided.

##### Responsibility boundaries

No transitive relation is materialized. Derivation and conformance are stored as direct edges even though identifiers imply them: all three backends allow only one recursive self-reference, preventing a second prefix-range branch. The immediate-base edge is immutable because identifiers are immutable. External plugins have no write path here.

##### Related components (by ID)

- `cpt-cf-types-registry-component-availability-evaluator` — owns data for
- `cpt-cf-types-registry-component-admission-pipeline` — called by

#### Federation Router

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-federation-router`

##### Responsibility scope

Matches a canonical identifier against active Source Claims by its first **GTS chain segment** — the whole substring before the first `~`, not one dot-delimited field; for `A~B~`, routing is decided from `A` — orders plugins deterministically, selects at most one source for an exact identifier and every intersecting source for a pattern, fans out batch resolution so each plugin is called at most once, validates every response against the platform boundary — identifier integrity, derived reference equality, claim conformance, agreement between the reported kind and the trailing `~` of the returned identifier, presence and length bound of the opaque `external_revision` — mints and validates federation cursors bound to the plugin configuration revision, and maps source outcomes onto the platform failure vocabulary without ever converting unavailability into absence.

##### Responsibility boundaries

It persists no external definitions, revisions, mappings, tombstones, or tenant state, and source-owned validation stays with the source. It never parses returned content, including to detect references across the managed–external boundary. ADR-0011 rejects that live-read-path check; the external half of the rule remains declared but unenforced, with withheld guarantees listed in `cpt-cf-types-registry-fr-externally-managed-entities`. Claim activation belongs to the control-plane validator, and managed resolution never reaches this router.

##### Related components (by ID)

- `cpt-cf-types-registry-component-plugin-client-adapter` — depends on
- `cpt-cf-types-registry-component-identity-service` — called by
- `cpt-cf-types-registry-component-control-plane-validator` — routing configuration validated by

#### Query Assistance & Discovery

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-query-assistance`

##### Responsibility scope

Compiles a `gts-rust`-parsed pattern into exact predicates over stored managed segments, confirms external results with the GTS matcher, expands version-family membership and derivation-hierarchy constraints from the identifier chain — membership rather than compatibility, since a reference set carries no per-edge provenance — traverses sources source-major, and serves paged discovery. SDK `expand_type_filter` composes those pages into one complete deduplicated set of Registry References — or `QUERY_EXPANSION_LIMIT_EXCEEDED`, or a failure when completeness cannot be established; the server keeps no expansion count.

Only repeated pairs of canonical `gts_id` and `gts_uuid` count as duplicates. Before returning a discovery page, the Identity & Reference Service checks for distinct identifiers sharing a UUID. Across pages, `expand_type_filter` retains the canonical identifier for each UUID until the call ends. Both fields are mandatory even with `$select=gts_uuid`. A collision within a page or across pages fails the expansion with a structured identity-collision error and discards the accumulated set (ADR-0001).

##### Responsibility boundaries

Expansion returns concrete references, never a normalized predicate or an executable plan, and never a truncated or paginated constraint. It does not apply the result to any gear's storage, and it does not decide what a gear does with references whose entities are unavailable.

##### Related components (by ID)

- `cpt-cf-types-registry-component-identity-service` — checks discovery pages for identity collisions
- `cpt-cf-types-registry-component-federation-router` — depends on
- `cpt-cf-types-registry-component-visibility-resolver` — filtered by

#### Control-Plane Validator

- [ ] `p2` - **ID**: `cpt-cf-types-registry-component-control-plane-validator`

##### Responsibility scope

A closed, in-process validator set for platform-defined control-plane types. It enforces Source Claim pattern grammar and non-overlap, including against entity-reference (`x-gts-type-ref` / `x-gts-instance-ref`) authority identifiers reclassified from current Managed Type Schemas. It also rejects tenant-scoped control-plane types and instances and claims overlapping retired reservations.

##### Responsibility boundaries

It is not the P2 Validation Hook mechanism. Validators are compiled in and keyed by platform-defined type identifier; their schemas still use ordinary admission, so no validator depends on a user-defined extension. In-process validation avoids requiring the hook system to validate itself.

##### Related components (by ID)

- `cpt-cf-types-registry-component-admission-pipeline` — called by
- `cpt-cf-types-registry-component-federation-router` — governs configuration of

#### Registry Source Plugin registration

- [ ] `p2` - **ID**: `cpt-cf-types-registry-tech-source-plugin-registration`

A Registry Source Plugin registers as a well-known GTS Instance of a Types Registry-owned schema derived from `gts.cf.toolkit.plugins.plugin.v1~`; it is declared with `toolkit-gts` and startup-reconciled through ordinary admission (§3.3), never inserted specially or configured in a separate file.

The base schema provides the plugin `id`, `vendor`, lower-wins `priority`, and generic `properties`. The derived schema adds one thing: a set of Source Claims, each a GTS Identifier pattern. Nothing else is declared — the federation contract is total, so implementing the trait is the whole obligation and there is no profile to state or check, and entity kind is not declared either because the trailing `~` of each identifier already carries it (ADR-0007). `source_claim.priority` and `source_claim.plugin_entity_gts_id` project the base `priority` and `id`.

Registration uses ordinary platform-plane Instance admission under ADR-0012, including operation, idempotency and audit. Outside the transaction, the Control-Plane Validator checks the proposed patterns for valid syntax and pairwise disjointness. It rejects overlap with other plugins' active claims, any retired reservation, managed identifier ranges or entity-reference authority identifiers reclassified from current Managed Type Schemas.

On revision, every active pattern of this Instance must be contained in a proposed pattern under the rooted prefix rules of ADR-0011. An unchanged or broader pattern can satisfy this check. Reject the item if any coverage would be lost, including during startup reconciliation and Dry Run. A rejected revision leaves the Instance, its claims and the routing generation unchanged.

The commit transaction atomically:

1. advances `entity_write_order`, thereby claiming it as the transaction's **first statement, before any read**;
2. takes every affected `version_family` lock;
3. rechecks coverage against the Instance's current active claims and repeats the overlap checks against other plugins' active claims, all retired reservations, managed `entity.gts_id` rows and authority identifiers reclassified from current Managed Type Schemas;
4. admits the Instance and updates its active `source_claim` projection atomically, preserving all previously covered space;
5. advances `routing.state_seq` — the routing generation — as the transaction's closing mutation.

`entity_write_order` serializes overlap validation because string uniqueness cannot constrain intersecting patterns such as `gts.acme.*` and `gts.acme.foo.*`. The final `routing` advance reloads claims and invalidates federated cursors; it is not a second lock. P1 compilation into the same binary changes neither this contract nor ADR-0011's boundary.

Retirement is explicit governance, never a liveness reaction: an unreachable plugin retains its claims and dependent requests fail closed. A retired reservation cannot transfer at runtime. The registry stores none of the predecessor's external identifiers or revisions with which to verify a successor's continuity claim, so ADR-0011 defines no takeover operation.

Replacing code behind the same plugin GTS Identity follows the same coverage rule. Only deletion of the Instance retires its claims. Changing the plugin identity instead requires either ADR-0013 purge, which releases the namespace, or preferably a shipped migration that retargets it while continuously reserved. Such a migration must:

- follow the common writer order, advancing `routing.state_seq` last to invalidate routing, cursors, and freshness validators;
- include the retargeted patterns in the successor Instance document so later revisions preserve their coverage.

The P2 Validation Hook declaration remains D1 in §4.

#### Supporting components

These policy-free adapters and maintenance job are defined together to avoid empty component subsections. `gts-rust` is a pure library called directly (§1.3), not a component seam.

| Component | ID | Responsibility | Boundary |
|---|---|---|---|
| Registry Storage | `cpt-cf-types-registry-component-registry-storage` | SeaORM repositories over the authoritative database; owns backend-portable range predicates, UUID representation, set-membership chunking, and compare-and-swap | Contains no domain rules; never consulted as a cache |
| Operation Store | `cpt-cf-types-registry-component-operation-store` | Public async operations with scoped key and request fingerprint, per-ID preconditions, state, results, and diagnostics; atomically enqueues operation UUIDs through dedicated `toolkit-db` outbox tables. Times out stalled operations and sweeps retained, unpinned terminal ones | The operation is the request receipt. Outbox tables own leases, attempts, retries, and dead letters; registry tables own client-visible state. Payloads contain no candidate content. Sweeping touches neither admitted content nor identity and is not ADR-0013 purge |
| Tenant Hierarchy Client | `cpt-cf-types-registry-component-tenant-hierarchy-client` | Fetches full chains with `BarrierMode::Ignore` and checks subject-to-context ancestry with `BarrierMode::Respect` (§2.2) | Keeps cached chains separate from authorization decisions |
| Plugin Client Adapter | `cpt-cf-types-registry-component-plugin-client-adapter` | Scoped ClientHub access to Registry Source Plugins, timeouts, concurrency limits, and per-source failure classification | Applies no platform policy to responses; conformance validation belongs to the federation router |
| Purge Job | `cpt-cf-types-registry-component-purge-job` | Synchronous operator purge/dry run by GTS pattern. Follows the common writer order; removes Source Claims before referenced plugin revisions, Instances before Type Schemas, then empty families; advances the routing generation last; and returns a per-ID report. Operation history remains subject to ordinary retention | Never scheduled; disabled by default. Rechecks deletion and minor-suffix preconditions (ADR-0013). Creates no operation, candidate, or request-identity row: the sole mutation outside ADR-0012's async path |

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-types-registry-interface-registration`

- **Contracts**: `cpt-cf-types-registry-interface-rest`, `cpt-cf-types-registry-interface-sdk`
- **Technology**: REST/OpenAPI over Axum through the ToolKit `OperationBuilder`; transport-agnostic Rust SDK trait resolved through the typed ClientHub
- **Location**: generated from the route registrations; no checked-in API specification file yet

This section covers the gear-facing REST and SDK surface—registration, deletion, reads, discovery, type-filter expansion, and operation polling—followed by the separate operator purge-job contract. Deletion is a mutation like registration and goes through ADR-0012 with an operation and `Idempotency-Key`. Purge is not gear-facing: ADR-0013 makes it a synchronous platform maintenance job with no operation, candidate, or request-identity record, available only where deployment policy enables it.

#### Tenant REST contract

The tenant surface runs on the business listener with `SecurityContext`. `owner_tenant_id` comes only from that context; this plane cannot create global entities. Registration policy blocks new entities in closed regions before authorization, but not revisions or deletions.

**Endpoints Overview**:

| Method | Path | Description | Success | Stability |
|---|---|---|---|---|
| `GET` | `/types-registry/v1/entities/{entity_key}` | Read one visible current entity | `200` with the selected fields, or the default set; `404` when not visible or absent | unstable |
| `GET` | `/types-registry/v1/entities` | Discover visible entities by pattern and filters | `200` with one page and a cursor | unstable |
| `POST` | `/types-registry/v1/entities:batchGet` | Read an exact bounded set without GET-body or URL-length ambiguity | `200` with one result per requested key, keyed by that key | unstable |
| `POST` | `/types-registry/v1/entities:batchResolve` | Translate an exact bounded set of visible keys between GTS Identifier and Registry Reference | `200` with one identity or `not_found` per requested key; no lifecycle or validator | unstable |
| `POST` | `/types-registry/v1/entities` | Submit one tenant-owned registration batch with required `Idempotency-Key` | `202` with the operation, always; `200` only when replaying a key whose operation is already terminal | unstable |
| `POST` | `/types-registry/v1/entities:batchDelete` | Submit a deletion batch by canonical GTS Identifier or `gts_uuid`, with a precondition per item | `202` with the operation; `200` only when replaying a key whose operation is already terminal | unstable |
| `DELETE` | `/types-registry/v1/entities/{entity_key}` | Delete one entity by canonical GTS Identifier or `gts_uuid`, with its precondition in the query | `202` with the operation; `200` only when replaying a key whose operation is already terminal | unstable |
| `GET` | `/types-registry/v1/operations/{operation_id}` | Poll an operation in the same authorization scope | `200` with progress and all per-GTS-ID results known so far | unstable |

`GET /entities` is ordinary paged discovery. Its default projection is document-free; an explicit `$select` may name documents, and changes only the representation — never a mode or a traversal cap. A traversal may exceed 1000 entities and ends only when `next_cursor` is absent. Managed filters apply before the page limit, so a managed page carrying a cursor is full; federated paging follows *Federation Router*, and callers rely on the cursor alone. Three intentionally absent routes are worth recording:

- **Type filter expansion** is a tenant-plane SDK helper, not a route: `expand_type_filter` pages discovery with `$select=gts_uuid&lifecycle_status=active&availability=available` and deduplicates. It enforces a documented maximum of 1000 distinct references: the 1001st fails with `QUERY_EXPANSION_LIMIT_EXCEEDED`, and exactly 1000 with a `next_cursor` keeps paging until exhaustion or overflow. Any page, source, context or routing failure discards the accumulated prefix; no partial `ConcreteReferenceSet` is exposed. Completeness is over the traversal, not one instant, as ADR-0001 and `cpt-cf-types-registry-fr-type-query-assistance` specify. Results have no validator and must not be cached because ADR-0010 availability may change without entity mutation. A direct REST caller expanding a filter applies the same rules itself.
- **Dependent enumeration** is replaced by mutation Dry Run, which executes the same revalidation and reports blockers. Platform-plane deletion Dry Run covers hidden dependants under ADR-0009; no requirement needs the non-blocking remainder.
- **Kind-specific collections** are unnecessary because trailing `~` encodes kind and would let path and identifier disagree. SDK conveniences remain kind-narrowed.

Deletion has two spellings of one operation. `:batchDelete` is a body-based custom action because each item carries its own precondition and no single header could express several; `DELETE /entities/{entity_key}` is the single-entity case, where one precondition fits in the query string. Both are batched-and-asynchronous in the same sense — like registration they go through ADR-0012, store one outcome per identifier, and require `Idempotency-Key` — so `DELETE` is sugar over a one-item batch and not a second deletion model.

##### Conditional reads

A matching `If-None-Match` on an exact read returns a bodyless `304` with the `ETag` ([RFC 9110 §15.4.5](https://www.rfc-editor.org/rfc/rfc9110#name-304-not-modified)).
In `:batchGet`, each item carries its own `if_none_match` and each `unchanged` result returns its `etag`. The batch status stays `200`. The route refuses an `If-None-Match` header because it cannot express per-key conditions.

The registry recomputes one validator per entity state across projections. Send it only for its entity and a projection the held snapshot covers. The SDK binds both in its typed condition. Raw HTTP callers track them.

The same validator can move between an exact read and a `:batchGet` item for the same entity when the held representation covers the requested `$select`.

| Surface | Hands the validator out as | Takes it back as |
|---|---|---|
| `GET /entities/{entity_key}` | `ETag` response header | `If-None-Match` request header → bodyless `304` |
| `POST /entities:batchGet` | `etag` on each `found` result | `if_none_match` on each request item → `unchanged` |
| `GET /entities` | **nothing** | — |
| `POST /entities:batchResolve` | **nothing** | — |

The last two rows are decisions, not gaps. A resolution returns an immutable pair, not entity state, so there is nothing for a validator to describe. A discovery page is a changing, paginated set rather than an answer about an exact key, so no token could describe "this page, still". A page may carry selected documents directly; a client that wants validators, or documents for only some keys, asks `:batchGet` for identifiers the page gave it. That second round trip is optional and suits selection and caching.

##### What a validator is made of

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-freshness-validator`

Per `cpt-cf-types-registry-principle-derive-not-store`, validators are computed per request from the inputs below. Managed inputs are locally digestible. ADR-0002 forbids storing external revisions, so an external validator carries the source token **verbatim and recoverably** for delegation back to the plugin.

| | Managed | Externally managed |
|---|---|---|
| `entity.resource_version` | ✓ | — |
| `type_schema.resolution_fingerprint` | ✓, Type Schemas only | — |
| subject visibility-chain version | ✓, tenant plane only | ✓, tenant plane only |
| Context Tenant identifier and availability-chain version | ✓, whenever the read names a Context Tenant | ✓, whenever the read names a Context Tenant |
| routing generation | — | ✓ |
| `external_revision` | — | ✓, verbatim |

External validators include routing generation to reject tokens from an old source (ADR-0011). Only Type Schemas have a `resolution_fingerprint`. Tenant-plane reads include the subject visibility chain. A named Context Tenant contributes its identifier and its chain to every projection, including those without availability: `ownership` and availability are relative to it, and a chain version alone could coincide between two tenants. One chain fills both roles when the tenants coincide.

The plugin token must be scoped to `(entity, tenant)` and change whenever any source-owned response field that affects the platform-visible result changes: canonical content, the effective artifacts of a Type Schema, source lifecycle, ownership scope, or source-owned tenant enablement. It need not change for platform-owned availability or visibility, which the chain-version inputs above cover; equal tokens under equal platform inputs therefore identify an equal platform-visible result. A plugin unable to guarantee this must always answer conditional reads as changed. The registry cannot verify that source-owned state, so it delegates the comparison.

##### Projection is not a validator input

A shared validator lets the client merge projections of one state and confirm them with one conditional read. It remains strong under RFC 9110. Each `$select` is a separate URI, and the validator changes whenever any projection's bytes change.
A dependency refresh may also change the validator for byte-identical `content`, causing an extra transfer. Equal validators can occur on different entities, so each comparison uses the accompanying key.

##### Wire form

A validator is base64url of `version || digest` for a Managed Entity and `version || digest || external_revision` for an external one, with identical bytes in `ETag` and batch bodies. The version is one byte and the digest 128 bits over every input in the table above except `external_revision`, which follows it as the source's verbatim UTF-8 bytes. The registry owns the envelope and the digest; the plugin owns `external_revision`, which the registry never parses.

| | Typical length |
|---|---|
| Managed | 23 characters |
| Externally managed, 32-byte source revision | 66 characters |
| Externally managed, source revision at its 256-byte cap | 364 characters |

A 128-bit digest has a 2⁶⁴-state birthday bound; a collision can only produce false `unchanged`, not disclosure.

Wire rules:

- The version identifies both the layout and the digest-input scheme, and is itself digested; adding a digest input advances it. It is decoded first, and an unknown-version token is never passed to a plugin.
- An unknown version, an invalid length or UTF-8, or a digest mismatch makes the condition unusable: the read proceeds unconditionally.
- An external token's recovered revision reaches the plugin only after the platform digest matches, as an untrusted conditional hint.
- Tokens are unauthenticated because authorization, visibility, and availability are checked before any `304` or `unchanged` — for an external entity, against the returned `SourceMetadata`.
- The plugin contract caps opaque `external_revision`, thereby bounding the validator.

Callers only retain and compare opaque values; the layout is not a contract.

##### `batchGet`

`batchGet` is a read-only custom action because it needs one validator and one explicit result—including absence—per key. It may report source failure for one key while answering others, whereas `cpt-cf-types-registry-fr-registry-source-routing` forbids partial discovery pages. Up to 1024-character identifiers make a query string unsuitable, and portable `GET` has no body. The name reflects exact per-key answers rather than search.

Its body field is `items`, the same name registration and `:batchDelete` use, so the three batch surfaces differ in what an item carries and not in what the array is called.

##### The registration request

Optional `dry_run` defaults false and preserves the `202` operation shape. It runs full admission through the commit boundary, so it is not cheaper validation.

`items` is non-empty and synchronously capped by `limits.batch_candidates` (default 100). Reconciliation forms batches using a `batch_size` within that limit. A permanent submission refusal stops reconciliation and returns its structured error report. The registry never returns `ResourceExhausted` on submission, so this category signals gateway throttling. Reconciliation honors retry hints from both `ResourceExhausted` and `ServiceUnavailable` within the shared deadline. A failed read delays the next pass. After a failed submission or poll, reconciliation waits at least the indicated delay and replays the same request under the same key. Only failures without a hint count towards the transport attempt limit. A future submission quota must carry a retry hint or use another category. The canonical category and context decide, the same for local and remote clients, never the HTTP status. Each batch has its own admission overlay; candidates awaiting dependencies in other batches can retry on later reconciliation passes.

Each item requires a canonical `gts_id` and an authored JSON document in `content`.
For an Instance, `gts_id` alone identifies the entity. Its content need not include an ID.
Omit `expected_resource_version` for creation or supply a positive version for a revision.

A creation colliding with an existing ID, including a tombstone, is accepted as an operation whose item fails `already_exists`.
An update with an absent target, an ownership mismatch or a stale version on an active target fails `precondition_failed`. Only a matching owner can receive `entity_deleted` for a tombstone.
The identifier is authoritative; a Type Schema's
`$id` must spell the same identity as `gts://<gts_id>` or acceptance
refuses the request. Literal `0` is invalid because absence already
expresses creation and versions never equal zero.

Registration and deletion share one operation model; `kind` selects the item shape:

```text
Operation {
    operation_id: UUID,
    kind: registration | deletion,
    status: pending | running | completed,   // progress; the outcome is in items
    items: [RegistrationItemResult] | [DeletionItemResult]
}

RegistrationItemResult {
    gts_id,                // the submitted identifier: registration names nothing else
    status: pending | running | succeeded | unchanged | failed,
    resource_version?,
    error?: ItemError      // including already_exists and precondition_failed
}

DeletionItemResult {
    entity_key,            // the key in canonical form: a GTS Identifier, or a lowercase hyphenated gts_uuid
    status: pending | running | succeeded | failed,
    resource_version?,
    error?: ItemError
}

ItemError {
    reason,                // stable code, open set
    message,               // for humans, not parsed
    context                // reason-specific object, {} when none; unknown keys are ignored
}
```

| `reason` | `context` keys |
|---|---|
| `dependency_not_found`, `dependency_deleted` | `dependency_id`, `dependency_kind` (`base`, `conforming_type`, `ref`; open set) |
| `system_failure` | `diagnostic_code` (open set) |
| `superseded` | `stored_version`, `offered_version` — a newer `publisher_version` already holds the entity, so nothing was written (§3.2, *Publication ordering*) |
| `publisher_mismatch` | `stored_publisher`, `offered_publisher` — another `publisher_name` holds the entity, so nothing was written (§3.2, *Publication ordering*) |
| other current reasons | `{}` (currently) |

Results preserve request order. A registration result names its identifier. A deletion result echoes the original request's GTS Identifier or `gts_uuid`, even for an absent target. The operation stores UUIDs in lowercase hyphenated form, as does `:batchGet` for its response keys. Replaying a UUID in another spelling identifies the same operation. Real `succeeded` and `unchanged` results also contain `resource_version`.

Dry-run `succeeded` omits `resource_version` because none was allocated; dry-run `unchanged` returns the existing version because the real operation would also write nothing. `ck_tr_operation_item_state` enforces the stored `result_revision_no` and `result_resource_version` states. Public results omit revision number; future writes precondition on `resource_version`.

Errors use canonical RFC-9457 vocabulary and stable reasons. Optimistic-lock failures and ownership mismatches on revisions and deletions are asynchronous item results. Neither returns HTTP `412`. Envelope, acceptance-time authorization, malformed precondition, batch limit, and idempotency failures are synchronous. Reusing a scoped key with another request fingerprint returns `409`.
Resource-scoped errors name one of two GTS resource types:

| `resource_type` | Names | `resource_name` |
|---|---|---|
| `gts.cf.core.types_registry.entity.v1~` | a registry entity — the same resource type the PDP evaluates | the requested GTS Identifier or Registry Reference |
| `gts.cf.core.types_registry.operation.v1~` | an admission operation: `404` for an unknown operation, and the `409` for a key bound to another request | the operation UUID |

`202` returns operation `Location` and advisory `Retry-After`. Same-key replay returns the immutable stored operation (`202` non-terminal, `200` terminal), independent of current content. Scope includes authorization scope, owning tenant, and principal, preventing cross-principal receipt reuse.

#### Platform REST contract

Served to authenticated platform workloads on the platform listener under [`cpt-cf-adr-platform-plane-auth`](../../../../docs/arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md), using `PlatformIdentity` rather than a tenant token. ADR-0013 purge is deliberately absent: it is an operator maintenance job, not gear-facing REST.

| Method | Path | Description | Success | Stability |
|---|---|---|---|---|
| `GET` | `/types-registry/v1/entities/{entity_key}` | Read one global entity | `200`; `404` when absent or tenant-owned | unstable |
| `GET` | `/types-registry/v1/entities` | Discover global entities | `200` with one page and a cursor | unstable |
| `POST` | `/types-registry/v1/entities:batchGet` | Batch-read global entities | `200` with one result per requested key | unstable |
| `POST` | `/types-registry/v1/entities:batchResolve` | Resolve identities of global entities | `200` with one identity or `not_found` per requested key | unstable |
| `POST` | `/types-registry/v1/entities` | Submit one **global** registration batch | `202` with the operation; `200` on terminal replay | unstable |
| `POST` | `/types-registry/v1/entities:batchDelete` | Delete one or more global entities by canonical GTS Identifier or `gts_uuid`, with a required `publisher` | `202` with the operation; `200` on terminal replay | unstable |
| `GET` | `/types-registry/v1/operations/{operation_id}` | Poll an operation | `200` | unstable |

Paths match the tenant surface, but listeners, credentials, and OpenAPI documents are separate. Misrouting fails authentication because workload and tenant identities cannot cross planes. Semantics differ as follows:

- Reads return global entities only; a tenant-owned one answers `404` like an absent one. The `ownership_scope = GLOBAL` predicate applies in the same query as the key, before conditional matching and page limits, and to federated source replies before exposure. Work on a tenant's data runs under that tenant's service account on the tenant plane.
- Reads and batches may name a Context Tenant to obtain its exact Tenant Availability verdict.
- `ownership` is therefore always `global`.
- Authoring is global-only. The separate operator purge job is the sole cross-tenant mutation.

#### Parameters

Plane-specific parameters are rejected on the other plane, never ignored. All registration and deletion requests require `Idempotency-Key`, scoped to plane, tenant, and principal and bound to the request fingerprint. Replay returns the operation and conflicting reuse returns `409`. Every `202` includes operation `Location` and advisory `Retry-After`.

##### Naming a single entity in a batch

Each batch read or deletion item names its entity in one `entity_key` field. Both planes accept either form of `EntityKey`.

Classification is by shape and is total: a value that parses as a UUID is a Registry Reference, and anything else is an identifier. The two vocabularies cannot collide, because every GTS identifier segment carries dots and a version and no UUID does. A syntactically impossible identifier is therefore answered exactly as the single read answers it, on purpose — one classifier, one behaviour, and no way for the batch and the exact read to disagree about the same string. Reads and deletions share the classifier but not the answer: a read answers such an identifier `not_found`, while a deletion validates every target before it becomes an operation and refuses the whole request with `400`. A key over 1024 bytes is `400` on both, without echoing it.

The batch arrays are all named `items`, matching the operation result, the discovery page, and the platform's `Page<T>`: the surfaces differ in what an item carries, never in what the array is called.

##### `GET /entities/{entity_key}`

| Parameter | Where | Meaning |
|---|---|---|
| `$select` | query | Exactly what to return; absent, the default set |
| `tenant_id` | query | The Context Tenant the availability verdict is evaluated for. On the tenant plane it defaults to the subject's own tenant and may name a descendant; on the platform plane there is no default, and omitting it leaves the verdict absent — there is no not-evaluated value |
| `If-None-Match` | request header | The validator from an earlier read. `304` with no body while it still matches |
| `ETag` | response header | The validator for this result |

##### `POST /entities:batchGet`

| Parameter | Where | Meaning |
|---|---|---|
| `items[]` | body | Non-empty, at most 500 items. Each names one entity in `entity_key` and may carry `if_none_match`, the validator from an earlier read of that key. The higher-than-write limit lets reconciliation read every potential write before selecting its ≤100 candidates |
| `$select` | body | As above, applied to every key in the batch |
| `tenant_id` | body | The Context Tenant, as above |

```jsonc
{
  "items": [
    { "entity_key": "gts.acme.core.events.user_created.v1~", "if_none_match": "…" },
    { "entity_key": "3f2a…" }                         // a UUID key; unconditional
  ]
}
```

Each result echoes the `entity_key` it was asked by — a `gts_uuid` lowercase and hyphenated, whatever UUID spelling was sent, and an identifier as sent — and carries the next validator in the same result, so a caller that matches results by key copies it straight back into `if_none_match` on the following poll:

```jsonc
{
  "items": [
    { "entity_key": "…", "status": "unchanged", "etag": "…" },   // validator, no snapshot
    { "entity_key": "3f2a…", "status": "found",
      "etag": "…", "entity": { /* the selected fields */ } },
    { "entity_key": "…", "status": "not_found" }
  ]
}
```

The `If-None-Match` **header** is unavailable here, and refused rather than ignored, because validators and `unchanged` results are per key and one header cannot carry them. A key with no `if_none_match` is read unconditionally, which is how a caller mixes cached and uncached keys in one round trip. A present `if_none_match` is exactly one entity-tag — the `etag` of an earlier read, weak or strong — and `*`, an unquoted value or a list is refused with `400`; the exact read's `If-None-Match` header is `*` or a list of entity-tags, and a header that is neither, holds a non-ASCII byte, or mixes `*` with tags is refused with `400` on that header. Neither surface reads an unusable condition as no condition, because a caller that sent one believes the read is conditional. An `unchanged` result **does** carry its `etag`, matching [RFC 9110 §15.4.5](https://www.rfc-editor.org/rfc/rfc9110#name-304-not-modified), which has a `304` send the validator a `200` would have sent. Every result but `not_found` therefore has one, so a caller's refresh loop reads the same field in every branch instead of remembering which token it sent for which key.

##### `GET /entities`

| Parameter | Where | Meaning |
|---|---|---|
| `pattern` | query | A GTS pattern, parsed by `gts-rust`. Managed rows are matched exactly in SQL over their stored segments (§2.2); external results are confirmed by the GTS matcher |
| `depth` | query | Maximum chain length. A GTS wildcard is greedy across `~`, so a pattern alone cannot exclude types derived from what it matches; pattern plus depth is also how a version family is enumerated exactly, which is what ADR-0008 asks of discovery. A version-less pattern collects every major and, where the family carries them, every minor |
| `kind` | query | `type_schema` or `instance` |
| `lifecycle_status` | query | `active` (default), `deleted` (tombstones only) or `all`. Bound by the cursor; absent equals `active` |
| `origin` | query | `managed` or `external`. Restricting to `managed` selects no Registry Source, so that view survives a plugin outage which `cpt-cf-types-registry-fr-registry-source-routing` would otherwise fail closed on |
| `availability` | query | `available` or `unavailable`, evaluated for the Context Tenant. An enum rather than an available-only flag, so the vocabulary can grow with the verdict. Type filter expansion fixes it to `available` |
| `scope` | query | *Tenant plane only.* `mine` or `all`. Never a tenant identifier — accepting one would let a caller find its ancestors by observing whether a filtered result is empty |
| `tenant_id` | query | The Context Tenant, as above |
| `$select` | query | As above, applied to every item on the page |
| `limit`, `cursor` | query | Page size and position. `limit` defaults to 50 and may not exceed 100. The bound is on items, not on bytes: a caller selecting documents should page smaller |

The cursor binds query, subject visibility context, Context Tenant, authorization scope, routing generation, and per-source position. It is rejected after routing or context changes rather than splicing distinct traversals. Before Context Tenant or authorization scope enters the binding, the token needs a server-keyed integrity check (HMAC); an unkeyed binding hash does not protect the token from forgery. Results are active-only unless `lifecycle_status` says otherwise, and sort by canonical identifier. Managed filters apply before the page limit, so a managed page carrying a cursor is full. Federated paging follows *Federation Router*, where a page may end short at a source boundary or after re-filtering, so callers rely on the cursor alone and page until `next_cursor` is absent. Unstable Type Schemas remain discoverable because no stability filter exists; D3 addresses that additive gap.

The `fr-type-query-assistance` filter forms map as follows:

- **Derivation hierarchy:** normalize the supplied base to explicit `~*`, then apply `pattern` plus `max_chain_depth`. This is platform normalization, not generic GTS matching; a bare identifier remains literal elsewhere. Bases need no query because `chain_ids()` reconstructs them from the identifier.
- **Version membership:** the same parameters collect every major/minor member, not only compatible or upward versions. Upgrade safety requires reading `provenance.compatibility_check_skipped` across intervening managed minors; major-0 establishes no compatibility, and ADR-0004 forbids interpreting external version order.
- **Exact identifiers:** use non-paginated `:batchGet`, since repeatable query parameters cannot safely carry up to 1024-character identifiers. Combine pattern and exact results client-side when needed.

##### `POST /entities`

| Parameter | Where | Meaning |
|---|---|---|
| `items[]` | body | 1–100 items. Each requires `gts_id` (canonical GTS Identifier) and `content` (authored JSON). Omit `expected_resource_version` to create or supply a positive version to update. The optional `skip_compatibility_check` flag waives only this item's cross-minor check (ADR-0004). The registry rejects the waiver if disabled (§3.8) or inapplicable. |
| `dry_run` | body | Runs the whole check sequence and commits nothing. Defaults to false |
| `publisher` | body | Required on the platform plane: `{ "name", "version" }` — the actual registrant and its own SemVer version, applying to every item. It orders publications per entity (§3.2, *Publication ordering*). Refused on the tenant plane |

On the tenant plane the owner is derived from the `SecurityContext` and is never a body field; on the platform plane every candidate is global, because there is no tenant context to derive an owner from.

##### `POST /entities:batchDelete`

| Parameter | Where | Meaning |
|---|---|---|
| `items[]` | body | Each item requires an `entity_key` (canonical GTS Identifier or `gts_uuid`) and a positive `expected_resource_version` |
| `dry_run` | body | As above. Defaults to false |
| `publisher` | body | As on `POST /entities`; the version must be no lower than the stamp |

```jsonc
{
  "items": [
    { "entity_key": "gts.acme.core.events.user_created.v1~", "expected_resource_version": 7 },
    { "entity_key": "3f2a13f7-613f-58cc-a4a6-31c0242f62e5", "expected_resource_version": 2 }
  ]
}
```

A tenant may mix both key forms in one request. Acceptance checks the tenant's `delete` permission once and reads no entity state. The caller supplies the observed version even when using a UUID. No preliminary UUID resolution or separate `read` decision is required to submit the deletion.

The worker resolves each key and verifies the stored family owner before checking lifecycle, version and dependants (§3.2). An absent target or ownership mismatch fails only that item with `precondition_failed`. Platform batches require a publisher and can delete only global entities.

For deletion, normalize each key to its UUID for fingerprinting and duplicate detection, deriving it locally for a GTS Identifier. On either plane, an identifier and its UUID count as the same target. Replaying under the same idempotency key with the other key form and otherwise identical inputs returns the stored operation, including the key form from the first submission. A duplicate refusal names both item positions.

The precondition is in the body and not in `If-Match` for the reason the name gives: one header cannot express several preconditions, and a batch has one per item. `:batchDelete` rather than `:delete` because the name should say what a reader will find in the body — an array — and because it then reads as the sibling of `:batchGet` that it is.

##### `DELETE /entities/{entity_key}`

The single-entity spelling: one item's worth of `:batchDelete`, with the item spread across the path and the query.

| Parameter | Where | Meaning |
|---|---|---|
| `entity_key` | path | A canonical GTS Identifier or a `gts_uuid`, classified as for `GET` and resolved by the worker |
| `expected_resource_version` | query | Required and positive, the same field the batch item carries and with the same meaning |
| `dry_run` | query | As above. Defaults to false |
| `Idempotency-Key` | request header | Required, exactly as on the batch routes |

This spelling carries no `publisher`, so it is a tenant-plane route only; on the platform plane a deletion goes through `:batchDelete`.

**Deletion uses `expected_resource_version` from the entity body.** The read validator includes `resolution_fingerprint`, which the write precondition omits and the worker's drift check still uses. Both deletion routes refuse `If-Match` to avoid giving one resource two incompatible token formats or accepting a condition they cannot enforce (RFC 9110 §13.1.1).

**A precondition failure stays asynchronous.** The split is by mistake class, not by route:

| | Where it surfaces |
|---|---|
| `expected_resource_version` absent, non-numeric, or `0` | synchronous `400` — a malformed precondition is an envelope error, and `0` expresses creation, which has no delete meaning |
| The version does not match at admission | `202`, then the operation item reports `precondition_failed` |
| The key names no entity or the stored family owner does not match the requesting tenant | `202`, then the operation item reports `precondition_failed` |

Answering `412` would mean checking the version twice — once synchronously and again at admission, where it is the only check that can be authoritative — and would give one logical failure two shapes depending on which of the two deletion routes the caller used.

##### `GET /operations/{operation_id}`

No parameters. The operation is returned with every per-candidate result known so far.

#### Operator purge job contract

Purge is a platform maintenance-job entry point outside both OpenAPI documents and outside `PlatformTypesRegistryApi`. The deployment's operator/job mechanism authenticates a `PlatformSecurityContext` and invokes the Purge Job component directly; ordinary gears cannot link or call this contract.

The input is a GTS `pattern` and `dry_run`, which defaults to **true**. Selecting a Type Schema necessarily selects every conforming Instance because the Instance identifier begins with its schema's, allowing the job to remove Instances first. The synchronous report gives matched, eligible, and skipped counts satisfying `matched = eligible + skipped` and, for each identifier, `gts_id`, `gts_uuid`, owner on Dry Run, and either `released` or a skip reason: not `DELETED`, registered dependent, or higher minor still admitted. ADR-0013 permits releasing only a suffix of a major's minors; exact middle purges name the blocking higher minors.

The job performs local database work only: no hook, resolution, plugin call, operation, candidate row, outbox message, `Idempotency-Key`, or request-identity record. Re-running it reports released identifiers as unmatched. It does not delete `operation_item` rows; they remain receipts until the ordinary operation-retention sweep removes an unpinned terminal operation. Work processed after purge either registers a new logical entity or fails deletion as absent.

#### Rust SDK contract

The SDK is the transport-agnostic contract crate. It exposes plain Rust models and canonical errors, contains no Axum, HTTP status, or REST DTO types, and keeps the security context as the first argument. Tenant and platform authority remain distinct at the type level:

```rust
#[toolkit::contract(gear = "types-registry", version = "v1")]
pub trait TypesRegistryApi: Send + Sync {
    /// The one required read. Single and kind-narrowed reads are extension
    /// methods over it, so the trait stays object-safe for `ClientHub`.
    /// `tenant_id` is the Context Tenant the availability verdict is
    /// evaluated for; `None` means the subject's own tenant. Naming a
    /// descendant is legitimate and authorized by the platform PDP.
    async fn batch_get_entities(
        &self,
        ctx: &SecurityContext,
        tenant_id: Option<TenantId>,
        request: BatchGetEntitiesRequest,
    ) -> Result<BatchGetEntitiesResponse, CanonicalError>;

    async fn list_entities(
        &self,
        ctx: &SecurityContext,
        tenant_id: Option<TenantId>,
        request: ListEntitiesRequest,
    ) -> Result<ListEntitiesResponse, CanonicalError>;

    async fn register_entities(
        &self,
        ctx: &SecurityContext,
        key: IdempotencyKey,
        request: RegisterEntitiesRequest,
    ) -> Result<RegistrationOperation, CanonicalError>;

    async fn delete_entities(
        &self,
        ctx: &SecurityContext,
        key: IdempotencyKey,
        request: TenantDeleteEntitiesRequest,
    ) -> Result<DeletionOperation, CanonicalError>;

    async fn get_operation(
        &self,
        ctx: &SecurityContext,
        operation_id: Uuid,
    ) -> Result<Operation, CanonicalError>;

    /// Identity only, under the same `read` gate and visibility as
    /// `batch_get_entities`; `None` for an absent or invisible key. A pair does
    /// not depend on the Context Tenant, so there is no `tenant_id`.
    async fn batch_resolve_identities(
        &self,
        ctx: &SecurityContext,
        keys: Vec<EntityKey>,
    ) -> Result<HashMap<EntityKey, Option<EntityIdentity>>, CanonicalError>;
}

#[toolkit::contract(gear = "types-registry", version = "v1")]
pub trait PlatformTypesRegistryApi: Send + Sync {
    // Reads see global entities only. `tenant_id` names the Context Tenant an
    // availability verdict is evaluated for; there is no default here.
    async fn batch_get_entities(
        &self,
        ctx: &PlatformSecurityContext,
        tenant_id: Option<TenantId>,
        request: BatchGetEntitiesRequest,
    ) -> Result<BatchGetEntitiesResponse, CanonicalError>;

    async fn list_entities(
        &self,
        ctx: &PlatformSecurityContext,
        tenant_id: Option<TenantId>,
        request: ListEntitiesRequest,
    ) -> Result<ListEntitiesResponse, CanonicalError>;

    // Creates global entities only — a consequence of the plane, not a
    // separate rule, so the name does not repeat it.
    async fn register_entities(
        &self,
        ctx: &PlatformSecurityContext,
        key: IdempotencyKey,
        request: RegisterEntitiesRequest,
    ) -> Result<RegistrationOperation, CanonicalError>;

    async fn delete_entities(
        &self,
        ctx: &PlatformSecurityContext,
        key: IdempotencyKey,
        request: DeleteEntitiesRequest,
    ) -> Result<DeletionOperation, CanonicalError>;

    async fn get_operation(
        &self,
        ctx: &PlatformSecurityContext,
        operation_id: Uuid,
    ) -> Result<Operation, CanonicalError>;

    // Global entities only, like the other platform reads.
    async fn batch_resolve_identities(
        &self,
        ctx: &PlatformSecurityContext,
        keys: Vec<EntityKey>,
    ) -> Result<HashMap<EntityKey, Option<EntityIdentity>>, CanonicalError>;
}

/// Blanket-implemented for every `T: TypesRegistryApi + ?Sized`, `dyn` included.
/// Not part of the contract, so not part of its IR: a default body on the
/// contract trait would make the method optional.
#[async_trait]
pub trait TypesRegistryApiExt: TypesRegistryApi {
    /// Pages `list_entities` under `$select=gts_uuid`, `lifecycle_status=active`
    /// and `availability=available`, which `ExpansionFilter` fixes rather than
    /// accepting from the caller, until the continuation is absent. More than 1000
    /// distinct references fails with `QUERY_EXPANSION_LIMIT_EXCEEDED`; that or
    /// any page failure exposes no partial set. The result is complete with
    /// respect to the traversal, not to an instant.
    async fn expand_type_filter(&self, ctx: &SecurityContext, tenant_id: Option<TenantId>,
        filter: ExpansionFilter) -> Result<ConcreteReferenceSet, CanonicalError>;

    /// A one-item `delete_entities`, mirroring `DELETE /entities/{entity_key}`.
    /// One deletion model, two spellings.
    async fn delete_entity(&self, ctx: &SecurityContext, key: IdempotencyKey,
        entity: DeleteItem, dry_run: bool) -> Result<DeletionOperation, CanonicalError>;

    // get_type_schema, get_instance and the other single and kind-narrowed reads.
}

/// The platform counterpart, blanket-implemented the same way; it adds
/// `reconcile_entities_and_await`, the method form of the reconciliation helper
/// that `publish_gts` runs.
#[async_trait]
pub trait PlatformTypesRegistryApiExt: PlatformTypesRegistryApi { /* … */ }
```

##### Models

```rust
// ---- keys and selection -------------------------------------------------

pub enum EntityKey { GtsId(GtsId), GtsUuid(Uuid) }

pub struct BatchGetEntitiesRequest {
    pub items: Vec<BatchGetItem>,
    pub projection: Projection,
    /// SDK-only: bypasses the cache window and revalidates every key.
    pub fresh: bool,
}

pub struct BatchGetItem {
    /// One value, one field — `EntityKey` is an enum, and the wire spells it
    /// as the single string `entity_key`, classified exactly as the path segment is.
    pub key: EntityKey,
    // Private revalidation state, set through revalidate(&previous_lookup).
}

/// Default yields the service default set; Select yields exactly its fields.
pub enum Projection {
    Default,
    Select(FieldSelection),
}

// ---- results ------------------------------------------------------------

pub struct BatchGetEntitiesResponse(pub HashMap<EntityKey, EntityLookup>);

pub enum EntityLookup {
    /// `etag` names the entity's state across projections. It is outside `$select`
    /// and pairs with `BatchGetItem::if_none_match_for`.
    Found { snapshot: Box<EntitySnapshot>, etag: Validator },
    /// Validator matched; the snapshot was not transferred. The `etag` is
    /// still returned — RFC 9110 §15.4.5 — so every result but `NotFound`
    /// carries one and a caller's refresh loop has no special case.
    Unchanged { etag: Validator },
    /// Absent, or outside the caller's visible scope — indistinguishably.
    NotFound,
    /// A source could not answer. Never collapsed into `NotFound`.
    Failed(CanonicalError),
}

/// `global`, `context_tenant` (the Context Tenant owns it) or `ancestor_tenant`
/// (an ancestor of the Context Tenant does). Platform reads see `Global` only.
pub enum Ownership { Global, ContextTenant, AncestorTenant }

/// A `batch_resolve_identities` answer: the stored pair, for active and deleted
/// entities alike. No lifecycle, ownership or validator.
pub struct EntityIdentity {
    pub gts_id: GtsId,
    pub gts_uuid: Uuid,
}

/// Identity, kind, lifecycle and ownership are always present; other fields only when selected.
pub struct EntitySnapshot {
    pub gts_id: GtsId,
    pub gts_uuid: Uuid,
    pub kind: EntityKind,
    pub lifecycle_status: LifecycleStatus,
    /// Relative to the Context Tenant; never an owning tenant identifier.
    pub ownership: Ownership,

    // The rest of the default set.
    pub origin: Option<Origin>,
    pub availability: Option<Availability>,

    // Explicitly selected; absent when not selected or inapplicable.
    /// The authored document, whichever kind it is. `content` and not
    /// `authored`, because this is the same field the write path sends under
    /// that name and one set of bytes should not have two names on one
    /// resource; and one field and not a two-variant enum, because both
    /// variants carried exactly one document and the discriminant only
    /// restated `kind`, which the trailing `~` already gives for free.
    pub content: Option<JsonDocument>,

    /// Type Schemas only; all three absent for an Instance, which has no
    /// derived form. Flat rather than one `effective` group: `resolved_schema`
    /// is bounded at 1 MB while the two trait documents are small, so a group
    /// would make every caller that wants traits pay for the schema — across a
    /// 500-key batch that is the difference between kilobytes and hundreds of
    /// megabytes.
    pub resolved_schema: Option<JsonDocument>,
    pub effective_traits: Option<JsonDocument>,
    pub effective_traits_schema: Option<JsonDocument>,

    /// Admission metadata of the current revision, selected as one group. It
    /// has fields only for a managed Type Schema; absent for an Instance and for
    /// an external entity even when selected, never an empty group.
    pub provenance: Option<Provenance>,
}

pub enum EntityKind { TypeSchema, Instance }

pub enum Origin {
    /// Managed-only write precondition and timestamps.
    Managed { resource_version: u64, created_at: Timestamp, updated_at: Timestamp },
    External { source: GtsId },
}

pub enum LifecycleStatus { Active, Deleted }

pub struct Availability { pub state: AvailabilityState, pub reason: Option<UnavailableReason> }

pub enum AvailabilityState { Available, Unavailable }

/// Opaque. Equality is the only operation; it carries no order.
pub struct Validator(Vec<u8>);

/// How the current revision was admitted. Distinct from `origin`, which says
/// whether the entity is managed or external.
pub struct Provenance {
    /// `true`: an applicable cross-minor compatibility check was deliberately
    /// waived with ADR-0004 `skip_compatibility_check`. `false`: no such waiver —
    /// not a claim that a check ran (a first minor or a major-0 version has none
    /// to run). Derivation and every other admission check apply either way. Safe
    /// multi-minor upgrades inspect every crossed minor.
    pub compatibility_check_skipped: bool,
}

// ---- discovery ----------------------------------------------------------

/// Shared discovery filter; pattern plus depth expresses hierarchy and family.
pub struct EntityFilter {
    pub pattern: Option<GtsIdPattern>,
    pub max_chain_depth: Option<NonZeroU8>,
    pub kind: Option<EntityKind>,
    pub lifecycle: LifecycleFilter,
    pub origin: Option<OriginFilter>,        // Managed | External
    pub availability: Option<AvailabilityState>,
    /// Tenant-only; the platform endpoint accepts only None.
    pub scope: Option<OwnershipScopeFilter>, // Mine | All
}

/// Which lifecycle states a page lists; tombstones only on request.
#[derive(Default)]
pub enum LifecycleFilter { #[default] Active, Deleted, All }

/// Expansion requires a pattern, fixes lifecycle to Active and availability to
/// Available, and is tenant-only; therefore it exposes no lifecycle, availability or scope.
pub struct ExpansionFilter {
    pub pattern: GtsIdPattern,
    pub max_chain_depth: Option<NonZeroU8>,
    pub kind: Option<EntityKind>,
    pub origin: Option<OriginFilter>,
}

pub struct ListEntitiesRequest {
    pub filter: EntityFilter,
    pub projection: Projection,
    pub page: PageRequest,
}

pub struct ListEntitiesResponse { pub items: Vec<EntitySnapshot>, pub next: Option<Cursor> }

/// Deduplicated, unordered, complete, ≤1000; never truncated or cached.
pub struct ConcreteReferenceSet { pub references: Vec<Uuid> }

// ---- write path ---------------------------------------------------------

/// The actual registrant and its own version — never the crate that declares
/// the Rust struct, never the SDK's version. Captured at the call site or by the
/// gear attribute; a shared helper only forwards it. No override.
pub struct PublisherContext { pub name: String, pub version: PublisherVersion /* SemVer */ }

/// `publisher` is request-level: one publisher and one version per request,
/// required on the platform plane (see *Publication ordering*). The tenant-plane
/// trait has its own request types without it.
pub struct RegisterEntitiesRequest {
    pub items: Vec<RegisterItem>,
    pub dry_run: bool,
    pub publisher: PublisherContext,
}

pub struct TenantDeleteEntitiesRequest {
    pub items: Vec<DeleteItem>,
    pub dry_run: bool,
}

/// Platform batch deletion, including one-item requests.
pub struct DeleteEntitiesRequest {
    pub items: Vec<DeleteItem>,
    pub dry_run: bool,
    pub publisher: PublisherContext,
}

/// Both planes accept a canonical GTS Identifier or a Registry Reference UUID.
pub struct DeleteItem {
    pub key: EntityKey,
    /// Required and positive. Absence expresses creation on the write path and
    /// has no delete meaning, so there is no `Option` here.
    pub expected_resource_version: u64,
}

pub enum OwnershipScope { Global, Tenant(TenantId) }

pub struct RegisterItem {
    /// Authoritative for Instances and Type Schemas. A schema's `$id` must equal `gts://<gts_id>`.
    pub gts_id: GtsId,
    pub content: JsonDocument,
    /// Some(v): must remain at v. None: must not exist.
    pub expected_resource_version: Option<u64>,
    /// Per-item ADR-0004 cross-minor waiver only. Requires deployment enablement
    /// and an applicable stable successor; participates in request fingerprint.
    pub skip_compatibility_check: bool,
}

pub enum Operation {
    Registration(RegistrationOperation),
    Deletion(DeletionOperation),
}

/// `register_entities` / `delete_entities` return the operation **as read**:
/// an adapter submits, then calls `get_operation`. The `202`/`200` receipt has
/// no items, and a terminal replay has a terminal status with none, so an
/// operation built from a receipt would report vacuous success. A failed read
/// after an accepted submit carries the `operation_id`; a same-key retry replays.
pub struct RegistrationOperation {
    pub operation_id: Uuid,
    pub status: OperationStatus,
    pub items: Vec<RegistrationItemResult>,
}

pub struct RegistrationItemResult {
    pub gts_id: GtsId,
    pub status: CandidateStatus,
    pub resource_version: Option<u64>,
    pub error: Option<CanonicalError>,
}

pub struct DeletionOperation {
    pub operation_id: Uuid,
    pub status: OperationStatus,
    pub items: Vec<DeletionItemResult>,
}

pub struct DeletionItemResult {
    /// Canonical GTS Identifier, or a Registry Reference in canonical form.
    pub entity_key: EntityKey,
    pub status: CandidateStatus,
    pub resource_version: Option<u64>,
    pub error: Option<CanonicalError>,
}
```

`expand_type_filter` exists only on the tenant trait because it returns references available to its requesting tenant (`cpt-cf-types-registry-fr-type-query-assistance`); platform callers page `list_entities`. Neither trait exposes dependent enumeration; mutation Dry Run replaces it.

##### Platform trait differences

Platform reads see global entities only; the PDP is not substituted. Both planes use `EntitySnapshot`: on the tenant plane `ownership` is `context_tenant` for an entity the Context Tenant owns and `ancestor_tenant` for an ancestor's, while owning tenant is absent from SDK snapshots and appears only in the separate operator purge report defined by ADR-0013. Platform availability is present only when `tenant_id` is supplied; tenant calls default it to the subject tenant.

`cpt-cf-types-registry-fr-registration-authority` and `cpt-cf-adr-platform-plane-auth` separate planes by listener and context type, not path prefix. The same `PlatformTypesRegistryApi` signature supports embedded or remote use without exposing credentials. Callers are authenticated workloads; humans act through jobs.

##### Read results

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-read-result`

A mixed batch accepts canonical GTS Identifiers and `gts_uuid` references as one `EntityKey`, implementing both directions of `cpt-cf-types-registry-fr-id-resolution`. Each key maps to `found`, `unchanged`, `not_found`, or per-key `failed`; ADR-0002 forbids mapping source failure to absence. Duplicate keys collapse — every UUID spelling of one `gts_uuid` is one key, echoed in canonical form — and order is not contractual, so a caller matches results by key after normalizing its own UUID keys.

That gives three read operations with three different completeness contracts:

| Operation | Input | What completeness means | Response |
|---|---|---|---|
| Batch read | exact keys, each with an optional validator | an answer for every key asked | map |
| Discovery | pattern and filters | a page, plus a cursor for the rest | ordered page |
| Query assistance | a type filter | the whole set or a structured failure, never a page | complete reference set |

They remain separate because filters cannot carry per-key validators, page absence is not a key answer, and their failure/completeness rules differ.

Exact reads return deleted entities as deleted/unavailable rather than conflating them with never-issued IDs; discovery excludes them unless `lifecycle_status=deleted|all` asks, and expansion always excludes them. Their `content` and derived documents remain readable because live gear-owned data may still conform under `cpt-cf-types-registry-fr-lifecycle` and `cpt-cf-types-registry-principle-contract-not-object`.

`gts_id`, `gts_uuid`, `kind`, `lifecycle_status` and `ownership` are mandatory on every returned entity, outside `$select` — like the freshness validator below. A projection that names only `content` still identifies the entity, says whether it is a Type Schema or an Instance, carries its status, and says whether it is global — which lets a client cache serve global entities to every authenticated reader (*The client-side cache*) — so a caller selecting documents knows which of them apply and can tell a retired contract from an active one; absence is already `404`/`not_found`.

On a permitted read, a key excluded by visibility or scope is indistinguishable from an absent one. ADR-0009 proposes the same response for a registry `read` denial. Confirmed global-only lookups need no registry decision.

##### Field selection

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-field-projection`

`$select` returns the named fields plus the mandatory `gts_id`, `gts_uuid`, `kind`, `lifecycle_status` and `ownership`. Its document-free default is those, `origin`, `availability` and reason, plus managed `resource_version` and timestamps. Callers may narrow further, for example to `availability` plus the mandatory fields.

**Selectable documents are flat, with one group**, cut by transfer cost rather than by consumer:

| Selectable | Kind | Asked for by |
|---|---|---|
| `content` | either | startup reconciliation |
| `resolved_schema` | Type Schemas | validating data against the type |
| `effective_traits` | Type Schemas | reading trait values without the schema they came from |
| `effective_traits_schema` | Type Schemas | validating those trait values |
| `provenance` — a group, managed only | managed Type Schemas | a caller deciding whether a minor step skipped its compatibility check |

`resolved_schema` is bounded at 1 MB (§3.6) while the two trait documents are small, so an `effective` group would make every caller that wants traits pay for the schema — across a 500-key `batchGet` that is the difference between kilobytes and hundreds of megabytes. The group also bought nothing that flatness does not: per-field selection inside it was already spelled `$select=effective/resolved_schema`, so all the group contributed was a path segment.

`content` is not a group and never was: a schema and an Instance value are both exactly one document, and a two-variant wrapper would only restate `kind`, which the trailing `~` already gives for free.

`provenance` is the admission metadata of the current revision, selected only whole: `$select=provenance`, never a member or a path inside it. It is a group because its members describe one thing — how the revision was admitted — apart from `origin`, which says where the entity comes from. Its one member, `compatibility_check_skipped`, is `true` only when an applicable cross-minor compatibility check was deliberately waived with ADR-0004 `skip_compatibility_check`. `false` says no such waiver happened; it does not say a check ran, since a first minor or a major-0 version has none, and derivation and every other admission check apply either way. A selected `false` is present inside the group, never omitted. The read carries the stored `type_schema_revision.compat_forced`, nothing recomputed. The GTS specification and implementation versions recorded on every revision stay internal audit, not read fields. A group with no applicable member is absent rather than empty or `null`: an Instance has none, and an external Type Schema was not admitted here, so no waiver of this registry's check can apply to it. Names are kind-independent for mixed batches; the three Type Schema documents and `provenance` are absent for an Instance, selected or not.

The freshness validator is mandatory read metadata, outside `$select`: single-read `ETag` or batch result envelope.

Callers selecting effective documents should also select `origin` to see whether platform guarantees apply; the server does not enforce that pairing.

No authored-content digest is selectable: reconciliation selects `content` and compares canonical bytes. Caller/registry `gts-rust` skew may cause a benign false mismatch; submission then terminates `unchanged`.

SDK selection uses field constants and a value projection with `light()`, `with(&[…])`, and `full()`. A type parameter would break object-safe `hub.get::<dyn TypesRegistryApi>()`.

The SDK sends a validator only when the held snapshot covers the requested projection. Inapplicable fields are absent and `kind` identifies which ones apply.

##### Resolution and availability

`POST /entities:batchResolve` accepts GTS IDs and Registry References and returns the stored pair for each distinct key. The pair remains resolvable after deletion. Use a field read for lifecycle status or availability.

Invisible and never-issued references both return `not_found` (ADR-0009). When P1 adds federation, unresolved references walk plugins in order in one batch per plugin without ADR-0007 memoization or circuit breaking.

Availability is also a read and is in the default set. Tenant-plane `tenant_id` defaults to the subject tenant. Naming another calls `tenant-resolver.is_ancestor` with the propagated `SecurityContext`, subject tenant as ancestor, named Context Tenant as descendant, and `BarrierMode::Respect`. A false result, authorization denial, absent tenant or resolver failure rejects the request. This is the platform-authorized relation check required by the PRD, not a registry `read` grant. The platform plane has no default.

Visibility always uses the subject; availability uses the Context Tenant. Mixing them would let an ancestor disclose a descendant's private contracts by naming it.

##### Extension methods

Single and kind-narrowed snapshot reads use `batch_get_entities`. Identity helpers use `batch_resolve_identities`, and `delete_entity` uses `delete_entities`. Helpers live on `…Ext` traits because contract default bodies denote optional methods. The API stays object-safe for `hub.get::<dyn TypesRegistryApi>()`.

Kind narrowing costs no round trip: the kind is the trailing `~` of the identifier, so `get_type_schema` given an Instance identifier fails locally. Callers compare only canonical authored content when deciding whether a definition needs registration; dependency-derived effective content is not part of content equality.

##### The client-side cache

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-sdk-cache`

The P1 SDK cache required by `cpt-cf-types-registry-fr-client-cache` lives in each consumer, not the registry. Server-side and replica caches validate against committed tokens before use. The SDK cache instead makes the explicit bounded-freshness trade below and offers authoritative reads through `fresh` or a zero window.

Each client indexes snapshots by the registry-issued ID/UUID pair (ADR-0001) and representation scope. In P0, global and platform snapshots are shared.
Tenant-owned snapshots are per reader tenant because an owner sees `context_tenant` where a descendant sees `ancestor_tenant`, potentially under the same validator.
Once availability is tenant-relative, selecting `availability` also scopes a snapshot to the Context Tenant, including global entities and platform reads naming one.

Reads, pins, merges and confirmations stay within one scope. A snapshot serves only covered fields and merges fields under the same validator if they fit.
Across scopes, byte-identical compact JSON in the same document field of one entity is stored and charged once. A cold read in one scope leaves other snapshots to expire.
A reply whose validator differs from the condition sent or the reader's resident snapshot invalidates sibling snapshots even when oversized. The reader's snapshot can survive if it already carries the new validator. Callers must likewise reuse a `BatchGetItem::revalidate` lookup only for its original tenant. The SDK checks entity and field coverage.

A fresh global snapshot serves every authenticated context within its representation scope. A cached global entry cannot satisfy the separate check for a different Context Tenant. For a mixed batch requiring a registry `read` decision, send all tenant-owned and unclassified keys together, including cached ones. The SDK may send validators for revalidation. A per-key `not_found` takes precedence over cached data and leaves eligible global hits intact. A request-level error discards all local results for that request. These rules apply to snapshots and identity pairs alike.
A tenant read returning `NotFound` drops that snapshot. For other entities, subjects in the same Context Tenant share representation bytes, but visibility depends on registry-enforced read constraints. A separate LRU holds up to `max_entries` confirmations keyed by entity, subject, subject type, subject tenant and raw token scopes. Include the Context Tenant once the SDK carries it. `NotFound` revokes the affected confirmation and fences pending confirmations for that context. P1 requires a matching authorization context and bounds confirmation reuse by the freshness window, decision expiry and credential expiry. Revalidate when equivalence or lifetime cannot be established. A refused request cannot fall back to a cached answer. Anonymous calls bypass the cache. Use `fresh` to check authorization and visibility at the registry.

Identity pairs are shared across scopes. A bounded identity LRU learns positive pairs from checked reads, resolutions and discovery. Pairs have no expiry and survive mutations because tombstones still resolve. Resolution checks this LRU, then resident snapshots, then `:batchResolve`. Platform resolution requires a fresh snapshot on fallback. For tenant resolution, a pair classified as global by a read or discovery is visible to every authenticated context even from a stale snapshot.
Other pairs require a read or resolution confirmed for the same context within the window. An ownership class known at lookup binds the reply even if its source is evicted. After purge or a logical registry change, recreate the client or restart its consumer.

##### Freshness window

Within the window, reads use the entry; afterward, conditional revalidation must confirm it. Cache terminology follows the PRD NFR: a client observes a mutation when polling or a reconciliation helper returns a terminal successful candidate outcome—not when the POST is merely accepted—when a conditional/fresh read returns a different validator, or when a future invalidation channel delivers it. At that point every local entry for the affected entity is **invalidated** across identifier/UUID keys, projections, visibility contexts, and Context Tenants; a remote mutation not yet observed may produce a stale snapshot within the bounded window but is not described as an invalidated entry accepted as current.

For stable content, ADR-0003 gives `Valid(old) ⊆ Valid(current)`, so stale validation may reject newly valid data but cannot admit newly invalid data.

Major-0 lacks that guarantee under ADR-0015 but uses the same cache: within the window an old unstable schema may accept data the current one rejects.

Availability drives the default because ADR-0010 may change it without entity mutation: a retired contract can appear available inside the window. Sensitive callers use `fresh` or a zero window.

##### Configuration

| Knob | Default | Why this value |
|---|---|---|
| Freshness window | 30 s | Bounds how long a retired contract can be served as available, while letting a hot path serving hundreds of requests a second revalidate a given entity twice a minute rather than on every call. `0` is meaningful and supported |
| `max_size_bytes` | 64 MiB | Compact JSON documents, GTS ID, raw validator and 256 bytes per snapshot. Oversized snapshots are returned without caching. |
| `max_entries` | 16 384 snapshots | Limits per-entry overhead for small snapshots. The store evicts least-recently-used entries to meet both limits. Zero disables snapshot retention. |
| `max_identity_entries` | 16 384 identities | Bounds pairs of a Registry Reference and an identifier (up to 1 KiB). Set to zero to resolve via resident snapshots — a known-global pair whatever the snapshot's freshness, others only from a fresh confirmed one — or the registry. |
| `fresh` on a read | false | Bypasses the window for one call and always asks the registry, conditionally on a covering snapshot's validator. One boolean, and it is what makes the cache safe to leave enabled for a caller that occasionally needs an authoritative verdict |

##### What is not cached

- **`NotFound`.** Registration is followed by a read often enough that caching absence would make a newly admitted entity invisible for the length of the window.
- **`Failed`.** A source that could not answer said nothing about the entity; retaining that as knowledge is the conversion of unavailability into absence that ADR-0002 forbids.
- **A `ConcreteReferenceSet`.** It is not a snapshot, and a validator over it would have to cover the availability inputs of every member.
- **Discovery pages and item snapshots.** Both caches learn their identity pairs. Discovery carries no snapshot validators; it classifies a pair as global, which then resolves for every authenticated reader, and shows other pairs to no read context.
- **An operation resource.** `get_operation` reads progress that changes precisely because it is being polled.

##### Revalidation

Revalidation is demand-driven, with no timer. One batch serves fresh entries locally and sends all expired keys and validators in one conditional `batchGet`; this is the batch poll scheduling required by `cpt-cf-types-registry-fr-client-cache`.

Failed revalidation propagates the error and never extends the window (`cpt-cf-types-registry-principle-fail-closed`).

Successful terminal mutations invalidate every cached projection of each returned identifier/UUID pair. A per-entity generation prevents earlier reads from refilling invalidated entries. Metadata-only publisher confirmation invalidates nothing. Indirect dependants absent from the result retain the normal freshness window; use `fresh` for an authoritative dependent projection.

##### Known ceiling

Metadata duplicates across Context Tenants, byte-identical documents do not: each tenant reading a tenant-owned entity, or from P1 any entity with tenant-relative availability, costs one snapshot slot plus its metadata, its validator and any selected document not byte-identical to one already held in the same field, and its first unconditional read transfers the body, because another tenant's validator does not apply to it. The entry bound turns this into a hit-rate ceiling, not exhaustion. If measured tenant fan-out needs it, a tenant-independent content validator would let a tenant revalidate another's documents without a transfer; that is a protocol change.

##### Verification

`cpt-cf-types-registry-nfr-cache-correctness` is verified by integration tests over a real client and registry:

- a mutation followed by a read inside the window serves the previous snapshot, and the same read after the window serves the new one;
- the same read with `fresh` serves the new one immediately, and with a window of zero every read revalidates and an unchanged result transfers no document;
- a deleted entity is not served as available past the window;
- an expired entry whose revalidation fails is not served at all;
- a terminal `register_entities` or `delete_entities` drops the affected entries, so the next read reflects the mutation with no window elapsing;
- a read that started before that terminal outcome does not refill the entry when it completes;
- a batch read of cached and expired keys issues exactly one conditional `batchGet`, carrying validators only for the expired ones;
- a snapshot never answers a projection it does not cover, and no caller condition is matched for another entity or for a projection its held fields do not cover;
- a validator or snapshot obtained under one subject visibility context or Context Tenant is never presented under another.

##### Inventory and startup reconciliation

- [ ] `p2` - **ID**: `cpt-cf-types-registry-tech-inventory-registration`

Declaring crates call `declare_gts_inventory!()` and use `toolkit_gts::local::*`. Each owning gear lists its crates in `gts_publication(crates = [crate, some_sdk])`; optional `entities` adds configured documents. A listed collector rejects leftover root-macro declarations rather than omitting them. Legacy crates may keep root macros. Linking alone publishes nothing; `types_registry_sdk::publication` owns reconciliation and retries.

The final declaration API has one macro family at `toolkit_gts::{gts_type_schema, gts_instance, gts_instance_raw}`, with the crate-local semantics currently exposed under `toolkit_gts::local`. Each declaring crate supplies its collector; macros never submit to a process-global inventory. P0 T42 promotes this implementation to the root and removes the old global-only implementations, separate `local_gts_*` entry points and `local` macro paths. The two families and dual submission are migration mechanisms, not permanent API choices.

Both hosts bind probes early, then serve system platform/anonymous routes before application preparation; tenant calls return `503` until AuthN and application routes are ready. System providers honor their advertisement opt-out. Configure `grpc_service_owners` to protect embedded application and remote names before registration; unconfigured names retain first-registration ownership until application installers are collected.

After application migrations and registry-client wiring, manifests publish concurrently. Every required declaration must satisfy the publication checks below before any application `init`. A permanent rejection or deadline expiry stops started gears and returns an error for supervisor restart. Plugins bind admitted instances in `init`. Per-gear lifecycle hooks must not wait for remote services. Business bootstrap remains in `serve`; its availability gate is future work (#5547, #5562). Children spawn after parent startup and advertisement; parent publication cannot depend on an unstarted child registry unless a local provider or explicit external endpoint satisfies it.

The barrier simplifies plugin binding but lets one publisher delay all application initialization. [ADR-0005](../../../../docs/arch/toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md) records this change from background publication. Directory registration and business readiness remain independent.

**Stateless services** read the current entities, submit conditional registrations and poll for per-item outcomes. Before publisher ordering, they can skip identical content. Retryable failures retain operation identity while polling; rejection is not success. `cf-gears-example-server publish-gts` publishes the same GTS Type Schemas and Instances as a deployment step without starting gears.

**Stateful services (planned)** use `types-registry-sdk` tables in the service's own database to remember confirmed registrations. A matching receipt for the registry target, publisher/version and a digest of the declared GTS Type Schemas and Instances lets a restart satisfy publication without contacting Types Registry again. New or changed schemas and instances reconcile first; partial or failed admission never records successful publication of the complete set. Replicas coordinate through a fenced lease, and force resync/invalidation handles registry reset, restore or target changes. This journal is separate from the SDK read cache and registry-owned storage; implementation is tracked in [P0 T46–T49](p0/todo.md#phase-10--service-local-publication-journal).

**Publication during migration.** The same ownership rules apply with embedded and remote registries. For example, Event Broker declares `gts_publication(crates = [event_broker_sdk])` and Orders declares `gts_publication(crates = [crate], entities = Self::gts_entities)`. The runtime publishes each gear's manifest before application `init`. Linking a dependency into a consumer process gives that process no authority to publish the dependency's declarations. The [migration matrix](p0/todo.md#current-migration-coverage) tracks remaining legacy consumers.

Registry control-plane/base/configured seeds remain inline in registry `init`; P0 requires every `cfg.entities` dependency to close within that seed set. Until T42 the registry can also seed the process-wide inventory linked into its own binary. This temporary path cannot collect declarations linked only into a remote consumer. The legacy and managed catalogues do not mirror subsequent writes. Full-fleet legacy removal and the real remote AM process proof remain open in T38/T41–T43. T38 also removes the temporary `SystemCapability::legacy_finalize_after_application_init` hook and its runtime dispatcher/call sites with legacy ready mode; ordinary grouped lifecycle hooks remain.

**Publication with publisher ordering (T44/T45).** Platform reconciliation submits equal content too so the registry can confirm the publisher version (§3.2). Content equality alone cannot establish that confirmation. A superseded write must never produce a journal receipt claiming that the older release published its content.

The runtime and `publish-gts` apply the same check to each required identifier. A `succeeded` or `unchanged` item satisfies the requirement. For `failed` with reason `superseded`, the publisher performs a fresh platform read of that identifier after the outcome, bypassing the SDK cache. If the entity is `ACTIVE`, emit a warning and a metric with both versions and continue preparation. Preserve the failed operation result and the newer registry state. This check establishes liveness only. The release must still support the older reader.

Retry transient verification failures within the original deadline by repeating only the read. For a superseded item, a missing or `DELETED` entity fails preparation. Publisher mismatch, other permanent rejections, cancellation and expiry also fail preparation.

**Blocked dependents.** The runtime, `publish-gts` and inline registry seeding inspect all item outcomes before deciding whether startup can proceed. Suppose B depends on A and A fails as `superseded`. Preserve the original operation’s per-item outcomes.

1. Verify A with the fresh read above. If B is itself `superseded`, verify B independently in the same way.
2. If B failed with `blocked_by_dependency`, wait until all its prerequisites are confirmed. Read B afresh, derive its write precondition and submit B with a new idempotency key. Omit A so the worker resolves the dependency against the committed version. Never resubmit a superseded item.
3. Poll the new operation. B needs its own `succeeded`, `unchanged` or freshly verified `superseded` outcome. Repeat in dependency order for further blocked items within the original deadline. Until every required identifier is confirmed, keep application `init` or registry API publication on hold.

Omitting a previously published schema or instance does not delete it.

##### Deployment preparation

Application `init` starts only after its prerequisites are confirmed: the required DB schema
is available and every declared GTS Type Schema and Instance satisfies the publication checks above. Either the runtime
or a deployment Job may prepare these prerequisites. Gears use the same declarations and
`init` contract in both cases; their own business readiness remains separate.

Today, the runtime runs migrations and publication reconciliation even after a successful Job.
The planned deployment-managed mode replaces those writes with startup verification; it is
not implemented yet.

These prerequisites can be prepared before rollout using the existing commands:

```text
Registry and DB available → migrate → publish-gts → Roll out application pods
```

- `migrate` runs `pre_init` and DB migrations, then exits.
- `publish-gts --registry <url> --timeout 2m` (humantime such as `30s`, `2m`, `10m`; default `2m`; at most `10m`: a larger value is rejected before publication starts) publishes the linked gears’ GTS Type Schemas and Instances
  without running their lifecycle, under one absolute job deadline passed to every publisher.
  SDK retries do not renew it. It requires a platform credential and exits unsuccessfully
  on failed preparation or timeout. A `202` receipt alone never satisfies the publication checks.
- Startup has a 120-second publication budget; a configured `gears.<gear>.config.gts_publication.timeout` replaces it, longer or shorter. An absolute deployment deadline replaces the budget and a configured timeout caps it, so publication ends at the earlier of the two. Failed preparation stops started gears and returns an error without initializing applications, allowing supervisor restart.
- Job and pods use the same image, publication validation and per-publisher transport settings. `--registry` replaces only the endpoint; required TLS is checked before wiring.
- Timeout/cancellation reports retain errors and pending details; fallback manifest IDs are explicitly unconfirmed.

**Helm:** a `pre-install,pre-upgrade` Job can run these commands sequentially. Registry, DB
and job configuration/credentials must already be available. A registry created as a regular
resource of the same release is unavailable to its first `pre-install` hook: use a separate
platform release or retain runtime bootstrap for the embedded composition. A `post-install`
publication hook with `--wait` creates a cycle if pod readiness depends on that publication.
See [Helm hook ordering](https://docs.helm.sh/docs/topics/charts_hooks/).

During upgrade, old pods still run while the job prepares the new release. DB and GTS changes
must support both versions during rollout. Hook failure or Helm rollback does not undo completed
migrations or partial GTS admission. Ordinary startup has the same risk: migrations precede publication.
Use retryable preparation and expand/contract migrations compatible with old and new pods.

**Planned deployment-managed mode (not implemented):** the job owns migrations and publication;
pods verify the required DB schema and GTS state before application `init`, without performing
those writes or silently falling back to them. Verification must match the running image and
effective configuration; a flag that merely skips publication is insufficient. Read-only
registry verification can establish this contract without a durable publication journal.

##### `publisher_name`

`publisher_name` is the actual registrant, taken from `publisher.name` on first claim and fixed thereafter; another publisher gets `publisher_mismatch`. Together with `publisher_version` it forms the stamp (§3.2). Types Registry publishes its own types, seeds and configured entities under its own name/version. GTS namespaces never imply an owner.

`publisher_name` is attribution, not authorization or visibility, until workload policy binds it to identity. It is required globally, unused for tenant-owned entities and absent externally. Publisher name/version remain absent from reads and SDK snapshots until workload policy binds them to identity; the `ownership` field does not carry them.

##### Platform identifiers and the lint

Repository-declared `gts.cf.*` Type Schemas and Instances must be major-only, enforced by a new `cargo-gears` `DE09xx` architecture lint over macro literals. ADR-0004 deliberately keeps this house style out of registry admission. API-submitted `gts.cf.*` identifiers therefore follow ordinary policy, whose vendor and tenant-ownership parameters say nothing about versions.

#### Registry Source Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-types-registry-interface-source-plugin`

- **Contracts**: `cpt-cf-types-registry-contract-toolkit-plugins`
- **Technology**: ToolKit plugin trait resolved through the scoped ClientHub
- **Location**: to be published as a versioned SDK crate alongside the consumer SDK

Although P1 plugins are in-process, this contract is remote-ready: batched calls, absolute deadlines, and `SOURCE_UNAVAILABLE` distinct from `NOT_FOUND`. Moving a plugin out of process changes only transport and deployment.

##### The trait

The contract is total: both operations are mandatory across the whole claimed identifier space, nothing in it is optional, and implementing this trait is therefore the whole obligation — there is nothing to declare at registration. Kind-dependent requirements, such as the effective artifacts a `Found` Type Schema result must carry when requested, follow from each identifier's trailing `~` and are enforced on every response as `INVALID_SOURCE_RESPONSE`; behavioral ones are covered by conformance tests. A source holding no entity of one kind in its space answers `NotFound` for it, exactly as for any other absent identifier. Tenant enablement travels with the entity result rather than through a race-prone second call.

`TenantEnablement` is a state-only input and carries no source reason or expiry. The Availability Evaluator maps `NotInitialized` and `Disabled` to platform-owned reasons; a source with time-based policy returns the state effective at call time, and any state change changes its token for that `(entity, tenant)`.

Plugin conformance tests verify effective artifacts semantically, not only their presence and stability: `$ref` inlining, `allOf` composition along the `$id` chain, RFC 7396 JSON Merge Patch for trait values, and declared-default materialization before completeness checking must match GTS. Types Registry still treats returned external content as source authority and does not recompute these artifacts on the live read path.

The object-safe scoped-ClientHub trait reuses consumer SDK models where semantics match. The Federation Router validates identifier integrity, derived reference equality, claim conformance, kind, and the presence of `external_revision` before exposure. Shared operation names remain `batch_get_entities` and `list_entities`; source-specific shapes use `SourceLookup`, `SourceQuery`, and `SourcePage`.

Federation is available on both planes, so invocation carries a plane-neutral wrapper over the already-authenticated caller context. It does not convert a platform workload into a tenant subject; `SourceCall.tenant_id` independently names the optional Context Tenant for availability.

ADR-0011 permits no plugin writes, operation polling, or dependency-impact lookup, and no advisory answers. Type-filter expansion is SDK composition over registry discovery, which pages sources and applies platform availability; the 1000-reference limit belongs to the SDK helper (§3.6).

```rust
#[async_trait]
pub trait RegistrySourcePlugin: Send + Sync {
    /// Batched forward/reverse resolution, at most one call per plugin.
    /// Revisions are untrusted conditional tokens. Deleted entities are Found
    /// with Deleted lifecycle under either key kind.
    async fn batch_get_entities(
        &self,
        ctx: SourceSecurityContext<'_>,
        call: &SourceCall,
        keys: Vec<(EntityKey, Option<SourceRevision>)>,
    ) -> Result<HashMap<EntityKey, SourceLookup>, SourceError>;

    /// Complete candidate feed: over-returning is allowed; false negatives are not.
    async fn list_entities(
        &self,
        ctx: SourceSecurityContext<'_>,
        call: &SourceCall,
        query: SourceQuery,
    ) -> Result<SourcePage, SourceError>;

}
```

##### Models

```rust
// ---- what every call carries --------------------------------------------

pub enum SourceSecurityContext<'a> {
    Tenant(&'a SecurityContext),
    Platform(&'a PlatformSecurityContext),
}

pub struct SourceCall {
    /// Context Tenant; None means no tenant-specific verdict.
    pub tenant_id: Option<TenantId>,
    /// Absolute deadline, never a per-hop restarted budget.
    pub deadline: Timestamp,
    /// The documents the caller selected.
    pub projection: SourceProjection,
}

/// Only documents are selectable; the three Type Schema documents are ignored
/// for an Instance, which has no derived form. Missing a requested applicable
/// document is INVALID_SOURCE_RESPONSE; extra documents are dropped.
pub struct SourceProjection {
    pub content: bool,
    pub resolved_schema: bool,
    pub effective_traits: bool,
    pub effective_traits_schema: bool,
}

// ---- results ------------------------------------------------------------

pub enum SourceLookup {
    Found(Box<SourceEntity>),
    /// Token still covers every source-owned field for this (entity, tenant).
    /// No document is transferred; metadata is, so visibility and availability
    /// still run before `unchanged`.
    Unchanged(SourceMetadata),
    /// Definitively absent in this source; inability to answer is SourceError.
    NotFound,
}

/// Mandatory on `Found` and `Unchanged`, for filtering and validation.
pub struct SourceMetadata {
    pub gts_id: GtsId,
    /// Must agree with the trailing `~` of `gts_id`; disagreement is
    /// INVALID_SOURCE_RESPONSE. No claim declares which kinds a source serves.
    pub kind: EntityKind,
    /// Registry applies authoritative descendant visibility. Unknown or absent
    /// ownership is INVALID_SOURCE_RESPONSE.
    pub ownership: OwnershipScope,
    /// P1 is two-valued. Source-local deprecation reports Active; Deleted is
    /// terminal and still resolvable (`cpt-cf-types-registry-fr-lifecycle`).
    pub lifecycle: LifecycleStatus,
    /// Present exactly when `SourceCall::tenant_id` was.
    pub tenant_enablement: Option<TenantEnablement>,
    /// Changes whenever a source-owned field changes: canonical content,
    /// effective artifacts, lifecycle, ownership or tenant enablement.
    /// Platform-owned availability and visibility are separate validator
    /// inputs. Conditional reads compare it in the plugin, not here.
    pub revision: SourceRevision,
}

pub struct SourceEntity {
    pub metadata: SourceMetadata,

    // Selected by SourceProjection; the Type Schema documents are always
    // absent for an Instance.
    pub content: Option<JsonDocument>,
    pub resolved_schema: Option<JsonDocument>,
    pub effective_traits: Option<JsonDocument>,
    pub effective_traits_schema: Option<JsonDocument>,
}

pub enum TenantEnablement {
    NotInitialized,
    Enabled,
    Disabled,
}

/// Opaque source token carried verbatim in the bounded validator.
pub struct SourceRevision(String);
pub const MAX_SOURCE_REVISION_LEN: usize = 256;

// ---- discovery ----------------------------------------------------------

pub struct SourceQuery {
    pub pattern: GtsIdPattern,
    pub kind: Option<EntityKind>,
    pub cursor: Option<SourceCursor>,
    /// Page hint: more is allowed; fewer requires a continuation cursor.
    pub limit: u32,
}

pub struct SourcePage { pub items: Vec<SourceEntity>, pub next: Option<SourceCursor> }

/// Opaque and capped because federation cursors carry it verbatim.
pub struct SourceCursor(String);
pub const MAX_SOURCE_CURSOR_LEN: usize = 4096;

// ---- failures -----------------------------------------------------------

/// Call-level failure, mapped to affected owned keys only.
pub enum SourceError {
    /// Maps to fail-closed SOURCE_UNAVAILABLE, never absence.
    Unavailable,
    DeadlineExceeded,
    /// Minted by obsolete source state.
    CursorExpired,
    /// Registry request defect, not source unavailability.
    InvalidRequest(String),
}
```

`list_entities` returns a candidate feed: over-returning is expected, and the registry wraps opaque `SourceCursor` state in its routing-generation-bound cursor.

`SourceQuery` omits platform-owned predicates: availability, descendant scope, origin, and derivation depth are applied by the registry. Nothing about the contract is negotiated per call or declared at registration: its version is the version of the SDK crate the plugin compiles against. `INVALID_SOURCE_RESPONSE` is a registry verdict and therefore is not a `SourceError`.

##### What the plugin does not decide

The plugin supplies lifecycle, owner, and source-owned per-tenant enablement; Types Registry composes availability and its reason. ADR-0002 forbids persisting enablement, so the source token covers it. A plugin may narrow tenant-owned visibility only. Global entries have uniform visibility across authenticated subjects. The plugin must return ownership for the authoritative platform check.

It supplies neither `resource_version`—there is no external write precondition—nor per-level compatibility classification, because the platform enforces no external compatibility mode.

##### Conditional reads put three obligations on the plugin

As detailed in *What a validator is made of*, the plugin must:

- treat the presented token as unauthenticated, untrusted input;
- respect the `external_revision` length cap;
- scope tokens to `(entity, tenant)` and change them for every exposed change, including tenant enablement. Sources unable to do so must always return `Found`, never `Unchanged`.

##### Federation observability

*Observability of a fail-closed federated control plane is PRD open question 2.*

### 3.4 Internal Dependencies

Every internal dependency sits on a read or write path rather than on startup. `cpt-cf-types-registry-constraint-boot-path` forbids Types Registry from waiting for any registrant, and `cpt-cf-types-registry-constraint-tenant-hierarchy` puts the tenant ancestor chain inside the 10 ms lookup budget.

| Dependency Gear | Interface Used | Purpose |
|---|---|---|
| `tenant-resolver` | SDK client | Full chains for visibility, admission and availability use `BarrierMode::Ignore`. The tenant-plane `is_ancestor` check uses `BarrierMode::Respect` (§2.2). Chains are cached independently per tenant and their versions occupy their respective validator fields |
| `api-gateway` | Axum router registration | Hosts the authenticated tenant-plane REST surface of §3.3 |
| Registry Source Plugins | ToolKit scoped ClientHub | Live delegation to External Registry Sources. Read-only with respect to Types Registry state under ADR-0011, and compiled into the same binary in P1 |

Consuming gears depend on Types Registry the same way, through `cpt-cf-types-registry-interface-sdk` over the typed ClientHub. No ordinary gear reaches a Registry Source Plugin directly.

**Dependency Rules** (per project conventions):
- No circular dependencies
- Always use sdk modules for inter-gear communication
- No cross-category sideways deps except through contracts
- Only integration/adapter gears talk to external systems
- Propagate the plane-appropriate authenticated context across every in-process call: `SecurityContext` on the tenant plane and `PlatformSecurityContext` on the platform plane; the source-plugin wrapper preserves that distinction

### 3.5 External Dependencies

#### GTS implementation

- **Contract**: `cpt-cf-types-registry-contract-gts-rust`

`gts-rust` supplies parsing, canonicalization, chain derivation, pattern matching and coverage, reference extraction, schema resolution and trait merging, content-model classification, compatibility, and casting. `cpt-cf-types-registry-constraint-gts-implementation` forbids local substitutes. §4 lists the eight required capabilities; every admitted revision records reported specification and implementation versions for future semantic reinterpretation (ADR-0003).

#### Platform AuthN/AuthZ

- **Contract**: `cpt-cf-types-registry-contract-platform-auth`

`SecurityContext` and `PlatformSecurityContext` carry the plane and the requesting subject. The tenant PDP checks `create` against each new identifier and evaluates `update` and `delete` once per applicable batch (§3.2). Tenant reads use ownership constraints without a resource property (*Read authorization*). Platform-plane reads apply the global ownership predicate instead. For a tenant read naming another Context Tenant, the authorized `tenant-resolver.is_ancestor` call proves the subject→context relation described in §3.3. Confirmed global-only lookups skip the registry `read` decision. A registry `read` denial stops tenant access and maps to missing keys under the proposed ADR-0009 exception. Explicit `list` and write denials return `403`. Every path fails closed on absence or infrastructure failure — the Context Tenant relation check included — and refuses a returned constraint the registry cannot enforce.

#### ToolKit plugin architecture

- **Contract**: `cpt-cf-types-registry-contract-toolkit-plugins`

Registry Source Plugins are registered as well-known GTS Instances and resolved through the scoped ClientHub. The federation contract they implement is §3.3, *Registry Source Plugin contract*.

#### Platform database

The single authoritative store of §3.7, served by many pods, on SQLite, PostgreSQL, or MySQL. Durable dispatch uses the `toolkit-db` outbox with the `types_registry__outbox` table prefix, unconditionally supported and behind no feature gate (SPEC §4). `cpt-cf-types-registry-constraint-multi-backend` governs how portability is preserved across the three backends.

#### External Registry Sources

Vendor registries outside the platform ownership boundary. Types Registry never contacts one directly: every interaction is delegated through the owning Registry Source Plugin, and nothing about an external entity is persisted. The managed–external boundary is closed in both directions under ADR-0011, so no external system appears on a managed read or write path.

### 3.6 Interactions & Sequences

#### Batch admission

- [ ] `p2` - **ID**: `cpt-cf-types-registry-seq-batch-admission`

**Use cases**: `cpt-cf-types-registry-usecase-register-type-schema`, `cpt-cf-types-registry-usecase-validate-type-evolution`

**Actors**: `cpt-cf-types-registry-actor-platform-gear`, `cpt-cf-types-registry-actor-gears-developer`, `cpt-cf-types-registry-actor-tenant-admin`, `cpt-cf-types-registry-actor-ci-pipeline`

```mermaid
sequenceDiagram
    participant C as Client
    participant A as Types Registry API
    participant D as Database
    participant O as toolkit-db outbox
    participant W as Admission worker
    participant G as gts-rust
    participant Z as Platform PDP

    C->>A: Batch-get exact GTS IDs
    opt tenant plane
        A->>D: Check for confirmed global keys
        opt any key tenant-owned or unresolved
            A->>Z: read once for the request
            Z-->>A: Constrained permit or refusal
            break required decision unavailable
                A-->>C: Fail the whole request (503)
            end
            Note over A: Proposed ADR-0009 exception: denied read yields missing tenant keys.<br/>Write authorization is independent.
        end
    end
    A->>D: Read identity + current projections under visibility rules
    A-->>C: Current authored content + resource_version
    C->>C: Attach per-item preconditions, retaining equal documents for publisher ordering
    break no submission required before publisher ordering
        C->>C: Report UpToDate
    end
    C->>A: Register remaining batch + idempotency key
    A->>A: Envelope, canonical identifiers, registration policy
    alt tenant plane
        loop each declared creation
            A->>Z: create with canonical gts_id
            Z-->>A: Deny or return constraints including exact gts_id
        end
        opt any revisions
            A->>Z: update once for the requesting tenant
            Z-->>A: Deny or return ownership constraints
        end
        A->>A: Validate requested equalities and enforce scopes on declared values
        break any required decision fails
            A-->>C: Reject entire batch before lookup
        end
    else platform plane
        A->>A: PlatformIdentity only, AuthZ-exempt by platform-plane auth
    end
    Note over A,Z: Policy precedes the PDP and both precede any<br/>existence lookup, so denial cannot probe the namespace
    A->>G: Canonicalize authored content
    A->>D: Insert operation (carrying the key) and candidate rows
    A->>O: Enqueue operation UUID in the same transaction
    A-->>C: 202 Accepted + operation UUID
    O->>W: Leased at-least-once delivery
    W->>D: Load candidates, dependency owners and lifecycle states
    W->>W: Check target visibility and availability for each candidate owner
    W->>D: Load eligible targets, current projections, reverse dependents
    W->>G: Resolve and validate admission units
    W->>D: Enforce authorized values in each idempotent commit
    W-->>O: Ok / Retry / Reject
    C->>A: Poll operation UUID
    A->>D: Read operation and per-GTS-ID outcomes
    A-->>C: Progress or terminal result
    opt platform publication with superseded items
        C->>A: Fresh batch read of superseded identifiers
        A-->>C: Current lifecycle or lookup failure
        C->>C: Require ACTIVE for each superseded item
        opt dependents blocked by verified items
            C->>C: Reconcile blocked dependents separately and check each outcome
        end
    end
```

**Description**: Before publisher ordering, a batch read can establish that no submission is needed. With publisher ordering, the platform submits equal content as well. A fresh liveness check can satisfy startup without changing a `superseded` outcome.

#### Federated resolution

- [ ] `p2` - **ID**: `cpt-cf-types-registry-seq-federated-resolution`

**Use cases**: `cpt-cf-types-registry-usecase-use-externally-managed-entity`

**Actors**: `cpt-cf-types-registry-actor-domain-gear`, `cpt-cf-types-registry-actor-platform-gear`, `cpt-cf-types-registry-actor-registry-source-plugin`

```mermaid
sequenceDiagram
    participant C as Client (SDK)
    participant A as Types Registry read path
    participant G as gts-rust
    participant D as Database
    participant T as tenant-resolver
    participant R as Federation router
    participant P as Registry Source Plugin
    participant Z as Platform PDP

    C->>A: batch_get_entities(keys, $select, per-key validators)
    A->>G: Canonicalize, derive gts_uuid for every GTS Identifier key
    opt tenant plane with a different Context Tenant
        A->>T: is_ancestor(subject, context) with Respect
        break relation denied, false or unresolved
            A-->>C: Refuse the request
        end
    end
    A->>D: Classify managed keys by stored ownership
    opt keys not held locally
        A->>R: Unresolved keys
        alt key is a GTS Identifier
            R->>R: Match its first segment against active Source Claims
            Note over R: At most one owning claim.<br/>No match is authoritative NOT_FOUND
        else key is a gts_uuid
            R->>R: Order plugins by (priority, plugin Instance identifier)
            Note over R: A reference encodes no source, so the chain is walked<br/>until one answers or all answer NOT_FOUND
        end
        R->>P: One batch call per plugin, never one per key
        P-->>R: Selected documents, ownership scope,<br/>lifecycle, tenant enablement, external_revision
        R->>G: Derive gts_uuid from the returned identifier
        R->>R: Validate reference equality, claim conformance, kind against<br/>trailing `~`, ownership scope, external_revision present
        alt SOURCE_UNAVAILABLE or INVALID_SOURCE_RESPONSE
            R-->>A: Failure bound to that key alone
            Note over R,A: Never converted into not_found
        else
            R-->>A: Live result, nothing persisted
        end
    end
    opt tenant plane
        opt any tenant-owned or unresolved key
            A->>Z: read once for the request
            Z-->>A: Constrained permit or refusal
            break required decision unavailable
                A-->>C: Fail the entire request (503)
            end
            Note over A: Proposed ADR-0009 exception: on read denial skip tenant access,<br/>retain global hits and report denied and unresolved keys as missing
        end
        A->>T: Subject ancestor chain (Ignore)
    end
    opt separate Context Tenant chain required
        A->>T: Context Tenant ancestor chain (Ignore)
    end
    A->>D: Read global rows and any permitted tenant rows under visibility constraints
    A->>A: Apply the same rules to verified external replies
    Note over A,D: Subject chain for visibility, Context Tenant for availability.<br/>Platform reads require global ownership.
    A-->>C: found (with etag) / unchanged / not_found / failed per key
```

**Description**: Managed-first resolution keeps the 10 ms local budget free of plugin latency. Unresolved identifiers select one first-segment claim; source-less references walk plugins in order. Platform validation precedes exposure, and source failure affects only its key.

#### Type filter expansion

- [ ] `p2` - **ID**: `cpt-cf-types-registry-seq-type-filter-expansion`

**Use cases**: `cpt-cf-types-registry-usecase-resolve-type-filter`

**Actors**: `cpt-cf-types-registry-actor-domain-gear`

```mermaid
sequenceDiagram
    participant DG as Domain gear
    participant S as Types Registry SDK
    participant A as Types Registry read path
    participant G as gts-rust
    participant D as Database
    participant R as Federation router
    participant P as Registry Source Plugin
    participant Z as Platform PDP

    DG->>S: expand_type_filter(pattern, depth, kind, origin)
    loop until next_cursor is absent
        S->>A: GET /entities, $select=gts_uuid, lifecycle_status=active, availability=available, cursor
        opt tenant plane
            A->>Z: list, registry metatype, constraints required
            Z-->>A: Deny, or constraints over ownership_scope / owner_tenant_id
            break decision denied or unavailable
                A-->>S: Fail the page (403 or 503)
                S-->>DG: Fail expansion and discard accumulated results
            end
        end
        A->>G: Parse the pattern
        A->>D: Segment joins, visibility, read constraints and availability<br/>in one statement, before the page limit
        Note over A,D: Managed matching is exact in SQL,<br/>differentially tested against the GTS matcher
        opt managed rows exhausted and a claim intersects the pattern
            A->>R: Continue source-major, next plugin in priority order
            R->>P: list_entities(pattern, source cursor, projection)
            P-->>R: Bounded page, next source cursor, explicit exhaustion
            R->>R: Validate and re-filter under platform semantics,<br/>visibility and read constraints
        end
        break a selected source cannot establish its contribution
            A-->>S: Source failure and no page at all
            S-->>DG: Failure; accumulated prefix discarded
        end
        break distinct identifiers share a UUID within the page
            A-->>S: Identity collision, no page
            S-->>DG: Identity collision, prefix discarded
        end
        A-->>S: Page + cursor binding query, routing generation,<br/>current source, source cursor
        S->>S: For each known UUID, compare the incoming and stored GTS identifiers
        break same UUID with a different identifier
            S-->>DG: Identity collision, prefix discarded
        end
        S->>S: Accumulate new pairs and skip identical repeats
        break more than 1000 distinct references
            S-->>DG: QUERY_EXPANSION_LIMIT_EXCEEDED; prefix discarded
        end
    end
    S-->>DG: ConcreteReferenceSet
    DG->>DG: Apply as a chunked gts_uuid set against its own storage
```

**Description**: The SDK accumulates a paged, traversal-consistent rather than instant-atomic set (`cpt-cf-types-registry-fr-type-query-assistance`, ADR-0001). The SDK counts distinct references; the server keeps no expansion count. Overflow or any page failure aborts the call rather than returning an incomplete query constraint.

### 3.7 Database schemas & tables

- [ ] `p1` - **ID**: `cpt-cf-types-registry-db-requirements`

**Location**: [database.sql](./database.sql)

The P1 reference schema is a PostgreSQL document, not a migration; backend migrations map identity, UUID, binary, timestamp, and binary-collation types to the SQLite, PostgreSQL, and MySQL representation. It holds 11 tables and 5 indexes and stores nothing about an Externally Managed Entity. ToolKit outbox tables are created by outbox migrations and are deliberately not duplicated there.

| Table | Holds |
|---|---|
| `version_family` | Family key bound to one ownership scope; the single ownership authority |
| `operation` | Request identity and client-visible workflow state as one record |
| `operation_item` | One durable candidate and public result per exact GTS Identifier |
| `entity` | The logical registry entity, and the tombstone of a deleted identifier |
| `type_schema_revision` | Immutable admission snapshot of an authored Type Schema |
| `instance_revision` | Immutable admission snapshot of one registered Instance value |
| `type_schema` | Current Type Schema state: artifacts resolved against dependencies current now |
| `instance` | Current Instance state: the current-revision pointer, with no derived artifact to hold |
| `dependency` | The single direct dependency relation between Managed Entities |
| `coordination_state` | `entity_write_order` serializes entity-state commits; `routing` carries the federation generation and advances last |
| `source_claim` | Active claims and permanent retired reservations |

`database.sql` is the normative physical-schema target except for the explicitly identified platform-principal alignment prerequisite below; implementation must update that file before treating the schema as ready. The inventory above supplies table purpose without duplicating its blocks. The federation migration must seed the `routing` row of `coordination_state` before any claim mutation; a schema alone does not create the row a writer must advance.

#### Persistence alignment

The reference schema supports the write protocol without reading revision history on the normal reconciliation path:

| Protocol need | Authoritative storage |
|---|---|
| Immutable scoped request key and fingerprint, plus asynchronous progress | `operation`, with `UNIQUE (idempotency_scope_hash, idempotency_key)`; per-candidate results live only in `operation_item` |
| Per-GTS-ID authored candidate, optimistic precondition, result, and diagnostics | `operation_item`, whose `kind` and `dry_run` copies constrain nullable result fields for registration, deletion, and Dry Run |
| Logical-entity compare-and-swap token | `entity.resource_version` |
| Exact current Type Schema read, including the authored document and the resolved/effective artifacts | `entity` joined to `type_schema`, and through it to `type_schema_revision` on `(entity_id, revision_no)` for the authored document |
| Exact current Instance read | `entity` joined to `instance`, and through it to `instance_revision` on `(entity_id, revision_no)` for the canonical value |
| Immutable audit and compatibility baseline | `type_schema_revision`, `instance_revision` |
| Reverse impact set for target-schema update checks | recursive CTE over `dependency`, reverse index `(to_entity_id, from_entity_id)` |
| Single owner for every version family under concurrent first admission | unique `version_family.family_key` plus locked ownership check |
| Kind exclusivity | the same locked read, over `entity.gts_id` of any one family member through `idx_tr_entity_family` |
| Per-major shape, and contiguity of a candidate minor | keyed lookups on `uq_tr_entity_gts_id` for `vM~`, `vM.0~`, and `vM.(n-1)~`; no column stores any of them, and the last is re-asked inside the commit transaction |
| A waived cross-minor compatibility check | `type_schema_revision.compat_forced`, the one fact of ADR-0004's profile that is not derivable |
| Publication order per entity | `entity.publisher_name` + `entity.publisher_version` (canonical SemVer text, compared in the domain by SemVer precedence under the `entity_write_order` claim, never by string order); the request's publisher on `operation.publisher_name` / `operation.publisher_version`, read back by the worker; a superseded candidate's versions in its `error_payload` context |
| Durable at-least-once dispatch and multi-pod lease | ToolKit outbox tables, linked by an operation-UUID-only message |

Update commit compares `entity.resource_version` with `expected_resource_version` and increments it atomically with revision insertion, current-state and dependency updates, dependant refreshes, and item completion. Those dependant refreshes change effective artifacts and fingerprints without advancing the dependants' `resource_version`. Create requires unique canonical identifier and absent precondition; deletion requires a positive version. Database checks constrain result-field combinations, but cannot prove cross-table meaning. The application transaction therefore enforces that a revision row exists only for a non-Dry-Run `succeeded` registration item, belongs to that item, and matches its reported revision. The `instance` current pointer needs no such rule, because it carries no second reference to reconcile with the pointed `instance_revision`. Repository-specific code implements these invariants, compare-and-swap, and lock ordering consistently across SQLite, PostgreSQL, and MySQL.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-types-registry-topology-single-installation`

Types Registry scales as identical replicas over one authoritative database per installation (`cpt-cf-types-registry-constraint-single-installation`). §3.2 components are internal modules; replica caches are derived and token-validated.

Each replica exposes tenant REST on the authenticated business listener and workload-authenticated platform REST on a separate listener (`cpt-cf-adr-platform-plane-auth`: service-account token initially, mTLS SPIFFE later). Listener separation makes `cpt-cf-types-registry-fr-registration-authority` structural.

The leased ToolKit outbox gives multi-pod exclusion without leader election. Database-only authority makes each committed mutation visible on every replica's first post-commit read (`cpt-cf-types-registry-nfr-multi-pod-correctness`).

Standalone registry deployments require **at least two replicas with a disruption budget** (`cpt-cf-types-registry-constraint-boot-path`); replicas share the database. Consumers need a reachable registry to become ready, and in-memory SDK caches fail closed after their freshness window, so offline restart is unsupported.

Publication ordering (§3.2) binds only replicas that run it. A rollout that introduces it, or any later change to its semantics, upgrades and drains every replica writing to the database before it takes effect; rolling the registry back below that release is not supported.

#### Gear configuration

- [ ] `p1` - **ID**: `cpt-cf-types-registry-tech-deployment-config`

Two capability switches, one retention window, one registration policy, five input bounds, and the discovery page size with its maximum are per-deployment rather than per-request, and they live in the gear's typed configuration at the ToolKit path `gears.<name>.config`, the gear's registered name being `types-registry`:

```yaml
gears:
  types-registry:
    config:
      allow_compatibility_force: false   # ADR-0004
      allow_purge: false                 # ADR-0013
      operation_retention: 30d           # §3.2, Operation retention
      limits:                            # §3.2, Bounded inputs
        authored_document: 256KB
        resolved_document: 1MB
        resolution_closure: 64
        batch_candidates: 100
        activation_write_set: 512
        page_size_default: 50            # §3.3, discovery page size
        page_size_max: 100               # §3.3, largest `limit`; at most 100
      registration_policy:               # §3.2, Registration policy
        "gts.acme.*":                     # onboard one vendor
          allowed_vendors: [acme]
          tenant_ownable: true
        "gts.cf.core.rg.group.v1~*":       # open one platform type to it
          allowed_vendors: [acme]
          tenant_ownable: true
        "gts.cf.toolkit.authz.permission.v1~*":   # its gear's own permissions
          allowed_vendors: [acme]
        "gts.cf.toolkit.plugins.plugin.v1~*":     # and its own plugins
          allowed_vendors: [acme]
```

`ctx.config_or_default()` makes absent configuration and `config: {}` equivalent to these defaults; stock deployments start with `skip_compatibility_check` requests and purge disabled.

| Value | Type | Default | Governs |
|---|---|---|---|
| `allow_compatibility_force` | bool | `false` | Enables candidate `skip_compatibility_check`. When disabled, real and Dry Run requests receive a deployment-configuration refusal rather than silent ignore |
| `allow_purge` | bool | `false` | Whether the operator purge-job entry point exists in this deployment. Where false the job refuses execution before scanning |
| `operation_retention` | duration | `30d` | How long a terminal, unpinned operation is kept before the sweep may remove it |
| `limits.*` | size or count | §3.2 | Besides the page size below, the five server-owned bounds of §3.2, *Bounded inputs*, which records what each default is derived from |
| `limits.page_size_default`, `limits.page_size_max` | count | `50`, `100` | The discovery page size applied when a request names no `limit`, and the largest `limit` accepted (§3.3). The default is not a bound; the maximum bounds each request's `limit` and may not exceed 100. Both must be positive and the default may not exceed the maximum, or startup fails |
| `registration_policy` | map of GTS pattern to `allowed_vendors` and `tenant_ownable` | empty | Opens otherwise closed regions (§3.2). Invalid patterns or parameters fail startup. `allowed_vendors: ["*"]` admits every vendor; omitted parameters inherit by the per-parameter resolution rule. Operators document effective values; refusals name region and parameter |

Limits change request admissibility, so Dry Run is relative to both installation state and configuration (`cpt-cf-types-registry-constraint-single-installation`). A refusal names the bound and configured value.

On `MySQL`, operators must configure `@@SESSION.cte_max_recursion_depth >= limits.activation_write_set` on every pooled connection to guarantee support for the full configured application bound. Configure the global or persisted value before Types Registry opens its pool, then verify the session value. Types Registry neither assumes the vendor default nor changes this database-owned guard. MySQL checks the limit while a recursive CTE runs, not when it receives the application bound: a traversal that finishes earlier still succeeds. If the database stops a traversal at its own recursion limit, the error follows the ordinary storage-error path: the transaction rolls back, the database error is logged, and the caller receives only an opaque internal error. It is never recorded as `activation_write_set_exceeded`, because the interrupted query did not establish the size of the impact set.

Configuration is read at process start and requires restart to change. Disabled controls are explicit:

- purge has no gear-facing route or OpenAPI operation in any configuration; when disabled, its operator-job entry point refuses execution before scanning;
- `skip_compatibility_check` is rejected with a deployment-configuration reason, including on Dry Run;
- registration policy refusal names the region and parameter. The full policy is not exposed on the tenant plane because it discloses served vendors.

Acceptance checks `allow_compatibility_force` and stores the waiver request. Each worker pass, including retries and revalidation, rechecks its process configuration and the cross-minor baseline eligibility. If either disallows the waiver, the worker clears it and applies the ordinary compatibility verdict. `operation_item.compat_forced` records the accepted request; `type_schema_revision.compat_forced` records the effective waiver, which reads report as `provenance.compatibility_check_skipped`. The purge job checks `allow_purge` at invocation. Configuration changes require restart; drain replicas for a hard cutover because they may disagree during a rolling restart. No shared per-request configuration or persisted generation is introduced.

Configuration values themselves are not stored: the waiver outcome, purge effect, policy refusal or admitted ownership, and operation retention state already record the relevant facts. Registration policy alone is region-scoped; ADR-0004 keeps `skip_compatibility_check` global and leaves any future regional authority to grants.

SDK cache settings belong to each consuming process. P1 plugins are in the same binary; moving them out later changes topology, not the contract or ADR-0011 boundary.

## 4. Additional context

### Open questions

Only P2 construction questions belong here. Known P1 blockers are stated separately as implementation prerequisites below; unresolved product scope or policy remains in the PRD.

| # | Question | Affects |
|---|----------|---------|
| D1 | Define the P2 owning-gear Validation Hook GTS Type: binding selector and built-in validation. Its shape depends on P2 execution, authentication, timeout, and failure policy in `cpt-cf-types-registry-fr-validation-hooks`; federation is already settled in §3.2 | `cpt-cf-types-registry-component-control-plane-validator` |
| D2 | Define Alias projection: whether target authored/effective content is inline, referenced, or absent, and whether `$select` addresses Alias or target. Alias keeps its own Registry Reference and exact reverse-resolved identifier (ADR-0001); chaining and retargeting remain PRD question 6 | `cpt-cf-types-registry-fr-aliasing` |
| D3 | Add discovery filtering for adoption/stability, which wildcard matching cannot express (ADR-0015). Decide parameter shape, external-entity semantics, and compatibility with future deprecation rather than adding adjacent booleans | `cpt-cf-types-registry-fr-type-query-assistance` |
| D4 | Decide whether retention may remove earlier admitted revisions and their pinned operations. Define when history is unnecessary, where admitting principal then lives, and how background retention can coexist with ADR-0013's operator-only content removal. Current revisions remain needed after deletion for gear-owned data | `cpt-cf-types-registry-component-operation-store`, ADR-0005, ADR-0006, ADR-0013 |
| D5 | Define how another gear contributes build-time registration-policy entries: declaration location, duplicate/nested-key aggregation, and whether a gear may name a region it does not own. P1 avoids aggregation because release policy opens nothing | `cpt-cf-types-registry-fr-registration-policy`, ADR-0009 |

### Benchmark profile

*Pending: a versioned production profile for `cpt-cf-types-registry-nfr-lookup-latency` and `cpt-cf-types-registry-nfr-query-latency`, fixing backend, entity counts by kind/owner, derivation depth, dependency fan-out, tenant depth, revision history, active source count, and non-local reference share. ADR-0007 uses its measurements to reconsider memoization or circuit breaking.*

### Future scaling

`limits.activation_write_set` (§3.2, default **512**) bounds one atomic refresh; larger candidates are refused rather than partially committed. If an installation legitimately reaches the limit, benchmark the reverse-impact CTE on its graph and consider a generation/staging protocol that raises the limit without exposing mixed state. The largest reverse-impact set measured today is 27.

A discovery page is one statement with no scan budget. Indexes serve a selective segment, `depth=1`, and one `lifecycle_status` with or without `kind`, tombstone-only listings included. A page still reads `gts_id` order until it fills for `depth` above 1; its cost is the page size divided by the match density. `kind` with `lifecycle_status=all` has no `gts_id`-ordered index either. On 18k rows `EXPLAIN` shows these plans on all three backends with every page under 2.2 ms; the slowest is MySQL reading ~3k identifiers for `depth=1` under a broad pattern, where it prefers the pattern's `gts_id` range to `idx_tr_entity_depth`. The benchmark profile should measure these shapes at production scale.

### Implementation prerequisites

Five prerequisites block implementation: the benchmark profile above, one external confirmation, and three protocol/contract/schema alignments below.

No ADR-0015 quarantine preflight is needed because the release introducing the check is also the first to persist Managed Entities. The rule must not be enabled over data admitted by a build that had storage but lacked the check.

**Finalize the identity-to-permission binding used by the PDP.** [`PERMISSION_GTS_TYPE.md`](../../../../docs/arch/authorization/PERMISSION_GTS_TYPE.md) currently defers the durable grant model, so it cannot yet serve as the P1 authority contract for namespace grants. The accepted binding must preserve GTS-pattern resource expressions and the per-identifier `create` check in §3.2, and must additionally satisfy the two PDP obligations of *The PDP resource shape*: internal Region matching with the exact requested `gts_id` equality in every allowed creation branch, and evaluation without registry lookups. Verify that a missing equality in even one branch rejects the request, an unconstrained permit never authorizes a write, and a worker cannot apply an accepted scope to a different tenant or creation identifier. The binding supplies baseline `read` and `list` grants and must distinguish a constrained permit for global-only discovery from a `list` denial (*Declared permissions*). Effective policy replaces the baseline.

**Align operation principal persistence with the two authentication planes.** The audit and idempotency scope require a versioned canonical representation of either the tenant subject UUID or the full `PlatformIdentity` variant. `database.sql` currently exposes only UUID `principal_id`; before implementation it must gain a lossless tagged representation, and `idempotency_scope_hash` must cover those exact canonical bytes. This is a schema alignment with the accepted two-plane contract, not a new authorization choice.

**Bound worker liveness.** Fix the operation timeout and the maximum dependency-revalidation attempts, their configuration/defaults, and the atomic terminalization rule that marks every unfinished item `failed` after exhaustion. The public status vocabulary is settled; these remaining values decide when it reaches a terminal state.

**Confirm these eight GTS implementation capabilities** required by `cpt-cf-types-registry-constraint-gts-implementation`. Missing behavior requires an upstream change, never local approximation:

1. **OP#8 tri-state verdict**: compatible, incompatible, and distinct undecided, required for `cpt-cf-types-registry-principle-fail-closed`.
2. **Per-level resolved-schema classification** as open, closed, or partially open after reference resolution (ADR-0003).
3. **A partially open level reported as such**, rather than forced into a verdict.
4. **Per-content-model property addition/removal**, discriminated in both directions.
5. **Checker specification and implementation versions**, persisted on admission for future reinterpretation under ADR-0003.
6. **Document-level comparison** that resolves both sides and fails instead of comparing unresolved documents.
7. **Registration-policy matching properties**: trailing wildcard includes its root; a prefixed wildcard requires a suffix; trailing wildcard ignores the type marker; major-only pattern includes its minors. These are pinned in `gts-id` `GtsIdPattern::matches_views` tests `test_trailing_chain_wildcard_matches_empty_suffix`, `test_prefixed_chain_wildcard_requires_a_suffix`, and `test_trailing_wildcard_ignores_type_marker`. Managed discovery's SQL compiler must reproduce the same properties, which its differential tests assert per backend.
8. **Pattern containment** for Source Claim overlap. Rooted grammar provides anchoring, and ADR-0011 prevents claims slicing into a chain.

**`toolkit-db` outbox reliance — no longer a prerequisite.** P1 reuses `toolkit-db`'s leased outbox rather than implementing another, as `ledger`, `file-storage`, and `chat-engine` do. This needed a sign-off while the outbox was an experimental feature; `toolkit-db` 0.12.0 made it unconditional, so no approval is outstanding (SPEC §4).

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **Database reference schema**: [database.sql](./database.sql)

Features are not yet decomposed; there is no `features/` directory for this gear.
