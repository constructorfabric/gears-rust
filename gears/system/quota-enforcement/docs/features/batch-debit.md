<!-- Created: 2026-08-26 by Constructor Tech -->

# Feature: Batch Debit

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-featstatus-batch-debit-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-quota-enforcement-feature-batch-debit`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Batch Debit](#batch-debit)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Batch Envelope Evaluation](#batch-envelope-evaluation)
- [4. States (CDSL)](#4-states-cdsl)
  - [Batch Envelope State Machine](#batch-envelope-state-machine)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Batch Debit Endpoint and Envelope Validation](#batch-debit-endpoint-and-envelope-validation)
  - [Atomic Envelope Evaluation](#atomic-envelope-evaluation)
  - [Envelope Idempotency and Batch Timeout](#envelope-idempotency-and-batch-timeout)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Additional Context (optional)](#7-additional-context-optional)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Implements the multi-item debit envelope `POST /quota-enforcement/v1/operations/batch-debit` for single logical
operations that consume several metrics at once: atomic all-or-nothing evaluation in which each item observes the
running batch state, envelope idempotency, the batch-level evaluation timeout, maximum-batch-size enforcement, and the
P1 rejection of the deferred `independent` mode.

### 1.2 Purpose

A single logical operation often consumes several metrics simultaneously (an LLM call consumes input tokens, output
tokens, and compute seconds). Single-item idempotency keys do not compose naturally for such multi-metric debits, and a
partial application leaves counters inconsistent with the operation the caller actually performed, forcing brittle
compensating logic at every consumer (PRD §5.7 rationale). Atomic mode preserves the all-or-nothing semantics of that
single logical operation: admit or deny the whole set. This feature extends the `EvaluationOrchestrator` pipeline
established by the consumption-operations feature with an envelope evaluation: one locked read over the union of
applicable Quotas, sequential per-item Engine evaluation over running batch state, and one all-or-nothing mutation via
`apply_batch_debit`. The bulk-independent transport optimization stays P2; the P1 answer for unrelated items is N
parallel single-item debits.

**Scope**: the `apply_batch_debit` storage primitive with envelope and per-item idempotency keys; `mode = atomic`
semantics with per-item Decisions reported in submission order; the batch-level evaluation timeout superseding
per-Policy timeouts; maximum batch size enforcement; rejection of `mode = independent` with `NOT_YET_IMPLEMENTED`.

**Out of scope**: partial-success `independent` mode (P2 per PRD §5.7); the canonical pipeline, the idempotency replay
mechanism, subject resolution, and the Engine boundary, all owned by earlier features and consumed here unchanged
(DECOMPOSITION §2.13).

**Requirements**: `cpt-cf-quota-enforcement-fr-batch-debit`

**Principles**: none of its own; the feature reuses the pipeline principles owned by earlier features (per
DECOMPOSITION §2.7).

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-quota-enforcement-actor-quota-consumer` | Submits batch debits with an envelope idempotency key, a required `mode`, and per-item idempotency keys |
| `cpt-cf-quota-enforcement-actor-storage-backend` | Serializes the envelope transaction and provides the all-or-nothing commit or rollback of the union mutation |
| `cpt-cf-quota-enforcement-actor-monitoring-system` | Scrapes the existing pipeline instruments, which this feature reuses unchanged with no new instrument or label dimension |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) (§5.7 batch debit, §5.8 idempotency, §3.2 metric
  classification and default deny, §3.4 Decision contract and trust boundary)
- **Design**: [DESIGN.md](../DESIGN.md) (`QuotaEnforcementService`, `EvaluationOrchestrator`, the storage
  counter-mutation group with `apply_batch_debit`, the `BatchItem` in-memory entity, §3.3 error model,
  `cpt-cf-quota-enforcement-seq-batch-debit`)
- **Decomposition**: [DECOMPOSITION.md](../DECOMPOSITION.md) (§2.7)
- **ADR**: [ADR-0002 Acquisition ordering](../ADR/0002-cpt-cf-quota-enforcement-adr-acquisition-ordering.md),
  [ADR-0003 Metadata snapshot timing](../ADR/0003-cpt-cf-quota-enforcement-adr-metadata-snapshot-timing.md),
  [ADR-0008 Quota resolver subjects](../ADR/0008-cpt-cf-quota-enforcement-adr-quota-resolver-subjects.md) (the
  per-item subjects),
  [ADR-0012 Metric catalogue](../ADR/0012-cpt-cf-quota-enforcement-adr-contract-catalogue.md)
  (`cpt-cf-quota-enforcement-adr-contract-catalogue`; the catalogue that item validation reads),
  [ADR-0013 Metric types](../ADR/0013-cpt-cf-quota-enforcement-adr-metric-types.md)
  (`cpt-cf-quota-enforcement-adr-metric-types`; the per-item metric)
