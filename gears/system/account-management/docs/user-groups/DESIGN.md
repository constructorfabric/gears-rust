---
description: "RBAC storage, management and evaluation of native access groups with AM-coordinated user and tenant retirement."
status: draft
date: 2026-12-25
---

# Technical Design — RBAC Access Groups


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
  - [4.1 Operations and data protection](#41-operations-and-data-protection)
  - [4.2 Measurement](#42-measurement)
  - [4.3 Verification in gears-rust](#43-verification-in-gears-rust)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-user-groups-design-native-membership`

## 1. Architecture Overview

### 1.1 Architectural Vision

The proposed owner of an access group is the gear that grants its roles. RBAC manages flat groups, direct memberships and assignments in one store. Account Management (AM) manages users and tenants, verifies identities through its identity provider (IdP) and coordinates retirement. Resource Group (RG) continues to group resources for scopes.

This is a design for new installations. [RBAC #4736](https://github.com/constructorfabric/gears-rust/pull/4736) currently proposes an RG reader. [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) assumes AM ownership. Both need reconciliation under [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) before implementation. This document stays under AM during review because it changes AM's delegation and lifecycle contracts. No migration or running API changes in this PR.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|---|---|
| `cpt-cf-user-groups-fr-ownership` (UG-01) | Route all mutations through the RBAC service. Only its repository changes native state. |
| `cpt-cf-user-groups-fr-group-identity` (UG-02) | Keep groups flat and enforce a unique name per tenant in the store. |
| `cpt-cf-user-groups-fr-eligibility` (UG-03) | Use the IdP point read and check retirement before committing. |
| `cpt-cf-user-groups-fr-delegation` (UG-04) | Check grant authority on additions. Serialize with assignment changes and reject unsupported policies. |
| `cpt-cf-user-groups-fr-direct-membership` (UG-05) | Read direct links and leave grant scopes and barriers to authorization. |
| `cpt-cf-user-groups-fr-revocation` (UG-06) | Read committed membership from the primary and invalidate stale additions. |
| `cpt-cf-user-groups-fr-retirement` (UG-07) | Serialize group deletion locally. Block retired users before IdP deletion. |
| `cpt-cf-user-groups-fr-management` (UG-08) | Share scoped predicates between the RBAC routes and SDK. |
| `cpt-cf-user-groups-fr-isolation` (UG-09) | Isolate direct links in RBAC and select one authority per deployment. |
| `cpt-cf-user-groups-fr-audit` (UG-10) | Capture the verified actor and audit intent with the mutation. |
| `cpt-cf-user-groups-fr-trusted-reads` (UG-12) | Use the restricted reader without a public permission check or profile dependencies. |
| `cpt-cf-user-groups-fr-viewer-names` (UG-13) | Ask the policy with the viewer first, then read from the IdP or the store. One refusal for every tenant without an answer. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|---|---|---|---|---|
| `cpt-cf-user-groups-nfr-read-latency` (UG-P1) | Membership read latency | Indexed reader | Use the reverse index without RG hydration. | Hold user memberships and load constant, compare repeated p95 measurements. |
| `cpt-cf-user-groups-nfr-query-bound` (UG-P2) | Bounded membership reads | Membership index | Fetch all eligible direct IDs in one query. | Count database calls across cardinalities and at the configured maximum. |
| `cpt-cf-user-groups-nfr-point-reads` (UG-P3) | Large-tenant identity checks | IdP adapter | Read a user by ID within the known tenant. | Count point and list calls with an instrumented provider. |
| `cpt-cf-user-groups-nfr-retry-safety` (UG-P4) | Failure and retry safety | RBAC service and reader | Commit replay state with the change and fail closed on partial reads. | Replay after removal and inject partial responses. |
| `cpt-cf-user-groups-nfr-rg-independence` (UG-P5) | Resource Group fault isolation | Trusted reader | Keep RG outside direct membership resolution. | Inject RG failures and compare complete results with the baseline. |

#### Key ADRs

| ADR ID | Decision Summary |
|---|---|
| `cpt-cf-account-management-adr-user-group-ownership` | [ADR-0009](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md) proposes exclusive RBAC ownership of native changes. |
| `cpt-cf-account-management-adr-flat-user-groups` | [ADR-0011](../ADR/0011-cpt-cf-account-management-adr-flat-user-groups.md) keeps native groups flat. |

### 1.3 Architecture Layers

```text
Tenant client  -> RBAC management -> PolicyEnforcer -> PDP -> RBAC evaluator
                         |                                      |
                         +-> AM identity check -> IdP           |
                         |                                      |
                         +-> RBAC store <-----------------------+
AM retirement  -> RBAC lifecycle handler -> RBAC store
```

Each arrow represents a call or local data access. The evaluator reads local state without re-entering the management API. The two platform handlers terminate at the data they own.

- [ ] `p3` - **ID**: `cpt-cf-user-groups-tech-rbac-stack`

| Layer | Responsibility | Technology |
|---|---|---|
| Presentation | Scope requests, check permissions and map errors | ToolKit REST and typed Rust SDK |
| Application | Coordinate membership changes, grant checks and cleanup | RBAC services and AM lifecycle hooks |
| Domain | Enforce eligibility, unique names and revocation | Native group and membership rules |
| Infrastructure | Persist local changes and read authoritative identities | SecureConn, PostgreSQL or SQLite, AM verification client |

## 2. Principles & Constraints

### 2.1 Design Principles

#### One authority for membership changes

- [ ] `p1` - **ID**: `cpt-cf-user-groups-principle-one-writer`

All supported mutation paths share RBAC checks. Only the RBAC repository writes native tables. Direct links alone confer group roles. RG still owns resource scopes.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

#### Distinct visibility guarantees

- [ ] `p1` - **ID**: `cpt-cf-user-groups-principle-read-isolation`

Profile visibility cannot determine whether a grant exists. Expose only complete, current membership facts to the authorization consumer and preserve caller visibility on all listings.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

### 2.2 Constraints

#### Tenant-qualified identities

- [ ] `p1` - **ID**: `cpt-cf-user-groups-constraint-tenant-context`

RBAC stores tenant-qualified references to members. AM retains its [identity boundaries](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md#affected-decisions). The IdP owns the binding. Never infer identity or ownership from group links. Verify a known user's home tenant before adding a link.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

#### Deployment compatibility

- [ ] `p1` - **ID**: `cpt-cf-user-groups-constraint-deployment`

All native membership and assignment writers must share one transactional authority. A deployment selects a single group source. See [services in Platform 1.0](#services-in-platform-10) and the [transition plan](#resource-group-and-vendors).

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: GTS identity and resource types, UUID references and typed Rust projections.

**Location**: Proposed RBAC domain and [proposed records](#37-database-schemas--tables).

**Core Entities**:

- [ ] `p1` - **ID**: `cpt-cf-user-groups-entity-user-group`
- [ ] `p1` - **ID**: `cpt-cf-user-groups-entity-direct-membership`

| Entity | Description | Schema |
|---|---|---|
| Access group | Tenant-owned role recipient with a name unique in the tenant | [Group record](#table-access_groups) |
| Direct membership | One link to an eligible user | [Membership record](#table-access_group_memberships) |

**Relationships**: A group can have many direct members. Each user may join multiple groups in their home tenant. A group never contains another group.

#### Fabric principal model

Use the [agreed ownership split](https://github.com/constructorfabric/gears-rust/issues/5446#issuecomment-6415202867) in [epic #5505](https://github.com/constructorfabric/gears-rust/issues/5505). The following contracts are planned under [#5506](https://github.com/constructorfabric/gears-rust/issues/5506). Their registration and the Rust representation of `subject_type` remain with that work.

| Owner | Canonical type | Use here |
|---|---|---|
| `toolkit-gts` | `gts.cf.core.identity.principal.v1~` | Abstract base. It cannot identify a concrete caller. |
| `account-management-sdk` | `gts.cf.core.identity.principal.v1~cf.core.identity.user.v1~` | A verified user or admitted user subtype can participate in direct membership. |
| `account-management-sdk` | `gts.cf.core.identity.principal.v1~cf.core.identity.service_account.v1~` | Service accounts may receive direct role assignments and cannot join access groups. |

The [Fabric authorization design](../../../../../docs/arch/authorization/DESIGN.md) identifies the authenticated caller as the subject. [VerifiedPrincipal](../../../../../docs/arch/authorization/ADR/0005-verified-principal-request-extension.md) carries verified claims. RBAC can also assign roles to a group. A group is an assignment target only. Its resource type does not extend the authenticated principal hierarchy. RBAC management resources, OAuth client IDs and principal types retain distinct meanings.

[Authentication normalization](https://github.com/constructorfabric/gears-rust/issues/5507) owns issuer-specific mappings and validation. Consumers use the resulting trusted classification and recognized derivation rules under [#5508](https://github.com/constructorfabric/gears-rust/issues/5508). Preserve the concrete type, including custom subtypes. A delegated credential retains its verified owner's identity. Never infer a user from a credential kind, a string suffix or a UUID.

The application supplies the registered schemas and trusted classification at the integration boundary. An alternative deployment can do so without running the native AM gear. The read contract defines no second principal enum or registry. Domain mappings such as quota and licensing stay with their owners. Before enabling grants to access groups, verify that authentication and the IdP adapter agree on user classification. An unsupported classification cannot enable user access.

#### Tenant and identity references

A user reference is the home tenant and the user ID together. It is a lookup key. It carries no authority and cannot classify a principal. Keep the concrete principal type on the original actor or verified context. A UUID alone does not tell a provider which tenant or IdP context to use. Use distinct types for user IDs and group IDs in every contract, so that one cannot be passed for the other.

The [SecurityContext](../../../../../libs/toolkit-security/src/context.rs) identifies the caller. The explicit `tenant_id` of a request selects the tenant whose users and groups are read. An authorized parent administrator can look up a child tenant's user. A resource's tenant determines the scope of access to that resource and cannot substitute for the home tenant of a user.

Back user and group IDs with stable UUIDs. The user ID must match the authenticated subject ID for that user. Never link accounts by matching names or email addresses. Service accounts are a separate kind and cannot join access groups in v1. A group ID is never sufficient evidence of a user's identity.

#### Stored actor references

For new `created_by`, `updated_by` and audit actor references, capture `subject_id`, `subject_type` and `subject_tenant_id` from the verified writer's context. Store the actor separately from the affected resource and user. Preserve the concrete canonical subject type. Leave missing or unknown historical types unresolved. If the actor tenant is missing, keep the record without a resolved name and never guess the tenant. Use the [names for a viewer](#names-for-a-viewer) for display only.

### 3.2 Component Model

```text
RBAC SDK / REST  -> Access group service -> RBAC repository
                               |                    ^
                               v                    |
                       AM verification       Local evaluator

IdentityResolverApi -> AM provider -> IdP (names of users)
```

#### RBAC access group service

- [ ] `p1` - **ID**: `cpt-cf-user-groups-component-management`

##### Why this component exists — RBAC access group service

Every membership change needs consistent checks.

##### Responsibility scope — RBAC access group service

Owns management, unique names, grant checks, audit intent, retirement and the names for a viewer.

##### Responsibility boundaries — RBAC access group service

Uses AM for member verification. Shares delegation checks and write transactions with the RBAC role service.

##### Related components (by ID) — RBAC access group service

- `cpt-cf-user-groups-component-reader` — reads committed membership and group facts.

#### Trusted membership reader

- [ ] `p1` - **ID**: `cpt-cf-user-groups-component-reader`

##### Why this component exists — Trusted membership reader

The authorization evaluator cannot depend on permission to browse a directory.

##### Responsibility scope — Trusted membership reader

Returns direct IDs and the state of a group from committed RBAC state.

##### Responsibility boundaries — Trusted membership reader

No mutations, labels, policy evaluation or calls to remote identity providers.

##### Related components (by ID) — Trusted membership reader

- `cpt-cf-user-groups-component-management` — owns the state that the reader returns.

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-rbac-management`
- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-platform-reader`

| PRD interface | Contracts | Technology and location |
|---|---|---|
| `cpt-cf-user-groups-interface-management` | `cpt-cf-user-groups-contract-idp`, `cpt-cf-user-groups-contract-retirement` | [RBAC REST and SDK](#rbac-management-api) |
| `cpt-cf-user-groups-interface-authorization` | `cpt-cf-user-groups-contract-reads` | [Local reader of RBAC](#trusted-reader-for-rbac) |
| `cpt-cf-user-groups-interface-viewer-names` | `cpt-cf-user-groups-contract-viewer` | [AM provider of the Identity Resolver and the RBAC management API](#names-for-a-viewer) |

**Contracts**: RBAC provides management, membership facts and retirement operations. AM provides identity verification. [Identity Resolver #6984](https://github.com/constructorfabric/gears-rust/pull/6984) owns the read contract for users. It has no contract for groups.

**Technology**: Declare versioned ToolKit SDK contracts, REST projections of public management methods only, and typed local and remote bindings. Use CanonicalError and RFC 9457 responses. Authenticate the caller and apply the same PolicyEnforcer checks on both management paths.

**Location**: Proposed `rbac-sdk` and `rbac`, with verification in `account-management-sdk`. The lifecycle operations below are internal. No change to the published [AM API](../account-management-v1.yaml) is implied.

#### RBAC management API

All paths below are relative to `/rbac/v1/tenants/{tenant_id}`. The server validates the requested tenant against the authenticated scope.

**Endpoints Overview**:

| Method | Path | Description | Stability |
|---|---|---|---|
| `GET` | `/access-groups` | Cursor page with stable ordering and ID tie-breaker. Filter by name or IDs. | Experimental |
| `POST` | `/access-groups` | Accept a name. Return 201, Location, representation and ETag, or 409 for a name already taken. Server issues a UUID and fixes the owning tenant. | Experimental |
| `GET` | `/access-groups/{group_id}` | Return group metadata and its ETag. | Experimental |
| `PATCH` | `/access-groups/{group_id}` | Rename using If-Match. Return 409 for a name already taken. | Experimental |
| `DELETE` | `/access-groups/{group_id}` | Require If-Match. Return 204 on deletion, 409 for a blocking grant. No force switch. | Experimental |
| `GET` | `/access-groups/{group_id}/members` | Cursor page of direct users. Resolve permitted display fields in batches. | Experimental |
| `PUT` | `/access-groups/{group_id}/members/{user_id}` | Ensure one direct link. Require `Idempotency-Key`. Verify identity and delegation first. Return 204 on success, including an already present link. | Experimental |
| `DELETE` | `/access-groups/{group_id}/members/{user_id}` | Ensure the link is absent. Require `Idempotency-Key`. Return 204, also for a link that is already absent. | Experimental |
| `GET` | `/access-group-memberships` | Filter by a bounded list of user IDs or by group ID. Return direct links with group ID and permitted display name, paginated across the result. | Experimental |

Group representations in management responses include `id`, `tenant_id`, `name` and timestamps. Names are normalized to Unicode NFC, trimmed and up to 255 characters, with at least one character that can be seen. RBAC refuses control characters, controls of the writing direction and the invisible characters U+200B, U+2060, U+FEFF and U+00AD, and a raw name above 4 KiB. A request body has at most 8 KiB. Names are unique in the tenant without regard to letter case and to characters that nobody can see. Those stay in the name, because some languages and emoji need them. The comparison uses the full Unicode case folding and not lowercasing, so `ΟΣ` and `οσ` are one name. It does not join the Turkish letters `İ` and `ı` with `I` and `i`. Letters of other alphabets that look alike are not covered. A refusal for a taken name does not identify the other group. References always use the UUID.

Page membership rows in RBAC before resolving permitted labels. For reverse lookups use the user index and a `$filter=user_id in (...)` with 1–100 input IDs. Bind cursors to the normalized filter, caller visibility and tenant. Cap pages at 100 rows. Return `items` and `page_info.next_cursor`, without a total count, as the [querying guideline](../../../../../guidelines/DNA/REST/QUERYING.md) requires. If a consumer needs the number of members, add a separate operation. Only a completed authorized walk establishes an empty list. An identity provider failure must not change the set of direct links.

**Retries.** Use [REST §8](../../../../../guidelines/DNA/REST/API.md#8-concurrency--idempotency). For group POST, PATCH and DELETE and member PUT and DELETE, retain keyed 2xx responses for 24 hours. These access-changing operations can be retried after an overnight outage, beyond the one-hour default. Within that window an old request must never recreate a revoked link or remove a restored one.

Member PUT and member DELETE require `Idempotency-Key` and return 400 without it. Suppose an addition succeeds, its response is lost and an administrator removes the link. A retry without a key would look like a new addition and restore the access. With the key it returns the original answer and changes nothing. To add the user again, send a new key. A removal has the mirror case. Suppose a removal succeeds, its response is lost and another administrator adds the user again. A retry without a key would remove the new link and take away the access that was given in between. With the key it returns the original answer and removes nothing. To remove the user again, send a new key. This protection lasts for the 24 hours above. A client that lost a response must not repeat the request later than that. It reads the members and sends a new request if the state is still not the wanted one. The SDK takes the key as a mandatory argument of both operations. The other operations accept the key but do not require it, because a late repeat cannot change a membership. Group PATCH and DELETE need `If-Match` and get 412 after any later change. A repeated POST gets 409 for the taken name, or at most makes one more empty group.

Scope keys by verified actor and home tenant, target tenant, operation and resource IDs. Serialize duplicate submissions. Reauthorize the request before replay, including the original scope even after deletion. Reject a reused key with a different payload or precondition with 409. Store successful outcomes in the write transaction and replay the original status, representation and headers with `Idempotency-Replayed: true`. Check replay before testing a fresh ETag. Return 412 on a stale If-Match. Never cache an error. On an uncertain commit, return 503 with `OUTCOME_UNKNOWN` and reconcile by key. Without a key, read back state. Use `Cache-Control: no-store` and redact identifiers in access logs, filters and cursors.

#### Permission model

Register separate RBAC permission targets for access groups and direct memberships. Restrict changes to the owning tenant. Enforce existing tenant status and barrier policy in both REST and SDK operations.

Use proposed RBAC resource types `gts.cf.core.rbac.access_group.v1~` and `gts.cf.core.rbac.access_group_membership.v1~`. Permission names below expand to `gts.cf.toolkit.authz.permission.v1~cf.core.rbac.<name>.v1`. All management requests use the caller and tenant in the path. Apply PolicyEnforcer constraints to the owning tenant and affected resources in both REST and SDK.

| Operation | Permission | Additional checks |
|---|---|---|
| GET collection or group | `access_group_list` or `access_group_read` respectively | Filter by visible groups |
| POST group | `access_group_create` | Enforce the unique name |
| PATCH group | `access_group_update` | Enforce the tenant and the unique name |
| DELETE group | `access_group_delete` | Verify assignments and blocking references |
| GET members or membership links | `access_group_membership_list` | Restrict links to visibility. Require `user_list` for user labels and `access_group_read` for group labels |
| PUT member | `access_group_membership_add` | Verify identity and grant authority |
| DELETE member | `access_group_membership_remove` | Permit authorized removal after the user disappears |

Use the [AM permission registry](../../account-management/src/gts/permissions.rs) for `user_list`. The group permissions are proposed. Apply each policy to all records in a batch and enforce the same visibility for counts as for pages.

The operation that checks whether a user belongs to a tenant asks the IdP. Only an authoritative absence is a "no". Denial, timeout and unsupported verification are errors. Never infer membership from a cached label, a token profile or an empty page.

#### Trusted reader for RBAC

The built-in evaluator reads retirement state, direct links and scoped assignments in one consistent primary snapshot. It needs no call to another service. The reader is internal to RBAC: it has no route and no contract for other gears, because no other consumer needs these facts. It performs no directory or recursive authorization call. Its two reads are:

| Operation | Semantics |
|---|---|
| Direct group IDs of a user | Use the verified home tenant and user ID. One indexed query, at most 10,000 distinct IDs per user. Enforce this proposed cap on every addition and import. Read up to one extra row to detect overflow. A user with no links has an empty set. A failed, incomplete, duplicate, nil or oversized result fails the entire read. |
| State of a group | A group in an active owner tenant is active and role-assignable. Refuse the lookup while its tenant is closing. A missing or foreign group is absent and unassignable. Atomic local deletion needs no persistent deleting state. |

Such a read is a fact about links. It does not authorize an assignment or establish that a user is active. During a retirement block, return an error for the affected membership read and deny the subject independently of any grants. Require an equivalent retirement check for an external evaluator. Never infer revocation from the absence of a name.

#### Names for a viewer

Names of users come through `IdentityResolverApi`, and AM is its provider: `get_users` and `is_user_in_tenant` run under the original viewer context. Names of groups come from the RBAC management API, because RBAC owns the groups and the resolver has no contract for them. Require AM `user_list` for profiles, a distinct `user_tenant_verify` permission for verification, and RBAC `access_group_read` per group. Apply permission checks before lookup. Use the same refusal for inactive, missing and forbidden tenants. Omit hidden and missing records alike. A failed batch fails as a whole.

Deduplicate up to 100 IDs in one explicit tenant. Limit AM profile fan-out to eight simultaneous point reads per batch and four seconds total. Keep labels optional when browsing memberships. A display failure cannot change the evaluated grants.

#### Platform contracts for admission and retirement

These are proposed typed ToolKit contracts for [#6375](https://github.com/constructorfabric/gears-rust/issues/6375). Bind the same semantics in process and over authenticated service transport. Restrict each operation to the designated workload and tenant context. A generic workload credential alone cannot authorize arbitrary verification or retirement. Do not expose these routes on the public listener. Require an authenticated private binding with caller restrictions before enabling the split deployment.

| Caller → owner | Operation | Authoritative result |
|---|---|---|
| RBAC → AM | `verify_group_member(home_tenant_id, user_id)` | Confirm an eligible user, verified type and active tenant with no pending retirement. Return an explicit refusal or unavailable on uncertainty. No names or profiles. |
| AM → RBAC | `begin_retirement(target, generation, attempt_id)` | Durably block a user or close a tenant to new writes. Return the committed state or a tenant blocker. |
| AM → RBAC | `finish_retirement(target, generation, attempt_id, outcome)` | Apply confirmed removal or safe cancellation for the matching attempt. Return durable state for safe retry. |
| AM → RBAC | `retirement_status(target, generation, attempt_id)` | Recover the precise outcome after a lost reply. Missing state is never confirmation of cleanup. |

AM authorizes destructive user and tenant requests before initiating the protocol. Bind the original actor, correlation ID and target in the durable attempt. A target is a tenant or a user in a named home tenant. AM allocates a strictly increasing generation per target and a unique attempt ID. Both peers reject a conflicting reuse. The viewer-scoped `is_user_in_tenant` helper cannot substitute for admission or a retirement block.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|---|---|---|
| AuthZ Resolver | PolicyEnforcer | Enforce management permissions and target visibility |
| Tenant Resolver | Tenant status and hierarchy | Respect barriers, scope and tenant state |
| AM | Restricted verification and lifecycle contracts | Verify proposed users and coordinate retirement |
| Resource Group | Resource scopes | Resolve resource hierarchies independently of group principals |
| Identity Resolver | Plugin contract for users | AM provides the names of users and the tenant membership check to other gears |

#### Dependencies and failure boundaries

An AM or IdP outage stops new admissions. It does not block explicit revocation, group deletion or existing membership reads if their own policy and scope checks are available. An RBAC failure denies grant evaluation and blocks managed deletion before the IdP step. An RG failure can still affect resource scopes. No remote call holds a database transaction open.

#### Change in authorization

Replace the [unscoped membership walk in #4736](https://github.com/constructorfabric/gears-rust/blob/d1f663c0c2bdef11fa89d619b0e378fc57f7cca9/gears/system/rbac/rbac/src/domain/service/permission_evaluator.rs#L442-L470) and [group target validation](https://github.com/constructorfabric/gears-rust/blob/d1f663c0c2bdef11fa89d619b0e378fc57f7cca9/gears/system/rbac/rbac/src/domain/role_assignment/service.rs#L556-L621) together. Key the evaluated user and direct user grants by verified type, home tenant and ID, including all-scopes reads. Do not substitute the viewer's tenant or the resource tenant. A group grant requires the group's tenant to match the tenant of the assignment scope. Preserve root-scope rejection and resource-scope checks.

### 3.5 External Dependencies

#### Identity provider

- **Contract**: `cpt-cf-user-groups-contract-idp`

| Question | Authority | Use |
|---|---|---|
| Is tenant B below tenant A, and is there a barrier? | [AM tenant closure](../../account-management/src/infra/storage/entity/tenant_closure.rs) via Tenant Resolver | Tenant hierarchy, status and barrier queries |
| Does user U belong to tenant T? | IdP via the proposed point verification operation | Validate a new link before writing it |
| Which groups directly contain U? | Native RBAC membership index | Reverse lookup and authorization without an IdP call |

Tenant closure contains no user references. It cannot answer direct membership queries or confirm a user’s tenant.

The existing [AM user service](../../account-management/src/domain/user/service.rs) implements `get_user` through a filtered list. The [Keycloak facade](../../plugins/keycloak-idp-plugin/src/domain/user_facade.rs) accumulates tenant-group members before applying that filter. Its `MEMBERS_DRAIN_HARD_CAP` bounds memory for a single list operation. At the default 200 records per page, the 50th full page triggers the 10,000-row guard before the plugin can establish completion. This limit does not constrain the tenant tree or the number of users a tenant may own.

Add a typed IdP point read returning a user record for a known tenant. Use it for membership verification, individual user reads, bounded batch hydration and admission of user deletion. Verify the record before projecting labels or a boolean. A provider without this capability returns an explicit unsupported error. The Keycloak adapter deletes only members of the tenant's own group. A user who carries the tenant attribute but was never added to that group, such as the platform administrator bound at bootstrap, can be read but not deleted through AM. Never fall back to listing the tenant or inferring ownership from links.

The Keycloak adapter can use the user-by-ID request used by `read_user_owner_tenant`. Select the realm from trusted tenant metadata. Validate the returned UUID, verified user classification and exactly one valid matching `tenant_id` attribute. The current Keycloak provisioner writes `user_type = user`. Interpret provider-specific attributes only inside the trusted adapter under an explicit mapping consistent with authentication. Accept admitted user subtypes and reject ambiguous or unknown types. A record without a type counts as a user only if it is a member of the tenant's own Keycloak group, which AM fills with users and never with service accounts. Otherwise reject it. The caller's type cannot establish the proposed member's type. The IdP tenant attribute is authoritative under ADR-0006. Only an answer of the IdP about this user means that there is no such user. A 404 for the realm or from a proxy is unavailability. The log of the adapter names no user. AM names the user in its audit log, with the same digest of the reason. A tenant group listing is a discovery mechanism. Do not use it to prove binding. For a record without a type, read the groups of that one user, after its tenant attribute has proved the binding. Reject service accounts, absent, malformed, foreign or ambiguous bindings and inconsistent provider data. Distinguish a missing user from an invalid record or an unavailable provider. Generic listing and its memory cap remain unchanged.

**Who is trusted with the type.** `tenant_id` and `user_type` of a Keycloak user have three writers: AM when it creates a user, AM when it creates a service account, and the administrators of the realm. Administrators of the realm are inside the trust boundary. The same two attributes become the claims of every token, so whoever can change them can already sign in as any user of any tenant, with or without groups. The same holds for the members of the tenant's own Keycloak group. A user must not be able to change these attributes: the user profile of the realm keeps them read-only for users, which belongs to the realm setup that the operator provides.

AM checks the current type on each admission.

| Type at that moment | Result |
|---|---|
| A user type | The user can be added |
| A service type, an unknown type or several types | Refused |
| No type, member of the tenant's own Keycloak group | The user can be added |
| No type, not a member of that group | Refused |

Identity changes that affect type or home tenant require retirement of the old reference before reuse of any credentials. IDs are never reassigned. Keycloak groups used to bind users to tenants remain independent of RBAC access groups.

#### Relational database

Use RBAC-owned migrations and scoped ToolKit transactions through SecureConn. AM writes only its own lifecycle records. Neither service opens the other service's tables. Use an authoritative primary or a store with equivalent read-after-commit guarantees on every replica.

### 3.6 Interactions & Sequences

#### Add a direct member

**ID**: `cpt-cf-user-groups-seq-add-member`

1. Authenticate the editor and authorize the operation in the target tenant. Read group, subject and tenant revisions. Check for an authorized replay before starting fresh work.
2. Ask AM to verify the proposed user outside any database transaction. An unavailable, ambiguous or unsupported answer cannot grant access. Bound the admission attempt to 60 seconds from the initial read.
3. In a short RBAC transaction, serialize writes for the tenant, target user and group. Recheck the deadline with a fresh clock, versions, active state and retirement blocks. A removal of a user must invalidate an in-flight addition of the same user even when no link existed. It does not invalidate the additions of other users. Reject a stale attempt rather than silently restarting it as a new addition.
4. Verify permission to edit and to delegate **every** current role at its actual scope using the same evaluator as role assignment under [#6338](https://github.com/constructorfabric/gears-rust/issues/6338). Evaluate the editor before adding the link. If required policy inputs changed or cannot be verified, abort. An administrator cannot obtain Owner by joining a group whose Owner role they cannot grant.
5. For a new link, enforce the direct membership cap under the user lock. Commit the link, the revision of the user, the replay result and the audit intent atomically. An existing link leaves the count unchanged.

#### Evaluate after revocation

**ID**: `cpt-cf-user-groups-seq-recheck`

1. Removal takes the same write locks, advances the revision of the removed user even for a missing link and commits the removal with its replay result and audit intent. The membership revision of the group does not advance, so a removal cannot cancel the pending additions of other users. It needs no live identity lookup.
2. At the next evaluation, derive the verified user reference from the authenticated subject. Reject a blocked or retired subject before evaluating direct **or** group grants. Reject missing or untrusted classification. Known non-user principals skip group expansion.
3. Read direct links and assignments from one fresh snapshot, then apply scopes and barriers. Another grant can still authorize the operation. Neither directory results nor previously cached memberships can restore the removed path. An incomplete read denies evaluation.

#### Concurrent changes and retirement

**Role assignment and group deletion.** Every assignment writer, including import, restore and retry paths, shares the lock protocol. Granting a role checks the live group under lock and requires authority to cover eligible current and future members. Reject unsupported roster-dependent policies. If a grant commits first, the next addition checks that role. If admission commits first, the grant covers the resulting roster. Validate the versions of role definitions, effective delegation rights and relevant scope data at commit. A group lock alone cannot prevent a concurrent change to the editor's authority. If a required version cannot be checked locally, abort the write.

Deleting a group checks If-Match, locks the group and rejects active assignments and other blocking references with 409. If unreferenced, remove the group and its links with an audit record. Never delete users. Whichever operation commits first excludes the other. A blocked deletion leaves access unchanged. This flow needs neither an AM grant guard nor asynchronous group deletion. Existing reservations, if present during transition, block deletion until reconciled.

**User retirement.** Use the [AM user lifecycle](../../account-management/src/domain/user/service.rs) to coordinate the following durable steps. Only an authorized deletion request can start the destructive step. An attempt that has sent a delete never sends it again merely because a response was lost.

| Phase | Durable effect and recovery |
|---|---|
| Prepare | AM records the target and attempt and refuses new verifications. RBAC serializes the block with admissions and direct grants. It persists the AM generation and denies fresh evaluations for the subject, including requests bearing older credentials. AM must observe that committed block before issuing the IdP delete. |
| No block acknowledgement | Do not call the IdP. Recover the same attempt through status or an idempotent retry. If abandoning an unsent delete, AM must durably prevent dispatch. RBAC records cancellation even if it arrives before the matching prepare, so delayed messages cannot start that attempt. |
| IdP failure or uncertainty | Only a definitive rejection with no deletion permits cancellation after dispatch. A timeout, proxy 404 or missing realm proves nothing. Keep access blocked and links intact, permit explicit revocation and reconcile against authoritative operation status. A point read showing presence alone cannot rule out a delayed delete. Escalate unresolved cases. |
| Cancel | Release only the matching generation after a safe cancellation. Preserve explicit revocations. Do not recreate any link or grant. A delayed or conflicting outcome cannot undo a later block. |
| Confirm | On authoritative removal, AM records confirmation. RBAC atomically retires the subject, deletes membership links and direct user grants across scopes for that home identity, and records audit intent. Keep a retirement marker. A delayed write cannot revive this identity. |
| Complete | After RBAC acknowledgement finish legacy cleanup and lifecycle hooks idempotently. If work remains after confirmation, report `USER_DELETED_CLEANUP_PENDING` with 503. A restart resumes the recorded step. A lost completion reply never triggers a second IdP delete. |

The access cutoff is the commit of the RBAC block. A live user may temporarily lose access during an uncertain deletion. A request already authorized before the block is outside this guarantee. No replica or token-only shortcut may bypass the block. Deployments allowing deletion outside AM must integrate the same pre-deletion barrier or supply an equivalent authoritative check before every decision. A delayed event alone is insufficient.

**Recovering an uncertain outcome.** Persist dispatch intent before the IdP call and use a single dispatcher per attempt. Expose pending status to authorized operators with the attempt ID and last confirmed step. If the provider lacks an operation status API, reconcile using authoritative provider evidence of removal or proof the operation can no longer execute. Require an audited operator decision when automatic reconciliation cannot establish the result. Elapsed time alone never unblocks the subject.

**Tenant retirement.** AM first marks the tenant as retiring and prevents new provisioning. RBAC closes admission under the tenant write lock. Keep the attempt in the closing phase while owned groups, scoped grants, outgoing grants for the tenant's principals or unresolved user attempts remain. Return blockers without revealing hidden details. Permit authorized cleanup and revocation by an eligible administrator. AM checks the other resource owners as usual. If AM abandons the request before dispatch, explicitly cancel the matching attempt to reopen the tenant. Otherwise retry begin with the same attempt after cleanup. The successful begin commits a block on new evaluations for the retiring tenant. AM must observe that block before destructive work, keep the block through uncertainty and make it permanent on confirmation. Serialize user retirement with the tenant gate so a new attempt cannot enter a drained tenant.

### 3.7 Database schemas & tables

- [ ] `p3` - **ID**: `cpt-cf-user-groups-db-native-groups`

The logical schema below uses symbolic IDs in examples. Grouped column names share a description. The column types and coordination records are proposed. Physical types and migration scripts belong to implementation.

RBAC owns the following logical records except the AM coordination record explicitly identified below. Use a short tenant write transaction, then lock affected subjects and groups in stable key order. All writers, including role writers, participate. Use a write to the tenant state row in PostgreSQL and serialized writes in SQLite. Revalidate after contention. Cross-scope work locks all affected tenant rows in sorted order or retries if that set changes. Bound retries and never wait for an external service under lock.

#### Table: `access_groups`

**ID**: `cpt-cf-user-groups-dbtable-user-groups`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / id | UUID | Immutable tenant and globally unique group ID |
| name | text | Trimmed display name |
| name_key | text | Full Unicode case folding of the normalized name without the characters that nobody can see, for comparison. Computed by RBAC so that both databases agree |
| version / membership_revision | integer | Representation version, and a counter that advances when an assignment of the group changes or the group is deleted. The addition or removal of a member does not advance it |
| created_at / updated_at | timestamp | Group creation and last edit |

**PK**: `tenant_id, id`

**Constraints**: Globally unique ID, never reused. Unique `tenant_id, name_key`.

**Additional info**: Index on tenant, name and ID for pages. ETags cover metadata. Membership edits leave the representation version unchanged.

**Example**:

| Key | State |
|---|---|
| A / G1 | `Admins`, version 1 |

#### Table: `access_group_memberships`

**ID**: `cpt-cf-user-groups-dbtable-user-group-memberships`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / group_id | UUID | Reference to the owning group |
| user_id | UUID | IdP identity reference |

**PK**: `tenant_id, group_id, user_id`

**Constraints**: One direct link per user and group. Composite foreign key to the group with cascading link deletion. The user home tenant must equal the group tenant. AM guarantees each ID is unique across admitted user subtypes within that tenant and never reused.

**Additional info**: Reverse index on tenant, user and group for the trusted reader. Store no profile.

**Example**:

| Key | State |
|---|---|
| A / G1 / U1 | one direct link |

#### Table: `access_group_write_state`

**ID**: `cpt-cf-user-groups-dbtable-user-group-write-state`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / target_kind / target_id | UUID / enum / UUID | Tenant row or user in a home tenant |
| revision / generation | bigint | Write revision and AM retirement generation |
| attempt_id / phase | UUID / enum | Current attempt and active, closing, blocked, cancelled or retired state |

**PK**: `tenant_id, target_kind, target_id`

**Constraints**: One row per target. Use the tenant ID as target ID for a tenant. Retired is terminal. A cancellation retains the generation and attempt to reject delayed messages.

**Additional info**: Create missing rows atomically. Keep a durable high-water mark even after cleanup. Increase revisions on writes, including explicit removal of an absent membership.

**Example**:

| Key | State |
|---|---|
| A / user / U1 | blocked, generation 4 |

#### Table: `access_group_operations`

**ID**: `cpt-cf-user-groups-dbtable-user-group-operations`

**Schema**:

| Column | Type | Description |
|---|---|---|
| actor / tenant_id / operation / target / key | composite | Caller-qualified replay identity |
| fingerprint / outcome | bytes / JSON | Normalized payload and preconditions, committed result |
| expires_at | timestamp | End of replay window |

**PK**: `actor, tenant_id, operation, target, key`

**Constraints**: Unique per request identity. Include the actor type and home tenant. Use a collection target for creation.

**Additional info**: Expire completed records after 24 hours. Never discard an in-flight retirement block by age.

**Example**:

| Key | State |
|---|---|
| editor / A / add / G1-U1 / K | 204, committed |

#### Assignment integrity

Extend the RBAC assignment schema proposed in [#4736](https://github.com/constructorfabric/gears-rust/pull/4736). For a native group assignment require a typed group reference with the owner tenant and group ID, constrained to agree with the group principal and parsed scope tenant. Enforce a restrictive composite foreign key to `access_groups`. Require both fields for a group, neither for other kinds. Index that pair for deletion checks. For direct user assignments persist the verified home tenant independently of the grant scope. A polymorphic ID or a display name alone cannot establish either relationship.

#### AM retirement records

AM owns [pending_user_deprovisions](../../account-management/src/infra/storage/entity/pending_user_deprovisions.rs) and the tenant deletion workflow. Persist the target, original actor, generation, attempt ID, last acknowledged step, dispatch status, IdP result and next reconciliation time before advancing. Allocate generations durably across restarts. Serialize one attempt per target. Retain the last terminal generation when compacting completed records. Never expire pending work. A worker resumes from the recorded state and alerts on stalled attempts. A crash between recording dispatch and receiving the IdP result is an uncertain outcome.

#### Transactional delivery

Use the [ToolKit transactional outbox](../../../../../libs/toolkit-db/src/outbox/mod.rs) in each owner's database for audit intent. Record actor type, ID and home tenant separately from target tenant, group and member in the protected audit record. Include correlation ID, event ID, action, result and reason. Preserve the initiating actor through deferred cleanup. Record denials and uncertain commits separately. Deduplicate deliveries by event ID. Alert on dead letters. The planned [Audit gear](https://github.com/constructorfabric/gears-rust/issues/5736) is a dependency for durable queryable history. Redacted operational logs alone cannot satisfy that requirement.

### 3.8 Deployment Topology

- [ ] `p3` - **ID**: `cpt-cf-user-groups-topology-bindings`

#### Services in Platform 1.0

| Service | Local responsibility | Calls across the boundary |
|---|---|---|
| [Authorization](https://github.com/constructorfabric/gears-rust/issues/6289) | PDP, RBAC group and role management, membership reads, retirement blocks | Verify prospective members through AM. Resolve permitted user names separately. |
| [AM](https://github.com/constructorfabric/gears-rust/issues/6283) | User and tenant lifecycle, IdP integration | Ask RBAC to prepare, reconcile and complete retirement. Use ordinary authorization for the initiating request. |

There are calls in both directions across different operations. No handler waits on a reverse call. Trusted AM verification terminates at the IdP and AM state. The RBAC lifecycle handler terminates at the RBAC store. The PDP never asks for names. The built-in membership path needs neither access to AM tables nor an additional service. Tenant hierarchy and RG resource scopes are separate. Embedded deployments use the same contracts and recovery protocol.

#### Resource Group and vendors

New installations select one source of security principals. In native mode reject RG groups as role targets, even on an ID collision. Preserve ordinary RG collections and scopes. Existing deployments keep the complete legacy path, including nesting and AM's RG cleanup, until a separate reviewed migration. Do not union memberships or fail over to another source on errors.

Before cutover, pause writes, map IDs and normalized names, resolve nested membership and identify ambiguous home tenants on existing assignments. Compare effective access per verified subject, role and scope, including direct grants and barriers. Stop on any difference. Switch every reader and writer together. Exercise rollback before reopening writes. A later rollback needs reconciliation of intervening edits.

An external directory may keep its own groups. Future support requires stable source-qualified references, one writer for each roster and equivalent delegation and revocation guarantees. Never match groups by name. A vendor replacing RBAC must migrate the assignments and groups together or retain a compatible provider.

#### Wiring and lifecycle

Resolve clients through ClientHub during initialization. Admit traffic only after migrations, the local evaluator, authenticated peer bindings and recovery workers are ready. Do not wait for a peer's business operation in initialization. A transient AM outage need not prevent local authorization after startup. Reject mixed source configurations or missing mandatory verification and retirement bindings.

## 4. Additional context

### 4.1 Operations and data protection

Treat identity references as personal data under [AM policy](../DESIGN.md) and [security guidance](../../../../../guidelines/SECURITY.md). Keep profiles and credentials out of membership storage. Redact personal identifiers from telemetry and error text. Monitor query latency, lock contention, reader failures, blocked subjects, pending cleanup age and reconciliation failures without tenant or user labels.

### 4.2 Measurement

#### Resource Group SQL baseline

The current RG platform query filters on `resource_id` while the secondary index starts with `gts_type_id`.

The following local PostgreSQL 16.13 experiment documents the original concern. It used one prepared-query client and synthetic data for the first 25 items plus one lookahead row. The same 100,000 users each belonged to three of 30,000 groups. The larger fixture added 2.7 million links of other resource types. No RG change is proposed.

| First-page p95 in ms | 300,000 links | 3,000,000 links |
|---|---:|---:|
| Current lookup, three matches | 7.072 | 50.046 |
| Same query with an additional index on (resource_id, group_id) | 0.024 | 0.026 |
| Filter by one member type through the type dictionary | 0.025 | 0.028 |
| Current lookup, zero matches | 6.809 | 53.019 |

To reproduce the fixture and all three queries, run [rg_baseline.py](rg_baseline.py) with Python 3 as a non-root user from a writable scratch directory. Put PostgreSQL 16 binaries on PATH or set `PGBIN`. The script starts a private Unix-socket cluster with 512 MB of shared buffers and removes it on exit. Each series uses seed 42, 12 warmups and 200 measured transactions for the original query or 2,000 for the other variants. A new `run-*` directory holds CSV timings and sample JSON plans. Compare plans and distributions across runs. Exact timings depend on the host.

On a second local run, the three-match p95 rose from 8.196 to 57.944 ms for the original query and from 0.044 to 0.119 ms with the additional index. Both runs showed the same change in plan. The original query scanned the membership table. The indexed lookup touched ten blocks in the three-match sample at three million links. The type filter also narrowed the query, but a single exact type may omit legitimate subtypes. A member type alone cannot establish that its containing group is an eligible principal.

These are measurements of one SQL statement. They exclude pool contention, further pages, type hydration, the proposed group eligibility join, other authorization work and the cost of maintaining the index. They establish the value of testing an indexed reader. They do not establish parity between RG and a native store.

#### Native reader benchmark plan

Benchmark the native reader with PostgreSQL, a test SDK consumer and fixed subject IDs. Baseline 300,000 native links, then grow unrelated RBAC links to 3 million and 30 million. Vary RG traffic independently. Sample subjects with 0, 3, 25, 26, 100 and the maximum supported number of memberships. Keep subject memberships and offered load fixed. Include a separate run under RBAC pool contention. Warm up and repeat each profile at least three times. Report p50, p95, p99, throughput, errors, database calls, pool wait, CPU and buffer reads. Do not put subject IDs in metric labels.

Instrument the Keycloak fixture independently. For a single addition, profile read and admission of user deletion, count point requests and assert zero calls to the tenant member listing. For an authorization read, assert zero IdP and RG calls. Product-wide RBAC latency requires separate integration measurement.

Measure RBAC separately with real role assignments and barriers. Compare end-to-end decisions with the local membership query. Measure lock wait and admission throughput under concurrent grant, removal and retirement traffic in a single large tenant and across many small tenants.

### 4.3 Verification in gears-rust

#### Native release checks

Run REST, SDK, database and provider tests with the RBAC assignment writer and evaluator. Repeat lifecycle cases across a service boundary with independent stores and restarts.

| Requirements | Test and oracle |
|---|---|
| UG-01, UG-09, UG-10 | Verify the RBAC writer, tenant isolation, independent permissions, original actor and outbox correlation. Deny unauthorized requests before any identity probe. |
| UG-02, UG-03 | Race creates and renames with case variants on PostgreSQL and SQLite. A foreign or missing prospective member leaves no link. Check retries after a lost commit reply. |
| UG-04, UG-05 | Reject nested groups. Race joining Admins with granting Owner. Reject an unauthorized join after a grant. A grant after a join must cover the resulting roster. Reject unsupported policies and test imports and retries. |
| UG-06, UG-07, UG-12 | Race a grant with deleting its group. A surviving assignment always has a live group. After revocation verify the next decision on another replica and isolate other paths to access. |
| UG-03, UG-07, UG-P4 | Race verification with retirement. Drop the block acknowledgement and check zero IdP deletes until recovery. After dispatch, simulate timeout, proxy 404 and restart. An old token cannot exercise direct or group grants across scopes. |
| UG-07, UG-10 | Resolve both terminal outcomes. Check explicit revocations survive cancellation, stale replies cannot reopen access, cleanup resumes after a crash and audit delivery survives duplicate events. Race tenant closure with provisioning and grant writes. |
| UG-08, UG-P3 | Check pagination in both directions. Verify point reads with 9,999, 10,000 and 15,000 users. Include missing, malformed, foreign, service and disabled identities. |
| UG-12, UG-13 | Verify that a hidden group still confers its role. Resolve labels under two different viewers. Check indistinguishable hidden and missing results, independent tenant confirmation permission and whole-batch failure. |
| UG-02, UG-08, UG-P4 | Reject member PUT and member DELETE without a key. Replay keyed creation and addition after removal, after permission loss and with a changed payload. A stale request cannot restore access. A fresh authorized request with a new key can. Replay a keyed removal after the user was added again: the new link stays. |
| UG-P1, UG-P2 | Compare workloads in [the benchmark plan](#native-reader-benchmark-plan). Race two additions at the cap and check the limit and the absence of partial reads. |
| UG-09, UG-P4, UG-P5 | Inject RG delays, incomplete RBAC reads and mismatched provider settings. Verify independent native reads, explicit errors and no fallback. Compare grants before migration and stop on differences. |

#### Principal and adapter checks

- **UG-03 and UG-12.** Verify a standard user, an admitted custom user subtype and a delegated user credential. Check the same owner and tenant throughout. A service account, workload or system actor never enters the user membership query. Reject unknown, abstract, disallowed and missing classifications for user-only operations. Check zero network lookups for classification during authorization.
- **UG-10.** Exercise distinct author, recipient, viewer and resource tenants. Keep the original concrete actor type. A failed label lookup leaves the grant set unchanged.
- **UG-09 and UG-12.** Use a fixture with separate RG resource scopes and native user principals. Verify that role evaluation reads only native memberships and that the trusted reader never calls back into AuthZ.

#### Release calibration

Validate the proposed admission deadline, page, batch and replay limits, maximum direct memberships and latency budget against the deployment profile.

## 5. Traceability

- **PRD**: [Access Groups requirements](PRD.md) and [AM requirements](../PRD.md).
- **ADRs**: [ADR-0009](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md) · [ADR-0011](../ADR/0011-cpt-cf-account-management-adr-flat-user-groups.md).
- **Features**: [Existing RG behavior](../features/feature-user-groups.md) stays in effect during review.
- **Verification**: [Functional drivers](#functional-drivers) and [NFR allocation](#nfr-allocation) map the review labels to CPT IDs. [Native checks](#native-release-checks) hold the oracles.

Keep requirements and acceptance in the PRD. Maintain operational contracts and measurements here. Revisit an ADR when its underlying architectural decision changes.
