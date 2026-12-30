//! [`TaskEngineApi`](crate::TaskEngineApi) over the REST API of the engine.
//!
//! A gear or a worker in another process uses this client; the code that
//! calls the trait does not change. Every call carries the bearer of the
//! `SecurityContext` it was made with, and the engine checks it again.

mod client;
mod resolving;
mod transport;
mod wire;

pub use client::{BASE_PATH, TaskEngineApiRestClient};
pub use resolving::TaskEngineApiRestResolvingClient;

/// The former name of [`TaskEngineApiRestClient`].
pub type TaskEngineRestClient = TaskEngineApiRestClient;
pub use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