- **Dependencies**: `cpt-cf-quota-enforcement-feature-consumption-operations` (the `EvaluationOrchestrator` pipeline,
  the idempotency replay mechanism, and the counter shapes this envelope mutates), plus transitively
  `cpt-cf-quota-enforcement-feature-quota-lifecycle`, `cpt-cf-quota-enforcement-feature-resolution-policy-engine`,
  `cpt-cf-quota-enforcement-feature-projection-contracts` (Metric Types & Subject Admission; this document calls it
  the projection-contracts feature, after its file name), and `cpt-cf-quota-enforcement-feature-foundation`

## 2. Actor Flows (CDSL)

**Use cases**: `cpt-cf-quota-enforcement-usecase-batch-debit`

### Batch Debit

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-flow-batch-debit`

Realises `cpt-cf-quota-enforcement-seq-batch-debit`.

**Actor**: `cpt-cf-quota-enforcement-actor-quota-consumer`

**Success Scenarios**:
- Every item evaluates to `Allowed`: the union of all per-item `debit_plan`s is applied atomically and the caller
  receives a batch-level `Allowed` `BatchDecision` with per-item Decisions preserving submission order
- Any item evaluates to `Denied`: the caller receives a batch-level `Denied` verdict as an HTTP 200 body with per-item
  statuses for diagnostic purposes only and every counter unchanged
- A replay of the same envelope idempotency key returns the stored `BatchDecision` with no second counter effect

**Error Scenarios**:
- Any item with `amount <= 0`: envelope-level `INVALID_AMOUNT` naming the offending item index, regardless of `mode`;
  nothing is persisted
- Batch larger than the operator-configured maximum: `BULK_TOO_LARGE` before any PDP call or idempotency lookup, a
  replay included
- An item with a blank idempotency key, or two items sharing one: envelope-level `InvalidArgument`
  (`IDEMPOTENCY_KEY_REQUIRED` naming the item index, or `BATCH_ITEM_KEY_DUPLICATE`) before any lookup; nothing is
  persisted. Distinct items that name the same subject and metric are not duplicates: each is evaluated against the
  running state the earlier items left
- `mode = independent`: `NOT_YET_IMPLEMENTED` (canonical `Unimplemented`, 501) until the P2 mode ships
- Batch-level timeout fires: canonical `DeadlineExceeded` with `reason = "BATCH_TIMEOUT"` for the whole batch, no
  counter mutations
- Any item fails with a canonical error (including `METRIC_NOT_QUOTA_GATED`): the envelope fails with that canonical
  error, fail-closed, no counter mutation

**Steps**:
1. [x] - `p1` - Caller sends `POST /quota-enforcement/v1/operations/batch-debit` with a `BatchDebitRequest` carrying the envelope idempotency key, the required `mode` field, and the items; each item carries `tenant_id`, `{type, id}` subjects, the metric object `metric: {type, id?, metadata}`, a positive integer `amount`, and its own required idempotency key; in the metric object, `type` is the **metric type** (the GTS type that the metric's owner registers, ADR-0013), `id` is optional and names the one thing the amount is counted for, and `metadata` holds the attributes of the operation that policies read; an item is a debit under that key (`cpt-cf-quota-enforcement-fr-batch-debit`); foundation admission (`cpt-cf-quota-enforcement-flow-authorized-admission`) and per-item ingress validation (`cpt-cf-quota-enforcement-flow-ingress-validation`, which covers each batch item) have already run - `inst-bde-request`
2. [x] - `p1` - **IF** any item carries `amount <= 0` or a blank or duplicated item idempotency key, or the envelope is empty or names more than one tenant - `inst-bde-amount-if`
   1. [x] - `p1` - **RETURN** an envelope-level canonical `InvalidArgument` (`INVALID_AMOUNT` or `IDEMPOTENCY_KEY_REQUIRED` naming the offending item index, `BATCH_ITEM_KEY_DUPLICATE`, `BATCH_EMPTY`, or `BATCH_TENANT_MIXED`), regardless of `mode`, before idempotency lookup or any other pipeline step; no envelope or per-item idempotency record is persisted, no operation-log entry is written, no counter is mutated - `inst-bde-amount`
3. [x] - `p1` - **IF** the item count exceeds the operator-configurable maximum batch size (default 100 items per batch) - `inst-bde-size-if`
   1. [x] - `p1` - **RETURN** `BULK_TOO_LARGE` (`DomainError::BulkTooLarge`, canonical `InvalidArgument`) before any PDP call, idempotency lookup, or item evaluation, because admission costs one PDP call per item (the items are admitted several at a time, and the first item that fails in request order gives the error); a replay is checked too, so after an operator lowers the maximum, a retry of a larger committed batch gets `BULK_TOO_LARGE` instead of its stored outcome (section 7) - `inst-bde-size`
4. [x] - `p1` - Consume each item's admitted subject set via `cpt-cf-quota-enforcement-algo-subject-resolution` (projection-contracts feature; consumed, never re-specified), mirroring the canonical pipeline (`cpt-cf-quota-enforcement-algo-evaluation-pipeline`), which maps subjects before its idempotency lookup - `inst-bde-resolve`
5. [x] - `p1` - DB: `lookup_idempotency(scope)` with the envelope's `IdempotencyScope` `(tenant, batch_debit, key)`; on an exact replay **RETURN** the stored `BatchDecision` verbatim per `cpt-cf-quota-enforcement-algo-idempotency-replay` (consumption-operations feature), which this feature consumes unchanged for its operation type; this replay short-circuit takes precedence over the `mode` check, while the size check has already run before admission; a divergent payload returns `IDEMPOTENCY_PAYLOAD_MISMATCH` (409); each item key belongs to the key space of single debits, `(tenant, debit, key)`: an item key that already names a record of a single debit, which is a `debit` charge or the idempotency record of a denied debit, fails the envelope with `IDEMPOTENCY_PAYLOAD_MISMATCH` naming the item, and nothing changes: a batch is replayed only as a whole, by its envelope key, so a batch repeated after its replay window, while the charge of one of its items still lives, fails the same way; the item keys are checked only inside the transaction, under their key locks (`inst-bev-apply`), so a batch makes one idempotency lookup before its transaction, whatever its size - `inst-bde-idem`
   1. [x] - `p1` - **IF** the lookup found no stored result and an item's metric is classified `Direct` - `inst-bde-gated-if`
      1. [x] - `p1` - **RETURN** `METRIC_NOT_QUOTA_GATED` for the envelope, as on the single-item pipeline (PRD §3.2); the check runs once for all items, after every item is admitted and before the `mode` check, so an exact replay of an envelope stored before the metric became `Direct` returns its stored decisions, and an admission error of any item, for example a PDP denial, is returned in place of this one whatever the order of the items - `inst-bde-gated`
6. [x] - `p1` - **IF** `mode = independent` - `inst-bde-mode-if`
   1. [x] - `p1` - **RETURN** `NOT_YET_IMPLEMENTED` (`DomainError::NotYetImplemented`, canonical `Unimplemented`, 501); partial-success bulk semantics are deferred to P2 per PRD §5.7 - `inst-bde-mode`
7. [x] - `p1` - Run `cpt-cf-quota-enforcement-algo-batch-envelope-evaluation` under the batch-level evaluation timeout - `inst-bde-envelope`
8. [x] - `p1` - **IF** the envelope outcome is `Denied` - `inst-bde-denied-if`
   1. [x] - `p1` - **RETURN** the batch-level `Denied` verdict as an HTTP 200 `BatchDecision` body with per-item statuses included for diagnostic purposes only and every counter unchanged; `Denied` is a deterministic over-cap signal, so a retry is futile until a credit or period rollover (PRD §5.7) - `inst-bde-denied`
9. [x] - `p1` - **RETURN** the batch-level outcome with the per-item array preserving submission order; a `BatchDecision` (HTTP 200) and a `Problem` (canonical error) are mutually exclusive outcomes, and a retry of a canonical error under the same envelope key is replay-safe; the SDK path is `QuotaEnforcementApi::batch_debit(req)` returning `BatchDecision` - `inst-bde-return`

## 3. Processes / Business Logic (CDSL)

### Batch Envelope Evaluation

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-algo-batch-envelope-evaluation`

