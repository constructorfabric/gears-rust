//! Types-registry adapter behind the [`ContractRegistry`] port.
//!
//! The adapter caches nothing across calls: every check re-resolves through the
//! platform registry client, so a contract update takes effect immediately. The
//! client owns whatever short-lived caching it chooses to do internally.

use std::sync::Arc;

use async_trait::async_trait;
use gts::GtsTypeId;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    EntityField, FieldSelection, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Projection, ReadOptions, TypeSchema,
};

use crate::domain::{ContractRegistry, ContractRegistryError};

/// Resolves licensing contracts through the platform types-registry client,
/// in this process or remote.
pub struct GtsContractRegistry {
    hub: Arc<ClientHub>,
}

impl GtsContractRegistry {
    #[must_use]
    pub fn new(hub: Arc<ClientHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl ContractRegistry for GtsContractRegistry {
    async fn contract_schema(&self, type_id: &str) -> Result<TypeSchema, ContractRegistryError> {
        let id = GtsTypeId::try_new(type_id)
            .map_err(|e| ContractRegistryError::MalformedTypeId(e.to_string()))?;
        // Resolved per call rather than captured during `init()`, so a missing
        // registry client is an unavailable answer, not a failed start-up.
        let registry = self
            .hub
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| ContractRegistryError::Unavailable(e.to_string()))?;
        let options =
            ReadOptions::new().with_projection(Projection::Select(FieldSelection::with(&[
                EntityField::Content,
                EntityField::ResolvedSchema,
                EntityField::EffectiveTraits,
            ])));
        let schema = registry
            .get_type_schema(&PlatformSecurityContext::outbound_marker(), &id, options)
            .await
            .map_err(|err| match err {
                CanonicalError::NotFound { .. } => ContractRegistryError::Unregistered,
                // A kind-mismatched id is the caller's fault: the registry
                // reports it as InvalidArgument, not as an outage.
                CanonicalError::InvalidArgument { detail, .. } => {
                    ContractRegistryError::MalformedTypeId(detail)
                }
                other => ContractRegistryError::Unavailable(other.to_string()),
            })?;
        if schema.lifecycle_status == LifecycleStatus::Deleted {
            return Err(ContractRegistryError::Unregistered);
        }
        Ok(schema)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "types_registry_tests.rs"]
mod types_registry_tests;
