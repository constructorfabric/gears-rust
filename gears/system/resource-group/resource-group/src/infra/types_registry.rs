//! [`RgTypeCatalog`] over the types registry's tenant API (`TypesRegistryApi`),
//! and [`TenantDeletionTypes`] over its platform API (`PlatformTypesRegistryApi`).
//!
//! The catalog forwards the caller's `SecurityContext`; the tenant-deletion read
//! has no caller and reads platform-wide. Both use the SDK's `ReadOptions` and
//! read directly from the registry until the SDK cache (T36).

use std::sync::Arc;

use async_trait::async_trait;
use resource_group_sdk::GROUP_TYPE_ID;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::{
    EntityField, FieldSelection, GtsTypeId, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Projection, ReadOptions, TypeSchema, TypesRegistryApi,
    TypesRegistryApiExt,
};

use crate::domain::error::DomainError;
use crate::domain::type_catalog::{
    MembershipSchema, RgType, RgTypeCatalog, TenantDeletionTypes, TypeUse,
    concrete_membership_type, exempts_tenant_deletion,
};

/// Production [`RgTypeCatalog`].
// @cpt-dod:cpt-cf-resource-group-dod-type-mgmt-registry-catalog:p1
pub struct RegistryTypeCatalog {
    registry: Arc<dyn TypesRegistryApi>,
}

impl RegistryTypeCatalog {
    #[must_use]
    pub fn new(registry: Arc<dyn TypesRegistryApi>) -> Self {
        Self { registry }
    }
}

/// Production [`TenantDeletionTypes`]: reads group-type traits platform-wide.
///
/// Platform-plane reads return global types only, which is what
/// [`exempts_tenant_deletion`] honours: a tenant-owned type is never returned,
/// so its groups block.
pub struct PlatformTenantDeletionTypes {
    registry: PlatformRegistrySource,
}

/// Where [`PlatformTenantDeletionTypes`] finds the platform API.
enum PlatformRegistrySource {
    /// Resolved from the `ClientHub` on every read, so RG's own `init` does not
    /// depend on it: only the tenant-ownership read does, and it fails closed
    /// while the API is missing.
    Hub(Arc<ClientHub>),
    /// Bound directly, for in-process fixtures.
    Bound(Arc<dyn PlatformTypesRegistryApi>),
}

impl PlatformTenantDeletionTypes {
    /// Read through the platform API the `hub` holds at the time of each read.
    #[must_use]
    pub fn from_hub(hub: Arc<ClientHub>) -> Self {
        Self {
            registry: PlatformRegistrySource::Hub(hub),
        }
    }

    /// Read through `registry`.
    #[must_use]
    pub fn new(registry: Arc<dyn PlatformTypesRegistryApi>) -> Self {
        Self {
            registry: PlatformRegistrySource::Bound(registry),
        }
    }

    fn registry(&self) -> Result<Arc<dyn PlatformTypesRegistryApi>, DomainError> {
        match &self.registry {
            PlatformRegistrySource::Bound(registry) => Ok(Arc::clone(registry)),
            PlatformRegistrySource::Hub(hub) => {
                hub.get::<dyn PlatformTypesRegistryApi>().map_err(|error| {
                    DomainError::ServiceUnavailable {
                        retry_after_seconds: None,
                        message: format!("types-registry platform API unavailable: {error}"),
                    }
                })
            }
        }
    }
}

#[async_trait]
impl TenantDeletionTypes for PlatformTenantDeletionTypes {
    async fn exempt_from_tenant_deletion(
        &self,
        type_ids: &[String],
    ) -> Result<std::collections::HashSet<String>, DomainError> {
        // A stored identifier that no longer parses as a type identifier cannot
        // be read, so it blocks: it is simply left out of the answer.
        let stored_by_parsed: std::collections::HashMap<GtsTypeId, &String> = type_ids
            .iter()
            .filter_map(|stored| GtsTypeId::try_new(stored).ok().map(|id| (id, stored)))
            .collect();
        let ids: Vec<GtsTypeId> = stored_by_parsed.keys().cloned().collect();
        if ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let schemas = self
            .registry()?
            .batch_get_type_schemas(
                &PlatformSecurityContext::outbound_marker(),
                &ids,
                ReadOptions::default().with_projection(Projection::Select(FieldSelection::with(
                    &[EntityField::EffectiveTraits],
                ))),
            )
            .await
            .map_err(|error| registry_failure(error, "group types of a tenant"))?;
        Ok(schemas
            .into_iter()
            .filter_map(|(id, schema)| {
                let schema = schema?;
                // The registry answers for the identifier asked; anything else
                // is not evidence about it. The answer names the identifier as
                // stored, so the caller matches it against its own list.
                (schema.type_id == id && exempts_tenant_deletion(&schema))
                    .then(|| stored_by_parsed.get(&id).map(|stored| (*stored).clone()))
                    .flatten()
            })
            .collect())
    }
}

fn registry_failure(error: CanonicalError, code: &str) -> DomainError {
    match error {
        CanonicalError::NotFound { .. } => DomainError::type_not_found(code),
        CanonicalError::Unauthenticated { .. } | CanonicalError::PermissionDenied { .. } => {
            DomainError::RegistryRefusedCaller(error)
        }
        // A registry-aborted read is retryable like an outage. RG's
        // transaction has yet to start.
        CanonicalError::ServiceUnavailable { .. }
        | CanonicalError::DeadlineExceeded { .. }
        | CanonicalError::ResourceExhausted { .. }
        | CanonicalError::Aborted { .. } => DomainError::ServiceUnavailable {
            retry_after_seconds: error.retry_after_seconds(),
            message: format!("types-registry read of '{code}' failed: {error}"),
        },
        other => {
            tracing::error!(%code, error = %other, "types-registry read failed");
            DomainError::InternalError
        }
    }
}