**Input**: a validated `BatchDebitRequest` with `mode = atomic` whose envelope idempotency lookup missed, the per-item
applicable-subject sets already resolved in the flow (`inst-bde-resolve`), the actor and the `AccessScope`
returned by admission, and the entries of the items' metrics in `MetricCatalog`, QE's process-local catalogue of the
metric types it has read (ADR-0012)

**Output**: a committed `BatchDecision` with all side effects applied atomically, or a canonical error with no counter
mutation

**Steps**:
1. [x] - `p1` - Consume each item's complete applicable-subject set as resolved in the flow before the envelope idempotency lookup (`inst-bde-resolve`, via `cpt-cf-quota-enforcement-algo-subject-resolution`, projection-contracts feature; consumed, never re-specified); no further resolution runs here - `inst-bev-resolve`
2. [x] - `p1` - DB: begin the single backend transaction; compute the union of applicable Quotas across all items and run one locked read on that union in lexicographic `quota_id` order (`cpt-cf-quota-enforcement-adr-acquisition-ordering`); this union locked read replaces the single-operation locked-read stage of `cpt-cf-quota-enforcement-algo-evaluation-pipeline`, `EvaluationContext` metadata is captured at this locked-read step (ADR-0003), and lazy period-row materialization runs here when a boundary was crossed - `inst-bev-union`
   1. [x] - `p1` - DB: after the union locked read and before any item is evaluated, take the key lock of the envelope and of every item key, in the one fixed order of the lock rank (DESIGN), so that a single debit under an item key cannot commit beside the batch; re-read the envelope's idempotency record under its lock and, when a concurrent identical envelope has committed, **RETURN** its stored `BatchDecision` - `inst-bev-keylocks`
