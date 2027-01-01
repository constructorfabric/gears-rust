# Security in Gears

Gears take a **defense-in-depth** approach to security and provide application-layer controls that can support a **zero-trust architecture**: request authentication, identity-aware policy enforcement, scoped database access, workload authentication, and protected egress. These controls do not by themselves make a deployment a complete ZTA; several controls require explicit adoption by each gear or enforcement by the deployment platform. See [Section 15, Zero-Trust Architecture Support (NIST SP 800-207 / SP 800-207A)](#15-zero-trust-architecture-support-nist-sp-800-207--sp-800-207a) for implemented controls and current gaps. This document summarizes the security measures in place across the project.

---

## Table of Contents

- [Security in Gears](#security-in-gears)
  - [Table of Contents](#table-of-contents)
  - [1. Rust Language Safety](#1-rust-language-safety)
  - [2. Compile-Time Tenant Scoping (Secure ORM)](#2-compile-time-tenant-scoping-secure-orm)
  - [3. Authentication \& Authorization Architecture](#3-authentication--authorization-architecture)
    - [SecurityContext](#securitycontext)
    - [AuthN Resolver](#authn-resolver)
    - [AuthZ Resolver (PDP) — AuthZEN with Constraint Extensions](#authz-resolver-pdp--authzen-with-constraint-extensions)
    - [Multi-Tenancy — Tenant Resolver](#multi-tenancy--tenant-resolver)
    - [Resource Groups](#resource-groups)
    - [GTS-Based Attribute Access Control (ABAC)](#gts-based-attribute-access-control-abac)
  - [4. Credentials Storage Architecture](#4-credentials-storage-architecture)
    - [Secret Material Handling](#secret-material-handling)
    - [Secrets and Personal Data in Gear Code](#secrets-and-personal-data-in-gear-code)
    - [Scoping Model](#scoping-model)
    - [Plugin Isolation](#plugin-isolation)
    - [Planned Encryption at Rest](#planned-encryption-at-rest)
  - [5. Outbound API Gateway (OAGW)](#5-outbound-api-gateway-oagw)
    - [Authorization (Platform PEP)](#authorization-platform-pep)
    - [Credential Isolation](#credential-isolation)
    - [Auth Plugins](#auth-plugins)
    - [Request Hardening](#request-hardening)
  - [6. Compile-Time Linting — Clippy](#6-compile-time-linting--clippy)
  - [7. Compile-Time Linting — Custom Architecture Lints](#7-compile-time-linting--custom-architecture-lints)
  - [8. Dependency Security — cargo-deny](#8-dependency-security--cargo-deny)
  - [9. Cryptographic Stack \& FIPS-140-3](#9-cryptographic-stack--fips-140-3)
    - [Default (non-FIPS) cryptographic stack](#default-non-fips-cryptographic-stack)
    - [FIPS-140-3 build (`--features fips`)](#fips-140-3-build---features-fips)
    - [Algorithm scope on the wire](#algorithm-scope-on-the-wire)
    - [Build-time dependency-graph policy](#build-time-dependency-graph-policy)
    - [Runtime Operational Environment validation](#runtime-operational-environment-validation)
    - [Runtime failure modes](#runtime-failure-modes)
    - [TLS configuration knobs](#tls-configuration-knobs)
    - [Non-cryptographic `sha2` and `rand` usage](#non-cryptographic-sha2-and-rand-usage)
    - [File-storage content hashing is out of FIPS scope](#file-storage-content-hashing-is-out-of-fips-scope)
    - [Approved-only deployment checklist](#approved-only-deployment-checklist)
    - [Enabling OS FIPS mode (Windows)](#enabling-os-fips-mode-windows)
    - [How to verify a build is FIPS-conformant](#how-to-verify-a-build-is-fips-conformant)
    - [What this does NOT claim](#what-this-does-not-claim)
    - [Deep references](#deep-references)
  - [10. Continuous Fuzzing](#10-continuous-fuzzing)
  - [11. Security Scanners in CI](#11-security-scanners-in-ci)
  - [12. PR Review Bots](#12-pr-review-bots)
  - [13. Specification Templates \& SDLC](#13-specification-templates--sdlc)
    - [Security reports](#security-reports)
  - [14. Repository Scaffolding — Gears CLI](#14-repository-scaffolding--gears-cli)
  - [15. Zero-Trust Architecture Support (NIST SP 800-207 / SP 800-207A)](#15-zero-trust-architecture-support-nist-sp-800-207--sp-800-207a)
    - [Can Gears Be Used to Build a ZTA-Aligned Service?](#can-gears-be-used-to-build-a-zta-aligned-service)
    - [Framework, ISV, and Deployment Responsibilities](#framework-isv-and-deployment-responsibilities)
    - [Coverage of the SP 800-207 Tenets](#coverage-of-the-sp-800-207-tenets)
    - [Requirements for a ZTA-Aligned Gears Service](#requirements-for-a-zta-aligned-gears-service)
    - [What Is Not Automatic](#what-is-not-automatic)
  - [16. Opportunities for Improvement](#16-opportunities-for-improvement)

---

## 1. Rust Language Safety

Rust eliminates entire categories of vulnerabilities at compile time:

| Vulnerability Class | How Rust Prevents It |
|---|---|
| Null pointer dereference | No null — `Option<T>` forces explicit handling |
| Use-after-free / double-free | Ownership system with borrow checker |
| Data races | `Send`/`Sync` traits enforced at compile time |
| Buffer overflows | Bounds-checked indexing; slices carry length |
| Uninitialized memory | All variables must be initialized before use |
| Integer overflow | Checked in debug builds; explicit wrapping/saturating in release |

Additional Rust-specific project practices:
- **`#[deny(warnings)]`** — all compiler warnings are treated as errors in CI (`RUSTFLAGS="-D warnings"`)
- **`#[deny(clippy::unwrap_used)]` / `#[deny(clippy::expect_used)]`** — panicking on `None`/`Err` is forbidden in production code
- **No `unsafe` without justification** — Clippy pedantic rules surface unnecessary `unsafe` usage

## 2. Compile-Time Tenant Scoping (Secure ORM)

> Source: [`libs/toolkit-db-macros`](../../libs/toolkit-db-macros/) · [`guidelines/SECURITY.md`](../../guidelines/SECURITY.md) · [`docs/toolkit_unified_system/06_authn_authz_secure_orm.md`](../toolkit_unified_system/06_authn_authz_secure_orm.md)

Gears provide a **compile-time enforced secure query path** over SeaORM. For each entity that participates in row-level security, the `#[derive(Scopable)]` macro requires explicit declarations for its supported scoping dimensions:

```rust
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "users")]
#[secure(
    tenant_col = "tenant_id",
    resource_col = "id",
    no_owner,
    no_type
)]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub email: String,
}
```

**Key compile-time guarantees:**

- **Explicit dimensions for scopable entities** — every `Scopable` entity must declare each of the four dimensions (`tenant`, `resource`, `owner`, `type`) as either a concrete column or an explicit `no_*` opt-out. Missing declarations cause a compile error.
- **Guarded application query path** — `clippy.toml` configures `disallowed-methods` to block common direct SeaORM execution methods in linted code. `SecureConn` keeps its raw connection private, and application queries are expected to use `SecureSelect`/`SecureUpdateMany`/`SecureDeleteMany`. This does not prove that every entity or system/background workflow is tenant-scoped; broad or manually constructed scopes require review.
- **Deny-by-default** — a deny-all `AccessScope` (no constraints and not explicitly unconstrained) compiles to a `WHERE false` predicate, denying all rows. `AccessScope::allow_all()` is a separate, explicit broad grant that requires review.
- **Immutable tenant ownership** — secure update paths reject attempts to change `tenant_id`; `secure_insert` separately validates the inserted tenant against the supplied scope.
- **No SQL injection** — all queries use SeaORM's parameterized query builder.

## 3. Authentication & Authorization Architecture

> Source: [`docs/arch/authorization/`](../arch/authorization/) · [`gears/system/authn-resolver/`](../../gears/system/authn-resolver/) · [`gears/system/authz-resolver/`](../../gears/system/authz-resolver/) · [`gears/system/tenant-resolver/`](../../gears/system/tenant-resolver/)

Gears implement a **PDP/PEP authorization model** per NIST SP 800-162, extended with **OpenID AuthZEN 1.0** constraint semantics (see [ADR-0001](../arch/authorization/ADR/0001-pdp-pep-authorization-model.md)):

```
Client → AuthN Middleware → AuthN Resolver (token validation)
       → Gear Domain Service (PEP) → AuthZ Resolver (PDP, policy evaluation)
       → Constraints compiled to AccessScope
       → Database (query with WHERE clauses from constraints)
```

### SecurityContext

Every authenticated request produces a `SecurityContext`:

```rust
pub struct SecurityContext {
    subject_id: Uuid,
    subject_type: Option<String>,
    subject_tenant_id: Uuid,           // every subject belongs to a tenant
    token_scopes: Vec<String>,         // capability ceiling (["*"] = unrestricted)
    bearer_token: Option<SecretString>, // redacted in Debug, never serialized
}
```

`bearer_token` is stored as `SecretString`, redacted in `Debug`/`Display`, and skipped by `SecurityContext` serialization. The bundled OIDC plugin validates JWTs locally and rejects opaque tokens; it does not maintain a bearer-token introspection cache.

### AuthN Resolver

> Source: [`OIDC AuthN Plugin DESIGN.md`](../../gears/system/authn-resolver/plugins/oidc-authn-plugin/docs/DESIGN.md) · [ADR-0002](../arch/authorization/ADR/0002-split-authn-authz-resolvers.md) · [ADR-0003](../arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md)

Validates bearer JWTs via OIDC discovery and JWKS, extracts claims, and constructs the `SecurityContext`. AuthN and AuthZ are **split into independent resolver gears** (ADR-0002) with pluggable vendor-specific implementations.

The current **OIDC AuthN plugin** supports:

- **JWT tokens** — local validation via OIDC discovery → JWKS → signature verification (`kid`, `exp`, optional `aud`), with configurable claim mapping to `SecurityContext` fields.
- **Opaque tokens** — out of scope for this plugin; non-JWT bearer tokens are rejected.
- **OAuth2 client credentials** — `exchange_client_credentials` obtains an `AuthenticationResult` for tenant-plane service clients. This is separate from platform-plane workload authentication, which uses `X-ToolKit-Internal-Token` and `PlatformSecurityContext` (Section 15).
- **Caching** — JWKS cached with refresh and bounded stale serving; S2S tokens cached with TTL bounded by `min(token_exp - now, configured_ttl)`.

### AuthZ Resolver (PDP) — AuthZEN with Constraint Extensions

> Source: [`DESIGN.md`](../arch/authorization/DESIGN.md) · [`AUTHZ_USAGE_SCENARIOS.md`](../arch/authorization/AUTHZ_USAGE_SCENARIOS.md)

Plain AuthZEN point-in-time `true/false` decisions are insufficient for LIST queries with pagination. The design extends AuthZEN with **`context.constraints`** — a predicate DSL so the PEP receives **SQL-friendly filters** in O(1) PDP calls per query instead of per-row evaluation.

**Constraint predicates:**

| Predicate | Purpose |
|---|---|
| `eq(property, value)` | Exact match (e.g., `owner_id`) |
| `in(property, values)` | Set membership |
| `in_tenant_subtree(property, root_tenant_id, barrier_mode, descendant_status)` | Hierarchical tenant scoping via `tenant_closure` |
| `in_group(property, group_ids)` | Resource group membership |
| `in_group_subtree(property, ancestor_ids)` | Hierarchical group membership |

Constraints **OR** across alternatives, **AND** predicates within each constraint. PEP compiles constraints into `AccessScope` → SecureORM translates to SQL `WHERE` clauses.

**Fail-closed PEP enforcement:**

- Reject a denied decision, unavailable PDP, or response that cannot be decoded (for example an unknown predicate `op` or missing required field).
- Reject absent/empty outer constraints when `require_constraints: true`.
- A decoded branch with unsupported properties/capabilities, invalid semantic values, or `predicates: []` fails compilation. Discard that entire branch; reject the response if no branch compiles successfully.
- Valid empty branches are fully validated, then normalized out of `AccessScope::constraints()` (kept in `original_constraints()`). An all-empty scope is refused by default by both the enforcer and the low-level `compile_to_access_scope`; PEP-local `AccessRequest::allow_empty_scope(true)` (or `CompileOptions::allow_empty_scope(true)`) returns it, as a deny-all-equivalent scope, for queries or catalog gates. Invalid siblings are still discarded (strict rejection: #5958).

Empty value lists inside `in`, `in_group`, and `in_group_subtree` are valid predicates that match nothing, compiled to `FALSE`; they do not invalidate other OR branches. With `decision: true`, absent or empty outer `constraints` produce an unconstrained scope only when `require_constraints: false`. Use that mode only for a standalone permission check. If the PDP returns constraints, the PEP must enforce them or refuse the operation. Resource reads and writes require constraints. See [the full PEP contract](../arch/authorization/DESIGN.md#pep-enforcement).

**Resource conditions** — The target contract requires every allow-response branch to preserve each requested `resource.properties` equality. The current SDK forwards the properties but does not verify their presence in the response. See the [contract](../arch/authorization/DESIGN.md#scope-determination) and its [implementation gaps](../arch/authorization/DESIGN.md#implementation-status).

**Capability negotiation** — PEP sends `capabilities`, `supported_properties`, and `require_constraints` with each evaluation request. The PDP must not emit unsupported property names and must degrade gracefully (expand groups to explicit `in` lists, or deny).

**Token scopes as capability ceiling** — Policy must intersect the token’s scopes with the subject’s permissions. A wildcard scope (`["*"]`) leaves the subject’s permissions as the ceiling. The PEP forwards the scopes. The bundled static and TR PDPs do not evaluate them. Configured API Gateway route policies can enforce required scopes on matching routes. [PDP implementation status](../arch/authorization/DESIGN.md#implementation-status)

**Deny contract** — the design requires `decision: false` to include a `deny_reason` with a machine-readable `error_code`, but the current SDK model accepts an absent reason for interoperability and still denies. Individual gears may log the reason and map it to a generic client error; centralized audit logging is not enforced by `PolicyEnforcer`.

**404 vs 403 for point reads** — Constrained queries returning 0 rows yield 404, preventing existence leakage.

**TOCTOU mitigation** — A prefetch can supply a required equality on the current row. Enforce the full scope and target ID in the UPDATE or DELETE statement. Moving a resource to another tenant or owner requires authorization of both its source and its destination in an atomic transition. [Scoped mutation patterns and helper limitations](../toolkit_unified_system/06_authn_authz_secure_orm.md#update--delete--prefetch--toctou-safety)

### Multi-Tenancy — Tenant Resolver

> Source: [`TENANT_MODEL.md`](../arch/authorization/TENANT_MODEL.md) · [`gears/system/tenant-resolver/`](../../gears/system/tenant-resolver/)

Hierarchical multi-tenancy with a **single-root tree topology** (exactly one tenant with no parent; all others descend from it):

- **Isolation by default** — every resource carries `owner_tenant_id` as the primary partition key; tenants cannot access each other's data.
- **Hierarchical access** — parent tenants may access child data. Subject tenant (home identity) and context tenant (operational scope) are distinguished, enabling scoped admin patterns.
- **Barriers** — child tenants set `self_managed = true` to create a privacy barrier. Parents cannot see that subtree's business data by default; `BarrierMode` controls per-resource-type relaxation (e.g., billing ignores barriers while tasks respect them).
- **`tenant_closure` table** — materialized `(ancestor_id, descendant_id, barrier, descendant_status)` enables efficient `in_tenant_subtree` predicate compilation to SQL subqueries.

**Tenant Resolver** is a plugin-based core gear providing tenant graph operations (get, ancestors, descendants, `is_ancestor`) via the `PlatformTenantResolverApi` contract:

- **Platform plane** — callers pass `PlatformSecurityContext::outbound_marker()`; the answer never depends on the caller and plugins take nothing from the context. Any platform workload can read any tenant and use `BarrierMode::Ignore` (a known limitation, gating tracked separately). The resolver records the caller label and effective barrier mode in [hierarchy request spans](../../gears/system/tenant-resolver/docs/DESIGN.md#43-platform-plane-and-request-observability).
- **Plugin architecture** — gateway discovers a backend plugin by GTS vendor string; routes all calls through `TenantResolverPluginBackend`. Built-in plugins: `static-tr-plugin` (in-memory tree from config), `single-tenant-tr-plugin` (serves exactly one configured tenant).
- **Barrier-aware traversal** — ancestor/descendant walks respect `self_managed` barriers and use visited sets for cycle safety.
- **Status filtering** — the `get_descendants` status filter decides which tenants are emitted and does not prune their subtrees (only barriers and `max_depth` prune), so a matching tenant under a filtered-out parent is still returned. Unlike the native SQL `descendant_status` predicate, which filters each candidate tenant (including the root self-row) by its own status, the resolver never applies the filter to the starting tenant. Do not assume these paths have identical semantics for the starting tenant; see [Tenant Subtree Predicate](../arch/authorization/DESIGN.md#3-tenant-subtree-predicate-op-in_tenant_subtree).
- **PIP role** — Tenant Resolver serves as a **Policy Information Point (PIP)**: the AuthZ plugin queries it for hierarchy data when building tenant constraints.

### Resource Groups

> Source: [`RESOURCE_GROUP_MODEL.md`](../arch/authorization/RESOURCE_GROUP_MODEL.md)

Optional M:N, tenant-scoped resource grouping that acts as a **PIP** alongside the tenant hierarchy:

- Groups enable attribute-based grouping of resources for authorization (e.g., project groups, organizational units).
- The AuthZ plugin queries group membership/hierarchy when building `in_group` / `in_group_subtree` predicates.
- `PlatformResourceGroupReadApi` supports hierarchical group traversal (platform plane: unscoped, internal-credential REST routes).
- Group constraints are always paired with tenant predicates — defense in depth prevents cross-tenant leakage through group membership alone.

### GTS-Based Attribute Access Control (ABAC)

> Source: [gts-spec](https://github.com/globalTypeSystem/gts-spec/) · [`gears/system/types-registry/`](../../gears/system/types-registry/)

Gears use the **Global Type System (GTS)** as the foundation for attribute-based access control. GTS defines a hierarchical identifier scheme for data types and instances:

```
gts.<vendor>.<package>.<namespace>.<type>.v<MAJOR>[.<MINOR>]~
```

**How GTS enables ABAC:**

- **Token claims** — authenticated user tokens carry GTS type patterns in `token_scopes`, defining the capability ceiling for the subject (e.g., `["gts.cf.core.srr.resource.v1~*"]` grants access to all SRR resource types under that schema).
- **Wildcard matching** — GTS supports segment-wise wildcard patterns (`*`), chain-aware evaluation, and attribute predicates for fine-grained policy expressions.
- **Authorization resources** — PDP evaluations reference GTS-typed resources (e.g., `gts.cf.core.oagw.proxy.v1~:invoke` for outbound gateway proxy access).
- **Secure ORM integration** *(under development)* — the `ScopableEntity` trait supports a `type_col` dimension. The planned flow: AuthZ Resolver (PDP) evaluates GTS type constraints → compiles them into `AccessScope` → Secure ORM translates to SQL `WHERE` clauses, automatically filtering rows by type at the database level.

**Current implementation status:**

| Component | Status |
|---|---|
| GTS identifier parsing & validation | Implemented |
| GTS type patterns in token scopes | Implemented |
| Wildcard pattern matching (`GtsWildcard`) | Implemented |
| GTS → UUID resolution (Types Registry) | Implemented |
| Domain-level type filtering (e.g., SRR) | Implemented |
| GTS-typed authorization resources | Implemented |
| Secure ORM `type_col` auto-injection via PDP | Under development |

Custom architecture lints (`DE0901`, `DE0902`, via `cargo gears lint`) validate GTS identifier correctness at compile time, preventing malformed type strings from entering the codebase.

## 4. Credentials Storage Architecture

> Source: [`gears/credstore/`](../../gears/credstore/) · [`gears/credstore/docs/DESIGN.md`](../../gears/credstore/docs/DESIGN.md)

Gears provide a **plugin-based credential storage gateway** for managing secrets across the platform. The architecture separates the gateway (routing, authorization) from storage backends (plugin implementations).

```
Consumer → CredStoreClientV2 → Gateway Service → GTS Plugin Discovery
         → CredStorePluginClientV2 (vendor backend)
```

### Secret Material Handling

The SDK enforces secure handling of secret material at the type level:

| Protection | Mechanism |
|---|---|
| **Memory safety** | `SecretValue` wraps `Vec<u8>` with `zeroize` on `Drop` — secret bytes are wiped from memory when no longer needed |
| **Log safety** | `Debug` and `Display` implementations on `SecretValue` emit `[REDACTED]` — secrets cannot leak through logging |
| **Serialization safety** | `SecretValue` does not implement `Serialize`/`Deserialize` — secrets cannot be accidentally persisted or transmitted |
| **Key validation** | `SecretRef` validates keys as `[a-zA-Z0-9_-]+` (max 255 chars, no colons) — prevents injection via key names |
| **Anti-enumeration** | A record the caller may not see reads as absent (`Ok(None)`), not as a distinct "forbidden" error — prevents existence probing |

### Secrets and Personal Data in Gear Code

> Source: [`libs/toolkit-data-classification/`](../../libs/toolkit-data-classification/) · [Developer guide](../toolkit_unified_system/18_data_classification.md)

`SecretValue` protects a secret from the credential store. For other secrets, and for personal data, gears use the types of `toolkit-data-classification`:

| Data | Text | Other types |
|---|---|---|
| Secret, such as a password or a token | `SecretString` | `Secret<T>` |
| Personal data, such as an email address or a name | `PiiString` | `Pii<T>` |

- **Hidden by default** — `Debug` writes `[REDACTED]`, and there is no `Display` and no `Serialize`: a struct with such a field does not compile with `#[derive(Serialize)]`, as with `secrecy`. The error of a type that cannot read its value does not contain the value either.
- **Not covered: errors of the parser around the field** — if a client sends a text for a `Vec<PiiString>`, the list reports the error, and it can quote the text. Do not forward the text of a parser error, and add `RedactJsonErrors` to routes that receive secrets or personal data ([`json.rs`](../../libs/toolkit/src/api/rest/extract/json.rs)).
- **Shown only on purpose** — code reads the value with `.expose()`. A field that is serialized has the type `Exposed<..>`, so a reviewer can search for it. Its class stays in the schema, and `Redacted` hides the value from a reader without the permission.
- **Classified in the schema** — the JSON Schema of the field has the keyword `x-cf-data-classification`, also in GTS types. A gear such as Audit can use it to hide personal data from a reader without the permission.

The types protect only the fields that use them. No lint finds a password or an email address in a plain `String` yet, so this is a part of the code review (`RUST-SEC-003` in [`docs/toolkit-pr-review/`](../toolkit-pr-review/README.md)). Existing gears still use `secrecy::SecretString` and `toolkit_utils::SecretString` for secrets, and plain types for personal data.

### Scoping Model

Credentials are scoped along three visibility levels:

- **Private** — `(tenant, owner, key)`: only the owning subject within a tenant can access.
- **Tenant** — `(tenant, key)`: any subject within the tenant can access.
- **Shared** — tenant-scoped with descendant visibility via gateway hierarchy walk-up.

### Plugin Isolation

The gateway enforces authorization via `SecurityContext`; plugins are **single-tenant-level adapters** that handle storage only. Built-in plugins: `static-credstore-plugin` (in-memory, values written through the gateway API — development/test use) and `vault-credstore-plugin` (HashiCorp Vault / OpenBao KV v2).

### Planned Encryption at Rest

The credential storage design specifies **AES-256-GCM** encryption with **per-tenant keys** and a `KeyProvider` abstraction supporting both `DatabaseKeyProvider` (co-located keys) and `ExternalKeyProvider` (Vault/KMS integration) for key–data separation.

## 5. Outbound API Gateway (OAGW)

> Source: [`gears/system/oagw/`](../../gears/system/oagw/) · [`gears/system/oagw/docs/DESIGN.md`](../../gears/system/oagw/docs/DESIGN.md)

OAGW is a **centralized outbound API gateway** built on the platform's upstream proxy engine (`libs/toolkit-http-proxy`, [ADR toolkit/0004](../adrs/toolkit/0004-toolkit-http-proxy-engine.md)). All platform traffic to external HTTP services is routed through OAGW, enforcing security and observability policies via a **Control Plane / Data Plane** architecture.

### Authorization (Platform PEP)

Every proxy request is authorized via `PolicyEnforcer` before routing. In `ProxyGrant::authorize`, the gateway checks the caller’s `proxy:invoke` permission in the subject’s tenant.

```rust
enforcer
    .access_scope_with(
        &ctx,
        &PROXY_RESOURCE,
        INVOKE,
        None,
        &AccessRequest::new()
            .require_constraints(false)
            .context_tenant_id(ctx.subject_tenant_id()),
    )
    .await?;
```

The current gate accepts a nonempty scope without applying its row predicates to the proxy target.

Ancestor bind flows (descendant reusing parent upstream aliases) have separate authorization actions: `bind`, `override_auth`, `override_rate`, `add_plugins`.

### Credential Isolation

Outbound authentication credentials are **never stored in OAGW configuration**. Auth configs reference secrets via `cred://` URIs, resolved through `CredStoreClientV2` under the caller's `SecurityContext`. OAuth2 client-credentials tokens are cached with keys scoped by `(tenant, subject, auth_method)`, preventing cross-tenant token reuse.

### Auth Plugins

Per-upstream/route authentication plugins modify outbound requests:

| Plugin | Mechanism |
|---|---|
| `noop` | No authentication (pass-through) |
| `api-key` | Injects API key from credential store |
| `basic` | Injects an HTTP Basic (RFC 7617) `Authorization` header; user name and password from credential store |
| `oauth2-client-credentials` | Client credentials grant (form/basic), token caching with tenant isolation |

### Request Hardening

| Control | Protection |
|---|---|
| **Path traversal** | Alias extracted from first path segment; only suffix is normalized |
| **Body size** | Configurable cap (default 100 MB) |
| **Content validation** | `Content-Type` and `Transfer-Encoding` validated before forwarding |
| **Hop-by-hop headers** | Stripped per HTTP spec; internal headers controlled |
| **CORS** | OPTIONS preflight returns 204 without upstream resolution; real requests validate `Origin`/method against config |
| **Rate limiting** | Per-upstream/route limits enforced in the data plane |
| **Error isolation** | `X-OAGW-Error-Source` header distinguishes gateway errors from upstream errors; RFC 9457 problem responses |

## 6. Compile-Time Linting — Clippy

> Source: [`Cargo.toml` (workspace.lints.clippy)](../../Cargo.toml) · [`clippy.toml`](../../clippy.toml)

The project enforces **90+ Clippy rules at `deny` level**, including the full `pedantic` group. Security-relevant highlights:

| Rule | Why It Matters |
|---|---|
| `unwrap_used`, `expect_used` | Prevents panics in production (denial-of-service) |
| `await_holding_lock`, `await_holding_refcell_ref` | Prevents deadlocks in async code |
| `cast_possible_truncation`, `cast_sign_loss`, `cast_precision_loss` | Prevents silent data corruption |
| `integer_division` | Prevents silent truncation |
| `float_cmp`, `float_cmp_const` | Prevents incorrect equality checks |
| `large_stack_arrays`, `large_types_passed_by_value` | Prevents stack overflows |
| `rc_mutex` | Prevents common concurrency anti-patterns |
| `regex_creation_in_loops` | Prevents ReDoS-adjacent performance issues |
| `cognitive_complexity` (threshold: 20) | Keeps code reviewable and auditable |

**`clippy.toml` additionally enforces:**
- `disallowed-methods` blocking direct SeaORM execution methods (must use Secure wrappers)
- `disallowed-types` blocking `LinkedList` (poor cache locality, potential DoS amplification)
- Stack size threshold of 512 KB
- Max 2 boolean fields per struct (prevents boolean blindness)

## 7. Compile-Time Linting — Custom Architecture Lints

Project-specific Dylint rules are orchestrated by [`cargo-gears`](https://github.com/constructorfabric/cargo-gears). CI runs `cargo gears lint --dylint`; the CLI embeds a versioned rule set, while [`Gears.toml`](../../Gears.toml) and [`dylint.toml`](../../dylint.toml) select temporary skips and allow-lists. Relevant current rules include:

| ID | Lint | Security relevance |
|---|---|---|
| **DE0706** | `no_direct_sqlx` | Prohibits direct `sqlx` imports so application code uses the SeaORM/SecORM path instead of bypassing scoped access |
| **DE0707** | `drop_zeroize` | Rejects manual byte-zeroing in `Drop`; secret memory cleanup must use `zeroize` or `secrecy` |
| **DE0708** | `no_non_fips_hasher` | Prohibits direct `sha2`/`sha1`/`md5` imports outside the configured allow-list |
| DE0301 | `no_infra_in_domain` | Prevents domain modules from importing infrastructure dependencies such as database and HTTP stacks |
| DE0308 | `no_http_in_domain` | Prevents HTTP types and status codes from becoming domain policy |
| DE0801 | `api_endpoint_version` | Enforces versioned API paths (`/{service}/v{N}/{resource}`) |
| DE0901 | `gts_string_pattern` | Validates GTS identifier string literals, keeping malformed type IDs out of the codebase |
| DE0902 | `no_schema_for_on_gts_structs` | Forbids `schema_for!` on GTS-typed structs so their schemas keep the correct `$id` and `$ref`s |
| DE1301 | `no_print_macros` | Forbids print/debug macros in production code, reducing uncontrolled disclosure |

These lints materially strengthen the secure development path, especially layer isolation, direct-SQL prevention, plugin contracts, and GTS correctness. They complement rather than replace framework type-state and runtime controls: the current published rule catalog does **not** itself prove that every protected operation invokes `PolicyEnforcer`, that every entity derives `Scopable`, or that every outbound connection uses OAGW. Those properties come from `OperationBuilder`, Secure ORM APIs/macros, code review and tests, and deployment policy; additional Dylint rules can make more of them build-breaking over time.

## 8. Dependency Security — cargo-deny

> Source: [`deny.toml`](../../deny.toml) · CI job: `.github/workflows/ci.yml` (`security` job)

`cargo deny check` runs in CI and enforces:

- **RustSec advisory database** — known vulnerabilities are treated as hard errors
- **License allow-list** — only approved OSS licenses (MIT, Apache-2.0, BSD, MPL-2.0, etc.)
- **Source restrictions** — only `crates.io` allowed; unknown registries and git sources warned
- **Duplicate version detection** — warns on multiple versions of the same crate in the dependency graph

## 9. Cryptographic Stack & FIPS-140-3

> Source: [FIPS PRD](fips/PRD.md) · [ADRs in `docs/security/fips/adrs/`](fips/adrs/) · [`libs/toolkit/src/bootstrap/crypto.rs`](../../libs/toolkit/src/bootstrap/crypto.rs) · [`libs/rustls-corecrypto-provider/`](../../libs/rustls-corecrypto-provider/) · [`deny-fips.toml`](../../deny-fips.toml)

> **Status: experimental. Release 1.0 makes no FIPS 140-3 claim.** This section describes the target posture of the `fips` feature. The claim does not hold yet on any OS: the AWS-LC module that `aws-lc-fips-sys` bundles on Linux (4.2.0) is not the version named on certificate #5596 (4.0.0; see [Linux module version](#linux-module-version)), the Windows certificate covers one Windows build, and the macOS TLS path uses HKDF and AES-GCM in ways the corecrypto security policy does not approve. Open items: [#3384](https://github.com/constructorfabric/gears-rust/issues/3384).

### Default (non-FIPS) cryptographic stack

The project uses `aws-lc-rs` (via `rustls`) as its primary TLS cryptographic backend. JWT validation uses `jsonwebtoken`.

| Layer | Library | Backend |
|---|---|---|
| TLS | `rustls` + `hyper-rustls` | `aws-lc-rs` |
| Certificate verification | `rustls-webpki` | `aws-lc-rs`, `ring` |
| JWT validation | `jsonwebtoken` | `sha2`, `hmac`, `ring` |
| Database TLS | `sqlx` (`tls-rustls-aws-lc-rs`) | `aws-lc-rs` |

### FIPS-140-3 build (`--features fips`)

Gears applications can be built against the OS FIPS cryptographic module by enabling the `fips` feature flag on `cf-gears-toolkit`, `cf-gears-toolkit-http`, and any binary that ships TLS. A single feature flag selects a per-target backend behind one shared `rustls 0.23` TLS state machine. Certificate coverage depends on the OS version and the module version — see the per-target table and [What this does NOT claim](#what-this-does-not-claim):

| Target | Target module | How it routes |
|---|---|---|
| Linux (x86_64, aarch64) | **AWS-LC 4 Cryptographic Module (static)** — CMVP cert [#5596](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596) (FIPS 140-3). Version details: [Linux module version](#linux-module-version) | `rustls/fips` + `aws-lc-fips-sys`; activated via target-gated shim `cf-gears-rustls-fips-shim` |
| macOS (any arch) | **Apple corecrypto User-Space Module** — per-macOS-major CMVP cert (search by *"Apple corecrypto Module"* on the [CMVP database](https://csrc.nist.gov/projects/cryptographic-module-validation-program/validated-modules/search)) | In-tree `cf-gears-rustls-corecrypto-provider` over `Security.framework` + `CommonCrypto` |
| Windows (x86_64) | **Microsoft Windows CNG** — Cryptographic Primitives Library (`bcryptprimitives.dll`, loaded via `bcrypt.dll`); per-Windows-build CMVP cert: FIPS 140-3 [#5410](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5410) covers Windows 11 22H2 only; later builds are in CMVP processing (see [What this does NOT claim](#what-this-does-not-claim)) | Community `rustls-cng-crypto` (caret-pinned `0.1.x`); requires OS-level FIPS-mode via `HKLM\System\CurrentControlSet\Control\Lsa\FipsAlgorithmPolicy = 1` |

#### Linux module version

- `aws-lc-fips-sys` 0.14.2 (pulled in by `aws-lc-rs` 1.18) builds AWS-LC FIPS **4.2.0**. On Linux x86_64 and
  aarch64 it links the module statically, so the static-library certificate applies.
- 4.2.0 is a release of the AWS-LC FIPS 4.x branch (`fips-2025-09-12-lts`). The validated commit on that branch is
  4.0.0: CMVP certificates [#5596](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596) (static) and [#5595](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5595) (dynamic), issued 2026-11-19.
  Both list ML-KEM and ML-DSA.
- AWS states that a later release on a validated branch is covered by that branch's certificates, under the FedRAMP
  Update Stream definition, with no separate submission
  ([AWS-LC FIPS.md](https://github.com/aws/aws-lc/blob/main/crypto/fipsmodule/FIPS.md#validations)).
- The certificate and its security policy name only 4.0.0. A customer that requires the exact version on the
  certificate needs 4.0.0, which no `aws-lc-fips-sys` release ships (0.14.0 and 0.14.1 ship 4.1.0; 0.14.2 to 0.14.4
  ship 4.2.0).
- AWS-LC FIPS 5 is in CMVP review (Modules In Process list, since 2026-10). Moving to it is a separate decision once
  it is validated.
- Our manifests do not pin `aws-lc-fips-sys`; the `aws-lc-rs` version selects it. The `aws-lc-rs` 1.18 bump (#4725)
  moved it from 0.13 (AWS-LC FIPS 3.x) to 0.14 (4.x). Until then this document cited #4816, which covers AWS-LC
  FIPS 2.0. A bump that changes the FIPS branch changes the certificate, so it goes through the release check in
  [FIPS PRD §9](fips/PRD.md#9-acceptance-criteria).

```sh
cargo build -p cf-gears-server --features fips
```

`toolkit::bootstrap::init_crypto_provider` is invoked automatically as the first step of `init_procedure` (used by `run_server` and `run_migrate`) — no explicit setup in `main()`. The function dispatches per `cfg(target_os, feature = "fips")` and installs the per-OS provider once via `OnceLock`. Subsequent calls return the cached first-call result.

**Build prerequisites:**

| Target | Toolchain |
|---|---|
| Linux + `fips` | C toolchain, `cmake`, `perl`, `go` (required by `aws-lc-fips-sys` build script — module integrity checks) |
| macOS + `fips` | Xcode Command Line Tools + Rust toolchain. No `cmake` / `perl` / `go`. The per-target shim excludes `aws-lc-fips-sys` from the macOS build graph entirely. |
| Windows + `fips` (native) | MSVC + Windows SDK. No `cmake` / `perl` / `go`. CNG is loaded at runtime from `bcrypt.dll`. |
| Windows + `fips` (cross-compile from Linux/macOS) | `cargo install cargo-xwin` plus `ninja`. See `make check-windows-fips`. |

### Algorithm scope on the wire

Under `--features fips`, the `ClientHello` and `ServerHello` offer **only** FIPS-Approved algorithms. No ChaCha20-Poly1305, plain X25519, Ed25519, MD5, or SHA-1 (outside the SP 800-131A legacy signature-verify allowance). Hybrid ML-KEM key exchange (FIPS 203) is allowed; which groups each platform offers, and what Gears does and does not claim about post-quantum cryptography, is decided in [ADR 0006](fips/adrs/0006-post-quantum-scope.md).

| Category | Algorithms |
|---|---|
| TLS versions | TLS 1.2, TLS 1.3 (no TLS 1.0/1.1). **macOS and Windows are TLS 1.3-only** under FIPS — macOS: see TLS 1.2 PRF note below; Windows: `rustls-cng-crypto` is built with `default-features = false`, so its `tls12` feature is off. |
| TLS 1.3 cipher suites | `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384` |
| TLS 1.2 cipher suites | `ECDHE_{ECDSA,RSA}_WITH_AES_{128,256}_GCM_SHA{256,384}` (×4 — Linux only) |
| Key exchange | NIST P-256, P-384 ECDHE; hybrid ML-KEM groups per platform as listed in [ADR 0006](fips/adrs/0006-post-quantum-scope.md) (today Linux offers `X25519MLKEM768`; macOS and Windows offer none yet) |
| Signature verify | ECDSA P-256/P-384/P-521, RSA-PSS, RSA PKCS#1 v1.5 (SHA-256/384/512) |
| Signature sign (server-side / mTLS) | Same scope as verify; routed through the validated module (`SecKeyCreateSignature` on macOS, `BCryptSignHash` on Windows, `EVP_PKEY_sign` on Linux) |
| Hash / HMAC / HKDF | SHA-256, SHA-384 (HKDF is an Approved KDF per NIST SP 800-56C) |
| TLS 1.2 Extended Master Secret (RFC 7627) | **required** (`require_ems = true`) per NIST SP 800-52 Rev. 2 §3.5 |
| RSA modulus floor | ≥ 2048 bits (NIST FIPS 186-5 §5.1) — enforced at server-side key load on macOS |

### Build-time dependency-graph policy

A FIPS build must not pull in a non-FIPS-validated crypto crate, even transitively. We enforce this at **dependency-resolution time** via [`cargo-deny`](https://embarkstudios.github.io/cargo-deny/): under `--features fips`, the build fails if any banned crypto crate appears in `cargo tree`. This is the Rust analogue of Go 1.25's `fips140=only` runtime gate — Rust has no language-level hook for "refuse this crypto call", so we cut it off one step earlier, before the offending code ever links. Configured via [`deny-fips.toml`](../../deny-fips.toml); rationale in [ADR 0005](fips/adrs/0005-fips-dependency-policy.md).

```sh
make fips-policy        # Standalone — runs cargo deny --config deny-fips.toml check bans
make security           # Runs both `deny` (license/advisory) and `fips-policy`
```

**Phase A** (shipped) bans crates not currently in the graph — zero-pain regression gate: future PRs adding `md2`/`md4`/`ripemd`, `chacha20poly1305`/`salsa20`, the Curve25519 family (`x25519-dalek`, `ed25519-dalek`, …), alternative TLS frameworks (`openssl`, `boring`, `native-tls`), or alternative rustls CryptoProviders (`rustls-symcrypt`, `rustls-mbedcrypto-provider`, `rustls-openssl`, `rustls-rustcrypto`, `rustls-graviola`, `rustls-wolfcrypto-provider`, `boring-rustls-provider`) all fail the gate.

**Non-FIPS hasher guard** — Architecture lint **DE0708** (`no_non_fips_hasher`, via `cargo gears lint`) rejects new `sha2`/`sha1`/`md5` imports outside an explicit allow-list (one entry: file-storage content hashing — see [Non-cryptographic `sha2` and `rand` usage](#non-cryptographic-sha2-and-rand-usage)), preventing unreviewed non-FIPS crypto usage from creeping in. All previous direct use sites have been replaced with inline FNV-1a (a deterministic, non-cryptographic fingerprint): `libs/toolkit-odata/src/pagination.rs` (cursor consistency) and `oidc-authn-plugin/src/infra/token_client.rs` (credential cache key). `sha2` remains in the dependency graph as a Phase B transitive (via `sqlx-core`, `sqlx-postgres`, `lopdf`, `rust-embed-utils`) and will be promoted to Phase A once those pull-throughs are eliminated.

**Phase B** (pending transitive cleanup) is documented inline in `deny-fips.toml` — `ring`, non-FIPS `aws-lc-rs`, `chacha20`, `md-5`, `sha1`, `blake2`/`blake3`, `aes`, `hmac`, `hkdf`, etc. — currently pulled by upstream deps (rustls's default features, `rand`, `sqlx`; `ring` only as a build dependency through `ureq` in the api-gateway `build.rs`). Each moves to Phase A as its upstream pull-through is replaced. **Tracking**: [ADR 0005 §"Phasing"](fips/adrs/0005-fips-dependency-policy.md) and [FIPS PRD §13 TODO-7](fips/PRD.md#13-open-questions) — promotion to Phase A is the unit of work; no per-crate sub-tickets today.

### Runtime Operational Environment validation

A FIPS 140-3 claim is only valid when the running OS version lies inside the **Operational Environment (OE)** listed on the active CMVP certificate. The OE check has different shapes per OS:

| Target | Runtime gate | Behaviour on mismatch |
|---|---|---|
| macOS | `cf_gears_rustls_corecrypto_provider::oe::validate_oe()` reads `kern.osproductversion` via `sysctlbyname` and matches against [`SUPPORTED_OE_MACOS_MAJOR`](../../libs/rustls-corecrypto-provider/src/oe.rs). Fires as a side-effect of the first `fips_provider()` call. | `validate_oe()` does not panic: the runtime witness `oe::fips_witness_ok()` is `false`, so every `fips()` of the provider is `false`, and under `--features fips` the post-install `assert!(provider.fips())` in `init_crypto_provider` stops the process; if another rustls provider was installed first, `init_crypto_provider` returns `FipsProviderConflict` before that assert and the caller must propagate it (see [Runtime failure modes](#runtime-failure-modes)). `CF_GEARS_FIPS_OE_OVERRIDE=1` sets the witness to `true`; CI only, on a macOS major whose certificate is pending. |
| Linux | Not yet implemented at runtime. | OE coverage verified manually per release against cert #5596 (see [Linux module version](#linux-module-version)). Tracked as **TODO-8** in [FIPS PRD §13](fips/PRD.md#13-open-questions). |
| Windows | OS-level FIPS-mode flag check (via `rustls-cng-crypto`'s empty-provider gate). Build-number-vs-CMVP-OE check not yet implemented at runtime. | If `FipsAlgorithmPolicy = 0`: bootstrap refuses to install the provider. Build-number OE check tracked as **TODO-8**. |

### Runtime failure modes

What a `--features fips` process does when its environment cannot satisfy the FIPS claim. Each row is fail-closed — the gear never serves traffic under a degraded or non-validated provider.

| OS (`--features fips`) | Failure mode | Process behaviour |
|---|---|---|
| macOS | OE mismatch — running macOS major ∉ [`SUPPORTED_OE_MACOS_MAJOR`](../../libs/rustls-corecrypto-provider/src/oe.rs), with `CF_GEARS_FIPS_OE_OVERRIDE` unset | Fail-closed **panic**. `oe::validate_oe()` returns `Err` ⇒ `fips_witness_ok()` caches `false` ⇒ every primitive's `fips()` returns `false` ⇒ `CryptoProvider::fips()` is `false` ⇒ the post-install `assert!(provider.fips())` in [`init_crypto_provider`](../../libs/toolkit/src/bootstrap/crypto.rs) panics. That assert runs only when `init_crypto_provider` installs the provider: if another rustls provider was installed first, it returns `FipsProviderConflict` instead, and the bootstrap propagates it with `?`. Defense-in-depth: even if that assert were bypassed, `tls::apply_fips_hardening` returns `Err(TlsConfigError::FipsHardeningFailed)`, so any TLS-config build also fails recoverably. CI sets `CF_GEARS_FIPS_OE_OVERRIDE=1` on macOS 26, which has no certificate yet. |
| Windows | OS FIPS-mode off (`FipsAlgorithmPolicy != 1`) | Bootstrap fails closed (no panic). `rustls_cng_crypto::fips_provider()` yields a provider with empty `cipher_suites`; `init_crypto_provider` detects the empty provider and returns `CryptoProviderError::SystemFipsModeNotEnabled`; the binary refuses to start. |
| Linux | AWS-LC POST (power-on self-test) failure | Panic at provider construction. `rustls::crypto::default_fips_provider()` (AWS-LC FIPS module) aborts on a POST failure; `init_crypto_provider` returns `Err` for the install-conflict case it can observe, but an underlying POST failure propagates as a panic/abort. `main.rs` / `init_procedure` handle the `Err` path from `init_crypto_provider` but cannot catch the POST abort. |

### TLS configuration knobs

The HTTP client (`cf-gears-toolkit-http`) exposes the following transport knobs (see [`libs/toolkit-http/src/config.rs`](../../libs/toolkit-http/src/config.rs)). None of them relax FIPS hardening — under `--features fips`, `tls::apply_fips_hardening` still asserts `ClientConfig::fips()`, so any setting incompatible with the active FIPS provider surfaces as an error at build time.

| Knob | Type | Effect |
|---|---|---|
| Transport security | `TransportSecurity` (`TlsOnly` \| `AllowInsecureHttp`); `HttpClientBuilder::deny_insecure_http()` | Whether cleartext `http://` is permitted. Defaults to `TlsOnly` under `--features fips`, `AllowInsecureHttp` otherwise. Under FIPS, selecting `AllowInsecureHttp` is an explicit opt-in (e.g. plaintext to a loopback mTLS sidecar): `build()` accepts it and logs a warning on the `toolkit_http::security` target. FIPS 140-3 governs the crypto modules, not which connections are encrypted. |
| Minimum TLS version | `TlsVersion` (`Tls12` \| `Tls13`) | `Tls12` advertises TLS 1.2 + 1.3 (rustls safe default); `Tls13` is TLS 1.3-only. Does not relax FIPS hardening. |
| Mutual TLS identity | `ClientAuthConfig` | PEM cert-chain + private-key **file paths** (PKCS#8 / PKCS#1 / SEC1). Files are read lazily at build; no key bytes are held in the cloneable config. |
| Trust roots | `TlsRootConfig` | Selects the certificate trust anchors (e.g. the native OS root store). |
| Extended Master Secret | `require_ems` (set `true` by `apply_fips_hardening`) | Enforces RFC 7627 EMS under FIPS per NIST SP 800-52 Rev. 2 §3.5. |

### Non-cryptographic `sha2` and `rand` usage

Any residual `sha2` / `rand` usage in the tree is **non-cryptographic** and is **not part of the FIPS claim**. Non-cryptographic fingerprints use inline FNV-1a (OData pagination cursor consistency in `libs/toolkit-odata/src/pagination.rs`; the OIDC token-cache key in `oidc-authn-plugin`), and the `rand` ecosystem is pulled in transitively rather than used for key material on the TLS data plane. New `sha2`/`sha1`/`md5` imports are rejected at compile time by architecture lint **DE0708** (`no_non_fips_hasher`, via `cargo gears lint`) outside an explicit allow-list. See the [Non-FIPS hasher guard](#build-time-dependency-graph-policy) note above and [What this does NOT claim](#what-this-does-not-claim) below for the transitive-dependency posture.

**DE0708 allow-list entry — file-storage content hashing.** `gears/file-storage/file-storage/src/infra/content/hash.rs` is the single SHA-256 call site in the file-storage gear and is on the DE0708 allow-list. It is used for **content addressing/integrity** — the `expected_hash` upload constraint and version-identity check (SHA-256 is mandated by file-storage ADR-0002) — and to derive the opaque content ETag. It is **not** used for signatures, key derivation, or password storage: the signed-URL signing primitive runs behind a replaceable `SignatureProvider` abstraction (file-storage ADR-0004), so a FIPS deployment swaps the signing module without touching this hasher. All `sha2` usage in the gear is confined to this one reviewable module.

### File-storage content hashing is out of FIPS scope

File-storage's **content hash is excluded from the FIPS claim** — but the exclusion turns on the hash's **purpose**, not on its algorithm. Both content-hash modes are **SHA-256 throughout** (a FIPS-Approved algorithm), so there is no non-Approved-algorithm question to carve out in the first place: single-part uploads use `sha256(whole object)`; multipart uploads use a bespoke SHA-256 composite — a one-level Merkle over per-part SHA-256 digests (`root = sha256` of a `"v1,{offset}:{sha256(part)},…"` manifest). Neither mode is a FIPS-scoped security function: the job of this hash is to verify that a stored file was not corrupted and was split into parts and uploaded/reassembled correctly (content-addressed identity/dedup), not to defend a security boundary against deliberate tampering. That non-adversarial purpose — not an algorithm-approval exception — is what places it outside the FIPS-Approved-algorithm list in [Algorithm scope on the wire](#algorithm-scope-on-the-wire). This sits on top of the existing decoupling described above: content hashing already runs through a plain `sha2` crate call site, outside the FIPS-validated TLS module.

The one exception is the **`expected_hash` upload-verification path**, which is security-relevant: it defends against a client falsely claiming a different object than it actually uploaded, so it remains SHA-256 and is not covered by this exclusion.

Because both modes are already 100% SHA-256, there is no build-time Cargo feature gating and no config-time rejection to enforce on FIPS builds — the exclusion is a scoping clarification, not a runtime guardrail.

Recorded in file-storage **ADR-0006** (`cpt-cf-file-storage-adr-content-hash-modes`), which supersedes ADR-0002 for the content-hash-modes decision and records the two-mode, SHA-256-only design. This is an additive clarification of scope, not a change to the TLS/signing FIPS-module claims described elsewhere in this section.

### Approved-only deployment checklist

Before relying on the FIPS claim in a deployment:

- **OS FIPS mode** — confirm the OS is in an approved state: Windows `HKLM\System\CurrentControlSet\Control\Lsa\FipsAlgorithmPolicy = 1`; macOS major version inside [`SUPPORTED_OE_MACOS_MAJOR`](../../libs/rustls-corecrypto-provider/src/oe.rs); Linux OE inside CMVP cert [#5596](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596).
- **Static-linkage check** — run the linkage smoke (`otool -L` on macOS, `dumpbin /imports` on Windows) and confirm only the OS-supplied / validated crypto module is loaded — see [How to verify a build is FIPS-conformant](#how-to-verify-a-build-is-fips-conformant).
- **No-sccache FIPS build job** — build the FIPS provider in a dedicated CI job with `sccache` disabled, so AWS-LC FIPS integrity / self-test artifacts are produced fresh rather than served from a compilation cache.

### Enabling OS FIPS mode (Windows)

The Windows CNG FIPS provider only enforces its FIPS-Approved algorithm subset when the operating system itself is in FIPS mode; otherwise Gears bootstrap [fails closed](#runtime-failure-modes) with `CryptoProviderError::SystemFipsModeNotEnabled`. Enable system-wide FIPS mode via Group Policy: *Computer Configuration → Windows Settings → Security Settings → Local Policies → Security Options → "System cryptography: Use FIPS compliant algorithms for encryption, hashing, and signing" → Enabled*. Or via the registry:

```powershell
reg add HKLM\System\CurrentControlSet\Control\Lsa\FipsAlgorithmPolicy /v Enabled /t REG_DWORD /d 1 /f
```

A reboot is required after either change. See Microsoft's [FIPS 140 validation reference](https://learn.microsoft.com/en-us/windows/security/security-foundations/certification/fips-140-validation) for the authoritative posture documentation.

### How to verify a build is FIPS-conformant

```sh
# 1. Wire-level — what the ClientHello actually offers:
cargo run -p cf-gears-fips-probe --features fips -- --url https://www.howsmyssl.com/a/check
# Expected: given_cipher_suites = AES-GCM only, [OK] No ChaCha20 in ClientHello.
#           given_named_groups / post_quantum_key_agreement: per the platform row in
#           docs/security/fips/adrs/0006-post-quantum-scope.md (Linux offers a hybrid ML-KEM group;
#           macOS and Windows offer secp256r1/secp384r1 only until their ML-KEM work lands).

# 2. Dep-graph regression (cheap, no compile step):
cargo tree --target aarch64-apple-darwin -p cf-gears-example-server --features fips \
  -e features | grep -E 'corecrypto|aws-lc-fips'
# Expected on macOS: cf-gears-rustls-corecrypto-provider present, aws-lc-fips-sys ABSENT.

cargo tree --target x86_64-unknown-linux-gnu -p cf-gears-example-server --features fips \
  -e features | grep 'aws-lc-fips'
# Expected on Linux: aws-lc-fips-sys present.

cargo tree --target x86_64-pc-windows-msvc -p cf-gears-example-server --features fips \
  -e features | grep -E 'cng-crypto|aws-lc-fips'
# Expected on Windows: rustls-cng-crypto present, aws-lc-fips-sys ABSENT.

# 3. Linkage smoke — confirm only OS-supplied crypto framework is loaded:
otool -L target/release/cf-gears-server | grep -E 'aws|crypto|ssl|ring'      # macOS — expect only Security.framework
dumpbin /imports target\release\cf-gears-server.exe | findstr /i "bcrypt aws"  # Windows — expect only bcrypt.dll
vmmap <cf-gears-server-pid> | grep -E 'corecrypto|Security\.framework'        # macOS runtime — confirm corecrypto is mapped into the live process

# 4. Dep-graph policy regression (rejects non-FIPS crypto crates):
make fips-policy

# 5. Wire-shape regression for our macOS provider:
cargo test -p cf-gears-rustls-corecrypto-provider --features fips --test fips_provider_invariants
```

See [`examples/cf-gears-fips-probe/README.md`](../../examples/cf-gears-fips-probe/README.md) for the full four-layer verification chain (linkage, runtime, wire-level, cert-validation).

### What this does NOT claim

- **Gears itself is not on the CMVP Validated Modules list.** The validated modules are Apple corecrypto, AWS-LC FIPS Provider, and Microsoft Windows CNG. Gears are *consumers* of those modules.
- **The Windows certificate covers one Windows build.** The Windows CNG module that Gears routes through — the Cryptographic Primitives Library (`bcryptprimitives.dll`) — has FIPS 140-3 certificate [#5410](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5410) (2026-08-31) for Windows 11 22H2 (build 10.0.22621) only ([Microsoft's list](https://learn.microsoft.com/en-us/windows/security/security-foundations/certification/validations/fips-140-windows11)). Windows 11 23H2, 24H2 and Windows Server 2025 are still in CMVP processing; on those builds a `--features fips` binary has no validated module. The FIPS 140-2 certificate [#4825](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/4825) (Windows 10 20H2/21H1, Windows 11 21H2, Windows Server 2022) is historical.
- **CMVP OE-coverage is the deployment's responsibility.** A FIPS claim is void if the running OS version is not inside the cert's OE. The macOS runtime gate is fail-closed; Linux + Windows OE coverage is verified manually per release.
- **`CryptoProvider::fips() = true` is a runtime witness, not just design intent.** On macOS it reflects the OE check (`oe::fips_witness_ok`); on Windows, the OS FIPS-mode flag. On Linux, runtime OE-validation is not yet implemented; OE coverage is verified manually per release via the §release-checklist CMVP-cert search.
- **TLS 1.2 PRF on macOS is not CAVS-listed.** Apple corecrypto exposes generic HMAC primitives but not a CAVS-listed dedicated TLS PRF (unlike `aws-lc-fips`'s `tls_prf::Algorithm`). Consequence: `fips_provider()` on macOS is TLS-1.3-only; customers requiring TLS 1.2 on macOS+FIPS must accept that those connections do not carry a FIPS claim.
- **JWT: only the signature check goes through the FIPS path.** `toolkit_security::jwt` verifies the RS/PS/ES signature through the `toolkit_security::crypto` facade ([`jwt.rs`](../../libs/toolkit-security/src/jwt.rs)); `jsonwebtoken` (built with `aws_lc_rs`, no `ring`) only parses the token and validates claims. Non-FIPS `aws-lc-rs` is still linked through `jsonwebtoken`; removing it is Phase B work in `deny-fips.toml`.
- **Non-FIPS crypto crates remain in the final binary.** `cargo tree -e normal --features fips` for `cf-gears-example-server` and `cf-gears-flight-control` shows no `ring` on Linux, macOS or Windows; `ring` is only a build dependency (the api-gateway `build.rs` uses `ureq`, see [#3422](https://github.com/constructorfabric/gears-rust/issues/3422)). Non-FIPS `aws-lc-rs` and `chacha20` (via `rand`) are in the normal dependency graph on all three targets. These are **not invoked** on the TLS data plane (the installed `CryptoProvider` routes every TLS primitive through the validated module) but the symbols are linked into the binary. Linkage smoke (above) confirms no non-validated shared libraries appear at runtime.
- **Server-side TLS keys load from PEM/DER bytes by default.** The bytes transit user-space memory before reaching `SecKeyCreateWithData` / `BCryptImportKeyPair` / `EVP_PKEY_new`. Strict-FIPS auditors operating under "no plaintext CSPs outside the boundary" require a Keychain / NCrypt / HSM flow; tracked as **TODO-1**.
- **Server-side TLS termination (inbound HTTPS) is out of scope.** The FIPS scope here covers the toolkit's outbound TLS data path; inbound HTTPS termination is delegated to the reverse proxy in front of the gear and is the deployment's responsibility.
- **The wrapper crates are not themselves CMVP-listed.** Neither `rustls-cng-crypto` nor `cf-gears-rustls-corecrypto-provider` is a CMVP-validated module — each is a thin wrapper over the validated system module it consumes (Windows CNG and Apple corecrypto respectively). The chain-of-trust comes from the underlying validated module, not the wrapper crate.

### Deep references

- **[FIPS PRD](fips/PRD.md)** — full strategy: requirements (FRs, NFRs), ecosystem constraints, alternatives we rejected (OpenSSL FIPS Provider 3.1.2, Go 1.25, `native-tls`), per-OS rationale, verification gates, open TODOs.
- **[ADR 0001 — macOS FIPS via custom corecrypto CryptoProvider](fips/adrs/0001-macos-fips-via-corecrypto-provider.md)** — why we built `cf-gears-rustls-corecrypto-provider` over Apple corecrypto rather than `native-tls` or "Linux-only FIPS".
- **[ADR 0002 — FIPS feature flag via target-conditional shim crate](fips/adrs/0002-fips-feature-target-conditional-shim.md)** — empty `cf-gears-rustls-fips-shim` crate that encodes per-target Cargo feature activation.
- **[ADR 0003 — Windows FIPS via `rustls-cng-crypto`](fips/adrs/0003-windows-fips-via-rustls-cng-crypto.md)** — why `rustls-cng-crypto` over `rustls-symcrypt` today, plus documented migration trigger.
- **[ADR 0004 — macOS server-side TLS via corecrypto](fips/adrs/0004-macos-server-side-tls-via-corecrypto.md)** — server-side TLS / mTLS signing via `SecKeyCreateSignature`; SEC1-publicKey-only EC key load that preserves the FIPS boundary; honest TLS-1.2-PRF posture.
- **[ADR 0005 — Workspace-level FIPS dependency policy via cargo-deny](fips/adrs/0005-fips-dependency-policy.md)** — `deny-fips.toml`, `make fips-policy`, Phase A/B/C plan.

## 10. Continuous Fuzzing

> Source: [`fuzz/`](../../tools/fuzz/) · CI workflow: `.github/workflows/clusterfuzzlite.yml`

Gears use [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) with [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/) for continuous fuzzing. Fuzzing discovers panics, logic bugs, and algorithmic complexity attacks in parsers and validators.

**Fuzz targets:**

| Target | Priority | Component | Status |
|---|---|---|---|
| `fuzz_odata_filter` | HIGH | OData `$filter` query parser | Implemented |
| `fuzz_odata_cursor` | HIGH | Pagination cursor decoder (base64+JSON) | Implemented |
| `fuzz_odata_orderby` | MEDIUM | Cursor sort keys with a `+`/`-` prefix (`ODataOrderBy::from_signed_tokens`) | Implemented |
| `fuzz_http_proxy_sanitize` | HIGH | OAGW request-header sanitizer | Implemented |
| `fuzz_html_parser` | MEDIUM | HTML document parser | Implemented |

Which primary untrusted input each target covers, which inputs are not yet covered and why,
and the crash-triage record, are tracked in [fuzz-coverage.md](./fuzz-coverage.md).

**CI integration:**
- **On pull requests:** ClusterFuzzLite runs with address sanitizer, using the [workflow time budget](../../.github/workflows/clusterfuzzlite.yml) in code-change mode
- **On manual dispatch:** the same job on demand
- On failure the workflow attempts to upload build output for triage.

**Local usage:**
```bash
make fuzz          # Smoke test all targets (30s each)
make fuzz-run FUZZ_TARGET=fuzz_odata_filter FUZZ_SECONDS=300
make fuzz-list     # List available targets
```

## 11. Security Scanners in CI

Multiple automated scanners run on every pull request and/or on schedule:

The quarterly [scanning coverage report](#security-reports) records what ran, what a path filter skipped, which scanner applies where, and how results are reviewed. The first report is [scanning-coverage.md](./scanning-coverage.md), for 2026-12-07 through 2026-12-13.

| Scanner | What It Checks | Trigger |
|---|---|---|
| **[CodeQL](https://codeql.github.com/)** | Static analysis for security vulnerabilities (Actions, Python, Rust) | PRs to `main` + daily schedule ([codeql.yml](../../.github/workflows/codeql.yml#L13-L14)) |
| **[OpenSSF Scorecard](https://scorecard.dev/)** | Supply-chain security posture (branch protection, dependency pinning, CI/CD hardness) | Weekly + branch protection changes |
| **[cargo-deny](https://embarkstudios.github.io/cargo-deny/)** | RustSec advisories, license compliance, source restrictions | Every CI run |
| **[ClusterFuzzLite](https://google.github.io/clusterfuzzlite/)** | Crash/panic/complexity bugs via fuzzing with address sanitizer | PRs to `main`/`develop` |
| **[Dependabot](https://docs.github.com/en/code-security/dependabot)** | Dependency alerts (including malware), security updates, version updates | Continuous (repository-level) |
| **[Snyk](https://snyk.io/)** | Dependency vulnerability scanning | Configured at repository/organization level |
| **[Aikido](https://www.aikido.dev/)** | Application security posture management | Configured at repository/organization level |

The OpenSSF Scorecard badge is displayed in the project README:
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/constructorfabric/gears-rust/badge)](https://scorecard.dev/viewer/?uri=github.com/constructorfabric/gears-rust)

## 12. PR Review Bots

Every pull request is reviewed by automated bots before human review:

| Bot | Mode | Purpose |
|---|---|---|
| **[CodeRabbit](https://coderabbit.ai/)** | Automatic on every PR | AI-powered code review with security awareness |
| **[Graphite](https://graphite.dev/)** | Manual trigger | Stacked PR management and review automation |
| **[Claude Code](https://docs.anthropic.com/)** | Manual trigger | LLM-powered deep code review |

## 13. Specification Templates & SDLC

> Source: [`studio-kit-gears/artifacts/`](../../studio-kit-gears/artifacts/)

Gears follow a **spec-driven development** lifecycle where PRD and DESIGN documents are written before implementation. Security is addressed at multiple points:

- **PRD template** — Non-Functional Requirements section references project-wide security baselines and automated security scans
- **DESIGN template** — dependency rules mandate `SecurityContext` propagation across all in-process calls
- **ISO 29148 alignment** — global guidelines reference `guidelines/SECURITY.md` for security policies and threat models
- **Testing strategy** — 90%+ code coverage target with explicit security testing category (unit, integration, e2e, security, performance)
- **Git/PR record** — all changes flow through PRs with review and immutable merge/audit trail
- **Adopted standards** — [secure-coding-standards.md](./secure-coding-standards.md) defines the rules and the review of each high-impact class. See [Security reports](#security-reports) for subsequent rounds.
- **Security metrics** — [security-metrics.md](security-metrics.md) defines the measures and records the first two readings and the improvement. See [Security reports](#security-reports) for later readings.

### Security reports

[Find open and closed security reports](https://github.com/constructorfabric/gears-rust/issues?q=is%3Aissue+label%3Assdlc+in%3Atitle+%22Security+report%22).
These reports are periodic summaries. Report a vulnerability privately, as [SECURITY.md](../../SECURITY.md) describes.

Open one public issue per report and period. Use `[Security report] <what> - <period>`, for example `[Security report] Metrics - December 2026`. Apply only `ssdlc`. A `security` label alone would count the report in the metrics population.

Write the issue once in about 20 lines. Put longer details in comments and correct errors in dated comments. Each report names the date of the next one. The issue stays open until the next report of its kind is published, which closes it with a link to the new one. Maintainers may close it earlier. Never include details of an unfixed vulnerability unless those details are already public.

| Report | How often | Owner | Definition |
|---|---|---|---|
| Metrics | Quarterly | @ainetx | [Operating the briefing](security-metrics.md#operating-the-briefing) |
| Secure coding reviews | At least quarterly | @ainetx | [Review records](secure-coding-standards.md#review-records) |
| Scanning coverage | Quarterly | @ainetx | [Coverage review](scanning-coverage.md#4-how-results-are-reviewed) |
| Release artifact checks | Quarterly | CI and release maintainers | [Release checks](../RELEASING-ARTIFACTS.md#checking-the-newest-release-of-each-class) |

## 14. Repository Scaffolding — Gears CLI

Gears provide a CLI tool for scaffolding new repositories that automatically inherit the platform's security posture:

| Inherited Configuration | Description |
|---|---|
| **Compiler configuration** | `rust-toolchain.toml`, workspace lint rules (`#[deny(warnings)]`, 90+ Clippy rules at deny level), `unsafe_code = "forbid"` |
| **Custom architecture lints** | Architectural boundary enforcement (DE01xx–DE13xx series), GTS validation (DE09xx), run via `cargo gears lint` |
| **Makefile targets** | `make deny` (cargo-deny), `make fuzz` (continuous fuzzing), `make safety` (full suite) |
| **cargo-deny configuration** | `deny.toml` with RustSec advisory checks, license allow-lists, source restrictions |

This ensures every new service or gear repository starts with the same defense-in-depth baseline described in this document, eliminating configuration drift across the platform.

## 15. Zero-Trust Architecture Support (NIST SP 800-207 / SP 800-207A)

> Source: [NIST SP 800-207](https://doi.org/10.6028/NIST.SP.800-207) | [NIST SP 800-207A](https://csrc.nist.gov/pubs/sp/800/207/a/final) | [`docs/arch/authorization/`](../arch/authorization/) | [`toolkit-security`](../../libs/toolkit-security/) | Sections 2-5 and 9

### Can Gears Be Used to Build a ZTA-Aligned Service?

**Yes.** Gears provide the application-level architecture and enforcement primitives needed to build a service aligned with NIST SP 800-207 and SP 800-207A: explicit authentication posture, request identity, PDP/PEP authorization, tenant- and resource-scoped data access, workload identity, protected egress, and structured telemetry. A service built on the guarded path can evaluate access per request without relying on network location.

NIST SP 800-207 describes an architecture rather than a product certification program. Consequently, “ZTA-compliant” is a property of the **implemented service and its deployment**, not of a Rust library in isolation. Gears make that architecture practical and reusable; the ISV using gears supplies organization-specific identity, policy, tenant, and resource semantics, while the deployment supplies network and operational controls.

The resolver and plugin model is a deliberate design choice, not a missing security feature. Different products built on Gears will use different identity providers, policy engines, tenant directories, and resource-group sources. Gears standardize the contracts and the enforcement mechanisms; ISVs then choose or implement plugins that connect those standardized contracts to their own sources of truth.

### Framework, ISV, and Deployment Responsibilities

| Layer | Gears framework provides | ISV / service provides | Deployment provides |
|---|---|---|---|
| **Tenant identity** | `OperationBuilder` requires every route to declare `.authenticated()` or `.anonymous()`; AuthN middleware creates a request-scoped `SecurityContext` | AuthN plugin configuration or implementation for the chosen IdP, claim mapping, token scopes, and explicit review of anonymous APIs | IdP availability, key rotation, issuer/audience policy, and production configuration with authentication enabled |
| **Authorization policy** | AuthZEN-style resolver contract, `PolicyEnforcer`, fail-closed constraint compilation, and `AccessScope` | AuthZ plugin or policy-service integration; resource/action model; RBAC, ABAC, ReBAC, or hybrid policies; calls to `PolicyEnforcer` at sensitive operations | Reliable PDP operation, policy administration, change control, and emergency revocation procedures |
| **Tenant and group information** | Tenant Resolver and resource-group contracts, hierarchy/barrier predicates, PEP capability negotiation | Tenant Resolver plugin and authoritative tenant/group mappings appropriate to the product | Availability, freshness, and integrity of directory/projection data |
| **Data enforcement** | `Scopable`, Secure ORM typestate, private raw connection, scoped select/update/delete/insert paths, and deny-all scope semantics | Correct entity scope declarations; use of the PDP-derived scope; explicit justification and tests for global entities, system jobs, and `allow_all()` | Database identity, backup/access controls, encryption, and operational monitoring |
| **Workload identity** | Separate platform plane with `PlatformSecurityContext`; bootstrap-selected `InternalAuthenticator` with shared-secret and Kubernetes TokenReview providers; HTTP/gRPC internal-token propagation | Selection and configuration of a production-appropriate provider; workload authorization in platform-only handlers and for tenant-plane east-west calls | ServiceAccount lifecycle or equivalent workload identity, protected transport, and optional mesh identity |
| **Egress** | OAGW authorization, tenant/subject credential isolation, TLS-by-default upstream policy, SSRF controls, rate limits, and observability | Route external integrations through OAGW and define allowed upstreams/plugins | Block direct egress and enforce DNS, firewall, proxy, and certificate policy |
| **Engineering controls** | `cargo gears lint`/Dylint, Clippy secure-query restrictions, Rust type-state/macros, tests, fuzzing, and dependency policy | Keep the checks enabled, minimize documented skips, add service-specific deny-all/two-tenant tests, and review lint exceptions | Make the checks mandatory in CI and protect the release path |
| **Telemetry and posture** | Structured logs, metrics, tracing, canonical errors, and secret-redacting types | Security decision/audit events and policy-relevant application signals | Central retention, correlation/SIEM, alerting, device/workload posture sources, and incident response |

Platform authentication uses an `InternalAuthenticator` that is selected at bootstrap by configuration. It does not use GTS plugin discovery. Platform authentication protects discovery itself (DirectoryService and global GTS registration), so using discovery to find the authenticator would create a circular dependency ([ADR-0008](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)). Kubernetes TokenReview validates the token only. It does not encrypt the connection, so remote calls still need TLS or mTLS.

### Coverage of the SP 800-207 Tenets

| # | NIST SP 800-207 tenet | Gears capability | What completes the tenet in a service |
|---|---|---|---|
| 1 | All data sources and computing services are resources | GTS resource types, versioned service/plugin contracts, `ResourceType` descriptors, and scopable entities provide a consistent resource model | Inventory the protected services and data, assign resource/action identifiers, and define policy for global as well as tenant-scoped resources. NIST does not require every internal ORM table to be a separately exposed policy resource. |
| 2 | All communication is secured regardless of network location | TLS-capable toolkit clients; OAGW rejects cleartext upstreams by default and FIPS builds reject its insecure opt-out | Terminate inbound TLS, protect remote inter-service traffic with mTLS or an equivalent protected channel (see requirement 7), route external egress through OAGW, and prevent bypass with network policy. |
| 3 | Access is granted per session or request | Protected requests are authenticated into `SecurityContext`; every `PolicyEnforcer` invocation performs a PDP evaluation and returns operation-specific constraints | Invoke the PEP for every sensitive operation, define the intended lifetime of any policy/backend caches, and test that deny-all policy blocks all protected paths. |
| 4 | Access is determined by dynamic policy and attributes | The AuthZ contract carries subject, token scopes, tenant context, resource type/properties, and negotiated tenant/group capabilities; constraints become SQL filters | Implement or select the vendor AuthZ plugin and policy source. This ISV-controlled policy is the expected extension point for roles, relationships, risk, time, device posture, and product-specific attributes. |
| 5 | Integrity and security posture of assets are monitored | Source/build posture controls include Dylint (via `cargo gears`), Clippy, dependency checks, scanners, fuzzing, and review automation; runtime telemetry can carry additional signals | Integrate deployment/device/workload posture sources and decide how those signals affect policy. CI posture alone is not runtime asset posture. |
| 6 | Authentication and authorization are dynamic and strictly enforced before access | Protected routes reject invalid identity; the PEP yields no grant for deny, timeout/transport failure, missing required constraints, or unsupported constraints; Secure ORM applies accepted scope to data access | Keep production AuthN/workload-auth configured, use the guarded path for every entry point (HTTP, gRPC, local client, worker), and map failures without accidentally granting access. |
| 7 | Telemetry is collected to improve security posture | OpenTelemetry-compatible traces/metrics, structured logging, canonical errors, and gateway/resolver instrumentation provide the collection foundation | Centralize immutable decision/audit records (see requirement 9), correlate identity-policy-resource outcomes, alert on anomalies, and feed reviewed findings or live risk signals back into policy. |

SP 800-207A’s identity tier maps to Gears’ tenant and platform planes. Select the plane by the operation's tenant scope, not by the caller's user or system role ([ADR-0008](../arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)):

- **Tenant-scoped operations** use `SecurityContext` and tenant AuthZ. This includes background tasks and service-to-service calls that read or write tenant data (for example, with an S2S client-credentials token).
- **Non-tenant platform operations** use `PlatformSecurityContext`. Examples are DirectoryService registration, heartbeats, and global GTS type registration.

AuthN, AuthZ, and Tenant Resolver plugins let ISVs bind the tenant plane to their own identity and policy infrastructure. The bootstrap-selected `InternalAuthenticator` binds the platform plane to the workload identity source. The SP 800-207A network tier remains composable with a reverse proxy, service mesh, Kubernetes network policy, or equivalent platform controls.

### Requirements for a ZTA-Aligned Gears Service

1. **Model the protection surface** — inventory APIs, local clients, background tasks, data sources, resource types, actions, tenants, groups, and trust boundaries.
2. **Configure tenant AuthN** — keep API Gateway authentication enabled, retain fail-closed route defaults, connect an AuthN plugin to the production IdP, and explicitly justify every `.anonymous()` route.
3. **Provide dynamic policy** — implement or select an AuthZ plugin/PDP and define policies using the service’s resource/action model, tenant hierarchy, groups, token scopes, and any required posture attributes.
4. **Enforce at every tenant-scoped path** — pass `SecurityContext` through public and local clients, call `PolicyEnforcer` before sensitive work, and pass the resulting `AccessScope` into Secure ORM operations. Cover in-process calls and workers as well as REST routes. Platform operations use `PlatformSecurityContext` and workload authorization instead. Do not pass a platform context to the tenant `PolicyEnforcer`. Do not create a tenant context with a nil tenant ID for platform work.
5. **Prove tenant isolation** — derive `Scopable` where row-level controls apply; test at least two tenants, deny-all policy, cross-tenant reads/writes, global entities, group/hierarchy predicates, and every justified `AccessScope::allow_all()` path.
6. **Configure workload identity and authorization** — authenticate remote platform-plane calls and require `PlatformSecurityContext` in platform-only handlers. Prefer per-workload Kubernetes TokenReview or an equivalent identity over the shared-secret development provider. For tenant-plane east-west calls, the receiving service must also check that the calling workload may perform the operation. A valid tenant token does not prove this. Keep this workload check separate from tenant authorization.
7. **Protect communications** — enforce inbound TLS and protected inter-service transport; route external traffic through OAGW; leave cleartext upstreams disabled; prevent direct egress at the deployment layer. A channel other than mTLS counts as equivalent only if it meets these conditions:
   - It protects integrity and confidentiality and authenticates each peer workload.
   - Local IPC (for example, a Unix socket) is equivalent only when each workload has its own OS identity. File permissions cannot tell apart workloads that share one OS user. [ADR-0006](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md) allows plain UDS between gears that share a UID as a trusted single-node mode. That mode cannot detect a compromised sibling workload, so it does not meet this requirement.
   - If a service mesh terminates mTLS, the application must receive the verified peer identity from the proxy over a trusted path. The proxy must remove any client-supplied copy of that identity.
   - The application port must not be reachable around the proxy. Bind it to localhost or block it with network policy.
8. **Protect credentials and keys** — use production credential-store and key-management backends, least-privilege access, rotation, and audit rather than static development plugins. Define revocation explicitly:
   - Issuing a replacement certificate does not revoke the previous one. Revoke it, and reject renewal for revoked credentials.
   - Removing a workload from the directory does not block calls to an endpoint it already knows. Revoke its credential as well.
   - Set a maximum delay for revoked access to stop, including existing connections and streams. The TokenReview cache can accept a revoked token until its cached result expires (30 s by default, 5 min at most). Streams that were authorized when they opened keep running until the service closes them.
9. **Operationalize telemetry and posture** — retain AuthN/AuthZ/workload/OAGW decisions centrally, alert on failures and anomalies, and integrate runtime posture or step-up signals when the threat model requires them. Audit records must:
   - Cover rejected requests, TLS handshake failures, request cancellation, and stream termination, not only successful calls.
   - Record the workload decision, the tenant decision, and the operation result as separate fields. A workload allow does not prove tenant authorization.
   - Follow a defined policy when audit storage is unavailable: either reject the operation (fail closed) or buffer records with a stated loss limit and an alert.
10. **Make validation mandatory** — run Clippy, `cargo gears lint --dylint` (use `--strict` when warning-level rules must fail the build), security/dependency checks, and service-specific security tests in protected CI. Review every `Gears.toml` skip, `dylint.toml` allow-list, lint suppression, and auth-disabled configuration.

### What Is Not Automatic

- `cargo gears` currently enforces many architectural and security-adjacent rules, including direct-`sqlx` prohibition, layer boundaries, plugin contract conventions, and GTS correctness. Its published rules do not yet perform whole-program proof that every sensitive method calls `PolicyEnforcer`, consumes the returned scope, or routes egress through OAGW.
- `OperationBuilder` makes route authentication posture explicit at compile time, but an authenticated route still needs the service’s resource/action authorization check.
- Secure ORM makes scoped access the guarded path, but global resources and system/background operations still need an explicit authorization design. Broad scopes are possible by design for legitimate privileged operations and must be reviewed and tested.
- Plugins deliberately leave IdP, PDP policy semantics, and tenant/group sources under ISV control. A permissive plugin or policy produces a permissive service even though the framework is functioning correctly.
- Development configurations may disable authentication or use static/shared-secret plugins. They are not a production ZTA baseline.
- Inbound TLS, inter-workload mTLS, network segmentation, direct-egress prevention, runtime device/workload posture, centralized audit retention, and incident response are deployment capabilities, as is normal for an application framework.
- Tenant-plane calls carry only the tenant token. The toolkit does not yet give the receiving service a verified identity of the calling workload, so workload authorization for these calls (requirement 6) needs mesh mTLS or an equivalent deployment control.
- The integrated SPIFFE workload identity flow is not implemented. `toolkit-http` clients can already present a client certificate (`TlsConfig.client_auth`), and `PlatformIdentity::Spiffe` is reserved. What is missing is certificate issuance and rotation, peer identity checks on the receiving side, and workload policy enforcement based on that identity. A SPIFFE URI alone does not make a service compatible with the SPIFFE Workload API. Closing this gap needs a separate implementation design that covers initial trust, enrollment, peer identity checks, certificate renewal, and revocation. [ADR-0006](../arch/toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md) sets the direction, and the [ModKit zero-trust design](https://github.com/MikeFalcon77/modkit-zero-trust/blob/main/modkit_zero_trust.MD) is a starting point. The controls in that design are proposed, not implemented.

## 16. Opportunities for Improvement

The following areas have been identified for future hardening:

1. **FIPS-140-3 — non-TLS crypto cleanup** — the `--features fips` build routes the **TLS data plane** through a CMVP-validated module on Linux, macOS, and Windows (see §9). Open items, tracked in the [FIPS PRD §13](fips/PRD.md#13-open-questions):
   - **TODO-7** — JWT signature validation (`jsonwebtoken`) currently uses `ring` / non-FIPS `aws-lc-rs`. Audit the surface and either replace upstream, fork, or restrict JWT to symmetric HMAC. Build-time floor enforced via [`deny-fips.toml`](../../deny-fips.toml) Phase B promotion.
   - **TODO-8** — Runtime Operational Environment validation on Linux + Windows (macOS already has a sysctl-based fail-closed gate). Today OE coverage on Linux + Windows is verified manually per release via CMVP cert search.
   - **TODO-1** — Keychain / NCrypt / HSM-stored private keys for server-side TLS (today's PEM/DER load is acceptable for development and most production deployments where filesystem permissions guard the key).

2. **Secure ORM type-column auto-injection** — the `ScopableEntity` trait supports a `type_col` dimension, but automatic GTS type constraint injection from PDP → `AccessScope` → SQL `WHERE` is under development

3. **Tenant Resolver access-control plugins** — the `Unauthorized` error variant is reserved in the SDK, but no production plugin enforces caller-vs-target authorization (the static plugin allows any caller to query any configured tenant; the single-tenant plugin uses identity matching only). A policy-backed plugin would enforce fine-grained tenant visibility

4. **Security guidelines in spec templates** — add explicit security checklist sections to PRD and DESIGN templates (threat modeling, data classification, authentication requirements per feature)

5. **Security-focused architecture lints** — extend the `DE07xx` series with additional rules:
   - Detecting hardcoded secrets or API keys
   - Enforcing `SecretString` / `SecretValue` for secrets and `PiiString` / `Pii<T>` for personal data
   - Flagging raw SQL string construction
   - Validating `SecurityContext` propagation in gear handlers
   - Detecting a discarded PDP-derived `AccessScope` or an unjustified production `AccessScope::allow_all()`
   - Detecting protected service paths with no `PolicyEnforcer` gate and direct external clients that bypass OAGW

6. **Fuzz target expansion** — implemented targets cover the OData `$filter`, cursor and cursor sort-key parsers, the OAGW request-header sanitizer and the HTML document parser (`fuzz_odata_filter`, `fuzz_odata_cursor`, `fuzz_odata_orderby`, `fuzz_http_proxy_sanitize`, `fuzz_html_parser`); the remaining inputs without a target, and why, are tracked in [fuzz-coverage.md](./fuzz-coverage.md) §4

7. **Kani formal verification** — expand use of the [Kani Rust Verifier](https://model-checking.github.io/kani/) for proving safety properties on critical code paths (`make kani`)

8. **SBOM generation** — add Software Bill of Materials generation to CI for supply-chain transparency

---

*This document is maintained alongside the codebase. For implementation-level security guidelines, see [`guidelines/SECURITY.md`](../../guidelines/SECURITY.md). For the authorization architecture, see [`docs/arch/authorization/DESIGN.md`](../arch/authorization/DESIGN.md).*

## Sources

- [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml), [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`dependabot.yml`](../../.github/dependabot.yml), [`scorecard.yml`](../../.github/workflows/scorecard.yml), [`publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml) — the CI workflows behind §6–§12
- [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml) — the dependency, FIPS and lint policies behind §6–§9
- [`tools/fuzz/`](../../tools/fuzz/) — the fuzz targets behind §10
- [Fuzzing coverage of primary untrusted inputs](./fuzz-coverage.md) — the input-to-target map, crash triage process and crash record
- [`guidelines/SECURITY.md`](../../guidelines/SECURITY.md), [`docs/arch/authorization/DESIGN.md`](../arch/authorization/DESIGN.md) — implementation-level guidance and the authorization design
