# Feature: Record Persistence & Lifecycle

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
  - [1.5 Out of Scope](#15-out-of-scope)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Create Single Usage Record (with Dedup)](#create-single-usage-record-with-dedup)
  - [Create Batch of Usage Records](#create-batch-of-usage-records)
  - [Get Usage Record](#get-usage-record)
  - [Deactivate Usage Record (Cascade)](#deactivate-usage-record-cascade)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Ingest with Dedup and Referential Integrity Check](#ingest-with-dedup-and-referential-integrity-check)
  - [Batch Resolution in Three Statements](#batch-resolution-in-three-statements)
  - [Versioned-Marker Deactivation Cascade](#versioned-marker-deactivation-cascade)
- [4. States (CDSL)](#4-states-cdsl)
  - [Usage Record Lifecycle](#usage-record-lifecycle)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Implement create_usage_record with dedup and referential integrity](#implement-create_usage_record-with-dedup-and-referential-integrity)
  - [Implement create_usage_records (batch)](#implement-create_usage_records-batch)
  - [Implement get_usage_record](#implement-get_usage_record)
  - [Implement deactivate_usage_record cascade](#implement-deactivate_usage_record-cascade)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Non-Applicable Concerns](#7-non-applicable-concerns)

<!-- /toc -->

- [x] `p1` - **ID**: `cpt-cf-uc-ch-plugin-featstatus-record-persistence-implemented`

<!-- reference to DECOMPOSITION entry -->

- [x] `p1` - `cpt-cf-uc-ch-plugin-feature-record-persistence`

## 1. Feature Context

### 1.1 Overview

Provide the backend write plane over `usage_records`. Inserts (single and batch) are an unsynchronised read-before-insert dedup check followed by an `INSERT`; racing duplicates are caught by the engine's `insert_deduplication_token` window, with `ReplacingMergeTree(version)` convergence as the backstop. Deactivation composes a single multi-row `INSERT` of versioned marker rows, atomically flipping the target and its depth-1 active compensations.

### 1.2 Purpose

Record Persistence owns the full lifecycle write path: referential-integrity check (create side), dedup resolution, compensation persistence, and depth-1 deactivation cascade — all without any ACID transaction. Every status transition is a new versioned row; no `UPDATE` or `ALTER TABLE ... DELETE` is ever issued on the request path.

**Requirements**: `cpt-cf-uc-ch-plugin-fr-idempotent-dedup`, `cpt-cf-uc-ch-plugin-fr-deactivation`, `cpt-cf-uc-ch-plugin-nfr-ingestion-throughput`, `cpt-cf-uc-ch-plugin-fr-referential-integrity` (create-side half)

**Constraints**: `cpt-cf-uc-ch-plugin-constraint-dedup-race-window`, `cpt-cf-uc-ch-plugin-constraint-no-in-place-update`, `cpt-cf-uc-ch-plugin-constraint-no-transactions`

### 1.3 Actors

| Actor | Role in Feature |
| --- | --- |
| `cpt-cf-uc-ch-plugin-actor-plugin-host` | Dispatches `create_usage_record`, `create_usage_records`, `get_usage_record`, and `deactivate_usage_record` through the SPI. |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) — §5 (Typed Error Classification, Idempotent Deduplication FR)
- **Design**: [DESIGN.md](../DESIGN.md) — §3.5 (External Dependencies), §3.6 (Ingest/Batch/Deactivation sequences), §3.7 (usage_records table), §3.8 (Consistency & Concurrency)
- **Decomposition**: `cpt-cf-uc-ch-plugin-feature-record-persistence`
- **Depends on**: `cpt-cf-uc-ch-plugin-feature-foundation`
- **Sequences**: `cpt-cf-uc-ch-plugin-seq-ingest-dedup`, `cpt-cf-uc-ch-plugin-seq-ingest-batch`, `cpt-cf-uc-ch-plugin-seq-deactivate-cascade`
- **DB Table**: `cpt-cf-uc-ch-plugin-dbtable-usage-records`
- **Component**: `cpt-cf-uc-ch-plugin-component-record-store`

### 1.5 Out of Scope

- Schema DDL (`usage_records` table, `TTL` clause) — created by Feature 1 (`cpt-cf-uc-ch-plugin-feature-foundation`); this feature is the row-writer.
- Aggregation, keyset list, and pushed-down `GROUP BY` execution — Feature 3 (`cpt-cf-uc-ch-plugin-feature-query-aggregation`).
- Usage-type create / get / list / delete — Feature 4 (`cpt-cf-uc-ch-plugin-feature-usage-type-catalog`). The relationship runs both ways: this feature's insert-time catalog check has no ordering guarantee against that feature's delete, and that delete relies on this check to bound the window its own sweep cannot cover.
- `TTL` expiry of stored rows — Feature 5 (`cpt-cf-uc-ch-plugin-feature-retention`).

## 2. Actor Flows (CDSL)

### Create Single Usage Record (with Dedup)

- [ ] `p1` - **ID**: `cpt-cf-uc-ch-plugin-flow-record-persistence-create-single`

**Actor**: `cpt-cf-uc-ch-plugin-actor-plugin-host`

**Success Scenarios**:

- New record: dedup check finds no row, `INSERT` succeeds, new record returned.
- Duplicate (idempotent absorb): dedup check finds a row with identical canonical fields — silent absorb, stored record returned.

**Error Scenarios**:

- Usage type absent → return `UsageTypeNotFound`. Absent covers "never created" and "removed by `delete_usage_type`" alike (Feature 4); this check is what makes a deleted type unusable for new records.
- Duplicate with differing canonical fields → return `IdempotencyConflict`.
- ClickHouse error during check or insert → classify and return the error.

**Steps**:

1. [ ] - `p1` - Compute the deterministic record `id` (`derive_usage_record_id`, `../../../../usage-collector-sdk/src/id.rs`, 4-tuple: `tenant_id`, `gts_id`, `idempotency_key`, `created_at`) - `inst-ch-rec-create-1`
2. [ ] - `p1` - Plugin-owned referential-integrity check: `SELECT gts_id FROM usage_type_catalog WHERE gts_id = ? LIMIT 1` (existence is version-invariant, so no resolution is needed) — absent → **RETURN** `UsageTypeNotFound` - `inst-ch-rec-create-3`
3. [ ] - `p1` - Dedup point-lookup: `SELECT ... FROM usage_records WHERE tenant_id=? AND gts_id=? AND created_at=? AND idempotency_key=? ORDER BY id ASC, version DESC LIMIT 1 BY id` - `inst-ch-rec-create-4`
4. [ ] - `p1` - **IF** not found — proceed to insert - `inst-ch-rec-create-5`
   1. [ ] - `p1` - `INSERT` one row with `status='active'`, `version=<monotonic epoch_μs>`, carrying `insert_deduplication_token = UUIDv5(record namespace, id)` so a racing identical insert is dropped by the engine where it honours the token (synchronous inserts; asynchronous ones on `Replicated*` engines) — a safeguard, since every read resolves a stored twin to the highest version anyway - `inst-ch-rec-create-5b`
   2. [ ] - `p1` - **RETURN** the new record - `inst-ch-rec-create-5c`
5. [ ] - `p1` - **IF** found, canonical fields equal — silent absorb: **RETURN** the stored record - `inst-ch-rec-create-6`
6. [ ] - `p1` - **IF** found, canonical fields differ — **RETURN** `IdempotencyConflict` - `inst-ch-rec-create-7`

### Create Batch of Usage Records

- [ ] `p1` - **ID**: `cpt-cf-uc-ch-plugin-flow-record-persistence-create-batch`

**Actor**: `cpt-cf-uc-ch-plugin-actor-plugin-host`

**Success Scenarios**:

- All records inserted/absorbed through exactly three statements, however many usage types the batch spans: one catalog existence query, one dedup pre-read, one multi-row `INSERT`; per-record outcomes returned in input order.

**Error Scenarios**:

- A failed catalog read decides nothing for anyone, so every slot carries it. A failed dedup read fails only the slots that passed the catalog check. A failed `INSERT` fails only the slots backed by a composed row, so outcomes already decided from storage are kept.

**Steps**:

1. [ ] - `p1` - Collect the batch's distinct `gts_id`s into a sorted set, so the placeholder and bind sequences of step 2 are deterministic rather than hash-map-iteration dependent - `inst-ch-rec-batch-1`
2. [ ] - `p1` - One catalog existence query over that set: `SELECT gts_id FROM usage_type_catalog WHERE gts_id IN (?, …)`. Every record whose `gts_id` is absent from the result gets `UsageTypeNotFound` in its own slot; a failure of the read itself is written to every slot - `inst-ch-rec-batch-2`
3. [ ] - `p1` - One batched dedup pre-read over every record that passed step 2: `SELECT ... WHERE (gts_id, tenant_id, created_at, idempotency_key) IN (...) ORDER BY version DESC LIMIT 1 BY gts_id, tenant_id, created_at, id` - `inst-ch-rec-batch-3`
4. [ ] - `p1` - Compute each passed record's dedup outcome (new / absorb / conflict) in input order, versioning each composed row `current_merge_version() + <rows composed so far>` so the batch's versions are distinct and increasing. Within-batch dedup is global to the batch: the canonical dedup tuple keys the composition map, so two records sharing a tuple collide here and the second is a conflict - `inst-ch-rec-batch-4`
5. [ ] - `p1` - One multi-row `INSERT` of the composed rows — a no-op when nothing was composed — carrying `insert_deduplication_token = UUIDv5(record namespace, sorted row ids)` so an identical racing batch is dropped by the engine. Sent through the async-insert buffer when `async_insert` is on, like the single-row write: a flushed block commits one part per partition per shard, the same visibility unit a synchronous statement has - `inst-ch-rec-batch-5`
6. [ ] - `p1` - On `INSERT` failure, write the error into exactly the slots backed by a composed row; slots absorbed from storage keep the outcome step 4 decided - `inst-ch-rec-batch-6`
7. [ ] - `p1` - **RETURN** per-record outcome vector aligned to input order (an insert failure is reported per affected slot, not as a top-level error) - `inst-ch-rec-batch-7`

### Get Usage Record

- [ ] `p1` - **ID**: `cpt-cf-uc-ch-plugin-flow-record-persistence-get`

**Actor**: `cpt-cf-uc-ch-plugin-actor-plugin-host`

**Steps**:

1. [ ] - `p1` - `SELECT ... FROM usage_records WHERE id = ? ORDER BY version DESC LIMIT 1 BY gts_id, tenant_id, created_at, id` - `inst-ch-rec-get-1`
2. [ ] - `p1` - **IF** not found — **RETURN** `UsageRecordNotFound` - `inst-ch-rec-get-2`
3. [ ] - `p1` - **RETURN** the found record - `inst-ch-rec-get-3`

### Deactivate Usage Record (Cascade)

- [ ] `p1` - **ID**: `cpt-cf-uc-ch-plugin-flow-record-persistence-deactivate`

**Actor**: `cpt-cf-uc-ch-plugin-actor-plugin-host`

**Success Scenarios**:

- Target and all depth-1 active compensations are flipped to `inactive` atomically in a single `INSERT`.

**Error Scenarios**:

- Target not found → `UsageRecordNotFound`.
- Target already inactive → `UsageRecordAlreadyInactive`.

**Steps**:

1. [ ] - `p1` - `SELECT ... FROM (SELECT ... WHERE id=? OR corrects_id=? ORDER BY version DESC LIMIT 1 BY gts_id, tenant_id, created_at, id) WHERE id=? OR (corrects_id=? AND status='active')` — resolve target status and depth-1 active compensations in one read; the `status` half of the predicate has to sit above the resolution step - `inst-ch-rec-deact-1`
2. [ ] - `p1` - **IF** target not found → **RETURN** `UsageRecordNotFound` - `inst-ch-rec-deact-2`
3. [ ] - `p1` - **IF** target already `inactive` → **RETURN** `UsageRecordAlreadyInactive` - `inst-ch-rec-deact-3`
4. [ ] - `p1` - Compose one versioned marker row per affected `id` (target + compensations), each with `status='inactive'` and `version` strictly greater than the superseded row - `inst-ch-rec-deact-4`
5. [ ] - `p1` - Issue one multi-row `INSERT` for all marker rows (atomic single part write), carrying `insert_deduplication_token = UUIDv5(marker namespace, sorted marker ids)` — the marker namespace is what keeps the engine from dropping the cascade as a retry of the create that wrote the same ids - `inst-ch-rec-deact-5`
6. [ ] - `p1` - **RETURN** success - `inst-ch-rec-deact-6`

## 3. Processes / Business Logic (CDSL)

### Ingest with Dedup and Referential Integrity Check

- [ ] `p2` - **ID**: `cpt-cf-uc-ch-plugin-algo-record-persistence-ingest-dedup`

The create-side referential-integrity half of `cpt-cf-uc-ch-plugin-fr-referential-integrity`: a catalog-existence check immediately before the dedup check and `INSERT`. The check and the `INSERT` are **not** ordered against a concurrent `delete_usage_type` for the same `gts_id` (DESIGN.md §3.8). The reference plugin's native `FOREIGN KEY … ON DELETE RESTRICT` admits no such window; this plugin narrows it instead of closing it: the delete side (Feature 4) sweeps the records that land inside its own probe→delete window, and the residual — a check that passed before the delete followed by an `INSERT` that commits after the sweep — is accepted and documented in PRD.md §5.

This check is nonetheless what *bounds* that window rather than leaving it open-ended: from the moment the delete has removed the catalog row, every subsequent insert for the `gts_id` is refused here. The `ReplacingMergeTree(version)` convergence backstop is a defense-in-depth layer for duplicate creates, not a referential-integrity mechanism.

### Batch Resolution in Three Statements

- [ ] `p2` - **ID**: `cpt-cf-uc-ch-plugin-algo-record-persistence-batch-partition`

The batch MUST be resolved with exactly three ClickHouse statements — one catalog existence query over the distinct `gts_id`s, one dedup pre-read over the records that passed it, one multi-row `INSERT` of the composed rows — regardless of how many usage types it spans. There is no per-`gts_id` fan-out: three statements is strictly fewer round-trips than one pipeline per distinct type. Within-batch dedup stays correct because the composition map is keyed on the canonical dedup tuple, which is global to the batch. Failure granularity is per slot: a failed catalog read fails every slot, a failed dedup read fails the slots that passed the catalog check, and a failed `INSERT` fails only the slots backed by a composed row.

### Versioned-Marker Deactivation Cascade

- [ ] `p2` - **ID**: `cpt-cf-uc-ch-plugin-algo-record-persistence-deactivation-cascade`

Every `usage_records` status transition is a new versioned row — never an `UPDATE` or `ALTER TABLE ... DELETE`. The deactivation cascade composes one marker row per affected `id` (target + depth-1 active compensations), each with a `version` strictly greater than the row it supersedes, and issues them as a single multi-row `INSERT`. A version-resolving reader observes either the pre-cascade state or the fully-flipped state — never a partial cascade. There is no late-compensation race: per the gateway's caller-side rule, a compensation whose target is not active is rejected before the plugin is called (`verify_l1_corrects_id`, `../../../../usage-collector/src/domain/validation.rs`).

## 4. States (CDSL)

### Usage Record Lifecycle

- [ ] `p1` - **ID**: `cpt-cf-uc-ch-plugin-state-record-status`

| State | Description |
| --- | --- |
| `active` | Record is in scope for all reads, aggregations, and list queries. |
| `inactive` | Record has been deactivated; it is excluded from `status='active'` filter reads. It remains in storage until the TTL clause expires the row (Feature 5). |

**Transition**: `active → inactive` via `deactivate_usage_record`. Status is carried as a versioned column on the row; read-time resolution yields the highest-version row per sort key. `status` is therefore the one column a predicate may not be applied below the resolution step.

## 5. Definitions of Done

### Implement create_usage_record with dedup and referential integrity

- [x] `p1` - **ID**: `cpt-cf-uc-ch-plugin-dod-record-persistence-create-single`

The system **MUST** implement `create_usage_record` as: refuse, before any statement, a `value` that is not exactly representable in the `Decimal128(9)` column (non-zero digits beyond the ninth fractional place; never rounded, trailing zeros beyond scale 9 accepted), then run the catalog-existence check, run the dedup lookup on the canonical `(tenant_id, gts_id, created_at, idempotency_key)` tuple against `usage_records` (emitted in sorting-key order, `gts_id` first), and on a new record issue one `INSERT` with `status='active'` and a monotonic `version`, carrying an `insert_deduplication_token`. On absorb, return the stored record without inserting. On conflict, return `IdempotencyConflict`. The three statements are independent and are not ordered against a concurrent create for the same dedup key; the resulting window is stated in DESIGN.md §3.6.

The dedup lookup **MUST** run unless the `dedup_lookup` config field is `false`. That setting is a production option that trades the usage-collector idempotency contract for ingest throughput: idempotency becomes eventual, with duplicates resolved by version at read time and collapsed at merge. With it, `create_usage_record` inserts without reading `usage_records`: it never absorbs or returns `IdempotencyConflict`, and the new row's higher `version` replaces whatever the sort key held, including a deactivated record.

**Implements**: `cpt-cf-uc-ch-plugin-algo-record-persistence-ingest-dedup`, `cpt-cf-uc-ch-plugin-flow-record-persistence-create-single`

**Sequences**: `cpt-cf-uc-ch-plugin-seq-ingest-dedup`

**Touches**:

- Component: `cpt-cf-uc-ch-plugin-component-record-store`
- DB Table: `cpt-cf-uc-ch-plugin-dbtable-usage-records`, `cpt-cf-uc-ch-plugin-dbtable-usage-type-catalog`

### Implement create_usage_records (batch)

- [x] `p1` - **ID**: `cpt-cf-uc-ch-plugin-dod-record-persistence-create-batch`

The system **MUST** implement `create_usage_records` with exactly three ClickHouse statements however many usage types the batch spans, preceded by a local value check that decides, in its own slot and without I/O, every record whose `value` is not exactly representable in `Decimal128(9)` (never rounded): one catalog existence query over the distinct `gts_id`s of the records that passed it, one batched dedup pre-read over the records that passed it, and one multi-row `INSERT` of the composed rows (a no-op when nothing was composed), carrying an `insert_deduplication_token` derived from the sorted row ids and always synchronous. Per-record outcomes **MUST** be returned in input order. A failed catalog read **MUST** be reported in every slot that passed the value check, a failed dedup read only in the slots that passed the catalog check, and a failed `INSERT` only in the slots backed by a composed row. With `dedup_lookup = false` the batched pre-read is skipped and composition treats every record as new, except that records sharing a dedup tuple within the batch are still absorbed or reported as conflicts against each other.

**Implements**: `cpt-cf-uc-ch-plugin-algo-record-persistence-batch-partition`, `cpt-cf-uc-ch-plugin-flow-record-persistence-create-batch`

**Sequences**: `cpt-cf-uc-ch-plugin-seq-ingest-batch`

**Touches**:

- Component: `cpt-cf-uc-ch-plugin-component-record-store`

### Use server-side asynchronous inserts for usage_records

- [ ] `p2` - **ID**: `cpt-cf-uc-ch-plugin-dod-record-persistence-async-insert`

The system **MUST** send every **record-create** `usage_records` `INSERT` — single-row and batch — with `async_insert = 1` and `wait_for_async_insert = 1` when the `async_insert` config field is enabled (the default), applied per statement rather than on the shared client so no read path is affected, on a single node and on a cluster alike. This is what stops the one-`INSERT`-per-request write path forming a part per request. On a cluster the flush inserts the buffered block into the `Distributed` table with the statement's own settings (`distributed_foreground_insert = 1`, `insert_quorum`), so the acknowledgement waits for the flush and the foreground shard delivery.

`wait_for_async_insert` **MUST NOT** be configurable or set to `0`: both the durability acknowledgement and `create_usage_record`'s dependence on its own dedup pre-read observing a prior insert rest on it.

Deactivation-marker `INSERT`s and all `usage_type_catalog` writes **MUST** remain synchronous regardless of the config value, with `async_insert = 0` sent explicitly, because the cascade depends on one statement's markers committing together (per partition) and the server-side buffer does not guarantee that.

Startup validation **MUST** reject a `request_timeout_secs` too small to absorb the server-side buffer-flush wait while `async_insert` is enabled.

Every `usage_records` `INSERT` — single, batch, or marker — **MUST** carry an `insert_deduplication_token` (`record_store::insert_dedup_token`: UUIDv5 of the sorted, deduplicated row ids under a per-insert-kind namespace), and asynchronous inserts **MUST** also carry `async_insert_deduplicate = 1`. The table **MUST** keep `non_replicated_deduplication_window = 10000`, retrofitted onto pre-existing tables by the migration step `m0002_insert_dedup_window` (`ensure_insert_dedup_window`). The documented consequence: where the engine honours the token (a synchronous insert; an asynchronous one into a `Replicated*` table) a racing identical write is dropped (first-writer-wins); otherwise both rows are stored and every read resolves them to the highest version — the token is a safeguard against write amplification, not a read-correctness dependency.

**Implements**: `cpt-cf-uc-ch-plugin-flow-record-persistence-create-single`

**Sequences**: `cpt-cf-uc-ch-plugin-seq-ingest-dedup`

**Touches**:

- Component: `cpt-cf-uc-ch-plugin-component-record-store`
- DB Table: `cpt-cf-uc-ch-plugin-dbtable-usage-records`

### Implement get_usage_record

- [x] `p1` - **ID**: `cpt-cf-uc-ch-plugin-dod-record-persistence-get`

The system **MUST** implement `get_usage_record` as a version-resolved point read by `id`; absent → `UsageRecordNotFound`.

**Implements**: `cpt-cf-uc-ch-plugin-flow-record-persistence-get`

**Touches**: Component: `cpt-cf-uc-ch-plugin-component-record-store`

### Implement deactivate_usage_record cascade

- [x] `p1` - **ID**: `cpt-cf-uc-ch-plugin-dod-record-persistence-deactivate`

The system **MUST** implement `deactivate_usage_record` as: one version-resolved read to resolve the target's current status plus all depth-1 active compensations, with the `status = 'active'` predicate applied above the resolution step, then one multi-row `INSERT` of versioned marker rows with `status='inactive'`. Target not found → `UsageRecordNotFound`; target already `inactive` → `UsageRecordAlreadyInactive`.

**Implements**: `cpt-cf-uc-ch-plugin-algo-record-persistence-deactivation-cascade`, `cpt-cf-uc-ch-plugin-flow-record-persistence-deactivate`

**Sequences**: `cpt-cf-uc-ch-plugin-seq-deactivate-cascade`

**Touches**: Component: `cpt-cf-uc-ch-plugin-component-record-store`

## 6. Acceptance Criteria

- [ ] Record-create `usage_records` `INSERT`s — single-row and batch — carry `async_insert = 1` and `wait_for_async_insert = 1` (verifiable in `system.query_log`), while deactivation-marker `INSERT`s and every `usage_type_catalog` write carry an explicit `async_insert = 0`. Every `usage_records` `INSERT` carries a UUID `insert_deduplication_token`; on a synchronous store two racing identical single creates, or two racing identical batches, store exactly one physical row per id, and a deactivation marker is stored next to the row it supersedes rather than deduplicated against it. An exact create retry is still absorbed rather than inserting a second row, which is what proves the acknowledgement implies queryability.
- [x] The catalog-existence check is `SELECT gts_id FROM usage_type_catalog WHERE gts_id = ? LIMIT 1`; an absent type returns `UsageTypeNotFound`, including a type that `delete_usage_type` previously removed.
- [x] The dedup lookup keys on the canonical `(tenant_id, gts_id, created_at, idempotency_key)` tuple — emitted in sorting-key order (`gts_id` first) so it leads with the three-column sort-key prefix, never on `id` — and resolves versions per `id` (`ORDER BY id ASC, version DESC LIMIT 1 BY id`).
- [x] An identical re-submission (same canonical fields) is absorbed silently; a re-submission with differing canonical fields returns `IdempotencyConflict`.
- [x] `create_usage_records` issues exactly three statements however many usage types the batch spans — one catalog existence query, one dedup pre-read, one multi-row `INSERT` — with per-record outcomes in input order.
- [x] A failed `INSERT` is reported only in the slots backed by a composed row; slots absorbed from storage keep the outcome the dedup pre-read decided.
- [x] `deactivate_usage_record` flips the target and all depth-1 active compensations in a single multi-row `INSERT`; no partial cascade is observable by a version-resolving reader.
- [x] `deactivate_usage_record` returns `UsageRecordNotFound` when the target does not exist and `UsageRecordAlreadyInactive` when it is already inactive.
- [x] No `UPDATE` or `ALTER TABLE ... DELETE` statement is issued on any request-path code path.

## 7. Non-Applicable Concerns

- **Security — Authentication & Authorization**: Not applicable — enforcement is upstream in the gear core; every SPI call arrives already authorized (`cpt-cf-uc-ch-plugin-principle-pure-persistence`).
- **Security — Audit Trail**: Not applicable — the plugin performs no auditable user actions.
- **Data Privacy / Compliance**: Not applicable — opaque identifiers and metadata passed through verbatim.
- **Usability (UX)**: Not applicable — no user interface.
- **Observability (OPS-FDESIGN-001)**: Insert-duration histograms, batch-row-count histogram, and dedup-outcome counters are allocated to Feature 6 (`cpt-cf-uc-ch-plugin-feature-observability`); this feature provides the write-path hot path they instrument.
- **Retention / TTL**: Not applicable here — TTL clause ownership and its runtime expiry behavior belong to Feature 5 (`cpt-cf-uc-ch-plugin-feature-retention`).
