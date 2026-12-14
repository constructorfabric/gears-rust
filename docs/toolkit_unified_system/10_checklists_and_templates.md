# Quick Checklists and Templates

This section provides minimal checklists and code templates for common ToolKit tasks.

## Adding a New Gear

### Checklist

- [ ] Create `<gear>-sdk` crate with `api.rs`, `models.rs`, `errors.rs`, `lib.rs`
- [ ] Create `<gear>` crate with `gear.rs`, `api/rest/`, `domain/`, `infra/storage/`
- [ ] Implement SDK trait with `async_trait` and `SecurityContext` first param
- [ ] Add `#[domain_model]` on all `struct`/`enum` in `domain/` (import `toolkit_macros::domain_model`)
- [ ] Add `#[derive(ODataFilterable)]` on REST DTOs (import `toolkit_odata_macros::ODataFilterable`)
- [ ] Add `#[derive(Scopable)]` on SeaORM entities (import `toolkit_db_macros::Scopable`)
- [ ] Use `SecureConn` + `SecurityContext` for all DB operations
- [ ] Register client in `init()`: `ctx.client_hub().register::<dyn MyGearApi>(api)`
- [ ] Pick the right config loader: `ctx.config()` is strict; `ctx.config_or_default()` is lenient
- [ ] Export SDK types from gear crate `lib.rs`
- [ ] Add gear to `Cargo.toml` workspace and `main.rs` type_name check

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

### Gear registration template

```rust
#[toolkit::gear(
    name = "my_gear",
    deps = ["foo", "bar"],
    capabilities = [db, rest, stateful],
    client = my_gear_sdk::MyGearApi,
    ctor = MyGear::new(),
    lifecycle(entry = "serve", stop_timeout = "30s", await_ready)
)]
pub struct MyGear {
    /* fields */
}
```

> The `client = ...` attribute validates the trait at compile time and exposes MODULE_NAME, but does not auto-register the client into ClientHub. You must still register it explicitly in your `init()` method using `ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(client)`.

## DB Access and Secure ORM

### Checklist

- [ ] Derive `Scopable` on SeaORM entities with `tenant_col` (required)
- [ ] Use `db.sea_secure()` for all DB access in handlers/services
- [ ] Pass `SecurityContext` to repository methods
- [ ] Use `secure_conn.find::<Entity>(&scope).all(&secure_conn)` for auto-scoped queries
- [ ] Use raw SQL only in `migrations/*.rs` (enforced via `cargo gears lint`)
- [ ] Add indexes on security columns (tenant_id, resource_id)
- [ ] Test with `SecurityContext::test_tenant()` for unit tests

### Entity template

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
    pub display_name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

### Repository method template

```rust
pub async fn find_by_id(
    &self,
    ctx: &SecurityContext,
    id: Uuid,
) -> Result<Option<user::Model>, DomainError> {
    let secure_conn = self.db.sea_secure();
    let scope = toolkit_db::secure::AccessScope::for_tenant(ctx.tenant_id());
    let user = secure_conn
        .find_by_id::<user::Entity>(&scope, id)?
        .one(&secure_conn)
        .await?;
    Ok(user)
}
```

## REST API with OperationBuilder

### Checklist

- [ ] Use `OperationBuilder` for every route
- [ ] Add `.authenticated()` + `.require_license_features::<License>([])` for protected endpoints
- [ ] Add `.standard_errors(openapi)` or specific errors
- [ ] Use `.json_response_with_schema()` for typed responses
- [ ] Use `Extension<Arc<Service>>` and attach once after all routes
- [ ] Use `Extension(ctx): Extension<SecurityContext>` to get `SecurityContext`
- [ ] Use `ApiResult<T>` and `?` for error propagation
- [ ] For OData: add `.with_odata_*()` helpers and use `OData(query)` extractor

### Route registration template

```rust
OperationBuilder::get("/users-info/v1/users")
    .operation_id("users_info.list_users")
    .authenticated()
    .require_license_features::<License>([])
    .handler(handlers::list_users)
    .json_response_with_schema::<toolkit_odata::Page<dto::UserDto>>(
        openapi,
        StatusCode::OK,
        "Paginated list of users",
    )
    .with_odata_filter::<dto::UserDtoFilterField>()
    .with_odata_select()
    .with_odata_orderby::<dto::UserDtoFilterField>()
    .standard_errors(openapi)
    .register(router, openapi);
```

### Handler template

```rust
pub async fn list_users(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<Service>>,
    OData(query): OData,
) -> ApiResult<JsonPage<serde_json::Value>> {
    let page: toolkit_odata::Page<user_info_sdk::User> =
        svc.users.list_users_page(&ctx, &query).await?;
    let page = page.map_items(UserDto::from);
    Ok(Json(page_to_projected_json(&page, query.selected_fields())))
}
```

