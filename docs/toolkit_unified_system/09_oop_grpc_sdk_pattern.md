# Out-of-Process Gears and gRPC SDK Pattern

ToolKit can run a gear as a separate process. Between processes the default transport is REST: the contract's
`#[toolkit::rest_contract]` projection, served by the gear's own HTTP server (`oop_http`) and consumed with
`#[toolkit::consumes]` (`docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md`). gRPC is an opt-in projection,
covered by most of this page. The transport and auth plane of each scenario are listed in
[Transport per Scenario](../arch/toolkit-oop/DESIGN.md#311-transport-per-scenario); the REST walkthrough is
`docs/web-docs/build-with-gears/out-of-process.md`, on `examples/toolkit/hello` and `examples/toolkit/api-contracts`.

## Core invariants

- **Rule**: REST is the default between processes; add a gRPC projection only when a contract needs it.
- **Rule**: A tenant-plane call to another process sends only the caller's bearer (`attach_bearer`); the server
  re-validates it with a `BearerAuthenticator` (`AuthNResolverBearerAuthenticator`). Never send `x-secctx-bin`
  (`attach_secctx` / `extract_secctx`) to another process: it is unsigned and authenticates nothing.
- **Rule**: A gear serves gRPC through grpc-hub (`GrpcServiceCapability`), never with its own
  `tonic::transport::Server`, which would bypass the hub's platform-plane check and the directory.
- **Rule**: For OoP gears, use the SDK pattern with a single `*-sdk` crate containing API trait, types, gRPC client, and wiring helpers.
- **Rule**: For gRPC: server implementations live in the gear itself; the SDK crate provides only the client.
- **Rule**: Prefer the generated client: declare the contract with `#[toolkit::grpc_contract]` and consume it with `#[toolkit::consumes(..., transport = grpc)]` (see [Generated gRPC consumer](#generated-grpc-consumer)).
- **Rule**: For hand-written gRPC clients: always use `toolkit_transport_grpc::client` utilities (`connect_with_stack`, `connect_with_retry`).
- **Rule**: Use `CancellationToken` for coordinated shutdown across the entire process tree.

## RuntimeKind

Gears can run in two modes:

```rust
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    #[default]
    Local,  // In-process (default)
    Oop,    // Out-of-process
}
```

## OoP Gear Configuration

### YAML configuration

```yaml
gears:
  calculator:
    runtime:
      type: oop
      execution:
        executable_path: "~/.cf-gears/bin/calculator-oop.exe"
        args: [ ]
        working_directory: null
        environment:
          RUST_LOG: "info"
        restart:                  # optional; these are the defaults
          max_restarts: 5         # restarts allowed within window_secs (max 1000); 0 = no restarts
          window_secs: 60         # must exceed the summed backoff of max_restarts restarts
          initial_backoff_ms: 500 # doubles per restart in the window
          max_backoff_ms: 30000
    config:
      some_setting: "value"
```

### Configuration fields

- `type: oop` — marks the gear as out-of-process
- `executable_path` — path to the gear binary (supports `~` expansion)
- `args` — command-line arguments passed to the executable
- `working_directory` — optional working directory for the process
- `environment` — environment variables to set for the process
- `restart` — how the host restarts the process after it exits without being asked to (any exit code). Restart `n`
  in the window waits `min(initial_backoff_ms * 2^n, max_backoff_ms)`. After `max_restarts` restarts within
  `window_secs`, or at the first exit when `max_restarts` is `0`, the host gives the gear up. The host then stays in
  rotation but degraded: `/readyz` stays `200`, and `/health` reports code `oop_child_failed` naming the gear.
  Restarts keep the instance id, which the host passes in `TOOLKIT_INSTANCE_ID`, and the host deregisters the
  crashed instance first. See `docs/arch/toolkit-oop/DESIGN.md`, Profile 2

## OoP Bootstrap Library

### Bootstrap entry point

```rust
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = OopRunOptions {
        gear_name: "my_gear".to_owned(),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        // directory_endpoint from TOOLKIT_DIRECTORY_ENDPOINT, config_path from TOOLKIT_CONFIG_PATH
        ..Default::default()
    };

    run_oop_with_options(opts).await
}
```

### OopRunOptions fields

| Field | Description |
|-------|-------------|
| `gear_name` | Logical gear name (e.g., "file-parser") |
| `config_gear_name` | Name of the gear's entry in the config, when it differs from `gear_name` (default: `gear_name`) |
| `instance_id` | Instance ID (defaults to random UUID) |
| `directory_endpoint` | DirectoryService gRPC endpoint (default: `TOOLKIT_DIRECTORY_ENDPOINT`, else `http://127.0.0.1:50051`) |
| `config_path` | Path to configuration file |
| `verbose` | Log verbosity (0=default, 1=debug, 2=trace) |
| `print_config` | Print effective config and exit |
| `heartbeat_interval_secs` | Heartbeat interval (default: 5) |
| `version` | Gear version used for `DirectoryService` registration and the generated `OpenAPI` spec version; `None` means no explicit version |

## OoP Lifecycle

### Startup sequence

1. **Configuration loading** — loads config from file or `TOOLKIT_MODULE_CONFIG` env var
2. **Logging initialization** — sets up tracing with optional OTEL
3. **DirectoryService connection** — connects to the master host's directory service
4. **Instance registration** — registers with DirectoryService for discovery
5. **Heartbeat loop** — starts background heartbeat task
6. **Gear lifecycle** — runs the normal gear lifecycle (init → migrate → start)
7. **Graceful shutdown** — deregisters from DirectoryService on exit

### Shutdown model

Shutdown is driven by a single root `CancellationToken` per process:

- OS signals (SIGTERM, SIGINT, Ctrl+C) are hooked at bootstrap level
- The root token is passed to `RunOptions::Token` for gear runtime shutdown
- Background tasks (like heartbeat) use child tokens derived from the root
- On shutdown, the gear deregisters itself from DirectoryService before exiting

## SDK Pattern for OoP

### Gear structure with SDK

```
gears/my_gear/
  ├── my_gear-sdk/                # SDK for consumers (everything in one place)
  │   ├── Cargo.toml
  │   ├── build.rs                # Proto compilation
  │   ├── proto/
  │   │   └── my_gear.proto       # gRPC service definition
  │   └── src/
  │       ├── lib.rs              # Re-exports everything
  │       ├── api.rs              # API trait + types + errors
  │       ├── client.rs           # gRPC client impl (using toolkit-transport-grpc)
  │       └── wiring.rs           # wire_client() helper function
  └── my_gear/                    # Gear implementation + SERVER
      ├── Cargo.toml
      └── src/
          ├── lib.rs              # Gear definition, re-exports SDK
          ├── gear.rs             # Gear struct + traits
          ├── grpc_server.rs      # gRPC server implementation
          └── main.rs             # OoP binary entry point
```

### Key points

- The `-sdk` crate contains everything consumers need: API trait, types, gRPC client, and wiring helpers
- Server implementations are owned by the gear itself, not the SDK
- Consumers only need one dependency: `my_gear-sdk`

## Generated gRPC consumer

When the contract is declared with `#[toolkit::contract]` and projected with `#[toolkit::grpc_contract]`
(ADR `cpt-cf-binding-adr-grpc-projection`), the SDK gets a generated client and the consumer needs no
wiring code. The hand-written pattern in the rest of this page remains the alternative for clients the
macros cannot express (client or bidirectional streaming, DNS-derived endpoints, a channel shared by
several services, RPCs without a deadline).

### SDK

The `grpc_contract` projection must be named `<Contract>Grpc`. Built with the `grpc-client` feature, it
generates, among others:

- `<Contract>GrpcClient` — the client for one endpoint (`connect`, `connect_lazy`);
- `<Contract>GrpcResolvingClient` — resolves the provider from the directory on every call;
- `<BASE>_GRPC_SERVICE` — the fully qualified service name (`package.Service`), equal to tonic's
  `NamedService::NAME` for the server.

`#[toolkit::consumes]` looks for the resolving client next to the base trait, so the SDK re-exports both
at the same level:

```rust
// payments-sdk/src/lib.rs
pub use contract::PaymentApi;

#[cfg(feature = "grpc-client")]
pub use grpc::{PAYMENT_API_GRPC_SERVICE, PaymentApiGrpc, PaymentApiGrpcClient, PaymentApiGrpcResolvingClient};
```

The committed `.proto` is generated from the contract; see `toolkit_contract_protogen::check_proto` for
the drift test and `cargo xtask proto-regen` for regeneration.

### Provider

The server stays hand-written. The provider gear declares the `grpc` capability and registers the server
under the generated name, so grpc-hub publishes it in the directory under that name:

```rust
#[async_trait]
impl GrpcServiceCapability for PaymentsGear {
    async fn get_grpc_services(&self, ctx: &GearCtx) -> anyhow::Result<Vec<RegisterGrpcServiceFn>> {
        let authn = ctx.client_hub().get::<dyn AuthNResolverClient>()?;
        let server = PaymentApiGrpcService::new(Arc::clone(&self.service)) // hand-written
            .with_authenticator(DynBearerAuthenticator::new(
                AuthNResolverBearerAuthenticator::new(authn),
            ))
            .into_server();
        Ok(vec![RegisterGrpcServiceFn {
            service_name: payments_sdk::PAYMENT_API_GRPC_SERVICE,
            register: Box::new(move |routes| {
                routes.add_service(server.clone());
            }),
        }])
    }
}
```

The provider's process must run grpc-hub on a TCP `listen_addr` whose address the directory can register.
On a concrete address (such as `127.0.0.1:50051`) the hub registers the bound address and needs no
`advertise_addr`; on an unspecified one (`0.0.0.0`) it skips registration unless `advertise_addr` is set.
Without a registration the consumer's readiness probe never finds the service and logs a hint after about
ten rounds.

For a tenant-plane contract (methods take `SecurityContext`):

- the client sends only the caller's bearer. A hub with `internal_auth` must set
  `internal_auth_enforcement: permissive`, or it refuses every call for the missing internal token;
- `permissive` applies to every service on the hub, and a process has one hub: a call without an
  internal token reaches platform-plane services too (a present but invalid token is still refused).
  Serve only tenant-plane services from a process whose hub is `permissive`, and keep platform-plane
  services (cluster, the directory) in processes whose hub is `required`;
- grpc-hub does not authenticate the bearer. The server does it itself, for example with the in-process
  `AuthNResolverClient` wrapped in `AuthNResolverBearerAuthenticator`, as above. It never reads an
  `x-secctx-bin` value;
- grpc-hub accepts `permissive` only on a loopback, UDS or named-pipe listener, unless `allow_unauthenticated_tcp` is set (development only, never production).
  A tenant-plane gRPC service is therefore reachable only from the same host. This is not the 1.0 path between nodes: tenant-plane
  calls across nodes use the REST projection until grpc-hub selects the plane per method (#5927).

```yaml
gears:
  grpc-hub:
    config:
      listen_addr: "127.0.0.1:50051"
      internal_auth: { provider: shared_secret, secret: "dev-internal-token" }
      internal_auth_enforcement: permissive
```

The `api-contracts` example (`api-contracts/src/grpc_gear.rs`, `config/oop-api-contracts.yaml`) runs this
setup in the OoP E2E suite. `api-contracts/tests/grpc_oop_identity.rs` pins what such a server refuses.

### Consumer

```rust
#[toolkit::gear(name = "orders")]
#[toolkit::consumes(contract = payments_sdk::PaymentApi, from = "payments", transport = grpc)]
pub struct OrdersGear { /* ... */ }
```

The consumer depends on `payments-sdk` with `grpc-client`. At startup the runtime registers
`PaymentApiGrpcResolvingClient` as `Arc<dyn PaymentApi>` unless a local implementation is in the hub, and
`/readyz` stays 503 until the directory resolves `PAYMENT_API_GRPC_SERVICE`. The directory resolves by
service name; `from` names the provider for logs, errors and readiness.

Configuration goes under the consumer's `clients.consumes.<dep>`, a section next to the gear's `config`:

```yaml
gears:
  orders:
    clients:
      consumes:
        payments:
          timeout: "5s"                              # per-call deadline (client side; not sent as grpc-timeout)
          retry: { max_attempts: 3 }                 # for #[retryable] methods
          circuit_breaker: { open_for: "30s" }       # on by default; { enabled: false } turns it off
          # grpc_endpoint: "http://payments:50051"  # static address instead of the directory
```

`endpoint` also works for a gRPC-only consumer; a gear that consumes the same dep over both REST and gRPC
must set `grpc_endpoint` for the gRPC client. REST pool and concurrency knobs have no effect on a gRPC
client. See ADR `cpt-cf-binding-adr-consumer-wiring` and `cpt-cf-binding-adr-client-circuit-breaker`.

## SDK Crate Structure

### SDK `src/lib.rs`

```rust
#![forbid(unsafe_code)]

// API trait and types
mod api;
pub use api::{MyGearApi, MyGearError, Input, Output};

// gRPC proto stubs
pub mod proto {
    tonic::include_proto!("my_gear.v1");
}
pub use proto::my_gear_service_client::MyGearServiceClient;
pub use proto::my_gear_service_server::{MyGearService, MyGearServiceServer};

// gRPC client
mod client;
pub use client::MyGearGrpcClient;

// Wiring helpers
mod wiring;
pub use wiring::wire_client;

/// Service name for discovery
pub const SERVICE_NAME: &str = "my_gear.v1.MyGearService";
```

### API Trait (in SDK)

```rust
// my_gear-sdk/src/api.rs
use async_trait::async_trait;
use uuid::Uuid;

/// API trait for MyGear
#[async_trait]
pub trait MyGearApi: Send + Sync {
    async fn do_something(&self, input: Input) -> Result<Output, MyGearError>;
}

/// Input type
#[derive(Debug, Clone)]
pub struct Input {
    pub id: Uuid,
    pub message: String,
}

/// Output type
#[derive(Debug, Clone)]
pub struct Output {
    pub result: String,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// Error type
#[derive(thiserror::Error, Debug)]
pub enum MyGearError {
    #[error("Not found: {id}")]
    NotFound { id: Uuid },
    #[error("Validation error: {message}")]
    Validation { message: String },
    #[error("Internal error")]
    Internal,
}
```

### gRPC Client (in SDK)

`MyGearApi` takes no `SecurityContext`, so it is a platform-plane contract: every call must carry the
process's platform credential (`x-toolkit-internal-token`), or a hub that authenticates the platform plane
refuses it (see [Gear registration with gRPC](#gear-registration-with-grpc)). The generated client does this
for you when the contract's methods take `#[secctx] ctx: &PlatformSecurityContext`: the
`#[toolkit::consumes]` wiring puts the process credential into the client's `ClientConfig`. A hand-written
client wraps its channel in `InternalAuthInterceptor`, as the directory client
(`libs/system-sdks/sdks/directory/src/grpc/client.rs`) and `cluster-sdk` (`src/client/remote.rs`) do:

```rust
// my_gear-sdk/src/client.rs
use crate::api::{Input, MyGearApi, MyGearError, Output};
use crate::proto::{self, my_gear_service_client::MyGearServiceClient};
use async_trait::async_trait;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use toolkit_transport_grpc::InternalAuthInterceptor;

/// Every request on this channel carries the platform credential.
type AuthedChannel = InterceptedService<Channel, InternalAuthInterceptor>;

pub struct MyGearGrpcClient {
    inner: MyGearServiceClient<AuthedChannel>,
}

impl MyGearGrpcClient {
    pub fn new(channel: Channel, interceptor: InternalAuthInterceptor) -> Self {
        Self {
            inner: MyGearServiceClient::with_interceptor(channel, interceptor),
        }
    }
}

#[async_trait]
impl MyGearApi for MyGearGrpcClient {
    async fn do_something(&self, input: Input) -> Result<Output, MyGearError> {
        let request = proto::DoSomethingRequest {
            id: Some(input.id.to_string()),
            message: input.message,
        };

        // A tenant-plane client is built over a plain `Channel` instead (one plane per request: no
        // platform credential), takes the caller's `SecurityContext` and sends its bearer:
        // let mut request = tonic::Request::new(request);
        // toolkit_transport_grpc::attach_bearer(request.metadata_mut(), &ctx)?;
        // Never `attach_secctx`: the receiver could not verify it.
        let response = self
            .inner
            .clone()
            .do_something(request)
            .await
            .map_err(|_| MyGearError::Internal)?
            .into_inner();

        Ok(Output {
            result: response.result,
            timestamp: chrono::DateTime::parse_from_rfc3339(&response.timestamp)
                .map_err(|_| MyGearError::Internal)?
                .with_timezone(&chrono::Utc),
        })
    }
}
```

### Wiring helpers (in SDK)

```rust
// my_gear-sdk/src/wiring.rs
use std::sync::Arc;

use crate::{MyGearApi, MyGearGrpcClient, SERVICE_NAME};
use tonic::transport::Channel;
use toolkit_contract::runtime::config::InternalTokenProvider;
use toolkit_contract::runtime::platform_credential::internal_auth_interceptor;
use toolkit_transport_grpc::client::{GrpcClientConfig, connect_lazy};

/// Build the client over a lazy channel. `internal_token_provider` is the process's platform
/// credential source; `None` (Profile 1) attaches nothing.
pub fn wire_client(
    endpoint: &str,
    internal_token_provider: Option<&InternalTokenProvider>,
) -> anyhow::Result<Arc<dyn MyGearApi>> {
    let channel: Channel = connect_lazy(endpoint, &GrpcClientConfig::new(SERVICE_NAME))?;
    let interceptor = internal_auth_interceptor(internal_token_provider, "my_gear");
    Ok(Arc::new(MyGearGrpcClient::new(channel, interceptor)))
}
```

The provider comes from the runtime, not from gear code: the SDK registers a `ConsumerRegistration`
whose wire function receives a `ClientTuning` with `internal_token_provider` set (see
`gears/system/cluster/cluster-sdk/src/wiring.rs`). `GearCtx::internal_token_provider` is wiring-only; a gear
does not read the process credential itself.

## Gear Implementation

### gRPC Server (in gear)

```rust
// my_gear/src/grpc_server.rs
use crate::api::{MyGearApi, Input, Output, MyGearError};
use crate::proto::{my_gear_service_server::MyGearService, DoSomethingRequest, DoSomethingResponse};
use async_trait::async_trait;
use std::sync::Arc;
use tonic::{Request, Response, Status};

pub struct MyGearGrpcServer {
    service: Arc<dyn MyGearApi>,
}

impl MyGearGrpcServer {
    pub fn new(service: Arc<dyn MyGearApi>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl MyGearService for MyGearGrpcServer {
    async fn do_something(
        &self,
        request: Request<DoSomethingRequest>,
    ) -> Result<Response<DoSomethingResponse>, Status> {
        let req = request.into_inner();

        let input = Input {
            id: req.id.ok_or_else(|| Status::invalid_argument("id required"))?
                .parse()
                .map_err(|_| Status::invalid_argument("invalid id"))?,
            message: req.message,
        };

        match self.service.do_something(input).await {
            Ok(output) => {
                let response = DoSomethingResponse {
                    result: output.result,
                    timestamp: output.timestamp.to_rfc3339(),
                };
                Ok(Response::new(response))
            }
            Err(err) => Err(match err {
                MyGearError::NotFound { .. } => Status::not_found(err.to_string()),
                MyGearError::Validation { .. } => Status::invalid_argument(err.to_string()),
                MyGearError::Internal => Status::internal(err.to_string()),
            }),
        }
    }
}
```

### Gear registration with gRPC

The gear hands the server to grpc-hub through the `grpc` capability. grpc-hub serves it on its listener,
applies its platform-plane layer and publishes the service in the directory. Do not start a
`tonic::transport::Server` in the gear: it would bypass both.

```rust
// my_gear/src/gear.rs
#[toolkit::gear(name = "my_gear", capabilities = [grpc])]
#[derive(Default)] // the gear macro builds the gear with `Default`; `MyService: Default` here
pub struct MyGear {
    service: Arc<crate::domain::service::MyService>,
}

#[async_trait]
impl Gear for MyGear {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl GrpcServiceCapability for MyGear {
    async fn get_grpc_services(&self, _ctx: &GearCtx) -> anyhow::Result<Vec<RegisterGrpcServiceFn>> {
        let server = my_gear_sdk::proto::my_gear_service_server::MyGearServiceServer::new(
            MyGearGrpcServer::new(self.service.clone()),
        );
        Ok(vec![RegisterGrpcServiceFn {
            service_name: my_gear_sdk::SERVICE_NAME,
            register: Box::new(move |routes| {
                routes.add_service(server.clone());
            }),
        }])
    }
}
```

`MyGearApi` takes no `SecurityContext`, so this service is platform-plane. Serve it from a hub with
`internal_auth` configured and `internal_auth_enforcement: required` (the default): the hub's layer then
refuses every call without a valid platform credential, so the client must attach one (see
[gRPC Client](#grpc-client-in-sdk)). `required` authenticates only when `internal_auth` is set. Without it
the hub builds a pass-through layer and serves every call unauthenticated, whatever the enforcement; it
allows this only on a loopback, UDS or named-pipe listener, unless `allow_unauthenticated_tcp` is set
(development only, never production). A tenant-plane service instead takes the caller's identity from its
bearer: build the server with `.with_authenticator(...)`, read the `AuthNResolverClient` from `ctx`, and
serve it as in [Provider](#provider) above.

> The in-process client is registered separately: with `#[toolkit::provides]`, or explicitly in `init()` with `ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(client)`.

## Client Registration

A consumer gets the remote client from wiring, not from its own `init()`. With
`#[toolkit::consumes(..., transport = grpc)]` the runtime registers the generated client unless a local
implementation is in the hub. A hand-written client is registered by the SDK's own `ConsumerRegistration`
wire function: it returns early when `hub.try_get_local::<dyn MyGearApi>()` finds the local implementation,
and otherwise calls `wire_client(endpoint, tuning.internal_token_provider.as_ref())` and registers the result
(`gears/system/cluster/cluster-sdk/src/wiring.rs` is the reference).

## Testing OoP gears

### Test with mock server

```rust
#[tokio::test]
async fn test_grpc_client() {
    // Start mock server
    let mock_server = MockMyGearServer::new();
    let server_addr = mock_server.start().await;

    // Create client
    // No platform credential: the mock server does not check one.
    let client = my_gear_sdk::wire_client(&format!("http://{}", server_addr), None).unwrap();

    // Test API
    let input = Input {
        id: Uuid::new_v4(),
        message: "test".to_string(),
    };

    let result = client.do_something(input).await.unwrap();
    assert!(!result.result.is_empty());
}
```

## Quick checklist

- [ ] Use REST between processes unless the contract needs gRPC; add gRPC as a projection, not instead of REST.
- [ ] Tenant-plane calls send only the bearer (`attach_bearer`); the server re-validates it. No `attach_secctx` / `extract_secctx` across processes.
- [ ] Serve gRPC through grpc-hub (`GrpcServiceCapability`), never with an own `tonic::transport::Server`.
- [ ] Prefer `#[toolkit::grpc_contract]` + `#[toolkit::consumes(..., transport = grpc)]`; write the client by hand only when the macros cannot express it.
- [ ] Create `*-sdk` crate with API trait, types, gRPC client, and wiring helpers.
- [ ] Define `.proto` file and generate gRPC stubs in SDK.
- [ ] Implement gRPC server in gear crate.
- [ ] Use `toolkit_transport_grpc::client` utilities for connections.
- [ ] A platform-plane client attaches the platform credential (`InternalAuthInterceptor`, or `PlatformSecurityContext` methods on a generated client); a tenant-plane client attaches only the bearer.
- [ ] Register the remote client through wiring (`#[toolkit::consumes]`, or the SDK's `ConsumerRegistration`), with the local implementation taking precedence.
- [ ] Use `CancellationToken` for coordinated shutdown.
- [ ] Test with mock gRPC servers, including a call without a bearer and one with a forged `x-secctx-bin`.
