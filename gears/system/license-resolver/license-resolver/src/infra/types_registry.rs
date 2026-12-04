//! Types-registry adapter behind the [`ContractRegistry`] port.
//!
//! The adapter caches nothing across calls: every check re-resolves through the
//! registry client, so a contract update takes effect immediately. The client
//! owns whatever short-lived caching it chooses to do internally. A tenant-plane
//! check reads through `TypesRegistryApi` under its caller's context, so the
//! registry can authorize the caller; a platform-plane check reads through
//! `PlatformTypesRegistryApi`.

use std::sync::Arc;

use async_trait::async_trait;
use gts::GtsTypeId;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::{
    EntityField, FieldSelection, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Projection, ReadOptions, TypeSchema, TypesRegistryApi,
    TypesRegistryApiExt,
};

use crate::domain::{ContractRegistry, ContractRegistryError, RegistryCaller};

/// Resolves licensing contracts through the types-registry clients, in this
/// process or remote: the tenant API for a request's caller, the platform API
/// otherwise.
pub struct GtsContractRegistry {
    hub: Arc<ClientHub>,
}

impl GtsContractRegistry {
    #[must_use]
    pub fn new(hub: Arc<ClientHub>) -> Self {
        Self { hub }
    }

    async fn read(
        &self,
        caller: RegistryCaller<'_>,
        id: &GtsTypeId,
    ) -> Result<TypeSchema, ContractRegistryError> {
        let unavailable =
            |e: &dyn std::fmt::Display| ContractRegistryError::Unavailable(e.to_string());
        let options =
            ReadOptions::new().with_projection(Projection::Select(FieldSelection::with(&[
                EntityField::Content,
                EntityField::ResolvedSchema,
                EntityField::EffectiveTraits,
            ])));
        // Resolved per call rather than captured during `init()`: the registry
        // clients are consumed contracts, wired after this gear's `init`.
        let read = match caller {
            RegistryCaller::Platform => {
                let registry = self
                    .hub
                    .get::<dyn PlatformTypesRegistryApi>()
                    .map_err(|e| unavailable(&e))?;
                registry
                    .get_type_schema(&PlatformSecurityContext::outbound_marker(), id, options)
                    .await
            }
            RegistryCaller::Request(ctx) => {
                let registry = self
                    .hub
                    .get::<dyn TypesRegistryApi>()
                    .map_err(|e| unavailable(&e))?;
                registry.get_type_schema(ctx, id, options).await
            }
        };
        read.map_err(|err| match err {
            CanonicalError::NotFound { .. } => ContractRegistryError::Unregistered,
            // A kind-mismatched id is the caller's fault: the registry
            // reports it as InvalidArgument, not as an outage.
            CanonicalError::InvalidArgument { detail, .. } => {
                ContractRegistryError::MalformedTypeId(detail)
            }
            // The registry refused the request's caller: that caller's
            // refusal, kept as answered, not an outage.
            refusal @ (CanonicalError::Unauthenticated { .. }
            | CanonicalError::PermissionDenied { .. })
                if matches!(caller, RegistryCaller::Request(_)) =>
            {
                ContractRegistryError::RefusedCaller(refusal)
            }
            other => unavailable(&other),
        })
    }
}

#[async_trait]
impl ContractRegistry for GtsContractRegistry {
    async fn contract_schema(
        &self,
        caller: RegistryCaller<'_>,
        type_id: &str,
    ) -> Result<TypeSchema, ContractRegistryError> {
        let id = GtsTypeId::try_new(type_id)
            .map_err(|e| ContractRegistryError::MalformedTypeId(e.to_string()))?;
        let schema = self.read(caller, &id).await?;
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
