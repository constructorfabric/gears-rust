# Gear Layout and SDK Pattern

## Gear Naming Convention

**All gear names MUST use kebab-case** (lowercase with hyphens).

- **Correct**: `file-parser`, `simple-user-settings`, `api-gateway`, `types-registry`
- **Incorrect**: `file_parser` (snake_case), `FileParser` (PascalCase), `fileParser` (camelCase)

This naming convention is **enforced at multiple levels**:
1. **Folder names**: Validated by `make validate-gear-names` (runs in CI, blocks compilation)
2. **Gear attribute**: Enforced by the `#[toolkit::gear]` macro at compile time

Gear names:
- Must contain only lowercase letters (a-z), digits (0-9), and hyphens (-)
- Must start with a lowercase letter
- Must not end with a hyphen
- Must not contain consecutive hyphens or underscores

## Canonical layout (DDD-light)

Place each gear under `gears/<name>/`:

```
gears/<name>/
  ├─ <name>-sdk/                     # public API surface for consumers (traits, models, errors)
  │  ├─ Cargo.toml
  │  └─ src/
  │     ├─ lib.rs
  │     ├─ client.rs|api.rs          # ClientHub trait(s)
  │     ├─ models.rs                 # transport-agnostic models (no REST specifics)
  │     └─ errors.rs                 # transport-agnostic errors
  └─ <name>/                         # gear implementation
     ├─ Cargo.toml
     └─ src/
        ├─ lib.rs                    # re-exports SDK types + gear struct
        ├─ gear.rs                 # main struct + Gear/Db/Rest/Stateful impls
        ├─ config.rs                 # typed config (optional)
        ├─ api/
        │  └─ rest/
        │     ├─ dto.rs              # HTTP DTOs (serde/utoipa) — REST-only types
        │     ├─ handlers.rs         # Axum handlers (web controllers)
        │     └─ routes.rs           # route & OpenAPI registration (OperationBuilder)
        ├─ domain/                   # internal business logic
        └─ infra/                    # “low-level”: DB, system, IO, adapters
           └─ storage/
              ├─ entity.rs           # e.g., SeaORM entities / SQL mappings
              ├─ mapper.rs           # entity <-> SDK conversions (From impls)
              └─ migrations/
                 ├─ mod.rs
                 └─ initial_001.rs
```

### Notes

- Handlers may call `domain::service` directly.
- For simple internal gears you may re-export domain models via the gear crate `lib.rs`.
- Gear crates host local client adapters that implement SDK traits; consumers resolve them via `ClientHub`.
- Infra uses SeaORM via the secure ORM layer (`SecureConn`) to enforce scoping. Gears cannot access raw database connections—they provide migration definitions that the runtime executes.

## Data Types Naming Matrix

Use the following naming matrix for data types across layers:

| Operation              | DB Layer (SeaORM)<br/>`src/infra/storage/entity/` | Domain Layer (SDK)<br/>`<gear>-sdk/src/models.rs` | API Request (in)<br/>`src/api/rest/dto.rs`      | API Response (out)<br/>`src/api/rest/dto.rs`                                                    |
|------------------------|----------------------------------------------------------|-----------------------------------------------------------|-------------------------------------------------|-------------------------------------------------------------------------------------------------|
| Create                 | ActiveModel                                              | NewUser                                                   | CreateUserRequest                               | UserResponse                                                                                    |
| Read/Get by id         | UserEntity                                               | User                                                      | Path params (id)                                | UserResponse                                                                                    |
| List/Query             | UserEntity (rows)                                        | User (Vec/iterator)                                       | ListUsersQuery (filter+page)                    | UserListResponse or Page\<UserView\>                                                            |
| Update (PUT, full)     | UserEntity (update query)                                | UpdatedUser (optional)                                    | UpdateUserRequest                               | UserResponse                                                                                    |
| Patch (PATCH, partial) | UserPatchEntity (optional)                               | UserPatch                                                 | PatchUserRequest                                | UserResponse                                                                                    |
| Delete                 | (no payload)                                             | DeleteUser (optional command)                             | Path params (id)                                | NoContent (204) or DeleteUserResponse (rare)                                                    |
| Search (text)          | UserSearchEntity (projection)                            | UserSearchHit                                             | SearchUsersQuery                                | SearchUsersResponse (hits + meta)                                                               |
| Projection/View        | UserAggEntity / UserSummaryEntity                        | UserSummary                                               | (n/a)                                           | UserSummaryView                                                                                 |

