<!-- Created: 2026-08-26 by Constructor Tech -->

# Feature: Bulk Quota CRUD

- [ ] `p2` - **ID**: `cpt-cf-quota-enforcement-featstatus-bulk-quota-crud-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p2` - `cpt-cf-quota-enforcement-feature-bulk-quota-crud`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Bulk Create Quotas](#bulk-create-quotas)
  - [Bulk Update Quotas](#bulk-update-quotas)
  - [Bulk Deactivate Quotas](#bulk-deactivate-quotas)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Bulk Envelope Execution](#bulk-envelope-execution)
- [4. States (CDSL)](#4-states-cdsl)
  - [Bulk Envelope State Machine](#bulk-envelope-state-machine)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Bulk Endpoints and Envelope Validation](#bulk-endpoints-and-envelope-validation)
  - [All-or-Nothing Envelope Atomicity and Replay](#all-or-nothing-envelope-atomicity-and-replay)
  - [Bulk Deactivation Lease Resolution](#bulk-deactivation-lease-resolution)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Additional Context (optional)](#7-additional-context-optional)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Implements the three transactional bulk Quota endpoints (`bulk_create_quotas`, `bulk_update_quotas`,
`bulk_deactivate_quotas`) as envelope wrappers over the single-item Quota CRUD semantics owned by the quota-lifecycle
feature: envelope idempotency, all-or-nothing application, the operator-configurable maximum batch size with
`BULK_TOO_LARGE` enforcement, and per-item failure attribution by index and reason.

### 1.2 Purpose

Quota Manager workflows materialize multiple Quotas from a single logical event (license-pack provisioning, plan
migration, redistribution batches, tenant offboarding). With only per-Quota CRUD, those workflows must compose
individual calls and carry their own compensation logic for partial failures (PRD §5.2 rationale). This feature pushes
the transactional atomicity into Quota Enforcement: the entire batch either commits or rolls back, and a failure names
the offending item(s) by index and reason so the caller retries with corrections. Per DECOMPOSITION §2.13 this feature
extends `QuotaManagementService` (owned by the quota-lifecycle feature) through the same contract; the per-item
create, update, and deactivate semantics, including the deactivation lease cascade, are consumed unchanged and never
re-specified here.

**Scope**: the three bulk endpoints with envelope idempotency keys and `BULK_TOO_LARGE` enforcement (default maximum
50 items per batch, operator-configurable); all-or-nothing application in a single storage transaction; per-item
failure attribution; atomic lease resolution across every Quota deactivated in a batch, with the entire batch's
lease-resolution events emitted atomically with the deactivation transaction.

**Out of scope**: any partial-success mode (all-or-nothing is the contract, per DECOMPOSITION §2.10); the single-item
CRUD semantics, validation chain, and deactivation cascade (the quota-lifecycle feature, consumed unchanged); the
lease state machine and lease operations (the lease-operations feature; this document only relies on the recorded
`ResolvedByDeactivation` transition); notification dispatch (the notifications feature; this feature only enqueues
events in the same transaction as its state mutation, invariant I11); the idempotency replay mechanism (established by
the consumption-operations feature and consumed here unchanged).

**Requirements**: `cpt-cf-quota-enforcement-fr-bulk-quota-crud`

**Principles**: none of its own; the feature extends the quota-lifecycle semantics unchanged (per DECOMPOSITION
§2.10).

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-quota-enforcement-actor-quota-manager` | Submits bulk create, update, and deactivate envelopes for materialization flows, with an envelope idempotency key per operation |
| `cpt-cf-quota-enforcement-actor-platform-operator` | Uses the same endpoints for operator-driven batch changes and configures the maximum batch size |
| `cpt-cf-quota-enforcement-actor-storage-backend` | Serializes the envelope transaction and provides the all-or-nothing commit or rollback across every item |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) (§5.2 Bulk Quota CRUD, §5.8 idempotency, §3.4 trust boundary)
- **Design**: [DESIGN.md](../DESIGN.md) (`QuotaManagementService`, §3.3 error model with `DomainError::BulkTooLarge`,
  the REST inventory deferral note for the P2 bulk endpoints, and the §4.3 future-considerations table entry for
  Bulk Quota CRUD)
- **Decomposition**: [DECOMPOSITION.md](../DECOMPOSITION.md) (§2.10)
- **ADR**: [ADR-0002 Acquisition ordering](../ADR/0002-cpt-cf-quota-enforcement-adr-acquisition-ordering.md)
  (`cpt-cf-quota-enforcement-adr-acquisition-ordering`; the ordering applies uniformly to every mutation primitive)
- **Dependencies**: `cpt-cf-quota-enforcement-feature-quota-lifecycle` (the single-item CRUD semantics, validation
  chain, and deactivation cascade this feature wraps), `cpt-cf-quota-enforcement-feature-lease-operations` (the lease
  state machine whose `ResolvedByDeactivation` transition the bulk deactivation drives at batch scale), plus
  transitively `cpt-cf-quota-enforcement-feature-consumption-operations` (the idempotency replay mechanism),
  `cpt-cf-quota-enforcement-feature-projection-contracts`, `cpt-cf-quota-enforcement-feature-resolution-policy-engine`
  (the Engine, which is the `QuotaResolutionEngineV1` plugin that a Quota Resolution Policy names; the Engine of the
  Policy that is active for a Quota's metric checks the Quota's metadata on a write), and
  `cpt-cf-quota-enforcement-feature-foundation`

## 2. Actor Flows (CDSL)

**Use cases**: `cpt-cf-quota-enforcement-usecase-create-quota` (the bulk endpoints wrap the same lifecycle use case at
batch scale; no dedicated bulk use case exists in the PRD)

### Bulk Create Quotas

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-flow-bulk-create`

No dedicated sequence exists: per DECOMPOSITION §2.10 the bulk endpoints follow the single-item sequences
(`cpt-cf-quota-enforcement-seq-quota-create`) with an envelope wrapper.

**Actor**: `cpt-cf-quota-enforcement-actor-quota-manager` (and
`cpt-cf-quota-enforcement-actor-platform-operator` through the same endpoint)

**Success Scenarios**:
- Every draft is valid: all listed Quotas are created in one transaction, each with the full single-item create side
  effects, and the caller receives the created Quota identities
- A replay of the same envelope idempotency key returns the original outcome without re-applying

**Error Scenarios**:
- More than 500 items: `BULK_TOO_LARGE` before any authorization call; no items (`BATCH_EMPTY`) or a blank envelope
  key (`IDEMPOTENCY_KEY_REQUIRED`) is refused at the same point
- More items than the configured maximum (default 50): `BULK_TOO_LARGE` at the same point, before any authorization
  call; a committed envelope larger than a maximum lowered since is refused, not replayed
- A blank item key: `IDEMPOTENCY_KEY_REQUIRED` at its index; an item key used twice: `BATCH_ITEM_KEY_DUPLICATE` at the
  second occurrence's index
- The envelope key already used for a different item list: `IDEMPOTENCY_PAYLOAD_MISMATCH`, whatever the items target
- A draft naming another tenant than the envelope's `tenant_id`: `BATCH_TENANT_MIXED` attributed to the draft
- A replay whose created Quotas are no longer visible under the caller's current create scope: a PDP denial
  attributed to the first such item, never the stored outcome
- Any draft fails the single-item validation chain (unknown metric, negative cap, `type = rate`, metadata that does
  not fit the metric type (`QUOTA_METADATA_REJECTED`, with the list of what is wrong), a subject type the metric
  does not admit, a tenant subject naming another tenant): the envelope fails with that item's canonical error,
  attributed by index and reason, and no Quota from the batch is persisted

**Steps**:
1. [x] - `p2` - Caller sends `POST /quota-enforcement/v1/quotas/bulk-create` with an envelope carrying its one `tenant_id`, the envelope idempotency key, and the list of Quota drafts, each with an optional item key; each draft names its explicit target `(subject_type, subject_id)` under PDP scope exactly as the single-item create, and foundation admission (`cpt-cf-quota-enforcement-flow-authorized-admission`) has returned the actor and the `AccessScope` (`cpt-cf-quota-enforcement-fr-bulk-quota-crud`) - `inst-qbc-request`
2. [x] - `p2` - Run `cpt-cf-quota-enforcement-algo-bulk-envelope` with the create items; an exact replay short-circuits to the stored outcome - `inst-qbc-envelope`
3. [x] - `p2` - **FOR EACH** draft in submission order, outside the storage transaction: run the quota-lifecycle validation chain unchanged (`cpt-cf-quota-enforcement-algo-quota-draft-validation`, `cpt-cf-quota-enforcement-algo-metric-validation`, the projection-contracts membership check invoked by the single-item create flow, the subject-scope validation of the single-item create flow, and `cpt-cf-quota-enforcement-algo-quota-metadata-validation`, in which QE core checks the draft's conditions against the metric type as it does for a single Quota create) - `inst-qbc-validate`
4. [x] - `p2` - DB: apply every create inside the single envelope transaction of `cpt-cf-quota-enforcement-algo-bulk-envelope`; each item produces the same persisted effects as the single-item create (`cpt-cf-quota-enforcement-flow-quota-create`): the `quotas` row with a server-assigned UUIDv7 `quota_id` and status `active`, the allocation-counter materialization for allocation type, the `quota-changed (change_kind='created')` event (I11), and the operation-log entry (I1) - `inst-qbc-apply`
5. [x] - `p2` - **RETURN** the outcome identifying every created Quota; the response is the stored envelope outcome that later replays of the same key return verbatim - `inst-qbc-return`

### Bulk Update Quotas

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-flow-bulk-update`

**Actor**: `cpt-cf-quota-enforcement-actor-quota-manager` (and
`cpt-cf-quota-enforcement-actor-platform-operator` through the same endpoint)

**Success Scenarios**:
- Every `{id, patch}` item passes the single-item update rules: all patches are applied in one transaction, each with
  the single-item side effects, and every quota ID and subject reference is preserved

**Error Scenarios**:
- Any item hits a single-item update rejection (`type = rate`, a breaking change to metric, type, period, enforcement
  mode, or subject, `QUOTA_DEACTIVATED`, `THRESHOLDS_REQUIRE_BOUNDED_CAP`, unknown quota ID): the envelope fails with
  that item's canonical error, attributed by index and reason, and no patch from the batch is applied
- Any item's cap reduction lands below the consumed or in-flight amount at commit time: the envelope rolls back with
  `CAP_BELOW_CONSUMED` attributed to the item
- More than 500 items: `BULK_TOO_LARGE` before any authorization call; no items (`BATCH_EMPTY`) or a blank envelope
  key (`IDEMPOTENCY_KEY_REQUIRED`) is refused at the same point
- More items than the configured maximum (default 50): `BULK_TOO_LARGE` at the same point, before any authorization
  call; a committed envelope larger than a maximum lowered since is refused, not replayed
- A blank item key: `IDEMPOTENCY_KEY_REQUIRED` at its index; an item key used twice: `BATCH_ITEM_KEY_DUPLICATE` at the
  second occurrence's index
- The envelope key already used for a different item list: `IDEMPOTENCY_PAYLOAD_MISMATCH`, whatever the items target
- A Quota named by two items: `BULK_QUOTA_DUPLICATE` attributed to the second
- A Quota outside the envelope's `tenant_id` or outside the item's `AccessScope`: `NotFound` attributed to the item,
  never reported as another tenant's
- A replay whose targets are no longer all visible under their items' current scopes: `NotFound` attributed to the
  first hidden target, never the stored outcome; a target deactivated since the commit stays visible and the replay
  answers

**Steps**:
1. [x] - `p2` - Caller sends `POST /quota-enforcement/v1/quotas/bulk-update` with an envelope carrying its one `tenant_id`, the envelope idempotency key, and the `{quota_id, patch}` items, each with an optional item key (`cpt-cf-quota-enforcement-fr-bulk-quota-crud`) - `inst-qbu-request`
2. [x] - `p2` - Run `cpt-cf-quota-enforcement-algo-bulk-envelope` with the update items; an exact replay short-circuits to the stored outcome - `inst-qbu-envelope`
3. [x] - `p2` - **FOR EACH** item in submission order, outside the storage transaction: apply the single-item update gates unchanged (`cpt-cf-quota-enforcement-flow-quota-update`): the `rate` rejection before the breaking-change gate, the breaking-change rejection for metric, type, period, enforcement mode, or subject, then `cpt-cf-quota-enforcement-algo-quota-draft-validation`, `cpt-cf-quota-enforcement-algo-metric-validation`, and, when the patch carries `metadata`, `cpt-cf-quota-enforcement-algo-quota-metadata-validation`, in which QE core checks the patched conditions against the metric type as it does for a single Quota update - `inst-qbu-validate`
4. [x] - `p2` - DB: apply every patch inside the single envelope transaction of `cpt-cf-quota-enforcement-algo-bulk-envelope`; each item keeps the single-item commit-time semantics: every storage-side guard of the single-item update (the Quota exists and is still active, and the cap-vs-consumed guard) is evaluated at the moment the envelope transaction commits, in-tx with a row-level lock (I6), and each item appends its operation-log entry (I1) and enqueues `quota-changed (change_kind='updated')` (I11) - `inst-qbu-apply`
5. [x] - `p2` - **IF** any item trips a commit-time guard such as `CAP_BELOW_CONSUMED` - `inst-qbu-guard-if`
   1. [x] - `p2` - Roll back the entire envelope and **RETURN** the item's canonical error attributed by index and reason; no patch from the batch survives - `inst-qbu-guard`
6. [x] - `p2` - **RETURN** the committed outcome; every quota ID and subject reference is preserved exactly as under the single-item update - `inst-qbu-return`

### Bulk Deactivate Quotas

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-flow-bulk-deactivate`

**Actor**: `cpt-cf-quota-enforcement-actor-quota-manager` (and
`cpt-cf-quota-enforcement-actor-platform-operator` through the same endpoint)

**Success Scenarios**:
- Every listed Quota is marked deactivated in one transaction; each affected Quota's active leases are
  resolved-by-deactivation per the quota-lifecycle deactivation rules, and the entire batch's lease-resolution events
  are emitted atomically with the deactivation transaction

**Error Scenarios**:
- Any listed quota ID is unknown: the envelope fails with canonical `NotFound` attributed by index; no Quota is
  deactivated
- Any listed Quota is already deactivated: the envelope fails with `QUOTA_DEACTIVATED` attributed by index; the other
  Quotas stay active and no second cascade runs
- More than 500 items: `BULK_TOO_LARGE` before any authorization call; no items (`BATCH_EMPTY`) or a blank envelope
  key (`IDEMPOTENCY_KEY_REQUIRED`) is refused at the same point
- More items than the configured maximum (default 50): `BULK_TOO_LARGE` at the same point, before any authorization
  call; a committed envelope larger than a maximum lowered since is refused, not replayed
- A blank item key: `IDEMPOTENCY_KEY_REQUIRED` at its index; an item key used twice: `BATCH_ITEM_KEY_DUPLICATE` at the
  second occurrence's index
- The envelope key already used for a different item list: `IDEMPOTENCY_PAYLOAD_MISMATCH`, whatever the items target
- A Quota named by two items: `BULK_QUOTA_DUPLICATE` attributed to the second
- A Quota outside the envelope's `tenant_id` or outside the item's `AccessScope`: `NotFound` attributed to the item
- A replay whose targets are no longer all visible under their items' current scopes: `NotFound` attributed to the
  first hidden target, never the stored outcome

**Steps**:
1. [x] - `p2` - Caller sends `POST /quota-enforcement/v1/quotas/bulk-deactivate` with an envelope carrying its one `tenant_id`, the envelope idempotency key, and the list of quota IDs, each with an optional item key (`cpt-cf-quota-enforcement-fr-bulk-quota-crud`) - `inst-qbd-request`
2. [x] - `p2` - Run `cpt-cf-quota-enforcement-algo-bulk-envelope` with the deactivate items; an exact replay short-circuits to the stored outcome - `inst-qbd-envelope`
3. [x] - `p2` - DB: apply every deactivation inside the single envelope transaction of `cpt-cf-quota-enforcement-algo-bulk-envelope`; each item runs the single-item cascade semantics unchanged (`cpt-cf-quota-enforcement-flow-quota-deactivate`): mark the Quota deactivated, mark every active lease against it resolved-by-deactivation, return held capacity to the acquisition-period counters, and append the operation-log entry (I1) - `inst-qbd-cascade`
4. [x] - `p2` - Enqueue `quota-changed (change_kind='deactivated')` per Quota plus one `lease-resolved-by-deactivation` event per affected lease, for every Quota in the batch, in the same transaction (I11); the entire batch's lease-resolution events are emitted atomically with the deactivation transaction (`cpt-cf-quota-enforcement-fr-bulk-quota-crud`) - `inst-qbd-events`
5. [x] - `p2` - The batch-level cascade never partially completes: either every listed Quota is deactivated with every one of its active leases resolved, or none is; the resolved leases follow the `cpt-cf-quota-enforcement-state-lease` transition to `ResolvedByDeactivation` recorded by the lease-operations feature - `inst-qbd-atomic`
6. [x] - `p2` - **RETURN** the outcome carrying the per-Quota resolved-lease summaries (the single-item `DeactivateOutcome { resolved_leases }` information for each item) so the gateway can attribute telemetry exactly as for the single-item deactivation - `inst-qbd-return`

## 3. Processes / Business Logic (CDSL)

### Bulk Envelope Execution

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-algo-bulk-envelope`

**Input**: one bulk envelope (operation kind `bulk_create_quotas`, `bulk_update_quotas`, or `bulk_deactivate_quotas`)
with its required envelope idempotency key, optional per-item idempotency keys, and the items; the actor
and the `AccessScope` returned by foundation admission

**Output**: a committed all-or-nothing outcome with the envelope idempotency record persisted, or a canonical error
(`Problem`) with per-item attribution and no persisted change

**Steps**:
1. [x] - `p2` - **IF** the item count exceeds the fixed ceiling of 500 items, which no configuration can raise - `inst-qbe-ceiling-if`
   1. [x] - `p2` - **RETURN** `BULK_TOO_LARGE` before any authorization call, so the PDP work one envelope can cause stays bounded; an envelope with no items (`BATCH_EMPTY`) or a blank envelope key (`IDEMPOTENCY_KEY_REQUIRED`) is refused at the same point, and these are the only input-validation refusals that precede the configured size check - `inst-qbe-ceiling`
2. [x] - `p2` - **IF** the item count exceeds the operator-configurable maximum batch size (default 50 items per batch, at most the 500-item ceiling) - `inst-qbe-size-if`
   1. [x] - `p2` - **RETURN** `BULK_TOO_LARGE` (`DomainError::BulkTooLarge`, canonical `InvalidArgument`, 400) as an actionable error before any authorization call, as batch debit does, so the PDP work one envelope can cause stays within the configured size; a committed envelope larger than a maximum lowered since is refused, not replayed (section 7 note) - `inst-qbe-size`
3. [x] - `p2` - Enforce the same PDP authorization, tenant-isolation, and trust-boundary rules as the single-item counterparts (`cpt-cf-quota-enforcement-fr-authorization`, `cpt-cf-quota-enforcement-fr-tenant-isolation`, PRD §3.4): a bulk create is one tenant-level create check for the envelope tenant, and every bulk update or deactivate item gets the resource-level check of its single-item operation, for the envelope tenant (a single-item request names no tenant, so its check is for the caller's home tenant); each item's `AccessScope` is forwarded into its storage calls - `inst-qbe-authz`
4. [x] - `p2` - DB: `lookup_idempotency` on the envelope key under the management-envelope scope `(tenant, bulk operation type, key)` with the replay machinery of the consumption-operations feature (`cpt-cf-quota-enforcement-algo-idempotency-replay`); on an exact replay **RETURN** the stored outcome without re-applying once every update or deactivate target is still visible under its item's current scope and every Quota a create recorded is visible under the current create scope; an update or deactivate target no longer visible is `NotFound` for its item, and a created Quota no longer visible is a PDP denial (`SUBJECT_OUT_OF_SCOPE`) for its item, never the stored outcome; a divergent payload under the same envelope scope returns `IDEMPOTENCY_PAYLOAD_MISMATCH` (409) leaving the original record untouched - `inst-qbe-idem`
5. [x] - `p2` - Accept per-item idempotency keys when supplied: they identify items individually in the committed outcome, while a failure names its item by `items[index]`, and they carry no replay of their own (`cpt-cf-quota-enforcement-fr-bulk-quota-crud`); a blank item key is refused at its own index, and a repeated item key or a Quota named twice in an update or deactivate envelope at the index of the second occurrence - `inst-qbe-item-keys`
6. [x] - `p2` - **FOR EACH** item in submission order: every draft must name the envelope tenant, then the per-item validation of the single-item counterpart, as referenced by the calling flow, runs outside the storage transaction (the quota-lifecycle minimum-lock-window rule) - `inst-qbe-validate`
7. [x] - `p2` - **IF** any item fails validation - `inst-qbe-invalid-if`
   1. [x] - `p2` - **RETURN** the first failing item's canonical error in submission order, identified by index and reason as `items[index]` inside the RFC 9457 `Problem` envelope per the DESIGN error model; nothing is persisted, so the caller can retry with corrections under a new envelope key - `inst-qbe-invalid`
8. [x] - `p2` - DB: **TRY** apply every item in a single storage transaction: every targeted Quota row is locked first, in ascending lexicographic `quota_id` order and whatever its status (`cpt-cf-quota-enforcement-adr-acquisition-ordering`), then the envelope's idempotency stripe, then the record is read again; items then run in submission order with their single-item side effects (operation-log entry I1, outbox events I11), and the envelope idempotency record is persisted inside the same transaction; commit - `inst-qbe-apply`
9. [x] - `p2` - **CATCH** any per-item failure inside the transaction (commit-time guards, storage errors) - `inst-qbe-catch`
   1. [x] - `p2` - Roll back the entire batch, persist nothing (no envelope idempotency record survives a rollback), and **RETURN** the canonical error attributing the first offending item in submission order by index and reason; a retry under the same envelope key is re-executed because the failed envelope applied nothing - `inst-qbe-rollback`
10. [x] - `p2` - **RETURN** the committed outcome: one summary per item in submission order (index, item key, `quota_id`, the committed `record_version` of an update, the resolved leases of a deactivation), which the envelope record stores and a replay returns verbatim; the bulk endpoints are pure-CRUD surfaces that never produce a Decision shape, and partial success is not a permitted outcome in any branch - `inst-qbe-return`

## 4. States (CDSL)

### Bulk Envelope State Machine

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-state-bulk-envelope`

The lifecycle of one bulk envelope; the Quota entity's own state machine is owned by the quota-lifecycle feature
(`cpt-cf-quota-enforcement-state-quota-lifecycle`) and is not re-specified here.

**States**: Validating, Applying, Committed, RolledBack

**Initial State**: Validating

**Transitions**:
1. [x] - `p2` - **FROM** Validating **TO** Applying **WHEN** the envelope idempotency lookup misses, the size check passes, and every item passes its single-item validation chain; an exact replay short-circuits to the stored outcome without entering Applying - `inst-qbs-enter`
2. [x] - `p2` - **FROM** Applying **TO** Committed **WHEN** every item's mutation succeeds inside the single transaction; the per-item side effects, the batch's events, and the envelope idempotency record commit together - `inst-qbs-commit`
3. [x] - `p2` - **FROM** Applying **TO** RolledBack **WHEN** any item's mutation fails inside the transaction; the entire batch rolls back, no counter, Quota, or lease change survives, and no envelope idempotency record persists - `inst-qbs-rollback`

Committed and RolledBack are terminal for the envelope; the idempotency record persisted by the Committed outcome then
follows the idempotency-record lifecycle owned by the consumption-operations feature.

## 5. Definitions of Done

### Bulk Endpoints and Envelope Validation

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-dod-bulk-endpoints`

The system **MUST** deliver the three bulk endpoints `POST /quota-enforcement/v1/quotas/bulk-create`,
`POST /quota-enforcement/v1/quotas/bulk-update`, and `POST /quota-enforcement/v1/quotas/bulk-deactivate` as an
extension of `QuotaManagementService` (`cpt-cf-quota-enforcement-component-quota-management-service`, owned by the
quota-lifecycle feature and extended through the same contract per DECOMPOSITION §2.13). Each bulk operation **MUST**
carry a single envelope idempotency key; per-item idempotency keys **MAY** also be supplied for individual
identification. Batches over the operator-configurable maximum size (default 50 items per batch) **MUST** be rejected
with an actionable `BULK_TOO_LARGE` error before any item is validated. Failures **MUST** identify the offending
item(s) by index and reason, carried per the DESIGN error model inside the RFC 9457 `Problem` envelope. The bulk
operations **MUST** be subject to the same PDP authorization, tenant-isolation, and trust-boundary rules as their
single-item counterparts (`cpt-cf-quota-enforcement-fr-authorization`,
`cpt-cf-quota-enforcement-fr-tenant-isolation`, PRD §3.4).

**Implements**:
- `cpt-cf-quota-enforcement-flow-bulk-create`
- `cpt-cf-quota-enforcement-flow-bulk-update`
- `cpt-cf-quota-enforcement-flow-bulk-deactivate`

**Constraints**: `cpt-cf-quota-enforcement-constraint-toolkit`,
`cpt-cf-quota-enforcement-constraint-security-context`

**Touches**:
- API: `POST /quota-enforcement/v1/quotas/bulk-create`, `POST /quota-enforcement/v1/quotas/bulk-update`,
  `POST /quota-enforcement/v1/quotas/bulk-deactivate`
- DB: `cpt-cf-quota-enforcement-db-schema`
- Entities: `Quota`, `QuotaDraft`, `QuotaUpdate`, `QuotaPatch`, `QuotaId` (quota-lifecycle entities, reused per item)

### All-or-Nothing Envelope Atomicity and Replay

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-dod-bulk-atomicity`

The system **MUST** apply every bulk envelope all-or-nothing in a single storage transaction: atomically create every
listed Quota or none, atomically apply every patch or none, and atomically deactivate every listed Quota or none;
partial failure rolls back the entire batch, and partial success is not a permitted outcome. Each item **MUST**
produce the same persisted side effects as its single-item counterpart (the quota-lifecycle validation chain outside
the transaction, the operation-log entry per I1, the `quota-changed` event per I11, and the commit-time cap guard per
I6), consumed unchanged and never re-specified. Row locks on the affected Quota set **MUST** follow the ascending
lexicographic `quota_id` ordering (`cpt-cf-quota-enforcement-adr-acquisition-ordering`), and the lease, capacity and
counter rows the items write past them **MUST** be locked before the first item, one rank at a time in ascending
order, so an envelope never meets a single-Quota operation in the opposite order. An exact replay of a
committed envelope key **MUST** return the original outcome without re-applying, with the envelope idempotency record
persisted in the same transaction as the batch; a divergent payload under the same envelope scope **MUST** return
`IDEMPOTENCY_PAYLOAD_MISMATCH`, and the replay machinery is the one established by the consumption-operations feature,
consumed unchanged. The envelope record is kept for the longest idempotency retention among its items' metrics (PRD
§5.8, default 24 h); a replay after it expires is a new request.

**Implements**:
- `cpt-cf-quota-enforcement-algo-bulk-envelope`
- `cpt-cf-quota-enforcement-state-bulk-envelope`

**Constraints**: `cpt-cf-quota-enforcement-constraint-single-storage-plugin`,
`cpt-cf-quota-enforcement-constraint-security-context`

**Touches**:
- API: no new endpoint (the semantics behind the three bulk endpoints)
- DB: `cpt-cf-quota-enforcement-db-schema` (`quotas`, counter tables, `operation_log`, `idempotency_records`,
  `notification_outbox`)
- Entities: `IdempotencyRecord`

### Bulk Deactivation Lease Resolution

- [x] `p2` - **ID**: `cpt-cf-quota-enforcement-dod-bulk-deactivate-cascade`

The system **MUST** resolve leases atomically across every Quota deactivated in a batch: each affected Quota's active
leases are resolved-by-deactivation per the quota-lifecycle deactivation rules
(`cpt-cf-quota-enforcement-fr-quota-lifecycle`, `cpt-cf-quota-enforcement-flow-quota-deactivate`, consumed unchanged),
and the entire batch's lease-resolution events **MUST** be emitted atomically with the deactivation transaction: one
`quota-changed (deactivated)` event per Quota plus one `lease-resolved-by-deactivation` event per affected lease,
enqueued in the same transaction (I11). A failure on any item **MUST** leave every Quota in the batch active and every
lease untouched. The resolved leases follow the lease-operations state machine's `ResolvedByDeactivation` transition;
no lease semantics are re-specified here.

**Implements**:
- `cpt-cf-quota-enforcement-flow-bulk-deactivate`
- `cpt-cf-quota-enforcement-algo-bulk-envelope`

**Constraints**: `cpt-cf-quota-enforcement-constraint-toolkit`,
`cpt-cf-quota-enforcement-constraint-single-storage-plugin`

**Touches**:
- API: `POST /quota-enforcement/v1/quotas/bulk-deactivate`
- DB: `cpt-cf-quota-enforcement-db-schema` (`quotas`, `leases`, `lease_holds`, `notification_outbox`)
- Entities: `DeactivateOutcome` (per item), `Lease` (lease-operations entity, transitioned only)

## 6. Acceptance Criteria

- [ ] A bulk-create of N valid drafts (N at most the configured maximum) persists all N Quotas in one transaction,
  each with a server-assigned quota ID, status `active`, its allocation-counter materialization where applicable, its
  `quota-changed (created)` event, and its operation-log entry, plus the envelope idempotency record; a crash or
  injected failure mid-batch leaves no Quota, counter row, event, or idempotency record from the batch
- [ ] A bulk-create in which one draft names an unregistered metric fails the envelope with `METRIC_NOT_REGISTERED`
  identifying the offending item index and reason in the `Problem` envelope; no Quota from the batch is persisted
- [ ] A bulk-create or bulk-update in which the metadata of one item does not fit the metric type fails the
  envelope with `QUOTA_METADATA_REJECTED`, identifying the item index and carrying the list of
  `{path, reason}`; no Quota or patch from the batch is persisted
- [ ] A batch of 51 items under the default limit fails with `BULK_TOO_LARGE` before any item is validated; after the
  operator changes the configured maximum, the new bound is enforced
- [ ] An exact replay of a committed envelope key returns the original outcome without re-applying: no second create,
  patch, or cascade occurs and no counter moves; once the operator lowers the maximum batch size below the original
  batch's item count, a replay fails with `BULK_TOO_LARGE` before any authorization call; a divergent payload under
  the same envelope key fails with `IDEMPOTENCY_PAYLOAD_MISMATCH` leaving the original record untouched
- [ ] A bulk-update applies every patch or none: an item that trips the commit-time `CAP_BELOW_CONSUMED` guard under
  concurrent counter mutation rolls back the entire batch, and the error names the item index and reason
- [ ] A bulk-update item touching metric, type, period, enforcement mode, or subject fails the envelope via the
  single-item breaking-change gate; an item referencing `type = rate` fails the envelope with canonical
  `Unimplemented` (501); in both cases no patch from the batch is applied
- [ ] A bulk-deactivate of K Quotas with active leases marks all K deactivated and every active lease against them
  resolved-by-deactivation in one transaction, returns held capacity to the acquisition-period counters, and enqueues
  one `quota-changed (deactivated)` event per Quota plus one `lease-resolved-by-deactivation` event per lease in the
  same transaction; an injected failure mid-cascade leaves every Quota active and every lease untouched
- [ ] A bulk-deactivate containing one unknown quota ID fails the envelope with canonical `NotFound` attributed by
  index; one containing an already-deactivated Quota fails with `QUOTA_DEACTIVATED` attributed by index; in both
  cases the remaining Quotas stay active
- [ ] An item whose explicit target identity falls outside the envelope's tenant or the item's `AccessScope` fails the
  envelope, with no partial application (adversarial integration test)
- [ ] Interleaved bulk envelopes over overlapping Quota sets, and envelopes racing single-Quota deactivations over
  shared leases, observe no deadlock (ADR-0002 ordering) and no partial application (concurrency integration test)
- [ ] No request parameter or mode selects partial success on any of the three endpoints; the responses never carry a
  Decision shape, and every failure is an RFC 9457 `Problem`
- [ ] The feature adds no metric instrument and no label dimension; the scrape is unchanged against the closed PRD
  §5.16 catalogue

## 7. Additional Context (optional)

- **Extension boundary** (DECOMPOSITION §2.13): `QuotaManagementService` is owned by the quota-lifecycle feature;
  this feature extends it through the same contract. The per-item validation chain
  (`cpt-cf-quota-enforcement-algo-quota-draft-validation`, `cpt-cf-quota-enforcement-algo-metric-validation`,
  `cpt-cf-quota-enforcement-algo-quota-metadata-validation`), the deactivation cascade, and the lease state machine
  are consumed unchanged and never re-specified here. The idempotency replay mechanism is the consumption-operations
  feature's; this feature only registers the three bulk operation types with it.
- **Contract shapes** (settled with the design owner): the storage plugin gains three typed primitives, one per
  bulk operation, each applying its envelope in one plugin-owned transaction that reuses the single-item
  transaction bodies; an item-specific failure inside it is reported wrapped with the item's index, and a failure of
  the envelope as a whole (the backend, a payload mismatch, contention) is reported as is. `QuotaManagerApi`
  gains the three bulk calls, and REST and the in-process client enter the same domain methods. DESIGN records the
  names.
- **Envelope idempotency scope**: the scope of a management envelope is the tenant, the bulk operation type, and the
  key (PRD §5.8): a key is unique per tenant and bulk operation, and a changed item list under the same key is a
  payload divergence even when it targets other subjects. PDP authorization and the item scopes apply before any
  stored outcome is returned.
- **One tenant per envelope**: the request names its tenant; every draft must carry it, and an update or deactivate
  target outside that tenant or outside its item's scope is `NotFound`, never reported as foreign. A workflow spanning
  tenants sends one envelope per tenant. The PDP is asked about that tenant, so a caller whose grant covers a
  descendant tenant updates or deactivates its Quotas through an envelope, also for a single Quota. A PDP that denies
  that tenant fails the envelope with its denial, not `NotFound`. The denial comes before any Quota is read, so it does
  not tell whether a target exists.
- **Order of checks**: the fixed 500-item ceiling, the envelope's own shape and the configured limit come first,
  before any authorization call, as in batch debit; then the PDP, then the replay, then the item checks in submission
  order. An update or deactivate item costs a PDP call, so the configured limit bounds the authorization work an
  envelope can cause. The trade-off: after an operator lowers the limit, a retry of a larger envelope committed within
  the idempotency retention gets `BULK_TOO_LARGE` instead of its stored outcome, and a caller that then splits it
  under new keys applies it again. Lower the limit only when no larger envelope is still being retried.
  Validation stops at the first failing item. A Quota named twice or an item key used twice is refused at the second
  occurrence; identical create drafts are distinct Quotas and allowed. The PRD text "replay returns the original
  outcome without re-applying" covers committed envelopes: a rolled-back envelope persists no idempotency record and
  applied nothing, so a retry under the same key is re-executed, matching the batch-debit canonical-error precedent.
- **Concurrency**: the envelope waits for its locks, taken in the lock rank of DESIGN, at most
  the contention timeout, as every operation of a request does — the shortest timeout configured for the items'
  metrics, read before the transaction (a Quota's metric never changes). A concurrent writer of the same key waits
  for the first writer and then replays its outcome; when its timeout passes first, it is refused with
  `LEASE_CONTENTION_TIMEOUT`, and its retry replays the winner's outcome.
- **No NFR ownership**: the DECOMPOSITION NFR allocation assigns no NFR to this feature, and DECOMPOSITION §2.10
  lists none; this document adds no latency, throughput, or availability promise. The blast radius of a misconfigured
  caller is bounded by the maximum batch size per the PRD rationale.
- **Rust contract notes**: the envelope handler is stateless above the storage plugin; per-item validation runs
  outside the storage transaction and holds no in-process lock across an await point, and row serialization inside
  the envelope transaction is delegated to the storage plugin under the ADR-0002 ordering. The envelope payloads are
  plain data reusing the quota-lifecycle entity shapes (`QuotaDraft`, `QuotaUpdate`, `QuotaPatch`, `QuotaId`), which are Send + Sync
  compatible. Error attribution maps onto the closed `DomainError` enum and the canonical `Problem` envelope: an item's
  error keeps its own canonical category and names the item as `items[index]`.
- **Rollout / rollback**: the endpoints are additive REST surface over the existing schema major version; no
  migration accompanies them, and disabling the endpoints returns callers to per-Quota CRUD with operator-side
  compensation, which is the documented P1 fallback per the PRD rationale.
- **Test layering**: the size limit, replay short-circuit, and attribution shape get unit tests; all-or-nothing
  application, the commit-time guard rollback, the bulk deactivation cascade, and the authorization parity get
  integration and adversarial tests against the storage plugin; the interleaved-envelope deadlock check is the
  concurrency integration test named in section 6.
- **Non-applicable review domains**: UX/accessibility is not applicable; there is no user-facing surface. Data
  protection inherits the quota-lifecycle rules (Quota Metadata is Platform Operational Data per PRD §6.2); this
  feature adds no new data category.
