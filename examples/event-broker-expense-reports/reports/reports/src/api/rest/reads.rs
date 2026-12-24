//! `GET /reports/v1/reports/{report_id}`, `GET /reports/v1/reports` and
//! `GET /reports/v1/tenant-activity`.

use std::sync::Arc;

use axum::Extension;
use axum::extract::RawQuery;
use toolkit::api::canonical_prelude::{ApiResult, Json, extract};
use toolkit_security::SecurityContext;

use super::dto::{ListQuery, ReportDto, ReportIdNotUuid, ReportListDto, TenantActivityDto};
use crate::domain::ReportReads;

/// Reads the caller's report the path names and answers 200 with it. The
/// segment is taken as text and parsed here, so one that is not a UUID gets
/// this route's own 400, which never quotes it.
pub async fn get_report(
    Extension(ctx): Extension<SecurityContext>,
    Extension(reads): Extension<Arc<ReportReads>>,
    extract::Path(segment): extract::Path<String>,
) -> ApiResult<Json<ReportDto>> {
    let report_id = ReportIdNotUuid::parse(&segment)?;
    let report = reads.get_report(&ctx, report_id).await?;
    Ok(Json(report.into()))
}

/// Lists a page of the caller's reports and answers 200 with it. The query
/// string is taken raw and read here, so a `limit` or `before` it cannot take
/// gets this route's own 400, which never quotes the value.
pub async fn list_reports(
    Extension(ctx): Extension<SecurityContext>,
    Extension(reads): Extension<Arc<ReportReads>>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<ReportListDto>> {
    let page = ListQuery::parse(query.as_deref().unwrap_or_default())?.page()?;
    let list = reads.list_reports(&ctx, page).await?;
    Ok(Json(list.into()))
}

/// Counts the reports completed in the caller's tenant and answers 200 with
/// the number.
pub async fn get_tenant_activity(
    Extension(ctx): Extension<SecurityContext>,
    Extension(reads): Extension<Arc<ReportReads>>,
) -> ApiResult<Json<TenantActivityDto>> {
    let completed_reports = reads.count_completed(&ctx).await?;
    Ok(Json(TenantActivityDto { completed_reports }))
}
