---
description: "Implementation plan for permanent, human-readable subscription numbers in Subscriptions."
---

# Feature: Subscription Number

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Create and recover a numbered subscription](#create-and-recover-a-numbered-subscription)
  - [Read or find a subscription by number](#read-or-find-a-subscription-by-number)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Allocate and preserve the number](#allocate-and-preserve-the-number)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Deliver storage, reads and rollout](#deliver-storage-reads-and-rollout)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-bss-subscriptions-featstatus-subscription-number-implemented`
- [ ] `p1` - `cpt-cf-bss-subscriptions-feature-subscription-number`

**Status:** implementation plan. This document adds no runtime capability.

## 1. Feature Context

### 1.1 Overview

Give each subscription a permanent reference such as `SUB-22244` for lists,
support conversations and exact search. Technical IDs remain the keys used by
commands, relationships, idempotency and event correlation.

### 1.2 Purpose

**Requirements:** `cpt-cf-bss-subscriptions-fr-subscription-number`.

**Principles:** `cpt-cf-bss-subscriptions-principle-idempotent-ordered`.

**Constraints:** `cpt-cf-bss-subscriptions-constraint-tenant-isolation`.

The field is `subscription_number` in REST and storage, and
`subscriptionNumber` in SDK models. The value format and allocation contract
are defined in [DESIGN](../DESIGN.md#subscription-number). Editable display
names, custom prefixes, number assignment by callers and gapless accounting
sequences are outside this feature.

### 1.3 Actors

| Actor | Role |
| --- | --- |
| `cpt-cf-bss-subscriptions-actor-platform-operator` | Finds an authorized subscription from a support reference. |
| `cpt-cf-bss-subscriptions-actor-partner-admin` | Reads and searches subscriptions in their permitted scope. |
| Orders | Recovers the same subscription and number after an uncertain create. |

### 1.4 References

- **PRD:** [Subscription number](../PRD.md#subscription-number).
- **Design:** [Number contract](../DESIGN.md#subscription-number), `cpt-cf-bss-subscriptions-entity-subscription-model`, `cpt-cf-bss-subscriptions-db-subscriptions`.
- **Decision:** [SUB-D-128](../DECISIONS.md#lifecycle-and-commercial-records).
- **Dependencies:** `cpt-cf-bss-subscriptions-feature-foundation` for creation, storage, authorization and reads. The number cannot enable an otherwise gated create.

## 2. Actor Flows (CDSL)

### Create and recover a numbered subscription

- [ ] `p1` - **ID**: `cpt-cf-bss-subscriptions-flow-create-numbered-subscription`

**Actor:** Orders through the authorized create contract.
**Success:** one subscription identity and one permanent number.
**Errors:** the existing create refusals; allocator unavailability or exhaustion
fails without committing a subscription or publishing its number.

1. [ ] - `p1` - Authorize the named ordering tenant and apply the Foundation's replay lookup and create business-identity fence. - `inst-authorize-and-fence`
2. [ ] - `p1` - **IF** the create already committed, return its existing technical ID, stored number and current operation outcome without allocating another number. - `inst-recover-existing-number`
3. [ ] - `p1` - Complete the existing create guards and allocate a number through the database allocator only for a new subscription. - `inst-allocate-for-new-subscription`
4. [ ] - `p1` - Commit the subscription, number, create outcome and existing audit/outbox effects atomically under the same business-identity fence. - `inst-commit-number-with-identity`
5. [ ] - `p1` - **RETURN** the committed identity and number; an uncertain commit is recovered through the existing operation and origin lookup. - `inst-return-committed-number`

### Read or find a subscription by number

- [ ] `p1` - **ID**: `cpt-cf-bss-subscriptions-flow-find-subscription-number`

**Actor:** an authorized reader.
**Success:** list/detail reads expose the stored number; exact search returns
only a subscription visible to the caller.
**Errors:** existing authentication, policy and filter-validation errors.

1. [ ] - `p1` - Authenticate and obtain the existing authorized read scope; a number supplies no authority. - `inst-authorize-number-read`
2. [ ] - `p1` - Validate the exact number filter using the canonical format and the shared list-query rules. - `inst-validate-number-filter`
3. [ ] - `p1` - Query the number and authorization scope together, through the secure repository. Do not fetch globally and authorize afterward. - `inst-query-number-in-scope`
4. [ ] - `p1` - **RETURN** the normal list envelope with the visible match or an empty result. An absent number and a number outside scope have the same result. - `inst-return-scoped-number-result`

## 3. Processes / Business Logic (CDSL)

### Allocate and preserve the number

- [ ] `p1` - **ID**: `cpt-cf-bss-subscriptions-algo-allocate-subscription-number`

**Input:** a guarded new subscription identity and its create transaction.
**Output:** one stored number, or a failed create without partial effects.

1. [ ] - `p1` - Obtain the next positive integer from the database-owned allocator defined in DESIGN; never derive it from a row count, wall clock or in-process counter. - `inst-read-durable-number-allocator`
2. [ ] - `p1` - Format the candidate with the canonical `SUB-` prefix and decimal suffix, and store it under the unique and immutable constraints. - `inst-store-canonical-number`
3. [ ] - `p1` - **IF** allocation, uniqueness or range validation fails, abort the create transaction. Report an operational error through existing diagnostics without retrying indefinitely or using an unnumbered fallback. - `inst-abort-failed-allocation`
4. [ ] - `p1` - Recover a concurrent winner through the Foundation's business-identity replay path; retain its number. - `inst-recover-concurrent-winner`
5. [ ] - `p1` - Preserve the number through activation, renewal, suspension, cancellation and archive. Never release an issued number for another subscription. - `inst-preserve-number-for-lifetime`

## 4. States (CDSL)

The number adds no lifecycle state. It is assigned in the initial subscription
commit and remains unchanged in every state of the existing lifecycle machine.
A refused create has no published subscription number.

## 5. Definitions of Done

### Deliver storage, reads and rollout

- [ ] `p1` - **ID**: `cpt-cf-bss-subscriptions-dod-subscription-number`

**Implements:** `cpt-cf-bss-subscriptions-flow-create-numbered-subscription`,
`cpt-cf-bss-subscriptions-flow-find-subscription-number`,
`cpt-cf-bss-subscriptions-algo-allocate-subscription-number`.

**Touches:** the subscription aggregate and create transaction, PostgreSQL and
SQLite migrations, SDK read/create outcomes, REST response DTOs and the list
filter allowlist. Commands and relationship keys continue to use technical IDs.

Implementation order:

1. [ ] - `p1` - Add the database allocator, stored number, uniqueness and immutability protections; update schema inventories and migration fixtures on both supported backends. - `inst-deliver-number-storage`
2. [ ] - `p1` - Integrate allocation after replay and create guards, within the existing atomic create protocol. Add lost-response, concurrency and rollback fixtures. - `inst-deliver-number-creation`
3. [ ] - `p1` - Expose the stored number in SDK create outcomes and subscription list/detail models, project it to REST, and allow exact equality filtering and selection. Publish generated schema examples and consumer compatibility tests. - `inst-deliver-number-reads`
4. [ ] - `p1` - For a fresh installation, create the required constraints before writes. If a runtime predates this feature, inventory its stored subscriptions and schema before migration; serialize new creates with the backfill, allocate only for identities without a number, and make the job restartable. - `inst-deliver-number-rollout`
5. [ ] - `p1` - Preserve historical snapshots, receipts and published events. Enrich reads of older records from the immutable identity-to-number mapping instead of rewriting their evidence; keep technical-ID-only consumers compatible. - `inst-preserve-historical-evidence`
6. [ ] - `p1` - Verify the migration before requiring the field in every response. Keep issued numbers and allocator state on application rollback; refuse a destructive down-migration once numbers exist. Restore both consistently before reopening writes. - `inst-preserve-numbers-on-rollback`
7. [ ] - `p1` - Run the acceptance matrix on PostgreSQL and SQLite, measure create contention against the existing lifecycle latency target, and verify exact lookup uses an index within the authorized query. - `inst-verify-number-acceptance`

No new dependency, permission, public create route, metric with number labels,
or compile-time typestate guarantee is introduced. Existing operational error
reporting covers allocator failure. The feature remains unchecked until runtime
and contract evidence exists; document validation alone does not complete it.

## 6. Acceptance Criteria

| Case | Required result |
| --- | --- |
| Fresh create | A required `subscription_number` such as `SUB-22244` accompanies the technical ID in create recovery and list/detail reads. |
| Replay or lost response | The same operation or origin recovered under another transport key returns the original number without another subscription. |
| Concurrent create | The same business identity has one number; distinct identities, including in different tenants, never share a number. |
| Failed create | No partial subscription, receipt or outbox effect and no published candidate number; gaps are allowed. |
| Lifecycle changes | Activation, changes, renewal, suspension, cancellation and archive retain the number; a new subscription gets another. |
| Direct mutation attempt | A caller-supplied number is rejected; database constraints reject changing or duplicating a stored number. |
| Exact search | An authorized exact filter finds the subscription through an indexed query; unrelated visible subscriptions are excluded. |
| Tenant isolation | A number outside scope and an absent number both produce an empty filtered list; policy failures retain existing error semantics. |
| Boundaries | Numbers have no leading zeros; the suffix can grow beyond five digits. Invalid filters follow query validation; allocator exhaustion fails without wraparound. |
| Rollout and restore | Backfill resumes without changing assigned numbers; concurrent creates cannot collide; old evidence remains immutable; rollback retains issued numbers and allocator state. |
| Compatibility | SDK/REST naming, generated schemas and old technical-ID consumers agree; no event routing or foreign key changes to use the number. |
