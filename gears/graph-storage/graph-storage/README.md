# cf-gears-graph-storage

The Graph Storage gear: a typed, multi-tenant knowledge graph with bounded
traversal and hybrid (lexical + vector) retrieval, over PostgreSQL with
pgvector.

The gear is a stateless gateway over a pluggable store. Its public API is the
`cf-gears-graph-storage-sdk` crate: the `GraphStorageClientV1` trait for
in-process consumers, the REST surface under `/graph-storage/v1`, and the
plugin contracts (`GraphStoreV1`, `GraphEngineV1`, `EmbeddingProviderV1`).

- [PRD](../docs/PRD.md), [DESIGN](../docs/DESIGN.md), [ADRs](../docs/ADR/)
- Base ontology schemas the gear registers at boot and the SDK publishes to types-registry: [`graph-storage-sdk/schemas/`](../graph-storage-sdk/schemas/)
- Known gaps between these documents and the code: [below](#known-limitations)

## Requirements

PostgreSQL 16 or later with the `vector` extension; 18 is what CI runs. No
other extension and no SQL/PGQ: every traversal hop is two scoped statements.
A database created on a 19 beta by an earlier release loses its property graph
`kb` to migration `m0010` (#5267).

## Configuration

```yaml
graph-storage:
  database:
    server: "pg_graph"          # a PostgreSQL 16+ server with pgvector
    dbname: "graph_storage"
  config:
    traversal_hop: auto         # auto (default) | two_query; `pgq` is refused
    embedding_dimension: 384    # fixed at migration time
    # deadline_interactive_secs: 10  # reads
    # deadline_write_secs: 60        # writes; defaults to the interactive deadline
    # deadline_admin_secs: 60        # administration; the same default
    embedding_provider: onnx    # fake | onnx | remote
    # onnx (feature `onnx`)
    embedding_model_path: /app/models/minilm/model.onnx
    embedding_tokenizer_path: /app/models/minilm/tokenizer.json
    # remote (feature `remote`)
    # embedding_remote_base_url: "https://api.openai.com/v1"
    # embedding_remote_model: "text-embedding-3-small"
    # embedding_remote_api_key_env: "GRAPH_STORAGE_EMBEDDING_API_KEY"
```

Tenant offboarding runs in the background; three keys tune it and all have
defaults: `offboarding_batch` (rows per transaction, default 1 000),
`offboarding_interval_secs` (seconds between passes, default 10) and
`offboarding_step_timeout_secs` (how long one step may take before it counts
as failed, default 60).

### Sizing the connection pool

The pool is the platform's per-gear database pool (`database.pool`:
`max_conns`, `acquire_timeout`, ...). Every store call holds one pooled
connection while its statement runs, and a write holds one for its whole
transaction: an ingest, a scope replacement, a purge. A read is several
statements and takes a connection for each in turn, not one for the whole
read, so a traversal's hops acquire one at a time. The background holds one
more while an offboarding step runs. Advisory locks use a session of their
own, outside the pool.

So a replica needs about one connection per graph call it serves at once,
plus one for the background: `max_conns` of 8 serves seven concurrent calls.
Large ingest batches hold theirs longest; if producers write in parallel,
count their writers first. Keep `max_conns` times the number of replicas
under the server's `max_connections`, with room for every other client of
that server. Keep `acquire_timeout` well under the operation deadlines
(`deadline_*_secs`), so a saturated pool answers `unavailable` while the
caller still has time to retry, rather than eating the whole deadline.

Two gauges show whether the pool is the limit:
`graph_storage_db_pool_connections{state="in_use"|"idle"}` and
`graph_storage_db_pool_max_connections`. `in_use` pinned at the maximum with
no idle connections while calls slow down means calls queue for a
connection: raise `max_conns` (or the replica count) before looking at
query plans.

One deployment runs one embedding provider. The gear records the provider's
embedding-space identity on first use and, on a later boot with a different
provider, blocks the vector arm until the graph is re-embedded — lexical search,
traversal and ingest keep working.

## Metrics

The gear records through the host's global OpenTelemetry meter provider
(meter `graph_storage`); without an exporter wired by the host they cost
nothing. Every public operation except tenant offboarding and readiness —
registration and its dry run, source namespaces, ingest, deletes, reads,
projections, counts, search, traversal — records:

| metric | kind | labels | what |
| ------ | ---- | ------ | ---- |
| `graph_storage_operation_duration_seconds` | histogram | `operation`, `outcome` | latency; `outcome` is `ok` or the failure's class (`invalid_argument`, `limit_exceeded`, `conflict`, `not_found`, `deadline_exceeded`, `internal`, …), `abandoned` when the caller stopped waiting before the answer, or `panicked`. The classes are the metric's own names, mapped to the caller's categories below. What an abandoned write did is unknown: its commit may have been in flight |
| `graph_storage_operation_items` | histogram | `operation` | items an operation carried (an ingest's nodes and edges, a registration's types) or returned (page rows, walked nodes, search hits, adjacency) |
| `graph_storage_write_payload_bytes` | histogram | `element` (`node`, `edge`) | serialized size of each payload an ingest carried, the refused one included |
| `graph_storage_payload_max_bytes` | gauge | — | the configured ceiling, to read the histogram against |
| `graph_storage_truncated_total` | counter | `operation`, `reason` | answers a bound cut short: `node_budget`, `edge_scan_cap`, `frontier_cap`, `response_bytes`, `adjacency` |

An `outcome` is not always spelled as the canonical category the caller
receives:

| `outcome` | the caller's category |
| --------- | --------------------- |
| `limit_exceeded` | `out_of_range` |
| `conflict` | `aborted` |
| `unsupported` | `unimplemented` |
| `unavailable` | `service_unavailable` |
| `internal` | `unknown` |
| `permission_denied` | `not_found` for a denied operation, so that a refusal does not reveal what exists; `permission_denied` for a write under another producer's source namespace |

The other failure classes carry the category's own name.

The connection pool has two gauges of its own (§ Sizing the connection pool).

There is no tenant or type label: both grow with the data, and DESIGN
§ Telemetry and Audit Contract keeps them out of metric labels.

## Features

| feature  | what it links                                                  |
| -------- | -------------------------------------------------------------- |
| `onnx`   | in-process ONNX provider (`cf-gears-graph-storage-onnx-embedding-plugin`) |
| `remote` | OpenAI-compatible endpoint provider (`cf-gears-graph-storage-remote-embedding-plugin`) |

Both are off by default: a deployment links the provider it selected.

## Testing

```sh
# Everything that needs no database: unit tests, the conformance suite against
# the in-memory store, the domain service, the REST surface.
make test-graph-storage

# The same conformance suite against a real PostgreSQL, plus the cases only a
# server can answer (the plans the read paths can use, the cross-tenant trap,
# the migrations). It needs pgvector, which the platform's graph pin does not
# carry; CI uses the published image at a pinned version:
GEARS_TEST_PG_GRAPH_IMAGE=pgvector/pgvector:0.8.7-pg18 make test-graph-storage-pg
```

Without `GEARS_TEST_PG_GRAPH_IMAGE` the PostgreSQL lane skips with a named
reason and starts nothing; `GEARS_TEST_PG_GRAPH_REQUIRED=1` (which the Make
target sets) turns that skip into a failure, so CI cannot pass by running
nothing.

Every case in that lane gets its own server — two of them are operator surgery
on server-wide state — so it runs at a bounded concurrency
(`GRAPH_PG_TEST_THREADS`, default 2, and `GEARS_TEST_PG_GRAPH_STANDS` for the
in-process runner). More than that on an ordinary machine and the connection
pools start timing out, which reads as a flaky gear and is a busy host.

The latency benchmark is a third, opt-in lane (`GEARS_GRAPH_PERF=1`, `tests/perf.rs`):
it seeds the PRD's reference graph (100k nodes / 500k edges) and times search,
projection and traversal, optionally behind an added round-trip time.
[docs/PERF.md](../docs/PERF.md) has the method, the command and where results
are posted. A deployment whose database is not on the same host should set
`test_before_acquire: false` in its pool configuration: the default pings
before every acquire, which doubles the round trips of every read.

A case that panics can leave its container behind — the removal is
asynchronous, and nothing awaits it — so after a failed run
`docker ps --filter ancestor=pgvector/pgvector:0.8.7-pg18` is worth a glance; a
handful of forgotten servers is enough to make the next run look flaky too.

## Using it from a producer

Answers to the questions producers have asked while building on the gear.
Each is the shipped behaviour, with the contract that fixes it.

- **Registering an ontology is one batch, atomically** (`fr-type-registration`):
  one type that conflicts refuses the whole batch and registers nothing, and
  the refusal names the type. `POST /types:registerEach`
  (`register_types_each`) registers the others and lists the refused ones with
  their reasons. A type that drifted compatibly is updated in
  place with `options.on_existing: update`, and `POST /types/compatibility`
  says beforehand what a change would cost; an incompatible change needs a new
  major or `options.revalidate`. What is compatible is GTS's verdict, not a
  rule of thumb: a description is; **an added optional property is only where
  the level it is added to is closed** (`additionalProperties: false`). Under
  an open `payload` -- the shape of every example here -- declaring a property
  narrows what the level accepts (a value that was any type must now match the
  declaration), so the same edit is backward-incompatible and `update` refuses
  it; close the leaf's payload, restating inherited properties, to make it
  compatible. A type an earlier build stored converges when it is offered
  again byte-identical, even where this build's analysis would refuse it (an
  upgrade does not fail the producer's unchanged run); a changed schema is
  analyzed by this build. Registering one type at a time is a valid fallback,
  not a workaround.
- **A service acting in other tenants names the tenant per call**
  (`fr-access-control`, gears-rust #5623): `graph.in_tenant(t)` in process,
  `?tenant=<uuid>` over REST. The PDP decides whether the caller may act in
  `t`; a refusal is `404`, the same answer as an unknown tenant, and a granted
  call reads and writes `t`'s rows alone, reads included. Types are per
  tenant, so a producer registers its types in each tenant it writes to. The
  acting subject recorded on rows is the caller. Naming your own tenant is a
  target too: the subtree a read would otherwise include is left out. DESIGN § Authorization Model
  states the trade-off for calls made on behalf of a signed-in user.
- **`expected_version` is the one conditional write.** A stored version is 1 or
  more and advances on every update; `Some(n)` requires exactly `n` and is a
  conflict otherwise, including when no node is stored under the key.
  `Some(0)` means "there must be none": two writers claiming one key with it
  get exactly one success, which is how a version number is claimed across
  replicas without a lock. Every node read returns it as `envelope.version`
  (the node read, the projection row, traversal and neighbourhood
  hydration), so read → change → write with `expected_version` set to what
  was read is a compare-and-set that refuses a write someone made in
  between; a node's mismatch is `aborted` with reason `CAS_CONFLICT`. An
  edge has its own version too (since m0015): every edge read carries it as
  `envelope.version`, and `EdgeSpec.expected_version` compares against it
  the same way -- `Some(0)` claims a key with no live edge (a tombstoned one
  is revived), `Some(n)` writes only over live version `n` -- with a
  mismatch `aborted` with reason `VERSION_MISMATCH`, so two writers of one
  relation's payload no longer overwrite each other unseen. An edge's
  identity is derived from its type, its endpoints and an optional
  `discriminator`, which is what tells apart two edges of one type between
  the same two nodes. Reads return it on `EdgeRef` and `AdjacencyEntry`, and
  a traversal can follow only the discriminators it names
  (`edge_discriminators`).
  `DELETE /edges/{edge_key}?expected_version=n` (`delete_edge_with`) deletes
  the edge only at that version. An edge already deleted is a no-op either
  way, so a retry succeeds. A version belongs to the stored row: an edge
  removed for good (a scope replacement, a purge) and declared again starts
  at 1, so a version read before the removal can match the new row.
- **Scope replacement removes what carries the scope.** `replace_scope:
  {attribute, value, generation}` removes, after the batch's own writes, the
  nodes of `scope_managed` types whose payload field `attribute` equals
  `value` and that the batch did not re-supply, and the `static` edges the
  scope declared (edges record the scope that declared them). A node whose
  payload does not carry the attribute is not the scope's and is never removed
  -- a replacement that "does nothing" is a payload without the field. The
  generation is monotonic per scope; an equal generation with different
  content is a conflict, and an older one is `STALE_GENERATION`, whose
  `recorded_generation` violation carries the recorded generation as its
  whole description. **An empty batch is the scope's erasure**: it removes
  every node and static edge of the scope -- a static edge incident to a
  removed node goes whichever scope declared it -- except a node a live
  analysis edge still references; the idempotency receipts of earlier
  requests stay. A replacement, like every write, touches one tenant: the
  target a call names (`?tenant=`, `in_tenant`), and otherwise the caller's
  own, whatever subtree a read without a target may see.
- **A tombstoned node key is not reusable before purge**: writing it is
  `aborted` with reason `NODE_KEY_TOMBSTONED` and the key as the resource
  name. A tombstoned edge
  is revived by the next upsert that names it (DESIGN § Soft Delete Contract,
  rules 4 and 6). **Purge** (`DELETE /nodes/{key}?mode=purge`,
  `purge_node`, the `purge` permission) removes a node, live or tombstoned,
  and every edge incident to it, analysis edges included, and frees the key;
  purging an absent key is `204` / `purged_nodes: 0`. That makes a retry
  safe only while the key is not written again in between; where keys are
  reused, purge with `?expected_created_at=<envelope.created_at>`, which
  answers `409` for any other node under the key, live or tombstoned
  (`?only_tombstoned=true` refuses a live node only). The precondition
  compares creation timestamps, not a unique instance id (#5944).
  `POST /scopes:purge {attribute, value}` (`purge_scope`) does the same for
  every node of the tenant whose payload field equals a string, number or
  boolean, in batches; `complete: false` means call again. A scope replacement
  removes tombstoned members as well as live ones. The gear removes rows;
  dead tuples, WAL and backups follow the deployment's retention.
- **Adjacency on a node read is bounded per direction** by
  `node_read_max_adjacency` (100 by default, at most 1 000): outgoing and
  incoming are cut separately, so one read carries up to twice that many
  entries, with a truncation flag and no cursor. **Every edge of a hub is
  listed a page at a time** by `GET /nodes/{node_key}/edges`
  (`list_node_edges` in process): payloads and envelopes included, in storage
  order, narrowed by `direction`, `edge_type_pattern` and `discriminator`
  (repeat a key for several values), at most `edge_list_max_page` (200 by
  default, at most 1 000) a page. An edge is listed only when both its
  endpoints are visible to the caller, so a page can come back short, or
  empty, and still carry a `next_cursor`: keep paging until it is null. The
  cursor is bound to the node, the direction and the filters as sent, and
  refused under others; it binds the patterns, not the types they match, so a
  type registered mid-listing does not invalidate it.
- **A traversal returns edge payloads when asked.** `include_edge_payload:
  true` on `POST /graph/traverse` or `/graph/neighborhood` puts each edge's
  payload on its `EdgeRef`, read once per piece of the answer rather than
  once per edge, and counted against `response_max_bytes` like node payloads
  -- a walk that fits without them can be cut, with `truncated:
  response_bytes`, once they are carried. Without the flag `payload` is
  absent.
- **Edges can be read without the nodes.** `POST /graph/traverse:edges`
  (`traverse_edges` in process) takes a traversal's body and answers its edges
  alone; `POST /graph/edges:among` (`list_edges_among`) takes a set of node
  keys, at most `node_batch_max` (1 000 by default), and pages through the
  edges whose both endpoints are in it, at most `edges_among_max_page` (1 000
  by default) a page. A page that reaches `response_max_bytes` is short and
  carries a `next_cursor`: keep paging until it is null. Payloads come with
  `include_edge_payload: true`.
- **Nodes are read by a list of keys** with `POST /nodes:batchGet`
  (`get_nodes`), without adjacency: `missing` lists the keys no visible live
  node holds, and `unread` the keys to ask for again because the answer
  reached `response_max_bytes`.
- **`$select` narrows a listing's rows** (`payload.owner` picks one member; a
  name the row does not have is refused), and leaving `payload` out of it
  also leaves the payloads unread in the database. In process the rows are
  whole except for `payload`, which is `None` when not selected.
- **`$filter` and `$orderby` reach payload attributes the type declares** in
  its `index` trait (`payload/severity`). Equality on a string, boolean or
  date-time value is served by one GIN over the payload; equality on a number,
  every range comparison and ordering over a payload path are admitted and
  unindexed, which is a scan of the type's rows; `contains` is a `LIKE` and
  scans too. A page carries no total and there is no offset: the platform
  pages by cursor and refuses `$count` and `$skip` by design
  (`toolkit::api::odata`). The total is a call of its own: `GET
  /nodes:count` (`count_nodes` in process) takes the listing's
  `type_pattern` and `$filter` and answers how many rows all its pages hold,
  exactly up to `projection_count_max` (10 000 by default) and as that
  ceiling with `capped: true` past it -- the database counts at most one row
  past the ceiling and answers one number, so its cost is bounded by the
  ceiling, not by the tenant. It refuses `$orderby`,
  `$top`, `cursor` and `$select`. There is no offset in any form (#5108).
  A type that declares no `index` paths can be filtered by `node_key`, `name`,
  `created_at` and `updated_at` only, which is a scan of the tenant. The audit
  envelope's `updated_at` is when the gear last wrote the row, not when the
  object changed; an object's own time belongs in its payload.
- **A cursor continues the listing that minted it, and only with its query.**
  `next_cursor` carries the ordering and a fingerprint of the `$filter` and of
  the types its first page ran under; it does not carry `$top`. Send the next
  page as `cursor` **plus the same `type_pattern`, `$filter` and `$top`**
  (`$orderby` is refused next to a cursor, which already names it). A cursor
  replayed without its filter, with another one, or with one added is refused
  with `400`, and so is one replayed with a `type_pattern` that selects a
  different set of types -- both are part of which listing this is. Since the
  fingerprint is of the *selected* types, registering a type that the pattern
  matches invalidates the cursors in flight under it; start the listing
  again. The tenant is not part of it: a cursor is a position in key order,
  and presented under another tenant it continues that tenant's listing from
  the same key. Without `type_pattern` a payload ordering is refused, since the
  admitted paths come from the selected types. Without `$top` the page falls
  back to `projection_max_page`.
- **Readiness for a probe is the platform's `/readyz`**, which runs this gear's
  healthcheck and takes the pod out of traffic when a fatal component is
  unhealthy -- every row of the matrix but `embedding_space`: an embedding
  identity mismatch is reported as degraded and the pod stays in rotation for
  ingest, reads, traversal and lexical search, with the vector arm failing
  (`ComponentReadiness::fatal`); the gear's own
  `GET /graph-storage/v1/health/ready` is the detailed state
  document and answers `200` whatever the state, the same split the platform
  makes between `/readyz` and `/health`. Point a probe at the gateway's
  `/readyz`, not at the gear's route.
- **`/readyz` also waits for the tenant resolver**, which only offboarding
  asks. The gear declares it with `#[toolkit::consumes]`, so that a resolver in
  another process is reached at all; without one in this process the probe
  answers `503` until the service directory resolves `tenant-resolver`, and on
  a host without a directory it never turns ready. A host that has to serve
  without a resolver gives every gear that consumes it a fixed address, here
  `gears.graph-storage.clients.consumes.tenant-resolver.endpoint`, which is not
  probed; a tenant not offboarded yet cannot be until the resolver confirms
  its deletion.
- **Nodes and edges in one batch** commit or fail together
  (`fr-bulk-ingest`); an importer that writes nodes in one call and edges in
  another has, between the two, a graph with nodes and no edges.
- **Migrations are additive** from `v0.1.0`, so a database created by any tag
  upgrades in place. One shipped migration changed, on purpose: `m0002`, which
  created the SQL/PGQ property graph and could not run on PostgreSQL 19 GA,
  is a no-op, and `m0010` drops a graph an earlier tag created (#5267). Only a
  database from the vendored prototype needs to start empty.

## Known limitations

What the documents require and this iteration does not yet deliver, so a
reader is not left to discover it. Each is marked in the documents where it
bites ("Found while building the prototype").

**Deferred features** (the API and schema leave room; nothing is built): content
chunking and heavy-content offload; labels; change events; the admission layer
beyond per-request bounds (per-tenant and global concurrency, queues, reserved
connections, aggregate response bounds); deletion monotonicity across a
restore (the deletion ledger); the analytics topology role and metric annotation; the
index-activation lifecycle and per-path index DDL; the re-embedding lifecycle
that opens a new embedding epoch; the rest of `fr-observability` (search arm timings, frontier
sizes, acquire wait, a counter per admission limit); the retained
type-revision history; runtime plugin registration and selection (the built-in
store, engine and embedding provider are constructed directly, and no
independently developed implementation can reach the service yet; #4873).

**Narrower than documented** (built, with a stated gap):

- *Tenant offboarding has no deletion ledger.* A tenant the tenant resolver
  reports deleted is fenced and its rows are removed in the background
  (`POST`/`GET /graph-storage/v1/tenants/{tenant_id}/offboarding`), but the
  deletion generation is recorded and not checked, and a backup restored from
  before the offboarding brings the tenant back unnoticed. In-flight writes are
  refused at their commit rather than cancelled (DESIGN § Tenant Offboarding
  and Deletion Monotonicity).

- *Ordinary ingests do not take the shared scope lock the ingest protocol
  describes* — a scope replacement fences on a monotonic generation instead,
  which is the only serialization the secure ORM's surface allows. What
  protects an ordinary write from a concurrent replacement is that the
  replacement re-checks scope membership in the statement that removes a
  node, so a node an ingest has just moved out of the scope is not deleted.
  One residual remains: a new edge written to a node a replacement is
  removing at that moment can be lost (DESIGN § Concurrent Ingest Protocol). Producer
  identity *is* carried into the store: an idempotency receipt is keyed by
  `(tenant, producer, idempotency_key)`, and a scope records its owning
  producer and refuses a replacement submitted by anyone else. Source-namespace
  ownership (`fr-source-ownership`) *is* enforced.
- *Traversal takes explicit seed keys only*, not search hits. Retention under
  a neighborhood budget *is* degree-ordered, and a traversal *does* echo the
  seeds it admitted.
- *Traversal has one hop backend*, the two-query hop. A single-statement CTE
  hop paid off on the development stand only at a database round trip of 2 ms
  or more, and is not shipped.
- *Four specified tables are not created*: `chunk`, `label`, `label_assignment`
  and `ingest_audit` (chunking, labels and the audit record are deferred).
- *Hybrid search fails, rather than degrading to its lexical arm,* when the
  embedding provider is unavailable; lexical hits carry no snippets.
- *A re-validating or migrating type update is a claim about the rows it
  read.* The scan and a concurrent ingest of the same type are separate
  transactions at the server's default isolation, and the platform offers no
  lock or isolation level to fence them (#4871): a row committed after the
  scan passed its position was validated against the schema in force when it
  was written, not by the update. Evolve a type with its ingest quiesced, as
  for any schema migration (ADR-0006 § 3); the fence is a follow-up (#5012).
- *Compound reads on the built-in store are not one snapshot* (the platform
  offers no caller-held transaction), and the service opens a snapshot for
  traversal only. Search and projection responses still report the revision
  they observed.
- *The traversal edge-scan budget is per hop*, not per walk: a walk can scan
  the per-hop ceiling at every depth. A hop that reaches it does say so
  (`EdgeScanCap`), and the ceiling covers the whole hop -- a neighbourhood
  asking for degree-ordered retention reads its degrees out of what the
  incidence scan left, rather than out of a second allowance of the same size.
- *Every error names the node resource*, including the ones the type surface
  raises: `DomainError` does not carry which resource it is about, and one
  conversion serves every operation. A consumer switching on `resource_type`
  cannot tell a rejected type registration from a rejected ingest.
- *Reason codes for `not_found`, `unimplemented`, `deadline_exceeded`,
  `cancelled`, `unavailable`, `data_loss` and `unknown` are not on the wire*:
  the platform's builders for those categories carry no reason slot.
- *The in-process `GraphStorageClientV1` is narrower than REST*: no edge read
  and no source-namespace operations. Registration takes the REST options
  through `register_types_with` (`on_existing`, `revalidate`, `dry_run`,
  migrations), so a compatibility dry run is that call with `dry_run` set.
  The rest comes with the contract migration (#5021).
- *Readiness does not state the active provider identity and dimension*, and
  five matrix rows report `not_implemented`.
- *The `source_epoch` is minted once and never rotates*; the snapshot-identity
  contract holds for idempotency receipts only.
- *Idempotency receipts never expire*: `idempotency_retention_days` is
  validated and read by nothing, because an expiry needs a protocol before a
  cleanup (a deleted receipt makes a late retry look new; #4874).
- *Endpoint-constraint validation runs inside the ingest transaction but not
  under row locks* — the platform's secure ORM exposes no locking surface.
- *Re-ingesting a tombstoned edge revives it* rather than refusing, so a
  delete is undone by the next batch that names the same edge. Deleting an
  already-tombstoned row settles as a no-op; only a row that never existed is
  `404`.
- *Base-ontology schemas are published once per tenant and have no update
  path*: an edit to a base schema does not reach a database that already
  published it.
- *The PostgreSQL lane runs on 18 only*: `pgvector/pgvector:0.8.7-pg18`.
  PostgreSQL 16, the documented baseline, has no lane, and the platform's
  `postgres_graph()` pin carries no pgvector (#4666).
- *Vector search needs two session parameters the gear cannot set for itself.*
  HNSW is an approximate index and pgvector applies filters **after** the
  approximate scan, while every query this gear issues carries a tenant scope,
  a `deleted_at` predicate, an embedding epoch and optionally a type set. At
  the default `hnsw.ef_search` of 40 a filter admitting a tenth of the rows
  leaves about four candidates, so a small tenant sharing an index with a large
  one can get an empty page while its own matching vectors are in the table --
  and an empty page is indistinguishable from an empty graph. A deployment
  serving vector search must therefore set, in its database configuration:

  ```yaml
  params:
    hnsw.iterative_scan: relaxed_order   # `strict_order` if exact ordering matters
    hnsw.ef_search: "200"                # tune against measured selectivity
  ```

  toolkit-db forwards unrecognized `params` keys to `PostgreSQL` as runtime
  parameters, which is the only route available: `DBRunner` exposes no
  statement surface, so the gear cannot issue `SET LOCAL` per query
  (gears-rust #4871) — and per query is the granularity this actually wants,
  since an unfiltered search should not pay for iterative scanning.
  `a_filtered_vector_search_under_returns_without_iterative_scan` demonstrates
  the collapse and the fix against a live server.
- *The `remote` embedding provider has no per-tenant egress policy in front of
  it.* ADR-0004 requires one; it is not implemented. The provider sends every
  tenant's node and query text to the one configured endpoint, and builds its
  own HTTP client rather than going through the `oagw` gear, so that gear's
  centralized egress policy, credential injection from `credstore`, rate
  limiting and audit trail are not in this path. Tracked as
  [#4877](https://github.com/constructorfabric/gears-rust/issues/4877);
  `mini-chat`'s OpenAI provider routes through `ServiceGatewayClientV1` and is
  the reference for the fix.

  **This limitation is reachable only by a deployment that opts in.** `remote`
  is a Cargo feature that is off by default: a binary built without
  `--features remote` does not link the plugin at all, and naming `remote` in
  such a build fails at boot with a message saying so rather than falling back
  to another provider. A deployment built with `onnx` alone therefore has no
  external embedding egress path, and #4877 neither applies to it nor blocks
  it. Shipping `onnx`-only is the supported way to run this gear before #4877
  lands.
- *A migration cannot rebuild the vector index without blocking the `node`
  table.* The platform's migration runner wraps every migration in a
  transaction and ignores `use_transaction()`, and `PostgreSQL` refuses
  `CREATE INDEX CONCURRENTLY` inside one, so an index change can only be
  written the way m0003 writes it: `DROP INDEX` and `CREATE INDEX` in one
  transaction. That holds an `ACCESS EXCLUSIVE` lock on `node` from the drop
  until the commit, so reads and writes both wait for the whole HNSW build (a
  `CREATE INDEX` alone would hold a `SHARE` lock, which still blocks writes).
  m0003 itself costs nothing: every migration of this gear ships in the same
  release, so it runs on an empty table at first install. A later migration
  that changes the index on a populated table needs a maintenance window, or
  has to be run as an operator step outside the runner, until the runner can
  run a migration outside a transaction
  ([#5011](https://github.com/constructorfabric/gears-rust/issues/5011)).
