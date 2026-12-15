//! `ReconciliationFramework` — the Slice 7 Phase 3 reconciliation engine (design §4.3).
//!
//! Runs the tenant-scoped reconciliation checks — **AR↔derived** (AC #7), **Payments↔PSP**,
//! and **invoice-completeness** (N-recon-1) — each producing a durable
//! `reconciliation_run` row with a variance result. An out-of-tolerance run opens a
//! close-blocking `exception_queue` row (via the [`ExceptionRouter`], additive +
//! fire-and-forget), raises the `ReconciliationVariance` / `MissedPosting` alarm, and
//! emits `billing.ledger.reconciliation.completed`. Slice 7 posts **no** financial
//! entries — it reads, reconciles, and gates close (design §0).
//!
//! Each check runs in ONE transaction: `start` the run (RUNNING) → read + compute the
//! variance → `finalize` (DONE) + emit the reconciliation-completed event,
//! all-or-nothing (default isolation; the SERIALIZABLE authority is the close gate, so a
//! recon-run is an audit record that self-heals via the tick). The close-blocking
//! exception + the
//! alarm are then raised out-of-band (their own transactions) — additive, never fails
//! the run.
//!
//! **Inert-until-the-feed-lands (decision 3).** The Payments↔PSP and invoice-completeness
//! checks read a control-feed port (`PspSettlementFeedV1` / `IssuedInvoiceManifestV1`):
//! an [`Unconfigured…`](bss_ledger_sdk::UnconfiguredIssuedInvoiceManifestV1) feed returns
//! `None` ⇒ the check is inert (no run, no block). A **configured** feed that errors
//! fails loud (the check returns `Err`), never silently passes. Whether a detected
//! invoice-completeness gap **blocks close** is gated by `manifest_enforcement` (default
//! OFF until the launch-blocking cross-team feed is live).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sea_orm::{ColumnTrait, Condition, EntityTrait, FromQueryResult, QuerySelect};
use serde_json::json;
use toolkit_db::secure::{AccessScope, DbTx, SecureEntityExt};
use toolkit_db::{DBProvider, DbError};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use bss_ledger_sdk::{
    IssuedInvoiceManifestV1, PspSettlementFeedV1, SourceDocType, canonical_decimal,
};

use crate::config::ReconConfig;
use crate::domain::error::DomainError;
use crate::domain::exception::ExceptionType;
use crate::domain::model::RepoError;
use crate::domain::ports::metrics::LedgerMetricsPort;
use crate::domain::reconciliation::{
    ReconciliationVariance, ToleranceDecision, ar_tolerance_decision, psp_tolerance_decision,
};
use crate::infra::events::alarm_catalog::severity;
use crate::infra::events::payloads::{
    AlarmCategory, LedgerInvariantAlarm, LedgerReconciliationCompleted,
};
use crate::infra::events::publisher::LedgerEventPublisher;
use crate::infra::exception::ExceptionRouter;
use crate::infra::jobs::tieout::{TieOutJob, TieOutReport};
use crate::infra::reconciliation_purge::{PURGE_BATCH_ROWS, RetiredRunPurger};
use crate::infra::storage::entity::journal_entry;
use crate::infra::storage::repo::{
    ExceptionQueueRepo, JournalRepo, RecognitionRepo, ReconciliationRunRepo,
};
use crate::infra::tenant_lifecycle::{
    LifecyclePlan, LifecycleUnavailable, TenantLifecycleReader, plan_lifecycle,
};
use time::OffsetDateTime;

// The stored check types are defined once in the domain, below both this
// framework and the storage codec that persists them.
pub use crate::domain::reconciliation::{
    CHECK_AR_DERIVED, CHECK_INVOICE_COMPLETENESS, CHECK_PAYMENTS_PSP,
};

use crate::domain::status::RECON_RUN_STATUS_DONE as RUN_STATUS_DONE;

/// Map a repo error into `DbError` for the in-txn run writes.
#[allow(
    clippy::needless_pass_by_value,
    reason = "error adapter used as a map_err fn-pointer; takes the error by value to match the closure signature"
)]
fn repo_to_db(e: RepoError) -> DbError {
    DbError::Other(anyhow::anyhow!("reconciliation repo: {e}"))
}

/// A tenant count as a gauge value (saturating; a fleet never nears `i64::MAX`).
fn saturating_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The decision carried out of a check's transaction to the out-of-band
/// metrics / exception-routing / alarm step.
struct ReconOutcome {
    variance: ReconciliationVariance,
    within_tolerance: bool,
}

/// Map a domain failure inside a check's transaction into `DbError`.
fn domain_to_db(e: DomainError) -> DbError {
    DbError::Other(anyhow::anyhow!("reconciliation: {e}"))
}

/// The parked `v1` event's single integer field, derived locally from the
/// per-currency result: the exact minor units of the first non-zero currency
/// bucket in deterministic currency order (`0` when every bucket is zero), or
/// the missing-invoice count. Several non-zero currencies cannot share one
/// integer without summing unlike currencies, so only the first is carried; the
/// stored run and the REST view keep every bucket.
/// `run` names the run in a saturation warning.
fn v1_variance_minor(
    variance: &ReconciliationVariance,
    run: &dyn std::fmt::Display,
) -> Result<i64, DomainError> {
    match variance {
        ReconciliationVariance::Money { by_currency } => by_currency
            .iter()
            .find(|m| !m.amount().is_zero())
            .map_or(Ok(0), |m| {
                Ok(crate::infra::v1_payload::v1_minor_units_for(
                    m,
                    "variance_minor",
                    run,
                ))
            }),
        ReconciliationVariance::MissingInvoices { count } => i64::try_from(*count).map_err(|_| {
            DomainError::Internal("missing-invoice count exceeds the v1 event payload".into())
        }),
    }
}

