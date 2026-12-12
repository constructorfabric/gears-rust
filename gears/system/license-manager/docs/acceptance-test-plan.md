---
description: "Acceptance checks for each functional and non-functional requirement of the License Manager PRD, grouped by phase."
---
# License Manager PRD: acceptance test plan


<!-- toc -->

- [General](#general)
- [Phase 1](#phase-1)
  - [Entitlements and Entitlement sets](#entitlements-and-entitlement-sets)
  - [Provisioning from BSS](#provisioning-from-bss)
  - [Administrator issue and change](#administrator-issue-and-change)
  - [Suspend, reinstate, revoke and expiry](#suspend-reinstate-revoke-and-expiry)
  - [Keeping both gears in step](#keeping-both-gears-in-step)
  - [Reads](#reads)
  - [Authorization and audit](#authorization-and-audit)
  - [Non-functional requirements of Phase 1](#non-functional-requirements-of-phase-1)
- [Phase 2](#phase-2)
  - [Named seats](#named-seats)
  - [Vendor attributes, lifecycle events and cross-tenant list](#vendor-attributes-lifecycle-events-and-cross-tenant-list)
  - [Non-functional requirements of Phase 2](#non-functional-requirements-of-phase-2)
- [Phase 3](#phase-3)
- [Phase 4](#phase-4)
- [Phase 5](#phase-5)

<!-- /toc -->

This plan holds the acceptance checks for each requirement of the [License Manager PRD](PRD.md). PRD §9 keeps the business-level criteria.

- Each check cites the requirement it tests. Every FR and NFR of the PRD has at least one check.
- The PRD is normative. Where a check and the PRD differ, the PRD applies and the check is corrected.
- A check states an outcome that a test can observe. Worked scenarios with data belong in the feature test plans (planned).
- Times such as 15 minutes, 1 hour, 24 hours and 30 days are the PRD's defaults.
- Phases are those of PRD §4.1. A check runs at the exit of the phase it names.

## General

- [ ] Goals (PRD §1.3): each goal is measured as stated there. Audit completeness compares the accepted and rejected attempts with the entries in the audit target.

## Phase 1

### Entitlements and Entitlement sets

- [ ] Phase 1, `cpt-cf-license-manager-fr-entitlement-kinds`: a request with an Entitlement that lacks a required attribute of its kind is rejected as a whole.
- [ ] Phase 1, `cpt-cf-license-manager-fr-entitlement-kinds`: a change that keeps an Entitlement's id keeps its seat bindings, its Quota and its usage. A change that drops the id removes the Entitlement. A new id starts with no bindings and no usage.
- [ ] Phase 1, `cpt-cf-license-manager-fr-entitlement-kinds`: a change of kind, Resource, Metric, quota type or period under the same id is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-recipients`: no Phase 1 operation hands an Entitlement to a user, a group or a child tenant. The checks for later phases repeat this requirement where they add operations.
- [ ] Phase 1, `cpt-cf-license-manager-fr-sets-per-tenant`: a second assignment source for a tenant creates a second Entitlement set and a second Pack. Revoking the first set leaves the Grants, bindings and Quotas of the second unchanged.
- [ ] Phase 1, `cpt-cf-license-manager-fr-sets-per-tenant`: a set issued by an administrator and a set from BSS exist side by side in one tenant. A change, suspend or reinstate from a caller that is not the set's source is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-one-capacity-rule`: a request that would give a tenant two capacity Entitlements for one Metric and period with overlapping dates is rejected. This holds across sets and sources.
- [ ] Phase 1, `cpt-cf-license-manager-fr-one-capacity-rule`: of two such requests sent at once, exactly one is accepted. Expired and revoked sets do not count, so a new set for the same Metric is accepted after an expiry.
- [ ] Phase 1, `cpt-cf-license-manager-fr-one-capacity-rule`: two seat Entitlements for one feature are accepted, also in two sets. The tenant's seats for that feature add up.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reference-validation`: a reference that is missing, inactive, not available to the tenant or of the wrong base type rejects the whole request.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reference-validation`: a capacity Entitlement carries the unit, quota type and period that are registered for its Metric.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reference-validation`: an existing Entitlement keeps working after its app is uninstalled. A new Entitlement against the inactive type is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-licensing-types`: a dependency counts as met when any active set of the tenant holds the needed feature. An administrator's request that leaves a dependency unmet is rejected. A set whose Resource-to-Metric link is missing or ambiguous is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-licensing-types`: a right from BSS with an unmet dependency is applied, in any order of arrival. Reads show the unmet dependency as a warning.
- [ ] Phase 1, `cpt-cf-license-manager-fr-licensing-types`: a caller can read what a feature needs before it submits a set. A dependency or link instance that is newly registered in Types Registry applies with no License Manager change.

### Provisioning from BSS

- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: BSS sends a purchase as three assignment sources: one capability, 10 seats and one quota set. Three Entitlement sets, two Packs and one licensing Quota exist. Each result reads `pending` and then `applied`.
- [ ] Phase 1, `cpt-cf-license-manager-fr-entitlement-kinds`: a right that BSS sends for a scope smaller than the tenant is refused with a typed reason.
- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: `applied` is returned only after every step has succeeded in both gears. This also holds when a step succeeded on a retry.
- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: a set with a future start reads `applied` once its steps have succeeded. Reads show it as scheduled with its start date, and no alert is raised for it.
- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: after a `refused` result, nothing of the request remains in either gear.
- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: posture Restricted suspends the set, a return to Granted reinstates it, and Revoked revokes it. Restricted for a quota source blocks new use and keeps usage.
- [ ] Phase 1, `cpt-cf-license-manager-fr-source-fencing`: a revision for an expired set is accepted until its cleanup and refused after it.
- [ ] Phase 1, `cpt-cf-license-manager-fr-desired-grant-apply`: after a lost reply, BSS reads the result of its operation. A resend creates no second set.
- [ ] Phase 1, `cpt-cf-license-manager-fr-source-fencing`: a revision older than an accepted one is refused. A repeat of the same revision and content returns the saved result. Different content under the same revision is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-source-fencing`: after a revoke, a later revision for the source is refused, and access is not restored.
- [ ] Phase 1, `cpt-cf-license-manager-fr-source-fencing`: a revision that was refused only because validation could not finish is not used up. A resend of it is processed again.
- [ ] Phase 1, `cpt-cf-license-manager-fr-source-fencing`: a BSS service principal other than the one that created a source can neither change nor read that source.
- [ ] Phase 1, `cpt-cf-license-manager-fr-preparation-readiness`: a set created as preparation is usable at once. Its readiness reads `pending`, and `ready` only when every Grant and Quota of the set is in place.
- [ ] Phase 1, `cpt-cf-license-manager-fr-preparation-readiness`: an activation continues the same set. After a cleanup revoke by BSS the readiness reads `withdrawn`. A rejected preparation reads `failed`.

### Administrator issue and change

- [ ] Phase 1, `cpt-cf-license-manager-fr-set-issue`: a set is issued only to an active tenant, with a reason. A suspended tenant, a deleted tenant and a tenant whose status cannot be read are each rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-issue`: an issue to a self-managed (barrier) tenant is rejected with its own typed reason.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-issue`: the tenant already holds a licensing Quota on one of the set's Metrics that License Manager did not create. The issue is rejected and changes nothing. The same holds for a set that BSS creates.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-change`: a change based on an old revision is rejected. An accepted change replaces the current state as a whole and raises the revision.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-change`: a change that lowers a capacity amount below what is used is rejected and names the shortfall. So is a change that leaves fewer seats than are bound.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-change`: removing a capacity Entitlement that has usage or leases is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-change`: a longer end date is accepted for a scheduled, active or suspended set, and a suspended set stays suspended. A longer end date for an expired set is accepted until its cleanup; the set is then active again with the same bindings and usage. A change to a revoked set is rejected. A new start date is accepted only before the set has started.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-change`: a Metric was removed or its type is inactive. A resize of its Entitlement and a longer end date for its set are rejected with a typed reason, and reads flag that Entitlement. Removing the Entitlement is accepted. After a new version of the Metric type, a resize and a longer end date are still accepted. While a capacity Entitlement is being removed, no new lease starts under it.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-issue`: a change for a tenant that became self-managed after the issue is refused with the typed reason. Suspend and revoke of its sets still work.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-status`: scheduled, active and expired follow the dates, with no timer and no change to stored data. A set is active when `effective_from ≤ now < effective_until`.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-status`: revoked is final, and expired is final once the cleanup has run. Suspended appears only after a suspend, and ends only by reinstate, revoke or expiry.

### Suspend, reinstate, revoke and expiry

- [ ] Phase 1, `cpt-cf-license-manager-fr-set-suspend-reinstate`: after a suspend, license checks for the set's capability and seat Entitlements fail. After a reinstate, the same users hold the same seats again.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-suspend-reinstate`: a suspended set still expires at its end date. Its Quotas are unchanged during the suspension.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-suspend-reinstate`: a suspend blocks new debits and leases under the set's Quotas, and usage is unchanged. After reinstate the same used amount is shown, with no fresh allowance. A set that holds only capacity can be suspended.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-suspend-reinstate`: a tenant holds two active sets that cover one feature. After a suspend of one set, a license check for that feature still passes through the other.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-revoke`: a revoke is accepted at once, whatever the set's status, also while a change of the set runs. That change stops, and none of its effects remains once the revoke is complete.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-revoke`: after a revoke the set's Grants are revoked, its Quotas are deactivated, and leases under them have ended. No step of the revoke is undone. Usage above zero does not block a revoke.
- [ ] Phase 1, `cpt-cf-license-manager-fr-set-revoke`: an administrator with the issue permission revokes a set that BSS created. The source is closed, and a later revision from BSS is refused.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cutoff`: at `effective_until` and after, both gears refuse license checks, new debits and new leases under the set. License Manager makes no call, and the check passes with License Manager stopped.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cutoff`: no Grant carries a grace value. A set with a future start admits nothing before its start, and becomes usable at its start with no call.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cutoff`: a lease taken before the cutoff can still be committed after it, up to its reserved amount.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cutoff`: the deployment check for Phase 1 confirms that no licensed Metric has a CEL policy in quota-enforcement.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cleanup`: before cleanup, the Grants and Quotas of an expired set admit nothing, and its seat bindings authorize nothing. A new set for the same Metric is accepted, and the old Quota is not reported as a duplicate.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cleanup`: after the retention period (30 days by default, set per deployment) the expired set's Grants are revoked and its Quotas are deactivated. The periodic check then no longer reads the set.
- [ ] Phase 1, `cpt-cf-license-manager-fr-expiry-cleanup`: the source revokes an expired set before the retention period ends. The cleanup runs at once, and the set still reads Expired.

### Keeping both gears in step

- [ ] Phase 1, `cpt-cf-license-manager-fr-apply-to-gears`: each set has exactly one Pack in force, with one tenant-wide Grant per capability Entitlement and one unbound Grant per seat. Each capacity Entitlement has one licensing Quota of the tenant.
- [ ] Phase 1, `cpt-cf-license-manager-fr-apply-to-gears`: every Grant and Quota carries the set's dates and can be traced to its set and Entitlement. A repeated request creates no second Pack, Grant or Quota.
- [ ] Phase 1, `cpt-cf-license-manager-fr-apply-to-gears`: the tenant administrator can bind the seat Grants in license-enforcement. License Manager changes no Grant or Quota that it did not create.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: a failure is injected at each step in turn: a timeout, an unavailable gear, an authorization failure of License Manager's identity and an unknown error. Each is retried until the change is applied.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: retries continue after the alert limit has passed. When the cause is fixed, the change finishes with no action by a person.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: a named business rejection from a gear ends the change as rejected. What the change already applied is removed, and the rejection is reported only once nothing remains.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: a revoke, a suspend, a cleanup and system work never end as rejected, whatever a gear answers.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: while a change is unfinished, reads name each Grant and Quota that is not yet at its target.
- [ ] Phase 1, `cpt-cf-license-manager-fr-unfinished-changes`: while a revoke is unfinished, the set reads "revoke in progress" and a change to it is rejected. Changes to the tenant's other sets, and a new set for the tenant, are accepted.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reconciliation`: a Grant or Quota of a set is removed directly in a gear, or its amount is changed. For a set that License Manager changed since the last run, the check recreates or resets it within one interval. For an untouched set, the full pass does so within 24 hours. Each repair is audited as a system action.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reconciliation`: a leftover Grant or Quota of a revoked or cleaned-up set is removed. A difference in a set that changed or has unfinished work is visible in reads within one interval. A full pass over all sets finishes within 24 hours at the planning volumes. The check compares the number of Grants per Entitlement and the amount and dates of each Quota, not every seat Grant.
- [ ] Phase 1, `cpt-cf-license-manager-fr-reconciliation`: a seat bind by the tenant administrator in license-enforcement is not reported as a difference. A licensing Quota that License Manager did not create is reported and never changed.
- [ ] Phase 1, `cpt-cf-license-manager-fr-data-lifecycle`: the account-management gear reports a tenant as `deleted`. Within one check interval the revokes of all its sets are started and its BSS sources are closed. This includes scheduled and suspended sets.
- [ ] Phase 1, `cpt-cf-license-manager-fr-data-lifecycle`: a not-found answer or a failed status read starts no revoke.
- [ ] Phase 1, `cpt-cf-license-manager-fr-data-lifecycle`: a gear keeps refusing a step in the deleted tenant. The step is retried, the owning on-call is alerted, and the revoke never ends as rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-data-lifecycle`: License Manager's records about users hold only opaque user ids, and an erasure request removes them.

### Reads

- [ ] Phase 1, `cpt-cf-license-manager-fr-read-views`: the read lists each set of the tenant with its source, dates, status, revision and Entitlements. Seats in total, bound and free match license-enforcement. Amount, used and remaining match quota-enforcement.
- [ ] Phase 1, `cpt-cf-license-manager-fr-read-views`: every total carries the time at which it was read. A total older than 5 minutes is labelled stale. The read shows no prices.
- [ ] Phase 1, `cpt-cf-license-manager-fr-read-views`: the read lists unfinished changes and the differences that the periodic check found. With one gear unreadable, the result is marked partial and holds no guessed value.
- [ ] Phase 1, `cpt-cf-license-manager-fr-read-views`: for a tenant with no active set, the read says so.
- [ ] Phase 1, `cpt-cf-license-manager-fr-visibility`: a tenant administrator reads only its own tenant. BSS reads only the sets of its own assignment sources. No read returns commerce data beyond a source reference.

### Authorization and audit

- [ ] Phase 1, `cpt-cf-license-manager-fr-authorization`: each caller can use only the operations in its row of the PRD table. The tenant scope comes from server context, and a tenant id in the request body does not widen it.
- [ ] Phase 1, `cpt-cf-license-manager-fr-authorization`: a request that the PDP rejects, or cannot decide, fails. A tenant administrator and an end user cannot issue or change a set.
- [ ] Phase 1, `cpt-cf-license-manager-fr-authorization`: retries, the periodic check, cleanup and lifecycle work run as License Manager's service identity. Each passes a PDP check for the tenant of its trigger.
- [ ] Phase 1, `cpt-cf-license-manager-fr-authorization`: with the PDP grant removed for one tenant, system work in that tenant is denied. It is retried and alerted, and work in other tenants continues.
- [ ] Phase 1, `cpt-cf-license-manager-fr-authorization`: a lifecycle event from a source that is not an authenticated platform source starts no work.
- [ ] Phase 1, `cpt-cf-license-manager-fr-idempotency-audit`: a change sent twice with the same key and content is applied once and returns the same result. The same key with other content is rejected.
- [ ] Phase 1, `cpt-cf-license-manager-fr-idempotency-audit`: a test run holds one audit entry per accepted change and per rejected attempt, system actions included. Each entry names the actor, tenant, set, revisions, reason and outcome, and the state before and after.
- [ ] Phase 1, `cpt-cf-license-manager-fr-idempotency-audit`: no accepted change exists without its audit entry. A rejected attempt whose audit write is made to fail returns a retryable error.
- [ ] Phase 1, `cpt-cf-license-manager-fr-idempotency-audit`: audit entries are read from the platform audit target, and user ids in them are opaque.

### Non-functional requirements of Phase 1

- [ ] Phase 1, `cpt-cf-license-manager-nfr-correlated-outcome`: each change has one correlation id and exactly one outcome. A retry returns the recorded outcome, and the change is applied at most once.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-correlated-outcome`: under injected failures and a restart in the middle of a change, each Grant and Quota holds its earlier or its new value. A rejected change leaves nothing in either gear.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-correlated-outcome`: no unfinished change is missing from reads.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-unfinished-change-alerts`: an unfinished revoke or suspend raises an alert within 15 minutes. Any other unfinished change raises one within 1 hour.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-unfinished-change-alerts`: the alert names the tenant, the set and the step. Platform alerting can route it to the on-call of the gear that owns the failing step. It clears when the step succeeds.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-unfinished-change-alerts`: the health view counts changes unfinished after 24 hours, and the target is 0. No change is past its limit without an alert. A change blocked only by a sibling gear's refusal in a deleted tenant is counted separately and still alerts. A set with a future start is not counted.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-concurrency-safety`: two requests never both pass the one-capacity rule. A change that is accepted and not yet applied already counts for the next request.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-concurrency-safety`: a revoke sent during any running change or validation is accepted at once.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-set-latency`: with both gears healthy, issue and change of a set with 50 Entitlements and 1,000 Grants and Quotas are applied within p95 1 minute.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-set-latency`: after a revoke or suspend request, license checks under the set fail within p99 1 minute and never later than 5 minutes. After a revoke or a suspend, new debits and leases fail within the same bound.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-reduction-safety`: usage grows between the decision read and the write of a reduction. The reduction does not end below what is used or bound. A reduction fails when the gear state cannot be read.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-recovery`: a restart loses no accepted change and no accepted source revision.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-recovery`: after a restore to an earlier point, a set is checked against both gears before a new change to it is accepted. A revoke is accepted at any time. The full pass over all sets finishes within 24 hours at the planning volumes.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-dependency-outage`: with each dependency down in turn, every operation ends with the effect in its row of the PRD table, and the result says so.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-dependency-outage`: a revoke accepted while one gear is down applies what it can and retries the rest.
- [ ] Phase 1, `cpt-cf-license-manager-nfr-volumes`: the time targets of PRD §6.1 are measured at the planning volumes. These are 10,000 tenants, 10 sets per tenant, 50 Entitlements per set and 10,000 seats per tenant. Bulk changes are measured with 1,000 users.

## Phase 2

### Named seats

- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-assign`: a seat is assigned only to an active user of the tenant, under an active seat Entitlement. A user holds at most one seat per feature.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-assign`: of concurrent requests for the last free seat, at most one succeeds. An unassign frees the seat for another user.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-assign`: with several seat Entitlements for one feature, the seat comes from the one that ends latest.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-assign`: a direct bind by the tenant administrator on a License Manager Grant is denied by platform policy.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-assign`: when Phase 2 starts, each existing binding is checked once. A binding that meets the rules continues, with an audit entry. A binding that breaks a rule is reported and left unchanged.
- [ ] Phase 2, `cpt-cf-license-manager-fr-recipients`: a group can select users for a bulk change. A request to give a seat to a group itself is refused.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-bulk`: the preview lists the users it will change, the users it leaves out with a reason, and the free seats it needs. A user outside the tenant and an unknown id get the same reason.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-bulk`: on confirmation the users are checked again. Too few free seats rejects the change before any seat is assigned.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-bulk`: with a failure injected in the middle of a bulk change, every user ends changed or unchanged. The result lists each user's outcome.
- [ ] Phase 2, `cpt-cf-license-manager-fr-user-lifecycle-cascade`: a user is suspended, deactivated or deleted. The user's seats are unassigned, and a new seat for that user is rejected. Reactivating the user restores nothing.
- [ ] Phase 2, `cpt-cf-license-manager-fr-user-lifecycle-cascade`: this work never ends as rejected. A step that a gear keeps refusing is retried and alerted.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-views`: the seats per feature (total, assigned, free and delegated) match license-enforcement. An end user sees only their own seats.
- [ ] Phase 2, `cpt-cf-license-manager-fr-seat-views`: the tenant administrator is warned when free seats fall to the threshold, 10% by default.
- [ ] Phase 2, `cpt-cf-license-manager-fr-visibility`: an end user reads only their own seats.

### Vendor attributes, lifecycle events and cross-tenant list

- [ ] Phase 2, `cpt-cf-license-manager-fr-vendor-attributes`: attributes of a vendor's registered derived type are accepted on issue and change and written to audit. Attributes that do not fit the type reject the request.
- [ ] Phase 2, `cpt-cf-license-manager-fr-vendor-attributes`: a caller with the issue permission, support, and BSS for its own sources read all vendor attributes. A tenant administrator and an end user read only those marked as visible to the tenant.
- [ ] Phase 2, `cpt-cf-license-manager-fr-vendor-attributes`: a derived type that changes or removes a base attribute is not accepted. After a base type gains an optional attribute, existing derived types still validate.
- [ ] Phase 2, `cpt-cf-license-manager-fr-vendor-attributes`: no License Manager decision changes with the value of a vendor attribute.
- [ ] Phase 2, `cpt-cf-license-manager-fr-lifecycle-events`: one event is published when a set is issued, changed, suspended, reinstated, revoked or expired. An event arrives N days before expiry, with the N that the vendor set.
- [ ] Phase 2, `cpt-cf-license-manager-fr-lifecycle-events`: an event tells when free seats cross a configured threshold. No event carries a user id. A warning about remaining capacity arrives as a quota-enforcement threshold event, with the thresholds that License Manager set on the Quota.
- [ ] Phase 2, `cpt-cf-license-manager-fr-cross-tenant-list`: a list filtered by status, expiry window, feature or source returns only sets of tenants in the caller's PDP scope, in pages. The export holds the same result.

### Non-functional requirements of Phase 2

- [ ] Phase 2, `cpt-cf-license-manager-nfr-change-latency`: one seat change is applied within p95 1 minute, and a bulk change of 1,000 users within p95 5 minutes. A departed user's seats are free within 5 minutes of the lifecycle event.
- [ ] Phase 2, `cpt-cf-license-manager-nfr-concurrency-safety`: at no instant do the assigned seats exceed the seats of an Entitlement, under any mix of concurrent requests.

## Phase 3

- [ ] Phase 3 gate, `cpt-cf-license-manager-fr-expiry-cutoff`: with a CEL policy on the Metric, a Quota after its `effective_until` admits no debit and no lease. A Quota before its `effective_from` admits none either. Phase 3 starts only when this check passes.
- [ ] Phase 3, `cpt-cf-license-manager-fr-user-share`: a user with a share cannot consume more than it in the period. A user with no share consumes from the tenant's amount with no personal limit.
- [ ] Phase 3, `cpt-cf-license-manager-fr-user-share`: setting a share leaves the tenant Quota at the Entitlement's amount. Shares that add up to more than the Entitlement are accepted, and total use never exceeds the Entitlement.
- [ ] Phase 3, `cpt-cf-license-manager-fr-user-share`: a share below what the user has already used in the period is rejected. A share above the Entitlement's amount is rejected. A share or a per-seat default on a Metric that cannot be counted per user is rejected with a typed reason.
- [ ] Phase 3, `cpt-cf-license-manager-fr-user-share`: a user's limit carries the set's dates and ends with the set's revoke, expiry and cleanup. A suspend of the set blocks the user's Quota too, and a reinstate restores it. The end user reads their own limit, used and remaining amounts.
- [ ] Phase 3, `cpt-cf-license-manager-fr-share-bulk`: a bulk share change gives a preview and a result per user. One share below a user's usage rejects the change and names the users.
- [ ] Phase 3, `cpt-cf-license-manager-fr-share-bulk`: a change for 1,000 users completes, and the result reports each user's outcome.
- [ ] Phase 3, `cpt-cf-license-manager-fr-per-seat-default`: a user who gets a seat of the named feature gets the default as their share. A share that an administrator sets replaces the default for that user.
- [ ] Phase 3, `cpt-cf-license-manager-fr-per-seat-default`: when the user loses the seat, the default share ends, and a share set by an administrator stays. A change to the set that changes the default applies to the seat holders.
- [ ] Phase 3, `cpt-cf-license-manager-fr-user-lifecycle-cascade`: for a user who leaves, the share is removed with the seats. A new share for that user is rejected.
- [ ] Phase 3, `cpt-cf-license-manager-fr-recipients`: a share is accepted only for a user and a capacity Entitlement. A share for a group, or on a capability or seat Entitlement, is refused.
- [ ] Phase 3, `cpt-cf-license-manager-nfr-change-latency`: one share change is applied within p95 1 minute, and a bulk change of 1,000 users within p95 5 minutes.

## Phase 4

- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: a delegation to a tenant that is not a direct child is rejected. Until license-enforcement serves self-managed tenants, a delegation to a self-managed child is refused with a typed reason.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: each delegated seat exists once across parent and child. For delegated capacity, the child's Quota equals the amount, and the parent's Quota is lower by the same amount.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: delegated seats carry the parent's dates, and a child's Quota never ends later than the parent's. The child reads the delegation as a set whose source is the parent, and its request to change that set is rejected.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: a child that receives seats can use the capabilities those seats depend on. It loses them when it holds no such seat any more.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: a decrease below what the child uses, or has handed on to its users, is rejected.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-delegation`: ending a delegation is rejected while the child has bound seats, usage or leases. This holds for a delegation that carries capacity only.
- [ ] Phase 4, `cpt-cf-license-manager-fr-recipients`: a child cannot delegate further. A capability goes to a child only together with seats that depend on it.
- [ ] Phase 4, `cpt-cf-license-manager-fr-split-cap`: two delegations from one Entitlement fit one by one and exceed it together. Sent one after the other or at once, exactly one is accepted.
- [ ] Phase 4, `cpt-cf-license-manager-fr-split-cap`: a delegation of bound seats, or of capacity that the parent has used, is rejected. With a failure injected between the parent and child writes, the total never exceeds the Entitlement.
- [ ] Phase 4, `cpt-cf-license-manager-fr-split-cap`: a delegated amount returns to the parent only after the child's Quota is deactivated and its sub-grants are recalled.
- [ ] Phase 4, `cpt-cf-license-manager-fr-split-cap`: the step that switches off the child's side stays unfinished. The owning on-call is alerted, and the parent's Quota stays lowered for as long as the step is unfinished.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-disable`: for a disabled child, Preserve changes nothing, and Reclaim takes back only what the child does not use.
- [ ] Phase 4, `cpt-cf-license-manager-fr-child-disable`: a deleted child's delegations end with no check of its usage. The parent's capacity is restored exactly once, after the child's side is switched off. It is not restored after the parent's own set was revoked.
- [ ] Phase 4, `cpt-cf-license-manager-fr-parent-cascade`: a change to the parent's set carries each delegation over, or is rejected as a whole. Suspend and reinstate of the parent's set apply to everything delegated from it.
- [ ] Phase 4, `cpt-cf-license-manager-fr-parent-cascade`: when the parent's set expires, the child's delegated rights stop by date with no call. Revoke and cleanup of the parent's set end its delegations. An extension of the parent's set before cleanup makes the delegations work again.
- [ ] Phase 4, `cpt-cf-license-manager-fr-visibility`: a parent reads per-child totals and no user id of a child.
- [ ] Phase 4, `cpt-cf-license-manager-fr-visibility`: a parent reads the audit entries of its own delegations. It reads entries about the child only when the audit target supports the parent visibility filter. Without that support, no child entry is returned.
- [ ] Phase 4, `cpt-cf-license-manager-fr-authorization`: an administrator acting for a parent can delegate to, decrease and end delegations for its direct children. In that role it cannot issue or change a set in a child.
- [ ] Phase 4, `cpt-cf-license-manager-nfr-concurrency-safety`: at no instant do the delegations of an Entitlement exceed its amount, and no seat is counted for both parent and child.
- [ ] Phase 4, `cpt-cf-license-manager-nfr-reduction-safety`: no decrease or Reclaim ends below what the child uses, also when the child's usage grows during the change.
- [ ] Phase 4, `cpt-cf-license-manager-nfr-change-latency`: a delegation change of up to 1,000 seats is applied within p95 5 minutes.

## Phase 5

- [ ] Phase 5, `cpt-cf-license-manager-fr-scheduled-replace`: a change with a later start takes effect in both gears at that instant, with no License Manager action. No instant has the change in one gear and not in the other.
- [ ] Phase 5, `cpt-cf-license-manager-fr-scheduled-replace`: each state of the set is kept as a version record with its dates. A set has at most one scheduled change, and a revoke cancels it.
- [ ] Phase 5, `cpt-cf-license-manager-fr-scheduled-replace`: a scheduled change with a start at or after the current end date is rejected. A change that cannot be placed in both gears leaves nothing scheduled.
