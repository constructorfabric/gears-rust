# Service Discovery Gear

System gear for service discovery.

## Overview

The `cf-gears-service-discovery` crate implements the `service-discovery` gear.

It:

- Registers `DirectoryClient` in `ClientHub` for in-process gears
- Exposes the `DirectoryService` gRPC service (via `grpc-hub`)
- Uses the runtime `GearManager` for instance tracking and service resolution
- Owns both local and replicated `DirectoryClient` adapters, the storage
  contract, the change-feed lifecycle and replication ordering (record
  versions and tombstones, in `DirectoryReplica`)

The gear installs the selected adapter as the existing SDK `DirectoryClient`
for both in-process and gRPC callers. Toolkit's `GearManager` remains the local
read model and compiled gRPC ownership-pin authority; directory adapter
selection, storage and replication are gear-owned. `GearManager` only exposes
cluster-agnostic writes for complete records (upsert, remove, replace-all).

## Shared storage

The default `storage.backend: memory` preserves the existing single-process
behavior. To share registrations across service-discovery replicas, select a
cluster cache plugin and enable its feature on the host binary:

```yaml
gears:
  service-discovery:
    config:
      storage:
        backend: postgres
        postgres:
          connection_string: ${DATABASE_URL}
          schema: service_discovery
```

Available choices are `k8s`, `postgres`, and `redis`; each requires its
corresponding `storage-<backend>` Cargo feature and its own plugin configuration.
The host forwards these as `service-discovery-storage-<backend>` features (for
example, `--features service-discovery-storage-postgres`). A selected backend
without its feature or configuration fails at startup. Shared mode requires a
linearizable cache; Redis configurations that declare eventual consistency are
rejected. Plugin config fields that support `${VAR}` expansion keep that
behavior when configured through service-discovery.

### Isolate the directory's store

