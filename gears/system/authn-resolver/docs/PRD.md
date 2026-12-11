---
description: "Product requirements for the AuthN Resolver gear: token authentication and client-credentials exchange for gears, in process and through a dedicated resolver."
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

AuthN Resolver makes authentication on the platform vendor-agnostic. Identity providers are vendor-specific, so gears
do not integrate with one directly: they call one contract, and a vendor plugin behind the resolver does the
validation. This is the AuthN half of the gear-plus-plugin model of the
[platform authorization design](../../../../docs/arch/authorization/DESIGN.md).

The gear turns a bearer token into a validated `SecurityContext` and exchanges a gear's client credentials for a service
`SecurityContext`. It selects the plugin and gives every consumer the same contract, in process or through a dedicated
resolver. A dedicated resolver lets an operator update a vendor integration without rebuilding its consumers, share
identity-provider work between them, and have one place for shared controls later (see
[Deployment Topology](./DESIGN.md#38-deployment-topology)).

### 1.2 Background / Problem Statement

Every gear that accepts a request must authenticate it, and every hop validates the bearer it received. Gears run in
one process or in many, so the same contract has to work with a resolver in the consumer's process and with a
dedicated resolver reached over the network.

A dedicated resolver makes every authentication a network call and concentrates S2S token issuance. Without reuse, the
resolver and the IdP are on the path of every request; with careless reuse, a credential outlives its expiry or its
revocation window. The gear therefore has to state exactly who may reuse a result and for how long.

Consumers must also tell "the credential was refused" from "authentication could not be performed". Treating the
second as the first locks users out during an outage; treating it as success is a security hole.

### 1.3 Goals (Business Outcomes)

- Authentication is vendor-agnostic: a vendor integrates any identity provider by writing a plugin, and no gear
  changes when the provider does.
- Consumers authenticate through one contract without knowing where the resolver runs or which provider is behind it.
- A remote resolver adds no network call to a repeated authentication within the permitted reuse window.
- A plugin can share the tokens it issues: the pods served by one resolver replica can then be served from about one
  IdP issuance per S2S credential and refresh cycle, instead of one per pod.
- No failure path yields a success, an anonymous context or a wrong "invalid token" verdict.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| IdP | Identity provider: the vendor system that issues and signs tokens. |
| `SecurityContext` | The platform's validated identity of a caller: subject, tenant, token scopes, and the bearer for downstream calls. |
| Outcome | The answer of an operation: accepted (`authenticated`, `issued`) or `rejected` with a reason. |
| Rejection | A "no" from the plugin or the IdP. Not an error. |
| Reuse window | The time a result may be served again without asking the resolver or the plugin again. |
| Safety margin | The time before a token's expiry after which a consumer stops reusing it, so that it does not expire in use. |
| Retry delay | The bounded time after a failed or rejected client-credentials exchange during which the exchange is not repeated. |
| Resolver replica | One running instance of a dedicated resolver; each replica has its own plugin caches. |
| Cache policy | The plugin's statement, per result, of whether and for how long it may be reused. |
| S2S | Service-to-service: a gear acting as itself with a token obtained from client credentials. |
| Remote AuthN role | A dedicated resolver instance that serves the contract to other processes. |
| Workload credential | The platform credential by which one process authenticates to another. |

## 2. Actors

### 2.1 Human Actors

#### Platform operator

**ID**: `cpt-cf-authn-resolver-actor-operator`

- **Role**: Deploys the resolver in process or as a dedicated instance and configures the plugin and the transport.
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

- **Role**: Validates tokens, exchanges client credentials and states the cache policy of each result.

#### Identity provider

**ID**: `cpt-cf-authn-resolver-actor-idp`

- **Role**: Issues and signs tokens; reached only by plugins.

## 3. Operational Concept & Environment

Runtime, lifecycle and integration patterns follow the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)
and the [authorization design](../../../../docs/arch/authorization/DESIGN.md).

### 3.1 Gear-Specific Environment Constraints

- The gear runs on the platform plane: its callers are gears and workloads, never end users.
- A dedicated resolver needs the service directory for discovery and workload credentials for its callers.
- The network path between a consumer and a dedicated resolver must be TLS with server certificate verification, or
  inside an explicitly trusted mesh. Refusing a plaintext endpoint is a consumer setting; the platform default is not
  changed by this gear. A production deployment therefore states which of the two protects each consumer's hop: either
  the consumer sets `require_tls`, or a mesh authenticates both peers, encrypts the hop and blocks direct access to
  the resolver's port.
- The gear and its SDK keep no persistent state; every cache is in memory and per process.

## 4. Scope

### 4.1 In Scope

- Authentication of a bearer token and exchange of client credentials through one consumer contract.
- Plugin selection and delegation.
- In-process and remote operation, including the dedicated remote AuthN role.
- Reuse of results by remote consumers and renewal of S2S tokens ahead of expiry.
- Helpers for consumers: service credentials, the bearer authenticator, a shared test double.

### 4.2 Out of Scope

- Authorization decisions: the AuthZ Resolver gear.
- Token validation logic and IdP protocols: the plugins.
- A fleet-wide bound or rate limit on token issuance.
- Online revocation checks; pushing revocation to consumers.
- Composition of several plugins in one resolver (issue #6005).
- Token exchange (RFC 8693): impersonation and delegation, so that a service can call another gear on behalf of its
  client. Planned as a follow-up (issues #5643, #5972).
- Audience zones: a token names the gears that may accept it, and a gear obtains a new token before it calls into
  another zone. Today a token is validated against the plugin's issuer and audience settings, and the same bearer is
  forwarded across every gear of a call chain. Planned in epic #6433, together with an audience in client-credentials
  requests and token exchange across zones.
- Multi-factor authentication. Deferred (issue #2600).
- An RFC 7662 introspection endpoint for external resource servers.
- A general result cache in the resolver itself, shared by all gears, so that plugin authors need not implement
  caching. Its store may be in the resolver's memory or external (for example Redis), and an external store is then
  shared by all resolver replicas as well. Deliberately deferred because of its implementation complexity: reuse is
  limited to the plugin's own cache and the consumer-side SDK cache for now.

## 5. Functional Requirements

### 5.1 Authentication operations

#### Authenticate a bearer token

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-authenticate`

The system **MUST** validate a presented bearer token and return either the authenticated identity (subject, tenant,
token scopes and, when known, the credential's expiry) together with the plugin's cache policy for that result, or a
rejection.

A plugin **MAY** return an access token in place of the presented credential, for example when the caller presents an
API key that the plugin exchanges at the IdP. The returned `SecurityContext` then carries that access token as its
bearer, and it is the token that travels further through the system; otherwise the context carries the presented token.

- **Rationale**: Every gear that accepts a request needs a validated identity.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

#### Exchange client credentials

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-client-credentials`

The system **MUST** exchange a client id and secret, with optional scopes, for a service identity and the access token the plugin issued for it,
or return a rejection. A consumer **MUST** be able to obtain a service context from a configuration section without
storing or renewing the token itself.

- **Rationale**: Gears act as themselves in background work and S2S calls.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

#### A rejection is an outcome

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-rejection-outcome`

The system **MUST** report a rejected token or rejected credentials as a successful call with a `rejected` outcome and a
reason from a fixed set, without diagnostic text. An error **MUST** mean only that the call failed. Over REST, `401` **MUST** mean only
that the calling workload failed authentication: its workload credential is missing, invalid or mixed with a user bearer.

- **Rationale**: Consumers and operators must tell bad credentials from an outage and from a misconfigured workload.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-plugin-delegation`

The system **MUST** select one plugin by the configured vendor and the lowest priority value among the registered instances
and delegate both operations to it. A plugin that does not support an operation **MUST** produce a "not implemented"
error, not a rejection.

- **Rationale**: Authentication is vendor-specific; the gear stays vendor-neutral.
- **Actors**: `cpt-cf-authn-resolver-actor-plugin-author`, `cpt-cf-authn-resolver-actor-operator`

### 5.2 Topologies

#### The same contract in process and remotely

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-local-and-remote`

The system **MUST** serve the same consumer contract to a consumer in the resolver's process and to a consumer in
another process, with equivalent identities for the same input. In process, every call **MUST** reach the plugin, which
may answer from a cache of its own.

- **Rationale**: The deployment shape must not leak into consumer code.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-operator`

#### Dedicated remote AuthN role

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-remote-role`

The system **MUST** serve the contract to other processes only from an instance explicitly configured for that role;
the role **MUST** be off by default, so that a resolver whose configuration says nothing serves in-process callers only.
Its routes **MUST** be internal and authenticated by the caller's workload credential; the token being checked is data.
A resolver embedded in another host **MUST NOT** be reachable or discoverable as a remote resolver.

- **Rationale**: A resolver embedded in an edge host must not become an authentication oracle at that edge.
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

The system **MUST** let a remote consumer reuse a result without a network call for as long as the plugin's cache policy,
the consumer's own ceiling and the credential's expiry all allow. A layer **MUST NOT** extend that window, and a result
past its expiry **MUST NOT** be delivered. Rejections and errors **MUST NOT** be stored as reusable results; the only
repetition allowed is that of a failed client-credentials exchange during its retry delay: the same rejection, or
"unavailable" for any error.

- **Rationale**: Removes the resolver from the hot path without lengthening a credential's life.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

#### Fresh validation on request

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-fresh`

The system **MUST** let a consumer require that validation is re-run, bypassing result reuse in the consumer and in the
plugin's result cache. The only exception is the retry delay after a failed or rejected client-credentials exchange,
during which the last rejection, or "unavailable" for any error, is returned. A request that asks to replace a specific token follows the
replacement rule of the S2S renewal requirement instead. The documentation **MUST** state that a fresh validation is not an online revocation check.

- **Rationale**: Sensitive operations need a verdict that reflects the plugin's current state (its signing keys, its own
  caches) rather than a reused result. A fresh check of the same bearer does not prove a recent login or a stronger
  authentication method: step-up authentication belongs to the IdP and the relying application.
- **Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`

#### Renewal of S2S tokens ahead of expiry

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-fr-s2s-refresh`

The system **MUST** renew an S2S token that a remote consumer reuses before it expires, without holding callers back,
and **MUST** let a consumer ask for a replacement of a specific token so that consumers of one resolver replica share
one replacement. A failed issuance **MUST NOT** be answered with the stored token to a caller that asked to replace it
or asked for a fresh one. While the IdP is unavailable, ordinary callers (those that asked for neither) **MUST** keep
receiving a token that is still within its reuse window, unless the consumer's cache is at its capacity limit, where
renewal and this fallback may be given up (see the DESIGN's cache limits). Renewal ahead of expiry
presumes a token that lives several times longer than the safety margin; shorter-lived tokens are served in a degraded
mode (see Risks).

- **Rationale**: S2S calls must not fail on expiry, and many pods must not each issue a token.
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

The system **MUST NOT** turn a failure into a success, an anonymous identity or a rejection of the user's credential.

- **Threshold**: With the resolver unreachable or not answering in time, a gear answers its own caller `503`, never
  `401`; zero failure paths produce an accepted outcome.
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

The system **MUST** bound the memory and the concurrent load a remote consumer spends on reuse, and concurrent identical
requests **MUST** share one call.

- **Threshold**: Limits per consuming gear, with defaults of 10 000 stored authentication results, 256
  concurrent validations and 1024 S2S cache units (stored tokens, running exchanges and retry records together). At a limit a result is served without being stored or the call is
  answered "unavailable"; a limit is never exceeded. Turning the inbound cache off (`max_ttl = 0`) turns off its sharing
  and its concurrency limit too: every call goes to the resolver.
- **Rationale**: A flood of distinct or invalid tokens must not exhaust a consumer or stampede the resolver.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Issuance economy

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-nfr-issuance-economy`

The system **MUST** let the consumer pods served by one resolver replica share a renewed S2S token, so that IdP token
issuance does not grow with the number of pods.

- **Threshold**: About one issuance per S2S credential and refresh cycle per resolver replica with a caching plugin,
  while the replacement stays current. Not a fleet-wide bound.
- **Rationale**: IdP token endpoints are rate-limited and slow.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Compatibility

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-compatibility`

The system **MUST** allow new optional data in requests and results without breaking consumers or plugins, and
**MUST** treat unknown wire values safely (an unknown outcome is an error, an unknown cache mode means no reuse).

- **Threshold**: A request or result without the optional fields, and one with an unknown value, is handled as stated
  above; the wire form of every released type is pinned by a test.
- **Rationale**: Consumers, the resolver and plugins are released separately; an additive change must not require a
  coordinated upgrade. A new request field that changes how a request is handled is not additive: it counts as a
  breaking change.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Transport security of the AuthN hop

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-nfr-transport-security`

The system **MUST** let a consumer refuse to send credentials to a resolver over a plaintext connection. A production
deployment with a remote resolver **MUST** protect every consumer's hop: with `require_tls` on the consumer, or inside a
mesh that authenticates both peers, encrypts the hop and blocks direct access to the resolver's port.

- **Threshold**: With TLS required, a plaintext endpoint is refused before any request body is sent, by the
  directory-resolving client and by the fixed-endpoint client alike.
- **Rationale**: The request body carries bearer tokens and client secrets.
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
- **Breaking Change Policy**: A new method or a changed signature is a major change; new optional fields are not.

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
- **Rejected token**: the gear answers `401` to its caller.
- **Resolver unavailable or too slow**: the gear answers `503`; it never proceeds anonymously.

### Call another service as the gear itself

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-usecase-s2s-call`

**Actor**: `cpt-cf-authn-resolver-actor-consumer-gear`

**Preconditions**:
- The gear has client credentials in its configuration.

**Main Flow**:
1. The gear asks for a service context each time it needs one.
2. The system returns a context with a valid token. For a remote consumer the token is not about to expire: it is
   renewed in the background ahead of its expiry.

**Postconditions**:
- The gear holds no token of its own.

**Alternative Flows**:
- **Credentials rejected**: the gear gets the rejection; this points to a misconfigured credential.
- **IdP unavailable**: a still valid token keeps being served; without one the gear gets "unavailable" with a retry hint.

### Recover from a downstream rejection

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-usecase-s2s-rejected-downstream`

**Actor**: `cpt-cf-authn-resolver-actor-consumer-gear`

**Preconditions**:
- A downstream service answered `401` to the bearer the gear sent on that hop.

**Main Flow**:
1. The gear asks for a replacement of the rejected token.
2. The system returns a different token.
3. If the token's subject or tenant differs from the rejected one, the gear decides whether the call still applies.
4. The gear replays the failed call once, within its original deadline.

**Postconditions**:
- The call succeeded, or its error is returned; the gear never loops.

**Alternative Flows**:
- **No different token**: the gear is told so and does not replay.

## 9. Acceptance Criteria

- [ ] Both operations give equivalent identities through the in-process and the remote binding.
- [ ] A rejected token and rejected credentials are `200 rejected` over REST; `401` appears only for a workload that failed authentication.
- [ ] A repeated remote authentication within the reuse window makes no network call; a fresh `authenticate` always reaches the plugin.
- [ ] Consumers of one resolver replica end an S2S refresh cycle with one shared replacement token.
- [ ] With the resolver stopped, a consumer reports "unavailable" and never an invalid token or an anonymous identity.
- [ ] A synthetic secret is absent from every tested diagnostic channel.
- [ ] With `require_tls` set, both REST clients refuse a plaintext resolver endpoint before sending a request body.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| AuthN plugin | Performs validation and exchange | p1 |
| Types Registry | Plugin specification and instance catalogue | p1 |
| ToolKit contract, runtime and security | Bindings, discovery, workload authentication, `SecurityContext` | p1 |
| Identity provider | Reached by plugins | p1 |

## 11. Assumptions

- The main production topology is one dedicated resolver, possibly replicated, serving many consumer pods.
- The network path between a consumer and a dedicated resolver is TLS-protected or inside a trusted mesh.
- Plugins run in the resolver's process.
- A breaking change of the wire contract is deployed to the resolver and its consumers together; mixed versions across
  such a change are not supported. Additive changes need no coordination.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| A revoked token keeps being accepted | Delayed effect of revocation | Reuse adds at most the plugin's window (30 s by default for OIDC); revocation before expiry depends on the IdP and the plugin (short-lived tokens, a plugin that checks online); both windows are documented |
| The dedicated resolver becomes a single point of failure | Authentication unavailable platform-wide | Replicas; reuse in consumers; fail closed with a retry hint |
| Replicas each issue their own S2S token | IdP rate limits under scale-out | Per-replica sharing now; a fleet-wide limit is deferred |
| Tokens that live little longer than the safety margin | A resolver call on every S2S call | Documented degraded mode; configure longer-lived S2S tokens |
| A consumer reaches a remote resolver over plaintext | Bearer tokens, client secrets and issued tokens exposed on the network | TLS or a mesh is a production requirement (`cpt-cf-authn-resolver-nfr-transport-security`); `require_tls` refuses a plaintext endpoint; the platform default stays permissive |
| Callers of the remote routes are authenticated, not authorized | Any workload with a valid workload credential can check arbitrary tokens and test client credentials against the IdP; the plugin answers `invalid_client` precisely and does not slow down repeated attempts | The remote role is off by default and its routes are internal. Authorization per calling workload (which routes, which client ids) and limits per caller are deferred (DESIGN §4.6) |

## 13. Open Questions

- Whether a fleet-wide issuance limit at the resolver is needed before large scale-out.
- Whether in-process consumers need an SDK cache once per-dependency client options exist (issue #6106). Until then
  the limits of the consumer-side cache cannot be changed through gear configuration.

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
