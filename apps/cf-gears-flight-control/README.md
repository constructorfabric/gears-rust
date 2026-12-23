# CF/Gears Flight Control

The minimal platform control-plane deployment unit for a *distributed*
(out-of-process) CF/Gears deployment.

## Overview

`flight-control` is the composed "flight-control image": it links the minimal
platform **control plane** — the directory, transport, edge, GTS catalogue, and
edge JWT validation — and runs them under the ToolKit `HostRuntime`. Everything
else — the AuthZ plane and all application gears — runs *elsewhere*, as separate
out-of-process (OoP) worker processes or Kubernetes pods that discover
flight-control at runtime via its `DirectoryService`.

It is the distributed counterpart to `cf-gears-example-server`, which links
*every* gear into a single embedded (Profile 1) process. `flight-control`
deliberately links *only* the control-plane gears, so every other gear can be
deployed and scaled independently:

- **Profile 2 (Self-Hosted)** — flight-control runs the directory + edge; OoP
  worker processes register with it over UDS (single-node) or TCP.
- **Profile 3 (K8s Native)** — flight-control runs as the platform pod; each
  other gear runs as its own pod, fronted by an external gateway.

The authoritative model lives in `docs/arch/toolkit-oop/`: ADR-0001 (deployment
profiles) and the DESIGN "Flight Control Composition" section.

## What it links

- `service-discovery` — hosts the `DirectoryService` that OoP gears register with.
- `grpc-hub` — the gRPC transport surface for the directory and platform-plane RPCs.
- `api-gateway` — the built-in edge and REST host; reverse-proxies `exposed` OoP
  routes it discovers via the directory (see ADR-0003, gateway abstraction).
- `types-registry` — the Global Type System (GTS) catalogue.
- `authn-resolver` — linked with either AuthN plugin. Without a plugin the gateway
  uses the same `AuthNResolverApi` through the directory.

## What it does NOT link

Everything else runs out-of-process and registers with flight-control's
directory. The default is **one gear, one pod**. The exception is **coupling**:
when a gear is trust-coupled to another — it reaches its peer under a synthetic /
anonymous `SecurityContext` that is safe only in-process — the coupled gears stay
embedded together in a single OoP unit rather than split into separate pods,
until the coupling is removed (a remote surface on the peer plus S2S credentials
to replace the anonymous context).

The **AuthZ plane** is one such bundle: `authz-resolver` (the PDP) with
`tenant-resolver` and `resource-group`, which chain to each other under
`SecurityContext::anonymous()`. It runs as its own OoP unit serving
`/authz-resolver/v1/evaluate`; PEPs reach it via directory resolution. Other
platform services and all application gears run OoP too.

## Plugins & vendor selection

Only the `authn-resolver` plugin axis is relevant to this minimal control plane
(authz / tenant-resolution plugins live with the AuthZ plane). Plugin
*availability* is a build-time choice selected via Cargo features; the *active*
vendor is chosen at runtime from `authn-resolver`'s GTS `vendor` config.
`static-authn` (the default) links the development plugin. Set its `mode` explicitly
in `gears.static-authn-plugin.config`. Build the production image with
`--no-default-features --features oidc-authn` to wire real OIDC. See `Cargo.toml`.

### Remote AuthN at the gateway

Build with `--no-default-features` and omit both AuthN plugins to use a dedicated
resolver. Start Flight Control first, then register the resolver with its directory.
The directory and types registry serve the resolver during startup. The gateway's
`/readyz` stays at `503` until the resolver is discovered. The resolver selects
its plugin on first use. Check a protected route with a known bearer as well,
since a vendor mismatch can cause `503` after discovery succeeds.

Run the loopback example from the workspace root in two terminals.

```sh
cargo run -p cf-gears-flight-control --no-default-features -- \
  --config config/oop-flight-control-remote-authn.yaml run
```

```sh
TOOLKIT_DIRECTORY_ENDPOINT=http://127.0.0.1:50051 \
  cargo run -p cf-gears-authn-resolver --features oop_module --bin authn-resolver-oop -- \
  --config config/oop-authn-resolver.yaml
```

[The example](../../config/oop-flight-control-remote-authn.yaml) uses a shared
development secret and plaintext on loopback. The host sends its workload credential
from `oop_http.internal_auth` on outgoing resolver calls. The gateway separately
verifies incoming platform calls using `gears.api-gateway.config.internal_auth`.
Keep the default HTTPS requirement for remote AuthN outside loopback and use
deployment-specific credentials. The example resolver includes only the static plugin.

## Feature flags

- `fips` — use the operating system's FIPS crypto module for TLS and for `toolkit_security::crypto`: AWS-LC FIPS on Linux, Apple corecrypto on macOS, Windows CNG on Windows. On macOS and Windows `toolkit_security::crypto` has no AES-256-GCM route: `Aes256Gcm::new` returns `UnsupportedAlgorithm`. Crypto inside third-party crates is not covered. Experimental; 1.0 makes no FIPS claim. See `docs/security/SECURITY.md`.
- `k8s` — Kubernetes platform-plane auth (SA-token TokenReview validation).
- `otel` — OpenTelemetry tracing/metrics export.

