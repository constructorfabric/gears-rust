//! The expense-reports example's reports service: one gear, `reports`, run in
//! the `api` or the `worker` role, chosen by its configuration.

pub mod config;
mod gear;
mod migrations;
mod validate;
pub mod worker;

pub use config::{
    Config, ConfigError, ConfigFile, Role, UnknownRole, WorkerTenant, WorkerTokenIssuer,
    WorkerTokenIssuerFile,
};
pub use gear::ReportsGear;
