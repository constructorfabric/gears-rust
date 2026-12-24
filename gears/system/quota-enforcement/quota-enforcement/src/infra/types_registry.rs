//! `PlatformTypeRegistry`: the [`TypeRegistry`] port over the platform-plane
//! contract of `types-registry` (ADR-0012). Every read asks the registry
//! itself, never the client's cached copy, and is bounded by a time limit.
//! The one tenant-plane read is the caller check of a Quota or Policy write,
//! through `TypesRegistryApi` under the caller's context.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use gts::{GtsId, GtsTypeId};
use parking_lot::Mutex;
use serde_json::Value;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::models::MAX_BATCH_GET_KEYS;
use types_registry_sdk::{
    BatchGetEntitiesRequest, BatchGetItem, EntityField, EntityKey, EntityLookup, FieldSelection,
    LifecycleStatus, PlatformTypesRegistryApi, Projection, ReadOptions, TypeSchema,
    TypesRegistryApi, TypesRegistryApiExt, Validator,
};

use crate::domain::error::{DomainError, RegistryRefusal};
use crate::domain::ports::type_registry::{RegisteredType, TypeEtag, TypeRead, TypeRegistry};

/// The adapter over the platform registry client `init` resolved from the hub.
pub struct PlatformTypeRegistry {
    registry: Arc<dyn PlatformTypesRegistryApi>,
    /// The tenant client of the caller check; without it the check fails.
    tenant: Option<Arc<dyn TypesRegistryApi>>,
    deadline: Duration,
    /// The last answer the registry gave for each type: the registry
    /// revalidates a read against the answer itself, not its etag alone.
    found: Mutex<HashMap<GtsTypeId, EntityLookup>>,
}

impl PlatformTypeRegistry {
    /// Bind to `registry`, bounding each read by `deadline`.
    #[must_use]
    pub fn new(registry: Arc<dyn PlatformTypesRegistryApi>, deadline: Duration) -> Self {
        Self {
            registry,
            tenant: None,
            deadline,
            found: Mutex::new(HashMap::new()),
        }
    }

    /// Check the caller of a Quota or Policy write through `tenant`.
    #[must_use]
    pub fn with_tenant(mut self, tenant: Arc<dyn TypesRegistryApi>) -> Self {
        self.tenant = Some(tenant);
        self
    }

    /// One batch read of at most [`MAX_BATCH_GET_KEYS`] keys.
    async fn read_chunk(
        &self,
        chunk: &[(GtsTypeId, Option<TypeEtag>)],
        out: &mut HashMap<GtsTypeId, TypeRead>,
    ) -> Result<(), DomainError> {
        let mut keys = Vec::with_capacity(chunk.len());
        let mut items = Vec::with_capacity(chunk.len());
        for (id, etag) in chunk {
            let Ok(gts_id) = GtsId::try_new(id.as_ref()) else {
                out.insert(id.clone(), TypeRead::Absent);
                continue;
            };
            let key = EntityKey::GtsId(gts_id);
            let mut item = BatchGetItem::new(key.clone());
            if let Some(etag) = etag
                && let Some(previous) = self.found.lock().get(id)
                && matches!(previous, EntityLookup::Found { etag: held, .. } if held.as_bytes() == etag.0)
            {
                item = item.revalidate(previous);
            }
            keys.push((id.clone(), key));
            items.push(item);
        }
        if items.is_empty() {
            return Ok(());
        }
        let request = BatchGetEntitiesRequest::new(items)
            .with_projection(Projection::Select(FieldSelection::with(&[
                EntityField::Content,
                EntityField::ResolvedSchema,
                EntityField::EffectiveTraits,
            ])))
            .with_fresh(true);
        let ctx = PlatformSecurityContext::outbound_marker();
        let read = self.registry.batch_get_entities(&ctx, request);
        let mut answers = match tokio::time::timeout(self.deadline, read).await {
            Ok(Ok(answers)) => answers.0,
            Ok(Err(error)) => {
                return Err(DomainError::TypesRegistryUnavailable(format!(
                    "reading {} type(s) failed: {error}",
                    keys.len()
                )));
            }
            Err(_) => {
                return Err(DomainError::TypesRegistryUnavailable(format!(
                    "reading {} type(s) reached its time limit of {:?}",
                    keys.len(),
                    self.deadline
                )));
            }
        };
        for (id, key) in keys {
            let read = match answers.remove(&key) {
                Some(EntityLookup::Found { entity, etag }) => {
                    match TypeSchema::try_from((*entity).clone()) {
                        Ok(schema) if schema.lifecycle_status != LifecycleStatus::Deleted => {
                            let read = TypeRead::Found(Box::new(registered(schema, &etag)));
                            self.found
                                .lock()
                                .insert(id.clone(), EntityLookup::Found { entity, etag });
                            read
                        }
                        _ => TypeRead::Absent,
                    }
                }
                Some(EntityLookup::Unchanged { .. }) => TypeRead::Unchanged,
                Some(EntityLookup::NotFound) => TypeRead::Absent,
                Some(other) => {
                    return Err(DomainError::TypesRegistryUnavailable(format!(
                        "the registry answered {id} with {other:?}"
                    )));
                }
                None => {
                    return Err(DomainError::TypesRegistryUnavailable(format!(
                        "the registry did not answer {id}"
                    )));
                }
            };
            if matches!(read, TypeRead::Absent) {
                self.found.lock().remove(&id);
            }
            out.insert(id, read);
        }
        Ok(())
    }
}

