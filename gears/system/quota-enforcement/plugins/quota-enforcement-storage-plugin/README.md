# Quota Enforcement Storage Plugin

Reference `QuotaEnforcementStoragePluginV1` backend for the
`quota-enforcement` gear, on `toolkit-db` with `SecureConn` only.

## Scope

This crate ships the foundation slice and the Quota tables of the storage
plugin:

- the schema-version table `qe_schema_meta` and the `bootstrap()` check
  against the contract major (invariant I12),
- the three configuration tables `qe_contention_timeout_config`,
  `qe_lease_capacity_config`, and `qe_idempotency_retention_config`, with
  idempotent seeding of their platform-default rows,
- the Quota tables `qe_quotas`, `qe_quota_allocation_counters`, and
  `qe_operation_log`, with the four lifecycle primitives (`create_quota`,
  `update_quota`, `deactivate_quota`, `read_quotas`) and the platform-plane
  read `read_active_quota_counts` of the contract,
- the notification outbox: the enqueue side (invariant I11) and the one
  pipeline that drains it into the gear's dispatcher,
- the migrations for all of it.

Before the plugin gear's `init`, the runtime publishes its
`cf.core._.qe_db_storage.v1` instance of `QuotaEnforcementStoragePluginSpecV1`
to the types registry, under the configured `vendor` and `priority`. In `init`
the gear binds to its database (the runtime has applied the migrations),
validates its configuration, and binds the scoped
`QuotaEnforcementStoragePluginV1` client in `ClientHub` to that instance. The
plugin never calls the registry itself, so the registry may run in another
process. The quota-enforcement gear selects it by vendor.

## Quota tables

| table | rows | scope columns |
|---|---|---|
| `qe_quotas` | one per Quota; `id` is a `UUIDv7`, so ascending id is creation order and the list cursor | `tenant_id`, `id` |
| `qe_quota_allocation_counters` | one per allocation Quota, created with it; the in-flight counter the cap guard reads | `tenant_id`, `quota_id` |
| `qe_operation_log` | one per accepted mutation: who did what, content-free | `tenant_id`, `quota_id` |

Every mutation is one transaction: the Quota row, its counter row, the
operation-log row, and the notification events. `update_quota` and
`deactivate_quota` lock the Quota row first (`FOR UPDATE` on PostgreSQL; SQLite
serializes writers), decide on the merged row inside the lock (I6 cap guard,
I14 thresholds versus unbounded cap), and write by compare-and-set on
`record_version`. Caps live in `0..=i64::MAX` under a check constraint; enums
are stored as their GTS instance ids; `notification_thresholds` and `metadata`
are canonical JSON text. `read_quotas` orders by id, clamps the page to 500,
accepts at most 500 explicit ids, and re-applies the caller's scope on every
page: the cursor is the last id, base64url, and grants nothing.

Consumption-operations adds `qe_quota_consumption_counters` and the consumption
arm of the cap guard; lease-operations adds the lease tables and fills the
deactivation cascade, which today resolves no lease.

## Notification outbox

The toolkit outbox runs under the table prefix `qe_outbox` (tables
`qe_outbox_body`, `qe_outbox_incoming`, ...). Events go to the queue
`qe_notifications` over eight partitions, one tenant always on one partition,
with the event kind as the payload type. An enqueue's wake fires only once
its transaction commits, so a committed event is picked up at once and a
rolled-back or retried attempt wakes nothing.

`start_notification_delivery` starts the one pipeline, once per plugin
instance: a leased handler that decodes each claimed event and hands it to the
gear's dispatcher with its failed attempts and the lease time left, then acks,
dead-letters, or retries it as the dispatcher decides. A row that does not
decode is dead-lettered and reported. The handle
(`StoragePluginGear::notification_outbox()`) stays unbound until then: an
enqueue of events on an unbound handle fails the mutation as `Unavailable` and
the transaction rolls back, so no event can be lost before delivery starts.
An enqueue of no events succeeds, so bootstrap runs before delivery starts.

## Configuration tables

Rows use sentinel keys instead of `NULL` so every table has a real primary key:

| key value | meaning |
|---|---|
| `*` | platform default row, seeded at bootstrap |
| any other value | a per-metric or per-tenant override |

The tables are operator configuration, not tenant data. They are declared
without tenant scoping and read by the plugin under `AccessScope::allow_all()`.

## Configuration

```yaml
gears:
  quota-enforcement-storage-plugin:
    database:
      server: "sqlite_users"
      file: "quota_enforcement.db"
      params:
        transaction_mode: "immediate"   # SQLite only, PostgreSQL rejects it; see "SQLite and concurrent writes"
    config:
      vendor: "constructorfabric"   # must match gears.quota-enforcement.config.storage_vendor
      priority: 100
      config_refresh_secs: 30   # an edit of the *_config tables applies within this many seconds
```

Each replica keeps its own copy of the `*_config` tables and reloads it on its
own schedule, so after an edit replicas can disagree for up to
`config_refresh_secs`. If you lower a lease cap, a replica that has not
reloaded yet keeps admitting leases of that `(tenant, metric)` up to the old
cap. A failed reload keeps the last good copy and logs a warning with its age,
so the lag can be longer while reloads fail. See "Configuration freshness" in
`docs/DESIGN.md`.

## SQLite and concurrent writes

On SQLite, set `transaction_mode: "immediate"` in the database `params`, as in
the example above.

SQLite allows one writer at a time, and the plugin's background work (the
outbox worker, the retention sweeper) writes too. By default a transaction
begins deferred: it reads first and writes second. When another connection
commits in between, SQLite refuses the write at once, because the
transaction's view of the database is out of date: the request fails with
`503`, and the server log shows `database is locked`. The busy timeout does
not apply, and WAL mode does not prevent it.

With `immediate`, a transaction that may write takes the write lock when it
begins and waits for it under the busy timeout, so writers queue instead of
failing. The busy timeout bounds that wait, not the per-metric contention
budget, which applies to PostgreSQL row locks. A write that waits longer than
the busy timeout still fails with `503`. That `503` is transient: a write that
carries an idempotency key can be retried safely with the same body and key
within the replay window. See "SQLite: `transaction_mode`" in
`docs/toolkit_unified_system/11_database_patterns.md`.

Writers still take turns on the whole database. For concurrent load, use
PostgreSQL: it locks rows rather than the whole database.

## Tests

The unit and store suites run on in-memory SQLite. The concurrency suite runs
on a PostgreSQL container and is compiled out unless asked for:

```bash
cargo test -p cf-gears-quota-enforcement-storage-plugin --features postgres --test quota_store_integration_pg
```

## Design source

`gears/system/quota-enforcement/docs/DESIGN.md`, sections 3.3 and 3.7,
`docs/features/foundation.md`, "Reference Storage Plugin on toolkit-db", and
`docs/features/quota-lifecycle.md`.
