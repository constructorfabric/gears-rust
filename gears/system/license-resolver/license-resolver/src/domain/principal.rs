//! Mapping of principal types to Subject contract types.

use std::collections::HashMap;
use std::sync::Arc;

use gts::GtsTypeId;
use toolkit_macros::domain_model;

use super::error::DomainError;
use super::ports::{ContractRegistry, ContractRegistryError, RegistryCaller};

#[domain_model]
pub struct PrincipalMapper {
    subject_types: HashMap<String, GtsTypeId>,
    registry: Arc<dyn ContractRegistry>,
}

impl PrincipalMapper {
    #[must_use]
    pub fn new(
        subject_types: HashMap<String, GtsTypeId>,
        registry: Arc<dyn ContractRegistry>,
    ) -> Self {
        Self {
            subject_types,
            registry,
        }
    }

    /// The Subject contract type for `principal_type`: its own entry, else the
    /// entry of its nearest ancestor. `None` when the principal is not mapped:
    /// an empty principal type, or one without an entry that is malformed,
    /// unregistered or has no mapped ancestor. An exact entry applies without
    /// the registry, registered or not.
    ///
    /// # Errors
    ///
    /// [`DomainError::TypesRegistryUnavailable`] — the ancestors could not be
    /// resolved; [`DomainError::RegistryRefusedCaller`] — the registry refused
    /// a request's caller.
    pub async fn subject_type(
        &self,
        caller: RegistryCaller<'_>,
        principal_type: &str,
    ) -> Result<Option<GtsTypeId>, DomainError> {
        if principal_type.is_empty() {
            return Ok(None);
        }
        if let Some(subject_type) = self.subject_types.get(principal_type) {
            return Ok(Some(subject_type.clone()));
        }
        if self.subject_types.is_empty() {
            return Ok(None);
        }
        match self.registry.contract_schema(caller, principal_type).await {
            // A registered type's chain is registered, so its id names the
            // ancestors: every `~` but the last ends one, nearest first.
            Ok(_) => Ok(principal_type
                .match_indices('~')
                .rev()
                .skip(1)
                .find_map(|(end, _)| self.subject_types.get(&principal_type[..=end]))
                .cloned()),
            Err(
                ContractRegistryError::Unregistered | ContractRegistryError::MalformedTypeId(_),
            ) => Ok(None),
            Err(ContractRegistryError::Unavailable(reason)) => {
                Err(DomainError::TypesRegistryUnavailable(reason))
            }
            Err(ContractRegistryError::RefusedCaller(refusal)) => {
                Err(DomainError::RegistryRefusedCaller(refusal))
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "principal_tests.rs"]
mod principal_tests;
