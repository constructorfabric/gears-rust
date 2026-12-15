//! The expense-reports example's reports service: one gear, `reports`, run in
//! the `api` or the `worker` role, chosen by its configuration.

mod api;
pub mod config;
mod domain;
mod gear;
mod migrations;
mod validate;
pub mod worker;

pub use config::{
    Config, ConfigError, ConfigFile, Role, UnknownRole, WorkerTenant, WorkerTokenIssuer,
    WorkerTokenIssuerFile,
};
pub use gear::ReportsGear;
