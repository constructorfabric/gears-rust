//! `POST /journal-entries/{entryId}/mapping-corrections` over the real posting
//! engine, approval service and executor: what a correction may change, the
//! dual-control gate, and that both halves post together or not at all.
//! SQLite-backed; the PostgreSQL run of the same flow is ignored by default.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use bss_ledger_sdk::api::LedgerClientV1;
use bss_ledger_sdk::{AccountClass, CurrencySpec, PostedMoney, Side, parse_decimal};
use chrono::NaiveDate;
use sea_orm::EntityTrait;
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use time::OffsetDateTime;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_db::secure::{AccessScope, Db, SecureEntityExt};
use toolkit_db::{ConnectOpts, DbError, connect_db, legacy::DBProvider};
use toolkit_gts::gts_id;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use tower::ServiceExt;
use uuid::Uuid;

use super::{ApiState, router};
use crate::api::local_client::LedgerLocalClient;
use crate::config::{FxConfig, PaymentsConfig, RecognitionConfig};
use crate::domain::approval::intent::{ApprovalIntent, MappingCorrectionIntent};
use crate::domain::instant::{to_naive_date, yyyymm};
use crate::domain::invoice::builder::{InvoiceItem, PostedInvoice, TaxBreakdown};
use crate::domain::model::{
    AccountRow, CurrencyScaleRow, EntryRecord, FiscalPeriodRow, LineRecord,
};
use crate::domain::ports::metrics::NoopLedgerMetrics;
use crate::domain::recognition::input::{RecognitionInput, RecognitionTiming};
use crate::infra::adjustment::credit_note_service::CreditNoteHandler;
use crate::infra::adjustment::debit_note_service::DebitNoteHandler;
use crate::infra::adjustment::manual_adjustment_service::ManualAdjustmentHandler;
use crate::infra::adjustment::refund_service::RefundHandler;
use crate::infra::annotation::LedgerAnnotationWriter;
use crate::infra::approval::executor::LedgerApprovalExecutor;
use crate::infra::approval::service::{ApprovalExecutor, ApprovalService};
use crate::infra::audit::secured_audit_sink::NoopSecuredAuditSink;
use crate::infra::events::publisher::LedgerEventPublisher;
use crate::infra::invoice_post::InvoicePostService;
use crate::infra::period_close::{CloseControlFeeds, PeriodCloseService};
use crate::infra::posting::retry::retry_transaction;
use crate::infra::seller_guard::{SellerGuard, TenantTypeReader};
use crate::infra::storage::entity::{ar_invoice_balance, journal_entry};
use crate::infra::storage::migrations::Migrator;
use crate::infra::storage::repo::{JournalRepo, PayerStateRepo, ReferenceRepo};

/// Allows every action in the caller's own tenant.
struct AllowOwnTenant;

#[async_trait]
impl AuthZResolverApi for AllowOwnTenant {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let tenant = request.subject.properties["tenant_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .unwrap();
        Ok(EvaluationResponse {
            decision: true,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        pep_properties::OWNER_TENANT_ID,
                        [tenant],
                    ))],
                }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

struct NoTenantType;

#[async_trait]
impl TenantTypeReader for NoTenantType {
    async fn tenant_type(
        &self,
        _ctx: &SecurityContext,
        _tenant_id: Uuid,
    ) -> Result<Option<String>, CanonicalError> {
        Ok(None)
    }
}

fn usd(amount: &str) -> PostedMoney {
    PostedMoney::try_new(
        parse_decimal(amount).unwrap(),
        CurrencySpec::try_new("USD".to_owned(), 2).unwrap(),
    )
    .unwrap()
}

/// One invoice item on the `subscription` stream; `mapped` names REVENUE, otherwise
/// the item has no class and posts to SUSPENSE as pending.
fn item(reference: &str, amount: &str, mapped: bool) -> InvoiceItem {
    InvoiceItem {
        amount_ex_tax: usd(amount),
        deferred: usd("0"),
        revenue_stream: "subscription".to_owned(),
        catalog_class: mapped.then_some(AccountClass::Revenue),
        contract_class: None,
        gl_code: None,
        recognition: None,
        invoice_item_ref: Some(reference.to_owned()),
        sku_or_plan_ref: None,
        price_id: None,
        pricing_snapshot_ref: None,
    }
}

