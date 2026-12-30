//! The types registry as the source of value types.
//!
//! Which of the registry's two contracts a read goes through follows from whom
//! it is made for ([`TypeReader`]): a request's reads go to the tenant contract
//! with the caller's own context, so the registry decides what that caller may
//! see and its refusal is the caller's answer; work nobody asked for goes to
//! the platform contract. The clients are looked up in the hub at first use:
//! the runtime binds them, embedded or remote, and neither is an ordering
//! claim on this gear's `init`.
//!
//! Every document is read as the registry materialized it. Nothing here merges
//! a parent chain or a trait set again.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::{CanonicalError, InvalidArgument};
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::reason::unauthenticated::TENANT_AUTHENTICATION_UNAVAILABLE;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsInstanceId, GtsTypeId, Instance, LifecycleStatus, Ownership,
    PlatformTypesRegistryApi, PlatformTypesRegistryApiExt, ReadOptions, TypeSchema,
    TypesRegistryApi, TypesRegistryApiExt,
};

use crate::domain::declaration::TypeTraits;
use crate::domain::error::DomainError;
use crate::domain::validation::TypeReader;
use crate::infra::type_validator::{RegisteredType, SchemaSource};

/// The dependency as a refusal and a log line name it.
pub(crate) const TYPES_REGISTRY: &str = "types registry";

/// How long one read of the registry may take before it counts as an outage.
///
/// A bound of this gear's own: some reads run while a transaction of this
/// gear is open, and what holds its rows may not wait as long as a client is
/// willing to retry.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Value types and instances, read from the types registry.
pub struct RegistryTypes {
    hub: Arc<ClientHub>,
    timeout: Duration,
}

impl RegistryTypes {
    /// Read through the registry clients this hub holds.
    #[must_use]
    pub const fn new(hub: Arc<ClientHub>) -> Self {
        Self {
            hub,
            timeout: DEFAULT_READ_TIMEOUT,
        }
    }

    /// Replace [`DEFAULT_READ_TIMEOUT`].
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Type schemas by id, every asked id a key of the answer.
    async fn type_schemas(
        &self,
        reader: TypeReader<'_>,
        ids: &[GtsTypeId],
        fields: &[EntityField],
    ) -> Result<HashMap<GtsTypeId, Option<TypeSchema>>, DomainError> {
        let options = fresh(fields);
        let read = async {
            match reader {
                TypeReader::Caller(ctx) => {
                    let api = client::<dyn TypesRegistryApi>(&self.hub)?;
                    TypesRegistryApiExt::batch_get_type_schemas(&*api, ctx, ids, options).await
                }
                TypeReader::Service => {
                    let api = client::<dyn PlatformTypesRegistryApi>(&self.hub)?;
                    let ctx = PlatformSecurityContext::outbound_marker();
                    PlatformTypesRegistryApiExt::batch_get_type_schemas(&*api, &ctx, ids, options)
                        .await
                }
            }
            .map_err(|err| read_failure(reader, "read a value type", &err))
        };
        self.bounded("read a value type", read).await
    }

    /// Instances by id, every asked id a key of the answer.
    async fn instances(
        &self,
        reader: TypeReader<'_>,
        ids: &[GtsInstanceId],
    ) -> Result<HashMap<GtsInstanceId, Option<Instance>>, DomainError> {
        let options = fresh(&[]);
        let read = async {
            match reader {
                TypeReader::Caller(ctx) => {
                    let api = client::<dyn TypesRegistryApi>(&self.hub)?;
                    TypesRegistryApiExt::batch_get_instances(&*api, ctx, ids, options).await
                }
                TypeReader::Service => {
                    let api = client::<dyn PlatformTypesRegistryApi>(&self.hub)?;
                    let ctx = PlatformSecurityContext::outbound_marker();
                    PlatformTypesRegistryApiExt::batch_get_instances(&*api, &ctx, ids, options)
                        .await
                }
            }
            .map_err(|err| read_failure(reader, "resolve instances", &err))
        };
        self.bounded("resolve instances", read).await
    }