3. [x] - `p1` - Arm the batch-level evaluation timeout: a single operator-configurable flat duration (deployment-default 250 ms) that supersedes per-Policy Engine timeouts for the batch as a whole (`cpt-cf-quota-enforcement-fr-batch-debit`); DESIGN §3.3 models it as the envelope tokio timeout (`DomainError::BatchTimeout`); a tokio timeout is observed only at an await point and the per-item Engine call is synchronous and I/O-free, so the tokio timeout guards the await-bearing stages while the item loop checks the armed deadline cooperatively between items (step 4); the timer arms once the envelope's rows are locked, and the write phase and the commit sit outside it and are never cancelled, so a batch is never reported timed out after its effects committed - `inst-bev-timeout`
4. [x] - `p1` - **FOR EACH** item in submission order - `inst-bev-loop`
   1. [x] - `p1` - Compare the current instant against the armed deadline; **IF** the deadline is exceeded, stop the loop and take the timeout branch (step 5) with `DomainError::BatchTimeout` - `inst-bev-deadline`
   2. [x] - `p1` - Invoke the Engine boundary (`cpt-cf-quota-enforcement-algo-engine-boundary`, resolution-policy-engine feature) unchanged against the item's own applicable-Quotas set, with the item's evaluation observing counter state that reflects the application of every previously-evaluated item in the same batch (PRD §5.7 normative; otherwise the Engine cannot produce a correct Debit Plan) - `inst-bev-evaluate`
   3. [x] - `p1` - Record the item's `Decision` or canonical error at the item's submission index in the per-item array - `inst-bev-record`
5. [x] - `p1` - **IF** the armed deadline is exceeded before evaluation completes (the cooperative check trips between items, or the tokio timeout fires at an await-bearing stage) - `inst-bev-fire-if`
   1. [x] - `p1` - Roll back the entire transaction and **RETURN** a canonical `DeadlineExceeded` error with `reason = "BATCH_TIMEOUT"` carried in the envelope, with no counter mutations and no idempotency record; the caller retries with the same envelope key (replay-safe) or, if persistent, with a smaller batch under a new envelope key - `inst-bev-fire`
6. [x] - `p1` - **IF** every item evaluates to `Allowed` - `inst-bev-apply-if`
   1. [x] - `p1` - DB: `apply_batch_debit(envelope_idem_key, items, events)`: apply the union of all per-item `debit_plan`s atomically, persist the envelope idempotency record (the full `BatchDecision` blob; Engine and Policy attribution is recorded per item, because a multi-metric batch can resolve a different Policy per item, and the record-level multi-Policy attribution shape is a tracked upstream DESIGN item, section 7), check each item key again in this transaction, under the key locks of `inst-bev-keylocks`, and, when a record of a single debit, which is a `debit` charge or the idempotency record of a denied debit, exists under an item key, roll the whole envelope back and **RETURN** `IDEMPOTENCY_PAYLOAD_MISMATCH` naming the item (a batch never returns the stored result of a single debit); otherwise write one `debit` charge per item under the item's idempotency key (`cpt-cf-quota-enforcement-adr-charge-ledger`), with the fingerprint of a single debit that has the item's tenant, subjects, metric object, and amount, without the envelope key, append the operation-log `batch_debit` entry, and enqueue the outbox events, all inside the same transaction (I11); commit; concurrent multi-Quota mutation follows the ADR-0002 acquisition ordering - `inst-bev-apply`
