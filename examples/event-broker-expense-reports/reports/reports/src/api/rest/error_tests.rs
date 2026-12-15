//! How a report request the broker did not take, a report read that failed,
//! a browser feed the broker did not open, one refused past the api's feed
//! cap and a page file the api cannot read read on the wire, and what the api
//! logs for each.

use std::io;

use authz_resolver_sdk::pep::ConstraintCompileError;
use authz_resolver_sdk::{AccessDenial, EnforcerError};
use event_broker_sdk::EventBrokerError;
use sea_orm::DbErr;
use serde_json::{Value, json};
use toolkit::api::canonical_prelude::{CanonicalError, Problem};
use toolkit_db::DbError;
use toolkit_db::secure::ScopeError;
use uuid::{Uuid, uuid};

use super::super::feed::FeedError;
use super::super::page::{PageError, PageFile};
use crate::domain::{ReportRead, ReportsError};
use crate::worker::logged;

/// Cara's tenant, the request's tenant.
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");

/// Cara, the request's owner.
const CARA: Uuid = uuid!("11000000-0000-4000-8000-000000000003");

/// `error`'s problem as the api renders it, before the listener adds
/// `instance` and `trace_id`.
fn problem_of(error: impl Into<CanonicalError>) -> Value {
    serde_json::to_value(Problem::from(error.into()))
        .unwrap_or_else(|error| panic!("serialize the problem: {error}"))
}

/// A broker that limits the publish rate and a broker that cannot be reached
/// both answer the same generic 503, naming neither cause; any other failure
/// to publish answers the generic 500. Each logs its own cause with the
/// tenant, the owner and the broker client's error: the 503s at warn, the
/// 500 at error.
#[test]
fn a_throttled_or_unreachable_broker_answers_the_generic_503() {
    // Installs the capture before the first line is logged.
    logged();
    let generic_503 = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
        "title": "Service Unavailable",
        "status": 503,
        "detail": "Service temporarily unavailable",
        "context": {},
    });
    let busy = ReportsError::BrokerBusy {
        tenant: TENANT_B,
        owner: CARA,
        source: Box::new(EventBrokerError::RateLimitExceeded {
            retry_after_secs: 1,
            detail: "publish rate limit exceeded".to_owned(),
        }),
    };
    assert_eq!(problem_of(busy), generic_503);

    let unavailable = ReportsError::BrokerUnavailable {
        tenant: TENANT_B,
        owner: CARA,
        source: Box::new(EventBrokerError::Transport(
            "client error (Connect)".to_owned(),
        )),
    };
    assert_eq!(problem_of(unavailable), generic_503);

    let not_published = ReportsError::NotPublished {
        tenant: TENANT_B,
        owner: CARA,
        source: Box::new(EventBrokerError::Other {
            canonical: CanonicalError::unauthenticated()
                .with_reason("the bearer token is not valid")
                .create(),
        }),
    };
    assert_eq!(
        problem_of(not_published),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~",
            "title": "Internal",
            "status": 500,
            "detail": "An internal error occurred. Please retry later.",
            "context": {},
        })
    );

    assert_eq!(
        logged(),
        [
            json!({
                "level": "WARN",
                "message": "report request not published: the event broker limited the \
                            publish rate",
                "tenant": TENANT_B.to_string(),
                "owner": CARA.to_string(),
                "error": "the event broker limited the publish rate: rate limit exceeded, retry \
                          after 1s",
            }),
            json!({
                "level": "WARN",
                "message": "report request not published: the event broker cannot be reached",
                "tenant": TENANT_B.to_string(),
                "owner": CARA.to_string(),
                "error": "the event broker cannot be reached: transport: client error (Connect)",
            }),
            json!({
                "level": "ERROR",
                "message": "report request not published: the event broker client failed",
                "tenant": TENANT_B.to_string(),
                "owner": CARA.to_string(),
                "error": "the report request could not be published: unauthenticated: \
                          Authentication required",
            }),
        ]
    );
}

/// A browser feed the broker cannot be reached for answers the generic 503;
/// one the broker refused or failed otherwise answers the generic 500. Neither
/// body names the cause. Each logs it with the tenant, the owner and the
/// broker client's error: `browser feed not opened: the event broker cannot
/// be reached` at warn, `browser feed not opened: the event broker refused or
/// failed it` at error.
#[test]
fn a_feed_not_opened_answers_the_generic_503_or_500_and_logs_its_cause() {
    // Installs the capture before the first line is logged.
    logged();
    let unreachable = FeedError::NotOpened {
        tenant: TENANT_B,
        owner: CARA,
        source: Box::new(EventBrokerError::Transport(
            "client error (Connect)".to_owned(),
        )),
    };
    assert_eq!(
        problem_of(unreachable),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
            "title": "Service Unavailable",
            "status": 503,
            "detail": "Service temporarily unavailable",
            "context": {},
        })
    );

    let refused = FeedError::NotOpened {
        tenant: TENANT_B,
        owner: CARA,
        source: Box::new(EventBrokerError::Other {
            canonical: CanonicalError::unauthenticated()
                .with_reason("the bearer token is not valid")
                .create(),
        }),
    };
    assert_eq!(
        problem_of(refused),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~",
            "title": "Internal",
            "status": 500,
            "detail": "An internal error occurred. Please retry later.",
            "context": {},
        })
    );

    assert_eq!(
        logged(),
        [
            json!({
                "level": "WARN",
                "message": "browser feed not opened: the event broker cannot be reached",
                "tenant": TENANT_B.to_string(),
                "owner": CARA.to_string(),
                "error": "the browser feed could not be opened: transport: client error \
                          (Connect)",
            }),
            json!({
                "level": "ERROR",
                "message": "browser feed not opened: the event broker refused or failed it",
                "tenant": TENANT_B.to_string(),
                "owner": CARA.to_string(),
                "error": "the browser feed could not be opened: unauthenticated: \
                          Authentication required",
            }),
        ]
    );
}

