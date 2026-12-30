---
description: "Product requirements for the Identity Resolver gear: the records of users that one viewer may see, and whether a user belongs to a tenant."
---

# PRD — Identity Resolver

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
  - [5.1 What a viewer sees](#51-what-a-viewer-sees)
  - [5.2 Providers and topologies](#52-providers-and-topologies)
  - [5.3 Developer support](#53-developer-support)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Show who made a change](#show-who-made-a-change)
  - [Ask whether a user belongs to a tenant](#ask-whether-a-user-belongs-to-a-tenant)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

The Identity Resolver gives information about users, and nothing else. It answers two questions for one viewer:

- Who are the users with these ids? The answer has the records with their names, as far as this viewer may see them.
- Does this user belong to this tenant? The answer is a yes or a no, without a record.

The information comes from a plugin, so a deployment can keep its users anywhere. The questions and the answers are
the same in one process and over the network.

### 1.2 Background / Problem Statement

Records of the platform often have the id of a user in them, for example of the one who made a change. A person who
reads such a record wants a name.

A service that is about to store a reference to a user, for example an owner, an assignee or the recipient of a role,
wants to know that this user belongs to the tenant. It does not need the names for that.

Platforms keep users in different places: in a database of their own, or at the identity provider of a company. A
service that reads one of these places directly works only with that one. If each service has
its own reader, the services also differ in what they do when a read fails. "No such user" and "the user is not
known now" can then look the same.

A name is data of somebody else. So the answer depends on who looks: the place that owns the users knows what each
viewer may see, and each service would have to repeat its rules.

### 1.3 Goals (Business Outcomes)

- A vendor connects its own users with one plugin. No consumer changes.
- A consumer and the provider can run together or apart. Only the configuration changes.
- A failure never looks like data: not like "no such user" and not like "not in the tenant".
- An answer has the state of the provider at the moment of the call.
- A record that the viewer may not see is not in the answer.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Tenant | A customer or an organization on the platform. Its data is apart from the data of others. |
| User | A person with an identity in one home tenant. The same id in another tenant is another user. |
| Service account | An identity of a program. It is no user. |
| Provider | The system that owns the users. A plugin connects it. |
| Authority | The part of the provider whose answer about a user is final. It is not a copy and not a cache. |
| Vendor | Who makes a plugin. The operator names the vendor, and the system takes its plugin. |
| Viewer | The user or service that looks at records. |
| Bearer | The token of a user in a request. |
| Credential of the viewer | What the provider accepts as the identity of the viewer. Over REST it is the bearer. |
| Tenant plane | Calls for a user, with the token of that user. |
| Workload credential | The credential by which one process of the platform authenticates to another. It names no user. |
| Service directory | Where the platform keeps the addresses of its running services. |
| Types registry | The gear where each plugin publishes that it exists, with its vendor and priority. |
| Hidden | There, and not visible for this viewer. |
| Nil id | The id that has only zeros. It names nothing. |

## 2. Actors

### 2.1 Human Actors

#### Platform operator

**ID**: `cpt-cf-identity-resolver-actor-operator`

- **Role**: Chooses the plugin and where the resolver runs, and switches remote access on.
- **Needs**: Signals when the choice cannot work and when the provider fails. A wrong choice does not stop the other
  gears of the process.

#### Plugin author

**ID**: `cpt-cf-identity-resolver-actor-plugin-author`

- **Role**: Connects the users of a vendor.
- **Needs**: A small contract, and a test suite that says when the plugin keeps it.

#### Viewer

**ID**: `cpt-cf-identity-resolver-actor-viewer`

- **Role**: Looks at records that have ids of users in them.
- **Needs**: Names in place of ids, for the users whom they may see.

### 2.2 System Actors

#### Showing gear

**ID**: `cpt-cf-identity-resolver-actor-showing-gear`

- **Role**: Shows its own records, with the ids of users in them. It asks for the names, for the viewer of the page.

#### Referring gear

**ID**: `cpt-cf-identity-resolver-actor-referring-gear`

- **Role**: Stores a reference to a user in its own records, for example an owner, an assignee or the recipient of a
  role. Before it stores one, it asks whether the user belongs to the tenant, for the viewer who names the user.

#### Identity plugin

**ID**: `cpt-cf-identity-resolver-actor-plugin`

- **Role**: Reads users from the provider, and applies the permissions of the provider to the viewer.

## 3. Operational Concept & Environment

Runtime, lifecycle and integration follow the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md).

### 3.1 Gear-Specific Environment Constraints

- The contract is on the tenant plane. A gear asks with the context of the viewer.
- A plugin runs in the process of the resolver. The resolver runs where the plugin can read its provider.
- A remote resolver needs the service directory or a configured endpoint, and its host needs a check of user
  tokens.
- The gear keeps no state other than the id of the plugin that it selected.

## 4. Scope

### 4.1 In Scope

- The records of users by tenant and id, for a viewer.
- Whether a user belongs to a tenant.
- Selection of a plugin by vendor.
- The same contract in process and over an internal REST surface.
- A static plugin for development and tests, a mock and a conformance suite.

### 4.2 Out of Scope

- **What a consumer does with an answer.** The contract gives information.
- **User groups.** They are not part of this gear.
- **Service accounts.** There is no record of them here.
- **Search and lists** of users.
- **A cache** in the SDK or in the gear.
- **A binary of its own** for the resolver.
- **Management** of users. It stays with the provider.
- **A plugin for a particular provider.** It belongs to the gear or the product that owns the users.

## 5. Functional Requirements

### 5.1 What a viewer sees

#### Records by tenant and id

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-viewer-records`

The system **MUST** give the users of one tenant for a list of 1 to 100 different ids. A user can have a username,
a first name, a last name, a display name and an e-mail address, each one only if the provider has it. The system
**MUST NOT** make one up from another. Only the provider can form its display name from the first and the last
name.

- **Rationale**: A record with an id in place of a name does not help a person who reads it.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-viewer`

#### Only what the viewer may see

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-viewer-scope`

The provider **MUST** decide for each record whether the viewer may see it. The tenant of the viewer alone does
not decide it: two viewers of one tenant can see different records, and what one of them gets **MUST NOT** change
the answer for the other. There is one exception: a provider that has no finer rule than the tenant. The documentation
of its plugin **MUST** say so. The system **MUST** pass the identity of the viewer on without a change, and **MUST**
refuse a call without a viewer. A record that is missing and one that is hidden **MUST** give the same answer. A
viewer who may not use an operation at all **MUST** get "permission denied", with the same answer for every
record. An unknown tenant and one that the viewer may not read **MUST** give the same refusal.

If the provider does not accept the credential of the viewer, the answer **MUST** be "unauthenticated". An expired
sign-in is then not the same as a defect.

`cpt-cf-identity-resolver-fr-user-in-tenant` is an exception from "missing and hidden give the same answer".

- **Rationale**: A name, an address, and also that a user exists, are data of a person.
- **Actors**: `cpt-cf-identity-resolver-actor-viewer`, `cpt-cf-identity-resolver-actor-plugin`

#### The tenant is always given

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-given-tenant`

A request **MUST** name the tenant: the home tenant of the users. The system **MUST NOT** look in another tenant,
and **MUST NOT** take a tenant from the viewer, from a resource or from an id.

- **Rationale**: The same user id in another tenant is another person. A guess gives a wrong name.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-plugin`

#### A failed part is an error

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-complete-lookup`

If the provider fails for a part of the ids, the whole call **MUST** be an error.

- **Rationale**: Otherwise a failure looks like a user who is not there.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-plugin`

#### Whether a user belongs to a tenant

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-user-in-tenant`

The system **MUST** say whether a user belongs to a tenant now, from the authority of the provider. "No"
**MUST** mean that the authority says so. A denial, a timeout and a provider that cannot check **MUST** be
errors.

This answer says whether a person exists, also one whose record the viewer may not see. So it **MUST** need a
permission of its own. Without it the answer **MUST** be "permission denied", before the provider looks for
the user.

- **Rationale**: A gear that is about to store a reference to a user wants to know that the user belongs to the tenant.
  It does not need the profile for that. A record that is left out does not say that the user is not there: it can
  be hidden. So this question needs an answer of its own.
- **Actors**: `cpt-cf-identity-resolver-actor-referring-gear`, `cpt-cf-identity-resolver-actor-plugin`

#### The current state

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-current-state`

An answer **MUST** be read from the provider for each call. The system **MUST NOT** answer from a stored answer.

- **Rationale**: Names and permissions change at any time. A stored answer looks like a current one, and nobody
  could tell from it how old it is.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-plugin`

### 5.2 Providers and topologies

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-plugin-delegation`

The system **MUST** ask one plugin: the one of the configured vendor with the lowest priority value among the
plugins of its process. It **MUST NOT** select before all plugins of the process are there. Until then, and without
such a plugin, each call **MUST** fail with "unavailable". The system **MUST NOT** ask a second provider when the
first one fails.

- **Rationale**: Users are specific to a vendor. The gear stays neutral.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-plugin-author`

#### Checked answers

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-checked-answers`

The system **MUST** refuse an answer of a plugin with a record of another tenant, with one that nobody asked for,
or with one that is there twice. It **MUST NOT** repair an answer.

- **Rationale**: An answer that breaks one rule of the contract says nothing about the others.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin`

#### The same contract in process and remotely

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-local-and-remote`

The system **MUST** offer one contract to consumers in the process of the resolver and to consumers in
other processes, with the same answers and the same categories for the errors of the resolver. The network adds one
category: a remote resolver that does not answer within the timeout of the client.

- **Rationale**: Where the provider runs must not be visible in the code of a consumer.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-operator`

#### Remote role

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-remote-role`

The system **MUST** be able to serve the contract to other processes. The setting for it **MUST** be off by
default. Without it there **MUST** be no route, and the resolver **MUST NOT** be listed in the service directory.

The gear **MUST NOT** wait for another service in its start-up, and its start-up **MUST NOT** depend on the plugin.
The plugin **MUST** be selected with the first call. While there is no plugin of the vendor, or the types registry is
unavailable, each call **MUST** fail with "unavailable".

Each request **MUST** carry the token of the viewer, and a workload credential **MUST NOT** stand in for it.

A process with the gear **MUST** be able to take the contract from a resolver in another process, in place of a
plugin of its own. It **MUST NOT** serve the contract to other processes then.

- **Rationale**: A resolver for the gears of one process must not be open to others by accident. The gear must not
  hold the other gears of its process back, also not with a wrong vendor or without the types registry. So a listed
  resolver can be without a plugin, and then it answers "unavailable". A consumer often runs in another process than
  the provider.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-showing-gear`,
  `cpt-cf-identity-resolver-actor-referring-gear`

### 5.3 Developer support

#### Static plugin

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-fr-static-plugin`

The system **MUST** have a plugin that takes users with their names from the configuration. It **MUST** refuse a
missing list of users, a user that is there twice and a nil id at start-up. It **MUST** be able to hide a user from
everyone or from some viewers, and to name who may verify users. By default nobody may. A message about a wrong
user or verifier **MUST NOT** show the value.

- **Rationale**: Development and tests need users without a provider.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin-author`

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-fr-test-support`

The SDK **MUST** have a mock of the contract for consumers and a conformance suite for plugins, both absent from
production builds.

- **Rationale**: Every plugin must mean the same with the same answer.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin-author`

## 6. Non-Functional Requirements

Project-wide baselines are in the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)
and the [security guidelines](../../../../docs/security/SECURITY.md). The requirements below are
specific to this gear.

### 6.1 Gear-Specific NFRs

#### Complete or an error

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-complete-or-error`

An answer **MUST** be complete. Every failure of the provider, of the plugin selection or of the network
**MUST** reach the caller as an error.

- **Threshold**: No tested failure gives a missing record or "not in the tenant": no resolver, no route, a proxy
  page, a part of an answer, a wrong token, a timeout, an unreadable body.
- **Rationale**: "There is nobody" and "it is not known" are different facts. Whoever gets the first in place of the
  second cannot see the difference.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### A plugin cannot hold a caller

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-bounded-plugin`

A call of a plugin **MUST** end within a time limit that the operator can set. A plugin that is too slow
**MUST** be "unavailable" for the caller. A panic of a plugin **MUST** be an error of that call only. The
limit works only while the plugin waits: a plugin that blocks its thread without an `await` holds the caller
until it is done.

- **Threshold**: The default limit is 5 seconds. A plugin that never answers ends each call at the limit,
  and the call after a panic gets its answer.
- **Rationale**: The caller waits behind each call, and often a person waits behind the caller.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Data of persons stays out of logs

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-privacy`

The system **MUST NOT** put the id of a user, a name or an e-mail address into a URL, a log line, a metric
or the text of an error. It **MUST NOT** pass on the text of a plugin or of a remote peer.

- **Threshold**: A marker in the id, in each name and in the text of a failing peer is in no captured log
  line of the system and in no error.
- **Rationale**: URLs and logs are kept longer and read by more people than the answers.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Protected transport

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-transport`

A remote call **MUST** carry the token of the viewer. The host of the resolver **MUST** refuse every other caller.
The REST clients **MUST** refuse a plain text endpoint unless the deployment allows it, **MUST NOT** follow a
redirect, and **MUST NOT** send a call without the token of the viewer.

- **Threshold**: A call without a token, with a wrong one or with only a workload credential gets `401` and does
  not reach the plugin. The only exception is a host without a check of user tokens, for development
  ([DESIGN 4.2](./DESIGN.md#42-plane-and-trust)). A redirect is an error, and nothing is sent to its target. A
  client without the token of a viewer gives an error, and nothing leaves the process.
- **Rationale**: The answers say who is who.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Observable calls

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-nfr-observability`

The resolver **MUST** count its calls by operation and outcome and measure their duration. Labels
**MUST** come from closed sets. Repeated warnings **MUST** be limited.

- **Threshold**: At most one warning of each kind in 10 seconds.
- **Rationale**: The resolver can be on the path of many requests, and a failing provider repeats with each of them.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### Compatibility

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-compatibility`

New data **MUST** be possible in requests and responses without a break of consumers or plugins. A
resolver **MUST** refuse a request with an input that it does not know. A new field of a response
**MUST NOT** change the meaning of the fields that are there. A new input **MUST** be optional and absent
from a request that does not use it, and a plugin **MUST** be able to say that it does not support it.

- **Threshold**: Tests pin the JSON form of each type. An unknown field in a response is ignored, and in a
  request it is refused.
- **Rationale**: Plugins and services are released apart from the resolver.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

### 6.2 NFR Exclusions

- Persistence, backup and migration: the gear stores nothing.
- Latency: the resolver adds no work of its own that depends on the size of the provider. The provider
  sets the time of a call, and each plugin states its own. A number for a whole call needs the first consumer, see
  [Open Questions](#13-open-questions).

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Consumer contract

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-consumer-api`

- **Type**: Rust trait `IdentityResolverApi` (contract version `v1`), with `IdentityResolverApiExt` for one user
- **Stability**: unstable
- **Description**: What a viewer sees: `get_users` and `is_user_in_tenant`.
- **Breaking Change Policy**: A new method, a changed signature or a changed meaning is a new major
  version. A new optional field is not.

#### Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-plugin-backend`

- **Type**: Rust trait `IdentityResolverPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The same two operations, implemented by a plugin.
- **Breaking Change Policy**: As the consumer contract.

#### Internal REST API

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-rest`

- **Type**: REST API, internal visibility, base path `/identity-resolver/v1`
- **Stability**: unstable
- **Description**: The consumer contract for other processes, off by default.
- **Breaking Change Policy**: The path has the major version.

### 7.2 External Integration Contracts

#### Plugin specification

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-contract-plugin-spec`

- **Direction**: required from client
- **Protocol/Format**: GTS type `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~`
  with vendor and priority
- **Compatibility**: Instances are selected by vendor. The type evolves by GTS minor versions.

## 8. Use Cases

### Show who made a change

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-usecase-show-actor`

**Actor**: `cpt-cf-identity-resolver-actor-showing-gear`

**Preconditions**:
- The gear has a page of records for the viewer. Each has the id of a user and the home tenant of that user.

**Main Flow**:
1. The gear asks for the users of the page, one call for each tenant and for at most 100 different ids, with the
   context of the viewer. For a single record it asks for one user.
2. The plugin leaves out whom the viewer may not see.
3. The gear gets the records with the names.

**Postconditions**:
- The viewer sees the names of the users whom they may see, and no sign of the others.

**Alternative Flows**:
- **A user is missing or hidden**: there is no record of them in the answer. The gear cannot tell which of the two
  it is.
- **Anything fails**: the gear gets an error. The names are not known.

### Ask whether a user belongs to a tenant

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-usecase-verify-user`

**Actor**: `cpt-cf-identity-resolver-actor-referring-gear`

**Preconditions**:
- The gear is about to store a reference to a user: it has a tenant and the id of a user, from a request of the
  viewer.
- The viewer has the permission of the provider to verify users of this tenant.

**Main Flow**:
1. The gear asks whether the user belongs to the tenant, with the context of the viewer.
2. The plugin checks the permission of the viewer. Then it asks the authority of its provider.
3. The gear gets "yes" or "no". The answer has no record and no name.

**Postconditions**:
- The gear knows whether the user belongs to the tenant now. What it does with the answer is its own matter.

**Alternative Flows**:
- **The viewer has no permission**: the gear gets "permission denied". The refusal is the same for a user who is
  there and for one who is not.
- **Anything fails**: the gear gets an error. It is not known whether the user is there.

## 9. Acceptance Criteria

- [ ] The static plugin and the mock pass the conformance suite.
- [ ] A lookup with 100 different ids arrives in process and over REST. One with 101 is an error in both.
- [ ] After the provider changes a name, the next answer has the new one.
- [ ] A plugin that hangs or panics gives an error for that call. The call after a panic gets its answer.
- [ ] A call during the start-up of the process does not decide which plugin is used.
- [ ] A REST request with an unknown field is refused.
- [ ] In process and over REST the answers and the categories of the errors of the resolver are the same.
- [ ] A remote answer with another status than `200` is an error, whatever its body says.
- [ ] Without the token of a viewer no call leaves the process.
- [ ] A missing route, a proxy page, a redirect, a wrong token, a timeout and an unreadable body are errors.
- [ ] With the setting off there is no route and no entry in the service directory.
- [ ] With the setting on, the gear asks no other service in its start-up. The first call selects the plugin.
- [ ] With a wrong vendor the start-up succeeds, and each call is "unavailable". A warning has the reason.
- [ ] No captured log line has the id of a user, a name or text of a plugin or peer.
- [ ] A hidden and a missing user give the same answer in process and over REST, byte for byte.
- [ ] Two viewers of one tenant each get what they may see, whoever asks first.
- [ ] The conformance suite finds a plugin that looks only at the tenant of the viewer when it checks a lookup.
- [ ] A plugin whose provider has one permission for all users of a tenant can pass the conformance suite. Then a
  viewer with it sees each of them. So can a plugin whose provider lets every subject of a tenant look up its users.
  The documentation of the plugin says it.
- [ ] A process with the gear and without a plugin gives its gears the answers of a resolver in another process.
- [ ] An answer with a record of another tenant, with one that nobody asked for or with one that is there twice
  is an error.
- [ ] A provider that fails for one of the ids fails the whole call.
- [ ] A viewer without the permission to verify gets the same refusal for a user who is there and for one who
  is not.
- [ ] A workload credential does not open the routes.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| Identity plugin | Gives the answers | p1 |
| Types Registry | Lists the instances of the plugins | p1 |
| Tenant Resolver SDK | The type `TenantId` | p1 |
| ToolKit contract, runtime and security | Bindings, discovery, the context of the viewer | p1 |

## 11. Assumptions

- The caller knows the home tenant of each user. The system cannot check it: with another tenant the answer is a
  refusal, has no record, or has the record of another person with the same id.
- All resolvers of a deployment have plugins that read the same users.
- A plugin ends the work that it has started when its call is dropped.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| The provider or a remote resolver is down | No name is known until it is back | Several replicas, or a resolver in the process of the consumer with a plugin that reads the database ([DESIGN 3.8](./DESIGN.md#38-deployment-topology)) |
| A plugin checks the viewer wrongly, or not at all | A viewer learns names that they may not see | The conformance suite asks as several viewers. The owner of the plugin owns this risk ([ADR-0002](./ADR/0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md)) |
| On a host with an API gateway every user with a valid token can call the routes | They learn what the plugin shows this viewer, and nothing more. They can ask often | Off by default, and not needed for the gears of the same process. The plugin checks every record ([DESIGN 4.2](./DESIGN.md#42-plane-and-trust)) |
| Somebody takes a name for an id | Two users can have the same name, and a name can change | The contract says so. Each record has the id |
| Two resolvers read different providers | The same question has two answers | One vendor for all resolvers of a deployment. Nothing checks it |

## 13. Open Questions

- How many lookups per second does the first consumer make, and how long may one take? No gear of this repository
  calls the contract yet, so this document has no number ([DESIGN 4.1](./DESIGN.md#41-no-cache) has what is known).

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