7. [x] - `p1` - **IF** any item evaluated to `Denied` - `inst-bev-denied-if`
   1. [x] - `p1` - DB: commit the `Denied` outcome through `apply_batch_debit(envelope_idem_key, items, events)` with an empty union: no counter moves, and the envelope idempotency record (the `Denied` `BatchDecision` with per-item statuses) persists inside the committed transaction, matching the single-debit precedent where a `Denied` Decision persists its idempotency record with an empty plan, so an exact replay returns the original verdict; a batch denied because an item has no applicable Quota (`NO_APPLICABLE_QUOTA`) records nothing, like a single debit, so provisioning a Quota changes the answer (PRD §5.8; the DESIGN-sequence alignment is a tracked upstream item, section 7) - `inst-bev-denied`
8. [x] - `p1` - **IF** any item failed with a canonical error - `inst-bev-error-if`
   1. [x] - `p1` - Roll back the entire envelope, persist nothing, and **RETURN** the canonical error (fail-closed, no counter mutation); the same-envelope-key retry is re-evaluated - `inst-bev-error`
9. [x] - `p1` - **RETURN** the `BatchDecision`; the orchestrator emits the established pipeline stage spans and counters unchanged, and no new instrument, label dimension, or per-item attribution is introduced (PRD §5.16 closed catalogue) - `inst-bev-return`

## 4. States (CDSL)

### Batch Envelope State Machine

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-state-batch-envelope`

The lifecycle of one envelope within its single backend transaction; `BatchItem` is an in-memory entity per DESIGN and
no new persisted state is introduced.

**States**: Validating, Evaluating, Applied, DeniedRecorded, RolledBack

**Initial State**: Validating

**Transitions**:
1. [x] - `p1` - **FROM** Validating **TO** Evaluating **WHEN** the amount and size checks pass, the envelope idempotency lookup misses, and the `mode` check passes; an exact replay short-circuits to the stored `BatchDecision` without entering Evaluating - `inst-best-enter`
2. [x] - `p1` - **FROM** Evaluating **TO** Applied **WHEN** every item evaluates to `Allowed` within the batch-level timeout; the union of per-item `debit_plan`s, the envelope idempotency record, the operation-log entry, and the outbox events commit in one transaction (I11) - `inst-best-applied`
3. [x] - `p1` - **FROM** Evaluating **TO** DeniedRecorded **WHEN** any item evaluates to `Denied` within the batch-level timeout; the transaction commits through `apply_batch_debit` with an empty union, so no counter moves and only the envelope idempotency record (the `Denied` `BatchDecision`) persists - `inst-best-denied`
4. [x] - `p1` - **FROM** Evaluating **TO** RolledBack **WHEN** any item fails with a canonical error or the batch-level timeout fires; the transaction rolls back, no counter mutation survives, and no envelope idempotency record persists - `inst-best-rollback`

Applied, DeniedRecorded, and RolledBack are terminal for the envelope; the idempotency record persisted by the Applied
and DeniedRecorded outcomes then follows the Idempotency Record state machine owned by the consumption-operations
feature.

## 5. Definitions of Done

### Batch Debit Endpoint and Envelope Validation

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-dod-batch-debit-endpoint`

The system **MUST** deliver `POST /quota-enforcement/v1/operations/batch-debit` on `QuotaEnforcementService` (per the
DESIGN service surface; see the section 7 note on the DECOMPOSITION sharer list) and the SDK method
`QuotaEnforcementApi::batch_debit(req: BatchDebitRequest)` returning `BatchDecision`. The `mode` field is
required; `mode = independent` **MUST** be rejected with `NOT_YET_IMPLEMENTED` (canonical `Unimplemented`, 501) until
the P2 mode ships. Batches over the operator-configurable maximum size (default 100 items) **MUST** be rejected with
`BULK_TOO_LARGE` before any PDP call or idempotency lookup. If any item carries `amount <= 0`, the envelope **MUST** be rejected
with an envelope-level `INVALID_AMOUNT` naming the offending item index, regardless of `mode`, before idempotency
lookup or any other pipeline step, persisting nothing. The response **MUST** carry the batch-level outcome plus the
per-item array preserving submission order; a `BatchDecision` and a `Problem` are mutually exclusive, and
Decision-shaped request fields are silently ignored per the PRD §3.4 trust boundary.

