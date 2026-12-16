#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

mod cache;
pub mod contract;
pub mod error;
pub mod ext;
pub mod field;
pub mod gts;
pub mod item_failure;
pub mod models;
#[cfg(any(feature = "rest-client", feature = "rest-server"))]
mod paths;
mod payload;
#[cfg(any(test, feature = "plugin-discovery"))]
pub mod plugin_discovery;
pub mod precondition;
pub mod publication;
pub mod reason;
mod reconciliation;
#[cfg(feature = "rest-server")]
mod rest_binding;
#[cfg(feature = "rest-client")]
mod rest_client;

#[cfg(any(test, feature = "test-util"))]
#[expect(
    clippy::expect_used,
    reason = "test support: a malformed fixture identifier is a bug in the test"
)]
pub mod testing_platform;

pub use cache::{CacheSettings, CachedPlatformTypesRegistry, CachedTypesRegistry};
pub use contract::{
    PlatformTypesRegistryApi, TypesRegistryApi, platform_types_registry_api_ir,
    types_registry_api_ir,
};
pub use error::{FieldIssue, TypesRegistryError};
pub use ext::{PlatformTypesRegistryApiExt, TypesRegistryApiExt};
pub use gts::{OPERATION_RESOURCE_TYPE, TYPE_RESOURCE_TYPE};
pub use item_failure::{AdmissionFailure, AdmissionFailureReason, DependencyKind};
pub use models::{
    BatchGetEntitiesRequest, BatchGetEntitiesResponse, BatchGetItem, CandidateStatus, Cursor,
    DeleteEntitiesRequest, DeleteItem, DeletionItemResult, DeletionOperation, DeletionOutcome,
    Entity, EntityField, EntityFilter, EntityIdentity, EntityKey, EntityKind, EntityLookup,
    FieldSelection, IdempotencyKey, Instance, JsonDocument, LifecycleFilter, LifecycleStatus,
    ListEntitiesRequest, ListEntitiesResponse, Operation, OperationStatus, Origin, Ownership,
    PageRequest, Projection, Provenance, PublisherContext, PublisherVersion, PublisherVersionError,
    ReadOptions, RegisterEntitiesRequest, RegisterItem, RegistrationItemResult,
    RegistrationOperation, RegistrationOutcome, TypeSchema, Validator,
};

pub use payload::CompilePayloadValidatorError;
#[cfg(any(test, feature = "plugin-discovery"))]
pub use plugin_discovery::{PluginDiscoveryError, list_plugin_instances, plugin_client};
pub use publication::{Publication, PublicationError};
pub use reconciliation::{
    ReconcileOptions, ReconcileOutcome, ReconcilePendingCause, ReconcileReport, ReconcileStop,
    Reconciliation, STARTUP_PUBLICATION_DEADLINE,
};
#[cfg(feature = "rest-server")]
pub use rest_binding::{
    platform_types_registry_api_rest_http_binding, types_registry_api_rest_http_binding,
};
#[cfg(feature = "rest-client")]
pub use rest_client::{
    PLATFORM_BASE_PATH, PlatformTypesRegistryApiRestClient,
    PlatformTypesRegistryApiRestResolvingClient, TENANT_BASE_PATH, TypesRegistryApiRestClient,
    TypesRegistryApiRestResolvingClient,
};

// Legacy API and model re-exports.
mod legacy;

#[cfg(feature = "test-util")]
pub use legacy::testing;

pub use legacy::api::TypesRegistryClient;
pub use legacy::models::{
    AncestorIter, GtsInstance, GtsTypeSchema, InstanceQuery, RegisterResult, RegisterSummary,
    TypeSchemaQuery, is_type_schema_id,
};

// Re-export GTS identifiers and native payload-validation types for SDK consumers.
pub use ::gts::{
    CompilePayloadValidatorError as GtsCompilePayloadValidatorError, GtsId, GtsIdPattern,
    GtsIdSegment, GtsInstanceId, GtsTypeId, PayloadValidationError, PayloadValidator,
};

#[cfg(test)]
mod payload_tests;
