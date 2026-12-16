//! How a refused report request, a report read, list or count that failed,
//! and a page file the api cannot read, read on the wire.

use event_broker_sdk::EventBrokerError;
use toolkit::api::canonical_prelude::*;
use uuid::Uuid;

use super::dto::{
    BodyFieldError, BodyFieldKind, QueryFieldError, ReportIdNotUuid, SinceFieldError,
};
use super::feed::{FEED_CAPACITY, FeedError};
use super::page::PageError;
use crate::domain::{ReadFailure, ReportPage, ReportRead, ReportsError};

#[resource_error(gts_id!("fabrikam.finance.reports.report.v1~"))]
struct ReportResourceError;

/// The reason of the field violation for an amount the body lacks, and for
/// a feed query without `since`.
const REQUIRED: &str = "REQUIRED";

/// The reason of the field violation for an amount that is not a JSON
/// integer.
const INVALID_TYPE: &str = "INVALID_TYPE";

/// The reason of the field violation for an amount out of bounds.
const OUT_OF_RANGE: &str = "OUT_OF_RANGE";

/// The reason of the field violation for a `report_id` segment that is not a
/// UUID, for a list query parameter that cannot be read, and for a `since`
/// that is not a time.
const INVALID_FORMAT: &str = "INVALID_FORMAT";

/// The list query parameter that bounds a page.
const LIMIT: &str = "limit";

/// The list query parameter that names where a page starts.
const BEFORE: &str = "before";

/// The feed query parameter that names the snapshot instant.
const SINCE: &str = "since";

/// The subject of the quota violation of a feed past the api's cap.
const BROWSER_FEEDS: &str = "browser_feeds";

/// The path parameter that names a report.
const REPORT_ID: &str = "report_id";

/// The resource name of the 404 for a report the caller cannot read: the
/// builder requires one, and a fixed word keeps the body free of the
/// requested id.
const NOT_FOUND_RESOURCE: &str = "report";

/// The 403 reason for a read of one report the policy refused.
const READ_DENIED: &str = "the policy does not let the caller read this report";

/// The 403 reason for a list the policy refused.
const LIST_DENIED: &str = "the policy does not let the caller list her reports";

/// The 403 reason for a count the policy refused.
const COUNT_DENIED: &str =
    "the policy does not let the caller count her tenant's completed reports";

/// The 403 reason for a caller whose subject or tenant is the nil UUID: the
/// broker's own reason for the same caller.
const NO_IDENTITY: &str = "the caller has no identity: its subject or tenant is the nil UUID";

/// The 403 reason for a publish the broker refused; the broker's own reason
/// stays with the broker.
const BROKER_REFUSED: &str =
    "the event broker refused to publish this report request as the caller";

impl From<BodyFieldError> for CanonicalError {
    fn from(error: BodyFieldError) -> Self {
        let field = error.field.name();
        let (description, reason) = match error.kind {
            BodyFieldKind::Missing => (format!("{field} is required"), REQUIRED),
            BodyFieldKind::NotWholeNumber => (
                format!("{field} must be a whole number of cents"),
                INVALID_TYPE,
            ),
        };
        ReportResourceError::invalid_argument()
            .with_field_violation(field, description, reason)
            .create()
    }
}

impl ReportResourceError {
    /// The generic 500 for a read that `source` failed; the cause and `error`
    /// are logged at error, never sent.
    fn read_failed(error: &ReportsError, source: &ReadFailure) -> CanonicalError {
        let cause = match source {
            ReadFailure::Authorization(_) => "the authorization service did not answer",
            ReadFailure::Query(_) | ReadFailure::Connection(_) => "the reports database failed",
        };
        tracing::error!(error = %error, "report read failed: {cause}");
        CanonicalError::internal("report read failed").create()
    }

    /// The 429 for a feed `owner` of `tenant` opened past the api's cap: a
    /// limit, not a fault, so the body names the cap; `error` is logged at
    /// warn with the caller. No retry hint: a slot frees when some page
    /// closes its feed, which the api cannot know ahead.
    fn feeds_at_capacity(error: &FeedError, tenant: Uuid, owner: Uuid) -> CanonicalError {
        tracing::warn!(
            tenant = %tenant,
            owner = %owner,
            error = %error,
            "browser feed not opened: the api already serves {FEED_CAPACITY} feeds"
        );
        Self::resource_exhausted(format!(
            "the api serves at most {FEED_CAPACITY} browser feeds at once; try again later"
        ))
        .with_quota_violation(
            BROWSER_FEEDS,
            format!("at most {FEED_CAPACITY} open browser feeds per api process"),
        )
        .create()
    }
}

impl From<ReportIdNotUuid> for CanonicalError {
    fn from(_: ReportIdNotUuid) -> Self {
        ReportResourceError::invalid_argument()
            .with_field_violation(
                REPORT_ID,
                format!("{REPORT_ID} must be a UUID"),
                INVALID_FORMAT,
            )
            .create()
    }
}