**Implements**:
- `cpt-cf-quota-enforcement-flow-batch-debit`

**Constraints**: `cpt-cf-quota-enforcement-constraint-toolkit`,
`cpt-cf-quota-enforcement-constraint-security-context`

**Touches**:
- API: `POST /quota-enforcement/v1/operations/batch-debit`
- DB: `cpt-cf-quota-enforcement-db-schema`
- Entities: `BatchDebitRequest`, `BatchItem`, `BatchDecision`

### Atomic Envelope Evaluation

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-dod-batch-atomic-envelope`

The system **MUST** extend `EvaluationOrchestrator`
(`cpt-cf-quota-enforcement-component-evaluation-orchestrator`, established by the consumption-operations feature) with
the envelope evaluation: one locked read over the union of applicable Quotas across all items under the ADR-0002
lexicographic acquisition ordering, sequential per-item evaluation through the Engine boundary with each item
observing counter state that reflects every previously-evaluated item in the same batch, and all-or-nothing
application via `apply_batch_debit` with the envelope idempotency record, the operation-log entry, and the outbox
events persisted in the same transaction (I11). Any `Denied` item, any canonical error, or a timeout **MUST** leave
every counter unchanged (fail-closed): the `Denied` outcome commits only its envelope idempotency record through
`apply_batch_debit` with an empty union, while a canonical error or a timeout rolls the transaction back and persists
nothing. The extension **MUST** consume subject admission
(projection-contracts feature) and the Engine boundary (resolution-policy-engine feature) unchanged and never
re-specify them; the `AccessScope` is forwarded unmodified into every storage call, the orchestrator never calls the
PDP, and synchronization between concurrent instances stays delegated to the storage plugin (I9).

**Implements**:
- `cpt-cf-quota-enforcement-algo-batch-envelope-evaluation`
- `cpt-cf-quota-enforcement-state-batch-envelope`

**Constraints**: `cpt-cf-quota-enforcement-constraint-no-business-logic`,
`cpt-cf-quota-enforcement-constraint-security-context`

**Touches**:
- API: no new endpoint (extends the in-process pipeline behind the batch-debit handler)
- DB: `cpt-cf-quota-enforcement-db-schema`
- Entities: `BatchItem`, `EvaluationContext`, `Decision`, `BatchDecision`, `MutationResult`

### Envelope Idempotency and Batch Timeout

- [x] `p1` - **ID**: `cpt-cf-quota-enforcement-dod-batch-idempotency-timeout`

The system **MUST** enforce envelope idempotency under the established scope `IdempotencyScope { tenant_id,
operation_type, idem_key }`. An exact envelope replay **MUST** return the stored `BatchDecision` verbatim without
re-invoking the Engine and without a second counter effect; a divergent payload **MUST** return
`IDEMPOTENCY_PAYLOAD_MISMATCH` (409) leaving the original record untouched. Each item **MUST** carry its own
idempotency key and is a debit under it: an applied item **MUST** write a `debit` charge under that key, and items
share the key space of single debits: a batch with an item key that already names a `debit` charge or the
idempotency record of a denied debit **MUST** be rejected as a whole with `IDEMPOTENCY_PAYLOAD_MISMATCH`, also when
that record is committed while the batch is evaluated: the item keys **MUST** be checked again in the transaction
that writes the charges. The system **MUST** enforce the batch-level evaluation
timeout as a single operator-configurable flat duration (deployment-default 250 ms) that supersedes per-Policy
timeouts for the batch as a whole; a timeout fire **MUST** surface a canonical `DeadlineExceeded` error with `reason =
"BATCH_TIMEOUT"` carried in the envelope, with no counter mutations, and a retry under the same envelope key is
replay-safe.

**Implements**:
- `cpt-cf-quota-enforcement-flow-batch-debit`
- `cpt-cf-quota-enforcement-algo-batch-envelope-evaluation`

**Constraints**: `cpt-cf-quota-enforcement-constraint-security-context`

**Touches**:
- API: no new endpoint (rides the batch-debit path)
- DB: `cpt-cf-quota-enforcement-db-schema` (`idempotency_records`)
- Entities: `IdempotencyRecord`, `BatchDecision`

## 6. Acceptance Criteria

- [ ] An all-`Allowed` atomic batch applies exactly the union of the per-item `debit_plan`s in one transaction: every
  named Quota moves by its planned amount, unnamed Quotas never move, and the response is a batch-level `Allowed`
  `BatchDecision` with per-item Decisions preserving submission order (concurrency integration test)
- [ ] Running batch state is observed per item, verified end-to-end with the PRD §9 fixture: on
  `Quota Q (cap=800, consumed=0)`, `batch_debit(mode=atomic, items=[{metric=M, amount=500}, {metric=M, amount=500}])`
  returns batch-level `Denied` (item 1 `Allowed` against remaining 800, item 2 `Denied` against remaining 300) and no
  mutation is persisted
- [ ] Any `Denied` item yields a batch-level `Denied` verdict as an HTTP 200 body with per-item statuses for
  diagnostic purposes only and every counter unchanged; an exact replay of that envelope key returns the original
  `Denied` verdict
- [ ] Any item with `amount <= 0` fails the envelope with `INVALID_AMOUNT` naming the offending item index, regardless
  of `mode`, before idempotency lookup: no envelope or per-item idempotency record, no operation-log entry, no counter
  change
- [ ] A batch over the maximum size (default 100, operator-configurable) fails with `BULK_TOO_LARGE` before any PDP
  call, a replay included; `mode = independent` fails with `NOT_YET_IMPLEMENTED` (501)
- [ ] An exact replay of a committed envelope returns the stored `BatchDecision` verbatim without re-invoking the
  Engine and without a second counter effect; a divergent payload under the same envelope scope fails with
  `IDEMPOTENCY_PAYLOAD_MISMATCH` (409) leaving the original record untouched
- [ ] Each applied item writes a `debit` charge under its key, returnable and rolled back like a single debit's; a
  single debit that reuses an item's key gets the item's result with the same payload and
  `IDEMPOTENCY_PAYLOAD_MISMATCH` with another; the fingerprint of an item's charge is the fingerprint of a single
  debit with the item's tenant, subjects, metric object, and amount, and it does not include the envelope key
- [ ] A batch whose evaluation exceeds the batch-level timeout (a single operator-configurable flat duration,
  deployment-default 250 ms, superseding per-Policy timeouts) fails with canonical `DeadlineExceeded` and
  `reason = "BATCH_TIMEOUT"` in the envelope, mutating nothing; a retry with the same envelope key is re-evaluated
  (replay-safe)
- [ ] An item targeting a Quota on a `Direct`-classified metric fails the envelope with `METRIC_NOT_QUOTA_GATED` and
  persists nothing; an exact replay of an envelope stored before the metric became `Direct` returns the stored
  decisions
- [ ] Decision-shaped fields injected into a batch request or any of its items are silently ignored on both fresh and
  replay paths (adversarial integration test of the PRD §3.4 trust boundary)
- [ ] The feature reuses the existing pipeline instruments and stage spans unchanged: no new metric instrument, label
  dimension, or per-item attribution appears in the scrape (PRD §5.16 closed catalogue)

## 7. Additional Context (optional)

- **Pipeline extension boundary** (DECOMPOSITION §2.13): the `EvaluationOrchestrator` is established by the
  consumption-operations feature; this feature only extends it. The envelope evaluation reuses the canonical pipeline
  stages; the differences are the union locked read (one locked read over all items' applicable Quotas) and the
  sequential per-item Engine loop. Subject resolution, the Engine boundary, and the idempotency replay algorithm are
  consumed unchanged and never re-specified here.
- **Upstream alignment items (tracked upstream prerequisites)**:
  - PRD §5.7 ("replay of the same envelope key returns the original outcome") together with the §5.8 replay-durability
    rule points to persisting the `Denied` envelope outcome, matching the single-debit precedent where a `Denied`
    Decision persists its idempotency record with an empty plan. The DESIGN batch sequence draws the idempotency
    persist only in the all-items-succeed branch. This document follows the PRD reading and commits the `Denied`
    record through `apply_batch_debit` with an empty union; the sequence alignment, including the transactional
    placement of the `Denied` persist, is a tracked upstream DESIGN item.
  - PRD §5.8 defines idempotency-record attribution as the singular `engine_id`, `policy_id`, `policy_version` of one
    Decision, while Policy selection is per metric scope and one envelope can span several Policies. This document
    records attribution per item inside the `BatchDecision` blob; the record-level multi-Policy attribution shape is a
    tracked upstream DESIGN item.
  - PRD §5.16 and the DESIGN cardinality constraint permit an `operation` label dimension with `batch_debit` among its
    values, but no instrument in the DESIGN §4.1 catalogue carries an `operation` label, and attaching one to the
    existing pipeline instruments would add a label dimension. This document therefore claims no
    `operation = batch_debit` labeling; an `operation` dimension on the pipeline instruments is a tracked upstream
    DESIGN item.
  - DESIGN places `batch_debit` on `QuotaEnforcementService` and the DECOMPOSITION §2.7 API list carries the endpoint,
    but the §2.13 sharer list for that component names only consumption-operations and snapshot-reads. This document
    anchors delivery on the endpoint and the §2.7 allocation; the sharer-list alignment is a tracked upstream
    DECOMPOSITION item.
  - The DESIGN sequence's annotation places the per-item evaluation loop inside the `apply_batch_debit` call, while
    the `EvaluationOrchestrator` component contract keeps Engine invocation in the orchestrator and counter-mutation
    mechanics in the storage plugin. This document keeps Engine invocation with the orchestrator, running inside the
    single storage transaction; the diagram alignment is a tracked upstream DESIGN item.
  - DESIGN pins no dedicated storage location for the two operator-configurable batch settings (maximum batch size and
    batch-level timeout); bootstrap seeds "default config-table rows" generically. No new config table is defined
    here.
- **Deliberately unpinned behavior**: PRD §5.7 pins ordering only for `INVALID_AMOUNT`: it fires before any item
  evaluation and before the idempotency lookup. The timing of the size and `mode` checks is this document's
  implementation choice. The size check runs before admission, so an oversized batch costs no PDP call. The trade-off:
  after an operator lowers the maximum batch size, a retry of a larger batch committed within the idempotency
  retention gets `BULK_TOO_LARGE` instead of its stored outcome, and a caller that then splits it under new keys
  debits it twice. Lower the limit only when no larger batch is still being retried. The `mode` check runs after the
  replay short-circuit. The PRD also does not state whether items after the first failing item are still
  evaluated for diagnostics; that choice is left to the implementation, and no test may depend on it.
- **No NFR ownership**: the DECOMPOSITION NFR allocation assigns the hot-path NFRs to the consumption-operations
  feature; this feature adds no NFR promise. The worst-case batch latency bound follows from
  `cpt-cf-quota-enforcement-fr-batch-debit` itself (the flat timeout together with the maximum batch size); adaptation
  to load is the caller's concern (client-side retry and batch splitting).
- **Rust contract notes**: the batch-level deadline is enforced in two parts, because a tokio timeout is observed only
  at an await point and the Engine call is synchronous and I/O-free: a tokio timeout wraps the await-bearing stages of
  the envelope evaluation future, and the synchronous per-item loop checks the armed deadline between items
  (`inst-bev-deadline`), returning `DomainError::BatchTimeout` cooperatively. When the deadline trips, the transaction
  is dropped un-committed and the backend rolls the envelope back, so cancellation safety rests
  on the transaction lifecycle rather than on ad-hoc cleanup. Per-item evaluation is strictly sequential inside one
  task, and the running batch state is confined to the transaction and the orchestrator-held `EvaluationContext`, so
  no shared mutable state crosses a task boundary and no in-process lock is held across an await point. The Engine
  call itself stays synchronous and I/O-free per the resolution-policy-engine feature. `BatchDebitRequest`,
  `BatchItem`, and `BatchDecision` are Send + Sync compatible plain data.
- **Test layering**: envelope validation arms and their normative "before" clauses get unit tests; running batch
  state, envelope replay, payload mismatch, the `Direct`-metric rejection, and the trust boundary get integration and
  adversarial tests against the storage plugin; the atomicity concurrency test named in section 6 is an integration
  test against the storage plugin, and the timeout drill named in section 6 is an end-to-end test.
- **Non-applicable review domains**: UX/accessibility is not applicable; there is no user-facing surface. Data
  protection inherits the PRD §6.2 operational-data rules through the idempotency and operation-log retention owned by
  the consumption-operations feature; this feature adds no new data category.
