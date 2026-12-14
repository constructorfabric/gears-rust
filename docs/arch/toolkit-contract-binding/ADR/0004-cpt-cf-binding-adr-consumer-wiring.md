---
status: accepted
date: 2026-06-02
---

# Discovery-Driven Consumer Wiring via `#[toolkit::consumes]`

> **Implementation:** `libs/toolkit-contract-macros/src/consumes.rs` (`#[toolkit::consumes]`) and the proxy-wiring phase in `libs/toolkit/src/runtime/host_runtime.rs`; used by gears such as `settings-service`. Of the [amendment of 2026-12-13](#amendment-2026-12-13-start-up-order-linking-and-client-entries), the start-up order (`libs/toolkit/src/registry.rs`, #6285 step 2a) and wiring before each gear's `init` with the `WireInput` argument of `WireFn` (`wiring_plan` in `libs/toolkit/src/runtime/host_runtime.rs`, #6285 step 2b) are implemented, and so are the `options` key of the client entries (`toolkit_contract::runtime::client_options`, #6106) and their `transport` key with `#[toolkit::consumes(transports = [...])]` and the `clients.provides` change (`toolkit_contract::wiring::RemoteTransport`, `WireInput::select_transport`, `ClientHub::register_provided_proxy`, `WireOutcome::Provided`, `check_client_transports` in `libs/toolkit/src/runtime/host_runtime.rs`, #5752); the end of forced linking is not yet (#6285).

**ID**: `cpt-cf-binding-adr-consumer-wiring`

## Table of Contents

1. [Context and Problem Statement](#context-and-problem-statement)
2. [Decision Drivers](#decision-drivers)
3. [Considered Options](#considered-options)
4. [Decision Outcome](#decision-outcome)
5. [Pros and Cons of the Options](#pros-and-cons-of-the-options)
6. [More Information](#more-information)
7. [Amendment 2026-12-13: start-up order, linking and client entries](#amendment-2026-12-13-start-up-order-linking-and-client-entries)

## Context and Problem Statement

ADR-0001 defines how a gear *provides* a contract to its consumers via `#[toolkit::provides]`. There
is no symmetric consumer-side counterpart. In the current PoC (`c280de1`), a consumer that needs a
remote implementation must either:

1. Load the **provider's implementation crate** as a stub compiled with `transport = rest` — coupling
   the consumer's binary to the provider's internal types and build artifacts, or
2. Hard-code a static endpoint string in `ClientWiring::Rest { endpoint }` and call `wire_*()`
   manually in `init()` — with no integration with service discovery and no readiness gating.

The `DirectoryService` was extended in `c280de1` with `resolve_rest_service(name)`, which maps a
logical gear name to a live REST endpoint. Vision ADR-0007 (`cpt-cf-adr-eventual-readiness`,
PR #1957) specifies that the OoP runtime should poll `DirectoryService.ResolveRestService(dep)` for
each declared dependency and wire the resulting endpoint into `ClientHub`, gating `/readyz` until all
critical dependencies are resolved. No developer-facing API for that polling loop was defined.

This ADR introduces `#[toolkit::consumes]` as that developer-facing API and specifies how it integrates
with the OoP bootstrap and the embedded (in-process) runtime.

## Decision Drivers

* **SDK-crate-only dependency** — the consumer must depend only on the provider's `*-sdk` crate. Loading
  the provider's implementation crate as a process-time stub must not be required.
* **No static endpoint configuration** — the endpoint of a remote provider is resolved at runtime
  through `DirectoryService`, not hard-coded in `config.yaml` or source code. **Amended by
  `cpt-cf-adr-optional-service-discovery`:** this driver holds for directory-based deployments, but is superseded for
  the explicit directory-less mode (`discovery: none`), where a static `clients.consumes.<dep>.endpoint` is the
  supported resolution mechanism (e.g. a k8s Service URL) rather than a dev/test-only escape hatch.
* **Transparency across runtime profiles** — in Profile 1 (embedded), the local in-process
  implementation is used without any HTTP hop; in Profile 2/3 (OoP), the generated REST or gRPC
  client is wired automatically. Gear business logic sees `Arc<dyn BillingApi>` in both cases.
* **Readiness gating** — a gear must not signal readiness (`/readyz` returning 200) until all of its
  critical dependencies are resolved and wired, consistent with vision ADR-0007.
* **Startup must not block on a dependency** — a consumer has to start, and keep starting cleanly,
  while its provider is absent. Ordering is therefore *not* solved by declaring the dependency; it is
  solved by resolving lazily (see the topology note under
  [What the macro generates](#what-the-macro-generates)). **Amended 2026-12-13:** a consumed provider
  that is in the process is also ordered first; an absent one still adds nothing
  ([amendment](#amendment-2026-12-13-start-up-order-linking-and-client-entries)).
* **Escape hatch** — a developer must be able to override discovery with a static endpoint for local
  development and integration testing.

## Considered Options

* **Option A**: Convention-based auto-wiring — the bootstrap scans every `deps` entry, calls
  `resolve_rest_service(dep)` for each, and attempts to match a registered SDK-trait factory by
  name. No new macro required on the consumer side.
* **Option B**: `#[toolkit::consumes]` explicit macro — consumers declare the contract trait type and the
  logical dep name; the macro registers a typed `ConsumerRegistration`; the bootstrap calls its `wire`
  closure after discovery.
* **Option C**: Retain `ClientWiring::Rest { endpoint }` as the primary wiring path; document it as
  the supported pattern and require authors to configure static endpoints.

## Decision Outcome

Chosen option: **Option B — `#[toolkit::consumes]` explicit macro.**

Option A requires the framework to infer, for every gear name, which Rust trait `TypeId` to wire.
There is no static mapping — a gear may provide multiple contracts — and a convention-based
name→`TypeId` lookup would require either fragile string matching or a global side-table populated
by provider-side inventory items, reintroducing provider-crate linkage. Option C is the status quo;
it does not satisfy the SDK-only or discovery requirements.

### Macro shape

```rust
#[toolkit::gear(name = "orders")]
#[toolkit::consumes(contract = billing_sdk::BillingApi, from = "billing")]
#[toolkit::consumes(contract = inventory_sdk::InventoryApi, from = "inventory")]
pub struct OrdersGear { … }
```

Multiple `#[toolkit::consumes]` attributes are allowed on the same struct, one per dependency trait.
Each is independent; they may name the same or different provider gears. One attribute can also
list several contracts. A top-level `from` applies to every entry, and an entry can set its own
`from` or `resolving_client`:

```rust
#[toolkit::consumes(
    from = "types-registry",
    contract = [
        types_registry_sdk::PlatformTypesRegistryApi,
        types_registry_sdk::TypesRegistryApi,
        billing_sdk::BillingApi(from = "billing"),
    ],
)]
pub struct OrdersGear { … }
```

The list form expands to the same registrations as one attribute per contract. A contract consumed
twice on one struct, in one list or across stacked attributes, is a compile error.

`transport = grpc` (top level, or on one entry) consumes the contract over gRPC; `transport = rest`
is the default:

```rust
#[toolkit::consumes(contract = payments_sdk::PaymentApi, from = "payments", transport = grpc)]
pub struct OrdersGear { … }
```

The transport is chosen here, in code, not in config. REST wires
`<parent>::<Contract>RestResolvingClient` (from `#[toolkit::rest_contract]`), resolved by gear
name; gRPC wires `<parent>::<Contract>GrpcResolvingClient` (from `#[toolkit::grpc_contract]` on a
projection named `<Contract>Grpc`), resolved by its gRPC service name. The SDK must be built with
`rest-client` or `grpc-client` respectively and re-export the resolving client next to the base
trait; `resolving_client = path` overrides the path.

> **Amended 2026-12-13:** the transport is selectable in config, with the code giving the
> compiled-in transports (`transports = [rest, grpc]`) and the default (implemented, #5752); see
> [Client entries](#client-entries-in-clientsconsumes-and-clientsprovides).

### What the macro generates

For each `#[toolkit::consumes(contract = C, from = "name")]` the macro emits an `inventory::submit!`
of a `ConsumerRegistration`:

```rust
inventory::submit! {
    toolkit::discovery::ConsumerRegistration {
        owner_gear: "orders",
        dep_gear:   "billing",
        wire: |hub: &ClientHub,
               resolver: Arc<dyn EndpointResolver>,
               tuning: ClientTuning|
              -> anyhow::Result<WireOutcome> {
            // Short-circuit: Profile 1 in-process impl already present.
            if hub.try_get_local::<dyn billing_sdk::BillingApi>().is_some() {
                return Ok(WireOutcome::Local);
            }
            // This view already holds a proxy for the contract: in a gear's
            // view, a second `#[consumes]` of it (boot error); in the
            // process-wide hub, reuse it.
            if hub.has_remote_proxy::<dyn billing_sdk::BillingApi>() {
                if let Some(owner) = hub.owner() {
                    anyhow::bail!("gear `{owner}` declares #[toolkit::consumes] for \
                                   `billing_sdk::BillingApi` more than once");
                }
                return Ok(WireOutcome::Remote);
            }
            // `tuning` is prepared by the proxy-wiring phase from the consumer's
            // `clients.consumes.<dep>` config and already carries the process's
            // platform-plane credential source, so the resolving client's
            // platform-plane methods attach `X-ToolKit-Internal-Token`
            // (no credential in Profile 1 attaches nothing).
            let client = billing_sdk::BillingApiRestResolvingClient::new(resolver, "billing", tuning);
            hub.register_remote_proxy::<dyn billing_sdk::BillingApi>(Arc::new(client));
            Ok(WireOutcome::Remote)
        },
    }
}
```

With `transport = grpc` the closure differs in two places: it builds
`billing_sdk::BillingApiGrpcResolvingClient::new(resolver, "billing", tuning)`, and both remote
returns are `WireOutcome::RemoteGrpc { service: billing_sdk::BillingApiGrpcResolvingClient::GRPC_SERVICE }`,
so the runtime knows which gRPC service to probe for readiness. `WireFn` and
`ConsumerRegistration` are the same for both transports.

> **Amended 2026-12-13:** `wire` takes the hub and one `WireInput` (resolver, tuning, options,
> config path) instead of positional arguments (implemented, #6285 step 2b); see
> [Wiring before each gear's init](#wiring-before-each-gears-init).

**Each consumer gets its own proxy.** The runtime calls `wire` with the owner gear's view of the
hub, `ClientHub::for_gear(owner_gear)`. Local and scoped registrations are shared by all views;
a proxy registered through `register_remote_proxy` belongs to the view's owner. So two gears that
consume the same contract each get a proxy built from their own `clients.consumes.<dep>` settings
(endpoint, timeout, retry, `require_tls`, pool), whatever the wiring order. `GearCtx::client_hub()`
returns the gear's view, and `get`/`try_get` there return, in order: a local impl, the gear's own
proxy, a process-wide proxy. A local impl registered after wiring still wins. A registration whose
`owner_gear` is not a gear in the process (an SDK-level one such as cluster-sdk's) is wired into
the plain hub, and its proxy is process-wide. One gear declaring the same contract twice would get
one proxy for both declarations. The macro rejects that at compile time for declarations on one
struct. The wire fn also refuses it at boot, but only on the remote path: with a co-located
provider both declarations resolve to the local impl.

> **Amended 2026-12-13:** when the provider is in the process and sets
> `clients.provides.<contract>.transport`, consumers build no proxy of their own and get the
> process-wide one (implemented, #5752, `WireOutcome::Provided`); see
> [Client entries](#client-entries-in-clientsconsumes-and-clientsprovides).

**The short-circuit must use `try_get_local`, not `try_get`.** Proxies are stored apart from
local registrations, and `try_get_local` sees only the latter. `try_get` also returns a
process-wide proxy; reporting that as `Local` would mark the `DependencyChecker` entry resolved.
The checker is sticky, so `/readyz` would go 200 with no provider up.

Two details differ from the sketch this ADR originally carried, both load-bearing:

* **`wire` takes an `Arc<dyn EndpointResolver>`, not a resolved `&str` endpoint.** Wiring therefore
  happens once, at startup, and the client resolves (and re-resolves) the provider address per call.
  A provider that restarts on a new address is picked up without re-wiring the consumer.
* **`wire` returns [`WireOutcome`](../../../../libs/toolkit/src/discovery.rs)**, distinguishing a
  dependency satisfied in-process (`Local`) from one bound to a remote client: `Remote` for a REST
  client, `RemoteGrpc { service }` for a gRPC client. Only remote deps gate `/readyz` and get a
  background resolve loop; a co-located local impl is marked readiness-resolved immediately and
  spawns no directory probe. Returning `()` — as the original sketch did — would have forced every
  embedded-profile gear to wait on a directory it never needs. `WireOutcome` is
  `#[non_exhaustive]`.

**Topology: `#[toolkit::consumes]` does not inject a topo-sort dependency.** An earlier draft of this
ADR had it insert `from` into the gear's `deps`; the shipped macro deliberately does not. Two reasons:
a separate attribute cannot mutate the `&'static` deps baked in by `#[toolkit::gear]`, and
auto-injecting `from` would make the topo-sort *fail* whenever the provider is remote and therefore
absent from the local registry — the opposite of the non-blocking-startup model this ADR is built on.
Co-located hard dependencies stay explicit in `#[toolkit::gear(deps = [...])]`; everything else is
tolerated lazily by the resolving client.

> **Amended 2026-12-13:** each `ConsumerRegistration` adds an ordering edge when its provider is
> in the process and nothing when it is not, which removes the second objection. `deps` is to be
> replaced; see [Start-up order](#start-up-order).

### Runtime integration — proxy-wiring phase (`runtime/host_runtime.rs`)

After init and before post-init, the bootstrap wires every `ConsumerRegistration` into its owner's
view of the hub, then spawns a resolve loop for the deps that bound through discovery:

```text
for each ConsumerRegistration:
    (endpoint, grpc_endpoint, tuning) = read_consumer_wiring(owner_gear, dep_gear)  // ConsumerWiring
    hub = client_hub.for_gear(owner_gear) if owner_gear is a gear here, else client_hub
    resolver = directory, with endpoint / grpc_endpoint (else endpoint) as static
               overrides for REST / gRPC lookups
    outcome = ConsumerRegistration.wire(hub, resolver, tuning)?
    match outcome:
        Local                                      → resolve_now += dep_gear
        Remote, endpoint set                       → resolve_now += dep_gear
        RemoteGrpc, grpc_endpoint or endpoint set  → resolve_now += dep_gear
        Remote, in-process dep serves no REST API  → boot error
        RemoteGrpc, in-process dep serves no gRPC  → boot error
        Remote                                     → probes[dep_gear] += Rest
        RemoteGrpc { service }                     → probes[dep_gear] += Grpc(service)
    if owner_gear wires dep_gear over REST and gRPC and only `endpoint` is set → boot error

mark readiness-resolved: resolve_now - keys(probes)   // no directory probe at all
spawn probe for probes: loop with exponential backoff (100 ms → 200 ms → … → 30 s cap):
    for each dep_gear, for each pending target:
        Rest          → DirectoryService.resolve_rest_service(dep_gear)
        Grpc(service) → DirectoryService.resolve_grpc_service(service)
    mark dep_gear readiness-resolved once all of its targets resolved
    after ~10 rounds, warn once per gRPC service still missing (grpc-hub listen_addr / advertise_addr)

when no dep_gear remains unresolved:
    state = ready   →   /readyz responds HTTP 200
```

> **Amended 2026-12-13:** wiring has moved to right before each gear's own `init` (implemented,
> #6285 step 2b); see [Wiring before each gear's init](#wiring-before-each-gears-init).

A dep is resolved at wiring time only when no consumer of it needs discovery: with one consumer on
a static endpoint and another on discovery, the dep waits for the probe. A dep consumed over both
transports (by one gear or by two) is probed for both targets and becomes ready only when its REST
endpoint and its gRPC service both resolve.

"Serves no gRPC" means the dep is a gear in this process without a gRPC service capability; a
`RemoteGrpc` binding to it could never resolve. When a `RemoteGrpc` client's `clients.consumes` entry sets
knobs a gRPC client does not apply (the REST-only `pool_max_idle_per_host`, `pool_idle_timeout`,
`max_concurrent_requests`, and `stream_reconnect`, since gRPC streams do not reconnect yet), the
phase logs a `warn!` that they have no effect. `clients.provides` with `transport: grpc` warns the same way.

Wiring happens once and up front; the probe only drives *readiness*, not the binding. The client
registered for a `Remote` dep resolves its endpoint per call through the same
`EndpointResolver`, so a provider that restarts elsewhere is followed without re-wiring.

Re-resolution is triggered on `DirectoryClient` reconnect to handle provider restarts. The backoff
policy and reconnect behaviour are consistent with the self-registration retry already specified in
vision ADR-0007.

**The not-found sentinel is load-bearing.** `EndpointResolver` distinguishes
`Ok(None)` ("the lookup succeeded; nothing is registered yet") from `Err` ("the
directory itself failed"), and that distinction decides whether a routine startup
race is logged at `debug` or `warn`. It only works if the directory client
constructs the typed `DirectoryNotFound` sentinel: `DirectoryEndpointResolver`
downcasts to it, and a bare `anyhow` falls through to the `Err` arm. Both clients
must therefore produce it — `LocalDirectoryClient` on an empty `GearManager`
lookup, and `DirectoryGrpcClient` on `tonic::Code::NotFound` — and the
orchestrator's gRPC server must map only genuine not-found to `NotFound` rather
than blanket-mapping every failure. Getting this wrong is not a loud failure: the
system still converges, but every unresolved dependency is reported as a
directory outage, and the resolving client warns on *every* business call to a
provider that has simply not started yet.

> **Amendment (2026-11-23; implementation ownership):** The local client is now
> the service-discovery-owned adapter in
> `gears/system/service-discovery/src/local_directory_client.rs` (see
> [ADR-0011](../../toolkit-oop/ADR/0011-cpt-cf-adr-directory-persistence-and-replication.md)).
> This changes its ownership, not the typed `DirectoryNotFound` contract.

**Endpoint resolution is memoized** for `DirectoryEndpointResolver::TTL` (1500 ms).
Only successes are cached; REST answers are keyed by gear name and gRPC answers by
service name, apart. An attempt that the client's circuit breaker classifies as an
endpoint failure (`cpt-cf-binding-adr-client-circuit-breaker`) calls
`EndpointResolver::invalidate(target)`, at most once per second per endpoint, which
drops that entry; the next call asks the directory again. A provider that moves is
therefore followed at the next call after its old endpoint fails, and otherwise
within roughly the TTL.

**gRPC resolves by service name, not by gear.** `ResolveTarget::Grpc { gear, service }`
resolves through `DirectoryClient::resolve_grpc_service(service)`, which answers with
any healthy instance advertising that service, whichever gear it belongs to (see
`cpt-cf-adr-instance-addressable-discovery`). `from` names the providing gear for
logs, errors, readiness and the in-process check; it does not filter the lookup.
The directory refuses a gRPC service name already owned by another gear, so a name
cannot silently move between gears. The service name carries the contract's major
version (`cpt-cf-binding-adr-contract-versioning`), so each major resolves on its own.

`EndpointResolver` gained default methods for this: `resolve_grpc_endpoint(service)`
(default `Ok(None)`, so a resolver written before gRPC consumers leaves them
unresolved rather than misrouted), `resolve_target(&ResolveTarget)`, and
`invalidate(&ResolveTarget)` (default no-op). `DirectoryResolvingClient` serves both
transports and keeps one client per endpoint URI (up to 16), each with its own
breaker, so the directory's round-robin neither rebuilds clients nor resets breakers.

### Runtime integration — embedded profile (Profile 1)

For a co-located provider the `wire` closure calls `hub.try_get::<dyn BillingApi>()` first; if the
local implementation is already registered it returns `WireOutcome::Local` immediately — no HTTP
client, no discovery call, no polling task, and no `/readyz` gating.

Ordering here comes from `#[toolkit::gear(deps = [...])]`, not from `#[toolkit::consumes]`. If the
provider is declared as a hard dep the topo-sort initialises it first and the short-circuit always
hits; if it is not, the consumer may wire before the provider registers and will fall through to the
resolving client. That is a correctness-preserving fallback rather than a failure — the client
resolves per call — but it costs an HTTP hop to an in-process gear, so declare co-located providers
in `deps` when you want the local path guaranteed.

> **Amended 2026-12-13:** the `#[toolkit::consumes]` edge orders a co-located provider first
> (#6285 step 2a), and the consumer is wired after it, right before its own `init` (#6285 step 2b),
> so the local path is guaranteed without `deps`; see [Start-up order](#start-up-order).

### Consumer wiring: endpoint override + client tuning

Client settings live in their own section of the gear's entry, `gears.<gear>.clients`, next to
`config`, `database` and `runtime`, not inside the gear's `config`:

```yaml
# config.yaml
gears:
  orders:
    config: { ... }                         # the gear's own configuration only
    clients:
      defaults:                             # tuning for every client this gear builds
        timeout: "5s"
        circuit_breaker: { open_for: "30s" }  # see cpt-cf-binding-adr-client-circuit-breaker
      consumes:
        api-contracts:                      # #[toolkit::consumes(from = "api-contracts")]
          max_concurrent_requests: 256
          pool_max_idle_per_host: 256
          # endpoint: "http://localhost:8081"       # optional; omit to keep discovery
          # grpc_endpoint: "http://localhost:50051" # optional; static address for gRPC clients
      provides:
        payment_api:                        # #[toolkit::provides], contract in snake case
          transport: rest
          endpoint: "http://payments:8080"
```

* `clients.consumes.<dep>` is keyed by the dependency (provider) gear name. It is an **object**
  (`ConsumerWiring`) with an optional `endpoint`, an optional `grpc_endpoint`, and a flattened
  `ClientTuning`.
* `clients.provides.<contract>` is the provider side's `ClientWiring`, keyed by the contract trait in
  snake case.
* `clients.defaults` holds `ClientTuning` keys only. It is merged under every entry key by key,
  nested objects (`circuit_breaker`, `retry`) included; the entry wins. A dep with no entry of its own
  still gets the defaults. `defaults` alone never makes a provided contract remote.
* Unknown keys anywhere in the section, and `endpoint` / `grpc_endpoint` / `transport` in `defaults`,
  are boot errors that name the full path (`gears.orders.clients.consumes.billing.timout`). serde's
  `deny_unknown_fields` does not work with a flattened struct, so the reader
  (`toolkit::clients_config`) checks against `ClientTuning::KEYS`.
* An OoP child receives the section from the master with its rendered config (`RenderedGearConfig`);
  a `clients` section in the child's local `--config` replaces it, as `config` does.

**Why a separate section.** The keys belong to the framework, not to the gear. Inside `config` they
reached the gear's own deserializer: a gear with `#[serde(deny_unknown_fields)]` refused them, so
gears declared placeholder fields only to let them through. The same arrangement is common elsewhere:
Spring Cloud OpenFeign keeps per-client settings under `spring.cloud.openfeign.client.config.<name>`
with a `default` entry, Quarkus REST Client under `quarkus.rest-client."<key>"`, Resilience4j under
`instances.<name>` with `configs.default`. The earlier `config.consumer_wiring` and
`config.client_wiring` keys are not read any more.

`ConsumerWiring` carries **no** `transport` tag (contrast the provider-side `ClientWiring`): the
transport is chosen in code, by `transport = …` on `#[toolkit::consumes]`. One `clients.consumes.<dep>`
entry therefore serves every client the gear builds for that dep. A gRPC client reads `timeout`,
`retry`, `require_tls` and `circuit_breaker`; it ignores the REST pool and concurrency knobs, and
the phase warns when they are set for it.

> **Amended 2026-12-13:** `ConsumerWiring` gains optional `transport` and `options` keys; see
> [Client entries](#client-entries-in-clientsconsumes-and-clientsprovides). `options` is implemented
> (#6106), and so is `transport` (#5752).

The circuit breaker is on by default for every client wired here, REST and gRPC; `circuit_breaker:
{ enabled: false }` turns it off for the dep (`cpt-cf-binding-adr-client-circuit-breaker`).

This is the caller-owned config surface that [DESIGN §1.3](../DESIGN.md#13-operational-semantics)
specifies for remote contracts — "Own config (URL, timeout, retry policy) via `ClientConfig`" — now
reachable on the actual high-concurrency gear-to-gear caller. `ConsumerWiring` deserializes into a
`ClientTuning` whose `apply_to(endpoint)` produces that per-call `ClientConfig`.

The proxy-wiring phase (`wire_consumer_registrations` in `host_runtime`) reads the entry via
`toolkit::clients_config::consumer_wiring(...)`, splits it into `(endpoint, tuning)`, threads the process's platform-plane
credential onto the tuning, and hands it to `ConsumerRegistration::wire`. A present-but-unparseable
entry — wrong shape, wrong-typed tuning, or a non-absolute `endpoint` (validated at parse time by
`ConsumerWiring`'s `deserialize_with`) — is a boot error (`RegistryError::ProxyWiring`), matching the
provider side (`toolkit::wiring::read_wiring`); it is never downgraded to discovery.

**`endpoint` present** → REST lookups for the dep return that address, bypassing the directory, and
a REST client of it is readiness-resolved immediately (no probe loop). gRPC lookups return
`grpc_endpoint` when set, else the same `endpoint`. Lookups for a transport with no override still
go to the directory, so `grpc_endpoint` alone pins only the gRPC client. The override is logged at
`warn!`. **Both omitted** → discovery is untouched; only tuning applies. (`StaticEndpointResolver`
in `toolkit::discovery` has the same split through `with_grpc_endpoint`.) The resolver handed to a
wire fn reports a gRPC override through `EndpointResolver::static_grpc_endpoint`, without a lookup;
the default is `None`. A hand-written wire fn whose client cannot resolve per call (cluster-sdk's)
uses it to pin a channel to the configured address.

A gear that consumes one dep over **both** REST and gRPC with only `endpoint` set fails at boot
(`RegistryError::ProxyWiring`): one address cannot serve an HTTP listener and a gRPC listener, and
the error asks for `grpc_endpoint`.

> **Amended 2026-12-13:** this rule stays for a gear that consumes the dep over both transports at
> once. Otherwise `endpoint` is the address of the transport in use, and `grpc_endpoint` is
> deprecated (implemented, #5752); see [Client entries](#client-entries-in-clientsconsumes-and-clientsprovides).

The `<owner>` segment is `ConsumerRegistration::owner_gear`. `#[toolkit::consumes]` takes it from
`name = "..."` of a `#[toolkit::gear]` written below it on the same struct; otherwise it uses the
**kebab-case of the struct's ident** (`struct ApiContractsConsumer` → `api-contracts-consumer`).
If `owner_gear` is not a registered gear, the key will not resolve; the proxy-wiring phase emits a
`warn!` naming both rather than ignoring the override silently.

Known limits of the escape hatch: exactly one address per transport (no list, weights or failover), no fallback to
the directory if that address is dead, no metadata or version predicate, and it is read once at
startup with no hot reload.

**The production guard is deferred, and now superseded for directory-less mode.** This ADR originally specified that
the key's presence in a production configuration should be a fatal startup error. The runtime has no
deployment-profile or environment concept to key that on — `AppConfig` carries no `profile` field — so the guard
would require a deliberate config-schema change first.
`cpt-cf-adr-optional-service-discovery` resolves the direction rather than adding that guard: under the explicit
`discovery: none` mode the static `endpoint` is a **supported** production resolution mechanism, so a blanket
"fatal in production" guard would be wrong. The key remains discouraged (and should still warn) under
`discovery: directory`, where directory resolution is the intended path. That ADR also owns updating the `warn!`
text and the "dev/test" / "Not for production use" doc comments on `ConsumerWiring::endpoint` and
`StaticEndpointResolver` so they distinguish the two modes.

### Readiness response shape

`/readyz` is served from `ReadinessReport` (`toolkit::runtime::readiness`). While a consumed
dependency is still unresolved:

```json
HTTP 503
{ "state": "starting", "ready": false, "unresolved_deps": ["billing"] }
```

Once every remote (`Remote` or `RemoteGrpc`) dependency has resolved:

```json
HTTP 200
{ "state": "ready", "ready": true }
```

`state` is the primary signal and has four variants — `starting`, `ready`, `degraded`, `draining`.
`degraded` maps to `200` (serving with a healthcheck reporting reduced functionality), `draining`
to `503` during graceful shutdown. `ready` is a convenience mirror of `state ∈ {ready, degraded}`
for probes that would rather not encode the state→status mapping. `unresolved_deps` lists only
dependencies bound remotely and is omitted from the body when empty — a dependency satisfied
in-process ([`WireOutcome::Local`](#what-the-macro-generates)) never appears there.

This is the shape specified by the accepted eventual-readiness ADR
(`cpt-cf-adr-eventual-readiness`).

### Known limitation: "resolved" is not "conformant"

**Accepted, not fixed.** A dependency is marked resolved as soon as the directory
returns *any* live endpoint for the gear name. Nothing checks that the provider
actually serves this contract: not the base path, not the schema, not the major
version. A consumer of `PaymentApiV2` therefore goes Ready against a provider
that only serves `/v1/**`, and discovers the mismatch as a 404 on its first call.
There is no contract identity on the wire — no hash, no version handshake — so
schema evolution rests entirely on `oasdiff` in CI.

Two things make this tolerable rather than dangerous. Both versions of a contract
are normally served by the *same* provider (ADR-0007: parallel traits on one
router), so "the gear is up but serving the wrong major" means a genuinely
mis-deployed topology rather than routine startup churn. And the failure is a
clean 404 at the call site, not silent data corruption.

A gRPC consumer is better placed: it resolves the service name, which carries the
major version (`billing.v2.PaymentApi`), so it does not go Ready against a provider
serving only another major. Within one major it still cannot tell an older minor
release apart; a call to an RPC that release lacks returns canonical `Unimplemented`
(`cpt-cf-binding-adr-contract-versioning`).

Related and deliberate: `DependencyChecker` stores a bare `bool` per dependency,
so `Local`, directory-resolved, and static-override all collapse into one
`true`. `/readyz` cannot distinguish them. `unresolved_deps` is the only
per-dependency detail exposed.

Closing this needs a contract identity exchanged at resolve time — the provider
advertising which contracts and majors it serves, and the consumer checking its
own `base_path`/version from the IR against that. That is a wire-protocol
addition on both sides and belongs in its own ADR; tracked as follow-up.

### Relationship to `#[toolkit::provides]`

`#[toolkit::provides]` (ADR-0001, producer side) generates a `wire_<contract>()` method on the
gear struct. `ClientWiring::Rest { endpoint }` within `#[toolkit::provides]` remains valid as a
standalone-mode override for provider gears that also act as self-contained OoP processes
(e.g., the `api-contracts` example with `transport = rest`). It is not the primary wiring path for
consumers in a multi-gear topology. The `wire_*` methods are not removed; they remain usable in
unit tests and manual integration setups.

### Consequences

* Consumers depend only on the `*-sdk` crate (e.g., `billing-sdk`). The provider's implementation
  crate (`billing`) is never a direct or transitive dependency of the consumer binary.
* `ConsumerRegistration` and its `inventory::submit!` become part of the public API surface of
  `toolkit` (`toolkit::discovery`); changes to its fields are semver breaking changes.
* Gears declaring `#[toolkit::consumes]` that are built as in-process libraries still compile; the
  generated `inventory::submit!` is emitted unconditionally. In Profile 1 builds the bootstrap
  iterates the registrations and the `try_get` short-circuit fires for all of them.
* Init cycle detection stays with `deps`, not with `consumes`: a cycle `orders → billing → orders`
  is caught by the existing topo-sort only for providers the author declared in
  `#[toolkit::gear(deps = [...])]`. A consumed-but-undeclared provider is invisible to cycle
  detection by design — it may not even be in this process. The resolving client's per-call lookup
  is what makes that safe: a mutual dependency degrades to `ServiceUnavailable` until both sides are
  up, instead of deadlocking startup. **Amended 2026-12-13:** cycle detection covers `#[toolkit::consumes]`
  edges between gears in the process; see [Start-up order](#start-up-order).
* `SecurityContext` propagation: the generated `BillingApiRestClient` extracts the raw bearer token
  from the passed `SecurityContext` and forwards it in the `Authorization` header. The full
  `SecurityContext` struct is not serialised over the wire; the receiving gear reconstructs context
  from the incoming `Authorization` and `x-secctx-bin` headers via its own middleware, consistent
  with vision ADR-0002 (`cpt-cf-adr-auth-edge-only`).

### Confirmation

* Unit test: macro expansion for `#[toolkit::consumes(contract = BillingApi, from = "billing")]`
  produces a `ConsumerRegistration` with the correct `owner_gear`, `dep_gear`, and a `wire`
  closure that compiles against `billing_sdk` alone (no `billing` impl crate in scope).
* Unit test: `wire` short-circuits when `hub.try_get::<dyn BillingApi>().is_some()`, returning
  `WireOutcome::Local` so the dep never gates `/readyz`.
* Unit tests (`consumes.rs`): `transport = grpc` wires `<Contract>GrpcResolvingClient` and returns
  `RemoteGrpc { service: …::GRPC_SERVICE }`; REST is the default; an entry can set its own
  transport; an unknown transport is a compile error.
* Runtime tests (`host_runtime.rs`): a gRPC dep resolves only when its service is published (a REST
  endpoint of the gear does not count); a dep consumed over both transports waits for both;
  `grpc_endpoint` pins only the gRPC client; one `endpoint` for both transports is a boot error,
  also when the two transports are wired in different batches (`host_runtime_transport_tests.rs`).
* Integration tests (`api-contracts`): `grpc_consumer_runtime.rs` runs a gRPC consumer through the
  `HostRuntime` phases against a provider published by a gRPC hub; `grpc_resolving.rs` covers
  eventual readiness, a provider that moved, the breaker, per-major routing and `Unimplemented`.
* Integration test (Profile 1): `OrdersGear` initialises after `BillingGear` (topo-sort);
  `wire` short-circuits; `hub.get::<dyn BillingApi>()` returns the local implementation.
* Integration test (Profile 2/OoP): `OrdersGear` starts as OoP; bootstrap polls
  `resolve_rest_service("billing")`; wires `BillingApiRestClient`; `/readyz` transitions 503 → 200.
* Negative compile test: `cargo check --package orders` with only `billing-sdk` (not `billing`) in
  `Cargo.toml` must pass.
* Negative runtime test: static endpoint key present in a config tagged `profile = production`
  causes a fatal startup error with a clear message.

## Pros and Cons of the Options

### Option A: Convention-Based Auto-Wiring

Bootstrap iterates `deps`, calls `resolve_rest_service`, and for each resolved name searches a global
name → `TypeId` registry to find the matching factory.

* Good, because no new macro syntax is required on the consumer side.
* Bad, because a gear that provides multiple contracts (e.g., `BillingApi` and `AuditApi`) requires
  an additional disambiguation step that cannot be expressed by name alone.
* Bad, because the factory is only available if the provider's inventory item was linked into the
  binary, reintroducing provider-crate linkage — the exact problem this ADR exists to eliminate.
* Bad, because convention-based name→type mapping is fragile across rename refactors; the framework
  cannot distinguish a missing dep from a misspelled dep name until runtime.

### Option B: `#[toolkit::consumes]` Explicit Macro (chosen)

Consumer declares the contract type and dep name explicitly. Macro generates a typed factory owned
by the consumer binary. No inference, no provider linkage.

* Good, because the trait type is explicit — the compiler verifies it exists in the SDK crate at
  `cargo check` time.
* Good, because the factory is owned by the consumer binary; no provider code needs to be linked.
* Good, because one macro attribute per consumed contract serves as clear, greppable documentation
  of gear dependencies.
* Neutral, because requires a new macro attribute; adds a small amount of syntax to learn.
* Neutral, because adding a consumed contract requires both a `Cargo.toml` dep on the SDK crate and
  a `#[toolkit::consumes]` attribute — two places. Mitigated: omitting either produces a loud
  compiler error before any tests run.

### Option C: Static `ClientWiring::Rest { endpoint }` as Primary Path

Document the current pattern; require authors to configure static endpoints.

* Good, because no new framework code is required.
* Bad, because violates the SDK-only dependency requirement — the provider crate is still needed as
  a stub in many configurations.
* Bad, because static endpoints make multi-instance load-balancing and provider restart recovery
  impossible without manual configuration changes.
* Bad, because there is no readiness gating — a consumer that cannot reach its provider fails at
  the first call site with a generic HTTP error rather than at startup with a structured `/readyz`
  503 that identifies the unresolved dependency.

## More Information

* ADR-0001 — contract source of truth:
  [`0001-cpt-cf-binding-adr-contract-source-of-truth.md`](./0001-cpt-cf-binding-adr-contract-source-of-truth.md)
  — `#[toolkit::provides]` (producer side); this ADR adds the symmetric consumer-side counterpart.
* Vision ADR-0007 (PR #1957) `cpt-cf-adr-eventual-readiness` — specifies the background dependency
  resolution loop and readiness gating model; this ADR implements the developer-facing API for that
  mechanism.
* Vision DESIGN.md (PR #1957) § `cpt-cf-component-oop-bootstrap` — lists "background dependency
  resolution — poll `DirectoryService` for each `deps` entry, wire REST clients into `ClientHub`"
  as a gap; this ADR closes it.
* Vision ADR-0002 (PR #1957) `cpt-cf-adr-auth-edge-only` — defines `SecurityContext` propagation
  semantics (`bearer_token` forwarded via `Authorization` header, full context via `x-secctx-bin`);
  the generated REST client must conform to this protocol.
* Directory SDK extension: `libs/system-sdks/sdks/directory/src/api.rs` — `resolve_rest_service`
  added in `c280de1`; this ADR depends on that method being present. gRPC consumers use
  `resolve_grpc_service`.
* `cpt-cf-binding-adr-grpc-projection` (ADR-0008) — the generated `<Contract>GrpcResolvingClient`
  and `<BASE>_GRPC_SERVICE`.
* `cpt-cf-binding-adr-client-circuit-breaker` (ADR-0009 in this folder) — the breaker in every
  wired client and the endpoint-failure hook that calls `EndpointResolver::invalidate`.
* Resolving runtime: `libs/toolkit-contract/src/runtime/resolving.rs` (`DirectoryResolvingClient`,
  `ResolveTarget`, `EndpointResolver`), gated on `runtime-client`; resolvers in
  `libs/toolkit/src/discovery.rs`.
* Topo-sort entry point: `libs/toolkit/src/registry.rs` — `build_topo_sorted`, over the
  `#[toolkit::consumes]` pairs (`RegistryBuilder::register_consumes`, fed by `discover_and_build`)
  and the `after` / `deps` targets of `#[toolkit::gear]`
  ([amendment of 2026-12-13](#amendment-2026-12-13-start-up-order-linking-and-client-entries)).
* `ClientHub`: `libs/toolkit/src/client_hub.rs` — `try_get`, `register`, `get` are the three methods
  used by the generated `wire` closure.
* Wiring integration point: `libs/toolkit/src/runtime/host_runtime.rs` —
  `wire_consumer_registrations`, at the start-up points `wiring_plan` gives each registration
  (mostly right before its owner's `init`, see the
  [amendment of 2026-12-13](#wiring-before-each-gears-init)). It is shared by both runtime paths
  (in-process host and OoP serving); `bootstrap/oop.rs` contains no consumer-wiring code.
* Consumer client tuning: this ADR's original scope was *discovery* (the endpoint alone), so the
  wired client used a hardcoded `ClientTuning::default()`. It now parses `clients.consumes.<dep>` into
  `ConsumerWiring` (optional `endpoint` + flattened `ClientTuning`) and threads it through `WireFn`
  into the resolving client — the caller-owned config specified for remote contracts.

## Amendment 2026-12-13: start-up order, linking and client entries

**Accepted, partly implemented.** [Start-up order](#start-up-order), `deps` ordering like `after`
and the ratchet of [migration of `deps`](#migration-of-deps) steps 1–2 are implemented (#6285 step
2a; `tools/scripts/check_deps_ratchet.py`), and so are
[wiring before each gear's `init`](#wiring-before-each-gears-init) and the `WireFn` input struct
(#6285 step 2b), and so are the `options` key (#6106) and the `transport` key and the
`clients.provides` change (#5752) of
[client entries](#client-entries-in-clientsconsumes-and-clientsprovides); the `deps`
re-export and the rest of the migration are the rest of #6285. Until they land, the sections above
describe the runtime; each passage this amendment reverses carries a pointer here.

### Why

`#[toolkit::gear(deps = [x])]` stops a gear from running out of process:

* **It links the provider.** The macro emits `pub use ::x as _gear_dep_x`
  (`libs/toolkit-macros/src/lib.rs`), so every binary that contains the gear also contains `x`, and
  every `#[toolkit::consumes(from = "x")]` there resolves to `WireOutcome::Local`. This breaks the
  SDK-crate-only driver of this ADR.
* **An absent provider is fatal.** Registry construction fails with
  `RegistryError::UnknownDependency` when `x` is not in the process (`libs/toolkit/src/registry.rs`).
* **It is the only source of `init` order.** Before #6285 step 2b consumers were wired after the
  `init` of a whole group (`run_startup_phases` in `libs/toolkit/src/runtime/host_runtime.rs`): a
  registration with a system-group owner or provider after the system group's `init`
  (`wire_system_clients`), the registry clients of GTS publication before the publication barrier
  (`wire_registry_clients`), and every other one after the application group's `init`. A
  `ctx.client_hub().get::<dyn X>()` in an application gear's `init` therefore worked only because
  `deps` started `x` first.

Readiness does not use `deps`: `/readyz` already gates on `#[toolkit::consumes]` only.

### Start-up order

* **Edges from `#[toolkit::consumes]`.** Each `ConsumerRegistration` adds the edge
  `dep_gear` → `owner_gear` when both are gears in the process, and different ones. When `dep_gear`
  is not in the process, there is no edge and the consumer gets its resolving client, as before. An
  absent provider therefore no longer breaks the sort. When `owner_gear` is not a gear in the process
  (an SDK-level registration), there is no edge either; its wiring point is given
  [below](#wiring-before-each-gears-init).
* **`after` for order without a contract.** The syntax is `#[toolkit::gear(after = ["tenant-resolver"])]`:
  string literals with runtime gear names, as in `from`. It only orders: it links nothing, and a named gear that is not in the
  process adds no edge and no error.
  A missing gear is therefore found only when a consumer asks for its client, so a gear takes a
  security client (AuthN, AuthZ, tenant resolver) with the failing `get()` and never serves without
  it ([gear registration template](../../../toolkit_unified_system/10_checklists_and_templates.md#gear-registration-template)).
* **Groups.** The rule that a system gear cannot depend on an application gear
  (`RegistryError::SystemDependsOnApplication`) applies to `#[toolkit::consumes]` and `after` edges.
  An edge from an application gear to a system gear is satisfied by group order: the system group
  starts first.
* **Cycles.** A cycle in the combined graph (`#[toolkit::consumes]` and `after` edges) is a start-up
  error that names the gears in the cycle. The combined graph of today's gears has no cycle.
* **Deterministic order.** The system group starts before the application group, as today. Within
  each group, among gears whose edges are satisfied, the lexicographically smallest gear name starts
  first, so the order is the same on every run. Before #6285 step 2a it was not:
  `build_dependency_graph` took the node order from a `HashMap`, and gears with no edge between them
  could start in a different order from run to run.
* `stop` keeps running in reverse order.
* **Reported edges.** `GearEntry::deps()` (`libs/toolkit/src/registry.rs`) and the `dependencies`
  field of the service-discovery gears API (`gears/system/service-discovery/src/domain/service.rs`,
  `api/rest/dto.rs`) report the computed ordering edges of the process: the `#[toolkit::consumes]`
  edges whose provider is present, plus the `after` targets (including `deps` while it is an alias),
  as runtime gear names. They are computed when the registry is built, so the field does not empty
  as gears migrate, and it stays after `deps` is removed. Before #6285 step 2a the values were the
  `deps` list, which the macro maps to runtime gear names (`authn_resolver` → `"authn-resolver"`).
  The set of values changed (edges from `#[toolkit::consumes]` appear, edges to absent gears go, and
  the implicit service-discovery edge described under
  [Wiring before each gear's `init`](#wiring-before-each-gears-init) is listed). This is a visible
  change of the `dependencies` field, called out in the PR of #6285 step 2a. The signature changed
  from `&'static [&'static str]` to `&[&'static str]` over an owned list in `GearEntry`.

### Wiring before each gear's `init`

A gear's `ConsumerRegistration`s are wired right before that gear's `init`, in both groups and on
the OoP path, not once after the group's `init`. Providers ordered before it have registered their
local clients by then, so `client_hub().get::<dyn X>()` in `init` returns the local client or the
gear's own proxy in either topology. Readiness stays process-wide and keyed by dependency name
(`DependencyChecker`, `libs/toolkit/src/runtime/readiness.rs`); the targets of the per-gear batches
merge through `pending_targets` (`libs/toolkit/src/runtime/host_runtime.rs`). Registrations that are
already wired before their owner's `init` today (an application owner with a system-group provider,
and the GTS registry clients) keep that point.

A registration whose owner is not a gear in the process (an SDK-level one, such as cluster-sdk's)
has no `init` to precede. It is wired into the process-wide hub:

* **Provider in the process:** right after the provider's `init`, because the provider registers its
  local client there. cluster-sdk's `wire` checks `try_get_local::<dyn ClusterClient>()`, and
  cluster registers `LocalClusterClient` in its `init` (`gears/system/cluster/cluster/src/gear.rs`).
  Before #6285 step 2b such a registration waited for a whole group: with a system-group provider,
  `wire_system_clients` wired it after every system gear's `init`; with an application-group one, it
  was wired after every application gear's `init`.
* **Provider absent:** once a directory client is guaranteed. On the in-process path that is after
  the system group's `init`, because service-discovery registers `DirectoryClient` in its `init`
  (`gears/system/service-discovery/src/gear.rs`). On the OoP path it is before any `init`, because
  `run_oop_serving` registers the directory client first.
  An in-process host without service-discovery keeps the same point, after the system group's
  `init`, and wires with no directory client: the runtime logs an error and passes
  `NullEndpointResolver` (`libs/toolkit/src/discovery.rs`), which resolves nothing. A static address
  in `gears.<owner>.clients.consumes.<dep>` resolves the dependency; without one it stays unresolved
  and `/readyz` stays `503`. An SDK's `wire` can refuse this case instead: cluster-sdk's fails
  start-up when it finds no static address, no `POD_NAMESPACE` and no directory
  (`gears/system/cluster/cluster-sdk/src/wiring.rs`).

Per-gear wiring needs service-discovery's `DirectoryClient` to exist. When service-discovery is
linked, it is therefore implicitly first in the system group: an implicit ordering edge runs from
service-discovery to every other system gear in the process, and it appears among the reported edges. A process without service-discovery (Profile 1
with discovery off, see `run_startup_phases` in `libs/toolkit/src/runtime/host_runtime.rs` and
`cpt-cf-adr-optional-service-discovery`) has no such edge; per-gear wiring then uses static
endpoints only, and a consumer that needs the directory behaves as today.

`WireFn`, the type of `ConsumerRegistration::wire`, takes one input struct (resolver, tuning,
options, config path), so its signature changes once for this amendment. Implemented in #6285 step
2b as `toolkit::discovery::WireInput`, `#[non_exhaustive]` with a constructor; the hub stays a
separate first argument. `options` carries the entry's `options` block since #6106.

### No forced linking

The `_gear_dep_x` re-export is removed. The binary decides which gears it contains: its
`registered_gears.rs` (`use x as _;` per gear) or the application crate Gearbox generates from GDL.
A gear left out by mistake is not an error under `after` and `#[toolkit::consumes]`, so each binary
gets a snapshot test of its registered gears. The `cargo-shear` ignore entries that exist only for
the re-export are removed with it.

### Migration of `deps`

1. `deps = [x]` orders like `after = ["x"]`, with the crate identifier mapped to the gear name as
   today (`authn_resolver` → `"authn-resolver"`), and no longer fails when `x` is absent. Its
   re-export goes as described in [No forced linking](#no-forced-linking).
2. `deps` raises no compiler warning, because `-D warnings` would fail CI for every gear not yet
   migrated. A CI ratchet stops the number of `deps` entries from growing.
3. Each gear moves to `#[toolkit::consumes(from = "x", contract = ...)]` for each contract its code
   uses (its `init` lookups show which), `after` for order without a contract, and nothing for
   edges to system-group gears.
4. At the end `deps` is a compile error. That change breaks external users of `toolkit-macros`, and
   it waits until Gearbox no longer projects `colocated_deps` from `deps`.

Expected split of the roughly 55 `deps` edges in gears and examples as of this amendment:

| Edges | Target | Becomes |
|---|---|---|
| ~18 | `authz_resolver` | `#[toolkit::consumes]` of `authz_resolver_sdk::AuthZResolverApi`. This needs the SDK's `rest-client` feature, and adds `/readyz` gating when authz-resolver runs in another process |
| ~27 | `tenant_resolver`, `authn_resolver`, `credstore`, `resource_group` and others | `after`, until the provider has a contract a consumer can declare |
| ~10 | `types_registry`, `grpc_hub` | dropped: both are in the system group, which starts first |

### Client entries in `clients.consumes` and `clients.provides`

```yaml
gears:
  orders:
    clients:
      consumes:
        types-registry:
          transport: grpc          # runtime: which client is built and how readiness probes it
          endpoint: "http://..."   # runtime: static address of the picked transport, no directory probe
          timeout: "5s"            # transport knobs (ClientTuning), same keys and place as today
          options:                 # client options: schema, defaults and validation owned by the SDK
            cache:
              max_entries: 2048
```

* `transport` is optional. The code declares which transports are compiled and the default:
  `#[toolkit::consumes(transports = [rest, grpc], transport = rest)]` compiles a resolving client
  for each listed transport. The entry's `transport` picks among them at boot. A transport that is
  not compiled in is a boot error naming the config path. Readiness follows the client the consumer
  uses. Its own client is probed in the directory on the picked transport, or is resolved when wired
  if that transport has a static address. A consumer that gets the process-wide proxy of
  `clients.provides` (first row of the table below) does not use this `transport`, so it is not
  probed; that proxy has a static `endpoint`, so the dependency is resolved when wired.
  A gear that consumes contracts of one dep over different transports (per-contract
  `transport =` in code) keeps that split; the entry-level key then applies only to contracts that
  compile more than one transport.
  *As implemented in #5752:* the key takes `rest` or `grpc` (`toolkit_contract::wiring::RemoteTransport`);
  any other value, `local` included, is a boot error naming `…clients.consumes.<dep>.transport`. With no
  `transports`, only `transport` is compiled in; `transport` (default `rest`) must be listed, and
  `resolving_client` takes one transport (compile errors). The wire fn calls
  `WireInput::select_transport(compiled, default)` before its local short-circuit: the entry's value
  when compiled in, else the code's default, and a flag when compiled in. After every registration is
  wired, the runtime fails (`check_client_transports`) for an entry whose `transport` no registration
  of the (gear, dependency) pair compiled in, also when a co-located provider won. A contract compiled
  for one transport keeps it when the entry asks for another, so the error comes only when no contract
  of the pair compiled the value in. An entry `transport` of a dependency the gear wires no
  registration of has no effect: the runtime logs a `warn!` naming its config path, once per entry,
  after the last start-up wiring. What wiring shows about a pair is accumulated over every wiring
  batch of start-up (`check_client_entries` in `libs/toolkit/src/runtime/host_runtime.rs`): one pair
  can be wired in several, such as an application gear's clients of a system provider after the
  system group and its GTS publication before its `init`.
  **Duty of a hand-written wire fn:** call `WireInput::report_compiled(&[...])` with its fixed
  transport (or `select_transport` if it picks), before any early return, the local short-circuit
  included. A wire fn that omits it never reports its transport compiled in, so an entry `transport`
  for its dependency fails start-up as "not compiled in" unless another registration of the pair
  reports it; without an entry `transport` nothing changes. In this repository the GTS-publication
  registry clients report `rest` and cluster-sdk reports `grpc`.
* `options` is always passed to the SDK together with the binding kind, local or remote. The SDK
  parses it and decides whether it applies to a local binding, for example by wrapping the local
  client per consumer (`wrap_local`, proposed in the
  [#6106 comment of 2026-12-08](https://github.com/constructorfabric/gears-rust/issues/6106#issuecomment-7510242332)).
  *Implemented in #6106* as `toolkit_contract::runtime::client_options::ConsumedClient` (re-exported
  from `toolkit::discovery`), which every resolving client a `#[toolkit::consumes]` wire fn can
  register implements. The wire fn calls `parse_options` with the block, the binding
  (`Binding::Local` or `Binding::Remote`) and the entry's config path before its local
  short-circuit, and `build` with the parsed options only for a remote binding. Clients generated by
  `#[toolkit::rest_contract]` and `#[toolkit::grpc_contract]` have no options and accept any block
  unread: one entry serves every contract of the dependency, so a client without a schema cannot
  tell another SDK's option from a typo. Validation is the job of the SDK that owns a schema; the
  Types Registry SDK is the first (`options.cache`). `wrap_local` is not implemented: a local
  binding gets the shared client already registered for the contract (the co-located provider's
  local client, or any other `ClientHub::register` registration), and an SDK whose options would matter there validates them and warns
  that they are not applied. A per-consumer local slot in `ClientHub`, which `wrap_local` needs,
  is a follow-up. When the owner is not a registered gear, every consumer shares one
  process-wide proxy: the first builds it, and a later consumer's non-empty `options` are logged
  with a `warn!` as ignored.
* `endpoint` is the static address of the transport in use for the dep, including a transport
  picked in config from `transports = [rest, grpc]`.
* `grpc_endpoint` is deprecated, and a `warn!` names the entry when both keys are set. For a gRPC
  client it still wins over `endpoint`, as today (`grpc_static = grpc_override.or_else(rest_override)`
  in the proxy-wiring phase, `libs/toolkit/src/runtime/host_runtime.rs`), also when gRPC was picked
  in config. Only a gear that consumes the dep over both transports at once (per-contract
  `transport =` in code) needs the pair: `endpoint` for REST and `grpc_endpoint` for gRPC, and
  `endpoint` alone stays a boot error (the both-transports check in the same file).
  *As implemented in #5752:* the `warn!` fires once per entry, after the last start-up wiring, when
  both keys are set, except when the gear wired the dependency over both REST and gRPC, in any
  wiring batches, which needs the pair. The both-transports check also counts every batch, and fails
  in the batch that wires the second transport. `grpc_endpoint` alone, or with a picked
  `transport: rest`, is accepted without a warning or an error, as before.
* Every entry, its transport knobs and its `options` are parsed and validated at boot, also when a
  co-located provider wins, so a typo fails in a single-process run. Errors name the consuming gear,
  the dependency and the full config path. Existing entries stay valid.
  *As implemented in #6106:* the runtime parses every entry's keys and transport knobs; `options`
  are validated by the SDK, which sees them only when a wire fn of the gear for that dependency
  runs (a `#[toolkit::consumes]` or GTS-publication registration), and only an SDK with a schema
  rejects anything. A non-empty `options` block that no client read (the gear consumes nothing
  from the dependency, or only clients without options) is not an error: the runtime logs a
  `warn!` naming its config path after start-up wiring.
* One entry serves every contract the gear consumes from the dependency, so all SDK clients of one
  provider gear share one `options` schema: each of them parses the same block, and a client that
  has no options accepts it unread.
* `clients.provides.<contract>.transport` registers a process-wide remote proxy, as
  `ClientRegistration::remote` does (`libs/toolkit/src/runtime/runner.rs`), instead of a local
  registration. Before #5752 it registered the client in the shared local map, so every consumer's
  wire fn reported `WireOutcome::Local` although the provider is remote.
  Now `Local` means in-process, and these consumers report `WireOutcome::Provided`.
  Readiness still does not probe the remote provider, as it does not probe a consumer's static
  `endpoint`; whether to probe static addresses is left open.

Precedence for one contract:

| Provider gear | `clients.provides.<contract>.transport` | Every consumer of the contract gets | Consumer's `transport` and `endpoint` | Consumer's `options` |
|---|---|---|---|---|
| in the process | `rest` or `grpc` | the process-wide proxy from `provides`; no consumer builds its own | ignored; a `warn!` names the entry if either is set | validated, passed to the SDK as remote |
| in the process | absent or `local` (`ClientWiring::Local`) | the local client | ignored; a `warn!` names the entry if either is set | validated, passed to the SDK as local |
| not in the process | not applicable | its own proxy, as today | applied | validated, passed to the SDK as remote |

The first row supersedes step 4 of the plan in the #6106 comments, where per-consumer proxies win:
one process-wide proxy per contract gives one circuit breaker and one connection pool, and no
consumer can silently bypass the provider-side choice.

*As implemented in #5752:* `#[toolkit::provides]` registers a REST or gRPC client with
`ClientHub::register_provided_proxy` (process-wide, whichever view registers it, and marked as
provided) and the local client with `register`, as before. The consumer's wire fn, and the
GTS-publication wire fn, check `has_provided_proxy` right after the local short-circuit and return
`WireOutcome::Provided`, building nothing. A plain process-wide proxy (`ClientRegistration::remote`
from a composition) is not "provided" and keeps its former treatment. In the first two rows the
`warn!` fires once per entry, whichever wiring batches wire its contracts, and names the keys the entry sets itself that have no effect:
`transport`, `endpoint`, `grpc_endpoint`, tuning knobs such as `timeout` and `require_tls`, and a
non-empty `options` block; keys inherited from `clients.defaults` are not reported.

**Amended 2026-12-14 (#5752): readiness of the first row.** A `WireOutcome::Provided` dependency is resolved at
wiring time, exactly like a consumer's static `endpoint`: the provided client always has the static
`endpoint` of its `clients.provides.<contract>` entry, and no directory lookup could change where it
goes. To make that safe, the `endpoint` of a `rest` or `grpc` provides entry is validated as an
absolute URI (scheme and host) at boot, like a consumer's `endpoint`; anything else is a boot error
naming `gears.<gear>.clients.provides.<contract>.endpoint`. Probing static addresses is left open.

### Consequences of the amendment

* `WireFn` changes once, to the input struct above. It is public API of `toolkit` through
  `ConsumerRegistration::wire` (see Consequences above).
* A gear consuming a co-located provider starts after it with no extra declaration, and gets the
  local client in `init`.
* A binary links only the gears it lists. A worker no longer carries the providers its gears
  consume.
* Gearbox's `colocated_deps`, projected from `deps`, goes away with `deps` (issue in
  `constructorfabric/gearbox`).

### Confirmation of the amendment

* Registry tests: order from `#[toolkit::consumes]` and `after`, an absent provider adds no edge, a
  cycle names its gears, system → application is refused, and the order is the same across runs.
* Runtime tests: a consumer's `init` gets the local client of a co-located provider and a proxy for
  a remote one; readiness with per-gear wiring batches; `make e2e-oop` and `make test-event-broker-cutover`.
* Per binary: a snapshot of its registered gears.
* At the end: no `deps = [` left in the repository apart from the compile-fail test.
* Client entry `transport` (#5752): config tests for each value, an unknown value and its path
  (`clients_config_tests.rs`); macro tests for `transports = [...]` and its compile errors
  (`consumes.rs`, trybuild `consumes_transports*`); runtime tests for the pick and its readiness, two
  consumers of one provider on different transports, `endpoint` for a picked gRPC client, a transport
  not compiled in failing start-up, the per-pair rule, a local provider winning over an explicit
  transport, the no-effect warning for the entry's own keys, independent tuning of two consumers,
  consumers of a `clients.provides` client (also a provider gear and its consumer through the full
  start-up, and an invalid provides `endpoint` failing it), and the `grpc_endpoint` deprecation and
  its exception (`host_runtime_transport_tests.rs`); provides `endpoint` validation
  (`wiring.rs`, `wiring_tests.rs`); the GTS-publication wire fn using a provided registry client
  (trybuild `gts_publication_publisher_consuming_its_registry`); the real `PaymentApi` SDK on both transports and a
  `clients.provides` provider (`api-contracts/tests/consumes_transport.rs`), and a `HostRuntime` run
  whose entry picks gRPC with `endpoint` and calls a tonic server
  (`api-contracts/tests/consumes_transport_runtime.rs`).
