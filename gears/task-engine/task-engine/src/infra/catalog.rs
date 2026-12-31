//! The catalog read from the Types Registry.
//!
//! The registry client the gear gets from the `ClientHub` already caches
//! what it reads and keeps the answers of different callers apart, so this
//! adapter holds no cache of its own: it reads, and turns the document into
//! settings the engine trusts.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use task_engine_sdk::gts::{ENTRY_TYPE, QUEUE_TYPE, TASK_TYPE};
use toolkit_security::SecurityContext;
use types_registry_sdk::{
    FieldSelection, GtsIdPattern, GtsInstanceId, GtsTypeId, LifecycleStatus, ListEntitiesRequest,
    Origin, Ownership, ReadOptions, TypeSchema, TypesRegistryApi, TypesRegistryApiExt,
    TypesRegistryError,
};
use uuid::Uuid;

use crate::config::TrustLimitsConfig;
use crate::domain::catalog::parse::{self, TypeDocument};
use crate::domain::catalog::{
    Catalog, CatalogError, CatalogKind, EntryTypeSettings, QueueSettings, SettingError, Standing,
    TaskTypeSettings,
};

/// [`Catalog`] over the Types Registry.
pub struct RegistryCatalog {
    registry: Arc<dyn TypesRegistryApi>,
    limits: TrustLimitsConfig,
}

impl RegistryCatalog {
    /// A catalog that reads from `registry` and applies `limits`.
    #[must_use]
    pub fn new(registry: Arc<dyn TypesRegistryApi>, limits: TrustLimitsConfig) -> Self {
        Self { registry, limits }
    }

    fn full() -> ReadOptions {
        ReadOptions::new().with_projection(FieldSelection::full())
    }

    /// Reads a type that derives from `base`. An identifier that is not a
    /// type identifier, or names a type outside `base`, is unknown: the
    /// registry is not asked, so a caller cannot use the engine to probe
    /// identifiers of other kinds.
    async fn derived_type(
        &self,
        ctx: &SecurityContext,
        kind: CatalogKind,
        base: &str,
        id: &str,
    ) -> Result<TypeSchema, CatalogError> {
        let unknown = || CatalogError::Unknown {
            kind,
            id: id.to_owned(),
        };
        if !id.starts_with(base) || id.len() == base.len() {
            return Err(unknown());
        }
        let type_id = GtsTypeId::try_new(id).map_err(|_| unknown())?;
        self.registry
            .get_type_schema(ctx, &type_id, Self::full())
            .await
            .map_err(|error| registry_error(error, kind, id))
    }
}

/// Whether the registry still has what it answered a read with.
fn standing(status: LifecycleStatus) -> Standing {
    match status {
        LifecycleStatus::Active => Standing::Active,
        LifecycleStatus::Deleted => Standing::Removed,
    }
}

fn registry_error(
    error: toolkit_canonical_errors::CanonicalError,
    kind: CatalogKind,
    id: &str,
) -> CatalogError {
    match TypesRegistryError::from(error) {
        TypesRegistryError::NotFound { .. } => CatalogError::Unknown {
            kind,
            id: id.to_owned(),
        },
        other => CatalogError::Unavailable(other.to_string()),
    }
}

fn revision(origin: Option<Origin>) -> String {
    match origin {
        Some(Origin::Managed {
            resource_version, ..
        }) => resource_version.to_string(),
        _ => "0".to_owned(),
    }
}

fn refused(kind: CatalogKind, id: &str, error: SettingError) -> CatalogError {
    CatalogError::Refused {
        kind,
        id: id.to_owned(),
        error,
    }
}

#[async_trait]
impl Catalog for RegistryCatalog {
    async fn task_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<TaskTypeSettings>, CatalogError> {
        let kind = CatalogKind::TaskType;
        let found = self.derived_type(ctx, kind, TASK_TYPE, id).await?;
        // The registry answers a read of a removed type with what it was.
        // The type still resolves, for the tasks it has; that it was
        // removed goes with it, for the checks of a new task.
        let standing = standing(found.lifecycle_status);
        let schema = found
            .resolved_schema
            .or(found.content)
            .unwrap_or(Value::Null);
        let traits = found.effective_traits.unwrap_or(Value::Null);
        let document = TypeDocument {
            id,
            uuid: found.type_uuid,
            revision: &revision(found.origin),
            tenant_owned: found.ownership != Ownership::Global,
            schema: &schema,
            traits: &traits,
        };
        parse::parse_task_type(&document, &self.limits)
            .map(|ty| Arc::new(TaskTypeSettings { standing, ..ty }))
            .map_err(|error| refused(kind, id, error))
    }

