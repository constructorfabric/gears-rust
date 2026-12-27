# Feature: IdP User Operations Contract


<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Provision User](#provision-user)
  - [Deprovision User](#deprovision-user)
  - [Update User](#update-user)
  - [List Users](#list-users)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [IdP Contract Invocation](#idp-contract-invocation)
  - [Deprovision Idempotency Guard](#deprovision-idempotency-guard)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [IdP Contract Trait Surface](#idp-contract-trait-surface)
  - [No Local User Storage](#no-local-user-storage)
  - [IdP Unavailability Contract](#idp-unavailability-contract)
  - [Deprovision Idempotency](#deprovision-idempotency)
  - [Published User Projection Schema](#published-user-projection-schema)
  - [Authenticated Tenant-Scoped Invocation](#authenticated-tenant-scoped-invocation)
  - [Fixed User Command Validation](#fixed-user-command-validation)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Deliberate Omissions](#7-deliberate-omissions)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-account-management-featstatus-idp-user-operations-contract`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-account-management-feature-idp-user-operations-contract`

## 1. Feature Context

### 1.1 Overview

Owns the pluggable `IdpPluginClient` user-operations contract — tenant-scoped provision, deprovision, and query — that makes the configured IdP the authoritative source of truth for user identity and user-tenant binding. Publishes the GTS user-projection schema `gts.cf.core.am.user.v1~` consumed by downstream features (e.g., `user-groups` membership checks) and designs three tenant-scoped REST operations (`POST` / `DELETE` / `GET /tenants/{tenant_id}/users[/{user_id}]`) layered on top of the contract; the REST handlers themselves are delivered in `gears-rust#1813`. Concrete provider adapters (Keycloak, Zitadel, Dex, etc.) conform to this contract but are delivered outside this gear.

### 1.2 Purpose

Delivers the user-operations half of the AM↔IdP integration described in PRD §5.5 and DESIGN §4.1 (`IdpPluginClient`), so tenant-scoped user provisioning, deprovisioning, and listing can be handled uniformly regardless of which IdP implementation ships with a deployment. Enforces the no-user-storage invariant (`cpt-cf-account-management-constraint-no-user-storage`): AM persists no local user table, projection, or membership cache — every user read and write is a pass-through to the IdP through `ClientHub` → plugin resolution. Maps transport failure or timeout of any IdP call to the public `idp_unavailable` code (catalogued authoritatively by `feature-errors-observability`), and treats an already-absent user on `deprovision_user` as a successful idempotent no-op so `DELETE /tenants/{tenant_id}/users/{user_id}` remains retry-safe.

**Requirements**: `cpt-cf-account-management-fr-idp-user-provision`, `cpt-cf-account-management-fr-idp-user-deprovision`, `cpt-cf-account-management-fr-idp-user-query`, `cpt-cf-account-management-nfr-authentication-context`

**Principles**: `cpt-cf-account-management-principle-idp-agnostic`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-account-management-actor-tenant-admin` | Authenticated caller of every tenant-scoped user endpoint (`POST /tenants/{tenant_id}/users`, `DELETE /tenants/{tenant_id}/users/{user_id}`, `GET /tenants/{tenant_id}/users`); acts within an authorized tenant scope per platform AuthN/AuthZ contracts. |
| `cpt-cf-account-management-actor-idp` | External system reached through `IdpPluginClient` via `ClientHub` plugin resolution; the single source of truth for user identity, credentials, and user-tenant binding. |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) §5.5 IdP Tenant & User Operations Contract (`fr-idp-user-provision`, `fr-idp-user-deprovision`, `fr-idp-user-query`); §6.2 Authentication Context (`nfr-authentication-context`); §8.5 IdP User Operations (scenario walkthroughs for happy path + IdP-unavailable path).
- **Design**: [DESIGN.md](../DESIGN.md) §2.1 IdP-Agnostic Principle (`principle-idp-agnostic`); §3.2 Component Model (`IdpPluginClient` trait surface); §3.8 Error Codes Reference (`idp_unavailable`, `idp_unsupported_operation`); [ADR-0001](../ADR/0001-cpt-cf-account-management-adr-idp-contract-separation.md) (`adr-idp-contract-separation`); [ADR-0005](../ADR/0005-cpt-cf-account-management-adr-idp-user-identity-source-of-truth.md) (`adr-idp-user-identity-source-of-truth`); [ADR-0006](../ADR/0006-cpt-cf-account-management-adr-idp-user-tenant-binding.md) (`adr-idp-user-tenant-binding`).
- **DECOMPOSITION**: [DECOMPOSITION.md](../DECOMPOSITION.md) §2.5 IdP User Operations Contract.
- **Dependencies**:
  - `cpt-cf-account-management-feature-tenant-hierarchy-management` — owns tenant existence and `SecurityContext`-scoped tenant resolution consumed at contract-invocation time; also owns the companion `IdpPluginClient::provision_tenant` / `deprovision_tenant` operations at tenant boundary (excluded from this feature's scope).

## 2. Actor Flows (CDSL)

### Provision User

- [ ] `p1` - **ID**: `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`

**Actor**: `cpt-cf-account-management-actor-tenant-admin`

**Success Scenarios**:

- Authenticated tenant-admin POSTs a user payload to `/tenants/{tenant_id}/users`; UserService resolves the target tenant via `TenantService`, invokes `IdpPluginClient::provision_user` with tenant-scope binding and resolved tenant context (for IdP-specific context resolution such as effective Keycloak realm), and returns 201 Created with the IdP-assigned `user_id` projected through the `gts.cf.core.am.user.v1~` schema.

**Error Scenarios**:

- `{tenant_id}` does not resolve to an `active` tenant (not found, `provisioning`, `suspended`, or `deleted`) — rejected by the tenant-existence guard with `not_found` or `validation` via the `feature-errors-observability` envelope; no IdP call issued.
- IdP contract call fails or times out — mapped to `idp_unavailable` via the envelope; no partial state either at AM or IdP beyond what the provider returned before the failure.
- IdP rejects the payload (e.g., duplicate username in the tenant scope) — mapped to the envelope per the provider's returned error category; AM stores no rejected intent.

**Steps**:

1. [ ] - `p1` - Validate caller identity and `SecurityContext` via platform AuthN middleware per `nfr-authentication-context` - `inst-flow-puser-validate-caller`
2. [ ] - `p1` - Resolve `{tenant_id}` to an `active` tenant via `TenantService`; forward any not-found / non-active outcome as the envelope-mapped error - `inst-flow-puser-resolve-tenant`
3. [ ] - `p1` - Invoke `algo-idp-contract-invocation` with operation `provision_user(tenant_id, tenant_context, payload)` via `ClientHub` plugin resolution - `inst-flow-puser-invoke-contract`
4. [ ] - `p1` - **IF** contract invocation returned `idp_unavailable` - `inst-flow-puser-unavailable-branch`
   1. [ ] - `p1` - **RETURN** `(reject, code=idp_unavailable)` via the `feature-errors-observability` envelope; no local state mutated (AM owns none) - `inst-flow-puser-unavailable-return`
5. [ ] - `p1` - **IF** contract returned any other provider error - `inst-flow-puser-provider-error-branch`
   1. [ ] - `p1` - **RETURN** the mapped provider error through the envelope (category owned by `feature-errors-observability`) - `inst-flow-puser-provider-error-return`
6. [ ] - `p1` - **RETURN** 201 Created with the created user projected through `gts.cf.core.am.user.v1~` (IdP-assigned `user_id`, `tenant_id`, projection-minimal profile fields per schema) - `inst-flow-puser-success-return`

### Deprovision User

- [ ] `p1` - **ID**: `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`

**Actor**: `cpt-cf-account-management-actor-tenant-admin`

**Success Scenarios**:

- Authenticated tenant-admin DELETEs `/tenants/{tenant_id}/users/{user_id}`; UserService resolves the tenant, invokes `IdpPluginClient::deprovision_user` with session revocation semantics, and returns 204 No Content on successful removal.
- IdP confirms the user is absent in the tenant scope — the plugin folds vendor "user does not exist" responses into `Ok(())` itself per `algo-deprovision-idempotency-guard`, so UserService observes a uniform success and returns 204 No Content. `DELETE` remains retry-safe.
- A repeated `DELETE` finds the user gone and its deletion unfinished. It does the rest without another deletion at the IdP and returns 204 No Content.

**Error Scenarios**:

- `{tenant_id}` does not resolve to an `active` tenant — rejected with `not_found` / `validation` via the envelope; no IdP call issued.
- The read before the deletion fails or times out — mapped to `idp_unavailable`; this request records and deletes nothing. The answer says nothing about the user, whom an earlier request can have deleted.
- The user is deleted, and something that follows fails or takes too long: the removal of its links, the cleanup in Resource Group or a hook of another gear, also a hook that fails for good — returned as `service_unavailable` with the reason `USER_DELETED_CLEANUP_PENDING`. It is never `internal`, so the administrator knows that the user is gone. AM goes on with the cleanup by itself, and a repeated request does too.
- The request takes longer than 65 seconds — the answer says how far it has come: the IdP was not asked, the outcome is not known, or the user is deleted and the cleanup is not finished.
- The deletion at the IdP times out or fails in any other way than a refusal — mapped to `idp_unavailable` with a detail that says that the outcome is not known, whatever the provider reported. The real failure is in the log. The deletion stays recorded: the user keeps its links to user groups and cannot be added to a group. A repeated request ends that. If nobody repeats it, AM asks the IdP after five minutes whether the user still exists, and never deletes a user on its own.
- Provider does not support user deprovisioning (legacy IdP behind the contract) — returned as `idp_unsupported_operation` per PRD §5.5 and DESIGN §3.8; providers **MUST NOT** silently no-op mutating operations.
- The provider holds a user of this tenant that it does not manage, such as the platform administrator bound at bootstrap — rejected with `validation`; the user keeps its sessions, its group memberships and its account, and no cleanup or principal-lifecycle hook runs.
- The provider cannot verify the record of the user — returned as `internal`; nothing is recorded or deleted.

**Steps**:

1. [ ] - `p1` - Validate caller identity and `SecurityContext` - `inst-flow-duser-validate-caller`
2. [ ] - `p1` - Resolve `{tenant_id}` to an `active` tenant via `TenantService`; forward any not-found / non-active outcome as the envelope-mapped error - `inst-flow-duser-resolve-tenant`
3. [ ] - `p1` - Ask the provider with `get_user(tenant_id, tenant_context, user_id)` whether the tenant has this user - `inst-flow-duser-membership-check`
   1. [ ] - `p1` - **IF** the user is returned, record the deletion with a new attempt before the contract call - `inst-flow-duser-membership-record`
   2. [ ] - `p1` - **IF** the answer is `NotFound`, **RETURN** 204 No Content and do nothing else, unless an unfinished deletion of this user is recorded. Then go on with step 7 without a contract call, because the user is gone - `inst-flow-duser-membership-absent`
   3. [ ] - `p1` - **ELSE** for any other answer **RETURN** the mapped provider error; a recorded deletion does not replace the missing answer - `inst-flow-duser-membership-failure`
4. [ ] - `p1` - Invoke `algo-idp-contract-invocation` with operation `deprovision_user(tenant_id, tenant_context, user_id)` via `ClientHub` plugin resolution - `inst-flow-duser-invoke-contract`
5. [ ] - `p1` - **IF** contract returned `idp_unsupported_operation` or a rejection, nothing was deleted - `inst-flow-duser-provider-error-branch`
   1. [ ] - `p1` - Remove the record if it belongs to this attempt - `inst-flow-duser-refused`
   2. [ ] - `p1` - **RETURN** the mapped provider error through the envelope - `inst-flow-duser-provider-error-return`
6. [ ] - `p1` - **IF** contract invocation returned `idp_unavailable` or any other provider error - `inst-flow-duser-unavailable-branch`
   1. [ ] - `p1` - Keep the record and **RETURN** `(reject, code=idp_unavailable)` via the envelope, with a detail that the outcome is not known and the request can be repeated - `inst-flow-duser-unavailable-return`
7. [ ] - `p1` - The user is gone. Remove its links to the user groups of the tenant. **IF** the record is completed already, another request has done the rest. Otherwise run the Resource Group cleanup, call the principal-lifecycle hooks and complete the record, in this order. **IF** a step before the completion fails **RETURN** `(reject, code=service_unavailable, reason=USER_DELETED_CLEANUP_PENDING)`, whatever the failure is, and leave its cause in the log. The rules are in [Delete a User](../user-groups/features/feature-retirement.md#delete-a-user) - `inst-flow-duser-finish`
8. [ ] - `p1` - **RETURN** 204 No Content on `Ok(())` from the contract — the plugin folds vendor "user does not exist" responses into `Ok(())` per `algo-deprovision-idempotency-guard`, so AM observes one success arm whether the user was removed on this call or was already absent (see `inst-flow-duser-absent-branch` / `inst-flow-duser-idempotency-check` / `inst-flow-duser-idempotent-return` / `inst-flow-duser-success-return` — all four traceability anchors collapse onto this single step)

### Update User

- [ ] `p1` - **ID**: `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`

**Actor**: `cpt-cf-account-management-actor-tenant-admin`

**Success Scenarios**:

- Authenticated tenant-admin PATCHes `/tenants/{tenant_id}/users/{user_id}` with a JSON Merge Patch of the user's mutable attributes (`username`, `email`, `display_name`, `first_name`, `last_name`, `password`); UserService resolves the target tenant, validates supplied values through `IdpUserPatch::validate` using the fixed SDK DTO contract, invokes `IdpPluginClient::update_user` with tenant-scope binding, and returns 200 OK with the updated user projected through the schema. AM persists no local user state — the IdP applies and owns the change.

**Error Scenarios**:

- Empty patch (no field supplied) — rejected with `validation` before any IdP call.
- Explicit `null` on `username` (the required login identifier cannot be cleared) — rejected with `validation` at the wire boundary.
- `{tenant_id}` does not resolve to an `active` tenant — rejected with `not_found` / `validation`; no IdP call issued.
- IdP reports the target user absent in the tenant scope — surfaced as `not_found` (HTTP 404). Unlike `deprovision_user`, absence is **NOT** folded into success.
- A `username` rename collides with an existing login — surfaced as `already_exists` (HTTP 409).
- IdP contract call fails or times out — mapped to `idp_unavailable`.
- Provider does not support user update (legacy IdP) — returned as `idp_unsupported_operation`; providers **MUST NOT** silently no-op.

**Steps**:

1. [ ] - `p1` - Validate caller identity and `SecurityContext` via platform AuthN middleware per `nfr-authentication-context` - `inst-flow-uuser-validate-caller`
2. [ ] - `p1` - Resolve `{tenant_id}` to an `active` tenant via `TenantService`; forward any not-found / non-active outcome as the envelope-mapped error - `inst-flow-uuser-resolve-tenant`
3. [ ] - `p1` - Invoke `algo-idp-contract-invocation` with operation `update_user(tenant_id, tenant_context, user_id, patch)` via `ClientHub` plugin resolution - `inst-flow-uuser-invoke-contract`
4. [ ] - `p1` - **RETURN** 200 OK with the updated user projected through `gts.cf.core.am.user.v1~` - `inst-flow-uuser-success-return`
5. [ ] - `p1` - **IF** the contract returned any provider error (`idp_unavailable`, `idp_unsupported_operation`, `not_found`, `already_exists`, or a generic rejection) **RETURN** the mapped error through the `feature-errors-observability` envelope; no AM state is mutated (AM owns none) - `inst-flow-uuser-provider-error-return`

### List Users

- [ ] `p1` - **ID**: `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`

**Actor**: `cpt-cf-account-management-actor-tenant-admin`

**Success Scenarios**:

- Authenticated tenant-admin GETs `/tenants/{tenant_id}/users` with optional `user_id` filter and cursor-based pagination params (`top`, opaque `cursor` continuation token); UserService invokes `IdpPluginClient::list_users` with the tenant filter and projects the response through `gts.cf.core.am.user.v1~`; returns 200 OK with the paginated user list wrapped in `toolkit_odata::Page<User>` (same envelope used by RG REST).
- A listing narrowed to one user (`?user_id=<id>`) returns either a one-element list or an empty list; both outcomes are 200 OK. An empty list says that the provider does not list the user, not that the tenant does not have it: whether it does is answered by `get_user`.

**Error Scenarios**:

- `{tenant_id}` does not resolve to an `active` tenant — rejected with `not_found` / `validation` via the envelope; no IdP call issued.
- IdP contract call fails or times out — mapped to `idp_unavailable`; no partial data returned to the caller, no stale projection served.

**Steps**:

1. [ ] - `p1` - Validate caller identity and `SecurityContext` - `inst-flow-luser-validate-caller`
2. [ ] - `p1` - Resolve `{tenant_id}` to an `active` tenant via `TenantService`; forward any not-found / non-active outcome as the envelope-mapped error - `inst-flow-luser-resolve-tenant`
3. [ ] - `p1` - Invoke `algo-idp-contract-invocation` with operation `list_users(tenant_id, optional user_id filter, pagination)` via `ClientHub` plugin resolution - `inst-flow-luser-invoke-contract`
4. [ ] - `p1` - **IF** contract invocation returned `idp_unavailable` - `inst-flow-luser-unavailable-branch`
   1. [ ] - `p1` - **RETURN** `(reject, code=idp_unavailable)` via the envelope; NO stale projection is served per `principle-idp-agnostic` - `inst-flow-luser-unavailable-return`
5. [ ] - `p1` - Project the IdP-returned user records through the `gts.cf.core.am.user.v1~` schema (tenant-minimal profile fields) - `inst-flow-luser-project`
6. [ ] - `p1` - **RETURN** 200 OK with the paginated projection - `inst-flow-luser-success-return`

## 3. Processes / Business Logic (CDSL)

### IdP Contract Invocation

- [ ] `p1` - **ID**: `cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation`

**Input**: Operation name (`provision_user` / `deprovision_user` / `list_users`), resolved `tenant_id`, resolved tenant context (for IdP-specific resolution such as effective Keycloak realm), and operation-specific payload.

**Output**: Contract-level outcome: success with the provider-returned projection, or a mapped failure (`idp_unavailable`, `idp_unsupported_operation`, or another provider-returned error category).

**Steps**:

> The contract surface is `IdpPluginClient` (DESIGN §3.2 and §4.1). Plugin resolution goes through `ClientHub` per the Gears gateway + plugin pattern. Providers MUST NOT silently no-op on mutating operations per PRD §5.5; unsupported mutating operations surface as `idp_unsupported_operation`.

1. [ ] - `p1` - Resolve the active `IdpPluginClient` instance via `ClientHub` plugin registration - `inst-algo-ici-resolve-plugin`
2. [ ] - `p1` - Package the operation payload with tenant-scope metadata (tenant_id + resolved tenant context) per `principle-idp-agnostic` — AM never hard-codes provider-specific fields - `inst-algo-ici-package-request`
3. [ ] - `p1` - Invoke the resolved `IdpPluginClient` operation with timeout governed by platform configuration - `inst-algo-ici-invoke`
4. [ ] - `p1` - **IF** invocation raised transport failure or timed out - `inst-algo-ici-transport-failure`
   1. [ ] - `p1` - **RETURN** `(reject, code=idp_unavailable)` for the caller to surface through the `feature-errors-observability` envelope; AM holds no fallback projection per `constraint-no-user-storage` - `inst-algo-ici-transport-return`
5. [ ] - `p1` - **IF** provider returned `idp_unsupported_operation` (mutating operation on a legacy provider) - `inst-algo-ici-unsupported-branch`
   1. [ ] - `p1` - **RETURN** `(reject, code=idp_unsupported_operation)` for envelope mapping - `inst-algo-ici-unsupported-return`
6. [ ] - `p1` - **IF** provider returned any other error category - `inst-algo-ici-provider-error`
   1. [ ] - `p1` - **RETURN** the mapped provider error for envelope mapping (category catalogued by `feature-errors-observability`) - `inst-algo-ici-provider-error-return`
7. [ ] - `p1` - **RETURN** success with the provider-returned projection (to be re-projected through `gts.cf.core.am.user.v1~` by the caller when appropriate) - `inst-algo-ici-success-return`

### Deprovision Idempotency Guard

- [ ] `p1` - **ID**: `cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard`

**Input**: `tenant_id`, `user_id`, provider-returned outcome from a `deprovision_user` contract call.

**Output**: Pass-through of the plugin-collapsed `Result<(), IdpUserOperationFailure>` — the plugin owns the absent-vs-removed fold, so AM observes a uniform `Ok(())` for both genuine removal and idempotent-absent calls.

**Steps**:

> Per `fr-idp-user-deprovision`, the DELETE endpoint MUST be idempotent and retry-safe. Plugin authors MUST map vendor "user does not exist" responses (HTTP 404 / 410 from the IdP SDK) to `Ok(())` themselves, and only those that are about this user, so the contract surfaces a single success arm to AM; AM does NOT branch on a separate "already absent" outcome. `idp_unavailable` and `idp_unsupported_operation` are NOT absent-like and pass through as `Err(_)`. A plugin that returns `NotFound` for a deletion all the same has said explicitly that the user is gone, so AM treats it as `Ok(())`.

1. [ ] - `p1` - **IF** provider returned `Ok(())` (the user is gone in this tenant scope — whether removed on this call or already absent) - `inst-algo-dig-absent-branch`
   1. [ ] - `p1` - **RETURN** idempotent success (caller projects 204 No Content) per `fr-idp-user-deprovision`; the same anchor covers `inst-algo-dig-other-branch-removed` / `inst-algo-dig-other-return-removed` since AM no longer branches on removed-vs-absent - `inst-algo-dig-absent-return`
2. [ ] - `p1` - **ELSE** provider outcome is `Err(_)` of any other category - `inst-algo-dig-other-branch`
   1. [ ] - `p1` - **RETURN** pass-through (the caller passes a refusal on and answers every other failure with `idp_unavailable`, because the user may be gone; same step covers `inst-algo-dig-other-branch-failure` / `inst-algo-dig-other-return-failure`) - `inst-algo-dig-other-return`

## 4. States (CDSL)

**Not applicable.** Per `cpt-cf-account-management-constraint-no-user-storage`, this feature owns no AM-side projections or membership caches: the `IdpUser` entity, `UserTenantBinding`, and every user-operation outcome live in the configured IdP. AM keeps only a record of each deletion until it is over, see [User Deletion State Machine](../user-groups/features/feature-retirement.md#user-deletion-state-machine). There is no other AM-owned lifecycle to model here — tenant lifecycle states (provisioning / active / suspended / deleted) that gate user operations are owned by `feature-tenant-hierarchy-management`, and the IdP's own user lifecycle is opaque to AM behind the `IdpPluginClient` contract.

## 5. Definitions of Done

### IdP Contract Trait Surface

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-contract-trait-surface`

The system **MUST** expose the `IdpPluginClient` trait for `provision_user`, `update_user`, `deprovision_user`, `get_user`, and `list_users` (tenant-scoped) as the single outbound integration point for user operations, resolved through `ClientHub` per `adr-idp-contract-separation`. `update_user` applies a JSON Merge Patch of mutable attributes as a pure pass-through (AM persists no user state per `adr-user-attribute-update`); a provider that cannot mutate attributes **MUST** decline with `idp_unsupported_operation` rather than silently no-op, and a target user the provider reports absent **MUST** surface as `not_found` (NOT folded into success, unlike `deprovision_user`). Handler code **MUST NOT** hard-code IdP-specific logic, call any IdP library directly, or bypass the plugin resolution. The trait **MUST** accept tenant-scope metadata (tenant_id + resolved `TenantContext`) on every invocation so provider implementations can resolve IdP-specific context (e.g., effective Keycloak realm) per `fr-idp-user-provision`. `TenantContext` carries `(tenant_id, tenant_name, tenant_type, metadata)` where `tenant_type` is the **mandatory** chained `GtsSchemaId` resolved through the GTS types registry — Types Registry blips surface as `service_unavailable` rather than leaking `Option::None` to plugin code — and `metadata` is the plugin-private opaque blob AM replays back from `tenant_idp_metadata` (the same `IdpProvisionResult::metadata` AM persisted at tenant `provision_tenant` time; AM does not inspect, namespace, or validate its shape).

`get_user` reads one user of a known tenant by id and is the authoritative answer to "does this tenant have this user". AM uses it for the SDK single-user read, before it admits a user deletion, and to settle a deletion whose outcome is not known.

| Provider outcome | Meaning | AM result on read | AM result on delete |
|---|---|---|---|
| user returned | The record is bound to exactly this tenant and is a user | user | deletion proceeds |
| `NotFound` | No such user, a user of another tenant or a service account; the three are not told apart | `not_found` | 204, nothing happens unless an earlier deletion of this user is unfinished |
| `InvalidRecord` | A record exists but its tenant binding, type or id cannot be verified. A record without any tenant binding belongs here, also when it is a service account | `internal` | `internal`; nothing is recorded or deleted |
| `Unavailable` | No answer | `idp_unavailable` | `idp_unavailable`; nothing is recorded or deleted |
| `UnsupportedOperation` | The provider has no point read | `idp_unsupported_operation` | `idp_unsupported_operation`; nothing is recorded or deleted |

An `InvalidRecord` tells the caller that a record with this id exists, which `NotFound` hides. For a record without a tenant binding this is acceptable: ids are random, so a caller cannot search for such records, and AM tells it only to a caller who has a permission for the users or the members of the tenant. The caller need not administer it. The answer is needed because "not found" would let a deletion report success for a user that still exists.

The work of `get_user` **MUST NOT** depend on the number of users in the tenant. AM **MUST NOT** fall back to `list_users`, and a provider that can only enumerate a tenant **MUST** decline. A provider that supports user deletion therefore has to implement `get_user` too.

A user can be bound to the tenant without being managed by the provider's adapter. The provider **MUST** refuse to delete such a user with a rejection (`validation`, HTTP 400), before it ends a session or removes anything, and **MUST NOT** answer `Ok(())`. A check that could not be made is `idp_unavailable`, not a refusal.

`list_users` uses cursor-based pagination wire-compatible with `toolkit_odata::Page<T>` (the same envelope shipped by RG and tenant-resolver SDKs and consumed by the AM REST surface). The `IdpUserPagination` shape carries `top: u32` plus an `Option<String>` continuation cursor. The cursor is an **opaque token owned by the IdP plugin** — AM never inspects, signs, or namespaces it; the only AM-side check is a length cap (`IdpUserPagination::MAX_CURSOR_LEN`) that prevents a hostile / buggy plugin from recycling a listing into an unbounded heap allocation through the AM proxy. Plugins backed by a queryable store **SHOULD** encode a filter hash and a stable sort key (see [`libs/toolkit-odata/src/pagination.rs`](../../../../../libs/toolkit-odata/src/pagination.rs)) so a client switching `user_id_filter` mid-pagination receives a deterministic invalid-cursor error rather than silently jumping pages; plugins wrapping a vendor SDK (e.g. Zitadel `next_token`, Keycloak `first/max`) **MAY** forward a native cursor token unchanged. AM owns one cross-cutting guard: when `user_id_filter` is set the call asks for one user, so `top` is pinned to `1` and `cursor` **MUST** be absent — a continuation would let the provider step past the matching row and turn the lookup into a false negative.

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`
- `cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation`

**Constraints**: `cpt-cf-account-management-constraint-legacy-integration`

**Touches**:

- Entities: `IdpUser`, `UserTenantBinding`, `TenantId`
- Data: `gts://gts.cf.core.am.user.v1~` (published user-projection schema)
- Sibling integration: `ClientHub` plugin resolution (external to this feature's surface)
- Error taxonomy: delegated to `feature-errors-observability` (catalog owner).

### No Local User Storage

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-no-local-user-storage`

The system **MUST NOT** maintain any AM-side user table, user projection cache, user-tenant binding table, or in-memory membership cache used for admit decisions. Every user read and write — including the `update_user` attribute mutation — **MUST** be a live pass-through to the IdP through the contract; no per-request fallback to a local store is permitted when the IdP is unavailable, consistent with `principle-idp-agnostic` + `constraint-no-user-storage`. AM **MUST NOT** precompute or mirror the IdP's user catalog for tenant-scoped queries; `list_users` invocations are live calls into the IdP with tenant filtering.

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`
- `cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation`

**Constraints**: `cpt-cf-account-management-constraint-no-user-storage`

**Touches**:

- Entities: `IdpUser`, `UserTenantBinding`
- Data: `gts://gts.cf.core.am.user.v1~`
- Error taxonomy: delegated to `feature-errors-observability` (catalog owner).

### IdP Unavailability Contract

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-idp-unavailability-contract`

When the IdP contract call fails or times out on any user operation, the system **MUST** map the failure to `code=idp_unavailable` via the `feature-errors-observability` envelope and **MUST NOT** serve a stale projection, an optimistic success, or a cached membership decision to the caller. `list_users` during an IdP outage **MUST** return the envelope-mapped error, not a degraded or partial result; likewise `update_user` **MUST** surface `idp_unavailable` and **MUST NOT** assert the attributes were left unchanged (a timeout is ambiguous). The contract call timeout is governed by platform configuration and is observable; per-operation retry policy is not owned here (delegated to platform reliability operations).

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`
- `cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation`

**Touches**:

- Error taxonomy: delegated to `feature-errors-observability` (catalog owner); `idp_unavailable` and `idp_unsupported_operation` codes referenced by name only.

### Deprovision Idempotency

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-deprovision-idempotency`

The system **MUST** treat an already-absent user on `DELETE /tenants/{tenant_id}/users/{user_id}` as a successful no-op so the endpoint remains idempotent and retry-safe per `fr-idp-user-deprovision`. Plugin implementations **MUST** map vendor "user does not exist" responses (typically HTTP 404 / 410 from the IdP SDK) to `Ok(())` themselves so the contract surfaces a single success arm; AM observes one uniform success and does NOT branch on a separate "already absent" outcome. A 404 that is not about this user, for a missing realm or from a proxy, **MUST** be reported as unavailable, because AM takes away the access of a user who is gone. `idp_unsupported_operation` **MUST** pass through unchanged. If the deletion itself gets no answer, nobody knows whether the user still exists: the answer **MUST** be 503 with a detail that says so, and AM keeps the record of the deletion. A failure of the read before the deletion is `idp_unavailable`, because this request has deleted nothing. It **MUST NOT** say that the user still exists, because an earlier request can have deleted the user. Once the IdP has confirmed the deletion, every error **MUST** be 503 with the reason `USER_DELETED_CLEANUP_PENDING`, so that no caller takes a deleted user for one that still exists. Provider implementations **MUST NOT** silently no-op on a genuinely supported mutating operation; unsupported operations surface as `idp_unsupported_operation` per PRD §5.5.

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`
- `cpt-cf-account-management-algo-idp-user-operations-contract-deprovision-idempotency-guard`

**Touches**:

- Entities: `IdpUser`
- Error taxonomy: delegated to `feature-errors-observability` (catalog owner); `idp_unsupported_operation` code referenced by name only.

### Fixed User Command Validation

`IdpNewUser::validate` and `IdpUserPatch::validate` own fixed command-field validation.
They require no User identity or User resource-schema read. The service retains PEP and
mandatory active-tenant/type resolution before username normalization and DTO validation;
registry refusals/outages on that tenant-type lookup still propagate.

Username and supplied display/given/family names have 1–255 Unicode scalars; optional
patch clears and omissions skip value validation. Enforcing the already-declared given/
family-name bounds is an input tightening from the previous pass-through behavior. Email
retains the existing 255-character command cap and uses a plain ASCII mailbox policy:
no display text, DNS-style hostname labels or valid IPv4/IPv6 literals, no required TLD.
Empty quoted local parts are rejected. This input policy does not claim complete RFC or
JSON Schema `format: email` equivalence. Credentials remain provider-owned.

Profile length bounds share SDK constants with the generated resource schema. The email
input cap remains input-only: adding a new cap to the persisted User v1 resource would
narrow its catalogue contract. User resource revisions do not redefine fixed command
rules. Future typed extensible user data needs its own complete GTS payload contract.

#### Breaking input changes

Create and PATCH now enforce these rules on input that was previously forwarded to the
IdP. The User v1 resource schema already declared the name bounds; the change is that
commands are now checked against them.

| Input | Before | Now |
|---|---|---|
| `"first_name": ""` or `"last_name": ""` on create or PATCH | forwarded unchanged | `validation` (400): 1–255 characters |
| `first_name` / `last_name` longer than 255 characters | forwarded unchanged | `validation` (400) |
| `"email": "user@münchen.de"` (IDN host) | accepted | `validation` (400): ASCII hostnames only |
| `"email": "not-an-email"` | accepted | `validation` (400) |
| `"email": "user@example.com"`, `"user@[192.0.2.1]"` | accepted | accepted |

The previous property validator accepted both malformed and IDN addresses because JSON
Schema `format` checking was not enabled, not because the contract allowed them. To clear
an optional name, send an explicit `null` in the PATCH (JSON Merge Patch), for example
`{"first_name": null}`; an empty string is not a clearing value. An omitted field stays
unchanged, and `username` cannot be cleared.

### Published User Projection Schema

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-user-projection-schema`

The system **MUST** publish the user-projection schema at the chained GTS schema identifier `gts.cf.core.am.user.v1~` and **MUST** project every user response returned from the contract — including the post-update body from `update_user` — through that schema before returning to REST clients. Downstream consumers (e.g., `feature-user-groups` for user-existence checks, platform observability for audit emission) consume the published schema — no per-response custom projection is permitted. The schema **MUST NOT** include IdP-internal fields or credentials (the write-only `password` is never projected back); the projection is tenant-minimal per `adr-idp-user-identity-source-of-truth` and `adr-idp-user-tenant-binding`.

Projection means mapping provider output to the SDK `IdpUser` representation; it does
not make the full resource schema a create/patch input contract. The published type remains
available for platform resource metadata and references.

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`

**Touches**:

- Entities: `IdpUser`, `UserTenantBinding`
- Data: `gts://gts.cf.core.am.user.v1~`

### Authenticated Tenant-Scoped Invocation

- [x] `p1` - **ID**: `cpt-cf-account-management-dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`

Every REST endpoint layered over the contract **MUST** require a valid `SecurityContext` provided by the platform AuthN pipeline per `nfr-authentication-context`; unauthenticated calls **MUST** return 401 without invoking the contract. Every contract invocation **MUST** carry a resolved `tenant_id` scoped to an `active` tenant per `feature-tenant-hierarchy-management`; operations against a non-existent, `provisioning`, `suspended`, or `deleted` tenant **MUST** fail before the IdP call is issued. Cross-tenant reads and writes **MUST NOT** traverse the barrier through this feature's endpoints; AuthZ policy evaluation is delegated to `PolicyEnforcer`, which `UserService` calls (via `domain::authz::authz_scope`) before invoking the contract.

**Implements**:

- `cpt-cf-account-management-flow-idp-user-operations-contract-provision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-deprovision-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-update-user`
- `cpt-cf-account-management-flow-idp-user-operations-contract-list-users`

**Touches**:

- Entities: `TenantId`
- Sibling integration: platform AuthN middleware (`SecurityContext`) and `PolicyEnforcer`, called from `UserService` (policy evaluation is external to this feature's surface)
- Error taxonomy: delegated to `feature-errors-observability` (catalog owner).

## 6. Acceptance Criteria

- [ ] An authenticated tenant-admin POST to `/tenants/{tenant_id}/users` on an `active` tenant resolves the target tenant via `TenantService`, invokes `IdpPluginClient::provision_user` through `ClientHub` with tenant-scope metadata, and returns 201 Created with a response body projected through `gts.cf.core.am.user.v1~` carrying the IdP-assigned `user_id`; no AM-side user row is written because AM owns no user table per `constraint-no-user-storage`. Fingerprints `dod-idp-user-operations-contract-contract-trait-surface`, `dod-idp-user-operations-contract-no-local-user-storage`, `dod-idp-user-operations-contract-user-projection-schema`.
- [ ] A request against a `{tenant_id}` that is not an `active` tenant (not found, `provisioning`, `suspended`, or `deleted`) is rejected by the tenant-existence guard before any IdP call is issued; the envelope-mapped error (`not_found` or `validation`) is returned and no `IdpPluginClient` call occurs. Fingerprints `dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`.
- [ ] An unauthenticated call to any of `/tenants/{tenant_id}/users` (GET/POST) or `/tenants/{tenant_id}/users/{user_id}` (DELETE) returns 401 without invoking the `IdpPluginClient` contract; the AuthN middleware rejects the request before it reaches the handler. Fingerprints `dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`.
- [ ] A contract invocation that fails with transport failure or timeout on any of `provision_user`, `deprovision_user`, `get_user`, or `list_users` returns `code=idp_unavailable` through the `feature-errors-observability` envelope; no stale projection or cached result is served to the caller. A `GET /tenants/{tenant_id}/users` during IdP outage returns the envelope-mapped error and not a partial or degraded result. Fingerprints `dod-idp-user-operations-contract-idp-unavailability-contract`.
- [ ] A `DELETE /tenants/{tenant_id}/users/{user_id}` for a user that the IdP reports as absent in the tenant scope returns 204 No Content (idempotent success) per `fr-idp-user-deprovision`; a subsequent retry of the same DELETE also returns 204. A deletion without an answer gives 503 with a detail that says that the outcome is unknown, `idp_unsupported_operation` passes through unchanged, and neither is treated as absent-equivalent. When the user is deleted and a later step fails, also a hook that fails for good, the answer is 503 with `USER_DELETED_CLEANUP_PENDING`. Fingerprints `dod-idp-user-operations-contract-deprovision-idempotency`.
- [ ] A `DELETE /tenants/{tenant_id}/users/{user_id}` routed to a provider that does not support user deprovisioning returns `code=idp_unsupported_operation` through the envelope; the provider implementation does not silently no-op per PRD §5.5 and DESIGN §3.8. Fingerprints `dod-idp-user-operations-contract-deprovision-idempotency`, `dod-idp-user-operations-contract-contract-trait-surface`.
- [ ] A `GET /tenants/{tenant_id}/users?user_id=<id>` returns either a one-element list or an empty list (the provider does not list the user in this tenant scope); both outcomes are 200 OK, and the empty list is not proof that the user is absent. The response body is projected through `gts.cf.core.am.user.v1~` and does not include IdP-internal fields or credentials. Fingerprints `dod-idp-user-operations-contract-user-projection-schema`, `dod-idp-user-operations-contract-no-local-user-storage`.
- [ ] An authenticated tenant-admin `PATCH /tenants/{tenant_id}/users/{user_id}` on an `active` tenant with a JSON Merge Patch validates the changed fields against `gts.cf.core.am.user.v1~`, invokes `IdpPluginClient::update_user` through `ClientHub`, and returns 200 OK with the updated projection; an omitted field is unchanged, an explicit `null` clears a nullable profile field, and `username` cannot be cleared. No AM-side user row is written per `constraint-no-user-storage`. An empty patch returns `validation` (400), a user the IdP reports absent returns `not_found` (404, NOT folded into success), a `username` collision returns `already_exists` (409), an unsupported provider returns `idp_unsupported_operation` (501), and an IdP outage returns `idp_unavailable` (503). Fingerprints `dod-idp-user-operations-contract-contract-trait-surface`, `dod-idp-user-operations-contract-no-local-user-storage`, `dod-idp-user-operations-contract-authenticated-tenant-scoped-invocation`.

## 7. Deliberate Omissions

- **Conforming IdP plugin implementations (Keycloak adapter, Zitadel adapter, Dex adapter, etc.)** — *Delivered in separate crates outside this gear.* This feature owns the `IdpPluginClient` trait surface and the AM-side handler layer; concrete adapters conform to the trait but ship independently per `adr-idp-contract-separation` and DECOMPOSITION §2.5 scope.
- **Tenant-lifecycle IdP operations (`provision_tenant`, `deprovision_tenant`)** — *Owned by `cpt-cf-account-management-feature-tenant-hierarchy-management`* (DECOMPOSITION §2.2). Those are side effects of tenant create / delete at the tenant boundary; this feature owns only the user-operations half of the contract.
- **User-tenant reassignment via `update_user`** — *v1 non-goal* (PRD §1.4 / §13, `adr-idp-user-tenant-binding`). `update_user` mutates only profile / credential / `username` attributes; it **MUST NOT** move a user between tenants. Reassignment requires cross-platform coordination (Resource Group membership migration, AuthZ cache invalidation, session revocation) and is deferred.
- **Token validation, session renewal, federation, credential policy, MFA policy** — *Inherited from the platform AuthN layer and the configured IdP provider* (DESIGN §4.2; PRD §6.2). AM does not validate tokens, enforce MFA, rotate credentials, or manage federation; `SecurityContext` validation is a platform-layer precondition for every endpoint.
- **User-group orchestration, user-group membership, nested user groups** — *Owned by `cpt-cf-account-management-feature-user-groups`* (DECOMPOSITION §2.6). That feature depends on this one for authoritative user-existence checks but owns the group hierarchy, membership writes, and Resource Group delegation itself.
- **AuthZ policy evaluation for user-level operations** — *Owned by `PolicyEnforcer` / AuthZ Resolver* (DESIGN §4.2; out of AM domain logic). This feature delegates policy evaluation to the platform AuthZ surface via `PolicyEnforcer`, called from `UserService`; no authorization decisions are made inside the contract or the handlers beyond tenant-scope resolution.
- **Cross-cutting error taxonomy, RFC 9457 envelope, audit pipeline, metric catalog** — *Owned by `cpt-cf-account-management-feature-errors-observability`* (DECOMPOSITION §2.8). Sub-codes `idp_unavailable` and `idp_unsupported_operation` are catalogued authoritatively there; this feature emits them by name and defers envelope formatting, HTTP status mapping, audit emission, and metric sample naming to that feature.
- **AM-side user table, user projection cache, user-tenant binding table, or membership cache** — *Forbidden by `cpt-cf-account-management-constraint-no-user-storage`.* AM persists no local user state; every user operation is a live pass-through to the IdP through the contract.
