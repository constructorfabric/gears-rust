//! Why a report request is not published or a report not read, listed or
//! counted.

use authz_resolver_sdk::EnforcerError;
use event_broker_sdk::EventBrokerError;
use toolkit::domain_model;
use toolkit_db::DbError;
use toolkit_db::secure::ScopeError;
use uuid::Uuid;

use super::{AmountField, ReportRead};

/// Why a user's report request was not published or a report not read,
/// listed or counted.
#[domain_model]
#[derive(Debug, thiserror::Error)]
pub enum ReportsError {
    /// The caller's subject or tenant is the nil UUID: no one to publish as.
    #[error("the caller has no identity: its subject or tenant is the nil UUID")]
    NoIdentity,

    /// An amount is outside 1..=1,000,000 cents.
    #[error("{field} must be from 1 to 1000000 cents")]
    AmountOutOfRange {
        /// The amount out of bounds.
        field: AmountField,
    },

    /// A list page's limit is outside 1..=20 reports.
    #[error("limit must be from 1 to 20")]
    LimitOutOfRange,

    /// The broker refused to publish the request as the caller.
    #[error("the event broker refused to publish the report request as the caller: {source}")]
    Refused {
        /// The broker client's error for the refusal.
        #[source]
        source: Box<EventBrokerError>,
    },

    /// The broker did not answer: refused connections, a timeout, or its own
    /// 503.
    #[error("the event broker cannot be reached: {source}")]
    BrokerUnavailable {
        /// The caller's tenant, the request's tenant.
        tenant: Uuid,
        /// The caller, the request's owner.
        owner: Uuid,
        /// The broker client's error: the transport failure.
        #[source]
        source: Box<EventBrokerError>,
    },

    /// The broker is up but does not take the publish now: it limits the
    /// publish rate.
    #[error("the event broker limited the publish rate: {source}")]
    BrokerBusy {
        /// The caller's tenant, the request's tenant.
        tenant: Uuid,
        /// The caller, the request's owner.
        owner: Uuid,
        /// The broker client's error: the rate limit.
        #[source]
        source: Box<EventBrokerError>,
    },

    /// Any other failure to build or publish the request.
    #[error("the report request could not be published: {source}")]
    NotPublished {
        /// The caller's tenant, the request's tenant.
        tenant: Uuid,
        /// The caller, the request's owner.
        owner: Uuid,
        /// The broker client's error.
        #[source]
        source: Box<EventBrokerError>,
    },

    /// No report of the caller has the id: there is none, or it is another
    /// user's. Both answer the same, so a caller learns nothing of others'
    /// reports.
    #[error("no report of the caller has this id")]
    NotFound,

    /// The policy denied the read, or its answer does not compile to a query
    /// scope.
    #[error("the policy does not let the caller {read}: {source}")]
    Forbidden {
        /// The read the policy refused.
        read: ReportRead,
        /// The enforcer's refusal.
        #[source]
        source: Box<EnforcerError>,
    },

    /// The policy or the reports database failed to answer a read.
    #[error("the report could not be read: {source}")]
    Internal {
        /// What failed.
        #[source]
        source: Box<ReadFailure>,
    },
}

/// What failed while a report was read.
#[domain_model]
#[derive(Debug, thiserror::Error)]
pub enum ReadFailure {
    /// The policy's evaluation failed: the PDP unreachable, timed out or
    /// failing.
    #[error(transparent)]
    Authorization(EnforcerError),

    /// The report's query failed.
    #[error(transparent)]
    Query(#[from] ScopeError),

    /// No connection to the reports database.
    #[error(transparent)]
    Connection(#[from] DbError),
}

impl From<ScopeError> for ReportsError {
    fn from(error: ScopeError) -> Self {
        Self::Internal {
            source: Box::new(error.into()),
        }
    }
}

impl From<DbError> for ReportsError {
    fn from(error: DbError) -> Self {
        Self::Internal {
            source: Box::new(error.into()),
        }
    }
}

impl ReportsError {
    /// Classifies the enforcer's `error` for the caller's `read`: a refusal,
    /// or an answer that does not compile to a scope, is the caller's; a
    /// failed evaluation, or an outcome the enforcer may add later, is a
    /// failure to read.
    pub(crate) fn authorizing(read: ReportRead, error: EnforcerError) -> Self {
        match error {
            EnforcerError::AccessDenied(_) | EnforcerError::CompileFailed(_) => Self::Forbidden {
                read,
                source: Box::new(error),
            },
            _ => Self::Internal {
                source: Box::new(ReadFailure::Authorization(error)),
            },
        }
    }

    /// Classifies a failure to publish `tenant`'s request owned by `owner`:
    /// the broker's refusal, a broker that cannot be reached, a broker that
    /// limits the publish rate, or anything else.
    pub(crate) fn publishing(tenant: Uuid, owner: Uuid, source: EventBrokerError) -> Self {
        let source = Box::new(source);
        match *source {
            EventBrokerError::Unauthorized { .. } => Self::Refused { source },
            EventBrokerError::Transport(_) => Self::BrokerUnavailable {
                tenant,
                owner,
                source,
            },
            EventBrokerError::RateLimited { .. } | EventBrokerError::RateLimitExceeded { .. } => {
                Self::BrokerBusy {
                    tenant,
                    owner,
                    source,
                }
            }
            _ => Self::NotPublished {
                tenant,
                owner,
                source,
            },
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
