---
description: "Product requirements for the AuthN Resolver gear: token authentication and client-credentials exchange for gears, in process and through a remote resolver."
---

# PRD — AuthN Resolver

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
  - [5.1 Authentication operations](#51-authentication-operations)
  - [5.2 Topologies](#52-topologies)
  - [5.3 Reuse and renewal](#53-reuse-and-renewal)
  - [5.4 Developer support](#54-developer-support)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Authenticate an incoming request](#authenticate-an-incoming-request)
  - [Call another service as the gear itself](#call-another-service-as-the-gear-itself)
  - [Recover from a downstream rejection](#recover-from-a-downstream-rejection)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

AuthN Resolver provides a single contract across identity providers (IdPs) for validating incoming bearer
tokens and exchanging client credentials for a service identity. Both operations establish a `SecurityContext`
with the subject, tenant and scopes used by the
[platform authorization model](../../../../docs/arch/authorization/DESIGN.md).

Plugin authors integrate each IdP once for all gears. Operators can run the resolver in each host or deploy
a [remote resolver](./DESIGN.md#38-deployment-topology) to share IdP work and update compatible plugins
without rebuilding consumers.

### 1.2 Background / Problem Statement

Identity providers differ in token formats, claim names and validation rules. If each gear interprets these
independently, two gears can assign different tenants or scopes to the same caller. Changing providers would
also require updating every integration. Gears need the same identity semantics across process boundaries.

Each receiving gear validates the bearer on its hop. A remote check adds a network call, and pods using the
same service credentials can independently request new tokens from a rate-limited IdP. Reuse reduces both
costs. Its limits must prevent use past expiry and bound the delay it adds to detecting revocation.

Gears must distinguish a refused credential from a check that could not run. Treating an outage as a refusal
locks out legitimate users. Treating it as a success admits unauthenticated callers.

### 1.3 Goals (Business Outcomes)

- Changing IdP or resolver topology requires no changes to a consuming gear's authentication logic.
- A caching client can repeat an ordinary authentication without a network call while its result is reusable.
- Pods served by one resolver replica can share an S2S token, keeping IdP issuance at about one token per
  credential and refresh cycle as the number of pods grows.
- No failure path yields a success, an anonymous context or a wrong "invalid token" verdict.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| IdP | Identity provider that issues and signs tokens. |
| Production plugin | An integration intended to authenticate real workloads or users. The static plugin is for development and tests only. |
| `SecurityContext` | The platform's validated identity of a caller: subject, tenant, token scopes, and the bearer for downstream calls. |
| Outcome | The answer of an operation: accepted (`authenticated`, `issued`) or `rejected` with a reason. |
| Rejection | A negative verdict on a credential, including a locally detected expiry or violation of the bearer size limit. |
| Reuse window | The time during which a previous result may satisfy another request. |
| Safety margin | Time reserved before expiry for the caller to use an S2S token. It limits reuse, without guaranteeing that much time on every delivery. |
| Retry delay | After an S2S failure or rejection, the caching client temporarily suppresses exchanges for the same credentials and scopes. |
| Resolver replica | One running instance of the resolver. |
| Shared S2S issuance | Consumers using the same client id, secret and scopes on one resolver replica can use the same issued token. |
| Cache policy | The plugin's statement, per result, of whether and for how long it may be reused. |
| S2S | Service-to-service: a gear acting as itself with a token obtained from client credentials. |
| Remote AuthN role | An explicitly enabled capability to serve the contract to other processes. |
| Caching client | A remote consumer using the directory-resolved SDK client with reuse enabled for the operation. |
| Workload credential | The platform credential by which one process authenticates to another. |

## 2. Actors

### 2.1 Human Actors

#### Platform operator

**ID**: `cpt-cf-authn-resolver-actor-operator`

- **Role**: Selects the resolver host, enables remote access when needed and configures the plugin and transport.
- **Needs**: A clear statement of the reuse and revocation windows and of the transport requirements of the AuthN hop.

#### Plugin author

**ID**: `cpt-cf-authn-resolver-actor-plugin-author`

- **Role**: Implements authentication for a vendor or an IdP.
- **Needs**: A small plugin contract and clear rules for outcomes, errors and caching.

### 2.2 System Actors

#### Consumer gear

**ID**: `cpt-cf-authn-resolver-actor-consumer-gear`

- **Role**: Authenticates incoming bearers (api-gateway, out-of-process gears) or obtains a service context for its own
  calls.

#### AuthN plugin

**ID**: `cpt-cf-authn-resolver-actor-plugin`

- **Role**: Validates bearers, exchanges client credentials when supported and sets reuse policies for successes and eligible bearer rejections.

#### Identity provider

**ID**: `cpt-cf-authn-resolver-actor-idp`

- **Role**: Issues and signs tokens. Only plugins contact the IdP.

## 3. Operational Concept & Environment

Runtime, lifecycle and integration patterns follow the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)
and the [authorization design](../../../../docs/arch/authorization/DESIGN.md).

### 3.1 Gear-Specific Environment Constraints

- The gear runs on the platform plane: its callers are gears and workloads, never end users.
- A remote resolver needs the service directory for discovery and workload credentials for its callers.
- Production deployments must identify the protection for every remote hop, either verified TLS or a trusted
  mesh meeting the [transport security requirement](#transport-security-of-the-authn-hop).
- The gear and SDK keep only per-process, in-memory state.

## 4. Scope

### 4.1 In Scope

- Authentication of a bearer token and exchange of client credentials through one consumer contract.
- Plugin selection and delegation.
- In-process and remote operation, including the remote AuthN role.
- Reuse of results by remote consumers, shared S2S issuance and renewal ahead of expiry.
- Helpers for consumers: service credentials, the bearer authenticator, a shared test double.

### 4.2 Out of Scope

- Authorization decisions: the AuthZ Resolver gear.
- Token validation logic and IdP protocols: the plugins.
- A fleet-wide bound or rate limit on token issuance.
- Online revocation checks; pushing revocation to consumers.
- Composition of several plugins in one resolver (issue [#6005](https://github.com/constructorfabric/gears-rust/issues/6005)).
- Impersonation and delegation through token exchange (RFC 8693, [#5643](https://github.com/constructorfabric/gears-rust/issues/5643), [#5972](https://github.com/constructorfabric/gears-rust/issues/5972)).
- Audience zones and target-specific service tokens ([#6433](https://github.com/constructorfabric/gears-rust/issues/6433)). The plugin validates the configured audience.
- Multi-factor authentication ([#2600](https://github.com/constructorfabric/gears-rust/issues/2600)).
- An RFC 7662 introspection endpoint for external resource servers.

## 5. Functional Requirements

### 5.1 Authentication operations

#### Authenticate a bearer token

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-authenticate`

The system **MUST** validate a presented bearer token and return either the authenticated identity (subject, tenant,
token scopes and, when known, the credential's expiry) together with the plugin's cache policy for that result, or a
rejection.

If a plugin exchanges the presented credential for an access token, the system **MUST** reject an empty
access token as an internal error and use a nonempty one as the downstream bearer. When no exchange occurs,
the `SecurityContext` carries the presented bearer.

- **Rationale**: Every gear that accepts a request needs a validated identity.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

#### Exchange client credentials

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-client-credentials`

The system **MUST** exchange a client ID, secret and optional scopes for a service identity and reuse policy,
or report a rejection or call failure. On success, the system **MUST** supply a valid, nonempty
access token. A gear **MUST** be able to use configured credentials without managing token storage or renewal.

- **Rationale**: Background jobs need a bearer to call other gears. The same guarantee applies to local
  and remote exchanges so a caller can forward the service identity across processes.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

#### A rejection is an outcome

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-rejection-outcome`

The system **MUST** report refused credentials as a successful call with a `rejected` outcome and a reason
from a fixed set, without diagnostic text. An error **MUST** mean only that the call failed. On the resolver's REST
routes, `401` **MUST** mean only that workload authentication failed.

- **Rationale**: Consumers and operators must tell bad credentials from an outage and from a misconfigured workload.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-plugin-delegation`

The system **MUST** select the locally registered plugin with the lowest priority value for the configured vendor
and delegate both operations to it. Selection **MUST** occur on the first call that needs a plugin
in either topology. A failed selection **MUST** fail that call and allow a later call to retry.
An invocation of an unsupported operation **MUST** return "not implemented".

- **Rationale**: Authentication is vendor-specific; the gear stays vendor-neutral.
- **Actors**: `cpt-cf-authn-resolver-actor-plugin-author`, `cpt-cf-authn-resolver-actor-operator`

### 5.2 Topologies

#### The same contract in process and remotely

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-local-and-remote`

The system **MUST** serve the same consumer contract to a consumer in the resolver's process and to a consumer in
another process, with equivalent identities for the same input and provider state. Both paths **MUST** honour
fresh validation. The plugin's policy sets an upper limit on reuse. Neither path is required to store a result.

- **Rationale**: The deployment shape must not leak into consumer code.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-operator`

#### Remote AuthN role

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-remote-role`

The remote role **MUST** be off by default. Until explicitly enabled, a resolver **MUST NOT** mount its
internal REST routes or advertise itself in the directory. An operator **MAY** enable the role on a dedicated
resolver or on a resolver embedded in another host, including Flight Control.

Both routes **MUST** authenticate the calling workload independently of the bearer or client credentials in
the request body, even when they share a listener with public routes. Local callers **MUST** retain their
in-process binding.

- **Rationale**: Hosting a resolver for local use must never grant remote access by itself.
- **Actors**: `cpt-cf-authn-resolver-actor-operator`

#### Bearer authenticator for hosts

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-fr-bearer-adapter`

The system **MUST** provide the platform's bearer authenticator over the consumer contract, including for a process
that has no local resolver. An explicitly configured authenticator **MUST** keep precedence.

- **Rationale**: Out-of-process gears re-validate the forwarded bearer with the same contract.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

### 5.3 Reuse and renewal

#### Reuse of results by remote consumers

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-result-reuse`

The system **MUST** let a caching client serve an eligible stored success locally. Reuse ends at the earliest
limit set by the plugin, consumer or credential expiry. Each layer **MUST NOT** extend that window or deliver
an expired credential.

An inbound rejection **MUST** default to no reuse. A caching client **MAY** reuse a rejection for the
same bearer only when the plugin explicitly permits it. Reuse **MUST** end at the earliest of the plugin
limit, the consumer's inbound limit and the consumer's rejection limit. Rejections **MUST NOT** evict
successful validations. Call errors **MUST NOT** be stored as reusable results.

Callers waiting on an S2S exchange **MUST** receive its original rejection or error category. Only during
the S2S retry delay can a caching client repeat a failure for the same credentials and scopes. A suppressed
call without an eligible result **MUST** receive the last rejection or, for any error, "unavailable".

- **Rationale**: Removes the resolver from the hot path without lengthening a credential's life.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

#### Fresh validation on request

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-fresh`

A consumer **MUST** be able to request fresh validation or issuance, bypassing stored results at every layer.
A request to replace a specific token **MUST** take precedence over `fresh`. During the caching client's S2S
retry delay, both requests **MUST** receive the last rejection or "unavailable", even if a reusable token exists.
Documentation **MUST** explain that fresh validation can use cached keys and cannot guarantee detection of revocation.

- **Rationale**: Sensitive operations need a new verdict. Rechecking a bearer proves neither a recent login nor a stronger authentication method.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

#### Renewal of S2S tokens ahead of expiry

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-s2s-refresh`

Except at the S2S exchange limits (§6.1), the caching client **MUST** start background renewal on the first eligible
ordinary call past the refresh point and keep serving the token to ordinary callers while it remains reusable, including
when the renewal fails with an error rather than a rejection. At those limits renewal can be deferred. A full token
store **MUST NOT** by itself defer renewal or discard the fallback token of a running fresh or replacement exchange.

A consumer **MUST** be able to request replacement of a particular token. With shared issuance, callers on one
replica replacing the same token for the same credentials and scopes **MUST** share the replacement while it remains
current and reusable. A failed fresh or explicit replacement request **MUST NOT** return the old token.

- **Rationale**: Active callers need uninterrupted service without duplicating IdP requests across pods.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

#### Near-expiry S2S delivery (planned)

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-fr-s2s-near-expiry-delivery`

If an ordinary miss returns a live token with at most the safety margin left, the caching client **MUST**
request one conditional replacement. It **MUST NOT** repeat the attempt. On failure it **MUST NOT** return
the original token unless it can confirm a temporary IdP outage and verify the token is still valid at delivery.
Without that signal, fallback is forbidden. Implementation is blocked on the decisions in §13.

- **Rationale**: After a period of inactivity, the first token a gear receives can expire in transit.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

#### Recovery after a downstream rejection

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-fr-downstream-rejection-recovery`

The system **MUST** let a consumer whose S2S token was rejected downstream obtain a different token, and **MUST** tell
the consumer when no different token is available. The system **MUST NOT** replay the consumer's call itself. A
consumer that replays **MUST** do so at most once, only for a `401` attributable to the bearer it sent on that hop, only
for the failed call and within its original deadline. When the replacement carries a different subject or tenant than
the rejected token, the consumer **MUST** decide whether the call is still valid for that identity before replaying.

- **Rationale**: A revoked token or a rotated key is recoverable once; a permanent refusal must not loop.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

### 5.4 Developer support

#### Shared test double

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-fr-test-double`

The system **MUST** provide a test double of the consumer contract that covers both operations, every outcome and
every error category, and that is absent from production builds.

- **Rationale**: Consumers otherwise each maintain their own fake of the contract.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

## 6. Non-Functional Requirements

Project-wide baselines are in the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md) and the
[security guidelines](../../../../docs/security/SECURITY.md). The requirements below are specific to this gear.

### 6.1 Gear-Specific NFRs

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-fail-closed`

The system **MUST NOT** accept a caller, grant anonymous access or reject a credential on the basis of a
failed check. An ordinary request can still use an independently validated result under §5.3.

- **Threshold**: Zero failed checks produce an accepted outcome. If a required resolver call times out or
  cannot connect, the receiving HTTP gear answers `503`, never `401`.
- **Rationale**: An outage must neither admit callers nor lock users out as "invalid token".
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Secret hygiene

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-secret-hygiene`

The system **MUST NOT** expose bearer tokens, client secrets, issued tokens, their digests or fingerprints in logs,
debug output, traces, error responses or test diagnostics.

- **Threshold**: Zero occurrences of a synthetic secret in any tested diagnostic channel.
- **Rationale**: The gear handles every credential on the platform.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Bounded resources

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-bounded-resources`

When reuse is enabled, the system **MUST** bound memory and concurrent work per remote consumer. Concurrent
identical requests eligible for reuse **MUST** share a call.

**Default limits per consuming gear**

| Resource | Limit |
|---|---:|
| Stored authentications | 10 000 |
| Stored inbound rejections | 10 000 (up to 30 s each) |
| Concurrent validations | 256 |
| Stored S2S tokens | 1024 |
| Concurrent S2S exchanges | 256 |
| Active S2S retry delays and failure reservations combined | 1024 |

**Behaviour at capacity**

- Continue serving eligible cache hits.
- Evict the least recently used result on insertion into a full result cache.
- Never evict an active retry delay.
- At concurrency or retry limits, defer background renewal and return `ServiceUnavailable` to callers
  requiring a new validation or exchange.

**Rationale**: A flood of distinct or invalid tokens must not exhaust a consumer or stampede the resolver.

- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Issuance economy

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-nfr-issuance-economy`

The system **MUST** support shared S2S issuance so that the number of tokens issued per refresh cycle on one
resolver replica does not grow with the number of consumer pods using the same credentials and scopes.

- **Threshold**: With shared S2S issuance, about one IdP issuance per credential and scope set per refresh cycle
  on each resolver replica, while the replacement stays current and reusable.
- **Rationale**: IdP token endpoints are rate-limited and slow.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Compatibility

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-compatibility`

The system **MUST** allow new optional data in requests and results without breaking consumers or plugins, and
**MUST** treat unknown wire values safely (an unknown outcome is an error, an unknown cache mode means no reuse).

- **Threshold**: Missing optional data and unknown values follow the documented defaults. Tests pin each released wire type.
- **Rationale**: Independently released clients and plugins can accept optional metadata. Changes to request handling require coordination.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Transport security of the AuthN hop

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-transport-security`

AuthN REST clients **MUST** refuse plaintext endpoints by default. Production deployments **MUST** protect each hop
with `require_tls` and server certificate verification or a mesh that authenticates both peers, encrypts traffic
and blocks direct access to the resolver's port.

- **Threshold**: Both REST clients refuse plaintext by default and with explicit `require_tls: true` before sending a request body.
- **Rationale**: Requests carry bearer tokens or client secrets. Responses can carry issued tokens.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

### 6.2 NFR Exclusions

- Data persistence, backup and migration baselines: the gear keeps no persistent state.
- Tenant-scoped data access baselines: the gear runs on the platform plane and owns no tenant data.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Consumer contract

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-interface-consumer-api`

- **Type**: Rust trait `AuthNResolverApi` (contract version `v1`)
- **Stability**: unstable
- **Description**: `authenticate` and `exchange_client_credentials`.
- **Breaking Change Policy**: New methods, signature changes and fields that change request handling are breaking. Optional metadata is additive.

#### Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-interface-plugin-backend`

- **Type**: Rust trait `AuthNResolverPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The same two operations, implemented by a plugin and registered under its GTS instance.
- **Breaking Change Policy**: A new method breaks every plugin and is a major change.

#### Internal REST API

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-interface-rest`

- **Type**: REST API, internal visibility, base path `/authn-resolver/v1`
- **Stability**: unstable
- **Description**: The REST projection of the consumer contract, served by the remote AuthN role.
- **Breaking Change Policy**: Versioned by the path; a new outcome value is rolled out to clients before servers.

### 7.2 External Integration Contracts

#### Plugin specification

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-contract-plugin-spec`

- **Direction**: required from client
- **Protocol/Format**: GTS type `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`, with vendor and priority
- **Compatibility**: Instances are selected by vendor; the type evolves by GTS minor versions.

## 8. Use Cases

### Authenticate an incoming request

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-usecase-inbound-request`

**Actor**: `cpt-cf-authn-resolver-actor-consumer-gear`

**Preconditions**:
- The request carries a bearer token.

**Main Flow**:
1. The gear asks the resolver to authenticate the token.
2. The resolver returns the identity and its cache policy.
3. The gear proceeds with the identity.

**Postconditions**:
- The request has a validated `SecurityContext`, or it is refused.

**Alternative Flows**:

| Scenario | Resolver response (REST) | HTTP response to original caller |
|---|---|---|
| Bearer rejected | `200 rejected` | `401` |
| Required resolver call unavailable or timed out | No response or `503` | `503` |
| Workload authentication failed | `401` | `500` |

### Call another service as the gear itself

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-usecase-s2s-call`

**Actor**: `cpt-cf-authn-resolver-actor-consumer-gear`

**Preconditions**:
- The gear has configured credentials and uses a plugin that supports S2S issuance.

**Main Flow**:
1. The gear asks for a service context each time it needs one.
2. The gear uses the returned service bearer for its downstream call. The caching client starts background
   renewal on eligible cache hits. An idle client makes no renewal requests.

**Postconditions**:
- The gear manages no separate token cache.

**Alternative Flows**:
- **Credentials rejected**: the gear gets the rejection and checks its configuration.
- **IdP unavailable**: an ordinary call can use an eligible token. Otherwise the gear gets an error.
- **Little time left on first delivery**: the token can expire in transit. See the planned safeguard in §5.3.

### Recover from a downstream rejection

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-usecase-s2s-rejected-downstream`

**Actor**: `cpt-cf-authn-resolver-actor-consumer-gear`

**Preconditions**:
- A downstream service answered `401` to the bearer the gear sent on that hop.

**Main Flow**:
1. The gear asks for a replacement of the rejected token.
2. The system returns a different token.
3. If the token's subject or tenant differs from the rejected one, the gear decides whether the call still applies.
4. If the call still applies, the gear may replay it once within its original deadline.

**Postconditions**:
- The call succeeded, or its error is returned; the gear never loops.

**Alternative Flows**:
- **No different token**: the gear is told so and does not replay.

## 9. Acceptance Criteria

**Authentication contract**

- [ ] Both bindings produce equivalent identities for the same input and provider state.
- [ ] Refused credentials return `200 rejected` over REST.
- [ ] Unsupported operations return `Unimplemented`.

**Caching and availability**

- [ ] An ordinary `authenticate` with a reusable cached result avoids a network call.
- [ ] A fresh `authenticate` re-runs validation in both topologies regardless of cached results.
- [ ] With the resolver stopped, eligible inbound hits retain their verdict while misses and fresh checks
  report "unavailable".

**S2S issuance and recovery**

- [ ] All successful exchanges supply a nonempty bearer.
- [ ] With shared issuance, two pods renewing the same token for identical credentials and scopes on one replica
  receive the same replacement from one IdP issuance in a successful refresh cycle.
- [ ] Downstream bearer rejection permits at most one caller-initiated replay with a different token within
  the original deadline.

**Remote access and security**

- [ ] With the remote role off, the resolver mounts no routes and makes no directory announcement.
- [ ] With the role explicitly enabled, a dedicated or embedded resolver serves authenticated workloads and
  advertises as `authn-resolver`. Local callers continue to use the in-process binding.
- [ ] Enabling REST leaves selection lazy. With no matching plugin, both operations return
  `503` even when the endpoint is discoverable.
- [ ] Workload authentication failure prevents delegation. During inbound validation, the receiving HTTP gear
  maps the resolver's workload `401` to `500`.
- [ ] Both REST clients refuse plaintext by default and with `require_tls: true` before sending a request body.
- [ ] A synthetic secret is absent from every tested diagnostic channel.

**Planned acceptance for `cpt-cf-authn-resolver-fr-s2s-near-expiry-delivery` (outside v1)**

- [ ] With one second left and a 30 s margin, an ordinary miss triggers one conditional replacement. Only a
  confirmed temporary IdP outage permits fallback before expiry. Rejection, `fresh` and explicit recovery forbid it.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| AuthN plugin | Performs validation and exchange | p1 |
| Types Registry | Plugin specification and instance catalogue | p1 |
| ToolKit contract, runtime and security | Bindings, discovery, workload authentication, `SecurityContext` | p1 |
| Identity provider | Reached by plugins | p1 |

## 11. Assumptions

- Operators choose a [deployment topology](./DESIGN.md#38-deployment-topology) subject to
  [current packaging and consumer constraints](./DESIGN.md#45-known-limitations).
- Plugins run in the resolver's process.
- Breaking wire changes require coordinated deployment of the resolver and its consumers. Additive changes do not.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| A revoked bearer remains usable | Delayed revocation | Limit reuse (OIDC default 30 s). A locally validated JWT can still pass until expiry. Use short lifetimes or a plugin with online checks. |
| All remote resolver replicas become unreachable | Calls requiring remote validation fail | Deploy multiple replicas and serve eligible cached results within their reuse window |
| Replicas each issue their own S2S token | IdP rate limits under scale-out | Per-replica sharing now; a fleet-wide limit is deferred |
| A token arrives close to expiry | The next hop can reject it in transit | Configure longer token lifetimes. One conditional replacement for ordinary remote calls is pending (§5.3). |
| A consumer reaches a remote resolver over plaintext | Bearer tokens, client secrets and issued tokens exposed on the network | TLS or a mesh is a production requirement (`cpt-cf-authn-resolver-nfr-transport-security`); AuthN clients require HTTPS by default |
| Workload authentication grants access to both routes | A workload can submit tokens or test client credentials for any client ID | Keep routes internal and the remote role off by default. Per-caller authorization and limits are deferred ([#6440](https://github.com/constructorfabric/gears-rust/issues/6440), [#6441](https://github.com/constructorfabric/gears-rust/issues/6441)). |

## 13. Open Questions

- Whether a fleet-wide issuance limit at the resolver is needed before large scale-out.
- Whether in-process consumers need early S2S renewal or a minimum remaining lifetime on delivery.
- For planned near-expiry delivery, how can the client distinguish a temporary IdP outage from other causes of
  unavailability? If replacement succeeds with identical bytes or another near-expiry token, should it deliver that token or return an error?

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