## OData Support

### Checklist

- [ ] Add `#[derive(ODataFilterable)]` on DTOs with `#[odata(filter(kind = "..."))]`
- [ ] Import `toolkit_odata_macros::ODataFilterable`
- [ ] Use `OperationBuilderODataExt` helpers (`.with_odata_*()`)
- [ ] Use `OData(query)` extractor in handlers
- [ ] Return `Page<T>` from domain services
- [ ] Use `page_to_projected_json()` for responses with $select
- [ ] Add `.standard_errors()` for OData error handling

### DTO template

```rust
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

## Error Handling

### Checklist

- [ ] Define `DomainError` in `domain/error.rs` with `thiserror::Error`
- [ ] Define SDK error in `<gear>-sdk/src/errors.rs` (transport-agnostic)
- [ ] Implement `From<DomainError> for <Sdk>Error` in gear crate
- [ ] Implement `From<DomainError> for Problem` in `api/rest/error.rs`
- [ ] Use `ApiResult<T>` in handlers and `?` for error propagation
- [ ] Register relevant errors in OperationBuilder (`.error_*` or `.standard_errors()`)
- [ ] Do not use `ProblemResponse` (doesn't exist)

### Domain error template

```rust
use toolkit_macros::domain_model;

#[domain_model]
#[derive(Error, Debug, Clone)]
pub enum DomainError {
    #[error("User not found: {id}")]
    UserNotFound { id: uuid::Uuid },
    #[error("Email already exists: {email}")]
    EmailAlreadyExists { email: String },
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Internal error: {0}")]
    Internal(String),
}
```

## ClientHub and Inter-Gear Communication

### Checklist

- [ ] Define SDK trait with `async_trait` and `SecurityContext` first param
- [ ] Implement local adapter in gear crate
- [ ] Register client in `init()`: `ctx.client_hub().register::<dyn Trait>(api)`
- [ ] Consume client: `ctx.client_hub().get::<dyn Trait>()?`
- [ ] For plugins: use `ClientScope::gts_id()` and `register_scoped()`
- [ ] For OoP: declare `#[toolkit::provides]` / `#[toolkit::consumes]`; the consumer gets the local client or the generated REST client (gRPC only with `transport = grpc`)

### Client registration template

```rust
// In init()
let api: std::sync::Arc<dyn my_gear_sdk::MyGearApi> =
    std::sync::Arc::new(crate::domain::local_client::MyGearLocalClient::new(svc));
ctx.client_hub().register::<dyn my_gear_sdk::MyGearApi>(api);
```

### Client consumption template

```rust
// In consumer gear
let api = ctx.client_hub().get::<dyn my_gear_sdk::MyGearApi>()?;
let result = api.do_something(&ctx, input).await?;
```

## Lifecycle and Background Tasks

### Checklist

- [ ] Add `lifecycle(entry = "...")` to `#[toolkit::gear(...)]` for background tasks
- [ ] Use `CancellationToken` for shutdown coordination
- [ ] Pass child tokens to background tasks
- [ ] Call `ready.notify()` after setup when using `await_ready`
- [ ] Use `tokio::select!` for cooperative shutdown
- [ ] Implement graceful shutdown with timeout handling
- [ ] Test lifecycle with manual cancellation

### Background task template

```rust
pub fn spawn_background_task(cancel: CancellationToken) {
    let child = cancel.child_token();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));

        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                _ = interval.tick() => {
                    // Do periodic work
                }
            }
        }
    });
}
```

## Out-of-Process (OoP) Gears

REST is the default transport between processes; gRPC is an opt-in projection. Transport and auth plane per
scenario: [Transport per Scenario](../arch/toolkit-oop/DESIGN.md#311-transport-per-scenario). Full pattern:
[09_oop_grpc_sdk_pattern.md](09_oop_grpc_sdk_pattern.md).

### Checklist

- [ ] Contract in the `*-sdk` crate (`#[toolkit::contract]`) with a REST projection (`#[toolkit::rest_contract]`)
- [ ] Provider declares `#[toolkit::provides]`; consumers declare `#[toolkit::consumes]`
- [ ] OoP binary boots with `run_oop_with_options`; config has an `oop_http` section
- [ ] Tenant-plane calls carry only the bearer; the provider links a `BearerAuthenticator` (it refuses to start with tenant routes and none, unless `oop_http.auth_disabled` is set: development only, never production, as every tenant route then runs as the default tenant)
- [ ] Never send `x-secctx-bin` (`attach_secctx`) to another process
- [ ] gRPC only as an opt-in projection (`#[toolkit::grpc_contract]`), served through grpc-hub (`GrpcServiceCapability`), never an own tonic server
- [ ] Hand-written gRPC clients use `toolkit_transport_grpc::client` utilities and `attach_bearer`
- [ ] Use `CancellationToken` for coordinated shutdown

### SDK wiring template (hand-written gRPC client)

```rust
// In SDK crate. A platform-plane client attaches the process credential through the interceptor;
// the runtime passes `internal_token_provider` to the SDK's wiring (09_oop_grpc_sdk_pattern.md).
pub fn wire_client(
    endpoint: &str,
    internal_token_provider: Option<&InternalTokenProvider>,
) -> anyhow::Result<Arc<dyn MyGearApi>> {
    let channel: Channel = connect_lazy(endpoint, &GrpcClientConfig::new(SERVICE_NAME))?;
    let interceptor = internal_auth_interceptor(internal_token_provider, "my_gear");
    Ok(Arc::new(MyGearGrpcClient::new(channel, interceptor)))
}
```

### OoP bootstrap template

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opts = OopRunOptions {
        gear_name: "my_gear".to_owned(),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..Default::default()
    };

    run_oop_with_options(opts).await
}
```

## Testing Templates

### Testing with SecurityContext

All service and repository tests need a `SecurityContext`. Use explicit tenant IDs for test contexts:

```rust
use toolkit_security::SecurityContext;
use uuid::Uuid;

