---
description: "Product requirements for the Tenant Resolver gear: tenant data and hierarchy reads for gears, in process and through a remote resolver, over a vendor plugin."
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

Tenant Resolver answers questions about tenants for the rest of the platform: what a tenant is, which tenant is the
root, which tenants lie above or below a tenant, and whether one tenant is an ancestor of another. The
[tenant model](../../../../docs/arch/authorization/TENANT_MODEL.md) defines the hierarchy and its barriers; the
resolver is how gears read it without knowing where the tenants are stored.

Gears is vendor-agnostic. Vendors can keep tenants in their existing system or use the built-in
[Account Management gear](../../account-management/docs/PRD.md). A plugin maps the chosen source to the Gears
tenant model. For example, a vendor could write a plugin that reads tenant IDs and names from Microsoft Entra ID
and applies the vendor's rules for hierarchy, lifecycle status and self-management.

Every gear calls the same contract. Operators can run the resolver in each host to avoid a network hop or deploy a
[remote resolver](./DESIGN.md#38-deployment-topology) to centralize access to the tenant source, serve one tree to
all consumers, audit callers by workload identity and update the plugin without rebuilding consumers.

### 1.2 Background / Problem Statement

Authorization, settings, quotas, billing and credentials all depend on the tenant hierarchy: a policy decision needs
the subtree of a tenant, a setting is inherited from ancestors, a budget is checked across descendants. These gears
run in one process or in many, so the hierarchy has to be readable both in process and over the network, with the
same answers.

A hierarchy read meets barriers: a self-managed tenant hides its subtree from its parents unless the caller asks to
pass through. In this version any authenticated platform workload may ask, and a call from another process must carry
a workload credential; restricting who may pass is a later change. The answer must not depend on who asks over which path, or two consumers of the same tree would
disagree. Subtrees can be large, so a read must be bounded, and a caller that needs the whole subtree must get all of
it or an error, never a silently truncated list.

Consumers must tell "the tenant does not exist" from "the resolver could not answer". Treating an outage as absence
denies access or deletes data for a tenant that exists; treating it as an empty result widens or narrows a policy
without anyone noticing.

### 1.3 Goals (Business Outcomes)

- Vendors can switch tenant sources without changing consumer gears or the answers they receive for the same tree.
- Every gear reads the hierarchy through one contract, without knowing whether the resolver runs in its process or
  in another one. In this release every consumer gear uses that contract and none depends on the resolver's crate.
- An operator can move the resolver into its own process, or into a service that also hosts other gears, by
  configuration: a consumer process that runs no resolver of its own reaches a remote one without being rebuilt.
- No failure path yields a wrong answer: an outage is never reported as absence, and a partial subtree is never
  returned as a whole one.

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
| Remote role | A resolver instance that serves the contract to other processes and is listed in the service directory. |
| Whole-subtree read | Reading every page of a subtree and joining them into one list ("drain" in the code). |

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

- **Role**: Reads tenant data or the hierarchy through the resolver's public contract. Consumers include the policy
  decision point, settings-service, policy-engine, license-enforcement, oagw, credstore, model-registry, construct,
  graph-storage, ledger and orders.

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
  needs workload credentials shared with its callers, and the service directory unless its consumers are configured
  with its endpoint. The network path to it is TLS or an authenticated, encrypted mesh.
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
- Deciding who may see a tenant: the resolver answers any authenticated platform workload; gating
  `ignore` by workload or action is planned separately
  ([issue #5830](https://github.com/constructorfabric/gears-rust/issues/5830), related AuthN workload controls
  [#6440](https://github.com/constructorfabric/gears-rust/issues/6440),
  [#6441](https://github.com/constructorfabric/gears-rust/issues/6441)).
- Reuse of hierarchy reads: an opt-in cache in the SDK comes in the next change
  ([issue #6529](https://github.com/constructorfabric/gears-rust/issues/6529)). Gears that need reuse today
  keep their own caches.
- Native paging in the tenant sources; every page is answered from the whole subtree.
- A check that every resolver instance of a deployment serves the same tree.
- A gRPC projection of the contract ([issue #6688](https://github.com/constructorfabric/gears-rust/issues/6688)).
- Per-operation metrics and trace correlation across embedded and remote reads
  ([issue #6689](https://github.com/constructorfabric/gears-rust/issues/6689)).
- A container image and Helm chart for the dedicated resolver
  ([issue #6307](https://github.com/constructorfabric/gears-rust/issues/6307)).

## 5. Functional Requirements

### 5.1 Tenant reads

#### Read a tenant

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-get-tenant`

The system **MUST** return a tenant's data (id, name, status, type, parent, self-managed flag) by its id, and the root
tenant without an id. A tenant the source does not hold is reported as absent, distinctly from every other failure.

- **Rationale**: Consumers check a tenant's status and type before acting for it, and must not mistake an outage for
  a deleted tenant.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read a batch of tenants

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-get-tenants`

The system **MUST** return the tenants of up to 1000 ids in one call, optionally only those in given statuses. Ids the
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
optional depth. Callers can specify a [barrier mode and status filter](#uniform-plugin-behaviour).

- **Rationale**: Authorization and budget checks work on subtrees; the order and the filter must be the same for
  every tenant source so that the answer does not depend on the plugin.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

#### Read a whole subtree

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-whole-subtree`

The system **MUST** let a consumer read every descendant of a tenant in one call that either returns the whole subtree
or fails. It **MUST** fail rather than return a subtree it could not read completely. While the hierarchy changes
during the read, a tenant that stays eligible and keeps its place in the hierarchy for the whole read is returned
exactly once; a tenant created, deleted, moved or changing status meanwhile may be missed or returned.

- **Rationale**: A policy decision on a truncated subtree grants or denies the wrong tenants without notice.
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

#### Audit of barrier bypass

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-ignore-audit`

The system **MUST** record every read with `ignore`: the operation, the tenant ids, and the caller's workload identity
when the call came from another process.

- **Rationale**: Passing through a barrier is the sensitive case; it must be traceable to the caller until it can be
  restricted.
- **Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`, `cpt-cf-tenant-resolver-actor-operator`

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

The system **MUST** serve other processes only from an instance the operator has enabled for it, and only after that
instance has selected its plugin; only such instances are listed in the directory. An instance whose configured vendor
has no valid plugin **MUST** fail to start; while the plugin registry is unreachable it **MUST** keep trying and not
serve.

- **Rationale**: A resolver embedded for local callers must not attract remote traffic, and a misconfigured remote
  resolver must be visible at start-up.
- **Actors**: `cpt-cf-tenant-resolver-actor-operator`, `cpt-cf-tenant-resolver-actor-directory`

### 5.3 Plugins

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-fr-plugin-delegation`

The resolver **MUST** select the plugin with the lowest priority value for the configured vendor and delegate
every read to it. The resolver and SDK clients **MUST** forward the requested hierarchy options unchanged and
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
- The `get_descendants` status filter applies only to returned descendants. The starting tenant is exempt, and
  children of a non-matching tenant remain eligible.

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
  `ServiceUnavailable`, and only a tenant-typed `NotFound` counts as absence. A source that holds no status for a
  tenant may define a documented default. An unrecognized status is always an error.
- **Rationale**: A wrong "absent" or a wrong subtree changes authorization and billing without notice.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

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

The system **MUST** bound every batch, page and whole-subtree read.

- **Threshold**: At most 1000 ids per batch. A page request asks for 1 to 5000 descendants (500 by default) and gets at
  most that many, possibly none. A page cursor is valid only for its own query and records a position at most 256
  levels below the starting tenant; a deeper position fails the page with an error. A whole-subtree read fails past
  100 000 descendants, and past a deadline when the caller sets one. A remote batch request body is limited (64 KiB by
  default). A request over a bound is rejected, not truncated. Ancestor chains have no limit of their own: their
  length is the depth of the tree.
- **Rationale**: One caller must not exhaust the resolver or the tenant source.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Whole-subtree cost

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-nfr-drain-cost`

The system **MUST** read a whole subtree of up to 5000 tenants with one call to the plugin.

- **Threshold**: A successful whole-subtree read without retries makes one plugin call per started 5000 descendants:
  one call for 0 to 5000, two for 5001 to 10 000. Each call loads the subtree from the tenant source again, so the
  total load grows with the subtree size times the number of pages.
- **Rationale**: Most subtrees fit one page; larger ones pay a known cost until sources page natively.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Compatibility

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-nfr-compatibility`

The system **MUST** allow new optional fields in requests and answers without breaking consumers or plugins.

- **Threshold**: After optional fields are added, consumers and plugins built against the earlier version keep
  working without changes, an older resolver serves requests that carry fields it does not know, and released wire
  forms do not change. A new operation or a new tenant status is a coordinated change of all parties.
- **This version**: This release replaces the consumer and plugin interfaces. All consumers migrate in the same
  release. The resolver serves the same tree to every caller. The status filter in `get_descendants` applies only
  to the tenants returned, so a query for `active` includes active descendants of suspended tenants. An unknown
  tenant status causes an error.
- **Rationale**: Consumers, resolvers and plugins are released separately.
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
- Latency, throughput and capacity targets: none in this version, because every page is answered from the whole
  subtree until the sources page natively. `cpt-cf-tenant-resolver-nfr-bounded-requests` bounds what a request
  returns, not the work behind it: a page of one tenant still loads the whole subtree. The cost of a whole-subtree read
  is stated by `cpt-cf-tenant-resolver-nfr-drain-cost`.
- Availability and recovery targets of its own: the gear is stateless and restarts without recovery. Its availability
  depends on its host and the tenant source. The error category may vary by plugin, but a failed read always
  returns an error (`cpt-cf-tenant-resolver-nfr-fail-closed`).

Delegated:
- The tenant source owns tenant data and controls its retention and deletion. The resolver only reads it.
- Retention of and access to audit records: the audit is written to the platform's log pipeline, and its retention
  and access are owned by the platform's logging operations.
- Tenant-scoped access control: the gear runs on the platform plane and serves every tenant's hierarchy by design
  (`cpt-cf-tenant-resolver-fr-caller-independent`); end-user visibility is decided by authorization.
- Transport encryption and workload credentials: provided by the platform's hosts and deployment
  (`cpt-cf-tenant-resolver-nfr-remote-authentication` states what this gear requires of them).
- Data classification: tenant ids, names, types, statuses and the hierarchy are tenant business data of the source;
  the resolver serves them only to authenticated platform workloads and stores none of them. Their classification
  and any personal data in tenant names are the source's.
- Operation and monitoring: deploying, scaling and monitoring resolver instances belongs to the platform's operators;
  the gear emits logs and its audit records, and metrics are deferred (§4.2).
- Compliance and physical security: owned by the platform and its hosting; the gear adds no requirement of its own
  beyond the audit of `ignore` reads.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Consumer contract

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-consumer-api`

- **Type**: Rust trait `TenantResolverApi` (contract version `v1`), with the whole-subtree helper
  `TenantResolverApiExt`
- **Stability**: unstable
- **Description**: `get_tenant`, `get_root_tenant`, `get_tenants`, `get_ancestors`, `get_descendants`, `is_ancestor`.
- **Breaking Change Policy**: A new method or a changed signature is a major change; new optional fields are not.

#### Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-plugin-backend`

- **Type**: Rust trait `TenantResolverPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The selected plugin implements the read operations defined by `TenantResolverApi`.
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
- The tenant source plugin is configured and its vendor matches the resolver's.

**Main Flow**:
1. The operator enables the remote role on a resolver in its own process.
2. The resolver selects its plugin and starts serving; the directory lists it.
3. Consumers in other processes reach it.

**Postconditions**:
- Every consumer without a resolver of its own reads the dedicated resolver's tree.

**Alternative Flows**:

| Scenario | Resolver | Directory |
|----------|----------|-----------|
| No plugin matches the vendor | Fails to start with the reason | Never lists it |
| The plugin registry is unreachable | Waits and retries | Does not list it yet |

## 9. Acceptance Criteria

**Contract and answers**

- [ ] Every read returns the same result in process and through a remote resolver for the same tree and options.
- [ ] The contract tells a missing tenant, an unavailable resolver and an invalid request apart, and no consumer turns
      a failure into absence or an empty answer.
- [ ] A whole-subtree read returns, exactly once, every tenant that stays eligible and keeps its place for the whole
      read, or fails; without retries it makes one plugin call for up to 5000 descendants and two for 5001.
- [ ] Neither the resolver nor its clients cache tenant answers, and remote answers are marked not to be stored; an
      answer is read from the source on each call, with the source's own consistency (pages are not a snapshot).

**Plugins**

- [ ] Every plugin passes the shared conformance suite; changing the plugin does not change the answers on the same
      tree.
- [ ] With several plugins of the configured vendor, the one with the lowest priority value answers; with none, a
      resolver in the remote role does not start.
- [ ] The test double passes the plugin conformance suite.

**Remote access and security**

- [ ] A remote call without a valid workload credential, or with an end-user credential, is refused before any read.
- [ ] Only resolvers in the remote role are listed in the directory; an embedded resolver serves only its process.
- [ ] Every `ignore` read that reaches the resolver produces one audit record naming the operation, the tenant ids
      and the caller.
- [ ] No diagnostic text of a plugin, a peer or the directory reaches a caller or a log of the resolver or its
      clients.

**Documentation**

- [ ] The SDK, gear and plugin READMEs describe the contract, the platform plane and the `ignore` rule, paging and its
      guarantees, that nothing is cached, and the deployment variants; the REST API is described by OpenAPI with
      every error.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| Types registry | Holds the plugin instances the resolver selects from | p1 |
| Service directory | Lists resolvers in the remote role for consumers in other processes | p1 |
| REST host (api-gateway or the out-of-process host) | Required in every resolver's process; serves the routes of the remote role and validates workload credentials | p1 |
| Tenant source | Provides tenant data to the selected plugin | p1 |

## 11. Assumptions

- The platform has a single root tenant, and every resolver instance of a deployment serves the same tree.
- Embedded and remote resolvers are both supported production deployments. Operators choose the
  [variant](./DESIGN.md#38-deployment-topology) by their requirements, within the
  [current placement and packaging limits](./DESIGN.md#46-known-limitations).
- Callers are platform workloads; end users never call the resolver directly.
- Consumers tolerate a read of a hierarchy that changes during the read: pages are not a snapshot.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Any platform workload can bypass barriers | A compromised or careless workload reads every tenant's hierarchy | Remote calls need a workload credential; every bypass is audited; gating is planned ([#5830](https://github.com/constructorfabric/gears-rust/issues/5830)) |
| A whole-subtree read of a large tree is slow | Policy decisions on large tenants slow down | Pages of 5000, so up to 5000 tenants is one source load; every further page loads the whole subtree again (`cpt-cf-tenant-resolver-nfr-drain-cost`); native paging in the sources is a later step |
| Instances of one deployment serve different trees | Consumers disagree on the hierarchy | Operators configure one plugin and source per deployment; a check is a later step |
| A resolver hosted inside an out-of-process service is not discoverable | Remote consumers cannot reach it | Use a server host or the dedicated out-of-process binary |
| Every replica of a remote resolver becomes unreachable | Remote consumers' hierarchy reads fail; neither the SDK nor the resolver caches answers in this version, and only a gear's own cache (credstore v1, model-registry) can answer within its window | Run several replicas; keep latency- or availability-critical consumers on an embedded resolver beside the source |
| Behaviour changes for existing deployments (`cpt-cf-tenant-resolver-nfr-compatibility`) | Policies may now include active descendants of suspended tenants. Deployments that inferred tenants from caller identities may omit tenants from the shared tree. | Migrate consumers together, verify that the tree includes all expected tenants and document the behaviour changes in migration guides and commit messages. |

## 13. Open Questions

- None blocking this version. Follow-ups are listed in §4.2.

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: none for this gear yet; the decisions of this version are recorded in DESIGN.