## Usage

```text
flight-control --config <path> [run]     # start flight-control (run is the default)
flight-control --config <path> --list-gears
flight-control --config <path> --print-config
```

A ready-to-run dev config (the `static-authn` default) lives at
`config/flight-control.yaml`.

## Edge and internal listeners

api-gateway serves external clients and the kubelet probes on `bind_addr`. An
optional internal listener (`internal_bind_addr`, `internal_advertise_uri`,
`internal_tls`) serves the routes workers call (types-registry, GTS
publication, platform-plane routes, `/service-discovery/v1/gears`), so it can
require client certificates; the directory then advertises it for the gears
linked here. The edge keeps serving those routes unless
`internal_routes_on_edge: false`. A wildcard `internal_bind_addr` needs
`internal_advertise_uri`. The sample in
`config/flight-control.yaml` shows the keys commented out; see the
[api-gateway README](../../gears/system/api-gateway/README.md#internal-listener-flight-control)
and [ADR-0013](../../docs/arch/toolkit-oop/ADR/0013-cpt-cf-adr-encryption-between-processes.md).

## Helm component databases

The Flight Control binary includes SQLite, PostgreSQL and MySQL/MariaDB drivers.
Choose the database separately for each database-consuming component through the
standard ToolKit configuration in chart values:

- `config.data.database.servers.<name>` declares a named connection with `engine:
  sqlite`, `postgres` or `mysql`. MariaDB uses `engine: mysql` and port 3306.
- `config.data.gears.<component>.database.server` selects that connection.
  Component fields such as `dbname`, `pool` and credentials can override connection
  defaults, so components can share a server or use different servers and engines.
- SQLite's `file`/`path` belongs to the component. When switching a component to
  PostgreSQL/MySQL, remove any inherited SQLite `file`/`path` with `null` in the
  override values.

Currently `types-registry` is the database-consuming component in this composition.
The chart defaults to SQLite at `/app/data/types-registry/types_registry.db`, with
no external database dependency. This is pod-local storage; mount persistent storage
at `/app/data` through `extraVolumes`/`extraVolumeMounts` to retain it across pod
replacement. Keep SQLite deployments at one replica; use an external server for a
shared catalogue across replicas.

For PostgreSQL, install with the checked-in override after provisioning the database,
user and Kubernetes Secret `flight-control-postgres` with key `password`:

```bash
helm install flight-control apps/cf-gears-flight-control/deploy/helm/flight-control \
  -f apps/cf-gears-flight-control/deploy/helm/flight-control/values-postgres.yaml
```

For MySQL or MariaDB, use `values-mysql.yaml` instead and create Secret
`flight-control-mysql` with key `password`. Change the example host to the actual
MySQL/MariaDB service. The chart connects to existing database servers; it does not
install them or create their databases/users.

For example, this values override binds only the registry to PostgreSQL:

```yaml
config:
  data:
    database:
      servers:
        postgres:
          engine: postgres
          host: postgres.default.svc.cluster.local
          port: 5432
          user: flight_control
          password: "${TYPES_REGISTRY_DB_PASSWORD}"
    gears:
      types-registry:
        database:
          server: postgres
          dbname: flight_control
          file: null
```

Supply password environment variables through `extraEnv[].valueFrom.secretKeyRef`
as shown in the override files. Each component can use its own variable and Secret.
The ConfigMap contains environment placeholders, not passwords. Optional
`secrets[]` entries create chart-managed Secrets; their contents and `config.data`
participate in rollout checksums. For externally managed Secrets, restart the pods
after rotating credentials.

Database connections use the standard toolkit connection fields above; the chart has
no chart-specific database values. Local YAML examples under `config/` continue to use
SQLite.

## Helm Directory storage

The PostgreSQL and MySQL presets configure Types Registry. The Directory uses
memory by default with the standard release image.

For a shared PostgreSQL Directory, build and publish a Flight Control image
with the `service-discovery-storage-postgres` Cargo feature in addition to the
features needed by your deployment. Create Secret
`flight-control-directory-postgres` with key `DIRECTORY_DATABASE_URL` containing
the PostgreSQL connection string for the Directory's dedicated credentials.
Set the schema in `values-directory-postgres.yaml` to match your provisioned
store. See the [Directory store isolation guidance](../../gears/system/service-discovery/README.md#isolate-the-directorys-store).

For example, to use PostgreSQL for both the Directory and Types Registry:

```bash
chart=apps/cf-gears-flight-control/deploy/helm/flight-control
helm install flight-control "$chart" \
  -f "$chart/values-postgres.yaml" \
  -f "$chart/values-directory-postgres.yaml" \
  --set image.registry=registry.example.com \
  --set image.repository=platform/flight-control \
  --set-string image.tag=directory-postgres
```

Omit `values-postgres.yaml` if Types Registry should keep its SQLite default.
