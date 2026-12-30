//! The catalog as the services see it.

use std::sync::Arc;

use async_trait::async_trait;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::model::{EntryTypeSettings, QueueSettings, SettingError, TaskTypeSettings};

/// The kind of a catalog entity, for error messages.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogKind {
    /// A task type.
    TaskType,
    /// A queue.
    Queue,
    /// An entry type.
    EntryType,
}

impl CatalogKind {
    /// Lower-case name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TaskType => "task type",
            Self::Queue => "queue",
            Self::EntryType => "entry type",
        }
    }
}

/// Why a catalog entity cannot be used.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    /// The entity does not exist, was removed, is of another kind, or the
    /// caller may not see it. The cases are not told apart on purpose.
    #[error("unknown {}: {id}", kind.as_str())]
    Unknown {
        /// The kind that was asked for.
        kind: CatalogKind,
        /// The identifier that was asked for.
        id: String,
    },
    /// The entity exists, but one of its settings is malformed or outside
    /// the engine's limits, so the engine does not use it.
    #[error("{} {id} cannot be used: {error}", kind.as_str())]
    Refused {
        /// The kind.
        kind: CatalogKind,
        /// The identifier.
        id: String,
        /// The setting and what is wrong with it.
        error: SettingError,
    },
    /// The Types Registry did not answer.
    #[error("the types registry is not available: {0}")]
    Unavailable(String),
}

/// Reads task types, queues and entry types.
///
/// Every read uses the caller's security context: an entity the caller
/// cannot see is [`CatalogError::Unknown`] (PRD §5.12 Visibility).
#[async_trait]
pub trait Catalog: Send + Sync {
    /// The task type with this GTS identifier.
    async fn task_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<TaskTypeSettings>, CatalogError>;

    /// The queue with this GTS identifier.
    async fn queue(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<QueueSettings>, CatalogError>;

    /// GTS identifier of the task type with this registry reference.
    async fn task_type_name(
        &self,
        ctx: &SecurityContext,
        uuid: Uuid,
    ) -> Result<String, CatalogError>;

    /// GTS identifier of the queue with this registry reference.
    async fn queue_name(&self, ctx: &SecurityContext, uuid: Uuid) -> Result<String, CatalogError>;

    /// Every queue of the platform, ordered by identifier. A registered
    /// queue the engine cannot use is left out.
    async fn queues(&self, ctx: &SecurityContext) -> Result<Vec<Arc<QueueSettings>>, CatalogError>;

    /// The entry type with this GTS identifier.
    async fn entry_type(
        &self,
        ctx: &SecurityContext,
        id: &str,
    ) -> Result<Arc<EntryTypeSettings>, CatalogError>;
}