#[tokio::test]
async fn test_service_method() {
    let tenant_id = Uuid::new_v4();
    let subject_id = Uuid::new_v4();
    let test_user_id = Uuid::new_v4();
    let ctx = SecurityContext::builder()
        .tenant_id(tenant_id)
        .subject_id(subject_id)
        .build();
    let service = create_test_service().await;

    let result = service.get_user(&ctx, test_user_id).await;
    assert!(result.is_ok());
}
```

For multi-tenant tests, create separate contexts per tenant and verify isolation:

```rust
#[tokio::test]
async fn test_tenant_isolation() {
    let tenant_a = SecurityContext::builder()
        .tenant_id(Uuid::new_v4())
        .subject_id(Uuid::new_v4())
        .build();
    let tenant_b = SecurityContext::builder()
        .tenant_id(Uuid::new_v4())
        .subject_id(Uuid::new_v4())
        .build();

    let service = create_test_service().await;

    // Tenant A cannot see Tenant B's data
    let result = service.list_users(&tenant_a, Default::default()).await;
    assert!(result.is_ok());
}
```

### Integration Test Template (Router::oneshot)

Create `tests/integration_tests.rs`:

```rust
use axum::{body::Body, http::{Request, StatusCode}, Router};
use toolkit::api::OpenApiRegistry;
use std::sync::Arc;
use tower::ServiceExt;
use api_gateway::ApiGateway;

async fn create_test_router() -> Router {
    let service = create_test_service().await;
    let router = Router::new();
    let openapi = ApiGateway::default();
    your_gear::api::rest::routes::register_routes(router, &openapi, service).unwrap()
}

#[tokio::test]
async fn test_get_endpoint() {
    let router = create_test_router().await;

    let request = Request::builder()
        .uri("/your-gear/v1/resources/00000000-0000-0000-0000-000000000001")
        .body(Body::empty())
        .unwrap();

    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_post_endpoint() {
    let router = create_test_router().await;

    let body = serde_json::json!({
        "tenant_id": "00000000-0000-0000-0000-000000000001",
        "email": "test@example.com",
        "display_name": "Test User"
    });

    let request = Request::builder()
        .method("POST")
        .uri("/your-gear/v1/resources")
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();

    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
}
```

### SSE Test Template

```rust
use futures::StreamExt;
use toolkit::SseBroadcaster;
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn test_sse_broadcaster() {
    let broadcaster = SseBroadcaster::<UserEvent>::new(10);
    let mut stream = Box::pin(broadcaster.subscribe_stream());

    let event = UserEvent {
        kind: "created".to_string(),
        id: Uuid::new_v4(),
        at: time::OffsetDateTime::now_utc(),
    };

    broadcaster.send(event.clone());

    let received = timeout(Duration::from_millis(100), stream.next())
        .await
        .expect("timeout")
        .expect("event received");

    assert_eq!(received.kind, "created");
}
```

### Error handling test template

```rust
#[tokio::test]
async fn test_error_handling() {
    let service = setup_test_service().await;
    let ctx = SecurityContext::builder()
        .tenant_id(Uuid::new_v4())
        .subject_id(Uuid::new_v4())
        .build();

    let result = service.get_nonexistent(&ctx, Uuid::new_v4()).await;
    assert!(matches!(result, Err(DomainError::UserNotFound { .. })));
}
```

### OData test template

```rust
#[tokio::test]
async fn test_odata_filter() {
    let query = ODataQuery::from_str("?$filter=email eq 'test@example.com'").unwrap();
    assert!(query.filter().is_some());

    let filter = query.filter().unwrap();
    let condition = filter.to_sea_condition::<user::Entity>();
    // Verify condition
}
```
