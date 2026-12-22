//! Directory Service Contracts
//!
//! Domain contracts and client interfaces for the directory service.
//! This crate provides the `DirectoryClient` trait and related types that
//! define the contract for service discovery and instance management.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

mod api;
#[cfg(feature = "grpc")]
mod grpc;
pub mod labels;

pub use api::{
    DirectoryClient, DirectoryExpiredRegistrationSession, DirectoryInvalidArgument,
    DirectoryLeaseConflict, DirectoryNotFound, DirectoryPermissionDenied,
    DirectoryServiceNameConflict, GrpcServiceInfo, InstanceState, LabelSelector, RegisterAck,
    RegisterInstanceInfo, RegistrationLease, ReportedState, ServiceEndpoint, ServiceInstanceInfo,
    registration_session_expires_at,
};
#[cfg(feature = "grpc")]
pub use grpc::*;
pub use labels::{
    LabelValidationError, MAX_LABEL_KEY_LEN, MAX_LABEL_VALUE_LEN, MAX_LABELS, validate_labels,
    validate_selector,
};
