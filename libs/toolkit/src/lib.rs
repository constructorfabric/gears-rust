#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! # `ToolKit` - Declarative Gear System
//!
//! A unified crate for building modular applications with declarative gear definitions.
//!
//! ## Features
//!
//! - **Declarative**: Use `#[gear(...)]` attribute to declare gears
//! - **Auto-discovery**: Gears are automatically discovered via inventory
//! - **Type-safe**: Compile-time validation of capabilities
//! - **Phase-based lifecycle**: executed by `HostRuntime` (see `runtime/host_runtime.rs` docs)
//!
//! ## Golden Path: Stateless Handlers
//!
//! For optimal performance and readability, prefer stateless handlers that receive
//! `Extension<T>` and other extractors rather than closures that capture environment.
//!
//! ### Recommended Pattern
//!
//! ```rust,ignore
//! use axum::{Extension, Json};
//! use toolkit::api::{OperationBuilder, Problem};
//! use std::sync::Arc;
//!
//! async fn list_users(
//!     Extension(svc): Extension<Arc<UserService>>,
//! ) -> Result<Json<Vec<UserDto>>, Problem> {
//!     let users = svc.list_users().await.map_err(Problem::from)?;
//!     Ok(Json(users))
//! }
//!
//! pub fn router(service: Arc<UserService>) -> axum::Router {
//!     let op = OperationBuilder::get("/users-info/v1/users")
//!         .summary("List users")
//!         .handler(list_users)
//!         .json_response(200, "List of users")
//!         .standard_errors(&registry);
//!
//!     axum::Router::new()
//!         .route("/users-info/v1/users", axum::routing::get(list_users))
//!         .layer(Extension(service))
//!         .layer(op.to_layer())
//! }
//! ```
//!
//! ### Benefits
//!
//! - **Performance**: No closure captures or cloning on each request
//! - **Readability**: Clear function signatures show exactly what data is needed
//! - **Testability**: Easy to unit test handlers with mock state
//! - **Type Safety**: Compile-time verification of dependencies
//! - **Flexibility**: Individual service injection without coupling
//!
//! ## Basic Gear Example
//!
//! ```rust,ignore
//! use toolkit::{gear, Gear, DbGear, RestfulGear, StatefulGear};
//!
//! // A co-located provider of a contract declared with `#[toolkit::consumes]`
//! // starts first; `after` orders without a contract and links nothing.
//! #[derive(Default)]
//! #[gear(name = "user", after = ["audit"], capabilities = [db, rest, stateful])]
//! pub struct UserGear;
//!
//! // Implement the declared capabilities...
//! ```

// When running tests, make ::toolkit resolve to this crate so macros work
#[cfg(test)]
extern crate self as toolkit;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod test_tracing;

pub use anyhow::Result;
pub use async_trait::async_trait;

// Re-export tokio so `#[gear(...)]`-generated code can reference
// `::toolkit::tokio::...` without requiring gears to add a direct tokio dep.
pub use tokio;

// Re-export inventory for user convenience
pub use inventory;

// Gear system exports
pub use crate::contracts::*;
pub use crate::contracts::{GrpcServiceCapability, RegisterGrpcServiceFn};

// Configuration gear
pub mod config;
pub use config::{ConfigError, ConfigProvider, gear_config_or_default, gear_config_required};

// Context gear
pub mod context;
pub use context::{GearContextBuilder, GearCtx};

// Gear system implementations for macro code
pub mod client_hub;
pub mod registry;

// Re-export main types
pub use client_hub::ClientHub;
pub use registry::GearRegistry;

// Re-export the macros from the proc-macro crate
pub use toolkit_contract::{
    ContractError, GrpcRepr, GrpcReprScalar, ProtoBridge, QueryParams, consumes, contract,
    grpc_contract, provides, rest_contract,
};
pub use toolkit_macros::{ExpandVars, domain_model, gear, lifecycle};

pub mod contract_support {
    // Re-export only the items referenced from generated macro code (see
    // `toolkit-contract-macros::support::contract_support_path`). Keep this
    // list minimal to avoid leaking unrelated `toolkit_contract` surface.
    #[cfg(feature = "contract-grpc-client")]
    pub use toolkit_contract::grpc;
    pub use toolkit_contract::{
        contract, descriptor, error, grpc_repr, ir, policy, query, runtime, wiring,
    };
}

// Re-export var_expand gear so derive-generated impls resolve via ::toolkit::var_expand
pub use toolkit_utils::var_expand;

// Core gear contracts and traits
pub mod contracts;
mod grpc_registration;
// Type-safe API operation builder
pub mod api;
pub use api::{
    IntoCanonical, OpenApiInfo, OpenApiRegistry, OpenApiRegistryImpl, OperationBuilder,
    error_mapping_middleware,
};
pub use toolkit_odata::{Page, PageInfo};

// HTTP utilities
pub mod http;
pub use http::sse::SseBroadcaster;

// Telemetry utilities
pub mod telemetry;

pub mod backends;
pub mod clients_config;
pub mod gts_publication;
pub mod lifecycle;
pub mod plugins;
pub mod runtime;
pub mod wiring;

pub use runtime::{DependencyChecker, ReadinessHealthcheck};

// Domain layer marker traits for DDD enforcement
pub mod domain;
pub use domain::{DomainErrorMarker, DomainModel};

// Directory API for service discovery
pub mod directory;
pub use directory::{
    DirectoryClient, GrpcServiceInfo, RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo,
};

// REST healthcheck infrastructure. Module private so types have one public path
// (flat re-export below), not two.
mod healthcheck;
pub use healthcheck::{
    Healthcheck, HealthcheckComponentReport, HealthcheckReport, HealthcheckResult,
    HealthcheckStatus, RestHealthcheckRegistry,
};

// Consumer-side discovery wiring for eventual readiness.
pub mod discovery;
pub use discovery::{ConsumerRegistration, DirectoryEndpointResolver};

// GTS schema support
pub mod gts;

// Security context scoping wrapper (re-exported from toolkit-sdk)
pub use toolkit_sdk::{Secured, WithSecurityContext};

pub use backends::{
    BackendKind, ChildObserver, GearRuntimeBackend, InstanceHandle, LocalProcessBackend,
    OopBackend, OopGearConfig, OopSpawnConfig, RestartPolicy,
};
pub use lifecycle::{
    DEFAULT_READY_WARN_AFTER, Lifecycle, Runnable, Status, StopReason, WithLifecycle,
};
pub use plugins::GtsPluginSelector;
pub use runtime::{
    DEFAULT_INIT_DEADLINE, DEFAULT_SHUTDOWN_DEADLINE, DbOptions, Endpoint, GearInstance,
    GearManager, OopGearSpawnConfig, OopSpawnOptions, RunOptions, ShutdownOptions, run,
};

#[cfg(feature = "bootstrap")]
pub mod bootstrap;
