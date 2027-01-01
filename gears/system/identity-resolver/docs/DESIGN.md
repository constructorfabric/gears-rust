---
description: "Technical design of the Identity Resolver gear: the contract, plane and trust, errors, plugin selection, the REST projection, deployment variants and limits."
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

The Identity Resolver gives information about users to other gears: the records of users with their names, as far
as one viewer may see them, and whether a user belongs to a tenant. A gear that shows records to a person asks the
first, and a gear that is about to store a reference to a user asks the second. It owns the contract and no data.
A plugin reads the users of the deployment, wherever they are. What a consumer does with an answer is not a part of
this gear.

The contract is `IdentityResolverApi`. It is on the tenant plane: a call has the context of the viewer, and the
provider applies the permissions of this viewer.

The resolver selects one plugin through the types registry, asks it, and checks the answer. With a resolver in its
process a consumer gets the in-process client. Without one it gets a REST client that finds a resolver in the
service directory. The answers and the categories of errors are the same in both cases, so where the resolver runs
is a matter of the deployment.

An answer is complete, or it is an error. The resolver stores none.

Words in this document:

| Word | Meaning |
|------|---------|
| Provider | The system that owns the users. A plugin reads it |
| Authority | The part of the provider whose answer about a user is final. It is not a copy and not a cache |
| Vendor | Who makes a plugin. The operator names the vendor in the configuration, and the resolver takes its plugin |
| Viewer | The user or service that looks at records |
| Bearer | The token of a user in a request |
| Credential of the viewer | What the provider accepts as the identity of the viewer. Over REST it is the bearer |
| Workload credential | The credential by which one process of the platform authenticates to another. It names no user |
| Service directory | Where the platform keeps the addresses of its running services |
| Host | The program that runs one or more gears in a process. The *out-of-process host* runs a service of its own. Its *root gear* is the one that the service is made for. The *in-process host* has an API gateway in the process |
| `init`, `post_init`, `start` | The steps of a start-up. The host runs `init` of all gears, then `post_init` of all gears, then `start`. It mounts the routes after the last `post_init` |
| ClientHub | Where a gear gets the client of a contract, in each process one |
| GTS | The ids of types and of their instances. Each kind of plugin is a type, and each plugin an instance |
| Types registry | The gear where each plugin publishes that it exists, with its vendor and priority |

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-identity-resolver-fr-viewer-records` | `get_users` with 1 to `MAX_LOOKUP_IDS` (100) different ids, and `get_user` for one. The names of a user are optional fields. |
| `cpt-cf-identity-resolver-fr-viewer-scope` | A tenant-plane contract. The resolver passes the context on as it is, and the plugin applies the permissions (sections 3.3, 4.2 and 4.4). |
| `cpt-cf-identity-resolver-fr-given-tenant` | Each request has a tenant. The check of an answer refuses a record of another one. |
| `cpt-cf-identity-resolver-fr-complete-lookup` | A rule for plugins. No error becomes a short answer, and `conformance::failing_provider` looks for it. |
| `cpt-cf-identity-resolver-fr-user-in-tenant` | `is_user_in_tenant`, with a permission of its own at the provider (section 3.3). |
| `cpt-cf-identity-resolver-fr-current-state` | Each call reaches the plugin. Answers of the routes are `no-store` (section 4.1). |
| `cpt-cf-identity-resolver-fr-plugin-delegation` | The resolver selects one instance of `IdentityResolverPluginSpecV1` by `vendor` and priority, and not before its own `post_init` (section 3.2). |
| `cpt-cf-identity-resolver-fr-checked-answers` | The `check` of `GetUsersResponse`, called by the resolver and by the REST clients. |
| `cpt-cf-identity-resolver-fr-local-and-remote` | One contract with a local client and a REST projection. `#[toolkit::consumes]` wires either. |
| `cpt-cf-identity-resolver-fr-remote-role` | `rest.enabled` for the routes, which want the token of the viewer. The gear is listed in the service directory when it serves. The gear waits for no other service in its start-up, and the first call selects the plugin (section 3.6). A REST wiring of `identity_resolver_api` takes the contract from another process (section 3.8). |
| `cpt-cf-identity-resolver-fr-static-plugin` | `static-identity-plugin`. |
| `cpt-cf-identity-resolver-fr-test-support` | `MockIdentityResolver` and `conformance`, in `testing` under the feature `test-util`. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-identity-resolver-nfr-complete-or-error` | Complete or an error | SDK models, REST clients, resolver service | Response fields have no defaults. Only a `200` is an answer. A `404` is "unavailable". A plugin error is never an answer | Client tests against real servers for each failure, resolver tests for each category |
| `cpt-cf-identity-resolver-nfr-bounded-plugin` | A plugin cannot hold a caller | Resolver service | Each call of a plugin runs in `toolkit::plugins::call_contained` with `plugin_timeout_ms` | Tests with a plugin that hangs, on a paused clock, and with one that panics |
| `cpt-cf-identity-resolver-nfr-privacy` | No id or name of a person and no foreign text in URLs, logs, metrics, errors | SDK ids, models and routes, REST clients, resolver service | Ids in the body only. `UserId` and `UserInfo` hide their values in `Debug`. Errors are built again with fixed texts. JSON errors do not quote the request | A log gate that captures all events of a client, log tests of the resolver, route tests |
| `cpt-cf-identity-resolver-nfr-transport` | The token of the viewer, and TLS | Host middleware, REST clients | The routes are on the tenant plane. The clients send the bearer of the viewer, and nothing without it. HTTPS by default. No client follows a redirect | Tests on both hosts without a credential, with a wrong one, with a workload credential and with both |
| `cpt-cf-identity-resolver-nfr-observability` | Counted and timed calls, limited warnings | Resolver service, metrics adapter | Two instruments with closed labels, one limit for each kind of warning (section 4.5) | Metric and log tests |
| `cpt-cf-identity-resolver-nfr-compatibility` | Additive evolution | SDK models | `#[non_exhaustive]` structs with constructors. Requests refuse an unknown field (section 2.2) | Golden JSON tests |

#### Key ADRs

