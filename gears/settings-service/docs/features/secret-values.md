<!-- Created: 2026-09-07 by Virtuozzo International GmbH -->
<!-- Updated: 2026-09-23 by Virtuozzo International GmbH -->

# Feature: Secret Values

- [ ] `p1` - **ID**: `cpt-cf-settings-service-featstatus-secret-values`

- [ ] `p1` - `cpt-cf-settings-service-feature-secret-values`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Set a Secret Value](#set-a-secret-value)
  - [Resolve a Secret on the Machine Path](#resolve-a-secret-on-the-machine-path)
  - [Remove a Secret Value](#remove-a-secret-value)
  - [Read a Secret Administratively](#read-a-secret-administratively)
  - [Stage a Secret Ahead of the Batch](#stage-a-secret-ahead-of-the-batch)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Secret Reference and Store Principal](#secret-reference-and-store-principal)
  - [Secret Handle Encoding](#secret-handle-encoding)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Secret Manager over the Credential Store](#secret-manager-over-the-credential-store)
  - [Reference Only, Never Plaintext](#reference-only-never-plaintext)
  - [The Machine Path Is the Only Plaintext Path](#the-machine-path-is-the-only-plaintext-path)
  - [No Human Reveal](#no-human-reveal)
  - [Removal Releases the Entry](#removal-releases-the-entry)
  - [The Placeholder Is Not a Credential](#the-placeholder-is-not-a-credential)
  - [A Staged Secret Outlives the Redirect](#a-staged-secret-outlives-the-redirect)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Holds `secret`-trait values in the platform Credential Store and nowhere else. The settings row carries an opaque `secret_ref`, every administrative surface shows a mask, and the one path to plaintext is the SDK reader's `resolve_secret`, taken by a consuming gear, authorized against that specific setting and audited on every resolution. A lost secret is set again, never revealed.

### 1.2 Purpose

An administrator who can set a credential must not be able to read it back. Reading it back is what turns every settings administrator into a holder of every upstream credential, and what turns a settings database dump into a credential dump. So the plaintext takes one path in and one path out: in through the Value Writer, which hands it to the Secret Manager and keeps only the reference the store returns; out through the reader that gears already use for configuration, where the caller is a service resolving the setting it needs, checked per setting and recorded per resolution.

The Credential Store is the `credstore` gear. Each entry lives in the tenant the value belongs to, under a reference that names the setting and the tenant and is unique to the write that created it, and is owned by a principal that exists only for this gear. That ownership is what makes "nowhere else" true beyond this service's own tables: a tenant's users hold no path to the entry through the store's own API either. The store cannot join the row's transaction, so a write stores first, under its own reference, and commits the reference with the row; a write refused after that releases the entry it created, and a write that lands releases the entry the row held before. The live entry is never written over.

What the reader hands out for a secret is a handle, not a reference. The handle names the setting and the requested scope and nothing more, so a consumer cannot bypass the reader by taking the reference to the store itself, and the value is resolved again when the handle is used, so a credential changed after the handle was issued is the one that resolves.

A `secret` declaration's default is a placeholder, an empty value of the type, enforced where declarations are made. Reverting a scope returns it to the placeholder, and the placeholder is an ordinary value: the reader hands it out as it is — a `null` placeholder as the empty string — without asking the Credential Store, and a consumer that applies it reports it like any other value. An empty plaintext is therefore not a credential, and the reader does not tell an unset secret from one an administrator stored empty: the type admits the empty value, so a set of it is accepted like any other. The consumer **MUST** check the plaintext before using it as a key, a password or a token, and treat an empty one as its backend not being configured.

**Requirements**: `cpt-cf-settings-service-fr-typed-value-validation`, `cpt-cf-settings-service-fr-audit-mutations`

**Principles**: `cpt-cf-settings-service-principle-machine-only-secrets`, `cpt-cf-settings-service-principle-fail-closed`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-settings-service-actor-platform-admin` | Sets and removes secret values at any scope; sees every one of them masked |
| `cpt-cf-settings-service-actor-tenant-admin` | Sets and removes secret values within its subtree under the same write gate as any value; sees them masked |
| `cpt-cf-settings-service-actor-internal-caller` | The consuming gear that resolves a secret to plaintext through the SDK reader, per setting, and is recorded doing so |
| `cpt-cf-settings-service-actor-authz-resolver` | Decides `read` on the value resource naming the declaration for the machine caller, and `read`/`write`/`delete` on the store's secret type for this gear's principal |
| `cpt-cf-settings-service-actor-compliance-reviewer` | Reads `secret_use` records in a setting's history, with the value masked |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) — §5.7 Security, Secrets & Audit; *GTS Type Validation, Trait Discovery & Secret Protection*
- **Design**: [DESIGN.md](../DESIGN.md) — §1.3 (*Secrets Never Take a Human Path*), §4.1 (`secret_ref` on `SettingValue`, `SecretHandle`, `DataClassification`), §4.2 (Component: Secret Manager; Component: Value Writer, *Set atomicity model*), §4.5 (`SettingsReaderClient::resolve_secret`), §4.8 (*No `reveal` action*), §4.7 (Table `setting_values`), §6 (*Verified caller identity for the SDK traits*)
- **DECOMPOSITION**: [DECOMPOSITION.md](../DECOMPOSITION.md) entry 2.9
- **Dependencies**: entry 2.8, whose commit hands a secret's plaintext to the Secret Manager port and persists the reference; entry 2.5, whose resolver finds the winning row and whose cache holds references only; entry 2.6, which records the write and the resolution; entry 2.3 and entry 2.10, which refuse a non-placeholder default on a secret declaration; the `credstore` gear as the Credential Store.
- **Not applicable**: Verified machine caller identity is R2 (DESIGN §6): in process the caller is whoever holds the hub, so the per-setting check and the `secret_use` attribution use the `SecurityContext` the caller presents. Envelope encryption in the persistence layer is an open alternative, not built. No reveal endpoint, permission, event or metric exists, by design. Rotation and expiry of entries are the store's concerns, not modelled here.

## 2. Actor Flows (CDSL)

### Set a Secret Value

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-secret-values-set`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- The plaintext is in the Credential Store, the settings row carries only the reference, the audit record carries a mask, and the response shows a mask

**Error Scenarios**:
- Any refusal of the value write gate: authorization, tenant access, scope class, step-up, `If-Match`, type validation
- The Credential Store cannot answer, and nothing is written locally

**Steps**:
1. [x] - `p1` - Actor sends PUT /settings-service/v1/settings/{key}/value?tenant={tenant_id} with the plaintext as the value, through the Value Writer gate of entry 2.8 unchanged - `inst-sv-set-1`
2. [x] - `p1` - Validate the plaintext against the declared type as any value is validated; a secret is still a typed value - `inst-sv-set-2`
3. [x] - `p1` - With the caller's `If-Match` already judged against the current row (a stale or missing tag stops the write before this step), derive a reference unique to this write and the store principal for `(key, tenant)` through the reference process, and DB: INSERT a `pending_secrets` row naming it — the write's intent, recorded before the entry exists — before the row's transaction opens, since the store cannot join it - `inst-sv-set-3`
4. [x] - `p1` - Credential Store: create the entry under that reference, `private` to that principal in that tenant; create only, so nothing this write does touches the entry the row currently holds - `inst-sv-set-4`
5. [x] - `p1` - **IF** the store refuses or cannot answer → **RETURN** rejected `503`; no row and no record are written, and the plaintext is dropped; the intent row stays, since an unanswered create may have landed, and the sweep releases whatever it finds under that reference once the window has passed - `inst-sv-set-5`
6. [x] - `p1` - DB: in the one transaction entry 2.8 commits, write the row with the new `secret_ref` and `value` NULL and its audit record with both images masked, and DELETE the intent row; **IF** the intent row is already gone → **RETURN** rejected `503`, the sweep having released the entry, so no row commits pointing at a released entry; **IF** the row held a reference before → carry it out as superseded - `inst-sv-set-6`
7. [x] - `p1` - **IF** the transaction does not commit, the tag being stale or the database refusing → Credential Store: release the entry created in step 4, then DELETE its intent row once the release succeeded, so a refused write leaves nothing behind and the live entry is untouched; **IF** the release fails → keep the row for the sweep and log it - `inst-sv-set-7`
8. [x] - `p1` - After the commit: Credential Store: release the superseded entry, once nothing can point at it any more; **IF** the release fails → log the orphan, the committed row being the truth - `inst-sv-set-8`
9. [x] - `p1` - **RETURN** `200` with `old_value` and `new_value` carrying the mask token and `masked` true, so the response never echoes what was sent - `inst-sv-set-9`

### Resolve a Secret on the Machine Path

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-secret-values-resolve`

**Actor**: `cpt-cf-settings-service-actor-internal-caller`

**Success Scenarios**:
- The plaintext reaches an authorized consuming gear and one `secret_use` record is stored with the value masked
- A scope where no row with a reference wins resolves to the declaration's empty default, handed out and recorded the same way

**Error Scenarios**:
- The handle is malformed, reported as an invalid argument
- No declaration at the handle's key, or the declaration is retired
- The declaration is not `secret`-classified, so there is nothing to resolve
- The caller is not authorized to read that setting
- The winning row's reference names no entry in the Credential Store, or the winning row holds no reference and is not the default, reported as the value not found, which the SDK projects to `SecretNotConfigured`
- The Credential Store or the audit store cannot answer

**Steps**:
1. [x] - `p1` - Consuming gear calls `SettingsReaderClient::resolve_secret` with the handle it took from `get_effective`'s value - `inst-sv-resolve-1`
2. [x] - `p1` - Decode the handle through the handle process; **IF** malformed → **RETURN** invalid argument - `inst-sv-resolve-2`
3. [x] - `p1` - Resolve the effective value at the handle's key and scope afresh — from the store in the freshness form of the read, never from this replica's effective-value cache, so a reference rotated after the cache was filled is what resolves; **IF** no declaration → **RETURN** `NotFound` on the declaration; **IF** retired → **RETURN** `Retired`; **IF** the declaration is not `secret`-classified → **RETURN** invalid argument - `inst-sv-resolve-3`
4. [x] - `p1` - Authorize the caller for `read` on the value resource naming that declaration through the `PolicyEnforcer` PEP; **IF** denied or undecidable → **RETURN** `Unauthorized`, before the store is asked anything and whether or not a credential exists - `inst-sv-resolve-4`
5. [x] - `p1` - **IF** no row with a reference won, the effective value being the declaration's empty default → take the empty string as the plaintext, whichever empty value of its type the placeholder is (`""`, `null`, `[]` or `{}`), and ask the Credential Store nothing; **IF** the winning row holds no reference and is not the default → **RETURN** `NotFound` on the value - `inst-sv-resolve-5`
6. [x] - `p1` - Otherwise Credential Store: fetch the plaintext for the winning row's reference in the winning row's tenant; **IF** the store has no entry → **RETURN** `NotFound` on the value; **IF** it cannot answer → **RETURN** `Unavailable` - `inst-sv-resolve-6`
7. [x] - `p1` - Append a `secret_use` record for the key at the requested scope's tenant, actor the caller's subject, post-image masked, in its own transaction; **IF** it cannot be written → **RETURN** `Unavailable` and hand out no plaintext - `inst-sv-resolve-7`
8. [x] - `p1` - **RETURN** the plaintext; it is neither cached nor logged, and the cache keeps holding the reference only - `inst-sv-resolve-8`
9. [x] - `p1` - On every exit of this flow, count `settings_secret_use_total` by `result`: `allowed` once the plaintext of step 8 is returned, `denied` when step 4 refused; any other outcome — a malformed handle (step 2), a missing credential (steps 5–6), a store or audit outage — counts neither. The refusal of step 4 is also counted by the enforcement point on `settings_authz_denial_total` under `operation` `read` — deliberately, the two counters answer different questions - `inst-sv-resolve-9`

### Remove a Secret Value

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-secret-values-remove`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- The row is gone, the scope resolves to the placeholder, and the store entry it held is released

**Error Scenarios**:
- Any refusal of the value write gate
- The store cannot release the entry after the commit, which is logged and leaves an orphan, never a live row without a record

**Steps**:
1. [x] - `p1` - Actor sends DELETE /settings-service/v1/settings/{key}/value?tenant={tenant_id} or POST /settings-service/v1/settings/{key}/value/revert?tenant={tenant_id}, through the write gate and commit of entry 2.8 - `inst-sv-remove-1`
2. [x] - `p1` - In the commit, **IF** the removed row carried a reference → carry it out of the transaction as released, so the store is touched only once the row is durably gone - `inst-sv-remove-2`
3. [x] - `p1` - After the commit: Credential Store: delete the released entry; **IF** it is already absent → nothing to do; **IF** the store cannot answer → log the orphaned reference and continue, since the local state is the truth and a later set creates the entry again - `inst-sv-remove-3`

### Read a Secret Administratively

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-secret-values-admin-read`

**Actor**: `cpt-cf-settings-service-actor-platform-admin`

**Success Scenarios**:
- Every read, browse, write response and history entry shows the mask token for a `secret`-classified value, and the SDK reader shows an opaque handle

**Error Scenarios**:
- None of its own; the read surfaces' own refusals apply

**Steps**:
1. [x] - `p1` - Actor reads a setting, browses a category, receives a write response or lists history through the REST surfaces of entries 2.5, 2.6 and 2.8 - `inst-sv-aread-1`
2. [x] - `p1` - Replace a `secret`-classified payload with the mask token whatever the caller's entitlements; mask a `pii` payload unless `read_unmasked` is granted; pass a `public` payload through - `inst-sv-aread-2`
3. [x] - `p1` - In the SDK reader, hand a `secret`-classified value out as the opaque handle for the requested scope, whether a credential is configured or only the placeholder resolves, so the shape does not disclose which - `inst-sv-aread-3`

### Stage a Secret Ahead of the Batch

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-secret-values-stage`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- The plaintext is in the Credential Store under this gear's principal before the caller leaves for step-up, the caller holds only an opaque `pending_id`, and the later batch commits the entry without a second store leg

**Error Scenarios**:
- Any refusal of the value write gate short of step-up: authorization, tenant access, scope class, type validation
- The declaration is not `secret`-trait
- The Credential Store cannot answer, and nothing is written locally
- The batch names a `pending_id` that is unknown, expired, staged by another subject, or staged for a different `(setting, tenant)`

**Steps**:
1. [x] - `p1` - Actor sends POST /settings-service/v1/settings/{key}/secret-stage?tenant={tenant_id} with the plaintext as the value, before any step-up, through the Value Writer gate of entry 2.8 with step-up verification skipped: nothing live changes yet - `inst-sv-stage-1`
2. [x] - `p1` - **IF** the declaration is not `secret`-trait → **RETURN** `400`; a staged reference is for a value that never travels inline - `inst-sv-stage-2`
3. [x] - `p1` - Validate the plaintext against the declared type exactly as a set does - `inst-sv-stage-3`
4. [x] - `p1` - Credential Store: create the entry under a reference of the reference process, `private` to this gear's principal in that tenant, as steps 3-5 of the set flow do, the intent row included; **IF** the store refuses or cannot answer → **RETURN** `503` and drop the plaintext - `inst-sv-stage-4`
5. [x] - `p1` - The intent row of step 4 is the `pending_secrets` row the token names — `(pending_id, declaration_id, tenant_id, subject_id, secret_ref, created_at, expires_at)` with `expires_at` ten minutes past now; write an audit record naming the stage, distinct from a commit; **IF** the record cannot be written → release the entry and the row as a refused set does; **IF** the intent row is gone because the declaration was purged meanwhile → release the entry and **RETURN** `404` - `inst-sv-stage-5`
6. [x] - `p1` - **RETURN** `200` with `pending_id` and `expires_at`, never the reference and never the plaintext - `inst-sv-stage-6`
7. [x] - `p1` - On a later batch change whose value is `{ "pending_id": ... }` for a `secret`-trait declaration: DB: SELECT the row by `pending_id`; **IF** none, **OR** its `(declaration_id, tenant_id)` differs from the change's, **OR** its `subject_id` is not the batch's actor, **OR** `expires_at` has passed → reject that change `invalid`, the row untouched - `inst-sv-stage-7`
8. [x] - `p1` - Otherwise adopt its `secret_ref` as the staged reference — that change rejected in the batch's result (`outcome` `rejected`, `error` `conflict`, `secretness_changed` named in `detail`; the request itself is answered, not refused `409`), the token left claimable, when the setting is declared by its own type and that type no longer says secret, as a restart inside the token's life can make it — skip the store leg, and commit as steps 6-9 of the set flow commit, DELETEing the row inside that transaction with `expires_at` re-asserted in the same statement; a commit that fails leaves the row and the entry in place — the entry was the stage's to create, not the batch's to release — so the token stays claimable until it expires and is the sweep's after. Adoption still skips the store leg for the value itself; when a subscription qualifies, the one fetch of the staged plaintext for the expected hash lands with entry 2.13 (`inst-ca-record-12` of `cpt-cf-settings-service-flow-consumer-activation-record`) - `inst-sv-stage-8`
9. [x] - `p1` - A sweep on `expires_at`: release each expired row's entry from the Credential Store, then DELETE the row; **IF** the release fails → keep the row and retry it on the next pass; the lifecycle's sweep checks for shutdown before each row and stops there, letting only the release in flight finish, so rows it did not reach wait for the next pass - `inst-sv-stage-9`

## 3. Processes / Business Logic (CDSL)

### Secret Reference and Store Principal

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-secret-values-reference`

**Input**: A setting key and the tenant the value belongs to

**Output**: The reference the entry of one write is stored under and the security context this gear presents to the store

**Steps**:
1. [x] - `p1` - Derive a name-based UUID of the key under this gear's namespace, and with the tenant the prefix `cf-settings-{key uuid}-{tenant uuid}` every entry of the pair shares, carrying the key's identity without the characters the store's alphabet forbids - `inst-sv-ref-1`
2. [x] - `p1` - Compose the reference as that prefix and a nonce unique to this write, within the store's `[a-zA-Z0-9_-]` alphabet and length, so a write refused after the store leg cannot have altered the live entry and a superseded or removed entry is released by name - `inst-sv-ref-2`
3. [x] - `p1` - Build the store context with a fixed settings-service principal as subject, the service-principal subject type, the target tenant as subject tenant, and the first-party wildcard token scope, so the entry lives in the tenant the value belongs to, only this gear's principal reads it back, the platform's token-scope enforcer — which fail-closes on an empty scope set before authorization is consulted at all — does not refuse the call, and authorization looks the grant up for the machine that holds it: an **omitted** subject type is read as an unlabelled person, not as "no user", and loses the gear its own role assignment. Neither the type nor the scope widens anything — they decide which grant is consulted and whether evaluation proceeds, while the narrow role assignment stays the authoritative limit - `inst-sv-ref-3`
4. [x] - `p1` - **RETURN** the reference and the context - `inst-sv-ref-4`

### Secret Handle Encoding

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-secret-values-handle`

**Input**: A setting key and the scope a consumer asked for, or a handle to decode

**Output**: An opaque `SecretHandle`, or the key and scope it was issued for

**Steps**:
1. [x] - `p1` - Encode the key and scope as JSON, then base64url without padding under the version prefix `sh1.`; nothing else rides in it: no reference, no winning tenant, no credential coordinates - `inst-sv-handle-1`
2. [x] - `p1` - Decode by requiring the prefix, reversing the encoding and parsing the two fields; **IF** any step fails → **RETURN** invalid argument without echoing the token - `inst-sv-handle-2`
3. [x] - `p1` - Treat the scope as a request, not a fact: the value is resolved again when the handle is used, so a credential set or removed after the handle was issued is what resolves - `inst-sv-handle-3`

## 4. States (CDSL)

Not applicable. A secret setting has a row with a reference or has none; the entry in the store follows the row, created by the set that the row records and released when that row is removed or points elsewhere, and nothing is transitioned between.

## 5. Definitions of Done

### Secret Manager over the Credential Store

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-manager`

The system **MUST** bind the Secret Manager port to the `credstore` gear's client, implementing `store_secret`, `resolve_plaintext` and `delete_secret`, **MUST** present a fixed settings-service principal in the target tenant with `private` sharing so that no administrative principal can read an entry back through the store, **MUST** present the first-party wildcard token scope on that context, because the call carries no bearer token and the platform refuses a scopeless one before authorization runs, **MUST** name the service-principal subject type on it, because an omitted type classifies the caller as a person and the gear's role assignment is a machine's, **MUST** store each write create-only under the reference of the reference process, unique to that write, and **MUST** report a store that cannot answer as unavailable rather than storing plaintext locally. Every entry about to be created **MUST** be recorded in `pending_secrets` under its minted reference before the create, and the record consumed inside the write's commit, so an entry whose answer was lost is the sweep's within the pending window rather than an orphan.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-set`
- `cpt-cf-settings-service-flow-secret-values-resolve`
- `cpt-cf-settings-service-flow-secret-values-remove`
- `cpt-cf-settings-service-algo-secret-values-reference`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- Entities: Secret Manager port, `SecretRef`
- External: `credstore` gear, `CredStoreClientV1`

### Reference Only, Never Plaintext

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-reference-only`

A write to a `secret`-trait declaration **MUST** hand the plaintext to the store before the row's transaction opens and persist only the reference the Secret Manager returned, in the same transaction as its audit record, **MUST** leave `value` NULL, and **MUST** be refused as unavailable when the store cannot answer. Plaintext **MUST NOT** enter `setting_values`, the effective cache, any audit record, or a write response.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-set`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- DB Table: `setting_values`
- Entities: `SettingValue`, `secret_ref`
- API: `PUT /settings-service/v1/settings/{key}/value`

### The Machine Path Is the Only Plaintext Path

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-machine-path`

`SettingsReaderClient::resolve_secret` **MUST** be the only operation yielding plaintext, **MUST** authorize the caller for `read` on the value resource naming that declaration before the store is asked anything, **MUST** append one `secret_use` record per resolution with the value masked and refuse the plaintext when the record cannot be written, **MUST** never cache plaintext, **MUST** hand out a secret that resolves to its declaration's empty default as the empty string — whichever empty value of its type the placeholder is, never the text `null`, `[]` or `{}`, and the same text the expected hash of an activation state is taken over — without asking the Credential Store and with the same `secret_use` record as any resolution, and **MUST** answer a winning reference whose store entry is gone as `NotFound` on the value, which the SDK projects to `SecretNotConfigured`, rather than `Unauthorized`. It **MUST** count each resolution on `settings_secret_use_total` by `result` — `allowed` when plaintext is returned, the empty default of an unconfigured secret included, `denied` when the gate refuses — and count no other outcome — not a malformed handle, a missing credential nor a store or audit outage.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-resolve`
- `cpt-cf-settings-service-algo-secret-values-handle`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`, `cpt-cf-settings-service-constraint-rbac-policy-enforcer`

**Touches**:
- SDK: `SettingsReaderClient::resolve_secret`, `SecretHandle`
- Entities: `SecretHandle`, `AuditRecord` (`secret_use`)

### No Human Reveal

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-no-reveal`

No REST operation **MAY** return a secret's plaintext: every administrative read, browse, write response and history entry **MUST** carry the mask token for a `secret`-classified value, `pii` **MUST** be masked unless the caller holds `read_unmasked`, and the SDK reader **MUST** hand a `secret`-classified value out as the opaque handle whether or not a credential is configured.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-admin-read`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- API: `GET /settings-service/v1/settings/{key}`
- API: `GET /settings-service/v1/settings`
- API: `GET /settings-service/v1/settings/{key}/history`
- SDK: `SettingsReaderClient::get_effective`

### Removal Releases the Entry

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-cleanup`

Removing, reverting or superseding a row that carries a reference **MUST** delete that store entry after the row's transaction has committed, a write whose transaction does not commit **MUST** delete the entry it created, both **MUST** treat an already absent entry as done, and both **MUST** log rather than fail when the store cannot answer, since the committed local state is the truth and the live entry is never the one released.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-remove`
- `cpt-cf-settings-service-flow-secret-values-set`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- API: `DELETE /settings-service/v1/settings/{key}/value`
- API: `POST /settings-service/v1/settings/{key}/value/revert`
- Entities: Secret Manager port

### The Placeholder Is Not a Credential

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-placeholder`

A `secret`-trait declaration **MUST** carry an empty placeholder default that is also a value of its type (`""` for a string-shaped secret, `null` only where the type admits it), refused otherwise on every path declarations are registered through, and a scope with no row **MUST** resolve to that placeholder on every surface: masked on the administrative ones, and on the machine path handed out as an ordinary value, so a consumer that applies it reports a hash equal to the one recorded for it.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-resolve`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- Entities: `SettingDeclaration` (`default_value`), `SecretHandle`

### A Staged Secret Outlives the Redirect

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-secret-values-stage`

The system **MUST** let an interactive caller stage a `secret`-trait value ahead of step-up, storing it in the Credential Store under this gear's principal exactly as a set does and answering with an opaque `pending_id` and its expiry — never the reference and never the plaintext — **MUST** accept a `pending_id` in place of a value for that declaration in a later batch, adopting the staged entry only when the row exists, is unexpired, names the same `(setting, tenant)` and was staged by the batch's own subject, **MUST** consume the row inside the commit that adopts it, re-asserting its expiry in the same statement, so a commit that fails leaves the token claimable and the entry in place, and **MUST** release an expired row's entry before removing the row, keeping the row when the release fails so the next pass retries it. Staging **MUST NOT** require step-up, since nothing live changes until the batch, and **MUST** be audited as a stage distinct from a commit.

**Implements**:
- `cpt-cf-settings-service-flow-secret-values-stage`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- API: `POST /settings-service/v1/settings/{key}/secret-stage`, `POST /settings-service/v1/settings/batch`
- Entities: `pending_secrets`, Secret Manager port
- External: `credstore` gear, `CredStoreClientV1`

## 6. Acceptance Criteria

- [x] Setting a value on a `secret`-trait declaration stores an entry in the Credential Store, `private` to the gear's principal in the target tenant, and a row whose `value` is NULL and whose `secret_ref` names that entry under the key-and-tenant prefix; the plaintext appears nowhere in `setting_values`
- [x] The write response, the setting read, the category browse and the history all carry the mask token for that setting, and the audit record's images are masked
- [x] Setting the same secret again creates a new entry, points the row at it and releases the previous entry after the commit, leaving one row and one live entry; a set refused on `If-Match` releases the entry it created and leaves the live one untouched
- [x] With the Credential Store unavailable, a secret write is refused `503` and no row or record is written
- [x] A secret write whose store create lands but whose answer is lost leaves a `pending_secrets` row naming the entry for the sweep to reclaim; a committed write leaves no such row, and a write refused on its tag releases the entry and the row together
- [x] The SDK reader returns the opaque handle as the value of a `secret`-classified setting whether or not a credential is configured, and the handle contains neither the reference nor the winning tenant
- [x] `resolve_secret` returns the plaintext to an authorized caller and stores one `secret_use` record with the value masked, whose actor is the caller's subject
- [x] `resolve_secret` for a caller denied `read` on that declaration returns `Unauthorized` and touches neither the store nor the audit store
- [x] `resolve_secret` on a secret with no credential at any scope returns the declaration's empty default as its plaintext (`""` for a string-shaped secret), asks the Credential Store nothing and stores one `secret_use` record like any resolution; a winning reference whose store entry is gone returns `NotFound` on the value, which the SDK projects to `SecretNotConfigured`
- [x] A malformed handle is refused as an invalid argument without echoing it
- [x] Staging a `secret`-trait value before step-up creates a `private` entry under the gear's principal and a `pending_secrets` row, and answers with `pending_id` and `expires_at` only; the response carries neither the reference nor the plaintext
- [x] A batch change carrying that `pending_id` commits the staged entry as the row's `secret_ref` with no second store leg, and the `pending_secrets` row is gone afterwards; a batch change carrying a `pending_id` staged by another subject, for another setting or tenant, or past its expiry is rejected `invalid` and the row is untouched
- [x] Staging a non-secret declaration is refused `400`; staging with the Credential Store unavailable is refused `503` with no token handed out and no audit record, the intent row written before the create being left for the sweep
- [x] An expired, unclaimed stage is removed by the sweep together with its Credential Store entry; when the store cannot release the entry the row is kept and the next pass retries
- [x] A batch change adopting a `pending_id` whose commit is refused leaves the token claimable and the entry in place, and the same token buys the write on the retry
- [x] A claim past the row's expiry is refused by the statement that would consume it, whatever a check a moment earlier saw
- [x] Removing or reverting a secret row deletes the store entry after the commit, and the scope resolves to the placeholder afterwards
- [x] No plaintext is ever present in the effective cache; the cached entry carries the reference only
- [x] `resolve_secret` resolves the reference from the store, never from this replica's effective-value cache: a credential rotated after the cache was filled with the old reference resolves to the new plaintext, and the cache still holds the old reference afterwards, unpopulated by the resolution (unit)
- [x] A `secret`-trait declaration with a non-empty default is refused at registration
- [x] An allowed resolution counts one `allowed` on `settings_secret_use_total`
- [x] A resolution the gate refuses counts one `denied` and one `settings_authz_denial_total` denial under `operation` `read`
- [x] A malformed handle, a missing credential and a store outage count nothing on `settings_secret_use_total`