Notes:
- Keep all transport-agnostic types in the SDK crate. Handlers and DTOs must not leak into the SDK.
- SeaORM entities live in `src/infra/storage/entity/` folder (one file per entity). Repository implementation goes in `src/infra/storage/repo.rs`.
- All REST DTOs live in `src/api/rest/dto.rs`; provide `From` conversions in `dto.rs` or an optional `mapper.rs`.

## SDK Crate (`<gear>-sdk`)

**Purpose**: Transport-agnostic public API for consumers. Only one dependency needed.

### SDK `src/lib.rs` template

```rust
//! <YourGear> SDK
//!
//! This crate provides the public API:
//! - `<YourGear>Client` trait for inter-gear communication
//! - Model types (`User`, `NewUser`, etc.)
//! - Error type (`<YourGear>Error`)
//!
//! Consumers obtain the client from `ClientHub`:
//! ```ignore
//! let client = hub.get::<dyn YourGearClient>()?;
//! ```

#![forbid(unsafe_code)]

pub mod api;
pub mod errors;
pub mod models;

// Re-export main types at crate root
pub use api::YourGearClient;
pub use errors::YourGearError;
pub use models::{NewUser, User, UserPatch, UpdateUserRequest};
```

### SDK `src/models.rs` (transport-agnostic)

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub email: String,
    pub display_name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewUser {
    pub id: Option<Uuid>,
    pub tenant_id: Uuid,
    pub email: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserPatch {
    pub email: Option<String>,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateUserRequest {
    pub id: Uuid,
    pub patch: UserPatch,
}
```

### SDK `src/errors.rs` (transport-agnostic)

```rust
#[derive(Error, Debug, Clone)]
pub enum UsersInfoError {
    #[error("User not found: {id}")]
    NotFound { id: Uuid },

    #[error("User with email '{email}' already exists")]
    Conflict { email: String },

    #[error("Validation error: {message}")]
    Validation { message: String },

    #[error("Internal error")]
    Internal,
}

// Convenience constructors
impl UsersInfoError {
    pub fn not_found(id: Uuid) -> Self { Self::NotFound { id } }
    pub fn conflict(email: String) -> Self { Self::Conflict { email } }
    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation { message: message.into() }
    }
    pub fn internal() -> Self { Self::Internal }
}
```

### SDK `src/api.rs` (ClientHub trait)

```rust
use async_trait::async_trait;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::{
    errors::UsersInfoError,
    models::{NewUser, UpdateUserRequest, User},
};
use toolkit_odata::{ODataQuery, Page};

/// Public API trait for users-info gear.
///
/// All methods require SecurityContext for authorization.
/// Obtain via ClientHub: `hub.get::<dyn UsersInfoClientV1>()?`
#[async_trait]
pub trait UsersInfoClientV1: Send + Sync {
    /// Get a user by ID
    async fn get_user(&self, ctx: &SecurityContext, id: Uuid) -> Result<User, UsersInfoError>;

    /// List users with cursor-based pagination
    async fn list_users(
        &self,
        ctx: &SecurityContext,
        query: ODataQuery,
    ) -> Result<Page<User>, UsersInfoError>;

    /// Create a new user
    async fn create_user(
        &self,
        ctx: &SecurityContext,
        new_user: NewUser,
    ) -> Result<User, UsersInfoError>;

    /// Update a user
    async fn update_user(
        &self,
        ctx: &SecurityContext,
        req: UpdateUserRequest,
    ) -> Result<User, UsersInfoError>;

    /// Delete a user by ID
    async fn delete_user(&self, ctx: &SecurityContext, id: Uuid) -> Result<(), UsersInfoError>;
}
```

