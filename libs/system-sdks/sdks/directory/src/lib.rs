//! Directory Service Contracts
//!
//! Domain contracts and client interfaces for the directory service.
//! This crate provides the `DirectoryClient` trait and related types that
//! define the contract for service discovery and instance management.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

mod api;
mod exclusions;
#[cfg(feature = "grpc")]
mod grpc;
pub mod labels;
mod scoped;

pub use api::{
    DirectoryClient, DirectoryExpiredRegistrationSession, DirectoryInvalidArgument,
    DirectoryLeaseConflict, DirectoryNotFound, DirectoryPermissionDenied, DirectoryScopeRequired,
    DirectoryServiceNameConflict, DirectoryUnavailable, DirectoryUnsupported, GrpcServiceInfo,
    InstanceState, LabelSelector, RegisterAck, RegisterInstanceInfo, RegistrationLease,
    ReportedState, ServiceEndpoint, ServiceInstanceInfo, registration_session_expires_at,
};
pub use exclusions::{
    DirectoryExclusionsUnsupported, EndpointExclusions, MAX_ENDPOINT_URI_LEN,
    MAX_EXCLUDED_ENDPOINTS,
};
#[cfg(feature = "grpc")]
pub use grpc::*;
pub use labels::{
    LabelValidationError, MAX_LABEL_KEY_LEN, MAX_LABEL_VALUE_LEN, MAX_LABELS, validate_labels,
    validate_selector,
};
pub use scoped::{
    DirectoryAmbiguousTarget, SCOPED_CONTRACT_LABEL, SCOPED_SCOPE_LABEL, ScopedContract,
    ScopedTarget, ScopedTransport, encode_scope,
};
// Shared by the directory implementations in this repository. Not part of the
// supported SDK surface.
#[doc(hidden)]
pub use scoped::{validate_cross_gear_selector, validate_grpc_services};
