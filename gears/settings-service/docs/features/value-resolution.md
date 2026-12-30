<!-- Created: 2026-08-10 by Virtuozzo International GmbH -->
<!-- Updated: 2026-10-08 by Virtuozzo International GmbH -->

# Feature: Effective Value Resolution, Defaults and Cache

- [ ] `p1` - **ID**: `cpt-cf-settings-service-featstatus-value-resolution`

- [ ] `p1` - `cpt-cf-settings-service-feature-value-resolution`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Resolve Effective Value](#resolve-effective-value)
  - [Resolve Effective Values in Bulk](#resolve-effective-values-in-bulk)
  - [Read Effective Source Trail](#read-effective-source-trail)
  - [Read an Effective Value Administratively](#read-an-effective-value-administratively)
  - [Browse Effective Values](#browse-effective-values)
  - [List Values Needing Review](#list-values-needing-review)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Scope Class Resolution Dispatch](#scope-class-resolution-dispatch)
  - [Needs-Review Fallthrough](#needs-review-fallthrough)
  - [Cache Lookup and Population](#cache-lookup-and-population)
  - [Cache Invalidation](#cache-invalidation)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Resolver Operations](#resolver-operations)
  - [Scope Class Resolution](#scope-class-resolution)
  - [Single Source of Ancestry](#single-source-of-ancestry)
  - [Effective Value Shape and Inheritance Trail](#effective-value-shape-and-inheritance-trail)
  - [Defaults and Revert Semantics](#defaults-and-revert-semantics)
  - [Flagged Override Is Never Served](#flagged-override-is-never-served)
  - [Distinct Resolution Outcomes](#distinct-resolution-outcomes)
  - [Read-Path Cache](#read-path-cache)
  - [Cache Time-to-Live Backstop](#cache-time-to-live-backstop)
  - [Read-Path Metrics](#read-path-metrics)
  - [Hierarchy-Change Invalidation](#hierarchy-change-invalidation)
  - [Administrative Read Surface](#administrative-read-surface)
  - [Review Listing](#review-listing)
  - [In-Process Reader Binding](#in-process-reader-binding)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Resolves the effective value of a setting for a scope by dispatching on its scope class, returns the value together with the source and the inheritance trail that produced it, and serves the whole thing from a local in-process cache with eviction on write and a time-based backstop. Also carries the administrative read surface over the same resolver: the single read with its recency and trail, and the browse that lists effective values by category or key set, narrowed on request to the settings whose own value at the scope needs review; the values needing review across a subtree are the review listing's.

### 1.2 Purpose

This is the feature that makes the service useful to anything other than an administrator. Every consuming gear reaches configuration through it, on the pull read path, which is why it is also the feature most later work waits on.

Three properties matter more than the walk itself.

**A successful read always carries a value.** Every declaration has a non-null Schema Default, so all three scope-class algorithms terminate in one and there is no fourth outcome for "declared, but nothing to serve". A consumer that needs to know whether an administrator actually set something reads `source`, not the value — because a setting whose type admits `null` may legitimately be set to `null`, which is indistinguishable by inspection from a `null` default.

**A flagged value is never served, and never fails the read either.** When an override no longer validates against its current type, the resolver skips it and continues to the nearest valid ancestor or the Schema Default. The consumer gets a usable value rather than an error for a state it did not create, while the flagged override stays visible to the administrator who can fix it.

**Not-found is deliberately two different things.** A retired declaration resolves as a distinct positive fact, so a gear reading through its own upgrade window can tell "the platform withdrew this setting" from "this key was never declared" and drop the dependency rather than retry. A genuinely absent declaration conflates two sub-cases the service cannot distinguish — the owning gear has not registered yet, or the key never existed — and it must not guess between them.

**Requirements**: `cpt-cf-settings-service-fr-cascading-inheritance`, `cpt-cf-settings-service-fr-defaults-revert`, `cpt-cf-settings-service-fr-bulk-effective-read`, `cpt-cf-settings-service-fr-typed-value-validation` (its needs-review narrowing and review-listing clause; the validation itself is entry 2.4's), `cpt-cf-settings-service-nfr-performance-read-cache`, `cpt-cf-settings-service-nfr-efficiency-live-read`, `cpt-cf-settings-service-nfr-scope-isolation`

**Principles**: `cpt-cf-settings-service-principle-single-ancestry-source`, `cpt-cf-settings-service-principle-fail-closed`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-settings-service-actor-internal-caller` | Reads effective values in process through the reader SDK on the hot path |
| `cpt-cf-settings-service-actor-tenant-admin` | Reads effective values and the inheritance trail for scopes within its own subtree |
| `cpt-cf-settings-service-actor-platform-admin` | Reads the full administrative view, including per-entry setter identity on the trail |
| `cpt-cf-settings-service-actor-tenant-resolver` | Sole source of tenant ancestry; supplies the ancestor id chain the cascading walk reads over |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) — §5.6 Multi-Tenant Overrides and Cascading Inheritance
- **Design**: [DESIGN.md](../DESIGN.md) — §4.1 (Entity `EffectiveValue`, Enum `EffectiveSource`), §4.2 (Component: Value Resolver, Component: Cache and Invalidation), §4.3 (REST API — Setting Values (effective reads), Read Rules), §4.5 (Service-to-Service Pattern, Reader degradation contract), §4.6 (Interactions and Sequences), §4.8 (Listing under a narrowed grant; The Data Path; Trusted-Caller Boundary)
- **DECOMPOSITION**: [DECOMPOSITION.md](../DECOMPOSITION.md) entry 2.5
- **Dependencies**: entry 2.4 typed value validation, since the resolution chain terminates in a validated Schema Default and every value it walks is a validated typed value; entry 2.3 for the declaration model and its scope class; entry 2.1 for persistence, the reader trait, and the error taxonomy; entry 2.7 for the effective tenant access the administrative reads consult — until it lands, no restriction rows exist and every setting is visible.
- **Sequences**: `cpt-cf-settings-service-seq-effective-value-read`
- **Not applicable**: Cross-field search is R1 but its own feature, entry 2.11 (search-discoverability.md). The `mode` tag and, when set, the declaration's `display_name` (omitted when unset, never derived) are served here on every browse item, while the single read, the public read and the SDK readers (`get_effective`, `get_effective_bulk`) are value-only and carry neither; there is no mode filter and no `hidden_advanced_count`: mode is a tag a client groups by, never a filter (DESIGN §2.3). Licence gating and the anonymous read surface are R2 and out of scope here. The cross-replica `cache_invalidate` broadcast and its bounded-staleness guarantee are owned by entry 2.12 (`cpt-cf-settings-service-feature-replica-coherence`) and ship with R2, when several replicas become the normal case. Tenant override writes, the cascading-impact report, and the validate-before-set check belong to the Value Writer of entry 2.8. Secret plaintext resolution is owned by the Secret Manager; this feature returns a secret-trait value in its masked handle form. The revert **action** is a value write like any other; only the resolution semantics of defaults are here.

## 2. Actor Flows (CDSL)

### Resolve Effective Value

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-resolve`

**Actor**: `cpt-cf-settings-service-actor-internal-caller`

**Success Scenarios**:
- An effective value returned with its source, source scope, resolved traits, inheritance trail, and the fallback — what the scope would resolve to without a row of its own — with its source and scope

**Error Scenarios**:
- The declaration was retired, reported as a distinct outcome
- No declaration row exists at the key
- The value could not be resolved because a dependency was unavailable

**Steps**:
1. [x] - `p1` - Caller requests the effective value for a setting key at a scope - `inst-vr-resolve-1`
2. [x] - `p1` - Consult the cache for the `(key, scope)` entry - `inst-vr-resolve-2`
3. [x] - `p1` - **IF** a live entry is present → **RETURN** it without touching the database - `inst-vr-resolve-3`
4. [x] - `p1` - DB: SELECT the declaration for the key - `inst-vr-resolve-4`
5. [x] - `p1` - **IF** no declaration row exists → **RETURN** the not-found outcome, without guessing whether the owning gear has yet to register or the key never existed - `inst-vr-resolve-5`
6. [x] - `p1` - **IF** the declaration's status is retired → **RETURN** the distinct retired outcome, and do not return its retained values - `inst-vr-resolve-6`
7. [x] - `p1` - Invoke scope-class resolution dispatch for the declaration and the requested scope - `inst-vr-resolve-7`
8. [x] - `p1` - **IF** a dependency needed for the walk is unavailable → **RETURN** the unavailable outcome rather than substituting the Schema Default, which lives in the same database and is equally unreachable - `inst-vr-resolve-8`
9. [x] - `p1` - Resolve the declaration's trait set for rendering metadata - `inst-vr-resolve-9`
10. [x] - `p1` - **IF** the setting is secret-backed → return the value in its masked handle form, never plaintext - `inst-vr-resolve-10`
11. [x] - `p1` - Populate the cache entry for `(key, scope)` with the resolved value and its source trace — only if no invalidation of the key or the scope has landed since the miss, compared by the generation captured then, so a read that began before a write does not resurrect the value it read for another time-to-live - `inst-vr-resolve-11`
12. [x] - `p1` - **RETURN** the effective value carrying `key`, `scope`, `value`, `source`, `source_scope`, `traits`, the inheritance trail, and `fallback` with `fallback_source` and `fallback_scope` - `inst-vr-resolve-12`
13. [x] - `p1` - On every exit of this flow with a value, **IF** the read serves the reader boundary — `get_effective`, or one key of `get_effective_bulk` — → report the cache outcome to the reader, which records `settings_effective_read_duration_seconds` with `source` `cache` for a hit — from step 3, or found again after the declaration load — or `resolve` for a value resolved by steps 4–12, with `scope_class` from the effective value, which carries its declaration's class through the cache entry, over the span from the lookup of step 2 to the outcome, the ancestry walk included when this key is the first to need it, and one `settings_cache_lookups_total` lookup by `result` `hit` or `miss` and `scope_class`; a not-found or retired outcome records nothing. The administrative read, the write path's own resolves and the secret path record nothing - `inst-vr-resolve-13`
14. [x] - `p1` - On every exit of this flow with an unavailable or internal outcome — the platform-scope read before step 2, step 4, step 7, step 8 or step 9 — **IF** the read serves the reader boundary → count `settings_resolve_failures_total` by `reason` (`unavailable`, `internal`) with no lookup and no duration, as the reader does for a failure of its own connection (`unavailable`) or of the projection of a resolved value (`internal`) - `inst-vr-resolve-14`

### Resolve Effective Values in Bulk

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-resolve-bulk`

**Actor**: `cpt-cf-settings-service-actor-internal-caller`

**Success Scenarios**:
- A result per requested key, each independently successful or failed, sharing one ancestry walk

**Error Scenarios**:
- Individual keys fail without failing the batch
- A failure no key can be attempted past fails the request once, rather than being copied onto each key

**Steps**:
1. [x] - `p1` - Caller requests effective values for a set of keys, or for a category, at one scope; **IF** the key set, or the category's expansion, exceeds the bulk bound of five hundred, the scope is not a path, the category cannot be enumerated or the platform scope cannot be read → **RETURN** that failure once, as the request's, never a partial set - `inst-vr-bulk-1`
2. [x] - `p1` - Obtain the ancestor chain for the scope once and share it across every key in the batch - `inst-vr-bulk-2`
3. [x] - `p1` - **FOR EACH** requested key - `inst-vr-bulk-3`
   1. [x] - `p1` - Resolve it independently, reusing the shared ancestry - `inst-vr-bulk-4`
   2. [x] - `p1` - Record either the resolved effective value or that key's own failure outcome - `inst-vr-bulk-5`
4. [x] - `p1` - **RETURN** one outcome per key, never collapsing the batch to a single failure because one key failed - `inst-vr-bulk-6`
5. [x] - `p1` - On every exit of this flow, **IF** the read fails as a whole before any key resolves — the connection, the platform-scope read, the category enumeration — with an unavailable or internal outcome → count one `settings_resolve_failures_total` by `reason` for the request; a validation refusal of the request counts nothing; a key that resolves or fails on its own — a chain walk that fails, being lazy, fails each cascading key that needed it — counts by steps 13–14 of the single resolve flow - `inst-vr-bulk-7`

### Read Effective Source Trail

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-source-trail`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- The ordered list of scopes inspected during resolution, identifying which supplied the value

**Error Scenarios**:
- A request for a scope outside the caller's own subtree

**Steps**:
1. [x] - `p1` - Actor requests the effective source and trail for a key at a scope - `inst-vr-trail-1`
2. [x] - `p1` - Authorize the read and confirm the requested scope lies within the caller's own subtree - `inst-vr-trail-2`
3. [x] - `p1` - **IF** the scope lies outside that subtree → **RETURN** a denial - `inst-vr-trail-3`
4. [x] - `p1` - Perform the resolution walk, recording each scope inspected in order - `inst-vr-trail-4`
5. [x] - `p1` - Limit the trail to the caller's own ancestor chain from root to self, never including a sibling or descendant scope - `inst-vr-trail-5`
6. [x] - `p1` - Render the trail for the reader tenant, the caller's own tenant — the root for a platform administrator, for whom nothing changes: collapse the entries for scopes above the reader tenant into one leading entry carrying only `above: true`, `provided_value` and `has_override`, where `has_override` counts a valid, unflagged override above and a flagged ancestor row counts for nothing, and leave `source_scope` and `fallback_scope` absent when they would name a scope above; the resolver and its cache keep the full trail, so two readers of one cached `(key, scope)` are each redacted for themselves - `inst-vr-trail-10`
7. [x] - `p1` - **IF** the caller is an administrative reader → include the per-entry setter identity and timestamp, the identity — an administrator's, so PII — masked for a caller not authorized for unmasked PII, as the audit history masks its actor - `inst-vr-trail-6`
   1. [x] - `p1` - Apply the identity rule to each entry's `set_by`: show it only when its recorded tenant (`set_by_tenant`) lies on the path from the reader tenant down to the entry's scope, as the hierarchy stands at the read; any other — above the reader tenant, moved off that path since (re-parented, even within the reader's subtree), deleted, unrecorded — is withheld, that is the mask token with `set_by_withheld: true`, whatever the PII entitlement; a shown identity is still masked without the unmasked-PII entitlement; a platform administrator sees every identity - `inst-vr-trail-11`
8. [x] - `p1` - **ELSE** omit setter identity, so an ancestor's setter is not exposed to a subordinate tenant through the consumer path - `inst-vr-trail-7`
9. [x] - `p1` - Derive the value arm of the recency indicator from the resolved row alone, never as a maximum across sibling or descendant scopes - `inst-vr-trail-8`
10. [x] - `p1` - **RETURN** the source, the scope that provided the value, and the trail - `inst-vr-trail-9`

### Read an Effective Value Administratively

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-admin-read`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- The effective value at the requested scope with its source, source scope, resolved traits, inheritance trail with per-entry setter and time, leak-safe recency, the scope's own review flag, the tag a write must present, and the fallback — what the scope would show without its own row — masked as the value is

**Error Scenarios**:
- The caller may not read the setting, or the target is outside its subtree or a standalone descendant
- No declaration at the key, or the setting hidden from the caller, both reported as absent
- The declaration is retired, reported as the distinct retired outcome

**Steps**:
1. [x] - `p1` - Actor sends GET /settings-service/v1/settings/{key} with optional `tenant`; omitted, it is the caller's own tenant, which for a platform administrator is the root tenant and therefore platform scope - `inst-vr-aread-1`
2. [x] - `p1` - Authorize `read` on the setting's key through the `PolicyEnforcer` PEP and obtain the `AccessScope` constraints - `inst-vr-aread-2`
3. [x] - `p1` - **IF** the decision is deny or cannot be obtained → **RETURN** `403` - `inst-vr-aread-3`
4. [x] - `p1` - Confirm through the tenant resolver that the target is the caller's own tenant or a descendant that is not standalone; **IF** not → **RETURN** `403` - `inst-vr-aread-4`
5. [x] - `p1` - DB: SELECT the declaration by key; **IF** none, **OR** the caller's effective tenant access for it is `hidden` → **RETURN** `404`, never `403`, so existence is not disclosed - `inst-vr-aread-5`
6. [x] - `p1` - **IF** the declaration is retired → **RETURN** the distinct retired outcome without its retained values - `inst-vr-aread-6`
7. [x] - `p1` - Resolve the effective value at the target through the resolver, cache first, recording the trail - `inst-vr-aread-7`
8. [x] - `p1` - Compute `last_change_at` as the greater of the declaration's own `last_change_at` and the **resolved** row's — never a maximum over sibling or descendant scopes, so the timestamp reveals nothing the caller could not already read - `inst-vr-aread-8`
9. [x] - `p1` - **IF** the target's **own** override is flagged for review → include `needs_review` and `needs_review_detail` beside the fallthrough value the resolver served, so the administrator sees both - `inst-vr-aread-9`
10. [x] - `p1` - Mask the value — and the fallback with it, one decision on the declaration's classification for both — `secret` as the mask token always; `pii` unless the caller is authorized for unmasked PII; `public` as is - `inst-vr-aread-10`
11. [x] - `p1` - Include the per-entry setter identity and timestamp on the trail, which is the administrative read and not the consumer path; the identity is masked for a caller not authorized for unmasked PII - `inst-vr-aread-11`
12. [x] - `p1` - Render the trail, `source_scope` and `fallback_scope` for the reader tenant — the collapse above it and the identity rule, as the source-trail flow states (`inst-vr-trail-10`, `inst-vr-trail-11`) - `inst-vr-aread-13`
13. [x] - `p1` - **RETURN** `200` with `value`, `source`, `source_scope`, `fallback`, `fallback_source`, `fallback_scope`, `traits`, `inheritance_trail` — its leading collapsed `above` entry and, where a setter is withheld, `set_by_withheld` — `last_change_at`, and the review pair when present, carrying in `ETag` the value state tag of the requested scope's own row or absent state — the tag a write at that scope must present, distinct from the recency in the body - `inst-vr-aread-12`

### Browse Effective Values

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-admin-browse`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- A page of effective values at one scope, by category or by a named key set, each item carrying its own outcome, with the total of settings the listing holds
- Only the settings whose own override at the target needs review, when the filter asks for them, in the same page shape
- The settings a text `q` matches, by their declaration text or by the value or fallback the row shows, in the same page shape
- A `q` that no setting matches: an empty page with no cursor, not a refusal
- A key set narrowed by `q`: a visible key the text does not match is absent, a hidden or undeclared key keeps its outcome
- A candidate that did not resolve, matched on its declaration text alone and keeping its outcome

**Error Scenarios**:
- An OData expression on an unmapped field or unsupported operator
- `needs_review eq false` in the filter
- The target outside the caller's subtree
- A `q` outside 2..200 characters after trimming
- A cursor replayed under another `$filter`, `q` (or without it) or target

**Steps**:
1. [x] - `p1` - Actor sends GET /settings-service/v1/settings with optional `tenant`, OData `$filter` over `category_id eq`, `key eq`, `key in (…)` or `needs_review eq true`, `$orderby` over `key` or `category_id` — any other field is refused `400 odata_unsortable_field`, since the page is a page of declarations and an order must be one of their columns that is never empty — a pagination cursor, and an optional text `q`; `tenant` and scope are resolution context, never filters - `inst-vr-browse-1`
2. [x] - `p1` - Authorize `read` once on the settings base type; **IF** allowed → the caller's grant covers every setting and no further decision is needed for the page - `inst-vr-browse-2`
3. [x] - `p1` - **ELSE** assemble the page under the narrowed grant: fetch a candidate batch wider than the page, evaluate the candidates in one batch decision, keep what is allowed, and refill until the page is full or the candidates run out; a setting the caller may not read is absent from the page and the count, never marked - `inst-vr-browse-3`
4. [x] - `p1` - Confirm the target is within the caller's subtree and not standalone; **IF** not → **RETURN** `403` - `inst-vr-browse-4`
5. [x] - `p1` - **IF** the OData expression references an unmapped field or an unsupported operator → **RETURN** `400` rather than ignoring it; `needs_review eq false` is refused the same way, since it is not a narrowing - `inst-vr-browse-5`
6. [x] - `p1` - **IF** `q` is given → trim it; **IF** fewer than 2 or more than 200 characters remain → **RETURN** `400`, the bounds the search applies - `inst-vr-browse-13`
7. [x] - `p1` - **IF** a cursor is given and the `$filter`, the target or the trimmed `q` (or its absence) it was minted under differs from this request's → **RETURN** `400`, before any candidate batch is fetched under either grant - `inst-vr-browse-14`
8. [x] - `p1` - Exclude every setting whose effective tenant access for the caller is `hidden`, silently and from the count — in the page query itself, as `NOT IN` the declarations a `hidden` row on the caller's root-to-self chain names, so the page is cut and counted after the exclusion and comes back full rather than shortened; an administrator above the target still sees what it restricted - `inst-vr-browse-6`
9. [x] - `p1` - **IF** the filter asks for `needs_review` → narrow the page query to the declarations holding a subject-less override at the target tenant flagged for review, through `idx_values_needs_review`, so the cursor pages the narrowed set - `inst-vr-browse-7`
10. [x] - `p1` - Obtain the ancestor chain once and resolve every item of the candidate batch — the page itself when there is no `q` — against it, masking each value and its fallback by classification, so one page answers the whole table — the value a scope holds and what it would hold without it; a narrowed item carries `needs_review` and its detail beside the fallthrough value - `inst-vr-browse-8`
11. [x] - `p1` - **IF** `q` is given → over the resolved candidate batch, keep only the candidates whose declaration text — `key`, `display_name`, `description`, the category's `name`, the Schema Default's text projection — matched by one read over the batch's ids with the search's predicate expressions, never as a `WHERE` conjunct of the page query, or whose resolved `value` or `fallback` contains it where the caller receives it unmasked (`public` always, `pii` only with the entitlement, `secret` never, a structured value on its leaves), matched without regard to letter case as the search matches; a flagged override, a shadowed ancestor's override and a descendant's override never qualify; a `retired` candidate qualifies by its declaration text alone; a candidate whose declaration text did not match, whose value the caller would have seen unmasked, and whose value could not be read because a dependency is unavailable or because the types registry refused the caller, makes the request answer `503`, or that refusal's `401`/`403` — the narrowing cannot be decided, and is refused rather than paged through — unless the page is already full, in which case a cursor is owed; one whose text matched keeps its entry; a candidate that fails on its own (`error`) keeps its outcome entry when its value would have been shown unmasked, so a defect is never hidden behind the narrowing; a value the caller could never see unmasked leaves the decision to the declaration text; under `key in (…)` a visible key `q` does not match is absent, not `not_found`; `q` combines with `$filter` by conjunction and leaves `$orderby` unchanged - `inst-vr-browse-11`
12. [x] - `p1` - **WHILE** the page is short under `q` and candidates remain: - `inst-vr-browse-12`
   1. [x] - `p1` - Fetch the next candidate batch wider than the page, the catalogue bound being the only bound - `inst-vr-browse-12-fetch`
   2. [x] - `p1` - **IF** the grant is narrowed → decide the batch first, as the narrowed-grant step does, the two refills being one loop - `inst-vr-browse-12-grant`
   3. [x] - `p1` - Resolve the batch against the same chain and match it again - `inst-vr-browse-12-match`
13. [x] - `p1` - **IF** `q` is given → read one qualifying row beyond the page to know whether a cursor is owed, and mint it after the last row kept, bound to the trimmed `q` beside the filter and the target, only when such a row exists — so no empty trailing page is served and the last full page scans the remaining catalogue, within the catalogue bound; an empty page carries none - `inst-vr-browse-15`
14. [x] - `p1` - **IF** the filter named a key set → report a key the caller may not see or that does not exist in its own entry with its own outcome, never as a failure of the request; under `needs_review eq true` a visible key whose own override is not flagged is absent, not `not_found` - `inst-vr-browse-9`
15. [x] - `p1` - Render the trail, `source_scope` and `fallback_scope` for the reader tenant — the collapse above it and the identity rule, as the source-trail flow states (`inst-vr-trail-10`, `inst-vr-trail-11`) - `inst-vr-browse-16`
16. [x] - `p1` - **RETURN** `200` with the page, its cursors and `page_info.total_count` — the settings the walk holds for the caller, counted after the hidden exclusion under the same filter and without the cursor, so every page of one walk reports the same number — each item carrying its declaration's `mode` tag and its `display_name` when set (omitted otherwise, never derived); under `q` no total is reported, the page listing the matches of a wider candidate set, and each item `q` matched carries `matched_field` — `key`, `display_name`, `description`, `category_name`, `default_value` or `value`, the search's vocabulary and order, the first that matched; `value` for the effective or the fallback value as shown, never for a masked one; absent without `q`, on an entry `q` did not match, and on an item kept by its declaration text when no field can be named for the match - `inst-vr-browse-10`

### List Values Needing Review

- [x] `p1` - **ID**: `cpt-cf-settings-service-flow-value-resolution-review-list`

**Actor**: `cpt-cf-settings-service-actor-tenant-admin`

**Success Scenarios**:
- Every flagged subject-less override at the target and its non-standalone descendants, one item per setting and tenant, paged by cursor over the rows

**Error Scenarios**:
- `needs_review` in the filter, an unmapped field or unsupported operator, `$orderby` or `$select`
- The target outside the caller's subtree or standalone
- A subtree past the subtree budget
- A cursor replayed under another filter

**Steps**:
1. [x] - `p1` - Actor sends GET /settings-service/v1/settings/review with optional `tenant`, OData `$filter` over `category_id eq`, `key eq`, `key in (…)`, `limit` and a cursor; **IF** the filter names `needs_review`, an unmapped field or an unsupported operator, or `$orderby` or `$select` is present → **RETURN** `400` - `inst-vr-review-1`
2. [x] - `p1` - Authorize `read` once on the settings base type; **IF** the decision is deny or cannot be obtained → **RETURN** `403`; under a narrowed grant carry its constraints into the page query as browse does, so a setting the caller may not read is absent from the page, never marked - `inst-vr-review-2`
3. [x] - `p1` - Target gate: **IF** the target is outside the caller's subtree or standalone → **RETURN** `403` - `inst-vr-review-3`
4. [x] - `p1` - Budget walk: walk the target's descendants under the subtree budget, excluding standalone ones; **IF** the walk is cut → **RETURN** `400 subtree_too_large` naming the bound - `inst-vr-review-4`
5. [x] - `p1` - **IF** the cursor was minted under another filter or another target → **RETURN** `400`, before any row is read - `inst-vr-review-5`
6. [x] - `p1` - DB: SELECT a page of the subject-less rows flagged for review at the target or one of the walked tenants, through `idx_values_needs_review`, whose declaration passes the visibility predicate, the caller's `hidden` exclusion, the narrowed grant's constraints and the filter's declaration selectors in the query, ordered by declaration then tenant with a keyset cursor bound to the filter and the target — so a setting flagged at more tenants than `limit` continues on the next page - `inst-vr-review-6`
7. [x] - `p1` - DB: SELECT the page's declarations in one batch for `key`, `display_name` and `mode` - `inst-vr-review-7`
8. [x] - `p1` - Mask each row's value by its declaration's classification and the setter identity for a caller without the PII entitlement - `inst-vr-review-8`
9. [x] - `p1` - Apply the identity rule to each row's `set_by`: show it only when its recorded tenant (`set_by_tenant`) lies on the path from the reader tenant down to the row's tenant, the path taken from the target's chain extended by the walk's parent links, else withhold it — the mask token with `set_by_withheld: true`, whatever the PII entitlement; a platform administrator sees every identity - `inst-vr-review-10`
10. [x] - `p1` - **RETURN** `200` with one item per row — `key`, `display_name` when set, `mode`, `tenant_id`, `scope`, `value`, `masked`, `needs_review_detail`, `last_change_at`, `set_by`, `set_by_withheld`, `etag` — and the page cursors - `inst-vr-review-9`

## 3. Processes / Business Logic (CDSL)

### Scope Class Resolution Dispatch

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-value-resolution-dispatch`

**Input**: A declaration and a requested scope

**Output**: The resolved value with its source and source scope, and the fallback with its source and scope

**Steps**:
1. [x] - `p1` - **IF** the declaration's scope class is `global` - `inst-vr-disp-1`
   1. [x] - `p1` - DB: SELECT the platform-scope row for the declaration, identified by the root tenant's id - `inst-vr-disp-2`
   2. [x] - `p1` - **IF** the request comes from a tenant scope → serve the platform value read-only, and only when the setting is visible to that tenant, its effective access being other than `hidden` - `inst-vr-disp-3`
   3. [x] - `p1` - **IF** no platform row exists → **RETURN** the Schema Default with the default source - `inst-vr-disp-4`
2. [x] - `p1` - **IF** the declaration's scope class is `cascading` - `inst-vr-disp-5`
   1. [x] - `p1` - Ask the tenant resolver for the requested tenant's ancestor ids, ordered root to self - `inst-vr-disp-6`
   2. [x] - `p1` - DB: SELECT value rows for the declaration where the tenant is within the ancestor id set, which begins at the root tenant and so includes platform scope, as one exact-match set query with no prefix or pattern scan - `inst-vr-disp-7`
   3. [x] - `p1` - Prefer the deepest matching scope, applying needs-review fallthrough as each candidate is considered - `inst-vr-disp-8`
   4. [x] - `p1` - **IF** the deepest valid match is the requested tenant → set the source to own override - `inst-vr-disp-9`
   5. [x] - `p1` - **ELSE IF** a valid ancestor match exists → set the source to inherited and record its scope - `inst-vr-disp-10`
   6. [x] - `p1` - **ELSE** **RETURN** the Schema Default with the default source and a null source scope - `inst-vr-disp-11`
3. [x] - `p1` - **IF** the declaration's scope class is `local` - `inst-vr-disp-12`
   1. [x] - `p1` - DB: SELECT only the row for the requested tenant, performing no ancestor walk - `inst-vr-disp-13`
   2. [x] - `p1` - **IF** absent or flagged → **RETURN** the Schema Default, since a local setting is never inherited - `inst-vr-disp-14`
4. [x] - `p1` - Compute the fallback beside the value: the same walk with the requested scope's own row left out — the deepest valid override above it for `cascading`, the platform row for a `global` setting read from a tenant, otherwise the Schema Default — with `inherited` or `schema_default` as its source and the supplying scope; equal to the value when the scope holds no override, and never a scope outside the chain the value came from - `inst-vr-disp-16`
5. [x] - `p1` - **RETURN** the resolved value, its source, and its source scope, with the fallback beside them - `inst-vr-disp-15`

### Needs-Review Fallthrough

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough`

**Input**: A candidate override row under consideration during resolution

**Output**: Accept the candidate, or skip it and continue the walk

**Steps**:
1. [x] - `p1` - **IF** the candidate is not flagged for review → accept it as the resolved value - `inst-vr-nrf-1`
2. [x] - `p1` - **IF** the candidate is flagged → skip it without serving it and without raising an error to the consumer - `inst-vr-nrf-2`
3. [x] - `p1` - **IF** the scope class is `cascading` → continue to the next nearest valid ancestor override - `inst-vr-nrf-3`
4. [x] - `p1` - **IF** the scope class is `local` or `global`, or no valid ancestor remains → fall through to the Schema Default - `inst-vr-nrf-4`
5. [x] - `p1` - Leave the flagged row in place, excluded from resolution until corrected and visible on the administrative listing - `inst-vr-nrf-5`
6. [x] - `p1` - **RETURN** the accepted value, having never surfaced review state as a consumer-facing error - `inst-vr-nrf-6`

### Cache Lookup and Population

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-value-resolution-cache-read`

**Input**: A setting key and a scope

**Output**: A cached effective value, or a miss that the resolver then populates

**Steps**:
1. [x] - `p1` - Look up the entry keyed by the pair of setting key and scope - `inst-vr-cache-1`
2. [x] - `p1` - **IF** no entry exists → **RETURN** a miss - `inst-vr-cache-2`
3. [x] - `p1` - **IF** the entry is older than the configured time-to-live → evict it and **RETURN** a miss, so a missed invalidation self-heals within that bound - `inst-vr-cache-3`
4. [x] - `p1` - **RETURN** the entry together with the source trace it was stored with - `inst-vr-cache-4`
5. [x] - `p1` - On every exit of this algorithm, report the outcome — hit, or miss including a time-to-live eviction — to the caller, which counts the lookup only when the read serves the reader boundary and resolves to a value, once per key, so a bulk read counts each key - `inst-vr-cache-5`

### Cache Invalidation

- [x] `p1` - **ID**: `cpt-cf-settings-service-algo-value-resolution-cache-invalidate`

**Input**: An invalidation request naming a declaration key, and optionally a scope

**Output**: Evicted cache entries

**Steps**:
1. [x] - `p1` - **IF** a specific scope is named → evict the entry for that key and scope on this instance - `inst-vr-inv-1`
2. [x] - `p1` - **IF** the affected declaration is `cascading` or `global` → evict every cached scope for that key: an ancestor change alters descendants' effective values, and a global value is the one every tenant reads, cached under each tenant that asked though written only at the root; they re-resolve lazily on next read - `inst-vr-inv-2`
3. [x] - `p1` - **WHEN** a tenant hierarchy change is signalled, such as a re-parent or a mid-chain insertion → evict the cached entries of the affected subtree for every cascading declaration, since an effective value is a function of the ancestor chain and no value write need be involved - `inst-vr-inv-3`
4. [x] - `p1` - Record that the tenant resolver publishes no such hierarchy signal today, so until it does the time-to-live is the only backstop and the post-re-parent staleness window equals it - `inst-vr-inv-4`
5. [x] - `p1` - **RETURN** having evicted locally only; after a value or declaration change peers converge through the R2 `cache_invalidate` broadcast (`cpt-cf-settings-service-flow-replica-coherence-consume`); an access change converges by no broadcast (DESIGN §4.2 *Cache & Invalidation*) - `inst-vr-inv-5`

## 4. States (CDSL)

Not applicable. `EffectiveValue` is computed on each read and never persisted, so it has no lifecycle of its own. The review state that influences the walk belongs to `SettingValue` and is modelled in entry 2.4. Cache entries are evicted rather than transitioned, and their eviction rules are captured as processes above.

## 5. Definitions of Done

### Resolver Operations

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-operations`

The system **MUST** expose single-key resolution, bulk resolution, and effective-source inspection. Bulk resolution **MUST** share one ancestry walk per scope and **MUST** return an independent outcome per key so that one failing key never fails the batch.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-resolve`
- `cpt-cf-settings-service-flow-value-resolution-resolve-bulk`
- `cpt-cf-settings-service-flow-value-resolution-source-trail`

**Touches**:
- Entities: `EffectiveValue`, `EffectiveSource`

### Scope Class Resolution

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-scope-class`

Resolution **MUST** dispatch on the declaration's scope class: a `global` setting reads its platform row or the Schema Default and is exposed to tenants read-only under visibility alone; a `cascading` setting resolves nearest-first over its ancestor chain preferring the deepest match; a `local` setting reads only its own scope with no ancestor walk. Every path **MUST** terminate in the Schema Default so a successful read always carries a value.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-dispatch`

**Touches**:
- DB Table: `setting_values`, `setting_declarations`
- Entities: `EffectiveValue`

### Single Source of Ancestry

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-ancestry`

The cascading walk **MUST** obtain ancestry from the tenant resolver and **MUST NOT** reconstruct the hierarchy from stored scope values. The value row's scope column **MUST** be read as an id, never parsed as a path, and the query **MUST** be an exact-match set lookup rather than a prefix or pattern scan, so a tenant re-parent requires no stored-scope rewrite.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-dispatch`

**Touches**:
- DB Table: `setting_values`
- Entities: `EffectiveValue`

### Effective Value Shape and Inheritance Trail

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-shape`

The resolved result **MUST** carry the key, the requested scope, the value, the source, the scope that supplied it, the resolved trait set, and the inheritance trail. It **MUST** also carry the fallback — what the scope would resolve to without a row of its own, computed by the same walk with that row left out — with its source (`inherited` or `schema_default`) and supplying scope; the fallback **MUST** equal the value when the scope holds no override, **MUST** follow the Scope Class rules and the needs-review fallthrough exactly as the value does, and **MUST NOT** name a scope outside the caller's own chain. The trail **MUST** be limited to the caller's own ancestor chain and **MUST NOT** include a sibling or descendant scope. Per-entry setter identity and timestamp **MUST** appear only on the administrative read and never on the consumer path, and the identity — an administrator's, so PII — **MUST** be masked for a caller not authorized for unmasked PII, as the audit history masks its actor. The recency indicator's value arm **MUST** derive from the resolved row alone. Under the upward disclosure boundary the trail **MUST** be rendered per reader: the entries above the reader tenant **MUST** collapse into one leading `above: true` entry carrying only `provided_value` and `has_override`, `source_scope` and `fallback_scope` **MUST** be absent when they would name a scope above, and a setter **MUST** be shown only when its recorded tenant lies on the path from the reader tenant down to the entry's scope, else the mask token with `set_by_withheld: true`.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-source-trail`

**Touches**:
- Entities: `EffectiveValue`, `EffectiveSource`

### Defaults and Revert Semantics

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-defaults`

The Schema Default **MUST** terminate every resolution chain, **MUST** remain independent of any override, and **MUST** survive an override being set and later removed. A consumer distinguishing a configured value from an untouched one **MUST** be able to do so from the source alone, because a type admitting `null` makes the value itself unable to carry that signal.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-dispatch`

**Touches**:
- Entities: `EffectiveSource`

### Flagged Override Is Never Served

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-fallthrough`

A value flagged for review **MUST NOT** be served and **MUST NOT** produce a consumer-facing error. Resolution **MUST** continue past it to the nearest valid ancestor override or the Schema Default, and the flagged row **MUST** remain in place, excluded from resolution and visible to administrators.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-needs-review-fallthrough`

**Touches**:
- DB Table: `setting_values`
- Entities: `EffectiveValue`

### Distinct Resolution Outcomes

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-outcomes`

A retired declaration **MUST** resolve as a distinct retired outcome rather than as not-found, and its retained values **MUST NOT** be returned. A key with no declaration row **MUST** resolve as not-found without the service guessing whether the owning gear has yet to register or the key never existed. A key made stale by a category rename **MUST** be indistinguishable from one that never existed, since no alias or key history is retained. An unresolvable dependency **MUST** surface as unavailable rather than as a substituted default.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-resolve`

**Constraints**: `cpt-cf-settings-service-constraint-effective-on-next-read`

**Touches**:
- Entities: `EffectiveValue`

### Read-Path Cache

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-cache`

The system **MUST** provide a local in-process cache keyed by setting key and scope, storing the resolved value with its source trace, consulted before any database read and populated on miss. Eviction **MUST** be key-wide for a cascading declaration so descendants re-resolve lazily. The cache **MUST** be bounded by a configurable capacity defaulting to the sizing anchor, evicting the entries nearest to expiry first, and **MUST** drop entries past the time-to-live on any store rather than only on their own lookup, so cold entries cannot accumulate. A store **MUST** be refused when an invalidation of the key or the scope has landed since the read's cache miss, so a read overtaken by a write cannot repopulate the cache with what it read.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-cache-read`
- `cpt-cf-settings-service-algo-value-resolution-cache-invalidate`

**Touches**:
- Entities: cache entry

### Cache Time-to-Live Backstop

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-cache-ttl`

The cache **MUST** own a configurable time-to-live and **MUST** evict entries older than it as a backstop, so a missed invalidation self-heals within that bound rather than persisting indefinitely. An entry's age **MUST** be counted from the moment the read that stores it found the slot empty, not from the store, so a read in flight across a change it never hears of does not stretch the bound by its own duration. What a request reads before that moment is not re-read: a browse loads its page of declarations before their slots are consulted, and a bulk read shares one ancestor chain among its keys, so an entry stored by such a request may outlive the bound by at most what remained of that request — milliseconds against a backstop of seconds, accepted rather than closed. This cache is the definition site for that knob; other components reference it rather than defining their own.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-cache-read`

**Touches**:
- Entities: cache entry

### Read-Path Metrics

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-read-metrics`

The system **MUST** record `settings_effective_read_duration_seconds` by `source` and `scope_class` for every reader-boundary read — `get_effective` and each key of `get_effective_bulk` — at the reader boundary from the resolver's report of the key's cache outcome, scope class and span, **MUST** count each such lookup that resolves to a value on `settings_cache_lookups_total` by `result` and `scope_class` so the hit ratio can be derived, **MUST** count an unavailable or internal outcome on `settings_resolve_failures_total` by `reason` with no lookup and no duration — a bulk read that fails as a whole before any key resolves counting one failure for the request, a validation refusal nothing — **MUST** record nothing for a not-found or retired outcome and nothing for the administrative read, the write path's own resolves or the secret path, and **MUST** use the bucket boundaries the DESIGN fixes; no metric **MAY** carry a key, tenant or value.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-resolve`
- `cpt-cf-settings-service-algo-value-resolution-cache-read`
- `cpt-cf-settings-service-flow-value-resolution-resolve-bulk`

**Constraints**: `cpt-cf-settings-service-constraint-secrets-by-reference`

**Touches**:
- Entities: cache entry

### Hierarchy-Change Invalidation

- [x] `p2` - **ID**: `cpt-cf-settings-service-dod-value-resolution-hierarchy-invalidation`

The cache **MUST** evict the affected subtree's cascading entries on a tenant hierarchy change such as a re-parent or a mid-chain insertion, because an effective value is a function of the ancestor chain and can change with no apply involved. The tenant resolver publishes no such signal today, so this **MUST** be documented as depending on that signal, with the time-to-live as the interim backstop.

**Implements**:
- `cpt-cf-settings-service-algo-value-resolution-cache-invalidate`

**Touches**:
- Entities: cache entry

### Administrative Read Surface

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-rest-read-surface`

The system **MUST** serve `GET /settings-service/v1/settings/{key}` and `GET /settings-service/v1/settings` on the resolver, authorized by `read` on the setting's key — one decision on the base type where the grant covers everything, batch evaluation of candidates under a narrowed grant — confined to the caller's own tenant or a non-standalone descendant, with a hidden setting reported as absent and excluded from listings and counts. The single read **MUST** carry `value`, `source`, `source_scope`, `traits`, the inheritance trail with setter identity, a leak-safe `last_change_at`, the scope's own review flag, and the value state tag in `ETag`; values **MUST** be masked by classification. The browse **MUST** support selection by category and by key set with per-key outcomes, and, under `$filter=needs_review eq true`, narrowed to the settings whose own override at the target is flagged, in the same shape, every cursor it mints bound to the `$filter` and the target and refused `400` under another. The browse **MUST** also accept an optional text `q`, refused `400` outside 2..200 characters after trimming, that narrows the page to the settings whose declaration text or shown values contain it, combined with `$filter` by conjunction, in the same shape, with the cursor bound to `q` beside them and a cursor replayed under another `q` or without it refused `400`; a value the caller does not receive unmasked, a flagged override and an override the row does not show never qualify, a visible key under `key in (…)` that `q` does not match is absent while a hidden or undeclared key keeps its `not_found` entry, and a candidate that did not resolve keeps its outcome. Every browse item **MUST** carry its declaration's `display_name` when set and omit it otherwise, never deriving one, while the single read is value-only and does not carry it. Both the single read and the browse **MUST** render provenance — the trail, `source_scope` and `fallback_scope` — for the reader under the upward disclosure boundary.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-admin-read`
- `cpt-cf-settings-service-flow-value-resolution-admin-browse`

**Constraints**: `cpt-cf-settings-service-constraint-rbac-policy-enforcer`, `cpt-cf-settings-service-constraint-optimistic-concurrency`

**Touches**:
- API: `GET /settings-service/v1/settings/{key}`
- API: `GET /settings-service/v1/settings`
- Entities: `EffectiveValue`, `TenantAccess`

### Review Listing

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-review-listing`

The system **MUST** serve `GET /settings-service/v1/settings/review` on the resolver under browse's authorization, target, visibility and `hidden` rules, listing every subject-less override flagged for review at the target and its non-standalone descendants, one item per setting and tenant carrying `key`, `display_name` when set, `mode`, `tenant_id`, `scope`, the masked `value` and `masked`, `needs_review_detail`, `last_change_at`, `set_by` (masked without the PII entitlement) and the `etag`; **MUST** page by keyset cursor over the flagged rows themselves in a fixed order (declaration, then tenant), with no row bound, so a setting flagged at many tenants spans pages, the cursor bound to the filter and the target and a cursor replayed under another filter or target refused `400`; **MUST** read the page's declarations in one batch; **MUST** refuse a subtree past the subtree budget with the bound named rather than answer incomplete; and **MUST** refuse `needs_review` in its filter, and `$orderby` and `$select`, with `400`. Subject-scoped values are outside this listing in this release. Each row's `set_by` **MUST** follow the same identity rule — shown only when its recorded tenant lies on the path from the reader tenant down to the row's tenant, taken from the target's chain and the walk's parent links, else the mask token with `set_by_withheld: true`.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-review-list`

**Constraints**: `cpt-cf-settings-service-constraint-rbac-policy-enforcer`, `cpt-cf-settings-service-constraint-optimistic-concurrency`

**Touches**:
- API: `GET /settings-service/v1/settings/review`
- Entities: `SettingValue`, `TenantAccess`

### In-Process Reader Binding

- [x] `p1` - **ID**: `cpt-cf-settings-service-dod-value-resolution-reader-binding`

The system **MUST** implement `SettingsReaderClient` over the resolver — `get_effective` and `get_effective_bulk` with the degradation contract's distinguishable `Unavailable`, `Retired` and `NotFound` outcomes and no Schema Default substituted on failure — and register it into `ClientHub` at gear init. While the release is Embedded-only the gear **MUST** publish no REST contract for the trait and **MUST** fail startup when configuration asks for a remote binding. The reader **MUST NOT** be gated by tenant access, and a secret-trait value **MUST** be returned as an opaque handle.

**Implements**:
- `cpt-cf-settings-service-flow-value-resolution-resolve`
- `cpt-cf-settings-service-flow-value-resolution-resolve-bulk`

**Constraints**: `cpt-cf-settings-service-constraint-supplied-as-gear`

**Touches**:
- Entities: `SettingsReaderClient`, `EffectiveValue`

## 6. Acceptance Criteria

- [x] A `global` setting with a root-tenant row resolves to that row's value with the root tenant as its source scope
- [x] A `global` setting with no root-tenant row resolves to its Schema Default
- [x] A `global` setting is served to a tenant read-only when the setting is visible to it, and is not served when its effective access is `hidden`
- [x] A `cascading` setting with an override at the requested tenant resolves as an own override
- [x] A `cascading` setting with no own override but an ancestor override resolves as inherited and names the ancestor scope
- [x] A `cascading` setting with overrides at two ancestors resolves to the deeper of the two
- [x] A `cascading` setting with no override anywhere resolves to its Schema Default with a null source scope
- [x] A `local` setting resolves only from its own scope and never inherits from an ancestor
- [x] A `local` setting with no own value resolves to its Schema Default
- [x] Resolution issues an exact-match set query over ancestor ids, with no prefix or pattern scan against the scope column
- [x] Ancestry comes from the tenant resolver, and no code path reconstructs the hierarchy from stored scope values
- [x] A flagged override at the requested scope is skipped and the nearest valid ancestor value is served instead
- [x] A flagged override with no valid ancestor falls through to the Schema Default
- [x] A flagged override is never returned to a consumer and never produces a consumer-facing error
- [x] A flagged override remains present in storage and appears on the administrative listing
- [x] A retired declaration resolves as the retired outcome, distinct from not-found, and its retained values are not returned
- [x] A key with no declaration resolves as not-found, and the response does not assert which sub-case applies
- [x] A key made stale by a category rename is indistinguishable from a key that never existed
- [x] An unreachable dependency yields the unavailable outcome rather than a substituted Schema Default
- [x] A setting whose type admits `null` and is explicitly set to `null` is distinguishable from an unset one by source alone
- [x] A bulk read returns one outcome per key, and a single failing key leaves the other results intact
- [x] A bulk read performs one ancestry lookup per scope rather than one per key
- [x] A second read of the same key and scope is served from cache without a database query
- [x] Writing a value of a cascading declaration evicts every cached scope for that key
- [x] A cache entry older than the configured time-to-live is treated as a miss and re-resolved
- [x] A cache entry past its time-to-live is dropped by the next store into the cache, without a lookup of its own
- [x] The cache never holds more than `cache_max_entries`; at capacity a new entry displaces the oldest stored one
- [x] A read that began before an invalidation of its key or scope does not repopulate the cache with what it read, and the next read resolves afresh
- [x] The inheritance trail contains only the caller's own ancestor chain, and never a sibling or descendant scope
- [x] Setter identity appears on the administrative trail and is absent from the consumer result
- [x] A tenant reader's trail collapses the scopes above its own tenant into one leading `above: true` entry carrying only `provided_value` and `has_override`, with no scope, tenant, setter or timestamp, and keeps its own scope and those below it complete
- [x] A platform administrator sees the whole trail and every setter identity, unchanged
- [x] A value inherited from above the reader tenant carries `source` `inherited` with no `source_scope`, and a fallback inherited from above carries no `fallback_scope`
- [x] A flagged ancestor row above the reader tenant sets neither `has_override` nor `needs_review` on the collapsed entry
- [x] A platform administrator's row at the reader's own scope shows its value and withholds `set_by` behind the mask token with `set_by_withheld: true`, even for a caller with the PII entitlement
- [x] A setter whose tenant was never recorded is withheld from a tenant reader
- [x] A setter moved off the path from the reader tenant to the row's scope is withheld, also when it was re-parented within the reader's subtree
- [x] A setter whose tenant was deleted is withheld from a tenant reader
- [x] A reader tenant re-parented to another chain sees the collapse follow its new chain
- [x] A setter recorded on the path below the reader tenant is shown on the trail
- [x] Two readers of one cached `(key, scope)` each receive the trail redacted for themselves, and neither sees what the other was shown
- [x] The review listing applies the identity rule to each row's `set_by`: a setter recorded on the path from the reader tenant to the row's scope is shown, any other is withheld with `set_by_withheld: true`
- [x] A tenant admin requesting a trail for a scope outside its subtree is denied
- [x] `GET /settings-service/v1/settings/{key}` returns `value`, `source`, `source_scope`, `traits`, the trail with setter identity, `last_change_at`, and an `ETag` equal to the scope's own value state tag
- [x] The read's `last_change_at` never exceeds the greater of the declaration's and the resolved row's timestamps, and a sibling's later write leaves it unchanged
- [x] A read whose own override is flagged returns the fallthrough value together with `needs_review` and its detail
- [x] A read of a hidden setting returns `404`; a read for a tenant outside the subtree or a standalone descendant returns `403`
- [x] A browse page is cut after the hidden exclusion: with a hidden setting among the candidates the page still holds `limit` visible settings and its cursor continues past the hidden one
- [x] The review listing over a target whose subtree exceeds the subtree budget is refused `400` naming the bound
- [x] A read of a secret setting returns the mask token; a `pii` value is masked without the entitlement and unmasked with it
- [x] The setter identity on the trail and in the review listing is masked without the PII entitlement and unmasked with it, whatever the value's own classification
- [x] A scope with its own override carries as `fallback` the nearest valid ancestor's value, `fallback_source` `inherited` and `fallback_scope` naming that ancestor; with no ancestor override, the Schema Default, `schema_default`, and no scope — and the fallback equals what the scope resolves to once its own row is gone
- [x] A scope without its own override carries a `fallback` equal to its `value`, with the same source and scope
- [x] A `local` setting with an override falls back to the Schema Default whatever an ancestor holds; a `global` setting falls back to the Schema Default at the platform and to the platform row at a tenant; a flagged ancestor is skipped by the fallback exactly as by resolution
- [x] A secret setting's `fallback` is masked exactly as its `value`, by one decision on the declaration's classification
- [x] A standalone tenant's fallback comes from its own chain and never from a sibling; the browse page and the bulk read carry the same fallback fields as the single read
- [x] `GET /settings-service/v1/settings?$filter=key in (…)` returns one entry per key, a hidden or non-existent key carrying its own outcome
- [x] `GET /settings-service/v1/settings/review` lists the flagged overrides at the target and its descendants with their detail and none from a standalone descendant
- [x] `GET /settings-service/v1/settings?$filter=needs_review eq true` returns only the settings whose own override at the target is flagged, each resolved to its fallthrough value with `needs_review` and its detail
- [x] A narrowed browse page has the same item shape as an unfiltered page, and its cursor pages the narrowed set without a repeat or a gap
- [x] A setting flagged only below the target is absent from the narrowed browse page
- [x] `GET /settings-service/v1/settings?q=…` returns only the settings whose key, display name, description, category name, Schema Default, effective value or fallback value contains the text, in the ordinary item shape, each item naming in `matched_field` the field that matched — the search's vocabulary and order, `value` for the effective or the fallback value — and no item carrying it without `q`
- [x] A `q` of one character, of 201 characters, or of whitespace only is refused `400`; a `q` of two characters after trimming is accepted
- [x] Under `q` a `pii` value qualifies a row only for a caller entitled to read it unmasked; a flagged own override, or an ancestor override hidden by a nearer one, never qualifies, and the page gives no sign either matched
- [x] A `q` whose only match is a `secret` value or a descendant tenant's override leaves the row out; a structured value matches on its leaves, and matching ignores letter case as the search's does
- [x] `q` and `$filter` combine by conjunction: under `$filter=category_id eq C` and a `q`, only the settings in C that `q` matches come back
- [x] `key in (…)` with a `q` omits a visible key the text does not match without a `not_found` entry, while a hidden or undeclared key keeps it
- [x] A `retired` setting qualifies under `q` by its declaration text alone; a setting whose text does not match, whose value the caller would have seen unmasked, and whose value cannot be read because a dependency is unavailable or the types registry refused the caller, makes the request answer `503`, `401` or `403` rather than a silently shorter page, and only a cursor is owed for it once the page is full; one that fails on its own (`error`) keeps its outcome entry when its value would have been shown unmasked
- [x] With more matches than `limit` scattered through the candidates the `q` page comes back full across candidate batches and its cursor continues after the last row kept; over a catalogue wider than one candidate batch a `q` matching nothing yields an empty page with no cursor, not a refusal
- [x] A cursor minted under one `q` and replayed under another, or without it, is refused `400`
- [x] A browse cursor minted at one target tenant and replayed at another, with or without `q`, is refused `400`, while one replayed at the same tenant, named or implied, continues the page
- [x] The review listing refuses `needs_review` in its `$filter` with `400`
- [x] A setting flagged at more tenants than `limit` continues on the next review page in the same order, nothing repeated or skipped
- [x] Every review item carries `key`, `display_name` when set, `mode`, `tenant_id`, `scope`, `value`, `masked`, `needs_review_detail`, `last_change_at`, `set_by` and `etag`
- [x] Browse with `needs_review eq false` returns `400`
- [x] Browse `needs_review eq true` with `key in (…)` naming a visible key whose own override is not flagged omits that key without a `not_found` entry
- [x] The review listing omits a hidden setting's rows and answers `403` for a target outside the caller's subtree or standalone
- [x] The review listing refuses `$orderby` and `$select` with `400`
- [x] A review-listing cursor replayed under another filter or another target is refused `400`
- [x] A key named in the review listing's `$filter` that has no flagged row in the subtree yields no item and no per-key outcome
- [x] A `secret` value on the review listing is the mask token; a `pii` value and the setter identity are masked without the entitlement and unmasked with it
- [ ] Under a base-type grant a page costs one authorization decision; under a narrowed grant denied settings are absent from the page and the count and the page comes back full
- [x] An OData expression on an unmapped field returns `400` rather than an unfiltered page
- [x] `SettingsReaderClient` is resolvable from `ClientHub` after init, and a configuration naming a remote binding for it fails startup
- [x] A browse page item carries `display_name` when its declaration has one and omits it otherwise; `GET /settings-service/v1/settings/{key}`, `GET /settings-service/v1/public/settings`, `get_effective` and `get_effective_bulk` never carry it
- [x] A reader-boundary cache hit records the effective-read histogram with `source` `cache` and one `hit` lookup under the declaration's `scope_class`
- [x] A reader-boundary miss that resolves records `source` `resolve` and one `miss` lookup
- [x] An unavailable dependency counts one resolve failure by `reason` `unavailable` and an internal failure one by `internal`, each with no lookup and no duration
- [x] A not-found outcome and a retired outcome record nothing
- [x] A bulk read of N keys that resolve counts N lookups
- [x] The administrative read of the same key records no histogram, no lookup and no failure
- [x] A resolve on the write path and a secret resolution record no histogram, no lookup and no failure
- [x] A bulk read that fails as a whole before any key resolves counts one resolve failure for the request, and one refused for its size or scope counts nothing
- [x] A failure of the reader's own connection counts one resolve failure by `reason` `unavailable`
- [x] The read histogram's boundaries are `0.001, 0.002, 0.005, 0.01, 0.015, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5` seconds
