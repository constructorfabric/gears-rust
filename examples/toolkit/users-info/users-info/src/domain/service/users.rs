use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use toolkit_macros::domain_model;
use tracing::instrument;

use crate::domain::error::DomainError;
use crate::domain::events::UserDomainEvent;
use crate::domain::ports::{AuditPort, EventPublisher, UsersMetricsPort};
use crate::domain::repos::{AddressesRepository, CitiesRepository, UsersRepository};
use crate::domain::service::DbProvider;
use crate::domain::service::{AddressesService, CitiesService, ServiceConfig};
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::AccessRequest;

use super::{actions, resources};
use time::OffsetDateTime;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::{AccessScope, SecurityContext, pep_properties};
use users_info_sdk::{NewUser, User, UserFull, UserPatch};
use uuid::Uuid;

/// Users service.
///
/// # Design
///
/// Services acquire database connections internally via `DBProvider`. Handlers
/// call service methods with business parameters only - no DB objects.
///
/// This design:
/// - Keeps handlers clean and focused on HTTP concerns
/// - Centralizes DB error mapping in the domain layer
/// - Maintains transaction safety via the task-local guard
#[domain_model]
pub struct UsersService<R: UsersRepository + 'static, CR: CitiesRepository, AR: AddressesRepository>
{
    db: Arc<DbProvider>,
    repo: Arc<R>,
    events: Arc<dyn EventPublisher<UserDomainEvent>>,
    audit: Arc<dyn AuditPort>,
    policy_enforcer: PolicyEnforcer,
    config: ServiceConfig,
    cities: Arc<CitiesService<CR>>,
    addresses: Arc<AddressesService<AR, R>>,
    metrics: Arc<dyn UsersMetricsPort>,
}

impl<R: UsersRepository + 'static, CR: CitiesRepository, AR: AddressesRepository>
    UsersService<R, CR, AR>
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Arc<DbProvider>,
        repo: Arc<R>,
        events: Arc<dyn EventPublisher<UserDomainEvent>>,
        audit: Arc<dyn AuditPort>,
        policy_enforcer: PolicyEnforcer,
        config: ServiceConfig,
        cities: Arc<CitiesService<CR>>,
        addresses: Arc<AddressesService<AR, R>>,
        metrics: Arc<dyn UsersMetricsPort>,
    ) -> Self {
        Self {
            db,
            repo,
            events,
            audit,
            policy_enforcer,
            config,
            cities,
            addresses,
            metrics,
        }
    }
}

/// Cap concurrent best-effort audit tasks to avoid unbounded spawns.
static AUDIT_SEMAPHORE: Semaphore = Semaphore::const_new(10);

/// Timeout for a single best-effort audit call.
const AUDIT_TIMEOUT: Duration = Duration::from_secs(10);

fn audit_get_user_access_best_effort(audit: &Arc<dyn AuditPort>, id: Uuid) {
    let Ok(permit) = AUDIT_SEMAPHORE.try_acquire() else {
        tracing::debug!("Audit semaphore full, skipping best-effort audit for user {id}");
        return;
    };
    let audit = Arc::clone(audit);
    tokio::spawn(async move {
        let _permit = permit;
        match tokio::time::timeout(AUDIT_TIMEOUT, audit.get_user_access(id)).await {
            Ok(Err(e)) => {
                tracing::debug!("Audit service call failed (continuing): {}", e);
            }
            Err(_) => {
                tracing::debug!("Audit call timed out for user {id}, dropping");
            }
            Ok(Ok(())) => {}
        }
    });
}

