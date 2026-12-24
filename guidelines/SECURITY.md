# Security Guideline

## Input Validation

```rust
use toolkit::api::canonical_prelude::*;
use toolkit_data_classification::{PiiString, SecretString}; // with the feature `utoipa`

#[toolkit_macros::api_dto(request)]
pub struct CreateUserRequest {
    pub email: PiiString,
    pub password: SecretString,
}

#[resource_error(gts_id!("cf.example1.users.user.v1~"))]
struct UserResourceError;

impl CreateUserRequest {
    /// Names the field and the rule in the error, never the value
    fn validate(&self) -> Result<(), CanonicalError> {
        // Only a rough check. A message to the address shows if it is correct
        if !self.email.expose().contains('@') {
            return Err(UserResourceError::invalid_argument()
                .with_field_violation("email", "must contain an @", "INVALID_FORMAT")
                .create());
        }
        if self.password.expose().chars().count() < 8 {
            return Err(UserResourceError::invalid_argument()
                .with_field_violation("password", "is shorter than 8 characters", "TOO_SHORT")
                .create());
        }
        Ok(())
    }
}
```

## Secrets Management

- **Never commit secrets** to version control
- **Use environment variables** for configuration
- **Rotate secrets regularly**
- **Hold a secret as `SecretString` and a personal text as `PiiString` from `toolkit-data-classification`**, never as `String`. For other types, use `Secret<T>` and `Pii<T>`. Existing code can keep `toolkit_utils::SecretString` or `secrecy::SecretString`, but not in a type with a JSON Schema. See [Data Classification](../docs/toolkit_unified_system/17_data_classification.md)
- **Use secure random generation** for tokens

```rust
// Bad: hardcoded secret
const API_KEY: &str = "sk-1234567890abcdef";

// Good: environment variable
let api_key = std::env::var("API_KEY")
    .context("API_KEY environment variable not set")?;
```

## Secure ORM

Gears provide a secure-by-default ORM layer that enforces access control at compile time using the typestate pattern. This prevents unscoped database queries from executing and ensures tenant isolation.

For secure ORM usage, see `docs/toolkit_unified_system/06_authn_authz_secure_orm.md`.

### Key Features

1. **Compile-time enforcement**: Cannot bypass scoping via type system
2. **Deny-by-default**: Empty scopes explicitly denied with `WHERE 1=0`
3. **Tenant isolation**: Automatic filtering when tenant_ids provided
4. **Request-scoped**: Security context tied to request lifecycle
5. **No SQL injection**: Uses SeaORM's parameterized queries
6. **Audit trail**: Raw access logs security warnings

### Quick Example

```rust
use toolkit_db::secure::SecureConn;
use toolkit_security::SecurityContext;
use toolkit_db_macros::Scopable;

// Define a scopable entity
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "users")]
#[secure(tenant_col = "tenant_id")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub email: String,
}

// Use in API handler
pub async fn list_users_handler(
    Extension(auth): Extension<AuthContext>,
    Extension(db): Extension<DbHandle>,
) -> Result<Json<Vec<User>>, Problem> {
    // Create security context from request
    let ctx = SecurityContext::for_tenants(vec![auth.tenant_id], auth.user_id);

    // Get secure connection
    let secure_conn = db.sea_secure();

    // Query with automatic tenant isolation
    let scope = toolkit_db::secure::AccessScope::for_tenant(ctx.subject_tenant_id());
    let users = secure_conn
        .find::<user::Entity>(&scope)
        .all(&secure_conn)
        .await?;

    Ok(Json(users))
}
```
