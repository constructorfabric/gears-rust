//! The api role's routes.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{OperationBuilder, ParamSpec};

use event_broker_sdk::{EventBrokerApi, GtsInstanceId};

use super::dto::{
    FeedFrameDataDto, ReportDto, ReportListDto, SignInDto, SubmitReportDto, SubmittedDto,
    TenantActivityDto,
};
use super::feed::{Feeds, open_feed};
use super::page::{PageFiles, register_page_routes};
use super::reads::{get_report, get_tenant_activity, list_reports};
use super::sign_in::get_sign_in;
use super::submit::submit_report;
use crate::config::Config;
use crate::domain::{ReportReads, ReportSubmissions};

/// The `OpenAPI` tag of every route of the api role.
pub(super) const API_TAG: &str = "Expense reports";

/// Adds the report routes to `router`, each authenticated, with
/// `submissions` and `reads` as their shared state, the feed route, which
/// consumes `topic` through `broker` and ends each feed at `config`'s feed
/// lifetime, the anonymous route that answers `config`'s sign-in settings,
/// and the page's two anonymous routes, which answer its files from
/// `config`'s page directory.
pub fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    submissions: Arc<ReportSubmissions>,
    reads: Arc<ReportReads>,
    config: &Config,
    broker: Arc<dyn EventBrokerApi>,
    topic: GtsInstanceId,
) -> Router {
    let router = OperationBuilder::post("/reports/v1/reports")
        .operation_id("reports.submit_report")
        .summary("Submit a report request")
        .description(
            "Publishes the caller's travel and meal amounts as a report request the caller \
             owns, under the caller's own identity, and answers with the new report's id. \
             The report itself is written later, by the worker role.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .json_request::<SubmitReportDto>(openapi, "The amounts, in cents")
        .handler(submit_report)
        .json_response_with_schema::<SubmittedDto>(
            openapi,
            StatusCode::ACCEPTED,
            "Published: the report's id",
        )
        .problem_response(
            openapi,
            StatusCode::BAD_REQUEST,
            "An amount is missing, not a whole number or outside 1 to 1,000,000 cents, or the \
             body is not JSON",
        )
        .error_401(openapi)
        .problem_response(
            openapi,
            StatusCode::FORBIDDEN,
            "The caller has no identity, or the event broker refused to publish as the caller",
        )
        // Answered before the handler runs: a body over the listener's body
        // limit, by its limit layers; a body that is not `application/json`,
        // by `extract::Json`.
        .error_413(openapi)
        .error_415(openapi)
        .error_500(openapi)
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "The event broker cannot be reached",
        )
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi);
    let router = OperationBuilder::get("/reports/v1/reports/{report_id}")
        .operation_id("reports.get_report")
        .summary("Read one of the caller's reports")
        .description(
            "Answers the report the worker role stored for this id, when the caller owns it. \
             A report of another user, in the caller's tenant or another, is answered as a \
             missing one.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("report_id", "The report's id, a UUID")
        .handler(get_report)
        .json_response_with_schema::<ReportDto>(openapi, StatusCode::OK, "The report")
        .problem_response(openapi, StatusCode::BAD_REQUEST, "report_id is not a UUID")
        .error_401(openapi)
        .problem_response(
            openapi,
            StatusCode::FORBIDDEN,
            "The caller has no identity, or the policy does not let the caller read this report",
        )
        .problem_response(
            openapi,
            StatusCode::NOT_FOUND,
            "No report of the caller has this id",
        )
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi);
    let router = OperationBuilder::get("/reports/v1/tenant-activity")
        .operation_id("reports.get_tenant_activity")
        .summary("Count the reports completed in the caller's tenant")
        .description(
            "Answers how many reports the worker role stored in the caller's tenant, every \
             user's counted. Only the number is answered, never a report.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .handler(get_tenant_activity)
        .json_response_with_schema::<TenantActivityDto>(
            openapi,
            StatusCode::OK,
            "The number of the tenant's completed reports",
        )
        .error_401(openapi)
        .problem_response(
            openapi,
            StatusCode::FORBIDDEN,
            "The caller has no identity, or the policy does not let the caller count her \
             tenant's completed reports",
        )
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi);
    let router = register_feed_route(router, openapi);
    let router = register_page_routes(router, openapi);
    let router = OperationBuilder::get("/reports/v1/sign-in")
        .operation_id("reports.get_sign_in")
        .summary("Read the page's sign-in settings")
        .description(
            "Answers the identity provider's base URL, the realm and the page's client, which \
             the page signs users in with. Served without a token, since the page reads it \
             before any user signed in; the client is a public one, so nothing answered is a \
             secret.",
        )
        .tag(API_TAG)
        .anonymous()
        .handler(get_sign_in)
        .json_response_with_schema::<SignInDto>(openapi, StatusCode::OK, "The sign-in settings")
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi);
    OperationBuilder::get("/reports/v1/reports")
        .operation_id("reports.list_reports")
        .summary("List the caller's reports")
        .description(
            "Answers the caller's own reports the worker role stored, newest first, a page at \
             a time, with `as_of`, when they were read. `next_before` is the cursor of the next \
             page, to send back as `before`; it is null on the last page.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .query_param(
            "limit",
            false,
            "The most reports the page holds, from 1 to 20; 20 when absent",
        )
        .query_param(
            "before",
            false,
            "The cursor a previous page gave as `next_before`; the first page when absent",
        )
        .handler(list_reports)
        .json_response_with_schema::<ReportListDto>(openapi, StatusCode::OK, "A page of reports")
        .problem_response(
            openapi,
            StatusCode::BAD_REQUEST,
            "limit is not a whole number from 1 to 20, or before is not a cursor this service \
             issued",
        )
        .error_401(openapi)
        .problem_response(
            openapi,
            StatusCode::FORBIDDEN,
            "The caller has no identity, or the policy does not let the caller list her reports",
        )
        .error_500(openapi)
        // The listener's request deadline (`oop_http.request_limits`).
        .error_504(openapi)
        .register(router, openapi)
        .layer(axum::Extension(submissions))
        .layer(axum::Extension(reads))
        .layer(axum::Extension(Arc::new(config.sign_in().clone())))
        .layer(axum::Extension(Arc::new(PageFiles::new(config.page_dir()))))
        .layer(axum::Extension(Arc::new(Feeds::new(
            broker,
            topic,
            config.feed_max_lifetime(),
        ))))
}

