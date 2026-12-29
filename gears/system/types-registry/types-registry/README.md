# Types Registry Gear

GTS entity registration, storage, validation, and REST API endpoints for Gears.

## Overview

The `types-registry` gear provides:

- **Two-phase registration**: Configuration phase (no validation) → Production phase (full validation)
- **GTS entity storage**: In-memory storage using `gts-rust` (Phase 1–2). Phase 3: own DB-backed persistent storage with saga coordination with RG for hierarchy rules (see [RG DESIGN.md](../../resource-group/docs/DESIGN.md#architecture-evolution-rg-as-persistent-storage-for-types-registry))
- **REST API**: Endpoints for registering, listing, and retrieving GTS entities
- **ClientHub integration**: Other gears access via `hub.get::<dyn TypesRegistryClient>()?`

## Usage

### Via ClientHub (Rust)

```rust
use types_registry_sdk::TypesRegistryClient;

// Get the client from ClientHub
let client = hub.get::<dyn TypesRegistryClient>()?;

// Register entities
let results = client.register(&ctx, entities).await?;

// List entities with filtering
let query = ListQuery::default().with_vendor("acme");
let entities = client.list(&ctx, query).await?;

// Get a single entity
let entity = client.get(&ctx, "gts.acme.core.events.user_created.v1~").await?;
```

### Via REST API

```bash
# Register entities
POST /types-registry/v1/entities
Content-Type: application/json

{
  "entities": [
    {
      "$id": "gts://gts.acme.core.events.user_created.v1~",
      "type": "object",
      "properties": { "userId": { "type": "string" } }
    }
  ]
}

# List entities
GET /types-registry/v1/entities?vendor=acme&kind=type

# Get entity by ID
GET /types-registry/v1/entities/gts.acme.core.events.user_created.v1~
```

## Configuration

```yaml
types_registry:
  entity_id_fields:
    - "$id"
    - "gtsId"
    - "id"
  schema_id_fields:
    - "$schema"
    - "gtsTid"
    - "type"
```

## Core GTS Types

The types-registry gear automatically registers core GTS types during initialization.
These are framework-level types that other gears depend on:

| GTS ID | Description |
|--------|-------------|
| `gts.cf.toolkit.plugins.plugin.v1~` | Base plugin schema for all plugin systems |

This ensures that when gears register their derived schemas (e.g., plugin-specific types),
the base types are already available for validation.

## Two-Phase Registration

1. **Configuration Phase**: Entities are stored in temporary storage without full validation
2. **Production Phase**: Call `switch_to_production()` to validate all entities and move to persistent storage

```rust
// During gear initialization (configuration phase)
registry.register(&ctx, entities).await?;

// When ready for production
gear.switch_to_production()?;
```

## Testing

Use the SDK's [`MockTypesRegistry`](../types-registry-sdk/README.md#testing-test-util)
to test how a consumer handles registry data and errors. To check whether the
registry accepts a gear's manifest, enable the real registry fixture in the
gear's `Cargo.toml`.

```toml
[dev-dependencies]
types-registry = { workspace = true, features = ["test-util"] }
```

Each `TestRegistry` starts with its own in-memory SQLite database and admission
workers. Supply only the platform base types the gear needs. Pass `&[]` to
start empty. Given the gear's `GtsManifest`, a publication test can use

```rust
use types_registry::testing::TestRegistry;

let registry = TestRegistry::new(&["gts.cf.toolkit.authz.permission.v1~"]).await?;
registry.publish_manifest(&manifest).await?;
registry.verify_active(&manifest).await?;
```

The registry uses the default configuration. `TestRegistry::with_config` takes
another one, for documents a deployment admits only by configuration, such as a
`registration_policy` that opens a namespace to another vendor.

For a missing dependency, use `reconcile_until_stalled` to inspect the report.
Keep the fixture alive while using its `platform()` client. Dropping the
fixture stops the workers.

```bash
cargo test -p cf-gears-types-registry --features test-util --lib testing::tests
```
