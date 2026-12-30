//! A user's read of her own stored report, her list of them, and the count
//! of her tenant's completed reports.

use authz_resolver_sdk::TenantMode;
use authz_resolver_sdk::pep::{AccessRequest, PolicyEnforcer, ResourceType};
use toolkit::domain_model;
use toolkit_db::legacy::DBProvider;
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;
use toolkit_security::pep_properties;

use std::time::SystemTime;

use super::{Report, ReportCursor, ReportId, ReportList, ReportPage, ReportRead, ReportsError};
use crate::worker::report_row;

/// The report resource the policy is asked about: its tenant, its owner and
/// its id are the properties a scope may constrain.
const REPORT: ResourceType = ResourceType::from_static(
    gts_id!("fabrikam.finance.reports.report.v1~"),
    &[
        pep_properties::OWNER_TENANT_ID,
        pep_properties::OWNER_ID,
        pep_properties::RESOURCE_ID,
    ],
);

/// Reads stored reports for the caller, as far as the policy lets her.
#[domain_model]
pub struct ReportReads {
    enforcer: PolicyEnforcer,
    db: DBProvider<ReportsError>,
}

impl std::fmt::Debug for ReportReads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportReads").finish_non_exhaustive()
    }
}

impl ReportReads {
    /// Reads that ask `enforcer` before each query of `db`.
    #[must_use]
    pub fn new(enforcer: PolicyEnforcer, db: DBProvider<ReportsError>) -> Self {
        Self { enforcer, db }
    }

    /// The caller's report `report_id`, as the worker stored it. The policy
    /// is asked at the caller's own tenant, root only, and its scope bounds
    /// the query; the owner is checked again here, so a policy that left the
    /// owner out would still not widen the read to the whole tenant. The
    /// query names the caller's tenant whatever the scope holds, since an id
    /// is unique only in its tenant.
    ///
    /// # Errors
    ///
    /// - [`ReportsError::NoIdentity`] for a caller whose subject or tenant is
    ///   the nil UUID, before the policy is asked.
    /// - [`ReportsError::NotFound`] when no report has the id, or it is not
    ///   the caller's: the same error for both.
    /// - [`ReportsError::Forbidden`] when the policy denies the read or its
    ///   answer does not compile to a scope.
    /// - [`ReportsError::Internal`] when the policy's evaluation or the
    ///   database fails.
    pub async fn get_report(
        &self,
        ctx: &SecurityContext,
        report_id: ReportId,
    ) -> Result<Report, ReportsError> {
        if ctx.is_anonymous() {
            return Err(ReportsError::NoIdentity);
        }
        // The plain `access_scope` sends no tenant context; the example's
        // policy answers only a request rooted at the caller's own tenant.
        let request = AccessRequest::new()
            .context_tenant_id(ctx.subject_tenant_id())
            .tenant_mode(TenantMode::RootOnly);
        let scope = self
            .enforcer
            .access_scope_with(ctx, &REPORT, "get", Some(report_id.into()), &request)
            .await
            .map_err(|error| ReportsError::authorizing(ReportRead::Get, error))?;
        let conn = self.db.conn()?;
        let row = report_row::Entity::get_in_scope(
            &conn,
            &scope,
            ctx.subject_tenant_id(),
            report_id.into(),
        )
        .await?;
        let Some(row) = row.filter(|row| row.owner_id == ctx.subject_id()) else {
            tracing::info!(
                tenant = %ctx.subject_tenant_id(),
                owner = %ctx.subject_id(),
                report_id = %report_id,
                "report not found for the caller"
            );
            return Err(ReportsError::NotFound);
        };
        tracing::info!(
            tenant = %ctx.subject_tenant_id(),
            owner = %ctx.subject_id(),
            report_id = %report_id,
            "report read"
        );
        Ok(Report::from(row))
    }

