# Remote tenant resolver scenarios

End-to-end scenarios for the tenant resolver out of process (the gear's [DESIGN
§3.8](../../../../../gears/system/tenant-resolver/docs/DESIGN.md#38-deployment-topology)). The dedicated resolver
(`tenant-resolver-oop`, `rest.enabled: true`) serves `/tenant-resolver/v1/platform` on the platform plane: callers present the
internal workload token (`x-toolkit-internal-token`), never a tenant bearer. `tr-authz-worker` runs authz-resolver with
tr-authz-plugin and no resolver of its own: the plugin's `#[consumes]` finds the dedicated resolver in the directory.
flight-control links no resolver.

The static plugin's tree (`config/oop-tenant-resolver.yaml`), siblings in id order:

```text
ROOT c001
├── A c002 (managed)
│   ├── A_SUSPENDED c006 (suspended)
│   │   └── UNDER_SUSPENDED c009
│   └── A_DELETED c007 (deleted)
├── B c003 (managed)
│   └── B_CHILD c008
└── SELF c004 (self-managed: a barrier)
    └── BEHIND c005
```

Expected answers come from this tree and the semantics of the tenant-resolver DESIGN, never from a server's answer.
Responses are compared whole (status, media type, `Cache-Control`, body). A mismatch reports the check and the statuses
only.

Every scenario has a test in `test_dedicated.py`, `test_consumer.py` or `test_mixed.py`.

## Contents

- [Dedicated resolver](#dedicated-resolver)
  - [TR-DED-001 — The single-tenant reads serve the tree](#tr-ded-001--the-single-tenant-reads-serve-the-tree)
  - [TR-DED-002 — A lookup skips missing ids, removes duplicates and filters by status](#tr-ded-002--a-lookup-skips-missing-ids-removes-duplicates-and-filters-by-status)
  - [TR-DED-003 — Ancestors stop at a barrier only under respect](#tr-ded-003--ancestors-stop-at-a-barrier-only-under-respect)
  - [TR-DED-004 — Descendants: pre-order by id, barriers, status filter, depth](#tr-ded-004--descendants-pre-order-by-id-barriers-status-filter-depth)
  - [TR-DED-005 — is_ancestor in both barrier modes](#tr-ded-005--is_ancestor-in-both-barrier-modes)
  - [TR-DED-006 — Paging a subtree to the end](#tr-ded-006--paging-a-subtree-to-the-end)
  - [TR-DED-007 — A garbage or foreign cursor is refused](#tr-ded-007--a-garbage-or-foreign-cursor-is-refused)
  - [TR-DED-008 — A missing tenant is 404 in every operation](#tr-ded-008--a-missing-tenant-is-404-in-every-operation)
  - [TR-DED-009 — More than 1000 ids are refused](#tr-ded-009--more-than-1000-ids-are-refused)
  - [TR-DED-010 — Only the workload token is accepted](#tr-ded-010--only-the-workload-token-is-accepted)
  - [TR-DED-011 — The resolver's routes are not served at the edge](#tr-ded-011--the-resolvers-routes-are-not-served-at-the-edge)
- [Consumer without a resolver](#consumer-without-a-resolver)
  - [TR-CON-001 — A subtree evaluation drains descendants through the dedicated resolver](#tr-con-001--a-subtree-evaluation-drains-descendants-through-the-dedicated-resolver)
  - [TR-CON-002 — A stopped resolver fails the evaluation closed; a restart recovers it](#tr-con-002--a-stopped-resolver-fails-the-evaluation-closed-a-restart-recovers-it)
- [Mixed](#mixed)
  - [TR-MIX-001 — A resolver with the REST role off is not listed](#tr-mix-001--a-resolver-with-the-rest-role-off-is-not-listed)

## Dedicated resolver

### TR-DED-001 — The single-tenant reads serve the tree

**When:** `GET /tenants/{id}` for each tenant, and `GET /root-tenant`, with the workload token.

**Then:** `200`, `Cache-Control: no-store`, `{"tenant": …}` with the tenant's id, name, status, parent and
`self_managed`; the root tenant is ROOT.

### TR-DED-002 — A lookup skips missing ids, removes duplicates and filters by status

**When:** `POST /tenants/lookup` with `[B, missing, ROOT, B]`; then with `[A, A_SUSPENDED, A_DELETED]` and
`status: [suspended, deleted]`.

**Then:** `{B, ROOT}`, then `{A_SUSPENDED, A_DELETED}` (order is not part of the contract).

### TR-DED-003 — Ancestors stop at a barrier only under respect

**When:** `GET /tenants/{id}/ancestors` for ROOT, UNDER_SUSPENDED, BEHIND and SELF, with `barrier_mode` absent
(respect) and `ignore`.

**Then:** direct parent to root: ROOT `[]`; UNDER_SUSPENDED `[A_SUSPENDED, A, ROOT]`; BEHIND `[SELF]` under respect,
`[SELF, ROOT]` under ignore; SELF `[]` under respect (a self-managed tenant sees no ancestors), `[ROOT]` under ignore.

### TR-DED-004 — Descendants: pre-order by id, barriers, status filter, depth

**When:** `GET /tenants/{id}/descendants` with combinations of `barrier_mode`, `status` and `max_depth`.

**Then:** one page, no `next_cursor`, `tenant` is the start:
- ROOT, respect: `A, A_SUSPENDED, UNDER_SUSPENDED, A_DELETED, B, B_CHILD` (pre-order, siblings by id; the barrier
  and its subtree pruned); ignore adds `SELF, BEHIND`.
- `status=active`: `A, UNDER_SUSPENDED, B, B_CHILD`: the filter emits, it does not prune.
- the filter never applies to the start: A_SUSPENDED with `status=active` → `UNDER_SUSPENDED`.
- `max_depth=1`: `A, B` (ignore: `A, B, SELF`); `max_depth=2`: `A, A_SUSPENDED, A_DELETED, B, B_CHILD`.
- SELF under respect: `BEHIND` (a barrier sees its own subtree); a leaf: `[]`.

### TR-DED-005 — is_ancestor in both barrier modes

**When:** `GET /tenants/{ancestor_id}/descendants/{descendant_id}`.

**Then:** ROOT → UNDER_SUSPENDED `true`; A → B_CHILD, UNDER_SUSPENDED → ROOT and ROOT → ROOT `false`; ROOT → SELF
and ROOT → BEHIND `false` under respect, `true` under ignore; SELF → BEHIND `true`.

### TR-DED-006 — Paging a subtree to the end

**When:** ROOT's descendants under ignore with `limit` 1, then 2, following `page_info.next_cursor` to the end.

**Then:** every page carries ROOT as `tenant`, at most `limit` descendants in `items` and the `limit` in `page_info`;
the pages concatenated are the unpaged answer, each tenant once.

### TR-DED-007 — A garbage or foreign cursor is refused

**When:** a cursor that does not decode; a cursor of ROOT/ignore used with ROOT/respect; the same cursor used for A.

**Then:** `400` invalid argument, field `cursor`, reason `INVALID_CURSOR`. A `limit` of 0 is `400` too
(`INVALID_LIMIT`).

### TR-DED-008 — A missing tenant is 404 in every operation

**When:** a missing id in `get_tenant`, `get_ancestors`, `get_descendants`, and in each `is_ancestor` position.

**Then:** `404` not found, resource type `gts.cf.core.am.tenant.v1~`, resource name the missing id. With both
`is_ancestor` ids missing, the ancestor is reported.

### TR-DED-009 — More than 1000 ids are refused

**When:** `POST /tenants/lookup` with 1001 distinct ids.

**Then:** `400` invalid argument, field `ids`, reason `TOO_MANY_IDS`.

### TR-DED-010 — Only the workload token is accepted

**When:** `GET /root-tenant` with no credential, a tenant bearer only, a wrong token, both the token and a bearer;
`GET /tenants/ROOT/descendants?barrier_mode=ignore` without a token.

**Then:** `401` with reason `MISSING_INTERNAL_TOKEN` (a bearer is not a platform credential),
`INTERNAL_AUTH_FAILED`, `MIXED_CREDENTIALS`; crossing a barrier is no exception.

### TR-DED-011 — The resolver's routes are not served at the edge

**When:** `GET /tenant-resolver/v1/platform/root-tenant` through the edge with a bearer the edge accepts.

**Then:** the edge's `404`: internal routes are never published to it.

## Consumer without a resolver

### TR-CON-001 — A subtree evaluation drains descendants through the dedicated resolver

**When:** `POST /authz-resolver/v1/evaluate` on the worker (workload token): a list in subtree mode with no explicit
root for a subject of ROOT (tr-authz rule R8).

**Then:** allowed, constrained to `owner_tenant_id in` ROOT and its descendants under respect, in the resolver's
order. The worker links no resolver, so the subtree came from the dedicated one.

### TR-CON-002 — A stopped resolver fails the evaluation closed; a restart recovers it

**When:** the dedicated resolver is stopped gracefully; the evaluation is repeated; the resolver is restarted.

**Then:** `503` service unavailable while it is down (never a decision); the same answer as TR-CON-001 after the
restart. This is also the dedicated topology's "unavailable resolver" case.

## Mixed

### TR-MIX-001 — A resolver with the REST role off is not listed

**Given:** the instances the directory lists under `tenant-resolver` (`GET /service-discovery/v1/gears` at the edge).

**When:** a second resolver process starts with `rest.enabled: false` (own port and home, same directory,
`config/oop-tenant-resolver-embedded.yaml`) and is ready.

**Then:** the listed instance ids stay unchanged, sampled over 5 s after it is ready and again after an evaluation
(registration is asynchronous); its own listener answers `404` for `/tenant-resolver/v1/platform/root-tenant`; the worker's
evaluation is still the dedicated resolver's subtree. The second resolver's tree has one more tenant under the root,
so an answer from it would differ. With `rest.enabled: true` the same test fails (its instance is listed), so the
check is not vacuous.
