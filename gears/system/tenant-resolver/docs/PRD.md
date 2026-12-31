---
description: "Tenant Resolver provides gears with consistent access to tenant data and hierarchy information in process and over the network."
---

# PRD — Tenant Resolver

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
  - [3.1 Gear-Specific Environment Constraints](#31-gear-specific-environment-constraints)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Tenant reads](#51-tenant-reads)
  - [5.2 Callers and topologies](#52-callers-and-topologies)
  - [5.3 Plugins](#53-plugins)
  - [5.4 Developer support](#54-developer-support)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Evaluate a policy over a subtree](#evaluate-a-policy-over-a-subtree)
  - [Read the hierarchy from a process without a resolver](#read-the-hierarchy-from-a-process-without-a-resolver)
  - [Deploy a dedicated resolver](#deploy-a-dedicated-resolver)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

Tenant Resolver lets gears look up tenants, find the root, traverse the hierarchy and check ancestry
without knowing where tenants are stored. A vendor plugin maps the chosen tenant source to the
[platform tenant model](../../../../docs/arch/authorization/TENANT_MODEL.md), including lifecycle status,
parent relationships and self-management barriers.

Every gear calls the same contract. Operators can run the resolver in each host to avoid a network hop or deploy a
[remote resolver](./DESIGN.md#38-deployment-topology) to centralize access to the tenant source, serve one tree to
all consumers and update the plugin without rebuilding consumers.

### 1.2 Background / Problem Statement

Policy decisions can apply to an entire subtree, settings can be inherited from ancestors and budgets
can span descendants. These decisions require the same answer for the same tree and query, regardless
of which gear asks or where it runs.

By default, a self-managed tenant hides its subtree from its ancestors. Any authenticated platform
workload can request traversal across these boundaries. Remote calls require a workload credential.

Consumers need to distinguish a missing tenant from a failed read. Mistaking an outage for absence
can deny access or trigger deletion of a tenant's data. Acting on a partial subtree can apply a policy
to the wrong set of tenants. A whole-subtree read must therefore return all matching pages or fail.

### 1.3 Goals (Business Outcomes)

- Vendors can switch tenant sources without changing consumer gears or the answers they receive for the same tree.
- Every consumer reads the hierarchy through the SDK contract without depending on the resolver's gear crate.
- Operators can move a remote resolver without rebuilding its consumers.
- Consumers can distinguish absence from an outage and rely on whole-subtree reads to fail if incomplete.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Tenant | A node of the tenant hierarchy: an id, a name, a status, a type, a parent and the self-managed flag. |
| Root tenant | The one tenant without a parent; the platform has a single root. |
| Self-managed tenant | A tenant that manages itself; it is a barrier between its parents and its own subtree. |
| Barrier mode | Whether a hierarchy read stops at self-managed tenants (`respect`, the default) or passes through them (`ignore`). |
| Tenant source | The system from which a plugin reads tenant data. |
| Platform plane | Calls between platform workloads; no end-user identity is involved. Remote calls are authenticated by a workload credential; in-process calls carry no identity. |
| Workload credential | The platform credential by which one process authenticates to another. |
| Remote role | A resolver instance that serves the contract to other processes. Its host can advertise it in the service directory. |
| Whole-subtree read | A single consumer operation that collects every page of matching descendants or returns an error. |

## 2. Actors

### 2.1 Human Actors

#### Platform operator

**ID**: `cpt-cf-tenant-resolver-actor-operator`

- **Role**: Deploys the platform: chooses the tenant source plugin and where the resolver runs.
- **Needs**: One configuration switch per resolver instance for the remote role, and clear failures when a
  deployment is inconsistent (no plugin, wrong vendor, missing credentials).

#### Plugin author

**ID**: `cpt-cf-tenant-resolver-actor-plugin-author`

- **Role**: Connects a tenant source to the platform by implementing the plugin contract.
- **Needs**: A small contract, shared helpers for paging, and a test suite that checks conformance to the contract.

### 2.2 System Actors

#### Consumer gear

**ID**: `cpt-cf-tenant-resolver-actor-consumer-gear`

- **Role**: Reads tenant data or the hierarchy through the public contract to make decisions such as
  evaluating a policy, inheriting a setting or checking a budget.

#### Tenant resolver plugin

**ID**: `cpt-cf-tenant-resolver-actor-plugin`

- **Role**: Maps one tenant source to the Gears tenant model and implements the resolver's read contract.

#### Service directory

**ID**: `cpt-cf-tenant-resolver-actor-directory`

- **Role**: Lists the resolver instances that serve other processes, so consumers without a resolver of their own
  and without a configured endpoint find one.

## 3. Operational Concept & Environment

Runtime, lifecycle and integration patterns follow the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)
and the [authorization design](../../../../docs/arch/authorization/DESIGN.md).

### 3.1 Gear-Specific Environment Constraints

- The gear runs on the platform plane: its callers are gears and workloads, never end users.
- The platform has a single root tenant
  ([ADR-0004](../../../../docs/arch/authorization/ADR/0004-single-root-tenant-model-topology.md)).
- A plugin runs in the resolver's process; a plugin that reads another gear's store needs that gear beside it.
- Every resolver needs a REST host in its process, even one that serves no routes. A resolver in the remote role also
  needs workload credentials shared with its callers and TLS or an authenticated, encrypted mesh.
- Consumers can reach a remote resolver through the service directory or a configured endpoint. Independently,
  the resolver and its plugins need the Types Registry to publish their schemas and instances before startup.
  Each publisher needs a local registry, discovery through the directory or its own configured registry endpoint.
- The gear keeps no persistent state of its own.

## 4. Scope

### 4.1 In Scope

- Reads of tenant data and of the hierarchy through one consumer contract: a tenant, the root, a batch of tenants,
  ancestors, descendants (paged), ancestry.
- Plugin selection and delegation; the plugin contract.
- In-process and remote operation, including the remote role and its discovery through the directory.
- Helpers for consumers: whole-subtree reads, a shared test double, and the plugin conformance suite.

### 4.2 Out of Scope

- Creating, suspending, converting or deleting tenants. The tenant source handles these changes.
- A tenant-scoped Tenant Resolver API that accepts `SecurityContext` and enforces tenant-plane
  authentication and authorization. This API is deferred until a consumer needs hierarchy reads
  scoped to the caller's tenant and permissions.
- End-user authorization and restrictions on `ignore` by workload or action.
- Caching tenant answers in the resolver or SDK.
- How a tenant source retrieves each page. All sources must satisfy the same traversal and paging rules.
- Automatic checks that all resolver instances in a deployment serve the same tree.
- A gRPC projection of the contract.
- Per-operation metrics and trace correlation across local and remote reads.
- A container image and Helm chart for the dedicated resolver.

## 5. Functional Requirements

### 5.1 Tenant reads

#### Read a tenant

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-get-tenant`

The system **MUST** return a tenant's id, name, status, type, parent and self-managed flag when given its id.
Callers **MUST** be able to request the root without supplying an id. A missing tenant is reported as absent.
A root read fails if the source has zero or multiple roots.

- **Rationale**: Consumers check a tenant's status and type before acting for it, and must not mistake an outage for
  a deleted tenant.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read a batch of tenants

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-get-tenants`

The system **MUST** return the tenants of a batch of ids in one call, optionally only those in given statuses. Ids the
source does not hold are skipped; duplicates are answered once.

- **Rationale**: Consumers display and filter lists of tenants; one call per tenant would not scale.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read the ancestors of a tenant

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-ancestors`

The system **MUST** return the chain of a tenant's ancestors from its parent up, subject to the requested
[barrier mode](#uniform-plugin-behaviour).

- **Rationale**: Inheritance (settings, policies) walks up the hierarchy and must not cross a barrier unless the
  caller asks to.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read the descendants of a tenant

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-descendants`

The system **MUST** return the descendants of a tenant in pages, in pre-order with siblings ordered by id, down to an
optional depth. Depth 0 returns no descendants and depth 1 includes only direct children. Callers can specify a
[barrier mode and status filter](#uniform-plugin-behaviour).

For a stable tree, concatenating the pages **MUST** yield the same pre-order as a single traversal. Without a status
filter, every parent except the starting tenant therefore comes before its children. A status filter can leave a parent
out; its children **MUST** keep its id as their parent. If the tree changes during the read, a parent may be missing or
come after its children.

- **Rationale**: Authorization and budget checks work on subtrees; the order and the filter must be the same for
  every tenant source so that the answer does not depend on the plugin. The pre-order across pages lets a
  consumer link each page to the ones before it.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read a whole subtree

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-whole-subtree`

The system **MUST** let a consumer read every descendant of a tenant in one call that either returns the whole subtree
or fails. It **MUST** fail rather than return a subtree it could not read completely.

Callers **MUST** explicitly choose a maximum number of descendants or request all matching descendants without a count
limit; there is no default. If the subtree has more matching descendants than the chosen maximum, the read **MUST** fail
with an error that callers can distinguish from a technical failure. The starting tenant does not count towards the
maximum. A tenant returned twice counts twice.

While the hierarchy changes during the read, a tenant that stays eligible and keeps its place in the hierarchy for the
whole read is returned exactly once. Other tenants may be missed or returned. A tenant moved past the cursor after it
was returned may appear again.

- **Rationale**: A policy decision on a truncated subtree grants or denies the wrong tenants without notice. The
  right maximum depends on how the consumer uses the result, so a single limit for all consumers would reject valid
  reads.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Check ancestry

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-is-ancestor`

The system **MUST** answer whether one tenant is an ancestor of another under the requested
[barrier mode](#uniform-plugin-behaviour). A tenant is never its own ancestor. A tenant the source does not hold
is reported as absent. When both are missing, the ancestor is the one reported.

- **Rationale**: Access checks ask this question directly; consumers must not re-implement the barrier rules over
  ancestor chains.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

### 5.2 Callers and topologies

#### An answer independent of the caller

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-caller-independent`

The system **MUST** give the same answer to every caller of the same question, local or remote. Any authenticated
platform workload may read any tenant and use `ignore`.

- **Rationale**: Consumers of one tree must agree; the resolver is not where tenant visibility is decided.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### The same contract in process and remotely

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-local-and-remote`

The system **MUST** offer the same contract in the consumer's process and from a resolver in another process, with the
same answers and the same error categories. A consumer **MUST NOT** depend on where the resolver runs: with a resolver
in its process it calls it locally, otherwise it finds a resolver in the remote role through the directory or at a
configured endpoint.

- **Rationale**: Operators place the resolver per deployment; consumers are built once.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`, `cpt-cf-tenant-resolver-actor-operator`

#### Opt-in remote role

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-remote-role`

The remote role **MUST** be off by default. Only instances with this role enabled may expose
the contract over REST or register it in the directory. Enabling the role **MUST** preserve the
local binding for consumers in the same process.

Every instance **MUST** complete GTS publication before initialization. A refusal or an expired publication budget
fails startup. Mounting routes and registering in the directory **MUST NOT** trigger plugin selection.

- **Rationale**: Operators control remote access independently of local use. Directory registration tells
  callers where to send requests. A read verifies the backend.
- **Actors**: `cpt-cf-tenant-resolver-actor-operator`, `cpt-cf-tenant-resolver-actor-directory`

### 5.3 Plugins

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-plugin-delegation`

On the first call that needs a plugin, the resolver **MUST** select the locally registered plugin with the
lowest priority value for the configured vendor. The first matching instance in registry order wins a tie.
The resolver **MUST** delegate local and remote reads to the same selected plugin. If selection fails, the resolver **MUST**
return an error for that call and retry selection on the next call that needs a plugin.
The resolver and SDK clients **MUST** forward the requested hierarchy options unchanged and
**MUST NOT** filter the plugin's results.

- **Rationale**: The plugin knows how to query the vendor's tenant source and which tenants belong on each page.
- **Actors**: `cpt-cf-tenant-resolver-actor-plugin`, `cpt-cf-tenant-resolver-actor-operator`

#### Uniform plugin behaviour

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-uniform-plugins`

Given the same visible tenant tree, every plugin **MUST** return the same hierarchy in the same order and the same
set of tenants for a batch. Each plugin exposes one root and gives the same answers to every caller.

The plugin **MUST** enforce the following rules, either directly or through its tenant source.

- Under `respect` (the default), `get_ancestors` stops at and includes the first self-managed ancestor.
  A self-managed tenant has no visible ancestors.
- Under `respect`, `get_descendants` skips each self-managed descendant and its subtree. A self-managed starting
  tenant can still see its own descendants.
- Under `respect`, `is_ancestor` returns `false` if the descendant is self-managed or a barrier separates the tenants.
- Under `ignore`, all hierarchy reads cross self-managed boundaries. The ancestor chain reaches the root.
- The `get_descendants` status filter applies only to returned descendants. The starting tenant is exempt.
  Children of a non-matching tenant remain eligible. For example, an active-only query includes active
  children of a suspended tenant. An empty status filter includes every status.

Plugins **MUST** honour the requested depth and page limits. The system **MUST** provide shared paging and cursor
handling for all plugins.

- **Rationale**: Changing the tenant source must not change what consumers see.
- **Actors**: `cpt-cf-tenant-resolver-actor-plugin`, `cpt-cf-tenant-resolver-actor-plugin-author`

### 5.4 Developer support

#### Shared test double and conformance suite

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-test-support`

The system **MUST** provide a test double of the consumer contract with the real hierarchy semantics, error injection
and call counting, and a conformance suite that any plugin can run.

- **Rationale**: Consumers test against one realistic double instead of their own fakes; plugin authors check their
  plugin against the shared semantics.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`, `cpt-cf-tenant-resolver-actor-plugin-author`

## 6. Non-Functional Requirements

Project-wide baselines are in the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md) and the
[security guidelines](../../../../docs/security/SECURITY.md). The requirements below are specific to this gear.

### 6.1 Gear-Specific NFRs

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-fail-closed`

The system **MUST NOT** turn a failure into an answer: an unreachable resolver or plugin is "unavailable", never
"absent" or an empty result, and data it cannot interpret (an unknown status, an undecodable response) is an error.

- **Threshold**: Zero failure paths that return absence, an empty list or a default status; a missing resolver is
  `ServiceUnavailable`. Only a tenant-typed `NotFound` naming the requested id (either id for `is_ancestor`) counts
  as absence. A different tenant id, or a tenant `NotFound` on a root or batch read, is `Internal`. So is a success
  answer about a tenant that was not asked for.
  A source that holds no status for a tenant may define a documented default. An unrecognized status is always
  an error.
- **Rationale**: A wrong "absent" or a wrong subtree changes authorization and billing without notice.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Request observability

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-request-observability`

The resolver **MUST** expose the operation and relevant request parameters in structured logs or traces for both
local and remote calls. Hierarchy reads include the requested tenant id or pair of ids and the effective barrier
mode, including the default `respect`.

- **Threshold**: Operators can distinguish `respect` from `ignore` for every hierarchy operation. For descendant
  reads they can also identify the status filter, depth bound, page size and whether a cursor was supplied.
  The cursor value and credentials stay out of telemetry.
- **Rationale**: Operators need to explain why two requests for the same tenant returned different results.
- **Architecture Allocation**: See [DESIGN §4.3](./DESIGN.md#43-platform-plane-and-request-observability).

#### No foreign text in answers or logs

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-diagnostic-hygiene`

The system **MUST NOT** pass a plugin's or a remote peer's diagnostic text to its callers, and its clients **MUST NOT**
write a peer's text to their logs.

- **Threshold**: Zero occurrences of a synthetic marker sent by a failing peer, plugin or directory in any error a
  caller receives or any log line of the resolver or its clients, for every failure class and both bindings.
- **Rationale**: Error text from a store or a peer can carry data of other tenants or internal details.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Bounded requests

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-bounded-requests`

The system **MUST** limit the size of every batch and page, and **MUST** enforce the maximum and the deadline that a
caller sets on a whole-subtree read. When remote access is enabled, the system **MUST** reject the configuration
at startup if the request body limit is too small for the largest valid batch request encoded by the SDK.

- **Threshold**: Batches and pages have a documented maximum, and a request above it is rejected, not truncated. A page
  holds at most the requested number of descendants, or a documented default. Every page with a next cursor contains
  the requested number of descendants. The last page may be empty. A page cursor is valid only for its own query. If a
  page needs a next cursor but ends too deep in the tree for the cursor to record the position, the page fails with an
  error; it is not truncated. A whole-subtree read fails if it exceeds the caller's maximum or deadline. Ancestor chains have no limit of
  their own: their length is the depth of the tree.
- **Rationale**: Callers need predictable response sizes and must be able to send a full SDK batch over REST.
  The work needed to produce an answer depends on the tenant source.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation, §3.3 for batch limits and §4.1 for paging limits.

#### Whole-subtree cost

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-nfr-drain-cost`

On a stable tree, the system **MUST** read a whole subtree in the fewest plugin calls that pages of the maximum size
allow when no retry is needed.

- **Threshold**: On a stable tree without retries, a successful read makes one plugin call for up to
  one full page of matching descendants, including an empty result. Each additional page costs one
  more call. An exact multiple of the page size requires no extra call to detect the end.
- **Rationale**: Every page adds a source read and, for remote consumers, a network round trip.
  The cost is especially high when the source loads the entire subtree for each page.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Compatibility

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-compatibility`

The system **MUST** allow new optional fields in requests and answers without breaking consumers or plugins.

- **Threshold**: Consumers, resolvers and plugins accept messages that omit optional fields and ignore
  unknown fields. Adding an optional field preserves the encoding and meaning of all other fields.
  Adding an operation or extending the set of tenant statuses requires coordination across all parties.
  An unrecognized tenant status is always an error.
- **Rationale**: Operators need to deploy consumers, resolvers and plugins independently.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Authenticated remote calls

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-remote-authentication`

The system **MUST** refuse a remote call that does not carry a valid workload credential, or that carries an end-user
credential, before any tenant is read; the path between processes **MUST** be protected by TLS or an authenticated,
encrypted mesh.

- **Threshold**: Such a call is answered `401` and never reaches a plugin, including a barrier bypass without a
  credential.
- **Rationale**: The hierarchy of every tenant is readable through the resolver; only platform workloads may read it.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

### 6.2 NFR Exclusions

Not applicable:
- Data persistence, backup and migration: the gear keeps no persistent state.
- User interface, accessibility, localisation and user sessions: the gear is a library and an internal API with no
  end users and no sessions.
- Latency, throughput and capacity depend on the tenant source and deployment. The resolver sets no
  independent targets for them. The requirements bound response sizes
  (`cpt-cf-tenant-resolver-nfr-bounded-requests`) and plugin calls per whole-subtree read
  (`cpt-cf-tenant-resolver-nfr-drain-cost`). Source work per call can vary.
- Availability and recovery targets of its own: the gear is stateless and restarts without recovery. Its availability
  depends on its host and the tenant source. The error category may vary by plugin, but a failed read always
  returns an error (`cpt-cf-tenant-resolver-nfr-fail-closed`).

Delegated:
- The tenant source owns tenant data and controls its retention and deletion. The resolver only reads it.
- Tenant-scoped access control: the gear runs on the platform plane and serves every tenant's hierarchy by design
  (`cpt-cf-tenant-resolver-fr-caller-independent`); end-user visibility is decided by authorization.
- Transport encryption and workload credentials: provided by the platform's hosts and deployment
  (`cpt-cf-tenant-resolver-nfr-remote-authentication` states what this gear requires of them).
- Data classification: tenant ids, names, types, statuses and the hierarchy are tenant business data of the source;
  the resolver serves them only to authenticated platform workloads and stores none of them. Their classification
  and any personal data in tenant names are the source's.
- Platform operators own deployment, monitoring, log retention and access.
- The platform and its hosting environment own compliance and physical security.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Consumer contract

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-consumer-api`

- **Type**: Rust trait `PlatformTenantResolverApi` (contract version `v1`), with the whole-subtree helper
  `PlatformTenantResolverApiExt`
- **Stability**: unstable
- **Description**: `get_tenant`, `get_root_tenant`, `get_tenants`, `get_ancestors`, `get_descendants`, `is_ancestor`.
- **Breaking Change Policy**: A new method or a changed signature is a major change; new optional fields are not.

#### Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-plugin-backend`

- **Type**: Rust trait `TenantResolverPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The selected plugin implements the read operations defined by `PlatformTenantResolverApi`.
- **Breaking Change Policy**: A new method breaks every plugin and is a major change.

#### Internal REST API

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-rest`

- **Type**: REST API, internal visibility, versioned by its path
- **Stability**: unstable
- **Description**: The REST projection of the consumer contract, served by a resolver in the remote role.
- **Breaking Change Policy**: A breaking change gets a new version of the path.

### 7.2 External Integration Contracts

#### Plugin specification

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-contract-plugin-spec`

- **Direction**: required from client
- **Protocol/Format**: GTS type `gts.cf.toolkit.plugins.plugin.v1~cf.core.tenant_resolver.plugin.v1~`, with vendor and
  priority
- **Compatibility**: Instances are selected by vendor; the type evolves by GTS minor versions.

## 8. Use Cases

### Evaluate a policy over a subtree

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-usecase-subtree-policy`

**Actor**: `cpt-cf-tenant-resolver-actor-consumer-gear`

**Preconditions**:
- A resolver is reachable, in the consumer's process or in the remote role.

**Main Flow**:
1. The consumer asks for the whole subtree of a tenant, respecting barriers.
2. The resolver answers page by page from its plugin; the consumer's helper joins the pages.
3. The consumer evaluates the policy over the complete subtree.

**Postconditions**:
- The decision covers every tenant that stayed eligible and kept its place in the subtree during the read.

**Alternative Flows**:

| Scenario | Read result | Consumer |
|----------|-------------|----------|
| The resolver is unreachable or a page fails | Unavailable or an error | Denies or retries; never decides on part of the subtree |
| The subtree has more descendants than the caller's maximum | A specific error, distinct from technical failures | Rejects the operation; never decides on part of the subtree |
| The tenant does not exist | Absent | Handles the missing tenant |

### Read the hierarchy from a process without a resolver

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-usecase-remote-consumer`

**Actor**: `cpt-cf-tenant-resolver-actor-consumer-gear`

**Preconditions**:
- The operator runs a resolver in the remote role, and both processes share a workload credential.

**Main Flow**:
1. The consumer's process starts without a resolver and finds one in the directory.
2. The consumer calls the contract as it would locally; the call goes to the remote resolver with the process's
   workload credential.
3. The consumer gets the same answer an in-process resolver would give.

**Postconditions**:
- The consumer never learned where the resolver runs.

**Alternative Flows**:

| Scenario | Consumer's process | Calls |
|----------|--------------------|-------|
| No resolver is listed yet | Not ready, unless it calls a configured endpoint | Unavailable until one appears; with a configured endpoint they go to that endpoint and do not need the directory |
| The credential is missing or wrong | Readiness does not depend on it | Refused as unauthenticated |

### Deploy a dedicated resolver

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-usecase-dedicated`

**Actor**: `cpt-cf-tenant-resolver-actor-operator`

**Preconditions**:
- The dedicated resolver includes a plugin for the configured vendor and has access to the tenant source.
- Both the resolver and the plugin can reach the Types Registry. The host advertises through the service directory
  for this scenario, and consumers have matching workload credentials.

**Main Flow**:
1. The operator enables the remote role on a resolver in its own process.
2. The resolver starts serving and the directory lists it.
3. A consumer sends a read. The resolver selects its plugin and delegates the read.

**Postconditions**:
- Consumers that discover this instance or use its configured endpoint read the dedicated resolver's tree.

**Alternative Flows**:

| Scenario | Resolver | Directory |
|----------|----------|-----------|
| No plugin matches the vendor | Returns `ServiceUnavailable` on reads | Keeps it listed |
| Types Registry is unreachable during GTS publication | Retries within the publication budget, then fails startup | Does not list it |
| Types Registry becomes unreachable during plugin selection | Returns `ServiceUnavailable` and retries selection on the next read | Keeps it listed |

## 9. Acceptance Criteria

**Contract and answers**

- [ ] Every read returns the same result in process and through a remote resolver for the same tree and options.
- [ ] The contract tells a missing tenant, an unavailable resolver and an invalid request apart, and no consumer turns
      a failure into absence or an empty answer.
- [ ] A whole-subtree read returns, exactly once, every tenant that stays eligible and keeps its place for the whole
      read, or fails. On a stable tree without retries it makes one plugin call when the eligible descendants fit one
      page of the maximum size and two when there is one descendant more.
- [ ] A whole-subtree read with a maximum succeeds when the subtree has exactly that many descendants and fails with a
      specific error when it has one more. A read without a count limit never fails because of the number of
      descendants.
- [ ] Neither the resolver nor its clients cache tenant answers, and remote answers are marked not to be stored; an
      answer is read from the source on each call, with the source's own consistency (pages are not a snapshot).

**Plugins**

- [ ] Every plugin passes the shared conformance suite; changing the plugin does not change the answers on the same
      tree.
- [ ] For every multi-node plugin, the concatenated pages are the pre-order with siblings by id, including on a tree
      where it differs from the id order and when the status filter leaves a parent out.
- [ ] With several plugins of the configured vendor, the one with the lowest priority value answers.
      With none, both local and remote reads return `ServiceUnavailable`.
- [ ] Enabling REST leaves selection until first use. After a selection failure the next read can recover
      without a restart.
- [ ] The test double passes the plugin conformance suite.

**Remote access and security**

- [ ] A remote call without a valid workload credential, or with an end-user credential, is refused before any read.
- [ ] With the remote role disabled, the resolver serves only local callers and stays out of the directory.
      Enabling it allows remote calls while local callers retain their in-process binding.
- [ ] With the remote role enabled, the resolver starts and accepts a full batch with all statuses when the
      body limit equals the SDK-encoded request size. Lowering the limit by one byte prevents startup.
- [ ] Local and remote hierarchy reads expose the operation, tenant ids and effective barrier mode in logs or traces.
      Descendant reads also expose the filter, depth and paging parameters without the cursor value.
- [ ] No diagnostic text of a plugin, a peer or the directory reaches a caller or a log of the resolver or its
      clients.

**Documentation**

- [ ] The SDK, gear and plugin READMEs describe the contract, the platform plane and the `ignore` rule, paging and its
      guarantees, the absence of tenant answer caching, and local and remote access. OpenAPI describes every
      REST operation and error.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| Types Registry | Admits GTS publications and lists plugin instances for selection | p1 |
| Service directory | Lists resolvers in the remote role for consumers in other processes | p1 |
| REST host (api-gateway or the out-of-process host) | Required in every resolver's process; serves the routes of the remote role and validates workload credentials | p1 |
| Tenant source | Provides tenant data to the selected plugin | p1 |

## 11. Assumptions

- The platform has a single root tenant, and every resolver instance of a deployment serves the same tree.
- Production deployments support both local and remote calls. Operators choose a
  [deployment topology](./DESIGN.md#38-deployment-topology) that meets their requirements and
  [placement and packaging constraints](./DESIGN.md#46-known-limitations).
- Callers are platform workloads; end users never call the resolver directly.
- Consumers tolerate a read of a hierarchy that changes during the read: pages are not a snapshot.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Any authenticated platform workload can bypass barriers | A compromised workload can read every tenant's hierarchy | Restrict remote access to authenticated platform workloads and monitor the caller and effective barrier mode. |
| A large subtree requires many page reads | Policy decisions can exceed their deadline | Minimise plugin calls for each traversal (`cpt-cf-tenant-resolver-nfr-drain-cost`) and apply a deadline when the operation has a time limit. |
| A consumer reads a very large subtree without a count limit | Memory use, read time and load on the tenant source grow with the subtree | Consumers set a maximum or a deadline when their operation has one |
| Instances of one deployment serve different trees | Consumers disagree on the hierarchy | Operators configure the same source and verify that representative hierarchy reads agree across instances. |
| An out-of-process host runs Tenant Resolver as a secondary application gear | Consumers cannot discover it through the directory | Run Tenant Resolver as the root gear or use a server host connected to the directory |
| Every remote replica becomes unreachable | Remote reads fail because the resolver and SDK cache no tenant answers | Run multiple replicas or embed the resolver where consumers need independent access to the source. |
| A consumer treats a status filter as a traversal boundary | A policy can include active descendants of suspended tenants that the caller expected to exclude | Check policy assumptions against the [status filter and barrier rules](#uniform-plugin-behaviour). |

## 13. Open Questions

There are no open questions about the requirements in scope.

## 14. Traceability

- [Tenant Resolver design](./DESIGN.md)
- [Platform ADRs](./DESIGN.md#key-adrs) and [design rationale](./DESIGN.md#44-design-rationale)
