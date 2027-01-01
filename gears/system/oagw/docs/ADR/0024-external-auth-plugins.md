---
description: "Other gears supply auth plugins through a narrow public trait in oagw-sdk; the gateway reads their secrets, contains their failures and keeps its own ids."
status: proposed
date: 2026-12-31
---

# Auth Plugins Supplied by Other Gears

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [The public trait](#the-public-trait)
  - [What a plugin sees](#what-a-plugin-sees)
  - [Secrets](#secrets)
  - [Registration and id ownership](#registration-and-id-ownership)
  - [Timeouts, panics and errors](#timeouts-panics-and-errors)
  - [What a plugin may set](#what-a-plugin-may-set)
  - [Egress](#egress)
  - [Trust model](#trust-model)
  - [Compatibility](#compatibility)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Publish the built-ins' trait](#a-publish-the-built-ins-trait)
  - [B. A narrow public trait and an adapter](#b-a-narrow-public-trait-and-an-adapter)
  - [C. Only built-in plugins](#c-only-built-in-plugins)
- [Open Questions](#open-questions)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-oagw-adr-external-auth-plugins`

## Context and Problem Statement

Some upstreams need an authentication flow that serves one kind of service. An OCI registry, for example, wants a short-lived token per repository, which the client gets from a token endpoint with HTTP Basic ([#6633](https://github.com/constructorfabric/gears-rust/issues/6633)). Adding every such flow to the `oagw` crate makes the gateway own code that belongs to other teams.

[ADR-0003](./0003-plugin-system.md#external-plugins) planned plugins supplied by other gears, with the same traits as the built-ins. That was not built: the traits are private to the `oagw` crate, the plugin registry is filled in code, and writes accept only a fixed list of ids. The private `AuthPlugin` also gives its implementation more than another gear should get: a `SecurityContext` with the caller's bearer token, and, by construction, a credential store client that reads any secret the caller may read.

## Decision Drivers

- A gear outside OAGW can add an authentication flow without a change in OAGW.
- A plugin gets the secrets it needs and no others, and only as the calling tenant.
- Fail closed: whatever goes wrong in a plugin, nothing is sent unauthenticated.
- The built-in plugins, and the routes that use them, behave exactly as before.
- The public surface can grow without breaking the plugins that use it.

## Considered Options

1. **A.** Publish the trait the built-ins implement.
2. **B.** Publish a narrower trait, and adapt it to the built-ins' trait inside the gateway.
3. **C.** Keep all auth plugins in the `oagw` crate.

## Decision Outcome

We propose **B**. `oagw_sdk::plugin::AuthPlugin` is the public trait. The built-ins keep the private one. An adapter in the gateway (`infra/plugin/external.rs`) runs a public plugin as a private one, for one request at a time, so there is one pipeline and one error mapping for both.

This amends ADR-0003: its driver "Same traits for built-in and external plugins (no special-casing)" no longer holds for auth plugins. The special case is the point: another gear's code gets less.

Only auth plugins are published. Guard and transform traits stay private until a consumer needs them ([#4999](https://github.com/constructorfabric/gears-rust/issues/4999)).

### The public trait

```rust
// oagw-sdk/src/plugin.rs
#[async_trait]
pub trait AuthPlugin: Send + Sync {
    fn credential_keys(&self) -> &'static [CredentialKey];

    fn validate_config(&self, _config: &HashMap<String, String>) -> Result<(), ConfigViolation> {
        Ok(())
    }

    async fn authenticate(&self, ctx: &mut AuthContext<'_>) -> Result<(), PluginError>;

    fn signs(&self) -> bool {
        false
    }

    fn signs_body(&self, _config: &HashMap<String, String>, _declared_len: Option<u64>) -> bool {
        true
    }

    async fn sign(&self, _ctx: &SigningContext<'_>) -> Result<SigningOutput, PluginError> {
        Ok(SigningOutput::default())
    }
}
```

`authenticate` and `sign` run where they do for the built-ins ([ADR-0023](./0023-request-signing.md#position-in-the-pipeline)). `validate_config` runs on every upstream write that names the plugin.

### What a plugin sees

- In both phases: the calling tenant id and subject id, the upstream's `auth.config`, and the secrets it declared.
- In `sign` only: the outbound request as it will be sent, as ADR-0023 describes. That includes the client's headers and body.

It does not see the caller's `SecurityContext` or bearer token, the credential store, or the upstream's other configuration.

### Secrets

A plugin declares the `auth.config` keys that hold `cred://` references (`credential_keys`) and reads one with `ctx.credential(key)`. The gateway makes the read, with the caller's security context, so the credential store applies the caller's access. A key that is not declared is refused before the store is asked, even when the config holds a readable reference under it. The value comes in a type that hides it from `Debug` and erases it on drop.

A write checks the reference under every declared key that is present, as it does for the built-ins' keys: its form, and that the writer can read the secret.

The gateway does not cache secrets for a plugin. A plugin that caches something derived from a secret must key it by tenant and by the secret, so that neither another tenant nor a rotated secret gets the old value.

### Registration and id ownership

A plugin gear publishes a GTS instance of `gts.cf.core.oagw.auth_plugin.v1~` and, in `init`, binds its implementation to it with `toolkit::plugins::bind_plugin_instances::<AuthPluginV1, _>`, as other plugin gears do. There is no `insert` on the gateway's registry.

- The instance prefix `cf.core.oagw.` belongs to the gateway. An id under it is never looked up outside the built-ins, so another gear's plugin cannot replace a built-in or take a catalog-only id. The gateway refuses to start when a gear bound a plugin under one of its ids.
- Two gears cannot publish the same instance id: the runtime refuses to start.
- The plugin is looked up on each use, so the start order of the two gears does not matter. A plugin that is not there refuses writes with 400 `NOT_IMPLEMENTED` and stops requests.

The binding is in-process: the plugin gear must be linked into the server that runs OAGW.

### Timeouts, panics and errors

- Both phases run under the request deadline. A plugin that has not finished ends the request with 504. In `authenticate`, one that was waiting for the credential store ends it with 503 instead; the signing phase does not tell the two apart ([ADR-0023](./0023-request-signing.md)). The future is dropped at the await it reached.
- A panic in either phase is caught and ends the request with 401 `AUTH_PLUGIN_INTERNAL`. This now holds for the built-ins too, whose panics used to unwind through the request. The payload is dropped, because it may quote a secret. The process panic hook still runs first and may print it, so a plugin must not put a secret in a panic message.
- A panic in `credential_keys` or `signs` stops the request, or the write, in the same way; one in `validate_config` refuses the write (500); one in `signs_body` makes the gateway buffer the body.
- `oagw_sdk::plugin::PluginError` maps to the problems the built-ins' errors map to (ADR-0023, *Failures*). Its details are `&'static str`: they are logged, and a fixed text cannot quote a secret or a token.
- A plugin that returns without setting anything in either phase stops the request (401 `AUTH_PLUGIN_INTERNAL`).

### What a plugin may set

`authenticate` sets headers; `sign` sets headers and may change the query. The rules ADR-0023 has for `sign` apply to both phases here: no header the gateway owns (`Host`, `X-OAGW-*`, forwarding, hop-by-hop, `Content-Length`) or the engine drops, no invalid name or value, no name twice. A violation stops the request.

### Egress

A plugin that calls another service, such as a token endpoint, makes the call with its own HTTP client. OAGW's SSRF guard and egress rules do not cover it. The plugin must therefore bound where it connects on its own: an allowlist the operator sets, HTTPS only, no redirects, a limit on the response. It must not take the address from the request or from an upstream's response.

### Trust model

A plugin is native code in the gateway's process, chosen by whoever builds the server. The gateway protects itself from mistakes: undeclared secrets, wrong headers, errors, panics, hangs at an await. It does not protect itself from malice. A plugin that blocks the thread, aborts the process or reads its memory is not contained. Untrusted code needs the sandboxed plugins ADR-0003 leaves for later.

### Compatibility

The module follows semantic versioning with the rest of `oagw-sdk`:

- a new trait method comes with a default that keeps the old behavior;
- context types have private fields and accessors; enums and structs that may grow are `#[non_exhaustive]` and come with constructors, which a plugin's unit tests also use;
- a `PluginError` or `QueryChange` variant the gateway does not know stops the request.

Adding the module does not break existing `oagw-sdk` users.

### Consequences

- Good, because an authentication flow can live in the gear that needs it.
- Good, because a plugin gets no credential store client and no caller token, so a mistake in it cannot read another secret.
- Good, because the built-ins' trait can still change freely.
- Bad, because there are two auth plugin traits, and a change to the signing contract must be made in both.
- Bad, because each plugin that calls out must limit its own egress.
- Neutral, because the GTS type `gts.cf.core.oagw.auth_plugin.v1~` moves to `oagw-sdk`; its id and schema stay the same, and the gateway still publishes it.

### Confirmation

- `oagw-sdk/src/plugin_tests.rs`: keys, errors and contexts; `Debug` shows no secret or header value.
- `oagw/src/infra/plugin/external_tests.rs`, through the pipeline against the mock upstream, for both phases: the declared secret is read as the caller and an undeclared one never; an error, a panic, a hang, and a plugin that sets nothing stop the request with the documented problem and nothing is sent; forbidden headers stop it; a built-in id is not shadowed, and OAGW refuses to start with a plugin bound under one; writes check the config through the plugin; no log line or problem shows a secret or a reference.
- `oagw/src/domain/plugin/external.rs`: which ids can name another gear's plugin.
- The existing OAGW suites pass unchanged for the built-ins.
- The `oci-registry-auth-plugin` gear is the first consumer.

## Pros and Cons of the Options

### A. Publish the built-ins' trait

- Good, because there is one trait and no adapter.
- Bad, because a plugin would get the caller's `SecurityContext`, and would need a credential store client, which reads any secret the caller may read.
- Bad, because every change to the private trait and its context would become a breaking change of the SDK.

### B. A narrow public trait and an adapter

- Good, because the gateway decides what a plugin gets, per request.
- Good, because the built-ins do not change.
- Bad, because the types exist twice.

### C. Only built-in plugins

- Good, because all code that touches credentials is in one crate.
- Bad, because the gateway collects flows only one kind of service needs, and each new one waits for a gateway release.

## Open Questions

- Whether the operator should list the plugins of other gears that upstreams may use. Today linking the gear is the choice.
- Whether the gateway should offer plugins an HTTP client with its own egress rules, so that not every plugin has to build one.

## Traceability

- **PRD**: [PRD.md](../PRD.md) — `cpt-cf-oagw-fr-plugin-system`, `cpt-cf-oagw-fr-auth-injection`, `cpt-cf-oagw-nfr-credential-isolation`
- **DESIGN**: [DESIGN.md](../DESIGN.md) — `cpt-cf-oagw-component-model`, `cpt-cf-oagw-seq-proxy-flow`
- **Amends**: [ADR-0003 Plugin System](./0003-plugin-system.md#external-plugins)
- **Related ADR**: [ADR-0023 Late Request Signing for Auth Plugins](./0023-request-signing.md)
- **Feature**: [Plugin System](../features/0003-cpt-cf-oagw-feature-plugin-system.md#auth-plugins-supplied-by-other-gears)