## Gear Crate (`<gear>`)

### Gear `src/lib.rs` template

```rust
//! <YourGear> Gear Implementation
//!
//! The public API is defined in `<your-gear>-sdk` and re-exported here.

// === PUBLIC API (from SDK) ===
pub use <your_gear>_sdk::{
    YourGearClient, YourGearError,
    User, NewUser, UserPatch, UpdateUserRequest,
};

// === MODULE DEFINITION ===
pub mod gear;
pub use gear::YourGear;

// === INTERNAL MODULES ===
#[doc(hidden)]
pub mod api;
#[doc(hidden)]
pub mod config;
#[doc(hidden)]
pub mod domain;
#[doc(hidden)]
pub mod infra;
```

### Gear `src/gear.rs` (registration + capabilities)

```rust
// A co-located `foo` starts first because its contract is consumed; `after`
// orders without a contract. Neither links the other gear into the binary.
#[toolkit::consumes(contract = foo_sdk::FooApi, from = "foo")]
#[toolkit::gear(
    name = "my-gear",
    after = ["bar"],
    capabilities = [db, rest, stateful, /* rest_host if you own the HTTP server */],
    client = my_gear_sdk::MyGearApi,
    ctor = MyGear::new(),
    lifecycle(entry = "serve", stop_timeout = "30s", await_ready)
)]
pub struct MyGear {
    /* fields */
}
```

Clients must be registered explicitly in `init()`: `ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(api)`.

### Domain types and `#[domain_model]` macro

All `struct` and `enum` types in `domain/` that are visible beyond their own module (`pub`, `pub(crate)`, `pub(super)`, `pub(in ...)`) **must** have the `#[domain_model]` attribute from `toolkit_macros`. Strictly module-private types (no `pub` keyword) are exempt — they never cross a layer boundary, and their fields are still checked for infrastructure leakage by the `DE0301`/`DE0308` domain-layer lints.

#### What it does

The `#[domain_model]` proc-macro attribute enforces Domain-Driven Design (DDD) boundaries at compile time:

1. **Validates field types** — scans all fields (including nested generics like `Option<T>`, `Vec<T>`, `Box<dyn Trait<T>>`) and rejects infrastructure types.
2. **Implements `DomainModel` trait** — marks the type as `impl toolkit::domain::DomainModel`, which can be used for downstream type constraints.
3. **Works on structs and enums** — supports named fields, tuple fields, unit variants, and generics.

#### Why it exists

Without compile-time enforcement, infrastructure types (database connections, HTTP extractors, file handles) can leak into the domain layer, coupling business logic to specific frameworks. The macro catches these violations immediately during `cargo check` / `cargo build`, before code reaches CI.

#### Usage

```rust
use toolkit_macros::domain_model;

#[domain_model]
pub struct Service {
    pub(super) repo: Box<dyn UserRepository>,
}

#[domain_model]
pub enum DomainError {
    NotFound { id: Uuid },
    Validation { message: String },
}
```

#### Forbidden types

The macro rejects the following infrastructure types in field positions:

| Category | Forbidden crates / paths | Examples |
|----------|-------------------------|----------|
| Database frameworks | `sqlx`, `sea_orm` | `sqlx::PgPool`, `sea_orm::DatabaseConnection` |
| HTTP / Web frameworks | `http`, `axum`, `hyper` | `http::StatusCode`, `axum::extract::Request` |
| External service clients | `reqwest`, `tonic` | `reqwest::Client`, `tonic::Request` |
| File system | `std::fs`, `tokio::fs` | `std::fs::File`, `tokio::fs::File` |
| DB-specific type names | — | `PgPool`, `MySqlPool`, `SqlitePool`, `DatabaseConnection` (any path) |

