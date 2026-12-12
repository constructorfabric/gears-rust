---
status: accepted
date: 2026-12-02
description: Why the ClickHouse plugin lets operators skip the dedup pre-read, and the known gap that a same-key retry can change a compensation's corrects_id.
---

# Optional dedup pre-read, with compensation-target drift as a known gap


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Known gap: a retry can change `corrects_id`](#known-gap-a-retry-can-change-corrects_id)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Skip the pre-read entirely](#skip-the-pre-read-entirely)
  - [Keep a pre-read that rejects a changed canonical field](#keep-a-pre-read-that-rejects-a-changed-canonical-field)
  - [Skip the pre-read and cascade on the current version's `corrects_id`](#skip-the-pre-read-and-cascade-on-the-current-versions-corrects_id)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-uc-ch-plugin-adr-optional-dedup-lookup`

## Context and Problem Statement

`create_usage_record` and `create_usage_records` read `usage_records` before every `INSERT` to absorb an exact retry and to report `IdempotencyConflict` for a changed canonical field under the same dedup tuple. That read costs one ClickHouse round trip per create, and on this backend it is best-effort anyway: concurrent same-key writers can both pass it (`cpt-cf-uc-ch-plugin-constraint-dedup-race-window`). The `dedup_lookup` config field lets an operator turn the read off and rely on `ReplacingMergeTree(version)` resolution instead. The question is what the plugin guarantees for a same-key retry when the read is off.

## Decision Drivers

* `cpt-cf-uc-ch-plugin-nfr-ingestion-throughput` — the pre-read is a per-create read on the ingest hot path.
* `cpt-cf-uc-ch-plugin-fr-idempotent-dedup` — with the read on, a changed canonical field under an existing key is a conflict, never a silent overwrite.
* `cpt-cf-uc-ch-plugin-fr-deactivation` — the depth-1 cascade must flip exactly the compensations that currently reference the target.
* `cpt-cf-uc-ch-plugin-principle-honest-degradation` — every guarantee the plugin gives up must be stated, not implied.

## Considered Options

* Skip the pre-read entirely
* Keep a pre-read that rejects a changed canonical field
* Skip the pre-read and cascade on the current version's `corrects_id`

## Decision Outcome

Chosen option: "Skip the pre-read entirely", because it is the only option that removes the per-create read, which is the reason the setting exists. With `dedup_lookup = false` no create reads `usage_records` before its `INSERT`; every create inserts a new, higher `version` under the record's sort key, and the last writer wins. Within one `create_usage_records` call, records that share a dedup tuple are still resolved against each other. The default stays `dedup_lookup = true`, which keeps the full contract of `cpt-cf-uc-ch-plugin-fr-idempotent-dedup`.

Whether the gap below is closed, and by which of the other two options, is a policy decision this ADR does not make. Until it is made, the gap is accepted and documented.

### Known gap: a retry can change `corrects_id`

With the pre-read off, a retry of a compensation under the same idempotency key but with a different `corrects_id` is stored as a new version of the same record. The record `id` does not change, because it is derived from the dedup tuple, which does not include `corrects_id`. The gateway accepts the retry when its new target is active and valid, because its validation checks only the new target.

Take a compensation C stored with `corrects_id = T1`, then retried with `corrects_id = T2`. C's live version now corrects T2. The deactivation cascade selects compensations by `corrects_id` before it resolves versions (`cpt-cf-uc-ch-plugin-seq-deactivate-cascade`). As a result:

* `deactivate(T1)` still finds C's superseded version, resolves it as active, and cascades C, although C's live version corrects T2. The marker it writes clones the superseded row, so C ends up inactive with `corrects_id = T1`.
* T2 then has no active compensation, although the caller's last write said C corrects T2.

Stored data can therefore disagree with a compensation's current target. The same drift applies to every other canonical field: a differing retry silently replaces the stored record instead of being reported as a conflict, and re-creating a deactivated record makes it active again. Only `corrects_id` also affects which rows another operation touches.

### Consequences

* Good, because each create saves one ClickHouse read, and ingest latency no longer includes the dedup round trip.
* Good, because it suits lower-memory ClickHouse instances: without a read per create, the ingest stream does not overload them with reads.
* Good, because idempotency is still eventual: duplicates resolve by `version` on every read and collapse at merge.
* Good, because the default keeps the full idempotency contract, so only operators who opt in take on the gap.
* Bad, because a differing retry never draws `IdempotencyConflict` and a caller bug that reuses a key goes unreported.
* Bad, because a retry that changes `corrects_id` can make a later deactivation cascade the wrong compensation, leaving stored data that disagrees with the compensation's current target.

### Confirmation

Design review of `ChRecordStore::create`, `create_batch`, and `deactivate` against this ADR. The `dedup_lookup` row in the plugin README and the record-persistence feature state the trade-off to operators. Closing the gap requires a new ADR that supersedes this one and picks one of the remaining options.

## Pros and Cons of the Options

### Skip the pre-read entirely

Creates never read `usage_records`; the highest `version` under the sort key wins.

* Good, because it removes the per-create read completely.
* Good, because lower-memory ClickHouse instances are not overloaded with dedup reads.
* Good, because it needs no change to the deactivation path.
* Bad, because a changed canonical field, `corrects_id` included, silently replaces the stored record.
* Bad, because the cascade can act on a superseded compensation version, as described above.

### Keep a pre-read that rejects a changed canonical field

The disabled path still reads an existing row for the key and rejects a differing retry, absorbing nothing.

* Good, because stored data never disagrees with the caller's first write, so the cascade stays correct.
* Bad, because it keeps the per-create read, which removes the throughput gain the setting exists for.
* Bad, because it is still best-effort under concurrent same-key writers, like the default path.

### Skip the pre-read and cascade on the current version's `corrects_id`

Creates stay read-free; deactivation resolves each candidate compensation to its current version before it tests `corrects_id`.

* Good, because creates keep the full throughput gain.
* Good, because the cascade then follows the compensation's current target.
* Neutral, because a changed canonical field is still a silent overwrite rather than a conflict; only the cascade is fixed.
* Bad, because the cascade read must resolve versions of rows it cannot select by the current `corrects_id` alone, which makes every deactivation more expensive, on both settings.

## More Information

* Plugin README, `dedup_lookup` row — operator-facing statement of the trade-off.
* Record-persistence feature (`features/0002-cpt-cf-uc-ch-plugin-feature-record-persistence.md`) — create and batch behaviour with the pre-read off.
* `cpt-cf-usage-collector-adr-mandatory-idempotency` — the gear-level idempotency decision this setting relaxes for the ClickHouse backend.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-uc-ch-plugin-fr-idempotent-dedup` — relaxed to eventual idempotency when `dedup_lookup = false`; unchanged by default.
* `cpt-cf-uc-ch-plugin-fr-deactivation` — the cascade can flip a superseded compensation version when the pre-read is off.
* `cpt-cf-uc-ch-plugin-nfr-ingestion-throughput` — the per-create read is removed when the pre-read is off.
* `cpt-cf-uc-ch-plugin-seq-ingest-dedup` — the dedup read step is skipped when the pre-read is off.
* `cpt-cf-uc-ch-plugin-seq-deactivate-cascade` — filters on `corrects_id` before resolving versions, which is where the gap surfaces.
