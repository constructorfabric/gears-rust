//! The types registry as the source of settings declared by their own types.
//!
//! Read through the registry's platform contract: it answers from the
//! registry's own store, which holds every gear's publication before any
//! application gear's `init` runs.

use std::sync::Arc;

use async_trait::async_trait;
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::PUBLISHED_SETTING_BASES;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsIdPattern, GtsTypeId, LifecycleFilter, LifecycleStatus,
    ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt, ReadOptions,
};

use crate::domain::contribution::{PublishedSetting, PublishedSettings};
use crate::domain::error::DomainError;
use crate::infra::registry_types::{TYPES_REGISTRY, client};
use crate::infra::type_validator::{PublishedType, PublishedTypeSource};

/// [`PublishedSettings`] and [`PublishedTypeSource`] over the registry's
/// platform contract.
///
/// The client is looked up in the hub at each read, never at construction: it
/// is consumed, and its absence is an outage of the read, not of this gear's
/// start.
pub struct RegistryPublishedSettings {
    hub: Arc<ClientHub>,
}

impl RegistryPublishedSettings {
    /// Read through the registry client this hub holds.
    #[must_use]
    pub const fn new(hub: Arc<ClientHub>) -> Self {
        Self { hub }
    }
}

fn unavailable(what: &str, err: &CanonicalError) -> DomainError {
    DomainError::dependency_unavailable(TYPES_REGISTRY, what, err)
}

/// The registry answered a type without a document that was asked for.
fn incomplete(type_id: &str, field: &str) -> DomainError {
    DomainError::Internal {
        diagnostic: format!("the types registry answered `{type_id}` without its {field}"),
    }
}

#[async_trait]
impl PublishedSettings for RegistryPublishedSettings {
    async fn list(&self) -> Result<Vec<PublishedSetting>, DomainError> {
        let registry = client::<dyn PlatformTypesRegistryApi>(&self.hub)?;
        let mut settings = Vec::new();
        for base in PUBLISHED_SETTING_BASES {
            let pattern =
                GtsIdPattern::try_new(&format!("{base}*")).map_err(|e| DomainError::Internal {
                    diagnostic: format!("the published-setting pattern is not a GTS pattern: {e}"),
                })?;
            // Tombstones too: a setting whose type was deleted is retired, and
            // it can only be told from one that was never published by its
            // tombstone.
            let query = ListEntitiesRequest::matching(pattern)
                .with_lifecycle(LifecycleFilter::All)
                .with_projection(FieldSelection::with(&[
                    EntityField::Content,
                    EntityField::EffectiveTraits,
                ]));
            let listed = registry
                .list_type_schemas(&PlatformSecurityContext::outbound_marker(), query)
                .await
                .map_err(|e| unavailable("list the published setting types", &e))?;
            for schema in listed {
                let type_id = schema.type_id.to_string();
                let active = schema.lifecycle_status == LifecycleStatus::Active;
                let content = schema
                    .content
                    .ok_or_else(|| incomplete(&type_id, "authored content"))?;
                let effective_traits = schema
                    .effective_traits
                    .ok_or_else(|| incomplete(&type_id, "effective traits"))?;
                settings.push(PublishedSetting {
                    type_id,
                    active,
                    content,
                    effective_traits,
                });
            }
        }
        Ok(settings)
    }
}

#[async_trait]
impl PublishedTypeSource for RegistryPublishedSettings {
    async fn published_type(&self, key: &SettingKey) -> Result<Option<PublishedType>, DomainError> {
        let type_id = GtsTypeId::try_new(key.as_str()).map_err(|e| DomainError::Internal {
            diagnostic: format!("setting key `{key}` is not a GTS type id: {e}"),
        })?;
        let options = ReadOptions::new().with_projection(FieldSelection::with(&[
            EntityField::ResolvedSchema,
            EntityField::EffectiveTraits,
        ]));
        let registry = client::<dyn PlatformTypesRegistryApi>(&self.hub)?;
        let schema = match registry
            .get_type_schema(
                &PlatformSecurityContext::outbound_marker(),
                &type_id,
                options,
            )
            .await
        {
            Ok(schema) => schema,
            Err(CanonicalError::NotFound { .. }) => return Ok(None),
            Err(err) => return Err(unavailable("read a published setting type", &err)),
        };
        Ok(Some(PublishedType {
            resolved_schema: schema
                .resolved_schema
                .ok_or_else(|| incomplete(key.as_str(), "resolved schema"))?,
            effective_traits: schema
                .effective_traits
                .ok_or_else(|| incomplete(key.as_str(), "effective traits"))?,
        }))
    }
}

#[cfg(test)]
#[path = "published_settings_tests.rs"]
mod published_settings_tests;
