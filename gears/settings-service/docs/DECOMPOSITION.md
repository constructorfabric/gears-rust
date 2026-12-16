---
description: "Decomposition of the Settings Service gear into FEATURE candidates: the R1 read and write paths in two waves and the first R2 slice over the event broker — replica coherence, consumer activation and the activation read."
---

<!-- Created: 2026-08-10 by Virtuozzo International GmbH -->
<!-- Updated: 2026-10-31 by Virtuozzo International GmbH -->

# Decomposition: Settings Service

**Overall implementation status:**
- [ ] `p1` - **ID**: `cpt-cf-settings-service-status-overall`

<!-- toc -->

- [1. Overview](#1-overview)
- [2. Entries](#2-entries)
  - [2.1 Gear Foundation, SDK Contracts and Cross-Cutting Infrastructure &mdash; HIGH](#21-gear-foundation-sdk-contracts-and-cross-cutting-infrastructure-mdash-high)
  - [2.2 Category Management &mdash; HIGH](#22-category-management-mdash-high)
  - [2.3 Setting Declarations and Scope Class &mdash; HIGH](#23-setting-declarations-and-scope-class-mdash-high)
  - [2.4 Typed Value Validation &mdash; HIGH](#24-typed-value-validation-mdash-high)
  - [2.5 Effective Value Resolution, Defaults and Cache &mdash; HIGH](#25-effective-value-resolution-defaults-and-cache-mdash-high)
  - [2.6 Audit Store and History &mdash; HIGH](#26-audit-store-and-history-mdash-high)
  - [2.7 Tenant Access Restrictions &mdash; HIGH](#27-tenant-access-restrictions-mdash-high)
  - [2.8 Validate and Set Values &mdash; HIGH](#28-validate-and-set-values-mdash-high)
  - [2.9 Secret Values &mdash; HIGH](#29-secret-values-mdash-high)
  - [2.10 Module-Contributed Declarations &mdash; HIGH](#210-module-contributed-declarations-mdash-high)
  - [2.11 Search & Discoverability &mdash; MEDIUM](#211-search--discoverability-mdash-medium)
  - [2.12 Replica Cache Coherence &mdash; HIGH](#212-replica-cache-coherence-mdash-high)
  - [2.13 Consumer Activation &mdash; HIGH](#213-consumer-activation-mdash-high)
  - [2.14 Activation Read &mdash; HIGH](#214-activation-read-mdash-high)
- [3. Feature Dependencies](#3-feature-dependencies)

<!-- /toc -->

## 1. Overview

This is a **partial decomposition, extended in waves**. It covers **R1** of DESIGN.md §2.3 — the release whose defining property is that it depends on no gear that does not exist — in two waves of entries, and the first **R2** slice, the event broker, in a third. It is not a complete split of the DESIGN, and it does not claim full requirement coverage; what it leaves out is listed at the end of this section with the release each item belongs to, so nothing is dropped silently.

**Selection rule**: a feature qualifies for a wave only if its dependency closure lies entirely within the waves decomposed so far, and only if every platform primitive it needs exists today. The remaining R2 and R3 items wait on things this gear does not own — verified machine caller identity, the platform-wide elevated session, the platform Audit Subsystem, a tenant-deleted signal, and per-feature licence entitlement — and are therefore not decomposed here; the activation machinery qualifies in wave 3 because the platform Event Broker exists.

**Wave 1 — the read path (2.1–2.5).** Foundation, then the category taxonomy, then declarations, then value validation, then effective-value resolution: a chain with no edge pointing outside the set. After 2.5 the service is functionally alive on its read path. An administrator can create a category and declare a typed setting against a curated GTS value type with a Schema Default, and any consumer can resolve that setting's effective value for a scope, with the inheritance trail and the hot-path cache behind it.

**Wave 2 — the write path and the rest of R1 (2.6–2.10).** The gear-local audit store, tenant access restrictions, validate-then-set value writes with the step-up gate built in this gear, secret values through the Credential Store, and module-contributed declarations. After 2.10 the service is R1-complete: an administrator sets, reverts, removes and clones values at any scope within their subtree, each write validated, step-up-verified where the declaration demands it, refused when stale, and audited in the same transaction; an ancestor restricts a descendant's access to a setting; a gear contributes declarations on every boot; and a consuming service resolves a secret's plaintext machine-only, with a secret-use record for each resolution.

**Wave 3 — the first R2 slice: the event broker (2.12–2.14).** These three entries qualify under the selection rule because their dependency closure lies within waves 1 and 2 and within one another, and the one primitive they need that waves 1 and 2 did not already use, the platform Event Broker, exists; the rest of R2 still waits on the platform primitives the rule names. The gear takes the broker as a soft dependency, so a write commits without it. Replica coherence (2.12) puts the `cache_invalidate` broadcast on the broker, so the several replicas R2 runs converge on a value one of them set, within `cache_ttl_seconds` whether or not a broadcast arrives. Consumer activation (2.13) ships the protocol of [DESIGN-activation](./DESIGN-activation.md) under [ADR-003](./ADR/ADR-003-thin-event-pull-report-activation.md) — a thin event carrying identifiers only, a pull of the current value, an outcome reported through the SDK — with one activation state per subscription, written in the change's own transaction, and the key's mutation lock, a `toolkit-db` advisory lock serializing every value, restriction and subscription mutation of a key, so that no activation is lost. The activation read (2.14) makes the account visible: which subscribers have confirmed a setting's current value at a tenant, and each report in the setting's history under the change it answers. Consumer activation is deliberately one entry: one protocol with one end-to-end definition of done (a subscribed gear is notified, re-reads and reports, and no activation is lost), which its implementation may deliver in slices. The three entries carry the priority of the design elements they deliver or extend, all `p1` in DESIGN-activation, since DESIGN.md §2.3 places consumer activation in R2; the `p3` on their requirement checkboxes is the PRD's and stays until the PRD is revised. After 2.14 a gear that materializes settings at startup subscribes to them, re-reads on a signal and reports what it applied, and the administrator who set a value sees whether its consumers run on it.

**Coverage** — stated precisely because a partial decomposition must not imply completeness (a sequence counts as covered when an entry names it in its *Sequences* line, with or without a checkbox), and because `cfs validate` does not enforce requirement coverage in a DECOMPOSITION (`fr.references.DESIGN` carries `coverage = true`; the DECOMPOSITION reference does not):

| Element | Covered here | Total | Remaining for later waves |
|---|---|---|---|
| PRD functional requirements | 24 | 29 | 5 |
| PRD non-functional requirements | 9 | 9 | 0 |
| DESIGN components (DESIGN.md and DESIGN-activation) | 17 | 18 | 1 |
| DESIGN principles (both documents) | 13 | 13 | 0 |
| DESIGN constraints (both documents) | 19 | 22 | 3 |
| DESIGN sequences (both documents) | 6 | 8 | 2 |

Counts are taken from the `**ID**` definitions in PRD.md, DESIGN.md and DESIGN-activation.md; "covered" means an entry of §2 names the element. The elements no entry names are:

- **Requirements**: `fr-anonymous-exposable`, `fr-domain-affinity-filtering`, `fr-feature-license-gating`, `fr-file-valued-settings`, `fr-standard-advanced-mode` — each is in the *Not decomposed yet* table above.
- **Component**: `component-actor-name-resolver` — the actor-name lookup the history read applies; no entry owns it yet.
- **Constraints**: `constraint-account-management-optional` (the actor-name lookup's optional dependency; no entry owns it yet), `constraint-files-by-reference` and `constraint-licence-entitlement-fail-closed` (both in the *Not decomposed yet* table).
- **Sequences**: `seq-file-valued-setting` (in the *Not decomposed yet* table) and `seq-history-actor-names` (no entry owns it yet).

One requirement is counted as covered while being split across releases: `cpt-cf-settings-service-fr-subject-scoped-values` asks for the subject identity model from v1 and lets resolution over subjects phase; the identity model — columns, partial unique indexes, subject-aware API shape — is in 2.4, and the resolution half is R2.

**Alignment with the rebased PRD and DESIGN.** The PRD and DESIGN moved while wave 1 was being implemented, and the wave-1 entries and their FEATUREs were reconciled to them rather than to the drafts they were carved from. The changes that reach this document:

- **A setting key is a GTS type identifier**, `gts.cf.core.settings.setting_type.v1~<vendor>.<package>.<category>.<name>.v1~`, derived from an abstract base the Settings gear owns and registers at init ([ADR-002](./ADR/ADR-002-setting-key-gts-type-id.md)). The value type is a separate fact of the declaration (`value_type_id`), no longer a half of the key, which is what lets an authorization policy name a setting or a wildcarded subtree of settings as a resource. ADR-001, which made the key an instance identifier, is retired.
- **Validate, then set** replaces the staged-change-and-Apply model. A value operation takes effect when the caller sets it, after inline validation and an `If-Match` check; a read-only validate call reports what a value would do; there is no pending state and no separate activation step (`cpt-cf-settings-service-fr-set-value`, `cpt-cf-settings-service-fr-validate-before-set`).
- **Platform scope is the root tenant's id**, never `NULL` and never a sentinel: every platform-scoped row and every audit resource id carries it, so a scoped read's `AccessScope` predicate can see it and the cascade collapses to one `IN` over the ancestor ids. The `@platform` audit sentinel is gone.
- **Audit is gear-local in R1.** The `AuditSink` port takes the mutation's transaction; its R1 binding appends to the gear's own `audit_records` table, and R2 adds shipping through the transactional outbox behind the same port.
- **Step-up is built here, not awaited.** Earlier revisions of this section deferred step-up to a contract owned by `authn-resolver`. The design now specifies the default binding as this gear's own: a `StepUpVerifier` port whose implementation has the platform's AuthN resolver authenticate the presented token and then checks `sub`, `auth_time` within a freshness window of at most five minutes, and `acr`/`amr` (DESIGN §4.2 *Value Writer*). It gates interactive writes to declarations that require elevated confirmation and the behavior-affecting declaration actions (`cpt-cf-settings-service-fr-authn-role-gating`, `cpt-cf-settings-service-fr-validate-before-set`). The only sanctioned non-verifying binding is `MockStepUpVerifier` inside the test harness.
- **Tenant access is a sparse decision, not a pair of flags.** `tenant_visible` and `tenant_overridable` are gone from the declaration; a `tenant_permissions` row of `read_only` or `hidden`, recorded by an ancestor's administrator, restricts one tenant for one setting, and absence means `overridable`. The declaration keeps two flags that gate people rather than scopes: `requires_step_up` (default `true`) and `anonymous_exposable` (default `false`, refused on `secret` or `pii`).
- **Licence gating is R2.** The `license-resolver` gear is documentation only, so the licence predicate the read surfaces will apply is left as a seam.

**Accepted narrowing — entitlement is decided once, at registration; notifications are not re-decided.** `cpt-cf-settings-service-fr-consumer-activation` requires that a notification carry *"never a setting it is not entitled to read"*. Entitlement to a setting is decided once, at registration: `register_subscription` takes the read decision for the key at the subscription's tenant, and a `403` leaves the key `refused` on the handle ([DESIGN-activation](./DESIGN-activation.md) §4.2 *Subscription Manager*, §4.8). What the PRD's clause is narrowed to is this: no per-delivery re-decision, so a later revoke or a `hidden` restriction does not stop a notification already due, and `hidden` never filters notifications; and the subscriber identity and the subscription tenant are taken on trust under the platform trusted-caller model (DESIGN.md §6). Co-tenant notifications reach every subscribing process, and the SDK drops those whose `subscriber` is not its own (DESIGN-activation §4.2 *Event Broker Client*, *Broker topology*). **This narrowing is intended and accepted.** It is recorded here rather than left in passing prose because it qualifies a PRD `MUST` (DESIGN-activation §3.2). Revisit if consumers ever cease to be trusted.

**Things to settle with the DESIGN owners**, none of which blocks a wave:

- `audit_records.declaration_key` is `NOT NULL`, and the canonical resource id is built from a setting key. Category mutations have no setting key, yet 2.2 audits them through the same emitter. Either the column becomes nullable or category audit gets its own resource form; until that is decided, 2.6 keeps the emitter's interface value-centric and records category mutations with the category key in the resource field.
- DESIGN §4.3 still carries `422` in several rule tables outside the Error Response Format section, which itself states that a validation rejection is the canonical invalid-argument category rendering as `400` with no `422` category. The FEATUREs and code follow the canonical-error ADRs and use `400`; the reason codes (`DefaultRequired`, `ValueTooLarge`, `SecretNotCloneable`, …) are kept.
- DESIGN §4.8 *Bootstrap* has the gear seed "a minimal category set" at startup, but no section names the set. The init step is specified without its contents until it does.
- DESIGN §4.9 has every consumed client declared with `#[toolkit::consumes]`, which requires the provider SDK's REST projection to exist. `tenant-resolver-sdk` and `event-broker-sdk` have none, so the tenant resolver and, from R2, the Event Broker are fetched from the hub at first use instead — the same thing in the Embedded profile R1 is limited to, but the declaration has to land in that SDK before the out-of-process profiles of R2.
- The default for an omitted `tenant` is stated twice in §4.3 and differently: "platform scope" on the read and write path notes, "the caller's own tenant" in the set rules. The FEATUREs assume the caller's own tenant, which for a platform administrator is the root tenant and therefore platform scope — the one reading that satisfies both sentences.
- DESIGN §4.8 names `read_unmasked` as the authorization action for the PII entitlement it gates unmasked reads on (§1.3 `DataClassification`, §4.2 *Secret Manager* `mask`). The read surface asks the `PolicyEnforcer` for `read_unmasked` on the value resource and unmasks `pii` only when it is granted; DESIGN §4.8 and the published permission catalogue carry the name. An omitted `tenant` resolves to the caller's own tenant, which for the root is platform scope, so both §4.3 wordings hold.
- DESIGN leaves how the step-up assertion travels to the implementation (§4.2 *Value Writer*: the parameter MAY be folded into the bearer token). The write surface reads an `X-Step-Up-Token` header and, absent, checks the bearer token itself, which a session re-authenticated just now satisfies through its own `auth_time`; the header name is this decomposition's, to be confirmed against `authn-resolver`'s step-up contract when it lands. With no `step_up` configuration section nothing is bound and every write to a declaration that requires step-up refuses; the demo catalogue opts its settings out of step-up except `api_token`, so the example server can exercise writes without an identity provider.
- §4.3 says the read's `last_change_at` is the ETag a write submits, but that field is the leak-safe maximum over the declaration and the resolved row, which may be an ancestor's. The FEATUREs guard a write on the target scope's **own** row — its `last_change_at`, or an absent-state tag when no row exists — and return that tag in `ETag`, distinct from the recency in the body.
- DESIGN §4.2 *Secret Manager* names no principal for the gear's own calls to the Credential Store. The Secret Manager presents a fixed settings-service principal, a name-based UUID, in the target tenant with `private` sharing, so that only this gear reads an entry back; a real deployment has to grant that principal `read`, `write` and `delete` on the generic secret type in the authorization policy, which the static authorizer of the e2e profile grants implicitly. And §4.8 defines no action for the machine path's per-setting check, so `resolve_secret` asks the `PolicyEnforcer` for `read` on the value resource with the declaration id as the resource id.
- DESIGN §4.2 *Secret Manager* has `store_secret` write "under a deterministic path". The implementation derives a deterministic prefix from the key and the tenant but stores each write under its own reference, create-only, because the Credential Store cannot join the row's transaction (§4.2 *Set atomicity model*) and toolkit-db refuses a fresh connection while one is open on the task: a write refused after the store leg must not have altered the live entry, so it releases the entry it created, and a write that lands releases the superseded one, the "applied-away" case `delete_secret` names.
- `audit_records.operation` is checked to the value operations only; restriction changes (2.7) and declaration and category mutations need entries too, or a second vocabulary.
- The administrative read carries no effective tenant access for the caller, so a console cannot tell from the response whether to offer an editor; the FEATUREs keep the design's shape and leave the field to the DESIGN owners.

**Not decomposed yet — R2 and R3, by owning component:**

| Requirement or element | Release | Where it will live |
|---|---|---|
| `cpt-cf-settings-service-fr-service-writes` | R2 | Value Writer (2.8) — the gate table already refuses a service principal on a `requires_step_up` declaration; the authorized service-write SDK operation `set_value` is R2 |
| `cpt-cf-settings-service-fr-anonymous-exposable` | R2 | the anonymous read route `GET /settings-service/v1/public/settings`; the declaration flag and its schema check ship in 2.3 |
| `cpt-cf-settings-service-fr-feature-license-gating`, `cpt-cf-settings-service-constraint-licence-entitlement-fail-closed` | R2 | the licence predicate seam in 2.3 and 2.5 reads; waits on the License Resolver gear |
| `cpt-cf-settings-service-fr-standard-advanced-mode` | tag R1 (2.5), mode-filtered reads R2 | mode-filtered reads; the preference is a field addition on the `simple-user-settings` contract |
| `cpt-cf-settings-service-fr-file-valued-settings`, `cpt-cf-settings-service-constraint-files-by-reference`, `cpt-cf-settings-service-seq-file-valued-setting` | R2 | a file-reference value type over the platform file store |
| `cpt-cf-settings-service-fr-subject-scoped-values` — resolution half | R2 | Value Resolver, over the identity model 2.4 delivers |
| tenant-deleted cleanup (DESIGN §4.4) | R2 | consumed once Account Management publishes the signal |
| the broker binding of the domain events of DESIGN §4.4 *Events Emitted* (value, declaration and secret-use events) | R2 | the Audit Emitter's `emit` publish path: 2.8, 2.9 and 2.10 raise the events through the port with the R1 binding, and their identifiers predate the broker's contract and are revisited when they are first published (DESIGN §4.4); no entry of wave 3 carries the broker publish |
| `cpt-cf-settings-service-fr-dependency-group-declaration` — enforcement | R3 | the all-or-nothing set of a group's members; the group **declaration** is in 2.3 |
| `cpt-cf-settings-service-fr-domain-affinity-filtering` | R3 | reads and search filtered by the caller's administrative domain |

## 2. Entries

### 2.1 Gear Foundation, SDK Contracts and Cross-Cutting Infrastructure &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-gear-foundation`

- **Purpose**: Establish the `settings-service-sdk` crate and the gear scaffold every later feature builds on: domain models and the `SettingKey` value object, the Settings Reader and Contribution client traits, the error taxonomy and its RFC-9457 Problem mapping, PostgreSQL persistence with migration tooling, REST and OData infrastructure, the `PolicyEnforcer` PEP with the `StepUpVerifier` port, and the Audit Emitter that all mutating features publish through.

- **Depends On**: None

- **Scope**:
  - SDK crate (`settings-service-sdk`): domain models, the `SettingKey` value object — a GTS type id under the Settings gear's abstract base `gts.cf.core.settings.setting_type.v1~` ([ADR-002](./ADR/ADR-002-setting-key-gts-type-id.md)), parsed once and never re-normalized — the `SettingsReaderClient` trait (DESIGN §4.5), the Contribution client trait,  the change-notification and outcome types the Settings Activation consumes, and the error taxonomy
  - Gear scaffold: `#[toolkit::gear]` annotated gear with `deps = [types_registry, credstore]` — the gears whose clients it resolves during its own init — and every consumed client (authorization resolver and tenant resolver) fetched at first use and declared with `#[toolkit::consumes]` where its SDK carries a REST projection (DESIGN §4.9; the tenant resolver's does not yet, see §1); ClientHub registration for the SDK client traits; the gear's GTS control-plane schemas and the abstract `setting_type` base published with the gear's manifest (`gts_publication(...)`), which the types registry admits before any application `init`; and the idempotent seed of the minimal category set at init (DESIGN §4.8 *Bootstrap*). The root tenant's id — platform scope (DESIGN §4.1, §4.7) — is learned from the tenant resolver on first use and kept
  - Persistence: SeaORM entity scaffolding, `SecureConn` and `DBRunner` wiring, migration harness
  - Error mapping: `DomainError` to Problem (RFC-9457) across the canonical error categories of DESIGN §4.3 — a validation rejection is invalid-argument and renders as `400`; `428`/`412` are explicit transport overrides on the `If-Match` preconditions
  - REST infrastructure: `OperationBuilder` wiring, OData `$filter`, `$select`, and `$orderby` parsing, pagination helpers, and `If-Match`/ETag plumbing
  - AuthN and AuthZ: the `PolicyEnforcer` PEP pattern, `AccessScope` derived from PDP constraints, and the `StepUpVerifier` port — declared in the domain, adapted in infra — whose default binding has the platform's AuthN resolver authenticate a presented step-up token and checks its claims; it is bound in 2.8, the first path that refuses without it, and picked up there by the behavior-affecting declaration actions of 2.3
  - Audit Emitter: the `AuditSink` port taking the mutation's own transaction and `AccessScope`, and event publication; the gear-local binding is entry 2.6, and the tracing stand-in until then exercises the emitter's callers without satisfying the audit DoD
  - Deployment-owned bootstrap configuration delivered through ToolKit config at gear init (DESIGN §4.9), never as a managed setting
  - Metrics: the telemetry ports, `settings_authz_denial_total`, `settings_service_ready` and the two inventory gauges

- **Out of scope**:
  - Every domain service and its REST handlers, which are features 2.2 through 2.10
  - Authorization decisions themselves, owned by the RBAC Engine and the AuthZ Resolver Plugin
  - Asserting audit coverage across all mutating paths, which can only be closed once those paths exist

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-fr-authn-role-gating`
  - [x] `p1` - `cpt-cf-settings-service-nfr-security-baseline`
  - [ ] `p1` - `cpt-cf-settings-service-nfr-availability`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-fail-closed`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-supplied-as-gear`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-postgres-primary-storage`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-rbac-policy-enforcer`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-audit-and-events`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-step-up-at-idp`

- **Domain Model Entities**:
  - `SettingKey` value object
  - SDK client traits (`SettingsReaderClient`, Contribution client)
  - Error taxonomy and Problem mapping types
  - Pagination and OData query value objects

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-audit-emitter`

- **API**:
  - Gear initialization and ClientHub registration; no domain REST endpoints in this feature

- **Data**:
  - Migration harness and shared schema conventions; no domain tables in this feature

### 2.2 Category Management &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-category-management`

- **Purpose**: Provide the flat category taxonomy every setting declaration is filed under, with globally unique `key` and `name`, optional administrative-domain binding, display ordering, and no-orphan deletion. The category `key` is load-bearing beyond grouping: it becomes the `<category>` token of every setting key declared under it — the third segment of the key's derived half, for admin-authored and module-contributed settings alike — which is why it is validated against the path separator rather than treated as free text, and why it is immutable after creation.

- **Depends On**: `cpt-cf-settings-service-feature-gear-foundation`

- **Scope**:
  - `Category` entity and the `categories` table with `uq_category_key` and `uq_category_name` (DESIGN §4.1, §4.7)
  - `create_category`, `update_category`, `delete_category`, `get_category`, and `list_categories` (DESIGN §4.2)
  - Five REST endpoints under `/settings-service/v1/categories` (DESIGN §4.3)
  - Per-resource-type CRUD authorization on `gts.cf.core.settings.category.v1~` through the `PolicyEnforcer`; no step-up on any category operation, since an empty category holds no setting and its removal changes no effective value
  - `key` validation rejecting `/` and enforcing the 1..128 bound; `key` refused on update rather than merely discouraged, because an in-place change would re-key every declaration filed under it with nothing left pointing at the old name
  - No-orphan deletion returning `409 CategoryNotEmpty` while any declaration references the category, including `retired` declarations
  - `If-Match` and ETag optimistic concurrency on `PATCH` and `DELETE`
  - Domain-filtered, visibility-gated, paginated list ordered by `sort_order` then `name`, with `$orderby` over `key`, `name` and `sort_order` and `$filter` over `sort_order` beside the other fields
  - Per-category setting counts (`setting_count`, `advanced_count`, `retired_count`) on the list and the single read, counted under the caller's own browse predicate and gated by the value `read`; `total_count` on every listing of the gear (DESIGN §4.3)
  - Category mutations audited at platform scope — the root tenant's id — through the emitter of 2.1
  - `idx_categories_name_trgm` GIN trigram index on `name`, supporting search in a later wave

- **Out of scope**:
  - Setting declarations and the `setting_declarations` table, which arrive in 2.3 along with the foreign key that makes no-orphan deletion enforceable at the database level
  - Category-scoped search ranking, which belongs to the search wave
  - Category nesting, which the PRD excludes: categories are flat

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-settings-category-model`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-optimistic-concurrency`

- **Domain Model Entities**:
  - Category
  - DomainAffinity, as applied to a category

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-category-management`

- **API**:
  - POST /settings-service/v1/categories
  - GET /settings-service/v1/categories
  - GET /settings-service/v1/categories/{id}
  - PATCH /settings-service/v1/categories/{id}
  - DELETE /settings-service/v1/categories/{id}

- **Data**:
  - `categories` table with `uq_category_key`, `uq_category_name`, and `idx_categories_name_trgm`

### 2.3 Setting Declarations and Scope Class &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-setting-declarations`

- **Purpose**: Introduce the setting declaration as an entity distinct from its value, keyed by a GTS type identifier `gts.cf.core.settings.setting_type.v1~<vendor>.settings.<category>.<name>.v1~` registered under the Settings gear's abstract base ([ADR-002](./ADR/ADR-002-setting-key-gts-type-id.md)), and give each declaration a first-class scope class from which cascade and override behaviour is derived deterministically rather than configured per setting. Establishes the mutation-class discipline that keeps declaration edits from silently changing a live setting's resolution.

- **Depends On**: `cpt-cf-settings-service-feature-category-management`

- **Scope**:
  - `SettingDeclaration` entity and the `setting_declarations` table, including the `category_id` foreign key declared `ON DELETE RESTRICT`, which is the authoritative guard behind 2.2's no-orphan rule
  - Key construction: the admin supplies a `vendor`, a leaf `name`, and separately the `value_type_id` of a registered value type — the catalogue or a module's own; the service composes the derived type `<vendor>.settings.<category>.<name>.v1~` under the fixed base, validates the whole through the same parser a supplied key goes through, rejects grammar violations with `400`, and registers the composed type in the types registry — derived from the base, composed with the value type, carrying no `default` — before inserting the row
  - Uniqueness: `uq_declaration_key` globally, and the partial `uq_declaration_category_slug` on `(category_id, leaf_slug) WHERE status = 'active'`, so a retired predecessor does not hold its name against its successor
  - `ScopeClass` (`global`, `cascading`, `local`) and the scope-class engine deriving cascade and override behaviour; a `global` setting has no tenant-scoped value at all
  - `DeclarationSource`, `DeclarationStatus`, and `DomainAffinity` enums
  - Schema Default: `default_value` is non-null so the resolution chain always terminates, is validated against `value_type_id`, and supports structured object and array defaults
  - Trait-derived classification: `has_secret_trait` resolved from the value type, `data_classification` with `secret` derived from the trait and never author-supplied, rejecting an author-supplied `secret` on a non-secret type
  - Rejecting a non-empty `default_value` on a secret-trait type
  - The two people-gating flags: `requires_step_up`, defaulting to the protective `true`, and `anonymous_exposable`, defaulting to `false` and refused — in the handler and by a schema check — on a `secret` or `pii` classification
  - The mutation-class discipline: descriptive metadata immediate under `update` plus `If-Match`; behavior-affecting fields (`default_value`, value type, `scope_class`) immutable and rejected with `400`; retire and reactivate immediate but step-up gated through the port delivered in 2.1 and bound in 2.8; classification tightening immediate, loosening step-up gated; clearing `requires_step_up` or enabling `anonymous_exposable` step-up gated whatever the flag currently says
  - Retire as soft-delete setting `status = retired`, retaining values in `setting_values` while excluding them from resolution, with re-declare-to-revive recovery, a read-only report of the retained values a revive would bring back, and evolve-by-re-declaring to the next free major on the same version-stripped path
  - Purge of a retired admin-authored declaration: step-up and `If-Match` gated, one transaction that takes the row for update and hard-deletes it with its values, tenant permissions and staged secrets by `ON DELETE CASCADE`, then releases their Credential Store entries after commit through the Secret Manager port, best-effort (`cpt-cf-settings-service-seq-declaration-purge`)
  - Dependency Group and cross-setting constraint **declaration**
  - Declaration REST surface, visibility- and domain-gated with the predicate applied inside the query, returning the `key`, its `value_type_id`, and resolved traits for client rendering, and leaving the seam through which the licence predicate joins in R2
  - Metrics: the step-up count on declaration actions

- **Out of scope**:
  - Module-contributed declarations and the Contribution Reconciler, which own the contributed write path (2.10)
  - Tenant access restrictions, which are a separate decision recorded in `tenant_permissions` (2.7)
  - Value writes, validation internals, and secret value storage
  - Setting a Dependency Group's members all-or-nothing, which is the value write path's and R3; only the declaration of the group is here
  - The anonymous read route, which is R2; only the flag and its schema check are here

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-setting-scope-class`
  - [ ] `p3` - `cpt-cf-settings-service-fr-dependency-group-declaration`
  - [ ] `p2` - `cpt-cf-settings-service-fr-declaration-purge`
  - [ ] `p2` - `cpt-cf-settings-service-nfr-versatility-gts-scope-class`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-declaration-value-split`
  - [ ] `p1` - `cpt-cf-settings-service-principle-scope-class-derivation`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-key-is-gts-type-id`

- **Domain Model Entities**:
  - SettingDeclaration
  - ScopeClass
  - DeclarationSource, DeclarationStatus, DomainAffinity

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-declaration-management`

- **API**:
  - POST /settings-service/v1/declarations
  - POST /settings-service/v1/declarations/revival-preview
  - GET /settings-service/v1/declarations
  - GET /settings-service/v1/declarations/{id}
  - PATCH /settings-service/v1/declarations/{id}
  - DELETE /settings-service/v1/declarations/{id}
  - POST /settings-service/v1/declarations/{id}/purge

- **Data**:
  - `setting_declarations` table with `uq_declaration_key`, the partial `uq_declaration_category_slug`, the `categories` foreign key `ON DELETE RESTRICT`, the `ck_declaration_exposable_not_sensitive` and secret-equivalence checks, and the partial active-status index

### 2.4 Typed Value Validation &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-typed-value-validation`

- **Purpose**: Validate every setting value against the GTS value type its declaration names by `value_type_id`, as hard checks rather than advisory ones, and expose the resolved trait set that both drives client rendering and determines whether a setting is secret-backed. The service consumes GTS types; it never authors them.

- **Depends On**: `cpt-cf-settings-service-feature-setting-declarations`

- **Scope**:
  - The `TypeValidator` port, declared in the gear's domain layer — not in the SDK — and bound over `TypesRegistryClient` resolved in-process through ClientHub
  - `validate_value`: structural validation against JSON Schema draft-07, plus `format` keyword assertions and trait-driven rules (cron dialect parses, regex compiles, dynamic-enum membership, entity-reference resolves) enforced as hard checks
  - The 64 KiB serialized-JSON size cap, rejected as `ValueTooLarge`, bounding the hot cache, audit pre and post images, and validate-before-set report payloads
  - IEEE-754 binary64 round-trip canonicality, rejecting values that do not survive the round trip unchanged as `ValueNotCanonical`
  - `resolve_traits` returning the trait set (`secret`, `multiline`, cron dialect, dynamic-enum source, entity-reference) for rendering metadata and create-time classification
  - Field-level error reporting on validation failure
  - `SettingValue` entity and the `setting_values` table, giving resolution in 2.5 something to read: a non-null `tenant_id` that is the root tenant's id for platform scope, the nullable `subject_type`/`subject_id` pair named by both halves or neither, and the two partial unique indexes `uq_value_scope` and `uq_value_scope_subject` — the subject identity model `cpt-cf-settings-service-fr-subject-scoped-values` requires from v1

- **Out of scope**:
  - GTS type authoring and the schema registry itself, owned by the `types-registry` gear
  - Secret value storage and masking, which route through the Secret Manager (2.9)
  - Any administrative write path for values: the Value Writer (2.8) is what sets, reverts, removes and clones values, so within this wave `setting_values` has no user-facing writer and override behaviour is exercisable only through seeded rows and tests
  - Resolution over subject scopes, which is R2; only the identity model is here

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-typed-value-validation`
  - [ ] `p2` - `cpt-cf-settings-service-fr-subject-scoped-values`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-consume-gts`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-gts-value-validation`

- **Domain Model Entities**:
  - SettingValue
  - TraitSet, ValidationResult

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-type-validator`

- **API**:
  - Internal validation surface consumed by declaration and value paths; no dedicated public endpoint

- **Data**:
  - `setting_values` table with `uq_value_scope`, `uq_value_scope_subject`, the exactly-one and secret-equivalence checks, the both-or-neither subject check, and the partial `idx_values_needs_review`

### 2.5 Effective Value Resolution, Defaults and Cache &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-value-resolution`

- **Purpose**: Resolve the effective value of a setting by dispatching on its scope class, returning a source trace alongside the value, and serve that hot path from a local in-process cache. This is the feature that makes the service useful to consumers, and it is the dependency almost every later feature waits on.

- **Depends On**: `cpt-cf-settings-service-feature-typed-value-validation`

- **Scope**:
  - Value Resolver operations `resolve`, `resolve_bulk`, and `effective_source`
  - Scope-class dispatch: `global` reads the root-tenant row or the Schema Default and is served read-only to a tenant whose effective access for the setting is not `hidden`; `cascading` obtains ancestor ids from `TenantResolverClient` — a chain that begins at the root tenant, so platform scope needs no special case — and resolves nearest-first preferring the deepest match; `local` reads only the requested tenant's row with no ancestor walk
  - `EffectiveValue` computed entity and `EffectiveSource` with the inheritance trail recording which scopes were inspected and which supplied the value
  - Batched resolution sharing one ancestry walk per scope, with independent per-key outcomes so a mixed batch never fails wholesale — the bulk read by category or by key set, a key the caller may not see or that does not exist reported in its own entry
  - Needs-review fallthrough: a flagged override is skipped rather than served, resolution continues to the nearest valid ancestor or the Schema Default, and the flagged override stays visible to administrators
  - Distinct not-found outcomes: a stale key after a category rename resolves as `NotFound` with no tombstone or alias, while a retired declaration resolves as the distinct `Retired`
  - The administrative read surface over the resolver: `GET …/settings/{key}` with source, trail, leak-safe recency, the scope's own review flag and the value state tag in `ETag`; `GET …/settings` by category or key set with per-key outcomes; `$filter=needs_review eq true` narrowing browse to the settings whose own override at the target is flagged; `GET …/settings/review` listing every flagged override across the target's subtree, one item per setting and tenant, bounded by the subtree budget and paged by cursor over the flagged rows; hidden settings absent, standalone descendants outside the subtree, values masked by classification
  - The in-process `SettingsReaderClient` over the resolver, registered into `ClientHub` at init, with no REST contract published and startup refused on a remote binding while the release is Embedded-only
  - Revert-to-default resolution semantics, with the Schema Default independent of any override and never destroyed by setting or clearing one
  - Cache `get`, `populate`, and `invalidate` keyed by `(key, scope)`, with key-wide eviction for cascading declarations so descendants re-resolve lazily
  - `cache_ttl_seconds` backstop, default 30 s, owned by this cache
  - `cache_max_entries` bound, default 500,000 — the sizing anchor — with the entries nearest to expiry evicted first and expired entries dropped on any store
  - Hierarchy-change eviction for cascading declarations, noting that the Tenant Resolver does not publish that signal today so the TTL is currently the only backstop after a re-parent
  - Metrics: the read-path metrics of the reader boundary

- **Out of scope**:
  - The cross-replica `cache_invalidate` broadcast and its bounded-staleness guarantee, which ship in R2 when several replicas become the normal case (`cpt-cf-settings-service-fr-replica-coherence`): entry 2.12 (`cpt-cf-settings-service-feature-replica-coherence`)
  - Tenant override writes, the cascading-impact report, and the validate-before-set check (2.8)
  - The revert **action** as an administrative operation, which is a value write like any other (2.8); only the resolution semantics of defaults are here

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-cascading-inheritance`
  - [ ] `p2` - `cpt-cf-settings-service-fr-defaults-revert`
  - [x] `p1` - `cpt-cf-settings-service-fr-bulk-effective-read`
  - [x] `p1` - `cpt-cf-settings-service-fr-typed-value-validation` (the needs-review narrowing and the review listing; the validation itself is 2.4's)
  - [ ] `p1` - `cpt-cf-settings-service-nfr-performance-read-cache`
  - [x] `p1` - `cpt-cf-settings-service-nfr-efficiency-live-read`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-single-ancestry-source`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-effective-on-next-read`

- **Domain Model Entities**:
  - EffectiveValue (computed, not persisted)
  - EffectiveSource

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-value-resolver`
  - [ ] `p1` - `cpt-cf-settings-service-component-cache-and-invalidation`

- **API**:
  - GET /settings-service/v1/settings/{key}?tenant={tenant_id}
  - GET /settings-service/v1/settings?tenant={tenant_id} (bulk by category or key set, browse; items carry the `mode` tag and `display_name` when set)
  - SDK `SettingsReaderClient` in-process read path (`get_effective`, `get_effective_bulk`)

- **Sequences**:

  - `cpt-cf-settings-service-seq-effective-value-read`

- **Data**:
  - Reads `setting_declarations`, `setting_values`, and — for the visibility rule — `tenant_permissions`; adds no table of its own

### 2.6 Audit Store and History &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-audit-store`

- **Purpose**: Replace the tracing stand-in behind the Audit Emitter with the R1 sink the design specifies: an append-only `audit_records` table written inside the mutation's own transaction through `AuditSink::append(txn, scope, record)`, and the per-(setting, scope) history read served from it. Audit is a show-stopper here — a mutation that cannot record itself must not take effect — and a local sink fails only when the database does, which is when the mutation could not have committed anyway.

- **Depends On**: `cpt-cf-settings-service-feature-setting-declarations`

- **Scope**:
  - The `audit_records` table (DESIGN §4.7): `resource`, `declaration_key`, `tenant_id` (set for a record about a scope, `NULL` for one about a definition), `operation` in `create`, `change`, `revert`, `remove`, `clone`, `secret_use`, `actor` with its own `actor_classification`, masked `pre_value`/`post_value`, `outcome`, `request_id`, nullable `change_set_id`, `occurred_at`, `retain_until`; append-only, no `UPDATE` and no `DELETE` outside retention pruning
  - The canonical resource id `cf.settings:{key}@{tenant_id}` — the root tenant's id for platform scope — produced by one formatter shared by the write and the history read, so the two cannot drift
  - Writing the record as the last step before commit of the mutation's transaction, through the same `AccessScope`-scoped path as every other write; a failed write rolls the mutation back and rejects it `503`
  - Masking before the record is built: a `secret`-classified value is never written in plaintext, and the actor identity carries its `public`/`pii` classification for the read side to honour
  - `GET /settings-service/v1/settings/{key}/history` querying `(declaration_key, tenant_id)` on `idx_audit_scoped`, paginated, newest first, with no second masking implementation and no reveal path; with `descendants=true` the same read over the target's subtree, walked within the node budget, through `idx_audit_key_recent`, keyset-paginated and not counted
  - `idx_audit_retention` on `retain_until` for pruning; `retain_until` carried on every record from the start, the store's configured default applying when absent
  - Retiring the `TracingAuditEmitter` and closing the audit DoDs 2.1 and 2.2 left open
  - Metrics: `settings_audit_events_total`

- **Out of scope**:
  - Shipping records to the platform Audit Subsystem through the transactional outbox, which is R2 and an addition behind the same port
  - Cross-gear audit queries and retention beyond the online window, which have no destination until that subsystem exists
  - A pruning schedule: the design fixes that `retain_until` is carried and that deletes outside pruning are forbidden, not when pruning runs
  - The mutations themselves, which remain the business of the features that perform them

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-fr-audit-mutations`
  - [ ] `p2` - `cpt-cf-settings-service-nfr-scale-growth`

- **Design Constraints Covered**:
  - Completes `cpt-cf-settings-service-constraint-audit-and-events`, listed under 2.1 where the port is declared

- **Domain Model Entities**:
  - AuditRecord
  - AuditSink port and its gear-local binding
  - Canonical audit resource id

- **Design Components**:
  - Completes `cpt-cf-settings-service-component-audit-emitter`, listed under 2.1 where the emitter is declared

- **API**:
  - GET /settings-service/v1/settings/{key}/history?tenant={tenant_id}

- **Data**:
  - `audit_records` table with `idx_audit_scoped`, `idx_audit_key_recent`, and the partial `idx_audit_retention` and `idx_audit_default_horizon`

### 2.7 Tenant Access Restrictions &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-tenant-access`

- **Purpose**: Let an ancestor's administrator narrow what one descendant may do with one setting — `read_only` or `hidden`, recorded sparsely, absence meaning `overridable` — and make the resulting effective access the single answer every read and write consults. Access is narrowing-only along the root-to-self chain, the platform has no row of its own because nobody is above the root to record one, and a standalone tenant is sealed from above without losing what flows down into it.

- **Depends On**: `cpt-cf-settings-service-feature-value-resolution`

- **Scope**:
  - `TenantAccessRestriction` entity and the `tenant_permissions` table with `uq_tenant_permission` on `(declaration_id, tenant_id)` and `idx_tenant_permission_tenant`; `access IN ('read_only', 'hidden')`; rows survive a soft-retire and cascade only on a hard delete
  - `set_restriction`, `clear_restriction`, `resolve_access`, and `list_restrictions` (DESIGN §4.2 *Tenant Access*): the `delegate` permission on the setting's key, a strict-descendant target — a caller restricting itself could lift the restriction again — and a row stored even when a stricter ancestor already dominates it
  - Effective access as the strictest row on the chain, `overridable < read_only < hidden`, with the read reporting which tenant supplied it
  - `If-Match` on `PUT` and `DELETE` against the stored row's ETag or the absent-state ETag the `GET` returns; comparison and mutation atomic
  - Eviction of the target and all its descendants on any access change, independent of scope class, because their effective access may change
  - Consumption by the read path: a setting whose effective access is `hidden` is reported as absent, never as forbidden, to the tenant and on the permission endpoints alike; and by the write path in 2.8, where the **caller's own** access must be `overridable`
  - The standalone seam: inheritance into a tenant `tenant-resolver` marks standalone is unchanged, while every administrative surface above it — single and bulk read, history, listing, and the impact report's `changed[]` and `total_changed` — omits it, and an ancestor that cannot read it cannot write to it
  - Restrictions audited through 2.6

- **Out of scope**:
  - Value writes and the write-side use of the caller's access, which is 2.8
  - Any per-setting flag on the declaration: `tenant_visible` and `tenant_overridable` no longer exist
  - Search and its filters, which are 2.11

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-tenant-scope-enforcement`
  - [ ] `p2` - `cpt-cf-settings-service-fr-per-setting-access`
  - [ ] `p2` - `cpt-cf-settings-service-fr-barrier-default-seam`
  - [ ] `p1` - `cpt-cf-settings-service-nfr-scope-isolation`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-scope-hierarchy-paths`

- **Domain Model Entities**:
  - TenantAccessRestriction
  - TenantAccess (`overridable`, `read_only`, `hidden`)

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-tenant-permission`

- **API**:
  - GET /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}
  - PUT /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}
  - DELETE /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}
  - GET /settings-service/v1/settings/{key}/permissions

- **Data**:
  - `tenant_permissions` table with `uq_tenant_permission` and `idx_tenant_permission_tenant`

### 2.8 Validate and Set Values &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-value-writes`

- **Purpose**: Deliver the write path: a read-only check of what a value would do, and set, revert, remove and clone operations that validate inline, refuse a stale write, take effect when the caller sets them, and are audited in the same transaction. This is where the `StepUpVerifier` port acquires its default binding over the platform's AuthN resolver, and where the two gates — authorization, asked of every caller, and elevated confirmation, which only a human can answer — are kept apart.

- **Depends On**: `cpt-cf-settings-service-feature-audit-store`, `cpt-cf-settings-service-feature-tenant-access`

- **Scope**:
  - Value Writer operations `validate`, `set`, `revert`, `remove_value`, `clone`, and `cascading_impact` (DESIGN §4.2 *Value Writer*)
  - `validate`: authorize `read` at scope; report validity with field-level detail, the current effective value and its source, and for a `cascading` setting the affected descendants; stores nothing, needs no step-up, returns the same answer for the same inputs, and is never required before a write
  - `set`: authorize `write` **first**; then, for an interactive caller, verify step-up once per request when any target declaration requires it, and refuse a service principal for such a declaration before validation; require the target to be the caller's own tenant or a descendant, reject a tenant-scoped write to a `global` setting, and require the caller's own effective access to be `overridable`; validate the value and the `If-Match` ETag; commit the value and its audit record in one transaction **per change**; then evict the local cache, then publish — commit, evict, publish, in that order
  - Per-item results with no atomicity across items: at most 500 changes per request, each reporting old value, new value, scope, and success or the error that rejected it
  - `revert` clearing the scope's override and reporting the resulting fallback — nearest ancestor for a tenant scope, Schema Default at the root — with `validate` reporting the same fallback beforehand
  - `clone` authorizing `read` at the source and `write` at the target, both within the caller's subtree, copying the effective value with no continuing link, and refusing a `secret` setting with `SecretNotCloneable`
  - `cascading_impact` as a bounded, non-blocking preview: breadth-first over `get_descendants`, the first `limit` changed descendants (default 100, at most 500) in traversal order, `total_changed`, `scanned`, and `truncated` under a node budget of 5,000; standalone descendants omitted from the list and the count
  - The default `StepUpVerifier` binding: the token authenticated by the platform's AuthN resolver, `sub` matching the session, `auth_time` within the freshness window of at most five minutes, `acr`/`amr` as required; the `401` refusal carrying the RFC 9470 challenge `insufficient_user_authentication` with `max_age`; no development or sandbox bypass, since a binding that cannot fail is the always-satisfied binding the contract rejects
  - A `change_set_id` minted per `set` request and carried on the audit records it produces
  - Publication of `event_value_changed` and `event_value_change_failed` through the Audit Emitter's `emit` operation (DESIGN §4.2 *Audit Emitter*); in R1 no consumer notification and no cross-replica broadcast are bound, so the local eviction is the write's only cache effect and a second host would be stale for at most `cache_ttl_seconds`
  - The `settings_step_up_total` counter by operation and result, and the set-path metrics `cpt-cf-settings-service-nfr-ops-set-monitoring` requires
  - Metrics: `settings_changes_total`

- **Out of scope**:
  - Writes by an authorized service principal through the SDK `set_value`, which is R2 (`cpt-cf-settings-service-fr-service-writes`); the gate table's machine column — refusal on a `requires_step_up` declaration — is enforced here
  - Dependency Group all-or-nothing sets, which are R3
  - The `cache_invalidate` broadcast, owned by the Settings Activation and R2: entry 2.12 (`cpt-cf-settings-service-feature-replica-coherence`)
  - Consumer `change_notification` delivery, owned by the Settings Activation and R2: entry 2.13 (`cpt-cf-settings-service-feature-consumer-activation`)
  - Secret plaintext storage, which `set` routes through the Secret Manager of 2.9

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-set-value`
  - [x] `p1` - `cpt-cf-settings-service-fr-validate-before-set`
  - [ ] `p1` - `cpt-cf-settings-service-fr-live-read-activation`
  - [x] `p1` - `cpt-cf-settings-service-fr-tenant-overrides`
  - [ ] `p1` - `cpt-cf-settings-service-nfr-reliability-validated-set`
  - [ ] `p2` - `cpt-cf-settings-service-nfr-ops-set-monitoring`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-write-scope`
  - [ ] `p1` - `cpt-cf-settings-service-principle-inform-not-block`

- **Design Constraints Covered**:
  - Binds `cpt-cf-settings-service-constraint-step-up-at-idp`, listed under 2.1 where the port is declared

- **Domain Model Entities**:
  - SetResult, ValidationReport, ImpactReport
  - StepUpVerifier and its binding over the AuthN resolver
  - Change set identifier

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-value-writer`

- **API**:
  - POST /settings-service/v1/settings/{key}/validate?tenant={tenant_id}
  - PUT /settings-service/v1/settings/{key}/value?tenant={tenant_id}
  - POST /settings-service/v1/settings/batch
  - POST /settings-service/v1/settings/{key}/value/revert?tenant={tenant_id}
  - POST /settings-service/v1/settings/{key}/value/clone?tenant={tenant_id}
  - DELETE /settings-service/v1/settings/{key}/value?tenant={tenant_id}
  - GET /settings-service/v1/settings/{key}/impact?tenant={tenant_id}&limit={n}

- **Sequences**:

  - `cpt-cf-settings-service-seq-validate-and-set`

- **Data**:
  - Writes `setting_values` and `audit_records`; adds no table of its own

### 2.9 Secret Values &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-secret-values`

- **Purpose**: Hold `secret`-trait values in the platform Credential Store and nowhere else: the settings row carries only an opaque `secret_ref`, every administrative read shows a mask, and the sole plaintext path is machine-only through the Settings Reader, authorized per setting and audited per resolution. A lost secret is re-set, never revealed.

- **Depends On**: `cpt-cf-settings-service-feature-value-writes`

- **Scope**:
  - Secret Manager operations `store_secret`, `mask`, `resolve_plaintext`, and `delete_secret` (DESIGN §4.2 *Secret Manager*) over the `credstore` gear
  - `set` routing a secret-trait value's plaintext through `store_secret` and persisting only the returned `secret_ref`, so plaintext never enters the settings database, the cache, the search index, or the audit trail
  - Classification-aware masking in every administrative read, list, search, and audit output: `secret` always masked, `pii` masked unless the caller is authorized for unmasked PII, `public` passed through
  - `SettingsReaderClient::resolve_secret` over an opaque `SecretHandle`: per-setting authorization of the calling service, plaintext fetched from the store, one `event_secret_used` record with the value masked, plaintext never cached and never returned to an administrative caller
  - `delete_secret` when an override is removed or superseded
  - Staging a secret ahead of the step-up redirect: `POST /settings/{key}/secret-stage` validates and stores the plaintext as a set would and answers with a single-use `pending_id`; the batch names it in place of the value and adopts the entry without a second store leg; expired stages are swept with their entries (DESIGN §5 *A secret staged across the step-up redirect*, §4.7 `pending_secrets`)
  - The placeholder-default rule, already enforced by 2.3 on the declaration side: a secret setting with no stored credential resolves to its empty placeholder, an ordinary value, never to a credential
  - Metrics: `settings_secret_use_total`

- **Out of scope**:
  - Verified machine caller identity, without which the machine path enforces only the deployment trust boundary and attributes secret use to the caller's declared module (DESIGN §6); R2
  - Envelope encryption inside the persistence layer as an alternative to the Credential Store, an open question with persistence and security owners
  - Any reveal endpoint, permission, event, or metric — none exists by design

- **Requirements Covered**:
  - Secret handling is a clause of `cpt-cf-settings-service-fr-typed-value-validation` (2.4) and of `cpt-cf-settings-service-fr-audit-mutations` (2.6); this entry adds no requirement of its own

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-machine-only-secrets`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-secrets-by-reference`

- **Domain Model Entities**:
  - SecretHandle
  - PendingSecret
  - `secret_ref` on SettingValue

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-secret-manager`

- **API**:
  - SDK `SettingsReaderClient::resolve_secret`; no REST endpoint, since no human reveal path exists

- **Data**:
  - `setting_values.secret_ref`, tied to the `secret` classification by the schema check of 2.4; entries in the Credential Store

### 2.10 Module-Contributed Declarations &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-module-contributions`

- **Purpose**: Let a gear register its own setting declarations from its init on every boot, idempotently, and retire them when it stops shipping them — the module supplying the derived half of each key and its `value_type_id`, the reconciler extracting the category from the derived half's third segment and creating it if absent, and upgrades to a new setting major carrying every stored value across with re-validation rather than silent coercion.

- **Depends On**: `cpt-cf-settings-service-feature-typed-value-validation`

- **Scope**:
  - Reconciler operations `register_declarations` and `retire_declarations` behind the SDK Contribution client trait, implemented in process and registered into `ClientHub` at init (DESIGN §4.2 *Module Contribution Reconciler*, §4.5); the SDK's `ContributedDeclaration` completed with `value_type_id`, scope class, classification and the metadata a declaration carries, plus a `SettingKey` constructor for contributed keys
  - Key composition for a contributed setting: the module's derived half `<vendor>.<package>.<category>.<name>.vN` under the Settings base, `KeyNotNamespaced` when the category segment is missing or the half is malformed, the category auto-vivified by slug, and the composed type registered before the row is inserted
  - Reconcile by version-stripped path: a new path inserted with `source = module_contributed`; a same-major compatible change updating metadata in place and preserving administrator-set values; a changed `value_type_id` at the same major refused as `ValueTypeChanged`; a higher major running the upgrade migration
  - The upgrade migration: the predecessor and all its values retained; the successor inserted at the new key; every value copied and re-validated against the new value type, failures inserted flagged `needs_review` with detail; the default re-validated, a failing default blocking the new declaration; the predecessor retired so exactly one major is active; succession derived from the keys with no stored pointer
  - Reactivation of a retired matched declaration on reconcile, retained values re-validated before they go live; a module may not retype on revive
  - Contributed classification: `pii` declared by the gear, `secret` derived from the trait and never accepted, a class correction re-syncing the denormalized copy on the setting's value rows
  - Admin immutability of contributed declarations, `409 ContributedDeclarationImmutable` on `PATCH` and `DELETE`, already enforced by 2.3
  - Publication of `event_declaration_registered`, `event_declaration_updated`, `event_declaration_retired`, and `event_declaration_reactivated`; one audit record per **changed** row through the Audit Emitter of 2.1, moved onto the transactional sink when 2.6 lands. The record carries **no tenant**: a declaration is platform-wide and sits at no scope, so the reconcile borrows none and resolves nothing — the borrowed root tenant was a Tenant Resolver lookup from inside this transaction, and it is what stopped contributing gears from booting. A boot that converges records nothing, so the trail is installs and upgrades rather than one entry per restart
  - The contributing gear calls from its `post_init` hook, not its `init`: while Settings Service uses the legacy registry client, its init-time declarations become readable at `legacy_finalize_after_application_init`, before application `post_init`; this limitation does not apply to the database-backed registry API
  - Settings declared by their own published types: a second abstract base `gts.cf.core.settings.setting_type.v2~`, the closed record of one value (`type`, `tenant_id`, the optional subject pair, `value` as an object) carrying the declaration's trait vocabulary; the owning gear publishes one derived type per setting with its GTS manifest and makes no call; this gear reads those types from the manifests of the gears of its own process at its init, reads each as a contributed declaration (the defaults of the fields of `value`, `title`, `description`, `x-gts-traits`), reconciles the highest major on each path without composing a type, compares the registry's copies with them once it serves and on a timer, reporting what differs without following it, and validates a value inside the record of the setting's own type

- **Out of scope**:
  - Disposition of retained values on gear removal — purge, archive, or keep — which is open (DESIGN §6)
  - Verified module identity: `owner_module` is caller-supplied and never an authorization input; the contribution trust model is R2
  - Dependency Groups over contributed settings, which are R3
  - The owner gear's own ordering and failure posture around the call, which the design assigns to the owner

- **Requirements Covered**:

  - [x] `p1` - `cpt-cf-settings-service-fr-module-contributed-declarations`
  - [x] `p1` - `cpt-cf-settings-service-fr-contributed-lifecycle`

- **Domain Model Entities**:
  - ContributedDeclaration, ReconcileResult
  - Version-stripped path

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-module-contribution-reconciler`

- **API**:
  - SDK Contribution client: `register_declarations`, `retire_declarations`, `list_contributed`; no REST endpoint, since the caller is a gear's init

- **Data**:
  - Writes `setting_declarations` with `source = module_contributed` and `owner_module`, copies `setting_values` rows on upgrade, and reads `categories`; adds no table of its own

---

### 2.11 Search & Discoverability &mdash; MEDIUM

- [x] `p2` - **ID**: `cpt-cf-settings-service-feature-search-discoverability`

- **Purpose**: Let an administrator reach any setting from one query — by key, display name, description, category name, Schema Default or an explicitly set override — without learning the category tree, with the corpus filtered by classification and authorization before matching so that no secret or unentitled PII content is discoverable through a match, a count or a hit.

- **Depends On**: `cpt-cf-settings-service-feature-value-resolution`, `cpt-cf-settings-service-feature-tenant-access`, `cpt-cf-settings-service-feature-category-management`

- **Scope**:
  - `GET /settings-service/v1/search?q=…&tenant=…` with `limit`/`cursor`: one page query over active declarations ordered by key, matching key, display name, description, category name (subquery), Schema Default within the corpus, or an override within the corpus at the target's non-standalone subtree (subquery); one query for the page's matching overrides
  - The corpus rule of DESIGN §4.2 *Search*: `secret` never (`secret_ref IS NULL` and classification predicate), `pii` only with `read_unmasked`, JSON `null` defaults excluded, the same predicate in both queries so the split trigram index pairs of §4.7 serve them on PostgreSQL
  - Hits: declaration-level for key/display name/description/category/default with the first matching field in that order; one per matching override with its tenant and scope; values masked by classification; `mode` as a tag and `display_name` when set
  - Browse's gates reused: `read` on the value resource as the secure scope, target within the subtree and not standalone, domain visibility, `hidden` excluded
  - Dialect chosen at gear init from the database in use: `ILIKE` over the indexed expressions on PostgreSQL, `LIKE` with identical escaping on SQLite
  - Cursor bound to `(q, target, corpus)` so a continuation cannot be replayed against another search

- **Out of scope**:
  - Licence gating of the corpus, which waits on the License Resolver (R2, same seam as browse)
  - Domain-affinity filtering of hits (R3)
  - Snippets, highlighting and relevance ranking: the contract names the matched field, not the matched text
  - A search index of its own: the existing trigram indexes are the whole access path

- **Requirements Covered**:

  - [x] `p2` - `cpt-cf-settings-service-fr-search-discoverability`

- **Design Components**:

  - [x] `p1` - `cpt-cf-settings-service-component-search`

- **API**:
  - GET /settings-service/v1/search?q={query}&tenant={tenant_id}

- **Data**:
  - No new tables or indexes; reads `setting_declarations`, `setting_values`, `categories` through the trigram indexes 2.2–2.4 created

### 2.12 Replica Cache Coherence &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-replica-coherence`

- **Purpose**: Make every replica of the gear converge on a value another replica set, within a staleness bound that holds whether or not the signal arrives. The writing replica evicts inside the write (2.8); this feature carries the `cache_invalidate` broadcast to the other replicas over the platform Event Broker and evicts on receipt, with the `cache_ttl_seconds` backstop of 2.5 bounding a broadcast that is lost. It is the gear's first use of the broker, so it also brings in the broker as a soft dependency and the publishing identity the activation entries of this wave build on.

- **Depends On**: `cpt-cf-settings-service-feature-value-writes`, `cpt-cf-settings-service-feature-value-resolution`, `cpt-cf-settings-service-feature-secret-values`, `cpt-cf-settings-service-feature-setting-declarations`, `cpt-cf-settings-service-feature-module-contributions`

- **Scope**:
  - The end-of-request publish hook: 2.12 introduces the hook on the Value Writer and the per-request accumulation of touched tenants and changed keys; 2.13's Activation Publisher (`record_change`, `publish_request`) extends that hook with the activation state and the notifications
  - The Cache Invalidation Broadcast (DESIGN-activation §4.2): at the end of each request or reconcile pass that changed values or declarations, one `cache_invalidate` per tenant the request touched, carrying the request's `change_set_id`, that tenant in `data.tenant` and its full changed-key set; published after the request's commits, inline and best-effort, each publish bounded by `publish_timeout_seconds` and the request's remaining publishes skipped after the first one refused or timed out; a key set over the broker's 60 KiB event limit split into several broadcasts; no durable queue, no subscription, no acknowledgement
  - The declaration trigger (DESIGN §4.3, §4.4 *Events Consumed*): a declaration retire, a reactivate, an evolve and a `PATCH` that changes classification or domain affinity — the administrative paths of 2.3 — and a reconcile pass that retired, revived, upgraded or reclassified in place (classification or domain affinity changed at the same major) contributed declarations — the module path of 2.10 — publish the same `cache_invalidate` at the end of the request or pass, under the root tenant, with `data.tenant` set to the root tenant's id, `changed_keys` set to every key the request or pass changed — for an evolve or an upgrade the retired predecessor and the new successor key, for a reconcile pass every declaration key it retired, revived, upgraded or reclassified in place — and as `change_set_id` the request's correlation id, or for a reconcile pass a correlation id minted once per pass; a restriction change evicts locally and publishes nothing
  - The signal on the broker (DESIGN §4.4 *Activation signals on the broker*): the cache topic `gts.cf.core.events.topic.v1~cf.core.settings.cache.v1`, the derived event type `gts.cf.core.events.event.v1~cf.core.settings.cache_invalidate.v1~` keeping the broker's default partition key `subject_tenant`, the broker-native envelope with `subject_tenant` set to the root tenant, which every replica's single interest names, `subject` set to the change's tenant and `subject_type` set to `gts.cf.core.settings.activation.v1~`; identifiers only, no value and no secret
  - The cache half of the Event Broker Client (DESIGN-activation §4.2): `publish_cache_invalidation`; the cache topic and the `cache_invalidate` event type registered in the Types Registry by a background task once the broker resolves, idempotent and retried, gear init never waiting for it or failing on it; the activation subject type `gts.cf.core.settings.activation.v1~` registered at gear init with the gear's other schemas (DESIGN §4.7)
  - The Event Broker as a soft dependency (DESIGN §4.9): fetched from the ClientHub at first use (`try_get`, as the tenant resolver is while the broker SDK carries no REST projection), never listed in `deps`; without a broker a write still commits and the broadcast counts as `skipped`; the background task retries the resolution, and a broker lost mid-life pauses the consumer until the next successful resolution
  - The publishing identity (DESIGN §4.8 *Publishing identity*): the service principal the Secret Manager uses, with the first-party token scope `*`, in the root tenant, whose id the replica's consumer task of the Event Broker Client resolves lazily through the Tenant Resolver on its first successful resolution — never during gear init, a reconcile pass or a transaction — and caches for the process, every end-of-request publish taking it from that cache and a publish before it is known skipped and counted `skipped`; `produce` on the cache topic, the `cache_invalidate` type and the activation subject type, `consume` on the cache topic, `cache_invalidate` and the activation subject type through the replicas' own groups, and `define` for those groups, each grant covering events of every tenant; a missing grant leaves the gear up, with the broadcast counted `failed` or the consumer idle
  - The replica's consumer, a `stateful` background task of the gear's lifecycle: an anonymous consumer group per replica on the cache topic with one interest on the root tenant, created when the consumer starts once the broker resolves, and left and deleted on `stop`; `on_cache_invalidate` evicting every cached scope of each named key, key-wide whatever its Scope Class, with no declaration read on the consume path — a `local` key's other tenants re-resolve on their next read; every replica consumes it, the writing one included, and the eviction is idempotent
  - `settings_cache_broadcast_total{result}` (DESIGN §7): `sent`; `skipped` for no broker resolvable, the signal types not yet registered, the root tenant's id not yet known (DESIGN §4.8 *Publishing identity*), or a publish skipped after an earlier refusal or timeout in the same request; `failed` for a refusal, a missing grant included, or no acceptance within `publish_timeout_seconds`
  - Tests: the broadcast rows of DESIGN-activation §7 — identifier-only payloads, one broadcast per tenant touched published under the root tenant with the full key set and the request's `change_set_id`, the split over 60 KiB, publish timeout and skip, *Refused join leaks no group*, *Malformed delivery*, *Group deleted on stop*, *Lost broker pauses and resumes*, *Registration refused*, *Publish accepted counts `sent`* and *Root tenant unknown → `skipped`* at Level 1, *Two-replica convergence* and *Dropped broadcast* at Level 2 — the broadcast half of DESIGN §7 *Set — no broker resolvable* (the write commits, the broadcast is counted `skipped`), DESIGN §7 *Set — commit + publish* for the broadcast half (local eviction, then `cache_invalidate`), DESIGN §7 *Declaration change broadcast* and *Restriction change publishes nothing*, and the E2E replica-coherence rows of both designs

- **Out of scope**:
  - Subscriptions, the `change_notification` signal and the tracking of a consumer's activation, which are 2.13 (`cpt-cf-settings-service-feature-consumer-activation`)
  - Invalidation on a hierarchy change — a re-parent or a tenant inserted mid-chain — which no value change signals: a stated non-goal of the broadcast, owned by the cache of 2.5 and bounded by `cache_ttl_seconds` while the Tenant Resolver publishes no hierarchy-change signal
  - Any request by which an actor triggers, targets or observes coherence, which the PRD prohibits
  - The domain events of DESIGN §4.4 *Events Emitted* on the broker, and consuming `tenant_deleted`, which no entry of this wave carries (see the domain-events and tenant-deleted rows of the table of §1)

- **Requirements Covered**:

  - [ ] `p3` - `cpt-cf-settings-service-fr-replica-coherence`
  - Extends `cpt-cf-settings-service-nfr-performance-read-cache`, listed under 2.5: replica staleness bounded by the broadcast and the `cache_ttl_seconds` backstop
  - Extends `cpt-cf-settings-service-nfr-availability`, listed under 2.1: a broker that is absent or lost never fails gear init or a write

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-two-signal-split`

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-in-settings-gear`
  - The constraint above is covered here for its "lives in the gear" half; its session-pooling clause is covered by 2.13 (`cpt-cf-settings-service-feature-consumer-activation`), with the key mutation lock and the scan lock
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-broker-only`
  - Extends `cpt-cf-settings-service-constraint-activation-two-events-per-change-set`, `cpt-cf-settings-service-constraint-activation-tenant-in-payload`, `cpt-cf-settings-service-constraint-activation-identifiers-only-payload`, listed under 2.13: the `cache_invalidate` half of each rule

- **Domain Model Entities**:
  - CacheInvalidation

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-cache-invalidation-broadcast`
  - [ ] `p1` - `cpt-cf-settings-service-component-event-broker-client`
  - The Event Broker Client lands here with its cache half; 2.13 extends it with the activation topic and the delivery loop
  - Extends `cpt-cf-settings-service-component-value-writer`, listed under 2.8: the broadcast at the end of the request, after the request's commits
  - Extends `cpt-cf-settings-service-component-cache-and-invalidation`, listed under 2.5: peers evict through its `invalidate` on receipt
  - Extends `cpt-cf-settings-service-component-declaration-management` and `cpt-cf-settings-service-component-module-contribution-reconciler`, listed under 2.3 and 2.10: they invoke the end-of-request publish hook

- **API**:
  - None — coherence has no request surface; the signal is the `cache_invalidate` event on the cache topic

- **Sequences**:
  - None of its own; the broadcast step of `cpt-cf-settings-service-seq-activation-change-set-notify` is delivered here and the sequence is listed under 2.13

- **Data**:
  - None — no table; configuration `publish_timeout_seconds` (default 2 s)

### 2.13 Consumer Activation &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-consumer-activation`

- **Purpose**: Let a consuming gear subscribe to the settings it materializes — at the one tenant it serves, or at a tenant and the tenants below it — learn which of them changed and where, re-read them and report what it applied, and keep, per consumer instance's subscription, whether the current value is confirmed. This is the activation protocol of [DESIGN-activation](./DESIGN-activation.md) (`cpt-cf-settings-service-design-settings-activation`) under [ADR-003](./ADR/ADR-003-thin-event-pull-report-activation.md) (`cpt-cf-settings-service-adr-thin-event-pull-report-activation`): a thin event carrying identifiers only, a pull of the current value through the reader, and an outcome reported through the SDK and verified against the expectation recorded when the change committed. The account is per instance and the wait is bounded: every process of a consuming gear registers and reports for itself, and the wait is bounded by a report timeout counted in accepted deliveries, after which the outstanding instances are called silent and the change closes `incomplete` ([ADR-004](./ADR/ADR-004-per-instance-acknowledgement-bounded-wait.md), `cpt-cf-settings-service-adr-per-instance-acknowledgement-bounded-wait`). No activation is lost: the activation state commits with the value, the key's mutation lock serializes every mutation of a key, and delivery repeats until each instance reports or is called silent.

- **Depends On**: `cpt-cf-settings-service-feature-replica-coherence`, `cpt-cf-settings-service-feature-value-writes`, `cpt-cf-settings-service-feature-audit-store`, `cpt-cf-settings-service-feature-secret-values`

- **Scope**:
  - The `subscriptions` and `activation_state` tables (DESIGN-activation §4.7): one subscription per `(subscriber, instance, key, tenant)` — carrying the instance's `instance_id`, its optional `instance_label` and `silent_since` — and one activation state per instance subscription a change expected, holding the expected value, the `change_ref`, the status (`awaiting`, `succeeded`, `failed` or `silent`), the count of accepted deliveries and the report that settled it; tenants as bare lowercase UUID strings, the root tenant's id for the platform-wide value
  - The Subscription Manager (DESIGN-activation §4.2): `register_subscription` for any key the subscriber may read at the subscription's tenant — the registration read decision taken before the lock, a `403` refusing it — idempotent per `(subscriber, instance, key, tenant)`, a registration of an instance clearing its silence and re-arming its own silent row, and capped at 64 registrations per `(subscriber, key, tenant)` (`MAX_INSTANCES_PER_SUBSCRIPTION`) by evicting the oldest evictable registration, an undeclared key refused `NotFound`, a retired key registered; `unsubscribe` with the subscriber's identity from `Context` and the instance's id, deleting the instance's subscription and its activation states in one transaction, `404` for another subscriber's or instance's row; `resolve_subscribers` qualifying the key's subscriptions by Scope Class — every one for `global`, the written tenant for `local`, for `cascading` those whose tenant is the written scope or a descendant, answered by each subscription tenant's ancestor chain from the Tenant Resolver with no subtree enumeration — a resolver failure failing the write closed
  - The key's mutation lock (DESIGN-activation §4.2 *Registration and writes*, DESIGN §4.8 *Access binds the writer, not the target*): a named advisory lock through `toolkit-db`'s `LockManager`, keyed on the setting key, taken by every value write (`set`, `revert`, `remove_value`, `clone`), every restriction change (`set_restriction`, `clear_restriction`) and every subscription registration and retire, after authorization and validation; held from before the candidate step until the transaction rolls back, or commits and the local cache is evicted, then released; declaration lifecycle changes stay outside it; acquisition waits for a bounded time, `mutation_lock_wait_seconds` per change (DESIGN-activation §4.2 *Registration and writes*), in a batch further capped by the remainder of the request deadline; an exhausted wait refuses the change `Unavailable` with nothing stored — per item in `SetResult[]`, `503` on the single-value writes and the restriction routes; a lock-session reconnect or a failed unlock logged at `warn`; the settings database reached through session pooling or a direct connection, never a transaction-pooling proxy (DESIGN §4.9)
  - The Activation Publisher (DESIGN-activation §4.2): `record_change` inside each change's transaction, keeping the subscriptions whose effective value at their tenant differs after the change — an identical value affects nothing, every write to a `secret`-trait setting counts — the expected value resolved through the transaction over the handed-in ancestor chain, bypassing the cache, in the RFC 8785 canonical encoding, for a secret the salted SHA-256 over the canonical array of DESIGN-activation §4.1; `change_ref` set to the change's audit record id; an existing state overwritten whatever its status. A change expects every instance of an affected subscriber except the silent ones, left out while a sibling instance is expected, and all of them again when every instance is silent, so a subscriber the change affected is never expected by zero instances; `publish_request` at the end of the request, carrying the broadcast of 2.12 and then one filtered `change_notification` per affected `(subscriber, tenant)`, stamping `last_notified_at`
  - The expected value of a secret the change holds no plaintext for (DESIGN-activation §4.2 *The expected value of a secret*): for an inherited secret on `revert` and `remove_value`, the fallback `secret_ref` read under the lock through the freshness form of the resolver and its plaintext fetched once per change through the Secret Manager's `resolve_plaintext` under the service's own identity before the transaction opens; and the staged-secret adoption fetch, a batch `set` adopting a staged secret having the staged entry's plaintext fetched the same way, once per change by its reference; each fetch with one `secret_use` record that stays when the change rolls back, the plaintext held in the redacting, zeroizing wrapper only until it is hashed; a change refused by the lock budget stores nothing for it
  - The activation half of the Event Broker Client (DESIGN-activation §4.2): the activation topic `gts.cf.core.events.topic.v1~cf.core.settings.activation.v1` and the `change_notification` event type registered by the delivery loop's own background task once the broker resolves, as 2.12 registers the cache half; `publish_notification` per subscriber and tenant with every due `awaiting` key and its `change_ref`, envelope `subject_tenant` set to the subscription's tenant, split over 60 KiB; the delivery loop `deliver_awaiting` on every replica, its scan serialized by a single non-blocking advisory-lock attempt, re-publishing a state once `redeliver_interval_seconds` has passed since `last_notified_at`, the stamp guarded by the state's `change_ref`; only the publishing and the calls of silence idle without a broker, while the forgetting and the orphan sweep run every tick; the loop stopped on `stop` with the `awaiting` states kept; the bounded wait — the report timeout `activation_report_timeout_seconds` counted in accepted redeliveries, `K = ceil(activation_report_timeout_seconds / redeliver_interval_seconds)`, so a broker outage never counts and cannot make every instance look silent: a row still `awaiting` after `K` accepted publications is called `silent` in one guarded transaction that also marks its subscription and appends the `silent` audit record, is not re-published until its instance re-enters, and keeps the change `incomplete`, never `failed`; and the forgetting of a subscription silent for a day (`SILENT_FORGET_SECONDS`), which deletes the instance's registration and its rows and alters no record of the history (`cpt-cf-settings-service-seq-activation-report-timeout`); the gear's `produce` grant on the activation topic and `change_notification`; a subscribing gear's `consume` grant on the activation topic, `change_notification` and the subject type `gts.cf.core.settings.activation.v1~`, and `define` for its own group
  - The Activation Outcome Recorder's `receive_response` (DESIGN-activation §4.2): no subscription of the reporting instance answered `not_subscribed` with nothing written; no state, or a terminal one, ignored; a `silent` row not terminal — a late report is accounted as a timely one; the report accounted against the reporting instance's own row only, so one instance's confirmation says nothing of its siblings, and any report ending the instance's silence and re-arming its silent row when it is not accounted; a matching applied value `succeeded` whatever `change_ref` it names; a differing value or a `failed` status `failed` on the current `change_ref` and ignored as stale on an earlier one; a missing or non-canonical value treated as differing; reports settle the state under a guard against concurrent reports and overwrites (DESIGN-activation §4.2 *Concurrency of reports*); each transition, and each call of silence, appending, in the same transaction, one `activation` audit record carrying `change_ref`, the reporting instance's `instance_id` and `instance_label` (two nullable columns beside `change_ref` and `detail`, withheld by the reads from every reader but the root tenant's), `outcome` `success`, `failure` or `silent`, `detail` truncated to 1 KiB, the subscriber as `actor` with `actor_classification = public`, a minted `request_id`, and no pre or post value; the change outcome of a subscriber derived at read time over its instances' rows as `failed` over `incomplete` over `awaiting` over `succeeded` and never stored (DESIGN-activation §4.1 `ChangeOutcome`; the read of it is 2.14)
  - The subtree subscription mode (DESIGN-activation §4.2 *Subscription Manager*, *Subscription modes*): a subscription's `mode`, `tenant` or `subtree`; a subtree subscription covering its tenant and the tenants below it up to a standalone one, qualified for every change written at a tenant it covers and answering for the written tenant — its state there naming the subscription by `subscription_tenant`, one notification entry carrying `changed_tenant` and one report per change, with no subtree enumerated; the states a change from above leaves stale below deleted with the states it replaces; and the refusal of a registration that overlaps one the instance holds
  - The Consumer Activation SDK in `settings-service-sdk` (DESIGN-activation §4.2, §4.5): `subscribe(keys, tenant, handler)` and `subscribe_subtree(keys, tenant, handler)` — each process one consumer instance, its `instance_id` (a UUIDv7 generated once per process) and host-name `instance_label` carried by every registration, report and unsubscribe, the caller passing neither — returning a handle at once — an error only for invalid input — with a per-key state `registered` (with the fresh value read after the registration committed), `pending` (retried with backoff while the handle lives, a warning each minute, including the reason `PendingReason::NotRegistered` of a key whose registration the service no longer holds, registered again by the retry) or `refused` (terminal: a `403` read decision, or a 65th tenant interest checked before registering); one anonymous consumer group per subscribing gear per process with one interest per subscription tenant, offsets in memory from the latest position, the group deleted with the gear's last handle or on stop; notifications for another `subscriber` dropped; each notified key re-read with `get_effective` and the freshness option, the handler invoked with the bundle and the fresh values; a pending registration that commits handing the handler a bundle without `change_ref`, which owes no report; `report_outcome` idempotent per `(subscriber, instance_id, key, tenant, change_ref)`, answering `applied`, `ignored` or `ReportResult::not_subscribed`; `handle.unsubscribe()` explicit, never on drop, and the process's graceful stop (the settings-service gear's `stop`, which comes with every gear's) deregistering every subscription of the process under its `instance_id`, best effort within the shutdown deadline; the breaking SDK 0.3.0 contract (`cpt-cf-settings-service-contract-consumer-activation`): the service refuses a registration, report or unsubscribe without an `instance_id`, `ReportResult` gains `not_subscribed` and `PendingReason` gains `NotRegistered`, and the consumer-facing signatures are unchanged; the results table of DESIGN-activation §4.5
  - `SettingsReaderClient.get_effective` taking an optional `freshness` beside `key` and `scope` (DESIGN §4.5): the freshness option bypasses the effective-value cache and resolves from the store on the replica that serves the read
  - `audit_records` gaining `operation = activation` and the nullable `change_ref`, `detail`, `instance_id` and `instance_label` columns, and `silent` as a value of `outcome` for a call of silence (DESIGN §4.7)
  - Metrics (DESIGN-activation §7): `settings_notify_publish_to_deliver_seconds{event}`, `settings_notify_response_latency_seconds{late}`, `settings_notify_redeliveries_total`, `settings_activation_awaiting`, `settings_notify_reactions_total{outcome}`, `settings_notify_reports_total{result}`, `settings_mutation_lock_wait_seconds`, `settings_mutation_lock_total{result}`, `settings_notify_subscriptions`, `settings_activation_incomplete_total`, `settings_activation_silent`, `settings_activation_silent_subscriptions`, `settings_activation_silenced_total`, `settings_activation_forgotten_total`, `settings_activation_evictions_total{result}`
  - Tests: the unit, integration and E2E rows of DESIGN-activation §7 outside the broadcast of 2.12 and the reads of 2.14, including the canonical-encoding and secret-hash conformance rows and the concurrent rows on separate committed connections, held in flight by the test-only pause point between the candidate step and the commit; DESIGN §7 *Set — value write, audit record and activation state are one transaction*, the notification half of *Set — commit + publish* (activation state written, `change_notification` at the end of the request), the activation-state half of *Set — no broker resolvable* (the rows stay `awaiting` until the broker resolves) and the concurrency item for the mutations of one key

- **Out of scope**:
  - The per-setting activation read and the reports attached to the history, which are 2.14 (`cpt-cf-settings-service-feature-activation-read`)
  - Activation of subject-scoped values, which v1 does not track
  - Signalling a hierarchy change to subscribers, a non-goal: no activation state is written for it and the pull path covers it
  - Dependency groups and domain-affinity filtering, which are R3
  - An administrator action that closes an outstanding state by hand, rejected by ADR-004, which RESOLVED the unbounded wait it answered with the report timeout and the forgetting (DESIGN-activation §6.2 *Unbounded wait*); and a secret hash keyed from the Credential Store, an open question (DESIGN-activation §6.2 *Keyed secret hash*)
  - A heartbeat or lease for instance liveness: the delivery loop's re-publication is the only liveness signal. Accounting for a consumer that runs as several replicas is in scope, resolved by the per-instance account of ADR-004 (DESIGN-activation §6.2 *Replica registration* no longer open)

- **Requirements Covered**:

  - [ ] `p3` - `cpt-cf-settings-service-fr-consumer-activation`
  - [ ] `p3` - `cpt-cf-settings-service-contract-consumer-activation`
  - Extends `cpt-cf-settings-service-fr-live-read-activation`, listed under 2.8: the change signal a consumer self-reacts to
  - Extends `cpt-cf-settings-service-nfr-reliability-validated-set`, listed under 2.8: a refused or stale write stores no activation state
  - Extends `cpt-cf-settings-service-nfr-security-baseline`, listed under 2.1: identifiers only in the notification stream, a hash in place of a secret in a report
  - Extends `cpt-cf-settings-service-nfr-ops-set-monitoring`, listed under 2.8: the activation and mutation-lock metrics

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-principle-notify-not-execute`
  - [ ] `p1` - `cpt-cf-settings-service-principle-identifiers-only`
  - [ ] `p1` - `cpt-cf-settings-service-principle-snapshot-verification`
  - [ ] `p1` - `cpt-cf-settings-service-principle-unbounded-wait` (superseded by ADR-004: the wait is bounded per instance by the report timeout counted in accepted deliveries; the outstanding instances are called silent and the change closes `incomplete`, the id and heading kept in DESIGN-activation with the new text)
  - Extends `cpt-cf-settings-service-principle-two-signal-split`, listed under 2.12: the `change_notification` half

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-two-events-per-change-set`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-filtered-notification`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-tenant-in-payload`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-identifiers-only-payload`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-pull-plus-back-response`
  - [ ] `p1` - `cpt-cf-settings-service-constraint-activation-wait-for-all-unbounded` (superseded by ADR-004: every expected instance must confirm for a change to succeed, within the report timeout, after which the silent instances close it `incomplete`; no row is discarded or counted failed on silence)
  - Extends `cpt-cf-settings-service-constraint-activation-in-settings-gear`, listed under 2.12: its session-pooling clause, with the key mutation lock and the scan lock
  - Extends `cpt-cf-settings-service-constraint-activation-broker-only`, listed under 2.12: the activation signal over the broker as a soft dependency, the states staying `awaiting` while no broker resolves

- **Domain Model Entities**:
  - `ChangeNotification` and `BackResponse` are declared in 2.1 as SDK data types; their behaviour and the Consumer Activation SDK are delivered here
  - ActivationState, Subscription
  - ResponseStatus, ActivationStatus, ChangeOutcome, ReportResult
  - The SDK subscription handle and its per-key state (`registered`, `pending`, `refused`) and its `PendingReason`

- **Design Components**:

  - [ ] `p1` - `cpt-cf-settings-service-component-subscription-manager`
  - [ ] `p1` - `cpt-cf-settings-service-component-change-set-publisher`
  - [ ] `p1` - `cpt-cf-settings-service-component-change-set-outcome-tracker`
  - [ ] `p1` - `cpt-cf-settings-service-component-consumer-activation-sdk`
  - Extends `cpt-cf-settings-service-component-event-broker-client`, listed under 2.12: the activation topic, `publish_notification`, `subscribe_notifications` and the delivery loop
  - Extends the end-of-request publish hook of 2.12 on `cpt-cf-settings-service-component-value-writer`: the activation state and the notifications
  - Extends `cpt-cf-settings-service-component-value-writer`, listed under 2.8: the key's mutation lock, `record_change` in each change's transaction, the fallback-secret fetch and the staged-secret adoption fetch
  - Extends `cpt-cf-settings-service-component-tenant-permission`, listed under 2.7: the key's mutation lock on `set_restriction` and `clear_restriction`
  - Extends `cpt-cf-settings-service-component-value-resolver`, listed under 2.5: the two uncached forms of `resolve`, inside a transaction and with the freshness option
  - Extends `cpt-cf-settings-service-component-cache-and-invalidation`, listed under 2.5: the fresh read bypasses the cache
  - Extends `cpt-cf-settings-service-component-secret-manager`, listed under 2.9: the two in-process uses of `resolve_plaintext` — the fallback fetch and the staged-secret adoption fetch — audited as `secret_use`

- **API**:
  - SDK `subscribe(keys, tenant, handler)`, `subscribe_subtree(keys, tenant, handler)`, the handle's `unsubscribe()`, and `report_outcome(change_ref, tenant, key, status, applied_value, detail?)` answering `applied`, `ignored` or `not_subscribed`, the instance id supplied by the client and not by the caller — in-process calls today, reaching the service through the SDK's remote binding in the out-of-process profiles; no REST route (DESIGN-activation §4.3)
  - SDK `SettingsReaderClient.get_effective` with the freshness option
  - The `change_notification` event on the activation topic

- **Sequences**:

  - [ ] `p1` - `cpt-cf-settings-service-seq-activation-change-set-notify`
  - [ ] `p1` - `cpt-cf-settings-service-seq-activation-restart-resubscribe`
  - [ ] `p1` - `cpt-cf-settings-service-seq-activation-report-timeout`

- **Data**:
  - `subscriptions` table with `uq_sub_subscriber_instance_key_tenant` on `(subscriber, instance_id, key, tenant)`, `idx_sub_key` and the partial `idx_sub_silent` on `(key, tenant, silent_since)`
  - `activation_state` table with `uq_activation_state` on `(subscriber, instance_id, key, tenant)`, `idx_activation_key_tenant` and the partial `idx_activation_awaiting`
  - `audit_records`: `operation = activation`, the nullable `change_ref`, `detail`, `instance_id` and `instance_label` columns, `outcome = silent` for a call of silence, and the partial index `idx_audit_change_ref` on `change_ref` `WHERE change_ref IS NOT NULL`, the index added by this entry's second migration and the rest by its first; this entry adds only the `activation` value to the history read's `operation` vocabulary, and 2.14 adds the attachment of reports to their change
  - Configuration `redeliver_interval_seconds` (default 30 s), `mutation_lock_wait_seconds` (default 10 s) and `activation_report_timeout_seconds` (default 600 s, refused below `2 × redeliver_interval_seconds` or above 86,400)

### 2.14 Activation Read &mdash; HIGH

- [ ] `p1` - **ID**: `cpt-cf-settings-service-feature-activation-read`

- **Purpose**: Show the administrator who made a change, and platform operations, whether the consumers have taken the value up: for a setting's current value at a tenant, how many of each subscriber's expected instances have confirmed it ("N of M") and which instance has not — awaiting, failed or silent — and, in the setting's history, each instance's report, and each call of silence, under the change it answers. A tenant administrator sees the counts and states, and only the root-tenant reader the instances' identities. Both are reads; nothing here writes, forges or clears a confirmation. The account it shows is per instance and bounded by the report timeout ([ADR-004](./ADR/ADR-004-per-instance-acknowledgement-bounded-wait.md), `cpt-cf-settings-service-adr-per-instance-acknowledgement-bounded-wait`).

- **Depends On**: `cpt-cf-settings-service-feature-consumer-activation`, `cpt-cf-settings-service-feature-tenant-access`, `cpt-cf-settings-service-feature-audit-store`

- **Scope**:
  - `GET /settings-service/v1/settings/{key}/activation` served by the Recorder's `activation_status` (DESIGN-activation §4.3): the tenant, defaulting to the caller's own and normalised to a bare lowercase UUID string, and one item per subscriber with activation rows at `(key, tenant)` — `subscriber`, `change_ref`, the `outcome` derived at read time and never stored (`failed` over `incomplete` over `awaiting` over `succeeded`), the counts `expected` (`M`), `confirmed` (`N`), `failed`, `silent` and `silent_excluded`, and `instances`, one entry per row (`status`, `excluded: false`, `reported_at`, `silent_since`, `detail` on failure) followed by one entry per silent instance the change left out (`status` `silent`, `excluded: true`, `silent_since`), the rows first and then the excluded entries, each part ordered by status and then by `instance_id`; no values; a key nobody subscribed to there, or a subscriber with a registration and no row, has no item and answers `200` with none; a single resource, not a paginated list, bounded at 64 entries per item
  - The identity rule (DESIGN-activation §4.3 *What each caller sees*): `instance_id` and `instance_label` shown only to a caller whose own tenant is the root, absent — not masked — for every other caller, in the activation read, on its excluded entries and in the history; the outcome, the counts, the statuses, the `excluded` flags and the order are the same for every reader
  - The read's authorization (DESIGN §4.8, DESIGN-activation §4.8): the decision of a value read of the key at the tenant; `403` when the action is denied, whatever key and tenant are named; `404` for a tenant outside the caller's subtree, a key hidden from the caller there, or a declaration outside the caller's administrative domain, indistinguishable from an unknown key
  - The route as an `OperationBuilder` declaration — `operation_id`, `.authenticated()`, licence posture, response schema and registered errors — collected by `OpenApiRegistry`, and the OpenAPI document regenerated with the route and the history's attached items
  - The history read of 2.6 attaching, beside each change record of `(key, scope)`, the `activation` records whose `change_ref` is that record's `id`, whatever their tenant, found through `idx_audit_change_ref` (DESIGN §4.3); a report kept only where its tenant is inside the caller's subtree and the key is visible to the caller there; an attached item carrying `change_ref`, the subscriber (`actor`), `outcome` (`success`, `failure` or `silent`), `detail`, `tenant_id` and `occurred_at`, and `instance_id` and `instance_label` for a root-tenant reader only — one item per instance that reported and one per call of silence, the `silent` item staying under its change after a later change and after the instance is forgotten — the items under one record ordered newest first with the report's `id` breaking a tie; `activations` on every listed record, an empty list when none; a report whose change record belongs to the same `(key, scope)` history returned only attached to it, on whichever page the change record falls, and listed as an ordinary record only in another history
  - Tests: the Level 3 rows of DESIGN-activation §7 — the activation read with its identity row, the out-of-subtree and hidden-key `404`, the action denial, and the history rows, per-instance reports and calls of silence among them — the read-side assertions of its E2E *Full loop* and *Value mismatch → failed* rows, and its *Smoke without a broker* row (a declared key `200` with no items, an undeclared key `404`, an anonymous caller `401`)

- **Out of scope**:
  - Any write: an administrator and platform operations read the account and cannot set, forge or clear a confirmation
  - A view grouped by request: activation is tracked per change and subscription, and no grouping exists to read
  - Paging the attached reports beyond the pages the history read already serves
  - An account of an expectation that a later change replaces before any confirmation, which leaves no record by design

- **Requirements Covered**:
  - Extends `cpt-cf-settings-service-fr-consumer-activation`, listed under 2.13: the clause that the service shows, for a setting's current value, how many of the expected instances have confirmed it and which instance confirmed, failed or stayed silent, with the outcome precedence `failed` over `incomplete` over `awaiting` over `succeeded`, readable by the administrator and platform operations, the identities of the instances for the platform administrator only
  - Extends `cpt-cf-settings-service-fr-audit-mutations`, listed under 2.6: each report, and each call of silence, recorded in the history under the change it answers
  - Extends `cpt-cf-settings-service-nfr-scope-isolation`, listed under 2.7: the `404` of the activation read and the confinement of attached reports to the caller's subtree

- **Design Principles Covered**:
  - None beyond those listed under 2.13, `cpt-cf-settings-service-principle-unbounded-wait` among them, superseded by ADR-004 (the wait the read shows is bounded per instance by the report timeout)

- **Design Constraints Covered**:
  - Extends `cpt-cf-settings-service-constraint-rbac-policy-enforcer`, listed under 2.1: the read decision of the activation read
  - Extends `cpt-cf-settings-service-constraint-audit-and-events`, listed under 2.1: the history attachment reads the audit store
  - None beyond those listed under 2.13, `cpt-cf-settings-service-constraint-activation-wait-for-all-unbounded` among them (superseded by ADR-004)

- **Domain Model Entities**:
  - The per-setting activation response and its per-subscriber item
  - The attached `activation` item of a history record, with its `silent` outcome and the instance identity for a root-tenant reader
  - `ChangeOutcome` as derived at read time, and the per-instance entry of the activation item (`status`, `excluded`)

- **Design Components**:
  - Extends `cpt-cf-settings-service-component-change-set-outcome-tracker`, listed under 2.13: `activation_status`
  - Extends `cpt-cf-settings-service-component-audit-emitter`, listed under 2.1 and completed by 2.6: the history read's attachment of `activation` records

- **API**:
  - GET /settings-service/v1/settings/{key}/activation?tenant={tenant_id}
  - GET /settings-service/v1/settings/{key}/history?tenant={tenant_id} (attached activation reports)

- **Sequences**:
  - None of its own; it shows the account `cpt-cf-settings-service-seq-activation-change-set-notify` and `cpt-cf-settings-service-seq-activation-report-timeout` (both under 2.13) produce

- **Data**:
  - Reads `activation_state` through `idx_activation_key_tenant`, `subscriptions` — joined for `instance_label` (outer join) and read through the partial `idx_sub_silent` for the excluded silent entries — added by 2.13's first migration, and `audit_records` through the partial index `idx_audit_change_ref` on `audit_records.change_ref` `WHERE change_ref IS NOT NULL`, added by 2.13's second migration

## 3. Feature Dependencies

```text
cpt-cf-settings-service-feature-gear-foundation
    ↓
cpt-cf-settings-service-feature-category-management
    ↓
cpt-cf-settings-service-feature-setting-declarations
    ↓                                   ↓
cpt-cf-settings-service-feature-typed-value-validation
    ↓                                   ↓
cpt-cf-settings-service-feature-value-resolution      cpt-cf-settings-service-feature-audit-store
    ↓                                                     ↓            ↓
cpt-cf-settings-service-feature-tenant-access ────────────┘            ↓
    ↓                              ↓                                   ↓
cpt-cf-settings-service-feature-value-writes   cpt-cf-settings-service-feature-search-discoverability
    ↓                                                                  ↓
cpt-cf-settings-service-feature-secret-values                          ↓
                                                                       ↓
cpt-cf-settings-service-feature-typed-value-validation ─→ cpt-cf-settings-service-feature-module-contributions

cpt-cf-settings-service-feature-value-writes ─→ cpt-cf-settings-service-feature-replica-coherence
cpt-cf-settings-service-feature-value-resolution ─→ cpt-cf-settings-service-feature-replica-coherence
cpt-cf-settings-service-feature-secret-values ─→ cpt-cf-settings-service-feature-replica-coherence
cpt-cf-settings-service-feature-setting-declarations ─→ cpt-cf-settings-service-feature-replica-coherence
cpt-cf-settings-service-feature-module-contributions ─→ cpt-cf-settings-service-feature-replica-coherence
cpt-cf-settings-service-feature-replica-coherence ─→ cpt-cf-settings-service-feature-consumer-activation
cpt-cf-settings-service-feature-value-writes ─→ cpt-cf-settings-service-feature-consumer-activation
cpt-cf-settings-service-feature-audit-store ─→ cpt-cf-settings-service-feature-consumer-activation
cpt-cf-settings-service-feature-secret-values ─→ cpt-cf-settings-service-feature-consumer-activation
cpt-cf-settings-service-feature-consumer-activation ─→ cpt-cf-settings-service-feature-activation-read
cpt-cf-settings-service-feature-audit-store ─→ cpt-cf-settings-service-feature-activation-read
cpt-cf-settings-service-feature-tenant-access ─→ cpt-cf-settings-service-feature-activation-read
```

**Dependency Rationale**:

- `cpt-cf-settings-service-feature-gear-foundation` has no dependency and is the only feature that could start against an empty crate tree.
- `cpt-cf-settings-service-feature-category-management` requires the foundation: it is the first domain entity and needs persistence, REST and OData infrastructure, the `PolicyEnforcer` PEP, error mapping, and the root tenant's id for its audit scope before it can expose an endpoint.
- `cpt-cf-settings-service-feature-setting-declarations` requires categories: a declaration carries a non-null `category_id`, and its key embeds the category slug as the third token of the derived half. The dependency runs the other way too in one respect worth planning around — the foreign key that makes 2.2's no-orphan rule enforceable at the database level is created here, so the no-orphan behaviour cannot be end-to-end tested until 2.3 lands. The purge of a retired declaration is the one part of 2.3 that waits for later entries: it collects from `setting_values` (2.4), its cascade removes rows of `tenant_permissions` (2.7) and `pending_secrets` (2.9), and it releases Credential Store entries through the Secret Manager port 2.9 delivers, so it is built after 2.9 and its acceptance criteria run from then on.
- `cpt-cf-settings-service-feature-typed-value-validation` requires declarations: the value type is named by the declaration's `value_type_id`, so there is nothing to validate against until declarations exist. Declaration creation in turn calls the validator for its Schema Default, which is why the two are adjacent rather than independent.
- `cpt-cf-settings-service-feature-value-resolution` requires typed value validation: the resolution chain terminates in the Schema Default, and every value it walks must already be a validated typed value stored in `setting_values`.
- `cpt-cf-settings-service-feature-audit-store` requires declarations: the history read and the `declaration_key` column are keyed by a setting key, and the store must exist before any path that fails closed on it is built. It does not wait on resolution, so it can proceed alongside 2.4 and 2.5.
- `cpt-cf-settings-service-feature-tenant-access` requires resolution: effective access is consulted by the read path, and an access change evicts the target's and its descendants' cached values, so the cache and the visibility rule it feeds must exist first.
- `cpt-cf-settings-service-feature-value-writes` requires the audit store, because every write commits its record in the same transaction and refuses without it, and tenant access, because a write requires the caller's own effective access to be `overridable`. Through those it also requires resolution, which supplies the current effective value the validate report and the impact preview compare against.
- `cpt-cf-settings-service-feature-secret-values` requires value writes: a secret is set as a value at a scope, and `set` is what routes the plaintext through the Secret Manager and persists only the reference.
- `cpt-cf-settings-service-feature-module-contributions` requires typed value validation, for the defaults and the copied values an upgrade re-validates and for the `setting_values` table the copies land in. It writes its audit records inside its own transaction, carrying no tenant — a declaration has no scope to write one against — through the Audit Emitter of 2.1, so it resolves no tenant and the audit store never enters its ordering; and it does not require value writes, since the upgrade migration copies rows directly rather than setting them.

- `cpt-cf-settings-service-feature-search-discoverability` requires resolution and tenant access: it reuses the browse path's gates — the value-resource scope, the subtree target check, domain visibility and the `hidden` exclusion — and the hierarchy's non-standalone descendants bound its override corpus. It writes nothing and adds no table, so nothing depends on it.
- `cpt-cf-settings-service-feature-replica-coherence` requires value writes, whose request ends with the broadcast after its commits, and value resolution, whose cache the peers evict on receipt and whose `cache_ttl_seconds` bounds a lost broadcast. It is the first feature to use the broker, so the soft-dependency resolution, the publishing identity and the signal-type registration the later entries reuse land here. It also requires secret values, because the publishing identity is the service principal the Secret Manager of 2.9 builds; 2.12 reuses it and defines none. It also requires setting declarations, whose retire, reactivate, evolve and `PATCH` paths end with the same broadcast under the root tenant, and module contributions, whose reconcile pass ends with it too.
- `cpt-cf-settings-service-feature-consumer-activation` requires replica coherence, for the broker client, the publishing identity and the end-of-request publish it extends with the notification; the audit store, because `change_ref` is the id of the change's audit record and every report appends an `activation` record; and secret values, because the expected value of a secret is a hash over plaintext the Secret Manager holds, the inherited fallback of a revert included. It also requires value writes, whose transaction carries the activation state and whose mutations the key's lock serializes.
- `cpt-cf-settings-service-feature-activation-read` requires consumer activation, which produces the activation states and the `activation` records it reads, tenant access, whose subtree and visibility gates decide the read's `404` and which reports the history keeps, and the audit store, whose history read it extends.

**Parallelism**: wave 1 is strictly sequential. In wave 2, `audit-store` can start as soon as 2.3 lands and run alongside 2.4 and 2.5; `module-contributions` needs only 2.4 and can run alongside 2.5 through 2.9; `tenant-access`, `value-writes`, and `secret-values` form a chain. Work also parallelizes inside 2.1, where the SDK crate, persistence harness, REST and OData infrastructure, error mapping, and the Audit Emitter are largely independent of one another. In wave 3, `replica-coherence` needs 2.3, 2.5, 2.8, 2.9 and 2.10 and can run alongside 2.11; `consumer-activation` follows `replica-coherence`, and `activation-read` follows `consumer-activation`.

**Order of delivery within the waves.** Declarations reach the platform through two doors, and only one of them is on the critical path: gears contribute theirs through the SDK (2.10), administrators author theirs through `POST /settings-service/v1/declarations` (the write flows of 2.3). Set and read of values need declarations to exist, not an administrative way to author them, so the sequence that reaches a working value path soonest is: the `setting_type` base published with the gear's manifest before any `init` (2.1, step 9 of gear init), the Type Validator and the `setting_values` table (2.4), the reconciler (2.10), the read surface and the in-process reader (2.5), the audit store (2.6), the write path (2.8) — with tenant access (2.7) entering as its absent-row semantics first, which is `overridable` for everyone, and its endpoints after. The administrative declaration writes of 2.3 follow; their read surface is already in place.

**What unblocks next**: 2.10 and 2.11 complete R1 — 2.11 carries cross-field search, and the `mode` tag, with `display_name` when set, rides every browse item and search hit. Wave 3 opens R2 on the broker: 2.12 makes the replicas converge, 2.13 delivers consumer activation, and 2.14 shows its account to administrators. The rest of R2 waits on the platform — verified machine caller identity for the out-of-process profiles and the service-write SDK path, the platform-wide elevated session behind the existing `StepUpVerifier` port, the platform Audit Subsystem behind the existing `AuditSink` port, the tenant-deleted signal, and per-feature licence entitlement — while file-valued settings and the anonymous read route need nothing outside this gear. Dependency groups and domain-affinity filtering stay R3.
