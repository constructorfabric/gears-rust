---
description: "Records where AuthN results and S2S tokens are cached for the AuthN Resolver gear: in the SDK remote client and optionally in the plugin, with the plugin granting reuse."
status: accepted
date: 2026-12-09
---

# Cache AuthN results in the SDK remote client and in the plugin


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [SDK remote client plus an optional plugin cache](#sdk-remote-client-plus-an-optional-plugin-cache)
  - [SDK remote cache only, no plugin cache](#sdk-remote-cache-only-no-plugin-cache)
  - [A cache inside ServiceCredentials](#a-cache-inside-servicecredentials)
  - [A cache in the resolver](#a-cache-in-the-resolver)
  - [Opt-in wrappers with cache tags and request cache control](#opt-in-wrappers-with-cache-tags-and-request-cache-control)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-authn-resolver-adr-cache-levels`
## Context and Problem Statement

With a remote resolver every `authenticate` is a network hop, and every S2S call needs a token that costs an IdP
request to issue. Results have to be reused somewhere. The candidates are the consumer's helper
(`ServiceCredentials`), the SDK client, the resolver and the plugin. Where do the caches live, and who decides how long
a result may be reused?

## Decision Drivers

* The main production topology is one dedicated resolver serving many consumer pods.
* Only a plugin knows whether its check can see revocation and what lifetime a token without an expiry has.
* In-process behaviour must stay as it was: the consumer's call reaches the plugin.
* The contract must not change when a cache level is added later.
* Many pods refreshing the same S2S token must not each issue their own.

## Considered Options

* SDK remote client plus an optional plugin cache; the plugin grants reuse through `CachePolicy`
* SDK remote cache only, no plugin cache
* A cache inside `ServiceCredentials`
* A cache in the resolver, shared by every binding
* Opt-in caching wrappers with cache tags and request cache control

## Decision Outcome

Chosen option: "SDK remote client plus an optional plugin cache", because it is the only option that both saves the
network hop for remote consumers and lets the pods of one resolver replica share an issued token, while leaving the
reuse decision with the component that can make it.

* `CachedAuthNResolver` exists only in the directory-resolving REST client; each consuming gear has its own.
* A plugin may cache expensive operations. That cache lives in the resolver process and is shared by every consumer of
  the replica.
* The resolver has no cache for now. This is a deliberate deferral, not a rejection: a general cache in the resolver
  is complex to implement, so caching stays at two levels for now, the plugin, where the caching logic already lives,
  and the SDK. The resolver cache may be added later as one more level (see More Information).
* The in-process binding has no SDK cache.
* `ServiceCredentials` stores nothing.
* The plugin controls reuse per result through `CachePolicy` (`NoStore` or `MaxAge`). There are no tags and no push
  invalidation.

### Consequences

* A plugin with an expensive operation must cache it itself to serve in-process consumers well.
* The guarantee on issuances is per resolver replica; there is no fleet-wide bound.
* The SDK cache must enforce the intersection of the plugin's policy, its own ceiling and the credential's expiry, and
  never extend any of them.
* A resolver-level or shared cache can be added later without a contract change.

### Confirmation

Integration tests count calls per hop: a repeated in-process `authenticate` reaches the plugin; a repeated remote one
within the policy does not reach the network; consumers of one resolver replica share the plugin's S2S replacement.

## Pros and Cons of the Options

### SDK remote client plus an optional plugin cache

* Good, because remote consumers skip the hop without code changes.
* Good, because the plugin cache is the one level shared across consumer pods.
* Good, because in-process behaviour is unchanged.
* Bad, because in-process consumers depend on the plugin having a cache.
* Bad, because state is per replica.

### SDK remote cache only, no plugin cache

* Good, because there is one cache and one set of lifetimes.
* Bad, because no level is shared between consumer pods: N pods cause N issuances per cycle.
* Bad, because in-process consumers have no cache at all.

### A cache inside ServiceCredentials

* Good, because it is one obvious place for S2S tokens.
* Bad, because every gear issues its own token.
* Bad, because it covers the exchange only, not `authenticate`.
* Bad, because a gear that does not use the helper gets nothing.

### A cache in the resolver

* Good, because it is shared by every gear and every binding, including in-process consumers.
* Good, because plugin authors would not have to implement caching themselves.
* Good, because its store can be external (for example Redis) and then shared by all resolver replicas, which a
  plugin's in-memory cache cannot be.
* Bad, because on its own it leaves remote consumers paying the hop on every call, so the SDK cache is needed anyway.
* Bad, because it is complex to implement: one cache has to serve every plugin's lifetime and revocation rules, token
  refresh and failure handling, and an external store adds its own security and availability concerns.
* Bad, because today it would duplicate the token cache the OIDC plugin already has, with a second set of lifetimes to
  reconcile.
* Neutral, because it can be added later, next to the other two levels, without touching the contract.

### Opt-in wrappers with cache tags and request cache control

* Good, because a consumer can tune caching per call site.
* Bad, because it moves the reuse decision to the consumer, which cannot know whether the plugin sees revocation.
* Bad, because a cache tag cannot be recovered from a bearer, so it does not help after a downstream rejection.
* Bad, because caching that must be opted into was not adopted by any gear.

## More Information

**A general cache in the resolver is deferred on purpose.** It would be a third level, shared between gears, and would
spare plugin authors from writing their own cache. Its store need not be in process: with an external store (for
example Redis) the cache is also shared between resolver replicas, which lifts the per-replica limit of today's
guarantees. Such a store holds tokens and identities, so it needs protection in transit and at rest.

The two levels are complementary. A plugin has more control: a vendor can have its own logic for caching, throttling
and budgets, and a plugin is free to use an external store too. A resolver cache is generic: it gives every plugin
reuse without code of its own, at the price of knowing nothing vendor-specific.

It is deferred because of its implementation complexity. For now caching has two levels: the plugin cache, where the
caching logic already lives, and the SDK cache. The plugin keeps the reuse decision through `CachePolicy` either way,
so the resolver cache can be added without a contract change.

Reasons to revisit: a second plugin that needs a cache for an expensive operation; a requirement for a fleet-wide bound
or an issuance rate limit; a local binding that can carry per-consumer options (issue #6106).

Renewal and recovery of S2S tokens use one conditional request by token digest; the reasons are in
[DESIGN section 4.2](../DESIGN.md#42-rules-for-plugins).

The opt-in wrapper design was prototyped in pull request #5743 and abandoned.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-authn-resolver-fr-result-reuse` — defines where results are reused and who permits it
* `cpt-cf-authn-resolver-fr-local-and-remote` — keeps the in-process path free of an SDK cache
* `cpt-cf-authn-resolver-nfr-issuance-economy` — the plugin cache is what consumer pods share
* `cpt-cf-authn-resolver-principle-plugin-owns-reuse` — the principle this decision establishes
* `cpt-cf-authn-resolver-component-sdk-cache` — the component it places