/// The port's view of a type the registry returned.
fn registered(schema: TypeSchema, etag: &Validator) -> RegisteredType {
    let payload = schema
        .compile_payload_validator()
        .map_err(|error| error.to_string());
    let mut without_id = schema.clone();
    if let Some(resolved) = &mut without_id.resolved_schema {
        leave_id_optional(resolved);
    }
    let payload_without_id = without_id
        .compile_payload_validator()
        .map_err(|error| error.to_string());
    let is_abstract = schema
        .content
        .as_ref()
        .and_then(|content| content.get("x-gts-abstract"))
        == Some(&Value::Bool(true));
    RegisteredType {
        id: schema.type_id,
        is_abstract,
        effective_traits: schema.effective_traits.unwrap_or(Value::Null),
        schema: schema.resolved_schema.unwrap_or(Value::Null),
        payload,
        payload_without_id,
        etag: TypeEtag(etag.as_bytes().to_vec()),
    }
}

/// Drop `id` from `required`, at the root and in every `allOf` part.
fn leave_id_optional(schema: &mut Value) {
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| name != "id");
    }
    if let Some(parts) = schema.get_mut("allOf").and_then(Value::as_array_mut) {
        parts.iter_mut().for_each(leave_id_optional);
    }
}

#[async_trait]
impl TypeRegistry for PlatformTypeRegistry {
    async fn read_types(
        &self,
        reads: Vec<(GtsTypeId, Option<TypeEtag>)>,
    ) -> Result<HashMap<GtsTypeId, TypeRead>, DomainError> {
        let mut out = HashMap::with_capacity(reads.len());
        for chunk in reads.chunks(MAX_BATCH_GET_KEYS) {
            self.read_chunk(chunk, &mut out).await?;
        }
        Ok(out)
    }

    async fn authorize_caller(
        &self,
        ctx: &SecurityContext,
        types: &[&GtsTypeId],
    ) -> Result<(), DomainError> {
        let Some(tenant) = &self.tenant else {
            return Err(DomainError::TypesRegistryUnavailable(
                "no tenant client to check the caller with".to_owned(),
            ));
        };
        let ids: Vec<GtsTypeId> = types.iter().map(|id| (*id).clone()).collect();
        // The answer, an absent type included, is the catalogue's to judge.
        let read = tenant.batch_get_type_schemas(ctx, &ids, ReadOptions::default());
        match tokio::time::timeout(self.deadline, read).await {
            Ok(Ok(_)) => {}
            // The registry refused the caller: its refusal, not an outage.
            Ok(Err(
                refusal @ (CanonicalError::Unauthenticated { .. }
                | CanonicalError::PermissionDenied { .. }),
            )) => {
                return Err(DomainError::RegistryRefusedCaller(RegistryRefusal(
                    Box::new(refusal),
                )));
            }
            Ok(Err(error)) => {
                return Err(DomainError::TypesRegistryUnavailable(format!(
                    "checking the caller failed: {error}"
                )));
            }
            Err(_) => {
                return Err(DomainError::TypesRegistryUnavailable(format!(
                    "checking the caller reached its time limit of {:?}",
                    self.deadline
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "types_registry_tests.rs"]
mod types_registry_tests;