    async fn bounded<T>(
        &self,
        operation: &str,
        read: impl Future<Output = Result<T, DomainError>> + Send,
    ) -> Result<T, DomainError> {
        match tokio::time::timeout(self.timeout, read).await {
            Ok(outcome) => outcome,
            Err(_) => Err(DomainError::dependency_unavailable(
                TYPES_REGISTRY,
                operation,
                format!("no answer within {:?}", self.timeout),
            )),
        }
    }
}

/// What the registry holds now, not what a client cache held a moment ago: a
/// type may be revised under its id, and one read decides whether a value is a
/// credential.
fn fresh(fields: &[EntityField]) -> ReadOptions {
    ReadOptions::new()
        .with_projection(FieldSelection::with(fields))
        .with_fresh(true)
}

/// A registry client the runtime bound into the hub.
pub(crate) fn client<T: ?Sized + Send + Sync + 'static>(
    hub: &ClientHub,
) -> Result<Arc<T>, DomainError> {
    hub.try_get::<T>().ok_or_else(|| {
        DomainError::dependency_unavailable(
            TYPES_REGISTRY,
            "be reached",
            "no client for it in the ClientHub",
        )
    })
}

/// The reason the toolkit's listener gives when it refuses a tenant route
/// because no tenant authenticator is installed. The toolkit spells it in its
/// middleware and exports no name for it.
const TENANT_AUTH_NOT_CONFIGURED: &str = "TENANT_AUTH_NOT_CONFIGURED";

/// Whether the registry's host refused because it can authenticate no caller
/// at all, whatever credential the request carries.
fn authenticates_nobody(err: &CanonicalError) -> bool {
    matches!(
        err,
        CanonicalError::Unauthenticated { ctx, .. } if matches!(
            ctx.reason.as_deref(),
            Some(TENANT_AUTH_NOT_CONFIGURED | TENANT_AUTHENTICATION_UNAVAILABLE)
        )
    )
}

/// A failed read, as the one it was made for is told.
///
/// A refusal of the caller is the caller's answer and never an outage. A
/// refusal of this service is a fault of the deployment the caller has no part
/// in, and reads as an outage, as does a registry that authenticates nobody:
/// told as a refusal, it would send a caller with a good session to sign in
/// again. The identifiers are checked before the call, so a refused argument is
/// this service's own fault.
fn read_failure(reader: TypeReader<'_>, operation: &str, err: &CanonicalError) -> DomainError {
    if authenticates_nobody(err) {
        return DomainError::dependency_unavailable(TYPES_REGISTRY, operation, err);
    }
    match (reader, err) {
        (TypeReader::Caller(_), CanonicalError::Unauthenticated { .. }) => {
            DomainError::Unauthenticated {
                dependency: TYPES_REGISTRY,
            }
        }
        (TypeReader::Caller(_), CanonicalError::PermissionDenied { .. }) => {
            DomainError::Unauthorized {
                resource: "value_type",
            }
        }
        (_, CanonicalError::InvalidArgument { .. }) => DomainError::Internal {
            diagnostic: format!(
                "the types registry refused to {operation}: {}",
                refusal_text(err)
            ),
        },
        _ => DomainError::dependency_unavailable(TYPES_REGISTRY, operation, err),
    }
}

/// What the registry said in refusing an argument. The canonical error's own
/// text names only the category when the refusal is a list of field
/// violations, so their descriptions are spelled out.
pub(crate) fn refusal_text(err: &CanonicalError) -> String {
    if let CanonicalError::InvalidArgument {
        ctx: InvalidArgument::FieldViolations { field_violations },
        ..
    } = err
        && !field_violations.is_empty()
    {
        return field_violations
            .iter()
            .map(|violation| violation.description.as_str())
            .collect::<Vec<_>>()
            .join("; ");
    }
    err.to_string()
}

/// The registry answered a type without a document that was asked for.
fn incomplete(type_id: &GtsTypeId, document: &str) -> DomainError {
    DomainError::Internal {
        diagnostic: format!("the types registry answered `{type_id}` without its {document}"),
    }
}

