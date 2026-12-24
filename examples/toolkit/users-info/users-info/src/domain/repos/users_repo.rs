use async_trait::async_trait;
use toolkit_db::secure::{DBRunner, DbTx};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::AccessScope;
use users_info_sdk::User;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Repository trait for User persistence operations.
///
/// This trait abstracts persistence operations for users, allowing the domain service
/// to remain independent of the underlying storage implementation.
///
/// Reads and writes use the caller's authorized scope. The authorization
/// prefetch returns only a tenant ID. Global uniqueness checks run inside
/// the write transaction and return only a boolean.
#[async_trait]
pub trait UsersRepository: Send + Sync {
    /// Find a user by ID within the given security scope.
    async fn get<C: DBRunner>(
        &self,
        runner: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<User>, DomainError>;

    /// List users with cursor-based pagination and `OData` filtering.
    async fn list_page<C: DBRunner>(
        &self,
        runner: &C,
        scope: &AccessScope,
        query: &ODataQuery,
    ) -> Result<Page<User>, DomainError>;

    /// Create a new user.
    async fn create<C: DBRunner>(
        &self,
        runner: &C,
        scope: &AccessScope,
        user: &User,
    ) -> Result<(), DomainError>;

    /// Update an existing user.
    async fn update<C: DBRunner>(
        &self,
        runner: &C,
        scope: &AccessScope,
        user: User,
    ) -> Result<User, DomainError>;

    /// Delete a user by ID.
    async fn delete<C: DBRunner>(
        &self,
        runner: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<bool, DomainError>;

    /// Resolve the owner for a policy decision before opening the transaction.
    async fn tenant_for_authorization<C: DBRunner>(
        &self,
        runner: &C,
        id: Uuid,
    ) -> Result<Option<Uuid>, DomainError>;

    /// Is the supplied user ID already taken in any tenant?
    async fn id_in_use(&self, tx: &DbTx<'_>, id: Uuid) -> Result<bool, DomainError>;

    /// Is the supplied email already taken in any tenant?
    async fn email_in_use(&self, tx: &DbTx<'_>, email: &str) -> Result<bool, DomainError>;
}