impl From<QueryFieldError> for CanonicalError {
    fn from(error: QueryFieldError) -> Self {
        let (field, description) = match error {
            QueryFieldError::LimitNotWholeNumber => {
                (LIMIT, format!("{LIMIT} must be a whole number"))
            }
            QueryFieldError::BeforeNotCursor => (
                BEFORE,
                format!("{BEFORE} is not a cursor this service issued"),
            ),
        };
        ReportResourceError::invalid_argument()
            .with_field_violation(field, description, INVALID_FORMAT)
            .create()
    }
}

impl From<SinceFieldError> for CanonicalError {
    fn from(error: SinceFieldError) -> Self {
        let (description, reason) = match error {
            SinceFieldError::Missing => (format!("{SINCE} is required"), REQUIRED),
            SinceFieldError::NotRfc3339 => {
                (format!("{SINCE} must be an RFC 3339 time"), INVALID_FORMAT)
            }
        };
        ReportResourceError::invalid_argument()
            .with_field_violation(SINCE, description, reason)
            .create()
    }
}

impl From<FeedError> for CanonicalError {
    fn from(error: FeedError) -> Self {
        match &error {
            FeedError::NoIdentity => ReportsError::NoIdentity.into(),
            FeedError::AtCapacity { tenant, owner } => {
                ReportResourceError::feeds_at_capacity(&error, *tenant, *owner)
            }
            FeedError::NotOpened {
                tenant,
                owner,
                source,
            } => {
                if matches!(**source, EventBrokerError::Transport(_)) {
                    tracing::warn!(
                        tenant = %tenant,
                        owner = %owner,
                        error = %error,
                        "browser feed not opened: the event broker cannot be reached"
                    );
                    CanonicalError::service_unavailable().create()
                } else {
                    tracing::error!(
                        tenant = %tenant,
                        owner = %owner,
                        error = %error,
                        "browser feed not opened: the event broker refused or failed it"
                    );
                    CanonicalError::internal("browser feed not opened").create()
                }
            }
        }
    }
}

impl From<PageError> for CanonicalError {
    /// The generic 500: a page file that cannot be read is a fault of the
    /// deployment. The file and the read's error are logged at error, never
    /// sent.
    fn from(error: PageError) -> Self {
        tracing::error!(
            file = error.file().name(),
            error = %error.read_error(),
            "page file not served: the api cannot read it"
        );
        CanonicalError::internal("page file not served").create()
    }
}

impl From<ReportsError> for CanonicalError {
    fn from(error: ReportsError) -> Self {
        match &error {
            ReportsError::NoIdentity => ReportResourceError::permission_denied()
                .with_reason(NO_IDENTITY)
                .create(),
            ReportsError::AmountOutOfRange { field } => ReportResourceError::invalid_argument()
                .with_field_violation(
                    field.name(),
                    format!("{} must be from 1 to 1000000 cents", field.name()),
                    OUT_OF_RANGE,
                )
                .create(),
            ReportsError::LimitOutOfRange => ReportResourceError::invalid_argument()
                .with_field_violation(
                    LIMIT,
                    format!("{LIMIT} must be from 1 to {}", ReportPage::MOST),
                    OUT_OF_RANGE,
                )
                .create(),
            ReportsError::Refused { .. } => ReportResourceError::permission_denied()
                .with_reason(BROKER_REFUSED)
                .create(),
            // Both answer the same generic 503; only the log names the cause.
            ReportsError::BrokerUnavailable { tenant, owner, .. }
            | ReportsError::BrokerBusy { tenant, owner, .. } => {
                let cause = if matches!(error, ReportsError::BrokerBusy { .. }) {
                    "the event broker limited the publish rate"
                } else {
                    "the event broker cannot be reached"
                };
                tracing::warn!(
                    tenant = %tenant,
                    owner = %owner,
                    error = %error,
                    "report request not published: {cause}"
                );
                CanonicalError::service_unavailable().create()
            }
            ReportsError::NotPublished { tenant, owner, .. } => {
                tracing::error!(
                    tenant = %tenant,
                    owner = %owner,
                    error = %error,
                    "report request not published: the event broker client failed"
                );
                CanonicalError::internal("report request not published").create()
            }
            ReportsError::NotFound => ReportResourceError::not_found("report not found")
                .with_resource(NOT_FOUND_RESOURCE)
                .create(),
            ReportsError::Forbidden { read, .. } => ReportResourceError::permission_denied()
                .with_reason(match read {
                    ReportRead::Get => READ_DENIED,
                    ReportRead::List => LIST_DENIED,
                    ReportRead::Count => COUNT_DENIED,
                })
                .create(),
            ReportsError::Internal { source } => ReportResourceError::read_failed(&error, source),
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