/// A browser feed past the api's cap answers 429 on the report resource: the
/// body names the cap, with no retry hint, as the api cannot know when one
/// of its feeds closes, and quotes nothing of the caller. The api logs the
/// refusal at warn with the tenant, the owner and the error.
#[test]
fn a_feed_past_the_capacity_answers_429_naming_the_cap() {
    // Installs the capture before the first line is logged.
    logged();
    let at_capacity = FeedError::AtCapacity {
        tenant: TENANT_B,
        owner: CARA,
    };

    assert_eq!(
        problem_of(at_capacity),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~",
            "title": "Resource Exhausted",
            "status": 429,
            "detail": "the api serves at most 32 browser feeds at once; try again later",
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "violations": [{
                    "subject": "browser_feeds",
                    "description": "at most 32 open browser feeds per api process",
                }],
            },
        })
    );
    assert_eq!(
        logged(),
        [json!({
            "level": "WARN",
            "message": "browser feed not opened: the api already serves 32 feeds",
            "tenant": TENANT_B.to_string(),
            "owner": CARA.to_string(),
            "error": "the api already serves its most browser feeds",
        })]
    );
}

/// A read that finds no report of the caller answers 404 on the report
/// resource, naming no id; one the policy denies, or whose answer does not
/// compile to a query scope, answers 403 with the reason of the read it
/// refused: a report's read, a list or a count; one the policy or the reports
/// database fails answers the generic 500. Only the 500s are logged, at
/// error, each with its cause and the error.
#[test]
fn a_report_read_failure_maps_to_404_403_or_a_logged_500() {
    // Installs the capture before the first line is logged.
    logged();
    let forbidden = |reason: &str| {
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "context": {
                "reason": reason,
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
            },
        })
    };
    let generic_500 = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~",
        "title": "Internal",
        "status": 500,
        "detail": "An internal error occurred. Please retry later.",
        "context": {},
    });

    assert_eq!(
        problem_of(ReportsError::NotFound),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": "report not found",
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "resource_name": "report",
            },
        })
    );

    for (read, reason) in [
        (
            ReportRead::Get,
            "the policy does not let the caller read this report",
        ),
        (
            ReportRead::List,
            "the policy does not let the caller list her reports",
        ),
        (
            ReportRead::Count,
            "the policy does not let the caller count her tenant's completed reports",
        ),
    ] {
        let denied = EnforcerError::AccessDenied(AccessDenial::Pdp { reason: None });
        assert_eq!(
            problem_of(ReportsError::authorizing(read, denied)),
            forbidden(reason),
            "{read:?} denied"
        );

        let not_compiled =
            EnforcerError::CompileFailed(ConstraintCompileError::ConstraintsRequiredButAbsent);
        assert_eq!(
            problem_of(ReportsError::authorizing(read, not_compiled)),
            forbidden(reason),
            "{read:?} not compiled"
        );
    }

    let unanswered =
        EnforcerError::EvaluationFailed(CanonicalError::service_unavailable().create());
    assert_eq!(
        problem_of(ReportsError::authorizing(ReportRead::Get, unanswered)),
        generic_500
    );

    let query_failed = ScopeError::Db(DbErr::Custom("disk I/O error".to_owned()));
    assert_eq!(problem_of(ReportsError::from(query_failed)), generic_500);

    let no_connection = DbError::FeatureDisabled("sqlite");
    assert_eq!(problem_of(ReportsError::from(no_connection)), generic_500);

    assert_eq!(
        logged(),
        [
            json!({
                "level": "ERROR",
                "message": "report read failed: the authorization service did not answer",
                "error": "the report could not be read: authorization evaluation failed: \
                          service_unavailable: Service temporarily unavailable",
            }),
            json!({
                "level": "ERROR",
                "message": "report read failed: the reports database failed",
                "error": "the report could not be read: database error: Custom Error: disk I/O \
                          error",
            }),
            json!({
                "level": "ERROR",
                "message": "report read failed: the reports database failed",
                "error": "the report could not be read: Feature not enabled: sqlite",
            }),
        ]
    );
}

/// A page file the api cannot read answers the generic 500, which names
/// neither the file nor the cause; the api logs both at error.
#[test]
fn a_page_file_not_served_answers_the_generic_500_and_logs_its_cause() {
    // Installs the capture before the first line is logged.
    logged();
    let unreadable = PageError::new(PageFile::AppJs, io::Error::from(io::ErrorKind::NotFound));

    assert_eq!(
        problem_of(unreadable),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~",
            "title": "Internal",
            "status": 500,
            "detail": "An internal error occurred. Please retry later.",
            "context": {},
        })
    );
    assert_eq!(
        logged(),
        [json!({
            "level": "ERROR",
            "message": "page file not served: the api cannot read it",
            "file": "app.js",
            "error": "entity not found",
        })]
    );
}
