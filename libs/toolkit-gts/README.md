# cf-gears-toolkit-gts

ToolKit integration with the [Global Type System](https://github.com/hypernetix/gts-spec) (GTS). Provides a process-wide link-time **inventory** of GTS Type Schemas and well-known Instances, proc-macros that populate it, and a small set of shipped platform base types (`PluginV1<P>`, `AuthzPermissionV1`).

## What this crate is for

- **Link-time inventory** — any `#[gts_type_schema(...)]`-annotated struct or `gts_instance!` declaration, in any crate linked into the process, lands in a shared `inventory`-based collector. `types-registry::init()` reads the collector and registers everything before publishing its client. No per-gear registration code is required for entries known at compile time.
- **Platform base types** — this crate also ships the handful of shipped base Type Schemas that many gears need directly: `PluginV1<P>` (base of every toolkit plugin instance) and `AuthzPermissionV1` (base of every authorization permission).

Gear-specific declarations use the inventory macros below, or the crate-local
macros when their gear owns publication. Configured-only schemas use
`gts_type_schema_template` to generate their document without joining either
inventory; the caller includes the configured document in its startup manifest.

## Schema templates without registration

`gts_type_schema_template` forwards to the same upstream schema generator as
`gts_type_schema`, preserving its attributes and generated accessors. It emits no
inventory entry or declaration provenance and needs no `declare_gts_inventory!()`.
The type ID in the attribute is still a compile-time literal. Applying runtime
configuration and publishing the resulting document remain the caller's work.
Consumers depend on `toolkit-gts`, not directly on `gts-macros`.

```rust
#[toolkit_gts::gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("example.core.app.configured.v1~"),
    description = "Configured-only schema template",
    properties = "id,payload",
    base = true
)]
pub struct ConfiguredV1<P> {
    pub id: toolkit_gts::GtsInstanceId,
    pub payload: P,
}

let schema = ConfiguredV1::<()>::gts_schema_with_refs_as_string();
```

## Adding a platform base Type Schema (inside this crate)

1. Create a new file, e.g. `src/role.rs`.
2. Annotate a struct with `#[gts_type_schema(type_id = "...", ...)]`:

   ```rust
   use crate::gts_type_schema;

   #[gts_type_schema(
       type_id = "gts.cf.core.authz.role.v1~",
       description = "Authorization role",
       properties = "name,permissions,display_name"
   )]
   pub struct RoleV1 {
       pub name: String,
       pub permissions: Vec<String>,
       pub display_name: String,
   }
   ```
3. Add `mod role;` (and optional `pub use role::RoleV1;`) to `lib.rs`.

`all_inventory_type_schemas()` picks it up automatically — no edits to central lists.

## Declaring a well-known GTS instance

Two separate macros by payload shape:

- **`gts_instance!`** — **typed**, Rust struct literal. Compile-time field/type checking. Preferred.
- **`gts_instance_raw!`** — **raw JSON** object literal containing the full Instance Identifier. Use when the instance has no Rust struct counterpart.

### `gts_instance!` — typed

Pass a struct literal of the conforming Rust type; the compiler checks every field name and type against it. The full Instance Identifier goes in the `id` field as a string literal.

```rust
use toolkit_gts::{AuthzPermissionV1, gts_instance};

gts_instance! {
    AuthzPermissionV1 {
        id: "gts.cf.toolkit.authz.permission.v1~cf.am._.tenant_create.v1",
        resource_type: "gts.cf.core.am.tenant.*".to_owned(),
        action: "create".to_owned(),
        display_name: "Tenant creation".to_owned(),
    }
}
```

The struct literal must contain exactly one of `id` / `gts_id` / `gtsId` as a string literal. Upstream `gts_macros::gts_instance!` emits a compile-time assertion that the literal's prefix matches `<AuthzPermissionV1 as GtsSchema>::SCHEMA_ID` exactly (typo in the prefix → build error, not silent runtime mismatch) and rewrites the literal into a `GtsInstanceId` value before constructing the struct. The struct is then serialised via `serde_json::to_value`. Typos in field names, wrong field types, missing required fields — all compile errors.

**Optional — typed runtime accessor via `#[gts_static(NAME)]`:**

```rust
gts_instance! {
    #[gts_static(CHAT_READ_PERM)]
    AuthzPermissionV1 {
        id: "gts.cf.toolkit.authz.permission.v1~cf.mini_chat._.chat_read.v1",
        resource_type: /* ... */,
        action: /* ... */,
        display_name: /* ... */,
    }
}

// Elsewhere:
let p: &AuthzPermissionV1 = &CHAT_READ_PERM;
println!("{}", p.resource_type);
```

`pub static CHAT_READ_PERM: LazyLock<AuthzPermissionV1>` is emitted alongside the normal inventory submission. Opt-in: omit `#[gts_static(...)]` and only the inventory entry is emitted.

### `gts_instance_raw!` — raw JSON

Use when the payload does not correspond to a single canonical Rust struct. Pass a single brace-delimited JSON object literal — its top-level `"id"` key holds the full Instance Identifier.

```rust
use toolkit_gts::gts_instance_raw;

gts_instance_raw!({
    "id": "gts.cf.core.events.topic.v1~cf.core._.audit.v1",
    "name": "audit",
    "description": "Audit log events",
});
```

No compile-time field checking — validation happens at `types-registry::switch_to_ready()` via full JSON Schema validation.

### Generic base types

Some base types (e.g. `PluginV1<P>`) are generic over a derived-spec `P: GtsSchema`. Spell such instances with turbofish — `PluginV1::<DerivedSpec> { …, properties: DerivedSpec }`. The derived spec is declared with `#[gts_macros::struct_to_gts_schema(base = PluginV1, ...)]` in the owning gear and, when its `properties` depend on config, returned by the gear's `gts_publication(entities = …)` function, which the runtime publishes with the rest of the gear's manifest before `init()`.

## Crate-local collectors (publishing your own declarations)

A gear that publishes its declarations to a remote `types-registry` needs to know which are
its own. Such a crate opts in, without changing any other crate:

```rust
// lib.rs
toolkit_gts::declare_gts_inventory!();

// anywhere in the crate: the same input as the crate-root macros
#[toolkit_gts::local::gts_type_schema(/* ... */)]
pub struct MySpecV1;
toolkit_gts::local::gts_instance_raw!({ "id": "...", /* ... */ });
```

For a schema stored as JSON or a payload built by an existing function, register
the builder directly. The first argument is a constant ID. The second is a
function or non-capturing closure that returns the complete document.

```rust
use toolkit_gts::local::{gts_instance_from_fn, gts_type_schema_raw};

gts_type_schema_raw!(WIDGET_TYPE, || include_str!("../schemas/widget.json").to_owned());
gts_instance_from_fn!(DEFAULT_WIDGET_ID, default_widget);
```

The schema builder returns a `String` containing the original JSON including
`$id`. Its type ID must end in `~`. The instance builder returns a
`serde_json::Value` with an `id` matching the declared instance ID. A mismatch
panics when the collector reads the payload. The macro derives the type ID
from the instance ID through the last `~`.

The `local` macros submit each declaration to the crate's own collector and to the
process-wide inventory, so an embedded registry still seeds it. The crate then exports
`gts_declarations() -> Vec<(String, String)>` — `(GTS id, JSON text)`, std types only. A gear
merges its crates' declarations with `toolkit_gts::local::merge_declarations`, which sorts them,
keeps one of canonically equal duplicates (`same_canonical_content`: key order aside, number
spelling kept, so `-0.0` ≠ `0.0`) and reports every conflicting id with both origins. The
crate-root macros keep their process-wide-only behaviour; crates that do not opt in need no
change. A `local` macro without the declaration fails to compile ("could not find
`__toolkit_gts_inventory` in the crate root").

Published crates must use `local` macros throughout. Otherwise `gts_declarations()` panics
with the omitted IDs and migration hint. Other crates' global declarations are unaffected.

## Boundary with `types-registry`

- A gear publishes the crates it owns: it lists them in `gts_publication(crates = [...])`, and the runtime publishes their collectors (`gts_declarations()`) to the registry, in this process or a remote one, before application `init`. This is the only path to a registry in another process.
- `types-registry` is **content-agnostic**. For now it also seeds the process-wide inventory (`all_inventory_type_schemas()` / `all_inventory_instances()`) of its own process; this is transitional and ends once every declaring gear publishes. It never names specific types. A system gear starts before publication and cannot publish, so its declarations belong in this crate, whose types the registry seeds (`ClusterPluginSpecV1`).
