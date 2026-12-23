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
  - [6. Host inventory](#6-host-inventory)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

An embedded plugin runs in its host's process. Today it publishes a `PluginV1` instance to Types
Registry and binds its client in the local ClientHub. The host lists the instances, keeps those with
a local client and picks by `vendor` and lowest `priority`.
[`static-authn-plugin`](../../../gears/system/authn-resolver/plugins/static-authn-plugin/src/gear.rs)
builds its document from a fixed ID segment plus its configured `vendor` and `priority`;
[`toolkit::plugins`](../../../libs/toolkit/src/plugins/mod.rs) reads them back.

Two processes A and B link the same plugin X and share one Types Registry ([Aviator][aviator]):

| Host | Local client | Configured `vendor` | `priority` |
| --- | --- | --- | --- |
| A | X | `acme` | 10 |
| B | X | `contoso` | 50 |

The catalogue holds one document for X. If B publishes last, A still has a client for X but reads
`contoso` and 50, so it loses its match or picks another plugin. Ownership checks could stop B from
writing, but then B cannot configure X at all. Neither outcome lets the hosts choose independently.

Platform 1.0 ([#6179]) needs plugin versions, deterministic selection, `Single` and an AuthN
`Chain` that fails closed. Every plugin is linked into its host. A host may run in a process of its
own with its plugins linked in, as AuthN does in [Flight Control](../../../config/oop-flight-control.yaml)
and [Event Broker](../../../config/oop-event-broker.yaml). Plugins in separate processes are
[#6681], after 1.0.

## Decision Drivers

- Two hosts linking the same plugin keep independent choices across restarts.
- Selection depends only on what the process links and on its own configuration.
- One configuration shape for every host; each error names its YAML path.
- N−1 hosts keep working during a rolling upgrade and after a rollback.
- Trait, ID and configuration stay open for remote plugins ([#6197], [#6681]).

## Considered Options

1. **Global settings catalogue** (today): `vendor` and `priority` live in the shared document.
2. **Mandatory declarations, local bindings:** every implementation publishes a declaration; hosts
   select locally among declared IDs only.
3. **Local selection, optional declarations:** implementations register in the process, consumers
   select locally, and a declaration is published only where another contract references it.

## Decision Outcome

Chosen option 3. Types Registry keeps plugin type schemas. Selecting an embedded plugin never reads
or writes a registry instance.

### 1. Terms and owners

| Term | Meaning | Owner |
| --- | --- | --- |
| Plugin type | GTS type derived from `gts.cf.toolkit.plugins.plugin.v1~`; its version is the spec version | Contract gear, in its SDK |
| Implementation | Full GTS Instance ID, stable `vendor`, capabilities and typed client, registered in a process | Plugin gear, or the gear integrating a library |
| Declaration | Optional registry record with ID, version and capabilities; no consumer settings or endpoints | Implementation owner |
| Binding | Consumer rule: mode, selector, priority, timeout, failure policy | Consumer configuration |
| GTS plugin | Extension typed by a plugin type and selected by the rules below | Contract gear |
| Linked provider | Compiled into the host and either chosen by a host-local key or fixed at build time as exactly one; may use GTS IDs for its own references | Host gear |
| Internal port | Trait that is not a public contract (crate-private or hidden); not a plugin, no configuration contract | Host gear |

"Single (fixed at build time)" describes cardinality only. Such a provider is linked once and
checked by its host. It takes no part in runtime selection, Plugin Registry registration or
`gears.<gear>.plugins`. Sections 2 and 3 do not apply to it, and no rule may add a key that selects
or disables it.

Delivery and selection are independent: a library may implement a GTS contract or give the host a
factory under a local key. The stable `vendor` is part of the implementation and is not derived
from the ID. For `static-authn-plugin` it is `constructorfabric`, today the default of
`config.vendor`, while its ID segment starts with `cf`. In v1 the vendor is fixed in code. During
the N−1 window, `config.vendor` and `config.priority` feed the legacy record and old-format
selection ([section 3](#3-selection-and-configuration)), and nothing else. Consumers filter by
`vendor` or pin a full ID.

### 2. Registration and startup

1. A plugin gear registers its implementation in `init`. For a Rust library, the integrating gear
   registers it through the same ToolKit API. Both write to a process-local Plugin Registry, a
   typed view over ClientHub.
2. Registration is validated locally, with no Types Registry publication or read: the ID parses as
   a GTS Instance ID, its type prefix equals the SDK type's ID and version, the client implements
   that type's trait, and the registering gear is the ID's only owner in the process, as
   [`check_ownership`](../../../libs/toolkit/src/gts_publication.rs) does for publications. Any
   failure, or a second registration of one full ID ([#6199]), fails startup. During the N−1
   window only, a registration also carries the implementation's legacy `vendor` and `priority`
   for old-format selection.
3. A keyed linked provider registers under a local key. A repeated key in one registration scope
   fails startup; Cluster no longer replaces silently.
4. When every gear in the process has finished `init`, and before any `post_init`, ToolKit closes
   registration. A later registration fails. It then resolves all bindings and compares expected
   IDs with registered clients. A registry record without a local client is never a candidate.
5. A resolution error blocks only the affected plugin type. The process keeps running, `/readyz`
   returns HTTP 503 and the log names the IDs and YAML paths. Calls to a blocked type fail; no
   member of an incomplete `Chain` or `FanOut` is called.

### 3. Selection and configuration

Bindings live in `gears.<gear>.plugins.<name>`, next to `config`. The host declares each short name
and ties it to one SDK type and version. In AuthN Resolver, `authentication` names the version
the host requests: today `AuthNResolverPluginSpecV1`,
`gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`
([SDK](../../../gears/system/authn-resolver/authn-resolver-sdk/src/gts.rs)), which supports
`Single` only. After [#6005], it names the proposed new version, which supports `Single` and
`Chain`. Implementation
settings, such as JWT validation, stay in the implementation's `config`. ToolKit supplies defaults
and each consumer overrides them locally; v1 has no named shared profiles. If host B sets
`timeout: 5s` for X, host A keeps the default.

Normative fields in Platform 1.0, relative to `gears.<gear>.plugins.<name>`:

| Field | Type | `single` | AuthN `chain` | Default and constraints |
| --- | --- | --- | --- | --- |
| `mode` | `single`, `chain` | required | required | No default; the host lists supported modes |
| `id` | full GTS Instance ID | one of `id`, `vendor` | forbidden | Instance of the declared type and version |
| `vendor` | string | one of `id`, `vendor` | forbidden | Non-empty; filters within the declared type and version |
| `priorities` | map of full ID to `i16` | only with `vendor` | forbidden | Non-empty; unlisted candidates get `100`; lowest wins; `priority` is rejected |
| `timeout` | duration | optional | optional | Positive; see [timeouts](#4-composition-and-failures) |
| `on_unavailable` | `fail-closed` | optional | optional | Default `fail-closed`, the only 1.0 value for every host |
| `bindings[]` | list | forbidden | required, non-empty | List order is call order |
| `bindings[].id` | full GTS Instance ID | — | required | Unique in the list |
| `bindings[].timeout` | duration | — | optional | Positive; overrides `timeout` up or down |

- `mode` is explicit in every entry, even when the host supports one mode. Enum values are
  lowercase with hyphens, as in `fail-closed` and `fan-out`.
- A duration is a string of digits and a unit, `ms`, `s` or `m`, such as `500ms` or `5s`. Zero,
  negative values, bare numbers and other units are rejected.
- Unknown fields in an entry or in `bindings[]` are rejected, as are empty `bindings` and
  `priorities`.
- Once a host has a `plugins` section, every plugin type that host requires needs an entry. Optional
  types may be omitted; the host then has no binding for them.
- A pinned `id` applies even to an optional dependency: a missing client blocks the type without
  fallback. A registered client returning `Unavailable` follows `on_unavailable`.
- `vendor` picks the lowest priority; a tie at the minimum, including two defaults of 100, blocks.
- An AuthN `Chain` holds exactly the listed IDs; a newly linked plugin stays out until listed.
- One binding per `(consumer_gear, plugin_type, plugin_id)` ([#6199]); consumers sharing a client
  keep their own settings.

Pinned `Single` with today's AuthN v1 type, then `Single` by vendor (the name `tenants` is
illustrative). `accept_all` is for tests only and never appears in a production binding example.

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

**AuthN `Chain` contract.** Today `AuthenticationOutcome` has only `Authenticated` and `Rejected`,
and the plugin trait returns that public type
([models](../../../gears/system/authn-resolver/authn-resolver-sdk/src/models.rs),
[contract](../../../gears/system/authn-resolver/authn-resolver-sdk/src/contract.rs)). OIDC would
reject a static token, so the chain could never reach the static plugin. Adding a variant to the
public, serde-tagged type would break N−1 remote clients, which fail on unknown tags.

- 1.0 adds a plugin-only outcome that can carry `NotApplicable`. It never crosses
  `AuthNResolverApi`: after the last binding the resolver maps it to `Rejected`. A `Single` binding
  maps it the same way.
- This is a breaking change to the plugin trait, so it ships as a new AuthN plugin spec version per
  [#6203]. [#6005] owns it, together with [#6006] so the trait changes once. `Chain` accepts only
  bindings of that version. `Single` may stay on v1 until AuthN Resolver requests the new version.
- `authenticate` advances only on an explicit `NotApplicable`. `Rejected`, any error (including
  `Unimplemented`), a timeout and a panic stop the chain fail-closed.
- `exchange_client_credentials` is a non-idempotent write. It advances only on an explicit
  `NotApplicable` returned before the plugin attempts an exchange. `Unimplemented` is an error and
  stops the chain. Once a plugin has attempted an exchange, ToolKit never replays it on that plugin
  or a later one, whatever the result, including a timeout.

AuthN `Chain`; OIDC is called first. The IDs show the shape of the new spec version, with today's
segments; #6005 fixes the exact type ID:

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

Errors detectable from the file fail startup. Errors that depend on registrations block the type
and hold readiness.

| Input | Class | Report |
| --- | --- | --- |
| `mode` missing or unsupported | startup | `gears.authn-resolver.plugins.authentication.mode` |
| Unknown short name or field; empty `bindings` or `priorities` | startup | Path |
| `plugins` present but a required type has no entry | startup | Missing `gears.<gear>.plugins.<name>` |
| `id` with `vendor`; `priorities` with `id`; `priority` anywhere; `vendor` or `priorities` in `chain` | startup | Both paths |
| `id` or `priorities` key of another type or version, e.g. `…authz_resolver.plugin.v1~…` | startup | Path, expected and actual type |
| Zero, negative or unitless duration | startup | Path |
| Repeated ID in `bindings`, or repeated triple | startup | Both paths |
| `on_unavailable` other than `fail-closed` (any host in 1.0; always for AuthN and AuthZ) | startup | Path |
| Old and new selector for one type | startup | Both paths |
| Pinned or chained ID without a client | blocked | ID and path |
| `priorities` key naming no registered candidate of that vendor | blocked | Key path |
| Tie at the minimum priority; no candidate for a required type | blocked | Candidate IDs, `vendor` path |

Configuration migration:

- **Old format for one minor release.** Without `plugins`, the host reads its old `config.vendor`
  and takes each implementation's legacy `vendor` and `priority` from its in-process registration,
  never from the registry. It logs a deprecation warning. Old values stay, including Keycloak's
  default 50 ([config](../../../gears/system/account-management/plugins/keycloak-idp-plugin/src/config.rs)).
  A tie is now an error ([#6192]). With `plugins` present, the new format is validated in full.
- **Mixing is an error.** ToolKit checks key presence before defaults apply, so the serde default
  `vendor` of [AuthN Resolver](../../../gears/system/authn-resolver/authn-resolver/src/config.rs)
  does not conflict; an operator-set `config.vendor` does. `config.rest` and `config.jwt` stay valid.
  Only host-side selector keys conflict. An implementation's legacy `vendor` and `priority` stay
  valid and unused for selection until publication stops.
- **Vendor overrides.** If host and implementation share a custom old `vendor`, the legacy reading
  keeps the same ID. On conversion, use `id` where the old value differs from the stable vendor.
- **Rollback.** The old [`GearConfig`](../../../libs/toolkit/src/bootstrap/config/mod.rs) rejects
  unknown fields, so N−1 fails on a file with `plugins`. Keep the original file for rollback.

### 4. Composition and failures

| Mode | Release | `Decided` | `NotApplicable` | `Rejected` | `Unavailable` |
| --- | --- | --- | --- | --- | --- |
| `Single` | 1.0 | Returned | Returned to host; AuthN maps it to `Rejected` | Returned | `on_unavailable` |
| `Chain` | AuthN 1.0, others later | Stops, returned | Only an explicit plugin `NotApplicable` advances; after the last, AuthN rejects | Stops | Stops. A future `skip` ([#6194]) may advance non-security chains, never AuthN or AuthZ |
| `Routed` | after 1.0 ([#6195]) | Returned | No key match: no call, no fallback, stays ready | Returned | `on_unavailable` |
| `FanOut` | after 1.0 ([#6195]) | All called; host combines | Combined | Combined by host rule | Host rule |

**`Routed` (illustrative).** The host extracts a key, for example `api-key` from a credential
prefix, and ToolKit matches it exactly. A binding may carry several keys; a key on two bindings
blocks the type. AuthN rejects an unmatched request.

**`FanOut` (illustrative).** The operator sets only the mode. Enabled gears declare Resource Group
guards and Account Management hooks in the process, and ToolKit checks them after `init`. An empty
set is valid; a declared ID without a client blocks the whole set, so no call can change membership
or finish a deletion that skips a hook. With all members present, all are called and the host
documents how it combines answers. In Account Management an unreachable tenant hook returns 503 on
soft-delete and defers hard-delete.

```yaml
gears:
  authn-resolver:
    plugins:
      authentication:
        mode: routed
        bindings:
          - id: "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~cf.builtin.static_authn_resolver.plugin.v1"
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

**Timeouts.** A call uses the first value set among `bindings[].timeout`, `timeout`, the host's
operation limit and the ToolKit fallback `30s`. The operation limit and the remaining request time
also cap it. Discovery time counts separately. Type `5s`, binding `10s`, operation `30s` and `7s`
remaining give `7s`. Account Management without `timeout` keeps 5 s for the delete check and 60 s
for cleanup ([source](../../../gears/system/account-management/account-management/src/infra/tenant_lifecycle.rs));
`timeout: 20s` gives 5 s and 20 s. In a `Chain` the remaining request time is recomputed before each
call. When the request deadline expires, ToolKit cancels the current call and stops; neither the
next binding nor a fallback runs. When only the call timeout expires, `on_unavailable` applies.
Without a request deadline the sum of call limits bounds the chain; there is no `chain_timeout`.

**Failure policy.** `fail-closed` is the default and the only 1.0 value for every host; AuthN and
AuthZ never allow another. After 1.0 a binding may override its type's policy within limits the
host sets ([#6194]). A future `skip` may then let `Unavailable` advance a non-security chain.
`Rejected` always stops.

**Fallback (after 1.0).** It applies on `Unavailable` and to a missing optional plugin, never on
`Rejected`. The host decides which dependencies are optional and which stubs exist; the operator
names one explicitly, and the host logs it once at startup. Syntax is settled in [#6194]. The
[Ledger](../../../gears/bss/ledger/ledger/src/module.rs) stub and the Account Management
[no-op IdP](../../../gears/system/account-management/account-management/src/infra/idp/lazy.rs)
become such stubs. `Single` by `vendor` may then find no candidate for an optional dependency.
Duplicates, ties, a malformed or mistyped ID and an unknown stub name stay errors.

**Caches.** Three caches stay separate:

- **Candidate snapshot.** The Plugin Registry freezes the registered implementations when
  registration closes. The set is immutable until restart ([#6179]).
- **Resolved binding**, per consumer and plugin type, owned by the Plugin Registry. When a call
  returns `Unavailable`, ToolKit invalidates it for later requests ([#6194]). The next request
  re-resolves from the same immutable candidates and the consumer's current rules, so in 1.0 it is
  expected to return the same binding. The step only changes the outcome once fallback ([#6194])
  or remote proxies ([#6681]) exist. The failed request is neither retried nor, in AuthN or AuthZ,
  passed to another binding. This replaces
  `GtsPluginSelector` and mini-chat's `reset()` in migrated hosts; N−1 hosts keep their own.
- **Plugin-internal caches**, such as AuthN token reuse under `CachePolicy`, stay inside the plugin
  and are not touched by either step.

Remote proxies add their own invalidation rules in [#6681].

### 5. Versions and migration

Per [#6203], a host requests one spec version, and an implementation registers one ID per version
it serves. An old version stays at least one minor release after the new one ships. From 1.0,
plugin SDK crates follow SemVer, and every breaking trait change, including the AuthN
`NotApplicable` outcome above, needs a new spec version.

The plugin gear that publishes a legacy instance today keeps publishing it from its own config for
the N−1 window, including rollback. New hosts select locally and write nothing to it. Records stay
for the whole window: an older release cannot recreate a record a newer one deleted, and
superseded-deleted fails readiness ([D21/D22](../../../gears/system/types-registry/docs/p0/SPEC.md)).

| Scenario | N−1 host | N host |
| --- | --- | --- |
| Empty registry | Waits lazily (D21) until the owner publishes | Selects locally after `init` |
| Filled registry | Reads the record as today | Ignores record contents |
| Restart either | Sees the owner's unchanged settings | Same local choice |
| Rollback N to N−1 | Starts with the original file; record present | — |

D22 says plugin selection uses current registry snapshots. This ADR removes embedded selection from
that rule; schema validation is unchanged. The SPEC amendment and per-host migration belong to
[#6193].

### 6. Host inventory

Checked at `0faa22e73`. Types omit the `gts.cf.toolkit.plugins.plugin.v1~` prefix. "Unchecked
helper" is `choose_plugin_instance`, which may pick an ID without a local client; "registered
helper" is `choose_registered_plugin_instance`. "Binds admitted manifests" means the plugin
publishes through `gts_publication` and binds with `bind_plugin_instances`.

The kind column gives the [#6197] contract kind proposed for each eligible GTS type. It does not
commit to a transport: every plugin stays in its host in 1.0. Only AuthN's plugin trait is a
contract today (`AuthNResolverPluginBackend`). Linked providers are local Extensions; internal ports
have no kind. In the plan column, "1.0" and "next" (gears-platform-next) come from the 2026-12-03
updates on [#6193] and [#6202], and "after 1.0" for [#5765] comes from the epic. "Unscheduled" means
no plan is recorded. This ADR does not accept any schedule. [#4873] and [#3332] sit outside #6179
since its 2026-12-16 update; their bodies, not their titles, carry the proposals cited.

| Host | Type or key | Kind | Today | Target mode | Plan | Issue |
| --- | --- | --- | --- | --- | --- | --- |
| authn-resolver | `cf.core.authn_resolver.plugin.v1~`; new version for `NotApplicable` | GTS, Backend | Registered helper on registry vendor and priority; OIDC publishes but binds its client by hand | `Single` or `Chain` | 1.0 | [#6192], [#6193], [#6005], [#6006], [#6007] |
| authz-resolver | `cf.core.authz_resolver.plugin.v1~` | GTS, Backend | Registered helper | `Single`; combining later | 1.0 | [#6193], [#6196] |
| tenant-resolver | `cf.core.tenant_resolver.plugin.v1~` | GTS, Backend | Registered helper; AM also implements it | `Single` | 1.0 | [#6193] |
| cluster | `(profile, primitive)` cell; spec `cf.core.cluster.plugin.v1~` unused | Linked, Extension | [Last write wins](../../../gears/system/cluster/cluster-sdk/src/registration.rs) | `Single` per cell; duplicate cell fails startup | 1.0 | [#6199], [#6202] |
| oagw | Auth, guard, transform by ID in `gts.cf.core.oagw.*` | Linked, Extension | [Built-in map](../../../gears/system/oagw/oagw/src/infra/plugin/registry.rs), own [types](../../../gears/system/oagw/oagw/src/domain/type_catalog.rs) | `Routed` by stored plugin ID; outside crates register | 1.0 | [#6202] |
| credstore v1 | `cf.core.credstore.plugin.v1~` | GTS, Backend | Unchecked helper; static plugin binds its client by hand in `init` | `Single` | Unscheduled | [#6193], [#6203] |
| credstore v2 | `cf.core.credstore.plugin.v2~` | GTS, Backend | Registered helper; static and Vault plugins bind admitted manifests | `Single` | Unscheduled | [#6193], [#6203] |
| usage-collector v1 | `cf.core.uc.plugin.v1~` | GTS, Backend | Registered helper, unchecked helper only for diagnostics; ClickHouse and TimescaleDB bind admitted manifests | `Single` | Unscheduled | [#6193], [#6203] |
| usage-collector v2 | `cf.core.uc.plugin.v2~` | GTS, Backend | SDK type only; no host selects it | `Single` once a host requests it | Unscheduled | [#6203] |
| license-resolver | `cf.core.license_resolver.plugin.v1~` | GTS, Backend | Registered helper, unchecked helper only for diagnostics; static plugin and license-enforcement bind admitted manifests | `Single` | Unscheduled | [#6193] |
| license-enforcement | `GrantAdmissionPluginV1` | Linked, Extension | Linked through `inventory`; `init` fails unless exactly one is linked ([ADR-0001](../../../gears/system/license-enforcement/docs/ADR/0001-cpt-cf-license-enforcement-adr-compile-time-admission.md)) | `Single` (fixed at build time); no runtime choice, no `plugins` entry, no config key | Unscheduled | — |
| license-enforcement | `GrantEvaluatorV1` | Linked, Extension | Linked through `inventory`; `init` fails unless exactly one is linked ([ADR-0003](../../../gears/system/license-enforcement/docs/ADR/0003-cpt-cf-license-enforcement-adr-compile-time-evaluator.md)) | `Single` (fixed at build time); no runtime choice, no `plugins` entry, no config key | Unscheduled | — |
| quota-resolver | `cf.core.quota_resolver.plugin.v1~` | GTS, Backend | Registered helper; quota-enforcement implements it and binds admitted manifests | `Single` | Unscheduled | [#6193] |
| quota-enforcement | `cf.core.qe.storage_plugin.v1~` | GTS, Extension | Registered helper, unchecked helper only for diagnostics; storage plugin binds admitted manifests | `Single` | Unscheduled | [#6193] |
| quota-enforcement | `cf.core.qe.notification_sink.v1~` | GTS, Backend | Own loop over all sinks | `FanOut` | Unscheduled | [#6195] |
| admission-control | `cf.core.admission_control.engine.v1~` | GTS, Backend | [Optional `instance_id`](../../../gears/system/admission-control/admission-control/src/infra/engine.rs) filters the registry listing, then registered helper by vendor; policy-engine binds admitted manifests | `Single` by `id` or `vendor` | Unscheduled | [#6192], [#6193] |
| account-management | `cf.core.idp.plugin.v1~` | GTS, Backend | Registered helper by vendor; no-op if `idp.required: false`; Keycloak priority 50 | `Single`; explicit fallback | Unscheduled | [#6193], [#6194] |
| account-management | `cf.core.am.principal_lifecycle_hook.v1~` | GTS, open | [Listed per call](../../../gears/system/account-management/account-management/src/infra/hook_discovery.rs), every client required | `FanOut` from local declarations | Unscheduled | [#6195], [#6197] |
| account-management | `cf.core.am.tenant_lifecycle_hook.v1~` | GTS, open | Same; 5 s delete check, 60 s cleanup | `FanOut` from local declarations | Unscheduled | [#6195], [#6197] |
| resource-group | `cf.core.rg.membership_guard.v1~` | GTS, Extension | [Manifest IDs](../../../gears/system/resource-group/resource-group/src/infra/membership_guard.rs), must run in RG's process; missing client fails startup | `FanOut`; not ready instead | Unscheduled | [#6195]; no issue identified for the readiness change |
| bss-ledger | `cf.bss.rate_provider.plugin.v1~` | GTS, Backend | Registered helper, unchecked helper only for diagnostics; stub on any failure; rate-provider implements it | `Single`; explicit fallback | Unscheduled | [#6193], [#6194] |
| rate-provider | `cf.bss.rate_provider_source.plugin.v1~` | GTS, Backend | Registry listing by vendor, ordered by `(priority, id)`, rediscovered between calls; [own loop](../../../gears/bss/rate-provider/rate-provider/src/domain/composite.rs) advances on errors; sources bind admitted manifests | `Chain`; advancing on errors needs a future `skip` | Unscheduled | [#6194], [#6195] |
| mini-chat | `cf.core.mini_chat_audit.plugin.v1~` | GTS, Backend | Registered helper; optional; resets its cache when the client is missing | `Single`, optional | Unscheduled | [#6193], [#6194] |
| mini-chat | `cf.core.mini_chat_model_policy.plugin.v1~` | GTS, Backend | Registered helper | `Single` | Unscheduled | [#6193] |
| chat-engine | `ChatEngineBackendPlugin` by stored `plugin_instance_id` | Linked, Extension | [Scoped lookup](../../../gears/chat-engine/chat-engine/src/domain/service/plugin_service.rs), `NotFound` | `Routed` by stored ID; IDs stay stable | next | [#6202] |
| bss approvals | `ApprovalSourceV1` by source name | Linked, Extension | [Reads every source](../../../gears/bss/approvals/approvals/src/domain/read.rs) | `FanOut`; duplicate name fails startup | next | [#6202] |
| event-broker | Storage backend provider | Linked, Extension | [Fixed list](../../../gears/system/event-broker/event-broker/src/module.rs) | `Single` per configured backend; outside backends | after 1.0 | [#5765] |
| graph-storage | [`GraphStoreV1` and `GraphEngineV1`](../../../gears/graph-storage/graph-storage-sdk/src/plugin_api.rs) | Linked, Extension (proposed) | Public SDK traits. [The gear constructs `PgGraphStore` and `PgGraphEngine` directly](../../../gears/graph-storage/graph-storage/src/gear.rs#L91) | `Single` per trait, selected by config key | Unscheduled | [#4873] |
| graph-storage | `EmbeddingProviderV1` | Linked, Extension | [`embedding_provider`](../../../gears/graph-storage/graph-storage/src/gear.rs#L155) selects `fake`, `onnx` or `remote` | `Single` by key, open to outside crates | Unscheduled | [#4873] |
| file-parser | `FileParserBackend` | Internal port today | [Built-in parsers](../../../gears/file-parser/file-parser/src/gear.rs) under a hidden module, not a public contract | Proposed: linked `Routed` by extension and MIME type | Unscheduled | [#3332] |
| llm-gateway (design) | `cf.llmgw.provider.plugin.v1~` | GTS, Backend | [`provider_type`, priority](../../../gears/llm-gateway/docs/DESIGN.md) | `Routed` by provider type, proposed | next | [#6202] |
| simple-resource-registry (design) | `ResourceStoragePluginClient` | GTS, Extension | [Design only](../../../gears/simple-resource-registry/docs/DESIGN.md) | `Single` | next | [#6202] |
| bss entitlements (design) | Quota, license, resource plugin types | GTS, Backend | [Durable bindings](../../../gears/bss/entitlements/docs/DESIGN.md) | `Routed` by saved binding; needs declarations | Unscheduled | No issue identified |

No code at `0faa22e73` requires Types Registry to validate a reference to an embedded `PluginV1`
instance; outside API clients need a separate check before records are removed. Chat Engine, OAGW
and Entitlements store IDs, so IDs must stay stable.

### Consequences

- AuthN, AuthZ and Tenant Resolver drop registry selection in 1.0. Hosts with their own loops move
  to ToolKit modes or record in [#6195] why they keep them.
- AuthN plugins move to the new spec version before they can join a `Chain`; during the N−1 window
  they also register their v1 ID.
- Resource Group reports not ready instead of failing startup on a missing guard client. Account
  Management checks hook clients after `init`, not on every call.
- Ledger and Account Management keep their stubs only when configured.
- The [License Resolver e2e](../../../testing/e2e/gears/license_resolver/test_license_surface_registered.py)
  reads `vendor` and `priority`; the [Event Broker stand](../../../testing/e2e/suites/event_broker/topology.py)
  waits for AuthN, AuthZ and Tenant Resolver records. Both hold during the N−1 window and change
  when publication stops.
- Accepting this ADR does not implement it; each change ships with its issue.

### Confirmation

- Restart A and B, which bind X differently, in both orders: each keeps its choice ([#6199]). Two
  consumers in one process bind X with different timeouts in both registration orders.
- `Single`: a tie at 100 blocks; a pinned ID without a client blocks without fallback; `Unavailable`
  fails closed. Duplicate IDs and keys fail startup.
- `Chain` `[Z, A]` calls Z first in any registration order. Only an explicit `NotApplicable` moves
  on; `Rejected`, `Unavailable`, any error and a panic stop. `7s` remaining caps a `10s` binding;
  after the deadline the next plugin is not called.
- AuthN `[OIDC, static]`: OIDC returns `NotApplicable` for an opaque token and static decides; OIDC
  returning `Rejected` never reaches static. When every binding returns `NotApplicable`, the public
  API returns `Rejected`, and no public response or wire type carries `NotApplicable`.
- AuthN exchange: `Unimplemented` from the first binding stops the chain. An error or timeout after
  an attempted exchange is not replayed on any binding.
- Cache: `Unavailable` invalidates the resolved binding, as a log entry or metric shows; the
  failing request fails closed, and the next request re-resolves to the same binding.
  Plugin-internal caches are untouched.
- Validation: `timeout: 0s`, `timeout: 5`, an unknown field, `bindings: []`, a `priorities` key of
  another type, and a `plugins` section without a required entry each fail startup with the path.
  A registration after `init` closes fails.
- Two configured IDs and one client: 503 on `/readyz`, nothing called. Restart with both: ready.
- `FanOut`: no declarations versus a declared ID without a client; a hook failing during a call
  gives 503 on soft-delete and defers hard-delete.
- Old format: a shared custom vendor keeps the same ID, with a warning; a tie fails; a mixed format
  reports both paths.
- N−1 and N with an empty and a filled registry, restart of each, rollback with the original file.

## Pros and Cons of the Options

| Criterion | 1. Global settings | 2. Mandatory declarations | 3. Local selection |
| --- | --- | --- | --- |
| A and B independent | No: last writer wins | Yes | Yes |
| Ownership | Every host may need write access | One owner per declaration | One owner per ID, in process |
| Startup | Waits on the registry | Waits on the registry | Local only |
| Upgrades | Unchanged | Every record published first | Old record kept for N−1 only |
| Remote discovery | Possible | Ready | Declarations added later ([#6681]) |

## More Information

Changes relative to earlier decisions:

- **[#6191]:** identity `(type, vendor/name, version)` becomes the full GTS Instance ID, with
  `vendor` as an attribute. Only the owner publishes, and only an optional declaration. A host
  limits selection with `id` or `bindings`.
- **[#6179], [#6192]:** these order candidates by `(priority, gts_id)`. In `Chain`, the `bindings`
  list alone sets order and membership; priorities could reorder it by accident, and ID sorting ties
  order to naming. The #6192 test "a tie in `Chain` mode (stable order)" now expects YAML order:
  `[Z, A]` calls Z first.
- **D22** no longer covers embedded selection. The ToolKit fallback timeout `30s` is proposed.
- **Guide path:** `docs/TOOLKIT_PLUGINS.md`, named in [#6191] and [#6203], was merged into the
  [ClientHub and plugins guide](../../toolkit_unified_system/03_clienthub_and_plugins.md#plugins),
  which links this ADR. Both acceptance criteria need the new path.

Timeout prior art: [ASP.NET Core][aspnet] applies a global policy to endpoints without their own and
signals `RequestAborted`; [Spring MVC][spring-mvc] and [Spring Cloud Gateway][scg] override per task
and route; [.NET HttpClient][httpclient] combines a 30 s total with 10 s per attempt; [gRPC][grpc]
subtracts elapsed time from deadlines; Spring Security's [`ProviderManager`][provider-manager] orders
providers without per-provider timeouts.

## Traceability

- Epic [#6179]; requirements [#6191]; [Aviator proposal][aviator]
- Selection [#6192], migration [#6193], failures [#6194], composition [#6195], contracts [#6197],
  duplicates [#6199], remaining hosts [#6202], versions [#6203]
- AuthN [#6005], [#6006], [#6007]; AuthZ [#6196]; Event Broker [#5765]; out of process [#6681]
- Outside #6179: graph-storage [#4873], file-parser [#3332]
- [Types Registry D21/D22](../../../gears/system/types-registry/docs/p0/SPEC.md)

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
[aspnet]: https://learn.microsoft.com/en-us/aspnet/core/performance/timeouts?view=aspnetcore-10.0
[spring-mvc]: https://docs.spring.io/spring-framework/reference/web/webmvc/mvc-ann-async.html
[scg]: https://docs.spring.io/spring-cloud-gateway/reference/spring-cloud-gateway-server-webflux/http-timeouts-configuration.html
[httpclient]: https://learn.microsoft.com/en-us/dotnet/core/resilience/http-resilience
[grpc]: https://grpc.io/docs/guides/deadlines/
[provider-manager]: https://docs.spring.io/spring-security/reference/api/java/org/springframework/security/authentication/ProviderManager.html