Forbidden types are also caught inside generics: `Option<http::StatusCode>`, `Vec<sea_orm::Value>`, `Box<dyn Iterator<Item = http::StatusCode>>` are all rejected.

#### Allowed types

Standard library types, domain types, and SDK types are allowed:

- `String`, `i32`, `bool`, `Uuid`, `DateTime<Utc>`
- `Vec<T>`, `Option<T>`, `HashMap<K, V>`, `Arc<T>`, `Box<T>`
- `std::collections::*`, `std::sync::*` (only `std::fs` is forbidden)
- SDK trait objects: `Box<dyn UserRepository>`, `Arc<dyn MyClient>`
- Your own domain types: `domain::Request`, `domain::StatusCode`

#### Compile-time error example

If a forbidden type is used, the compiler produces a clear, actionable error:

```text
error: field 'pool' has type 'sqlx::PgPool' which is forbidden (crate 'sqlx').
       Domain models must be free of infrastructure dependencies like
       database types (sqlx, sea_orm) or HTTP types (http, axum, hyper).
       Move infrastructure types to the infra/ or api/ layers.
```

#### Where it applies

- **Required on**: all `struct` and `enum` types in files under `*/domain/` paths.
- **Not needed on**: SDK models (`<gear>-sdk/src/models.rs`), REST DTOs (`api/rest/dto.rs`), SeaORM entities (`infra/storage/entity.rs`).

#### CI enforcement

The DE0309 architecture lint (via `cargo gears lint`) runs in CI and **denies** any non-module-private `struct` or `enum` in `domain/` that is missing the `#[domain_model]` attribute. This ensures the macro cannot be accidentally omitted. Strictly module-private types are exempt (see above).

### Gear `src/api/rest/dto.rs` (REST DTOs, OData)

```rust
use chrono::{DateTime, Utc};
use toolkit_odata_macros::ODataFilterable;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// REST DTO for user representation with OData filtering
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, ODataFilterable)]
pub struct UserDto {
    #[odata(filter(kind = "Uuid"))]
    pub id: Uuid,
    #[odata(filter(kind = "Uuid"))]
    pub tenant_id: Uuid,
    #[odata(filter(kind = "String"))]
    pub email: String,
    pub display_name: String,
    #[odata(filter(kind = "DateTimeUtc"))]
    pub created_at: DateTime<Utc>,
    #[odata(filter(kind = "DateTimeUtc"))]
    pub updated_at: DateTime<Utc>,
}
```

### Gear `src/infra/storage/entity.rs` (SeaORM)

```rust
use toolkit_db_macros::Scopable;
use sea_orm::entity::prelude::*;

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
    pub display_name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

## Local Client Implementation

The local client adapter bridges the domain service to the SDK API trait. It implements the SDK trait and forwards calls to domain service methods.

**Location:** `src/domain/local_client.rs` (or a `local_client/` subdirectory for multi-gear clients).

**Rules:**
- Implements the SDK API trait (`<gear>_sdk::api::YourGearClient`)
- Imports types from the SDK, not from a local `contract` gear
- Delegates all calls to the domain `Service`
- Passes `SecurityContext` directly to service methods
- Converts `DomainError` to SDK `<Gear>Error` via `From` impl

```rust
// src/domain/local_client.rs
use toolkit_macros::domain_model;
use async_trait::async_trait;
use std::sync::Arc;
use uuid::Uuid;

use your_gear_sdk::{
    api::YourGearClientV1,
    errors::YourGearError,
    models::{NewUser, UpdateUserRequest, User},
};
use crate::domain::service::Service;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;

#[domain_model]
pub struct YourGearLocalClient {
    service: Arc<Service>,
}