    async fn queue(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<QueueSettings>, CatalogError> {
        let kind = CatalogKind::Queue;
        let unknown = || CatalogError::Unknown {
            kind,
            id: id.to_owned(),
        };
        if !id.starts_with(QUEUE_TYPE) {
            return Err(unknown());
        }
        let instance_id = GtsInstanceId::try_new(id).map_err(|_| unknown())?;
        let found = self
            .registry
            .get_instance(ctx, &instance_id, Self::full())
            .await
            .map_err(|error| registry_error(error, kind, id))?;
        // Queues are platform-owned only (PRD §5.12): a queue a tenant
        // managed to register is not a queue.
        if found.ownership != Ownership::Global {
            return Err(unknown());
        }
        let standing = standing(found.lifecycle_status);
        let body = found.content.unwrap_or(Value::Null);
        parse::parse_queue(id, found.uuid, &body, &self.limits)
            .map(|queue| Arc::new(QueueSettings { standing, ..queue }))
            .map_err(|error| refused(kind, id, error))
    }

    async fn task_type_name(
        &self,
        ctx: &SecurityContext,
        uuid: Uuid,
    ) -> Result<String, CatalogError> {
        let kind = CatalogKind::TaskType;
        let found = self
            .registry
            .get_type_schema_by_uuid(ctx, uuid, Self::full())
            .await
            .map_err(|error| registry_error(error, kind, &uuid.to_string()))?;
        Ok(found.type_id.to_string())
    }

    async fn queues(&self, ctx: &SecurityContext) -> Result<Vec<Arc<QueueSettings>>, CatalogError> {
        let unavailable = |error: toolkit_canonical_errors::CanonicalError| {
            CatalogError::Unavailable(TypesRegistryError::from(error).to_string())
        };
        let pattern = GtsIdPattern::try_new(&format!("{QUEUE_TYPE}*"))
            .map_err(|error| CatalogError::Unavailable(error.to_string()))?;
        let request =
            ListEntitiesRequest::matching(pattern).with_projection(FieldSelection::full());
        let found = self
            .registry
            .list_instances(ctx, request)
            .await
            .map_err(unavailable)?;
        let mut queues: Vec<Arc<QueueSettings>> = found
            .into_iter()
            .filter(|instance| instance.ownership == Ownership::Global)
            .filter_map(|instance| {
                let id = instance.id.to_string();
                let standing = standing(instance.lifecycle_status);
                let body = instance.content.unwrap_or(Value::Null);
                match parse::parse_queue(&id, instance.uuid, &body, &self.limits) {
                    Ok(queue) => Some(Arc::new(QueueSettings { standing, ..queue })),
                    Err(error) => {
                        tracing::debug!(queue = %id, %error, "a registered queue cannot be used");
                        None
                    }
                }
            })
            .collect();
        queues.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(queues)
    }

    async fn queue_name(&self, ctx: &SecurityContext, uuid: Uuid) -> Result<String, CatalogError> {
        let kind = CatalogKind::Queue;
        let found = self
            .registry
            .get_instance_by_uuid(ctx, uuid, Self::full())
            .await
            .map_err(|error| registry_error(error, kind, &uuid.to_string()))?;
        Ok(found.id.to_string())
    }

    async fn entry_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<EntryTypeSettings>, CatalogError> {
        let kind = CatalogKind::EntryType;
        let found = self.derived_type(ctx, kind, ENTRY_TYPE, id).await?;
        let schema = found
            .resolved_schema
            .or(found.content)
            .unwrap_or(Value::Null);
        parse::parse_entry_type(id, found.type_uuid, &schema)
            .map(Arc::new)
            .map_err(|error| refused(kind, id, error))
    }
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod catalog_tests;
