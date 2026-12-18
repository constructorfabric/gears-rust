# cf-gears-toolkit-gts

ToolKit integration with the [Global Type System](https://github.com/hypernetix/gts-spec) (GTS). This crate collects Type Schemas and well-known Instances and supplies the platform base types `PluginV1<P>` and `AuthzPermissionV1`.

## What this crate is for

1. **Declare documents in their crate.** Call `toolkit_gts::declare_gts_inventory!()` once at the crate root and use the macros in `toolkit_gts::local` for its schemas and instances.
2. **Assign publication to the owning gear.** In its `#[toolkit::gear(...)]` attribute, list the declaring crates in `gts_publication(crates = [crate, my_sdk])`. Include only crates this gear publishes. Linking an SDK alone does not publish its declarations to a remote registry.
3. **Let the runtime publish the manifest.** The runtime uses the Types Registry SDK to reconcile the declarations and await admission before any application gear enters `init`. This works with both embedded and remote registries. A terminal refusal fails application preparation.

For configuration-dependent documents, add an `entities` builder to `gts_publication`. A gear with only configured documents can use `gts_publication(entities = Self::plugin_instance)`. See [ToolKit startup](../../docs/toolkit_unified_system/08_lifecycle_stateful_tasks.md#startup-sequence).

## Schema templates without registration

`gts_type_schema_template` forwards to the same upstream schema generator as
`gts_type_schema`, preserving its attributes and generated accessors. It emits no
inventory entry or declaration provenance and needs no `declare_gts_inventory!()`.
The type ID in the attribute is still a compile-time literal. The gear's `entities` builder applies the configuration and returns the resulting
document for the runtime to publish.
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

During the inventory migration, `all_inventory_type_schemas()` includes the base schema in the registry's startup seeds. The registry owns the ToolKit base types.

## Declaring a well-known GTS instance

Two separate macros by payload shape:

- **`gts_instance!`** — **typed**, Rust struct literal. Compile-time field/type checking. Preferred.
- **`gts_instance_raw!`** — **raw JSON** object literal containing the full Instance Identifier. Use when the instance has no Rust struct counterpart.

### `gts_instance!` — typed

Pass a struct literal of the conforming Rust type; the compiler checks every field name and type against it. The full Instance Identifier goes in the `id` field as a string literal.

```rust
use toolkit_gts::{AuthzPermissionV1, local::gts_instance};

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
use toolkit_gts::local::gts_instance_raw;

gts_instance_raw!({
    "id": "gts.cf.core.events.topic.v1~cf.core._.audit.v1",
    "description": "Audit log events",
});
```

The raw macro skips Rust field checks. Types Registry validates the submitted instance against its schema during admission.

### Generic base types

For a generic base such as `PluginV1<P>`, use `PluginV1::<DerivedSpec> { …, properties: DerivedSpec }`. Declare the derived schema with `#[toolkit_gts::local::gts_type_schema(base = PluginV1, ...)]`. When the instance depends on configuration, build it with the plugin's `entities` callback. During `init`, the plugin binds its scoped client to the admitted instance ID from `ctx.gts_publication_manifest()?`. See the [static CredStore plugin](../../gears/credstore/v2/plugins/static-credstore-plugin/src/gear.rs).

## Crate-local collectors (publishing your own declarations)

Each crate listed in the owning gear's `crates` array supplies its own collector.

```rust
// lib.rs
toolkit_gts::declare_gts_inventory!();

// anywhere in the crate: the same input as the crate-root macros
#[toolkit_gts::local::gts_type_schema(/* ... */)]
pub struct MySpecV1;
toolkit_gts::local::gts_instance_raw!({ "id": "...", /* ... */ });
```

The crate exports `gts_declarations() -> Vec<(String, String)>` with each GTS ID and its JSON text. ToolKit merges the listed collectors when building the gear's manifest. Canonically equal duplicates collapse to one entry. Key order is immaterial, but number spelling is significant (`-0.0` differs from `0.0`). Conflicting declarations report both origins. A `local` macro without the crate-root declaration fails to compile.

Published crates must use `local` macros throughout. Otherwise `gts_declarations()` panics
with the omitted IDs and migration hint. Other crates' global declarations are unaffected.

## Boundary with `types-registry`

During migration the `local` macros also submit to the process-wide inventory. The legacy crate-root declaration macros submit only to that inventory. In its own `init`, Types Registry can seed declarations linked into its binary through `all_inventory_type_schemas()` and `all_inventory_instances()`. A remote registry cannot see another process's inventory.

This compatibility path ends at T42. After the migration, the registry seeds its control-plane types, the ToolKit base types and its configured `entities`. Application declarations belong to the owning gear's manifest. See [Types Registry startup reconciliation](../../gears/system/types-registry/docs/DESIGN.md#inventory-and-startup-reconciliation).
