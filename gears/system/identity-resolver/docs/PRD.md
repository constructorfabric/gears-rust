---
description: "Product requirements for the Identity Resolver gear: complete facts about users and user groups for services of the platform, and the records of users and groups that one viewer may see."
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
  - [5.1 Complete facts](#51-complete-facts)
  - [5.2 Providers and topologies](#52-providers-and-topologies)
  - [5.3 Developer support](#53-developer-support)
  - [5.4 What a viewer sees](#54-what-a-viewer-sees)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Read facts about a user or a group](#read-facts-about-a-user-or-a-group)
  - [Show who made a change](#show-who-made-a-change)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

The Identity Resolver gives information about users and user groups, and nothing else. It has two contracts:

- **Complete facts**, for services of the platform: which groups a user is in, and the state of a group. They
  are not filtered.
- **What a viewer sees**, for whoever shows records to a person: users and groups with their names, as far as
  this viewer may see them.

The information comes from a plugin, so a deployment can keep its users and groups anywhere. The questions and
the answers are the same in one process and over the network.

### 1.2 Background / Problem Statement

Platforms keep users and groups in different places: in a database of their own, in a directory of the company,
or at an identity provider. A service that reads one of these places directly works only with that one. If each
service has its own reader, the services also differ in what they do when a read fails. "No groups" and "the
groups are not known" can then look the same.

The services need the same data in two ways:

- Some need all of it, whoever asks. An example is a service that checks access. It asks for all groups of a user,
  also for one that the user cannot see.
- Others show data to a person. Records often have the id of a user in them, for example of the one who made a
  change, and a person wants to read a name. The name is data of somebody else. So the answer depends on who
  looks.

One answer cannot serve both. The first one would show too much to the person, and the second one would silently
miss something for the service.

### 1.3 Goals (Business Outcomes)

- A vendor connects its own users and groups with one plugin. No consumer changes.
- A consumer and the provider can run together or apart. Only the configuration changes.
- A failure never looks like data: not like "no groups", "no such group" or "no such user".
- An answer has the state of the provider at the moment of the call.
- A record that the viewer may not see is not in the answer.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Tenant | A customer or an organization on the platform. Its data is apart from the data of others. |
| User | A person with an identity in one home tenant. The same id in another tenant is another user. |
| Service account | An identity of a program. It is no user and is in no user group. |
| User group | A set of users of one tenant. |
| Direct group | A group that has the user as a member itself, and not only a child group of it. |
| Role | A named set of permissions. Some providers can give one to a group. |
| Role-assignable group | A group that its provider has marked as one for roles. Not every provider has such a mark. The documentation of the plugin says what the mark means at its provider. |
| Provider | The system that owns users and groups. A plugin connects it. |
| Vendor | Who makes a plugin. The operator names the vendor, and the system takes its plugin. |
| Workload credential | The credential by which one process of the platform authenticates to another. |
| Platform plane | Calls between services of the platform, with a workload credential. |
| Tenant plane | Calls for a user, with the token of that user. |
| Viewer | The user or service that looks at records. |
| Service directory | Where the platform keeps the addresses of its running services. |
| Types registry | The gear where each plugin publishes that it exists, with its vendor and priority. |
| Hidden | There, and not visible for this viewer. |
| Nil id | The id that has only zeros. It names nothing. |

## 2. Actors

### 2.1 Human Actors

#### Platform operator

**ID**: `cpt-cf-identity-resolver-actor-operator`

- **Role**: Chooses the plugin and where the resolver runs, and switches remote access on.
- **Needs**: A start-up that fails when the choice cannot work, and signals when the provider fails.

#### Plugin author

**ID**: `cpt-cf-identity-resolver-actor-plugin-author`

- **Role**: Connects the users and groups of a vendor.
- **Needs**: A small contract, and a test suite that says when the plugin keeps it.

#### Viewer

**ID**: `cpt-cf-identity-resolver-actor-viewer`

- **Role**: Looks at records that have ids of users and groups in them.
- **Needs**: Names in place of ids, for the users and groups that they may see.

### 2.2 System Actors

#### Platform service

**ID**: `cpt-cf-identity-resolver-actor-platform-service`

- **Role**: A service of the platform that needs complete facts about users and groups. An example is a service
  that checks access.

#### Showing gear

**ID**: `cpt-cf-identity-resolver-actor-showing-gear`

- **Role**: Shows its own records, with the ids of users or groups in them. It asks for the names, for the
  viewer of the page.

#### Identity plugin

**ID**: `cpt-cf-identity-resolver-actor-plugin`

- **Role**: Reads users and groups from the provider. For a viewer it also applies the permissions of the
  provider.

## 3. Operational Concept & Environment

Runtime, lifecycle and integration follow the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md).

### 3.1 Gear-Specific Environment Constraints

- The complete facts are on the platform plane. Their callers are gears and never end users.
- What a viewer sees is on the tenant plane. A gear asks with the context of the viewer.
- A plugin runs in the process of the resolver. The resolver runs where the plugin can read its
  provider.
- A remote resolver needs the service directory or a configured endpoint. To serve complete facts, its host needs a
  check of workload credentials. To serve what a viewer sees, it needs a check of user tokens.
- The gear keeps no state other than the ids of the plugins that it selected.

## 4. Scope

### 4.1 In Scope

- The ids of the direct groups of a user.
- The state of a group, and whether its provider has marked it as role-assignable.
- The records of users and groups by tenant and id, for a viewer, and whether a user belongs to a tenant.
- Selection of a plugin by vendor.
- The same contracts in process and over an internal REST surface.
- A static plugin for development and tests, a mock and a conformance suite.

### 4.2 Out of Scope

- **What a consumer does with an answer.** The contracts say what is known. They have no rules about access.
- **Service accounts.** They are in no user group, and there is no record of them here.
- **Inheritance through nested groups.** An answer has the direct groups only ([5.1](#51-complete-facts)).
- **Search and lists** of users or groups, also the members of a group.
- **A cache** in the SDK or in the gear.
- **A binary of its own** for the resolver.
- **Management** of users and groups. It stays with the provider.
- **A plugin for a particular provider.** It belongs to the gear or the product that owns the users and groups.

## 5. Functional Requirements

### 5.1 Complete facts

#### The direct groups of a user

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-direct-groups`

The system **MUST** return the ids of all groups that a user is a direct member of in their home tenant, each id
once, up to 10 000 ids. A user in more groups **MUST** be an error. A user whom the provider does not know **MUST**
have an empty set. The answer **MUST** include a group whose deletion has begun, until the group is gone. A nil id
**MUST** be an error: an anonymous identity has nil ids, and that is not a user without groups.

- **Rationale**: A set that can miss something without saying so is no fact. The maximum keeps an answer small
  enough for one response.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`

#### Only the direct groups, also of nested groups

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-direct-only`

A provider can nest groups. The answer **MUST** then still have only the groups that have the user as a member
themselves. A plugin **MUST NOT** add a group only because it is the parent of another one. A parent group that has
the user as a member itself is a direct group, and it **MUST** be in the answer.

- **Rationale**: Providers nest groups in different ways, and many do not nest them at all. A direct membership
  means the same everywhere. With parents in the set nobody could tell from it who is a member of what.
- **Limit**: The answer does not say that groups are nested. Inheritance would be other data. It needs a new version
  of the contract, because the meaning of the set changes.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`, `cpt-cf-identity-resolver-actor-plugin-author`

#### One id for one group

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-unique-group-id`

The id of a group **MUST** be unique in the whole deployment, over all tenants. A plugin whose provider does not
guarantee this **MUST** map its groups to unique ids.

- **Rationale**: The answer names a group by its id alone. If a group of another tenant had the same id, nobody
  could tell which of the two is meant.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin-author`

#### The state of a group

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-group-state`

The system **MUST** say for a tenant and the id of a group which state the group has at the moment of the call:

- *absent*: the tenant has no group with this id. A group of another tenant is absent too, and so is every group of a
  tenant that the provider does not know;
- *active*: the group exists;
- *deleting*: its deletion has begun and is not over. Its members are still members. A provider that deletes a group
  at once never has this state.

It **MUST** also say whether the provider has marked the group as role-assignable. "No" **MUST** mean that it has
not, or that it has no such mark. This does not depend on the state. For an absent group it **MUST** be "no".
"Absent" **MUST** be a value of the answer and not an error. A nil id **MUST** be an error.

- **Rationale**: The deletion of a group can take time, and "is there" and "is going" are different facts. A group
  that is not there must not look like a service that is not there.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`

#### The current state

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-current-state`

An answer **MUST** be read from the provider for each call. The system **MUST NOT** answer from a stored answer.

- **Rationale**: Memberships change at any time. A stored answer looks like a current one, and nobody could tell
  from it how old it is.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`, `cpt-cf-identity-resolver-actor-plugin`

#### A complete fact does not depend on the caller

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-caller-independent`

A complete fact **MUST** be the same for every caller. The system **MUST NOT** offer it on a tenant-facing route.

- **Rationale**: The answer is not filtered. It has groups that the user, or another person, may not see.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`

### 5.2 Providers and topologies

#### Delegate to a selected plugin

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-plugin-delegation`

The system **MUST** ask one plugin: the one of the configured vendor with the lowest priority value among the
plugins of its process. It **MUST NOT** select before all plugins of the process are there. Until then, and without
such a plugin, each call **MUST** fail with "unavailable". The system **MUST NOT** ask a second provider when the
first one fails.

- **Rationale**: Users and groups are specific to a vendor. The gear stays neutral.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-plugin-author`

#### Checked answers

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-checked-answers`

The system **MUST** refuse an answer of a plugin with more than the maximum of ids, with a nil id, with a repeated
id, or with an absent group that is role-assignable. For a viewer it **MUST** refuse an answer with a record of
another tenant, with one that nobody asked for, or with one that is there twice. It **MUST NOT** repair an answer.

- **Rationale**: An answer that breaks one rule of the contract says nothing about the others.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin`

#### The same contract in process and remotely

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-local-and-remote`

The system **MUST** offer one contract to consumers in the process of the resolver and to consumers in
other processes, with the same answers and the same categories of errors.

- **Rationale**: Where the provider runs must not be visible in the code of a consumer.
- **Actors**: `cpt-cf-identity-resolver-actor-platform-service`, `cpt-cf-identity-resolver-actor-showing-gear`,
  `cpt-cf-identity-resolver-actor-operator`

#### Remote role

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-remote-role`

The system **MUST** be able to serve each of the two contracts to other processes without the other one. Each
**MUST** have a setting of its own, off by default. A contract that is not served **MUST NOT** have a route. The
resolver **MUST** be listed in the service directory only when it serves at least one contract.

For each contract that it serves the resolver **MUST** select the plugin before it serves and before it is listed,
and **MUST** fail its start-up when there is no usable plugin. It **MUST NOT** need a plugin for the other contract.
A remote call of a contract that the resolver does not serve **MUST** be an error, and never an empty answer.

- **Rationale**: A resolver for the gears of one process must not be open to others by accident, and a listed
  resolver must have a plugin for each contract that it serves. A service can have names and no memberships, or the
  other way round.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`

### 5.3 Developer support

#### Static plugin

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-fr-static-plugin`

The system **MUST** have a plugin that takes users and groups with their names from the configuration. It
**MUST** refuse a missing list of users or groups, a repeated id and a nil id at start-up. It **MUST** be
able to hide a user and a group from everyone or from some viewers, and to name who may verify users. By default
nobody may. A message about a wrong user, group or verifier **MUST NOT** show the value.

- **Rationale**: Development and tests need groups without a provider.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin-author`

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-identity-resolver-fr-test-support`

The SDK **MUST** have a mock of each contract for consumers and a conformance suite for the plugins of each,
all absent from production builds.

- **Rationale**: Every plugin must mean the same with the same answer.
- **Actors**: `cpt-cf-identity-resolver-actor-plugin-author`

### 5.4 What a viewer sees

#### Records by tenant and id

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-viewer-records`

The system **MUST** give the users, or the groups, of one tenant for a list of 1 to 100 different ids. A
user can have a username, a first name, a last name, a display name and an e-mail address, each one only if
the provider has it. The system **MUST NOT** make one up from another. Only the provider can form its display name
from the first and the last name. A group has a name.

- **Rationale**: A record with an id in place of a name does not help a person who reads it.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-viewer`

#### Only what the viewer may see

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-viewer-scope`

The provider **MUST** decide for each record whether the viewer may see it. The tenant of the viewer alone does
not decide it: two viewers of one tenant can see different records, and what one of them gets **MUST NOT** change
the answer for the other. The system **MUST** pass the identity of the viewer on without a change, and **MUST**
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

A request **MUST** name the tenant: the home tenant of the users, or the owner of the groups. The system
**MUST NOT** look in another tenant, and **MUST NOT** take a tenant from the viewer, from a resource or from an
id.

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

- **Rationale**: A record that is left out does not say that the user is not there: it can be hidden. So this
  question needs an answer of its own.
- **Actors**: `cpt-cf-identity-resolver-actor-showing-gear`, `cpt-cf-identity-resolver-actor-plugin`

#### A plugin of its own

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-directory-plugin`

The system **MUST** select the plugin for this contract apart from the one for the complete facts, with the rules of
`cpt-cf-identity-resolver-fr-plugin-delegation`. By default it is the plugin of the same vendor, and the
operator **MUST** be able to choose another vendor. Each contract **MUST** work without a plugin for the
other one.

- **Rationale**: A source can have one of the two and not the other. A copy of the memberships, for example, has no
  names and no permissions.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-plugin-author`

#### Records for other processes

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-fr-directory-remote`

The system **MUST** be able to serve this contract to other processes, by the rules of
`cpt-cf-identity-resolver-fr-remote-role`. Each request **MUST** carry the token of the viewer, and a workload
credential **MUST NOT** stand in for it.

A process with a resolver for the complete facts **MUST** be able to take this contract from a resolver in another
process.

- **Rationale**: Whoever shows records often runs in another process than the provider. An operator who serves the
  complete facts must not open the records of persons by accident.
- **Actors**: `cpt-cf-identity-resolver-actor-operator`, `cpt-cf-identity-resolver-actor-showing-gear`

## 6. Non-Functional Requirements

Project-wide baselines are in the [architecture manifest](../../../../docs/ARCHITECTURE_MANIFEST.md)
and the [security guidelines](../../../../docs/security/SECURITY.md). The requirements below are
specific to this gear.

### 6.1 Gear-Specific NFRs

#### Complete or an error

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-complete-or-error`

An answer **MUST** be complete. Every failure of the provider, of the plugin selection or of the network
**MUST** reach the caller as an error.

- **Threshold**: No tested failure gives an empty set, an absent group or a missing record: no resolver, no route, a
  proxy page, a part of an answer, a wrong token, a timeout, an unreadable body, a state that the client does not
  know.
- **Rationale**: "There is nothing" and "it is not known" are different facts. Whoever gets the first in place of the
  second cannot see the difference.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation for how this is realized

#### A plugin cannot hold a caller

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-nfr-bounded-plugin`

A call of a plugin **MUST** end within a time limit that the operator can set. A plugin that is too slow
**MUST** be "unavailable" for the caller. A panic of a plugin **MUST** be an error of that call only. The
limit works only while the plugin waits: a plugin that blocks its thread without an `await` holds the caller
until it is done.

- **Threshold**: The default limit is 5 seconds. A plugin that never answers ends each call at the limit,
  and the next call after a panic is served.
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

A remote call for complete facts **MUST** carry a workload credential, and a remote call for what a viewer sees the
token of the viewer. The resolver **MUST** refuse every other caller. The REST clients **MUST** refuse a plain text
endpoint unless the deployment allows it, **MUST NOT** follow a redirect, and **MUST NOT** send a call without its
credential.

- **Threshold**: A call without a credential, with a wrong one, with the one of the other plane or with both gets
  `401` and does not reach the plugin. The only exception is a host without a check of user tokens, for development
  ([DESIGN 4.2](./DESIGN.md#42-plane-and-trust)). A redirect is an error, and nothing is sent to its target. A
  client without a credential gives an error, and nothing leaves the process.
- **Rationale**: The answers say who is in which group and who is who.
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
  sets the time of a call, and each plugin states its own.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Consumer contract

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-consumer-api`

- **Type**: Rust trait `IdentityResolverApi` (contract version `v1`)
- **Stability**: unstable
- **Description**: Complete facts: `get_direct_group_ids` and `get_group_state`.
- **Breaking Change Policy**: A new method, a changed signature or a changed meaning is a new major
  version. A new optional field is not.

#### Plugin contract

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-plugin-backend`

- **Type**: Rust trait `IdentityResolverPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The same two operations, implemented by a plugin.
- **Breaking Change Policy**: As the consumer contract.

#### Consumer contract for a viewer

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-directory-api`

- **Type**: Rust trait `IdentityDirectoryApi` (contract version `v1`), with `IdentityDirectoryApiExt` for
  one record
- **Stability**: unstable
- **Description**: What a viewer sees: `get_users`, `get_groups` and `is_user_in_tenant`.
- **Breaking Change Policy**: As the consumer contract.

#### Plugin contract for a viewer

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-directory-plugin-backend`

- **Type**: Rust trait `IdentityDirectoryPluginBackend` (contract version `v1`)
- **Stability**: unstable
- **Description**: The same three operations, implemented by a plugin.
- **Breaking Change Policy**: As the consumer contract.

#### Internal REST API

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-interface-rest`

- **Type**: REST API, internal visibility, base path `/identity-resolver/v1`
- **Stability**: unstable
- **Description**: The consumer contracts for other processes. What a viewer sees is under
  `/identity-resolver/v1/directory`. Each contract has a setting of its own.
- **Breaking Change Policy**: The path has the major version.

### 7.2 External Integration Contracts

#### Plugin specification

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-contract-plugin-spec`

- **Direction**: required from client
- **Protocol/Format**: GTS type `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~`
  with vendor and priority
- **Compatibility**: Instances are selected by vendor. The type evolves by GTS minor versions.

#### Plugin specification for a viewer

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-contract-directory-plugin-spec`

- **Direction**: required from client
- **Protocol/Format**: GTS type `gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_directory.plugin.v1~`
  with vendor and priority
- **Compatibility**: As the plugin specification.

## 8. Use Cases

### Read facts about a user or a group

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-usecase-read-facts`

**Actor**: `cpt-cf-identity-resolver-actor-platform-service`

**Preconditions**:
- The service has the tenant and the id of a user, or of a group.

**Main Flow**:
1. The service asks for the groups of the user, or for the state of the group.
2. The resolver asks its plugin, and the plugin reads the provider.
3. The resolver checks the answer and returns it.

**Postconditions**:
- The service has the complete fact, as it was at the provider at the moment of the call.

**Alternative Flows**:
- **The provider does not know the user**: the set of groups is empty.
- **The tenant has no such group**: the state is "absent".
- **Anything fails**: the service gets an error, and no part of an answer.

### Show who made a change

- [ ] `p1` - **ID**: `cpt-cf-identity-resolver-usecase-show-actor`

**Actor**: `cpt-cf-identity-resolver-actor-showing-gear`

**Preconditions**:
- The gear has a page of records for the viewer. Each has the id of a user and the home tenant of that user.

**Main Flow**:
1. The gear asks for the users of the page, one call for each tenant and for at most 100 different ids, with the
   context of the viewer.
2. The plugin leaves out whom the viewer may not see.
3. The gear gets the records with the names.

**Postconditions**:
- The viewer sees the names of the users whom they may see, and no sign of the others.

**Alternative Flows**:
- **A user is missing or hidden**: there is no record of them in the answer. The gear cannot tell which of the two
  it is.
- **Anything fails**: the gear gets an error. The names are not known.

## 9. Acceptance Criteria

- [ ] The static plugin and the mock pass the conformance suite.
- [ ] A set of 10 000 ids arrives in process and over REST. A set of 10 001 ids is an error in both.
- [ ] After a user is removed from a group, the group is not in the next answer.
- [ ] A group whose deletion has begun is "deleting", and it is still in the set of its members.
- [ ] A group of another tenant is "absent". An absent group that is role-assignable is an error.
- [ ] A plugin whose source has no mark for roles, or no visible deletion, can pass the conformance suite. Then no
  group is role-assignable, or none is "deleting". So can a plugin whose source marks all its groups at once. Then
  each group that is there is role-assignable.
- [ ] A client that gets a state that it does not know, or one that is no string, gives an error.
- [ ] A plugin that hangs or panics gives an error, and the next call is served.
- [ ] A call during the start-up of the process does not decide which plugin is used.
- [ ] A REST request with an unknown field is refused.
- [ ] Both bindings give the same answers and the same categories of errors.
- [ ] A set with a nil id is an error, and no part of it is an answer.
- [ ] A remote answer with another status than `200` is an error, whatever its body says.
- [ ] Without a workload credential no call for complete facts leaves the process.
- [ ] A missing route, a proxy page, a redirect, a wrong token, a timeout and an unreadable body are errors.
- [ ] With both settings off there is no route and no entry in the service directory.
- [ ] Each contract is served without the other one and without the plugin of the other one. The resolver is then
  listed. A remote call of the contract that is not served is an error.
- [ ] There is no entry in the service directory before the plugin of each served contract is selected.
- [ ] No captured log line has the id of a user, a name or text of a plugin or peer.
- [ ] A hidden and a missing user give the same answer in process and over REST, byte for byte.
- [ ] Two viewers of one tenant each get what they may see, whoever asks first.
- [ ] A plugin whose provider has one permission for all users of a tenant can pass the conformance suite. Then a
  viewer with it sees each of them.
- [ ] A resolver in one process gives complete facts from its own plugin, and what a viewer sees from a resolver in
  another process.
- [ ] An answer with a record of another tenant, with one that nobody asked for or with one that is there twice
  is an error.
- [ ] A source that fails for one of the ids fails the whole call.
- [ ] A viewer without the permission to verify gets the same refusal for a user who is there and for one who
  is not.
- [ ] A workload credential does not open the routes under `/directory`, and the token of a user does not open the
  others.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| Identity plugin | Gives the answers | p1 |
| Types Registry | Lists the instances of the plugins | p1 |
| Tenant Resolver SDK | The type `TenantId` | p1 |
| ToolKit contract, runtime and security | Bindings, discovery, workload credentials | p1 |

## 11. Assumptions

- The caller knows that an id is one of a user, and it knows their home tenant. The system cannot check either: for
  another id it gives an empty answer.
- All resolvers of a deployment have plugins that read the same users and groups.
- A plugin ends the work that it has started when its call is dropped.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| The provider or a remote resolver is down | No fact is known until it is back | Several replicas, or a resolver in the process of the consumer with a plugin that reads the database ([DESIGN 3.8](./DESIGN.md#38-deployment-topology)) |
| A gear hands complete facts to a person | The person learns of groups that they may not see | This gear has no route for them on the tenant plane. The contract says that its answers are not filtered. In process nothing can check it |
| Any workload with a valid token can ask about any user | Groups of all tenants are open to each service of the platform | Internal routes, off by default. The platform has no rights for a single workload yet (see also [#6440](https://github.com/constructorfabric/gears-rust/issues/6440)) |
| Somebody takes the set for one with inherited groups | They miss the parents of nested groups | The contract and this document say that the set has direct groups only (`cpt-cf-identity-resolver-fr-direct-only`) |
| On a host with an API gateway every user with a valid token can call the routes under `/directory` | They learn what the plugin shows this viewer, and nothing more. They can ask often | Off by default, and not needed for the gears of the same process. The plugin checks every record ([DESIGN 4.2](./DESIGN.md#42-plane-and-trust)) |
| Somebody takes a name for an id | Two users can have the same name, and a name can change | The contract says so. Each record has the id |
| Two resolvers read different providers | The same question has two answers | One vendor for all resolvers of a deployment. Nothing checks it |

## 13. Open Questions

None.

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
