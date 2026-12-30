# Synthetic Tenant Resolver Plugin

A tenant resolver plugin for load tests. It serves one root tenant and any number of child tenants. The tenants are
computed from two numbers, so the configuration stays small for 10 tenants and for 10,000,000 tenants.

**Do not use it in production.** The tenants are not real: nothing creates, changes, or removes them.

## Configuration

```yaml
gears:
  synthetic-tr-plugin:
    config:
      vendor: constructorfabric
      root_id: "7a5e0000-0000-4000-8000-000000000000"
      tenants: 10000
```

| Key | Meaning | Default |
|-----|---------|---------|
| `vendor` | Vendor of the plugin instance | `constructorfabric` |
| `priority` | Priority of the plugin instance. A lower number wins. The default is the last priority there is, so every plugin of its vendor with a lower number is chosen before it, in any order of the list. Only a plugin that is set to `32767` too ties with it, and the first listed wins a tie. Set it only to choose this plugin on purpose | `32767` |
| `root_id` | The id of the root tenant. Required | |
| `tenants` | The number of child tenants | `0` |
| `partner_tenants` | The number of the first child tenants that are under a partner tenant, see below | `0` |

## The tenants

The tree has two levels, or three with a partner. Child number `n` (from 1 to `tenants`) has the id `root_id + n`, where the id is read as a
128-bit number. With the configuration above, child 1 is `7a5e0000-0000-4000-8000-000000000001` and child 10,000 is
`7a5e0000-0000-4000-8000-000000002710`.

With `partner_tenants: P`, the first `P` children are under a partner, and the partner is under the root. The partner has
the name `Partner` and the id `root_id + tenants + 1`. A user of the partner reaches exactly `P` tenants. So a test can
measure a caller with a fixed number of tenants in a tree of millions of tenants.

All tenants are active. No tenant is self-managed. The root has the name `Root`, child `n` has the name `Tenant n`.

A request for the children of the root returns all of them in one answer. With many tenants, this answer is large:
that is the real cost of a caller that sees every tenant.

## When to use another plugin

- A fixed list of tenants with a deeper tree, statuses, or barriers: `static-tr-plugin`.
- One tenant: `single-tenant-tr-plugin`.
- Real tenants: `rg-tr-plugin`.
