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

| Question | Authority |
|---|---|
| Which local gears initialize first? | Startup groups and explicit `deps` in the registry |
| Which contracts need discovery? | Consumer wiring outcomes and endpoint overrides |
| Is the process ready? | Startup completion, outstanding targets, health checks, exhausted child restarts and drain state |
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
