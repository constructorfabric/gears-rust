# Hosted resolver scenarios: Account Management as the backend

End-to-end scenarios for the tenant resolver hosted in one process with Account Management, whose resolver plugin
(`tr_plugin.enabled: true`) is the only plugin for the resolver's vendor: the first end-to-end run of that plugin.
The server is `cf-gears-example-server` with `config/e2e-tenant-resolver-am.yaml`: static IdP, AuthN and AuthZ, no
static tenants, its own database and home, no directory. The resolver's REST role is on, so the tests read through
`/tenant-resolver/v1/platform` with the internal workload token, on the same listener as AM's API.

Tenants are created through AM's API (`/account-management/v1/tenants`) as the root tenant's caller; each scenario
works under a parent of its own, so scenarios do not see each other's tenants. Expected answers come from what the
scenario created and the tenant-resolver DESIGN, never from the resolver's answer.

Every scenario has a test in `test_hosted_am.py`.

## Contents

- [Account Management backend](#account-management-backend)
  - [TR-AM-001 — Tenants created through AM are read through the resolver](#tr-am-001--tenants-created-through-am-are-read-through-the-resolver)
  - [TR-AM-002 — Suspend and unsuspend are seen as the tenant's status](#tr-am-002--suspend-and-unsuspend-are-seen-as-the-tenants-status)
  - [TR-AM-003 — A tenant converted to self-managed is behind a barrier](#tr-am-003--a-tenant-converted-to-self-managed-is-behind-a-barrier)
  - [TR-AM-004 — A soft-deleted tenant reads as deleted](#tr-am-004--a-soft-deleted-tenant-reads-as-deleted)
  - [TR-AM-005 — Paging over real storage](#tr-am-005--paging-over-real-storage)

## Account Management backend

### TR-AM-001 — Tenants created through AM are read through the resolver

**When:** a parent P under the root and a child C under P are created through AM.

**Then:** `GET /root-tenant` is AM's bootstrap root (`e2e-root`, the platform type); `GET /tenants/C` is C with its
name, `active`, the customer type, parent P, not self-managed; C's ancestors are `[P, root]`; a lookup of `[P, C]`
returns both; P's descendants are `[C]`.

### TR-AM-002 — Suspend and unsuspend are seen as the tenant's status

**When:** C has an active child G, created before C is suspended through AM; then C is unsuspended.

**Then:** the resolver reads C as `suspended`; P's descendants with `status=suspended` are `[C]`, and with
`status=active` only `[G]`, still with C as `parent_id`; after the unsuspend C is `active` again.

### TR-AM-003 — A tenant converted to self-managed is behind a barrier

**When:** C requests conversion to self-managed (`POST /tenants/C/conversions`) and P approves it
(`PATCH /tenants/P/child-conversions/{request}`).

**Then:** C reads as self-managed; P's descendants are `[]` under respect and `[C]` under ignore; `is_ancestor(P, C)`
is `false` under respect and `true` under ignore; C's ancestors under respect are `[]`.

### TR-AM-004 — A soft-deleted tenant reads as deleted

**When:** a managed leaf L under P (not the converted tenant: that one is outside the root's barrier-respecting write
scope) is soft-deleted through AM.

**Then:** the resolver still finds L, as `deleted`; P's descendants with `status=deleted` are `[L]`, and without a
filter they include it.

### TR-AM-005 — Paging over real storage

**When:** P has two branches of one shape, created level by level: a branch tenant, its child M, and two children of M
(eight descendants on three levels). P's descendants are read in one page, then with `limit` 2 and with `limit` 3,
following `page_info.next_cursor` to the end.

**Then:** every read gives the same pre-order with siblings by id, computed from the created tenants. With `limit` 2
there are four pages of two; with `limit` 3, pages of three, three and two. P is the `tenant` of each page, every page
but the last is full and has a `next_cursor`, the last has none. In both reads a page ends at an M and the next one
starts at its first child, with M as `parent_id`. AM picks the ids, so the scenario does not require this order to
differ from the id order; the SDK's conformance suite checks that with fixed ids.
