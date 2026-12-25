---
description: "Account Management design for native user groups, the reads of authorization and the place of both in Platform 1.0."
status: draft
date: 2026-12-25
---

# Technical Design — Account Management User Groups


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

This proposal covers the native AM implementation, its management SDK, IdP bindings and tests in `gears-rust`. The contract that authorization reads groups through is a gear of its own, the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984). AM denotes Account Management and RG denotes Resource Group. The reference for existing platform behavior is `dbc2eedc87`. The first native rollout covers new installations with empty group tables. [Epic #6331](https://github.com/constructorfabric/gears-rust/issues/6331) tracks the separate transition of existing groups and grants. This proposal excludes backfill, dual writes, RG adapters and changes to existing RG behavior.

AM owns native groups, links, validation and lifecycle. An external grant authority owns role assignment policy. Its interface and a contract-test fixture belong here. Product implementations are outside this scope. Generic resource groups remain independent resources.

The AM service checks every change to native group membership. Listings use the viewer's permissions. A separate restricted reader loads direct memberships for authorization from a consistent view of the primary database.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|---|---|
| `cpt-cf-user-groups-fr-ownership` (UG-01) | Route all mutations through the AM service. Only its repository changes native state. |
| `cpt-cf-user-groups-fr-group-identity` (UG-02) | Keep groups flat and enforce a unique name per tenant in the store. |
| `cpt-cf-user-groups-fr-eligibility` (UG-03) | Use the IdP point read and check retirement before committing. |
| `cpt-cf-user-groups-fr-delegation` (UG-04) | Check grant authority on additions. Reject a roster-dependent policy in required mode. |
| `cpt-cf-user-groups-fr-direct-membership` (UG-05) | Read direct links and leave grant scopes and barriers to authorization. |
| `cpt-cf-user-groups-fr-revocation` (UG-06) | Read committed membership from the primary and invalidate stale additions. |
| `cpt-cf-user-groups-fr-retirement` (UG-07) | Mark pending deletions and capture cleanup work durably. |
| `cpt-cf-user-groups-fr-management` (UG-08) | Share scoped predicates between the AM routes and SDK. |
| `cpt-cf-user-groups-fr-isolation` (UG-09) | Isolate direct links in AM and select one authority per deployment. |
| `cpt-cf-user-groups-fr-audit` (UG-10) | Capture the verified actor and audit intent with the mutation. |
| `cpt-cf-user-groups-fr-trusted-reads` (UG-12) | Use the restricted reader without a public permission check or profile dependencies. |
| `cpt-cf-user-groups-fr-viewer-names` (UG-13) | Ask the policy with the viewer first, then read from the IdP or the store. One refusal for every tenant without an answer. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|---|---|---|---|---|
| `cpt-cf-user-groups-nfr-read-latency` (UG-P1) | Membership read latency | Indexed reader | Use the reverse index without RG hydration. | Hold user memberships and load constant, compare repeated p95 measurements. |
| `cpt-cf-user-groups-nfr-query-bound` (UG-P2) | Bounded membership reads | Membership index | Fetch all eligible direct IDs in one query. | Count database calls across cardinalities and at the configured maximum. |
| `cpt-cf-user-groups-nfr-point-reads` (UG-P3) | Large-tenant identity checks | IdP adapter | Read a user by ID within the known tenant. | Count point and list calls with an instrumented provider. |
| `cpt-cf-user-groups-nfr-retry-safety` (UG-P4) | Failure and retry safety | AM service and reader | Commit replay state with the change and fail closed on partial reads. | Replay after removal and inject partial responses. |
| `cpt-cf-user-groups-nfr-rg-independence` (UG-P5) | Resource Group fault isolation | Trusted reader | Keep RG outside direct membership resolution. | Inject RG failures and compare complete results with the baseline. |

#### Key ADRs

| ADR ID | Decision Summary |
|---|---|
| `cpt-cf-account-management-adr-user-group-ownership` | [ADR-0009](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md) proposes exclusive AM ownership of native changes. |
| `cpt-cf-account-management-adr-flat-user-groups` | [ADR-0011](../ADR/0011-cpt-cf-account-management-adr-flat-user-groups.md) keeps native groups flat. |

### 1.3 Architecture Layers

```mermaid
flowchart LR
    Client[REST and SDK clients] -->|Group management| AM[AM UserGroupService]
    AM -->|Grant checks| Grants[Grant authority contract]

    AM -->|PolicyEnforcer| PDP[Authorization resolver]
    PDP --> RBAC[Authorization consumer]
    AM -->|Verify user and tenant| IDP[IdP]
    AM -->|Mutation and scoped queries| Store[AM group and membership tables]
    RBAC -->|IdentityResolverApi| Resolver[Identity Resolver]
    Resolver -->|Plugin| Reader[AM authorization read]
    Reader -->|Direct memberships and state of a group| Store
```

- [ ] `p3` - **ID**: `cpt-cf-user-groups-tech-am-stack`

| Layer | Responsibility | Technology |
|---|---|---|
| Presentation | Scope requests, check permissions and map errors | ToolKit REST and typed Rust SDK |
| Application | Coordinate membership changes, grant checks and cleanup | AM services and lifecycle hooks |
| Domain | Enforce eligibility, unique names and revocation | Native group and membership rules |
| Infrastructure | Persist local changes and read authoritative identities | SecureConn, PostgreSQL or SQLite, IdP adapter |

## 2. Principles & Constraints

### 2.1 Design Principles

#### One authority for membership changes

- [ ] `p1` - **ID**: `cpt-cf-user-groups-principle-one-writer`

All supported mutation paths share AM checks. Only the AM repository writes native tables. Direct links alone confer group roles. RG still owns resource scopes.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

#### Distinct visibility guarantees

- [ ] `p1` - **ID**: `cpt-cf-user-groups-principle-read-isolation`

Profile visibility cannot determine whether a grant exists. Expose only complete, current membership facts to the authorization consumer and preserve caller visibility on all listings.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

### 2.2 Constraints

#### Tenant-qualified identities

- [ ] `p1` - **ID**: `cpt-cf-user-groups-constraint-tenant-context`

AM stores membership references under the [proposed exception](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md#affected-decisions). The IdP owns the binding. Never infer identity or ownership from group links. Verify a known user's home tenant before adding a link.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

#### Deployment compatibility

- [ ] `p1` - **ID**: `cpt-cf-user-groups-constraint-deployment`

V1 requires an in-process grant guard where group grants are enabled, and a reader that runs beside the policy decision point. See the [topology](#services-in-platform-10). The [deployment rules](#resource-group-and-vendors) keep existing integrations on one source and the [guard contract](#grant-authority-boundary) excludes policies that depend on the exact roster.

**ADRs**: `cpt-cf-account-management-adr-user-group-ownership`

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: GTS identity and resource types, UUID references and typed Rust projections.

**Location**: [AM domain](../../account-management/src/domain/) and [proposed records](#37-database-schemas--tables).

**Core Entities**:

- [ ] `p1` - **ID**: `cpt-cf-user-groups-entity-user-group`
- [ ] `p1` - **ID**: `cpt-cf-user-groups-entity-direct-membership`

| Entity | Description | Schema |
|---|---|---|
| User group | Tenant-owned role recipient with a name unique in the tenant | [Group record](#table-user_groups) |
| Direct membership | One link to an eligible user | [Membership record](#table-user_group_memberships) |

**Relationships**: A group can have many direct members. Each user may join multiple groups in their home tenant. A group never contains another group.

#### Fabric principal model

Use the [agreed ownership split](https://github.com/constructorfabric/gears-rust/issues/5446#issuecomment-6415202867) in [epic #5505](https://github.com/constructorfabric/gears-rust/issues/5505). The following contracts are planned under [#5506](https://github.com/constructorfabric/gears-rust/issues/5506). Their registration and the Rust representation of `subject_type` remain with that work.

| Owner | Canonical type | Use here |
|---|---|---|
| `toolkit-gts` | `gts.cf.core.identity.principal.v1~` | Abstract base. It cannot identify a concrete caller. |
| `account-management-sdk` | `gts.cf.core.identity.principal.v1~cf.core.identity.user.v1~` | A verified user or admitted user subtype can participate in direct membership. |
| `account-management-sdk` | `gts.cf.core.identity.principal.v1~cf.core.identity.service_account.v1~` | Service accounts may receive direct role assignments and cannot join user groups. |

The [Fabric authorization design](../../../../../docs/arch/authorization/DESIGN.md) identifies the authenticated caller as the subject. [VerifiedPrincipal](../../../../../docs/arch/authorization/ADR/0005-verified-principal-request-extension.md) carries verified claims. RBAC can also assign roles to a group. A group is an assignment target only. Its resource type does not extend the authenticated principal hierarchy. AM management resources, OAuth client IDs and principal types retain distinct meanings.

[Authentication normalization](https://github.com/constructorfabric/gears-rust/issues/5507) owns issuer-specific mappings and validation. Consumers use the resulting trusted classification and recognized derivation rules under [#5508](https://github.com/constructorfabric/gears-rust/issues/5508). Preserve the concrete type, including custom subtypes. A delegated credential retains its verified owner's identity. Never infer a user from a credential kind, a string suffix or a UUID.

The application supplies the registered schemas and trusted classification at the integration boundary. An alternative deployment can do so without running the native AM gear. The read contract defines no second principal enum or registry. Domain mappings such as quota and licensing stay with their owners. Before enabling user-group grants, verify that authentication and the IdP adapter agree on user classification. An unsupported classification cannot enable user access.

#### Tenant and identity references

A user reference is the home tenant and the user ID together. It is a lookup key. It carries no authority and cannot classify a principal. Keep the concrete principal type on the original actor or verified context. A UUID alone does not tell a provider which tenant or IdP context to use. The Identity Resolver SDK defines distinct types for user and group IDs, and AM uses them on the read side.

The [SecurityContext](../../../../../libs/toolkit-security/src/context.rs) identifies the caller. The explicit `tenant_id` of a request selects the tenant whose users and groups are read. An authorized parent administrator can look up a child tenant's user. A resource's tenant determines the scope of access to that resource and cannot substitute for the home tenant of a user.

Back user and group IDs with stable UUIDs. The user ID must match the authenticated subject ID for that user. Never link accounts by matching names or email addresses. Service accounts are a separate kind and cannot join user groups in v1. A group ID is never sufficient evidence of a user's identity.

#### Stored actor references

For new `created_by`, `updated_by` and audit actor references, capture `subject_id`, `subject_type` and `subject_tenant_id` from the verified writer's context. Store the actor separately from the affected resource and user. Preserve the concrete canonical subject type. Leave missing or unknown historical types unresolved. If the actor tenant is missing, keep the record without a resolved name and never guess the tenant. Contracts that resolve names for display are not part of this proposal.

### 3.2 Component Model

AM keeps one SDK. The read contract, its models and its REST projection belong to the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984), a resolver gear with plugins like authn-resolver and tenant-resolver. AM supplies one of its plugins. Another provider of users and groups can supply its own.

```text
gears/system/account-management/
├── account-management/          Group service, store and the plugin of the Identity Resolver
└── account-management-sdk/      Management, IdP, lifecycle and grant guard contracts
gears/system/identity-resolver/  Contract for authorization, plugin selection, REST role
```

```mermaid
flowchart LR
    Client[Management clients] --> Write[AM group service]
    Write -->|Check assignments| Guard[Grant authority]
    Write -->|Verify member| IdP[Identity provider]
    Write -->|Commit| DB[(AM primary)]
    Client --> List[AM listings]
    List -->|Visible names| IdP
    List -->|Scoped group reads| DB
    RBAC[Authorization] --> Resolver[Identity Resolver] --> Reader[Trusted membership reader]
    Reader -->|Complete direct links| DB
```

#### AM group service

- [ ] `p1` - **ID**: `cpt-cf-user-groups-component-management`

##### Why this component exists — AM group service

Every membership change needs consistent checks.

##### Responsibility scope — AM group service

Owns management, unique names, grant checks, audit intent, retirement and the names for a viewer.

##### Responsibility boundaries — AM group service

Delegates identity verification to the IdP and role policy to the grant authority.

##### Related components (by ID) — AM group service

- `cpt-cf-user-groups-component-reader` — owns the state used for direct membership queries.

#### Trusted membership reader

- [ ] `p1` - **ID**: `cpt-cf-user-groups-component-reader`

##### Why this component exists — Trusted membership reader

The authorization evaluator cannot depend on permission to browse a directory.

##### Responsibility scope — Trusted membership reader

Returns direct IDs and the state of a group from committed AM state.

##### Responsibility boundaries — Trusted membership reader

No mutations, labels, policy evaluation or calls to remote identity providers.

##### Related components (by ID) — Trusted membership reader

- `cpt-cf-user-groups-component-management` — owns the state that the reader returns.

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-am-management`
- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-platform-reader`

| PRD interface | Contracts | Technology and location |
|---|---|---|
| `cpt-cf-user-groups-interface-management` | `cpt-cf-user-groups-contract-idp`, `cpt-cf-user-groups-contract-grants` | [AM REST and SDK](#am-management-api) |
| `cpt-cf-user-groups-interface-authorization` | `cpt-cf-user-groups-contract-reads` | [Plugin of the Identity Resolver](#trusted-reader-for-rbac) |
| `cpt-cf-user-groups-interface-viewer-names` | `cpt-cf-user-groups-contract-idp` | [Second plugin of the Identity Resolver](#names-for-a-viewer) |

**Contracts**: The group service consumes the IdP and grant authority contracts. The trusted reader implements the plugin contract of the Identity Resolver.

**Technology**: Rust SDK contracts and authenticated HTTP operations with JSON payloads.

**Location**: The proposed routes below extend the [AM API](../account-management-v1.yaml) once accepted. Keep the published specification unchanged during review. Register each public operation with ToolKit `OperationBuilder`, stable operation IDs, authenticated context, the matching permission and standard errors. The trusted reader has no public operation.

#### AM management API

All paths below are relative to `/account-management/v1/tenants/{tenant_id}`. The server validates the requested tenant against the authenticated scope.

**Endpoints Overview**:

| Method | Path | Description | Stability |
|---|---|---|---|
| `GET` | `/user-groups` | Cursor page with stable ordering and ID tie-breaker. Filter by name or IDs. | Experimental |
| `POST` | `/user-groups` | Accept a name. Return 201, Location, representation and ETag, or 409 for a name already taken. Server issues a UUID and fixes the owning tenant. | Experimental |
| `GET` | `/user-groups/{group_id}` | Return group metadata and its ETag. | Experimental |
| `PATCH` | `/user-groups/{group_id}` | Rename using If-Match. Return 409 for a name already taken. | Experimental |
| `DELETE` | `/user-groups/{group_id}` | Require If-Match. Return 204 on deletion, 409 for a blocker or 202 for a pending check. No force switch. | Experimental |
| `GET` | `/user-group-deletions/{operation_id}` | Return the authorized deletion outcome even after the group disappears. | Experimental |
| `GET` | `/user-groups/{group_id}/members` | Cursor page of direct users. Resolve permitted display fields in batches. | Experimental |
| `PUT` | `/user-groups/{group_id}/members/{user_id}` | Ensure one direct link. Require `Idempotency-Key`. Verify identity and delegation first. Return 204 on success, including an already present link. | Experimental |
| `DELETE` | `/user-groups/{group_id}/members/{user_id}` | Ensure the link is absent. Authorized retries return 204. | Experimental |
| `GET` | `/user-group-memberships` | Filter by a bounded list of user IDs or by group ID. Return direct links with group ID and permitted display name, paginated across the result. | Experimental |

Group representations in management responses include `id`, `tenant_id`, `name`, `state` (`active` or `deleting`) and timestamps. Names are normalized to Unicode NFC, trimmed and up to 255 characters, with at least one character that can be seen. AM refuses control characters, controls of the writing direction and the invisible characters U+200B, U+2060, U+FEFF and U+00AD, and a raw name above 4 KiB. A request body has at most 8 KiB. Names are unique in the tenant without regard to letter case and to characters that nobody can see. Those stay in the name, because some languages and emoji need them. Letters of other alphabets that look alike are not covered. A `deleting` group keeps its name. A refusal for a taken name does not identify the other group. References always use the UUID.

Page membership rows in AM before resolving permitted labels. For reverse lookups use the user index and a `$filter=user_id in (...)` with 1–100 input IDs. Bind cursors to the normalized filter, caller visibility and tenant. Cap pages at 100 rows. Return `items` and `page_info.next_cursor`, without a total count, as the [querying guideline](../../../../../guidelines/DNA/REST/QUERYING.md) requires. If a consumer needs the number of members, add a separate operation. Only a completed authorized walk establishes an empty list. An identity provider failure must not change the set of direct links.

**Pending deletion.** When checks outlast the request, return 202 only after persisting the operation. Include `Location: /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}` and `Retry-After`. The address has the prefix of the gateway, as every `Location` here. The monitor returns 200 with the group ID and `pending`, `blocked` or `deleted`. A blocked outcome includes a public reason without hidden role details. Keep terminal outcomes for 24 hours after completion, then return 404. Like every operation on groups, the monitor needs an active tenant. Group GET and list show `deleting` until the group disappears or returns to `active`.

A fresh DELETE with the current ETag while deleting returns 202 and the same monitor. A stale If-Match returns 412. After completion a fresh DELETE sees the restored group or 404. A matching replay key follows the replay rules below.

**Retries.** Use [REST §8](../../../../../guidelines/DNA/REST/API.md#8-concurrency--idempotency). For group POST, PATCH and DELETE and member PUT and DELETE, retain keyed 2xx responses for 24 hours. These access-changing operations can be retried after an overnight outage, beyond the one-hour default. An old request must never recreate a revoked link within that window.

Member PUT requires `Idempotency-Key` and returns 400 without it. Suppose an addition succeeds, its response is lost and an administrator removes the link. A retry without a key would look like a new addition and restore the access. With the key it returns the original answer and changes nothing. To add the user again, send a new key. This protection lasts for the 24 hours above. A client that lost a response must not repeat the request later than that. It reads the members and sends a new request if the user is still missing. The SDK takes the key as a mandatory argument. The other operations accept the key but do not require it, because repeating them cannot confer access.

Scope `Idempotency-Key` by caller, tenant, operation and the IDs that the operation names. A creation has no ID yet. A member operation has both. Check a repeated request like a new one: 403 without the permission, 400 for an inactive tenant and 404 when the scope of the caller no longer covers the group. In none of these cases is the change made again. After authorization, match the payload and original preconditions before testing a fresh If-Match. Return 409 on key misuse. Serialize concurrent duplicates. Store what the request was told and not an HTTP response, and build the first and the repeated response from it in the same way. Replay it with `Idempotency-Replayed: true`, including the original monitor URI for a 202. Clients poll that URI for the final result. A repeated deletion gets the 202 again whatever has happened since, with one exception: when the time of the first request was over while the deletion was just ending, it gets 204 if the group is gone, and is a new request if the group has stayed. Do not cache errors. Use RFC 9457 errors with stable reasons for taken names, conflicts and blockers.

**Outcome not known.** When the answer of the database to a COMMIT is lost, the request ends with 503, and its text says that the change may have been made. A 504 of the gateway leaves it open too. The same key gives the answer. Without a key the client reads the group or the members.

**Time limits and caches.** AM ends the deletion of a user or a group after 65 seconds with an answer of its own. The gateway allows 70 seconds for these two and for an addition, so its maximum must not be lower. Answers about users, members and links have `Cache-Control: no-store`. A filter or a cursor with U+0000 is 400.

#### Permission model

Register separate AM permission targets for user groups and direct memberships. Restrict changes to the owning tenant. Enforce existing tenant status and barrier policy in both REST and SDK operations.

Use proposed AM resource types `gts.cf.core.am.user_group.v1~` and `gts.cf.core.am.user_group_membership.v1~`. Permission names below expand to `gts.cf.toolkit.authz.permission.v1~cf.core.am.<name>.v1`. All management requests use the caller and tenant in the path. Apply PolicyEnforcer constraints to the owning tenant and affected resources in both REST and SDK.

| Operation | Permission | Additional checks |
|---|---|---|
| GET collection or group | `user_group_list` or `user_group_read` respectively | Filter by visible groups |
| POST group | `user_group_create` | Enforce the unique name |
| PATCH group | `user_group_update` | Enforce the tenant and the unique name |
| DELETE group | `user_group_delete` | Verify assignments and blocking references |
| GET deletion outcome | `user_group_delete` | Reauthorize against the original tenant and stored target scope, including after deletion |
| GET members or membership links | `user_group_membership_list` | Restrict links to visibility. Require `user_list` for user labels and `user_group_read` for group labels |
| PUT member | `user_group_membership_add` | Verify identity and grant authority |
| DELETE member | `user_group_membership_remove` | Permit authorized removal after the user disappears |

Use the [AM permission registry](../../account-management/src/gts/permissions.rs) for `user_list`. The group permissions are proposed. Apply each policy to all records in a batch and enforce the same visibility for counts as for pages.

The operation that checks whether a user belongs to a tenant asks the IdP. Only an authoritative absence is a "no". Denial, timeout and unsupported verification are errors. Never infer membership from a cached label, a token profile or an empty page.

#### Trusted reader for RBAC

AM answers the two operations of `IdentityResolverApi` as a plugin of the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984). That contract gives facts about users and groups. What follows from them for a role is part of this design and of the grant authority. A user may be allowed to read a project through a group while lacking permission to list groups. To evaluate the project request, RBAC needs that membership. The public listing can filter it out and its own permission check would re-enter RBAC.

Both operations are on the platform plane, and the answer never depends on the caller. In process every gear is trusted. Over the network the resolver accepts only the credential of a workload. Expose no tenant-facing route. Return no profile data. Read one committed snapshot on the primary database without a read replica, public PEP, IdP or RBAC call.

| Operation after the platform context | Required result |
|---|---|
| `get_direct_group_ids(user)` | All distinct direct IDs for `active` and `deleting` groups in the verified user's tenant in one indexed query |
| `get_group_state(tenant_id, group_id)` | `active` or `deleting` for a group of this tenant, otherwise `absent`. `role_assignable` is true in `required` mode, because AM then checks who may change the members, and false in `disabled` mode. An error while the stored mode differs from the mode of the process, also during `closing` |

A read ends after `user_groups.read_timeout_ms`, 1 to 24,000 and 2,000 by default. It must be below the time after which the Identity Resolver gives up.

The caller classifies the evaluated subject before it builds the reference. For a verified user, take `subject_tenant_id` and `subject_id` from the trusted identity. Filter on both fields even when the target resource is in another tenant. Known non-user subjects skip user membership loading and follow their own authorization rules. Missing, unknown, abstract or untrusted types cannot enter the user path. Fail a required user evaluation before any membership query if classification or either ID is unavailable. Do not query the type registry or IdP on this path. The state of a group is asked with the tenant that owns the group. The authorization consumer applies role scope, assignment policy, inheritance and barriers.

Evaluate existing grants from the committed direct links. Never filter them through `get_group_state`: a `deleting` group still confers its roles. A deletion check cannot suspend access. Explicit removal of a link takes effect immediately on the next fresh read, including during deletion. A matching identifier in RG says nothing about a native group.

Return only the projection needed by the evaluator. Avoid OData parsing, per-page dictionary hydration, profile lookups and per-group calls. Enforce the maximum number of direct groups per user atomically on insert. The maximum limits additions only: a user who is above a lowered value keeps every group and cannot join another one, and startup does not depend on it. A defensive overflow check at read time detects inconsistent data. It uses a fixed ceiling above every accepted setting, so that replicas with different settings give the same answer during an update. Never truncate or treat unavailable membership data as an empty set. A missing binding, timeout, overflow or partial result fails the grant load. Never fall back to a public listing, cached grants or RG. Read committed revocations on the next check.

#### Names for a viewer

AM has a second plugin, for `IdentityDirectoryApi` of the Identity Resolver. It checks every request with the permissions of the viewer, the same ones as on its own routes. A group that the viewer may not see is left out like a missing one. For users AM has one permission for the whole tenant: whoever has it sees each of them, and no single user can be hidden.

| Operation | Permission in the tenant | Source |
|---|---|---|
| `get_users` | `user_list` | IdP point reads, bounded per batch |
| `get_groups` | `user_group_read` for each group | AM database |
| `is_user_in_tenant` | `user_tenant_verify`, a permission of its own because the answer says whether a person exists | IdP point read |

- **Order.** The policy decides before anything is read, then AM looks at the tenant, then it reads.
- **One refusal.** A tenant that does not exist, is not active or that the viewer may not see gives the same refusal, so nobody learns which tenants there are. It does not raise the metric for denied access to another tenant, because a page that asks for names for every viewer is normal use.
- **Failures.** One failed read fails the whole question. A user is missing only when the IdP says so.
- **Time.** At most eight reads run at the same time, and a question ends after four seconds, before the resolver gives up.
- **Load on the IdP.** The limit of eight holds for one question of at most 100 users. Nothing limits all questions together. The routes for other processes are off by default, and the limits of the host apply to them.

#### Grant authority boundary

Configure one mode across all replicas and every assignment writer. AM keeps the accepted mode in [`user_group_grant_mode`](#table-user_group_grant_mode). Changes require a coordinated restart with writes quiesced and in-flight admissions drained. Reject mixed modes.

- **`required`.** Bind exactly one in-process `UserGroupGrantGuard` from the AM SDK. Its registration must declare `assignment_policy = roster_independent`. Missing, unknown or roster-dependent policies fail readiness. Never fall back to disabled mode. A runtime failure blocks new links and leaves deletion pending.
- **`disabled`.** Require a fresh installation with group assignments switched off or an authoritative check proving zero existing and pending grants before switching. Fail readiness if that cannot be established. Every assignment writer must validate its target and reject group grants, including imports and retries. No group is `role_assignable`. Skip guard calls only in this mode.
- **Switching from `required` to `disabled`.** Store `closing` first. Every replica then refuses additions, and `get_group_state` is an error, so no new assignment can become active. Only after that ask the guard about every group and store `disabled`. Return to `required` and fail readiness if an assignment is left or the guard cannot answer. A database that has groups but no stored mode goes the same way. AM asks about every group before it serves requests, so this one start can take minutes with many groups. Whether the check should run beside the service is open.

The guard exposes two reads.

| Operation | Result |
|---|---|
| `check_member_addition(caller, tenant_id, group_id, user_id)` | Allow only if the caller can confer every current group role at its actual scope. Return denial or unavailable explicitly |
| `has_blocking_assignments(tenant_id, group_id)` | `Present` for live grants or pending reservations, `Absent` only after a complete check. Its error says only that there is no answer, and it prevents the deletion |

This protocol requires a grant authority whose right to assign a role covers every eligible current and future group member, independent of the roster. A grant committed before the check must be visible to it. A concurrent grant after the check can be ordered after the addition because its authorization is independent of that addition. If assignment policy depends on the roster, reject this configuration. Such a provider requires a separate serialization protocol. The test authority must exercise both policies.

The guard runs in the process of AM. In Platform 1.0 the grant authority runs in another service, so the guard needs a remote form: the same two reads as a ToolKit contract. The first read passes the caller on, because the decision is about the rights of the caller. The second one is a platform call. The form is open in [#6375](https://github.com/constructorfabric/gears-rust/issues/6375). It is needed for additions and deletions only. An access check never calls the guard, and a guard that cannot answer blocks additions and keeps deletions pending, so no access is given by mistake.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|---|---|---|
| AuthZ Resolver | PolicyEnforcer | Enforce the caller's operation and resource permissions. |
| Tenant Resolver | Tenant hierarchy reads | Resolve tenant status, scope and barriers. |
| Resource Group | Legacy RG type and ownership checks | Keep lifecycle and resource-scope behavior intact. |
| Authorization provider | AM grant guard | Evaluate membership delegation and deletion blockers. |
| Identity Resolver | Two plugin contracts | Give authorization the direct groups of a user and the state of a group, and other gears the names that a viewer may see. |

Propagate the caller's SecurityContext for scoped operations. Use a separate trusted binding for evaluation. Depend on versioned SDKs and keep provider internals private.

#### Dependencies and failure boundaries

| Operation | Dependency with native AM | Consequence |
|---|---|---|
| Resolve direct memberships for an ordinary tenant grant | RBAC → Identity Resolver → AM reader → AM storage | No RG membership call. A reader error fails the grant load closed. With the reader beside RBAC no process of AM is needed, only its database. |
| Evaluate a grant scoped to a resource group | RG resource hierarchy and scope evaluation | RG outages can still affect these decisions. |
| Add members or assign roles | AM, IdP for binding checks, and RBAC for delegation | A local membership transaction cannot serialize remote role and identity changes by itself. |
| Retire a tenant | AM lifecycle hooks and RG ownership checks | AM owns tenant hierarchy. RG remains involved in deciding whether resources block deletion. |

An embedded reader still shares process and database resources. A reader in another service adds a network call to every access check. Neither topology makes the entire service independent of RG. AM still relies on RG at startup for the legacy contract. Test runtime isolation separately from startup and shared resource contention.

Limit concurrent administrative database work in the application and measure shared pool wait: at most two writers for a tenant, and for all tenants together a part of the pool that leaves a quarter of it, at least two connections, to reads. A writer waits at most ten seconds for its turn and ten for a locked row, and a write has 60 seconds with all its repetitions. The database ends a statement after 54 seconds, but it has no limit for a COMMIT. The transaction goes on when the caller has gone. After 60 seconds the caller has an answer and the next writer of the tenant its turn. The write row and the place in the pool stay taken until the connection is back, so writers can never take the connections of the reads. A stop waits up to 15 seconds for writes that have begun. An outage of the database is 503. Every other error of the database is 500 until somebody repairs the cause. Do not assume a separate toolkit pool for the reader. Never hold a connection during remote checks. Test initialization without an AM → AuthZ → reader → AM cycle.

#### Change in authorization

[RBAC PR #4736](https://github.com/constructorfabric/gears-rust/pull/4736) reads groups, memberships and names from RG through its port `RbacRgRead`. Switch direct memberships and the check of a group principal to the Identity Resolver together. Keep RG for resource scopes. A failed membership load fails the authorization check. Names of users and groups for display come from `IdentityDirectoryApi` with the permissions of the viewer.

### 3.5 External Dependencies

#### Identity provider

- **Contract**: `cpt-cf-user-groups-contract-idp`

| Question | Authority | Use |
|---|---|---|
| Is tenant B below tenant A, and is there a barrier? | [AM tenant closure](../../account-management/src/infra/storage/entity/tenant_closure.rs) via Tenant Resolver | Tenant hierarchy, status and barrier queries |
| Does user U belong to tenant T? | IdP via the proposed point verification operation | Validate a new link before writing it |
| Which groups directly contain U? | Native AM membership index | Reverse lookup and authorization without an IdP call |

Tenant closure contains no user references. It cannot answer direct membership queries or confirm a user’s tenant.

The existing [AM user service](../../account-management/src/domain/user/service.rs) implements `get_user` through a filtered list. The [Keycloak facade](../../plugins/keycloak-idp-plugin/src/domain/user_facade.rs) accumulates tenant-group members before applying that filter. Its `MEMBERS_DRAIN_HARD_CAP` bounds memory for a single list operation. At the default 200 records per page, the 50th full page triggers the 10,000-row guard before the plugin can establish completion. This limit does not constrain the tenant tree or the number of users a tenant may own.

Add a typed IdP point read returning a user record for a known tenant. Use it for membership verification, individual user reads, bounded batch hydration and admission of user deletion. Verify the record before projecting labels or a boolean. A provider without this capability returns an explicit unsupported error. The Keycloak adapter deletes only members of the tenant's own group. A user who carries the tenant attribute but was never added to that group, such as the platform administrator bound at bootstrap, can be read but not deleted through AM. Never fall back to listing the tenant or inferring ownership from links.

The Keycloak adapter can use the user-by-ID request used by `read_user_owner_tenant`. Select the realm from trusted tenant metadata. Validate the returned UUID, verified user classification and exactly one valid matching `tenant_id` attribute. The current Keycloak provisioner writes `user_type = user`. Interpret provider-specific attributes only inside the trusted adapter under an explicit mapping consistent with authentication. Accept admitted user subtypes and reject ambiguous or unknown types. A record without a type counts as a user only if it is a member of the tenant's own Keycloak group, which AM fills with users and never with service accounts. Otherwise reject it. The caller's type cannot establish the proposed member's type. The IdP tenant attribute is authoritative under ADR-0006. Only an answer of the IdP about this user means that there is no such user. A 404 for the realm or from a proxy is unavailability. The log of the adapter names no user. AM names the user in its audit log, with the same digest of the reason. A tenant group listing is a discovery mechanism. Do not use it to prove binding. For a record without a type, read the groups of that one user, after its tenant attribute has proved the binding. Reject service accounts, absent, malformed, foreign or ambiguous bindings and inconsistent provider data. Distinguish a missing user from an invalid record or an unavailable provider. Generic listing and its memory cap remain unchanged.

**Who is trusted with the type.** `tenant_id` and `user_type` of a Keycloak user have three writers: AM when it creates a user, AM when it creates a service account, and the administrators of the realm. Administrators of the realm are inside the trust boundary. The same two attributes become the claims of every token, so whoever can change them can already sign in as any user of any tenant, with or without groups. The same holds for the members of the tenant's own Keycloak group. A user must not be able to change these attributes: the user profile of the realm keeps them read-only for users, which belongs to the realm setup that the operator provides.

AM reads the type each time a member is added and never keeps it. What it does then:

| Type at that moment | Result |
|---|---|
| A user type | The user can be added |
| A service type, an unknown type or several types | Refused |
| No type, member of the tenant's own Keycloak group | The user can be added |
| No type, not a member of that group | Refused |

A later change of the type does not remove a link that exists. It changes the tokens of that account at once, and the groups of an account count only for a caller that authentication has classified as a user.

#### Relational database

Use the AM database through SecureConn. PostgreSQL and SQLite serialize local writes as described in [persistence](#37-database-schemas--tables). Separate database roles are needed for database-level isolation.

### 3.6 Interactions & Sequences

#### Add a direct member

**ID**: `cpt-cf-user-groups-seq-add-member`

**Use cases**: `cpt-cf-user-groups-usecase-add-member`

**Actors**: `cpt-cf-user-groups-actor-manage`, `cpt-cf-user-groups-actor-grant`

```mermaid
sequenceDiagram
    participant Admin
    participant AM
    participant IdP
    participant Guard
    participant DB
    Admin->>AM: Request membership in the selected tenant
    AM->>DB: Read current revision and retirement state
    AM->>IdP: Verify user and home tenant
    IdP-->>AM: Authoritative identity
    opt Group grants enabled
        AM->>Guard: Check delegation for current grants
        Guard-->>AM: Decision
    end
    alt All checks allow
        AM->>DB: Recheck state and commit link and audit intent
        DB-->>AM: Committed
        AM-->>Admin: Success
    else Denied or incomplete
        AM-->>Admin: Error without adding a link
    end
```

**Description**: The service authorizes the caller before reading membership state. A conflict at commit invalidates admission and requires fresh checks.

#### Evaluate after revocation

**ID**: `cpt-cf-user-groups-seq-recheck`

**Use cases**: `cpt-cf-user-groups-usecase-recheck`

**Actors**: `cpt-cf-user-groups-actor-member`, `cpt-cf-user-groups-actor-authz`

```mermaid
sequenceDiagram
    participant RBAC
    participant Reader
    participant Primary
    RBAC->>Reader: Verified user and home tenant
    Reader->>Primary: Read direct IDs for active and deleting groups
    alt Complete snapshot
        Primary-->>Reader: Current group IDs
        Reader-->>RBAC: Complete set
    else Incomplete or unavailable
        Reader-->>RBAC: Fail the grant load
    end
```

**Description**: A fresh read observes committed removals. Independent grants remain eligible. The reader never invokes the public authorization path.

#### Concurrent changes and retirement

**Membership changes.** Read the active group, its `membership_revision`, the write revision of the tenant and the absence of a pending user deletion in one snapshot. Propose a 60-second deadline for each addition from that snapshot. Sample the database clock again after lock acquisition, avoiding transaction-start timestamps. Call the IdP and guard outside the transaction. Under the tenant write lock, recheck the deadline, active tenant and group, `membership_revision`, removals of this user from this group, retirement record and capacity immediately before insertion. After expiry or invalidation refuse the addition with a conflict. Never repeat the checks on behalf of the caller, because an addition sent before a removal must not undo it. The caller can send the same request again.

Commit the link and audit intent together. Concurrent additions for different people can both commit without repeating external calls. Resolve an existing link before charging capacity.

A removal cancels pending additions of the same user to the same group and no others. It writes a [removal record](#table-user_group_removals) for the pair with the write revision of the tenant, also when there was no link. An addition is out of date if the record of its pair has a higher revision than its snapshot. So nobody can hold up the additions of a group by removing other users, and a synchronization that adds and removes members at the same time repeats nothing. `membership_revision` belongs to the group. It advances when the state of the group changes and then cancels every pending addition. Removal requires no live user and remains available during deletion.

**Group deletion.**

1. Under the tenant write lock check If-Match. Atomically set `deleting`, advance both the representation version and membership revision, record the operation. The stored operation is the queue for recovery. Reject edits, additions and new assignments. Preserve existing links for authorization.
2. In required mode check assignments outside the transaction. In disabled mode there is nothing to ask. On uncertainty keep the operation pending and follow the [202 protocol](#am-management-api). Recovery repeats the checks. On a confirmed blocker restore `active`, advance the representation version and record `blocked`. Return 409 if the request is still open.
3. After a complete negative check, lock again and verify the same pending operation, a group that is still `deleting` and a stored grant mode equal to the mode of the process. Then remove the group and links, record `deleted` and enqueue the audit event atomically. Return 204 if still synchronous. Ignore stale worker results. Never reuse group IDs. A deletion that has begun also ends in a tenant that was suspended in the meantime.

**Concurrent assignments.** In required mode the authority first persists an inert reservation visible to `has_blocking_assignments`. It then reads the state of the group from the primary. Only a group that is `active` and `role_assignable` lets it activate the reserved grant. Keep reservations visible without a gap through activation. Cancel the reservation for every other state and retry after an error without granting access. On restart reconcile unfinished reservations before activation. Thus a reservation made before the deletion check blocks it. A later one sees a deleting or absent group and cannot activate. Existing effective grants remain visible to the blocker check until revoked. Exercise this ordering in the test authority. The product authority must support it or an equivalent serialization guarantee before enabling grants.

**User deletion.** Extend [UserService::admit_deletion](../../account-management/src/domain/user/service.rs) to record a phase and the ID of the last attempt on the existing [pending user deprovision](#table-pending_user_deprovisions) under the same tenant write lock. Release the lock for external calls and reacquire it for each transition. AM sends a delete to the IdP only for a request of an authorized caller. It never repeats one on its own, because the caller may have changed their mind after an error.

| IdP outcome | Recovery and access |
|---|---|
| Definitive rejection with no deletion | Clear the pending record only if it holds the refused attempt. Preserve links. A fresh authorized addition may proceed. |
| Timeout, lost response or uncertain outcome | Keep the record pending. Block additions, preserve links and allow explicit revocation. Five minutes after the last attempt a point read of the user settles the outcome, also after a restart. An absent user is a confirmed removal. A present user was not deleted, so clear the record. A failed read settles nothing. |
| Confirmed removal | Atomically record confirmation and remove native links by indexed user lookup, whatever attempt the record holds: a user who is gone does not come back under this ID. Resume any interrupted cleanup without requiring a live identity. |

After the confirmation every failure is 503 with the reason `USER_DELETED_CLEANUP_PENDING`, also a hook that refuses for good. So an administrator always knows that the user is deleted. An error from before the confirmation says nothing about the user, whom an earlier request can have deleted.

On the native path, after IdP success finish membership cleanup, including existing RG cleanup, before calling `notify_user_deprovisioned`. Retry failed cleanup and hooks idempotently. After all hooks succeed, mark the record completed and clear it once the retention interval below has elapsed. Completed records awaiting expiry never trigger another IdP call or hook.

**Sweep.** A deletion of a user or a group that cannot be finished goes behind the others, without the write row of its tenant. The other deletions of a blocked tenant go behind too, so one tenant cannot hold up the rest. A panic of a plugin concerns one deletion only. A panic of the grant authority counts as no answer. The hard deletion of a tenant that still finds groups or members removes them and leaves a warning.

A bounded periodic sweep reports orphan links to operators: it asks the IdP about a small batch of linked users and ends after 30 seconds. The first pass of a process starts at a random place, and each later one goes on after the last user. It removes nothing. Never infer absence from provider failure. Native groups block normal tenant soft deletion. Preserve existing legacy cleanup and retention rules.

### 3.7 Database schemas & tables

- [ ] `p3` - **ID**: `cpt-cf-user-groups-db-native-groups`

The logical schema below uses symbolic IDs in examples. Grouped column names share a description. The column types and coordination records are proposed. Physical types and migration scripts belong to implementation.

Only the AM repository writes native tables through supported application paths. Database isolation additionally requires distinct roles.

Serialize short write transactions by updating the tenant write row before checking invariants. PostgreSQL locks that row and SQLite serializes writers. Recheck after contention. Retry bounded transient database conflicts and report an explicit conflict for stale edits. Keep checks and writes on the same connection. Check a name inside this transaction and keep a unique index as the final guard.

#### Table: `user_groups`

**ID**: `cpt-cf-user-groups-dbtable-user-groups`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / id | UUID | Immutable tenant and globally unique group ID |
| name | text | Trimmed display name |
| name_key | text | Lowercase form of the normalized name without the characters that nobody can see, for comparison. Computed by AM so that both databases agree |
| version / membership_revision | integer | Representation version, and a counter of state changes that cancels pending additions |
| state | enum | Active or deleting |
| created_at / updated_at | timestamp | Group creation and last edit |

**PK**: `tenant_id, id`

**Constraints**: Unique ID. Unique `tenant_id, name_key`.

**Additional info**: Index on tenant, name and ID for pages. ETags cover name and state. Membership edits leave the representation version unchanged.

**Example**:

| Key | State |
|---|---|
| A / G1 | active, `Admins`, version 1 |

#### Table: `user_group_memberships`

**ID**: `cpt-cf-user-groups-dbtable-user-group-memberships`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / group_id | UUID | Reference to the owning group |
| user_id | UUID | IdP identity reference |

**PK**: `tenant_id, group_id, user_id`

**Constraints**: One direct link per user and group. Both endpoints must belong to the same tenant.

**Additional info**: Reverse index on user, tenant and group for the trusted reader. Store no profile.

**Example**:

| Key | State |
|---|---|
| A / G1 / U1 | one direct link |

#### Table: `user_group_removals`

**ID**: `cpt-cf-user-groups-dbtable-user-group-removals`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / group_id / user_id | UUID | The pair that was removed, with or without a link |
| revision | integer | Write revision of the tenant at the removal |
| removed_at | timestamp | Time of the last removal |

**PK**: `tenant_id, group_id, user_id`

**Constraints**: One row per pair. A later removal replaces it. The row goes with its group.

**Additional info**: Short-lived. The periodic sweep deletes rows older than five minutes, which is longer than the 60-second deadline of an addition. Both use the clock of the database.

**Example**:

| Key | State |
|---|---|
| A / G1 / U1 | revision 17 |

#### Table: `user_group_write_state`

**ID**: `cpt-cf-user-groups-dbtable-user-group-write-state`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id | UUID | Owning tenant |
| revision | integer | Write serialization token. Grows with every write and orders removals and additions |

**PK**: `tenant_id`

**Constraints**: One coordination row per tenant.

**Additional info**: Update before checking local invariants. The token is independent of group ETags.

**Example**:

| Key | State |
|---|---|
| A | revision 17 |

#### Table: `user_group_grant_mode`

**ID**: `cpt-cf-user-groups-dbtable-user-group-grant-mode`

**Schema**:

| Column | Type | Description |
|---|---|---|
| id | integer | Always 1 |
| mode | enum | `required`, `closing` or `disabled`. Only the first and the last can be configured |
| revision | integer | Grows with every change. A change names the revision it has read, so a check that began before another change cannot take effect |
| updated_at | timestamp | Last accepted change |

**PK**: `id`

**Constraints**: One row per deployment.

**Additional info**: A configuration value alone cannot show that another replica runs in the other mode, or that grants existed before a restart. Startup compares the configured mode with this row under the [mode rules](#grant-authority-boundary). Additions and principal validation read it in their own snapshot and fail if it differs from the mode of their process. Reads of existing memberships do not depend on it.

**Example**:

| Key | State |
|---|---|
| 1 | disabled |

#### Table: `user_group_operations`

**ID**: `cpt-cf-user-groups-dbtable-user-group-operations`

**Schema**:

| Column | Type | Description |
|---|---|---|
| operation_id | UUID | Durable operation key |
| tenant_id / group_id | UUID | Tenant and affected group. The group ID is kept after its deletion to check the caller's scope |
| actor / operation / target | scoped reference, action and IDs | Replay scope |
| correlation_id | nullable text | Request ID of the caller, for the audit event of a deferred outcome |
| replay_key / payload_hash | optional key and digest | Request identity including preconditions |
| state / outcome | state and optional result | Deletion status, distinct from the original HTTP response |
| response / monitor_id | optional answer and UUID | What the request was told, and link to the original deletion operation |
| created_at / updated_at | timestamps | Admission and last transition |
| expires_at | nullable timestamp | Expiry of a completed replay record |

**PK**: `operation_id`

**Constraints**: A scoped replay key identifies a single request payload.

**Additional info**: Include the affected member in the target where applicable. Allow one pending deletion per group. A deletion is one row, and the stored answer of a request with a key is another one that names the deletion in `monitor_id`. Additional replay keys can reference the same monitor. Retain successes and monitor outcomes as specified in the [management API](#am-management-api). Never expire unfinished work.

**Example**:

| Key | State |
|---|---|
| O1 | pending deletion of G1 |

#### Table: `pending_user_deprovisions`

**ID**: `cpt-cf-user-groups-dbtable-pending-user-deprovisions`

**Schema**:

| Column | Type | Description |
|---|---|---|
| tenant_id / user_id | UUID | Existing retiring subject key |
| created_at | timestamp | Existing admission time |
| attempt_id | nullable UUID | Last attempt to delete the user. A refusal clears the record only if it belongs to this attempt |
| state | enum | Pending IdP outcome, confirmed cleanup in progress or completed |
| actor_id / actor_type / actor_tenant_id | nullable references | Who asked for the last attempt, for the audit when the sweep finishes it |
| correlation_id | nullable text | Request ID of the last attempt |
| updated_at / confirmed_at | timestamp and nullable timestamp | Last transition or failed try, and first confirmed removal of the current deletion. A new attempt clears it |

**PK**: `tenant_id, user_id`

**Constraints**: Extend the [existing m0009 record](../../account-management/src/infra/storage/entity/pending_user_deprovisions.rs). Treat pre-upgrade rows as pending. A stale refusal cannot clear a newer attempt.

**Additional info**: Block additions while a record exists. Never expire unfinished work. After hooks succeed, clear completed records at the later of completion and five minutes after confirmation. A periodic sweep runs once a minute on one replica. It removes expired records without a turn of the tenant writers, because an addition that is still possible then is past its deadline. The five-minute interval exceeds the 60-second addition deadline. Both checks use the same database clock under write serialization, so an attempt started before deletion cannot outlive this protection. Monitor pending age from `created_at` and stalled progress from `updated_at`.

**Example**:

| Key | State |
|---|---|
| A / U1 | pending deprovision |

#### Transactional delivery

Use the [ToolKit transactional outbox](../../../../../libs/toolkit-db/src/outbox/mod.rs) in the AM database. Enqueue audit intents in the same transaction as the state change. ToolKit owns their leases, retries, dead letters and delivery storage. Handlers deduplicate by event ID and verify operation state before applying changes. Alert on dead letters. SQLite uses one processor process.

Unfinished deletions of groups and users do not use the outbox. Their stored rows are the queue, and a sweep takes them further once a minute on one replica at a time. A message would be a second queue that can end as a dead letter while the deletion is still open.

Follow the [AM audit policy](../DESIGN.md). The request pipeline records caller actions and denials. Until the platform append-only sink is available, emit committed changes and recovery events as structured `am.events` logs. Include the event and correlation IDs so retries and request records can be correlated. Keep the original verified actor on a deferred edit. An event without an actor stands for autonomous cleanup and is logged with `actor=system`. The deletion of a user or a group that the sweep finishes names the person who asked for it.

The Audit gear ([#5736](https://github.com/constructorfabric/gears-rust/issues/5736)) is a missing dependency of UG-10. Until it exists the record is a log line, which can be lost and cannot be queried. The events already have the fields of the planned base schema ([#6271](https://github.com/constructorfabric/gears-rust/issues/6271)), so the move changes the delivery and not the events.

| Field of the base schema | Value here |
|---|---|
| actor | ID, type and home tenant of the verified caller, or none for autonomous cleanup |
| tenant | Tenant of the group |
| resource | Group ID, and the user ID for a membership |
| action | `user_group_create`, `user_group_update`, `user_group_delete`, `member_added`, `member_removed` |
| outcome | `ok`, `denied` or `failed`, with a stable reason for the last two. `TENANT_NOT_ACTIVE` is a reason of its own, and `VALIDATION` is only for bad input. `failed` with `OUTCOME_UNKNOWN` means that nobody knows whether the change was made. If it was, an `ok` line follows. Lines about deleted users and tenants can have the outcome `unknown` |
| correlation | Request ID of the caller, if it has 1 to 128 visible ASCII characters |

#### Temporary mechanisms

Two parts of this design are local because the platform has no shared one yet. Both keep their rules inside AM, so a move does not change the API.

| Mechanism | Shared owner | Move |
|---|---|---|
| Replay of requests with an `Idempotency-Key`, table `user_group_operations` | The store proposed in [#5480](https://github.com/constructorfabric/gears-rust/issues/5480) | Replace the table once the store keeps a full response and is written in the transaction of the change |
| Status of a pending deletion, `/user-group-deletions/{operation_id}` | `task-engine` | Keep the route and read the status from there once it can finish a deletion in a transaction of AM |

### 3.8 Deployment Topology

- [ ] `p3` - **ID**: `cpt-cf-user-groups-topology-bindings`

#### Services in Platform 1.0

Platform 1.0 runs authorization, tenant-resolver and RG in one service and AM in another ([#6289](https://github.com/constructorfabric/gears-rust/issues/6289), [#6283](https://github.com/constructorfabric/gears-rust/issues/6283)). Authorization needs the groups of a user on every access check. The Identity Resolver makes the place of the reader a decision of the deployment:

| Layout | Reader | Cost of an access check | Needs |
|---|---|---|---|
| One process | AM registers its plugin in the process | A call in the process, one query | `identity_plugin.enabled` of AM. This is the first delivery |
| Reader beside authorization | The plugin runs in the authorization service and reads the AM database through a read-only role and its own pool | A call in the process, one query | The plugin as its own crate |
| Reader beside AM | The Identity Resolver runs with AM and serves its REST role | A network call and one query. AM must be up for every access check | `identity_plugin.enabled` of AM and `rest.enabled` of the resolver. Each consumer gets the address by configuration, because a host lists only its main gear in the service directory |

The names for a viewer come from the process of AM in every layout, because they need the IdP. For consumers in other processes the resolver there also needs `rest.directory_enabled`.

The second layout is the target for 1.0. The tenant tree of AM takes the same way in [#6532](https://github.com/constructorfabric/gears-rust/issues/6532). Rules for it:

- The role can only read `user_groups`, `user_group_memberships` and `user_group_grant_mode`.
- The schema of these tables is a contract between AM and the plugin. The plugin checks the migration version of AM at startup and reports not ready until it fits.
- It reads the primary database. A replica is not allowed, because a removal must work at the next check.
- AM can be down without an effect on access checks. Its database cannot.

Until the plugin exists as its own crate, group roles need AM and the policy decision point in one process, or the third layout. Remote grant checks are a separate open point, see the [grant authority](#grant-authority-boundary).

#### Resource Group and vendors

RG stays supported for grouping users as resources, for example classes, departments or teams. In a deployment with native groups such a group cannot receive a role. A vendor whose own groups should give access supplies a plugin of the Identity Resolver and need not copy members into AM.

The RG type `cf.core.am.user_group.v1` is deprecated. The steps:

1. **Now.** AM keeps publishing the type, with tenant cascades and user cleanup unchanged. New integrations use native groups.
2. **Native groups switched on.** AM registers a membership guard in RG that refuses every addition to a group of this type. Removals and deletions keep working. The guard runs in the process of RG. Where RG runs in another service, authorization still reads one source only, because the Identity Resolver selects one plugin.
3. **Transition of existing installations** under [#6331](https://github.com/constructorfabric/gears-rust/issues/6331). It verifies memberships and grants before the switch and turns nested groups into flat ones.
4. **After the transition** the type and its cleanup are removed in the next major version of AM.

Choose one principal source for the deployment. Initially enable native groups only on new installations where all assignment and authorization consumers use the native contract. The setting `user_groups.enabled` makes that choice and is off by default. While it is off, AM refuses to create a group or add a member. Reads, renames, removals and deletions keep working, so existing data stays manageable. The setting `identity_plugin.enabled` makes AM the provider behind the Identity Resolver, for both contracts. It stays on as long as groups of AM give access. Never combine both sets or resolve an unknown native ID through RG.

#### Wiring and lifecycle

For required mode follow the [ClientHub lifecycle](../../../../../docs/toolkit_unified_system/03_clienthub_and_plugins.md) and [RG guard registration](../../../resource-group/resource-group/src/gear.rs).

1. Before `init`, the grant authority publishes a versioned guard plugin instance with the policy declaration through `gts_publication`.
2. During `init`, AM binds each of its two plugins of the Identity Resolver to the instance that the runtime admitted. The authority binds its guard with `bind_plugin_instances` as a scoped ClientHub client. Neither side resolves the other during this phase.
3. During `post_init`, the authority resolves `IdentityResolverApi` and AM resolves the admitted local guard instance. Check uniqueness, policy and the configured mode before readiness. Reject missing required bindings. Start serving only after both sides are ready.

In disabled mode register the plugins as above without a guard dependency. Enforce the [startup conditions](#grant-authority-boundary) before readiness.

For [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) the direction of calls is this. Authorization calls the reader, which ends at the database and never calls authorization. AM management requests call authorization. AM calls the grant authority when a member is added or a group is deleted. No access check waits for a call of AM to authorization, so there is no circle on that path.

AM remains responsible for writes, the management REST API, audit and lifecycle. Existing deletion hooks remain in the AM SDK. A product replacing AM must provide compatible grant checks and cleanup delivery or a bridge for hook consumers before serving grants. Changing the implementation behind a contract must never silently change identifiers or grant semantics.

## 4. Additional context

### 4.1 Operations and data protection

Treat actor identifiers, tenant associations and user names as access-controlled personal data under [AM policy](../DESIGN.md) and [security guidance](../../../../../guidelines/SECURITY.md). Keep profiles and credentials out of membership storage, telemetry and error details. Audit edits, denials and recovery with a correlation ID. Monitor query latency, reader failures, contention, the age of pending cleanup and the passes of the sweep. In the outcomes of the sweep `undecided` can end by itself, and `broken` needs a repair. Apply the existing retention rules to audit and lifecycle data.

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

These are measurements of one SQL statement. They exclude pool contention, further pages, type hydration, the proposed group eligibility join, other authorization work and the cost of maintaining the index. They establish the value of testing an indexed reader. They do not establish parity between RG and native AM.

#### Native reader benchmark plan

Benchmark the native reader with PostgreSQL, a test SDK consumer and fixed subject IDs. Baseline 300,000 native links, then grow unrelated AM links to 3 million and 30 million. Vary RG traffic independently. Sample subjects with 0, 3, 25, 26, 100 and the maximum supported number of memberships. Keep subject memberships and offered load fixed. Include a separate run under AM pool contention. Warm up and repeat each profile at least three times. Report p50, p95, p99, throughput, errors, database calls, pool wait, CPU and buffer reads. Do not put subject IDs in metric labels.

Instrument the Keycloak fixture independently. For a single addition, profile read and admission of user deletion, count point requests and assert zero calls to the tenant member listing. For an authorization read, assert zero IdP and RG calls. Product-wide RBAC latency requires separate integration measurement.

#### Native reader results

The reader of the implementation branch was measured on 2026-12-26 with its `membership_reader` benchmark. PostgreSQL 18.6 ran in a Docker virtual machine with 2 CPUs and 8 GiB on an Apple M5 Pro laptop, with `shared_buffers=512MB` and `fsync=off`. The pool had 10 connections and the load was 500 reads per second. The two profiles took turns, 200 measurements of one second each. The table shows the medians. The Identity Resolver was not part of the measurement.

| Native links | p50 in ms | p95 in ms | p99 in ms | Connection wait p95 in ms | Time in the server in ms | Pages per read | Errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| 300,000 | 0.97 | 1.52 | 2.72 | 0.73 | 0.026 | 4.28 | 0 of 100,000 |
| 3,000,000 | 0.97 | 1.53 | 2.63 | 0.74 | 0.029 | 5.34 | 0 of 100,000 |

Over the 360 pairs of all five runs the p95 grew by 1.1%, with a 95% interval of -2.8% to +3.1% for the median. The limit is 10%. Every read ran one statement with the same index-only plan.

The p95 alone does not reliably show a missing index. Without the reverse index it grew by 39.3% in one run and by 5.6% in another, while the pages per read grew from 29 to 744 in both and the time in the server at least fivefold. So watch the pages and the time in the server too, and keep the test that checks the plan.

These results have limits. 30 million links are not measured yet. Three of the five runs were undecided when taken alone, because the virtual machine stopped for 100 to 220 ms every few seconds. Most of the latency is the way to the server, and the pages of the measured users were always in memory. The absolute numbers come from a shared laptop, so a latency budget needs a run on a quiet Linux machine.

### 4.3 Verification in gears-rust

Use REST, SDK, database and provider contract tests in this repository. A test grant authority models assignment behavior and failures. Production role engine changes are outside the acceptance scope.

#### Native release checks

Confirm that AM stores no independent user profile or tenant binding. With native groups switched on, verify that RG refuses additions to a group of the AM type and that authorization has one source, and document database privileges in the test environment. Check the trusted reader at startup and after committed revocation on another replica. Exercise both user and group lifecycle recovery with IdP and grant authority fixtures.

| Requirements | Test and oracle |
|---|---|
| UG-01, UG-09, UG-10 | Verify the writer's recorded identity across tenant boundaries, the native store, permission matrix, unchanged legacy type publication and cleanup, and audit records after REST and SDK operations. Insert same-ID RG fixture data and verify that no native link and no state of a group changes. |
| UG-02, UG-03 | On PostgreSQL and SQLite race two creations and two renames to one name, compare names that differ only in case, reject a foreign first member, retry after a lost response and remove a missing identity. Check the persisted names and link count. |
| UG-04, UG-05 | Test grant-before-join and join-before-grant against a policy fixture. Race both operations. Try both initialization orders. Reject missing or duplicate required guards, missing policy declarations and roster-dependent providers. In disabled mode reject existing and pending grants at startup and all new group assignments at runtime. |
| UG-02, UG-04 | Admit two different users to the same group concurrently with spare capacity. Verify one IdP and guard call per addition and two committed links. Race a removal against a pending addition of the same user and reject the stale attempt. Remove other users, with and without a link, during an addition and verify that it commits. |
| UG-07, UG-12 | Give Admins the Owner role. Time out the deletion check, restart and verify that members still have Owner while new grants and links fail. Exercise explicit revocation. Check 202, the same monitor on retry, stale ETag rejection and restored active state on a blocker. Repeat without grants and verify terminal deletion. Race a reservation before and after the blocker check. |
| UG-06, UG-07 | Delay a grant response and revoke a membership. Verify a fresh read on another instance. Race user retirement with addition, test stale grant cleanup and interrupted deletion, reject tenant deletion with remaining groups and interrupt user deprovisioning before and after IdP success. |
| UG-03, UG-07 | Reject deprovision definitively. Verify that the marker is gone, existing links remain and a fresh authorized addition succeeds. |
| UG-06, UG-07, UG-P4 | Lose the IdP response and restart AM. Verify that pending retirement blocks additions but allows revocation. Reconcile both terminal outcomes and verify that a late response from an earlier attempt cannot clear a newer marker. |
| UG-08, UG-P3 | Verify both directions of membership lookup and pagination. Check binding at 9,999, 10,000 and 15,000 users, including service accounts, missing, foreign, malformed and multi-valued bindings and unsupported IdP reads. |
| UG-12 | Verify a hidden group still confers its direct grant. For a user from A accessing a resource in B, load only A's groups. Reject incomplete user identity. Verify trusted reads without a PEP call. Run the conformance suite of the Identity Resolver against the plugin of AM. |
| UG-13 | Run the conformance suite for names against the second plugin with a policy that decides per viewer. Verify that no read comes before the policy, one refusal for missing, inactive and foreign tenants, an error for one failed read, at most 100 point reads for 100 users and no listing of the tenant. |
| UG-07, UG-10 | Interrupt cleanup before and after hooks. Check hook order, retry, dead-letter recovery and correlated audit output. Advance the clock past the retention interval. Reject an expired addition even after record cleanup. Never age out pending work. |
| UG-08, UG-09, UG-P4 | Test each permission independently. Reject member PUT without a key. Replay collection POST and member PUT after removal, then add the user again with a new key. Check the original ID, replay header, no restored link, payload conflict, uncached errors and the 24-hour boundary. |
| UG-P1, UG-P2 | Compare native workloads in [the benchmark plan](#native-reader-benchmark-plan). Race two additions at the supported maximum. Reject excess writes before they can invalidate existing reads. |
| UG-02, UG-03, UG-P4 | Lose the answer to a COMMIT and verify that the caller and the audit say that the outcome is not known. Repeat a request after the right was lost and verify that nothing is told and nothing is changed. Compare names that differ only in characters that nobody can see. Answer 404 for the realm and from a proxy and verify that no user counts as deleted. |
| UG-P4, UG-P5 | Inject incomplete responses, lost acknowledgments and unavailable dependencies. Verify explicit failure for incomplete native reads and independence from RG membership outages. |

#### Principal and adapter checks

- **UG-03 and UG-12.** Verify a standard user, an admitted custom user subtype and a delegated user credential. Check the same owner and tenant throughout. A service account, workload or system actor never enters the user membership query. Reject unknown, abstract, disallowed and missing classifications for user-only operations. Check zero network lookups for classification during authorization.
- **UG-10.** Exercise distinct author, recipient, viewer and resource tenants. Keep the original concrete actor type. A failed label lookup leaves the grant set unchanged.
- **UG-09 and UG-12.** Use a fixture with separate RG resource scopes and native user principals. Verify that role evaluation reads only native memberships and that the trusted reader never calls back into AuthZ.

#### Release calibration

Validate the proposed admission deadline, retirement retention, page, batch and replay limits, maximum direct memberships and latency budget against the deployment profile.

## 5. Traceability

- **PRD**: [User Groups requirements](PRD.md) and [AM requirements](../PRD.md).
- **ADRs**: [ADR-0009](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md) · [ADR-0011](../ADR/0011-cpt-cf-account-management-adr-flat-user-groups.md).
- **Features**: [Existing RG behavior](../features/feature-user-groups.md) stays in effect during review.
- **Verification**: [Functional drivers](#functional-drivers) and [NFR allocation](#nfr-allocation) map the review labels to CPT IDs. [Native checks](#native-release-checks) hold the oracles.

Keep requirements and acceptance in the PRD. Maintain operational contracts and measurements here. Revisit an ADR when its underlying architectural decision changes.