/// The wire form of a corrected item mapped to REVENUE.
fn corrected(reference: &str, amount: &str) -> serde_json::Value {
    json!({
        "amount_ex_tax": { "amount": amount, "currency": "USD", "currency_scale": 2 },
        "revenue_stream": "subscription",
        "catalog_class": "REVENUE",
        "invoice_item_ref": reference
    })
}

struct Ledger {
    provider: DBProvider<DbError>,
    tenant: Uuid,
    payer: Uuid,
    period: String,
    poster: InvoicePostService,
    approvals: Arc<ApprovalService>,
    executor: Arc<LedgerApprovalExecutor>,
    app: Router,
    preparer: SecurityContext,
    approver: SecurityContext,
}

fn context(tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(tenant)
        .subject_type(gts_id!("cf.core.security.subject_user.v1~"))
        .token_scopes(vec!["*".to_owned()])
        .build()
        .unwrap()
}

/// Chart, scale and an OPEN period of the current month over `db`.
async fn ledger(db: Db) -> Ledger {
    let provider = DBProvider::<DbError>::new(db.clone());
    let tenant = Uuid::now_v7();
    let period = yyyymm(OffsetDateTime::now_utc());
    let reference = ReferenceRepo::new(provider.clone());
    reference
        .upsert_currency_scale(CurrencyScaleRow {
            tenant_id: tenant,
            currency: "USD".to_owned(),
            currency_scale: 2,
            source: "iso".to_owned(),
        })
        .await
        .unwrap();
    for (class, side) in [
        (AccountClass::Ar, Side::Debit),
        (AccountClass::Revenue, Side::Credit),
        (AccountClass::ContractLiability, Side::Credit),
        (AccountClass::TaxPayable, Side::Credit),
        (AccountClass::Suspense, Side::Credit),
        (AccountClass::Unallocated, Side::Credit),
    ] {
        reference
            .insert_account(AccountRow {
                account_id: Uuid::now_v7(),
                tenant_id: tenant,
                legal_entity_id: tenant,
                account_class: class.as_str().to_owned(),
                currency: "USD".to_owned(),
                revenue_stream: class.is_per_stream().then(|| "subscription".to_owned()),
                normal_side: side.as_str().to_owned(),
                may_go_negative: false,
                lifecycle_state: "OPEN".to_owned(),
            })
            .await
            .unwrap();
    }

    let publisher = Arc::new(LedgerEventPublisher::noop());
    let metrics = Arc::new(NoopLedgerMetrics);
    let audit = Arc::new(NoopSecuredAuditSink::new());
    let enforcer = PolicyEnforcer::new(Arc::new(AllowOwnTenant));
    let client: Arc<dyn LedgerClientV1> = Arc::new(LedgerLocalClient::new(
        provider.clone(),
        Arc::clone(&publisher),
        Arc::new(enforcer.clone()),
        Arc::new(SellerGuard::new(
            Arc::new(NoTenantType),
            Vec::<String>::new(),
        )),
        metrics.clone(),
        FxConfig::default(),
        PaymentsConfig::default(),
        CloseControlFeeds::inert(),
    ));
    let poster = InvoicePostService::new(
        provider.clone(),
        Arc::clone(&publisher),
        metrics.clone(),
        RecognitionConfig::default(),
        FxConfig::default(),
    );
    let executor = Arc::new(LedgerApprovalExecutor::new(
        Arc::clone(&client),
        Arc::new(poster.clone()),
        PayerStateRepo::new(provider.clone()),
        Arc::new(RefundHandler::new(provider.clone(), Arc::clone(&publisher))),
        Arc::new(ManualAdjustmentHandler::new(
            provider.clone(),
            Arc::clone(&publisher),
            audit.clone(),
        )),
        Arc::new(CreditNoteHandler::new(
            provider.clone(),
            Arc::clone(&publisher),
            metrics.clone(),
        )),
        Arc::new(DebitNoteHandler::new(
            provider.clone(),
            Arc::clone(&publisher),
            metrics.clone(),
            RecognitionConfig::default(),
        )),
        PeriodCloseService::new(provider.clone(), Arc::clone(&publisher), audit),
    ));
    let approvals = Arc::new(ApprovalService::new(
        provider.clone(),
        Arc::clone(&executor) as Arc<dyn ApprovalExecutor>,
        metrics,
    ));
    let state = Arc::new(ApiState {
        client,
        posting: Arc::new(poster.clone()),
        approval: Some(Arc::clone(&approvals)),
        annotation: Arc::new(LedgerAnnotationWriter::new(provider.clone())),
        journal_repo: None,
        posting_policy: None,
    });
    let app =
        router(state, &toolkit::api::OpenApiRegistryImpl::new()).layer(axum::Extension(enforcer));
    let ledger = Ledger {
        provider,
        tenant,
        payer: Uuid::now_v7(),
        period: period.clone(),
        poster,
        approvals,
        executor,
        app,
        preparer: context(tenant),
        approver: context(tenant),
    };
    ledger.open_period(&period).await;
    ledger
}

