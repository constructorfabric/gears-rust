---
description: "Information about users comes from a resolver gear of its own, the Identity Resolver, which asks the plugin of the deployment."
status: proposed
date: 2026-12-26
---

# Read users through a resolver gear with plugins

**ID**: `cpt-cf-identity-resolver-adr-resolver-gear`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [What a consumer keeps](#what-a-consumer-keeps)
  - [The assumption](#the-assumption)
  - [What this means for Account Management](#what-this-means-for-account-management)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Use the reads of Account Management](#use-the-reads-of-account-management)
  - [A read contract in the gear that owns the users](#a-read-contract-in-the-gear-that-owns-the-users)
  - [Extend the Tenant Resolver](#extend-the-tenant-resolver)
  - [A resolver gear with plugins](#a-resolver-gear-with-plugins)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

Several gears need information about users. One kind shows a record with the name of the person who made a change:
the record has the id of a user, and a person wants to read a name. Another kind is about to store a reference to a
user, for example an owner or an assignee, and wants to know that this user belongs to the tenant.

Four gears of this repository show such names today, and they have two readers for it. Each reader gets the names from
Account Management (AM), with `AccountManagementClient::list_users` and a filter by a set of ids:

* [settings-service/src/infra/actor_names.rs](../../../../settings-service/settings-service/src/infra/actor_names.rs),
  for the Settings Service only
* [bss/libs/rest/src/actor_names.rs](../../../../bss/libs/rest/src/actor_names.rs), in a library that the gears
  Approvals, Products and Pricing share

Each reader does all of it: it cuts the ids into chunks of 200, follows the pages, checks what comes back, has a
time budget for one response (1 second in the first, 2 seconds in the second), keeps names for five minutes, and
decides what the page shows after a failed read. Each depends on the SDK of AM. That SDK is one trait for the
management of tenants, users, metadata and service accounts
([client.rs](../../../account-management/account-management-sdk/src/client.rs)). It is a plain trait without a REST
projection, so a gear in another process gets no client of it. Both readers then give no name.

Which contract do the gears ask for information about users, and who owns that contract?

## Decision Drivers

* The read is built once: the filter by ids, the pages of the provider, the check of an answer and the category of
  each error are the same for every consumer.
* A gear that only reads does not depend on the contract by which tenants and users are managed.
* A consumer in another process than the provider gets the same answers. So the contract needs a REST form.
* **An assumption, and not a fact of this repository:** the provider of users can be something other than AM. See
  [The assumption](#the-assumption).

## Considered Options

* Use the reads of Account Management
* A read contract in the gear that owns the users
* Extend the Tenant Resolver
* A resolver gear with plugins

"Use the reads of Account Management" is what the repository does today.

## Decision Outcome

Chosen option: "A resolver gear with plugins". The reasons:

* The readers do not each build the read, and they do not depend on the SDK that manages tenants and users.
* The contract has a REST form, so a consumer in another process gets it.
* If the assumption holds, the provider is a choice of the deployment.

Without the assumption, "A read contract in the gear that owns the users" with a REST projection meets the first two
reasons with less code. So the gear of its own is a bet on the assumption.

The gear owns the contract and no data. A plugin of the deployment reads the users. The contract is
`IdentityResolverApi`:

* `get_users` gives what one viewer may see: the records of users with their names.
* `is_user_in_tenant` says whether a user belongs to a tenant, with a yes or a no and without the profile. It is for
  a consumer that is about to store a reference to a user.

A call has the context of the viewer, and the plugin decides what this viewer may see
([ADR-0002](./0002-cpt-cf-identity-resolver-adr-plugin-checks-viewer.md)).

### What a consumer keeps

The resolver does not take over a whole reader. A consumer that moves to it keeps:

* the chunks: one call for each tenant, and for at most 100 different ids;
* its time budget for a page, because only the caller knows how long it can wait;
* its cache, if it wants one, because the resolver keeps no answer;
* what the page shows when there is no name.

The resolver takes over:

* the read itself: the filter by ids, the pages of the provider, and the check of each answer;
* one category for each failure, without text of the provider;
* the REST form, so that a consumer in a process without the provider gets an answer;
* the choice of the provider.

So the two readers get smaller, and they do not go away.

### The assumption

The provider of users can be something other than AM. The repository does not show such a deployment. It shows this
much:

* AM is a soft dependency of both readers. They look for its client at each read, and give no name without it.
* AM reads its users from an identity provider (IdP), the system where the users sign in, through a plugin of its
  own. So a vendor who brings an IdP can stay behind AM.

The assumption is true when a deployment runs the platform without AM, or keeps a part of its users outside of AM.
Until there is one, the arguments below that need it are marked "under the assumption".

### What this means for Account Management

AM manages users and reads them from an IdP. It has a plugin type for that, `cf.core.idp.plugin.v1~` with the trait
`IdpPluginClient`, and the setting `idp.vendor` selects the plugin. The resolver does not replace it:

* **A deployment with AM.** AM can be the provider behind the resolver, with a plugin in its own crate.
  `IdpPluginClient` stays the only way to the IdP, and a vendor who brings an IdP writes only that plugin.
* **A deployment without AM**, under the assumption. The vendor writes a plugin of the resolver, and no plugin of AM.
* **Whether a user exists** has one authority in each deployment: the provider behind the resolver. With AM as the
  provider the answers of `is_user_in_tenant` and of `AccountManagementClient::list_users` come from the same IdP.
* **`UserInfo` is a type of its own**, and not `gts.cf.core.am.user.v1~`. The names of its fields are the same. It has
  the tenant of the user, and every name is optional, because a provider can have none. The type of AM is the one that
  clients create and change users with, so its `username` is required. This gear does not depend on AM.

### Consequences

* **No gear of this repository calls the contract yet.** The two readers above are the first candidates. Until they
  move, the repository has both ways to a name.
* **The repository has no plugin for a real provider.** The static plugin is for development and tests. A deployment
  with AM needs a plugin that reads AM before a consumer can move.
* There is one more gear to build, release and operate. A process that asks needs the resolver in the same process, or
  one that it can reach.
* In process there is one more call between a consumer and the provider: consumer, resolver, plugin. Over the network
  there is one more request for each question. Nothing is cached, see [DESIGN 4.1](../DESIGN.md#41-no-cache). The
  two readers keep names for five minutes; a consumer that moves decides for itself whether it still keeps them.
* There is a contract for plugins to keep stable, `IdentityResolverPluginBackend`, beside the one for consumers. A
  new method of these two contracts breaks both sides, so new data goes into new fields of the requests and
  responses.
* The contract gives information only. What a consumer does with an answer is in the consumer, and it can change
  without a change here.
* The decision is up for review if no deployment without AM appears. Then "A read contract in the gear that owns the
  users" does the same with less. It is also up for review if the information gets to the gears in another way, for
  example in a verified token.

### Confirmation

* No crate of the gear depends on a gear that owns users.
* Two implementations pass the conformance suite of the contract: the static plugin and the mock of the SDK.
* The remote tests of the gear run a consumer in a host without a resolver, and compare the answers in process with
  those over the network. They also check that only the token of a user opens the routes.

## Pros and Cons of the Options

### Use the reads of Account Management

Consumers call what is there: `list_users` of `AccountManagementClient`, with a filter by a set of ids. AM asks the
policy, and gets the users from the plugin of the IdP. One call takes up to 200 ids.

* Good, because it exists: no new gear, no new contract, no new plugin type. Four gears use it, through two readers.
* Good, because the policy is asked in one place, with the permissions of AM.
* Bad, because each reader builds the read itself: the filter, the pages, the check of what comes back, and the
  category of a failed read. This is a part of each reader of today, and not the whole of it: see
  [What a consumer keeps](#what-a-consumer-keeps).
* Bad, because a gear that only reads depends on the whole contract for the management of tenants and users, and on
  each of its releases.
* Bad, because that contract has no REST form. A consumer in a process without AM gets no name.
* Bad, under the assumption, because every deployment then needs AM.

### A read contract in the gear that owns the users

The reads become a small trait of their own with a REST projection, in the SDK of AM or in a second SDK crate beside
it.

* Good, because it is the least work: there is no new gear, and the two readers can move to it.
* Good, because the call in process goes directly to the provider.
* Bad, because of where the trait is. In the SDK that is there, every reader still depends on the whole management
  contract and on each of its releases. In a second crate, AM has two SDK crates to release: one for those who manage
  users and one for those who only read. No rule of the repository forbids that; it is a cost, and not a fault.
* Bad, under the assumption, because the contract names one provider as its gear. A remote consumer would look for AM
  in the service directory, also when another system has the users, and no gear selects between two providers.

### Extend the Tenant Resolver

The Tenant Resolver tells the platform about tenants and their tree, through a plugin of the deployment.

* Good, because there is no new gear.
* Bad, because tenants and users can have different owners, and one plugin would have to know both. One vendor
  setting selects the plugin of the Tenant Resolver, so a deployment could not take the tenants from one plugin and
  the users from another.
* Bad, because every tenant plugin gets operations about users. It implements them, or it refuses them.
* Bad, because the two kinds of data have a different age. A tree of tenants changes rarely. A name, or what a viewer
  may see, can change at any time, and this contract gives the state at the moment of the call.

On `main` today the Tenant Resolver has no REST projection. That is not an argument against this option: a REST
projection can be added to it as to any gear.

### A resolver gear with plugins

* Good, because the read is built once, with the rules that every consumer needs: checked answers, one category for
  each failure, errors without foreign text, metrics.
* Good, because the contract is on the toolkit contracts: the same trait in process and over REST.
* Good, because a consumer depends on a small SDK for reading, and on no gear that manages users.
* Good, under the assumption, because the provider is a choice of the deployment, made by vendor in the
  configuration.
* Bad, because of one more gear, one more hop in process and two more public contracts.
* Bad, because nothing uses it yet, and it needs a plugin for a real provider before something can.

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
* `cpt-cf-identity-resolver-interface-consumer-api`: the contract for consumers.
* `cpt-cf-identity-resolver-interface-plugin-backend`: the contract for providers.
