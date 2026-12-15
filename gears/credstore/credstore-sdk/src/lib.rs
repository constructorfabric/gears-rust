// Updated: 2026-10-06 by Constructor Tech
#![doc = include_str!("../README.md")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// `credstore` publishes this crate's GTS declarations itself; see `gts`.
toolkit_gts::declare_gts_inventory!();

pub mod api;
#[cfg(feature = "conformance")]
pub mod conformance;
pub mod error;
pub mod field;
pub mod gts;
pub mod models;
pub mod plugin_api;
pub mod reason;
#[cfg(feature = "test-util")]
pub mod test_util;
pub mod types;

pub use ::gts::GtsId;
pub use api::CredStoreClientV2;
pub use error::CredStoreError;
pub use gts::{CREDENTIAL_RESOURCE_TYPE, CredStorePluginSpecV2, CredentialV1, SecretTypeTraits};
pub use models::{
    Credential, CredentialPatch, CredentialStatus, CredentialWrite, Fallback, InheritanceStatus,
    OwnRow, OwnerBound, OwnerId, PatchField, PutOutcome, PutPrecondition, RecordMarker, Secret,
    SecretListItem, SecretRef, SecretValidator, SecretValue, SecretWrite, SharingMode, StoreKey,
    TenantId, Validator, ValueVersion, WeakValidator, WritePrecondition,
};
pub use plugin_api::{
    BoxError, CredStorePluginClientV2, CredStorePluginDestroyerV2, CredStorePluginError,
    DestroySelector,
};
pub use types::{SECRET_TYPE_CATALOG, SecretType, SecretTypeDescriptor};
