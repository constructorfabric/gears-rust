<!-- Updated: 2026-04-07 by Constructor Tech -->

# Authorization Usage Scenarios

These scenarios illustrate the authorization contract from the HTTP request through PDP evaluation to SQL execution. The design describes [scope determination](./DESIGN.md#scope-determination) and [current SDK limitations](./DESIGN.md#implementation-status).

All examples use a Task Management domain:
- **Resource:** `tasks` table with `id`, `owner_tenant_id`, `owner_id`, `title`, `status`
- **Owner:** `owner_id` references the subject (user) who owns/is assigned the task
- **Resource Groups:** Projects (tasks belong to projects)
- **Tenant Model:** Hierarchical multi-tenancy on a single-root tree — see [TENANT_MODEL.md](./TENANT_MODEL.md) for details on topology, barriers, and closure tables

Identifiers such as `T1-uuid`, `alice-uuid`, and `task456-uuid` are readable placeholders. Replace them with valid UUIDs when exercising the API. The PEP forwards the scopes from the authenticated context. The requests below show first-party tokens with `token_scopes: ["*"]`. Omitting the wire field yields an empty list, which grants no token scopes.

---

## Table of Contents

- [Authorization Usage Scenarios](#authorization-usage-scenarios)
  - [Table of Contents](#table-of-contents)
  - [Projection Tables](#projection-tables)
    - [What Are Projection Tables?](#what-are-projection-tables)
    - [Choosing Projection Tables](#choosing-projection-tables)
    - [Capabilities and PDP Response](#capabilities-and-pdp-response)
    - [When No Projection Tables Are Needed](#when-no-projection-tables-are-needed)
    - [When to Use `tenant_closure`](#when-to-use-tenant_closure)
    - [`resource_group_membership` — When to Project](#resource_group_membership--when-to-project)
    - [When to Use `resource_group_closure`](#when-to-use-resource_group_closure)
    - [Combinations Summary](#combinations-summary)
  - [Scenarios](#scenarios)
    - [With `tenant_closure`](#with-tenant_closure)
      - [S01: LIST, tenant subtree, PEP has tenant\_closure](#s01-list-tenant-subtree-pep-has-tenant_closure)
      - [S02: GET, tenant subtree, PEP has tenant\_closure](#s02-get-tenant-subtree-pep-has-tenant_closure)
      - [S03: UPDATE, tenant subtree, PEP has tenant\_closure](#s03-update-tenant-subtree-pep-has-tenant_closure)
      - [S04: DELETE, tenant subtree, PEP has tenant\_closure](#s04-delete-tenant-subtree-pep-has-tenant_closure)
      - [S05: CREATE, PEP-provided tenant context](#s05-create-pep-provided-tenant-context)
      - [S06: CREATE, subject tenant context (no explicit tenant in API)](#s06-create-subject-tenant-context-no-explicit-tenant-in-api)
      - [S07: LIST, billing data, ignore barriers (barrier\_mode: "ignore")](#s07-list-billing-data-ignore-barriers-barrier_mode-ignore)
    - [Without `tenant_closure`](#without-tenant_closure)
      - [S08: LIST, tenant subtree, PEP without tenant\_closure](#s08-list-tenant-subtree-pep-without-tenant_closure)
      - [S09: GET, tenant subtree, PEP without tenant\_closure](#s09-get-tenant-subtree-pep-without-tenant_closure)
      - [S10: UPDATE, tenant subtree, PEP without tenant\_closure (prefetch)](#s10-update-tenant-subtree-pep-without-tenant_closure-prefetch)
      - [S11: DELETE, tenant subtree, PEP without tenant\_closure (prefetch)](#s11-delete-tenant-subtree-pep-without-tenant_closure-prefetch)
      - [S12: CREATE, PEP without tenant\_closure](#s12-create-pep-without-tenant_closure)
      - [S13: GET, context tenant only (no subtree)](#s13-get-context-tenant-only-no-subtree)
    - [Resource Groups](#resource-groups)
      - [S14: LIST, group membership, PEP has resource\_group\_membership (reference)](#s14-list-group-membership-pep-has-resource_group_membership-reference)
      - [S15: LIST, group subtree, PEP has closure + membership (reference)](#s15-list-group-subtree-pep-has-closure--membership-reference)
      - [S16: UPDATE, group membership, PEP has resource\_group\_membership (reference)](#s16-update-group-membership-pep-has-resource_group_membership-reference)
      - [S17: UPDATE, group subtree, PEP has closure + membership (reference)](#s17-update-group-subtree-pep-has-closure--membership-reference)
      - [S18: GET, group membership, domain service (no membership table)](#s18-get-group-membership-domain-service-no-membership-table)
      - [S19: LIST, group-based filtering, domain service (no group tables)](#s19-list-group-based-filtering-domain-service-no-group-tables)
    - [Advanced Patterns](#advanced-patterns)
      - [S20: LIST, tenant subtree and group membership (AND), domain service](#s20-list-tenant-subtree-and-group-membership-and-domain-service)
      - [S21: LIST, tenant subtree and group subtree, domain service](#s21-list-tenant-subtree-and-group-subtree-domain-service)
      - [S22: LIST, multiple access paths (OR)](#s22-list-multiple-access-paths-or)
      - [S23: Access denied](#s23-access-denied)
    - [Subject Owner-Based Access](#subject-owner-based-access)
      - [S24: LIST, no owner filter, owner-only policy](#s24-list-no-owner-filter-owner-only-policy)
      - [S25: GET, owner-only access](#s25-get-owner-only-access)
      - [S26: UPDATE, owner-only mutation](#s26-update-owner-only-mutation)
      - [S27: DELETE, owner-only mutation](#s27-delete-owner-only-mutation)
      - [S28: CREATE, owner-only](#s28-create-owner-only)
      - [S29: LIST, explicitly selected own resources](#s29-list-explicitly-selected-own-resources)
      - [S30: LIST, another owner selected](#s30-list-another-owner-selected)
      - [S31: LIST, no owner filter, tenant-wide policy](#s31-list-no-owner-filter-tenant-wide-policy)
      - [S32: Owner conditions across resource CRUD](#s32-owner-conditions-across-resource-crud)
  - [TOCTOU Analysis](#toctou-analysis)
    - [When TOCTOU Matters](#when-toctou-matters)
    - [How Each Scenario Handles TOCTOU](#how-each-scenario-handles-toctou)
    - [Key Insight: Prefetch + Constraint for Mutations](#key-insight-prefetch--constraint-for-mutations)
  - [tr-authz-plugin Decision Matrix](#tr-authz-plugin-decision-matrix)
    - [Inputs](#inputs)
    - [Decision Table](#decision-table)
    - [R1 — Single-resource, explicit target tenant, root\_only](#r1--single-resource-explicit-target-tenant-root_only)
    - [R2 — Single-resource, explicit target tenant, subtree (default)](#r2--single-resource-explicit-target-tenant-subtree-default)
    - [R3 — Single-resource, no target tenant, root\_only](#r3--single-resource-no-target-tenant-root_only)
    - [R4 — Single-resource, no target tenant, subtree (default)](#r4--single-resource-no-target-tenant-subtree-default)
    - [R5 — List, explicit target tenant, root\_only](#r5--list-explicit-target-tenant-root_only)
    - [R6 — List, explicit target tenant, subtree (default)](#r6--list-explicit-target-tenant-subtree-default)
    - [R7 — List, no target tenant, root\_only](#r7--list-no-target-tenant-root_only)
    - [R8 — List, no target tenant, subtree (default)](#r8--list-no-target-tenant-subtree-default)
    - [Required Helpers](#required-helpers)
  - [References](#references)

---

## Projection Tables

### What Are Projection Tables?

**Projection tables** are local copies of hierarchical or relational data that enable efficient SQL-level authorization. Instead of calling external services during query execution, PEP uses these pre-synced tables to enforce constraints directly in the database.

**The problem they solve:** When PDP returns constraints like "user can access resources in tenant subtree T1", the PEP needs to translate this into SQL. Without local data, PEP would need to:
1. Call an external service to resolve the tenant hierarchy, or
2. Receive thousands of explicit tenant IDs from PDP (doesn't scale)

Projection tables let the PEP join against indexed local data. Query cost still depends on the number of matching hierarchy and resource rows.

**Types of projection tables:**

| Table | Purpose | Enables |
|-------|---------|---------|
| `tenant_closure` | Denormalized tenant hierarchy (ancestor→descendant pairs) | `in_tenant_subtree` predicate — efficient subtree queries without recursive CTEs |
| `resource_group` + `resource_group_closure` | Group entities + denormalized group hierarchy | Group hierarchy queries for PDP/PIP resolution |
| `resource_group_membership` + `gts_type` | Resource-to-group M:N associations, qualified by the RG-local type registry (the SQL resolves the resource's GTS type to `gts_type.id`) | `in_group`/`in_group_subtree` predicates at SQL level |

**Closure tables** specifically solve the hierarchy traversal problem. A closure table contains all ancestor-descendant pairs, allowing subtree queries with a simple `WHERE ancestor_id = X` instead of recursive tree walking.

> **Progressive projection:** do not add projections speculatively — each one creates an additional database and sync load. In a **monolith** with a single shared DB, no projections are needed (PEP JOINs against canonical tables). In **microservices**, start with `resource_group` + `resource_group_closure` (small tables, covers hierarchy). Only add `resource_group_membership` when profiling confirms the two-request pattern is unacceptable for the latency budget — this table grows as `M_resources × N_groups_per_resource` and is expected to be **10×+ larger** than hierarchy tables (see [RG production scale](../../../gears/system/resource-group/docs/PRD.md#65-expected-production-scale)).

### Choosing Projection Tables

The choice depends on the application's tenant structure, resource organization, and **endpoint requirements**. Even with a hierarchical tenant model, specific endpoints may operate within a single context tenant (see S13).

### Capabilities and PDP Response

| PEP Capability | Projection Table | Prefetch | PDP Response | Available To |
|----------------|-----------------|----------|--------------|--------------|
| `tenant_hierarchy` | tenant_closure ✅ | **No** | `in_tenant_subtree` predicate | Domain services |
| (none) | ❌ | Optional for point operations | `eq`/`in` constraints required for CRUD | Domain services |
| `group_membership` + `group_hierarchy` | resource_group_closure + resource_group_membership + gts_type ✅ | **No** | `in_group_subtree` predicate | PEPs with local tables and native group opt-in |
| `group_membership` | resource_group_membership + gts_type ✅ | **No** | `in_group` predicate | PEPs with local tables and native group opt-in |
| (none for groups) | ❌ | Not required for LIST | explicit resource IDs via `in` | Domain services |

**Note:** `group_membership` and `group_hierarchy` capabilities require the `resource_group_membership` table. This table is expected to be 10×+ larger than other projections. Domain services without group projections need a PDP that can resolve group membership or deny the operation. See [below](#resource_group_membership--when-to-project) for guidance on when projection is warranted.

### When No Projection Tables Are Needed

| Condition | Why Tables Aren't Required |
|-----------|---------------------------|
| Endpoint operates in context tenant only | No subtree traversal → `eq` on `owner_tenant_id` is sufficient (see S13) |
| Few tenants per vendor | PDP can return explicit tenant IDs in `in` predicate |
| Flat tenant structure | No hierarchy → `in_tenant_subtree` not needed |
| No resource groups | `in_group*` predicates not used |
| Low frequency LIST requests | PDP expansion to explicit IDs may meet the latency budget without local projections |

**Important:** The first condition applies regardless of overall tenant model. Even in a hierarchical multi-tenant system, specific endpoints may be designed to work within a single context tenant without subtree access. This is an endpoint-level decision, not a system-wide constraint.

**Example:** Internal enterprise tool with 10 tenants, flat structure. Or: a "My Tasks" endpoint that shows only tasks in user's direct tenant, even though the system supports tenant hierarchy for other operations.

### When to Use `tenant_closure`

| Condition | Why Closure Is Needed |
|-----------|----------------------|
| Tenant hierarchy (parent-child) + many tenants | PDP cannot return all IDs in `in` predicate |
| Frequent LIST requests by subtree | Subtree JOINs more efficient than explicit ID lists |

**Note:** Self-managed tenants (barriers) and tenant status filtering can be checked by PDP on its side — this doesn't require closure on PEP side.

**Example:** Multi-tenant SaaS with organization hierarchy (org → teams → projects) and thousands of tenants.

### `resource_group_membership` — When to Project

The `resource_group_membership` table grows as `M_resources × N_groups_per_resource` and is expected to be **10× or more larger** than other projection tables. Concrete estimates depend on vendor scale — see [RG production scale](../../../gears/system/resource-group/docs/PRD.md#65-expected-production-scale). Do not project it speculatively.

**Decision guide:**

| Deployment | Pattern | Project membership? |
|------------|---------|-------------------|
| **Monolith** (shared DB) | PEP JOINs canonical tables directly | **No** — already co-located |
| **Microservices** (simple access checks) | PDP resolves memberships → `in` predicates | **No** — default, works for point operations and simple lists |
| **Microservices** (filtered/paginated by group attributes) | Two-request: RG Membership API → domain service | **No** — but note this may mean N round-trips (see below) |
| **Microservices** (N-request fan-out is unacceptable) | Local membership table | **Yes** — only after profiling confirms latency impact |

**Two-request pattern and its limits:** instead of projecting, split the query:
1. Call the **RG Membership API** to obtain the matching resource IDs.
2. Fetch the objects from the **domain service** by those IDs.

This works well for simple paginated listing. However, when the query includes filters by resource group attributes (e.g., `GET /tasks?status=pending&project={projectX}&after=…&limit=50`), the pattern requires **N additional round-trips** to the RG Membership API — one per filter-group or page — not just a single +1. If this N-request fan-out violates the latency budget, that is the signal to project the membership table locally.

**For domain services without group tables:** S18–S22 assume a PDP that resolves group membership for a specific resource or returns explicit resource IDs for a list. The current TR plugin has no membership lookup. When a request supplies a group selector and lacks the corresponding native capabilities, the plugin denies it.

Production RG wiring advertises no native group capabilities. Its group resource uses group closure to represent the hierarchy. The native predicates in S14–S17 apply to an opted-in member resource, such as a task.

### When to Use `resource_group_closure`

| Condition | Why Group Closure Is Needed |
|-----------|----------------------------|
| Group hierarchy | Nested folders, sub-projects |
| Subtree queries by groups | "Show all in folder and subfolders" |
| Many groups | PDP cannot expand entire hierarchy to explicit IDs |

**Example:** Document management with nested folders.

### Combinations Summary

| Use Case | tenant_closure | group_membership | group_closure |
|----------|----------------|------------------|---------------|
| Simple SaaS (flat tenants, no groups) | ❌ | ❌ | ❌ |
| Enterprise SaaS (tenant hierarchy) | ✅ | ❌ | ❌ |
| Project-based SaaS (flat tenants + projects) | ❌ | ✅ | ❌ |
| Complex SaaS (hierarchy + nested projects) | ✅ | ✅ | ✅ |

> **Note:** Rows that use `group_membership` or `group_closure` require local membership tables and the `gts_type` identity dictionary, supplied by RG, a shared database, or an explicit projection. By default, separately deployed domain services avoid membership projections; add one only when profiling justifies it. Without native group support, PDP must expand group access to explicit resource IDs via `in`, or deny if it cannot. The group columns then remain ❌; the need for `tenant_closure` is independent of group usage.

---

## Scenarios

> **Note:** SQL examples use subqueries for clarity. Production implementations
> may use JOINs or EXISTS for performance optimization.

### With `tenant_closure`

PEP has local tenant_closure table → can enforce `in_tenant_subtree` predicates.

---

#### S01: LIST, tenant subtree, PEP has tenant_closure

`GET /tasks?tenant_subtree=true`

User requests all tasks visible in their tenant subtree.

**Request:**
```http
GET /tasks?tenant_subtree=true
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid",
      "barrier_mode": "respect"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid",
            "barrier_mode": "respect"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id IN (
  SELECT descendant_id FROM tenant_closure
  WHERE ancestor_id = 'T1-uuid'
    AND barrier = 0
)
```

---

#### S02: GET, tenant subtree, PEP has tenant_closure

`GET /tasks/{id}?tenant_subtree=true`

User requests a specific task; PEP enforces tenant subtree access at query level.

**Request:**
```http
GET /tasks/task456-uuid?tenant_subtree=true
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "read" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id IN (
    SELECT descendant_id FROM tenant_closure
    WHERE ancestor_id = 'T1-uuid'
      AND barrier = 0  -- barrier_mode defaults to "respect"
  )
```

**Result interpretation:**
- 1 row → return task
- 0 rows → **404 Not Found** (hides resource existence from unauthorized users)

---

#### S03: UPDATE, tenant subtree, PEP has tenant_closure

`PUT /tasks/{id}?tenant_subtree=true`

User updates a task; constraint ensures atomic authorization check.

**Request:**
```http
PUT /tasks/task456-uuid?tenant_subtree=true
Authorization: Bearer <token>
Content-Type: application/json

{"status": "completed"}
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "update" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
UPDATE tasks
SET status = 'completed'
WHERE id = 'task456-uuid'
  AND owner_tenant_id IN (
    SELECT descendant_id FROM tenant_closure
    WHERE ancestor_id = 'T1-uuid'
      AND barrier = 0  -- barrier_mode defaults to "respect"
  )
```

**Result interpretation:**
- 1 row affected → success
- 0 rows affected → **404 Not Found** (task doesn't exist or no access)

---

#### S04: DELETE, tenant subtree, PEP has tenant_closure

`DELETE /tasks/{id}?tenant_subtree=true`

DELETE follows the same pattern as UPDATE (S03). PDP returns `in_tenant_subtree` constraint, PEP applies it in the DELETE's WHERE clause.

**SQL:**
```sql
DELETE FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id IN (
    SELECT descendant_id FROM tenant_closure
    WHERE ancestor_id = 'T1-uuid'
      AND barrier = 0  -- barrier_mode defaults to "respect"
  )
```

**Result interpretation:**
- 1 row affected → success
- 0 rows affected → **404 Not Found** (task doesn't exist or no access)

---

#### S05: CREATE, PEP-provided tenant context

`POST /tasks`

User creates a new task. PDP returns constraints for CREATE just like other operations — the PEP will enforce them before the INSERT.

**Request:**
```http
POST /tasks
Authorization: Bearer <token>
Content-Type: application/json

{"title": "New Task", "owner_tenant_id": "T2-uuid"}
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "create" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "properties": {
      "owner_tenant_id": "T2-uuid"
    }
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T2-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T2-uuid"
          }
        ]
      }
    ]
  }
}
```

**PEP compiles constraints**, then enforces them before the INSERT:

**SQL:**
```sql
INSERT INTO tasks (id, owner_tenant_id, title, status)
VALUES ('tasknew-uuid', 'T2-uuid', 'New Task', 'pending')
```

**Note:** PDP returns constraints for CREATE using the same flow as other operations. PEP verifies that the values to be inserted satisfy every predicate in at least one returned branch. This prevents the caller from creating resources in tenants the PDP didn't authorize.

---

#### S06: CREATE, subject tenant context (no explicit tenant in API)

`POST /tasks`

PEP's API does not include a target tenant in the request body. PEP uses `subject_tenant_id` from `SecurityContext` as the `owner_tenant_id` for the new resource, then sends it to PDP for validation — same flow as S05.

**Request:**
```http
POST /tasks
Authorization: Bearer <token>
Content-Type: application/json

{"title": "New Task"}
```

**PEP resolves tenant from SecurityContext:**

The PEP reads `subject_tenant_id` (T1-uuid) from the `SecurityContext` produced by AuthN Resolver. This is the subject's home tenant — the natural owner for the new resource when no explicit tenant is provided in the API.

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "create" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "properties": {
      "owner_tenant_id": "T1-uuid"
    }
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          }
        ]
      }
    ]
  }
}
```

**PEP compiles constraints**, then enforces them before the INSERT:

**SQL:**
```sql
INSERT INTO tasks (id, owner_tenant_id, title, status)
VALUES ('tasknew-uuid', 'T1-uuid', 'New Task', 'pending')
```

**Difference from S05:** In S05, PEP knows the target tenant from the request body (explicit `owner_tenant_id` field). Here, the API has no tenant field — PEP uses `SecurityContext.subject_tenant_id` instead. Both scenarios follow the same PDP validation flow.

**Design rationale:** Constraints are enforcement predicates (WHERE clauses), not a data source. The PEP should never extract `owner_tenant_id` for INSERT from PDP constraints. Instead, the tenant for a new resource is always determined by the PEP — either from the request body (S05) or from `SecurityContext.subject_tenant_id` (S06) — and then checked by the PEP against the scope returned by the PDP.

---

#### S07: LIST, billing data, ignore barriers (barrier_mode: "ignore")

`GET /billing/usage?tenant_subtree=true&barrier_mode=ignore`

Billing collects usage across the tenant subtree, including self-managed tenants. The PDP must authorize this cross-barrier operation before issuing an `ignore` predicate.

**Tenant hierarchy:**
```text
T1 (parent)
├── T2 (self_managed=true)  ← barrier (ignored for billing)
│   └── T3
└── T4
```

**Request:**
```http
GET /billing/usage?tenant_subtree=true&barrier_mode=ignore
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.billing.usage.v1~" },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid",
      "barrier_mode": "ignore"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid",
            "barrier_mode": "ignore"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM billing_usage
WHERE owner_tenant_id IN (
  SELECT descendant_id FROM tenant_closure
  WHERE ancestor_id = 'T1-uuid'
  -- no barrier clause because barrier_mode = "ignore"
)
```

**Result:** Returns usage data from T1, T2, T3, and T4. Barriers are ignored for billing operations.

**tenant_closure data example:**

| ancestor_id | descendant_id | barrier |
|-------------|---------------|---------|
| T1-uuid | T1-uuid | 0 |
| T1-uuid | T2-uuid | 1 |
| T1-uuid | T3-uuid | 1 |
| T1-uuid | T4-uuid | 0 |
| T2-uuid | T2-uuid | 0 |
| T2-uuid | T3-uuid | 0 |

When querying from T1 with `barrier_mode=respect`, only rows where `barrier = 0` match → T1, T4.

**Key insight:** T2 → T2 and T2 → T3 have `barrier = 0` because the `barrier` column is defined over the interval **`(ancestor, descendant]`** — the ancestor endpoint is excluded (canonical definition in [TENANT_MODEL.md §Closure Table](./TENANT_MODEL.md#closure-table)). When T2 is the query root, its self_managed status doesn't block access to its own subtree.

---

### Without `tenant_closure`

PEP has no tenant_closure table → PDP returns explicit IDs or PEP prefetches attributes.

---

#### S08: LIST, tenant subtree, PEP without tenant_closure

`GET /tasks?tenant_subtree=true`

PEP doesn't have tenant_closure. PDP resolves the subtree and returns explicit tenant IDs.

**Request:**
```http
GET /tasks?tenant_subtree=true
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

PDP resolves the subtree internally and returns explicit IDs:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in",
            "property": "owner_tenant_id",
            "values": ["T1-uuid", "T2-uuid", "T3-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id IN ('T1-uuid', 'T2-uuid', 'T3-uuid')
```

**Trade-off:** PDP must know the tenant hierarchy and resolve it. Works well for small tenant counts; may not scale for thousands of tenants.

---

#### S09: GET, tenant subtree, PEP without tenant_closure

`GET /tasks/{id}?tenant_subtree=true`

PEP has no tenant_closure. It may prefetch the resource to choose a narrow tenant condition, then asks PDP with `require_constraints: true`. `resource.properties.owner_tenant_id` means "the target must belong to this tenant", exactly as for LIST. It does not turn a desired property into verified state for a boolean-only authorization path.

An allow response must contain the requested property equalities and policy restrictions. PEP always returns a scoped re-read, never the prefetched entity solely on `decision: true`. Explicit caller conditions must not be overwritten by prefetch; a conflicting owner/tenant condition yields 404 or no match in the scoped read.

**Request:**
```http
GET /tasks/task456-uuid?tenant_subtree=true
Authorization: Bearer <token>
```

**Step 1 — PEP reads the tenant needed for evaluation:**
```sql
SELECT owner_tenant_id FROM tasks WHERE id = 'task456-uuid'
```
Result: `owner_tenant_id = 'T2-uuid'`

**Step 2 — PEP → PDP Request (with target conditions, `require_constraints: true`):**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "read" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid",
    "properties": {
      "owner_tenant_id": "T2-uuid"
    }
  },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

PDP validates that the policy permits the requested T2 scope and returns its tenant condition:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      { "predicates": [
        { "op": "eq", "property": "owner_tenant_id", "value": "T2-uuid" }
      ] }
    ]
  }
}
```

**Step 3 — Enforce and return result:**

```sql
SELECT * FROM tasks
WHERE id = 'task456-uuid' AND owner_tenant_id = 'T2-uuid'
```

PDP may add further policy predicates; PEP applies all of them. A missing/empty constraints array is rejected. No resource in prefetch or scoped re-read gives 404; a policy denial follows the endpoint's denial mapping. If the resource moved after prefetch, the scoped read matches no row. For mutations, S10 applies the same conditions atomically in the write.

---

#### S10: UPDATE, tenant subtree, PEP without tenant_closure (prefetch)

`PUT /tasks/{id}?tenant_subtree=true`

As in S09, the PEP prefetches `owner_tenant_id` and requests a tenant equality. Applying the returned scope to the UPDATE checks the row at write time.

**Request:**
```http
PUT /tasks/task456-uuid?tenant_subtree=true
Authorization: Bearer <token>
Content-Type: application/json

{"status": "completed"}
```

**Step 1 — PEP prefetches:**
```sql
SELECT owner_tenant_id FROM tasks WHERE id = 'task456-uuid'
```
Result: `owner_tenant_id = 'T2-uuid'`

**Step 2 — PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "update" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid",
    "properties": {
      "owner_tenant_id": "T2-uuid"
    }
  },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T2-uuid"
          }
        ]
      }
    ]
  }
}
```

**Step 3 — SQL with constraint:**
```sql
UPDATE tasks
SET status = 'completed'
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T2-uuid'
```

**TOCTOU protection:** If another request changed `owner_tenant_id` between prefetch and UPDATE, the WHERE clause won't match → 0 rows affected → **404**. This prevents unauthorized modification even in a race condition.

---

#### S11: DELETE, tenant subtree, PEP without tenant_closure (prefetch)

`DELETE /tasks/{id}?tenant_subtree=true`

DELETE follows the same pattern as UPDATE (S10). PEP prefetches `owner_tenant_id`, gets `eq` constraint from PDP, and applies it in the DELETE's WHERE clause.

**SQL:**
```sql
DELETE FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T2-uuid'
```

TOCTOU protection is identical to S10: if `owner_tenant_id` changed between prefetch and DELETE, the WHERE clause won't match → 0 rows → **404**.

---

#### S12: CREATE, PEP without tenant_closure

In S05 and S06, the PEP obtains the proposed tenant from the request body or the authenticated context and checks the inserted value against the returned equality predicate. These inserts require no local `tenant_closure` lookup.

**Constraints are required:** CREATE sends conditions for the proposed resource with `require_constraints: true`, and PEP validates the actual inserted values against the returned scope.

---

#### S13: GET, context tenant only (no subtree)

`GET /tasks/{id}`

Simplest case — access limited to context tenant only, no subtree traversal. User can only access resources directly owned by their tenant.

**Request:**
```http
GET /tasks/task456-uuid
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "read" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
```

**Note:** No prefetch needed, no closure table required. PDP returns direct `eq` constraint based on context tenant. This pattern applies when the endpoint operates within a single-tenant context, regardless of whether the overall tenant model is hierarchical.

---

### Resource Groups

S14–S17 assume the task type is active in Types Registry, is permitted by the group’s membership schema, and has memberships recorded under the same canonical task type sent by the PEP. RG assigns its local dictionary key on first use. Native SQL qualifies membership by the exact canonical resource type through `resource_group_membership.gts_type_id` and RG's `gts_type.schema_id`. Native membership predicates require both tables; subtree predicates also require `resource_group_closure`. See [native group opt-in and table prerequisites](../../toolkit_unified_system/06_authn_authz_secure_orm.md#defining-resource-types).

> The policy in S14–S17 must validate group ownership before emitting group or ancestor IDs. The native SQL checks membership, resource type and resource tenant. The current TR plugin only appends group predicates for group selectors supplied in the request. It checks selector syntax and capabilities but does not look up the groups’ tenants or derive the caller’s group permissions.
>
> All group-based constraints also include a tenant predicate on the resource (typically `eq`/`in` on `owner_tenant_id`) in the same constraint, so tenant isolation at the resource level holds even when a supplied group ID belongs to another tenant.
>
> **Important — projection architecture:** `resource_group_membership` grows as `M_resources × N_groups_per_resource` and is expected to be 10×+ larger than hierarchy tables. Project it only when profiling confirms the two-request pattern is unacceptable (see [When to Project](#resource_group_membership--when-to-project)). `in_group`/`in_group_subtree` predicates require this table and are only executable when it is present in the PEP's database (RG gear, monolith with shared DB, or an explicit projection). S18–S19 assume a PDP that can check membership itself for a point operation or return explicit resource IDs for a LIST. Scenarios S14–S17 below are reference patterns (require membership table); S18–S19 are the standard domain service patterns.

---

#### S14: LIST, group membership, PEP has resource_group_membership (reference)

`GET /tasks`

User has access to specific projects (flat group membership, no hierarchy).

> **Reference pattern:** This scenario requires `resource_group_membership` in the PEP's database. The task PEP in this example opts in and has access to RG’s type dictionary and membership data in the same database. For the standard domain service pattern, see S19.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["group_membership"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Tenant constraint is always included — groups don't bypass tenant isolation:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in_group",
            "property": "id",
            "group_ids": ["ProjectA-uuid", "ProjectB-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id = 'T1-uuid'
  AND CAST(id AS TEXT) IN (
    SELECT resource_id FROM resource_group_membership
    WHERE gts_type_id IN (SELECT id FROM gts_type WHERE schema_id = 'gts.cf.core.tasks.task.v1~')
      AND group_id IN ('ProjectA-uuid', 'ProjectB-uuid')
  )
```

---

#### S15: LIST, group subtree, PEP has closure + membership (reference)

`GET /tasks`

User has access to a project folder and all its subfolders.

> **Reference pattern:** This scenario requires both `resource_group_closure` and `resource_group_membership` in the PEP's database. The task PEP in this example opts in and has access to RG’s type dictionary and membership data in the same database. For the standard domain service pattern, see S19.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["group_membership", "group_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Tenant constraint is always included:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in_group_subtree",
            "property": "id",
            "ancestor_ids": ["FolderA-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id = 'T1-uuid'
  AND CAST(id AS TEXT) IN (
    SELECT resource_id FROM resource_group_membership
    WHERE gts_type_id IN (SELECT id FROM gts_type WHERE schema_id = 'gts.cf.core.tasks.task.v1~')
      AND group_id IN (
        SELECT descendant_id FROM resource_group_closure
        WHERE ancestor_id = 'FolderA-uuid'
      )
  )
```

---

#### S16: UPDATE, group membership, PEP has resource_group_membership (reference)

`PUT /tasks/{id}`

User updates a task; PEP has resource_group_membership table. Similar to tenant-based S03, but filtering by group membership.

> **Reference pattern:** Requires `resource_group_membership` in the PEP's database (projection not recommended for domain services). For the standard domain service pattern for mutations, see S18.

**Request:**
```http
PUT /tasks/task456-uuid
Authorization: Bearer <token>
Content-Type: application/json

{"status": "completed"}
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "update" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["group_membership"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Tenant constraint is always included:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in_group",
            "property": "id",
            "group_ids": ["ProjectA-uuid", "ProjectB-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
UPDATE tasks
SET status = 'completed'
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
  AND CAST(id AS TEXT) IN (
    SELECT resource_id FROM resource_group_membership
    WHERE gts_type_id IN (SELECT id FROM gts_type WHERE schema_id = 'gts.cf.core.tasks.task.v1~')
      AND group_id IN ('ProjectA-uuid', 'ProjectB-uuid')
  )
```

**Result interpretation:**
- 1 row affected → success
- 0 rows affected → task doesn't exist or not in user's accessible groups → **404**

---

#### S17: UPDATE, group subtree, PEP has closure + membership (reference)

`PUT /tasks/{id}`

User updates a task; PEP has both resource_group_membership and resource_group_closure tables.

> **Reference pattern:** Requires both `resource_group_closure` and `resource_group_membership` in the PEP's database (membership projection not recommended for domain services). For the standard domain service pattern for mutations, see S18.

**Request:**
```http
PUT /tasks/task456-uuid
Authorization: Bearer <token>
Content-Type: application/json

{"status": "completed"}
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "update" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["group_membership", "group_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Tenant constraint is always included:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in_group_subtree",
            "property": "id",
            "ancestor_ids": ["FolderA-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
UPDATE tasks
SET status = 'completed'
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
  AND CAST(id AS TEXT) IN (
    SELECT resource_id FROM resource_group_membership
    WHERE gts_type_id IN (SELECT id FROM gts_type WHERE schema_id = 'gts.cf.core.tasks.task.v1~')
      AND group_id IN (
        SELECT descendant_id FROM resource_group_closure
        WHERE ancestor_id = 'FolderA-uuid'
      )
  )
```

---

#### S18: GET, group membership, domain service (no membership table)

`GET /tasks/{id}`

Standard domain service pattern for point operations. PEP doesn't have the `resource_group_membership` table (projection not recommended). PDP resolves group membership internally and returns a tenant constraint for defense in depth.

**Request:**
```http
GET /tasks/task456-uuid
Authorization: Bearer <token>
```

**Step 1 — PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "read" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP internally:**
1. Resolves resource's group membership (via PIP or own storage)
2. Checks if subject has access to any of those groups
3. Validates tenant access

**PDP → PEP Response:**

PDP returns tenant constraint as defense in depth (group check already done):

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          }
        ]
      }
    ]
  }
}
```

**Step 2 — SQL with constraint:**
```sql
SELECT * FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
```

**Result interpretation:**
- 1 row → return task
- 0 rows → **404 Not Found**

The group decision uses membership at evaluation time. The subsequent SQL rechecks the resource ID and tenant only. If policy requires group revocation to take effect at query or mutation time, use a membership check in the statement (as in S14–S17) with a suitably current membership table. For LIST with pre-resolved IDs, see S19.

---

#### S19: LIST, group-based filtering, domain service (no group tables)

`GET /tasks`

Standard domain service pattern for LIST operations with group-based access control. PEP has no `resource_group_membership` (projection not recommended) and no `resource_group_closure`. PDP resolves group memberships internally and returns explicit resource IDs.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**Note:** PEP declares no group capabilities — `resource_group_membership` projection is not recommended for domain services. PDP must resolve group memberships internally and degrade to explicit IDs.

**PDP → PEP Response:**

PDP knows user has access to FolderA and its subfolders. PDP resolves the hierarchy (via closure) and group memberships (via membership) internally, then returns explicit resource IDs. Tenant constraint is always included:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in",
            "property": "id",
            "values": ["task1-uuid", "task2-uuid", "task5-uuid", "task7-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id = 'T1-uuid'
  AND id IN ('task1-uuid', 'task2-uuid', 'task5-uuid', 'task7-uuid')
```

**Trade-off:** PDP must resolve group hierarchy, membership, and map to resource IDs internally. Works well for moderate result sets; may not scale for groups containing thousands of resources. For point operations (GET/UPDATE/DELETE by ID), prefer S18 pattern.

---

### Advanced Patterns

---

#### S20: LIST, tenant subtree and group membership (AND), domain service

`GET /tasks?tenant_subtree=true`

User has access to tasks in their tenant subtree AND in specific projects. Both conditions must be satisfied. Domain service has `tenant_closure` projection but no `resource_group_membership` — PDP degrades group constraint to explicit resource IDs.

**Request:**
```http
GET /tasks?tenant_subtree=true
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Single constraint with multiple predicates (AND semantics). Tenant subtree uses `in_tenant_subtree` (PEP has closure), group constraint is degraded to explicit IDs:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid"
          },
          {
            "op": "in",
            "property": "id",
            "values": ["task1-uuid", "task3-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id IN (
    SELECT descendant_id FROM tenant_closure
    WHERE ancestor_id = 'T1-uuid'
      AND barrier = 0  -- barrier_mode defaults to "respect"
  )
  AND id IN ('task1-uuid', 'task3-uuid')
```

---

#### S21: LIST, tenant subtree and group subtree, domain service

`GET /tasks?tenant_subtree=true`

User has access to tasks that are owned by tenants in their subtree AND belong to a folder or any of its subfolders. Domain service has `tenant_closure` but no group tables — PDP resolves group hierarchy and memberships internally.

**Use case:** Manager can see tasks from their department (tenant subtree) that are in the "Q1 Projects" folder or any nested subfolder.

**Request:**
```http
GET /tasks?tenant_subtree=true
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "subtree",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Single constraint with two predicates (AND semantics). Tenant subtree uses `in_tenant_subtree` (PEP has closure); group constraint is degraded to explicit resource IDs (PDP resolved hierarchy + membership internally):

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "in_tenant_subtree",
            "property": "owner_tenant_id",
            "root_tenant_id": "T1-uuid"
          },
          {
            "op": "in",
            "property": "id",
            "values": ["task1-uuid", "task2-uuid", "task5-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id IN (
    SELECT descendant_id FROM tenant_closure
    WHERE ancestor_id = 'T1-uuid'
      AND barrier = 0
  )
  AND id IN ('task1-uuid', 'task2-uuid', 'task5-uuid')
```

**Projection tables used:**
- `tenant_closure` — resolves tenant subtree (T1 and all descendants)

**Note:** PDP resolves group hierarchy (via closure) and group membership internally. The domain service only receives degraded `in` predicates with explicit resource IDs. For an opted-in PEP with native group predicates, see S15.

---

#### S22: LIST, multiple access paths (OR)

`GET /tasks`

User has multiple ways to access tasks: (1) via project membership, (2) via explicitly shared tasks.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**

Multiple constraints (OR semantics). Tenant constraint is included in each path. PDP resolves group memberships internally and returns explicit resource IDs:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in",
            "property": "id",
            "values": ["task1-uuid", "task2-uuid", "task3-uuid"]
          }
        ]
      },
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "in",
            "property": "id",
            "values": ["taskshared1-uuid", "taskshared2-uuid"]
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE (
    owner_tenant_id = 'T1-uuid'
    AND id IN ('task1-uuid', 'task2-uuid', 'task3-uuid')
  )
  OR (
    owner_tenant_id = 'T1-uuid'
    AND id IN ('taskshared1-uuid', 'taskshared2-uuid')
  )
```

---

#### S23: Access denied

`GET /tasks`

User doesn't have permission to access the requested resources.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "tenant_context": {
      "mode": "root_only",
      "root_id": "T1-uuid"
    },
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": ["tenant_hierarchy"],
    "supported_properties": ["owner_tenant_id", "id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": false,
  "context": {
    "deny_reason": {
      "error_code": "gts.cf.core.errors.err.v1~x.authz.errors.insufficient_permissions.v1",
      "details": "Subject 'user123-uuid' lacks 'list' permission on 'gts.cf.core.tasks.task.v1~' in tenant 'T1-uuid'"
    }
  }
}
```

**PEP Action:**
- No SQL query is executed
- Use `error_code` for programmatic handling (e.g., metrics, error categorization)
- Log `deny_reason` for audit/debugging (includes `error_code` and `details`)
- Return **403 Forbidden** to client without exposing `details`

**Fail-closed principle:** On `decision: false`, the PEP stops before the protected read or write. For a flow that prefetched attributes, the PEP must not return that data.

The current SDK accepts denial with or without `deny_reason`. The TR plugin omits it. Denial prevents resource access in either case.

---

### Subject Owner-Based Access

S24–S32 assume a PDP that supports owner-based policies. The bundled static and TR plugins evaluate tenant scope and ignore `owner_id` by design.

PEP supports `owner_id` as a standard resource property for per-subject ownership filtering. These scenarios demonstrate how `owner_id` constraints restrict access to resources owned by a specific user.

**No projection tables** are needed — `owner_id` uses simple `eq` predicates compiled directly to SQL.

**No prefetch** is needed for owner selection. Under an owner-only policy, PDP can return `eq(owner_id, subject.id)` using the authenticated identity. For an explicitly selected owner, it intersects `resource.properties.owner_id` with policy; an unfiltered request under tenant-wide policy needs no owner predicate. This differs from "without tenant_closure" point-operation scenarios (S09–S11), where PEP prefetches `owner_tenant_id` to tell PDP which specific tenant to validate.

**`tenant_context` is omitted in S24–S28.** Those examples assume PDP policies resolve the context to the subject's home tenant (see [DESIGN.md — tenant_context note](./DESIGN.md#request--response-example)). For cross-tenant access, supply the intended tenant context explicitly. S29–S32 set T1 as the root with `mode: "root_only"`. PDP still returns a tenant predicate to ensure tenant isolation at the SQL level.

---

#### S24: LIST, no owner filter, owner-only policy

`GET /tasks`

User requests tasks without selecting an owner. The policy permits only their own tasks, so PDP restricts access to resources where `owner_id` matches the subject.

**Use case:** List all tasks available to the caller under an owner-only policy. Absence of `resource.properties.owner_id` does not request or grant unrestricted access to other owners.

**Request:**
```http
GET /tasks
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "list" },
  "resource": { "type": "gts.cf.core.tasks.task.v1~" },
  "context": {
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id", "owner_id"]
  }
}
```

**PDP → PEP Response:**

Single constraint with two predicates (AND semantics) — tenant isolation (defense-in-depth) plus owner restriction:

```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "eq",
            "property": "owner_id",
            "value": "user123-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE owner_tenant_id = 'T1-uuid'
  AND owner_id = 'user123-uuid'
```

---

#### S25: GET, owner-only access

`GET /tasks/{id}`

User requests a specific task; PDP constrains access to resources owned by the subject.

**Use case:** View task details — accessible only if the user owns it.

**Request:**
```http
GET /tasks/task456-uuid
Authorization: Bearer <token>
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "read" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id", "owner_id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "eq",
            "property": "owner_id",
            "value": "user123-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
SELECT * FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
  AND owner_id = 'user123-uuid'
```

**Result interpretation:**
- 1 row → return task
- 0 rows → **404 Not Found** (task doesn't exist, wrong tenant, or user doesn't own it)

---

#### S26: UPDATE, owner-only mutation

`PUT /tasks/{id}`

User updates a task; PDP constrains the mutation to resources owned by the subject. The `owner_id` constraint in the WHERE clause provides TOCTOU protection — if ownership changed between check and execution, the update atomically fails.

**Use case:** User can only edit their own tasks.

**Request:**
```http
PUT /tasks/task456-uuid
Authorization: Bearer <token>
Content-Type: application/json

{"status": "done"}
```

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "update" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "id": "task456-uuid"
  },
  "context": {
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id", "owner_id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "eq",
            "property": "owner_id",
            "value": "user123-uuid"
          }
        ]
      }
    ]
  }
}
```

**SQL:**
```sql
UPDATE tasks
SET status = 'done'
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
  AND owner_id = 'user123-uuid'
```

**Result interpretation:**
- 1 row affected → success
- 0 rows affected → **404 Not Found** (task doesn't exist, wrong tenant, or user doesn't own it)

---

#### S27: DELETE, owner-only mutation

`DELETE /tasks/{id}`

DELETE follows the same pattern as UPDATE (S26). PDP returns `eq(owner_id)` + `eq(owner_tenant_id)` constraints, PEP applies them in the DELETE's WHERE clause.

**SQL:**
```sql
DELETE FROM tasks
WHERE id = 'task456-uuid'
  AND owner_tenant_id = 'T1-uuid'
  AND owner_id = 'user123-uuid'
```

**Result interpretation:**
- 1 row affected → success
- 0 rows affected → **404 Not Found** (task doesn't exist, wrong tenant, or user doesn't own it)

TOCTOU protection is identical to S26: if `owner_id` or `owner_tenant_id` changed between check and DELETE, the WHERE clause won't match → 0 rows → **404**.

---

#### S28: CREATE, owner-only

`POST /tasks`

User creates a new task. PEP sets `owner_id` from `SecurityContext.subject_id` — the subject owns the resource they create. PDP validates both `owner_tenant_id` and `owner_id` via constraints, preventing the caller from creating resources assigned to a different user.

**Use case:** User creates a task assigned to themselves.

**Request:**
```http
POST /tasks
Authorization: Bearer <token>
Content-Type: application/json

{"title": "New Task"}
```

**PEP resolves owner from SecurityContext:**

PEP reads `subject_id` (user123-uuid) and `subject_tenant_id` (T1-uuid) from `SecurityContext`. These become `owner_id` and `owner_tenant_id` for the new resource — same pattern as S06 for tenant context.

**PEP → PDP Request:**
```json
{
  "subject": {
    "type": "gts.cf.core.security.subject_user.v1~",
    "id": "user123-uuid",
    "properties": { "tenant_id": "T1-uuid" }
  },
  "action": { "name": "create" },
  "resource": {
    "type": "gts.cf.core.tasks.task.v1~",
    "properties": {
      "owner_tenant_id": "T1-uuid",
      "owner_id": "user123-uuid"
    }
  },
  "context": {
    "token_scopes": ["*"],
    "require_constraints": true,
    "capabilities": [],
    "supported_properties": ["owner_tenant_id", "id", "owner_id"]
  }
}
```

**PDP → PEP Response:**
```json
{
  "decision": true,
  "context": {
    "constraints": [
      {
        "predicates": [
          {
            "op": "eq",
            "property": "owner_tenant_id",
            "value": "T1-uuid"
          },
          {
            "op": "eq",
            "property": "owner_id",
            "value": "user123-uuid"
          }
        ]
      }
    ]
  }
}
```

**PEP compiles constraints**, then validates the INSERT against them:

**SQL:**
```sql
INSERT INTO tasks (id, owner_tenant_id, owner_id, title, status)
VALUES ('tasknew-uuid', 'T1-uuid', 'user123-uuid', 'New Task', 'pending')
```

**Note:** PDP returns constraints for CREATE using the same flow as other operations. PEP validates that the INSERT's `owner_tenant_id` and `owner_id` match the constraints. This prevents the caller from creating resources in unauthorized tenants or assigned to other users.

---

#### S29: LIST, explicitly selected own resources

Alice calls `GET /tasks/my` in T1. The PEP sets `subject.id` from her credentials and requests `resource.properties.owner_id = Alice`. Even with tenant-wide list permission, the result is limited to Alice’s tasks in T1.

#### S30: LIST, another owner selected

Alice calls `GET /tasks?owner_id=bob-uuid`. The PEP validates the owner UUID, takes Alice’s identity and token scopes from her authenticated context, and sends:

```json
{
  "subject": {"id": "alice-uuid", "properties": {"tenant_id": "T1-uuid"}},
  "action": {"name": "list"},
  "resource": {"type": "gts.cf.core.tasks.task.v1~", "properties": {"owner_id": "bob-uuid"}},
  "context": {
    "tenant_context": {"root_id": "T1-uuid", "mode": "root_only"},
    "token_scopes": ["*"], "require_constraints": true,
    "capabilities": [], "supported_properties": ["owner_tenant_id", "owner_id", "id"]
  }
}
```

Under a tenant-wide policy the PDP can permit this selection:

```json
{"decision": true, "context": {"constraints": [{"predicates": [
  {"op": "eq", "property": "owner_tenant_id", "value": "T1-uuid"},
  {"op": "eq", "property": "owner_id", "value": "bob-uuid"}
]}]}}
```

After validating the response, the PEP applies the scope to the query:

```sql
SELECT * FROM tasks WHERE owner_tenant_id = 'T1-uuid' AND owner_id = 'bob-uuid'
```

Every alternative branch must retain the requested owner equality and its own policy restrictions. An own-only policy denies Alice’s request for Bob (403). A permitted query with no matching tasks returns an empty list. If an allow response omits the requested equality in any branch, the PEP rejects the response before querying.

#### S31: LIST, no owner filter, tenant-wide policy

With `GET /tasks` and tenant-wide permission, Alice can see all tasks in T1, including ownerless tasks. Under S24’s own-only policy the same request returns only her tasks. Omitted, Alice, and Bob are distinct owner selections for [cache lookup](./DESIGN.md#authorization-decision-caching). An explicitly null or malformed owner is invalid input (400).

#### S32: Owner conditions across resource CRUD

Alice selects Bob’s task in T1. The PEP requests constraints for each action and verifies the requested equality in every allowed branch.

| Operation | Enforcement |
|---|---|
| GET | Read by ID with the full scope. Return 404 if the task no longer matches, even after a successful prefetch. |
| UPDATE / DELETE | Include the ID and full scope in the write predicate. Zero matching rows gives 404. |
| CREATE | Derive the tenant and owner conditions from the proposed task. Materialize the insert values and verify that they satisfy every predicate in at least one branch. |

Updating a title under `owner_id = Bob` checks the current owner. Reassigning the task to Carol requires authorization for both source and destination and an atomic transition. Reject reassignment until the endpoint supports that operation.

---

## TOCTOU Analysis

[Time-of-check to time-of-use (TOCTOU)](https://en.wikipedia.org/wiki/Time-of-check_to_time-of-use) is a class of race condition where a security check is performed at one point, but the protected action occurs later when conditions may have changed.

### When TOCTOU Matters

A scoped statement checks row conditions against its database snapshot. A decision based on a separate prefetch, remote group lookup, or replicated projection sees state as of that lookup or projection. Rechecking local row conditions protects reads as well as writes when those conditions change.

| Operation | TOCTOU Concern | Why |
|-----------|----------------|-----|
| GET | Yes after prefetch | Return the scoped read so a change of owner or tenant is checked at read time |
| LIST | Yes for external inputs | A pre-resolved ID list captures membership at evaluation time |
| UPDATE | ✅ Yes | Must ensure authorization at mutation time |
| DELETE | ✅ Yes | Must ensure authorization at mutation time |
| CREATE | Depends on the policy | Validate the actual inserted values. A check on mutable related data may also require an atomic database constraint |

### How Each Scenario Handles TOCTOU

**Tenant-based scenarios:**

| Scenario | Operation | Closure | Constraint | TOCTOU Protection |
|----------|-----------|---------|------------|-------------------|
| S01-S04, S07 | LIST/GET/UPDATE/DELETE | ✅ | `in_tenant_subtree` | ✅ Atomic SQL check |
| S08 | LIST | ❌ | `in` (explicit tenant IDs) | SQL enforces the tenant set resolved at evaluation time |
| S09 | GET | ❌ | `eq` (prefetched) | Scoped read |
| S10, S11 | UPDATE/DELETE | ❌ | `eq` (prefetched) | ✅ Atomic SQL check |
| S05, S06, S12 | CREATE | N/A | `eq` (from PDP) | Validate the tenant of the row being inserted |

**Resource group scenarios (reference — require membership table):**

| Scenario | Operation | Constraint | TOCTOU Protection |
|----------|-----------|------------|-------------------|
| S14, S15 | LIST | `in_group` / `in_group_subtree` | ✅ Atomic SQL check |
| S16, S17 | UPDATE | `in_group` / `in_group_subtree` | ✅ Atomic SQL check |

**Resource group scenarios (domain services — standard, no membership table):**

| Scenario | Operation | Constraint | TOCTOU Protection |
|----------|-----------|------------|-------------------|
| S18 | GET | `eq` (tenant, PDP resolves group internally) | SQL rechecks tenant. Membership comes from the PDP snapshot |
| S19 | LIST | `in` (explicit resource IDs from PDP) | SQL enforces IDs from the PDP snapshot |
| S20, S21 | LIST | `in_tenant_subtree` + `in` (explicit IDs) | SQL checks tenant closure at read time. Resource IDs reflect membership at PDP evaluation time |

**Subject owner-based scenarios:**

| Scenario | Operation | Constraint | TOCTOU Protection |
|----------|-----------|------------|-------------------|
| S24 | LIST | `eq` (owner) | Scoped read |
| S25 | GET | `eq` (owner) | Scoped read |
| S26 | UPDATE | `eq` (owner) | ✅ Atomic SQL check |
| S27 | DELETE | `eq` (owner) | ✅ Atomic SQL check |
| S28 | CREATE | `eq` (tenant and owner) | Validate both values on the row being inserted |
| S29–S31 | LIST | `eq` (tenant and, when required, owner); each branch retains its policy restrictions | Scoped read |
| S32 | GET / UPDATE / DELETE / CREATE | `eq` (tenant + requested owner) | Atomic WHERE for UPDATE/DELETE; inserted values validated for CREATE |

### Key Insight: Prefetch + Constraint for Mutations

Without closure tables, mutations (UPDATE/DELETE) use a two-step pattern:

1. **Prefetch:** PEP reads `owner_tenant_id = 'T2-uuid'` from database
2. **PDP check:** PDP validates T2 is accessible, returns `eq: owner_tenant_id = 'T2-uuid'`
3. **SQL execution:** `UPDATE tasks SET ... WHERE id = 'X' AND owner_tenant_id = 'T2-uuid'`
4. **If tenant changed:** WHERE clause won't match → 0 rows affected → 404

An UPDATE with this guarantee must include the full scope in the write statement. In SecureORM, `SecureConn::update_many(scope)` applies the scope to the UPDATE. The single-row `secure_update_with_scope` helper checks the scope in a preceding SELECT and updates by primary key.

The constraint acts as a [compare-and-swap](https://en.wikipedia.org/wiki/Compare-and-swap) mechanism — if the value changed between check and use, the operation atomically fails.

**For reads (S09):** PEP may derive conditions from prefetch, requests constraints, and always returns a scoped re-read. A boolean permit alone never authorizes returning the prefetched data.

---

## tr-authz-plugin Decision Matrix

The **`tr-authz-plugin`** implements tenant-based access enforcement backed by `PlatformTenantResolverApi`. It does not depend on `resource-group-sdk` directly — all hierarchy queries go through the Tenant Resolver.

The matrix describes tenant scoping. The TR plugin does not evaluate `owner_id`, token scopes, or action-specific permissions for S29–S32. For a LIST such as S30 it can return a tenant-only permit despite the requested owner. A PEP handling S30 must reject a tenant-only permit because it omits the requested owner equality.

The table summarizes the eight tenant checks in [the plugin](../../../gears/system/authz-resolver/plugins/tr-authz-plugin/src/domain/service.rs). The plugin emits `in` for both singletons and sets of tenants. A singleton `in` does not satisfy the target contract for an explicitly requested equality. The plugin also retains a legacy decision-only CREATE path. For R6 and R8, a successful subtree lookup includes the root even when no descendants match.

Example hierarchy used throughout:

```
r (root)
└── t1 (partner)
    └── t2 (partner)
        ├── t3 (customer)
        └── t4 (customer)
```

### Inputs

The algorithm branches on three orthogonal axes derived from `EvaluationRequest`:

| Axis | Value | Source |
|------|-------|--------|
| **Kind of request** | single-resource / list or CREATE | `resource.id` is present / absent |
| **Explicit target tenant** | specified / absent | `context.tenant_context.root_id` |
| **Scope mode** | `root_only` / `subtree` (default) | `context.tenant_context.mode` |

Additional required values:
- `subject.properties.tenant_id` — the acting subject’s tenant (must parse as a non-nil UUID)
- `resource.properties.owner_tenant_id` — required for single-resource rules (R1–R4) when `resource.id` is present; deny if missing
- `is_parent(ancestor, descendant)` — TR-backed helper returning `true` if `descendant` is `ancestor` or any descendant of `ancestor` in the tenant tree

### Decision Table

| Rule | `resource.id` | `root_id` | `mode` | Access check | Returned predicate |
|------|---------------|-----------|--------|--------------|--------------------|
| R1 | present | specified | `root_only` | `owner_tenant_id == root_id` ∧ `is_parent(subject.tenant_id, root_id)` | `IN([owner_tenant_id])` |
| R2 | present | specified | `subtree` | `is_parent(root_id, owner_tenant_id)` ∧ `is_parent(subject.tenant_id, root_id)` | `IN([owner_tenant_id])` |
| R3 | present | absent | `root_only` | `owner_tenant_id == subject.tenant_id` | `IN([owner_tenant_id])` |
| R4 | present | absent | `subtree` | `is_parent(subject.tenant_id, owner_tenant_id)` | `IN([owner_tenant_id])` |
| R5 | absent | specified | `root_only` | `is_parent(subject.tenant_id, root_id)` | `IN([root_id])` |
| R6 | absent | specified | `subtree` | `is_parent(subject.tenant_id, root_id)` | `IN(root_id + filtered descendants)` |
| R7 | absent | absent | `root_only` | always allowed (subject scope) | `IN([subject.tenant_id])` |
| R8 | absent | absent | `subtree` | successful subtree lookup for the subject tenant | `IN(subject.tenant_id + filtered descendants)` |

`is_parent(a, b)` accepts equality and otherwise asks TR whether `b` is reachable from `a` under the request’s barrier mode. Failed checks and TR errors deny access. The plugin rejects unknown tenant status strings before selecting a rule. Recognized status filters apply to descendants in R6/R8. They do not filter the root or affect R1–R5/R7.

The table shows the tenant predicate. R5/R7 select one tenant. R6/R8 include the root and descendants returned under the requested barrier and status filters. On a permit, the plugin can also append group predicates on `id` when the request supplies group selectors.

### R1 — Single-resource, explicit target tenant, root_only

**Use case:** Partner's admin reads one task that belongs to its customer, scoped strictly to that customer (no subtree).

```http
GET /tasks/028bedcd-6f7f-4158-89c1-acbb60caddff?tenant=t2&tenant_mode=root_only
Subject tenant: t1
```

**Check:** `resource.owner_tenant_id == t2` AND `is_parent(t1, t2)` — i.e., the subject's tenant must be an ancestor of the declared target tenant, and the resource must actually belong to that target.

**Predicate:** `IN(owner_tenant_id, [t2])`

### R2 — Single-resource, explicit target tenant, subtree (default)

**Use case:** Partner's admin reads one task from somewhere in its customer's subtree.

```http
GET /tasks/028bedcd-6f7f-4158-89c1-acbb60caddff?tenant=t2
Subject tenant: t1
```

**Check:** `is_parent(t2, resource.owner_tenant_id)` AND `is_parent(t1, t2)` — the resource must lie within the target's subtree, and the subject must be an ancestor of the target.

**Predicate:** `IN(owner_tenant_id, [resource.owner_tenant_id])` (constraint is still pinned to the concrete resource tenant to make the SQL deterministic)

### R3 — Single-resource, no target tenant, root_only

**Use case:** A customer-level user reads their own task without crossing subtree boundaries.

```http
GET /tasks/028bedcd-6f7f-4158-89c1-acbb60caddff?tenant_mode=root_only
Subject tenant: t3
```

**Check:** `resource.owner_tenant_id == subject.tenant_id`.

**Predicate:** `IN(owner_tenant_id, [subject.tenant_id])`

### R4 — Single-resource, no target tenant, subtree (default)

**Use case:** Partner admin reads one task anywhere in its own subtree.

```http
GET /tasks/028bedcd-6f7f-4158-89c1-acbb60caddff
Subject tenant: t1
```

**Check:** `is_parent(subject.tenant_id, resource.owner_tenant_id)`.

**Predicate:** `IN(owner_tenant_id, [resource.owner_tenant_id])`

### R5 — List, explicit target tenant, root_only

**Use case:** Partner admin lists tasks that belong *strictly* to its customer tenant (no sub-partners, no sub-customers).

```http
GET /tasks?tenant=t2&tenant_mode=root_only
Subject tenant: t1
```

**Check:** `is_parent(t1, t2)`.

**Predicate:** `IN(owner_tenant_id, [t2])` — one tenant only.

### R6 — List, explicit target tenant, subtree (default)

**Use case:** Partner admin lists everything in its customer's subtree.

```http
GET /tasks?tenant=t2
Subject tenant: t1
```

**Check:** `is_parent(t1, t2)`.

**Action:** resolve `get_descendants(t2)` via TR with the requested barrier mode and status filter.

**Predicate:** `IN(owner_tenant_id, [t2, ...filtered descendants])`

### R7 — List, no target tenant, root_only

**Use case:** Customer-level user lists tasks in their own tenant, including tasks owned by other users. This tenant-only rule does not enforce per-user ownership.

```http
GET /tasks?tenant_mode=root_only
Subject tenant: t3
```

**Check:** none beyond identity (the subject is always allowed to list within their own tenant).

**Predicate:** `IN(owner_tenant_id, [subject.tenant_id])`

### R8 — List, no target tenant, subtree (default)

**Use case:** Partner admin lists tasks across their whole subtree.

```http
GET /tasks
Subject tenant: t1
```

**Check:** resolve `get_descendants(subject.tenant_id)` via TR. A lookup error denies the request.

**Predicate:** `IN(owner_tenant_id, [subject.tenant_id, ...filtered descendants])`

### Required Helpers

The matrix relies on two core capabilities provided by `tr-authz-plugin`:

1. **`is_parent(ancestor, descendant)`** — reflexive ancestor check, implemented in `tr-authz-plugin` as `Service::is_in_subtree` on top of `PlatformTenantResolverApi::is_ancestor` (with the reflexive `anchor == candidate` short-circuit returning `true`).
2. **Reading `context.tenant_context.mode`** — `root_only` / `subtree` selection used to route R1–R8 branches; surfaced through `authz-resolver-sdk::TenantMode` on `TenantContext`.

Test all 8 rules and fail-closed paths (missing subject tenant, `is_parent` returns false, TR error). If the resolved descendants set is empty, R6/R8 deny (fail-closed) rather than return an empty constraint.

---

## References

- [DESIGN.md](./DESIGN.md) — Core authorization design
- [TENANT_MODEL.md](./TENANT_MODEL.md) — Tenant topology, barriers, closure tables
- [RESOURCE_GROUP_MODEL.md](./RESOURCE_GROUP_MODEL.md) — Resource group topology, membership, hierarchy
- [TOCTOU - Wikipedia](https://en.wikipedia.org/wiki/Time-of-check_to_time-of-use)
- [Race Conditions - PortSwigger](https://portswigger.net/web-security/race-conditions)
- [AWS Multi-tenant Authorization](https://docs.aws.amazon.com/prescriptive-guidance/latest/saas-multitenant-api-access-authorization/introduction.html)
