---
description: "Register embedded plugins in the host process and let each consumer select, compose and time out its plugins locally."
status: proposed
date: 2026-12-23
---

# Select embedded plugins locally in each host

**ID**: `cpt-toolkit-adr-plugin-model-v1`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [1. Terms and owners](#1-terms-and-owners)
  - [2. Registration and startup](#2-registration-and-startup)
  - [3. Selection and configuration](#3-selection-and-configuration)
  - [4. Composition and failures](#4-composition-and-failures)
  - [5. Versions and migration](#5-versions-and-migration)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
- [More Information](#more-information)
- [Traceability](#traceability)
- [Appendix: host inventory](#appendix-host-inventory)

<!-- /toc -->

## Context and Problem Statement

An embedded plugin runs inside the process of the gear that calls it, its host. Today the plugin
publishes a `PluginV1` instance to Types Registry and binds its client in the local ClientHub. The
host lists the published instances, keeps those that have a local client and picks one by `vendor`
and lowest `priority`. For example,
[`static-authn-plugin`](../../../gears/system/authn-resolver/plugins/static-authn-plugin/src/gear.rs)
builds its document from a fixed ID segment plus the `vendor` and `priority` in its configuration,
and [`toolkit::plugins`](../../../libs/toolkit/src/plugins/mod.rs) reads those values back.

Processes A and B run the same plugin gear X and share one Types Registry ([Aviator][aviator]).

| Process | Local client | Configured `vendor` | `priority` |
| --- | --- | --- | --- |
| A | X | `acme` | 10 |
| B | X | `contoso` | 50 |

The registry holds one document for X. If B publishes last, A still has a local client for X but
reads `contoso` and 50, so it either loses its match or picks another plugin. Ownership checks could
stop B from writing, but then B could not configure X at all. In both cases the hosts in A and B
cannot choose independently.

Platform 1.0 ([#6179]) needs plugin versions, deterministic selection, a `Single` mode and an AuthN
`Chain` that fails closed. In 1.0 every plugin is linked into its host's process. A host may run in
a process of its own with its plugins linked in, as AuthN does in
[Flight Control](../../../config/oop-flight-control.yaml) and
[Event Broker](../../../config/oop-event-broker.yaml). Plugins in separate processes are covered by
[#6681], after 1.0.

## Decision Drivers

- Hosts in two processes that link the same plugin keep their own choices across restarts.
- Each host selects from locally registered clients using its own configuration.
- Every host uses one configuration shape, and each error names its YAML path.
- N−1 hosts keep working during a rolling upgrade and after a rollback to a compatible release on
  the same side of Types Registry Phase 9.
- The trait, the ID and the configuration stay open for remote plugins ([#6197], [#6681]).

## Considered Options

1. **Global settings catalogue** (today). `vendor` and `priority` live in the shared registry
   document.
2. **Mandatory declarations with local bindings.** Every implementation publishes a declaration,
   and hosts select locally among declared IDs only.
3. **Local selection with optional declarations.** Implementations register in the process,
   hosts select locally, and a declaration is published only where another contract references
   it.

## Decision Outcome

We chose option 3. Option 1 lets the last writer decide for every host. Option 2 gives hosts
independent choices, but it makes every selection depend on a published declaration. Every
implementation would have to publish one before any host upgrades, and a host could select only
after its declarations were admitted. Option 3 gives the same independence, and declarations can
still be added later for remote discovery ([#6681]). Types Registry keeps the plugin type schemas.
Selecting an embedded plugin never reads or writes a registry instance.

Sections 1 to 5 describe proposed behavior. Text marked "today" describes the code at `0faa22e73`,
and the startup order and publication facts were rechecked at `809ae6dba`.
Accepting this ADR does not implement it, and each change ships with its own issue.

### 1. Terms and owners

| Term | Meaning | Owner |
| --- | --- | --- |
| Host | The gear that consumes a plugin type through its bindings and calls the selected plugins. It is the `consumer_gear` in the binding key. The operating-system process is always called a process. | — |
| Plugin type | A GTS type derived from `gts.cf.toolkit.plugins.plugin.v1~`. Its version is the spec version. | The contract gear, in its SDK |
| Implementation | A plugin registered in a process, with a full GTS Instance ID, a stable `vendor`, capabilities and a typed client | The plugin gear, or the gear that integrates a library |
| Declaration | An optional registry record with the ID, version and capabilities. It holds no host settings or endpoints. | The implementation's owner |
| Binding | A host's rule with mode, selector, priority, timeout and failure policy | Host configuration |
| GTS plugin | An implementation of a plugin type, selected through bindings by the rules below | The contract gear defines the type |
| Linked provider | Code compiled into the host's crate and either chosen by a host-local key or fixed at build time as exactly one. It may use GTS IDs for its own references. | The host |
| Internal port | A trait that is not a public contract, such as a crate-private or hidden one. It is not a plugin and has no configuration contract. | The host |

A provider described as "`Single` (fixed at build time)" is linked exactly once and checked by its
host, as license-enforcement does. It is never registered or selected at runtime and has no
`plugins` entry or config key. A keyed linked provider is chosen by a local key and registers as
section 2 describes.

How a plugin is delivered, as a gear or as a library, does not determine how it is selected. A
library may implement a GTS contract, or it may give the host a factory under a local key.

The stable `vendor` belongs to the implementation and is not derived from its ID. For
`static-authn-plugin` it is `constructorfabric`, which today is the default of `config.vendor`,
while its ID segment starts with `cf`. In v1 the vendor is fixed in code. Hosts filter by `vendor`
or pin a full ID. An implementation's configurable `config.vendor` and `config.priority` survive
only until legacy publication of its ID stops ([section 5](#5-versions-and-migration)).

### 2. Registration and startup

**Startup order today.** The runtime starts gears in two groups
([`run_startup_phases`](../../../libs/toolkit/src/runtime/host_runtime.rs)). The system group runs
`pre_init`, migrations, `init`, system client wiring and `post_init`, then `start`, and serves the
system routes. Only after that does the application group begin. It runs `pre_init` and
migrations, wires the registry clients and waits at the GTS publication barrier. Once the barrier
admits every application publication, the runtime runs application `init`, wires the consumer
registrations, runs Types Registry's temporary legacy finalization and then runs application
`post_init`, REST and gRPC setup and `start`. Cluster, Types Registry, gRPC Hub and Service
Discovery are system gears. Cluster therefore finishes `post_init` and `start` before any
application gear runs `init`. System gears cannot publish GTS manifests, so the system group has no
GTS publication barrier.

**Proposed registration.** ToolKit keeps a process-local Plugin Registry, a typed view over
ClientHub that is unrelated to Types Registry, with one registration scope per startup group. A
scope is open during its group's `init`. It closes after the group's `init` and client wiring,
before the group's `post_init`. The startup order above does not change.

**Gear selection, registration and binding.** ToolKit first selects gears using
`gears.<gear>.enabled` (proposed in [#6970], default `true`). It removes disabled gears before
checking dependencies. If an enabled gear lists a disabled gear in `deps`, startup fails before
`init`. Listing a plugin in `gears.<host>.plugins` creates no such dependency.

Only enabled gears register providers during `init`. When each scope closes, ToolKit resolves
the hosts' bindings against the registrations visible in that scope. A disabled gear contributes
no client or publication, even if the binary links it.

1. A plugin gear registers its implementation in `init`. A gear that integrates a Rust library
   registers the library's implementation through the same ToolKit API.
2. ToolKit validates each registration locally, with no Types Registry publication or read. The ID
   must parse as a GTS Instance ID, its type prefix must equal the ID and version of the SDK type,
   the client must implement that type's trait, and the registering gear must be the ID's only
   owner in the process, as [`check_ownership`](../../../libs/toolkit/src/gts_publication.rs) does
   for publications. Any failure fails startup, and so does a second registration of the same full
   ID ([#6199]). Until legacy publication of the ID stops, a registration also carries the
   implementation's legacy `vendor` and `priority` for old-format selection.
3. A keyed linked provider registers under a local key for one host and provider type. A key
   repeated for the same host and type fails startup, so Cluster stops replacing a provider
   silently. The same key under another host or type is unrelated.
4. Closing a scope freezes its snapshot. ToolKit then resolves the bindings of that group's
   hosts and compares the expected IDs with the registered clients. A registry record without a
   local client, such as one a disabled gear published earlier, is never a candidate.
5. A resolution error blocks only the affected plugin type. This includes a pinned or required ID
   that has no client when the scope closes, which blocks the type without fallback. The process
   keeps running, `/readyz` returns HTTP 503, and the log names the scope, the IDs and the YAML
   paths. Calls to a blocked type fail closed with a resolution error, never `Unavailable`, and no
   member of an incomplete `Chain` or `FanOut` is called.

The two scopes differ in what they can see.

- **System scope.** It closes after system `init` and system client wiring, before system
  `post_init`. System hosts, Cluster among them, resolve against the system snapshot alone. They
  cannot depend on anything the application group contributes, because that group registers only
  after the system group has started.
- **Application scope.** It closes after application `init` and consumer wiring, before the legacy
  finalization and application `post_init`. Application hosts resolve against the frozen system
  snapshot plus the application group's own registrations.

A registration outside an open scope fails startup, for example one made in `post_init` or
`start`. An application gear may register an implementation of a GTS type that a system host also
binds. Application hosts can select it, and the system snapshot and the system bindings stay
unchanged. Two kinds of application registration still fail startup.

- A keyed provider registered for a system host, such as a Cluster provider, because that host has
  already resolved.
- A full ID that is already in the system snapshot.

Every startup error and every blocked type names its scope, `system` or `application`, together
with the IDs and YAML paths. `/readyz` details list blocked types per scope.

**Relation to the GTS publication barrier.** Local selection reads nothing from the registry, but
the application group still passes the GTS publication barrier of D21
([SPEC](../../../gears/system/types-registry/docs/p0/SPEC.md)) before its `init`. The barrier waits
for every required application publication. That includes plugin type schemas and unrelated GTS
publications, and until legacy publication stops it also includes the legacy `PluginV1` records
([section 5](#5-versions-and-migration)). Its outcomes stay as D21 defines them. While a
publication is pending within its budget, the barrier and `/readyz` stay pending and the system
group keeps serving. A refusal, an expired budget or a publisher panic fails the application group
and stops the started gears. These outcomes are separate from binding readiness. A blocked binding
never fails the group, and a failed publication is never reported as a blocked binding.

### 3. Selection and configuration

Bindings live in `gears.<gear>.plugins.<name>`, next to `config`. The host declares each short name
and ties it to one SDK type and version. In AuthN Resolver, `authentication` names the version the
host requests. Today that is `AuthNResolverPluginSpecV1`,
`gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`
([SDK](../../../gears/system/authn-resolver/authn-resolver-sdk/src/gts.rs)), which supports only
`Single`. After [#6005] it names the proposed new version, which supports `Single` and `Chain`.

Implementation settings, such as JWT validation, stay in the implementation's `config`. ToolKit
supplies defaults and each host overrides them locally. v1 has no named shared profiles. If the
host in process B sets `timeout: 5s` for X, the host in process A keeps the default.

[Section 5](#5-versions-and-migration) covers the old format, which a host leaves for all of its
plugin types at once, and the rollout.

The following table lists the normative fields in Platform 1.0. Paths are relative to
`gears.<gear>.plugins.<name>`.

| Field | Type | `single` | AuthN `chain` | Default and constraints |
| --- | --- | --- | --- | --- |
| `mode` | `single`, `chain` | required | required | No default. The host lists the modes it supports. |
| `id` | full GTS Instance ID | one of `id`, `vendor` | forbidden | Must be an instance of the declared type and version |
| `vendor` | string | one of `id`, `vendor` | forbidden | Non-empty. Filters within the declared type and version. |
| `priorities` | map of full ID to `i16` | only with `vendor` | forbidden | Non-empty. Unlisted candidates get `100` and the lowest value wins. `priority` is rejected. |
| `timeout` | duration | optional | optional | Positive. See [Timeouts](#4-composition-and-failures). |
| `on_unavailable` | `fail-closed` | optional | optional | Defaults to `fail-closed`, the only 1.0 value for every host |
| `bindings[]` | list | forbidden | required, non-empty | List order is call order |
| `bindings[].id` | full GTS Instance ID | — | required | Unique in the list |
| `bindings[].timeout` | duration | — | optional | Positive. Overrides `timeout` up or down. |

- `mode` is explicit in every entry, even when the host supports only one mode. Enum values are
  lowercase with hyphens, as in `fail-closed`.
- A duration is a string of digits followed by the unit `ms`, `s` or `m`, such as `500ms` or `5s`.
  Zero, negative values, bare numbers and other units are rejected.
- Unknown fields in an entry or in `bindings[]` are rejected, and so are empty `bindings` and
  `priorities`.
- Once a host has a `plugins` section, every plugin type the host requires needs an entry. An
  optional type may be omitted, and the host then has no binding for it.
- A pinned `id` applies even to an optional dependency. If the ID has no client when the scope
  closes, the type is blocked without fallback. A call that ends `Unavailable` later follows
  `on_unavailable` ([section 4](#4-composition-and-failures)).
- `vendor` picks the candidate with the lowest priority. A tie at the minimum, including two
  defaults of 100, blocks the type.
- An AuthN `Chain` holds exactly the listed IDs. A newly linked plugin stays out until it is listed.
- Each `(consumer_gear, plugin_type, plugin_id)` triple has at most one binding ([#6199]). Hosts
  that share a client keep their own settings.

The first entry below pins `Single` with today's AuthN v1 type. The second selects `Single` by
vendor, and its name `tenants` is illustrative.

```yaml
gears:
  authn-resolver:
    plugins:
      authentication:
        mode: single
        id: "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.static_authn_resolver.plugin.v1"
  tenant-resolver:
    plugins:
      tenants:
        mode: single
        vendor: "constructorfabric"
        timeout: 5s
        priorities:
          "gts.cf.toolkit.plugins.plugin.v1~cf.core.tenant_resolver.plugin.v1~cf.builtin.static_tenant_resolver.plugin.v1": 10
```

ToolKit skips validation of a disabled host's `plugins` section. For enabled hosts, errors that
can be detected from the file fail startup. Errors that depend on registrations block the type
and hold readiness, as section 2 describes.

| Input | Class | Report |
| --- | --- | --- |
| `mode` missing or unsupported | startup | `gears.authn-resolver.plugins.authentication.mode` |
| Unknown short name or field, or empty `bindings` or `priorities` | startup | The path |
| `plugins` present but a required type has no entry | startup | The missing `gears.<gear>.plugins.<name>` |
| `id` with `vendor`, `priorities` with `id`, `priority` anywhere, or `vendor` or `priorities` in `chain` | startup | Both paths |
| `id`, `bindings[].id` or `priorities` key of another type or version, such as `…authz_resolver.plugin.v1~…` | startup | The path, the expected type and the actual type |
| Zero, negative or unitless duration | startup | The path |
| Repeated ID in `bindings`, or a repeated triple | startup | Both paths |
| `on_unavailable` other than `fail-closed` (any host in 1.0, and always for AuthN and AuthZ) | startup | The path |
| `plugins` together with an operator-set old selector key of the same host | startup | Both paths |
| Pinned or chained ID without a client | blocked | The scope, the ID and the path |
| `priorities` key naming no registered candidate of that vendor | blocked | The scope and the key path |
| Tie at the minimum priority, or no candidate for a required type | blocked | The scope, the candidate IDs and the `vendor` path |

### 4. Composition and failures

**Outcomes.** A plugin call ends in one of four outcomes.

- `Decided` is a final answer, such as AuthN `Authenticated` or `Issued`.
- `NotApplicable` means the plugin does not handle this input. For AuthN it is the plugin-only
  outcome described below.
- `Rejected` is a refusal by the plugin, including any business rejection. ToolKit never turns it
  into `Unavailable`, a retry or a fallback.
- `Unavailable` covers a call timeout, an explicit availability error from the plugin and a
  transport failure. Following [#6194], it also covers a client lost after a successful
  resolution, and with remote proxies ([#6681]) a failed remote readiness check and an open circuit
  breaker. These are call failures. They add no readiness rule and never change a snapshot. A
  client missing when the scope closes is a resolution error, which blocks the type
  ([section 2](#2-registration-and-startup)).

Any other error and any panic stop the call, and the host fails closed. They are never treated as
`Unavailable`.

| Mode | Release | `Decided` | `NotApplicable` | `Rejected` | `Unavailable` |
| --- | --- | --- | --- | --- | --- |
| `Single` | 1.0 | Returned | Returned to the host. AuthN maps it to `Rejected`. | Returned | `on_unavailable` applies |
| `Chain` | AuthN in 1.0, others later | Stops the chain and is returned | Only an explicit plugin `NotApplicable` advances. After the last binding, AuthN rejects. | Stops the chain | Stops the chain. A future `skip` ([#6194]) may advance non-security chains, never AuthN or AuthZ. |
| `Routed` | after 1.0 ([#6195]) | Returned | With no key match nothing is called, there is no fallback and the type stays ready | Returned | `on_unavailable` applies |
| `FanOut` | after 1.0 ([#6195]) | All members are called and the host combines the answers | Combined | Combined by the host's rule | Handled by the host's rule |

**AuthN `Chain` contract.** Today `AuthenticationOutcome` has only `Authenticated` and `Rejected`,
and the plugin trait returns that public type
([models](../../../gears/system/authn-resolver/authn-resolver-sdk/src/models.rs),
[contract](../../../gears/system/authn-resolver/authn-resolver-sdk/src/contract.rs)). OIDC would
reject a static token, so a chain could never reach the static plugin. Adding a variant to the
public, serde-tagged type would break N−1 remote clients, which fail on unknown tags. The chain
therefore works as follows.

- 1.0 adds a plugin-only outcome that can carry `NotApplicable`. It never crosses
  `AuthNResolverApi`. After the last binding the resolver maps it to `Rejected`, and a `Single`
  binding maps it the same way.
- The new outcome breaks the plugin trait, so it ships as a new AuthN plugin spec version per
  [#6203]. [#6005] owns it together with [#6006], so the trait changes once. `Chain` accepts only
  bindings of that version. `Single` may stay on v1 until AuthN Resolver requests the new version.
- `authenticate` advances only on an explicit `NotApplicable`. `Rejected`, any error (including
  `Unimplemented`), a timeout and a panic stop the chain, which then fails closed.
- `exchange_client_credentials` is a non-idempotent write. It advances only on an explicit
  `NotApplicable` returned before the plugin attempts an exchange. `Unimplemented` is an error and
  stops the chain. Once a plugin has attempted an exchange, ToolKit never replays the exchange on
  that plugin or a later one, whatever the result, including a timeout.

In the following AuthN `Chain`, OIDC is called first. The IDs show the shape of the new spec
version with today's segments, and #6005 fixes the exact type ID.

```yaml
gears:
  authn-resolver:
    plugins:
      authentication:
        mode: chain
        timeout: 5s
        bindings:
          - id: "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v2~cf.builtin.oidc_authn_resolver.plugin.v1"
            timeout: 2s
          - id: "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v2~cf.builtin.static_authn_resolver.plugin.v1"
```

**`Routed` (illustrative, after 1.0).** The host extracts a key, for example `api-key` from a
credential prefix, and ToolKit matches it exactly. A binding may carry several keys, and a key that
appears on two bindings blocks the type. AuthN rejects a request that matches no key.

**`FanOut` (illustrative, after 1.0).** The operator sets the mode and optionally a timeout, never
the member list. Enabled gears declare Resource Group guards and Account Management hooks in the
process, and ToolKit checks them when the application scope closes. An empty set is valid. A
declared ID without a client blocks the whole set, so a deletion never runs with a hook missing.
When all members are present, all are called and the host documents how it combines their answers.
In Account Management an unreachable tenant hook returns 503 on soft-delete and defers hard-delete.

The sketch below shows the configuration shape after 1.0. Platform 1.0 rejects it, because
`routed`, `fan-out` and `keys` are not part of the 1.0 fields.

```yaml
# After 1.0. Platform 1.0 rejects this file.
gears:
  authn-resolver:
    plugins:
      authentication:
        mode: routed
        bindings:
          - id: "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v2~cf.builtin.static_authn_resolver.plugin.v1"
            keys: ["api-key"]
  resource-group:
    plugins:
      membership_guards:
        mode: fan-out
  account-management:
    plugins:
      tenant_lifecycle_hooks:
        mode: fan-out
        timeout: 20s
```

**Timeouts.** A call uses the first value that is set among `bindings[].timeout`, `timeout`, the
host's operation limit and a ToolKit fallback of `30s`, which this ADR proposes. The operation limit
and the remaining request time also cap it. For example, with a type timeout of 5 s, a binding
timeout of 10 s, an operation limit of 30 s and 7 s left on the request, the call gets 7 s.
Without `timeout`, Account Management keeps 5 s for the delete check and 60 s for cleanup
([source](../../../gears/system/account-management/account-management/src/infra/tenant_lifecycle.rs)).
With `timeout: 20s` it uses 5 s and 20 s.

In a `Chain` the remaining request time is recomputed before each call. When the request deadline
expires, ToolKit cancels the current call and stops, so neither the next binding nor a fallback
runs. When only the call timeout expires, `on_unavailable` applies. Without a request deadline the
sum of the call limits bounds the chain, and there is no `chain_timeout`.

**Cancellation safety.** ToolKit may drop a plugin call's future at any `.await` when the call
times out or the request deadline expires. Each async plugin method must document this contract.
Implementations must leave shared state consistent at every suspension point. For example, an
auth plugin can fetch a new token before replacing the entire cache entry in one step ([#6975]).
Cancellation does not undo a request the plugin has already sent.

**Failure policy.** `fail-closed` is the default and the only 1.0 value for every host. AuthN and
AuthZ never allow another value. After 1.0 a binding may override its type's policy within limits
the host sets ([#6194]), and a future `skip` may then let `Unavailable` advance a non-security
chain. `Rejected` always stops.

**Fallback (after 1.0).** A fallback applies on `Unavailable` and to an optional dependency that is
not pinned and has no candidate. It never applies on `Rejected` or to a pinned or required ID
without a client. The host decides which dependencies are optional and which stubs exist. The
operator names a stub explicitly, and the host logs the choice once at startup. [#6194] settles the
syntax. The [Ledger](../../../gears/bss/ledger/ledger/src/module.rs) stub and the Account
Management [no-op IdP](../../../gears/system/account-management/account-management/src/infra/idp/lazy.rs)
become such stubs. With a stub named, `Single` by `vendor` with no candidate for an optional
dependency uses the stub and does not block. Duplicates, ties, a malformed or mistyped ID and an
unknown stub name stay errors.

**Caches.** Three caches stay separate.

- **Candidate snapshots.** Each registration scope freezes its candidates when it closes
  ([section 2](#2-registration-and-startup)). The snapshots stay immutable until restart
  ([#6179]).
- **Resolved bindings**, one per host and plugin type, owned by the Plugin Registry. When a call
  returns `Unavailable`, ToolKit invalidates the binding for later requests ([#6194]). The next
  request re-resolves it from the same frozen snapshots and the host's current rules, so in 1.0
  it is expected to return the same binding. Re-resolution changes the outcome only once fallback
  ([#6194]) or remote proxies ([#6681]) exist. The failed request is not retried, and in AuthN or
  AuthZ it is never passed to another binding. This replaces `GtsPluginSelector` and mini-chat's
  `reset()` in migrated hosts. Hosts not yet migrated keep their own mechanisms.
- **Plugin-internal caches**, such as AuthN token reuse under `CachePolicy`, stay inside the plugin.
  Neither invalidation nor re-resolution touches them.

Remote proxies add their own invalidation rules in [#6681].

### 5. Versions and migration

**Spec versions.** Per [#6203], a host requests one spec version, and an implementation registers
one ID for each version it serves. An old version stays for at least one minor release after the
new one ships. From 1.0 plugin SDK crates follow SemVer, and every breaking trait change, including
the AuthN `NotApplicable` outcome, needs a new spec version.

**Migration releases.** Hosts migrate on their own schedules (see the appendix). For a given host,
N is the first release in which that host selects as this ADR describes, and N−1 is the release
before it. A host that has not migrated yet behaves as an N−1 host below, even in a newer binary.
A legacy reader is any N−1 host, or any client outside this repository, that still reads
`PluginV1` records.

**Registry Phase 9 boundary.** A host's N/N−1 boundary is independent of Types Registry Phase 9,
which introduces the publisher guard (T44 and T45). Phase 9 forbids older writers and pre-Phase-9
registry binaries on a migrated database, and rolling the registry back below Phase 9 is
unsupported ([SPEC](../../../gears/system/types-registry/docs/p0/SPEC.md), Introduction
(Phase 9)). Mixed N−1/N rollouts and rollbacks are therefore supported only between releases on
the same side of Phase 9 as the database. When Types Registry is embedded in the process, rolling
back the binary also rolls back the registry, so the same rule applies to that process.

**Legacy records.** The plugin gear that publishes a legacy `PluginV1` instance today keeps
publishing it from its own config. Its `config.vendor` and `config.priority` feed that record and
old-format selection, and nothing else. N hosts ignore the record's contents. Every process and
release that publishes an ID keeps the same aligned legacy `vendor` and `priority` for it, until
every legacy reader of that ID has migrated and its rollback window has expired. No record is
deleted earlier.

Keep the plugin gear enabled in each process where a legacy reader or rollback target may select
its ID. Disabling the gear stops local registration and publication but leaves the stored record
intact. A reader that checks for a local client may then choose a different plugin. A reader that
skips the check may select the ID and fail on lookup. Publishing from another process cannot
supply the missing local client.

Every process that runs X's publishing gear can still update the same record for X.
The publisher version is the publishing gear's crate version, which the
`gts_publication` macro stamps from `CARGO_PKG_VERSION`. It is not the platform release, so two
releases can carry the same version. What a publication writes depends on the stored record and on
the registry's publisher guard, tasks T44 and T45 in the
[Types Registry plan](../../../gears/system/types-registry/docs/p0/todo.md).

- **Today.** The SDK compares each document with the stored record first. A live record with the
  same content counts as admitted and is not sent, and when every document matches nothing is
  submitted. Only differing or missing documents are written. The guard is not implemented, and
  the REST and local adapters omit the publisher. The last differing write wins whatever its
  version, including one from a rolled-back process.
- **Planned, with T44 and T45 deployed together**
  ([SPEC](../../../gears/system/types-registry/docs/p0/SPEC.md), publication ordering). The server
  refuses a new write without a publisher with `400`. The T45 SDK submits every document, matching
  ones included. A row that no publisher has claimed yet is claimed by its first publication. An
  equal version with identical content is `unchanged`, and with different content it can still
  overwrite, subject to CAS. A lower version is `superseded` and nothing is written, even for
  identical content. A superseded offer of a live record starts with a warning. What a superseded
  offer of a deleted record does is an open decision in the plan, although SPEC still says it fails
  readiness. This ADR does not depend on that outcome.

Aligned legacy values keep legacy readers stable in both cases.

The GTS publication barrier holds application `init` of an N host until the registry admits
all required publications from enabled gears, including any legacy records they still publish
([section 2](#2-registration-and-startup)).

| Scenario | N−1 host | N host |
| --- | --- | --- |
| Empty registry | The GTS publication barrier holds application `init` until every required publication, including the legacy records, is admitted. Plugin lookup then reads the registry lazily (D21). | The same barrier holds application `init`. Selection then runs locally. |
| Publication refused, budget expired or publisher panic | The application group fails (D21) | The application group fails (D21). No binding is reported as blocked. |
| Filled registry | Reads the record as today | Ignores the record's contents |
| Restart of either process | Reads the stored record, which is stable only if all publishers agree | Makes the same local choice |
| Rollback from N to N−1 on the same side of Phase 9 | Runs on the restored old-format file. Before Phase 9 it publishes as today. After Phase 9 a lower-version offer is `superseded`, and it starts with a warning only while the record is live. It then reads whatever record is stored. | — |

**Old configuration format.** For one minor release after its N, a host without a `plugins`
section reads its old selector keys, such as `config.vendor`. It takes each implementation's legacy
`vendor` and `priority` from the implementation's in-process registration and never from the
registry, and it logs a deprecation warning. Old values stay in effect, including Keycloak's
default of 50 ([config](../../../gears/system/account-management/plugins/keycloak-idp-plugin/src/config.rs)).
Today the first listed candidate wins a tie at the minimum priority
([`toolkit::plugins`](../../../libs/toolkit/src/plugins/mod.rs)). In an N host the same tie blocks
the type and `/readyz` returns 503 ([#6192]). The static and OIDC AuthN plugins, for example, both
default to `constructorfabric` and 100. Firebase AuthN defaults to `constructorfabric` and 25, so
today it wins wherever its client is registered.

The format applies to the whole host. A host with a `plugins` section uses the new format for every
plugin type it hosts, and the section is validated in full. A host without one uses the old format
for every type. Hosts with several types, such as Account Management and mini-chat, cannot mix the
two formats across their types.

ToolKit detects mixing by key presence before defaults apply. The serde default `vendor` of
[AuthN Resolver](../../../gears/system/authn-resolver/authn-resolver/src/config.rs) therefore does
not conflict with `plugins`, while an operator-set `config.vendor` does. `config.rest` and
`config.jwt` stay valid, because only host-side selector keys conflict. An implementation's own
`config.vendor` and `config.priority` stay valid until its publication stops, and a host in the new
format does not use them for selection.

An operator who overrode `vendor` on both the host and the implementation keeps the same selection
under the old format. On conversion, that operator pins the plugin with `id`, because the stable
vendor no longer matches the override.

**Rollout.** The old [`GearConfig`](../../../libs/toolkit/src/bootstrap/config/mod.rs) rejects
unknown fields, so an N−1 binary fails to start on a file with `plugins`. With a shared
configuration, a rolling upgrade therefore runs in three steps.

1. Before the upgrade, the operator confirms that N and every rollback target are on the same side
   of Phase 9 as the database. Before changing any shared values, verify that one ranking
   preserves the intended selection for every legacy reader and rollback target. Each must
   have a unique winner at the lowest priority among its candidates. If no such ranking exists,
   stop the rolling upgrade before changing any publisher.
   Set the same legacy `vendor` and `priority` on all publishers of each ID. For example, static
   and OIDC AuthN both default to `constructorfabric` and 100, and where Firebase has no client
   today the first one listed wins. If all readers and rollback targets need static, it gets
   `config.priority: 10` in every process that runs it, and OIDC keeps 100 everywhere. The same
   change removes the tie that an N host on the old format would block.
   Keep the shared legacy `vendor` and `priority` for each ID unchanged until every legacy reader
   of that ID has migrated and all their rollback windows have closed. A host can switch to a
   different plugin in step 3 through its local binding while the shared values stay fixed.
2. Roll out N binaries on the old format, and wait until no N−1 replica remains.
3. Convert the host's file. Add its `plugins` section and remove its operator-set old selector
   keys in the same change. [Flight Control](../../../config/oop-flight-control.yaml), for example,
   sets `config.vendor` on `authn-resolver` explicitly, so its conversion deletes that key.
   To preserve the selection in `Single`, pin the plugin by its full `id` or use its stable
   `vendor` with local `priorities` that give it the unique lowest priority. In the two-plugin
   example from step 1, pin static or set `vendor: constructorfabric` and assign 10 to the full
   static ID in `priorities`. OIDC defaults to 100. With `vendor` alone both default to 100 and
   the tie blocks AuthN.

A rollback runs in the reverse order. Restore the old-format file first, then roll back the
binaries. Keep the original file for this purpose. A rollback is supported only to a compatible
release on the same side of Phase 9 as the database, whether the registry runs separately or is
embedded in the process. The operator checks this before the target starts and rejects an
incompatible target without starting it. No runtime gate enforces this rule, and a start that
submits nothing proves no compatibility.

- **Before Phase 9 (today).** The target publishes as it does today, and any differing document it
  writes replaces the stored one.
- **After Phase 9 (planned).** The target sends the publisher and submits every document. An offer
  with a lower version is `superseded`, and the target starts with a warning only while the record
  is live.

Before relying on a supported rollback, the operator rehearses it against a copy of the actual
registry. A pre-Phase-9 writer is never run against a migrated database, not even in a rehearsal.

**End of legacy publication.** A plugin gear stops publishing an ID only when the condition under
"Legacy records" holds ([#6193]). No code at `0faa22e73` validates references to embedded
`PluginV1` instances, so clients outside this repository must be surveyed first. The GTS
publication barrier then no longer waits for that record. It still waits for plugin type schemas
and every other required publication of the application group, so a registry outage can still
delay application `init`.

**D21 and D22.** D22 says that plugin selection uses current registry snapshots. This ADR removes
embedded selection from that rule and leaves schema validation unchanged. D21 still gates
application `init` on required publications. Its rule that a plugin binds in `init` after its
instance is admitted stops applying to an ID once its legacy publication ends. The SPEC amendment
for both and the per-host migration belong to [#6193].

### Consequences

- AuthN, AuthZ and Tenant Resolver drop registry selection in 1.0. Hosts with their own loops move
  to ToolKit modes or record in [#6195] why they keep them.
- AuthN plugins move to the new spec version before they can join a `Chain`. While v1 is still
  supported ([#6203]), they also register their v1 ID.
- Cluster registers its providers during system `init`, where today it assembles them in `start`.
  It resolves its cells from the system snapshot, and a duplicate cell fails startup.
- After 1.0, with `FanOut`, Resource Group reports not ready on a missing guard client, where today
  it fails startup. Account Management then checks hook clients once, when the application scope
  closes, and stops checking them on every call.
- After 1.0, with fallback, Ledger and Account Management keep their stubs only when configured.
- An N host on the old format blocks a priority tie that today goes to the first listed candidate.
  Step 1 of the rollout removes such ties first.
- Application startup still depends on Types Registry through the GTS publication barrier, before
  and after legacy publication stops. This ADR removes that dependency from selection only.
- The [License Resolver e2e](../../../testing/e2e/gears/license_resolver/test_license_surface_registered.py)
  reads `vendor` and `priority`, and the [Event Broker stand](../../../testing/e2e/suites/event_broker/topology.py)
  waits for AuthN, AuthZ and Tenant Resolver records. Both keep passing until legacy publication of
  those IDs stops.

### Confirmation

- Restart processes A and B, whose hosts bind X differently, in both orders. Each keeps its choice
  ([#6199]). Two hosts in one process bind X with different timeouts, in both registration orders,
  and each call uses its own host's timeout.
- Scopes. Cluster resolves before any application gear runs `init`, and its result is the same
  whether or not an application gear links another candidate. An application host sees both system
  and application candidates. An application implementation of a GTS type that a system host also
  binds is selectable by application hosts, while the system snapshot and system bindings stay
  unchanged. A registration from `post_init` or `start`, an application keyed provider for Cluster
  and an application registration that repeats a system ID each fail startup with an error that
  names the scope.
- `Single`. A tie at 100 blocks the type. A pinned ID without a client when the scope closes blocks
  it without fallback. A timeout, an explicit availability error and a transport failure each end
  as `Unavailable` and fail closed. Any other error and a panic fail closed without being reported
  as `Unavailable`, and a business rejection is returned as `Rejected`. Duplicate IDs fail startup,
  and so does a key repeated for the same host and provider type.
- `Chain` `[Z, A]` calls Z first in any registration order. Only an explicit `NotApplicable` moves
  on, and `Rejected`, `Unavailable`, any error and a panic stop the chain. With `7s` remaining, a
  `10s` binding gets `7s`, and after the deadline the next plugin is not called.
- AuthN `[OIDC, static]`. OIDC returns `NotApplicable` for an opaque token and static decides. OIDC
  returning `Rejected` never reaches static. When every binding returns `NotApplicable`, the public
  API returns `Rejected`, and no public response or wire type carries `NotApplicable`.
- AuthN exchange. `Unimplemented` from the first binding stops the chain. An error or timeout after
  an attempted exchange is not replayed on any binding.
- Caches. `Unavailable`, including a client removed after a successful resolution, invalidates the
  resolved binding, as a log entry or metric shows. The failing request fails closed, the next
  request re-resolves from the same snapshots, and `/readyz` and the snapshots do not change.
  Binding invalidation leaves plugin-internal caches untouched.
- Validation. `timeout: 0s`, `timeout: 5`, an unknown field, `bindings: []`, a `priorities` key of
  another type, `id` with `vendor`, an `on_unavailable` other than `fail-closed`, a `plugins`
  section without a required entry, and `plugins` next to an operator-set `config.vendor` each fail
  startup and report the path. A `priorities` key that names no registered candidate blocks the
  type. A disabled host with `timeout: 5` in its `plugins` section does not block startup.
- Disabled AuthN provider. Pin the v1 ID of `static-authn-plugin` in `Single` and leave the
  same ID in Types Registry. Disable the gear with no hard dependency on it and no other client
  for that ID. The host starts, the binding is blocked and `/readyz` returns 503.
- Incomplete AuthN `Chain`. Configure `[OIDC, static]` with the new spec version and register
  only OIDC. `/readyz` returns 503 and calls fail with a resolution error before OIDC runs.
  After a restart with both clients the host is ready.
- Cancellation. A call to a plugin that refreshes a cached token is dropped at each `.await` in
  turn. The cache then holds the old token or the new one, and ToolKit runs no rollback.
- `FanOut`, after 1.0. With no declarations the set is empty, the host is ready and no hook runs. A
  declared ID without a client returns 503 on `/readyz`, and no member is called. A hook that fails
  during a call returns 503 on soft-delete and defers hard-delete.
- Old format. A shared custom vendor keeps the same ID and logs a warning. A tie at the minimum
  blocks the type in an N host and `/readyz` returns 503. A mixed file reports both paths. A host
  with several types uses one format for all of them.
- GTS publication barrier. With legacy records pending within budget, an N host holds application
  `init` and `/readyz` while the system group serves. A refused publication or an expired budget
  fails the application group. With every publication admitted, a blocked binding keeps the process
  running with 503 and does not fail the group.
- Upgrade and rollback. N−1 and N hosts against an empty and a filled registry, each restarted,
  behave as the scenario table states. N binaries run on the old file beside N−1 replicas on the
  same side of Phase 9. A host that has not migrated still finds the records of its IDs after
  other hosts have migrated.
- AuthN conversion. With only static and OIDC, the aligned legacy priorities of 10 and 100 select
  static on both N−1 and N with the old file. After conversion, verify that each alternative
  selects static. Test once with its full `id` and once with `vendor: constructorfabric` and a
  local priority of 10 for static. With `vendor` alone, the tie blocks AuthN and `/readyz`
  returns 503.
- Staged migration. If setting static to 10 would switch a legacy reader or rollback target
  away from OIDC, the operator rejects that change before publication. In a separate run, both
  hosts initially select static. A pins static and B switches to OIDC locally. Keep the shared
  priorities at 10 for static and 100 for OIDC. Roll back each host in turn using its old file
  and a compatible N−1 binary. Each returns to static on rollback. Rolling back A leaves B's
  local choice of OIDC intact.
- Rollback, after the file is restored, to a release on the same side of Phase 9. Before Phase 9, a
  matching record is not resubmitted and a differing one is replaced. After Phase 9, a lower
  version is `superseded` and the target starts with a warning while the record is live. The
  operator's check rejects a target from the other side of Phase 9, including one with an embedded
  registry, before it starts.

## Pros and Cons of the Options

| Criterion | 1. Global settings | 2. Mandatory declarations | 3. Local selection |
| --- | --- | --- | --- |
| A and B choose independently | No, the last writer wins | Yes | Yes |
| Ownership | Every process may need write access | One owner per declaration | One owner per ID, checked in the process |
| Selection | Reads the registry | Reads declarations from the registry | Local, from the frozen scope snapshots |
| Application startup (GTS publication barrier) | The barrier waits for plugin records and other required publications | The barrier waits for every declaration and other required publications | The barrier waits for each legacy record until its publication stops, and always for schemas and other required publications |
| Upgrades | Unchanged | Every record is published first | Hosts migrate one by one, and each legacy record is kept until all its readers have migrated and their rollback windows have expired |
| Remote discovery | Possible | Ready | Declarations are added later ([#6681]) |

## More Information

This ADR changes the following earlier decisions.

- **[#6191].** The identity `(type, vendor/name, version)` becomes the full GTS Instance ID, with
  `vendor` as an attribute. Only the owner publishes, and only an optional declaration, apart from
  the legacy records kept during migration ([section 5](#5-versions-and-migration)). A host limits
  selection with `id` or `bindings`.
- **[#6179], [#6192].** These order candidates by `(priority, gts_id)`. In `Chain` the `bindings`
  list alone sets order and membership, because priorities could reorder a chain by accident and ID
  sorting would tie the order to naming. The #6192 test "a tie in `Chain` mode (stable order)" now
  expects YAML order, so `[Z, A]` calls Z first.
- **D21 and D22.** D22 no longer covers embedded selection. D21 keeps gating application `init` on
  required publications, and its bind-after-admission rule ends per ID with legacy publication
  ([section 5](#5-versions-and-migration)).
- **Guide path.** `docs/TOOLKIT_PLUGINS.md`, named in [#6191] and [#6203], was merged into the
  [ClientHub and plugins guide](../../toolkit_unified_system/03_clienthub_and_plugins.md#plugins),
  which links this ADR. The acceptance criteria of both issues need the new path.

The timeout rules follow prior art. [ASP.NET Core][aspnet] applies a global policy to endpoints that
set none and signals `RequestAborted`. [Spring MVC][spring-mvc] and
[Spring Cloud Gateway][scg] override the timeout per task and per route.
[.NET HttpClient][httpclient] combines a 30 s total with 10 s per attempt. [gRPC][grpc] subtracts
elapsed time from deadlines. Spring Security's [`ProviderManager`][provider-manager] orders
providers without per-provider timeouts.

## Traceability

- Epic [#6179], requirements [#6191], [Aviator proposal][aviator]
- Selection [#6192], migration [#6193], failures [#6194], composition [#6195], contracts [#6197],
  duplicates [#6199], remaining hosts [#6202], versions [#6203]
- AuthN [#6005], [#6006], [#6007], AuthZ [#6196], Event Broker [#5765], out of process [#6681]
- Outside #6179, graph-storage [#4873] and file-parser [#3332]
- [Types Registry D21/D22](../../../gears/system/types-registry/docs/p0/SPEC.md),
  [startup order](../../../libs/toolkit/src/runtime/host_runtime.rs)

## Appendix: host inventory

The inventory was checked at `0faa22e73`. Types omit the `gts.cf.toolkit.plugins.plugin.v1~`
prefix. "Unchecked helper" means `choose_plugin_instance`, which may pick an ID without a local
client. "Registered helper" means `choose_registered_plugin_instance`. "Binds admitted manifests"
means the plugin publishes through `gts_publication` and binds with `bind_plugin_instances`.
Cluster is the only host here in the system group. Every other host is an application gear.

The Kind column gives the [#6197] contract kind proposed for each eligible GTS type. A Backend may
later run in another process. An Extension must share its host's process or transaction. "Open"
means #6197 has not decided the kind yet. The column does not commit to a transport, since every
plugin stays in its host's process in 1.0. Only AuthN's plugin trait is a contract today
(`AuthNResolverPluginBackend`). Linked providers are local Extensions, and internal ports have no
kind. In the Plan column, "1.0" and "next" (gears-platform-next) come from the
2026-12-03 updates on [#6193] and [#6202], and "after 1.0" for [#5765] comes from the epic.
"Unscheduled" means no plan is recorded. This ADR does not accept any schedule. [#4873] and [#3332]
have been outside #6179 since its 2026-12-16 update. The proposals cited for them are in the issue
descriptions.

| Host | Type or key | Kind | Today | Target mode | Plan | Issue |
| --- | --- | --- | --- | --- | --- | --- |
| authn-resolver | `cf.core.authn_resolver.plugin.v1~`, plus a new version for `NotApplicable` | GTS, Backend | Registered helper on registry vendor and priority. OIDC publishes but binds its client by hand. | `Single` or `Chain` | 1.0 | [#6192], [#6193], [#6005], [#6006], [#6007] |
| authz-resolver | `cf.core.authz_resolver.plugin.v1~` | GTS, Backend | Registered helper | `Single`, with combining later | 1.0 | [#6193], [#6196] |
| tenant-resolver | `cf.core.tenant_resolver.plugin.v1~` | GTS, Backend | Registered helper. AM also implements it. | `Single` | 1.0 | [#6193] |
| cluster | `(profile, primitive)` cell. The spec `cf.core.cluster.plugin.v1~` is unused. | Linked, Extension | [Last write wins](../../../gears/system/cluster/cluster-sdk/src/registration.rs) | `Single` per cell, resolved in the system scope. A duplicate cell fails startup. | 1.0 | [#6199], [#6202] |
| oagw | Auth, guard and transform plugins by ID in `gts.cf.core.oagw.*` | Linked, Extension | [Built-in map](../../../gears/system/oagw/oagw/src/infra/plugin/registry.rs) with its own [types](../../../gears/system/oagw/oagw/src/domain/type_catalog.rs) | In 1.0, a linked provider looked up by its stored plugin ID as a local key, and outside crates register. ToolKit `Routed` only after 1.0. | 1.0 | [#6202] |
| credstore v1 | `cf.core.credstore.plugin.v1~` | GTS, Backend | Unchecked helper. The static plugin binds its client by hand in `init`. | `Single` | Unscheduled | [#6193], [#6203] |
| credstore v2 | `cf.core.credstore.plugin.v2~` | GTS, Backend | Registered helper. The static and Vault plugins bind admitted manifests. | `Single` | Unscheduled | [#6193], [#6203] |
| usage-collector v1 | `cf.core.uc.plugin.v1~` | GTS, Backend | Registered helper, with the unchecked helper only for diagnostics. ClickHouse and TimescaleDB bind admitted manifests. | `Single` | Unscheduled | [#6193], [#6203] |
| usage-collector v2 | `cf.core.uc.plugin.v2~` | GTS, Backend | SDK type only. No host selects it. | `Single` once a host requests it | Unscheduled | [#6203] |
| license-resolver | `cf.core.license_resolver.plugin.v1~` | GTS, Backend | Registered helper, with the unchecked helper only for diagnostics. The static plugin and license-enforcement bind admitted manifests. | `Single` | Unscheduled | [#6193] |
| license-enforcement | `GrantAdmissionPluginV1` | Linked, Extension | Linked through `inventory`. `init` fails unless exactly one is linked ([ADR-0001](../../../gears/system/license-enforcement/docs/ADR/0001-cpt-cf-license-enforcement-adr-compile-time-admission.md)). | `Single` (fixed at build time), with no runtime choice, `plugins` entry or config key | Unscheduled | — |
| license-enforcement | `GrantEvaluatorV1` | Linked, Extension | Linked through `inventory`. `init` fails unless exactly one is linked ([ADR-0003](../../../gears/system/license-enforcement/docs/ADR/0003-cpt-cf-license-enforcement-adr-compile-time-evaluator.md)). | `Single` (fixed at build time), with no runtime choice, `plugins` entry or config key | Unscheduled | — |
| quota-resolver | `cf.core.quota_resolver.plugin.v1~` | GTS, Backend | Registered helper. quota-enforcement implements it and binds admitted manifests. | `Single` | Unscheduled | [#6193] |
| quota-enforcement | `cf.core.qe.storage_plugin.v1~` | GTS, Extension | Registered helper, with the unchecked helper only for diagnostics. The storage plugin binds admitted manifests. | `Single` | Unscheduled | [#6193] |
| quota-enforcement | `cf.core.qe.notification_sink.v1~` | GTS, Backend | Own loop over all sinks | `FanOut` | Unscheduled | [#6195] |
| admission-control | `cf.core.admission_control.engine.v1~` | GTS, Backend | An [optional `instance_id`](../../../gears/system/admission-control/admission-control/src/infra/engine.rs) filters the registry listing, then the registered helper selects by vendor. policy-engine binds admitted manifests. | `Single` by `id` or `vendor` | Unscheduled | [#6192], [#6193] |
| account-management | `cf.core.idp.plugin.v1~` | GTS, Backend | Registered helper by vendor, with a no-op if `idp.required: false`. Keycloak has priority 50. | `Single` with an explicit fallback | Unscheduled | [#6193], [#6194] |
| account-management | `cf.core.am.principal_lifecycle_hook.v1~` | GTS, open | [Listed on every call](../../../gears/system/account-management/account-management/src/infra/hook_discovery.rs), and every client is required | `FanOut` from local declarations | Unscheduled | [#6195], [#6197] |
| account-management | `cf.core.am.tenant_lifecycle_hook.v1~` | GTS, open | Same, with a 5 s delete check and 60 s cleanup | `FanOut` from local declarations | Unscheduled | [#6195], [#6197] |
| resource-group | `cf.core.rg.membership_guard.v1~` | GTS, Extension | [Manifest IDs](../../../gears/system/resource-group/resource-group/src/infra/membership_guard.rs). Guards must run in RG's process, and a missing client fails startup. | `FanOut`, reporting not ready on a missing client | Unscheduled | [#6195]. No issue is identified for the readiness change. |
| bss-ledger | `cf.bss.rate_provider.plugin.v1~` | GTS, Backend | Registered helper, with the unchecked helper only for diagnostics. A stub takes over on any failure. rate-provider implements the type. | `Single` with an explicit fallback | Unscheduled | [#6193], [#6194] |
| rate-provider | `cf.bss.rate_provider_source.plugin.v1~` | GTS, Backend | Registry listing by vendor, ordered by `(priority, id)` and rediscovered between calls. Its [own loop](../../../gears/bss/rate-provider/rate-provider/src/domain/composite.rs) advances on errors. Sources bind admitted manifests. | `Chain`. Advancing on errors needs a future `skip`. | Unscheduled | [#6194], [#6195] |
| mini-chat | `cf.core.mini_chat_audit.plugin.v1~` | GTS, Backend | Registered helper. The plugin is optional, and the host resets its cache when the client is missing. | `Single`, optional | Unscheduled | [#6193], [#6194] |
| mini-chat | `cf.core.mini_chat_model_policy.plugin.v1~` | GTS, Backend | Registered helper | `Single` | Unscheduled | [#6193] |
| chat-engine | `ChatEngineBackendPlugin` by stored `plugin_instance_id` | Linked, Extension | [Scoped lookup](../../../gears/chat-engine/chat-engine/src/domain/service/plugin_service.rs) that returns `NotFound` on a miss | `Routed` by stored ID. IDs stay stable. | next | [#6202] |
| bss approvals | `ApprovalSourceV1` by source name | Linked, Extension | [Reads every source](../../../gears/bss/approvals/approvals/src/domain/read.rs) | `FanOut`. A duplicate name fails startup. | next | [#6202] |
| event-broker | Storage backend provider | Linked, Extension | [Fixed list](../../../gears/system/event-broker/event-broker/src/module.rs) | `Single` per configured backend, open to outside backends | after 1.0 | [#5765] |
| graph-storage | [`GraphStoreV1` and `GraphEngineV1`](../../../gears/graph-storage/graph-storage-sdk/src/plugin_api.rs) | Linked, Extension (proposed) | Public SDK traits. [The gear constructs `PgGraphStore` and `PgGraphEngine` directly](../../../gears/graph-storage/graph-storage/src/gear.rs#L91) | `Single` per trait, selected by config key | Unscheduled | [#4873] |
| graph-storage | `EmbeddingProviderV1` | Linked, Extension | [`embedding_provider`](../../../gears/graph-storage/graph-storage/src/gear.rs#L155) selects `fake`, `onnx` or `remote` | `Single` by key, open to outside crates | Unscheduled | [#4873] |
| file-parser | `FileParserBackend` | Internal port today | [Built-in parsers](../../../gears/file-parser/file-parser/src/gear.rs) live under a hidden module and form no public contract | Proposed as linked `Routed` by extension and MIME type | Unscheduled | [#3332] |
| llm-gateway (design) | `cf.llmgw.provider.plugin.v1~` | GTS, Backend | [`provider_type` and priority](../../../gears/llm-gateway/docs/DESIGN.md) | `Routed` by provider type, proposed | next | [#6202] |
| simple-resource-registry (design) | `ResourceStoragePluginClient` | GTS, Extension | [Design only](../../../gears/simple-resource-registry/docs/DESIGN.md) | `Single` | next | [#6202] |
| bss entitlements (design) | Quota, license and resource plugin types | GTS, Backend | [Durable bindings](../../../gears/bss/entitlements/docs/DESIGN.md) | `Routed` by saved binding, which needs declarations | Unscheduled | No issue identified |

Chat Engine, OAGW and Entitlements store plugin IDs, so those IDs must stay stable.

[aviator]: https://github.com/constructorfabric/gears-rust/issues/6191#issuecomment-7762838806
[#3332]: https://github.com/constructorfabric/gears-rust/issues/3332
[#4873]: https://github.com/constructorfabric/gears-rust/issues/4873
[#5765]: https://github.com/constructorfabric/gears-rust/issues/5765
[#6005]: https://github.com/constructorfabric/gears-rust/issues/6005
[#6006]: https://github.com/constructorfabric/gears-rust/issues/6006
[#6007]: https://github.com/constructorfabric/gears-rust/issues/6007
[#6179]: https://github.com/constructorfabric/gears-rust/issues/6179
[#6191]: https://github.com/constructorfabric/gears-rust/issues/6191
[#6192]: https://github.com/constructorfabric/gears-rust/issues/6192
[#6193]: https://github.com/constructorfabric/gears-rust/issues/6193
[#6194]: https://github.com/constructorfabric/gears-rust/issues/6194
[#6195]: https://github.com/constructorfabric/gears-rust/issues/6195
[#6196]: https://github.com/constructorfabric/gears-rust/issues/6196
[#6197]: https://github.com/constructorfabric/gears-rust/issues/6197
[#6199]: https://github.com/constructorfabric/gears-rust/issues/6199
[#6202]: https://github.com/constructorfabric/gears-rust/issues/6202
[#6203]: https://github.com/constructorfabric/gears-rust/issues/6203
[#6681]: https://github.com/constructorfabric/gears-rust/issues/6681
[#6970]: https://github.com/constructorfabric/gears-rust/pull/6970
[#6975]: https://github.com/constructorfabric/gears-rust/pull/6975
[aspnet]: https://learn.microsoft.com/en-us/aspnet/core/performance/timeouts?view=aspnetcore-10.0
[spring-mvc]: https://docs.spring.io/spring-framework/reference/web/webmvc/mvc-ann-async.html
[scg]: https://docs.spring.io/spring-cloud-gateway/reference/spring-cloud-gateway-server-webflux/http-timeouts-configuration.html
[httpclient]: https://learn.microsoft.com/en-us/dotnet/core/resilience/http-resilience
[grpc]: https://grpc.io/docs/guides/deadlines/
[provider-manager]: https://docs.spring.io/spring-security/reference/api/java/org/springframework/security/authentication/ProviderManager.html
