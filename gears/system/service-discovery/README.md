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
linearizable cache. Redis directory storage requires a durable standalone node
with no replicas (`appendonly yes` and `appendfsync always`). Set
`storage.redis.wait_replicas` to zero or omit it, since this topology cannot
acknowledge a positive replica count. For restricted Redis credentials, grant
`+time` so deadline-guarded renewals can check Redis server time. Plugin config
fields that support `${VAR}` expansion keep that behavior when configured through
service-discovery.

Directory Redis storage enables `storage.redis.value_watch_notifications` by default.
This requires Redis 7 or later and `watch_mode: publish`. Give the Directory's Redis
credentials permission to publish to the value channels under
`<key_prefix>:e:v:<database>:` in addition to the Redis plugin's existing watch
permissions. Redis also requires a grant for the exact `PSUBSCRIBE` pattern.
For the default prefix and database, use `&cluster:e:v:0:*` to grant both
operations on the shared value stream. The subscription covers the entire
value channel family for that prefix and database, and the plugin filters for
Directory keys locally. The database number comes from the effective Redis
connection configuration. Restrict permission to publish on the Directory's
value channels to trusted credentials because replicas trust the supplied
entries. A denied subscription keeps the replica unready and a
denied publication fails the heartbeat. Set `value_watch_notifications: false` on all
Directory replicas to retain key-only watch behavior on Redis installations that
need the legacy ACL or configuration. Switch modes across all replicas together.

### Isolate the directory's store

