<!-- Created: 2026-03-06 by Constructor Tech -->
<!-- Updated: 2026-04-20 by Constructor Tech -->

# PRD - Resource Group (RG)


<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Non-goals](#14-non-goals)
  - [1.5 Glossary](#15-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
  - [3.1 Core Boundary](#31-core-boundary)
  - [3.2 AuthZ Integration Boundary (Fixed)](#32-authz-integration-boundary-fixed)
  - [3.3 Tenant Compatibility Rule for AuthZ Usage](#33-tenant-compatibility-rule-for-authz-usage)
  - [3.4 Barrier Tenant Isolation](#34-barrier-tenant-isolation)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Registry-Owned RG Type Contracts](#51-registry-owned-rg-type-contracts)
  - [5.2 RG Entity Management](#52-rg-entity-management)
  - [5.3 Membership Management](#53-membership-management)
  - [5.4 Hierarchy Operations (Closure Table)](#54-hierarchy-operations-closure-table)
  - [5.5 Query Profile Constraints](#55-query-profile-constraints)
  - [5.6 REST API and Query Support](#56-rest-api-and-query-support)
  - [5.7 AuthZ Integration Contract (Without Coupling)](#57-authz-integration-contract-without-coupling)
  - [5.8 Deterministic Error Semantics](#58-deterministic-error-semantics)
  - [5.9 Authentication Modes](#59-authentication-modes)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Hierarchy Query Latency](#61-hierarchy-query-latency)
  - [6.2 Membership Query Latency](#62-membership-query-latency)
  - [6.3 Transactional Consistency](#63-transactional-consistency)
  - [6.4 Deterministic Error Coverage](#64-deterministic-error-coverage)
  - [6.5 Expected Production Scale](#65-expected-production-scale)
  - [6.6 Data Classification](#66-data-classification)
  - [6.7 Audit Trail](#67-audit-trail)
  - [6.8 Reliability](#68-reliability)
  - [6.9 API and SDK Compatibility](#69-api-and-sdk-compatibility)
  - [6.10 Data Lifecycle](#610-data-lifecycle)
  - [NFR Exclusions](#nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 Authentication Modes](#72-authentication-modes)
- [8. Use Cases](#8-use-cases)
  - [8.1 Types](#81-types)
  - [8.2 Groups](#82-groups)
  - [8.3 Membership](#83-membership)
  - [8.4 Group Hierarchy (AuthZ Plugin Read Path)](#84-group-hierarchy-authz-plugin-read-path)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

> **Abbreviation**: Resource Group = **RG**. Used throughout this document.

## 1. Overview

### 1.1 Purpose

The RG gear provides a generic hierarchy and membership engine for organizing resources.

**Concrete use-cases the gear is designed for:**

| Domain | Use-case | How RG is used |
|--------|----------|----------------|
| **Organizational structure** | Model a multi-level institution: *University → Branch → Faculty → Department → Study Group*. | Each level is an RG Type; concrete units are RG Entities forming a tree. Admins manage sub-tenants, companies, regions, and divisions through a single tree view. |
| **Student Management (SMS)** | List students of a single study group, all students of a faculty, all students across branches of one institute. | `User` resources (students) are members of leaf-level groups. Hierarchy traversal returns flat or tree-shaped views at any depth — from a single group up to the entire institution. |
| **Learning Management (LMS)** | Organize courses and quizzes by department and program; assign the same course to multiple groups across faculties. | `Course` and `Quiz` resources are members of the relevant RG Entities. A course can appear in several groups within the same tenant, enabling per-program and per-branch listings. |
| **Content Management (CMS)** | Categorize learning materials (documents, videos, SCORM packages) into a multi-level content library and expose per-department or per-branch views. | `Content` resources are members of category-type RG Entities. Hierarchy queries produce both flat catalogues and nested navigation trees. |
| **Authorization context** | Derive "who can see what" from the organizational graph without hard-coding rules in each service. | AuthZ plugin reads the ownership graph produced by `ownership-graph` profile; RG itself makes no policy decisions. |

**Tenant isolation convention.** Every resource (`User`, `Course`, `Content`, etc.) belongs to exactly one tenant. RG treats `resource_id` as an opaque identifier and has no awareness of which tenant the referenced resource originates from. However, RG **does** enforce tenant consistency for memberships at the group level: when a resource already has memberships in groups belonging to tenant A, adding it to a group in an unrelated tenant B is rejected (see acceptance scenario "Reject Membership Add — Resource Already Linked in Incompatible Tenant"). This prevents a resource from spanning incompatible tenant scopes within RG, even though RG does not know the resource's "home" tenant. It is the caller's responsibility to ensure that the first membership correctly places the resource into a group of the resource's own tenant. Within its own tenant (or related tenants per hierarchy rules), a resource may be a member of multiple RG Entities simultaneously, enabling the platform to present the same data set in multiple organizational views depending on the business context.

A parent tenant may *read* resources of its child tenants for analytical and reporting purposes (e.g. a university admin views course statistics of a branch), but must not establish cross-tenant memberships. For example, an admin of the parent tenant can browse a course catalogue of a child tenant but cannot enroll in that course or assign it to a group in the parent tenant, because the admin is not a user of the child tenant and the course is not a resource of the parent tenant.

The gear supports two usage profiles with one API surface:

- `catalog` profile: store and query arbitrary resource group structures and memberships.
- `ownership-graph` profile: expose deterministic hierarchy/membership reads that can be consumed by external decision systems (for example AuthZ plugin logic).

Gears ship a ready-to-use RG provider in `gears/system/resource-group`.
Deployments can either:

- use this built-in provider directly, or
- use a vendor-specific RG provider behind the same read contracts (resolver/plugin pattern), analogous to Tenant Resolver extensibility.

For AuthZ-facing deployments, `ownership-graph` is the required profile. Provider strategy remains deployment-specific (built-in provider or vendor-specific provider).

RG is data infrastructure only. It does not evaluate authorization policies and does not build SQL filters.

### 1.2 Background / Problem Statement

Gears need one consistent way to model hierarchical ownership and resource grouping. Without a shared gear, each domain service re-implements tree logic, cycle prevention, traversal, and membership semantics.

Authorization flows additionally need a stable source for ownership hierarchy and group membership context. This source must be independent from policy logic and reusable outside AuthZ use cases.

### 1.3 Goals (Business Outcomes)

- Provide one stable contract for group type, entity, hierarchy, and membership operations.
- Enforce strict forest invariants (single parent, no cycles).
- Resolve group type definitions from Types Registry, where declaring gears publish them; RG keeps no local type definitions (only an identity dictionary mapping storage keys to GTS identifiers).
- Provide efficient hierarchy operations using closure table.
- Allow AuthZ integration without coupling RG to AuthZ semantics.

**Success criteria:**

| Metric | Baseline | Target | Timeframe |
|--------|----------|--------|-----------|
| Hierarchy-related code duplication | Each domain service implements own tree logic, cycle prevention, traversal | Single shared gear — zero per-service tree implementations | Gear GA (Q2 2026) |
| AuthZ integration effort for new gears | Custom hierarchy wiring per gear | Standard `PlatformResourceGroupReadApi` SDK integration — under 1 sprint | Within 2 sprints after GA |
| Hierarchy query latency (p95) | N/A (no unified solution) | ≤ 250 ms for default profile (`max_depth = 10`) | Pre-GA load test gate |

### 1.4 Non-goals

- Policy authoring or policy decisioning.
- SQL predicate generation for PEP query execution.
- Replacing AuthN/AuthZ resolver contracts.
- Being a mandatory dependency for AuthZ — AuthZ can operate without RG.

### 1.5 Glossary

| Term | Definition |
|------|------------|
| RG Type | Type schema for group entities and allowed parent type set. |
| RG Entity | Concrete node in the hierarchy (stored in `resource_group` table). |
| Resource Type | Caller-defined classification of a resource (e.g. `User`, `Document`). Part of membership composite key. |
| Membership | Explicit many-to-many link between group entity and resource identifier, qualified by resource type. Composite key: `(group_id, resource_type, resource_id)`. |
| Forest | Collection of trees with single parent per node and no cycles. |
| Closure Table | Ancestor-descendant projection for efficient hierarchy queries. |
| Query Profile | Optional hierarchy guardrails `(max_depth, max_width)` used for performance/SLO tracking; limits can be disabled. |

## 2. Actors

### 2.1 Human Actors

#### Instance Administrator

**ID**: `cpt-cf-resource-group-actor-instance-administrator`

- **Role**: manages resource group items and group/membership seeding (tenants) through the RG API, publishes or administers group type definitions through Types Registry, configures the hierarchy query profile, and operates migrations.
- **Needs**: deterministic group and membership seeding, type definitions that reach RG only through Types Registry, predictable behavior when placement rules are tightened.

#### Tenant Administrator

**ID**: `cpt-cf-resource-group-actor-tenant-administrator`

- **Role**: within one tenant, manages sub items — groups, departments, sub-tenants.
- **Needs**: scoped management API, tenant-boundary enforcement, clear visibility of hierarchy within tenant scope.

### 2.2 System Actors

#### Apps

**ID**: `cpt-cf-resource-group-actor-apps`

- **Role**: programmatic access to RG via `ResourceGroupClient` SDK — manage types, groups, and memberships; read hierarchy and membership data.

#### AuthZ Resolver Plugin (via AuthZ Resolver gear)

**ID**: `cpt-cf-resource-group-actor-authz-plugin-consumer`

- **Role**: reads hierarchy/membership context from RG to build AuthZ constraints. AuthZ can operate without RG — RG is an optional data source for AuthZ plugin logic.

## 3. Operational Concept & Environment

### 3.1 Core Boundary

RG:

- owns hierarchy and membership data contracts.
- validates structural invariants and type compatibility.
- provides read models for consumers.

RG does not:

- evaluate allow/deny decisions.
- interpret AuthZ policies.
- generate SQL or ORM filters.

### 3.2 AuthZ Integration Boundary (Fixed)

The integration point between AuthZ and RG is at AuthZ plugin/PDP logic, not inside RG.

- AuthZ plugin reads hierarchy/membership context from RG.
- AuthZ plugin returns constraints in AuthZ response format.
- PEP (`PolicyEnforcer` + compiler) translates constraints to `AccessScope`/SQL.

AuthZ can operate without RG. RG is an optional data source — AuthZ plugin logic decides whether to consume RG data. When RG is not deployed or not configured, AuthZ flows proceed without group-based constraints.

This preserves approved AuthN/AuthZ architecture and keeps RG AuthZ-agnostic.

### 3.3 Tenant Compatibility Rule for AuthZ Usage

When used in `ownership-graph` profile for AuthZ flows, groups are tenant-scoped:

- each group belongs to one tenant scope
- parent-child and membership links must satisfy tenant compatibility rules
- same-tenant links are always valid; cross-tenant links are valid only when tenants are related in configured tenant hierarchy scope
- AuthZ integration reads and downstream SQL compilation must be tenant-scoped by caller effective tenant scope (derived from `SecurityContext.subject_tenant_id` and tenant hierarchy visibility rules)

Operational exception for platform provisioning:

- privileged platform admin calls through `ResourceGroupClient` may run without caller tenant scoping when creating/managing tenant hierarchies across tenants
- this exception does not relax data invariants: every parent-child edge and membership link must still pass tenant hierarchy compatibility checks

This aligns RG behavior with `docs/arch/authorization/RESOURCE_GROUP_MODEL.md`.

### 3.4 Barrier Tenant Isolation

#### Responsibility Split: RG stores, Tenant Resolver + AuthZ enforce

**RG treats `barrier` purely as data — RG does not filter, restrict, or alter query results based on the barrier value.** For GTS types that support barrier semantics (e.g. tenant types), `barrier` is stored inside the `metadata` field as `metadata.self_managed` (boolean). RG returns it in API responses within `metadata`, nothing more. All RG queries return data regardless of barrier values — barrier enforcement is entirely outside RG's scope.

**Tenant Resolver enforces barrier during hierarchy traversal.** TR applies barrier logic when collecting ancestors and descendants. RG's `metadata.self_managed` maps to TR's `self_managed` flag.

**AuthZ integrates barrier into access constraints.** AuthZ supports `barrier_mode` parameter (`respect` / `ignore`). When respecting barriers, barrier tenants and their subtrees are excluded from access scope.

**Each layer is vendor-replaceable.** Vendors can implement custom TR plugins and AuthZ plugins with different barrier semantics.

> For cross-gear implementation details (SQL queries, column mappings, terminology mapping, AuthZ flow sequence), see [DESIGN.md §Barrier Tenant Isolation](./DESIGN.md).

#### Barrier Semantics Summary

The following rules describe the behavior of Tenant Resolver (`BarrierMode::Respect`, default). RG does not enforce them.

1. **Barrier tenant and its subtree invisible to parent**: barrier tenant and its descendants are skipped during parent's hierarchy traversal.
2. **Barrier tenant cannot see parent chain**: upward traversal from barrier tenant returns empty.
3. **Visible to self**: barrier tenant sees itself and its own children normally.
4. **Nested barriers allowed**: barriers compose — each barrier hides its subtree from the parent above. No depth limit.
5. **`BarrierMode::Ignore`**: bypasses all barriers. Used for platform-admin provisioning, billing, tenant metadata.

#### Scenarios

**Scenario 1: Parent reads hierarchy (`BarrierMode::Respect`)**
```
T1 (root) → T7 (metadata.self_managed:true) → D8 → R8
Caller: subject_tenant_id = T1
```
- AccessScope: `{tenant_id IN (T1)}` — T7 excluded by TR/AuthZ.
- `GET /groups`: sees D2, B3. Does NOT see T7, D8, or R8.
- `GET /groups/{T1}/hierarchy`: sees T1, D2, B3. Does NOT see T7 or D8.

**Scenario 2: Barrier tenant reads own data**
```
Caller: subject_tenant_id = T7
```
- AccessScope: `{tenant_id IN (T7)}`.
- `GET /groups`: sees D8.
- `GET /memberships`: sees R8 in D8.
- Does NOT see T1, D2, B3 (parent chain blocked by barrier).

**Scenario 3: Nested barriers**
```
T1 → Partner P (metadata.self_managed:true) → Customer C (metadata.self_managed:true) → D1
```
- Caller T1: AccessScope `{T1}` — does NOT see P, C, or D1.
- Caller P: AccessScope `{P}` — does NOT see C or D1.
- Caller C: AccessScope `{C}` — sees C, D1.

**Scenario 4: Platform admin (`BarrierMode::Ignore`)**
```
Caller: platform-admin, barrier_mode: "none"
```
- TR: `get_descendants(T1, BarrierMode::Ignore)` → `[T1, T7]`.
- AuthZ closure: no `AND barrier = 0` clause.
- Full traversal: T1, T7, D8, all memberships visible.
- Used for tenant provisioning, billing, migration, support tooling.

## 4. Scope

### 4.1 In Scope

- Registry-owned RG type contracts and consumer-owned managed publication.
- Group entity lifecycle API.
- Closure-table-based hierarchy operations.
- Membership lifecycle and lookup operations (qualified by `resource_type`).
- Query profile constraints (`max_depth`, `max_width`) and enforcement behavior.
- Generic read ports consumable by external gears/plugins.
- Group and membership REST endpoints under `/resource-group/v1` (plus the host prefix), with OData `$filter` and cursor-based pagination (`cursor`, `limit`).
- Managed publication of the RG base type and consumer-owned declarations.

### 4.2 Out of Scope

- AuthN/AuthZ resolver contract changes.
- PDP policy evaluation logic.
- SQL compilation engine changes in PEP.

## 5. Functional Requirements

### 5.1 Registry-Owned RG Type Contracts

The requirement identifiers in this section remain stable across the migration;
their behavior now follows registry ownership instead of the removed RG catalog.

#### Resolve Managed Type Definitions

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-manage-types`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`, `cpt-cf-resource-group-actor-apps`

RG **MUST** resolve group types derived from `gts.cf.core.rg.group.v2~` through
Types Registry using the caller's SecurityContext. Types Registry owns the
authored and resolved schemas for group placement, metadata, and membership
policy. RG **MUST NOT** maintain a local type-definition catalog or expose type
CRUD endpoints.

#### Validate Type Identifiers

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-validate-type-code`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`, `cpt-cf-resource-group-actor-apps`

RG **MUST** accept validated GTS type paths and reject malformed identifiers with
field-specific validation errors. Stored type identifiers are limited to
1–1024 characters. Short aliases and case-insensitive catalog uniqueness are
replaced by the registry's canonical GTS identifiers.

#### Honor Registry Admission Preconditions

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-reject-duplicate-type`

Types Registry owns creation and revision preconditions. Declaring gears **MUST**
publish through managed GTS publication or the registry platform API and check
admission outcomes. A repeated declaration of an existing identifier uses its
current resource version; it **MUST NOT** assume creation is an idempotent upsert.
RG reports registry read refusals without impersonating a platform caller.

#### Publish Consumer-Owned Declarations Before Initialization

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-seed-types`

RG **MUST** publish its base schema through its managed publication collector.
Each consuming gear owns publication of its derived RG types before application
initialization. RG applies its database migrations through the normal lifecycle;
there is no separate RG type bootstrap API or direct database type seeding.

#### Apply Current Placement Rules to Writes

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-validate-type-update-hierarchy`

Types Registry owns schema evolution and admission. RG **MUST** validate group
creation and moves against the type snapshot read for that operation. Publishing
a new definition leaves existing hierarchy rows untouched. Registry reads
and schema compilation **MUST** precede database write transactions.

#### Preserve Existing Instances After Type Retirement

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-delete-type-only-if-empty`

Type deletion is owned by Types Registry; RG does not enforce its former
local delete-if-unused policy. Group creation and membership additions require
active types. Existing groups and memberships **MUST** remain readable and
removable using their stored identifiers. Reparenting, replacing metadata, or
removing existing metadata uses the retained exact definition, including a
deleted one; an absent definition **MUST NOT** silently bypass validation.

### 5.2 RG Entity Management

#### Create, Get, Update, Move, Delete Entity

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-manage-entities`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`, `cpt-cf-resource-group-actor-tenant-administrator`, `cpt-cf-resource-group-actor-apps`

The gear **MUST** provide API operations for:

- create entity
- retrieve entity by ID
- full update of mutable fields via PUT (`name`, `parent_id`, `metadata`); group type is immutable
- move entity to new parent (subtree move)
- delete entity

Entity fields (GTS-aligned naming):

- `id` (UUID) — group identifier
- `type` (GTS chained type path, e.g. `gts.cf.core.rg.group.v2~w.system.org.department.v1~`)
- `name` (1..255) — display name
- `metadata` (object) — type-specific fields defined by the chained RG type schema. Examples: `metadata.self_managed`, `metadata.custom_domain`, `metadata.category`. For types supporting barrier semantics, `metadata.self_managed` (boolean) is included here.
- `hierarchy` (object) — RG hierarchy context:
  - `parent_id` (optional) — direct parent group
  - `tenant_id` (required) — tenant scope

In `ownership-graph` profile, entity also carries tenant scope metadata for tenant compatibility validation.

#### Enforce Forest Invariants

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-enforce-forest-hierarchy`

The hierarchy **MUST** remain a strict forest:

- single parent per entity
- no cycles

Cycle attempts **MUST** return `CycleDetected`.

The forest **MAY** contain multiple root groups. Each root has `parent_id = NULL` and carries its own `tenant_id` (inherited from the main tenant via external seeding; non-tenant roots are not tenants themselves).

#### Enforce Tenant Root Uniqueness

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-enforce-tenant-root-uniqueness`

At most **one** root in the whole RG forest **MUST** be of a tenant type (GTS type code with prefix `TENANT_GROUP_TYPE_ID`, see `resource_group_sdk::TENANT_GROUP_TYPE_ID`). That unique tenant root is the **main tenant**; every other tenant exists as its sub-tenant (`parent_id` points inside the main tenant's subtree).

Non-tenant roots **MAY** coexist alongside the main tenant root; they carry `tenant_id` of the main tenant but are not tenants themselves.

Group creation that would produce a second tenant-type root **MUST** be rejected with `TenantRootAlreadyExists` (HTTP 409 Conflict). Moving an existing tenant-type group to become a root (setting `parent_id = NULL`) when a tenant root already exists **MUST** be rejected with the same error.

#### Validate Parent Type Compatibility

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-validate-parent-type`

Entity create/move with parent **MUST** validate parent-child type compatibility against type definition.

When the group schema rejects the parent type, RG **MUST** return a validation error.

#### Delete Entity Only If No Active References

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-delete-entity-no-active-references`

Entity deletion **MUST** be rejected if active references/memberships prevent safe removal according to configured deletion policy.

#### Group Data Seeding

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-seed-groups`

Consumers may bootstrap groups through normal RG client operations after their types have been admitted. Creation **MUST** validate parent-child links and type compatibility. Consumers own stable instance identifiers and rerun handling; RG has no separate group-seeding service.

#### Enforce Tenant Scope in Ownership-Graph Profile

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-tenant-scope-ownership-graph`

In `ownership-graph` profile, create/move/membership operations **MUST** reject tenant-incompatible links (including cross-tenant links outside configured tenant hierarchy scope).

### 5.3 Membership Management

#### Manage Membership Links

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-manage-membership`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`, `cpt-cf-resource-group-actor-tenant-administrator`, `cpt-cf-resource-group-actor-apps`

The gear **MUST** support add/remove membership links between group entity and resource identifier, qualified by `resource_type`.

Membership composite key: `(group_id, resource_type, resource_id)`.

Membership fields:

- `group_id` (UUID, reference to group entity)
- `resource_type` (registered GTS type identifier permitted by the group's bound membership schema)
- `resource_id` (string, caller-defined resource identifier)

The UTF-8 byte length of `resource_id` **MUST NOT** exceed 2600 bytes on
addition (the type identifier is stored as a dictionary key and does not
count). Oversized identifiers **MUST** return a validation error before registry
reads or database writes. Upgrade preflight **MUST** refuse oversized legacy
identifiers before altering the schema; see DESIGN for remediation.

Membership does not store `tenant_id` directly — tenant scope is derived from the referenced group's `tenant_id` via `group_id`. Membership requests are always scoped to a single tenant.

#### Query Membership Relations

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-query-membership-relations`

The gear **MUST** support deterministic membership lookups:

- by resource (`resource_type` + `resource_id`)
- by group (`group_id`)
- by group and resource type (`group_id` + `resource_type`)

#### Membership Data Seeding

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-seed-memberships`

Consumers may bootstrap memberships through normal RG client operations after their group and member types have been admitted. Addition **MUST** validate group existence, the member type against the bound membership schema, and tenant compatibility. Consumers own rerun handling; RG has no separate membership-seeding service.

### 5.4 Hierarchy Operations (Closure Table)

#### Use Closure Table Pattern

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-closure-table`

**Actors**: `cpt-cf-resource-group-actor-apps`, `cpt-cf-resource-group-actor-authz-plugin-consumer`

The system **MUST** provide efficient hierarchy queries with pre-computed transitive ancestor-descendant relationships (see [ADR-001](./ADR/ADR-001-gts-type-system.md) for the closure table pattern decision).

The pre-computed projection **MUST** keep:

- `ancestor_id` (any ancestor on the path to `descendant_id`, at arbitrary depth)
- `descendant_id` (any descendant on the path from `ancestor_id`, at arbitrary depth)
- `depth` (0 for self)

Note: `parent_id` in the `resource_group` table corresponds to the `depth == 1` case (`ancestor_id` = `parent_id`, `descendant_id` = group itself).
For authz-compatibility projections, `ancestor_id/descendant_id` are exported directly and `depth` is included as metadata so consumers can derive direct parent relationships (`depth == 1`) when needed.

#### Ancestor and Descendant Queries

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-query-group-hierarchy`

The gear **MUST** support:

- query all ancestors ordered by depth
- query all descendants ordered by depth

#### Efficient Subtree Move/Delete

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-subtree-operations`

The gear **MUST** support efficient subtree move/delete operations with closure updates in transaction boundary.

### 5.5 Query Profile Constraints

#### Query Profile Configuration

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-query-profile`

Hierarchy query operations **MUST** apply service-level constraint configuration:

- `max_depth`:
  - optional positive integer
  - default `10` (recommended for fast default behavior)
  - configurable by deployment (including values `> 10`)
  - if disabled (`null`/absent): no depth limit
- `max_width`:
  - optional positive integer
  - if disabled (`null`/absent): no width limit

Effective `(max_depth, max_width)` **MUST** be treated as query profile for SLO tracking (including unlimited mode when limits are disabled).

#### Constraint Changes Must Not Rewrite Existing Data

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-profile-change-no-rewrite`

Changing query profile **MUST NOT** delete/rewrite existing hierarchy data.

#### Reduced Constraints Behavior

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-reduced-constraints-behavior`

If enabled limits are reduced and stored data exceeds new limits, and no migration has been run:

- read operations **MUST** return full stored data (no truncation by new limits)
- write operations that create/increase a violation **MUST** be rejected

Operator is responsible for separate data migration to restore compliance.

### 5.6 REST API and Query Support

#### REST API Endpoints

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-rest-api`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`, `cpt-cf-resource-group-actor-tenant-administrator`, `cpt-cf-resource-group-actor-apps`

The gear **MUST** expose REST API endpoints for:

- groups: list, create, get, update, delete — under `/api/resource-group/v1/groups`
- memberships: list, add, remove — under `/api/resource-group/v1/memberships`

#### OData Query Support

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-odata-query`

List endpoints **MUST** support:

- `$filter` (OData v4.01) with field-specific operators (eq, ne, in)
- Cursor-based pagination per platform Cursor Pagination Spec (DNA/REST/QUERYING.md):
  - `limit` — page size (1..200, default 25)
  - `cursor` — opaque token from previous response for next/previous page
- Ordering is undefined but consistent — the server guarantees deterministic, stable order across pages within a pagination session, but does not commit to a specific sort order in the public contract. No `$orderby` support.

#### Group List with Hierarchy Depth

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-list-groups-depth`

A dedicated group hierarchy endpoint (`/groups/{group_id}/hierarchy`) **MUST** return groups with a computed `hierarchy.depth` field (relative distance from reference group) and support depth-based filtering via OData nested path `hierarchy/depth` (`eq`, `ne`, `gt`, `ge`, `lt`, `le`). Positive depth = descendants, negative depth = ancestors, `0` = reference group itself.

#### Force Delete

- [x] `p2` - **ID**: `cpt-cf-resource-group-fr-force-delete`

Group delete endpoint **MUST** support optional `force` query parameter to control cascade deletion behavior.

### 5.7 AuthZ Integration Contract (Without Coupling)

> Note: AuthZ can operate without RG. RG is an optional PIP data source for AuthZ plugin logic.

#### Provide Generic Read Port for External Consumers

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-integration-read-port`

**Actors**: `cpt-cf-resource-group-actor-authz-plugin-consumer`, `cpt-cf-resource-group-actor-apps`

The gear **MUST** expose stable read contracts for hierarchy/membership retrieval that external consumers (including AuthZ plugins) can use.

The same public read contract must remain stable across provider strategies:

- built-in RG provider
- vendor-specific provider selected via resolver/plugin path

In `ownership-graph` profile, integration read responses match REST API schemas:

- hierarchy reads (`list_group_depth(ctx, group_id, query)`) return `Page<ResourceGroupWithDepth>` (matches REST `GET /groups/{group_id}/hierarchy`) — includes `tenant_id` per group
- membership reads (`list_memberships(ctx, query)`) return `Page<ResourceGroupMembership>` (matches REST `GET /memberships`) — no `tenant_id`; callers derive tenant scope from group data obtained via hierarchy reads
- integration read methods accept caller `SecurityContext`; RG passes it through to selected provider path (for plugin path, pass-through is unchanged)
- in AuthZ query path, caller `SecurityContext.subject_tenant_id` is mandatory and used to resolve effective tenant scope for tenant-scoped reads and compiled SQL predicates
- when effective tenant scope contains multiple related tenants, hierarchy read responses may contain rows with different `tenant_id` values

The read contract **MUST NOT** contain AuthZ decision semantics.

#### Keep Policy and SQL Semantics Outside RG

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-no-authz-and-sql-logic`

RG **MUST NOT**:

- return allow/deny policy decisions
- return AuthZ constraint objects
- return SQL fragments or ORM filters

### 5.8 Deterministic Error Semantics

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-deterministic-errors`

**Actors**: `cpt-cf-resource-group-actor-apps`, `cpt-cf-resource-group-actor-authz-plugin-consumer`

The gear **MUST** map all failures to deterministic categories:

- `validation`
- `not_found`
- `conflict` (`type or tenant changed concurrently`)
- `limit_violation` (`max_depth`, `max_width`, when corresponding limit is enabled)
- `service_unavailable`
- `internal`

### 5.9 Authentication Modes

- [x] `p1` - **ID**: `cpt-cf-resource-group-fr-jwt-auth`

Every public RG REST/gRPC endpoint authenticates via JWT bearer token and goes through AuthZ evaluation via `PolicyEnforcer` — identical flow to any other domain service (courses, users, etc.). The AuthZ plugin reads RG hierarchy via the `PlatformResourceGroupReadApi` contract (in process through `ClientHub`, or over RG's platform-plane REST routes from another process); that path uses `AccessScope::allow_all()` and **does not** invoke `PolicyEnforcer` (resolving the AuthZ ↔ RG circular dependency at the type level). The plugin still emits its own AuthZ tenant/subtree constraints from the returned hierarchy.

- [x] `p2` - **ID**: `cpt-cf-resource-group-fr-dual-auth-modes`

In addition to JWT, RG serves a platform-plane path for consumers that run
outside the RG process (the AuthZ plane, the tenant-resolver RG plugin):

**Platform plane (internal, read-only)**: service-to-service requests
authenticated by the platform internal credential (`X-ToolKit-Internal-Token`,
`docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md`). The routes under
`/resource-group/v1/platform` serve the `PlatformResourceGroupReadApi` reads:
descendants, ancestors, `list_groups`, `get_group` and `list_memberships`. They
**bypass AuthZ evaluation** because:
- the AuthZ plane is the caller and cannot evaluate itself (circular dependency);
- the internal credential identifies a platform workload, not a tenant subject;
- the surface is read-only, and a tenant bearer is refused on it, while the
  internal credential is refused on every tenant route.

Admission is all-or-nothing, as for AuthZ resolver's `/evaluate`: any workload
holding the internal credential may call every platform read. The tenant-resolver
RG plugin and the AuthZ plane need all five, so the surface is not narrowed per
route. A certificate-bound (MTLS) credential is a deployment option of the
platform plane, not a separate path.

In a single process, consumers use `PlatformResourceGroupReadApi` in process via
ClientHub — no network. In another process the same contract is backed by the
generated REST client over the platform-plane routes.

See DESIGN.md `cpt-cf-resource-group-seq-auth-modes` for authentication and
integration-read flows.

## 6. Non-Functional Requirements

### 6.1 Hierarchy Query Latency

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-hierarchy-query-latency`

The gear **MUST** support low-latency ancestor/descendant queries for depth up to configured query profile.

- **Threshold**: p95 under 250 ms for nominal default profile (`max_depth = 10`). For custom/unlimited profiles, target is deployment-specific and validated operationally.

### 6.2 Membership Query Latency

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-membership-query-latency`

The gear **MUST** support low-latency membership reads.

- **Threshold**: p95 under 30 ms in nominal conditions.

### 6.3 Transactional Consistency

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-transactional-consistency`

Entity/membership changes and derived closure updates **MUST** be transactionally consistent.

### 6.4 Deterministic Error Coverage

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-deterministic-errors`

100% of failure paths **MUST** map to documented error categories.

### 6.5 Expected Production Scale

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-production-scale`

The gear **MUST** be designed and validated for the following projected production volumes:

| Dimension | Projected Value |
|-----------|-----------------|
| Tenants (each a `resource_group` row) | ~1.5M |
| Total groups (tenants + org subgroups) | ~5M |
| Average hierarchy depth | ~3 |
| Closure rows (self-links + ancestry) | ~15.4M |
| Users (each with 1–2 memberships) | ~303.5M |
| Membership rows | ~455M |
| Projected total storage (data + indexes) | ~114 GB |

The membership table dominates storage at ~97% of total (~110 GB data + indexes). Index-to-data ratio is ~2.17× (reasonable for btree-only indexes with UUID keys; higher ratio reflects compact data rows relative to multi-column index entries).

Partitioning of `resource_group_membership` by tenant scope is a candidate optimization for production scale (see Open Questions). Memory sizing and partitioning strategy are documented in DESIGN.md.

### 6.6 Data Classification

RG stores organizational hierarchy structure and opaque resource identifiers. Resource IDs (e.g., user IDs in membership links) may reference PII-containing entities in other gears, but RG treats them as opaque strings with no awareness of their content. Data classification and PII handling obligations are owned by consuming gears that own the referenced resources.

### 6.7 Audit Trail

RG operations **MUST** produce audit events via the platform audit infrastructure for security-relevant group and membership lifecycle changes. Types Registry owns type lifecycle auditing. Audit event format and retention follow platform audit defaults.

### 6.8 Reliability

- **Availability**: RG follows platform SLA for core infrastructure gears. No gear-specific availability target beyond platform defaults.
- **Recovery**: RPO/RTO follow platform defaults for stateful services with PostgreSQL persistence. No gear-specific recovery requirements.

### 6.9 API and SDK Compatibility

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-compatibility`

**Actors**: `cpt-cf-resource-group-actor-apps`, `cpt-cf-resource-group-actor-authz-plugin-consumer`

REST API **MUST** follow path-based versioning (`/resource-group/v1/` for groups/memberships, plus any host prefix). Types use the separate Types Registry API. The managed-publication migration intentionally removes RG type CRUD and its bootstrap SDK; consumers must publish custom definitions before the irreversible local catalog migration. SDK trait contracts (`ResourceGroupClient`, `PlatformResourceGroupReadApi`) are stable interfaces — breaking changes **MUST** follow platform versioning policy and require a new trait version with a migration path for consumers. Within a major version, source compatibility **MUST** be maintained.

### 6.10 Data Lifecycle

- [x] `p1` - **ID**: `cpt-cf-resource-group-nfr-data-lifecycle`

**Actors**: `cpt-cf-resource-group-actor-instance-administrator`

Data lifecycle follows platform defaults. Tenant deprovisioning **MUST** cascade-delete associated groups, memberships, and closure rows. No gear-specific retention policy beyond platform defaults. Data archival and purging are handled at platform infrastructure level.

### NFR Exclusions

- **Usability (UX)**: Not applicable — RG is a backend infrastructure gear with no user-facing UI. Consumers interact via REST API and SDK traits.
- **Operations (OPS)**: Not applicable — RG follows standard Gears deployment and monitoring patterns. No gear-specific operational requirements beyond platform defaults.
- **Compliance (COMPL)**: Not applicable — RG does not directly handle PII or regulated data. Compliance requirements are owned by consuming gears and platform-level controls.
- **Safety (SAFE)**: Not applicable — RG is a data infrastructure gear with no physical interaction or safety-critical operations.
- **Maintainability / Documentation (MAINT)**: Not applicable at PRD level — SDK trait documentation and REST API OpenAPI specification follow platform documentation standards. No gear-specific documentation requirements beyond platform defaults.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Core Client Trait

- [x] `p1` - **ID**: `cpt-cf-resource-group-interface-resource-group-client`

**Actors**: `cpt-cf-resource-group-actor-apps`, `cpt-cf-resource-group-actor-tenant-administrator`, `cpt-cf-resource-group-actor-instance-administrator`

The gear **MUST** expose a stable SDK trait (`ResourceGroupClient`) via ClientHub for group/membership lifecycle and hierarchy queries; type definitions use the Types Registry SDK. See DESIGN.md for full trait definitions and usage examples.

#### Integration Read Traits

- [x] `p1` - **ID**: `cpt-cf-resource-group-interface-integration-read-hierarchy`

**Actors**: `cpt-cf-resource-group-actor-authz-plugin-consumer`

The gear **MUST** expose a narrow read-only contract (`PlatformResourceGroupReadApi`) for consumers that need group data regardless of a caller's tenant scope (AuthZ resolver plugin, tenant-resolver RG plugin, and an AuthZ PDP): in process via ClientHub, and over the platform-plane REST routes for a consumer in another process. This trait provides hierarchy traversal, flat group listing, single-group existence lookup (`get_group`), and membership listing (`list_memberships`) — but no write operations. Its reads are resolved unscoped (they bypass `PolicyEnforcer`) so a consumer acting as the PDP does not re-enter policy evaluation. General consumers use `ResourceGroupClient` for both read and write operations.

The gear **MUST** also expose an un-gated tenant-lifecycle cleanup contract (`ResourceGroupTenantCleanup`) via ClientHub that removes every group of a given type owned by a given tenant, with its subtree, memberships and closure rows. Its callers clean up after a tenant that is already soft-deleted, and that cleanup must not depend on how a deployment's PDP treats a deleted tenant, so it bypasses `PolicyEnforcer`; it is addressed by tenant id and group type, so each gear selects only its own groups, but every selected group is removed with its whole subtree, including descendants of other types. It **MUST NOT** be reachable from the tenant plane (no bearer-authenticated or gateway-published route). Its callers run in RG's process; to let them run apart, the cleanup is planned to become an event that RG consumes itself ([#6534](https://github.com/constructorfabric/gears-rust/issues/6534)).

The gear **MUST** also expose an un-gated tenant-ownership contract (`ResourceGroupTenantOwnership`) via ClientHub that answers whether a tenant still owns a group whose type blocks tenant deletion. A group type blocks unless its publisher sets the `blocks_tenant_deletion` type trait to `false`, declaring that it removes those groups itself when the tenant is hard-deleted; a type the platform-wide registry read does not resolve as an active global type blocks. The answer **MUST NOT** depend on a caller's scope, **MUST NOT** name a group, and **MUST** be an error, not a "no", when it cannot be determined. It **MUST NOT** be reachable from the tenant plane (no bearer-authenticated or gateway-published route); out of process, its remote form is a platform-plane route (`.platform_authenticated()`) with an SDK client implementing the trait. It stays a synchronous call, since the answer can refuse a delete ([#6534](https://github.com/constructorfabric/gears-rust/issues/6534)).

Both traits are backed by the same implementation, registered in ClientHub. Gear gateway resolves configured provider and either serves from built-in data path or delegates to vendor-selected scoped plugin.

Integration read responses **MUST** be policy-agnostic and SQL-agnostic:

- Hierarchy reads **MUST** include group identity, type, tenant scope, and relative depth
- Membership reads **MUST** include group reference, resource type, and resource identifier
- Membership reads do not include `tenant_id` — callers derive tenant scope from group data obtained via hierarchy reads

See DESIGN.md for full Rust trait definitions, SDK schemas, and usage examples.

### 7.2 Authentication Modes

See `cpt-cf-resource-group-fr-jwt-auth` in section 5.9 for JWT authentication, and `cpt-cf-resource-group-fr-dual-auth-modes` for the platform-plane service-to-service path.

## 8. Use Cases

### 8.1 Types

Type definitions are owned by Types Registry; these scenarios describe how RG
consumes them.

#### Scenario: Use a Published Type

- **GIVEN** a gear published `gts.cf.core.rg.group.v2~vendor.app.branch.v1~` with
  a `parent_type` constraint allowing `gts.cf.core.rg.group.v2~vendor.app.tenant.v1~` before application `init`
- **WHEN** caller creates a group of that type under a group of the tenant type
- **THEN** RG reads the type from Types Registry and creates the group

#### Scenario: Reject Unknown or Inactive Type

- **GIVEN** no active registry type exists for the requested identifier
- **WHEN** caller creates a group, or adds a membership, using that identifier
- **THEN** the request is rejected and nothing is written

#### Scenario: Reject Malformed Type Identifier

- **GIVEN** a type identifier that is not a valid GTS type path, or is longer than 1024 characters
- **WHEN** caller uses it in a group or membership request
- **THEN** validation error naming the field

#### Scenario: Tightened Placement Rules Apply to New Writes

- **GIVEN** group `B1` of type `branch` has parent `D1` of type `department`
- **AND** the current `branch` schema excludes `department` from `parent_type`
- **WHEN** caller moves another `branch` group under a `department` group
- **THEN** the move is rejected against the current definition
- **AND** existing group `B1` is neither scanned nor rewritten

#### Scenario: Existing Instances Survive Type Deletion

- **GIVEN** groups and memberships exist for a type that is deleted in Types Registry
- **WHEN** caller reads or removes them
- **THEN** they remain readable and removable by their stored type identifiers
- **AND** creating new groups or memberships of that type is rejected

### 8.2 Groups

#### Scenario: Create Root Entity

- **GIVEN** type `tenant` accepts `parent_type: null`
- **WHEN** caller creates group with type `tenant`, name `"Acme Corp"`, no `parent_id`
- **THEN** root entity is created with self-referencing closure row (depth 0)

#### Scenario: Create Entity with Parent

- **GIVEN** parent entity `D1` of type `department`
- **AND** child type `branch` allows `department` as parent
- **WHEN** caller creates child with `parent_id = D1`
- **THEN** entity and closure rows are created (self at depth 0, parent at depth 1, transitive ancestors at depth N)

#### Scenario: Reject Create Entity with Nonexistent Parent

- **GIVEN** `parent_id` references a UUID that does not exist in `resource_group` table
- **WHEN** caller creates entity with that `parent_id`
- **THEN** `not_found` — parent group does not exist

#### Scenario: Reject Invalid Parent Type

- **GIVEN** the `team` schema allows only `branch` as its parent type
- **AND** parent entity `D1` has type `department`
- **WHEN** caller creates group of type `team` with `parent_id = D1`
- **THEN** validation fails because the `team` schema rejects `department` as a parent type

#### Scenario: Move Subtree to Valid Parent

- **GIVEN** group `B1` (type `branch`) with descendants `[T1, T2]`
- **AND** new parent `D2` (type `department`) is in a different subtree, same tenant
- **AND** `branch` allows `department` as parent
- **WHEN** caller moves `B1` to `parent_id = D2`
- **THEN** closure rows are rebuilt for `B1`, `T1`, `T2` transactionally
- **AND** all ancestor paths now go through `D2`

#### Scenario: Reject Move — Cycle Detection

- **GIVEN** hierarchy: `D1 → B1 → T1`
- **WHEN** caller attempts to move `D1` under `T1` (`parent_id = T1`)
- **THEN** `CycleDetected` — `T1` is a descendant of `D1`, so making `T1` the parent of `D1` creates a cycle

#### Scenario: Reject Move — Self-Parent

- **GIVEN** group `B1` exists
- **WHEN** caller attempts to move `B1` under itself (`parent_id = B1`)
- **THEN** `CycleDetected` — a node cannot be its own parent

#### Scenario: Reject Move — Incompatible Parent Type at New Location

- **GIVEN** group `B1` (type `branch`) currently under `D1` (type `department`)
- **AND** new target parent `T1` has type `team`
- **AND** `branch` does not allow `team` as parent
- **WHEN** caller moves `B1` to `parent_id = T1`
- **THEN** the group schema rejects the parent type and RG returns a validation error.

#### Scenario: Reject Move — Tenant Scope Change via Parent

- **GIVEN** group `B1` (type `branch`, `tenant_id = A`) currently under `D1` (`tenant_id = A`)
- **AND** new target parent `D2` belongs to `tenant_id = B`
- **WHEN** caller moves `B1` to `parent_id = D2`
- **THEN** operation is rejected — changing `parent_id` to a node in a different tenant would implicitly change tenant ownership of `B1` and its descendants, which is prohibited via API

#### Scenario: Reject Create Entity — Cross-Tenant Parent (Unrelated Tenants)

- **GIVEN** parent entity `D1` belongs to tenant `A`
- **AND** caller creates child entity in tenant `B`
- **AND** tenants `A` and `B` are not related in configured tenant hierarchy
- **WHEN** caller creates entity with `parent_id = D1`
- **THEN** operation is rejected — tenant-incompatible parent-child link

#### Scenario: Update Entity Mutable Fields

- **GIVEN** group `B1` exists with name `"Engineering"`
- **WHEN** caller updates `B1` with name `"Platform Engineering"` and `data = {"menu_bold": true}`
- **THEN** mutable fields are updated; `id` and `hierarchy.tenant_id` remain unchanged

#### Scenario: Delete Leaf Entity

- **GIVEN** group `T1` has no children and no active memberships
- **WHEN** caller deletes `T1`
- **THEN** entity and its closure rows are removed

#### Scenario: Reject Delete Entity With Children

- **GIVEN** group `B1` has children `[T1, T2]`
- **AND** `force` parameter is not set
- **WHEN** caller deletes `B1`
- **THEN** deletion is rejected — active child references exist

#### Scenario: Reject Delete Entity With Active Memberships

- **GIVEN** group `T1` has no children but has membership links `[(T1, User, R1), (T1, User, R2)]`
- **AND** `force` parameter is not set
- **WHEN** caller deletes `T1`
- **THEN** deletion is rejected — active membership references exist

#### Scenario: Reject Create Entity — Max Depth Exceeded

- **GIVEN** query profile `max_depth = 3`
- **AND** hierarchy already has depth 3: `L0 → L1 → L2 → L3`
- **WHEN** caller creates entity with `parent_id = L3` (would produce depth 4)
- **THEN** `limit_violation` — `max_depth` exceeded

#### Scenario: List Groups — Tenant Admin Sees Only Tenant-Scoped Subtree

- **GIVEN** stored hierarchy:
  ```
  T1 (tenant, tenant_id=T1)
  ├── D1 (department, tenant_id=T1)
  └── T7 (tenant, tenant_id=T7)
      ├── D2 (department, tenant_id=T7)
      └── D3 (department, tenant_id=T7)
  T9 (tenant, tenant_id=T9)
  └── D4 (department, tenant_id=T9)
  ```
- **AND** Tenant Administrator authenticates with `SecurityContext.subject_tenant_id = T7`
- **WHEN** Tenant Admin calls `GET /api/resource-group/v1/groups` without any `$filter`
- **THEN** AuthZ evaluates the request via `PolicyEnforcer` and produces `AccessScope {tenant_id IN (T7)}`
- **AND** SecureORM appends `WHERE tenant_id IN ('T7')` to the query
- **AND** response contains only groups visible to tenant `T7`: `[T7, D2, D3]`
- **AND** groups from other tenants (`T1`, `D1`, `T9`, `D4`) are not returned

#### Scenario: A Consumer Bootstraps Its Group Hierarchy

- **GIVEN** the tenant group schema is active, T1 is provisioned, and the consumer needs this hierarchy:
  ```
  T1 (type=tenant, name="Root Tenant")
  ├── T3 (type=tenant, name="Child Tenant A", parent=T1)
  └── T7 (type=tenant, name="Child Tenant B", parent=T1)
  ```
- **WHEN** the consumer looks up groups by their stable IDs and creates missing children through the RG group API
- **THEN** RG validates each child against its published group schema and records its parent and closure rows
- **AND** on a rerun the consumer reuses the existing groups.

#### Scenario: Reduced Query Profile Without Migration

- **GIVEN** stored tree exceeds newly tightened enabled limits
- **AND** no data migration was run
- **WHEN** read operation is executed
- **THEN** full stored data is returned
- **AND WHEN** violating write is attempted
- **THEN** write is rejected with `limit_violation`

### 8.3 Membership

#### Scenario: Add Membership (Tenant-Compatible)

- **GIVEN** group `G1` (tenant `A`) and resource `(User, R1)`
- **AND** caller `SecurityContext.subject_tenant_id` is compatible with tenant `A`
- **WHEN** caller invokes `add_membership` with `group_id = G1`, `resource_type = "User"`, `resource_id = "R1"`
- **THEN** membership link `(G1, User, R1)` is created
- **AND** operation remains policy-agnostic (no AuthZ decision payload)

#### Scenario: Add Membership — Multiple Resource Types in Same Group

- **GIVEN** group `G1` exists
- **WHEN** caller adds `(G1, User, U1)` then `(G1, Document, DOC1)`
- **THEN** both membership links are created — a group can have members of different resource types

#### Scenario: Reject Duplicate Membership

- **GIVEN** membership link `(G1, User, R1)` already exists
- **WHEN** caller invokes `add_membership` with same `(G1, User, R1)`
- **THEN** operation is rejected with `conflict` — membership already exists

#### Scenario: Reject Membership Add — Group Does Not Exist

- **GIVEN** `group_id` references a UUID that does not exist
- **WHEN** caller invokes `add_membership`
- **THEN** `not_found` — target group does not exist

#### Scenario: Reject Tenant-Incompatible Membership Add

- **GIVEN** group `G1` belongs to tenant `A`
- **AND** caller `SecurityContext.subject_tenant_id` resolves to tenant `B`
- **AND** tenants `A` and `B` are not related in configured tenant hierarchy
- **WHEN** caller invokes `add_membership` for group `G1`
- **THEN** operation is rejected with deterministic validation/conflict category

#### Scenario: Reject Membership Add — Resource Already Linked in Incompatible Tenant

- **GIVEN** resource `(User, R1)` has existing membership in group `G1` (tenant `A`)
- **AND** caller attempts to add `(User, R1)` to group `G2` (tenant `B`)
- **AND** tenants `A` and `B` are not related in configured tenant hierarchy
- **WHEN** caller invokes `add_membership` for `(G2, User, R1)`
- **THEN** operation is rejected — resource membership would span incompatible tenant scopes

#### Scenario: Remove Membership

- **GIVEN** membership link `(G1, User, R1)` exists
- **WHEN** caller invokes `remove_membership` with `group_id = G1`, `resource_type = "User"`, `resource_id = "R1"`
- **THEN** the link is removed

#### Scenario: Remove Nonexistent Membership

- **GIVEN** no membership link `(G1, User, R99)` exists
- **WHEN** caller invokes `remove_membership` for `(G1, User, R99)`
- **THEN** `not_found` — membership does not exist

#### Scenario: Query Memberships by Group

- **GIVEN** group `G1` has memberships `[(G1, User, U1), (G1, User, U2), (G1, Document, D1)]`
- **WHEN** caller queries memberships with `$filter=group_id eq 'G1'`
- **THEN** all three membership links are returned

#### Scenario: Query Memberships by Resource

- **GIVEN** resource `(User, U1)` is a member of groups `G1`, `G2`, `G3`
- **WHEN** caller queries memberships with `$filter=resource_type eq 'User' and resource_id eq 'U1'`
- **THEN** three membership links are returned: `(G1, User, U1)`, `(G2, User, U1)`, `(G3, User, U1)`

#### Scenario: A Consumer Bootstraps Group Memberships

- **GIVEN** deployment configuration defines membership links:
  - `(G1, User, admin-user-1)`
  - `(G1, ServiceAccount, svc-monitoring)`
  - `(G2, User, admin-user-1)`
- **WHEN** the consumer adds missing links through the RG membership API using the active member type IDs
- **THEN** RG checks the group, its bound membership schema and tenant compatibility before storing each link
- **AND** the consumer preserves existing links on a rerun.

### 8.4 Group Hierarchy (AuthZ Plugin Read Path)

#### Scenario: AuthZ Plugin Resolves Tenant Hierarchy Downward (in-process via `ClientHub`)

- **GIVEN** stored hierarchy (all groups of type `tenant` or `group`):
  ```
  T1 (tenant, tenant_id=T1)
  ├── T3 (tenant, tenant_id=T3)
  │   └── G10 (group, tenant_id=T3)
  └── T7 (tenant, tenant_id=T7)
      ├── G20 (group, tenant_id=T7)
      └── G21 (group, tenant_id=T7)
  ```
- **AND** AuthZ plugin needs to resolve which tenants/groups are visible to a user whose `subject_tenant_id = T1`
- **WHEN** plugin calls `get_group_descendants(ctx, T1, &ODataQuery::filter("type in ('tenant','group')"))` via the `PlatformResourceGroupReadApi` contract (in process through `ClientHub`; from another process over the platform-plane REST routes)
- **THEN** RG returns:
  | id  | type   | hierarchy.tenant_id | hierarchy.depth |
  |-----|--------|---------------------|-----------------|
  | T1  | tenant | T1                  | 0               |
  | T3  | tenant | T3                  | 1               |
  | T7  | tenant | T7                  | 1               |
  | G10 | group  | T3                  | 2               |
  | G20 | group  | T7                  | 2               |
  | G21 | group  | T7                  | 2               |
- **AND** plugin uses `tenant_id` from each row to build tenant-scoped AuthZ constraints
- **AND** RG returns no policy decisions — only data rows

#### Scenario: Platform Credential Admits Only the Platform Reads

- **GIVEN** caller presents the platform internal credential and no bearer
- **WHEN** caller sends `GET /resource-group/v1/platform/groups/{group_id}/descendants`
- **THEN** RG returns the rows unscoped, without AuthZ evaluation
- **WHEN** the same caller sends `POST /resource-group/v1/groups` (a tenant route)
- **THEN** `401 Unauthorized` — tenant routes require a bearer token
- **AND** a tenant bearer sent to a platform route is refused with `401 Unauthorized`

## 9. Acceptance Criteria

- [x] Dynamic type API is available with validation.
- [x] Entity hierarchy remains strict forest under all operations.
- [x] Closure-table ancestor/descendant queries are available and ordered by depth.
- [x] Subtree move/delete are supported with transactional closure updates.
- [x] Query profile (`max_depth`, `max_width`) behavior matches specified reduced-constraint rules, including disabled-limit (unlimited) mode.
- [x] RG remains AuthZ-agnostic while exposing integration read contracts.
- [x] No changes are required in existing AuthN/AuthZ resolver contracts.
- [x] Tenant-scoped constraints for AuthZ usage are enforced and tenant-incompatible links are rejected.
- [x] Integration read hierarchy rows include `tenant_id` (via `ResourceGroupWithDepth`); membership rows match REST `Membership` schema (no `tenant_id`). Callers derive membership tenant scope from group data.
- [x] `resource_group_membership` derives tenant scope from the referenced group's `tenant_id` via `group_id` JOIN, and AuthZ query path always uses effective tenant-scoped reads/SQL predicates.
- [x] Platform-admin provisioning via RG API may run without caller tenant scoping, while tenant hierarchy compatibility invariants remain enforced.
- [x] Membership operations use composite key `(group_id, resource_type, resource_id)`.
- [x] RG exposes groups, hierarchy and memberships under `/resource-group/v1/` plus the host prefix. List endpoints support OData queries. Owners publish type definitions through Types Registry.
- [x] Dedicated group depth endpoint returns relative `depth` and supports depth-based filtering.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| SQL persistence layer (database-agnostic) | durable storage for types/entities/membership/closure; no vendor-specific SQL extensions | p1 |
| toolkit/client_hub | typed inter-gear client registration/discovery | p1 |
| AuthZ Resolver gear | consumer of read contract via plugin path (optional consumer) | p1 |
| Vendor-specific RG provider (optional) | alternative backend behind same read contracts | p2 |

## 11. Assumptions

- AuthN/AuthZ gear contracts remain unchanged and are extended only via plugins/adapters.
- RG consumers depend on stable contracts (`ResourceGroupClient`, `PlatformResourceGroupReadApi`), not on a specific provider implementation.
- Resource identifiers used in memberships are stable for consumer domain.
- Operators can run explicit migration scripts when tightening enabled query profile limits.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Very deep/wide trees | degraded write performance on closure maintenance | depth/width validation, indexes, benchmark gates |
| Ambiguous ownership semantics between domains | inconsistent integration behavior | explicit type parent rules + integration contract tests |
| Misuse of RG as policy engine | boundary drift and coupling | hard boundary in contracts, architecture review checks |

## 13. Open Questions

- Should delete behavior support both `leaf-only` and `subtree-cascade` modes in v1? (REST API defines `force` query parameter for cascade control.) **Owner**: platform team. **Target**: resolve before DECOMPOSITION.
- Should `resource_group_membership` be partitioned for production scale (projected 455M rows, ~110 GB)? Partitioning strategy needs evaluation since tenant scope is derived via group FK, not stored directly. **Owner**: platform team. **Target**: resolve before production deployment.
- **Resolved by the managed Types Registry migration**: Group and member resource types are registered GTS identifiers. Declaring gears publish their types before application initialization. RG reads caller-scoped registry snapshots before type-dependent writes and validates payloads through the SDK; reads and cleanup use stored identifiers. Registry I/O remains outside RG database transactions.

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **AuthN/AuthZ Architecture**: [docs/arch/authorization/DESIGN.md](../../../../docs/arch/authorization/DESIGN.md)
- **RG Model**: [docs/arch/authorization/RESOURCE_GROUP_MODEL.md](../../../../docs/arch/authorization/RESOURCE_GROUP_MODEL.md)