// Business logic methods
impl<R: UsersRepository + 'static, CR: CitiesRepository, AR: AddressesRepository>
    UsersService<R, CR, AR>
{
    #[instrument(skip(self, ctx), fields(user_id = %id))]
    pub async fn get_user(&self, ctx: &SecurityContext, id: Uuid) -> Result<User, DomainError> {
        tracing::debug!("Getting user by id");

        let conn = self.db.conn().map_err(DomainError::from)?;

        audit_get_user_access_best_effort(&self.audit, id);

        // Prefetch: load user to extract owner_tenant_id for PDP.
        // PDP returns a narrow `eq` constraint instead of expanding the subtree.
        let prefetch_scope = AccessScope::allow_all();
        let user = self
            .repo
            .get(&conn, &prefetch_scope, id)
            .await?
            .ok_or_else(|| DomainError::user_not_found(id))?;

        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &resources::USER,
                actions::GET,
                Some(id),
                &AccessRequest::new()
                    .resource_property(pep_properties::OWNER_TENANT_ID, user.tenant_id)
                    .require_constraints(false),
            )
            .await?;

        // Unconstrained → PDP said "yes" without row-level filters; return prefetch.
        // Constrained  → scoped re-read validates against PDP constraints.
        let user = if scope.is_unconstrained() {
            user
        } else {
            self.repo
                .get(&conn, &scope, id)
                .await?
                .ok_or_else(|| DomainError::user_not_found(id))?
        };

        self.metrics.record_get_user("success");
        tracing::debug!("Successfully retrieved user");
        Ok(user)
    }

    /// List users with cursor-based pagination
    #[instrument(skip(self, ctx, query))]
    pub async fn list_users_page(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<User>, DomainError> {
        tracing::debug!("Listing users with cursor pagination");

        let conn = self.db.conn().map_err(DomainError::from)?;

        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &resources::USER,
                actions::LIST,
                None,
                &AccessRequest::new().allow_empty_scope(true),
            )
            .await?;

        let page = self.repo.list_page(&conn, &scope, query).await?;

        tracing::debug!("Successfully listed {} users in page", page.items.len());
        Ok(page)
    }

    /// Create a new user.
    #[allow(clippy::cognitive_complexity)]
    // `new_user` is personal data, so it must not be recorded.
    #[instrument(skip(self, ctx, new_user))]
    pub async fn create_user(
        &self,
        ctx: &SecurityContext,
        new_user: NewUser,
    ) -> Result<User, DomainError> {
        tracing::info!("Creating new user");

        self.validate_new_user(&new_user)?;

        let conn = self.db.conn().map_err(DomainError::from)?;

        let NewUser {
            id: provided_id,
            tenant_id,
            email,
            display_name,
        } = new_user;

        let id = provided_id.unwrap_or_else(Uuid::now_v7);

        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &resources::USER,
                actions::CREATE,
                None,
                &AccessRequest::new().resource_property(pep_properties::OWNER_TENANT_ID, tenant_id),
            )
            .await?;

        let now = OffsetDateTime::now_utc();

        let user = User {
            id,
            tenant_id,
            email,
            display_name,
            created_at: now,
            updated_at: now,
        };

        // SAFETY(multi-tenant bypass): Email and ID uniqueness are enforced
        // globally across all tenants, not per-tenant. This intentionally
        // bypasses tenant isolation so that a CREATE in tenant A is rejected
        // if the same email/ID already exists in tenant B.
        let global = AccessScope::allow_all();

        if provided_id.is_some() && self.repo.exists(&conn, &global, id).await? {
            return Err(DomainError::validation(
                "id",
                "User with this ID already exists",
            ));
        }

        if self
            .repo
            .count_by_email(&conn, &global, &user.email)
            .await?
            > 0
        {
            return Err(DomainError::email_already_exists());
        }

        let created_user = self.repo.create(&conn, &scope, user).await?;

        let notification_result = self.audit.notify_user_created().await;
        if let Err(e) = notification_result {
            tracing::debug!("Notification service call failed (continuing): {}", e);
        }

        self.events.publish(&UserDomainEvent::Created {
            id: created_user.id,
            at: created_user.created_at,
        });

        tracing::info!("Successfully created user with id={}", created_user.id);
        Ok(created_user)
    }

    /// Update an existing user.
    #[instrument(skip(self, ctx, patch), fields(user_id = %id))]
    pub async fn update_user(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
        patch: UserPatch,
    ) -> Result<User, DomainError> {
        tracing::info!("Updating user");

        self.validate_user_patch(&patch)?;

        let conn = self.db.conn().map_err(DomainError::from)?;

        // Prefetch: load user to extract owner_tenant_id for PDP.
        // Narrow scope + WHERE constraint provides TOCTOU protection.
        let prefetch_scope = AccessScope::allow_all();
        let mut current = self
            .repo
            .get(&conn, &prefetch_scope, id)
            .await?
            .ok_or_else(|| DomainError::user_not_found(id))?;

        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &resources::USER,
                actions::UPDATE,
                Some(id),
                &AccessRequest::new()
                    .resource_property(pep_properties::OWNER_TENANT_ID, current.tenant_id),
            )
            .await?;

        if let Some(ref new_email) = patch.email
            && new_email != &current.email
        {
            // SAFETY(multi-tenant bypass): see comment in create_user().
            let global = AccessScope::allow_all();
            let count = self.repo.count_by_email(&conn, &global, new_email).await?;
            if count > 0 {
                return Err(DomainError::email_already_exists());
            }
        }

        if let Some(email) = patch.email {
            current.email = email;
        }
        if let Some(display_name) = patch.display_name {
            current.display_name = display_name;
        }
        current.updated_at = OffsetDateTime::now_utc();

        // repo.update applies scope constraints via WHERE clause (TOCTOU-safe).
        let updated_user = self.repo.update(&conn, &scope, current).await?;

        self.events.publish(&UserDomainEvent::Updated {
            id: updated_user.id,
            at: updated_user.updated_at,
        });

        tracing::info!("Successfully updated user");
        Ok(updated_user)
    }

    #[instrument(skip(self, ctx), fields(user_id = %id))]
    pub async fn delete_user(&self, ctx: &SecurityContext, id: Uuid) -> Result<(), DomainError> {
        tracing::info!("Deleting user");

        let conn = self.db.conn().map_err(DomainError::from)?;

        // Prefetch: load user to extract owner_tenant_id for PDP.
        // Narrow scope + WHERE constraint provides TOCTOU protection.
        let prefetch_scope = AccessScope::allow_all();
        let prefetched = self
            .repo
            .get(&conn, &prefetch_scope, id)
            .await?
            .ok_or_else(|| DomainError::user_not_found(id))?;

        let scope = self
            .policy_enforcer
            .access_scope_with(
                ctx,
                &resources::USER,
                actions::DELETE,
                Some(id),
                &AccessRequest::new()
                    .resource_property(pep_properties::OWNER_TENANT_ID, prefetched.tenant_id),
            )
            .await?;

        let deleted = self.repo.delete(&conn, &scope, id).await?;

        if !deleted {
            return Err(DomainError::user_not_found(id));
        }

        self.events.publish(&UserDomainEvent::Deleted {
            id,
            at: OffsetDateTime::now_utc(),
        });

        tracing::info!("Successfully deleted user");
        Ok(())
    }

    fn validate_new_user(&self, new_user: &NewUser) -> Result<(), DomainError> {
        validate_email(&new_user.email)?;
        self.validate_display_name(&new_user.display_name)?;
        Ok(())
    }

    fn validate_user_patch(&self, patch: &UserPatch) -> Result<(), DomainError> {
        if let Some(ref email) = patch.email {
            validate_email(email)?;
        }
        if let Some(ref display_name) = patch.display_name {
            self.validate_display_name(display_name)?;
        }
        Ok(())
    }

    fn validate_display_name(&self, display_name: &str) -> Result<(), DomainError> {
        if display_name.trim().is_empty() {
            return Err(DomainError::empty_display_name());
        }
        if display_name.len() > self.config.max_display_name_length {
            return Err(DomainError::display_name_too_long(
                display_name.len(),
                self.config.max_display_name_length,
            ));
        }
        Ok(())
    }

    #[instrument(skip(self, ctx), fields(user_id = %id))]
    pub async fn get_user_full(
        &self,
        ctx: &SecurityContext,
        id: Uuid,
    ) -> Result<UserFull, DomainError> {
        tracing::debug!("Getting aggregated user with related entities");

        let user = self.get_user(ctx, id).await?;

        let address = self.addresses.get_address_by_user(ctx, id).await?;

        let city = if let Some(ref addr) = address {
            Some(self.cities.get_city(ctx, addr.city_id).await?)
        } else {
            None
        };

        Ok(UserFull {
            user,
            address,
            city,
        })
    }
}

fn validate_email(email: &str) -> Result<(), DomainError> {
    if email.is_empty() || !email.contains('@') || !email.contains('.') {
        return Err(DomainError::invalid_email());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DomainError, validate_email};

    #[test]
    fn a_wrong_email_is_refused_and_the_error_does_not_contain_it() {
        validate_email("maria@example.com").unwrap();

        for wrong in ["", "maria.example.com", "maria@example"] {
            let error = validate_email(wrong).unwrap_err();
            assert!(matches!(error, DomainError::InvalidEmail), "{wrong}");
            assert!(!format!("{error} {error:?}").contains("maria"), "{wrong}");
        }
    }
}
