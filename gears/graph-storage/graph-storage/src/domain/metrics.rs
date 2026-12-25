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

use crate::domain::error::DomainError;

/// The public operations the service measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    RegisterTypes,
    TypeCompatibility,
    GetType,
    ListTypes,
    Ingest,
    DeleteNode,
    PurgeNode,
    DeleteEdge,
    GetNode,
    GetEdge,
    ListNodeEdges,
    ProjectNodes,
    CountNodes,
    Search,
    Revision,
    Traverse,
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
            Self::Ingest => "ingest",
            Self::DeleteNode => "delete_node",
            Self::PurgeNode => "purge_node",
            Self::DeleteEdge => "delete_edge",
            Self::GetNode => "get_node",
            Self::GetEdge => "get_edge",
            Self::ListNodeEdges => "list_node_edges",
            Self::ProjectNodes => "project_nodes",
            Self::CountNodes => "count_nodes",
            Self::Search => "search",
            Self::Revision => "revision",
            Self::Traverse => "traverse",
            Self::Neighborhood => "neighborhood",
        }
    }
}

/// Which bound cut an answer short: a traversal's reason, or a node read's
/// adjacency ceiling.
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

/// One finished operation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Observation {
    pub operation: Operation,
    /// `ok`, or the class of the failure ([`outcome`]).
    pub outcome: &'static str,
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
}

/// Records nothing: a service nobody wired a meter into.
pub struct NoMetrics;

impl GraphMetrics for NoMetrics {
    fn record(&self, _: &Observation) {}
}

/// The `outcome` label of a result: `ok`, or the failure's class. Classes,
/// not messages, so the label set is closed.
#[must_use]
pub fn outcome<T>(result: &Result<T, DomainError>) -> &'static str {
    let Err(error) = result else {
        return "ok";
    };
    match error {
        DomainError::Validation { .. }
        | DomainError::InvalidArgument { .. }
        | DomainError::LimitCombination { .. }
        | DomainError::InvalidQuery { .. } => "invalid_argument",
        DomainError::LimitExceeded { .. } => "limit_exceeded",
        DomainError::CasConflict { .. }
        | DomainError::Serialization
        | DomainError::StaleGeneration { .. }
        | DomainError::IdempotencyMismatch => "conflict",
        DomainError::IdempotencyExpired
        | DomainError::StaleCursor { .. }
        | DomainError::TenantFenced { .. }
        | DomainError::TenantNotDeleted { .. }
        | DomainError::TenantUnknown { .. } => "failed_precondition",
        DomainError::NotFound => "not_found",
        DomainError::AccessDenied | DomainError::SourceNamespaceForbidden { .. } => {
            "permission_denied"
        }
        DomainError::ScopeUnservable { .. }
        | DomainError::VectorSearchUnavailable { .. }
        | DomainError::Unsupported { .. } => "unsupported",
        DomainError::Unavailable { .. } => "unavailable",
        DomainError::Deadline => "deadline_exceeded",
        DomainError::Cancelled => "cancelled",
        DomainError::Corrupt { .. } => "data_loss",
        DomainError::Internal { .. } => "internal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_is_a_class_not_a_message() {
        assert_eq!(outcome(&Ok::<(), DomainError>(())), "ok");
        assert_eq!(
            outcome::<()>(&Err(DomainError::internal("a driver said something"))),
            "internal"
        );
        assert_eq!(
            outcome::<()>(&Err(DomainError::Deadline)),
            "deadline_exceeded"
        );
        assert_eq!(
            outcome::<()>(&Err(DomainError::LimitExceeded {
                what: "nodes".to_owned()
            })),
            "limit_exceeded"
        );
    }

    #[test]
    fn a_cut_is_labelled_by_its_reason() {
        assert_eq!(
            Cut::Traversal(TruncationReason::NodeBudget).as_str(),
            "node_budget"
        );
        assert_eq!(Cut::Adjacency.as_str(), "adjacency");
    }
}