The directory treats **every** `directory/*` record in its store as
authoritative: a record under `directory/inst/<gear>/<instance>` with a live
lease and a stable claim is served as that gear's endpoint. The registration
identity check runs on the gRPC write path, not on the store, so any other
component that can *write* the store — it needs write access only, not a
DirectoryService identity — can add or change directory entries for any gear and
redirect its callers, bypassing the per-gear registration binding. (A single
`directory/` record that does not decode also fails a replica's snapshot load.)

Give the directory an access scope that no other cache consumer can write.
Use separate credentials and restrict them to the directory's store. A naming
prefix alone separates keys from other consumers with broad write access:

- **PostgreSQL** — a dedicated `schema:` (the `cluster_cache` table lives there),
  or a database used by nothing else. The plugin default is the shared `public`
  schema.
- **Redis** — a dedicated `key_prefix:` and/or `database:`. The plugin default
  `key_prefix` is the shared `cluster`.
- **Kubernetes** — use a dedicated `namespace:` with RBAC limiting write access.
  Distinct `lease_prefix:` values can still produce identical Kubernetes
  object names for long cache keys. Use separate namespaces for strict
  isolation. See the [Kubernetes cache storage design](../cluster/plugins/k8s-cluster-plugin/docs/DESIGN.md#67-the-crd-is-an-operator-prerequisite-verified-at-startup).

The gear cannot tell whether a store is exclusive — a dedicated database whose
`public` schema belongs solely to the directory is legitimately safe, while a
shared `public` schema is not — so isolation is an operator responsibility
rather than something the gear enforces at startup.

The gear owns the selected plugin's lifecycle and uses the existing local
read model plus a cache-backed write-through/change-feed adapter. Heartbeats
normally issue one guarded mutation at the cache interface. PostgreSQL and Redis
check the renewal cutoff against server time as part of the write. Kubernetes
uses two guarded API writes for prepare and confirm, and requires participating
clocks to stay within 1 s of each other, including across restart. A cache miss or
conflict can require a read. See the [lease acceptance rules](../../../docs/arch/toolkit-oop/ADR/0011-cpt-cf-adr-directory-persistence-and-replication.md#accepting-and-closing-a-lease).

Replicas opt into value-carrying watch events for lease keys. A renewal with a matching generation and registration
revision reuses the known claim-filtered registration and applies the committed
lease deadline and reported state without a cache read. Key-only notifications
and unknown registrations fall back to reading the cache. Each service ownership change
requires one claim read. The replica updates visibility from local advertisements,
preserving any newer heartbeat. Replicas load an initial snapshot and keep
processing changes during periodic scans scheduled every 30 seconds. On watch
lag or disconnect they resubscribe and reload a snapshot. The janitor checks
the current owner's instances before clearing a stale claim.

The Flight Control Helm chart's `values-directory-postgres.yaml` opts into
shared PostgreSQL storage for the Directory. See the
[Flight Control chart instructions](../../../apps/cf-gears-flight-control/README.md#helm-directory-storage)
for the image and Secret configuration.

### Real-backend integration tests

These opt-in tests start separate plugin instances against a disposable store
and exercise the service-discovery cache adapter, including remote changes,
service-name contention, heartbeat fencing, replica restart, lease expiry and
janitor cleanup. A real-PostgreSQL gear-level test also starts two gear replicas,
checks snapshot-gated readiness, forces the reader's first change feed to fail,
and verifies that a fresh snapshot recovers the missed registration. It pauses
and resumes its disposable PostgreSQL container to check that readiness retains
the last snapshot and writes/feed updates recover, and exercises the scheduled
janitor loop with a short test interval. Redis startup tests verify plugin
cleanup when the directory rejects the cache's consistency declaration and
when the host fails during system `post_init`. Docker must be running. The
Kubernetes test also requires permission to run a privileged k3s container.

These tests are gated by the `integration` feature. From the repository root:

```sh
make test-integration LANE=service-discovery-storage  # PostgreSQL and Redis
make test-service-discovery-k8s                        # k3s (privileged Docker)
```

Or run one backend directly:

```sh
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::postgres_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::redis_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib cache_directory_backend::integration_tests::k8s_shared_directory
cargo test -p cf-gears-service-discovery --features integration --lib gear::tests::integration_tests::real_postgres_gears_recover_after_a_change_feed_disconnect
```

All three images come from the workspace test-container pins
(`libs/test-containers`) and honor `GEARS_TEST_PG_TAG`, `GEARS_TEST_REDIS_TAG`
and `GEARS_TEST_K3S_TAG`. Each test removes only its own container.

The steady-state heartbeat assertion counts one mutation and zero reads at
the cache interface.

Redis runs with AOF and `appendfsync always` because the plugin requires those
settings to declare the cache linearizable. Its data directory is ephemeral, and
the tests restart plugin instances rather than the Redis server, so they do not
verify Redis data durability across a server restart.

### Directory watch load test

The opt-in k3s benchmark starts a writer and a reader on the same store. Run
this from the repository root to interrupt heartbeats for 100 of 1,000 instances:

```sh
DIRECTORY_BENCH_INSTANCES=1000 DIRECTORY_BENCH_OUTAGE=1 \
DIRECTORY_BENCH_CONCURRENCY=3 DIRECTORY_BENCH_REGISTRATION_CONCURRENCY=32 \
DIRECTORY_BENCH_K3S_DIAGNOSTICS=1 \
cargo test -p cf-gears-service-discovery --all-features --lib \
  k8s_directory_heartbeat_benchmark -- --ignored --nocapture
```

The benchmark observes the raw watch without the gear's resubscription loop.
It allows five seconds for delivery after the workload. Missing renewal
observations, a broken stream or cache API 5xx responses fail the test even
when a final snapshot contains all registrations. Inspect `DIRECTORY_BENCH`
for request counts, recovery totals and delivery latency.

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
  [Scoped contracts](#scoped_contracts) are the exception: they always need an
  authenticated peer.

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

### `scoped_contracts`

Lets several gears publish the same contract, each for its own scopes, for
example two rate-provider plugins with different GTS IDs. Empty by default: no
gRPC service is shared and no gear may claim a scope.

```yaml
gears:
  service-discovery:
    config:
      scoped_contracts:
        bss.ledger.RateProvider.v1:            # versioned contract key
          grpc_service: bss.ledger.v1.RateProvider  # omit for REST only
          publishers:                          # gear -> complete scope strings
            bss-rate-provider-ecb-plugin:
              - "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_ecb.plugin.v1"
            bss-rate-provider-http-json-plugin:
              - "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_http_json.plugin.v1"
```

- A publisher advertises the labels from `ScopedContract::labels`. The
  directory refuses a claim that this list does not allow.
- A gear outside `publishers` cannot advertise `grpc_service`, and
  `ResolveGrpcService` refuses that name because it does not say which publisher
  to use. Consumers use `ScopedContract::resolve`.
- These registrations need an authenticated platform peer even where the listener
  does not enforce authentication. Use per-gear identities. A peer in
  `trusted_registrars`, including a shared-secret peer, can claim every
  configured scope. A publisher without credentials is answered
  `UNAUTHENTICATED` and keeps retrying, because a rotated token can become
  valid again.
- A `grpc_service_owners` entry or a compiled-in provider still restricts the
  service to that one gear. If that gear is not in `publishers`, startup fails,
  because no gear could publish the service.
- Two serving instances with the same scope leave no single target, and the lookup
  fails. This includes two replicas of one provider that register separately,
  and the old and new pod of a rolling update while both are serving. Run one
  replica per scope and replace it with the `Recreate` strategy, or drain the
  old instance before the new one reports serving.
- A refusal is `PERMISSION_DENIED` and is logged with
  `reason = "scoped_claim_denied"`. For a claim, `detail` has the contract key and
  the encoded scope. The encoded scope is the UUIDv5 described in the design, so
  compare it with `ScopedContract::labels` for the configured string. For a gear
  that advertises `grpc_service` without being a publisher, `detail` has the
  service, the gear and the configured publishers. `grpc_service_name_conflict`
  means that another gear owns the name.
- A replica without this setting refuses a service that other replicas share
  while another gear has a stored registration that advertises it. It logs
  `grpc_service_name_conflict` with that gear as the owner. Otherwise it takes
  the service exclusively for the registering gear, and publishers on other
  replicas can then be refused. The owner is
  `several gears (shared under scoped_contracts)` only when another replica
  starts sharing the service during the registration.
- A lookup leaves out a stored instance whose claim the policy does not allow, and
  logs the gear, instance ID and reason at `debug` level.
- A lookup by scope fails with `UNAVAILABLE` while the directory cannot trust its
  clock. It does not report that the scope has no provider. With the `k8s` store,
  a clock step makes the replica distrust its clock until it restarts: restore
  clock synchronization, then restart the replica.
- Give every replica that shares storage the same value, and set it before the
  publishers start. A publisher whose first registration is refused as
  unauthorized stops registering until it restarts. If it already holds a lease
  and only a later update is refused, for example one that adds the labels, it
  keeps the lease and retries the update at each renewal. It then recovers once
  the claim is allowed.
- Before downgrading to a version without this setting, stop all but one publisher
  of each service, remove the setting and wait for the janitor (30 seconds).

See the [design](../../../docs/arch/toolkit-oop/DESIGN.md#cross-gear-discovery-for-scoped-contracts).

## Registration lifecycle

A new registration receives a lease. An accepted heartbeat extends it, while
replaying the initial register request returns the existing acknowledgment.
The directory derives the observable state from the committed lease deadline and
the reported state.

| Condition | Observed state | Serving |
|---|---|---|
| lease valid, reported `Starting` | `Registered` | no |
| lease valid, reported `Serving` | `Healthy` | yes |
| lease valid, reported `Draining` | `Draining` | no |
| lease expired, less than `grace` ago | `Quarantined` | no |
| lease expired `grace` ago or more | not returned | — |

Workers heartbeat every `ttl / 3`. During grace, a quarantined instance can
still be selected as a fallback and its owner can renew before the cutoff. The
instance becomes invisible locally at the confirmed lease deadline plus grace,
and storage closes and reclaims it separately. The worker re-registers after
confirmed absence (`NOT_FOUND`) and stops renewing on an ownership conflict.
Clients enforce the confirmed route deadline even if the directory becomes
unavailable. See [ADR-0011](../../../docs/arch/toolkit-oop/ADR/0011-cpt-cf-adr-directory-persistence-and-replication.md#instance-lease).

Upgrade directory replicas and callers together. See the
[Directory SDK migration notes](../../../libs/system-sdks/sdks/directory/README.md#migration).

### Excluding failed endpoints

`ResolveRestService` and `ResolveGrpcService` accept `exclude_uris`, the
endpoints a caller saw fail. A request with exclusions returns only a serving
instance at another address and sets `exclusions_applied`. It returns
`NOT_FOUND` when there is none, without the fallback described above. It returns
`UNAVAILABLE` when it cannot tell, because the directory clock is not trusted or
the alternatives kept changing during the lookup. Only the second case is logged
as a warning. More than
16 URIs or a malformed URI is `INVALID_ARGUMENT`. Exclusions apply to that
request only. They change neither the registry nor the ordinary rotation.

Upgrade all directory replicas before enabling a client feature that depends on
filtered lookups. An older replica ignores the exclusions. If it returns an
endpoint, the response is not acknowledged and the client reports the lookup as
unsupported. If it returns `NOT_FOUND`, the client still reports not found. See the
[client contract](../../../libs/system-sdks/sdks/directory/README.md#replace-a-failed-endpoint).

### `lease`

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
