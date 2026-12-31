//! Task Engine SDK.
//!
//! The public contract of the Task Engine gear:
//!
//! - [`TaskEngineApi`]: the client trait. Other gears get it from `ClientHub`.
//!   It has the same meaning in process and over REST.
//! - Models ([`models`], [`lease`], [`wait`]): transport-agnostic types with no
//!   serialization attributes.
//! - Closed enums ([`enums`]): engine-owned sets with stable numeric codes and
//!   stable wire names. Every decoder maps a value it does not know to
//!   `Unknown`.
//! - Reason codes ([`error`]): the `context.reason` values the engine puts into
//!   the platform canonical errors.
//! - GTS identifiers ([`gts`]) of the engine's types, permissions and events.
//!
//! The contract is the full p1 contract. It already has the fields that later
//! phases use (parent and child links, predecessors, all four wait kinds). The
//! engine rejects them with `FEATURE_NOT_AVAILABLE` until their phase; it never
//! accepts and ignores them.
//!
//! # Errors
//!
//! Every method returns [`TaskEngineError`], an alias of the platform
//! [`CanonicalError`]. Use [`Reason::of`] to read the engine's reason code.
//!
//! ```ignore
//! use task_engine_sdk::{Reason, TaskEngineApi};
//!
//! let te = hub.get::<dyn TaskEngineApi>()?;
//! match te.start_task(&ctx, &lease).await {
//!     Err(e) if Reason::of(&e) == Some(Reason::LeaseLost) => { /* stop the work */ }
//!     other => { other?; }
//! }
//! ```

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod api;
pub mod enums;
pub mod error;
pub mod gts;
pub mod lease;
pub mod models;
pub mod rest_binding;
#[cfg(feature = "rest-client")]
pub mod rest_client;
pub mod wait;
#[cfg(feature = "worker")]
pub mod worker;

pub use api::{TaskEngineApi, task_engine_api_ir};
pub use enums::{
    BackoffKind, CancelMode, DependencyMode, DetailLevel, Fault, PredecessorFailureAction,
    QueueKind, QueueOrder, SearchOrder, TaskEventType, TaskResultCode, TaskState, TimerType,
    Urgency, WaitConditionState, WaitKind, WaitMode, WaitTimeoutAction,
};
pub use error::{QueueResource, Reason, TaskEngineError, TaskResource};
pub use lease::{
    Claim, ClaimRequest, Claimed, DomainId, Lease, LeaseReturned, RegisterRequest, Registered,
};
pub use models::*;
pub use rest_binding::task_engine_api_rest_http_binding;
#[cfg(feature = "rest-client")]
pub use rest_client::{
    TaskEngineApiRestClient, TaskEngineApiRestResolvingClient, TaskEngineRestClient,
};
pub use toolkit_canonical_errors::{self, CanonicalError, Problem};
pub use wait::{WaitCondition, WaitConditionInfo, WaitGroup, WaitSpec, WaitTimeout};

#[cfg(test)]
mod enums_tests;
#[cfg(test)]
mod error_tests;
#[cfg(test)]
mod gts_tests;
#[cfg(test)]
mod models_tests;
#[cfg(test)]
mod rest_binding_tests;
