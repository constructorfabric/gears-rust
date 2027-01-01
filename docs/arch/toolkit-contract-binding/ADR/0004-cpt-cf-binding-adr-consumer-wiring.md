---
status: accepted
date: 2026-06-02
---

# Consumer wiring and contract resolution

**ID**: `cpt-cf-binding-adr-consumer-wiring`

## Decision summary

**Can A call B from `A.init()`? In the proposed lifecycle, yes.** Enable parallel application initialization
for the caller and individual publication for the provider. Then `bind()` returns
a handle immediately. The async call can wait for B within A's deadline.
Independent gears have no guaranteed start or completion order. This works
in one process and across processes.

**Status.** The accepted [eager API](#decision-outcome) remains available. Two
parts of the model below are implemented:

- `bind()`, `bind_scoped()`, `with_binding_deadline` and the owner's local calls
  under a transport override ([lazy client bindings](../DESIGN.md#lazy-client-bindings), #6851).
- The combined declaration, `expose = [rest]` and typed field selection
  ([REST authoring and server ownership](0003-cpt-cf-binding-adr-projection-server-gen.md#combined-declaration-and-route-exposure), #6850).

Application `init` is still sequential, so a gear can store a handle in `init()`
in any order, but can call only a provider that has already registered. A
provider calls `self.wire_*` in `init()`, also for an exposed contract. Parallel
`init`, its implicit deadline, automatic provider wiring, individual publication
and replay remain proposals under review in #6286; #6285 tracks them. The
examples marked **After** describe the full opt-in model. Gear migrations follow
the delivery plan in #6226.

## Contents

- [One call from client to server](#one-call-from-client-to-server)
- [Typed field selection in Model Registry](#typed-field-selection)
- [Developer experience and migration examples](#developer-experience-and-migration-examples)
- [Startup, cycles and deadlines](#lazy-contract-bindings)
- [Readiness](#readiness-for-bound-clients)
- [Failure and recovery](#failure-and-recovery)
- [Compatibility and migration](#backward-compatibility-and-migration)
- [Existing API reference](#decision-outcome) and [client configuration](#consumer-wiring-endpoint-override--client-tuning)
- [Alternatives](#considered-options) and [verification](#confirmation)

## Context and Problem Statement

A consumer should need only the SDK to call a provider in another process. A hard `deps`
edge can also link that provider into the consumer's binary. Removing the edge alone
makes an eager lookup depend on which gear happens to initialize first.

### Developer experience and migration examples

| Task | Before · main | After · proposed |
|---|---|---|
| Get a client in `init()` | `get()` needs a registration now | `bind()` returns a handle for a declared contract |
| Call the client in `init()` | An eager dependency may require B first | An async call can wait for B with a deadline |
| Provide a contract | Call `self.wire_*` explicitly | Keep `#[provides]` and the factory. The host wires eligible contracts. Add `expose = [rest]` to mount HTTP routes |
| No setup work | Implement `init()` for wiring | Use `impl Gear for MyGear {}` |
| Move B to another process | Audit eager lookups and linking | Keep the call site. Change composition and transport configuration |

The following excerpts omit unrelated fields and imports. The host enables the
[proposed lifecycle](../DESIGN.md#what-the-host-enables) for the participating gears.

#### One call from client to server

**Proposed in #6467.** The SDK author declares `get_invoice` once. The
consumer calls `payments.get_invoice(caller, invoice_id).await?` through
`PaymentApiV2` in both deployments. The diagram follows a call to a local
implementation or to a REST provider found through Directory.

```mermaid
flowchart TD
    Caller["Consumer calls get_invoice"] --> Handle["PaymentApiV2 handle from bind()"]
    Handle -->|Local implementation| Service["Provider implements PaymentApiV2"]
    Handle -->|Remote REST| Resolver["PaymentApiV2RestResolvingClient"]
    Resolver -->|Select endpoint| Client["PaymentApiV2RestClient"]
    Client -->|HTTP GET| Route["Authenticated invoice route"]
    Route -->|Generated server| Generated["Generated handler"]
    Route -->|Custom server| Custom["Gear handler"]
    Exposure["Provider opts in with expose = [rest]"] -.->|Host mounts routes at setup| Route
    Generated --> Service
    Custom --> Service
```

For REST, the client sends `GET /api-contracts/v2/invoices/{invoice_id}`.
The server supplies the authenticated caller's security context. The client
decodes the response into an invoice or a contract error. The provider
chooses **one server mode per projection** in the SDK. The two
handler branches show alternatives for that same request.

| Role | What you write or configure | What ToolKit supplies |
|---|---|---|
| SDK author | One signature, SDK types, idempotency, HTTP verb and path | A transport-free base trait and a separate REST projection |
| Consumer | Declare `#[consumes]`, call `bind::<dyn PaymentApiV2>()` on ClientHub and use the handle | A binding to the selected target. With `rest-client`, the SDK supplies the resolving client and HTTP client shown above |
| Provider | Implement `PaymentApiV2`, declare `#[provides]` and supply the local factory | Automatic wiring for eligible contracts |
| Generated REST server | Enable `rest-server` and set `expose = [rest]` on the provider | Generated handlers and automatic registration of routes and OpenAPI operations |
| Custom REST server | Choose `server = manual` and supply one registrar for all handlers, policies and OpenAPI operations through `OperationBuilder` | The same generated clients and HTTP binding. With `expose = [rest]`, the host calls your registrar |
| Host | Configure composition, transport, credentials and lifecycle | Binding plans and [publication checks](#provider-lifecycle) |

`transports` lists the provider's outbound client options. `expose` selects
inbound protocols. Omitting `expose` preserves existing registration code.
Several projections can share a listener. The opt-in
[gRPC projection](0008-cpt-cf-binding-adr-grpc-projection.md) has its own
generated client and a hand-written tonic server.

#### Typed field selection

**Option A of #6467.** The derive is `toolkit_odata_macros::Projection`; the
trait of the same name and the rest of the runtime are in `toolkit-odata`. The
[example crate](../../../../examples/toolkit/model-registry-select) applies them
to Model Registry without changing its SDK. A model picker needs only an ID and a
display name. The consuming gear defines the result type. The SDK supplies
`ModelFields` and an extension method for this operation. Here `Projection`
selects data fields. The REST projection above describes the HTTP binding.

```rust
use toolkit_odata_macros::Projection;

#[derive(Projection)]
#[projection(of = ModelFields)]
struct ModelSummary {
    id: Uuid,
    name: String,
}

let page = client.list_models_as::<ModelSummary>(&ctx, &query).await?;
```

| Binding | What happens for the same call |
|---|---|
| Local | The adapter calls the existing SDK and copies `entry.model.id` and `entry.model.name` into each summary. |
| Out of process over REST | The client sends `GET /model-registry/v1/models?$select=id,name` for an otherwise empty query. It decodes the selected fields directly. |

Both return `Page<ModelSummary>` with the original page metadata. Call
`client.list_models(&ctx, &query)` without a selection for full
`ModelEntryV1` rows. The derive checks field names and Rust types at compile
time. The typed method rejects a separate selection before calling the
provider. A missing selected field fails decoding unless the wire mapping
explicitly defines omission as `None`. Nullability alone is insufficient.

Keep the generic method outside the base trait so existing `dyn` callers,
implementations and mocks continue to compile. The target binding chooses
the adapter once. The [Model Registry example](../DESIGN.md#model-registry-field-selection)
has separate local and REST adapters. Automatic selection through ClientHub
remains part of the proposal. This decision covers Local and REST only.

#### One invoice contract from SDK to provider

Start in the SDK. In the combined form the author keeps one declaration per
method; `contract_v2.rs` of the API Contracts example is written this way, and
`rest_v2.rs` only re-exports the generated projection from its old path. The
documentation settings and error lists below illustrate the syntax. Use the
published responses when migrating an existing API.

```rust
#[toolkit::contract(
    gear = "api-contracts", version = "v2",
    rest(base_path = "/api-contracts/v2", require_full_coverage,
         openapi_docs, errors(400, 404, 500))
)]
pub trait PaymentApiV2: Send + Sync {
    /// Charge a payment
    ///
    /// Reuse the same scoped idempotency key on retry.
    #[idempotency(IdempotentWrite)]
    #[post("/payments/charge")]
    #[retryable]
    #[rest(errors(400, 409, 500))]
    async fn charge(&self, ctx: SecurityContext, req: ChargeV2Request)
        -> Result<ChargeV2Response, CanonicalError>;

    /// Get an invoice
    ///
    /// Return the invoice visible to the caller.
    #[idempotency(SafeRead)]
    #[get("/invoices/{invoice_id}")]
    async fn get_invoice(&self, ctx: SecurityContext, invoice_id: String)
        -> Result<Invoice, CanonicalError>;
}
```

The developer implements `PaymentApiV2` and retains the local factory.
The macro emits the separate REST projection, client and route registrar.
Keep the existing gear attribute and v1 declaration alongside this one.

```rust
#[toolkit::provides(
    contract = api_contracts_sdk::PaymentApiV2,
    local = Self::build_local_v2,
    transports = [local, rest],
    expose = [rest],
)]
// Other gear attributes omitted.
pub struct ApiContracts;
```

The host obtains the local implementation from `build_local_v2` and calls
the generated registrar with that service, the router and the OpenAPI
registry. The gear needs no `impl RestApiCapability` for these routes.
An outbound REST override changes the client for other gears.
Incoming requests still reach the local implementation. Preserve the
existing SDK module paths and v1 registration during migration.

For a custom server, replace the example's REST options with

```rust
rest(base_path = "/api-contracts/v2", require_full_coverage, server = manual)
```

Remove `#[rest(errors(...))]` from `charge`. The custom registrar owns
the summaries and error lists for both methods through `OperationBuilder`.
With `expose = [rest]`, supply that registrar to the host as
`rest_registrar = path::to::register`. To keep full
control of router setup, omit `expose` and register the projection in
`RestApiCapability` as today. Never register the same route twice.
See the [Resource Group provider](../DESIGN.md#resource-group-provider-example).
Keep the verbs, paths, idempotency and client retry settings in the SDK.
The consumer keeps the [same call](#a-call-inside-init). Both choices follow
[ADR-0003](0003-cpt-cf-binding-adr-projection-server-gen.md#combined-declaration-and-route-exposure)
and the [same publication checks](../DESIGN.md#contract-authoring-and-publication).

**What happens on the first call?** Suppose the consumer calls
`get_invoice` from parallel `init()` while the provider is still starting.
The handle can wait within the caller's budget. A generated handler and a
custom handler both stay unavailable until their provider has completed
its required startup and host checks. An unrelated gear can still keep
`/readyz` at 503. If the connection fails after dispatch, the
[recovery rules](#failure-and-recovery) permit at most one eligible
replacement read. Explicit retry on the keyed `charge` allows the configured
client policy only. The resolver never replays that write.

#### Consumer change in Account Management

**Before — eager lookup.** Account Management lists `authz_resolver` in `deps`. Its `init` needs the AuthZ client to be registered already.

```rust
let authz = ctx.client_hub().get::<dyn AuthZResolverApi>()?;
```

**After — lazy binding.** Declare the SDK contract on the gear and acquire a handle in `init`. This partial diff isolates AuthZ. The remaining legacy edges still protect other eager lookups.

```diff
+#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
 #[toolkit::gear(
     name = "account-management",
-    deps = [authz_resolver, resource_group, tenant_resolver],
+    deps = [resource_group, tenant_resolver],
```

```rust
// Safe in init(), even when AuthZ Resolver has not started yet.
let authz = ctx.client_hub().bind::<dyn AuthZResolverApi>()?;
```

Store the handle for protected operations. Acquiring it grants no permissions. If authorization is unavailable, the operation must fail closed.

Keep `authz-resolver-sdk` in the consumer's `Cargo.toml`. Once all direct implementation uses are gone, remove the consumer's dependency on the provider crate. The embedded binary explicitly links AuthZ Resolver. A separate AM worker can omit it. The same call site works in both deployments.

| Composition | ClientHub target |
|---|---|
| Local provider with default wiring | The provider's registered implementation |
| Provider's own view for the selected registration with a local implementation and a configured client | Its published local implementation, even under a REST or gRPC override. No remote fallback. |
| Other gear or process hub with a `clients.provides` transport override | The provider's registered transport client |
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

**After — no manual wiring.** Keep the two `#[provides]` declarations and their factories.
HostRuntime calls the generated wiring for each enabled contract. If wiring was the only
reason to implement `init()`, the entire lifecycle implementation becomes

```rust
impl Gear for ApiContracts {} // Default init(). No self.wire_* calls.
```

Keep `init()` if the gear has setup work. See [conditional providers](#conditional-providers)
for contracts that depend on the result.

#### A call inside init

In a host using the proposed lifecycle, suppose A needs one invoice to initialize. B provides `PaymentApiV2`. A declares this
dependency above `#[toolkit::gear]`.

```rust
#[toolkit::consumes(contract = api_contracts_sdk::PaymentApiV2, from = "api-contracts")]
#[toolkit::gear(name = "invoice-reader")]
struct InvoiceReader;
```

Inside `InvoiceReader::init()`, assume the caller has a valid `SecurityContext` and invoice ID.

```rust
// Before: the provider must already have registered a client.
let payments = ctx.client_hub().get::<dyn PaymentApiV2>()?;
```

```rust
// After: bind() returns immediately. No provider startup order is required.
let payments = ctx.client_hub().bind::<dyn PaymentApiV2>()?;

// Optional in init(): only this call waits. The host supplies the deadline.
let invoice = payments.get_invoice(caller, invoice_id).await?;
```

If A only needs payments later, store the handle and skip the read. The call site is
identical for embedded, REST and supported gRPC deployments.

## Lazy contract bindings

[Acquiring a handle](#acquiring-a-handle), the
[owner's local calls](#calling-a-gears-own-implementation) and explicit deadlines are
implemented. The parallel lifecycle around them is proposed. A declaration describes what a gear
consumes. It adds no startup or shutdown edge. There is no `after` list to maintain.

### A cycle across two processes

An arrow means **must finish a call before initialization can complete**.
The examples assume both peers use the proposed lifecycle.

| During startup | Outcome, assuming healthy peers and sufficient time |
|---|---|
| A and B each store a handle | Both can finish independently |
| `A.init() → B`, B only stores A's handle | B can finish and unblock A, whichever starts first |
| `C.init() → A` and `A.init() → B` | B becomes callable, then A, then C |
| `A.init() → B` and `B.init() → A` | Neither can publish. A deadline or cancellation breaks the wait. Propagating the error fails startup |

During migration, also check retained `deps`. If A still declares `deps = [B]`,
B must finish before A starts. A call from `B.init()` back to A would block
startup even if A never calls B.

A cycle of handles is valid. A cycle of required calls cannot make progress.
At request time, avoid recursive calls too. For example, a Tenant Resolver plugin
reading Account Management's hierarchy must reach a handler that can answer from
local state without resolving the same tenant through the plugin again.

### Acquiring a handle

An undeclared, ambiguous or unsupported binding fails at acquisition. A planned
handle can exist before its target. A first bind after the initialization window
requires an installed target.

Before application `init` the runtime turns each demand into a `ClientHub` plan keyed by consumer, contract and optional scope. Planning alone leaves existing wiring and readiness unchanged. The first `ClientHub::bind()` on the consumer's own view installs the handle.

- If the provider is a local application gear that declares the contract with `#[toolkit::provides]`, the handle resolves only what that gear registered. Apply the [self-call rule](#calling-a-gears-own-implementation) to the provider's own view.
- If that gear offers no `local` transport and its config selects none, the handle uses the consumer's own proxy.
- If the provider is absent from the process, the handle uses the consumer's own proxy. Consumer wiring creates it after `init()`. The proposed host prepares it before parallel `init()`.
- If the gear is present but has no matching provider declaration, `bind()` is refused. Declare the contract on the provider first.

The target is fixed when the handle is created. A pending or failed local provider never turns into a remote call.

Both paths use weak references to cache targets so that cyclic bindings do not keep providers alive. System providers retain eager wiring. Only contracts with a generated lazy client are eligible. Other contracts keep their existing wiring. See [lazy client bindings](../DESIGN.md#lazy-client-bindings) for eligibility and implementation details.

### Provider lifecycle

HostRuntime prepares proxies for absent application providers before parallel init.
It schedules independent application gears concurrently while respecting retained
legacy prerequisites. No application may depend on the relative order of independent
gears across restarts.

For **individual publication**, distinguish three operations. A caller can
hold a handle while the provider is still starting.

| Operation | Who acts and when | What becomes available |
|---|---|---|
| Acquire a handle | Consumer A calls `bind()` for a declared dependency during `init()` | A can store the handle. An async call can wait within A's startup deadline. |
| Prepare the implementation | Provider B can build private service state during `init()`. Its local factory can return that instance or construct one during automatic wiring after `start()`. | B can use its initialized state internally. Construction alone gives other gears no access. |
| Publish the provider | The host runs B's automatic wiring after B completes `init()`, `post_init()` and `start()`, in that order. | Publish B's contracts together once all required wiring succeeds. Each remote surface also needs its authentication checks before accepting calls. |

A failed hook prevents publication of that provider. A hook or wiring failure
aborts host startup. Calls already made to completed peers may have had effects.
See [publication sequencing](../DESIGN.md#publish-each-provider-independently).

#### Calling a gear's own implementation

During startup, use B's private service with the required caller context.
Only call operations whose prerequisites are ready. B can hold a declared
handle but waiting for its own publication blocks startup. Automatic wiring
does not make `get()` available in `post_init()`.

After publication, B uses its usual SDK lookup. For a `#[provides]` contract
with a local factory, no new attribute is needed. This also holds today, when B
calls `wire_<contract>` itself.
For an explicit [scope](#scopes-and-transport), select the instance first.

```rust
let payments = ctx.client_hub().get::<dyn PaymentApiV2>()?;
```

With B's own gear context this returns B's local implementation, even if
`clients.provides` selects REST or gRPC. Incoming generated routes use the
same instance. Other gears in the process and the process hub keep the
configured client. This avoids routing B back through its own endpoint.
If B's local target is unavailable, fail its lookup without a network call.
Preserve caller authorization. See [routing and factory failures](../DESIGN.md#route-calls-by-the-owning-gear).

**Migration check.** Legacy `post_init()` runs after group initialization and
consumed-client proxy wiring. A provider that explicitly registered its own
client in `init()` could also retrieve it there. Replacing that registration
with automatic wiring removes this early `get::<dyn MyApi>()` guarantee.
Use private state or keep legacy registration and lifecycle until the hook
can run independently. Moving shared registration before `post_init()`
would let local consumers reach an unfinished provider even with HTTP closed.

### Conditional providers

A gear with setup work keeps its `init()`. For example, the AM prototype initializes hierarchy state there. The predicate on the gear runs afterwards, so the factory runs only when that state exists.

```rust
#[toolkit::provides(
    contract = account_management_sdk::hierarchy::TenantHierarchyReadApi,
    auto_wire = self.hierarchy_read.get().is_some(),
    local = self.local_hierarchy_read,
    transports = [local, rest],
)]
```

A disabled contract cannot satisfy a required local binding. During migration, an existing explicit registration by the same owner satisfies the wiring step. Legacy consumers can keep `get()` and their ordering requirements.

### Readiness for bound clients

These facts change at different times. None of them implies the next.

| Fact | Question it answers |
|---|---|
| Handle acquired | Can A refer to B? |
| Provider published | Has B finished its hooks, wiring and authentication checks, so that it accepts calls? |
| Directory presence | Is there a candidate address for B, and what state did it last report? |
| Process readiness | Should this process receive normal traffic? |
| Operation prerequisites | Can this call succeed now, given domain state and authorization? The handler checks this |

B may serve an authenticated call while an unrelated gear keeps `/readyz` at 503.
In the proposed policy a process can also be `degraded` with 200 while calls to an
absent B fail.

Missing required local registrations or remote proxies fail startup at the wiring
checkpoint. A remote endpoint may appear later. On main it holds back
[process readiness](#discovery-and-readiness). In the
[proposed policy](#proposed-effect-on-readiness) only a target selected by the
application composition does. Never wait for both processes to report ready before
either may publish.

### Deadlines and cancellation

`with_binding_deadline(deadline, cancel, call)` is
[implemented](../DESIGN.md#calls-waits-and-lifetime) and has to be written at the call.
In the proposed lifecycle, bound async calls in parallel `init()` inherit its remaining
deadline and cancellation in the same task. Waiting for registration, discovery and any transport attempts share
one budget. A nested limit can only shorten it. Explicitly propagate a budget to a
separate task. The implicit budget covers `init()` only. It does not extend to
`post_init()` or `start()`. Without a waiting scope a missing local target returns `BINDING_PENDING`.
Synchronous calls and immediate stream opens cannot suspend for registration.

### Failure and recovery

| Observation | Action |
|---|---|
| Still waiting for a local target or proxy to be installed | Stop at cancellation or deadline. No provider call has started |
| Timeout or cancellation inside a proxy or after dispatch | Treat the outcome as unknown. Do not infer that a write failed |
| Confirmed connection loss on an eligible discovered unary `SafeRead` | Allow at most one replay to a different serving endpoint within the same budget |
| Application error, bare 503 or gRPC `Unavailable`, TLS or authentication failure | No replay under this policy |
| Provider restarts at the same address | A later independent call can use it. The original request gets no same-address replay |

A later call reuses the binding. Consumers sharing a resolver can share discovery
work. They keep separate clients, credentials, cancellation and deadlines. Writes
and streams get no additional retry. See the [runtime design](../DESIGN.md#lazy-binding-prototype)
for eligibility, selection and failure handling.

#### Observed failures after startup

**Proposed (P10 #6856).** Startup probes end at the first resolution, so later
evidence comes only from calls that the application makes. Only opted-in hosts use
these observations for health. Legacy hosts keep their probe behavior and log failures.

- A failed lookup, or a transport failure as classified in
  [ADR-0009](0009-cpt-cf-binding-adr-client-circuit-breaker.md), can mark that declared
  target as unavailable in the diagnostics. A provider's own error, a refused
  authorization and a cancelled call do not.
- Use a separate `dependency_unavailable` diagnostic with a timestamp. A later successful
  call to the same target clears the mark. P10 defines and tests a finite freshness window.
  After expiry an idle target's last observation is historical only. Evaluate its age when
  reading health, without a new lookup.
- The process becomes `degraded` with 200 at most. The failure restarts no probe, closes
  no discovery gate and affects no other target. To make `/readyz` return 503 during an outage,
  register a composition-owned functional health check. The process can still be selected as a
  [fallback](../../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#critical-targets).
- Preserve each SDK's error mapping. For example, the canonical adapter maps
  `Unresolved` to `ServiceUnavailable` and transport `Timeout` to `DeadlineExceeded`.
  Process readiness never rewrites an operation result.

### Scopes and transport

A `ClientScope` selects one logical registration of a Rust interface.
Keep `from` for a known gear. That form is [implemented](../DESIGN.md#scopes), with an
explicit consumer client for a provider in another process. For interchangeable providers, adopt
**Option B** in the Contracts 1.0 proposal. The consumer declares the
contract alone and supplies the selected instance ID at the call site.
There is no gear-wide `scoped = true` switch.

```rust
// On the consuming gear
#[toolkit::consumes(contract = bss_ledger_sdk::RateProviderV1)]
// Inside the method, after the gear selects a Types Registry instance
let scope = ClientScope::gts_id(instance.id.as_ref());
let rates = ctx.client_hub().bind_scoped::<dyn RateProviderV1>(&scope)?;
```

An explicit binding stays pinned. Otherwise check the exact published
registration on each call. The owner calls its own implementation locally
even under REST or gRPC overrides. Only an eligible remote lookup may
search across gears by contract and scope. Never substitute another
scope or an unscoped client.

Types Registry supplies plugin identities. Service Discovery supplies
addresses. The gear decides whether to try another source. This avoids
listing every possible provider in the consumer or querying each gear
in turn. It requires a Directory extension and controlled sharing of
gRPC service names. See [binding rules and evidence](../DESIGN.md#select-an-instance-of-the-same-contract)
and [Service Discovery work](https://github.com/constructorfabric/gears-rust/issues/6844).
Dispatch to multiple instances behind one endpoint remains deferred.

A dynamic scope is resolved only for the call that uses it (P08 #6854). A scope miss,
including one against a named provider, never marks the provider unavailable in P10. A dynamic scope adds no
startup probe, readiness gate or process-wide diagnostic entry, and a miss fails that
call. A gear that needs at least one source reports this through its health check.

Each consumer's proxy owns its transport settings, including deadlines and TLS, independent of other consumers at the same endpoint and of registration order.

With the transport policy proposed in ADR-0013 (#6288), the binding must retain the remote client’s TLS context, credentials and discovery state. Recheck the transport policy for each new endpoint. Never fall back to plaintext on TLS failure. A provider-wide override must be explicit. Automatic plugin selection and discovery remain follow-up work under #6191 and #6179.

## Backward compatibility and migration

Keep eager `get()` and `try_get()`, explicit provider wiring, system startup and GTS admission intact.
Retain existing hard dependencies until eager calls, plugins and shutdown constraints have been audited.
Link intended providers explicitly in the composition root. Check the registered gear set and dependency
tree before removing an edge. A contract declaration introduces no new drain ordering. Final removal
of `deps` is tracked in #6384.

## Decision Outcome

**Reference for existing gears on main.** The accepted API uses eager lookup. Keep using
this path until the opt-in behavior above is implemented and enabled in the host.
The declaration and configuration syntax below is shared by both paths.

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
is the default:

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
trait; `resolving_client = path` overrides the path. The path names a type, with its generic arguments
written out (`Client::<Json>`). A module with a `new` function is not supported.

### What the macro generates

Each declaration submits a `ConsumerRegistration` with an owner gear, a provider gear and a typed
wiring function. Put `#[toolkit::consumes]` above `#[toolkit::gear]` so it can read the explicit
gear name. Otherwise the owner defaults to the struct name in kebab case. The owner selects the hub
view and configuration. An unknown owner can leave an override unused. HostRuntime uses the process-wide hub for such registrations, including SDK-level clients.

### Relationship to `#[toolkit::provides]`

On main, `#[toolkit::provides]` generates `wire_<contract>`. The provider explicitly calls it to register
the result of its local factory or a configured transport client. With a transport client, the provider's
own view keeps the local implementation. The shared provider registration is
visible to all consumer views. A local registration in the hub therefore describes ownership and does
not by itself prove a call stays in memory.

### Runtime integration

1. The registry orders gears within startup groups using explicit `deps`. A missing hard dependency
   or a cycle of hard dependencies fails startup. `#[consumes]` does not link a provider crate.
   [Disabled gears](../../../toolkit_unified_system/08_lifecycle_stateful_tasks.md#selecting-gears-by-configuration)
   are removed first: registrations they own are not wired, and as providers they count as not linked.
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

#### Proposed effect on readiness

**Contracts 1.0 target, opt-in, not implemented (#6226).** The table above still decides which targets
need discovery. The [readiness policy](../../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#proposed-readiness-policy)
decides what an outstanding target does to the process.

| Target | Startup probe | While outstanding |
|---|---|---|
| Local registration or static address | None | Never outstanding |
| Discovered, ordinary | Until first resolution | `degraded`, 200 |
| Discovered, selected by the application composition | Until first resolution | `starting`, 503 |
| Dynamic scope | None | Affects only the call |

Track targets by provider, transport and gRPC service, so that REST and gRPC to one provider can have
different classes. Each consumer keeps its own override. A target stays outstanding while any consumer
that discovers it is waiting. `#[consumes]` declares the dependency and carries no criticality.

| Work | Owns |
|---|---|
| PR 1 (#6519, #5752, P05 #6852) | Process policy, diagnostics, opt-in and consistent Directory reports (#7090) |
| P06 (#6853) | Provider publication and prompt renewal after startup |
| P08 (#6854) | Dynamic scopes |
| P10 (#6856) | Observed failure and recovery |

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
          # options: { ... }                        # optional; schema owned by the provider's SDK
      provides:
        payment_api:                        # #[toolkit::provides], contract in snake case
          transport: rest
          endpoint: "http://payments:8080"
```

* `clients.consumes.<dep>` is keyed by the dependency (provider) gear name. It is an **object**
  (`ConsumerWiring`) with an optional `endpoint`, an optional `grpc_endpoint`, and a flattened
  `ClientTuning`. Both endpoints are absolute URIs with a host; `grpc_endpoint` may also be a Unix socket
  with an absolute path (`unix:/run/gears.sock` or `unix:///run/gears.sock`; not on Windows). Next to
  them it can hold an `options` object for the provider's SDK, see
  [SDK client options](#sdk-client-options).
* `clients.provides.<contract>` is the provider side's `ClientWiring`, keyed by the contract trait in
  snake case.
* `clients.defaults` holds `ClientTuning` keys only. It is merged under every entry key by key,
  nested objects (`circuit_breaker`, `retry`) included; the entry wins. A dep with no entry of its own
  still gets the defaults. `defaults` alone never makes a provided contract remote. The reader keeps
  whether `require_tls` came from `defaults`: a client that requires TLS by its own default opts into
  plaintext only in its own entry
  ([ADR-0013](../../toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#exemptions)).
* Unknown keys anywhere in the section, and `endpoint` / `grpc_endpoint` / `transport` / `options` in
  `defaults`, are boot errors that name the full path (`gears.orders.clients.consumes.billing.timout`). serde's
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
still takes precedence. An explicit provider transport applies to every gear in the process except the provider. Consumer transport
selection is separate work in #5752. SDK-specific options (#6106) are described below.

### SDK client options

The tuning keys describe the transport and are the same for every client. Settings of what a client does,
such as its cache, belong to the SDK that ships it. A consumer sets them in the `options` object of its
entry (#6106):

```yaml
gears:
  orders:
    clients:
      consumes:
        types-registry:
          timeout: "5s"                       # transport tuning
          options:                            # TypesRegistryClientOptions
            cache: { freshness_window: "10s", max_entries: 2048 }
```

Validation is part of wiring: an entry that is not wired is not validated. When the runtime wires an entry,
it checks that the block is an object and does not interpret it further. It passes the block to the wire fn
on that entry's private view of the `ClientHub`, so `WireFn`, `ConsumerRegistration` and `ClientTuning` stay
as they are. The wire fns that `#[toolkit::consumes]` and `gts_publication(...)` generate hand it to the
resolving client through `toolkit::discovery::ConsumedClient`
(`libs/toolkit-contract/src/runtime/client_options.rs`):

* `parse_options` applies the SDK's schema and defaults. It runs before the local lookup, so it also
  validates the block when a local client serves the contract (`Binding::Local`).
* `build` creates the consumer's own resolving client from the parsed options. It runs only for a
  remote binding.

The trait is optional. A client that has only `new(resolver, from_gear, tuning)`, such as every client the
contract macros generate, is built as before and leaves the block unread. Its `new` may return another type
that implements the contract, such as a wrapper or an `impl Contract`.

| Case | Result |
|---|---|
| No `options`, `null` or `{}`; an empty or `null` section such as `cache:` | The SDK's defaults |
| Entry is wired, `options` is not an object | Wiring fails with the path of the block, also for a client without options |
| Entry is wired, unknown key or invalid value for a client with options | Wiring fails, and with it startup or the `publish-gts` job. The error names the gear, the contract, the dependency, the path `gears.<gear>.clients.consumes.<dep>.options` and the key inside it, but not the configured value |
| Valid, remote binding | Applied to this consumer's client only, also when another gear uses the same endpoint |
| Valid, local binding | Not applied: the consumer gets the shared local client. The SDK can log this |
| Valid, but the publication reuses the gear's `#[consumes]` client, whose wiring did not read the same options | Not applied to the publication. One warning names the path of the block. A client that reads the options and then ignores them is not detected |
| Not empty, but no client reads it | Neither validated nor applied. One warning names the path of the block: at the end of startup, or when the `publish-gts` job wires the publisher |

No client reads the block when the gear consumes nothing from the dependency or only through clients without
options. At startup this includes a `gts_publication(...)` gear that has nothing to publish and does not
consume the registry itself: its registry client is not wired, so a mistake in its options is only
warned about. The `publish-gts` job wires every publisher and fails on the same mistake. It covers only the
registry entry of each publisher, not the other entries.

Whether the options apply is decided when the entry is wired. A local client registered later still wins in
`get()`, and then the options have no effect there. A handle from `bind()` keeps its planned target: if that is
the consumer's own unscoped proxy, it is the one consumer wiring built, with the options. A client the gear
registers with `register_scoped_remote_proxy` is built by the gear and gets no options.

A ToolKit version without this feature rejects `options` as an unknown key, so upgrade
out-of-process gears before adding the key to their configuration.

One entry serves every contract consumed from the dependency, so the SDK clients of one provider gear
share one schema. A consumer that is not a registered gear uses the process-wide proxy. The first
such consumer builds it, and the options of later ones are ignored with a warning.

`options` is not a place for credentials: a configuration dump prints the `clients` section as it is.
Credentials stay with the caller's context and the platform token provider. Applying options to a shared
local client would need a wrapper for each consumer, which is not implemented.

## Considered Options

- **Infer order from `#[consumes]` or add `after`.** Both force users to order
  gears that may only store each other's handles.
- **Run all application initializers serially.** If A runs first and waits for B,
  the host cannot start B. Failing immediately makes a one-way call order-dependent.
- **Expose unfinished providers.** A 503 readiness response cannot prevent a direct
  caller from changing state. A later startup failure cannot undo that change.
- **Wait for the entire process before publishing any provider.** A can block the
  very barrier that would let it call an already initialized B.
- **Mark a dependency as critical in `#[consumes]`.** A gear is reused in several
  applications. Its author cannot know which targets a given deployment must find
  before it takes traffic.
- **Probe targets continuously.** Every process would add load on Directory and could
  become unready together during one outage. Functional checks cover the cases that need it.

## Confirmation

Test both startup orders, simultaneous starts, cyclic handles, one-way calls, a
three-gear chain and mutual waits. Repeat in embedded and separate authenticated
REST and gRPC hosts. Inject failure at each provider hook. Check publication,
Directory, readiness, bounded cancellation, independent consumers, legacy wiring
and release of cyclic handles. Verify recovery with stale leases and without
replaying writes. See [DESIGN](../DESIGN.md#lazy-binding-prototype) for the matrix.

Run the [tests for the proposed readiness policy](../../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#confirmation)
and verify the following cases.

- Hold health check results fixed. A dynamic scope miss fails the call and leaves
  `/readyz`, `/health` and probe counts unchanged.
- Register a separate check for the availability of at least one source, then remove all
  sources. With no other blocking condition, `Degraded` keeps `/readyz` at 200 and
  `Unhealthy` gives 503. No scope adds a gate of its own.
- Verify that an observed failure and recovery affect only their own target. A provider's
  4xx or 500 must neither count as a discovery failure nor be rewritten as 503.

## More Information

The implementation lives in `libs/toolkit-contract-macros/src/consumes.rs`, `libs/toolkit/src/client_hub.rs`, `libs/toolkit/src/binding.rs`,
`libs/toolkit/src/runtime/host_runtime.rs` and `libs/toolkit/src/discovery.rs`. See the [binding requirements](../PRD.md)
and [design](../DESIGN.md) for contract eligibility and implementation details.