impl YourGearLocalClient {
    pub fn new(service: Arc<Service>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl YourGearClientV1 for YourGearLocalClient {
    async fn get_user(&self, ctx: &SecurityContext, id: Uuid) -> Result<User, YourGearError> {
        self.service
            .get_user(ctx, id)
            .await
            .map_err(Into::into) // DomainError -> YourGearError via From impl
    }

    // ... other methods follow the same pattern
}
```

## Gear Registration in Gears Server

Every new gear MUST be registered in **two places** to be discoverable at runtime:

### 1. Add dependency in `apps/cf-gears-example-server/Cargo.toml`

```toml
[dependencies]
# ... existing dependencies
your_gear = { package = "cf-your-gear", path = "../../gears/your-gear/your-gear" }
```

### 2. Import gear in `apps/cf-gears-example-server/src/registered_gears.rs`

```rust
#![allow(unused_imports)]

use api_gateway as _;
use your_gear as _;  // ensures inventory discovers the gear at link time
```

**Why this is required:**
- The `inventory` crate discovers gears at link time
- Without importing the gear, it won't be linked into the binary
- This results in missing API endpoints and the gear won't be initialized
- `deps`, `after` and `#[toolkit::consumes]` link nothing: if your gear needs another gear in
  the same process, the feature that links yours enables the feature that links that gear
- Add your gear's row to `apps/cf-gears-example-server/src/registered_gears_tests.rs`, the
  snapshot of the gears each feature registers

After registration, rebuild and verify at `http://127.0.0.1:8087/cf/docs` in the example setup.
The `/cf` prefix comes from `gears.api-gateway.config.prefix_path` and is configurable.

## Gear Documentation: QUICKSTART.md

Every gear with REST endpoints SHOULD include a `QUICKSTART.md` file with:

1. **Gear description** — brief explanation of what the gear does
2. **Features/capabilities** — bulleted list of key functionality
3. **Link to /docs** — reference to full API documentation
4. **1-2 minimal examples** — basic curl commands showing typical usage

**Template:**

````md
# <Gear Name> - Quickstart

<2-3 sentence description of what the gear does and its purpose.>

**Features:**
- Key capability 1
- Key capability 2

Full API documentation: <http://127.0.0.1:8087/cf/docs>

## Examples

### List Resources

```bash
curl -s http://127.0.0.1:8087/cf/<gear>/v1/resource | python3 -m json.tool
```

For additional endpoints, see <http://127.0.0.1:8087/cf/docs>.
````

**Key principles:**
- Avoid duplication — `/docs` is auto-generated and always current
- Show, don't list — 1-2 working examples, not comprehensive tables
- Describe stable features — capabilities that won't change frequently

## Quick checklist

- [ ] Create `<gear>-sdk` crate with `api.rs`, `models.rs`, `errors.rs`, `lib.rs`.
- [ ] Create `<gear>` crate with `gear.rs`, `api/rest/`, `domain/`, `infra/storage/`.
- [ ] Implement SDK trait with `async_trait` and `SecurityContext` first param.
- [ ] Add `#[domain_model]` on all non-module-private `struct`/`enum` types in `domain/` (import `toolkit_macros::domain_model`; strictly module-private helpers are exempt).
- [ ] Add `#[derive(ODataFilterable)]` on REST DTOs (import `toolkit_odata_macros::ODataFilterable`).
- [ ] Add `#[derive(Scopable)]` on SeaORM entities (import `toolkit_db_macros::Scopable`).
- [ ] Use `SecureConn` + `SecurityContext` for all DB operations.
- [ ] Register client in `init()`: `ctx.client_hub().register::<dyn MyGearApi>(api)`.
- [ ] Export SDK types from gear crate `lib.rs`.
- [ ] Register gear in `apps/cf-gears-example-server/Cargo.toml`, `registered_gears.rs` and the snapshot in `registered_gears_tests.rs`.
