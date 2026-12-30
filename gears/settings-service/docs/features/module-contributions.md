<!-- Created: 2026-09-06 by Virtuozzo International GmbH -->
<!-- Updated: 2026-12-02 by Virtuozzo International GmbH -->

# Feature: Module-Contributed Declarations

- [ ] `p1` - **ID**: `cpt-cf-settings-service-featstatus-module-contributions`

- [ ] `p1` - `cpt-cf-settings-service-feature-module-contributions`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Register Declarations on Boot](#register-declarations-on-boot)
  - [Retire Declarations](#retire-declarations)
  - [Declare Settings by Published Types](#declare-settings-by-published-types)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Contributed Key Admission](#contributed-key-admission)
  - [Reconcile One Declaration](#reconcile-one-declaration)
  - [Upgrade Migration to a New Major](#upgrade-migration-to-a-new-major)
  - [Setting Type Registration](#setting-type-registration)
  - [Declaration Read off a Published Type](#declaration-read-off-a-published-type)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Contribution Contract in the SDK](#contribution-contract-in-the-sdk)
  - [Reconciler Operations](#reconciler-operations)
  - [Namespaced Keys and Auto-Vivified Categories](#namespaced-keys-and-auto-vivified-categories)
  - [Reconcile Cases](#reconcile-cases)
  - [Upgrade Migration](#upgrade-migration)
  - [Type Registered Before the Row](#type-registered-before-the-row)
  - [Contributed Declarations Are Immutable to Administrators](#contributed-declarations-are-immutable-to-administrators)
  - [In-Process Only](#in-process-only)
  - [Settings Declared by Published Types](#settings-declared-by-published-types)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Lets a gear register its own setting declarations from its init on every boot, idempotently, and retire them when it stops shipping them — through the `SettingsContributionClient` trait resolved from `ClientHub`, never through REST. The module supplies the derived half of each key and the value type it validates against; the reconciler extracts the category from the key, creates it if absent, registers the setting's type before inserting the row, and carries stored values across an upgrade to a new major with re-validation rather than silent coercion.

### 1.2 Purpose

Declaration ownership and value ownership are split on purpose: the gear that owns configuration declares it, and administrators change its values without being able to alter the declaration. That split is what lets the configuration surface grow with every installed gear and no core change, and it is why this path — not the administrative `POST` — is how most declarations come to exist.

The reconcile is idempotent and runs on every boot of the owning gear. A repeated call is safe, a version bump is picked up on the next start, and no separate install or upgrade hook is needed. What the owning gear owes is the ordering — it calls once the Settings Service is reachable, which it guarantees by naming `settings-service` in its `deps` — and its own failure posture when the call fails. What this service owes is that the reconcile is idempotent and returns a typed error.

Three rules keep an unattended reconcile from doing damage. A changed value type at the same major is not a metadata edit and is refused: accepting it would leave stored values under a type they were never validated against, and the contribution is telling us a new major rather than an edit. A higher major is an upgrade migration: the predecessor and its values are retained, every value is copied to the successor and re-validated, and what does not validate is flagged for review rather than coerced. And a module may not retype on revive, because the reconcile runs with nobody watching.

The key is the module's own: `gts.cf.core.settings.setting_type.v1~<vendor>.<package>.<category>.<name>.vN~`, derived from the abstract base this gear registers at init ([ADR-002](../ADR/ADR-002-setting-key-gts-type-id.md)). Its third segment is the category, which is therefore the gear's property and changes only with a new id.

A gear may instead declare a setting by publishing the setting's own type, and make no call at all. The type is a JSON document derived from the second base this gear publishes, `gts.cf.core.settings.setting_type.v2~`: `value` narrowed to the fields of the setting, each field carrying its default as `default`, `title` and `description` as the label and the description, and the rest of the declaration in `x-gts-traits`, which the types registry checks against the base's vocabulary. The base is the closed record of one value, and a value is always an object: a setting of one flag is an object of one field. This service reads those types from the manifests of the gears of its own process, at its init; the registry's copies are only compared with them, because the registry does not say who published a type, so a gear of another process declares no setting this way. Each type is reconciled exactly as a contributed declaration — except that it composes and registers no type, since the gear's own is the type. The key says which way a setting is declared, and a call that names a key under the second base is refused.

**Requirements**: `cpt-cf-settings-service-fr-module-contributed-declarations`, `cpt-cf-settings-service-fr-contributed-lifecycle`

**Principles**: `cpt-cf-settings-service-principle-declaration-value-split`, `cpt-cf-settings-service-principle-consume-gts`, `cpt-cf-settings-service-principle-fail-closed`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-settings-service-actor-contributing-module` | Registers and retires its own declarations from its init, supplying the derived half of each key, the value type, the Schema Default and the metadata |
| `cpt-cf-settings-service-actor-types-registry` | Holds the abstract `setting_type` base and receives each contributed setting's composed type before its row is inserted; owns the curated value types the declarations name |
| `cpt-cf-settings-service-actor-platform-admin` | Changes the values of contributed settings and may not edit or retire their declarations |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) — §5.8 Module-Contributed Settings; §5.2 (type-versioning policy)
- **Design**: [DESIGN.md](../DESIGN.md) — §4.2 (Component: Module Contribution Reconciler, including *Upgrade migration* and the worked example; Component: Declaration Management — *Declaration mutation classes*), §4.4 (Events Emitted), §4.5 (`SettingsContributionClient` trait), §4.7 (GTS Type & Schema Identifiers — *When the type is registered*, *Retiring a declaration does not unregister its type*; Compatibility mode for value types), §4.8 (Trusted-Caller Boundary), §4.9 (Gear init)
- **DECOMPOSITION**: [DECOMPOSITION.md](../DECOMPOSITION.md) entry 2.10
- **Dependencies**: entry 2.4 for the Type Validator that checks every default and every copied value, and for the `setting_values` table an upgrade copies rows into; entry 2.3 for the declaration entity, its classification derivation and the administrative immutability of contributed rows; entry 2.2 for the category the reconciler reuses or creates; entry 2.1 for the abstract `setting_type` base registered at init and the Audit Emitter every changed row is recorded through.
- **Not applicable**: The administrative `POST /settings-service/v1/declarations` and its evolve-by-re-declaring are entry 2.3. Values of contributed settings are set through the value write path of entry 2.8, and a gear that must write a value does so as a service principal there, never through this contract. Verified module identity is R2: `owner_module` is caller-supplied and never an authorization input, and the trait is bound in-process only. Disposition of retained values on full gear removal is an open question in the design. Dependency Groups over contributed settings are R3.

## 2. Actor Flows (CDSL)

### Register Declarations on Boot

- [ ] `p1` - **ID**: `cpt-cf-settings-service-flow-module-contributions-register`

**Actor**: `cpt-cf-settings-service-actor-contributing-module`

**Success Scenarios**:
- Every declaration in the set reconciled — inserted, updated in place, upgraded to a new major, or reactivated — with a count of each outcome; a repeated call changes nothing
- A category named by a key's third segment created on first use and reused thereafter

**Error Scenarios**:
- A key that is not a well-formed derived half under the settings base, or whose category segment is missing
- A value type not present in the catalogue, a Schema Default that fails it, or a non-empty default on a secret-trait type
- A changed value type at the same major
- The types registry, the validator, or the database unavailable

**Steps**:
1. [ ] - `p1` - Actor resolves `SettingsContributionClient` from `ClientHub` in its own init — having named `settings-service` in its `deps` so this gear initialized first — and calls `register_declarations` with its `owner_module` and the full set of declarations it ships from its `post_init` hook, while Settings Service uses the legacy registry client, its init-time declarations become readable at `legacy_finalize_after_application_init`, before application `post_init`; the database-backed registry API has no such ready-mode barrier - `inst-mc-reg-1`
2. [x] - `p1` - **FOR EACH** contributed declaration → invoke contributed key admission; **IF** it refuses → record the item's error and continue with the rest, since one malformed setting must not take the gear's whole set down - `inst-mc-reg-2`
3. [x] - `p1` - **FOR EACH** admitted declaration → reuse the category whose slug is the key's category segment, or create it with that slug as both key and display name, in one transaction with the declaration it is created for - `inst-mc-reg-3`
4. [x] - `p1` - **FOR EACH** admitted declaration → invoke reconcile one declaration, matched by its version-stripped path - `inst-mc-reg-4`
5. [x] - `p1` - Publish `declaration_registered` for every inserted or upgraded declaration, `declaration_reactivated` for every revived one, and `declaration_updated` for every in-place metadata change, and write one audit record per **changed** row — carrying no tenant, since a declaration sits at no scope, so the write asks the Tenant Resolver for nothing; a boot that converges writes neither; the pass ends with the end-of-request publish of replica coherence (`cpt-cf-settings-service-flow-replica-coherence-publish`) for every key it retired, revived, upgraded or reclassified, under a correlation id minted once per pass - `inst-mc-reg-5`
6. [x] - `p1` - **RETURN** the `ReconcileResult` with the counts of registered, updated, retired and reactivated declarations and the per-item errors; a set that changed nothing returns all zeros and no error - `inst-mc-reg-6`

### Retire Declarations

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-module-contributions-retire`

**Actor**: `cpt-cf-settings-service-actor-contributing-module`

**Success Scenarios**:
- The named declarations marked retired, their values retained but excluded from resolution, their types left registered

**Error Scenarios**:
- A key the module does not own, or that does not exist
- A key that is already retired, which is a no-op rather than an error

**Steps**:
1. [x] - `p1` - Actor calls `retire_declarations` with its `owner_module` and the keys it no longer ships - `inst-mc-ret-1`
2. [x] - `p1` - **FOR EACH** key → DB: SELECT the declaration; **IF** none, **OR** its `owner_module` differs → record the item's error and continue - `inst-mc-ret-2`
3. [x] - `p1` - **IF** already retired → count nothing and continue - `inst-mc-ret-3`
4. [x] - `p1` - DB: UPDATE setting_declarations SET status = 'retired' in one transaction with its audit record; retain every row in `setting_values`; do not unregister the type, so a later re-registration is a lookup rather than a re-mint - `inst-mc-ret-4`
5. [x] - `p1` - Evict the local cache for the key at every scope and publish `declaration_retired`; accumulate the key for the pass's end-of-request publish - `inst-mc-ret-5`
6. [x] - `p1` - **RETURN** the `ReconcileResult` with the retired count and the per-item errors; a read of a retired key now resolves as the distinct retired outcome; the pass ends with the end-of-request publish of replica coherence (`cpt-cf-settings-service-flow-replica-coherence-publish`) for every key it retired, revived, upgraded or reclassified, under a correlation id minted once per pass - `inst-mc-ret-6`

### Declare Settings by Published Types

- [ ] `p1` - **ID**: `cpt-cf-settings-service-flow-module-contributions-published`

**Actor**: `cpt-cf-settings-service-actor-contributing-module`

**Success Scenarios**:
- Every setting type a gear of this process published under the second base declared as a `module_contributed` setting, with no call from the gear; a repeated pass changes nothing
- The next major of a setting published as a new type carries the predecessor's values across, the older type not reconciled again while its gear still ships it
- A revision, a deletion or a higher major that another publisher wrote to the registry reported and not followed

**Error Scenarios**:
- A published type that constrains the tenant or the subject of a value, or whose Schema Default fails its own `value`
- A published type whose leaf name another active setting of its category holds — the same name declared by a call, or another gear's
- A published type whose category cannot be created because a category of another key holds its name
- A changed Schema Default or scope class at the same major
- The database unavailable. The types registry unavailable once the gear runs costs the comparison alone; one that does not admit the manifests while the runtime publishes them fails that publication, and then no application gear is started and this gear's init does not run

**Steps**:
1. [ ] - `p1` - Actor publishes, with its GTS manifest, one type per setting derived from `gts.cf.core.settings.setting_type.v2~`; the runtime admits the manifest before any application `init`, and the registry refuses a type whose `x-gts-traits` break the base's vocabulary or whose `value` is not an object. A manifest the registry refuses fails the publication, and the runtime then starts no application gear at all: that happens before this gear's init and is no per-item error of it - `inst-mc-pub-1`
2. [x] - `p1` - At this gear's init, take every type the gears linked into this process publish under the second base, from the gears' own manifests and not from the registry, each resolved here against this build's base - `inst-mc-pub-2`
3. [x] - `p1` - **FOR EACH** listed type → **IF** its id is not a setting key under the second base — the base itself, a type derived from a setting type → skip it; **IF** it is listed as deleted, which no document of this process is → set it aside for retirement; otherwise invoke the declaration read off a published type, and **IF** that refuses → record the item's error and continue with the rest - `inst-mc-pub-3`
4. [x] - `p1` - Keep, on each version-stripped path, the declaration of the highest major only among the types a declaration was read off: a gear may still ship the type of an older major beside the next, and reconciling it beside its successor would be refused as a regression on every pass. A higher major that makes no declaration leaves the choice to the next one below it. A chosen major whose declaration is then refused is not replaced by a lower one - `inst-mc-pub-4`
5. [x] - `p1` - **FOR EACH** remaining declaration → invoke reconcile one declaration under the module its key names (`<vendor>.<package>`), with two differences from a call: the value type is not vetted as one, being the setting's own type, and no setting type is composed or registered, the gear's own being the type - `inst-mc-pub-5`
6. [x] - `p1` - **FOR EACH** type set aside as deleted → retire the declaration at its key as its owner; a key that was never declared is skipped without an error. No document of this process is listed as deleted, so in this gear's own start nothing is retired here, and a deletion in the registry is only reported (step 8). A setting whose type is no longer shipped stays declared until its owner retires it: the gear drops the document from its manifest and calls `retire_declarations` with the full setting key and the `<vendor>.<package>` the declaration is stored under, as the retire flow above. An administrator cannot do it, a `module_contributed` declaration being its gear's alone - `inst-mc-pub-6`
7. [x] - `p1` - **RETURN** the `ReconcileResult`; a per-item error — of a type the registry admitted and this service does not take, as one whose Schema Default its own `value` refuses — is logged and costs that setting alone, and only a pass that could not run fails this gear's start. A write the store refuses on a unique key or name is such an item and not a failure of the pass: its transaction is rolled back and the item read again once, which finds what another replica of the release committed in between, and a second refusal — a category of another key holding the name of the category to create — is reported as `name_taken` with nothing written - `inst-mc-pub-7`
8. [x] - `p1` - Once this gear serves and every five minutes while it runs — not at init, which does not wait on the registry for a comparison that decides nothing, and given up at cancellation when one is in flight — list the types the registry holds under the second base and compare each with the document of this process: log a type no gear of this process publishes, a type whose document differs, and a type held as deleted. A type of this process that does not resolve here is compared by its gear's document all the same, and is not reported as another gear's. Nothing is changed by it, and a registry that cannot be reached costs that comparison - `inst-mc-pub-8`

## 3. Processes / Business Logic (CDSL)

### Contributed Key Admission

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-module-contributions-key`

**Input**: A contributed declaration's key

**Output**: The key's category slug, leaf name, major and version-stripped path, or the refusal

**Steps**:
1. [x] - `p1` - Parse the key through the shared setting-key parser, which requires the fixed base and one derived type; **IF** it fails → **RETURN** refused with the parser's problem - `inst-mc-key-1`
2. [x] - `p1` - **IF** the derived half's category segment is absent or not a well-formed slug → **RETURN** refused as `KeyNotNamespaced`; a contributed key is namespaced to its gear by construction and files under the category its third segment names - `inst-mc-key-2`
3. [x] - `p1` - Take the leaf name from the type token and the major from the version suffix, and form the version-stripped path — the derived half without its `.vN` — which is what "the same setting across versions" means - `inst-mc-key-3`
4. [x] - `p1` - **RETURN** the category slug, leaf name, major and stripped path - `inst-mc-key-4`

### Reconcile One Declaration

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-module-contributions-reconcile`

**Input**: An admitted contributed declaration, its category, and the declarations already stored on its version-stripped path

**Output**: The row inserted, updated, upgraded or reactivated, or the refusal

**Steps**:
1. [x] - `p1` - **IF** `value_type_id` does not name a value type — a type under `gts.cf.core.settings.` outside the catalogue `type_*`, or a type whose own schema is marked `x-gts-abstract` → **RETURN** refused for that item as `not_a_value_type`; **IF** the type is registered but its schema does not build into a validator, as when it refers to a type outside its own parent chain → **RETURN** refused for that item as `value_type_unsupported`; resolve the value type's trait set; derive `has_secret_trait` and the classification — `secret` from the trait and never from the caller, otherwise the caller's `pii` or `public`; **IF** the caller supplied `secret` on a non-secret type, or a non-empty default on a secret-trait type → **RETURN** refused - `inst-mc-rec-1`
2. [x] - `p1` - Validate the Schema Default against `value_type_id` through the Type Validator, a supplied `display_name` against its bound (1..256 Unicode characters after trimming, no control characters), and a supplied `description` against the bound an administrator's create and update apply (at most 4096 Unicode characters); **IF** any fails → **RETURN** refused for that item with field-level detail — a bad default as today, a bad `display_name` as the item error `display_name_invalid`, an over-long `description` as `description_too_long` — since a declaration must have a valid default, a `display_name` the console cannot show is refused like any invalid field, and a `description` the column cannot hold would otherwise fail on `PostgreSQL` as a storage error and be stored on `SQLite` - `inst-mc-rec-2`
3. [x] - `p1` - **IF** no declaration exists on the stripped path → **IF** another active declaration holds the leaf name in the category — the same derived half declared the other way, or another gear's setting — **RETURN** refused as `leaf_name_taken` with nothing written, a category holding one active setting of a name; otherwise invoke setting type registration, then DB: INSERT the row with `source = module_contributed`, the `owner_module`, `status = active`, the classification, `display_name` as supplied (trimmed) or `NULL`, `requires_step_up` as supplied or `true`, and `anonymous_exposable` as supplied or `false`, refusing the latter on `secret` or `pii`; **RETURN** registered - `inst-mc-rec-3`
4. [x] - `p1` - **IF** a declaration exists at the same major **AND** its `value_type_id` differs → **RETURN** refused as `ValueTypeChanged`, whatever its status: a retype is a new major, and this path runs with nobody watching; **IF** the derived `has_secret_trait` differs from the stored one — which only a setting declared by its own type can show at an unchanged `value_type_id`, its type having changed sides in place → **RETURN** refused as `secretness_changed`, the row untouched: the stored values stay inline or by reference as they were put - `inst-mc-rec-4`
5. [x] - `p1` - **IF** a declaration exists at the same major **AND** is active → DB: UPDATE its descriptive metadata — `display_name` included, cleared when the contribution omits it — and classification in place, preserving every administrator-set value; **IF** the classification changed → re-sync the denormalized copy on the setting's value rows in the same transaction; when the classification or the domain affinity changed, evict the key locally and accumulate it for the pass's end-of-request publish of replica coherence (`cpt-cf-settings-service-flow-replica-coherence-publish`); **RETURN** updated - `inst-mc-rec-5`
6. [x] - `p1` - **IF** a declaration exists at the same major **AND** is retired → **IF** another active declaration took its leaf name in the category meanwhile → **RETURN** refused as `leaf_name_taken` with nothing written; otherwise DB: UPDATE status = 'active' and its metadata (`display_name` included, cleared when the contribution omits it), re-validate every retained value held inline against the type and flag what fails with `needs_review` and its detail — a row the flag no longer reaches fails the reconcile rather than being reported flagged; a `secret` row is left as it stands, no credential being read here, so a flag an upgrade put on it is kept — evict the cache, accumulate the key for the pass's end-of-request publish, and **RETURN** reactivated - `inst-mc-rec-6`
7. [x] - `p1` - **IF** the contributed major is higher than the highest stored → **IF** the active predecessor on the path is owned by another module, or by an administrator → **RETURN** refused `not_owner`, since the upgrade would retire that row and take over the path; otherwise invoke the upgrade migration and **RETURN** registered - `inst-mc-rec-7`
8. [x] - `p1` - **IF** the contributed major is lower than the highest the path has used → **RETURN** refused `major_regression` for that item, judged before any of the steps above — whether a row of that major exists or not, and whatever the status of the higher one: reviving an older major beside a live newer one would break the one active major a path holds, and a gear does not roll a setting back by re-registering an older major - `inst-mc-rec-8`

### Upgrade Migration to a New Major

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-module-contributions-upgrade`

**Input**: The active predecessor on the stripped path and the contributed successor at a higher major

**Output**: The successor active with the predecessor's values carried over, the predecessor retired

**Steps**:
1. [x] - `p1` - **IF** the successor's derived `has_secret_trait` differs from that of the predecessor as read under its lock and found active (step 3) → **RETURN** refused as `secretness_changed` before anything is retired: the copy carries a reference as a reference and an inline value inline, and nothing here moves a value across the secret boundary. A predecessor found retired there carries no value and refuses nothing here: the item is read again (step 3). Otherwise DB: UPDATE the predecessor SET status = 'retired', its values retained, so exactly one major on the path is active — and first, because the two majors share a leaf name in one category and `uq_declaration_category_slug` admits one active row for that pair; the whole migration is one transaction, so nothing outside it observes the moment the path has no active major - `inst-mc-up-1`
2. [x] - `p1` - Invoke setting type registration for the successor's key, then DB: INSERT the successor row with the contributed (trimmed) `display_name` or `NULL`, its default validated against its own value type - `inst-mc-up-2`
3. [x] - `p1` - Take the predecessor's own update lock and read the predecessor again under it: **IF** it was retired since it was chosen — by its owner, or by another replica that carried it to a major of its own → **RETURN** refused as `path_changed` with nothing written: what stands on the path now is not that row's to say, so the item is run once more from the read of the path, as an ordinary one, and gives what it would have given had the retirement come first; a second such change is reported and leaves the item for the next start. Otherwise **FOR EACH** value row of the predecessor, read under an update lock taken after the declaration's own and before the retirement of step 1, so the copy is of the latest committed rows and a write gated while the predecessor was active is either copied or, waiting on that lock, refused → validate it against the successor's value type, then, once the successor exists, copy it to the successor at the same scope, carrying `set_by` and `set_by_tenant` unchanged; **IF** it fails → insert it flagged `needs_review` with the validator's detail, excluded from resolution until an administrator corrects it, never coerced. A `secret` row holds a reference and no value: the credential is read from the Secret Manager and validated the same way, as the text the store holds or as what that text parses to, and the copy carries the reference. The credentials are read **before this transaction**, on a connection of their own — a store that runs in this process answers through its own database connection, which a task holding a transaction is refused — with one `secret_use` audit record per credential read, written on that connection under the predecessor's key, in its tenant and with the value masked, so that a read stays recorded whatever becomes of the upgrade; under the lock each row takes the verdict read for that row and that reference, and **IF** a row has none, its credential having been set since → **RETURN** refused as `credentials_changed` with nothing written, on which the item is run once more, the credentials read again, and a second such refusal is reported; **IF** it does not fit, **OR** the store holds no entry for the reference → the copy is flagged `needs_review` with a detail that says which of the two and nothing of the credential; **IF** the store cannot answer → **RETURN** refused as `secret_store_unavailable` with nothing retired and nothing copied, the predecessor staying active with its values and the upgrade tried again at the next start - `inst-mc-up-3`
4. [x] - `p1` - Commit the successor, the copies and the retirement in one transaction with the audit records, so a failure leaves the predecessor active and untouched - `inst-mc-up-4`
5. [x] - `p1` - Evict the cache for both keys at every scope; accumulate the key for the pass's end-of-request publish, the retired predecessor and the new successor both; succession stays derivable from the keys alone — the same stripped path, the highest major below — and no pointer is stored - `inst-mc-up-5`
6. [x] - `p1` - **RETURN** with the successor active; readers of the old key receive the distinct retired outcome and drop the dependency - `inst-mc-up-6`

### Setting Type Registration

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-module-contributions-type`

**Input**: A setting key and the `value_type_id` its values validate against

**Output**: The setting's own type registered in the types registry, derived from the base

**Steps**:
1. [x] - `p1` - Compose the setting's type schema: identified by the key, deriving from the abstract `gts.cf.core.settings.setting_type.v1~` base this gear registered at init, and composed with the value type the declaration names — carrying **no** `default`, since the Schema Default lives in `default_value` alone - `inst-mc-type-1`
2. [x] - `p1` - Call the types registry's type-schema registration before the row is inserted; **IF** the registry reports the base absent → **RETURN** unavailable, since the base is registered at this gear's init and its absence means the gear is not the one that started - `inst-mc-type-2`
3. [x] - `p1` - **IF** the type is already registered → read the registered schema back; **IF** its payload names the same value type → treat it as success: registration is idempotent, so a retry after a failed insert reuses the type rather than minting a second one, and a type with no declaration resolves but names nothing; **IF** it names another value type → **RETURN** conflict carrying both, since the registered identity and the declaration's value shape must not drift; the write is conditional on the revision read, so a registration made in between is read again and judged the same way; **IF** the schema cannot be read back or the deadline passes → **RETURN** unavailable; **IF** the registry's registration policy admits no new type of the key's vendor → **RETURN** refused as `vendor_not_admitted`; **IF** the value type is at major 0 and the key is not → **RETURN** refused as `value_type_unsupported`, since the registry lets no stable type refer to major 0; **IF** the type at the key was deleted → **RETURN** refused as `setting_type_deleted`, since a deleted type is never registered again — each of the three for that item alone and after its transaction is rolled back - `inst-mc-type-3`
4. [x] - `p1` - **RETURN** registered; a later retirement of the declaration leaves the type in place - `inst-mc-type-4`

### Declaration Read off a Published Type

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-module-contributions-published-type`

**Input**: A setting key under the second base, the document its gear authored, and the type's effective traits as resolved against the base

**Output**: The contributed declaration the type states, or the refusal

**Steps**:
1. [x] - `p1` - Take the type's id as the key, and the key itself as `value_type_id`: the value's shape is the `value` of the setting's own type - `inst-mc-pubtype-1`
2. [x] - `p1` - **IF** the authored document marks the type abstract (`x-gts-abstract`) → **RETURN** refused as `not_a_value_type`: an abstract type is a base for other types and describes no value a setting could hold, as an abstract value type is refused on a call. **IF** the authored document states anything of the record beyond its `value` → **RETURN** refused as `record_field_constrained`: the tenant and the subject are the record's own fields, a value is checked in a record that carries no tenant of its own and no subject, and a rule on them would be declared without being enforced. Every place a schema is put on the record is read, at any depth: the document, the members of `allOf`, `anyOf` and `oneOf`, the schemas under `not`, `if`, `then` and `else`, a schema a dependency states, and what a `$ref` inside the document leads to. A rule is a level that names `tenant_id`, `subject_type` or `subject_id` in `properties`, in `required`, in a dependency, or by a pattern of `patternProperties` (a pattern that cannot be read names any field); one that judges the fields it does not name (`additionalProperties`) or the record as a whole (`propertyNames`, `minProperties`, `maxProperties`, `const`, `enum`); and a `$ref` at the level of the record to any document but the base, that document not being read here. What is under `value` is the setting's own. Otherwise put the Schema Default together from the authored document — the resolved schema drops a `default` written beside a `$ref`: a `default` on `value` is the whole of it, the last in document order where the type states more than one; else each field of `value` contributes its `default`, an object field without one the defaults of its own fields, and a field with neither is left out, the empty object when no field states one; the fields are read wherever they are stated — in the document, in `value`, or in a field of it, directly or in a member of its `allOf` at any depth — and members that each state part of one object field are put together field by field, the later member stating a field both name; what a member of `anyOf` or `oneOf` states is no default. **IF** the id versions the setting with more than a major (`…<name>.v2.0~`) → **RETURN** refused as `key_not_namespaced`: a setting is versioned by its major alone, and the major of such a key would be read as 1 - `inst-mc-pubtype-2`
3. [x] - `p1` - Take `scope_class`, `data_classification`, `mode`, `requires_step_up`, `anonymous_exposable`, `domain_affinity` and `licence_feature` from the effective traits, the base's defaults already filled in; a `data_classification` of `secret` declares no classification of its own, the reconcile deriving it from the type's traits; **IF** `scope_class` or `data_classification` is absent, or any of them is not what the vocabulary allows → **RETURN** refused as `traits_invalid`, since the base and this reader have drifted apart. The base bounds `domain_affinity` and `licence_feature` at 256 characters, so a type that states a longer one does not resolve and never reaches this step - `inst-mc-pubtype-3`
4. [x] - `p1` - Take `display_name` from `title` and `description` from `description`, each absent when the document has none - `inst-mc-pubtype-4`
5. [x] - `p1` - **RETURN** the declaration - `inst-mc-pubtype-5`

## 4. States (CDSL)

Not applicable. The declaration lifecycle — active, retired, reactivated — is the state machine of entry 2.3, which this feature drives through its own paths; a contributed declaration has no additional state.

## 5. Definitions of Done

### Contribution Contract in the SDK

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-sdk`

The SDK **MUST** carry a `ContributedDeclaration` that names the full setting key, the `value_type_id`, the Schema Default, the scope class, and the optional `display_name`, `mode`, `description`, `domain_affinity`, `licence_feature`, `data_classification` (`public` or `pii` only), `requires_step_up` and `anonymous_exposable`; a `SettingKey` constructor composing a contributed key from vendor, package, category, name and major; and a `ReconcileResult` counting registered, updated, retired and reactivated declarations and carrying per-item errors. `SettingsContributionClient` **MUST** expose `register_declarations` and `retire_declarations`.

**Implements**:
- `cpt-cf-settings-service-flow-module-contributions-register`
- `cpt-cf-settings-service-flow-module-contributions-retire`

**Constraints**: `cpt-cf-settings-service-constraint-key-is-gts-type-id`

**Touches**:
- Entities: `ContributedDeclaration`, `ReconcileResult`, `SettingKey`

### Reconciler Operations

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-operations`

The system **MUST** implement `SettingsContributionClient` in process and register it into `ClientHub` at init, **MUST** make `register_declarations` idempotent so a repeated call converges the gear's set and changes nothing, **MUST** continue past a refused item and report it per item, **MUST** publish the registered, updated, retired and reactivated events, and **MUST** write one audit record per changed row — with **no tenant**, a declaration having no scope to be at, so that the reconcile resolves nothing through the Tenant Resolver and cannot be stopped by its absence while the contributing gear is still starting. It **MUST NOT** resolve the root tenant on this path: a declaration is platform-wide and has no scope, so a record could only be written against a borrowed one, and borrowing it means asking the Tenant Resolver while the contributing gear is still starting; the end-of-request publish of replica coherence uses the root tenant's id the broker client cached, or is skipped (`cpt-cf-settings-service-flow-replica-coherence-publish`).

**Implements**:
- `cpt-cf-settings-service-flow-module-contributions-register`
- `cpt-cf-settings-service-flow-module-contributions-retire`

**Constraints**: `cpt-cf-settings-service-constraint-audit-and-events`

**Touches**:
- Entities: `SettingsContributionClient`, `ReconcileResult`

### Namespaced Keys and Auto-Vivified Categories

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-key`

A contributed key **MUST** parse through the shared setting-key parser as the fixed base followed by one derived type, **MUST** be refused as `KeyNotNamespaced` when its category segment is absent or malformed, and **MUST** file under the category its third segment names, which the reconciler **MUST** reuse by slug or create with that slug as both key and name.

**Implements**:
- `cpt-cf-settings-service-algo-module-contributions-key`

**Constraints**: `cpt-cf-settings-service-constraint-key-is-gts-type-id`

**Touches**:
- DB Table: `categories`, `setting_declarations`
- Entities: `SettingKey`, `Category`

### Reconcile Cases

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-reconcile`

Matched by version-stripped path, the reconciler **MUST** insert a new setting with `source = module_contributed`, **MUST** update descriptive metadata (`display_name` included, cleared when omitted) and classification in place at the same major while preserving administrator-set values and re-syncing the denormalized classification, **MUST** refuse, for that item alone, a `display_name` that is empty after trimming, longer than 256 Unicode characters or contains a control character, **MUST** refuse a changed `value_type_id` at the same major as `ValueTypeChanged` whatever the declaration's status, **MUST** reactivate a retired declaration at the same major with its retained values re-validated when that major is the highest the path has used, and **MUST** refuse, for that item alone, a lower major than the highest — whether a row of it exists, and whatever the higher one's status. `secret` **MUST** be derived from the value type's trait and never accepted from the caller, and every default **MUST** be validated before a row is written.

**Implements**:
- `cpt-cf-settings-service-algo-module-contributions-reconcile`

**Constraints**: `cpt-cf-settings-service-constraint-gts-value-validation`

**Touches**:
- DB Table: `setting_declarations`, `setting_values`
- Entities: `SettingDeclaration`

### Upgrade Migration

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-upgrade`

A higher major on the same path **MUST** insert the successor, copy every predecessor value to it and re-validate each copy against the successor's value type, flag a failing copy `needs_review` with its detail rather than coerce it, retire the predecessor so exactly one major is active, and commit all of it in one transaction. It **MUST** refuse, with `not_owner` and nothing written, when the active predecessor is not the caller's: the migration retires that row and re-registers the path under the caller's name, which is a takeover unless the caller already owns it. Succession **MUST** be derived from the keys and never stored. The copy of every value **MUST** carry its `set_by` and `set_by_tenant` unchanged.

**Implements**:
- `cpt-cf-settings-service-algo-module-contributions-upgrade`

**Touches**:
- DB Table: `setting_declarations`, `setting_values`
- Entities: `SettingDeclaration`, `SettingValue`

### Type Registered Before the Row

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-type`

Before a contributed declaration's row is inserted, its own type **MUST** be registered in the types registry, derived from the abstract `setting_type` base and composed with its value type, carrying no `default`. Registration **MUST** be idempotent, an absent base **MUST** surface as unavailable, a vendor the registry's policy does not admit, a value type at major 0 under a stable key and a key whose type was deleted **MUST** each be refused per item (`vendor_not_admitted`, `value_type_unsupported`, `setting_type_deleted`) with nothing of the item kept, and retiring the declaration **MUST NOT** unregister the type.

**Implements**:
- `cpt-cf-settings-service-algo-module-contributions-type`

**Constraints**: `cpt-cf-settings-service-constraint-key-is-gts-type-id`

**Touches**:
- Entities: types registry client

### Contributed Declarations Are Immutable to Administrators

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-immutable`

A `module_contributed` declaration **MUST** be refused `409 ContributedDeclarationImmutable` on the administrative update and retire paths, while its values **MUST** remain settable through the value write path under the ordinary rules.

**Implements**:
- `cpt-cf-settings-service-flow-module-contributions-register`

**Touches**:
- Entities: `SettingDeclaration`

### In-Process Only

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-trust`

While the release is Embedded-only, the contribution trait **MUST** be bound in process, the gear **MUST** publish no REST contract for it and **MUST** fail startup when configuration asks for a remote binding, and `owner_module` **MUST** be recorded as an attribute and never used as an authorization input.

**Implements**:
- `cpt-cf-settings-service-flow-module-contributions-register`

**Constraints**: `cpt-cf-settings-service-constraint-supplied-as-gear`

**Touches**:
- Entities: `SettingsContributionClient`

### Settings Declared by Published Types

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-module-contributions-published`

The SDK **MUST** publish the abstract base `gts.cf.core.settings.setting_type.v2~` as the closed record of one value, whose `value` is an object, with the closed trait vocabulary of a declaration, in which `scope_class` and `data_classification` are required, and its key parser **MUST** accept a key under either base and say which. The system **MUST** declare, as `module_contributed` and with no call from the owning gear, every setting whose type a gear of its own process publishes under that base, from the document that gear carries and not from the registry's copy — at its init, logging a type that makes no declaration without failing its start — **MUST** reconcile only the highest major on a path among the types a declaration can be read off — a higher major that makes no declaration leaving the choice to the next one below it, and a chosen major whose declaration is then refused not being replaced by a lower one — **MUST NOT** follow a revision, a deletion or a higher major the registry holds that no gear of this process authored, **MUST** report each such difference once it serves and on a timer, without its init waiting on the registry for it, and **MUST NOT** compose or register a type for such a setting. It **MUST** refuse, as `declared_by_type`, a contribution call that names a key under that base. The Schema Default of such a setting **MUST** be put together from the defaults of the fields of its `value`, and a type that constrains the tenant or the subject of a value **MUST NOT** be declared. A value of such a setting **MUST** be an object, validated inside the record the type describes against the type's schema as resolved in this process, with its fault positions reported as positions of the value, and the setting **MUST** be a secret exactly when the type's `data_classification` says so.

**Implements**:
- `cpt-cf-settings-service-flow-module-contributions-published`
- `cpt-cf-settings-service-algo-module-contributions-published-type`

**Constraints**: `cpt-cf-settings-service-constraint-key-is-gts-type-id`, `cpt-cf-settings-service-constraint-gts-value-validation`

**Touches**:
- DB Table: `categories`, `setting_declarations`, `setting_values`
- Entities: `SettingKey`, `SettingDeclaration`, types registry platform client

## 6. Acceptance Criteria

- [x] A gear registering three declarations on a fresh database gets `registered = 3`, three active rows with `source = module_contributed`, three registered types, and its category created by slug; the same call again returns all zeros and changes nothing
- [x] A key whose derived half lacks a category segment is refused as `KeyNotNamespaced`, and the other declarations in the same call are still reconciled
- [x] A Schema Default failing its value type is refused with field-level detail and inserts no row and no type
- [x] A `secret` classification supplied by the caller on a non-secret type is refused; a secret-trait type derives `secret` and refuses a non-empty default
- [x] Re-registering a setting at the same major with a new description updates the row in place and leaves every stored value intact
- [x] Re-registering a setting at the same major with a different `value_type_id` is refused as `ValueTypeChanged`, and the stored declaration and its values are untouched
- [x] Re-registering a retired setting at the same major reactivates it, and a retained value that no longer validates is flagged `needs_review` with a detail and falls through on read
- [x] Registering `…sett1.v2~` with a different value type while `…sett1.v1~` is active with two values creates `v2` active, copies both values with the failing one flagged, retires `v1`, and leaves all of it or none of it when the transaction fails
- [x] Registering a major lower than the active one is refused
- [x] Re-registering a retired lower major beside an active higher one is refused `major_regression` for that item, the rest of the batch is reconciled, and the lower major stays retired; with the higher major retired too the lower one still stays retired, and only the highest comes back
- [x] The setting's type exists in the types registry before its row, a retry after a failed insert reuses it, and retiring the declaration leaves it registered
- [x] Retiring a key the module does not own is refused per item; retiring an already retired key changes nothing
- [x] After a retire, a read of the key resolves as the distinct retired outcome and every value row remains
- [x] Every registration, upgrade, reactivation, retirement and in-place metadata update publishes its event and writes one audit record whose tenant is absent; a boot that changes nothing writes neither, and no path resolves the root tenant, so a contribution never depends on the Tenant Resolver being serviceable at gear start; the end-of-request publish of replica coherence uses the root tenant's id the broker client cached, or is skipped (`cpt-cf-settings-service-flow-replica-coherence-publish`)
- [x] `PATCH` and `DELETE` on a contributed declaration return `409 ContributedDeclarationImmutable`, while a value write to it succeeds under the ordinary rules
- [x] `SettingsContributionClient` is resolvable from `ClientHub` after init, and a configuration naming a remote binding for it fails startup
- [x] Re-registering at the same major with a new `display_name` updates it in place, moves `updated_at` and not `last_change_at`, and leaves every stored value intact, and re-registering without it clears the stored one
- [x] A contributed `display_name` empty after trimming, longer than 256 Unicode characters or containing a control character is refused for that item as `display_name_invalid` with field-level detail while the other items in the call are still reconciled
- [x] A contributed `description` longer than 4096 Unicode characters is refused for that item as `description_too_long`, on a first registration and on an update in place alike, while the other items in the call are still reconciled
- [x] An administrator cannot change a contributed `display_name`: `PATCH` returns `409 ContributedDeclarationImmutable`
- [x] An upgrade copies every value with its original `set_by` and `set_by_tenant` unchanged
- [x] A tenant administrator's own value stays shown to that tenant after a module upgrade
- [x] A gear of this process publishing a setting type under `setting_type.v2~` gets, with no call, an active `module_contributed` declaration whose `value_type_id` is its own key, whose default is the defaults of the fields of the type's `value` put together, whose label and description are the type's `title` and `description`, and whose category is created by slug; a second pass changes nothing
- [x] The real types registry refuses a setting type with no `scope_class`, no `data_classification`, an unknown scope class, a trait outside the vocabulary, or a `value` that is a text or a list, and answers an admitted one with the base's defaults filled in
- [x] The real types registry admits a revision of a setting type that adds an optional field and a revision of the base that adds an optional trait, and refuses the revision that makes either required
- [x] A published type that constrains the tenant or the subject of a value, or whose Schema Default its own `value` refuses — a required field that no `default` supplies, its own or that of `value`, among them — is reported per item while the other types are declared
- [x] A type that gains an optional field without a default at the same major changes nothing in the declaration, and a value carrying the field passes
- [x] A value of a type-declared setting is accepted or refused by the `value` of its own type, a value that is no object is refused, a fault inside a value is reported at `value/<path>`, and a key no gear of this process publishes a type under is an unknown type
- [x] A type whose `data_classification` is `secret` is declared `secret` and takes only the empty object as its default
- [x] A type that changes to or from `secret` at the same major is refused as `secretness_changed` and the row is not touched; the next major on the other side of the secret boundary is refused the same way, the predecessor staying active with its values
- [x] The next major of a `secret` setting reads each credential its tenants hold and checks it against its own type: one that does not fit, or that the store does not hold, is carried by reference and held for review, with a detail that names nothing of the credential; the credentials are read before the upgrade's transaction and never inside it; each read is one `secret_use` record under the predecessor's key, which stays when the upgrade is refused or rolled back; a store that cannot answer costs that setting alone, refused as `secret_store_unavailable` with the predecessor left active; a credential set after the read is not carried unchecked — the item is run once more, and a second such write is refused as `credentials_changed`
- [x] A predecessor retired between the read of the path and its own lock is not upgraded from and nothing is written: the item is run once more against the path as it now is, and a second such change is refused as `path_changed`
- [x] A set to a setting whose declaration and own type disagree on secrecy is refused `409`, with nothing stored inline and nothing sent to the Secret Manager; with the two in agreement the value is taken
- [x] Publishing `…default_timing.v2~` while `…default_timing.v1~` is declared with a value carries the value across and retires `v1`; the next pass, with both types still published, changes nothing
- [x] A revision that drops `requires_step_up` and a higher major, written to the real types registry by another publisher and admitted by it, do not reach the declaration, and both are reported
- [x] A type only the registry holds declares nothing, and a type that makes no declaration does not stop the start
- [x] `register_declarations` with a key under `setting_type.v2~` is refused as `declared_by_type`, and no type is registered