    /// The caller's reports of `page`, newest first, with the instant they
    /// were read and the position of the next page. The policy is asked at
    /// the caller's own tenant, root only, and its scope bounds the query;
    /// every row the caller does not own is dropped here too, so a policy that
    /// left the owner out would still not widen the list to the whole tenant.
    /// `as_of` is read from the clock just before the query.
    ///
    /// # Errors
    ///
    /// - [`ReportsError::NoIdentity`] for a caller whose subject or tenant is
    ///   the nil UUID, before the policy is asked.
    /// - [`ReportsError::Forbidden`] when the policy denies the list or its
    ///   answer does not compile to a scope.
    /// - [`ReportsError::Internal`] when the policy's evaluation or the
    ///   database fails.
    pub async fn list_reports(
        &self,
        ctx: &SecurityContext,
        page: ReportPage,
    ) -> Result<ReportList, ReportsError> {
        if ctx.is_anonymous() {
            return Err(ReportsError::NoIdentity);
        }
        let request = AccessRequest::new()
            .context_tenant_id(ctx.subject_tenant_id())
            .tenant_mode(TenantMode::RootOnly);
        let scope = self
            .enforcer
            .access_scope_with(ctx, &REPORT, "list", None, &request)
            .await
            .map_err(|error| ReportsError::authorizing(ReportRead::List, error))?;
        let conn = self.db.conn()?;
        let as_of = SystemTime::now();
        let rows = report_row::Entity::list_in_scope(&conn, &scope, page).await?;
        let mut items: Vec<Report> = rows
            .into_iter()
            .filter(|row| row.owner_id == ctx.subject_id())
            .map(Report::from)
            .collect();
        // The query reads one row more than the page holds: a kept row past
        // the page shows that an older report of the caller exists.
        let limit = usize::try_from(page.limit()).unwrap_or(usize::MAX);
        let has_more = items.len() > limit;
        items.truncate(limit);
        let next_before = has_more
            .then(|| items.last().map(ReportCursor::from))
            .flatten();
        tracing::info!(
            tenant = %ctx.subject_tenant_id(),
            owner = %ctx.subject_id(),
            count = items.len(),
            "reports listed for the page"
        );
        Ok(ReportList {
            as_of,
            items,
            next_before,
        })
    }

    /// How many reports were completed in the caller's tenant, every user's
    /// counted. The policy is asked at the caller's own tenant, root only,
    /// and its scope bounds the count; the count is bounded to the caller's
    /// tenant here too, so a policy that left the tenant out would still not
    /// widen it past her tenant.
    ///
    /// # Errors
    ///
    /// - [`ReportsError::NoIdentity`] for a caller whose subject or tenant is
    ///   the nil UUID, before the policy is asked.
    /// - [`ReportsError::Forbidden`] when the policy denies the count or its
    ///   answer does not compile to a scope.
    /// - [`ReportsError::Internal`] when the policy's evaluation or the
    ///   database fails.
    pub async fn count_completed(&self, ctx: &SecurityContext) -> Result<u64, ReportsError> {
        if ctx.is_anonymous() {
            return Err(ReportsError::NoIdentity);
        }
        let request = AccessRequest::new()
            .context_tenant_id(ctx.subject_tenant_id())
            .tenant_mode(TenantMode::RootOnly);
        let scope = self
            .enforcer
            .access_scope_with(ctx, &REPORT, "count", None, &request)
            .await
            .map_err(|error| ReportsError::authorizing(ReportRead::Count, error))?;
        let conn = self.db.conn()?;
        let count =
            report_row::Entity::count_in_scope(&conn, &scope, ctx.subject_tenant_id()).await?;
        tracing::info!(
            tenant = %ctx.subject_tenant_id(),
            owner = %ctx.subject_id(),
            count,
            "tenant activity read"
        );
        Ok(count)
    }
}

impl From<report_row::Model> for Report {
    fn from(row: report_row::Model) -> Self {
        Self {
            id: row.report_id.into(),
            tenant_id: row.tenant_id,
            owner_id: row.owner_id,
            travel_cents: row.travel_cents,
            meals_cents: row.meals_cents,
            total_cents: row.total_cents,
            handled_by: row.handled_by,
            completed_at: row.completed_at.into(),
        }
    }
}
