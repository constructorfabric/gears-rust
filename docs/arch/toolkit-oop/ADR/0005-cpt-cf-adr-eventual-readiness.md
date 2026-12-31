---
status: accepted
date: 2026-04-07
---

# Dependency Readiness — Eventual Registration and Bounded Application Preparation

**ID**: `cpt-cf-adr-eventual-readiness`

## Decision summary

Serve probes during startup. Complete mandatory preparation before exposing application operations.
Resolve remote targets in the background. Readiness reports whether the process can serve, and
Directory presence reports that state to peers. Registering an instance alone cannot establish
readiness or authorize a request.

**Status.** The accepted default on main holds `/readyz` at 503 until every discovery target has
resolved once. The [proposed readiness policy](#proposed-readiness-policy) is the Contracts 1.0
target for #6226. It is opt-in and not implemented. Text outside the proposed sections describes main.

| Question | Authority |
|---|---|
| Which local gears initialize first? | Startup groups and explicit `deps` in the registry |
| Which contracts need discovery? | Consumer wiring outcomes and endpoint overrides |
| Is the process ready? | Startup completion, outstanding targets, health checks, exhausted child restarts and drain state |
| Which targets hold back readiness? | On main, all discovered targets. In the proposal, those the application composition selects |
| Is a particular operation safe? | Its handler checks domain prerequisites and authorization |

## Context and Problem Statement

Kubernetes can schedule a consumer before its provider. A self-hosted worker can restart while its
peers stay up. Requiring all peers to be ready before starting the routes they need creates a circular
wait. Some preparation, including GTS admission, must nevertheless finish before application code runs.

## Decision Drivers

Keep discovery and heartbeat retries in ToolKit. Make startup failure distinguishable from ordinary
convergence. Expose useful diagnostics during preparation, service degradation and graceful shutdown.

## Considered Options

Deployment ordering alone cannot cover restarts. A central readiness coordinator would couple
every process to its own connectivity to Flight Control. Instead, each process evaluates its local
startup and health state and tracks its own discovery requirements.

## Decision Outcome

### ToolKit Runtime Responsibilities (OoP Bootstrap)

The following sequence describes the default lifecycle on main. For independent
publication of completed providers, see [proposed lazy bindings](#proposed-lazy-bindings).

1. Start probes on the worker listener or its configured probe port. The listener can answer
   `/healthz` while `/readyz` returns 503. The application router is still unavailable.
2. Run system initialization and bounded application preparation. Platform services required by
   other publishers can serve during preparation. Apply the admission rules below.
3. Initialize application gears in group order. Install remaining consumer proxies before
   `post_init`. A missing Directory endpoint can leave a proxy unresolved. The runtime does
   not wait for every peer to become ready before composing routes.
4. The worker checks route authentication configuration, attaches the protected router and marks
   startup complete. Discovery probes and registered health checks can still keep `/readyz` at 503.
5. Where Directory is enabled, the presence manager renews registrations and reports state from
   readiness. It reports draining through the shutdown window before deregistration. A transient
   failure to renew this instance is not itself a local readiness condition.

<a id="amendment-2026-11-05-gts-admission-before-application-initialization"></a>

### GTS admission before application initialization

Declared GTS prerequisites gate application `init`. Directory registration and dependency resolution
remain eventual. Embedded and OoP hosts serve probes and system platform/anonymous routes during
preparation. In the default lifecycle, tenant routes return `503` until application initialization completes. Legacy-only registries
opt out of discovery, including when they are the process root.

After DB migrations and registry-client wiring, applications publish concurrently within a shared
120-second budget. All manifests must be admitted before any application `init`. This simplifies plugin
binding but lets one slow publisher delay every application in the process. Early registry serving lets
peer publishers supply missing prerequisites without waiting for those applications.

Refusal or expiry stops started gears and returns an error for supervisor restart. Configuration errors
and permanent refusals require correction. Parent publication cannot depend on an unstarted child registry;
a local provider or explicit external endpoint may satisfy it instead.

Migrations and partial admission can survive failure. Preparation must be retryable and compatible with
old pods. Deployment publication uses the same policies and transport settings. Business readiness stays
separate. Configure `grpc_service_owners` to protect embedded application and remote service names before
registration. Unconfigured names retain first-registration ownership until their installers are collected.

### Interaction with Existing `deps` Macro

`deps` orders linked gears within the same process. It cannot order a remote process. Shutdown
stops applications before system gears and reverses the order within each group. A contract
declaration adds no startup, spawn or drain edge. `deps` on a gear the configuration disables fail
startup; see [Selecting gears by configuration](../../../toolkit_unified_system/08_lifecycle_stateful_tasks.md#selecting-gears-by-configuration).

| Deployment | Ordering and resolution |
|---|---|
| Embedded | A registered provider satisfies its binding locally. Startup and health checks still apply. |
| Self-hosted | The parent starts configured children without waiting for joint readiness. A child can retry registration independently. |
| Kubernetes | Scheduling is independent. The worker resolves its discovered targets as they appear. |

For every profile, [consumer wiring](../../toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#discovery-and-readiness)
determines which targets need discovery. Local registrations and static addresses need no Directory
probe. For a provider used by multiple consumers, every required discovered REST endpoint and
gRPC service must resolve. A static override for one consumer cannot satisfy another's probe.
Directory prefers `Healthy` or `Ready` instances.
Without one, `GearManager` may select a `Registered` instance or a `Quarantined` instance
during the grace period after lease expiry. It excludes observed `Draining` instances and
records past grace. This fallback allows cyclic consumers to discover each other.
A missing Directory client leaves outstanding discovery targets unresolved. Initial resolution is
not continuous monitoring. Use functional health checks for ongoing domain availability.

### Proposed lazy bindings

Under the [opt-in binding proposal](../../toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#lazy-contract-bindings)
a handle can exist before its target. Required registrations are validated after wiring. Missing
registrations fail startup. A participating provider can serve authenticated calls after
its own required hooks and wiring succeed, even while another gear is initializing and
`/readyz` returns 503. Never expose an unfinished provider to break a mutual wait.
Ordinary discovery keeps the startup rules above. Only the additional
[replay proposed in ADR-0004](../../toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#failure-and-recovery)
requires a different serving endpoint. An eligible discovered unary `SafeRead` may
be replayed once after a confirmed socket disconnect, within the original deadline.
Existing SDK retry policies are unchanged and cannot be combined with this replay.

### Health Endpoint Responses

`ReadinessState::evaluate` uses the first matching row. The HTTP response includes `state` and `ready`.

| Condition in priority order | State | HTTP | `ready` |
|---|---|---|---|
| Draining | `draining` | 503 | false |
| Startup incomplete, unresolved dependency or unhealthy check | `starting` | 503 | false |
| Degraded health check or exhausted child restart budget | `degraded` | 200 | true |
| Otherwise | `ready` | 200 | true |

`unresolved_deps` and `failed_children` are omitted when empty. For example, a worker waiting for
a discovered billing endpoint returns HTTP 503 with this body.

```json
{"state":"starting","ready":false,"unresolved_deps":["billing"]}
```

`/health` provides per-component details. The health registry caches bounded checks. Startup,
dependency and drain state are evaluated live. A Profile 2 host that gives up restarting a child
can still serve its remaining routes. It reports `oop_child_failed` through health and continues
to advertise `Serving` while degraded. Draining and starting conditions take precedence.

### Proposed readiness policy

**Contracts 1.0 target, not implemented (#6226).** Suppose one process runs A and C, and A consumes
a remote B that is absent. On main the whole process stays at 503, so C loses traffic too. Under this
policy the process finishes its mandatory startup, reports `degraded` with 200, and C serves. Calls
from A to B fail until B appears. The same rule applies to an umbrella process and an OoP worker.

PR 1 (#6519, #5752 and P05 #6852) owns the policy. The host opts in. Without the opt-in the table
above applies unchanged.

| Condition in priority order | State | HTTP |
|---|---|---|
| Draining | `draining` | 503 |
| Mandatory startup incomplete, critical target not yet discovered, or unhealthy check | `starting` | 503 |
| Ordinary target not yet discovered, observed unavailability (P10), degraded check or exhausted child restart budget | `degraded` | 200 |
| Otherwise | `ready` | 200 |

`/healthz` stays 200 while the process is alive. **Mandatory startup** covers preparation, GTS
admission, required local registrations, client wiring, the route authentication check and the
startup hooks. Their failures still stop the process. An absent AuthN Resolver is an ordinary target
unless selected. Protected requests that need it fail closed.

A 200 from `/readyz` never makes a required audit record optional. For example, if a transactional
write requires an audit record and the audit insert fails, the operation must fail and the entire
transaction must roll back.

On main, unfinished preparation is an entry named `application/preparation` in the list of unresolved
dependencies. The implementation must classify that entry as mandatory before it relaxes the list.
Otherwise an unprepared umbrella process would answer 200.

#### Critical targets

A target is ordinary unless the **application composition** selects it. The composition knows what
the deployed process must do. A gear can be reused in several compositions, so `#[consumes]` carries
no criticality flag. Two mechanisms are available.

| Need | Mechanism | Effect |
|---|---|---|
| The process must stay unready until it discovers B | Select the exact target for initial discovery | 503 until the first candidate, even a fallback (`Registered` or `Quarantined` within grace). The gate then stays open |
| The process must report unready while B is not working | Register a composition-owned functional health check | 503 and a `Starting` report to Directory while the check is unhealthy |

Neither mechanism guarantees that all traffic stops. With a valid lease, a process that reports `Starting`
reads as `Registered`. Directory and the built-in edge can still select it when no replica is serving.
Handlers must still check domain prerequisites and authorization.

- An exact target is a provider with REST, or a provider with one named gRPC service. Selecting one
  transport leaves the other ordinary.
- A selection covers every consumer in the process that discovers the target. A static address for
  one consumer cannot satisfy another.
- Validate against the declarations of active consumers before starting system gears. Reject unknown targets. If all matching consumers use local
  registrations or static addresses, there is nothing to discover. Log that the selection has no effect.
- A dynamically scoped target cannot be selected. It is known only when a call is made.

PR 1 adds a way for the composition to register bounded functional checks at host construction.
Existing gear checks still block on `Unhealthy`, including for required local domain state. In
the new mode, gear authors report ordinary remote outages as `Degraded`. Audit existing checks
before opting in. Move any decision to block on a remote peer into a composition check. The host
must never downgrade an arbitrary unhealthy result. PR 1 defines the configuration syntax.

#### Avoiding bootstrap cycles

- Two processes may each select the other for initial discovery. Lookup can return a `Registered`
  instance, so both resolve once both have registered.
- Two processes must not gate on functional checks of each other. A Kubernetes Service normally
  excludes unready pods, so neither check could reach its peer.
- The process that hosts Directory must not gate on a provider that registers through a
  readiness-gated address of that process. A Flight Control gateway with a remote AuthN Resolver is
  the main example. While Flight Control is at 503 its Service has no ready endpoint, so the resolver
  cannot register and the gate cannot open. The default on main has the same risk. Leave this target
  ordinary, or give workers a registration address that includes unready pods.
- A parent starts its children after mandatory startup, whatever its readiness. It may select a
  target that a child provides if the child can register while the parent is at 503.

#### State in both hosts

Combine a cached report of bounded checks with a live snapshot of startup, discovery, recent
failures, children and drain. Derive status and body together. Recheck drain before returning.

| Output | Umbrella process | OoP worker |
|---|---|---|
| `/readyz` body | None, status only | JSON. `unresolved_deps` also names ordinary targets while `degraded` |
| `/health` on main | `readiness` component, unhealthy with code `deps_unresolved` | No discovery entry |
| `/health` proposed | Keep `deps_unresolved` for pending targets. Degraded for ordinary targets, unhealthy for critical ones | Gains the same component |
| Freshness on main | Report cached for up to 2 s, drain included | Startup, targets and drain are live. Check results are cached for up to 2 s |
| State sent to Directory on main | From preparation, targets and drain | From full readiness, including checks |

**Target for both hosts ([#7090](https://github.com/constructorfabric/gears-rust/issues/7090)).**
Today an unhealthy gear check can leave the umbrella host advertising `Serving` at 503.
In both policy modes, use the same process decision for probes and presence, including in
registrars that have to create their own presence manager. Cache bounded check results only.
Evaluate startup, targets and drain live, outside the cached checks. Never have a check call
back into its own registry.

For each registered record report `Draining` during drain, `Starting` for every other 503 and `Serving` for both 200 states.
A provider can serve an authenticated call during startup without changing this process decision.
Before registration there may be no record to report. Presence reports describe an instance. They do not grant permission to invoke its operations.

Directory learns a new state at registration or on a successful renewal. The edge learns it at its
next successful poll. P06 (#6853) prompts a renewal after startup.

Directory selection rules do not change. Their input does. An instance with an ordinary miss is now
`Healthy` and shares traffic with fully resolved instances. On main it is `Registered` and is used
only when no instance is serving.

#### Diagnostics

Keep one entry per declared discovery target, with the provider, transport, gRPC service, whether it
is critical, and a reason such as absent, lookup error, lookup timeout or no Directory client. The
declarations bound the number of entries. Exclude addresses, raw errors, credentials, tenants and
scopes, because `/health` is public. Log changes of state and limit repeated messages.
Report recent post-resolution failures separately as `dependency_unavailable` (P10). A successful
call or expiry of the observation window clears their effect on health. Never list them in
`unresolved_deps`.

Without a Directory client an ordinary target stays outstanding with its own reason and no probe
runs. The process is `degraded`. A critical target keeps it at 503.

#### After initial discovery

The probe for a target stops when the target first resolves, or at shutdown. ToolKit starts no
background monitoring. A later failure is seen only when a call meets it. It never closes a discovery
gate again. See [observed failures](../../toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#observed-failures-after-startup).

#### Rollout and migration

1. Align presence with the effective readiness decision in both hosts (#7090). Leave all shipped compositions opted out. Verify the
   all-targets rule and existing worker `/health` behavior before opt-in.
2. After the #6857 audit, enable the new policy and worker diagnostics one composition at a time. Reverting the opt-in restores the
   all-targets probe policy without a gear change. The #7090 presence correction applies in
   both modes and remains in effect after rollback.
3. Change the default only by a separate decision, after each shipped composition has chosen a policy.

Before opting in, find what relies on 503.

| A deployment relies on 503 to | Before opting in |
|---|---|
| Hold readiness at 503 until B is found | Select the exact B target |
| Report unready when B fails later | Initial discovery does not detect later outages. Add a composition-owned functional health check. Directory and the built-in edge can still use the process as a [fallback](#critical-targets) |
| Stall a rolling update when discovery is broken | Select the target or require a successful functional check before advancing the rollout. A degraded pod counts as ready, so Kubernetes continues to remove old pods |
| Tell scripts and tests that all peers were found | Once `/readyz` is 200, wait until `/health` reports no pending discovery targets, or verify each required target separately. One successful call proves only its own target |
| Raise an alert | Alert on `deps_unresolved` for initial discovery. Track recent failures separately |
| Make Directory prefer fully resolved replicas | Select the target |

Selecting every current target reproduces the present behavior only until someone declares a new
dependency. A deployment that needs all targets should stay on the current default. During a rolling
update, old pods can report 503 while new pods report 200 for the same missing target.

### Consequences

On main, `oop_http.probe_bind_addr` adds a second listener for the worker probe router.
The main listener continues to serve the same probe and OpenAPI paths. The probe router includes `/healthz`, `/readyz`, `/health`
and the OpenAPI paths `/.well-known/openapi.json` and `/openapi.json`. Keep a separate probe port
off the public Service. The transport proposal (#6288) moves OpenAPI to the protected listener
for TLS workers. Configure liveness independently of peer availability. Any startup probe must
allow the full preparation window.

### Confirmation

- Exercise both startup orders, mixed static and discovered consumers and a provider serving
  both transports. Verify that resolving just one outstanding target cannot clear the others.
- Verify probes and permitted platform routes during GTS admission, refusal of tenant calls,
  cleanup on expiry, safe migration retries and gRPC ownership enforcement.
- Restart Flight Control and verify worker re-registration. Test degraded checks, an exhausted
  child restart budget and shutdown while discovery is still pending.
- Compare the worker's HTTP status and Directory report during startup, serving and drain.
  A registered instance alone must never pass the test.

For the [proposed policy](#proposed-readiness-policy), run each case in an umbrella process and an OoP
worker, over REST and gRPC where it applies.

- Keep B absent. C serves, `/readyz` is 200, `/healthz` is 200, `/health` names B and Directory
  reports `Serving`. Start B and verify that the state clears without a restart.
- Without the opt-in, the same case stays at 503.
- Hold preparation, GTS admission or a startup hook. `/readyz` stays 503 even if every target is
  ordinary. A failed hook, missing required registration or missing route authenticator still stops
  startup.
- Select B over gRPC only. An absent REST target degrades the process. An absent gRPC service holds
  503.
- Give one consumer a static address and leave another on discovery. The target stays outstanding.
- Use only local and static targets. Count zero discovery probes.
- Reject an unknown service before migrations even when its gear is local. For a valid selection
  with only local or static consumers, verify a diagnostic and no gate.
- With discovery intentionally disabled and no static address, verify persistent 503 for a
  critical target and degraded 200 for an ordinary target. Count zero lookups in both cases.
- Make a check unhealthy while B is absent. Verify 503, a `Starting` report on renewal and selection
  of a healthy replica. Restore the check and verify 200 and `Serving`. Exhaust a child restart
  budget with no blocking condition and verify 200. Start drain with a warm cache in each state
  and verify that `draining` wins immediately.
- Stop B after it resolved. No probe runs, `/readyz` stays 200 and C serves.
- Select targets in both directions between two processes and verify that both become ready. Start
  Flight Control with an ordinary remote AuthN Resolver behind a readiness-gated Service. The
  resolver registers, and protected requests fail closed until then.
- Remove the Directory client and return lookup errors and timeouts. Verify the reason, the entry
  count and the absence of private data.

## More Information

See `libs/toolkit/src/runtime/host_runtime.rs` for wiring and admission,
`libs/toolkit/src/runtime/oop_serve.rs` for route attachment and presence, and
`libs/toolkit/src/runtime/readiness.rs` for state evaluation.

## Traceability

- [PRD](../PRD.md) and [DESIGN](../DESIGN.md)
- `cpt-cf-fr-developer-transparency` — runtime-owned registration and discovery
- `cpt-cf-nfr-graceful-degradation` — explicit readiness and health signals
- `cpt-cf-component-oop-bootstrap` — startup and drain coordination
- `cpt-cf-component-k8s-packaging` — probe configuration
