//! A user's report request, published as that user.

use std::sync::Arc;
use std::time::Duration;

use event_broker_sdk::{Ack, EventBrokerApi, EventV1, GtsTypeId, gts_id};
use toolkit::domain_model;
use toolkit_security::SecurityContext;

use event_broker_expense_reports_events::{ReportRequested, ReportRequestedV1};

use super::{Amounts, ReportId, ReportsError};

/// The longest the api waits for the broker to store a request before it
/// answers: the broker answers `Persisted` once stored, `Accepted` when this
/// ends first.
pub const PERSISTED_WITHIN: Duration = Duration::from_secs(5);

/// Publishes a user's report request as that user.
#[domain_model]
pub struct ReportSubmissions {
    broker: Arc<dyn EventBrokerApi>,
}

impl std::fmt::Debug for ReportSubmissions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportSubmissions").finish_non_exhaustive()
    }
}

impl ReportSubmissions {
    /// Submissions published through `broker`, which sends each call as the
    /// caller of its context.
    #[must_use]
    pub fn new(broker: Arc<dyn EventBrokerApi>) -> Self {
        Self { broker }
    }

    /// Publishes `amounts` as a report request the caller owns, for a new
    /// report, and returns that report's id. The request is published under
    /// the caller's own context, so the broker's policy decides as the
    /// caller; nothing is stored here.
    ///
    /// # Errors
    ///
    /// - [`ReportsError::NoIdentity`] for a caller whose subject or tenant is
    ///   the nil UUID, before any broker call.
    /// - [`ReportsError::Refused`] when the broker refuses the caller.
    /// - [`ReportsError::BrokerUnavailable`] when the broker cannot be
    ///   reached.
    /// - [`ReportsError::BrokerBusy`] when the broker limits the publish
    ///   rate.
    /// - [`ReportsError::NotPublished`] for any other failure.
    pub async fn submit(
        &self,
        ctx: &SecurityContext,
        amounts: Amounts,
    ) -> Result<ReportId, ReportsError> {
        if ctx.is_anonymous() {
            return Err(ReportsError::NoIdentity);
        }
        let (tenant, owner) = (ctx.subject_tenant_id(), ctx.subject_id());
        let not_published = |source| ReportsError::publishing(tenant, owner, source);
        let report_id = ReportId::mint();

        // The caller owns the request: the example's policy lets a user
        // publish only a request she owns.
        let requested = ReportRequested::builder(ReportRequestedV1 {
            travel_cents: amounts.travel_cents(),
            meals_cents: amounts.meals_cents(),
        })
        .subject_tenant(tenant)
        .subject_owner(owner)
        .subject(report_id.to_string())
        .subject_type_of(GtsTypeId::new(gts_id!(
            "fabrikam.finance.reports.report.v1~"
        )))
        .source("reports-api")
        .build()
        .map_err(not_published)?;
        let event = EventV1::try_from(&requested).map_err(not_published)?;
        let outcome = self
            .broker
            .publish(
                ctx,
                &event,
                Ack::Persisted {
                    within: PERSISTED_WITHIN,
                },
            )
            .await
            .map_err(not_published)?;

        tracing::info!(
            tenant = %tenant,
            owner = %owner,
            event_type = %requested.event_type(),
            event_id = %requested.id(),
            outcome = ?outcome,
            "report request published"
        );
        Ok(report_id)
    }
}