#[async_trait]
impl RgTypeCatalog for RegistryTypeCatalog {
    async fn get_type(
        &self,
        ctx: &SecurityContext,
        code: &str,
        usage: TypeUse,
    ) -> Result<RgType, DomainError> {
        // @cpt-algo:cpt-cf-resource-group-algo-type-mgmt-validate-type-input:p1
        // @cpt-begin:cpt-cf-resource-group-algo-type-mgmt-validate-type-input:p1:inst-val-input-1
        let type_id = GtsTypeId::try_new(code)
            .map_err(|e| DomainError::validation(format!("Invalid GTS type '{code}': {e}")))?;
        // @cpt-end:cpt-cf-resource-group-algo-type-mgmt-validate-type-input:p1:inst-val-input-1
        // @cpt-begin:cpt-cf-resource-group-algo-type-mgmt-validate-type-input:p1:inst-val-input-2
        if !type_id.as_ref().starts_with(GROUP_TYPE_ID) {
            return Err(DomainError::validation(format!(
                "Group type '{code}' must start with '{GROUP_TYPE_ID}'"
            )));
        }
        // @cpt-end:cpt-cf-resource-group-algo-type-mgmt-validate-type-input:p1:inst-val-input-2
        let schema = self
            .registry
            .get_type_schema(
                ctx,
                &type_id,
                ReadOptions::default().with_projection(Projection::Select(FieldSelection::with(
                    &[
                        EntityField::Content,
                        EntityField::ResolvedSchema,
                        EntityField::EffectiveTraits,
                    ],
                ))),
            )
            .await
            .map_err(|e| registry_failure(e, code))?;
        if schema.type_id != type_id {
            tracing::error!(requested = %type_id, returned = %schema.type_id, "types-registry answered for another type");
            return Err(DomainError::InternalError);
        }
        if usage == TypeUse::NewLink && schema.lifecycle_status != LifecycleStatus::Active {
            return Err(DomainError::type_not_found(code));
        }
        RgType::from_schema(&schema)
    }

    async fn get_membership_schema(
        &self,
        ctx: &SecurityContext,
        membership_type: &str,
    ) -> Result<MembershipSchema, DomainError> {
        self.read_membership(ctx, membership_type, None).await
    }

    async fn get_membership_rule(
        &self,
        ctx: &SecurityContext,
        group_type: &str,
        resource_type: &str,
    ) -> Result<MembershipSchema, DomainError> {
        let group = self.get_type(ctx, group_type, TypeUse::NewLink).await?;
        self.read_membership(ctx, group.membership_type()?, Some(resource_type))
            .await
    }
}

impl RegistryTypeCatalog {
    /// Read the membership schema and, for an addition, the candidate member together.
    async fn read_membership(
        &self,
        ctx: &SecurityContext,
        membership_type: &str,
        resource_type: Option<&str>,
    ) -> Result<MembershipSchema, DomainError> {
        let membership_id = concrete_membership_type(membership_type).ok_or_else(|| {
            DomainError::validation(format!(
                "'{membership_type}' is not a concrete RG membership schema"
            ))
        })?;
        let resource_id = resource_type
            .map(GtsTypeId::try_new)
            .transpose()
            .map_err(|error| DomainError::validation(format!("Invalid resource type: {error}")))?;
        let mut ids = vec![membership_id.clone()];
        if let Some(id) = &resource_id
            && *id != membership_id
        {
            ids.push(id.clone());
        }
        let schemas = self
            .registry
            .batch_get_type_schemas(
                ctx,
                &ids,
                ReadOptions::default().with_projection(Projection::Select(FieldSelection::with(
                    &[EntityField::Content, EntityField::ResolvedSchema],
                ))),
            )
            .await
            .map_err(|error| registry_failure(error, membership_type))?;
        let active = |id: &GtsTypeId| -> Result<Option<&TypeSchema>, DomainError> {
            let Some(schema) = schemas.get(id).and_then(Option::as_ref) else {
                return Ok(None);
            };
            if &schema.type_id != id {
                tracing::error!(requested = %id, returned = %schema.type_id, "types-registry answered for another type");
                return Err(DomainError::InternalError);
            }
            Ok((schema.lifecycle_status == LifecycleStatus::Active).then_some(schema))
        };

        if let Some(id) = resource_id {
            let member = active(&id)?
                .ok_or_else(|| DomainError::validation(format!("Unknown resource type: {id}")))?;
            // Abstractness belongs to the authored leaf, not its resolved base.
            let content = member
                .content
                .as_ref()
                .and_then(serde_json::Value::as_object)
                .ok_or(DomainError::InternalError)?;
            if content
                .get("x-gts-abstract")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                return Err(DomainError::validation(format!(
                    "Member type '{id}' is abstract"
                )));
            }
        }
        active(&membership_id)?
            .ok_or_else(|| DomainError::type_not_found(membership_type))
            .and_then(MembershipSchema::from_schema)
    }
}

#[cfg(test)]
#[path = "types_registry_tests.rs"]
mod types_registry_tests;