/// Human-readable variance for log lines and alarm detail (no PII).
fn variance_text(variance: &ReconciliationVariance) -> String {
    match variance {
        ReconciliationVariance::Money { by_currency } if by_currency.is_empty() => "0".to_owned(),
        ReconciliationVariance::Money { by_currency } => by_currency
            .iter()
            .map(|m| format!("{} {}", canonical_decimal(m.amount()), m.currency().code()))
            .collect::<Vec<_>>()
            .join("; "),
        ReconciliationVariance::MissingInvoices { count } => format!("missing_invoices={count}"),
    }
}

/// The tagged JSON form of a variance for exception payloads.
fn variance_json(variance: &ReconciliationVariance) -> serde_json::Value {
    match variance {
        ReconciliationVariance::Money { by_currency } => json!({
            "kind": "money",
            "by_currency": by_currency
                .iter()
                .map(|m| json!({
                    "amount": canonical_decimal(m.amount()),
                    "currency": m.currency().code(),
                    "currency_scale": m.currency().scale(),
                }))
                .collect::<Vec<_>>(),
        }),
        ReconciliationVariance::MissingInvoices { count } => json!({
            "kind": "missing_invoices",
            "count": count,
        }),
    }
}

/// Runs the Slice 7 reconciliation checks, writing `reconciliation_run` rows and
/// routing out-of-tolerance results to the close-blocking exception queue. Holds the
/// control-feed read ports (resolved from `ClientHub`, fail-safe `Unconfigured…`
/// defaults) and the exception router. Built once in `init()` over `db.clone()` (the
/// jobs pattern), shared by the `ReconciliationJob` ticker + the REST trigger.
pub struct ReconciliationFramework {
    db: DBProvider<DbError>,
    publisher: Arc<LedgerEventPublisher>,
    metrics: Arc<dyn LedgerMetricsPort>,
    exceptions: Arc<ExceptionRouter>,
    /// The exception-queue repo (list / resolve) — the invoice-completeness check
    /// auto-resolves a `MISSED_POSTING` once the missing invoice's idempotent re-post
    /// lands (design §4.6), alongside opening new ones via the router.
    exception_repo: ExceptionQueueRepo,
    manifest_feed: Arc<dyn IssuedInvoiceManifestV1>,
    psp_feed: Arc<dyn PspSettlementFeedV1>,
    /// `current_open_period` resolution for the ticker (reuses the recognition repo's
    /// fiscal-period read, like the `ExceptionRouter`).
    periods: RecognitionRepo,
    /// The platform tenant registry, as a lifecycle classifier over the
    /// ledger-derived tenant enumeration. Ledger data never shrinks, so
    /// without it the tick reconciles every tenant that ever posted a journal
    /// entry, forever — see [`crate::infra::tenant_lifecycle`].
    lifecycle: Arc<dyn TenantLifecycleReader>,
    /// The budgeted, rotating reclaim of deleted tenants' uneventful runs.
    purger: RetiredRunPurger,
    config: ReconConfig,
    /// Whether "no tenant registry is registered" was logged since the
    /// registry was last seen: said once per absence, not every tick.
    registry_missing_said: AtomicBool,
}

