---
description: "Mechanisms that the License Manager PRD leaves to DESIGN, each tied to the requirement it serves. Input only; it adds no requirement."
---
# License Manager: inputs for DESIGN


<!-- toc -->

- [1. Making a change across two gears safe to retry](#1-making-a-change-across-two-gears-safe-to-retry)
- [2. Order of steps](#2-order-of-steps)
- [3. Errors and retries](#3-errors-and-retries)
- [4. Concurrency](#4-concurrency)
- [5. Alerts for unfinished changes](#5-alerts-for-unfinished-changes)
- [6. Audit](#6-audit)
- [7. Authorization of system work](#7-authorization-of-system-work)
- [8. Tenant deletion and users who leave](#8-tenant-deletion-and-users-who-leave)
- [9. BSS adapter](#9-bss-adapter)
- [10. Dates, validity windows and expiry](#10-dates-validity-windows-and-expiry)
- [11. Periodic check and repair](#11-periodic-check-and-repair)
- [12. Later phases](#12-later-phases)
- [13. Read fields](#13-read-fields)
- [14. Not carried forward](#14-not-carried-forward)

<!-- /toc -->

This file collects mechanisms that the [PRD](./PRD.md) does not state. The PRD keeps the outcomes; DESIGN decides how to meet them.

- This is input only. It adds no requirement and defines no ID. Where an item and the PRD differ, the PRD applies.
- It is not a CF Studio artifact. DESIGN.md (planned) takes over each item it adopts.
- Each section names the PRD requirements it serves.
- An item marked **Open** is a choice that DESIGN still has to make.
- Sibling requirement ids such as QE-U04 or LE-U01 refer to the `UPSTREAM_REQS.md` of that gear, listed in PRD §10.2.

## 1. Making a change across two gears safe to retry

Serves `cpt-cf-license-manager-nfr-correlated-outcome`, `cpt-cf-license-manager-fr-unfinished-changes`, `cpt-cf-license-manager-fr-apply-to-gears` and `cpt-cf-license-manager-fr-idempotency-audit`.

- **No joint commit.** The two gears cannot apply one change together. Each Grant and Quota holds its earlier or its new value until the change finishes.
- **Validate first.** Validate the whole change against fresh reads from both gears before any step. A validation failure changes nothing. The gears' own checks at write time stay final.
- **Durable intent.** Record the intent of a change before the first gear call. A restart then resumes the change. The audit entry goes into the same transaction (§6).
- **Correlation id.** Every gear call of a change carries the change's correlation id.
- **Read before create.** Before a create, read whether the Grant or Quota of that set and Entitlement already exists. A repeated request then creates no second one.
- **Link to the set.** Each Grant and Quota must be traceable to its set and Entitlement. **Open:** which field in each gear carries that link.
- **Pack calls.** license-enforcement mutations accept an idempotency token. Derive the token from the correlation id and the step.
- **Quota calls.** Send every Quota write through the quota-enforcement bulk envelope. It has an idempotency key and replays the stored result. The single create call has no key.
- **No version check on a Quota patch.** A Quota patch has no version check today. License Manager must therefore be the only writer of its Quotas (QE-U03).
- **Batches.** A bulk envelope is all-or-nothing per tenant and holds at most 500 items; the default is 50. A change for 1,000 users is split into batches, and each user's outcome is reported. This serves `cpt-cf-license-manager-fr-seat-bulk` and `cpt-cf-license-manager-fr-share-bulk`.
- **No bulk bind.** license-enforcement has no bulk bind. Seats are bound and unbound one at a time.
- **Keeping bindings through a change.** A change that keeps an Entitlement's id uses the license-enforcement replace and names the replaced Grant for each successor. The bindings then move to the successor.
- **Open: undoing an applied Pack replacement.** A replace that license-enforcement applied has ended the earlier Pack. If quota-enforcement then rejects its step by a business rule, the change must leave nothing. DESIGN decides how: validate the Quota step first, or replace back to the earlier content.

## 2. Order of steps

Serves `cpt-cf-license-manager-nfr-correlated-outcome`, `cpt-cf-license-manager-nfr-concurrency-safety`, `cpt-cf-license-manager-fr-split-cap` and `cpt-cf-license-manager-fr-child-disable`.

- **Removals before additions.** Apply removals and reductions before additions and increases. A moment in which neither value applies then fails closed.
- **Giving side first.** For a delegation, lower the parent's Quota before the child's Quota is created or raised.
- **Child side off before the parent is raised.** This holds for a decrease, a Reclaim and an end. First lower or deactivate the child's Quota and recall its sub-grants. Confirm both by a read. Only then raise the parent's Quota.
- **No timer.** No time limit raises the parent's Quota while the child's side is still on.
- **One order per Quota.** Writes to one Quota go in the order in which their changes were accepted.
- **Raise exactly once.** The parent raise after a child deletion and the parent's own revoke must not both act. The raise is skipped once a revoke of the parent's set is recorded.
- **Deletion order.** The account-management gear deletes a tenant only when it has no children left. The child's deletion work therefore runs before the parent's.

## 3. Errors and retries

Serves `cpt-cf-license-manager-fr-unfinished-changes` and `cpt-cf-license-manager-nfr-dependency-outage`. One rule covers every case.

- **A named business rejection** is the only answer that rejects a change. It is not retried. License Manager removes what the change already applied, and reports the rejection once nothing remains. An example is the quota-enforcement refusal of a cap below consumption (`CAP_BELOW_CONSUMED`).
- **Every other failure is retried**, with no limit on the number of tries. This covers an unavailable gear, a timeout, a `ServiceUnavailable` answer, an authorization failure of License Manager's own identity and an unknown error. An error without a named business code belongs here.
- **Work that never ends as rejected.** Revoke, suspend, cleanup and system work are never rejected. System work is tenant deletion, users who leave, and repairs by the periodic check. If a gear answers such a step with a business rejection, License Manager reads the state again and retries.
- **Already done counts as done.** A step that the gear reports as already done is complete. A version conflict is read again and retried with the current version.
- **PDP failures inside a gear.** The gears report a PDP failure as `ServiceUnavailable`. It is retried like any other outage. License Manager runs no PDP health probe and keeps no outage state.
- **Open:** the list of named business rejections per gear, and the retry schedule with its backoff.

## 4. Concurrency

Serves `cpt-cf-license-manager-nfr-concurrency-safety`, `cpt-cf-license-manager-fr-one-capacity-rule`, `cpt-cf-license-manager-fr-set-revoke` and `cpt-cf-license-manager-nfr-set-latency`.

- **Lock keys and order.** DESIGN needs one table of the keys that each write operation and each piece of system work takes, and their order. **Open.**
- **One-capacity check.** The check across all sets of a tenant is serialized per tenant and Metric.
- **Counting accepted changes.** A change that is accepted and not yet applied already counts for the next request. A rejected change stops counting once nothing of it remains.
- **Revoke comes first.** A revoke is accepted without waiting for a lock that a running change or a validation holds. The running change stops.
- **Effects of a stopped change.** A stopped change can have gear calls in flight, or a lost reply. The revoke removes what they leave. The periodic check finds a late effect, and the revoke of that set removes it.
- **Validation limits.** Each validation read has a timeout, and the whole validation has a limit. A validation past its limit changes nothing and ends with a retryable result. It uses up neither the idempotency key nor the BSS revision.
- **Gear-write timeouts** must fit inside the revoke bound of 5 minutes.
- **Open:** how "no check and no new debit succeeds" is observed for the revoke latency, counted from the request.

## 5. Alerts for unfinished changes

Serves `cpt-cf-license-manager-nfr-unfinished-change-alerts` and `cpt-cf-license-manager-fr-unfinished-changes`.

- **Health signal.** Each unfinished change is exposed as a metric or health signal. It names the tenant, the set, the step and the gear that owns the step.
- **Routing.** Platform alerting routes the signal by the owning gear to that gear's on-call. License Manager does not page anyone itself.
- **Limits.** The signal turns into an alert after 15 minutes for a revoke or suspend, and after 1 hour for any other change. A second measure counts changes unfinished after 24 hours.
- **Clearing.** The signal clears when the step succeeds. License Manager offers no verb to acknowledge, confirm or close it.
- **Steps in a deleted tenant.** The gears may refuse writes and reads in a tenant reported as `deleted`. Until QE-U05, LE-U02 and AZ-U02 are accepted, such a step stays unfinished and alerted.
- **Open:** the signal names, the routing labels and the repeat interval, agreed with platform alerting.

## 6. Audit

Serves `cpt-cf-license-manager-fr-idempotency-audit` and `cpt-cf-license-manager-fr-visibility`.

- **Written with the change.** The audit entry is recorded in the same transaction as the change. A candidate is a transactional outbox, as the license-enforcement DESIGN uses. The platform audit target owns storage, tamper evidence and retention.
- **Rejected attempts** are recorded the same way. If that write fails, the request fails with a retryable error.
- **Completeness** is measured from delivery to the audit target.
- **Parent visibility (Phase 4).** A parent may read entries about a child only through a visibility filter in the audit target. Without that filter, no child entry is returned.
- **Open:** erasing user ids in audit entries without breaking tamper evidence. It depends on the audit target (PRD §13, question 7).

## 7. Authorization of system work

Serves `cpt-cf-license-manager-fr-authorization`.

- **Service identity.** System work runs under a service-to-service security context with License Manager's identity. It passes the normal PDP check for the tenant of the trigger. The platform authorization design needs no resolver change for this.
- **Policy content.** The platform policy must grant that identity the named operations per tenant (AZ-U01). The grant must also hold in a deleted tenant (AZ-U02) and in a direct child (AZ-U03).
- **Gear rules.** Each gear still authorizes License Manager's calls by its own rules (QE-U01, LE-U01).
- **Whose context.** Work that an administrator starts uses the administrator's context. Work with no user behind it uses the service identity.
- **Direct binds from Phase 2.** The platform policy then grants binds on License Manager's Grants to License Manager only. This serves `cpt-cf-license-manager-fr-seat-assign`.

## 8. Tenant deletion and users who leave

Serves `cpt-cf-license-manager-fr-data-lifecycle` and `cpt-cf-license-manager-fr-user-lifecycle-cascade`.

- **Status polling.** Until the account-management gear publishes tenant events (AM-U02), each periodic check reads the status of every tenant that has a set. The status `deleted` starts the revokes.
- **Recorded deletion.** License Manager records that the tenant was reported as `deleted`. The account-management gear removes a deleted tenant for good after its own retention, 90 days by default. After that, a not-found answer counts as deleted only for a tenant already recorded as `deleted`.
- **Other not-found answers** start nothing and raise a health signal.
- **Assumption.** The deployed tenant-resolver plugin returns deleted tenants with their status, as the account-management plugin does.
- **Users who leave.** Until AM-U03 is accepted, a periodic comparison with the tenant's user list finds users who left.

## 9. BSS adapter

Serves `cpt-cf-license-manager-fr-desired-grant-apply`, `cpt-cf-license-manager-fr-source-fencing` and `cpt-cf-license-manager-fr-preparation-readiness`.

**Result mapping:**

| State of the change | Result that BSS reads |
|---|---|
| Steps are running or being retried | `pending` |
| Every step has succeeded, also after a retry, and the start time has passed | `applied` |
| Every step has succeeded and the start is in the future | `applied`; reads show the set as scheduled with its start date |
| Rejected by validation or by a named business rejection, and nothing remains | `refused` with a reason |
| A revoke took over the running change | `refused`, naming the revoke |
| Validation could not finish | `refused` as retryable; the revision is not used up |

- **Proposed reasons**, to be registered with BSS:
  - `validation_incomplete` (retryable);
  - `taken_over_by_revoke` (final);
  - `scope_not_supported` (final), for a right whose holder or subject is smaller than the tenant;
  - `set_cleaned_up` (final), for a revision that arrives after the cleanup of an expired set.

  BSS treats an unknown reason as retryable.
- **After a refusal.** BSS sends a higher revision with a new operation id. A refused first revision leaves the source open, so no revoke is needed.
- **Expired sets.** A revision for an expired set is accepted until its cleanup. The Pack is renewed, and the validity window of each Quota is extended. After the cleanup BSS needs a new assignment source.
- **Dependencies.** A dependency is met when any active set of the tenant holds the needed feature. Only an administrator's request is rejected for an unmet dependency. A right from BSS is applied, and reads show a warning.
- **Source records.** A source must never accept a revision older than one it accepted, also after a purge. **Open:** how long the source record is kept.
- **Recovery.** A restore to an earlier point must not reopen an accepted revision. DESIGN defines how source revisions are recovered before BSS requests are accepted again. This serves `cpt-cf-license-manager-nfr-recovery`.
- **One source, one kind.** A license source carries one right (`apply_license_grant` in the BSS design). A quota source carries one quota set (`apply_quota_state`). They are separate calls and separate Entitlement sets, so no join is needed.

## 10. Dates, validity windows and expiry

Serves `cpt-cf-license-manager-fr-set-status`, `cpt-cf-license-manager-fr-expiry-cutoff` and `cpt-cf-license-manager-fr-expiry-cleanup`.

- **Grants.** Each Grant carries the set's start as `not_before` and its end as `expires_at`. `grace_until` stays unset.
- **Quota window end.** quota-enforcement treats the end of a validity window as inclusive today. License Manager writes the end one step earlier, so the end instant is excluded. This stops when QE-U04 is accepted.
- **Phase 1 precondition.** The deployment check confirms that no licensed Metric has a CEL policy. Only the default policy applies the validity window today.
- **Blocking capacity on suspend.** Close the validity window of each Quota of the set, and reopen it on reinstate. On a gated Metric a Quota outside its window admits nothing, and its usage counter stays. Lowering the cap to the used amount is not used. A monthly counter resets and would give a fresh allowance. The lowered cap would also trigger a false threshold warning. **Open:** what closing the window does to open leases, and whether an ended window can be reopened (PRD §13, question 6). QE-U07 asks for a native suspend.
- **Cleanup.** The periodic check starts the cleanup of a set once its retention period has passed. The cleanup revokes the Grants and deactivates the Quotas, and follows the never-rejected rule of §3.
- **Records in the gears.** license-enforcement keeps ended Grants for its own audit. Cleanup ends them and does not delete those records.
- **Leftovers are not duplicates.** Until cleanup, the Grants and Quotas of an expired set stay linked to it. The read-before-create rule of §1 therefore never matches them for a new set.

## 11. Periodic check and repair

Serves `cpt-cf-license-manager-fr-reconciliation`, `cpt-cf-license-manager-nfr-recovery` and `cpt-cf-license-manager-nfr-volumes`.

- **What a run reads.** Each 15-minute run reads the tenant status, and the Pack and Quotas of every set that was changed through License Manager or has unfinished work. It compares the number of Grants per Entitlement and the amount and dates of each Quota. license-enforcement reports Grant counts per Pack and Resource, so no seat Grant is read one by one.
- **Full pass.** A rolling pass covers every set that is not yet cleaned up within 24 hours, at 10,000 tenants with 10 sets each. **Open:** how the pass is spread over the day.
- **Repairs.** A repair goes through the same change path as any other change, with its own correlation id and audit entry.
- **Foreign Quotas.** A licensing Quota that License Manager did not create is reported and never touched. It blocks an issue on that Metric.
- **Phase 1 seat binds.** Bindings that the tenant administrator makes in license-enforcement are expected and are not differences.
- **After a restore.** A set is checked against both gears before its first new change is accepted. Revokes are accepted at once. The full pass may take up to 24 hours.

## 12. Later phases

**Named seats (Phase 2).** Serves `cpt-cf-license-manager-fr-seat-assign` and `cpt-cf-license-manager-fr-seat-views`.

- Seat Grants give the holder bind permission, with no further delegation depth in Phase 1. Root Grants carry no acceptance requirement.
- With several seat Entitlements for one feature, the seat comes from the one that ends latest.
- The check of existing bindings at the start of Phase 2 is one run that is safe to repeat. License Manager keeps no copy of bindings afterwards; it reads them live.

**User shares (Phase 3).** Serves `cpt-cf-license-manager-fr-user-share` and `cpt-cf-license-manager-fr-per-seat-default`.

- A share is a Quota of the user. It becomes a hard limit only when a debit must fit both the user Quota and the tenant Quota (QE-U06).
- **Open:** the `source` of a share Quota. quota-enforcement plans a `tenant_admin` source for a limit per user inside a tenant license. The quota-enforcement owner may prefer it to `licensing`.
- A per-seat default share is applied in the same change as the seat assign, under one correlation id.
- quota-enforcement already refuses a cap below consumption. License Manager checks the same before it writes.

**Delegation (Phase 4).** Serves `cpt-cf-license-manager-fr-child-delegation` and `cpt-cf-license-manager-fr-split-cap`.

- license-enforcement delegates subject Grants only. The capability that delegated seats depend on is therefore issued to the child as a Pack of its own. It is revoked with the last delegated seat. This needs AZ-U03.
- A delegation has the dates of the parent's Entitlement. license-enforcement requires the same of sub-grants.
- Until LE-U05 is accepted, License Manager recalls sub-grants one at a time.
- A delegation to a self-managed direct child is refused until LE-U03 is accepted.
- Warnings about remaining capacity come from quota-enforcement. License Manager sets `notification_thresholds` on each Quota it creates, and quota-enforcement emits the threshold event.
- Suspending a child tenant in the account-management gear does not change its delegation. The parent can still decrease or end it.

**Scheduled changes (Phase 5).** Serves `cpt-cf-license-manager-fr-scheduled-replace`.

- Both gears must hold a change for a later instant (QE-U08, LE-U06). Version records start in this phase.

## 13. Read fields

Serves `cpt-cf-license-manager-fr-read-views` and `cpt-cf-license-manager-fr-seat-views`. Every row carries the set id, the Entitlement id, the dates, the time of the read and a stale label.

- **Seats, per Entitlement:** feature, total, bound, free and, from Phase 4, delegated.
- **Capacity, per Entitlement:** Metric, unit, quota type, period, amount, used and remaining.
- **Shares, per user (Phase 3):** limit, used and remaining.
- **Delegations, per child (Phase 4):** delegated amount, and the child's assigned, used and free totals. No row holds a user id of the child.

## 14. Not carried forward

Earlier drafts of the PRD described the mechanisms below. DESIGN does not build them.

- A human role that confirms, releases or closes failed steps, and any rule that stops automatic retries.
- A time-based release of a delegated amount to the parent while the child's side is still on.
- A catalog store inside License Manager, with its own write contract, seed loader, version and checksum. Types Registry holds the two kinds of data that remain.
- Version records and a held replacement before Phase 5. Phases 1 to 4 keep one current state per set.
- A second record of Packs, Grants or bindings inside License Manager, and a comparison of two such records.
- Taking over Grants or Quotas that License Manager did not create.
- A model that adds up several sources of a user's limit. A user has one share, or the per-seat default.
- A PDP health probe, or a "known PDP outage" state.
- An audit store of its own.
- An alert lifecycle of its own, with acknowledge and close verbs.
