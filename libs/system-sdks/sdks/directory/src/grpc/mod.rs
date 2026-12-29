//! Directory Service gRPC Layer
//!
//! This crate provides gRPC transport for the directory service.
//! It includes generated protobuf types and client/server implementations.
mod client;

// Generated protobuf types for DirectoryService
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::empty_structs_with_brackets,
    warnings
)] // protoc problem
pub mod directory {
    tonic::include_proto!("directory.v1");
}

// Re-export common types for DirectoryService
pub use directory::directory_service_client::DirectoryServiceClient;
pub use directory::directory_service_server::{DirectoryService, DirectoryServiceServer};
// The generated `InstanceState` / `ReportedState` enums are re-exported under
// aliases so they do not collide with the domain `api` types at the crate root.
pub use directory::InstanceState as ProtoInstanceState;
pub use directory::RegistrationLease as ProtoRegistrationLease;
pub use directory::ReportedState as ProtoReportedState;
pub use directory::{
    DeregisterInstanceRequest, GrpcServiceEndpoint, HeartbeatRequest, InstanceInfo,
    ListAllInstancesRequest, ListAllInstancesResponse, ListInstancesRequest, ListInstancesResponse,
    RegisterInstanceRequest, RegisterInstanceResponse, ResolveGrpcServiceRequest,
    ResolveGrpcServiceResponse, ResolveRestServiceRequest, ResolveRestServiceResponse,
};

// Re-export the gRPC client implementation
pub use client::{CHILD_INCARNATION_HEADER, DirectoryGrpcClient};

/// Service name constant for `DirectoryService`
pub const DIRECTORY_SERVICE_NAME: &str =
    <DirectoryServiceServer<()> as tonic::server::NamedService>::NAME;