impl ReconciliationFramework {
    /// Build the framework over one database provider, the event publisher, the
    /// metrics sink, the exception router, the two control-feed read ports, the
    /// tenant-registry lifecycle reader, and the recon config (tolerance +
    /// enforcement flags + lifecycle / purge knobs).
    #[allow(
        clippy::too_many_arguments,
        reason = "the framework is init()-wired from the gear's already-resolved collaborators; each is a distinct seam"
    )]
    #[must_use]
    pub fn new(
        db: DBProvider<DbError>,
        publisher: Arc<LedgerEventPublisher>,
        metrics: Arc<dyn LedgerMetricsPort>,
        exceptions: Arc<ExceptionRouter>,
        manifest_feed: Arc<dyn IssuedInvoiceManifestV1>,
        psp_feed: Arc<dyn PspSettlementFeedV1>,
        lifecycle: Arc<dyn TenantLifecycleReader>,
        config: ReconConfig,
    ) -> Self {
        let periods = RecognitionRepo::new(db.clone());
        let exception_repo = ExceptionQueueRepo::new(db.clone());
        let purger = RetiredRunPurger::new(
            Box::new(ReconciliationRunRepo::new(db.clone())),
            config.purge_max_rows_per_tick,
            config.purge_max_tenants_per_tick,
            PURGE_BATCH_ROWS,
        );
        Self {
            db,
            publisher,
            metrics,
            exceptions,
            exception_repo,
            manifest_feed,
            psp_feed,
            periods,
            lifecycle,
            purger,
            config,
            registry_missing_said: AtomicBool::new(false),
        }
    }

    /// Run one named reconciliation check for `(tenant, period)` — the REST trigger
    /// entry (`POST /reconciliation-runs`) and the on-demand path. Returns the new
    /// `run_id`.
    ///
    /// # Errors
    /// [`DomainError::InvalidRequest`] for an unknown `check_type` or a check whose
    /// control feed is not configured (inert ⇒ nothing to reconcile); the underlying
    /// storage / feed error otherwise.
    pub async fn run_check(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        period: &str,
        check_type: &str,
    ) -> Result<Uuid, DomainError> {
        match check_type {
            CHECK_AR_DERIVED => self.check_ar_derived(ctx, tenant, period).await,
            CHECK_PAYMENTS_PSP => self
                .check_payments_psp(ctx, tenant, period)
                .await?
                .ok_or_else(|| {
                    DomainError::InvalidRequest(
                        "PSP settlement feed not configured for this period (check inert)"
                            .to_owned(),
                    )
                }),
            CHECK_INVOICE_COMPLETENESS => self
                .check_invoice_completeness(ctx, tenant, period)
                .await?
                .ok_or_else(|| {
                    DomainError::InvalidRequest(
                        "issued-invoice manifest not configured for this period (check inert)"
                            .to_owned(),
                    )
                }),
            other => Err(DomainError::InvalidRequest(format!(
                "unknown reconciliation check_type: {other}"
            ))),
        }
    }

    /// The near-real-time ticker pass (cadence from `ReconConfig.recon_tick_secs`):
    /// for every **live** tenant with posted rows, reconcile its current OPEN period
    /// across all three checks. AR↔derived always runs; Payments↔PSP +
    /// invoice-completeness are inert until their control feeds land. A per-tenant
    /// failure is logged and skipped (one flaky tenant must not starve the rest); the
    /// recon defects themselves are reported via the runs / exceptions / alarms, not as
    /// `Err`.
    ///
    /// **Lifecycle gate.** The candidate set comes from ledger data, which is
    /// append-only and never cleaned, so it keeps every tenant that ever posted an
    /// entry — including ones long since deleted. It is therefore classified against
    /// the platform tenant registry before anything is reconciled
    /// ([`plan_lifecycle`]): live tenants are reconciled, soft-deleted ones are
    /// skipped and feed the purge, unregistered ones are skipped (unless
    /// `recon.unregistered_tenants` is `reconcile`) but never purged. Unfiltered, the
    /// pass wrote one row per dead tenant per tick into a table with no delete path:
    /// 29 GB / 61M rows on stage1, 99.9% of it for tenants that no longer exist.
    ///
    /// A registry answer that cannot be trusted — the read failed, or it recognised
    /// none of the candidates — is fail-safe in the direction of coverage: the tick
    /// reconciles the full candidate set (reconciling a dead tenant wastes work;
    /// silently *not* reconciling a live one blinds the close gate), purges
    /// nothing, and counts the fallback in
    /// `ledger_reconciliation_lifecycle_unavailable_total{reason}`.
    ///
    /// **No registry registered at all** is different: the tick reconciles and
    /// purges nothing (counted with reason `not_registered`, and logged once per
    /// absence). The fallback above covers a registry that is briefly down;
    /// applied to a process that has none, it would reconcile the whole history
    /// every tick — the growth this gate exists to stop. Once a registry is
    /// registered, the next tick runs normally.
    ///
    /// # Errors
    /// Returns `Err` only if the up-front tenant enumeration fails (DB unreachable).
    pub async fn run(&self) -> anyhow::Result<()> {
        let ctx = SecurityContext::anonymous();
        let posted: Vec<Uuid> = self.enumerate_tenants().await?.into_iter().collect();
        let (plan, trusted) = self.plan_tick(&posted).await;
        let mut failed = 0_usize;
        for &tenant in &plan.reconcile {
            let scope = AccessScope::for_tenant(tenant);
            let period = match self.periods.current_open_period(&scope, tenant).await {
                Ok(Some(p)) => p,
                // No open period (tenant not provisioned / between periods) — nothing to
                // reconcile this tick.
                Ok(None) => continue,
                Err(e) => {
                    failed += 1;
                    tracing::warn!(target: "bss-ledger", %tenant, error = %e, "recon tick: open-period resolve failed; skipping tenant");
                    continue;
                }
            };
            // AR↔derived (always available). PSP + completeness are inert until configured.
            for check in [
                CHECK_AR_DERIVED,
                CHECK_PAYMENTS_PSP,
                CHECK_INVOICE_COMPLETENESS,
            ] {
                let result = match check {
                    CHECK_AR_DERIVED => {
                        self.check_ar_derived(&ctx, tenant, &period).await.map(Some)
                    }
                    CHECK_PAYMENTS_PSP => self.check_payments_psp(&ctx, tenant, &period).await,
                    _ => self.check_invoice_completeness(&ctx, tenant, &period).await,
                };
                if let Err(e) = result {
                    failed += 1;
                    tracing::warn!(target: "bss-ledger", %tenant, check, error = %e, "recon tick: check failed; continuing");
                }
            }
        }
        if failed > 0 {
            tracing::warn!(
                failed,
                "bss-ledger: reconciliation tick completed with per-tenant/check failures"
            );
        }
        if trusted {
            self.purge_deleted_runs(&plan.deleted).await;
        }
        Ok(())
    }

    /// Classify the ledger-derived candidate set against the tenant registry.
    /// Returns the plan and whether it came from a trusted registry answer; an
    /// untrusted answer yields [`LifecyclePlan::reconcile_all`] (or the empty
    /// plan when no registry is registered), and the purge must not run on it.
    async fn plan_tick(&self, candidates: &[Uuid]) -> (LifecyclePlan, bool) {
        let answer = self.lifecycle.lifecycles(candidates).await;
        let planned = plan_lifecycle(candidates, answer, self.config.unregistered_tenants);
        let skipped = matches!(
            planned,
            Err(LifecycleUnavailable::NotRegistered | LifecycleUnavailable::Unreachable)
        );
        if !skipped {
            self.registry_missing_said.store(false, Ordering::Relaxed);
        }
        match planned {
            Err(
                missing @ (LifecycleUnavailable::NotRegistered | LifecycleUnavailable::Unreachable),
            ) => {
                self.metrics
                    .reconciliation_lifecycle_unavailable(missing.reason());
                if !self.registry_missing_said.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        target: "bss-ledger",
                        candidates = candidates.len(),
                        reason = missing.reason(),
                        "recon tick: no tenant registry can answer; reconciling and purging \
                         nothing until one does"
                    );
                }
                (LifecyclePlan::default(), false)
            }
            Ok(plan) => {
                self.metrics
                    .reconciliation_retired_tenants("deleted", saturating_i64(plan.deleted.len()));
                self.metrics.reconciliation_retired_tenants(
                    "unregistered",
                    saturating_i64(plan.unregistered.len()),
                );
                if !plan.deleted.is_empty() || !plan.unregistered.is_empty() {
                    tracing::debug!(
                        target: "bss-ledger",
                        reconcilable = plan.reconcile.len(),
                        deleted = plan.deleted.len(),
                        unregistered = plan.unregistered.len(),
                        "recon tick: skipping tenants that left the platform registry"
                    );
                }
                (plan, true)
            }
            Err(unavailable) => {
                self.metrics
                    .reconciliation_lifecycle_unavailable(unavailable.reason());
                tracing::warn!(
                    target: "bss-ledger",
                    reason = unavailable.reason(),
                    error = %unavailable,
                    candidates = candidates.len(),
                    "recon tick: tenant-registry lifecycle unavailable; reconciling every \
                     candidate and purging nothing this tick (fail-safe)"
                );
                (LifecyclePlan::reconcile_all(candidates), false)
            }
        }
    }

    /// Reclaim the uneventful runs of soft-deleted tenants (see
    /// [`RetiredRunPurger`]) and record the outcome. A no-op while
    /// `recon.purge_max_rows_per_tick` is `0` (the default).
    async fn purge_deleted_runs(&self, deleted: &[Uuid]) {
        if !self.purger.enabled() || deleted.is_empty() {
            return;
        }
        let outcome = self.purger.purge(deleted).await;
        if outcome.deleted > 0 {
            self.metrics.reconciliation_runs_purged(outcome.deleted);
            tracing::info!(
                target: "bss-ledger",
                deleted_rows = outcome.deleted,
                visited = outcome.visited,
                deleted_tenants = deleted.len(),
                "recon tick: reclaimed reconciliation runs of deleted tenants"
            );
        }
        if outcome.failed > 0 {
            self.metrics
                .reconciliation_purge_failed(u64::try_from(outcome.failed).unwrap_or(u64::MAX));
        }
    }

    /// Enumerate every tenant with posted rows (the same all-tenants `allow_all`
    /// enumeration the tie-out job uses). This is a CANDIDATE set, not the set to
    /// reconcile: ledger data is append-only, so it also contains every tenant that
    /// has since been deleted. [`Self::plan_tick`] applies the registry gate.
    async fn enumerate_tenants(&self) -> anyhow::Result<HashSet<Uuid>> {
        #[derive(Debug, FromQueryResult)]
        struct TenantRow {
            tenant_id: Uuid,
        }
        let conn = self.db.conn()?;
        // Project to DISTINCT tenant_id rather than materializing every journal_entry
        // header — this recon tick only needs the SET of tenants with posted rows, and
        // journal_entry is the largest table in the gear. The scoped projection keeps
        // the all-tenants system scope applied (avoids the full-table `.all()` scan).
        let rows = journal_entry::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .project_all(&conn, |q| {
                q.select_only()
                    .column(journal_entry::Column::TenantId)
                    .distinct()
                    .into_model::<TenantRow>()
            })
            .await
            .map_err(|e| anyhow::anyhow!("recon: enumerate tenants: {e}"))?;
        Ok(rows.into_iter().map(|r| r.tenant_id).collect())
    }

    /// **H2 — AR↔derived (AC #7).** Wrap [`TieOutJob::tie_out_on`] as the `AR_DERIVED`
    /// run: the AR cache vs the journal-recomputed projection. Variance > tolerance
    /// (X4) → `RECON_MISMATCH` + `ReconciliationVariance` alarm + blocks close.
    async fn check_ar_derived(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        period: &str,
    ) -> Result<Uuid, DomainError> {
        let run_id = Uuid::now_v7();
        let scope = AccessScope::for_tenant(tenant);
        let publisher = Arc::clone(&self.publisher);
        let db = self.db.clone();
        let ctx = ctx.clone();
        let period_owned = period.to_owned();
        let per_k = self.config.ar_tolerance_increments_per_k_lines;

        let outcome: Result<ReconOutcome, DbError> = self
            .db
            .transaction(move |txn| {
                let scope = scope.clone();
                let publisher = Arc::clone(&publisher);
                let db = db.clone();
                let ctx = ctx.clone();
                let period_owned = period_owned.clone();
                Box::pin(async move {
                    let run_repo = ReconciliationRunRepo::new(db.clone());
                    run_repo
                        .start(txn, &scope, tenant, run_id, &period_owned, CHECK_AR_DERIVED)
                        .await
                        .map_err(repo_to_db)?;
                    // Prefer the incremental tie-out (baseline + fold of
                    // the open period) over the all-time full fold; fall back to the
                    // full fold when there is no baseline yet (the tenant has never
                    // closed a period) or a period is transitional. The incremental
                    // path advances `reconciliation_run.watermark` to its verified
                    // boundary; the full fallback leaves it unset.
                    let job = TieOutJob::new(db.clone(), Arc::clone(&publisher));
                    let (report, watermark) =
                        match job.tie_out_incremental(txn, tenant).await.map_err(|e| {
                            DbError::Other(anyhow::anyhow!("recon AR incremental tie-out: {e}"))
                        })? {
                            Some(inc) => {
                                let wm = inc.watermark;
                                (inc.into_tie_out_report(tenant), wm)
                            }
                            None => (
                                job.tie_out_on(txn, tenant).await.map_err(|e| {
                                    DbError::Other(anyhow::anyhow!("recon AR tie-out: {e}"))
                                })?,
                                None,
                            ),
                        };
                    let (variance, within_tolerance) =
                        ar_tolerance_eval(&report, per_k).map_err(domain_to_db)?;
                    let detail = json!({
                        "summary": report.summary(),
                        "posted_line_count": report.posted_line_count,
                        "tolerance_increments_per_k_lines": per_k,
                    });
                    run_repo
                        .finalize(
                            txn,
                            &scope,
                            tenant,
                            run_id,
                            RUN_STATUS_DONE,
                            &variance,
                            within_tolerance,
                            watermark,
                            Some(detail),
                        )
                        .await
                        .map_err(repo_to_db)?;
                    Self::emit_completed_in_txn(
                        &publisher,
                        &ctx,
                        txn,
                        tenant,
                        run_id,
                        &period_owned,
                        CHECK_AR_DERIVED,
                        &variance,
                        within_tolerance,
                    )
                    .await?;
                    Ok(ReconOutcome {
                        variance,
                        within_tolerance,
                    })
                })
            })
            .await;

        let outcome =
            outcome.map_err(|e| DomainError::Internal(format!("recon AR_DERIVED run: {e}")))?;
        self.record_and_route(
            tenant,
            period,
            CHECK_AR_DERIVED,
            ExceptionType::ReconMismatch,
            &outcome,
        )
        .await;
        Ok(run_id)
    }

    /// **H3 — Payments↔PSP.** Reconcile the ledger's recorded settlements against the
    /// PSP settlement report (the `PspSettlementFeedV1` control feed). `None` report ⇒
    /// inert (`Ok(None)`, no run). A divergence beyond tolerance → `PSP_VARIANCE` +
    /// alarm + blocks close. (The stuck-refund-clearing leg of the design's Payments↔PSP
    /// tie is owned by the aged-alarm job's `STUCK_REFUND_CLEARING` routing, Phase 2.)
    async fn check_payments_psp(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        period: &str,
    ) -> Result<Option<Uuid>, DomainError> {
        let report = self
            .psp_feed
            .settlement_report(tenant, period)
            .await
            .map_err(|e| DomainError::Internal(format!("recon PSP settlement feed: {e}")))?;
        let Some(psp) = report else {
            // Inert: no PSP report for the period (feed not configured / nothing pushed).
            return Ok(None);
        };

        let run_id = Uuid::now_v7();
        let scope = AccessScope::for_tenant(tenant);
        let publisher = Arc::clone(&self.publisher);
        let ctx = ctx.clone();
        let period_owned = period.to_owned();
        let psp_settled = psp.settled.clone();
        // PSP rounding tolerance rate (captured for the move-closure below).
        let per_k = self.config.ar_tolerance_increments_per_k_lines;
        let db = self.db.clone();

        let outcome: Result<ReconOutcome, DbError> = self
            .db
            .transaction(move |txn| {
                let scope = scope.clone();
                let publisher = Arc::clone(&publisher);
                let ctx = ctx.clone();
                let period_owned = period_owned.clone();
                let db = db.clone();
                Box::pin(async move {
                    let run_repo = ReconciliationRunRepo::new(db.clone());
                    run_repo
                        .start(
                            txn,
                            &scope,
                            tenant,
                            run_id,
                            &period_owned,
                            CHECK_PAYMENTS_PSP,
                        )
                        .await
                        .map_err(repo_to_db)?;
                    // Ledger-side settled total, PERIOD-SCOPED (C2): the net-of-returns
                    // sum of this period's PAYMENT_SETTLE / SETTLEMENT_RETURN UNALLOCATED
                    // legs, on the SAME net basis as the PSP report, in the PSP report's
                    // currency bucket (the repo validates the stored scale and never
                    // matches an alternate bucket). Folded exactly; the bounded total is
                    // the documented range error when it does not fit.
                    let total = JournalRepo::new(db.clone())
                        .sum_period_settled_net(
                            txn,
                            &scope,
                            tenant,
                            &period_owned,
                            psp_settled.currency(),
                        )
                        .await
                        .map_err(repo_to_db)?;
                    // Store the variance MAGNITUDE per currency (consistent with the AR
                    // check, which sums absolute divergences); the signed direction stays
                    // recoverable from the ledger/psp totals in `detail`. Rounding
                    // tolerance, mirroring AR (X4): exact-match is brittle for
                    // cross-system penny rounding, so allow `per_k` posting increments per
                    // 1,000 settlements, floored at the statutory minimum (`per_k`). A
                    // divergence above the budget is a real variance and blocks close.
                    let ToleranceDecision {
                        variance,
                        within_tolerance,
                    } = psp_tolerance_decision(
                        &total.settled,
                        &psp_settled,
                        u64::try_from(total.settlement_count).unwrap_or(u64::MAX),
                        per_k,
                    )
                    .map_err(domain_to_db)?;
                    let detail = json!({
                        "ledger_settled": canonical_decimal(total.settled.amount()),
                        "psp_settled": canonical_decimal(psp_settled.amount()),
                        "currency": psp_settled.currency().code(),
                        "currency_scale": psp_settled.currency().scale(),
                        "settlement_count": total.settlement_count,
                        "psp_report_id": psp.report_id,
                    });
                    run_repo
                        .finalize(
                            txn,
                            &scope,
                            tenant,
                            run_id,
                            RUN_STATUS_DONE,
                            &variance,
                            within_tolerance,
                            None,
                            Some(detail),
                        )
                        .await
                        .map_err(repo_to_db)?;
                    Self::emit_completed_in_txn(
                        &publisher,
                        &ctx,
                        txn,
                        tenant,
                        run_id,
                        &period_owned,
                        CHECK_PAYMENTS_PSP,
                        &variance,
                        within_tolerance,
                    )
                    .await?;
                    Ok(ReconOutcome {
                        variance,
                        within_tolerance,
                    })
                })
            })
            .await;

        let outcome =
            outcome.map_err(|e| DomainError::Internal(format!("recon PAYMENTS_PSP run: {e}")))?;
        self.record_and_route(
            tenant,
            period,
            CHECK_PAYMENTS_PSP,
            ExceptionType::PspVariance,
            &outcome,
        )
        .await;
        Ok(Some(run_id))
    }

    /// **I3 — invoice-completeness (N-recon-1).** Reconcile the independent
    /// issued-invoice manifest (`IssuedInvoiceManifestV1`) against the set of
    /// `INVOICE_POST` entries committed to the journal for `(tenant, period)`:
    /// `issued − posted`. `None` manifest ⇒ inert (`Ok(None)`, no run). Any issued
    /// `invoiceId` with no committed entry — or a count mismatch — opens a
    /// `MISSED_POSTING` exception per missing id (close-blocking) + the `MissedPosting`
    /// alarm. The close-blocking rows are gated by `manifest_enforcement` (default OFF
    /// until the feed is live, design decision 3); the run + the variance are always
    /// recorded (audit).
    async fn check_invoice_completeness(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        period: &str,
    ) -> Result<Option<Uuid>, DomainError> {
        let manifest = self
            .manifest_feed
            .latest_manifest(tenant, period)
            .await
            .map_err(|e| DomainError::Internal(format!("recon issued-invoice manifest: {e}")))?;
        let Some(manifest) = manifest else {
            // Inert: no manifest for the period (feed not configured / nothing pushed).
            return Ok(None);
        };

        let run_id = Uuid::now_v7();
        let scope = AccessScope::for_tenant(tenant);
        let publisher = Arc::clone(&self.publisher);
        let ctx = ctx.clone();
        let period_owned = period.to_owned();
        let issued: Vec<String> = manifest.invoice_ids.clone();
        let manifest_count = manifest.count;
        let db = self.db.clone();

        // The set of missing issued ids is computed inside the txn and carried out for
        // the exception routing below. (Default isolation — the authoritative gate is the
        // SERIALIZABLE close path; this run is an audit record, self-healing via the tick.)
        let (run_outcome, missing): (Result<ReconOutcome, DbError>, Vec<String>) = {
            let db_result = self
                .db
                .transaction({
                    let scope = scope.clone();
                    let publisher = Arc::clone(&publisher);
                    let ctx = ctx.clone();
                    let period_owned = period_owned.clone();
                    let issued = issued.clone();
                    let db = db.clone();
                    move |txn| {
                        let scope = scope.clone();
                        let publisher = Arc::clone(&publisher);
                        let ctx = ctx.clone();
                        let period_owned = period_owned.clone();
                        let issued = issued.clone();
                        let db = db.clone();
                        Box::pin(async move {
                            let run_repo = ReconciliationRunRepo::new(db.clone());
                            run_repo
                                .start(
                                    txn,
                                    &scope,
                                    tenant,
                                    run_id,
                                    &period_owned,
                                    CHECK_INVOICE_COMPLETENESS,
                                )
                                .await
                                .map_err(repo_to_db)?;
                            let posted = posted_invoice_ids(txn, &scope, tenant, &period_owned)
                                .await
                                .map_err(|e| {
                                    DbError::Other(anyhow::anyhow!(
                                        "recon completeness: read posted invoices: {e}"
                                    ))
                                })?;
                            let missing: Vec<String> = issued
                                .iter()
                                .filter(|id| !posted.contains(*id))
                                .cloned()
                                .collect();
                            let count_mismatch =
                                manifest_count != u64::try_from(posted.len()).unwrap_or(u64::MAX);
                            let within_tolerance = missing.is_empty() && !count_mismatch;
                            // A diagnostic count, never money with an invented currency.
                            let variance = ReconciliationVariance::MissingInvoices {
                                count: u64::try_from(missing.len()).unwrap_or(u64::MAX),
                            };
                            let detail = json!({
                                "issued_count": manifest_count,
                                "posted_count": posted.len(),
                                "missing_count": missing.len(),
                                "count_mismatch": count_mismatch,
                            });
                            run_repo
                                .finalize(
                                    txn,
                                    &scope,
                                    tenant,
                                    run_id,
                                    RUN_STATUS_DONE,
                                    &variance,
                                    within_tolerance,
                                    None,
                                    Some(detail),
                                )
                                .await
                                .map_err(repo_to_db)?;
                            Self::emit_completed_in_txn(
                                &publisher,
                                &ctx,
                                txn,
                                tenant,
                                run_id,
                                &period_owned,
                                CHECK_INVOICE_COMPLETENESS,
                                &variance,
                                within_tolerance,
                            )
                            .await?;
                            Ok((
                                ReconOutcome {
                                    variance,
                                    within_tolerance,
                                },
                                missing,
                            ))
                        })
                    }
                })
                .await;
            match db_result {
                Ok((outcome, missing)) => (Ok(outcome), missing),
                Err(e) => (Err(e), Vec::new()),
            }
        };

        let outcome = run_outcome
            .map_err(|e| DomainError::Internal(format!("recon INVOICE_COMPLETENESS run: {e}")))?;

        self.metrics.reconciliation_run(CHECK_INVOICE_COMPLETENESS);
        self.record_variance_metrics(CHECK_INVOICE_COMPLETENESS, &outcome.variance);
        // Clear any OPEN MISSED_POSTING whose invoice has since been posted (the §4.6
        // idempotent re-post). Runs regardless of tolerance — a now-complete period must
        // clear its stale close-blocking rows even when `within_tolerance` is true.
        self.resolve_landed_missed_postings(tenant, period, &issued, &missing)
            .await;
        if !outcome.within_tolerance {
            self.metrics
                .reconciliation_out_of_tolerance(CHECK_INVOICE_COMPLETENESS);
            // The close-blocking rows + the page are flag-gated: a missed posting only
            // blocks close (and pages) once `manifest_enforcement` is ON (the feed is
            // live). With it OFF the run + variance are still recorded (audit), but the
            // gap is inert (design decision 3 / §4.5 residual risk).
            if self.config.manifest_enforcement {
                for invoice_id in &missing {
                    self.exceptions
                        .route_for_period(
                            tenant,
                            ExceptionType::MissedPosting,
                            invoice_id,
                            period,
                            Some(json!({ "period_id": period, "check_type": CHECK_INVOICE_COMPLETENESS })),
                        )
                        .await;
                }
                self.emit_alarm(
                    tenant,
                    CHECK_INVOICE_COMPLETENESS,
                    AlarmCategory::MissedPosting,
                    &outcome.variance,
                )
                .await;
            }
        }
        Ok(Some(run_id))
    }

    /// Emit `billing.ledger.reconciliation.completed` in the run's transaction (so the
    /// event commits atomically with the `finalize` write).
    #[allow(
        clippy::too_many_arguments,
        reason = "the event carries the full run identity + result"
    )]
    async fn emit_completed_in_txn(
        publisher: &Arc<LedgerEventPublisher>,
        ctx: &SecurityContext,
        txn: &DbTx<'_>,
        tenant: Uuid,
        run_id: Uuid,
        period: &str,
        check_type: &str,
        variance: &ReconciliationVariance,
        within_tolerance: bool,
    ) -> Result<(), DbError> {
        // The parked `v1` payload keeps its integer field; convert locally.
        let variance_minor = v1_variance_minor(
            variance,
            &format_args!(
                "reconciliation.completed run {run_id} check {check_type} period {period} \
                 tenant {tenant}"
            ),
        )
        .map_err(domain_to_db)?;
        publisher
            .publish_reconciliation_completed(
                ctx,
                txn,
                LedgerReconciliationCompleted {
                    tenant_id: tenant,
                    run_id,
                    period_id: period.to_owned(),
                    check_type: check_type.to_owned(),
                    variance_minor,
                    within_tolerance,
                    at_utc: OffsetDateTime::now_utc(),
                },
            )
            .await
            .map_err(|e| DbError::Other(anyhow::anyhow!("publish reconciliation.completed: {e}")))
    }

    /// Record the run metrics and, on an out-of-tolerance result, route the
    /// close-blocking exception (fire-and-forget) + raise the `ReconciliationVariance`
    /// alarm. Used by the AR↔derived + Payments↔PSP checks (invoice-completeness routes
    /// per-missing-id behind the manifest flag, so it does its own out-of-band step).
    async fn record_and_route(
        &self,
        tenant: Uuid,
        period: &str,
        check_type: &str,
        ex_type: ExceptionType,
        outcome: &ReconOutcome,
    ) {
        self.metrics.reconciliation_run(check_type);
        self.record_variance_metrics(check_type, &outcome.variance);
        if !outcome.within_tolerance {
            self.metrics.reconciliation_out_of_tolerance(check_type);
            let business_ref = format!("recon:{period}:{check_type}");
            self.exceptions
                .route_for_period(
                    tenant,
                    ex_type,
                    &business_ref,
                    period,
                    Some(json!({
                        "check_type": check_type,
                        "period_id": period,
                        "variance": variance_json(&outcome.variance),
                    })),
                )
                .await;
            self.emit_alarm(
                tenant,
                check_type,
                AlarmCategory::ReconciliationVariance,
                &outcome.variance,
            )
            .await;
        }
    }

    /// Record the variance metrics: monetary checks count the currencies that
    /// diverged (never a summed or converted amount); the completeness check
    /// records its integer diagnostic count.
    fn record_variance_metrics(&self, check_type: &str, variance: &ReconciliationVariance) {
        match variance {
            ReconciliationVariance::Money { by_currency } => {
                let diverged = by_currency.iter().filter(|m| !m.amount().is_zero()).count();
                self.metrics.reconciliation_money_variance_currencies(
                    check_type,
                    u64::try_from(diverged).unwrap_or(u64::MAX),
                );
            }
            ReconciliationVariance::MissingInvoices { count } => {
                self.metrics.reconciliation_missing_invoices(*count);
            }
        }
    }

    /// Raise a reconciliation alarm (fire-and-forget, out-of-band) with the catalog's
    /// severity for `category`.
    async fn emit_alarm(
        &self,
        tenant: Uuid,
        check_type: &str,
        category: AlarmCategory,
        variance: &ReconciliationVariance,
    ) {
        let alarm = LedgerInvariantAlarm {
            category,
            severity: severity(category),
            tenant_id: tenant,
            scope: format!("tenant:{tenant}"),
            code: category.as_str().to_owned(),
            detail: format!("check={check_type} variance={}", variance_text(variance)),
            affected: Vec::new(),
        };
        self.publisher
            .emit_invariant_alarm(&SecurityContext::anonymous(), alarm)
            .await;
    }

    /// Resolve any OPEN `MISSED_POSTING` whose missing invoice has since been posted —
    /// `issued − missing` is the now-committed set (design §4.6 idempotent re-post).
    /// Fire-and-forget: a list/resolve failure is logged, never fails the run.
    async fn resolve_landed_missed_postings(
        &self,
        tenant: Uuid,
        period: &str,
        issued: &[String],
        missing: &[String],
    ) {
        let missing_set: HashSet<&str> = missing.iter().map(String::as_str).collect();
        let landed: HashSet<&str> = issued
            .iter()
            .map(String::as_str)
            .filter(|id| !missing_set.contains(id))
            .collect();
        if landed.is_empty() {
            return;
        }
        let scope = AccessScope::for_tenant(tenant);
        let open = match self.exception_repo.list(&scope, tenant, Some("OPEN")).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(target: "bss-ledger", %tenant, error = %e, "recon completeness: list OPEN exceptions for auto-resolve failed");
                return;
            }
        };
        for row in open.iter().filter(|r| {
            r.exception_type == ExceptionType::MissedPosting.as_str()
                && r.period_id.as_deref() == Some(period)
                && landed.contains(r.business_ref.as_str())
        }) {
            if let Err(e) = self
                .exception_repo
                .resolve_one(
                    &scope,
                    tenant,
                    row.exception_id,
                    "RESOLVED",
                    "system:invoice-completeness",
                )
                .await
            {
                tracing::warn!(target: "bss-ledger", %tenant, exception_id = %row.exception_id, error = %e, "recon completeness: auto-resolve MISSED_POSTING failed");
            }
        }
    }
}

