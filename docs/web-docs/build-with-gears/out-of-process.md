---
title: Run a gear out-of-process
description: Run a gear as its own process behind the same SDK trait. Where it runs is configuration; between processes it speaks REST by default, gRPC opt-in.
sidebar:
  label: Run a gear out-of-process
  order: 10
---

A gear can run **in the host process**, where consumers reach it with a direct `ClientHub` call, or
**out-of-process**, as its own process with its own HTTP server. Consumers call the same SDK trait either way.
Where the provider runs is configuration; the consumer gets the local implementation when the provider is in its
process and a remote client otherwise.

Between processes the default transport is **REST**. gRPC is an opt-in projection of a contract, and the consumer
selects it in code (`transport = grpc` on `#[toolkit::consumes]`), not in configuration. The transport and
the auth plane of each supported scenario are listed in one table,
[Transport per Scenario](https://github.com/constructorfabric/gears-rust/blob/main/docs/arch/toolkit-oop/DESIGN.md#311-transport-per-scenario).

This guide follows two examples:

- `examples/toolkit/hello/`: the smallest out-of-process gear, one REST route;
- `examples/toolkit/api-contracts/`: a contract (`PaymentApi`) with a REST and a gRPC projection, a provider and two
  consumers.

## How it works

An out-of-process gear comes up in one of two ways, with the same binary and the same configuration:

- **Host-spawned (Profile 2):** a host process runs some gears in-process and spawns each gear its configuration marks
  `runtime.type: oop`. The host owns the child's lifecycle.
- **Standalone:** an operator, a service manager or Kubernetes starts the gear and points it at the directory of a
  running host, such as Flight Control.

Either way:

1. The gear starts its own HTTP server from its `oop_http` configuration and serves `/healthz`, `/readyz` and
   `/health`.
2. It registers its REST endpoint with the directory (the `DirectoryService` of service-discovery), which it reaches
   over gRPC at `TOOLKIT_DIRECTORY_ENDPOINT`.
3. The api-gateway edge finds it through the directory and reverse-proxies the routes registered with `.exposed()`.
4. Consumers in other processes resolve it through the directory and call it directly, not through the edge.

## The contract is an SDK trait

The contract is a Rust trait in the gear's SDK crate. Its first argument is the caller's `SecurityContext`:

```rust title="api-contracts-sdk/src/contract.rs"
#[toolkit::contract(gear = "api-contracts", version = "v1")]
pub trait PaymentApi: Send + Sync {
    #[idempotency(NonIdempotentWrite)]
    async fn charge(
        &self,
        ctx: SecurityContext,
        req: ChargeRequest,
    ) -> Result<ChargeResponse, CanonicalError>;
    // ...
}
```

The REST projection maps each method to a route. `#[toolkit::rest_contract]` generates the REST client and the
server routes from it:

```rust title="api-contracts-sdk/src/rest.rs"
#[toolkit::rest_contract(base_path = "/api-contracts/v1")]
pub trait PaymentApiRest: PaymentApi {
    #[post("/payments/charge")]
    async fn charge(
        &self,
        ctx: SecurityContext,
        req: ChargeRequest,
    ) -> Result<ChargeResponse, CanonicalError>;
    // ...
}
```

## Provide and consume the contract

The provider declares the contract and its local implementation. It serves the REST routes through the `rest`
capability:

```rust title="api-contracts/src/gear.rs"
#[toolkit::gear(name = "api-contracts", capabilities = [rest])]
#[toolkit::provides(
    contract   = api_contracts_sdk::PaymentApi,
    local      = Self::build_local,
    transports = [local, rest],
)]
#[derive(Default)]
pub struct ApiContracts;
```

The provider calls `self.wire_payment_api(ctx).await?` in `init`. The consumer looks up the trait after wiring.
The provider registration wins, including an explicit transport override. Otherwise the consumer gets its own
resolving client, which uses a static address or discovers the endpoint on each call.

```rust title="api-contracts-consumer/src/gear.rs"
#[toolkit::gear(name = "api-contracts-consumer", capabilities = [rest])]
#[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "api-contracts")]
#[derive(Default)]
pub struct ApiContractsConsumer;
```

Only discovery-bound targets need a Directory probe. Local registrations and static addresses need no such probe. Client settings go under
`clients.consumes.<provider>`:

```yaml
gears:
  api-contracts-consumer:
    clients:
      consumes:
        api-contracts:
          timeout: "5s"
          # endpoint: "http://payments:8080"   # a static address instead of the directory
```

## The out-of-process entrypoint

An out-of-process gear has its own binary. It boots with `run_oop_with_options`:

```rust title="hello/src/main.rs"
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let defaults = OopRunOptions::default();
    let opts = OopRunOptions {
        gear_name: "hello".to_owned(),
        config_path: cli.config.or(defaults.config_path),
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..defaults
    };

    run_oop_with_options(opts).await
}
```

`OopRunOptions::default()` reads `TOOLKIT_DIRECTORY_ENDPOINT` (fallback `http://127.0.0.1:50051`) and
`TOOLKIT_CONFIG_PATH`. The binary links only the gears it runs (`src/registered_gears.rs`), and the gear's own config
carries an `oop_http` section:

```yaml title="config/oop-hello.yaml"
oop_http:
  listen_addr: "127.0.0.1:9091"
  advertise_uri: "http://127.0.0.1:9091"
  allow_loopback_advertise: true

gears:
  hello:
    config: {}
```

`advertise_uri` is the address registered in the directory. A loopback address refuses to start unless
`allow_loopback_advertise: true`, which suits one host only; set a routable `advertise_uri` across hosts.

## Identity across the process boundary

A request carries one of two auth planes:

- **Tenant plane** (the operation acts within a tenant): the caller's identity crosses the process only as
  `Authorization: Bearer <token>`. The generated clients send it and nothing else. The receiving process re-validates
  the bearer on every hop with its `BearerAuthenticator`, normally `AuthNResolverBearerAuthenticator` over the
  AuthN resolver, and rebuilds the `SecurityContext` from the result. This example links
  `authn-resolver` and an AuthN plugin (see `api-contracts/src/registered_gears.rs`; the example's
  `static-authn-plugin` is for tests and examples, not production). A provider that declares tenant
  routes and has no authenticator refuses to start, unless `oop_http.auth_disabled` is set. That setting runs every
  tenant route as the default tenant without checking a bearer: development only, never production.
- **Platform plane** (no tenant: directory registration, GTS publication, authorization evaluation): the process
  sends its workload credential in `X-ToolKit-Internal-Token`, configured in `oop_http.internal_auth`.

Do not send the `SecurityContext` itself. `attach_secctx` and `extract_secctx` carry an unsigned `x-secctx-bin` value
without the bearer, so the sender chooses the subject and the tenant. They are for metadata inside one process only.
A hand-written gRPC client attaches the bearer with `toolkit_transport_grpc::attach_bearer`.

## Switch modes with configuration

Where the gear runs is a configuration choice, not a code change.

**Host-spawned:** mark the gear `runtime.type: oop` in the host configuration and point `execution` at its binary.
The host passes `TOOLKIT_DIRECTORY_ENDPOINT` and the rendered gear configuration (`TOOLKIT_MODULE_CONFIG`) to the
child, and its `execution.args` unchanged:

```yaml
gears:
  hello:
    runtime:
      type: oop
      execution:
        executable_path: "./target/debug/hello-oop"
        args: ["--config", "config/oop-hello.yaml"]
```

**Standalone:** start Flight Control, then the gear against its directory:

```bash
# 1. The control plane (directory + edge)
cargo run -p cf-gears-flight-control -- --config config/oop-flight-control.yaml run

# 2. The gear
TOOLKIT_DIRECTORY_ENDPOINT=http://127.0.0.1:50051 \
  cargo run -p hello --features oop_module --bin hello-oop -- --config config/oop-hello.yaml

curl http://127.0.0.1:8087/hello/v1/ping   # through the edge
curl http://127.0.0.1:9091/hello/v1/ping   # directly
```

`config/oop-flight-control.yaml` sets no `internal_auth` on grpc-hub, so its loopback directory accepts a
registration from any local process without a platform credential. That suits one development host only. A hub that
other hosts reach configures `internal_auth`; it refuses to start on a non-loopback address without it.

Kubernetes runs the same binary as a pod, with a cluster-reachable directory endpoint and `advertise_uri`.

## gRPC as an opt-in transport

A contract may add a gRPC projection next to the REST one. The SDK declares it with `#[toolkit::grpc_contract]`:

```rust title="api-contracts-sdk/src/grpc.rs"
#[toolkit::grpc_contract(
    package = "api_contracts.payment.v1",
    service = "PaymentApi",
    stubs_module = "crate::grpc::stubs"
)]
pub trait PaymentApiGrpc: PaymentApi {
    #[rpc(name = "Charge")]
    #[idempotency_level(NotIdempotent)]
    async fn charge(
        &self,
        ctx: SecurityContext,
        req: ChargeRequest,
    ) -> Result<ChargeResponse, CanonicalError>;
    // ...
}
```

The provider hands the server to grpc-hub through the `grpc` capability; grpc-hub serves it and publishes it in the
directory. The gear does not start its own tonic server, which would bypass grpc-hub's platform-plane check. In the
example the gRPC service is its own gear, `api-contracts-grpc`, next to the REST gear; the provider binary links it
and grpc-hub (feature `grpc-server`), and configures the hub under `gears.grpc-hub`:

```rust title="api-contracts/src/grpc_gear.rs"
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[toolkit::gear(name = "api-contracts-grpc", capabilities = [grpc])]
#[derive(Default)]
pub struct ApiContractsGrpc;
```

The server authenticates the bearer itself:

```rust title="api-contracts/src/grpc_gear.rs"
#[async_trait]
impl GrpcServiceCapability for ApiContractsGrpc {
    async fn get_grpc_services(&self, ctx: &GearCtx) -> anyhow::Result<Vec<RegisterGrpcServiceFn>> {
        let authn = ctx.client_hub().get::<dyn AuthNResolverApi>()?; // abridged
        let server = PaymentApiGrpcService::new(domain_service())
            .with_authenticator(DynBearerAuthenticator::new(
                AuthNResolverBearerAuthenticator::new(authn),
            ))
            .into_server();
        Ok(vec![RegisterGrpcServiceFn {
            service_name: api_contracts_sdk::PAYMENT_API_GRPC_SERVICE,
            register: Box::new(move |routes| {
                routes.add_service(server.clone());
            }),
        }])
    }
}
```

The consumer selects gRPC in its declaration:

```rust title="api-contracts-grpc-consumer/src/gear.rs"
#[toolkit::gear(name = "api-contracts-grpc-consumer", capabilities = [rest])]
#[toolkit::consumes(
    contract = api_contracts_sdk::PaymentApi,
    from = "api-contracts",
    transport = grpc
)]
#[derive(Default)]
pub struct ApiContractsGrpcConsumer;
```

:::caution[Tenant-plane gRPC is same-host only]
grpc-hub checks only the platform plane, and only when `internal_auth` is configured. Without `internal_auth` the
hub authenticates nothing, whatever the enforcement, and refuses to start on a non-loopback TCP address unless
`allow_unauthenticated_tcp` is set; the walkthrough's `config/oop-flight-control.yaml` is such a hub, on loopback, so
any local process can register with its directory. With `internal_auth`, the default enforcement, `required`, refuses
a tenant-plane call, which carries the bearer and no platform token. A hub that serves a tenant-plane service today runs
`internal_auth_enforcement: permissive` (`config/oop-api-contracts.yaml`), and grpc-hub accepts that only on a
loopback, UDS or named-pipe listener, unless `allow_unauthenticated_tcp` is set (development only, never production). Between nodes, tenant-plane calls use REST until grpc-hub selects the
plane per method (#5927). Platform-plane services (the directory, cluster coordination) stay on hubs with `required`.
A `required` hub that lists the tenant-plane service in `internal_auth_exempt_methods` also works (the identity test
covers it), but it is not adopted.
:::

The full gRPC pattern, including hand-written clients, is in the
[out-of-process and gRPC guide](https://github.com/constructorfabric/gears-rust/blob/main/docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md).

## See also

- [Deployment shapes](../../concepts/deployment-shapes/): the three deployment shapes.
- [Deploy Gears](../deploy/): the how-to for each shape.
- Full code: `examples/toolkit/hello/`, `examples/toolkit/api-contracts/`.
