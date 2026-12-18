---
status: accepted
date: 2026-06-02
---

# Consumer wiring and contract resolution

**ID**: `cpt-cf-binding-adr-consumer-wiring`

## Decision summary

**Current API (accepted).** Declare each SDK contract with `#[toolkit::consumes]`. HostRuntime installs a
consumer-specific resolving client when the provider has no registration in the process. Use `get()`
after registration, normally in `post_init` or later. A consumer declaration adds no startup or drain edge.

**Under review in #6286.** [Lazy contract bindings](#lazy-contract-bindings) would let application gears
obtain handles during serial `init` in either provider order. The examples distinguish the prototype
from the API available on `main`. Implementation is tracked in #6285.

| Developer task | Available on main | Proposed opt-in path |
|---|---|---|
| Acquire a client | `get()` requires an existing target | `bind()` accepts a planned demand during init |
| Publish a contract | The provider calls its generated `wire_*` method or registers directly | HostRuntime wires eligible providers after successful init |
| Use a local provider | Existing registration wins at wiring time | The plan identifies the provider before registration |
| Start a cycle | Eager lookups can require conflicting startup order | Store handles in either order and defer calls until serving |

## Contents

- [Context and problem statement](#context-and-problem-statement)
- [Developer experience and migration examples](#developer-experience-and-migration-examples)
- [Decision outcome on main](#decision-outcome)
- [Consumer configuration](#consumer-wiring-endpoint-override--client-tuning)
- [Lazy contract bindings under review](#lazy-contract-bindings)
- [Compatibility and migration](#backward-compatibility-and-migration)
- [Alternatives](#considered-options) and [confirmation](#confirmation)

## Context and Problem Statement

A consumer needs a typed client whether the implementation runs locally or behind a network endpoint.
Linking the implementation through `deps` also constrains startup. A static URL couples the caller to one
deployment. Discovery must tolerate peers that start later or move, while keeping credentials and tuning
separate for each consumer. Startup, endpoint resolution and permission to perform an operation are
different checks.

### Developer experience and migration examples

These excerpts compare the existing API with the proposed opt-in path exercised in the prototype.

#### Consumer change in Account Management

**Before.** Account Management lists `authz_resolver` in `deps`. Its `init` needs the AuthZ client to be registered already.

```rust
let authz = ctx.client_hub().get::<dyn AuthZResolverApi>()?;
```

**After.** Declare the SDK contract on the gear and acquire a handle in `init`. This partial diff isolates AuthZ. The remaining legacy edges still protect other eager lookups.

```diff
+#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
 #[toolkit::gear(
     name = "account-management",
-    deps = [authz_resolver, resource_group, tenant_resolver],
+    deps = [resource_group, tenant_resolver],
```

```rust
let authz = ctx.client_hub().bind::<dyn AuthZResolverApi>()?;
```

Store the handle for protected operations. Acquiring it grants no permissions. If authorization is unavailable, the operation must fail closed.

Keep `authz-resolver-sdk` in the consumer's `Cargo.toml`. Once all direct implementation uses are gone, remove the consumer's dependency on the provider crate. The embedded binary explicitly links AuthZ Resolver. A separate AM worker can omit it. The same call site works in both deployments.

| Composition | Target of a bound handle |
|---|---|
| Local provider with default wiring | The provider's registered implementation |
| Local provider with a `clients.provides` transport override | The provider's registered transport client |
| Separate process | The consumer's proxy with its own `clients.consumes` settings, using REST or opt-in gRPC when the contract and endpoint support it |

#### Provider change in API Contracts

**Before.** The gear declares both payment contracts with `#[toolkit::provides]` and wires each version in `init`.

```rust
#[async_trait]
impl Gear for ApiContracts {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.wire_payment_api(ctx).await?;
        self.wire_payment_api_v2(ctx).await?;
        tracing::info!("api-contracts initialized");
        Ok(())
    }
}
```

**After.** Keep both declarations and their factories. HostRuntime invokes the generated wiring after the default hook succeeds.

```rust
impl Gear for ApiContracts {}
```

A gear with setup work keeps its `init`. For example, the AM prototype initializes hierarchy state there. The predicate on the gear runs afterwards, so the factory runs only when that state exists.

```rust
#[toolkit::provides(
    contract = account_management_sdk::hierarchy::TenantHierarchyReadApi,
    auto_wire = self.hierarchy_read.get().is_some(),
    local = self.local_hierarchy_read,
    transports = [local, rest],
)]
```

A disabled contract cannot satisfy a required local binding. During migration, an existing explicit registration by the same owner satisfies the wiring step. Legacy consumers can keep `get()` and their ordering requirements.

#### A cycle across two processes

Suppose A provides `PaymentApi` and consumes `PaymentApiV2`, while B does the reverse. Each stores the peer handle during initialization. Once serving, A can call B and B can call A on independent requests. Neither initializer waits for its peer. An unconditional A → B → A call chain would still recurse.

In the AM prototype, a plugin hosted by Tenant Resolver reads AM's hierarchy through a bound contract. The read handler must use local state without asking Tenant Resolver to resolve the same tenant. When a root is required, guard the read locally until that root is usable.

## Decision Outcome

The following sections describe the shipped path shared by embedded and OoP hosts.

### Macro shape

```rust
#[toolkit::consumes(contract = billing_sdk::BillingApi, from = "billing")]
#[toolkit::consumes(contract = inventory_sdk::InventoryApi, from = "inventory")]
#[toolkit::gear(name = "orders")]
pub struct OrdersGear;
```

Multiple `#[toolkit::consumes]` attributes are allowed on the same struct.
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
#[toolkit::gear(name = "orders")]
pub struct OrdersGear;
```

The list form expands to the same registrations as one attribute per contract. A contract consumed
twice on one struct, in one list or across stacked attributes, is a compile error.

`transport = grpc` (top level, or on one entry) consumes the contract over gRPC; `transport = rest`
is the default. Which scenario uses which transport and auth plane is listed in
[toolkit-oop DESIGN § 3.11](../../toolkit-oop/DESIGN.md#311-transport-per-scenario):

```rust
#[toolkit::consumes(contract = payments_sdk::PaymentApi, from = "payments", transport = grpc)]
#[toolkit::gear(name = "orders")]
pub struct OrdersGear;
```

The transport is chosen here, in code, not in config. REST wires
`<parent>::<Contract>RestResolvingClient` (from `#[toolkit::rest_contract]`), resolved by gear
name; gRPC wires `<parent>::<Contract>GrpcResolvingClient` (from `#[toolkit::grpc_contract]` on a
projection named `<Contract>Grpc`), resolved by its gRPC service name. The SDK must be built with
`rest-client` or `grpc-client` respectively and re-export the resolving client next to the base
trait; `resolving_client = path` overrides the path.

### What the macro generates

Each declaration submits a `ConsumerRegistration` with an owner gear, a provider gear and a typed
wiring function. Put `#[toolkit::consumes]` above `#[toolkit::gear]` so it can read the explicit
gear name. Otherwise the owner defaults to the struct name in kebab case. The owner selects the hub
view and configuration. An unknown owner can leave an override unused. HostRuntime uses the process-wide hub for such registrations, including SDK-level clients.

### Relationship to `#[toolkit::provides]`

On main, `#[toolkit::provides]` generates `wire_<contract>`. The provider explicitly calls it to register
the result of its local factory or a configured transport client. The shared provider registration is
visible to all consumer views. A local registration in the hub therefore describes ownership and does
not by itself prove a call stays in memory.

### Runtime integration

1. The registry orders gears within startup groups using explicit `deps`. A missing hard dependency
   or a cycle of hard dependencies fails startup. `#[consumes]` does not link a provider crate.
2. HostRuntime wires registrations in batches. System clients and clients needed for GTS publication
   have earlier phases. Remaining application consumers are wired after application `init` and before
   `post_init`. An arbitrary application client is therefore not guaranteed during `init`.
3. For each owner, HostRuntime reads client settings and supplies the appropriate resolver and tuning.
   The generated function checks `try_get_local`. A hit returns `WireOutcome::Local`. Plain `try_get`
   could also see a consumer proxy and would confuse it with a provider registration.
4. Otherwise the function installs a resolving proxy in the owner's view and returns `Remote` for REST
   or `RemoteGrpc { service }` for gRPC. A registered in-process dependency with no usable local
   registration, static override or API for the selected transport fails wiring. A later discovery
   probe never installs a second proxy.

### Discovery and readiness

| Target | Resolution | Discovery gate |
|---|---|---|
| Provider registration | Already in the hub | None |
| Static proxy | Configured URI | None, even if unreachable |
| Discovered REST proxy | Provider gear name | Wait for a REST endpoint |
| Discovered gRPC proxy | Versioned gRPC service name | Wait for that service |

HostRuntime collects outstanding targets across consumers and wiring batches. A static address for
one consumer cannot satisfy another consumer's discovery requirement. All required targets for a
provider must resolve. With no Directory client, discovery targets remain unresolved. The readiness
probe stops tracking a target after initial resolution. Generated clients still resolve on calls.

Directory prefers `Ready` or `Healthy` instances. If none qualify, it can return a `Registered`
instance or a `Quarantined` instance during the grace period after lease expiry. It excludes
observed `Draining` instances and records past grace. This lets two workers discover one another
without waiting for joint readiness. Callers must still handle unavailable operations.

The resolver treats typed `DirectoryNotFound` as an ordinary miss (`Ok(None)`). Directory errors and
lookup timeouts leave the probe pending with diagnostics. REST and gRPC use separate success caches.
`DirectoryEndpointResolver` caches hits for 1.5 seconds. The circuit breaker can invalidate a failed
target so a subsequent call can discover a replacement. See [ADR-0009](0009-cpt-cf-binding-adr-client-circuit-breaker.md).

A REST lookup identifies a gear, not its API version. A missing route can still return 404. A gRPC
service name includes the major version, but cannot prove that a particular method exists. See
[ADR-0008](0008-cpt-cf-binding-adr-grpc-projection.md) and
[OoP readiness](../../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md) for the complete probe semantics.

### Consumer wiring: endpoint override + client tuning

Client settings live in their own section of the gear's entry, `gears.<gear>.clients`, next to
`config`, `database` and `runtime`, not inside the gear's `config`:

```yaml
# config.yaml
gears:
  orders:
    config: {}                         # the gear's own configuration only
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

The declaration selects the transport on main. The consumer entry supplies tuning and endpoints.
The gRPC path uses timeout, retry, TLS requirement and circuit breaker settings. REST-only connection
pool, concurrency and stream reconnect settings produce warnings for gRPC. Invalid entries fail
startup with the configuration path.

| Override | REST | gRPC |
|---|---|---|
| Neither | Discovery | Discovery |
| `grpc_endpoint` only | Discovery | Static gRPC address |
| `endpoint` only | Static REST address | Also used for a gRPC-only client |
| Both | `endpoint` | `grpc_endpoint` |

A consumer using both remote transports for the same provider must supply `grpc_endpoint` if it
sets `endpoint`. A pinned address has no Directory fallback or hot reload. A provider registration
still takes precedence. An explicit provider transport applies process-wide. Consumer transport
selection and SDK-specific options are separate work in #5752 and #6106.

## Lazy contract bindings

**Proposal only (#6286).** These rules apply to opt-in consumers in the prototype. They describe the target for #6285.

A consumer declares `#[toolkit::consumes(contract = billing_sdk::BillingApi, from = "billing")]` and can acquire the handle in its application gear's `init`.

```rust
let billing = ctx.client_hub().bind::<dyn billing_sdk::BillingApi>()?;
```

Acquiring a handle does not wait for billing to start. An undeclared or ambiguous binding fails at acquisition with the consumer, contract and provider information. A provider present only as a transport endpoint does not imply a local implementation.

### Acquiring a handle

Application gears may bind consumed contracts lazily. `#[toolkit::consumes]` declares a contract dependency. `#[toolkit::provides]` identifies contracts served by a local application gear. Acquiring a handle and resolving its target are separate operations.

Before application `init` the runtime turns each demand into a `ClientHub` plan keyed by consumer, contract and optional scope. Planning alone leaves existing wiring and readiness unchanged. The first `ClientHub::bind` on the consumer's own view installs the handle.

- If the provider is a local application gear that declares the contract with `#[toolkit::provides]`, the handle resolves only what that gear registered. That is its impl or its `clients.provides` transport client.
- Otherwise the handle resolves only the consumer's own remote proxy.

Both paths use weak references to cache targets so that cyclic bindings do not keep providers alive. System providers retain eager wiring. Only contracts with a generated lazy client are eligible. Other contracts keep their existing wiring. See the [prototype design](../DESIGN.md#lazy-binding-prototype) for eligibility and implementation details.

### Provider lifecycle

Application initialization stays serial. A gear implements `Gear` explicitly. The default `init` succeeds without work, so a gear with no lifecycle hooks can use `impl Gear for MyGear {}`.

After a provider's `init` succeeds, HostRuntime runs its eligible `#[provides]` wiring before starting the next gear, within the same startup timeout. A failed hook skips automatic wiring. A wiring failure aborts startup. Conditional providers decide from initialized state. A required local binding cannot silently switch to a remote proxy if its provider skips registration. Existing explicit wiring by the same owner satisfies the automatic step.

### Readiness for bound clients

A first bind during `init` adds a readiness requirement. Validate the local registration once the consumer has bound the handle and the provider has completed its wiring step. Validate a remote proxy after consumer wiring. Missing required targets fail startup at these checkpoints. A first bind outside `init` requires its target immediately.

A handle can exist before its target. Invoking it in that interval returns `BINDING_PENDING` before dispatch. Waiting could block a later provider in the same startup sequence. Once a proxy exists, endpoint discovery uses normal transport errors and retry policy within the caller's deadline. A discovery miss does not become `BINDING_PENDING`. Never infer that replaying a write is safe from a timeout.

A cycle of handles is valid. Do not require mutual calls during initialization or wait for joint readiness before serving routes. Keep normal route publication and discovery readiness checks. Directory registration alone cannot establish domain readiness. When a local invariant is required, check it in health reporting and guard the affected operations directly. A 503 on `/readyz` does not prevent calls.

### Scopes and transport

Scopes are optional and installed explicitly by composition. Ordinary plans have none. Strict registrations reject duplicates. Legacy scoped registrations replace the old target and invalidate its cache.

Each consumer's proxy owns its transport settings, including deadlines and TLS, independent of other consumers at the same endpoint and of registration order.

With the transport policy proposed in ADR-0013 (#6288), the binding must retain the remote client’s TLS context, credentials and discovery state. Recheck the transport policy for each new endpoint. Never fall back to plaintext on TLS failure. A provider-wide override must be explicit. Scope selection and remote plugin discovery are separate proposals under #6191.

## Backward compatibility and migration

Keep eager `get()` and `try_get()`, explicit provider wiring, system startup and GTS admission intact.
Retain existing hard dependencies until eager calls, plugins and shutdown constraints have been audited.
Link intended providers explicitly in the composition root. Check the registered gear set and dependency
tree before removing an edge. A contract declaration introduces no new drain ordering. Final removal
of `deps` is tracked in #6384.

## Considered Options

- **Infer contracts from gear names.** A provider may expose several contracts and versions. Typed
  declarations identify the trait and generated client at compile time.
- **Require static endpoints.** This prevents automatic recovery when an instance moves. Keep addresses
  as explicit overrides.
- **Derive startup order from contracts or add `after`.** This rejects cycles of handles that require
  no calls at startup. Existing lifecycle constraints remain explicit during migration.
- **Wait in parallel initializers or serve early.** Mutual waits can exhaust both deadlines. In the
  [cold-start experiment](../DESIGN.md#why-serial-initialization-is-sufficient), an early HTTP write
  survived the peer's failed initialization despite both probes returning 503.

## Confirmation

Test local, static and discovered targets, multiple consumers and mixed transports, duplicate declarations,
missing Directory and endpoint replacement. Verify that contract consumers work with SDK dependencies alone.
For the proposal, exercise both serial orders, mixed eager and lazy consumers, missing and conditional
providers, failed hooks, calls before dispatch, isolated credentials, scoped replacement and release
of cyclic handles on shutdown.

## More Information

The implementation lives in `libs/toolkit-contract-macros/src/consumes.rs`, `libs/toolkit/src/client_hub.rs`,
`libs/toolkit/src/runtime/host_runtime.rs` and `libs/toolkit/src/discovery.rs`. See the [binding requirements](../PRD.md)
and [design](../DESIGN.md) for contract eligibility and implementation details.