async fn sqlite() -> Ledger {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    toolkit_db::migration_runner::run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .unwrap();
    ledger(db).await
}

impl Ledger {
    fn scope(&self) -> AccessScope {
        AccessScope::for_tenant(self.tenant)
    }

    async fn open_period(&self, period: &str) {
        let reference = ReferenceRepo::new(self.provider.clone());
        let row = FiscalPeriodRow {
            tenant_id: self.tenant,
            legal_entity_id: self.tenant,
            period_id: period.to_owned(),
            fiscal_tz: "UTC".to_owned(),
            status: "OPEN".to_owned(),
        };
        retry_transaction(&self.provider.db(), move |txn| {
            let reference = reference.clone();
            let row = row.clone();
            Box::pin(async move {
                reference
                    .insert_fiscal_period_if_absent_txn(txn, row)
                    .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
    }

    /// Post an invoice of `items` with 12.00 tax and return its entry id.
    async fn invoice(&self, items: Vec<InvoiceItem>) -> Uuid {
        let today = to_naive_date(OffsetDateTime::now_utc());
        self.poster
            .post_invoice(
                &self.preparer,
                &self.scope(),
                &PostedInvoice {
                    invoice_id: "INV-1".to_owned(),
                    payer_tenant_id: self.payer,
                    resource_tenant_id: None,
                    seller_tenant_id: self.tenant,
                    effective_at: today,
                    due_date: today.succ_opt(),
                    period_id: self.period.clone(),
                    items,
                    tax: vec![TaxBreakdown {
                        amount: usd("12"),
                        tax_jurisdiction: "US-CA".to_owned(),
                        tax_filing_period: "2026Q4".to_owned(),
                        tax_rate_ref: Some("rate-1".to_owned()),
                    }],
                    posted_by_actor_id: self.preparer.subject_id(),
                    correlation_id: Uuid::now_v7(),
                },
                true,
            )
            .await
            .unwrap()
            .entry_id
    }

    /// `POST …/{entry}/mapping-corrections` as the preparer.
    async fn correct(
        &self,
        entry: Uuid,
        items: &[serde_json::Value],
        period: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        self.correct_on(entry, items, period, None).await
    }

    /// The same with an accounting date.
    async fn correct_on(
        &self,
        entry: Uuid,
        items: &[serde_json::Value],
        period: Option<&str>,
        effective_at: Option<NaiveDate>,
    ) -> (StatusCode, serde_json::Value) {
        let body = json!({
            "reason": "map the pending item",
            "period_id": period,
            "effective_at": effective_at,
            "corrected_items": items
        });
        let response = self
            .app
            .clone()
            .layer(axum::Extension(self.preparer.clone()))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/bss-ledger/v1/journal-entries/{entry}/mapping-corrections"
                    ))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// The document types of every posted entry, sorted.
    async fn entries(&self) -> Vec<String> {
        let mut docs: Vec<String> = journal_entry::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.source_doc_type)
            .collect();
        docs.sort();
        docs
    }

    async fn entry(&self, id: Uuid) -> EntryRecord {
        JournalRepo::new(self.provider.clone())
            .find_entry_with_lines(&self.scope(), self.tenant, id)
            .await
            .unwrap()
            .unwrap()
    }

    /// The one entry of `doc` type.
    async fn entry_of(&self, doc: &str) -> EntryRecord {
        let id = journal_entry::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .into_iter()
            .find(|e| e.source_doc_type == doc)
            .unwrap()
            .entry_id;
        self.entry(id).await
    }

    /// Open receivable per invoice id.
    async fn receivables(&self) -> Vec<(String, String)> {
        ar_invoice_balance::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.invoice_id, r.balance))
            .collect()
    }

