---
description: "AuthN Resolver plugins own shared S2S token caches and coordinate issuance for callers on one resolver replica."
status: accepted
date: 2026-12-14
decision-makers: Constructor Fabric Steering Committee
---

# Let plugins own shared S2S token caching

**ID**: `cpt-cf-authn-resolver-adr-cache-levels`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [No shared cache](#no-shared-cache)
  - [Resolver-owned cache](#resolver-owned-cache)
  - [Plugin-owned cache](#plugin-owned-cache)
  - [Both resolver and plugin caches](#both-resolver-and-plugin-caches)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

Each consuming gear using directory resolution has its own SDK cache. Several pods renewing the same
service-to-service (S2S) token can therefore trigger duplicate requests to the identity provider (IdP).
Given that the plugin runs inside each resolver replica, who should hold the shared token and decide
which `exchange_client_credentials` calls can share one issuance?

## Decision Drivers

* Avoid a separate IdP request per pod for the same client ID, secret and scopes on one replica.
* Preserve the semantics of ordinary requests, forced issuance (`fresh`) and conditional replacement.
* Limit the work required of plugin authors and bound the number of tokens held in memory.

## Considered Options

Every option keeps the [remote SDK cache](../DESIGN.md#41-sdk-cache-behaviour) for the
[remote AuthN topology](../../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md#remote-authn-topology).
Inbound authentication and coordination across replicas are outside this decision.

* No shared cache
* Resolver-owned cache
* Plugin-owned cache
* Both resolver and plugin caches

## Decision Outcome

Chosen option: "Plugin-owned cache", because the plugin knows when a call requires a new IdP request.
The resolver delegates exchanges without storing results. A shared library or an optional module in
`authn-resolver-sdk` could provide the cache code while each plugin owns its instance and rules for sharing work.

For example, OIDC can let a `fresh` caller join an ordinary miss once the plugin is requesting a new token.
The plugin contract allows an ordinary call to return a cached token. A resolver that joined those calls
would need a guarantee of new issuance on a miss, or it would have to keep the calls separate.
`MaxAge` governs reuse of a completed result and cannot supply that guarantee. Plugin ownership keeps the
contract open to providers that manage their own tokens, at the cost of making shared renewal optional.

### Consequences

* Among the included plugins, only OIDC with `s2s_oauth.token_cache.ttl` above zero shares stored replacements.
  The development-only static plugin returns `NoStore`. Firebase does not implement the exchange.
* Local and remote callers using the same credentials and scopes on one replica share a reusable OIDC replacement.
  Eviction, restart or routing to another replica can cause another issuance.
* Each caching plugin must bound its in-memory entries, isolate credentials and scopes, keep secrets out of
  diagnostics and return the remaining lifetime on a hit. This adds no persistent store or user-facing interface.

### Confirmation

Check that the [resolver service](../../authn-resolver/src/domain/service.rs) delegates each valid exchange.
In the [remote S2S tests](../../authn-resolver/tests/remote_s2s.rs), two SDK clients renewing one token on
one OIDC replica make two renewal calls and cause one IdP request.
[OIDC exchange tests](../../plugins/oidc-authn-plugin/tests/s2s_compare_and_refresh_integration.rs) verify that
`fresh` bypasses a stored token and can join an issuance already in progress.

## Pros and Cons of the Options

### No shared cache

Only the SDK caches S2S results.

* Good, because the resolver and plugins keep no S2S result state.
* Bad, because independent SDK clients can each trigger an IdP request for the same renewal.

### Resolver-owned cache

The resolver holds reusable tokens and calls the plugin for issuance on a miss.

* Good, because one memory budget covers the replica and plugins that allow reuse get shared renewal automatically.
* Bad, because combining ordinary misses with forced requests requires participating plugins to guarantee
  a new issuance on those misses. Keeping the calls separate can cost an extra IdP request.

### Plugin-owned cache

Each plugin decides whether to hold and share issued tokens.

* Good, because the plugin can coordinate issuance at the point where it knows a new token is being requested.
* Bad, because each participating plugin needs its own cache limit and integration tests, even with a common library.

### Both resolver and plugin caches

The resolver caches reusable results and a plugin may also retain issued tokens.

* Good, because the resolver can share reusable tokens for plugins without a cache while other plugins manage their own token state.
* Bad, because two server-side copies of a token must agree on replacement, expiry and rejection.
  A resolver could otherwise serve a token that the plugin has already replaced.

## More Information

Revisit ownership if shared issuance must work independently of plugin support or plugins run in separate
processes ([#6198](https://github.com/constructorfabric/gears-rust/issues/6198)). A second caching plugin is a reason to consider [sharing code](../DESIGN.md#46-deferred).

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-authn-resolver-fr-fresh` — forced issuance bypasses stored results. A replacement digest takes precedence over `fresh`.
* `cpt-cf-authn-resolver-fr-s2s-refresh` — the directory-resolving client initiates early renewal and a caching plugin coordinates replacement.
* `cpt-cf-authn-resolver-nfr-issuance-economy` — defines the scope of sharing per replica.
* `cpt-cf-authn-resolver-principle-plugin-owns-reuse` — the plugin grants reuse per result.
* `cpt-cf-authn-resolver-constraint-plugins-in-resolver-process` — sets the sharing boundary.
* `cpt-cf-authn-resolver-component-resolver-service` — delegates exchanges without caching results.
* `cpt-cf-authn-resolver-component-plugins` — assigns ownership of shared S2S state.
