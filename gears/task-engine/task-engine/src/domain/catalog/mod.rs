//! The catalog: task types, queues and entry types as the engine uses them.
//!
//! These entities are registered in the Types Registry by other gears and,
//! where a deployment allows it, by tenants. Their settings are **untrusted
//! input** (PRD §5.12): [`parse`] checks every value against the engine's
//! limits before the engine uses it, and [`resolve`] computes the settings of
//! one task from its request, its type, its queue and the configuration.

pub mod model;
pub mod parse;
pub mod port;
pub mod resolve;

pub use port::{Catalog, CatalogError, CatalogKind};

pub use model::{
    Authority, AuthorityMode, CreatorCheck, EntryTypeSettings, QueueSettings, RetrySettings,
    SettingError, Standing, TaskTypeSettings, TimeoutSettings,
};