/// The type and every type it derives from, the type first: each prefix of a
/// chained id that ends a segment.
fn chain_of(type_id: &GtsTypeId) -> Vec<GtsTypeId> {
    let id: &str = type_id.as_ref();
    let mut chain: Vec<GtsTypeId> = id
        .match_indices('~')
        .map(|(end, _)| GtsTypeId::new(&id[..=end]))
        .collect();
    chain.reverse();
    chain
}

/// An active type; a deleted one is a type nobody can use any more, which to
/// this gear is the same as one that was never registered.
fn active(schema: Option<TypeSchema>) -> Option<TypeSchema> {
    schema.filter(|schema| schema.lifecycle_status == LifecycleStatus::Active)
}

#[async_trait]
impl SchemaSource for RegistryTypes {
    async fn type_schema(
        &self,
        reader: TypeReader<'_>,
        type_id: &str,
    ) -> Result<Option<RegisteredType>, DomainError> {
        // Not a type id at all: nothing is registered under it, and the
        // registry is not asked.
        let Ok(type_id) = GtsTypeId::try_new(type_id) else {
            return Ok(None);
        };
        let chain = chain_of(&type_id);
        let mut found = self
            .type_schemas(
                reader,
                &chain,
                &[
                    EntityField::Content,
                    EntityField::ResolvedSchema,
                    EntityField::EffectiveTraits,
                ],
            )
            .await?;
        let Some(leaf) = active(found.remove(&type_id).flatten()) else {
            return Ok(None);
        };
        let mut authored = Vec::with_capacity(chain.len());
        authored.push(
            leaf.content
                .ok_or_else(|| incomplete(&type_id, "authored content"))?,
        );
        for id in &chain[1..] {
            let ancestor = found
                .remove(id)
                .flatten()
                .ok_or_else(|| DomainError::Internal {
                    diagnostic: format!(
                        "the types registry holds `{type_id}` but not `{id}`, which it \
                             derives from"
                    ),
                })?;
            authored.push(
                ancestor
                    .content
                    .ok_or_else(|| incomplete(id, "authored content"))?,
            );
        }
        Ok(Some(RegisteredType {
            authored,
            resolved_schema: leaf
                .resolved_schema
                .ok_or_else(|| incomplete(&type_id, "resolved schema"))?,
            effective_traits: leaf
                .effective_traits
                .ok_or_else(|| incomplete(&type_id, "effective traits"))?,
            tenant_owned: leaf.ownership != Ownership::Global,
        }))
    }

    async fn resolve_instances(
        &self,
        reader: TypeReader<'_>,
        instance_ids: &[&str],
    ) -> Result<HashMap<String, String>, DomainError> {
        // What is no instance id names no instance; the rest is asked at once.
        let ids: Vec<GtsInstanceId> = instance_ids
            .iter()
            .filter_map(|id| GtsInstanceId::try_new(id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .instances(reader, &ids)
            .await?
            .into_iter()
            .filter_map(|(id, instance)| {
                instance
                    .filter(|instance| instance.lifecycle_status == LifecycleStatus::Active)
                    .map(|instance| (id.to_string(), instance.type_id.to_string()))
            })
            .collect())
    }
}

#[async_trait]
impl TypeTraits for RegistryTypes {
    async fn effective_traits(
        &self,
        reader: TypeReader<'_>,
        type_ids: &[String],
    ) -> Result<HashMap<String, Option<Value>>, DomainError> {
        let mut traits: HashMap<String, Option<Value>> =
            type_ids.iter().map(|id| (id.clone(), None)).collect();
        let ids: Vec<GtsTypeId> = type_ids
            .iter()
            .filter_map(|id| GtsTypeId::try_new(id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(traits);
        }
        for (id, schema) in self
            .type_schemas(reader, &ids, &[EntityField::EffectiveTraits])
            .await?
        {
            let Some(schema) = active(schema) else {
                continue;
            };
            let effective = schema
                .effective_traits
                .ok_or_else(|| incomplete(&id, "effective traits"))?;
            traits.insert(id.to_string(), Some(effective));
        }
        Ok(traits)
    }
}

#[cfg(test)]
#[path = "registry_types_tests.rs"]
mod registry_types_tests;