The directory treats **every** `directory/*` record in its store as
authoritative: a record under `directory/inst/<gear>/<instance>` with a live
lease and a stable claim is served as that gear's endpoint. The registration
identity check runs on the gRPC write path, not on the store, so any other
component that can *write* the store — it needs write access only, not a
DirectoryService identity — can add or change directory entries for any gear and
redirect its callers, bypassing the per-gear registration binding. (A single
`directory/` record that does not decode also fails a replica's snapshot load.)

Give the directory a store that no other cache consumer writes:

- **PostgreSQL** — a dedicated `schema:` (the `cluster_cache` table lives there),
  or a database used by nothing else. The plugin default is the shared `public`
  schema.
- **Redis** — a dedicated `key_prefix:` and/or `database:`. The plugin default
  `key_prefix` is the shared `cluster`.
- **Kubernetes** — a dedicated `namespace:`. A distinct `lease_prefix:` alone
  does not isolate scans or watches, which match on the key annotation within the
  namespace, so the namespace is what provides isolation. The plugin default
  `lease_prefix` is the shared `cluster`.

The gear cannot tell whether a store is exclusive — a dedicated database whose
`public` schema belongs solely to the directory is legitimately safe, while a
shared `public` schema is not — so isolation is an operator responsibility
rather than something the gear enforces at startup.

The gear owns the selected plugin's lifecycle and uses the existing local
read model plus a cache-backed write-through/change-feed adapter. Heartbeats
normally perform one value-fenced cache mutation; a cache-version miss or
snapshot miss may require a read. Cache watches are key-only, so changed
records/leases are fetched to construct replica updates. Replicas load a
startup snapshot, consume the change feed, and periodically reload a full
snapshot (every 30 seconds) to recover missed events; the lease/claim janitor
reclaims expired directory data.

The Flight Control Helm chart's `values-postgres.yaml` provides a PostgreSQL
storage example. The Flight Control image must be built with the corresponding
`service-discovery-storage-<backend>` feature for the selected backend.

### Real-backend integration tests

These opt-in tests start separate plugin instances against a disposable store
and exercise the service-discovery cache adapter, including remote changes,
service-name contention, heartbeat fencing, replica restart, lease expiry and
janitor cleanup. A real-PostgreSQL gear-level test also starts two gear replicas,
checks snapshot-gated readiness, forces the reader's first change feed to fail,
and verifies that a fresh snapshot recovers the missed registration. It pauses
and resumes its disposable PostgreSQL container to check that readiness retains
the last snapshot and writes/feed updates recover, and exercises the scheduled
janitor loop with a short test interval. These tests do not boot the full
service-discovery server or verify database durability across a server-process
restart. Docker must be running; the Kubernetes test also requires permission
to run a privileged k3s container.

All three are gated by the `integration` feature. From the repository root:

```sh
make test-integration LANE=service-discovery-storage  # PostgreSQL and Redis
make test-service-discovery-k8s                        # k3s (privileged Docker)
```

Or run one backend directly:

```sh
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::postgres_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::redis_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::k8s_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib gear::tests::real_postgres_gears_recover_after_a_change_feed_disconnect
```

All three images come from the workspace test-container pins
(`libs/test-containers`) and honor `GEARS_TEST_PG_TAG`, `GEARS_TEST_REDIS_TAG`
and `GEARS_TEST_K3S_TAG`. Each test removes only its own container.

The heartbeat assertion counts cache-interface calls: one mutation and zero
reads on the steady-state writer path. It does not count internal backend
requests; in particular, Kubernetes value-CAS performs an API read internally.
Key-only change notifications still require reads to reconstruct remote records.
Redis runs with AOF and `appendfsync always` because the plugin requires those
settings to declare the cache linearizable. Its data directory is ephemeral, and
the tests restart plugin instances rather than the Redis server, so they do not
verify Redis data durability across a server restart.

## Registration authorization

`RegisterInstance` / `DeregisterInstance` / `Heartbeat` authorize the
authenticated platform-plane peer against the `gear_name` it claims. Per-gear
binding applies only to authenticated per-gear identities (SA-per-gear /
SPIFFE), which may act only on their own gear (or a `trusted_registrars` entry).
A shared-secret identity (`PlatformIdentity::Shared`) resolves *every* caller to
one configured label, so its label is routed through the same check: it may act
only on the gear whose name equals that label, or on any gear when the label is
listed in `trusted_registrars`. This keeps the cross-gear grant explicit in
config rather than authorizing any token holder for any gear. See the
`DirectoryServiceImpl` docs and `cpt-cf-adr-platform-plane-auth` for the
mechanism.

A request with no `PlatformSecurityContext` is handled per the listener's auth
posture, which rides the request itself: the platform-plane enforcement layer
(`grpc-hub`'s `InternalAuthGrpcLayer`) stamps a `PlatformAuthEnforced` marker on
every non-exempt request whenever enforcement is active. There is no service-discovery
knob to keep in sync, and it never reads another gear's config:

- **Marker present** (the hub enforces platform auth and lets an anonymous caller
  through under `Permissive`) — the token-less request is rejected
  (`unauthenticated`). This prevents a `Permissive` listener from *inverting* the
  incentive, where an anonymous caller (no token, so no stamped identity) could
  act on any gear while an honest per-gear token holder is bound to its own.
- **Marker absent** (Profile 1 / in-process, enforcement disabled) —
  authorization is skipped (fails open); the process boundary is the trust root.

### `trusted_registrars`

Peers allowed to register on behalf of *other* gears (e.g. a central registrar
whose `ServiceAccount` name differs from the gears it manages). Empty by
default — with SA-per-gear / SPIFFE a gear registers under its own name.

A shared-secret deployment (`internal_auth.provider: shared_secret`) resolves
all callers to the configured `peer_name`; list that name here so those peers can
register the gears they front (otherwise, with an empty list, a shared-secret
peer can only register a gear whose name equals its label).

### `platform_namespaces` / `trust_domains`

The peer name alone is not sufficient to authorize a per-gear identity: the
token authenticator has no namespace/trust-domain allowlist, so a `billing`
`ServiceAccount` in *any* namespace (or a `billing` workload from *any* SPIFFE
trust domain) would otherwise be authorized for gear `billing`. Configure the
platform-controlled Kubernetes namespaces (`platform_namespaces`) and/or SPIFFE
trust domains (`trust_domains`) that per-gear identities must belong to; a peer
whose qualifier is not in the allowlist is rejected even if its name matches the
gear. Gears may be spread across several listed namespaces.

Both are empty by default, which **disables** the respective qualifier check and
silently falls back to unqualified-name authorization. Configure them in any
deployment where untrusted workloads can mint tokens.

### `grpc_service_owners`

Pins which gear may advertise a given gRPC service name, so ownership is decided
by config rather than by whichever gear self-registers first. This is only needed
for gears the host binary does **not** compile in (remote / out-of-process):
compiled-in gears are pinned automatically from the compiled registry (and that
authoritative mapping overrides any conflicting entry here). Keys are validated at
startup against the same rule that advertised names must satisfy, so a malformed pin
fails loudly rather than silently matching nothing. Empty by default; names absent
everywhere keep first-registration ownership.

### `lease`

Instance liveness is lease-based (ADR-0011). Every `RegisterInstance` and
`Heartbeat` renews an instance's lease to `now + ttl`; the directory derives an
instance's observable state from the lease and the state the instance reports:

| Condition | Observed state | Serving |
|---|---|---|
| lease valid, reported `Starting` | `Registered` | no |
| lease valid, reported `Serving` | `Healthy` | yes |
| lease valid, reported `Draining` | `Draining` | no |
| lease expired, less than `grace` ago | `Quarantined` | no |
| lease expired `grace` ago or more | not returned | — |

`RegisterInstance` returns the granted `ttl` so a worker heartbeats every
`ttl / 3`. A crashed instance stops being preferred for new traffic within
`ttl` and becomes unobservable within `ttl + grace`; the lease sweeper then
reclaims it from the local snapshot. A heartbeat for an instance the directory
does not know returns `NOT_FOUND`, so the worker re-registers within one
heartbeat.

Both `ttl` and `grace` are humantime durations and default to `30s`:

```yaml
gears:
  service-discovery:
    config:
      trusted_registrars:
        - flight-control
      platform_namespaces:
        - platform-system
        - platform-gears
      trust_domains:
        - platform.example.org
      grpc_service_owners:
        # only for gears not compiled into this binary
        remote.pkg.v1.RemoteService: remote-gear
      lease:
        ttl: 30s
        grace: 30s
```

## License

Licensed under Apache-2.0.
