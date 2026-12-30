---
description: "The plugin that owns the data decides what a viewer may see of users, and the resolver passes the context of the viewer on."
status: proposed
date: 2026-12-28
---

# The plugin checks what a viewer may see

**ID**: `cpt-cf-identity-resolver-adr-plugin-checks-viewer`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [The plugin checks](#the-plugin-checks)
  - [The resolver checks with permissions of its own](#the-resolver-checks-with-permissions-of-its-own)
  - [The plugin names a permission, and the resolver checks it](#the-plugin-names-a-permission-and-the-resolver-checks-it)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

`IdentityResolverApi` gives names, addresses and the existence of users to one viewer. Somebody has to decide whether
this viewer may ask, and which records they may see. The resolver is in the middle: it takes the request and calls the
plugin of the deployment. Who asks the policy of the platform, the resolver or the plugin?

## Decision Drivers

* An operator gives one permission for one thing.
* The right to read a record is the same on every way to it.
* A provider that is no gear of the platform has its own rules about who sees whom.
* A viewer never gets a record of a tenant that they may not read.
* A plugin that forgets the check is found before it runs in production.

## Considered Options

* The plugin checks
* The resolver checks with permissions of its own
* The plugin names a permission, and the resolver checks it

## Decision Outcome

Chosen option: "The plugin checks", because the gear that owns the data also owns its resource types and permissions.
The [authorization design](../../../../../docs/arch/authorization/DESIGN.md) puts the enforcement point into the gear that
owns the resource. The resolver owns no users.

The rules for a plugin are in [DESIGN 4.4](../DESIGN.md#44-rules-for-plugins). This decision is the reason for the
first two:

* The plugin **MUST** check the rights of the viewer with the rules of its provider, before it reads anything. The
  provider names the permissions.
* The documentation of every plugin **MUST** name the permission or the rule behind each operation.
* A plugin leaves out a record that the viewer may not see, without a sign that it is there.
* Every plugin **MUST** pass `testing::conformance`.

For example, with Account Management as the provider a plugin can guard `get_users` with `user_list`, the permission
of that gear for the list of users
([permissions.rs](../../../account-management/account-management/src/gts/permissions.rs)). For `is_user_in_tenant` the
provider defines a permission of its own for this one question.

### Consequences

* There is one permission for one thing. With Account Management as the provider, whoever may list the users of a
  tenant there sees their names also in a record that another gear shows.
* The policy is asked once for each question.
* The resolver has no permission to publish, and it does not need the authorization service to start.
* **The risk that stays:** a plugin of a vendor can check wrongly or not at all, and then a viewer learns names from
  another tenant. The resolver cannot see that. It refuses only an answer with a record of a tenant that was not asked
  for, or with one that nobody asked for. The owner of the plugin owns this risk. For the deployment of the platform that
  is the gear that manages the users.
* This differs from the rule of the [design review](../../../../../guidelines/DESIGN_REVIEW.md) that every entry point names
  the permission that `PolicyEnforcer` checks. The entry point of this gear names the plugin instead, and the plugin
  names the permission.
* The decision is up for review when the platform runs plugins of vendors that it cannot test.

### Confirmation

* The conformance suite asks as a viewer of another tenant, as a viewer of the tenant who has only the permission for
  `is_user_in_tenant`, as one who has only the permission for `get_users`, and for hidden and missing records. The
  refusals must not tell them apart. The suite finds a plugin without such checks: its own tests run it against plugins
  with one mistake each.
  * One of these plugins compares only the tenant of the viewer with the one of the request, and has no check of a
    permission for `get_users`.
  * Two of them mix the permissions up: one opens `get_users` with any of the two, and one demands both for
    `is_user_in_tenant`.
  * Four of them refuse wrongly: with the id of the user in the refusal, with a name in it, with another refusal for a
    missing user, and with another one for an unknown tenant.
* A provider without a permission for `get_users`, or with one permission for all users of a tenant, leaves that rule of
  the suite out. The documentation of the plugin says so.
* The mock of the SDK passes the suite with every rule. The static plugin passes it without the permission for
  `get_users`: every subject of a tenant may look up its users there, and its README says so.
* The suite sees that the refusals are the same. It does not see whether the check comes before the read. The plugin
  tests that itself, with the other rules of the last point in [DESIGN 4.4](../DESIGN.md#44-rules-for-plugins).

## Pros and Cons of the Options

### The plugin checks

The resolver refuses a call without a viewer, passes the `SecurityContext` on as it is, and checks the answer.

* Good, because the permissions are those that the owner of the data has already.
* Good, because the plugin can hide a single record, and only the owner of the data can know which.
* Good, because the Tenant Resolver works in the same way: it passes the context on, and each plugin decides.
* Bad, because nothing forces a plugin of a vendor to check.

### The resolver checks with permissions of its own

The gear publishes a resource type for users and asks `PolicyEnforcer` before it calls the plugin.

* Good, because no plugin can forget the check of the operation and the tenant.
* Bad, because there are two permissions for the same thing. With Account Management a viewer needs the one of the
  resolver and the one of that gear. If one is missing, names are missing, and nobody sees why.
* Bad, because the resolver would own a resource type for data that it does not have.
* Bad, because the plugin still has to hide single records, so the policy is asked twice.

### The plugin names a permission, and the resolver checks it

A plugin publishes the resource type and the action for each operation with its instance in the types registry. The
resolver reads them when it selects the plugin, and asks `PolicyEnforcer` about them.

* Good, because there is one permission, and no plugin can forget the check of the operation.
* Bad, because the check is spread over three places: the instance in the registry, the resolver and the plugin. A
  mistake in the first one looks like a missing permission of the viewer.
* Bad, because a provider that is no gear of the platform has no such resource types and would have to invent them.
* Bad, because the plugin still asks the policy for the records that it filters.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-identity-resolver-fr-viewer-scope`: who decides what one viewer may see.
* `cpt-cf-identity-resolver-fr-user-in-tenant`: the permission of its own for this question.
* `cpt-cf-identity-resolver-principle-provider-permissions`: the resolver has no rule about who sees whom.