/// Evaluate the AR↔derived tie-out report against the X4 rounding tolerance
/// ([`ar_tolerance_decision`]): extract the `(computed, cached)` totals of the
/// account-balance, sub-grain and payment-counter variances, and the structural
/// defects (imbalanced entries, negative guarded grains, PENDING mapping lines)
/// that are never rounding. Returns `(variance, within_tolerance)`; a clean
/// report ties out exactly (no bucket, within).
///
/// # Errors
/// The documented range error when a currency's exact total does not fit the
/// bounded decimal contract, or a money-metadata error.
fn ar_tolerance_eval(
    report: &TieOutReport,
    per_k_lines: u32,
) -> Result<(ReconciliationVariance, bool), DomainError> {
    let pairs = report
        .account_balance_variances
        .iter()
        .map(|v| (&v.computed, &v.cached))
        .chain(
            report
                .sub_grain_variances
                .iter()
                .map(|v| (&v.computed, &v.cached)),
        )
        .chain(
            report
                .payment_counter_variances
                .iter()
                .map(|v| (&v.computed, &v.cached)),
        );
    let structural_defect = !report.imbalanced_entries.is_empty()
        || !report.negative_grains.is_empty()
        || report.pending_lines > 0;
    let ToleranceDecision {
        variance,
        within_tolerance,
    } = ar_tolerance_decision(
        pairs,
        structural_defect,
        report.posted_line_count,
        per_k_lines,
    )?;
    Ok((variance, within_tolerance))
}

/// The set of `INVOICE_POST` `source_business_id`s (invoiceIds) committed to the journal
/// for `(tenant, period)` — the "posted" side of the invoice-completeness set difference.
/// Shared with the close gate's pre-close completeness check (`infra::period_close`).
pub(crate) async fn posted_invoice_ids(
    txn: &DbTx<'_>,
    scope: &AccessScope,
    tenant: Uuid,
    period: &str,
) -> Result<HashSet<String>, DbError> {
    let entries = journal_entry::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                .add(journal_entry::Column::TenantId.eq(tenant))
                .add(journal_entry::Column::PeriodId.eq(period.to_owned()))
                .add(journal_entry::Column::SourceDocType.eq(SourceDocType::InvoicePost.as_str())),
        )
        .all(txn)
        .await
        .map_err(|e| DbError::Other(anyhow::anyhow!("read INVOICE_POST entries: {e}")))?;
    Ok(entries.into_iter().map(|e| e.source_business_id).collect())
}

#[cfg(test)]
#[path = "reconciliation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "reconciliation_scale_tests.rs"]
mod scale_tests;

#[cfg(test)]
#[path = "reconciliation_lifecycle_tests.rs"]
mod lifecycle_tests;
