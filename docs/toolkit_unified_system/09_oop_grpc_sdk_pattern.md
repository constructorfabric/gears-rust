# Out-of-Process Gears and gRPC SDK Pattern

ToolKit supports running gears as separate processes with gRPC-based inter-process communication. This enables process isolation, language flexibility, and independent scaling.

## Core invariants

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

## TLS between processes (`tls`)

The decision of record is
[ADR-0013](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md)
(`cpt-cf-adr-encryption-between-processes`). Implemented: TLS bundles, their reload, the REST
client and the client-side checks of each mode (TLS-1 of #6470), the TLS listener of
`oop_http` with its listener-side checks (TLS-2a; see
[TLS on the OoP listener](#tls-on-the-oop-listener-oop_httptls)), Flight Control's internal
listener (TLS-2b), gRPC client and server TLS (TLS-3; see [gRPC over TLS](#grpc-over-tls)),
and the secure installation profile with the TLS example configs (TLS-4a; see
[Secure installation profile](#secure-installation-profile-tlssecure_profile) and
[Native mTLS between the example processes](#native-mtls-between-the-example-processes)).
Start-up accepts all three modes. The Helm charts configure TLS and cert-manager; see the
[TLS installation guide](../../deploy/TLS_INSTALL.md).

Each process reads its own `tls` section; an OoP child does not take it from the host.

```yaml
tls:
  between_processes: none          # none (default) | native | mesh
  # mesh: istio                    # required with `mesh`; free text, logged at start-up
  bundles:
    internal:
      certificate: /etc/gears/tls/tls.crt   # PEM chain, leaf first
      private_key: /etc/gears/tls/tls.key   # PEM: PKCS#8, PKCS#1 or SEC1
      ca: /etc/gears/tls/ca.crt             # PEM: the complete trust set for peers
      min_version: tls12                    # tls12 (default) | tls13
      reload_interval: 30s                  # default 30s; 0s turns reloading off
  client:
    bundle: internal               # default bundle of every inter-process client

gears:
  orders:
    clients:
      consumes:
        billing:
          tls:
            bundle: internal       # this client's bundle instead of tls.client.bundle
```

| Key | Meaning |
|-----|---------|
| `tls.between_processes` | `none`: no declaration, clients follow `require_tls` and the build default. `native`: every inter-process client, REST and gRPC, requires TLS and has a bundle with `ca`. `mesh`: you declare that a mesh protects the hops. The process cannot verify this: an unset `require_tls` is `false`, also in a FIPS build, so a client then accepts a plaintext `http` endpoint, and a missing or partly deployed mesh leaves that hop unencrypted without an error. A FIPS build logs that the channel is outside its FIPS boundary. Declare `mesh` only when its mTLS, peer identity included, is enforced on every hop the gears dial; prefer `native` where you cannot confirm that, or where the channel must stay inside the FIPS boundary. |
| `tls.secure_profile` | `false` (default) or `true`: the start-up check of the secure installation profile; see [Secure installation profile](#secure-installation-profile-tlssecure_profile). |
| `tls.mesh` | The declared mesh. Required, and non-empty, with `mesh`; ignored with a warning otherwise. |
| `tls.bundles.<name>` | A named bundle. `certificate` and `private_key` go together (the identity presented for mTLS); `ca` replaces the WebPKI roots and any `tls_roots`. A bundle needs an identity, a `ca`, or both. |
| `tls.client.bundle` | The bundle of every inter-process client that names none, including clients wired through the directory, the edge reverse proxy, the `OpenAPI` spec fetcher and the `publish-gts` job. |
| `clients.*.tls.bundle` | Under `gears.<gear>.clients.defaults`, `.consumes.<dep>` or `.provides.<contract>`: the bundle of that client, for REST and gRPC (`https`) clients alike. |

Start-up stops with an error naming the config path when:

- a key is unknown, a bundle name is undefined, or a bundle file is unreadable;
- a certificate chain is out of order, the leaf is expired or not valid yet, the key does not
  match the leaf, or the crypto provider (the FIPS one in a FIPS build) refuses the key;
- under `native`: `tls.client.bundle` is missing or has no `ca`, a client names a bundle without
  `ca`, a client sets `require_tls: false`, or a static `endpoint` or `grpc_endpoint` is plaintext
  and not exempt (see the exemption below);
- under `mesh`: `tls.mesh` is missing or empty.

Every `reload_interval`, the bundle files are re-read. New material is checked like at start-up
and swapped in whole, identity and trust together; new connections use it, open connections keep
theirs. Pooled connections count as open: an idle one closes after the client's pool idle timeout
(90 s by default), but one reused without such a pause keeps the old material until either side
closes it, since clients set no maximum connection lifetime. A failed reload keeps the previous
material, logs an error naming the bundle and the file, and counts the failure
(`toolkit.tls.bundle.reload_failures`, attribute `bundle`, with `otel`). A failure that repeats on
every poll is logged and counted once, but the files are validated again on every poll, so a
renewal staged before its `notBefore` is picked up once it becomes valid.

Under `native`, a client still allows plaintext to a loopback IP literal (`127.0.0.0/8`, `::1`)
or a UDS. A host name gets no exemption, `localhost` included. An explicit
`require_tls: true` refuses every plaintext endpoint in every mode, loopback included; under
`native` it therefore removes this exemption. In a FIPS build an unset `require_tls` has the same
effect under `native` and `none`. The directory client has no `require_tls` of its own; see
ADR-0013 ["Exemptions"](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#exemptions).

With `otel`, each bundle with an identity also exports the remaining validity of its leaf
certificate as the gauge `toolkit.tls.bundle.leaf_remaining_validity` (seconds, negative once
expired, attribute `bundle`), read from the material in use.

### TLS on the OoP listener (`oop_http.tls`)

```yaml
oop_http:
  listen_addr: "0.0.0.0:8443"
  advertise_uri: "https://orders.gears.svc.cluster.local:8443"   # host must be a SAN of the leaf
  probe_bind_addr: "0.0.0.0:8081"   # stays plaintext: /healthz, /readyz, /health only
  tls:
    bundle: internal                # needs certificate + private_key
    client_auth: required           # none (default) | optional | required (need `ca`)
```

- The main listener serves TLS through tokio-rustls on the process rustls provider (HTTP/1.1;
  ALPN offers `http/1.1`). Each handshake runs in its own task with a 10 s timeout, so a client
  that never finishes its handshake does not hold up accepts; at most 1024 handshakes run at once,
  a quarter of them from one peer address, and a connection beyond either limit is closed at once
  (`overloaded`). Each new handshake uses the
  bundle's current material; open connections keep theirs.
- `client_auth: optional` verifies a client certificate when one is presented (a foreign-CA one
  is still refused); `required` refuses a connection without a certificate from the bundle's
  `ca` during the handshake. The verified chain reaches handlers as the request extension
  `toolkit_security::tls::PeerCertificates` (not used for authorization), next to
  `ConnectInfo<SocketAddr>`.
- The plaintext probe sidecar serves only `/healthz`, `/readyz` and `/health`;
  `/.well-known/openapi.json` and `/openapi.json` are served on the TLS listener only. Point
  kubelet probes at `probe_bind_addr`; with `client_auth: required` and no `probe_bind_addr`,
  start-up logs a warning, since probes without a client certificate fail on the TLS listener.
- The default `advertise_uri` is `https://…`; an explicit `http://` one is a start-up error. An
  `https` advertise without `oop_http.tls` (an external TLS terminator) stays accepted.
- Mode rules, checked at start-up:
  under `native`, a listener not bound to loopback needs `oop_http.tls`, any advertised URI that
  is not `https` is refused unless its host is a loopback IP literal, and a listener bound to
  `0.0.0.0`, `::` or another non-loopback IP needs an explicit `advertise_uri` whose host
  matches a SAN of the leaf. Under `mesh`, `oop_http.tls` on a listener not bound to loopback is
  refused. A listener bound to loopback is exempt.
- Start-up also stops on an undefined bundle, a bundle without `certificate`/`private_key`, and
  `client_auth: optional | required` with a bundle without `ca`. In a FIPS build the server config
  requires the extended master secret and must report `fips()`; the start-up log line of the
  listener says whether it does.
- A failed handshake closes the connection, counts in `toolkit.tls.handshake.failures`
  (attributes `listener`, `reason`, with `otel`) and emits an audit event on the tracing target
  `toolkit::tls::audit`, rate-limited per listener and reason. The event fields and the reasons are listed in
  ADR-0013 ["Handshake audit event"](../arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md#handshake-audit-event).

### Secure installation profile (`tls.secure_profile`)

```yaml
tls:
  between_processes: native
  secure_profile: true    # default false
```

`tls.secure_profile` turns on the start-up check of the secure installation profile (#6292 sets
it; ADR-0013 "Secure installation profile"). Off by default, so an existing installation starts
unchanged. With it on, start-up also stops when:

- an inter-process listener (`oop_http`, api-gateway's internal listener, grpc-hub) sets
  `client_auth: optional`, in any mode;
- under `none`: such a listener is not bound to loopback, a UDS or a named pipe, and neither is
  api-gateway's edge listener (`bind_addr`) when no `internal_bind_addr` is set, since the edge
  then serves the internal routes;
- under `native`: such a listener is not bound to loopback and has no `client_auth: required`,
  or the default client bundle or a client's own bundle lacks `certificate`, `private_key` or
  `ca`.

Under `none` the profile also makes every inter-process client local-only: an endpoint other than
a loopback IP literal or a UDS is refused at connect time, over `http` and `https`
alike, since directory-resolved endpoints are not known at start-up. A client that requires TLS
(`require_tls: true`, or the FIPS-build default) keeps requiring it on loopback. The plaintext
probe listener (`oop_http.probe_bind_addr`) serves only the probes under the profile, also without
`oop_http.tls`. Under `mesh` the profile adds
only the `optional` refusal. api-gateway drops the internal routes from the edge listener under the profile, whatever
`internal_routes_on_edge` says. Each process logs one `secure profile: ...` line at start-up.

### Native mTLS between the example processes

`config/oop-*-tls.yaml` run the OoP example topology (Flight Control, `hello`, the
`api-contracts` provider and its REST and gRPC consumers) over native mTLS with the secure
profile on; `make e2e-oop-tls` runs the e2e OoP suite on them. From the repository root:

```sh
python3 testing/e2e/suites/oop/tls_pki.py target/oop-tls-pki   # test CA and one leaf
cargo run -p cf-gears-flight-control -- --config config/oop-flight-control-tls.yaml run
TOOLKIT_DIRECTORY_ENDPOINT=https://localhost:50051 \
  cargo run -p hello --features oop_module --bin hello-oop -- --config config/oop-hello-tls.yaml
```

- Every worker listener serves TLS with `client_auth: required` and advertises
  `https://localhost:<port>`; its plaintext probe listener (`oop_http.probe_bind_addr`) answers
  only the probes.
- Flight Control serves the routes workers call on its internal listener
  (`https://localhost:8443`, mTLS) and the DirectoryService over TLS on grpc-hub; the edge
  listener stays plaintext for external clients and, under the profile, no longer serves the
  internal routes.
- The provider's grpc-hub serves the gRPC projection over TLS (`https://localhost:9192`).
- Endpoints name `localhost`, never `127.0.0.1`: a loopback IP literal is exempt from the TLS
  requirement of `native`, so a missing TLS setting would pass unnoticed.
- `api-contracts-consumer-oop publish-gts --registry https://localhost:8443` publishes the GTS
  documents of its authn stack to Flight Control over the internal listener with the client
  bundle and the `oop_http.internal_auth` platform credential.

## OoP Bootstrap Library

### Bootstrap entry point

```rust
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = OopRunOptions {
        gear_name: "my_gear".to_string(),
        instance_id: None,  // Auto-generated UUID
        directory_endpoint: "http://127.0.0.1:50051".to_string(),
        config_path: None,
        verbose: 0,
        print_config: false,
        heartbeat_interval_secs: 5,
        version: None,
    };

    run_oop_with_options(opts).await
}
```

### OopRunOptions fields

| Field | Description |
|-------|-------------|
| `gear_name` | Logical gear name (e.g., "file-parser") |
| `instance_id` | Instance ID (defaults to random UUID) |
| `directory_endpoint` | DirectoryService gRPC endpoint |
| `config_path` | Path to configuration file |
| `verbose` | Log verbosity (0=default, 1=info, 2=debug, 3=trace) |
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
    async fn get_grpc_services(&self, _ctx: &GearCtx) -> anyhow::Result<Vec<RegisterGrpcServiceFn>> {
        let svc = Arc::clone(&self.service);
        Ok(vec![RegisterGrpcServiceFn {
            service_name: payments_sdk::PAYMENT_API_GRPC_SERVICE,
            register: Box::new(move |routes| {
                routes.add_service(PaymentApiGrpcService::new(Arc::clone(&svc)).into_server()); // hand-written
            }),
        }])
    }
}
```

The provider's process must run grpc-hub with a `listen_addr` and an `advertise_addr` the directory can
register; otherwise the consumer's readiness probe never finds the service and logs a hint after about
ten rounds.

For a tenant-plane contract (methods take `SecurityContext`):

- the client sends only the caller's bearer. A hub with `internal_auth` must set
  `internal_auth_enforcement: permissive`, or it refuses every call for the missing internal token;
- `permissive` applies to every service on the hub, and a process has one hub: a call without an
  internal token reaches platform-plane services too (a present but invalid token is still refused).
  Serve only tenant-plane services from a process whose hub is `permissive`, and keep platform-plane
  services (cluster, the directory) in processes whose hub is `required`;
- grpc-hub does not authenticate the bearer. The server does it itself, for example with the in-process
  `AuthNResolverClient` wrapped in `AuthNResolverBearerAuthenticator`.

```yaml
gears:
  grpc-hub:
    config:
      listen_addr: "0.0.0.0:50051"
      advertise_addr: "payments:50051"
      internal_auth: { provider: kube, verify: { audiences: ["toolkit-internal"] } }
      internal_auth_enforcement: permissive
```

The `api-contracts` example (`api-contracts/src/grpc_gear.rs`, `config/oop-api-contracts.yaml`) runs this
setup in the OoP E2E suite.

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

### gRPC over TLS

gRPC uses the rustls configuration of [`tls`](#tls-between-processes-tls) (ADR-0013, TLS-3 of
#6470); tonic's own TLS features stay off, and CI fails if one is enabled
(`tools/scripts/check_tonic_tls.py`).

- **Client.** An `https` endpoint (`grpc_endpoint`, or one resolved from the directory) connects
  through `toolkit_http::H2TlsConnector`: hyper-rustls on the process provider, ALPN `h2`, the
  client's bundle (`clients.*.tls.bundle`, else `tls.client.bundle`) with its `ca` and client
  certificate, one rustls config per bundle generation, so a reload applies to new connections.
  Without a bundle the WebPKI roots apply. `http` and `unix` endpoints keep tonic's plaintext
  connector. `check_tls` refuses `http` when TLS is required (`require_tls`, the FIPS default,
  `native`), except, under `native`, a loopback IP literal or a UDS. A hand-written
  client gets the same channel from `toolkit_contract::grpc::lazy_channel` or `connect_channel`.
- **Directory client.** The bootstrap directory client and api-gateway's REST-proxy directory
  channel take the process `tls.client.bundle` for an `https` directory endpoint. Under `native`
  an `http` directory endpoint is refused before any connection, unless its host is a loopback
  IP literal (`localhost` by name is refused). A FIPS build refuses every plaintext directory
  endpoint outside `mesh`, loopback and UDS included.
- **Server.** grpc-hub serves TLS on its TCP listener from `grpc-hub.config.tls` (`bundle`,
  `client_auth`), the same block shape, listener machinery and mode rules as `oop_http.tls`,
  with ALPN `h2` only; with it, the endpoints the hub
  registers and hands to Profile 2 children are `https`. Configuration, mode checks and the
  handshake audit: [grpc-hub README](../../gears/system/grpc-hub/README.md#tls).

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
pub use wiring::{wire_client, build_client};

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

```rust
// my_gear-sdk/src/client.rs
use crate::{api::MyGearApi, proto};
use async_trait::async_trait;
use toolkit_transport_grpc::client::{GrpcClient, GrpcClientExt};
use tonic::transport::Channel;

pub struct MyGearGrpcClient {
    inner: GrpcClient<proto::my_gear_service_client::MyGearServiceClient<Channel>>,
}

impl MyGearGrpcClient {
    pub fn new(channel: Channel) -> Self {
        Self {
            inner: GrpcClient::new(proto::my_gear_service_client::MyGearServiceClient::new(channel)),
        }
    }
}

#[async_trait]
impl MyGearApi for MyGearGrpcClient {
    async fn do_something(&self, input: crate::api::Input) -> Result<crate::api::Output, crate::api::MyGearError> {
        let request = proto::DoSomethingRequest {
            id: Some(input.id.to_string()),
            message: input.message,
        };

        let response = self
            .inner
            .call(|client| async move { client.do_something(request).await })
            .await
            .map_err(|e| crate::api::MyGearError::Internal)?;

        Ok(crate::api::Output {
            result: response.result,
            timestamp: chrono::DateTime::parse_from_rfc3339(&response.timestamp)
                .map_err(|_| crate::api::MyGearError::Internal)?
                .with_timezone(&chrono::Utc),
        })
    }
}
```

### Wiring helpers (in SDK)

```rust
// my_gear-sdk/src/wiring.rs
use crate::{MyGearApi, MyGearGrpcClient, SERVICE_NAME};
use toolkit_transport_grpc::client::{connect_with_stack, connect_with_retry};
use tonic::transport::Channel;

/// Wire a gRPC client with default stack
pub async fn wire_client(endpoint: &str) -> Result<Box<dyn MyGearApi>, Box<dyn std::error::Error>> {
    let channel = connect_with_stack(endpoint).await?;
    let client = MyGearGrpcClient::new(channel);
    Ok(Box::new(client))
}

/// Wire a gRPC client with retry logic
pub async fn build_client(
    endpoint: &str,
    max_retries: u32,
    retry_delay: std::time::Duration,
) -> Result<Box<dyn MyGearApi>, Box<dyn std::error::Error>> {
    let channel = connect_with_retry(endpoint, max_retries, retry_delay).await?;
    let client = MyGearGrpcClient::new(channel);
    Ok(Box::new(client))
}

/// Get service name for discovery
pub fn service_name() -> &'static str {
    SERVICE_NAME
}
```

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

```rust
// my_gear/src/gear.rs
#[toolkit::gear(
    name = "my_gear",
    capabilities = [stateful],
    client = my_gear_sdk::MyGearApi,
    lifecycle(entry = "serve", stop_timeout = "30s")
)]
pub struct MyGear {
    service: Arc<crate::domain::service::MyService>,
}

impl MyGear {
    pub fn new() -> Self {
        Self {
            service: Arc::new(crate::domain::service::MyService::new()),
        }
    }

    async fn serve(
        self: Arc<Self>,
        cancel: CancellationToken,
        ready: ReadySignal,
    ) -> anyhow::Result<()> {
        // Create gRPC server
        let addr = "0.0.0.0:50051".parse()?;
        let grpc_server = MyGearGrpcServer::new(self.service.clone());

        // Start server
        let server_future = tonic::transport::Server::builder()
            .add_service(my_gear_sdk::proto::my_gear_service_server::MyGearServiceServer::new(grpc_server))
            .serve_with_shutdown(addr, cancel.cancelled());

        ready.notify();

        server_future.await?;
        Ok(())
    }
}
```

> The `client = ...` attribute validates the trait at compile time and exposes MODULE_NAME, but does not auto-register the client into ClientHub. You must still register it explicitly in your `init()` method using `ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(client)`.

## Client Registration (in gear)

### Register both local and remote clients

```rust
// In gear's init()
async fn register_clients(&self, ctx: &GearCtx) -> anyhow::Result<()> {
    // Try local client first
    if let Ok(local_client) = ctx.client_hub().try_get::<dyn my_gear_sdk::MyGearApi>() {
        ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(local_client);
        return Ok(());
    }

    // Fall back to remote client
    let endpoint = "http://127.0.0.1:50051";
    let remote_client = my_gear_sdk::wire_client(endpoint).await?;
    ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(remote_client);

    Ok(())
}
```

## Testing OoP gears

### Test with mock server

```rust
#[tokio::test]
async fn test_grpc_client() {
    // Start mock server
    let mock_server = MockMyGearServer::new();
    let server_addr = mock_server.start().await;

    // Create client
    let client = my_gear_sdk::wire_client(&format!("http://{}", server_addr)).await.unwrap();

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

- [ ] Prefer `#[toolkit::grpc_contract]` + `#[toolkit::consumes(..., transport = grpc)]`; write the client by hand only when the macros cannot express it.
- [ ] Create `*-sdk` crate with API trait, types, gRPC client, and wiring helpers.
- [ ] Define `.proto` file and generate gRPC stubs in SDK.
- [ ] Implement gRPC server in gear crate.
- [ ] Use `toolkit_transport_grpc::client` utilities for connections.
- [ ] Register both local and remote clients in gear.
- [ ] Use `CancellationToken` for coordinated shutdown.
- [ ] Test with mock gRPC servers.
