//! `POST /reports/v1/reports`.

use std::sync::Arc;

use axum::Extension;
use axum::http::StatusCode;
use serde_json::Value;
use toolkit::api::canonical_prelude::{ApiResult, Json, extract};
use toolkit_security::SecurityContext;

use super::dto::{SubmitReportDto, SubmittedDto};
use crate::domain::{Amounts, AmountsCents, ReportSubmissions};

/// Reads the two amounts from the body, publishes them as the caller's report
/// request and answers 202 with the new report's id. The context is the
/// listener's: it carries the caller's bearer, which the broker authenticates
/// again.
pub async fn submit_report(
    Extension(ctx): Extension<SecurityContext>,
    Extension(submissions): Extension<Arc<ReportSubmissions>>,
    // `extract::Json`, not axum's, so a body that is not JSON is answered as
    // a problem. Read as a `Value`, which any JSON fits: the extractor then
    // has no data error to answer, and its data errors quote the value.
    extract::Json(body): extract::Json<Value>,
) -> ApiResult<(StatusCode, Json<SubmittedDto>)> {
    let input = SubmitReportDto::try_from(&body)?;
    let amounts = Amounts::new(AmountsCents {
        travel_cents: input.travel_cents,
        meals_cents: input.meals_cents,
    })?;
    let report_id = submissions.submit(&ctx, amounts).await?;
    Ok((StatusCode::ACCEPTED, Json(report_id.into())))
}
