//! What the gear reports about its own operations, as a port.
//!
//! The service records one observation per public operation: which
//! operation, how it ended, how long it took, how many items it carried or
//! returned, and which bound cut its answer short. The OpenTelemetry adapter
//! is `infra::metrics`; a service built without one records nothing.
//!
//! No tenant and no type label: both are unbounded in a multi-tenant
//! deployment, and a label set that grows with the data is a cost the
//! metrics backend pays for every series.

use std::time::Duration;

use graph_storage_sdk::models::TruncationReason;
use toolkit_macros::domain_model;

use crate::domain::error::DomainError;

/// The public operations the service measures.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    RegisterTypes,
    TypeCompatibility,
    GetType,
    ListTypes,
    ListSourceNamespaces,
    TransferSourceNamespace,
    Ingest,
    DeleteNode,
    PurgeNode,
    PurgeScope,
    DeleteEdge,
    GetNode,
    GetNodes,
    GetEdge,
    ListNodeEdges,
    ListEdgesAmong,
    ProjectNodes,
    CountNodes,
    Search,
    Revision,
    Traverse,
    TraverseEdges,
    Neighborhood,
}

impl Operation {
    /// The `operation` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RegisterTypes => "register_types",
            Self::TypeCompatibility => "type_compatibility",
            Self::GetType => "get_type",
            Self::ListTypes => "list_types",
            Self::ListSourceNamespaces => "list_source_namespaces",
            Self::TransferSourceNamespace => "transfer_source_namespace",
            Self::Ingest => "ingest",
            Self::DeleteNode => "delete_node",
            Self::PurgeNode => "purge_node",
            Self::PurgeScope => "purge_scope",
            Self::DeleteEdge => "delete_edge",
            Self::GetNode => "get_node",
            Self::GetNodes => "get_nodes",
            Self::GetEdge => "get_edge",
            Self::ListNodeEdges => "list_node_edges",
            Self::ListEdgesAmong => "list_edges_among",
            Self::ProjectNodes => "project_nodes",
            Self::CountNodes => "count_nodes",
            Self::Search => "search",
            Self::Revision => "revision",
            Self::Traverse => "traverse",
            Self::TraverseEdges => "traverse_edges",
            Self::Neighborhood => "neighborhood",
        }
    }
}

/// Which bound cut an answer short: a traversal's reason, or a node read's
/// adjacency ceiling.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    Traversal(TruncationReason),
    Adjacency,
}

impl Cut {
    /// The `reason` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Traversal(reason) => reason.as_str(),
            Self::Adjacency => "adjacency",
        }
    }
}

/// How an operation ended: the `outcome` label, a closed set.
///
/// A vocabulary of its own, not the canonical categories a caller is answered
/// with. Each class but one answers with one category -- several under another
/// name, which the README's Metrics section lists. The exception is
/// `PermissionDenied`: a denied read is answered "not found", a write under
/// another producer's namespace `permission_denied`.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    InvalidArgument,
    LimitExceeded,
    Conflict,
    FailedPrecondition,
    NotFound,
    PermissionDenied,
    Unsupported,
    Unavailable,
    DeadlineExceeded,
    Cancelled,
    DataLoss,
    Internal,
    /// The caller stopped waiting: the operation's future was dropped before
    /// it answered, as the router does with a handler past the gateway's own
    /// timeout. Distinct from `Cancelled`, which is an answer. What a write
    /// did is unknown -- its commit may have been in flight.
    Abandoned,
    /// The operation panicked. A defect of ours, not a caller that left.
    Panicked,
}

impl Outcome {
    /// The `outcome` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::InvalidArgument => "invalid_argument",
            Self::LimitExceeded => "limit_exceeded",
            Self::Conflict => "conflict",
            Self::FailedPrecondition => "failed_precondition",
            Self::NotFound => "not_found",
            Self::PermissionDenied => "permission_denied",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Cancelled => "cancelled",
            Self::DataLoss => "data_loss",
            Self::Internal => "internal",
            Self::Abandoned => "abandoned",
            Self::Panicked => "panicked",
        }
    }

    /// How a finished operation ended.
    #[must_use]
    pub fn of<T>(result: &Result<T, DomainError>) -> Self {
        result.as_ref().err().map_or(Self::Ok, Self::of_failure)
    }

    /// The class of a failure.
    #[must_use]
    pub fn of_failure(error: &DomainError) -> Self {
        match error {
            DomainError::Validation { .. }
            | DomainError::InvalidArgument { .. }
            | DomainError::LimitCombination { .. }
            | DomainError::InvalidQuery { .. } => Self::InvalidArgument,
            DomainError::LimitExceeded { .. } => Self::LimitExceeded,
            DomainError::CasConflict { .. }
            | DomainError::VersionMismatch { .. }
            | DomainError::NodeKeyTombstoned { .. }
            | DomainError::Serialization
            | DomainError::IdempotencyMismatch => Self::Conflict,
            DomainError::StaleGeneration { .. }
            | DomainError::IdempotencyExpired
            | DomainError::ScopeUnservable { .. }
            | DomainError::VectorSearchUnavailable { .. }
            | DomainError::StaleCursor { .. }
            | DomainError::TenantFenced { .. }
            | DomainError::TenantNotDeleted { .. }
            | DomainError::TenantUnknown { .. } => Self::FailedPrecondition,
            DomainError::NotFound => Self::NotFound,
            DomainError::AccessDenied | DomainError::SourceNamespaceForbidden { .. } => {
                Self::PermissionDenied
            }
            DomainError::Unsupported { .. } => Self::Unsupported,
            DomainError::Unavailable { .. } => Self::Unavailable,
            DomainError::Deadline => Self::DeadlineExceeded,
            DomainError::Cancelled => Self::Cancelled,
            DomainError::Corrupt { .. } => Self::DataLoss,
            DomainError::Internal { .. } => Self::Internal,
        }
    }
}

/// Which kind of element a written payload belongs to.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Element {
    Node,
    Edge,
}

impl Element {
    /// The `element` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Edge => "edge",
        }
    }
}

/// One operation that ended, answered or not.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Observation {
    pub operation: Operation,
    pub outcome: Outcome,
    pub elapsed: Duration,
    /// Items the request carried (an ingest's nodes and edges, a
    /// registration's types) or the answer returned (a page's rows, a walk's
    /// nodes, a search's hits). `None` where neither is meaningful.
    pub items: Option<u64>,
    pub cut: Option<Cut>,
}

/// Where observations go.
pub trait GraphMetrics: Send + Sync {
    fn record(&self, observation: &Observation);

    /// The serialized size of one payload an ingest carried, recorded as
    /// admission measures it -- before the ceiling is applied, so the size
    /// that was refused is recorded too.
    fn payload(&self, element: Element, bytes: u64);
}

/// Records nothing: a service nobody wired a meter into.
#[domain_model]
#[derive(Clone, Copy, Debug, Default)]
pub struct NoMetrics;

impl GraphMetrics for NoMetrics {
    fn record(&self, _: &Observation) {}

    fn payload(&self, _: Element, _: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_is_labelled_by_its_reason() {
        assert_eq!(
            Cut::Traversal(TruncationReason::NodeBudget).as_str(),
            "node_budget"
        );
        assert_eq!(Cut::Adjacency.as_str(), "adjacency");
    }
}