/// Adds the feed route to `router`; [`register_routes`] layers the [`Feeds`]
/// its handler opens.
fn register_feed_route(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::get("/reports/v1/feed")
        .operation_id("reports.open_feed")
        .summary("Stream the caller's report changes from a snapshot")
        .description(
            "Streams, as server-sent events, the caller's ready reports (`report_ready`) and the \
             completions of her tenant (`report_completed`) stored from 5 s before `since` on, \
             `since` being the `as_of` of the list the page read first. The `data` of those frames \
             holds only an id, and each frame's `id` is `<partition>.<ready>.<completed>`, the \
             sequences of the last ready report and the last completion written, `-` for none. \
             Given that `id` as `Last-Event-ID`, the feed resumes: on its partition each kind \
             starts after the sequence the `id` names for it, and the `id`s move on from it. A \
             `cursor_reset` frame (`data` names the consumer) says the broker refused where that \
             part of the `id` resumed; the feed then reads that consumer from the earliest \
             retained event, and the page reads its snapshot again. An idle feed writes a \
             keep-alive comment every 15 s. The feed ends after the configured lifetime (240 s \
             by default) with no error frame; the page opens it again with a `Last-Event-ID` \
             frame `id`. \
             Closing the feed removes what it held at the event broker. At most 32 feeds are \
             open per api process; an open past that answers 429 and creates nothing.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        // A feed lives until its lifetime runs out or the page closes it;
        // the listener's request deadline (`oop_http.request_limits`) would
        // end every feed at that deadline instead.
        .no_request_timeout()
        .query_param(
            "since",
            true,
            "The page's snapshot instant, RFC 3339 (the `as_of` of its list); the feed starts \
             5 s before it on every partition the `Last-Event-ID` does not name",
        )
        .param(ParamSpec::header("Last-Event-ID").description(
            "The `id` of the frame to resume from; ignored when it is not \
             `<partition>.<ready>.<completed>`",
        ))
        .handler(open_feed)
        .sse_json::<FeedFrameDataDto>(openapi, "The caller's report changes, as they happen")
        .problem_response(
            openapi,
            StatusCode::BAD_REQUEST,
            "since is missing or not an RFC 3339 time",
        )
        .error_401(openapi)
        .problem_response(openapi, StatusCode::FORBIDDEN, "The caller has no identity")
        .problem_response(
            openapi,
            StatusCode::TOO_MANY_REQUESTS,
            "The api already serves its most browser feeds",
        )
        .error_500(openapi)
        .problem_response(
            openapi,
            StatusCode::SERVICE_UNAVAILABLE,
            "The event broker cannot be reached",
        )
        .register(router, openapi)
}
