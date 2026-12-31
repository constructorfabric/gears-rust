#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
//! gRPC Hub Gear
//!
//! This gear builds and hosts the single `tonic::Server` instance for the process.

// === MODULE DEFINITION ===
mod dynamic_routes;
pub mod gear;
mod tls;
pub use gear::{GrpcHub, GrpcHubConfig};
pub use tls::{ClientAuth, ListenerTlsConfig, TlsConnectInfo};
