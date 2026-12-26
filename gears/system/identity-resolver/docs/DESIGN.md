---
description: "Technical design of the Identity Resolver gear: contracts, plane and trust, errors, plugin selection, the REST projection, deployment variants and limits."
---

# Technical Design — Identity Resolver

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
  - [4.1 No cache](#41-no-cache)
  - [4.2 Plane and trust](#42-plane-and-trust)
  - [4.3 One attempt per call](#43-one-attempt-per-call)
  - [4.4 Rules for plugins](#44-rules-for-plugins)
  - [4.5 Logs and metrics](#45-logs-and-metrics)
  - [4.6 Testing approach](#46-testing-approach)
  - [4.7 Known limitations](#47-known-limitations)
  - [4.8 Left out](#48-left-out)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p3` - **ID**: `cpt-cf-identity-resolver-design-v1`
## 1. Architecture Overview

### 1.1 Architectural Vision

The Identity Resolver gives information about users and user groups. It owns the contracts and no data. Plugins read
the users and groups of the deployment, wherever they are. What a consumer does with an answer is not a part of this
gear.

There are two contracts:

| | `IdentityResolverApi` | `IdentityDirectoryApi` |
|---|---|---|
| Data | Complete facts, not filtered: the direct groups of a user, and the state of a group | What one viewer may see: users and groups with their names, and whether a user belongs to a tenant |
| For | Services of the platform | Whoever shows records to a person |
| Plane | Platform: the caller has a workload credential, and the answer is the same for every caller | Tenant: the call has the token of the viewer, and the provider applies the permissions of this viewer |

For each contract the resolver selects one plugin through the types registry, asks it, and checks the answer. With a
resolver in its process a consumer gets the in-process client. Without one it gets a REST client that finds a resolver
in the service directory. The answers and the categories of errors are the same in both cases, so where the resolver
runs is a matter of the deployment.

An answer is complete, or it is an error. The resolver stores none.

Words in this document:

| Word | Meaning |
|------|---------|
| Provider | The system that owns the users and groups. A plugin reads it |
| Vendor | Who makes a plugin. The operator names the vendor in the configuration, and the resolver takes its plugin |
| Viewer | The user or service that looks at records |
| Role | A named set of permissions. Some providers can give one to a group |
| Role-assignable | A group is role-assignable when its provider has marked it as one for roles. Not every provider has such a mark |
| Workload credential | The credential by which one process of the platform authenticates to another |
| Bearer | The token of a user in a request |
| Service directory | Where the platform keeps the addresses of its running services. It has nothing to do with `IdentityDirectoryApi` |
| Host | The program that runs one or more gears in a process. The *out-of-process host* runs a service of its own. Its *root gear* is the one that the service is made for. The other host has an API gateway in the process |
| `init`, `post_init`, `start` | The steps of a start-up. The host runs `init` of all gears, then `post_init` of all gears, then `start`. It mounts the routes after the last `post_init` |
| ClientHub | Where a gear gets the client of a contract, in each process one |
| GTS | The ids of types and of their instances. Each kind of plugin is a type, and each plugin an instance |
| Types registry | The gear where each plugin publishes that it exists, with its vendor and priority |

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-identity-resolver-fr-direct-groups` | `get_direct_group_ids` returns the whole set, at most `MAX_DIRECT_GROUPS` (10 000) ids. |
| `cpt-cf-identity-resolver-fr-direct-only` | A rule of the contract and for plugins: a group is not in the set only because it is the parent of another one (sections 3.3 and 4.4). |
| `cpt-cf-identity-resolver-fr-unique-group-id` | A rule of `UserGroupId`. The static plugin refuses a repeated id, and the conformance suite looks for a group in two tenants (section 4.4). |
| `cpt-cf-identity-resolver-fr-group-state` | `get_group_state` returns a `UserGroupState` and `role_assignable`. `Absent` is a value, and the contract has no `NotFound` (section 3.3). |
| `cpt-cf-identity-resolver-fr-current-state` | Each call reaches the plugin. Answers of the routes are `no-store` (section 4.1). |
| `cpt-cf-identity-resolver-fr-caller-independent` | `IdentityResolverApi` is on the platform plane, with internal routes. The conformance suite asks as two callers (section 4.2). |
| `cpt-cf-identity-resolver-fr-plugin-delegation` | The resolver selects one instance of `IdentityResolverPluginSpecV1` by vendor and priority, and not before its own `post_init` (section 3.2). |
| `cpt-cf-identity-resolver-fr-checked-answers` | The `check` of `GetDirectGroupIdsResponse`, `GetGroupStateResponse`, `GetUsersResponse` and `GetGroupsResponse`, called by the resolver and by the REST clients. |
| `cpt-cf-identity-resolver-fr-local-and-remote` | One contract with a local client and a REST projection. `#[toolkit::consumes]` wires either. |
| `cpt-cf-identity-resolver-fr-remote-role` | `rest.enabled` and `rest.directory_enabled`, each for the routes of one contract. The gear is listed in the service directory when it serves at least one. The plugin of each served contract is selected in `post_init` (section 3.6). |
| `cpt-cf-identity-resolver-fr-static-plugin` | `static-identity-plugin`. |
| `cpt-cf-identity-resolver-fr-test-support` | `MockIdentityResolver` with `conformance`, and `MockIdentityDirectory` with `directory_conformance`, in `testing` under the feature `test-util`. |
| `cpt-cf-identity-resolver-fr-viewer-records` | `get_users` and `get_groups` with 1 to `MAX_LOOKUP_IDS` (100) different ids. The names of a user are optional fields. |
| `cpt-cf-identity-resolver-fr-viewer-scope` | A tenant-plane contract. The resolver passes the context on as it is, and the plugin applies the permissions (sections 3.3, 4.2 and 4.4). |
| `cpt-cf-identity-resolver-fr-given-tenant` | Each request has a tenant. The check of an answer refuses a record of another one. |
| `cpt-cf-identity-resolver-fr-complete-lookup` | A rule for plugins. No error becomes a short answer, and `directory_conformance::failing_source` looks for it. |
| `cpt-cf-identity-resolver-fr-user-in-tenant` | `is_user_in_tenant`, with a permission of its own at the provider (section 3.3). |
| `cpt-cf-identity-resolver-fr-directory-plugin` | `IdentityDirectoryPluginSpecV1` and `directory.vendor`. Each contract has a selection of its own. |
| `cpt-cf-identity-resolver-fr-directory-remote` | `rest.directory_enabled` and tenant-authenticated routes (sections 3.3 and 4.2). |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-identity-resolver-nfr-complete-or-error` | Complete or an error | SDK models, REST clients, resolver service | Response fields have no defaults. Only a `200` is an answer. A `404` is "unavailable". A state that a client does not know is unreadable. A plugin error is never an answer | Client tests against real servers for each failure, resolver tests for each category |
| `cpt-cf-identity-resolver-nfr-bounded-plugin` | A plugin cannot hold a caller | Resolver service | Each call of a plugin runs in `toolkit::plugins::call_contained` with `plugin_timeout_ms` | Tests with a plugin that hangs, on a paused clock, and with one that panics |
| `cpt-cf-identity-resolver-nfr-privacy` | No id or name of a person and no foreign text in URLs, logs, metrics, errors | SDK ids, models and routes, REST clients, resolver service | Ids in the body only. `UserId`, `UserInfo` and `GroupInfo` hide their values in `Debug`. Errors are built again with fixed texts. JSON errors do not quote the request | A log gate that captures all events of a client, log tests of the resolver, route tests |
| `cpt-cf-identity-resolver-nfr-transport` | The credential of the plane, and TLS | Host middleware, REST clients | Each contract has routes on one plane, and its client sends one credential, and nothing without it. HTTPS by default. No client follows a redirect | Tests on both hosts without a credential, with a wrong one, with the one of the other plane and with both |
| `cpt-cf-identity-resolver-nfr-observability` | Counted and timed calls, limited warnings | Resolver service, metrics adapter | Two instruments with closed labels, one limit for each kind of warning (section 4.5) | Metric and log tests |
| `cpt-cf-identity-resolver-nfr-compatibility` | Additive evolution | SDK models | `#[non_exhaustive]` structs with constructors. Requests refuse an unknown field (section 2.2) | Golden JSON tests |

#### Key ADRs

| Decision | ADR |
|----------|-----|
| A resolver gear with plugins gives the answers, with one contract for complete facts and one for what a viewer sees | [`cpt-cf-identity-resolver-adr-resolver-gear`](./ADR/0001-cpt-cf-identity-resolver-adr-resolver-gear.md) |

Platform decisions behind this design, for further reading:

| Decision | ADR |
|----------|-----|
| REST first for out-of-process gears | [ADR-0002 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md) |
| Two planes, workload credentials on the platform plane | [ADR-0008 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) |
| Versions of contracts | [ADR-0007 (contract binding)](../../../../docs/arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-identity-resolver-tech-stack`

```mermaid
graph TD
    C[Consumer gear] -->|IdentityResolverApi or IdentityDirectoryApi| B{binding}
    B -->|local| L[Local client]
    B -->|remote| R[REST client] -->|/identity-resolver/v1| H[REST surface]
    H --> L
    L --> S[Resolver service] -->|IdentityResolverPluginBackend| P[Plugin] --> I[(Users and groups)]
    L --> SD[Identity directory service] -->|IdentityDirectoryPluginBackend| PD[Directory plugin] --> I
    S -.->|plugin instances| TR[Types Registry]
    SD -.->|plugin instances| TR
    R -.->|endpoint| D[Service directory]
```

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`cf-gears-identity-resolver-sdk`) | Contracts, ids, models, REST projection and clients, mock, conformance suite | Rust, `#[toolkit::contract]`, `#[toolkit::rest_contract]` |
| Resolver (`cf-gears-identity-resolver`) | Plugin selection, checks, error normalization, metrics, REST routes | Rust gear, ClientHub, Types Registry platform API |
| Plugins (`plugins/*` and other gears) | Read users and groups from a provider | Rust gears registered under a GTS instance scope |

## 2. Principles & Constraints

### 2.1 Design Principles

#### An answer is complete, or it is an error

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-complete-or-error`

Every error means "not known". Nothing turns an error into data: not into an empty set, an absent group, a missing
record or "not in the tenant". The plugin does not do it, the resolver does not, and the network does not. There is no
partial answer, no second source and no older answer.

#### A complete fact does not depend on the caller

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-caller-independent`

`IdentityResolverApi` takes a `PlatformSecurityContext`. In process it is a marker of the plane without an identity.
Over REST it has the identity of the workload that called. Neither the resolver nor a plugin changes an answer because
of it.

#### The provider knows what a viewer may see

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-provider-permissions`

`IdentityDirectoryApi` takes the `SecurityContext` of the viewer. The resolver has no rule about who sees whom.
It refuses a call without a viewer, passes the context on as it is, and never puts another one in its place.

#### The resolver does not repair

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-no-repair`

An answer with too many ids, with a nil id or with a repeated one breaks the contract. So does an absent group that is
role-assignable, a record of another tenant, and one that nobody asked for. The resolver refuses the whole answer.
It does not cut it or remove a record, because it cannot know what else is wrong with the answer.

#### Foreign text stays out

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-no-foreign-text`

An error that crosses a boundary (plugin to resolver, resolver to remote consumer) is built again from
its category with a fixed text. Logs have a category or a reason code, and not the text of a plugin, of
the registry or of a peer.

### 2.2 Constraints

#### Plugins run in the process of the resolver

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-plugins-in-process`

The plugin contracts have no REST projection. A plugin must be linked into the binary that runs the
resolver, and it must reach its provider from there.

#### A new method is a breaking change

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-new-method-breaks`

`#[toolkit::contract]` drops the default body of a method, so a new operation breaks every implementation. New
inputs and outputs are fields of the request and response structs. This is why each operation takes a struct, also
where it has only two ids.

#### New fields keep the meaning of the old ones

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-new-fields`

- **A new input is a field of a request, and an older resolver refuses it.** The requests and `UserRef` have
  `deny_unknown_fields`, and the caller gets `InvalidArgument`. Without that, an older resolver would answer
  the question without the new input, and that is another question. So the resolvers of a deployment get a
  new version before its consumers do.
- **A new input is optional, and it is left out of the JSON when it is not set.** Otherwise an older resolver
  refuses every call of a newer consumer, also those that do not use the input.
- **A new input comes with a way for a plugin to say that it does not support it.** An existing plugin still
  compiles after a new request field, and it would answer without looking at the field. The compiler does not
  help here, and `deny_unknown_fields` does not either, because a plugin gets the struct and not the JSON.
- **A new field of a response never changes the meaning of the fields that are there**, such as `group_ids`,
  `state` or `users`. An older client ignores the field, and what it reads must still be true. An answer that is true
  only together with a new field needs a new version of the contract.
- **A new state of a group is a new value of `UserGroupState`.** An older client cannot read it and gives an error. It
  never takes it for one of the states that it knows. So the consumers of a deployment get a new version before a
  provider uses a new state.
- **A model is a JSON object.** `serde` reads a struct also from an array with the values in order. Then
  `[[]]` would be "no groups" and `["absent", false]` "no such group". The models refuse it.
- **A state is a JSON string.** `serde` reads a value of an enum also from an object, such as `{"absent": null}`. The
  models refuse that too.

#### Path parameters are method parameters

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-ids-in-body`

`#[toolkit::rest_contract]` binds a placeholder of a path only to a method parameter with the same name,
and not to a field of a request struct. So all routes are a `POST` with the struct in the body. For the
id of a user this is wanted in any case: a URL gets into access logs.

#### A process with the gear needs a REST host

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-rest-host`

The gear has the `rest` capability. The runtime then needs a REST host in the process, also when the gear serves no
contract to other processes.

#### The routes for a viewer need a check of user tokens

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-tenant-authenticator`

With `rest.directory_enabled` the gear has routes that want the token of a user. The out-of-process host does not
start with such routes and without a check for these tokens. The check comes from another gear of the platform, the
AuthN Resolver, that must be linked into the process. The only exception is `oop_http.auth_disabled`, for
development: with it the host starts without the AuthN Resolver (section 4.2).

#### Schemas have the prefix of the gear

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-schema-names`

All gears of a host share one OpenAPI document. If two types in it have the same name and different schemas, the
host does not start. So each schema of the SDK has a name with the prefix `IdentityResolver`, for example
`IdentityResolverUserInfo`. The names of the Rust types have no prefix.

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs with serde and OpenAPI schemas.

**Location**: [identity-resolver-sdk/src/ids.rs](../identity-resolver-sdk/src/ids.rs),
[identity-resolver-sdk/src/models.rs](../identity-resolver-sdk/src/models.rs),
[identity-resolver-sdk/src/directory/models.rs](../identity-resolver-sdk/src/directory/models.rs)

**Core Entities**:

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-entity-user-ref`

| Entity | Description | Schema |
|--------|-------------|--------|
| `TenantId` | The type of the Tenant Resolver SDK | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserId` | The id of a user in their home tenant. Its `Debug` form hides the value | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserGroupId` | The id of a user group, unique in the whole deployment | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserRef` | `tenant_id` and `user_id` together: the same user id in another tenant is another user | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserGroupState` | Whether a group is there: `absent`, `active` or `deleting` | [models.rs](../identity-resolver-sdk/src/models.rs) |
| `UserInfo` | A user with the names that the provider has. All names are optional | [models.rs](../identity-resolver-sdk/src/directory/models.rs) |
| `GroupInfo` | A group with its name | [models.rs](../identity-resolver-sdk/src/directory/models.rs) |

**Relationships**:
- `UserRef` → `UserGroupId`: a user is a direct member of groups of the home tenant.
- `UserGroupId` → `TenantId`: a group belongs to one tenant.

The ids are distinct types over a UUID and do not convert into each other. In JSON each is a plain UUID.

| Operation | Request | Response |
|-----------|---------|----------|
| `get_direct_group_ids` | `GetDirectGroupIdsRequest { user: UserRef }` | `GetDirectGroupIdsResponse { group_ids }` |
| `get_group_state` | `GetGroupStateRequest { tenant_id, group_id }` | `GetGroupStateResponse { state: UserGroupState, role_assignable }` |
| `get_users` | `GetUsersRequest { tenant_id, user_ids }` | `GetUsersResponse { users: [UserInfo] }` |
| `get_groups` | `GetGroupsRequest { tenant_id, group_ids }` | `GetGroupsResponse { groups: [GroupInfo] }` |
| `is_user_in_tenant` | `IsUserInTenantRequest { user: UserRef }` | `IsUserInTenantResponse { in_tenant }` |

**Limits**:

| Limit | Value | Above it |
|-------|-------|----------|
| Groups of one user, `MAX_DIRECT_GROUPS` | 10 000, about 390 KB of JSON | `Internal`, never a part of the set |
| Ids of one lookup, `MAX_LOOKUP_IDS` | 100 different ones. Repeated ones do not count, and the limit on the body bounds them | `InvalidArgument` |
| Request body, `rest.max_body_bytes` | Default 64 KiB, from 1 KiB to 1 MiB, with `rest.directory_enabled` from 5 KiB. The largest request for a complete fact has 110 bytes, the largest lookup without repeated ids 3 966 | `413` |
| One call of the plugin, `plugin_timeout_ms` | Default 5 s, from 100 ms to 25 s: below the 30 s after which a host ends a request | `ServiceUnavailable` |
| Selection of the plugin | 30 s, including the wait for a selection in progress | `ServiceUnavailable` |

### 3.2 Component Model

```mermaid
graph LR
    subgraph SDK
      M[Contracts and models]
      RC[REST clients]
      T[Test support]
    end
    subgraph Resolver
      S[Resolver service]
      RS[REST surface]
    end
    P[Plugins]
    RC --> RS --> S --> P
    T --> M
```

#### Contracts and models

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-contracts`

**Why it exists.**

Consumers, the resolver and plugins share one vocabulary and one set of rules.

**Scope.**

`IdentityResolverApi` and `IdentityDirectoryApi`, a plugin contract and a GTS plugin type for each, the ids
and models of section 3.1, and the check of requests and answers. `IdentityDirectoryApiExt` has `get_user` and
`get_group` for one id. They are built on the batch reads, for every implementation of the contract.

**Boundaries.**

No transport and no selection.

**Related components.**

- `cpt-cf-identity-resolver-component-service` — implements the consumer contract

#### REST clients

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-rest-clients`

**Why it exists.**

A consumer without a resolver in its process needs the same contract over the network.

**Scope.**

`IdentityResolverApiRestResolvingClient` finds the resolver in the service directory. `#[toolkit::consumes]` builds
it. `IdentityResolverApiRestClient` has a fixed endpoint. Both are under the feature `rest-client`. They refuse a
nil id before they send it, attach the workload credential and send nothing without it, want HTTPS, make one
attempt, check the answer and turn each failure into a documented category (section 3.3).

Only a `200` is an answer. A `206` can have a part of the groups, and a `203` a body that somebody on the way has
changed, and both can look like "no groups". So each other `2xx` is an error, and nobody reads its body.

They follow no redirect. A resolver never redirects, so something else answers then. A redirect would take the
credential and the ids to another address, and put text of that peer into the log. The default HTTP client of the
toolkit has no setting for this. So the SDK builds the HTTP client itself, with all other settings of the default
one.

`IdentityDirectoryApiRestResolvingClient` and `IdentityDirectoryApiRestClient` are the same for
`IdentityDirectoryApi`. They send the bearer of the viewer, and never the workload credential. A context without a
bearer is `Unauthenticated`, and nothing is sent. They send each id once.

**Boundaries.**

No cache and no retry.

**Related components.**

- `cpt-cf-identity-resolver-component-rest-surface` — calls

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-service`

**Why it exists.**

The rules that are the same for every provider are in one place.

**Scope.**

There is one service for each contract. Both use the same code for the first five points.

- Selects the plugin, but not before its own `post_init`. A plugin binds its client in `init`, and the
  resolver keeps its selection. A call from the `init` of another gear could otherwise fix a plugin before
  the better one of the same vendor is there. Until `post_init` each call is `ServiceUnavailable`.
  Section 3.4 says what this means for a consumer.
- For the selection it lists the instances of the plugin type of the contract in the types registry,
  keeps those of the configured vendor whose plugin runs in this process, and takes the one with the
  lowest priority value. The registry also keeps instances of earlier starts, so the second step matters.
  The plugin of the identity directory service can have another vendor, `directory.vendor`.
- Keeps the id of the selected instance. It looks up the client of the plugin for each call. A failed
  selection is not kept, and the next call tries again.
- Calls the plugin with a time limit, and catches its panic (`toolkit::plugins::call_contained`). The call
  is dropped at the limit.
- Checks each answer, normalizes each error (section 3.3), counts and times each call, and logs failures
  (section 4.5).
- Refuses a request with a nil id. An anonymous identity has nil ids, and that is not a user without groups. The
  identity directory service also refuses a call without a viewer and a wrong number of ids, and it gives the plugin
  each id once.
- Provides `IdentityResolverApi` and `IdentityDirectoryApi` in ClientHub through `#[toolkit::provides]`.

Without a plugin for one contract each call of that contract is `ServiceUnavailable`, and the other one works.

**Boundaries.**

It keeps no user, no group and no answer. It cannot stop what a plugin has started elsewhere, such as a
query (section 4.4).

**Related components.**

- `cpt-cf-identity-resolver-component-plugins` — calls
- `cpt-cf-identity-resolver-component-rest-surface` — is served by

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-rest-surface`

**Why it exists.**

Gears in other processes reach the resolver over REST.

**Scope.**

The routes of section 3.3: those of the complete facts with `rest.enabled`, and those under `/directory` with
`rest.directory_enabled`. Neither setting needs the other. The routes use the local clients of this gear, and not
what is in ClientHub.

A REST wiring under `gears.identity-resolver.clients.provides` puts a client for another process into ClientHub:

- of `identity_resolver_api` it is refused at start-up. The calls would leave this resolver or come back to it, and
  its own plugin would never be asked;
- of `identity_directory_api` it is allowed, and then the answers come from the resolver at that endpoint (section
  3.8). It is refused together with `rest.directory_enabled`: the routes would give other answers than ClientHub, and
  the endpoint could be this process.

**Boundaries.**

The host checks the credential of each route. The routes have no logic.

**Related components.**

- `cpt-cf-identity-resolver-component-service` — calls

#### Plugins

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-plugins`

**Why it exists.**

Each provider of users and groups needs its own reader.

**Scope.**

| Plugin | Source | Default vendor and priority |
|--------|--------|------------------------------|
| `static-identity-plugin` | The configuration, for development and tests. It supplies both contracts | `constructorfabric`, 100 |

A gear that owns users and groups can have its plugin in its own crate. This design has no plugin for a
particular provider.

**Boundaries.**

Plugins keep the rules of section 4.4.

**Related components.**

- `cpt-cf-identity-resolver-component-test-support` — is tested by

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-component-test-support`

**Why it exists.**

Consumers need a double with the real semantics, and plugins need one definition of what is right.

**Scope.**

`MockIdentityResolver` has groups in memory, answers that a test can set, and a record of the calls.
`conformance::run` takes a builder of a plugin and what its source has: a mark for roles on each group, on all groups
at once or none, and a deletion that can be seen or none. It checks the answers of the plugin.
`MockIdentityDirectory` and `directory_conformance` are the same for `IdentityDirectoryApi`. All are under the
feature `test-util`.

**Boundaries.**

Only for a dev-dependency.

**Related components.**

- `cpt-cf-identity-resolver-component-contracts` — implements

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-contracts`

- **Contracts**: `cpt-cf-identity-resolver-contract-plugin-spec` and
  `cpt-cf-identity-resolver-contract-directory-plugin-spec`. The SDK declares the GTS types
  `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~` and
  `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_directory.plugin.v1~`, each a `PluginV1` without
  properties, and the gear publishes them. Each plugin publishes an instance with its vendor and priority
  and binds its client in ClientHub under the id of that instance.
- **Technology**: Rust contracts (`#[toolkit::contract]`, gear `identity-resolver`, version `v1`) and
  their REST projection (`#[toolkit::rest_contract]`).
- **Location**: [contract.rs](../identity-resolver-sdk/src/contract.rs),
  [directory/contract.rs](../identity-resolver-sdk/src/directory/contract.rs),
  [rest.rs](../identity-resolver-sdk/src/rest.rs).

Interfaces from the PRD: `cpt-cf-identity-resolver-interface-consumer-api`,
`cpt-cf-identity-resolver-interface-plugin-backend`, `cpt-cf-identity-resolver-interface-directory-api`,
`cpt-cf-identity-resolver-interface-directory-plugin-backend`, `cpt-cf-identity-resolver-interface-rest`.

**Complete facts: `IdentityResolverApi`.**

- `get_direct_group_ids` returns every group of which the user is a direct member in the home tenant, each id once,
  in no particular order, and none of them nil. A user without groups and a user whom the provider does not know
  have an empty set. A group whose deletion has begun is in the set until it is gone.
- A group is not in the set only because it is the parent of another one, also when the provider nests groups. A
  parent group that has the user as a member itself is in the set.
- The id is one of a user. The resolver cannot tell what kind of identity an id belongs to. For the id of anything
  else, such as a service account, the set is empty and says nothing.
- `get_group_state` returns two facts about a group of a tenant:

  | `state` | Meaning |
  |---|---|
  | `absent` | The tenant has no group with this id. A group of another tenant is absent too, and so is every group of a tenant that the provider does not know |
  | `active` | The group exists |
  | `deleting` | Its deletion has begun and is not over. Its members are still members. A provider that deletes a group at once never has this state |

  `role_assignable`: `true` says that the provider has marked this group as one for roles. `false` says that it has
  not, or that it has no such mark. The documentation of the plugin says what the mark means at its provider. An
  example of such a mark is `isAssignableToRole` in Microsoft Entra. A provider can also mark all its groups at once,
  for example by one setting. The mark does not depend on the state. For an absent group it is `false`; anything else
  is a contradiction and `Internal`.
- The two operations are two reads at two moments. A group of the set can be `absent` in a later call.
- `absent` is a value and not a `NotFound`. A missing route, or a proxy in between, also answers "not found", and must
  never look like a missing group.
- Both are safe reads (`#[idempotency(SafeRead)]`). A caller can drop a call at any time.
- The provider can be in another process. A call inside a database transaction holds the transaction for as long as
  the provider needs.

**What a viewer sees: `IdentityDirectoryApi`.**

- **The tenant is always given**: the home tenant of the users, or the owner of the groups. Neither the
  resolver nor a plugin tries another one or takes it from the viewer, from the resource or from an id. The same user
  id in another tenant is another person.
- **An answer depends on the viewer, and not only on their tenant.** Two viewers of one tenant can see different
  records.
- **Missing and hidden look the same.** `get_users` and `get_groups` leave both out. A viewer who may not use the
  operation at all, or not in this tenant, gets `PermissionDenied`, and it is the same for every id. An unknown
  tenant gives the same refusal. The lookups of one record, `get_user` and `get_group`, give the same `NotFound` for
  both. It names no id.
- **A short answer is no failure in disguise.** If the provider fails for a part of the ids, the whole call is an
  error. The answer has only records that were asked for, of the tenant of the request, each one once.
  Otherwise it is `Internal`.
- **`is_user_in_tenant` is the exception from "missing and hidden look the same".** It says whether a person
  exists, also one whose record the viewer may not see. So a plugin demands a permission of its own for it. Without
  this permission it answers `PermissionDenied` before it looks for the user. `in_tenant: false` means that the
  authority of the provider says so. A denial, a timeout and a provider that cannot check are errors. For a hidden
  user the answer is `true` or an error, and never `false`.
- **`Unauthenticated` is about the credential of the viewer.** There is no viewer, or the provider does not accept
  their credential, for example because it has expired.
- **A name is not an id.** Two users can have the same name, and a name can change. That a name is not there can have
  many reasons. Each record has the id.
- **An answer is for one viewer and one moment**: for this viewer, this tenant and these ids, at the moment of the
  call. Another viewer of the same tenant can get fewer records. Neither the SDK nor the gear keeps a record
  (section 4.1).
- All three are safe reads.

**Entry points.**

| Operation | Route | Actor | Permission | Acts for a user? | Tenant source |
|---|---|---|---|---|---|
| `get_direct_group_ids` | `POST /identity-resolver/v1/direct-groups/lookup` | `cpt-cf-identity-resolver-actor-platform-service` | Workload credential (platform plane) | No | The request: the home tenant of the user |
| `get_group_state` | `POST /identity-resolver/v1/group-state/lookup` | `cpt-cf-identity-resolver-actor-platform-service` | Workload credential (platform plane) | No | The request: the tenant of the group |
| `get_users` | `POST /identity-resolver/v1/directory/users/lookup` | `cpt-cf-identity-resolver-actor-showing-gear` | Token of the viewer. The plugin checks each record | Yes | The request: the home tenant of the users |
| `get_groups` | `POST /identity-resolver/v1/directory/groups/lookup` | `cpt-cf-identity-resolver-actor-showing-gear` | Token of the viewer. The plugin checks each record | Yes | The request: the owner of the groups |
| `is_user_in_tenant` | `POST /identity-resolver/v1/directory/user-in-tenant/lookup` | `cpt-cf-identity-resolver-actor-showing-gear` | Token of the viewer. The plugin demands a permission of its own | Yes | The request: the tenant of the question |

The resolver checks no permissions. Complete facts are not filtered, so there is nothing to check but the workload
credential. What a viewer may see is known to the provider only, so the plugin checks it. Section 4.2 has the rules.

**Endpoints Overview** (base path `/identity-resolver/v1`):

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `POST` | `/direct-groups/lookup` | The groups of the user in the body | unstable |
| `POST` | `/group-state/lookup` | The state of the group in the body | unstable |
| `POST` | `/directory/users/lookup` | The users in the body, for the viewer | unstable |
| `POST` | `/directory/groups/lookup` | The groups in the body, for the viewer | unstable |
| `POST` | `/directory/user-in-tenant/lookup` | Whether the user in the body belongs to the tenant | unstable |

```http
POST /identity-resolver/v1/direct-groups/lookup
{"user": {"tenant_id": "<uuid>", "user_id": "<uuid>"}}
200 {"group_ids": ["<uuid>", "<uuid>"]}

POST /identity-resolver/v1/group-state/lookup
{"tenant_id": "<uuid>", "group_id": "<uuid>"}
200 {"state": "active", "role_assignable": true}

POST /identity-resolver/v1/directory/users/lookup
{"tenant_id": "<uuid>", "user_ids": ["<uuid>", "<uuid>"]}
200 {"users": [{"id": "<uuid>", "tenant_id": "<uuid>", "username": "ann.lee", "display_name": "Ann Lee"}]}

POST /identity-resolver/v1/directory/groups/lookup
{"tenant_id": "<uuid>", "group_ids": ["<uuid>"]}
200 {"groups": [{"id": "<uuid>", "tenant_id": "<uuid>", "name": "Staff"}]}

POST /identity-resolver/v1/directory/user-in-tenant/lookup
{"user": {"tenant_id": "<uuid>", "user_id": "<uuid>"}}
200 {"in_tenant": true}
```

- **Visibility**: internal, and no route is marked as exposed. The routes of the complete facts are there with
  `rest.enabled: true`, and those under `/directory` with `rest.directory_enabled: true`. Both are `false` by
  default, and neither needs the other. Section 4.2 says who reaches the routes under `/directory` on each host.
- **Authentication**: the routes of the complete facts take `X-ToolKit-Internal-Token` only, and those under
  `/directory` `Authorization: Bearer` only. The middleware of the host checks it. No credential, a wrong one, the
  one of the other plane, or both together is `401`, and the call does not reach the resolver. With `auth_disabled`,
  for development, a host can serve these routes without a check of the bearer (section 4.2).
- **Lists**: the set of groups and a lookup have a fixed maximum and must be complete, so they have no pages.
- **Registration**: the generated functions are private to the SDK. The public ones add the marker that
  keeps the request out of the errors of the JSON extractor.
- **Responses**: JSON, or an RFC 9457 problem. Each answer that comes from the routes of this gear has
  `Cache-Control: no-store`. A `401` of the host for a missing or wrong token comes from outside the gear. It
  has no such header, and no data either.

**Errors of the resolver.** Both bindings give the same category.

| Status | Category | When |
|--------|----------|------|
| `400` | `InvalidArgument` | A nil id. Under `/directory` also no ids or too many. Malformed JSON. The plugin refused the request |
| `401` | from the host | No credential for the plane of the route, or a wrong one |
| `401` | `Unauthenticated` | Only `IdentityDirectoryApi`: a context without a viewer, or the plugin says that the credential of the viewer is not accepted |
| `403` | `PermissionDenied` | Only `IdentityDirectoryApi`: the plugin says that the viewer may not use the operation |
| `413`, `415`, `422` | `InvalidArgument` | Body above the limit, no JSON content type, JSON of the wrong shape or with an unknown field |
| `503` | `ServiceUnavailable` | The process is starting up. No plugin of the vendor in this process. The types registry or the plugin is unavailable, or the plugin did not answer in time. A hint of the plugin when to retry is kept |
| `500` | `Internal` | Any other error or a panic of the plugin. An answer that breaks the contract. A types registry that refuses, and an unreadable plugin instance |

A plugin error keeps its category only for `InvalidArgument` and `ServiceUnavailable`, and behind
`IdentityDirectoryApi` also for `PermissionDenied` and `Unauthenticated`, which are about the viewer there. A
`DeadlineExceeded` of a plugin becomes `ServiceUnavailable`: the source was too slow, and `DeadlineExceeded` stays
for the deadline of the caller. Everything else is `Internal`, also a `NotFound`: an empty set, `absent` and a
record that is left out are answers, and an error is none. Every text is a fixed one, so a refusal says the same
about a user who is there and about one who is not.

**Errors of the REST clients.** The contracts have no `NotFound`. So the clients never read a `404` as an
answer. Only `get_user` and `get_group` of the SDK make one, from an answer without the record.

The body can matter in two cases:

- **A problem of the platform** has a status and a category of its own, and these count, also when a proxy has given
  the response another status. With `404`, `405`, `502` or `504` as its own status it is `ServiceUnavailable`.
  Otherwise `InvalidArgument`, `Unauthenticated`, `PermissionDenied` and `ServiceUnavailable` stay,
  `ResourceExhausted` becomes `ServiceUnavailable`, and every other category is `Internal`.
- **A plain problem document** makes a difference for `400`, `413`, `415` and `422` only. The client takes a JSON object
  for one when each member with a name of RFC 9457 has the right type, also when it has no such member at all. It does
  not take one with a wrong type, such as `{"status": "400"}`, or with another status than the one of the response.

In all other cases the status of the response gives the category.

| What happens | Category for the caller |
|---|---|
| Only `IdentityResolverApi`: this process has no workload credential in its configuration. Nothing is sent | `Unauthenticated` |
| Only `IdentityResolverApi`: the workload credential of this process is not available now, or it is empty. Nothing is sent | `ServiceUnavailable` |
| No resolver in the service directory, no connection, an open circuit breaker | `ServiceUnavailable` |
| A body above the 10 MB that the HTTP client reads. For the transport this is a broken connection | `ServiceUnavailable` |
| `404` or `405`: another server, a resolver that does not serve this contract, or an older one without the route | `ServiceUnavailable` |
| A redirect. The client does not follow it | `ServiceUnavailable` |
| `429`, `502`, `503`, `504` | `ServiceUnavailable` with the hint when to retry |
| No complete response within the timeout of the client | `DeadlineExceeded` |
| `401` | `Unauthenticated`: the credential is wrong. For complete facts it is the one of this process, otherwise the one of the viewer. A host can also answer `401` for a path that it does not know (section 3.8) |
| `403` | `PermissionDenied`. From `IdentityDirectoryApi`: the viewer may not use the operation |
| Only `IdentityDirectoryApi`: a context without a viewer or without a bearer. Nothing is sent | `Unauthenticated` |
| `400`, `413`, `415` or `422` with a plain problem document | `InvalidArgument` |
| `400`, `413`, `415` or `422` with any other body, or with none: a resolver always sends a problem of the platform, so something else has refused the request, for example a proxy | `Internal` |
| Any success but `200`, for example a `206` with a part of an answer | `Internal` |
| `200` with an empty, unreadable or wrong body, a state that the client does not know, too many ids, a nil id, a repeated id, an absent group that is role-assignable, a wrong record | `Internal` |
| Anything else | `Internal` |

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| types-registry | `PlatformTypesRegistryApi`, GTS publication | Find the instances of the plugins |
| tenant-resolver | The type `TenantId` of its SDK | One type for the id of a tenant. The gear does not call the Tenant Resolver |
| REST host (api-gateway, or the out-of-process host) | Route registration, check of the workload credential and of user tokens | Serves the routes |
| Service directory | Presence and lookup | Lists resolvers that serve at least one contract, and tells a consumer where one is |

The gear depends on no gear that owns users or groups, and on none of its consumers. Consumers declare
`#[toolkit::consumes(contract = identity_resolver_sdk::IdentityResolverApi, from = "identity-resolver")]`, or the
same with `IdentityDirectoryApi`, and get the client from ClientHub in `post_init`. They call it **from `start`
on**. The resolver in the same process answers only after its own `post_init`, the host runs these hooks one after
the other, and `#[toolkit::consumes]` gives them no order. So a call in the `post_init` of a consumer can be
`ServiceUnavailable`, and a consumer that waits there for an answer can block the start-up for ever. An entry in
`deps` would give the order, but it demands a resolver in the same process, and then the hosted variant of section
3.8 is not possible. A gear with the capability `system`, one that the host starts before all others, can use only a
resolver in another process: with one in its own process the host does not start.

### 3.5 External Dependencies

#### Providers of users and groups

The gear has no external dependency. A plugin reads its provider, and its own design describes that.

### 3.6 Interactions & Sequences

#### Read a complete fact

**ID**: `cpt-cf-identity-resolver-seq-read-facts`

**Use cases**: `cpt-cf-identity-resolver-usecase-read-facts`

**Actors**: `cpt-cf-identity-resolver-actor-platform-service`, `cpt-cf-identity-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant C as Platform service
    participant RC as REST client
    participant H as Host of the resolver
    participant S as Resolver service
    participant P as Plugin
    C ->> RC: get_direct_group_ids(user)
    RC ->> H: POST /direct-groups/lookup + workload token
    H ->> S: get_direct_group_ids(user)
    S ->> P: get_direct_group_ids(user)
    P -->> S: set or error
    S ->> S: check the set, normalize an error
    S -->> H: set or error
    H -->> RC: 200 or problem
    RC -->> C: set or error
```

**Description**: With a resolver in the same process the client and the host fall away, and the consumer calls the
service. `get_group_state` goes the same way.

#### Read what a viewer sees

**ID**: `cpt-cf-identity-resolver-seq-viewer-read`

**Use cases**: `cpt-cf-identity-resolver-usecase-show-actor`

**Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-viewer`,
`cpt-cf-identity-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant V as Viewer
    participant G as Showing gear
    participant RC as REST client
    participant H as Host of the resolver
    participant S as Identity directory service
    participant P as Directory plugin
    V ->> G: a page of records
    G ->> RC: get_users(viewer, tenant, ids)
    RC ->> H: POST /directory/users/lookup + bearer of the viewer
    H ->> H: check the bearer
    H ->> S: get_users(viewer, tenant, ids)
    S ->> P: get_users(viewer, tenant, each id once)
    P ->> P: leave out whom the viewer may not see
    P -->> S: records or error
    S ->> S: check the records, normalize an error
    S -->> H: records or error
    H -->> RC: 200 or problem
    RC -->> G: records or error
    G -->> V: the page
```

**Description**: One call for each tenant on the page, and not one for each record. A call takes at most 100
different ids, so more users of one tenant need one call for each 100. With a resolver in the same process the client
and the host fall away. Whether the context then needs a bearer depends on the plugin.

#### Start-up of the remote role

**ID**: `cpt-cf-identity-resolver-seq-remote-start`

**Use cases**: `cpt-cf-identity-resolver-usecase-read-facts`

**Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant H as Host
    participant G as Resolver gear
    participant TR as Types Registry
    participant D as Service directory
    H ->> G: init: check the configuration
    H ->> G: post_init, after init of all gears
    G ->> TR: list the plugin instances
    TR -->> G: instances
    G ->> G: select the plugin of the vendor
    H ->> G: register_rest: mount the routes
    H ->> D: list the gear
```

**Description**: Plugins bind their clients in `init`. So in `post_init` every plugin of the process is there, and
only the registry can still be missing. The gear selects one plugin for each contract that it serves, and it needs
none for the other one.

| In `post_init`, for each contract that is served | Start-up |
|---|---|
| A plugin is selected | Goes on. The routes are mounted, then the host lists the gear |
| The registry is unavailable | Waits and tries again, after 1 s and then up to every 10 s. The gear is not listed |
| No plugin of the vendor, an unreadable instance, or a registry that refuses | Fails, and names the reason and the vendor |
| The process stops | Fails |

The host runs `post_init` for one gear after the other, and it mounts no route before all of them are
done. So the **whole process** waits while the types registry is down, and not only the resolver. In the
hosted variant that is the service of the provider with all its routes.

The selection does not ask the provider. A listed resolver can still answer `503` when its provider is
down. The plugin of a contract that is not served is selected with the first call after `post_init`, and the start-up
does not depend on it.

### 3.7 Database schemas & tables

Not applicable. The gear stores nothing.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-topology-variants`

| Variant | Where the resolver runs | What it serves to other processes | What the plugin needs | When the provider is down |
|---------|-------------------------|-----------------------------------|------------------------|---------------------------|
| Embedded | In the process of its consumers, with a plugin that reads the database of the provider | Nothing | Access to that database | The service of the provider can be down: the plugin does not use it. With the database down each call is `ServiceUnavailable` |
| Hosted | In the service of the provider. On the out-of-process host the resolver is not the root gear there, so the service directory does not list it, and **each consumer needs a configured endpoint** | One contract or both: `rest.enabled`, `rest.directory_enabled` | Only what the provider has anyway | With this service down each call is `ServiceUnavailable` or `DeadlineExceeded` |
| Split | Complete facts from a plugin in the process, as embedded. What a viewer sees from a hosted resolver: `clients.provides.identity_directory_api` with `transport: rest` | Here nothing, or the complete facts. There at least `rest.directory_enabled` | Here access to the groups only. There a directory plugin | Each contract as in its own variant |
| Both | Embedded in one service, and hosted for other consumers | As in each variant | Both of the above | Each consumer as in its own variant. There is no switch from one resolver to the other |

**What each costs.** Embedded has no network call, and it does not need the service of the provider. It costs access
to the database of another service, and a release of the consumer when the plugin changes. Hosted keeps the database
private to its owner. It costs one network call for each question, and the provider needs as many replicas as its
consumers do.

- **Each contract on its own.** `rest.enabled` serves `IdentityResolverApi`, and `rest.directory_enabled` serves
  `IdentityDirectoryApi`. Neither needs the other, nor the plugin of the other. So a service that has names and no
  memberships serves the names only. A resolver that serves at least one contract wants to be listed in the service
  directory.
- **One provider.** All resolvers of a deployment must read the same users and groups. Nothing checks it.
- **Local first.** A consumer with a resolver in its process always uses that one. A consumer without one
  uses the service directory, or the endpoint `gears.<consumer>.clients.consumes.identity-resolver.endpoint`.
- **Credentials.** The settings of the gear do not configure authentication. For the complete facts the host of the
  resolver checks the workload token (`internal_auth`). The process of each consumer presents the one of its setting
  `oop_http.internal_auth`, on both kinds of hosts, and without it no call is sent. For what a viewer sees the host
  of the resolver checks the tokens of users.
- **Split.** A plugin that reads a copy of the memberships in a database often has no names and no way to check a
  viewer. Then the process can take `IdentityDirectoryApi` from another resolver. Every gear of the process gets
  both contracts from ClientHub and does not see where the answers come from:

  ```yaml
  gears:
    identity-resolver:
      config:
        vendor: acme                    # the plugin for the complete facts, in this process
      clients:
        provides:
          identity_directory_api:       # what a viewer sees, from the hosted resolver
            transport: rest
            endpoint: "https://users-and-groups.example:8443"
  ```

  Without this wiring `IdentityDirectoryApi` has only a plugin in the same process: a consumer with a resolver
  beside it never asks the service directory. The endpoint must be `https`, or the start-up fails, unless
  `require_tls: false` allows `http`. The gear has no part in these calls: it has no metric and no warning for them,
  and it ignores `directory.vendor`, which a warning at start-up says. The hosted resolver counts the calls that
  reach it.
- **A listed resolver without the contract.** The service directory lists a resolver by the name of the gear and
  does not say which contracts it serves. A consumer that gets one without its contract gets an error, and never an
  empty answer. The error is `ServiceUnavailable`: nothing serves the route there. For the complete facts it can
  also be `Unauthenticated`: a host that checks the tokens of users wants one before it says that it does not know a
  path, and the client has none to give.
- **Several resolvers.** If the service directory lists several, the calls of a consumer go to each of them in turn.
  So all of them serve the same contracts, or each consumer has the endpoint of the right one in its configuration.
- **One endpoint for both contracts.** A consumer has one endpoint for this gear, so a gear that needs both contracts
  needs a resolver that serves both, or the split variant. In the process of a resolver without a plugin for the
  complete facts, `IdentityResolverApi` is always `ServiceUnavailable`: it cannot come from another process.
- **Transport.** The clients want an `https` endpoint. In a mesh that encrypts and authenticates each hop,
  `require_tls: false` in the settings of the consumer allows `http`.
- **Listed gears.** The in-process host, with an API gateway, lists each REST gear that wants it, so also
  a hosted resolver. The out-of-process host lists only its root gear and system gears. In the service of the provider
  the resolver is neither. Its routes are served there, and a consumer reaches them with
  `gears.<consumer>.clients.consumes.identity-resolver.endpoint`.
- **Readiness.** A consumer without a local resolver and without a configured endpoint is ready only when the
  service directory knows a resolver. It is ready also when that resolver does not serve the contract that it calls.

## 4. Additional context

### 4.1 No cache

Neither the SDK nor the gear stores an answer. An answer is true at the moment of the call. A stored one can have a
group that the user has left, miss a group that the user has joined, or show a record that is hidden by now. Nothing
tells the resolver about such a change: an event of the provider can be late or lost.

An answer has no time in it and does not say how old it is. A cache in this gear would hide the age. It would change
what an answer means, and it would not be an implementation detail. For the same reason each answer of the routes is
`no-store`.

A provider can keep data in memory only as far as each confirmed change is seen by the next call.

### 4.2 Plane and trust

The platform has two planes. On the platform plane one service calls another with a credential of its own process.
On the tenant plane a call is made for a user and has the token of that user. Each contract is on one of them.

**Complete facts.** `IdentityResolverApi` is on the platform plane. The caller is a gear or a workload, and never a
user.

- **An answer is not filtered.** It has groups that the user, or whoever looks at a page, may not see. This gear has
  no route for it on the tenant plane. What one viewer may see is in `IdentityDirectoryApi`.
- **Who can call.** In process every gear: `ClientHub` gives the client to each one that asks, and nothing checks it.
  Over REST each workload with a valid token. The platform has no rights for a single workload yet (see also
  [#6440](https://github.com/constructorfabric/gears-rust/issues/6440)).
- **A `UserRef` proves nothing.** It is a key. Nobody can tell from it whether the id is one of a user, or who asked.
- **No loop.** Neither the resolver nor a plugin for the complete facts may ask a gear that can ask the resolver.
  The two would wait for each other.

**What a viewer sees.** `IdentityDirectoryApi` is on the tenant plane. `ctx` is the viewer.

- **The plugin is the only check.** The resolver passes the context on and never widens it. In process a gear can
  build a context itself, and the resolver cannot see that.
- **No loop.** A directory plugin may ask a service that reads complete facts from the resolver. It must not ask one
  that itself calls `IdentityDirectoryApi`: the two would wait for each other.
- **Over REST the bearer of the viewer travels.** The host of the resolver checks it again. A workload credential
  does not stand in for it, also not together with the id of a user: the platform has no such credential.

**Who reaches the routes under `/directory`.** A gear can mark a route as *exposed*: then an edge gateway, a gateway
in a process of its own in front of the services, publishes it to the outside. No route of this gear has the mark.
What that means depends on the host:

| | Out-of-process host | Host with an API gateway in the process |
|---|---|---|
| Listener | Of its own, for the other services | One, for everybody who reaches the gateway |
| Check of the bearer | The tenant check of the host, with the AuthN Resolver. Without one the host does not start | The one of the gateway, with the AuthN Resolver |
| With `auth_disabled`, for development | The host starts without the AuthN Resolver too, and then there is no check (`oop_http.auth_disabled`). With the AuthN Resolver the check stays | No check |
| An edge gateway | Publishes only exposed routes, so not these | Is this process |
| Who can call | A service with the token of a user, or anybody who reaches this network and has one | **Everybody with a valid user token**, also from outside |
| A workload credential alone | `401`, but served without the check | `401`, but served without the check |

**On a host that does not check the bearer** because of `auth_disabled`, for development only, this follows for these
routes:

- The default subject of the platform in the default tenant is the viewer of every request, also of one with another
  bearer, with a wrong one, with none, or with only a workload token. Everybody gets what the default subject may see.
- This viewer has no bearer, also when the request had one. A plugin that needs it refuses with `Unauthenticated`, so
  the answer is `401`.
- In a process that takes `IdentityDirectoryApi` from another process (section 3.8), each call for this viewer is
  `Unauthenticated`, and nothing is sent.
- Both credentials together are `401` from the host, as always.

The routes of the complete facts still want the workload token.

The gateway serves every route of its process on its one listener, marked as exposed or not
([REST operation builder](../../../../docs/toolkit_unified_system/04_rest_operation_builder.md)). This holds for
every gear with routes for tenants, and not only for this one. Here it means:

- **What a user gains**: nothing beyond what the plugin shows this viewer. They can ask for ids directly in place of
  through a page. The answer has the same records and the same refusals. They can ask often, and the resolver has no
  limit on calls. The limits of the gateway apply.
- **How an operator avoids it**: leave `rest.directory_enabled` off, as it is by default. The gears in the process of
  the resolver use the client in process and need no route. If other processes need these routes, run a resolver with
  this setting on an out-of-process host, or block the path `/identity-resolver/` for calls from outside, in front of
  the gateway.
- **What can close it later**: a second, internal listener of the API gateway for routes between processes (see also
  [#6522](https://github.com/constructorfabric/gears-rust/issues/6522)). Nothing in this contract changes then.

### 4.3 One attempt per call

The REST clients of both contracts send each call once. The routes are safe reads, so a second attempt would be
allowed. There are two reasons against it now:

- The retry loop of the toolkit writes the text of the failed response into the log. That is the text of a
  peer, and this gear keeps it out.
- A caller knows how long it can wait, and the client does not. While the provider is down a hidden retry only makes
  the error later. A caller that wants another attempt makes another call.

`#[retryable]` on the routes is a later step, when the retry log of the toolkit is free of foreign text.
It is not a change of the contract.

### 4.4 Rules for plugins

**Behind `IdentityResolverApi`:**

- Read the current state, so that a change that was confirmed before the call is seen, whichever replica
  made it.
- Give the complete set or an error. A source that fails is `ServiceUnavailable`, and not an empty set. A
  user with more than `MAX_DIRECT_GROUPS` groups is `Internal`.
- Give the direct groups only. If the source nests groups, do not add a group only because it is the parent of
  another one. A parent group that has the user as a member itself is a direct group: do not leave it out.
- Keep a group in the set of its members until it is gone, also while its deletion runs. Give `deleting` from the
  moment when the deletion has begun. A source that deletes a group at once never gives `deleting`.
- Give `absent` for a group that the tenant does not have, also when another tenant has it or when the tenant is not
  known, and never an error.
- Give `role_assignable: true` only for a group that the source has marked as one for roles. It does not depend on the
  state. For an absent group, and for every group of a source without such a mark, it is `false`. Say in the
  documentation of the plugin what the mark means at its provider, or that there is none.
- Have one group for one id, over all tenants. An answer names a group by its id alone. If the source has ids that are
  unique only in a tenant, map them. The nil id names no group: an answer with one is refused as a whole.
- Give every caller the same answer. The context does not matter.
- Ask no gear that can ask the resolver. The two would wait for each other.
- End your own work. The resolver stops waiting after `plugin_timeout_ms` and drops the call. A query that
  runs on in a database costs the provider, and the next call can start another one. So give the source a
  limit that is shorter, and accept that a call is dropped at any `await`.
- Pass `testing::conformance`. It takes what your source has: a mark for roles on each group, on all groups at once or
  none, and a deletion that can be seen or none. Without them it wants `false` for each group, and no group that is
  `deleting`. With one mark for all groups it wants `true` for each group that is there. The suite cannot check the
  first rule, a failing source, nested groups, and ids that are there twice in the source. Test them on your own
  storage.

**Behind `IdentityDirectoryApi`:**

- Check by the context what the viewer may see, for every record. The tenant of the viewer alone does not say it. If
  you have a cache, the viewer is a part of its key. Leave a hidden record out, without a sign that it is there: no
  error, no count, no other text. A provider can have one permission for all users of a tenant. Then a viewer with it
  sees each of them, and the documentation of the plugin says so.
- Answer `PermissionDenied` when the viewer may not use the operation, or not in this tenant. The refusal must be the
  same for every id. An unknown tenant and one that the viewer may not read give the same refusal, otherwise it says
  which tenants there are.
- Answer `Unauthenticated` only about the credential of the viewer: the provider does not accept it, or it needs one
  and the context has none. It must be the same for every id. If the provider refuses the credential of the plugin
  itself, that is `Internal`: the viewer cannot repair it.
- Demand a permission of its own for `is_user_in_tenant`, and check it before you look for the user. Answer `false`
  only when the authority says so, and never for a hidden user.
- Look only in the tenant of the request.
- Ask no service that itself calls `IdentityDirectoryApi`: the two would wait for each other. You may ask one that
  reads complete facts from the resolver.
- Fail the whole call when the source fails for a part of the ids.
- Give each record once, and none that nobody asked for. Leave a name empty that the source does not have, and never
  split a display name into a first and a last one. A provider without a display name of its own can form it from the
  first and the last name.
- Put no name, no address and no id of a user into a log line or an error.
- End your own work, as above.
- Pass `testing::directory_conformance`, with `failing_source` if the source can fail for some records. With one
  permission for all users of a tenant take `run_without_hidden_users`. The suite
  cannot check that a change is visible at the next call, and that the permission comes before the lookup. It sees
  only that the refusals are the same.

### 4.5 Logs and metrics

No log line of the resolver and no metric has the id of a user, a name or an address. Metrics have closed labels:

| Instrument | Labels | Meaning |
|---|---|---|
| `identity_resolver_operation` (counter) | `operation`, `outcome` | Finished calls |
| `identity_resolver_duration_ms` (histogram) | `operation` | Time of a call including the plugin |

- `operation`: `get_direct_group_ids`, `get_group_state`, `get_users`, `get_groups`, `is_user_in_tenant`.
- `outcome`: `answered`, `invalid_request` (also a call without a viewer), `denied` (the viewer may not use the
  operation), `viewer_unauthenticated` (the provider does not accept the credential of the viewer), `no_plugin`,
  `plugin_timeout`, `plugin_unavailable` (an outage that the plugin reports), `plugin_error` (any other error of the
  plugin: a defect), `plugin_panic`, `invalid_answer`.

A call that the caller dropped is not counted. The resolver sees only calls that reach it: a remote
consumer sees more failures than the resolver counts.

A hidden and a missing record are both `answered`, so a metric does not tell them apart. An absent group is
`answered` too. A process that takes `IdentityDirectoryApi` from another process has no metric and no warning for it
(section 3.8).

A call without an answer gives a warning with its `operation`, `outcome` and `reason`. For each contract each
outcome has its own limit of one warning in 10 seconds, so an outage does not hide a defect. There is no warning for
`invalid_request`, `denied` and `viewer_unauthenticated`: they are about the caller, who gets the error. One
`viewer_unauthenticated` is an expired token. A high rate over all viewers points to the plugin, to its credential
or to what its provider trusts. The reasons are

- for `no_plugin`: `starting_up`, `registry_unavailable`, `registry_failed`, `plugin_not_found`,
  `invalid_plugin_instance`, `plugin_not_bound`;
- for `plugin_unavailable` and `plugin_error`: the category of the plugin;
- for `plugin_timeout` and `plugin_panic`: `no result`;
- for `invalid_answer`: `too_many_groups`, `nil_group`, `repeated_group`, `absent_and_role_assignable`,
  `record_of_another_tenant`, `record_not_asked_for`, `repeated_record`.

The middleware of the host is not part of the resolver. At the level `DEBUG` it logs the subject of each request
with a valid bearer, on these routes as on every other one. That is the viewer, and not the user who was looked up.

A client of `#[toolkit::consumes]` that has an `http` endpoint, from the service directory or from the configuration,
without `require_tls: false` warns about it, also at most once in 10 seconds. A client for the complete facts does the
same when its process has no workload credential, with the reason. The limit is one for each client, however many
endpoints the service directory names.

### 4.6 Testing approach

- SDK: the JSON form of each type, ids that do not convert, the hidden `Debug` form, the contract IR and a
  binding for each method.
- REST clients against real servers: all operations, each category, 10 000 ids, a missing route, error pages, each
  row of the table of errors as a problem of the platform, as a plain problem and without one, a success that is not
  `200`, unreadable answers, an unknown state, a wrong credential and none, a redirect, a slow server, an open
  circuit breaker, a service directory without a resolver. For a viewer also which credential is sent, a call
  without a viewer, and wrong records. A log gate captures every event of a client.
- `testing::conformance` and `testing::directory_conformance` run against the static plugin and the mocks. They
  have tests of their own with plugins that make a mistake, and with sources without a mark for roles, with one mark
  for all groups, without a visible deletion, or without hidden users.
- Gear: selection, a call during the start-up, each category of a plugin, a plugin that hangs or panics,
  refused answers, logs, metrics, routes on and off, and the start-up with a registry that is late, refuses
  or is silent.
- Remote: the resolver on the out-of-process host of the platform, with a consumer in another host. It is
  not listed and does not serve before its plugin is selected, and both bindings give the same answers. In
  the process of another root gear it is not listed, and a consumer reaches it with a configured endpoint. A resolver
  that serves only one of the contracts needs only its plugin, is listed, and is an error for the other contract.
- What a viewer sees, on both hosts: each credential opens only the routes of its plane, and with `auth_disabled`
  the default subject is the viewer. A hidden and a missing user give the same bytes. A host without a tenant check
  does not start with these routes. A process with an embedded resolver takes `IdentityDirectoryApi` from another
  process.

### 4.7 Known limitations

- **No rights per workload.** Each workload with a valid token can ask about each user of each tenant.
- **No limit on calls.** A workload can ask as often as it wants, and so can a viewer who reaches the routes under
  `/directory`.
- **Complete facts from another process beside a local resolver.** Only `IdentityDirectoryApi` can come from
  another process there, and `IdentityResolverApi` cannot (section 3.8).
- **These routes on the listener of an API gateway.** Everybody with a valid user token reaches them there (section
  4.2).
- **An id that is not one of a user** has an empty set of groups, like a user without groups. The resolver cannot tell
  the two apart.
- **The tenant of a group in an answer.** The complete facts have ids of groups and no tenant. So the resolver cannot
  check that a plugin gives no group of another tenant. The conformance suite looks for it.
- **Time.** A plugin that takes longer for a hidden record than for a missing one tells them apart. The resolver does
  not hide the time of a plugin.
- **A plugin that blocks its thread.** The limit works only while the plugin waits at an `await`. A plugin that
  computes or blocks without one holds the caller, and a thread of the runtime, until it is done.
- **The work of a dropped call.** The resolver stops waiting for a plugin at the limit. It cannot stop a
  query or a task that the plugin has started.
- **The text of a panic.** The resolver does not log it, but the panic hook of the process does, with the
  place in the code. A plugin must not put an id into it.
- **A process that aborts on a panic** ends with the panic of a plugin.
- **An `http` endpoint** without `require_tls: false` is `ServiceUnavailable` for a consumer that is wired with
  `#[toolkit::consumes]`. The error does not name the reason, and a warning does.
- **A resolver without the wiring of `identity_directory_api`** in a process hides the hosted one from the gears
  beside it. They get `ServiceUnavailable` with the reason `plugin_not_found` in the log (section 3.8).
- **The log of a failed lookup in the service directory** is the one of the toolkit. It has the text of that error,
  and no id of a user.
- **The HTTP client of the SDK** repeats how the toolkit builds its default client, because that one has no setting
  for redirects (section 3.2). A new setting of the toolkit has no effect here until the SDK takes it over.
- **The version of a remote resolver** is not checked. An older one without a route is `ServiceUnavailable`, and
  an older one that does not know a new input is `InvalidArgument`.

### 4.8 Left out

| Topic | Note |
|-------|------|
| Rules about access | The contracts give information. What a consumer does with it is its own matter |
| Service accounts | They are in no user group, and there is no record of them here |
| Search and lists, also the members of a group | A matter of the provider |
| A cache | Section 4.1 |
| A binary of its own | The resolver runs in the process of a consumer or of the provider |
| A plugin for a particular provider | It belongs to the gear or the product that owns the users and groups |
| Retries | Section 4.3 |

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
