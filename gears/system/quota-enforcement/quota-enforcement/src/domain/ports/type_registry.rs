//! Output port for reads of metric and subject types from the platform
//! `types-registry` (ADR-0012). Its only production implementation is
//! `infra::types_registry::TypesRegistryReader`.

use std::collections::HashMap;

use async_trait::async_trait;
use gts::{GtsTypeId, PayloadValidator};
use serde_json::Value;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use crate::domain::error::DomainError;

/// The registry's freshness token of a type as QE read it: a conditional read
/// with it returns a document only when the type changed.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeEtag(pub Vec<u8>);

/// A registered type as the registry serves it now.
#[domain_model]
#[derive(Debug, Clone)]
pub struct RegisteredType {
    /// The type id.
    pub id: GtsTypeId,
    /// `x-gts-abstract: true` on the type's own schema.
    pub is_abstract: bool,
    /// Chain-merged trait values. `Value::Null` when the chain declares none.
    pub effective_traits: Value,
    /// The resolved schema.
    pub schema: Value,
    /// The payload validator compiled from the resolved schema, or why there
    /// is none (an abstract type, a schema that does not compile).
    pub payload: Result<PayloadValidator, String>,
    /// The same validator with the metric object's `id` left optional: a
    /// snapshot target carries `metadata` and cannot name an `id`.
    pub payload_without_id: Result<PayloadValidator, String>,
    /// The token of this content.
    pub etag: TypeEtag,
}

/// The registry's answer for one type.
#[domain_model]
#[derive(Debug, Clone)]
pub enum TypeRead {
    /// The type's current content.
    Found(Box<RegisteredType>),
    /// The type did not change since the token the read carried.
    Unchanged,
    /// The registry does not know the type, or holds it as deleted.
    Absent,
}

/// On whose behalf a read asks the registry.
#[domain_model]
#[derive(Clone, Copy)]
pub enum RegistryCaller<'a> {
    /// QE itself: start, scheduled reads, gauges, sweepers, and the resolver
    /// plugin path, which is a platform-plane call. Read through
    /// `PlatformTypesRegistryApi`.
    Platform,
    /// A request of QE's API, under its caller's context. Read through
    /// `TypesRegistryApi`, so the registry can authorize the caller.
    Request(&'a SecurityContext),
}

/// The registry as the catalogue needs it.
#[async_trait]
pub trait TypeRegistry: Send + Sync {
    /// Read `reads` from the registry itself as `caller`, bypassing any client
    /// cache, each conditional on its token when it carries one, within the
    /// adapter's time limit. Every asked id is answered; a type that is not
    /// global is answered as absent.
    ///
    /// # Errors
    ///
    /// - [`DomainError::TypesRegistryUnavailable`] when the read fails or
    ///   reaches its time limit.
    /// - [`DomainError::RegistryRefusedCaller`] when the registry refuses a
    ///   [`RegistryCaller::Request`] caller.
    async fn read_types(
        &self,
        caller: RegistryCaller<'_>,
        reads: Vec<(GtsTypeId, Option<TypeEtag>)>,
    ) -> Result<HashMap<GtsTypeId, TypeRead>, DomainError>;
}