    async fn pending_approvals(&self) -> Vec<Uuid> {
        self.approvals
            .list(&self.approver, &self.scope(), Some("PENDING"), None)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.approval_id)
            .collect()
    }
}

/// `(class, side, amount, mapping status)` of every line, sorted.
fn shape(entry: &EntryRecord) -> Vec<(String, String, String, String)> {
    let mut lines: Vec<_> = entry
        .lines
        .iter()
        .map(|l| {
            (
                l.account_class.clone(),
                l.side.clone(),
                bss_ledger_sdk::canonical_decimal(l.money.amount()),
                l.mapping_status.clone(),
            )
        })
        .collect();
    lines.sort();
    lines
}

fn row(class: &str, side: &str, amount: &str) -> (String, String, String, String) {
    (
        class.to_owned(),
        side.to_owned(),
        amount.to_owned(),
        "RESOLVED".to_owned(),
    )
}

fn line<'a>(entry: &'a EntryRecord, class: &str) -> &'a LineRecord {
    entry
        .lines
        .iter()
        .find(|l| l.account_class == class)
        .unwrap()
}

/// A correction re-books the item lines only: the receivable (with its due date) and
/// the tax line stay as the invoice posted them, and a retry replays.
#[tokio::test]
async fn a_correction_clears_the_pending_line_and_keeps_the_receivable_and_the_tax() {
    let l = sqlite().await;
    let entry = l
        .invoice(vec![item("i1", "100", false), item("i2", "20", true)])
        .await;
    let items = [corrected("i1", "100"), corrected("i2", "20")];
    let (status, body) = l.correct(entry, &items, None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let stored = l.entry_of("MAPPING_CORRECTION").await;
    assert_eq!(
        shape(&stored),
        vec![
            row("AR", "DR", "132"),
            row("REVENUE", "CR", "120"),
            row("TAX_PAYABLE", "CR", "12"),
        ]
    );
    let original = l.entry(entry).await;
    assert_eq!(line(&stored, "AR").due_date, line(&original, "AR").due_date);
    assert_eq!(
        line(&stored, "TAX_PAYABLE").tax_rate_ref.as_deref(),
        Some("rate-1")
    );
    assert_eq!(
        l.receivables().await,
        vec![("INV-1".to_owned(), "132".to_owned())]
    );

    let (status, replay) = l.correct(entry, &items, None).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["entry_id"], body["entry_id"]);
    assert_eq!(
        l.entries().await,
        ["INVOICE_POST", "MAPPING_CORRECTION", "REVERSAL"]
    );
}

