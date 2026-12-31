mod client_cleanup;
mod gear_manager;
mod grpc_installers;
mod host_runtime;
mod oop_children;
#[cfg(feature = "bootstrap")]
mod oop_registration;
#[cfg(feature = "bootstrap")]
mod oop_serve;
mod presence_manager;
mod readiness;
mod runner;
mod scoped_contracts;
mod system_context;
#[cfg(feature = "bootstrap")]
mod tls_listener;
#[cfg(test)]
#[cfg(feature = "bootstrap")]
pub(crate) mod tls_test_pki;

/// Shutdown signal handling utilities
pub mod shutdown;

#[cfg(test)]
mod client_cleanup_tests;
#[cfg(test)]
mod tests;

pub use client_cleanup::{ClientCleanup, ClientCleanupError, ClientCleanupFuture};

pub use gear_manager::{
    Endpoint, GearInstance, GearManager, GrpcServiceClaimError, GrpcServiceNameConflict,
    InstanceState, ReportedState,
};
pub use grpc_installers::{GearInstallers, GrpcInstallerData, GrpcInstallerStore, LateBatch};
pub use host_runtime::{
    DEFAULT_INIT_DEADLINE, DEFAULT_SHUTDOWN_DEADLINE, DbOptions, HostRuntime,
    TOOLKIT_DIRECTORY_ENDPOINT_ENV, TOOLKIT_INSTANCE_ID_ENV, TOOLKIT_MODULE_CONFIG_ENV,
};
// `DynBearerAuthenticator` / `DynInternalAuthenticator` used to be defined
// here; they now live in `toolkit_security`, so consumers import them from
// there rather than through this re-export.
pub use oop_children::ChildRegistrationTracker;
#[cfg(feature = "bootstrap")]
pub(crate) use oop_serve::request_limits_config;
#[cfg(feature = "bootstrap")]
pub use oop_serve::{
    DEFAULT_OOP_BODY_LIMIT_BYTES, DEFAULT_OOP_REQUEST_TIMEOUT, OopRequestLimits,
    OopRequestLimitsError, OopServeOptions, inject_inbound_traceparent,
};
/// Private environment handoff between the local supervisor and its child.
pub const TOOLKIT_CHILD_INCARNATION_ENV: &str = "TOOLKIT_CHILD_INCARNATION";
pub use presence_manager::{PresenceManager, ReportedStateSource};
/// Stays unresolved until the application group's migrations, GTS admission,
/// initialization and startup complete. The system group serves while it waits.
pub const PREPARATION_GATE: &str = "application/preparation";

pub use readiness::{
    DEFAULT_HEALTHCHECK_TIMEOUT, DependencyChecker, ReadinessHealthcheck, ReadinessLifecycle,
    ReadinessReport, ReadinessState,
};
#[cfg(feature = "bootstrap")]
pub use runner::run_oop_serving;
pub use runner::{
    ClientRegistration, OopGearSpawnConfig, OopSpawnOptions, RunOptions, ShutdownOptions, run,
};
pub use scoped_contracts::{
    InvalidScopedContract, ScopedClaimError, ScopedContractPolicy, ScopedServiceDenied,
};
pub use system_context::SystemContext;
#[cfg(feature = "bootstrap")]
pub(crate) use tls_listener::DEFAULT_MAX_HANDSHAKES;
#[cfg(feature = "bootstrap")]
pub use tls_listener::{
    DEFAULT_HANDSHAKE_TIMEOUT, HANDSHAKE_AUDIT_TARGET, HandshakeFailure, TlsConnection,
    TlsListener, TlsListenerOptions, TlsMakeService,
};
