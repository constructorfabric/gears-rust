# Out-of-Process Gears and gRPC SDK Pattern

ToolKit can run a gear as a separate process. Calls between processes use REST by default ([ADR-0002](../arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md)); use the gRPC parts of this page when a gear opts in to gRPC. Why and how deployment profiles, discovery and inter-process auth are designed is in the designs below; this page covers the code a gear and its SDK need.

**Design references:** [toolkit-oop DESIGN](../arch/toolkit-oop/DESIGN.md) · [ADR-0001 deployment profiles](../arch/toolkit-oop/ADR/0001-cpt-cf-adr-deployment-profiles.md) · [ADR-0005 eventual readiness](../arch/toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md) · [ADR-0008 two-plane auth](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) · [toolkit-contract-binding DESIGN](../arch/toolkit-contract-binding/DESIGN.md) · [binding ADR-0004 consumer wiring](../arch/toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md) · [binding ADR-0008 gRPC projection](../arch/toolkit-contract-binding/ADR/0008-cpt-cf-binding-adr-grpc-projection.md) · [binding ADR-0009 client circuit breaker](../arch/toolkit-contract-binding/ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md)

## Core invariants

- **Rule**: For OoP gears, use the SDK pattern with a single `*-sdk` crate containing API trait, types, gRPC client, and wiring helpers.
- **Rule**: For gRPC: server implementations live in the gear itself and are exposed through the `grpc` capability; the SDK crate provides the client.
- **Rule**: Prefer the generated client: declare the contract with `#[toolkit::grpc_contract]` and consume it with `#[toolkit::consumes(..., transport = grpc)]` (see [Generated gRPC consumer](#generated-grpc-consumer)).
- **Rule**: For hand-written gRPC clients: connect with `toolkit_transport_grpc::client` utilities (`connect_with_stack`, `connect_with_retry`, `connect_lazy`), each taking `(uri, &GrpcClientConfig)`.
- **Rule**: Use `CancellationToken` for coordinated shutdown across the entire process tree.

## RuntimeKind

Gears can run in two modes:

```rust
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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
| `tls.bundles.<name>` | A named bundle. `certificate` and `private_key` go together (the identity presented for mTLS); `ca` replaces the WebPKI roots and any `tls_roots`. A bundle needs an identity, a `ca`, or both. |
| `tls.client.bundle` | The bundle of every inter-process client that names none, including clients wired through the directory, the edge reverse proxy, the `OpenAPI` spec fetcher and the `publish-gts` job. |
| `clients.*.tls.bundle` | Under `gears.<gear>.clients.defaults`, `.consumes.<dep>` or `.provides.<contract>`: the bundle of that client, for REST and gRPC (`https`) clients alike. |

`clients.defaults.require_tls: false` allows plaintext for the ordinary clients of the gear only. A client
that requires TLS by its own default (the REST clients of a remote AuthN resolver) opts out only with
`require_tls: false` in its own entry, `clients.consumes.<dep>`.

Start-up stops with an error naming the config path when:

- a key is unknown, a bundle name is undefined, or a bundle file is unreadable;
- a certificate chain is out of order, the leaf is expired or not valid yet, the key does not
  match the leaf, or the crypto provider (the FIPS one in a FIPS build) refuses the key;
- under `native`: `tls.client.bundle` is missing or has no `ca`, a client names a bundle without
  `ca`, a client sets `require_tls: false`, or a static `endpoint` or `grpc_endpoint` is plaintext
  and not exempt (see the exemption below);
- in every mode: the static `endpoint` of a client that requires TLS by its own default (a remote
  AuthN resolver) is plaintext, loopback included, and `require_tls: false` is not set in the
  client's own entry. This is checked when the client is wired, before the process reports ready;
  a co-located provider needs no client and skips it.

Every `reload_interval`, the bundle files are re-read. New material is checked like at start-up
and swapped in whole, identity and trust together; new connections use it, open connections keep
theirs. Pooled connections count as open: an idle one closes after the client's pool idle timeout
(90 s by default), but one reused without such a pause keeps the old material until either side
closes it, since clients set no maximum connection lifetime. A failed reload keeps the previous
material, logs an error naming the bundle and the file, and counts the failure
(`toolkit.tls.bundle.reload_failures`, attribute `bundle`, with `otel`). A failure that repeats on
every poll is logged and counted once, but the files are validated again on every poll, so a
renewal staged before its `notBefore` is picked up once it becomes valid.

Under `native`, a client without a TLS default of its own still allows plaintext to a loopback IP
literal (`127.0.0.0/8`, `::1`) or a UDS (`unix:` in lowercase with an absolute path). A host name gets no
exemption, `localhost` included, and neither does a `pipe:` or `npipe:` endpoint. An explicit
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
  that never finishes its handshake does not hold up accepts. At most 1024 connections are pending at
  once, from the TCP accept until the server takes the completed connection, and a quarter of them
  from one peer address; a connection beyond either limit is closed at once (`overloaded`). Each new
  handshake uses the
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
  `ca`;
- api-gateway sets `auth_disabled: true` or `require_auth_by_default: false`, in any mode: a raw
  route (one without an `OperationSpec`) stays on the edge, and the default policy is its only
  bearer check. The gateway also logs a warning that names these routes.

Under `none` the profile also makes every inter-process client local-only: an endpoint other than
a loopback IP literal or a UDS is refused at connect time, over `http` and `https`
alike, since directory-resolved endpoints are not known at start-up. A client that requires TLS
(`require_tls: true`, or the FIPS-build default) keeps requiring it on loopback. The plaintext
probe listener (`oop_http.probe_bind_addr`) serves only the probes under the profile, also without
`oop_http.tls`. Under `mesh` the profile adds
only the `optional` refusal and the api-gateway rule. api-gateway drops the internal routes from the edge listener under the profile, whatever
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

Based on `examples/oop-gears/calculator/calculator/src/main.rs`, with the `config_path` fallback explained below:

```rust
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

let defaults = OopRunOptions::default();
let opts = OopRunOptions {
    gear_name: "calculator".to_string(),
    verbose: cli.verbose,
    // `--config` wins; otherwise keep the `TOOLKIT_CONFIG_PATH` path read by `default()`.
    config_path: cli.config.or(defaults.config_path),
    ..defaults
};

run_oop_with_options(opts).await
```

`OopRunOptions::default()` reads `TOOLKIT_CONFIG_PATH` and `TOOLKIT_DIRECTORY_ENDPOINT` (fallback
`http://127.0.0.1:50051`). Setting `config_path: cli.config` directly would replace the environment
path with `None` when `--config` is absent, so fall back to the default's value as above. The master host sets `TOOLKIT_DIRECTORY_ENDPOINT`, `TOOLKIT_INSTANCE_ID` and `TOOLKIT_MODULE_CONFIG`;
the config path comes from the gear's `execution.args`.

### OopRunOptions fields

| Field | Description |
|-------|-------------|
| `gear_name` | Directory registration name (e.g., "file-parser") |
| `config_gear_name` | `gears.<key>` section to read config from; `None` means `gear_name` |
| `instance_id` | Instance ID; `None` means `TOOLKIT_INSTANCE_ID` when the host sets it, else a random UUID |
| `directory_endpoint` | DirectoryService gRPC endpoint |
| `config_path` | Path to configuration file |
| `verbose` | Log verbosity |
| `print_config` | Print effective config and exit |
| `heartbeat_interval_secs` | Heartbeat interval (default: 5) |
| `version` | Gear version used for `DirectoryService` registration and the generated `OpenAPI` spec version; `None` means no explicit version |

## OoP Lifecycle

### Startup sequence

`run_oop_with_options` (`libs/toolkit/src/bootstrap/oop.rs`):

1. Creates the process's root `CancellationToken` and hooks OS signals (SIGTERM, SIGINT, Ctrl+C).
2. Loads configuration (the local `config_path` file plus the rendered gear config the master passes in
   the `TOOLKIT_MODULE_CONFIG` env var) and initializes logging.
3. Creates a lazy `DirectoryService` client; it connects on first use, not at bootstrap.
4. With `oop_http` configured: serves HTTP and runs the presence loop, which registers the instance with
   backoff, sends heartbeats and deregisters from `DirectoryService` on shutdown.
5. Without `oop_http` (legacy path, used by the calculator example): only a fixed-interval heartbeat runs
   on a child token; the instance is neither registered nor deregistered by bootstrap.
6. Runs the gear runtime with `ShutdownOptions::Token(root)`.

Registration retries and readiness gating are designed in [ADR-0005](../arch/toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#consequences); the component is [toolkit-oop DESIGN § OoP Bootstrap](../arch/toolkit-oop/DESIGN.md#oop-bootstrap).

## SDK Pattern for OoP

### Gear structure with SDK

```text
gears/my-gear/
  ├── my-gear-sdk/                # SDK for consumers
  │   ├── Cargo.toml
  │   ├── build.rs                # Proto compilation
  │   ├── proto/
  │   │   └── my_gear.proto       # gRPC service definition
  │   └── src/
  │       ├── lib.rs              # Re-exports: API trait, proto stubs, SERVICE_NAME
  │       ├── api.rs              # API trait + errors
  │       ├── client.rs           # gRPC client implementing the API trait
  │       └── wiring.rs           # wire_client()
  └── my-gear/                    # Gear implementation + gRPC server
      ├── Cargo.toml
      └── src/
          ├── lib.rs
          ├── gear.rs             # #[toolkit::gear(capabilities = [grpc])] + GrpcServiceCapability
          ├── api/grpc/           # tonic service implementation
          ├── domain/
          └── main.rs             # OoP binary entry point
```

Consumers depend only on `my-gear-sdk`. `examples/oop-gears/calculator/` follows this layout.

## Generated gRPC consumer

When the contract is declared with `#[toolkit::contract]` and projected with `#[toolkit::grpc_contract]`
([binding ADR-0008](../arch/toolkit-contract-binding/ADR/0008-cpt-cf-binding-adr-grpc-projection.md)), the SDK gets a generated client and the consumer needs no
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

The provider's process must run grpc-hub with an address the directory can register: a routable
`listen_addr`, or an `advertise_addr` when `listen_addr` is unspecified (`0.0.0.0`); otherwise the consumer's readiness probe never finds the service and logs a hint after about
ten rounds.

For a tenant-plane contract (methods take `SecurityContext`) the client sends only the caller's bearer, and grpc-hub does not authenticate it:

- set `internal_auth_enforcement: permissive` on a hub that has `internal_auth`, or it refuses every call;
- `permissive` applies to every service on the process's one hub (a call without an internal token reaches platform-plane services too; a present but invalid token is still refused), so serve only tenant-plane services there and keep platform-plane services (cluster, the directory) in processes whose hub is `required`;
- authenticate the bearer in the server, for example with the in-process `AuthNResolverApi` wrapped in `AuthNResolverBearerAuthenticator`.

Why: [binding ADR-0008 § Known asymmetries with the REST projection](../arch/toolkit-contract-binding/ADR/0008-cpt-cf-binding-adr-grpc-projection.md#known-asymmetries-with-the-rest-projection).

```yaml
gears:
  grpc-hub:
    config:
      listen_addr: "127.0.0.1:50051"
      internal_auth: { provider: kube, verify: { audiences: ["toolkit-internal"] } }
      internal_auth_enforcement: permissive
```

grpc-hub accepts `permissive` only on a loopback, UDS, Windows named-pipe or `none` listener. On a network
address it refuses to start without `required` enforcement; `allow_unauthenticated_tcp` lifts that check
for development only. Without `tls` on the hub and an `https` endpoint, the bearer would also cross the
network in clear text (see [gRPC over TLS](#grpc-over-tls)). A tenant-plane gRPC service is therefore
reachable only from the same host.

The `api-contracts` example (`api-contracts/src/grpc_gear.rs`, `config/oop-api-contracts.yaml`) runs this
setup in the OoP E2E suite.

### Consumer

```rust
#[toolkit::consumes(contract = payments_sdk::PaymentApi, from = "payments", transport = grpc)]
#[toolkit::gear(name = "orders")]
pub struct OrdersGear { /* ... */ }
```

`consumes` must sit above `#[toolkit::gear]`: it reads the gear name from the gear attribute, and below it
falls back to the kebab-case struct name (`orders-gear`), so the `gears.orders.clients.consumes` section is
never read.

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
          # options: { ... }                         # settings of the SDK's client, see below
```

`endpoint` also works for a gRPC-only consumer; a gear that consumes the same dep over both REST and gRPC
must set `grpc_endpoint` for the gRPC client. `grpc_endpoint` may also be a Unix socket with an absolute path
(`unix:/run/gears.sock` or `unix:///run/gears.sock`; not on Windows); `endpoint` may not. REST pool and concurrency knobs have no effect on a gRPC
client. See [binding ADR-0004 § Consumer wiring: endpoint override + client tuning](../arch/toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#consumer-wiring-endpoint-override--client-tuning) and [binding ADR-0009 § Configuration](../arch/toolkit-contract-binding/ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md#configuration).

#### Client options

`options` holds settings of the client itself, such as its cache. The provider's SDK owns the schema, the
defaults and the validation. Generated clients have no options. A hand-written resolving client gets them by
implementing `toolkit::discovery::ConsumedClient`:

- `parse_options(&ClientOptions)` returns the parsed options, usually with `options.deserialize::<T>()` into a
  `#[serde(deny_unknown_fields, default)]` struct. It runs whenever the entry is wired, for a local binding
  too, and an invalid block then fails startup. `options.binding()` tells which binding it is.
- `build(resolver, from_gear, tuning, options)` creates the client for a remote binding.

The client also keeps `new(resolver, from_gear, tuning)`, which returns `Self`. A client without
`ConsumedClient` needs only `new`, which may return another type that implements the contract.

An invalid block fails with an error that names the gear, the dependency and the path
`gears.<gear>.clients.consumes.<dep>.options`. Error messages leave out the configured values. Do the same in
your own `ClientOptionsError`, and do not accept credentials in `options`.

The Types Registry SDK is the reference implementation, see
[its README](../../gears/system/types-registry/types-registry-sdk/README.md#client-options). For the rules see
[binding ADR-0004 § SDK client options](../arch/toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#sdk-client-options).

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

## Hand-written gRPC client

Use this only when the generated client cannot express the contract. The reference is
`examples/oop-gears/calculator/`.

### SDK client

```rust
// Adapted from calculator-sdk/src/client.rs: sends the bearer instead of `x-secctx-bin`.
use toolkit_transport_grpc::attach_bearer;
use toolkit_transport_grpc::client::{GrpcClientConfig, connect_with_retry};

pub(crate) struct CalculatorGrpcClient {
    inner: CalculatorServiceClient<Channel>,
}

impl CalculatorGrpcClient {
    pub async fn connect(uri: impl Into<String>) -> Result<Self> {
        let cfg = GrpcClientConfig::new("calculator");
        let channel: Channel = connect_with_retry(uri, &cfg).await?;
        Ok(Self {
            inner: CalculatorServiceClient::new(channel),
        })
    }
}

#[async_trait]
impl CalculatorClientV1 for CalculatorGrpcClient {
    async fn add(&self, ctx: &SecurityContext, a: i64, b: i64) -> Result<i64, CalculatorError> {
        let mut client = self.inner.clone();
        let mut request = tonic::Request::new(AddRequest { a, b });
        attach_bearer(request.metadata_mut(), ctx) // the caller's bearer → `authorization`
            .map_err(|e| CalculatorError::Internal(e.to_string()))?;

        let response = client
            .add(request)
            .await
            .map_err(|status| match status.code() {
                tonic::Code::Unauthenticated => {
                    CalculatorError::Unauthorized(status.message().to_string())
                }
                _ => CalculatorError::Transport(status.message().to_string()),
            })?;
        Ok(response.into_inner().sum)
    }
}
```

Across a process boundary the caller's identity travels only as its bearer, and the server re-validates
it (see [Provider](#provider)). Do not send the `SecurityContext` itself: `attach_secctx` /
`extract_secctx` carry the unsigned `x-secctx-bin` value without the bearer, so whoever sends it picks the
subject and the tenant. They are for in-process metadata only
(`docs/arch/toolkit-oop/DESIGN.md` §1.1, ADR `cpt-cf-adr-two-plane-auth`). The calculator example still
attaches `x-secctx-bin`; its server requires the value but does not use it, and the example is due to be removed.

`connect_with_stack` connects once; `connect_with_retry` retries per `GrpcClientConfig`;
`connect_lazy` builds a channel that connects on first use (`libs/toolkit-transport-grpc/src/client.rs`).

### SDK wiring

```rust
// calculator-sdk/src/wiring.rs
pub async fn wire_client(hub: &ClientHub, resolver: &dyn DirectoryClient) -> Result<()> {
    let endpoint = resolver.resolve_grpc_service(SERVICE_NAME).await?;
    let client = CalculatorGrpcClient::connect(&endpoint.uri).await?;
    hub.register::<dyn CalculatorClientV1>(Arc::new(client));
    Ok(())
}
```

The consumer calls `wire_client` lazily, after the provider has registered in the directory: the
calculator-gateway example does it on first use with `dyn toolkit::DirectoryClient` from its hub
(`examples/oop-gears/calculator-gateway/calculator-gateway/src/domain/service.rs`).

### Server

The provider declares `capabilities = [grpc]` and returns its tonic services from
`GrpcServiceCapability::get_grpc_services`; grpc-hub serves them and publishes them in the directory.
The gear does not start its own tonic server. See `examples/oop-gears/calculator/calculator/src/gear.rs`
and, for the generated-contract variant, [Provider](#provider) above.

## Testing OoP gears

- The domain service and the tonic service implementation are plain Rust; test them in-process
  (`calculator/src/domain/service_tests.rs`, `calculator/src/gear_tests.rs`).
- Cross-process behaviour is covered by the OoP E2E suite; see [13_e2e_testing.md](13_e2e_testing.md)
  and `examples/oop-gears/README.md` for running the example master and follower.

## Quick checklist

- [ ] Prefer `#[toolkit::grpc_contract]` + `#[toolkit::consumes(..., transport = grpc)]`; write the client by hand only when the macros cannot express it.
- [ ] Create a `*-sdk` crate with the API trait, types and the client.
- [ ] Implement the gRPC server in the gear crate and expose it with `capabilities = [grpc]` + `GrpcServiceCapability`.
- [ ] Hand-written clients: connect with `toolkit_transport_grpc::client` utilities and `GrpcClientConfig`; attach only the caller's bearer with `attach_bearer`, never the `SecurityContext` with `attach_secctx`.
- [ ] Build the OoP binary with `OopRunOptions { gear_name, .., ..Default::default() }` and `run_oop_with_options`.