/// The deferred part of an invoice is not an item mapping: its contract-liability
/// line, with the item reference its schedule points at, stays.
#[tokio::test]
async fn a_correction_keeps_the_deferred_line() {
    let l = sqlite().await;
    let mut deferred = item("i1", "90", true);
    deferred.recognition = Some(RecognitionInput {
        policy_ref: "policy-v1".to_owned(),
        timing: RecognitionTiming::StraightLine {
            periods: 3,
            first_period_id: None,
        },
        po_allocation_group: Some("po".to_owned()),
        multi_po: false,
        ssp_snapshot_ref: None,
        subscription_ref: None,
        vc_estimate_ref: None,
        vc_method_ref: None,
        immaterial_one_shot_sku: false,
    });
    let entry = l.invoice(vec![deferred, item("i2", "30", false)]).await;
    let (status, body) = l.correct(entry, &[corrected("i2", "30")], None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let stored = l.entry_of("MAPPING_CORRECTION").await;
    assert_eq!(
        shape(&stored),
        vec![
            row("AR", "DR", "132"),
            row("CONTRACT_LIABILITY", "CR", "90"),
            row("REVENUE", "CR", "30"),
            row("TAX_PAYABLE", "CR", "12"),
        ]
    );
    assert_eq!(
        line(&stored, "CONTRACT_LIABILITY")
            .invoice_item_ref
            .as_deref(),
        Some("i1")
    );
}

/// Above the D2 threshold the correction waits for a second person, like the reversal
/// it contains; the approval posts both halves.
async fn over_threshold_flow(l: &Ledger) {
    let entry = l.invoice(vec![item("i1", "1500", false)]).await;
    let items = [corrected("i1", "1500")];
    let (status, body) = l.correct(entry, &items, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("DUAL_CONTROL_REQUIRED"), "{body}");
    assert_eq!(l.entries().await, ["INVOICE_POST"], "nothing posts yet");

    let approval = l.pending_approvals().await;
    assert_eq!(approval.len(), 1);
    assert!(
        l.approvals
            .approve(&l.preparer, &l.scope(), approval[0])
            .await
            .is_err(),
        "the preparer cannot approve"
    );
    l.approvals
        .approve(&l.approver, &l.scope(), approval[0])
        .await
        .unwrap();
    assert_eq!(
        l.entries().await,
        ["INVOICE_POST", "MAPPING_CORRECTION", "REVERSAL"]
    );
    assert_eq!(
        shape(&l.entry_of("MAPPING_CORRECTION").await),
        vec![
            row("AR", "DR", "1512"),
            row("REVENUE", "CR", "1500"),
            row("TAX_PAYABLE", "CR", "12"),
        ]
    );
    assert_eq!(
        l.receivables().await,
        vec![("INV-1".to_owned(), "1512".to_owned())]
    );

    // The preparer repeats the request: it replays, and nobody has to approve it again.
    // Any other value of an item is a conflict, also one that moves no money.
    let (status, body) = l.correct(entry, &items, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for field in [
        "gl_code",
        "invoice_item_ref",
        "sku_or_plan_ref",
        "price_id",
        "pricing_snapshot_ref",
    ] {
        let mut other = items[0].clone();
        other[field] = json!("other");
        let (status, body) = l.correct(entry, &[other], None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{field}: {body}");
        assert!(
            body.to_string().contains("IDEMPOTENCY_PAYLOAD_CONFLICT"),
            "{field}: {body}"
        );
    }
    assert_eq!(l.entries().await.len(), 3);
    assert_eq!(l.pending_approvals().await.len(), 0);
}

#[tokio::test]
async fn a_correction_over_the_threshold_is_held_and_the_approval_posts_both_halves() {
    over_threshold_flow(&sqlite().await).await;
}

/// A second half that cannot post takes the reversal with it: a stream with no
/// account, or an evidence reference the invoice never carried.
async fn all_or_nothing_flow(l: &Ledger) {
    let entry = l.invoice(vec![item("i1", "100", false)]).await;
    let mut no_account = corrected("i1", "100");
    no_account["revenue_stream"] = json!("not-provisioned");
    let mut new_evidence = corrected("i1", "100");
    new_evidence["price_id"] = json!("price-of-another-invoice");
    for items in [no_account, new_evidence] {
        let (status, body) = l.correct(entry, &[items], None).await;
        assert!(status.is_client_error(), "{status}: {body}");
        assert_eq!(l.entries().await, ["INVOICE_POST"], "no reversal remains");
        assert_eq!(
            l.receivables().await,
            vec![("INV-1".to_owned(), "112".to_owned())]
        );
    }
    let (status, body) = l.correct(entry, &[corrected("i1", "100")], None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_correction_that_cannot_re_post_leaves_no_reversal() {
    all_or_nothing_flow(&sqlite().await).await;
}

/// Only a pending SUSPENSE line can be corrected, and only its mapping: another total
/// or another class is a 400. Nothing posts and no approval opens, whatever the size.
#[tokio::test]
async fn a_correction_changes_a_pending_mapping_and_nothing_else() {
    let l = sqlite().await;
    let mapped = l.invoice(vec![item("i1", "1500", true)]).await;
    let (status, body) = l.correct(mapped, &[corrected("i1", "1500")], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no pending line: {body}");
    assert_eq!(l.entries().await, ["INVOICE_POST"]);
    assert!(l.pending_approvals().await.is_empty());

    for amount in ["100", "1500"] {
        let l = sqlite().await;
        let entry = l.invoice(vec![item("i1", amount, false)]).await;
        let mut pool = corrected("i1", amount);
        pool["catalog_class"] = json!("UNALLOCATED");
        for (case, items) in [
            ("no items", vec![]),
            ("a smaller total", vec![corrected("i1", "1")]),
            (
                "a larger total",
                vec![corrected("i1", amount), corrected("i1", "0.01")],
            ),
            (
                "the total with the tax",
                vec![corrected("i1", amount), corrected("i1", "12")],
            ),
            ("another class", vec![pool]),
        ] {
            let (status, body) = l.correct(entry, &items, None).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{case} of {amount}: {body}"
            );
            assert_eq!(l.entries().await, ["INVOICE_POST"], "{case} of {amount}");
            assert!(
                l.pending_approvals().await.is_empty(),
                "{case} of {amount} opens no approval"
            );
        }
    }
}

/// A correction that maps only one of two pending items leaves the other pending on the
/// corrected entry, and that entry can be corrected in turn: same invoice, same total.
#[tokio::test]
async fn a_corrected_entry_with_a_pending_item_can_be_corrected_again() {
    let l = sqlite().await;
    let entry = l
        .invoice(vec![item("i1", "100", false), item("i2", "20", false)])
        .await;
    // The invoice grouped both items into one SUSPENSE line, which carries only the
    // first item's references, so the second item names none.
    let mut unmapped = corrected("i2", "20");
    unmapped["catalog_class"] = serde_json::Value::Null;
    unmapped["invoice_item_ref"] = serde_json::Value::Null;
    let (status, body) = l
        .correct(entry, &[corrected("i1", "100"), unmapped], None)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first: Uuid = body["entry_id"].as_str().unwrap().parse().unwrap();

    let (status, body) = l
        .correct(
            first,
            &[corrected("i1", "100"), corrected("i2", "20")],
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second = l
        .entry(body["entry_id"].as_str().unwrap().parse().unwrap())
        .await;
    assert_eq!(
        shape(&second),
        vec![
            row("AR", "DR", "132"),
            row("REVENUE", "CR", "120"),
            row("TAX_PAYABLE", "CR", "12"),
        ]
    );
    assert!(
        second
            .lines
            .iter()
            .all(|line| line.invoice_id.as_deref() == Some("INV-1"))
    );
    assert_eq!(
        l.receivables().await,
        vec![("INV-1".to_owned(), "132".to_owned())]
    );
}

/// Both halves may land in another OPEN period than the invoice's.
#[tokio::test]
async fn a_correction_posts_into_the_requested_open_period() {
    let l = sqlite().await;
    let entry = l.invoice(vec![item("i1", "100", false)]).await;
    l.open_period("209912").await;
    let (status, body) = l
        .correct(entry, &[corrected("i1", "100")], Some("209912"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let reversal = l.entry_of("REVERSAL").await;
    let correction = l.entry_of("MAPPING_CORRECTION").await;
    assert_eq!(reversal.reverses_period_id, Some(l.period.clone()));
    assert_eq!(correction.period_id, "209912");
    assert_eq!(correction.reverses_entry_id, Some(reversal.entry_id));
    assert_eq!(correction.reverses_period_id.as_deref(), Some("209912"));
}

/// A correction with no date of its own is posted on the day it runs. A repeat on a later
/// day keeps the date that was posted: the request replays, and so does an approval whose
/// execution is resumed after its posting was committed.
#[tokio::test]
async fn a_repeat_on_another_day_keeps_the_posted_date() {
    let l = sqlite().await;
    let entry = l.invoice(vec![item("i1", "100", false)]).await;
    let items = [corrected("i1", "100")];
    let yesterday = to_naive_date(OffsetDateTime::now_utc()).pred_opt();
    let (status, first) = l.correct_on(entry, &items, None, yesterday).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");

    let (status, repeat) = l.correct(entry, &items, None).await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    assert_eq!(repeat["entry_id"], first["entry_id"]);

    let items: Vec<InvoiceItem> = vec![item("i1", "100", true)];
    l.executor
        .execute(
            &l.approver,
            &l.scope(),
            &ApprovalIntent::MappingCorrection(MappingCorrectionIntent {
                entry_id: entry,
                into_period_id: None,
                effective_at: None,
                reason: "map the pending item".to_owned(),
                corrected_items: items.iter().map(Into::into).collect(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(l.entries().await.len(), 3);
}

/// The approval and the rollback on PostgreSQL's SERIALIZABLE transactions.
#[tokio::test]
#[ignore = "requires Docker (testcontainers)"]
async fn postgres_correction_is_gated_and_atomic() {
    use testcontainers_modules::testcontainers::runners::AsyncRunner;
    let container = test_containers::postgres().start().await.unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let raw = sea_orm::Database::connect(&url).await.unwrap();
    Migrator::up(&raw, None).await.unwrap();
    let repo_url = format!("{url}?options=-c%20search_path%3Dbss,public");
    let db = connect_db(&repo_url, ConnectOpts::default()).await.unwrap();
    over_threshold_flow(&ledger(db.clone()).await).await;
    all_or_nothing_flow(&ledger(db).await).await;
}