| Decision | ADR |
|----------|-----|
| A resolver gear with plugins gives the answers | [`cpt-cf-identity-resolver-adr-resolver-gear`](./ADR/0001-cpt-cf-identity-resolver-adr-resolver-gear.md) |
| The plugin checks what a viewer may see, and the resolver passes the context on | [`cpt-cf-identity-resolver-adr-plugin-checks-viewer`](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md) |

Platform decisions behind this design, for further reading:

| Decision | ADR |
|----------|-----|
| REST first for out-of-process gears | [ADR-0002 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md) |
| Two planes, the token of a user on the tenant plane | [ADR-0008 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) |
| Versions of contracts | [ADR-0007 (contract binding)](../../../../docs/arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-identity-resolver-tech-stack`

```mermaid
graph TD
    C[Consumer gear] -->|IdentityResolverApi| B{binding}
    B -->|local| L[Local client]
    B -->|remote| R[REST client] -->|/identity-resolver/v1| H[REST surface]
    H --> L
    L --> S[Resolver service] -->|IdentityResolverPluginBackend| P[Plugin] --> I[(Users)]
    S -.->|plugin instances| TR[Types Registry]
    R -.->|endpoint| D[Service directory]
```

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`cf-gears-identity-resolver-sdk`) | Contracts, ids, models, REST projection and clients, mock, conformance suite | Rust, `#[toolkit::contract]`, `#[toolkit::rest_contract]` |
| Resolver (`cf-gears-identity-resolver`) | Plugin selection, checks, error normalization, metrics, REST routes | Rust gear, ClientHub, Types Registry platform API |
| Plugins (`plugins/*` and other gears) | Read users from a provider | Rust gears registered under a GTS instance scope |

## 2. Principles & Constraints

### 2.1 Design Principles

#### An answer is complete, or it is an error

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-complete-or-error`

Every error means "not known". Nothing turns an error into data: not into a missing record, and not into "not in
the tenant". The plugin does not do it, the resolver does not, and the network does not. There is no partial answer,
no second provider and no older answer.

#### The provider knows what a viewer may see

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-provider-permissions`

`IdentityResolverApi` takes the `SecurityContext` of the viewer. The resolver has no rule about who sees whom.
It refuses a call without a viewer, passes the context on as it is, and never puts another one in its place. The
reasons, and the risk that stays, are in
[ADR-0002](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md).

#### The resolver does not repair

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-no-repair`

An answer with a record of another tenant, with one that nobody asked for or with one that is there twice breaks
the contract. The resolver refuses the whole answer. It does not remove a record, because it cannot know what else
is wrong with the answer.

#### Foreign text stays out

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-principle-no-foreign-text`

An error that crosses a boundary (plugin to resolver, resolver to remote consumer) is built again from
its category with a fixed text. Logs have a category or a reason code, and not the text of a plugin, of
the registry or of a peer.

### 2.2 Constraints

#### Plugins run in the process of the resolver

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-plugins-in-process`

The plugin contract has no REST projection. A plugin must be linked into the binary that runs the
resolver, and it must reach its provider from there.

#### A new method is a breaking change

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-new-method-breaks`

`#[toolkit::contract]` drops the default body of a method, so a new operation breaks every implementation. The
platform ADR-0007 counts a method with a default body as additive. The macro records it as optional and does not keep
the body, so an implementation still breaks. New inputs and outputs are fields of the request and response structs.
This is why each operation takes a struct, also where it has only two ids.

#### New fields keep the meaning of the old ones

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-new-fields`

- **A new input is a field of a request, and an older resolver refuses it.** The requests have
  `deny_unknown_fields`, and the caller gets `InvalidArgument`. Without that, an older resolver would answer
  the question without the new input, and that is another question. So the resolvers of a deployment get a
  new version before its consumers do.
- **A new input is optional, and it is left out of the JSON when it is not set.** Otherwise an older resolver
  refuses every call of a newer consumer, also those that do not use the input.
- **A new input comes with a way for a plugin to say that it does not support it.** An existing plugin still
  compiles after a new request field, and it would answer without looking at the field. The compiler does not
  help here, and `deny_unknown_fields` does not either, because a plugin gets the struct and not the JSON.
- **A new field of a response never changes the meaning of the fields that are there**, such as `users` or
  `in_tenant`. An older client ignores the field, and what it reads must still be true. An answer that is true
  only together with a new field needs a new version of the contract.
- **A model is a JSON object.** `serde` reads a struct also from an array with the values in order. Then
  `[[]]` would be "no such users" and `[false]` "not in the tenant". The models refuse it.

#### Path parameters are method parameters

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-ids-in-body`

`#[toolkit::rest_contract]` binds a placeholder of a path only to a method parameter with the same name,
and not to a field of a request struct. So all routes are a `POST` with the struct in the body. For the
id of a user this is wanted in any case: a URL gets into access logs.

#### A process with the gear needs a REST host

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-rest-host`

The gear has the `rest` capability. The runtime then needs a REST host in the process, also when the gear does not
serve the contract to other processes.

#### The routes need a check of user tokens

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-constraint-tenant-authenticator`

With `rest.enabled` the gear has routes that want the token of a user. The out-of-process host does not
start with such routes and without a check for these tokens. The check comes from another gear of the platform, the
AuthN Resolver: linked into the process, or reached through a gear that publishes its check there. The only
exception is `oop_http.auth_disabled`, for development: with it the host starts without such a check (section 4.2).

#### Schemas have the prefix of the gear

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-constraint-schema-names`

All gears of a host share one OpenAPI document. If two types in it have the same name and different schemas, the
host does not start. So each schema of the SDK has a name with the prefix `IdentityResolver`, for example
`IdentityResolverUserInfo`. The names of the Rust types have no prefix.

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs with serde and OpenAPI schemas.

**Location**: [identity-resolver-sdk/src/ids.rs](../identity-resolver-sdk/src/ids.rs),
[identity-resolver-sdk/src/models.rs](../identity-resolver-sdk/src/models.rs)

**Core Entities**:

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-entity-user-ref`

| Entity | Description | Schema |
|--------|-------------|--------|
| `TenantId` | The type of the Tenant Resolver SDK | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserId` | The id of a user in their home tenant. Its `Debug` form hides the value | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserRef` | `tenant_id` and `user_id` together: the same user id in another tenant is another user. A key for `get_user`, with no JSON form | [ids.rs](../identity-resolver-sdk/src/ids.rs) |
| `UserInfo` | A user with the names that the provider has. All names are optional | [models.rs](../identity-resolver-sdk/src/models.rs) |

**Relationships**:
- `UserRef` → `TenantId`: a user has one home tenant.
- `UserInfo` → `UserRef`: a record has the id of the user and the home tenant.

`TenantId` and `UserId` are distinct types over a UUID and do not convert into each other. In JSON each is a plain
UUID.

| Operation | Request | Response |
|-----------|---------|----------|
| `get_users` | `GetUsersRequest { tenant_id, user_ids }` | `GetUsersResponse { users: [UserInfo] }` |
| `is_user_in_tenant` | `IsUserInTenantRequest { tenant_id, user_id }` | `IsUserInTenantResponse { in_tenant }` |

**Limits**:

| Limit | Value | Above it |
|-------|-------|----------|
| Ids of one lookup, `MAX_LOOKUP_IDS` | 100 different ones. Repeated ones do not count, and the limit on the body bounds them | `InvalidArgument` |
| Request body, `rest.max_body_bytes` | Default 64 KiB, from 5 KiB to 1 MiB. The largest lookup without repeated ids has `MAX_REQUEST_BODY_BYTES`, less than 4 KiB | `413` |
| One call of the plugin, `plugin_timeout_ms` | Default 5 s, from 100 ms to 25 s: below the 30 s after which a host ends a request. A call that also selects the plugin waits for the selection first (next row). With a limit above 20 s the host can then end the request before the resolver answers | `ServiceUnavailable` |
| Selection of the plugin, with the first call | 10 s, including the wait for a selection in progress. It is well below the 30 s of a host, so a silent registry gives a warning and is counted | `ServiceUnavailable` |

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

`IdentityResolverApi`, the plugin contract `IdentityResolverPluginBackend`, the GTS plugin type, the ids and models
of section 3.1, and the check of requests and answers. `IdentityResolverApiExt` has `get_user` for one user. It is
built on `get_users`, for every implementation of the contract.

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
call without a viewer, a wrong number of ids and a nil id before they send anything. They send the bearer of the
viewer and no other credential. A context without a bearer is `Unauthenticated`, and nothing is sent. They want
HTTPS, send each id once, make one attempt, check the answer and turn each failure into a documented category
(section 3.3).

Only a `200` is an answer. A `206` can have a part of the records, and a `203` a body that somebody on the way has
changed, and both can look like "no such user". So each other `2xx` is an error, and nobody reads its body.

They follow no redirect. A resolver never redirects, so something else answers then. The default HTTP client of the
toolkit follows a redirect to the same origin. That would take the bearer and the ids to another path of that
server, and put the target into the log. `ClientConfig` of the toolkit has no setting to switch redirects off. So the
SDK builds the HTTP client itself, with all other settings of the default one.

**Boundaries.**

No cache and no retry.

**Related components.**

- `cpt-cf-identity-resolver-component-rest-surface` — calls

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-service`

**Why it exists.**

The rules that are the same for every provider are in one place.

**Scope.**

- Selects the plugin with the first call, but not before its own `post_init`. A plugin binds its client in `init`,
  and the resolver keeps its selection. A call from the `init` of another gear could otherwise fix a plugin before
  the better one of the same vendor is there. Until `post_init` each call is `ServiceUnavailable`.
  Section 3.4 says what this means for a consumer. It is the same with and without `rest.enabled`.
- For the selection it lists the instances of the plugin type in the types registry, keeps those of the vendor
  in the setting `vendor` whose plugin runs in this process, and takes the one with the lowest priority value.
  The registry also keeps instances of earlier starts, so the second step matters.
- Keeps the id of the selected instance. It looks up the client of the plugin for each call. A failed
  selection is not kept, and the next call tries again.
- Refuses a call without a viewer, a nil id and a wrong number of ids, and gives the plugin each id once.
- Calls the plugin with a time limit, and catches its panic (`toolkit::plugins::call_contained`). The call
  is dropped at the limit.
- Checks each answer, normalizes each error (section 3.3), counts and times each call, and logs failures
  (section 4.5).
- Provides `IdentityResolverApi` in ClientHub through `#[toolkit::provides]`.

**Boundaries.**

It keeps no user and no answer. It cannot stop what a plugin has started elsewhere, such as a
query (section 4.4).

**Related components.**

- `cpt-cf-identity-resolver-component-plugins` — calls
- `cpt-cf-identity-resolver-component-rest-surface` — is served by

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-rest-surface`

**Why it exists.**

Gears in other processes reach the resolver over REST.

**Scope.**

The routes of section 3.3, with `rest.enabled`. They use the local client of this gear, and not what is in
ClientHub.

A REST wiring of `identity_resolver_api` under `gears.identity-resolver.clients.provides` puts a client for another
process into ClientHub. Then the answers come from the resolver at that endpoint (section 3.8). It is refused
together with `rest.enabled`: the routes would give other answers than ClientHub, and the endpoint could be this
process.

**Boundaries.**

The host checks the bearer of each request. The routes have no logic.

**Related components.**

- `cpt-cf-identity-resolver-component-service` — calls

#### Plugins

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-component-plugins`

**Why it exists.**

Each provider of users needs its own reader.

**Scope.**

The repository has one plugin, `static-identity-plugin`. It takes the users from the configuration, and it is for
development and tests only. Its default vendor is `constructorfabric`, and its default priority is 100.

The repository has no plugin for a real provider. A deployment brings one, or it has the static plugin for
development. A gear that owns users can have its plugin in its own crate.

**Boundaries.**

Plugins keep the rules of section 4.4.

**Related components.**

- `cpt-cf-identity-resolver-component-test-support` — is tested by

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-component-test-support`

**Why it exists.**

Consumers need a double that keeps the rules of a plugin, and plugins need one definition of what is right.

**Scope.**

`MockIdentityResolver` has users in memory, viewers with their permissions, answers that a test can set, and a
record of the calls. It answers only the viewers that it has. `conformance::run` takes a builder that makes a plugin
of a `TestRecords`: the users, from whom each one is hidden, who may look up, and who may verify. It checks the
answers of the plugin with every rule. `conformance::Suite` can leave two rules out, for a provider that cannot keep
them: `without_hidden_users` and `without_lookup_permission` (section 4.4). `failing_provider` is for a provider that
can fail for some of the users. All are in `testing`, under the feature `test-util`.

As `IdentityResolverApi` the mock does not normalize an error as the resolver does: it hands out the error that a
test has set, and its own refusal has a reason of its own. A test of a consumer sets only the categories of section
3.3 and looks at the category.

**Boundaries.**

Only for a dev-dependency.

**Related components.**

- `cpt-cf-identity-resolver-component-contracts` — implements

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-contracts`

- **Contracts**: `cpt-cf-identity-resolver-contract-plugin-spec`. The SDK declares the GTS type
  `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~`, a `PluginV1` without
  properties, and the gear publishes it. Each plugin publishes an instance with its vendor and priority
  and binds its client in ClientHub under the id of that instance.
- **Technology**: Rust contracts (`#[toolkit::contract]`, gear `identity-resolver`, version `v1`) and the REST
  projection of `IdentityResolverApi` (`#[toolkit::rest_contract]`).
- **Location**: [contract.rs](../identity-resolver-sdk/src/contract.rs),
  [rest.rs](../identity-resolver-sdk/src/rest.rs).

Interfaces from the PRD: `cpt-cf-identity-resolver-interface-consumer-api`,
`cpt-cf-identity-resolver-interface-plugin-backend`, `cpt-cf-identity-resolver-interface-rest`.

**Rules of `IdentityResolverApi`.**

- **The tenant is always given**: the home tenant of the users. Neither the resolver nor a plugin tries another one
  or takes it from the viewer, from the resource or from an id. The same user id in another tenant is another
  person.
- **An answer depends on the viewer, and not only on their tenant.** Two viewers of one tenant can see different
  records.
- **Missing and hidden look the same.** `get_users` leaves both out. A viewer who may not use the operation at all,
  or not in this tenant, gets `PermissionDenied`, and it is the same for every id. An unknown tenant gives the same
  refusal. The lookup of one user, `get_user`, gives the same `NotFound` for both. It names no id.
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
- Both operations are safe reads (`#[idempotency(SafeRead)]`). A caller can drop a call at any time.
- The provider can be in another process. A call inside a database transaction holds the transaction for as long as
  the provider needs.

**Entry points.**

| Operation | Route | Actor | Permission | Acts for a user? | Tenant source |
|---|---|---|---|---|---|
| `get_users` | `POST /identity-resolver/v1/users/lookup` | `cpt-cf-identity-resolver-actor-showing-gear` | Token of the viewer. The plugin checks each record | Yes | The request: the home tenant of the users |
| `is_user_in_tenant` | `POST /identity-resolver/v1/user-in-tenant/lookup` | `cpt-cf-identity-resolver-actor-referring-gear` | Token of the viewer. The plugin demands a permission of its own | Yes | The request: the tenant of the question |

The resolver checks no permissions ([ADR-0002](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md)).
What a viewer may see is known to the provider only, so the plugin checks it. Section 4.4 has the rules for a
plugin, and section 4.2 says who reaches the routes.

**Endpoints Overview** (base path `/identity-resolver/v1`):

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `POST` | `/users/lookup` | The users in the body, for the viewer | unstable |
| `POST` | `/user-in-tenant/lookup` | Whether the user in the body belongs to the tenant | unstable |

```http
POST /identity-resolver/v1/users/lookup
{"tenant_id": "<uuid>", "user_ids": ["<uuid>", "<uuid>"]}
200 {"users": [{"id": "<uuid>", "tenant_id": "<uuid>", "username": "ann.lee", "display_name": "Ann Lee"}]}

POST /identity-resolver/v1/user-in-tenant/lookup
{"tenant_id": "<uuid>", "user_id": "<uuid>"}
200 {"in_tenant": true}
```

- **Visibility**: internal, and no route is marked as exposed. The routes are there with `rest.enabled: true`. It is
  `false` by default. Section 4.2 says who reaches the routes on each host.
- **Authentication**: `Authorization: Bearer` only. The middleware of the host checks it. No bearer, a wrong one, a
  workload credential in its place, or both together is `401`, and the call does not reach the resolver. With
  `auth_disabled`, for development, a host can serve these routes without a check of the bearer (section 4.2).
- **Lists**: a lookup has a fixed maximum and must be complete, so it has no pages.
- **Registration**: the generated functions are private to the SDK. The public ones add the marker that
  keeps the request out of the errors of the JSON extractor.
- **Responses**: JSON, or an RFC 9457 problem. Each answer that comes from the routes of this gear has
  `Cache-Control: no-store`. A `401` of the host for a missing or wrong token comes from outside the gear. It
  has no such header, and no data either.

**Errors of the resolver.** In process and over REST the category is the same.

| Status | Category | When |
|--------|----------|------|
| `400` | `InvalidArgument` | A nil id, no ids or too many. Malformed JSON. The plugin refused the request |
| `401` | from the host | No bearer, or a wrong one |
| `401` | `Unauthenticated` | A context without a viewer, or the plugin says that the credential of the viewer is not accepted |
| `403` | `PermissionDenied` | The plugin says that the viewer may not use the operation |
| `413`, `415`, `422` | `InvalidArgument` | Body above the limit, no JSON content type, JSON of the wrong shape or with an unknown field |
| `503` | `ServiceUnavailable` | The process is starting up. No plugin of the vendor in this process. The types registry or the plugin is unavailable, or the plugin did not answer in time. A hint of the plugin when to retry is kept |
| `500` | `Internal` | Any other error or a panic of the plugin. An answer that breaks the contract. A types registry that refuses, and an unreadable plugin instance |

A plugin error keeps its category for `InvalidArgument`, `ServiceUnavailable`, `PermissionDenied` and
`Unauthenticated`. The last two are about the viewer. A `DeadlineExceeded` of a plugin becomes
`ServiceUnavailable`: the provider was too slow, and `DeadlineExceeded` stays for the deadline of the caller.
Everything else is `Internal`, also a `NotFound`: a record that is left out is an answer, and an error is none.
Every text is a fixed one, so a refusal says the same about a user who is there and about one who is not.

**Errors of the REST clients.** The contract has no `NotFound`. So the clients never read a `404` as an
answer. Only `get_user` of the SDK makes one, from an answer without the record.

The body can matter in two cases:

- **A problem of the platform** has a status and a category of its own, and these count, also when a proxy has given
  the response another status. With `404`, `405`, `502` or `504` as its own status it is `ServiceUnavailable`.
  Otherwise `InvalidArgument`, `Unauthenticated`, `PermissionDenied` and `ServiceUnavailable` stay,
  `ResourceExhausted` becomes `ServiceUnavailable`, and every other category is `Internal`.
- **A plain problem document** makes a difference for `400`, `413`, `415` and `422` only. The client reads a JSON
  object as a problem document if every RFC 9457 member in it has the right type. An object without such members
  counts too. One with a wrong type, such as `{"status": "400"}`, or with another status than the one of the
  response, does not count.

In all other cases the status of the response gives the category.

| What happens | Category for the caller |
|---|---|
| A context without a viewer or without a bearer. Nothing is sent | `Unauthenticated` |
| No resolver in the service directory, no connection, an open circuit breaker | `ServiceUnavailable` |
| More calls at once than `max_concurrent_requests` of the client, 128 by default. The call is not sent | `ServiceUnavailable` |
| A body above the 10 MB that the HTTP client reads. For the transport this is a broken connection | `ServiceUnavailable` |
| `404` or `405`: another server, a resolver that does not serve the contract, or an older one without the route | `ServiceUnavailable` |
| A redirect. The client does not follow it | `ServiceUnavailable` |
| `429`, `502`, `503`, `504` | `ServiceUnavailable` with the hint when to retry |
| No complete response within the timeout of the client | `DeadlineExceeded` |
| `401` | `Unauthenticated`: the host of the resolver or the provider does not accept the credential of the viewer |
| `403` | `PermissionDenied`: the viewer may not use the operation |
| `400`, `413`, `415` or `422` with a plain problem document | `InvalidArgument` |
| `400`, `413`, `415` or `422` with any other body, or with none: a resolver always sends a problem of the platform, so something else has refused the request, for example a proxy | `Internal` |
| Any success but `200`, for example a `206` with a part of an answer | `Internal` |
| `200` with an empty, unreadable or wrong body, or with a wrong record | `Internal` |
| Anything else | `Internal` |

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| types-registry | `PlatformTypesRegistryApi`, GTS publication | Find the instances of the plugins |
| tenant-resolver | The type `TenantId` of its SDK | One type for the id of a tenant. The gear does not call the Tenant Resolver |
| REST host (api-gateway, or the out-of-process host) | Route registration, check of user tokens | Serves the routes |
| Service directory | Presence and lookup | Lists a resolver that serves the contract, and tells a consumer where one is |

The gear depends on no gear that owns users, and on none of its consumers. Consumers declare
`#[toolkit::consumes(contract = identity_resolver_sdk::IdentityResolverApi, from = "identity-resolver")]` and get
the client from ClientHub in `post_init`. They call it **from `start` on**. The resolver in the same process
answers only after its own `post_init`, the host runs these hooks one after the other, and `#[toolkit::consumes]`
gives them no order. So a call in the `post_init` of a consumer can be `ServiceUnavailable`, and a consumer that
waits there for an answer can block the start-up for ever. An entry in `deps` would give the order, but it demands a
resolver in the same process, and then the hosted variant of section 3.8 is not possible. A gear with the capability
`system`, one that the host starts before all others, can use only a resolver in another process: with one in its
own process the host does not start.

### 3.5 External Dependencies

#### Providers of users

The gear has no external dependency. A plugin reads its provider, and its own design describes that.

### 3.6 Interactions & Sequences

#### Read what a viewer sees

**ID**: `cpt-cf-identity-resolver-seq-viewer-read`

**Use cases**: `cpt-cf-identity-resolver-usecase-show-actor`, `cpt-cf-identity-resolver-usecase-verify-user`

**Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-referring-gear`,
`cpt-cf-identity-resolver-actor-viewer`, `cpt-cf-identity-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant V as Viewer
    participant G as Showing gear
    participant RC as REST client
    participant H as Host of the resolver
    participant S as Resolver service
    participant P as Plugin
    V ->> G: a page of records
    G ->> RC: get_users(viewer, tenant, ids)
    RC ->> H: POST /users/lookup + bearer of the viewer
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
and the host fall away, and the gear calls the service. Whether the context then needs a bearer depends on the
plugin. `is_user_in_tenant` goes the same way, for a gear that is about to store a reference to a user: the plugin
checks the permission of its own first, and the answer is a yes or a no without a record.

#### Start-up of the remote role

**ID**: `cpt-cf-identity-resolver-seq-remote-start`

**Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant H as Host
    participant G as Resolver gear
    participant TR as Types Registry
    participant D as Service directory
    H ->> G: init: check the configuration
    H ->> G: post_init, after init of all gears
    H ->> G: register_rest: mount the routes
    H ->> D: list the gear
    H ->> G: the first call
    G ->> TR: list the plugin instances
    TR -->> G: instances
    G ->> G: select the plugin of the vendor
    G -->> H: the answer of the plugin
```

**Description**: The gear asks no other service in its start-up and does not depend on the plugin there. This follows
the rule of the platform: a gear never waits for a remote service in `pre_init`, `init`, `post_init` or `start`
([Lifecycle and Stateful Tasks](../../../../docs/toolkit_unified_system/08_lifecycle_stateful_tasks.md#core-invariants)).
Plugins bind their clients in `init`. So after `post_init` every plugin of the process is there, and the first call
selects one. Calls that come during a selection wait for it.

The runtime publishes the GTS documents of all gears before the first `init`, and for that it needs the types registry.
That is a step of the platform and not of this gear.

Without a plugin of the vendor, and while the types registry is unavailable, a call is `503`. With an unreadable
instance, and with a registry that refuses, it is `500`. A warning has the reason and the vendor, and the metric
counts the call as `no_plugin` (section 4.5). The next call tries again.

A registry that does not answer within 10 s is unavailable too. That needs a caller who waits so long. The selection
is a part of the call, so it ends when the caller gives up. Then there is no warning, and the call is not counted
(section 4.7).

The price is that a wrong vendor shows with the first call, and not at the start-up. The gear is listed all the same.
The selection does not ask the provider either: with a selected plugin a call is still `503` when the provider is
down.

### 3.7 Database schemas & tables

Not applicable. The gear stores nothing.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-topology-variants`

| Variant | Where the resolver runs | What it serves to other processes | What the plugin needs | When the provider is down |
|---------|-------------------------|-----------------------------------|------------------------|---------------------------|
| Embedded | In the process of its consumers, with a plugin that reads the provider from there, for example its database | Nothing | Access to the provider from that process | With the provider down each call is `ServiceUnavailable` |
| Hosted | In the service of the provider. On the out-of-process host the resolver is not the root gear there, so the service directory does not list it, and **each consumer needs a configured endpoint** | The contract: `rest.enabled` | Only what the provider has anyway | With this service down each call is `ServiceUnavailable` or `DeadlineExceeded` |
| Without a plugin | In a process that has the gear and no plugin. `clients.provides.identity_resolver_api` with `transport: rest` names a hosted resolver | Nothing | Nothing here. The hosted resolver has the plugin | As hosted |
| Both | Embedded in one service, and hosted for other consumers | As in each variant | Both of the above | Each consumer as in its own variant. There is no switch from one resolver to the other |

**What each costs.** Embedded has no network call, and it does not need the service of the provider. It costs access
to the data of another service, and a release of the consumer when the plugin changes. Hosted keeps the data
private to its owner. It costs one network call for each question, and the provider needs as many replicas as its
consumers do.

- **One provider.** All resolvers of a deployment must read the same users. Nothing checks it.
- **Local first.** A consumer with a resolver in its process always uses that one. A consumer without one
  uses the service directory, or the endpoint `gears.<consumer>.clients.consumes.identity-resolver.endpoint`.
- **Credentials.** The settings of the gear do not configure authentication. The host of the resolver checks the
  tokens of users, and each call of a consumer has the bearer of its viewer.
- **Without a plugin.** A process can have the gear and no plugin that reaches the provider from there. Then it
  can take the contract from a hosted resolver. Every gear of the process gets `IdentityResolverApi` from ClientHub
  and does not see where the answers come from:

  ```yaml
  gears:
    identity-resolver:
      clients:
        provides:
          identity_resolver_api:       # from the hosted resolver
            transport: rest
            endpoint: "https://users.example:8443"
  ```

  Without this wiring the gear has only a plugin in the same process: a consumer with a resolver beside it never
  asks the service directory. The endpoint must be `https`, or the start-up fails, unless `require_tls: false`
  allows `http`. The gear has no part in these calls: it has no metric and no warning for them, and it does not use
  `vendor` and `plugin_timeout_ms`. The hosted resolver counts the calls that reach it. The wiring is refused
  together with `rest.enabled`.
- **Several resolvers.** If the service directory lists several, the calls of a consumer are spread over them. A
  resolver with a wrong vendor is listed too and gets its share of the calls (section 4.7).
- **Transport.** The clients want an `https` endpoint. In a mesh that encrypts and authenticates each hop,
  `require_tls: false` in the settings of the consumer allows `http`.
- **Listed gears.** The in-process host, with an API gateway, lists each REST gear that wants it, so also
  a hosted resolver. The out-of-process host lists only its root gear and system gears. In the service of the provider
  the resolver is neither. Its routes are served there, and a consumer reaches them with
  `gears.<consumer>.clients.consumes.identity-resolver.endpoint`.
- **Readiness.** A consumer without a local resolver and without a configured endpoint is ready only when the
  service directory knows a resolver.

## 4. Additional context

### 4.1 No cache

Neither the SDK nor the gear stores an answer. An answer is true at the moment of the call. A stored one can show a
record that is hidden by now, have a name that the person has changed, or say that a user is in a tenant that they
have left. Nothing tells the resolver about such a change: an event of the provider can be late or lost.

An answer has no time in it and does not say how old it is. A cache in this gear would hide the age. It would change
what an answer means, and it would not be an implementation detail. For the same reason each answer of the routes is
`no-store`.

A provider can keep data in memory only as far as each confirmed change is seen by the next call.

**What that costs.** Each question is one call of the plugin. A gear that shows a page asks once for each tenant on
the page, so the load of the provider grows with the pages that the platform shows.

- **In process** the resolver adds no input or output of its own.
- **Over the network** there is one more request for each question. A service with many questions runs the resolver in
  its own process, with a plugin that reads the provider from there (section 3.8).
- **A provider with a limit on calls**, such as the identity provider of a company, can refuse calls when each page
  costs one. Its plugin then needs a copy of the users that keeps the rule above, and the documentation of the
  plugin says how it does that.
- **Whoever keeps an answer** decides how old it may get. An answer has no time in it and nothing announces a change, so
  only the holder can know that.

The routes have no limit on calls of their own. The limits of an API gateway apply to its listener.

### 4.2 Plane and trust

The platform has two planes. On the platform plane one service calls another with a credential of its own process.
On the tenant plane a call is made for a user and has the token of that user. `IdentityResolverApi` is on the tenant
plane: `ctx` is the viewer.

- **The plugin is the only check.** The resolver passes the context on and never widens it. In process a gear can
  build a context itself, and the resolver cannot see that.
- **No loop.** A plugin must not ask a service that itself calls the resolver (section 4.4).
- **Over REST the bearer of the viewer travels.** The host of the resolver checks it again. A workload credential
  does not stand in for it, also not together with the id of a user: the platform has no such credential.

**Who reaches the routes.** A gear can mark a route as *exposed*: then an edge gateway, a gateway in a process of
its own in front of the services, publishes it to the outside. No route of this gear has the mark. What that means
depends on the host:

| | Out-of-process host | In-process host |
|---|---|---|
| Listener | Of its own, for the other services | One, for everybody who reaches the gateway |
| Check of the bearer | The tenant check of the host, with the AuthN Resolver. Without one the host does not start | The one of the gateway, with the AuthN Resolver |
| With `auth_disabled`, for development | The host starts without the AuthN Resolver too, and then there is no check (`oop_http.auth_disabled`). With the AuthN Resolver the check stays | No check |
| An edge gateway | Publishes only exposed routes, so not these | Is this process |
| Who can call | A service with the token of a user, or anybody who reaches this network and has one | **Everybody with a valid user token**, also from outside |
| A workload credential alone | `401`. On a host without the check the request is served, as the default subject | `401`. On a host without the check the request is served, as the default subject |

**On a host that does not check the bearer** because of `auth_disabled`, for development only, this follows for these
routes:

- The default subject of the platform in the default tenant is the viewer of every request, also of one with another
  bearer, with a wrong one, with none, or with only a workload credential. Everybody gets what the default subject
  may see.
- This viewer has no bearer, also when the request had one. A plugin that needs it refuses with `Unauthenticated`, so
  the answer is `401`.
- In a process that takes `IdentityResolverApi` from another process (section 3.8), each call for this viewer is
  `Unauthenticated`, and nothing is sent.
- A bearer and a workload credential together are `401` from the host, as always.

The gateway serves every route of its process on its one listener, marked as exposed or not
([REST operation builder](../../../../docs/toolkit_unified_system/04_rest_operation_builder.md)). This holds for
every gear with routes for tenants, and not only for this one. Here it means:

- **What a user gains**: nothing beyond what the plugin shows this viewer. They can ask for ids directly in place of
  through a page. The answer has the same records and the same refusals. They can ask often, and the resolver has no
  limit on calls. The limits of the gateway apply.
- **What an operator must do**: leave `rest.enabled` off, as it is by default. The gears in the process of
  the resolver use the client in process and need no route. If other processes need the routes, run a resolver with
  this setting on an out-of-process host. With the setting on this host, block the path `/identity-resolver/` for calls
  from outside, in front of the gateway.
- **What can close it later**: a second, internal listener of the API gateway for routes between processes (see also
  [#6522](https://github.com/constructorfabric/gears-rust/issues/6522)). Nothing in this contract changes then.

### 4.3 One attempt per call

The REST clients send each call once. The routes are safe reads, so a second attempt would be
allowed. There are two reasons against it now:

- The retry loop of the toolkit writes the text of the failed response into the log. That is the text of a
  peer, and this gear keeps it out.
- A caller knows how long it can wait, and the client does not. While the provider is down a hidden retry only makes
  the error later. A caller that wants another attempt makes another call.

`#[retryable]` on the routes is a later step, when the retry log of the toolkit is free of foreign text.
It is not a change of the contract.

### 4.4 Rules for plugins

- Check the rights of the viewer with the rules of your provider, before you read anything. The documentation of the
  plugin names the permission or the rule behind each operation
  ([ADR-0002](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md)). A provider can have no permission for
  `get_users`. Then every subject of a tenant may look up its users, and the documentation of the plugin says so.
- Check by the context what the viewer may see, for every record. The tenant of the viewer alone does not say it. The
  only exception is a provider that has no finer rule, and the documentation of its plugin says so. If you have a
  cache, the viewer is a part of its key. Leave a hidden record out, without a sign that it is there: no
  error, no count, no other text. A provider can have one permission for all users of a tenant. Then a viewer with it
  sees each of them, and the documentation of the plugin says so.
- Answer `PermissionDenied` when the viewer may not use the operation, or not in this tenant. The refusal must be the
  same for every id. An unknown tenant and one that the viewer may not read give the same refusal, otherwise it says
  which tenants there are.
- Answer `Unauthenticated` only about the credential of the viewer: the provider does not accept it, or it needs one
  and the context has none. It must be the same for every id. If the provider refuses the credential of the plugin
  itself, that is `Internal`: the viewer cannot repair it.
- Demand a permission of its own for `is_user_in_tenant`, and check it before you look for the user. This permission
  does not open `get_users`: a viewer can have it to get a yes or a no, and no names. The permission for `get_users` is
  not needed for it either. Answer `false` only when the authority says so, and never for a hidden user.
- Look only in the tenant of the request.
- Read the current state, so that a change that was confirmed before the call is seen, whichever replica
  made it.
- Fail the whole call when the provider fails for a part of the ids. A provider that fails is `ServiceUnavailable`,
  and not a short answer.
- Give each record once, and none that nobody asked for. Leave a name empty that the provider does not have, and never
  split a display name into a first and a last one. A provider without a display name of its own can form it from the
  first and the last name.
- Put no name, no address and no id of a user into a log line or an error.
- Ask no service that itself calls `IdentityResolverApi`: the two would wait for each other.
- End your own work. The resolver stops waiting after `plugin_timeout_ms` and drops the call. A query that
  runs on in a database costs the provider, and the next call can start another one. So give your call of the
  provider a limit that is shorter, and accept that a call is dropped at any `await`.
- Reach a provider outside of the platform through `oagw`, the gateway for outgoing calls, and keep a credential for it
  in `credstore`, with only the reference in the configuration
  ([architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)).
- Pass `testing::conformance`, with `failing_provider` if the provider can fail for some records. `conformance::run`
  has every rule. A provider that cannot keep one of these two rules leaves it out: with one permission for all users of
  a tenant take `Suite::without_hidden_users`, and with none for `get_users` take `Suite::without_lookup_permission`.
  The documentation of the plugin says it.
- Have a test provider that can hold the users of the suite. Each has a username. One has a first name, a last name, a
  display name of the form "first last" and an e-mail address too. The others have no first and no last name. One of them has a display name, and the
  suite does not demand it: a provider that forms the display name from the other two shows none for such a user.
- The suite cannot check every rule. Test these yourself: a change is visible at the next call; a display name
  that the provider holds is given as it is; the permission comes
  before the lookup (the suite sees only that the refusals are the same); `Unauthenticated` is only about the
  credential of the viewer; no name and no id of a user is in a log line; your own time limit; no call of a service
  that calls the resolver.

### 4.5 Logs and metrics

No log line of the resolver and no metric has the id of a user, a name or an address. Metrics have closed labels:

| Instrument | Labels | Meaning |
|---|---|---|
| `identity_resolver_operation` (counter) | `operation`, `outcome` | Finished calls |
| `identity_resolver_duration_ms` (histogram) | `operation` | Time of a call including the plugin and, for a call that selects the plugin or waits for that, the selection |

- `operation`: `get_users`, `is_user_in_tenant`.
- `outcome`: `answered`, `invalid_request` (also a call without a viewer), `denied` (the viewer may not use the
  operation), `viewer_unauthenticated` (the provider does not accept the credential of the viewer), `no_plugin`,
  `plugin_timeout`, `plugin_unavailable` (an outage that the plugin reports), `plugin_error` (any other error of the
  plugin: a defect), `plugin_panic`, `invalid_answer`.

A call that the caller dropped is not counted. The resolver sees only calls that reach it: a remote
consumer sees more failures than the resolver counts.

A hidden and a missing record are both `answered`, so a metric does not tell them apart. A process that takes
`IdentityResolverApi` from another process has no metric and no warning for it (section 3.8).

A call without an answer gives a warning with its `operation`, `outcome` and `reason`. Each outcome has its own
limit of one warning in 10 seconds, so an outage does not hide a defect. There is no warning for
`invalid_request`, `denied` and `viewer_unauthenticated`: they are about the caller, who gets the error. One
`viewer_unauthenticated` is an expired token. A high rate over all viewers points to the plugin, to its credential
or to what its provider trusts. The reasons are

- for `no_plugin`: `starting_up`, `registry_unavailable`, `registry_failed`, `plugin_not_found`,
  `invalid_plugin_instance`, `plugin_not_bound`;
- for `plugin_unavailable` and `plugin_error`: the category of the plugin;
- for `plugin_timeout` and `plugin_panic`: `no result`;
- for `invalid_answer`: `record_of_another_tenant`, `record_not_asked_for`, `repeated_record`.

The middleware of the host is not part of the resolver. At the level `DEBUG` it logs the subject of each request
with a valid bearer, on these routes as on every other one. That is the viewer, and not the user who was looked up.

A client of `#[toolkit::consumes]` that has an `http` endpoint, from the service directory or from the configuration,
without `require_tls: false` warns about it, also at most once in 10 seconds. The limit is one for each client,
however many endpoints the service directory names.

### 4.6 Testing approach

- SDK: the JSON form of each type, ids that do not convert, the hidden `Debug` form, the contract IR and a
  binding for each method.
- REST clients against real servers: both operations, each category, a lookup with 100 ids, a missing route, error
  pages, each row of the table of errors as a problem of the platform, as a plain problem and without one, a
  success that is not `200`, unreadable answers, wrong records, a wrong bearer and none, a redirect, a slow server,
  an open circuit breaker, a service directory without a resolver. A log gate captures every event of a client.
- `testing::conformance` runs against the mock with every rule, and against the static plugin without the rule about a
  permission for `get_users`. It has tests of its own with plugins that make one mistake each. One of them compares only
  the tenants for a lookup, and two mix the permissions of the two operations up. Others give a refusal that names the
  user, or that differs for a missing user or an unknown tenant. There are also tests for a provider without hidden
  users, for one without a permission for `get_users`, and for one that forms the display name.
- Gear: selection, a call during the start-up, each category of a plugin, a plugin that hangs or panics, an answer
  after a panic, a call that the caller drops, refused answers, logs, metrics and their labels, routes on and off,
  the start-up with a registry that is down or silent and with a wrong vendor, and a registry that is slower than its
  callers.
- Published documents: the real types registry admits the plugin type of the gear and the instance of the static
  plugin.
- Remote: the resolver on the out-of-process host of the platform, with a consumer in another host. It is listed
  while the types registry is down, a call then selects the plugin, and the answers in process and over REST are the
  same. In the process of another root gear it is not listed, and a consumer reaches it with a configured endpoint.
- On both hosts: only the bearer of a user opens the routes, and with `auth_disabled` the default subject is the
  viewer. A hidden and a missing user give the same bytes. A host without a tenant check does not start with
  these routes. A process with the gear and without a plugin takes `IdentityResolverApi` from another process.

### 4.7 Known limitations

- **A plugin that does not check the viewer.** The resolver cannot see it. It refuses only a record of another
  tenant and one that nobody asked for
  ([ADR-0002](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md)).
- **No limit on calls.** A viewer who reaches the routes can ask as often as they want.
- **The routes on the listener of an API gateway.** Everybody with a valid user token reaches them there (section
  4.2).
- **A wrong tenant.** The resolver cannot check that the tenant of a request is the home tenant of a user. With
  another one the answer is a refusal, has no record, or has the record of another person with the same id.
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
- **A resolver without a plugin and without the wiring of `identity_resolver_api`** in a process hides the hosted
  one from the gears beside it. They get `ServiceUnavailable` with the reason `plugin_not_found` in the log
  (section 3.8).
- **A types registry that is slower than the callers wait.** The selection is a part of the call that starts it. When
  the caller gives up before the registry answers, nothing is selected, the call is not counted, and there is no
  warning. The next call starts again. So no plugin is selected as long as the registry needs more time than the timeout
  of every caller. The consumers see `DeadlineExceeded`, and the resolver shows no calls and no warning. The cause is in
  the response times of the registry. One call that waits long enough, for up to 10 s, selects the plugin for all later
  ones. So make the registry faster, or give one consumer a longer
  `gears.<consumer>.clients.consumes.identity-resolver.timeout`.
- **A resolver with a wrong vendor starts and is listed.** If there are several, it takes its share of the calls, and
  each of these is `ServiceUnavailable`. There is no warning before its first call, so a rollout does not stop on it.
  After a rollout make a first call to each new resolver, or look at the outcome `no_plugin`.
- **The log of a failed lookup in the service directory** is the one of the toolkit. It has the text of that error,
  and no id of a user.
- **The HTTP client of the SDK** repeats how the toolkit builds its default client, because `ClientConfig` has no
  setting to switch redirects off (section 3.2). A new setting of the toolkit has no effect here until the SDK takes
  it over.
- **The version of a remote resolver** is not checked. An older one without a route is `ServiceUnavailable`, and
  an older one that does not know a new input is `InvalidArgument`.

### 4.8 Left out

| Topic | Note |
|-------|------|
| What a consumer does with an answer | Not a part of this gear |
| Service accounts | There is no record of them here |
| Search and lists | A matter of the provider |
| A cache | Section 4.1 |
| A binary of its own | The resolver runs in the process of a consumer or of the provider |
| A plugin for a particular provider | It belongs to the gear or the product that owns the users |
| Retries | Section 4.3 |

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
