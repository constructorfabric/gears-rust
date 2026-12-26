---
description: "Information about users and user groups comes from a resolver gear of its own, the Identity Resolver, which asks the plugin of the deployment."
status: proposed
date: 2026-12-26
---

# Read users and their groups through a resolver gear with plugins

**ID**: `cpt-cf-identity-resolver-adr-resolver-gear`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Two contracts, and not one with a mode](#two-contracts-and-not-one-with-a-mode)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A read contract in the gear that owns the users](#a-read-contract-in-the-gear-that-owns-the-users)
  - [Extend the Tenant Resolver](#extend-the-tenant-resolver)
  - [Read the groups from Resource Group](#read-the-groups-from-resource-group)
  - [A resolver gear with plugins](#a-resolver-gear-with-plugins)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

Several services of the platform need information about users and user groups. An example is a service that checks
access. It asks for all groups of a user, also for one that the user cannot see. Another example is a service that
shows a record with the name of the person who made a change.

Users and groups belong to a provider: a gear of the platform that manages them, the directory of a company, or the
product of a vendor. Which contract do the services ask, and who owns that contract?

## Decision Drivers

* A deployment can bring its own users and groups. The services that need the information do not change.
* The answer has the same meaning for every provider, also when something fails.
* A service and the provider can run in different processes. The deployment decides that, and the code of the service
  does not change.
* A service that only reads does not depend on the contract by which users and groups are managed.
* A gear has one SDK. Whoever uses a gear finds its contracts in one place, with one version.

## Considered Options

* A read contract in the gear that owns the users
* Extend the Tenant Resolver
* Read the groups from Resource Group
* A resolver gear with plugins

"Do nothing" means that each service reads each provider on its own. Then a new provider changes every service, and
each of them decides for itself what a failed read looks like.

## Decision Outcome

Chosen option: "A resolver gear with plugins", because it is the only one that meets all drivers. The gear owns the
contracts and no data. A plugin of the deployment reads the users and groups.

### Two contracts, and not one with a mode

The gear has two contracts, each with a plugin type of its own:

| | `IdentityResolverApi` | `IdentityDirectoryApi` |
|---|---|---|
| Data | Complete facts, not filtered | What one viewer may see |
| For | Services of the platform | Whoever shows records to a person |
| Plane | Platform: a workload credential | Tenant: the token of the viewer |
| Something that the viewer may not see | Is in the answer | Is left out, as if it was not there |

One contract with a mode, for example a flag "with permission checks", would be one trait and one plugin type less. It
was rejected:

* One of the two is filtered and the other one is not. With a mode the caller chooses this in a value. The wrong one
  compiles and works in a test. Then somebody gets data that they may not see, or a service silently misses a part of
  the facts. With two traits the type of the context is different too, so the wrong contract does not compile by
  accident.
* One operation has one plane. A route cannot want a workload credential in one mode and the token of a user in the
  other.
* A source can have only one of the two. A copy of the memberships has no names and no permissions. With one contract
  it would have to answer operations that it does not have.

The cost is a second plugin contract, and that a consumer of both declares both. The resolver selects and calls the
plugins of both with the same code.

### Consequences

* There is one more gear to build, release and operate. A process that asks needs the resolver in the same process, or
  one that it can reach.
* In process there is one more call between a consumer and the provider: consumer, resolver, plugin. Over the network
  there is one more request for each question. Nothing is cached, see [DESIGN 4.1](../DESIGN.md#41-no-cache).
* There are contracts for plugins to keep stable, `IdentityResolverPluginBackend` and
  `IdentityDirectoryPluginBackend`, beside those for consumers. Vendors build against them. A new method breaks both
  sides, so new data goes into new fields of the requests and responses.
* Every owner of users and groups takes part with a plugin, also a gear of the platform. The resolver knows none of
  them.
* Each contract can be served to other processes without the other one. A service that has only names needs no
  plugin for memberships.
* The contracts give information only. A rule about access is in the service that applies it, and it can change
  without a change here.
* The decision is up for review if every deployment turns out to have the same provider, or if the information gets to
  the services in another way, for example in a verified token.

### Confirmation

* No crate of the gear depends on a gear that owns users or groups.
* Two implementations pass the conformance suite of each contract: the static plugin and the mocks of
  the SDK.
* The [remote tests](../../identity-resolver/tests/remote_role.rs) run a consumer in a host without a resolver, and
  compare the answers in process with those over the network. The
  [tests of the directory](../../identity-resolver/tests/remote_directory.rs) do the same, and check that each
  credential opens only the routes of its plane.

## Pros and Cons of the Options

### A read contract in the gear that owns the users

The platform has a gear that manages users, Account Management. The reads become a trait in its SDK, or in a second
small SDK crate beside it. Another provider implements that trait.

* Good, because it is the least work: there is no new gear.
* Good, because the call in process goes directly to the provider.
* Bad, because the contract names one provider as its gear. A remote consumer would look for Account Management in the
  service directory, also when a vendor provides the users.
* Bad, because no gear selects the provider. Two of them in one process would overwrite each other in `ClientHub`.
* Bad, because of where the trait is. In the SDK that is there, every reader depends on the whole management contract
  and on each of its releases. In a second crate, one gear has two SDKs, and one of them is for gears that are
  something else.

### Extend the Tenant Resolver

The Tenant Resolver tells the platform about tenants and their tree. It already has plugins and a REST role.

* Good, because there is no new gear and no new hop to operate.
* Bad, because tenants and groups have different owners. A deployment can bring its tenant tree and keep the groups of
  the platform, or the other way round. With one resolver, one plugin must know both.
* Bad, because a new method of its contracts breaks every tenant plugin.
* Bad, because the data has a different age. A tree of tenants changes rarely, and its readers keep it for minutes. A
  membership changes at any time.

### Read the groups from Resource Group

Resource Group is the gear of the platform for groups of any kind of resource. A deployment can keep its user groups
there. Its contract for services, `PlatformResourceGroupReadApi` in
[its SDK](../../../resource-group/resource-group-sdk/src/api.rs), gives the memberships of a subject and a group
with its tenant.

* Good, because it exists, checks no caller and has a REST projection. There is no new gear, no new contract and no
  new hop.
* Good, because it fits a deployment that keeps its user groups there. A plugin of the resolver can use it.
* Bad, because it binds every reader to one provider. A deployment with other groups would have to copy them and keep
  the copy current.
* Bad, because the memberships come in pages. A reader that stops after the first page has an incomplete set and does
  not see it.
* Bad, because the reader builds the filter. Without one for the subject the answer is every membership of the
  deployment, also of things that are no users.
* Bad, because it has no names of users and no answer for one viewer.

### A resolver gear with plugins

* Good, because the provider is a choice of the deployment, made by vendor in the configuration.
* Good, because the contract is on the toolkit contracts: the same trait in process and over REST.
* Good, because the rules that every provider needs are in one place: checked answers, errors without foreign text,
  metrics.
* Good, because what one viewer may see fits in as a second contract, with the same selection and the same rules
  about failures.
* Bad, because of one more gear, one more hop in process and more public contracts.

## More Information

* Other gears of the platform that are built in the same way, for credentials, licences and quotas:
  [AuthN Resolver](../../../authn-resolver/docs/DESIGN.md),
  [License Resolver](../../../license-resolver/docs/DESIGN.md),
  [Quota Resolver](../../../quota-resolver/docs/DESIGN.md).
* Names, layout and versions of contracts:
  [toolkit contract binding](../../../../../docs/arch/toolkit-contract-binding/DESIGN.md) and its
  [ADR-0007](../../../../../docs/arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md).

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-identity-resolver-fr-plugin-delegation`: a plugin of the deployment gives the answer.
* `cpt-cf-identity-resolver-fr-local-and-remote`: one contract in process and over the network.
* `cpt-cf-identity-resolver-interface-consumer-api`: the contract for services of the platform.
* `cpt-cf-identity-resolver-interface-plugin-backend`: the contract for providers.
* `cpt-cf-identity-resolver-fr-viewer-scope`: what one viewer may see has a contract of its own.
* `cpt-cf-identity-resolver-fr-directory-plugin`: and a plugin type of its own.
