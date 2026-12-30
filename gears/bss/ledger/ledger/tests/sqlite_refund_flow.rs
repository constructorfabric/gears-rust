//! The refund rules through the whole [`RefundHandler`] on `SQLite`, so that they run
//! without Docker: what a later phase is bound to, what a repeat returns, and the
//! approval of a refund with its credit note. `postgres_refund.rs` and `rest_refunds.rs`
//! hold the same rules on `PostgreSQL`, with the races and the HTTP answers.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bss_ledger::config::{FxConfig, RecognitionConfig};
use bss_ledger::domain::adjustment::credit_note::CreditNoteRequest;
use bss_ledger::domain::adjustment::refund::{
    RefundDirection, RefundPattern, RefundPhase, RefundRequest,
};
use bss_ledger::domain::approval::intent::ApprovalIntent;
use bss_ledger::domain::error::DomainError;
use bss_ledger::domain::instant::{to_naive_date, yyyymm};
use bss_ledger::domain::invoice::builder::{InvoiceItem, PostedInvoice, TaxBreakdown};
use bss_ledger::domain::model::{AccountRow, CurrencyScaleRow, FiscalPeriodRow};
use bss_ledger::domain::payment::settlement::SettlementInput;
use bss_ledger::domain::ports::metrics::{LedgerMetricsPort, NoopLedgerMetrics};
use bss_ledger::domain::recognition::input::{RecognitionInput, RecognitionTiming};
use bss_ledger::infra::adjustment::credit_note_service::CreditNoteHandler;
use bss_ledger::infra::adjustment::refund_service::RefundHandler;
use bss_ledger::infra::approval::service::{ApprovalExecutor, ApprovalService};
use bss_ledger::infra::events::publisher::LedgerEventPublisher;
use bss_ledger::infra::invoice_post::InvoicePostService;
use bss_ledger::infra::payment::settle::SettlementService;
use bss_ledger::infra::storage::entity::{account_balance, credit_note, refund};
use bss_ledger::infra::storage::migrations::Migrator;
use bss_ledger::infra::storage::repo::ReferenceRepo;
use bss_ledger_sdk::{AccountClass, CurrencySpec, PostedMoney, Side};
use rust_decimal::Decimal;
use sea_orm::EntityTrait;
use sea_orm_migration::MigratorTrait;
use time::OffsetDateTime;
use toolkit_db::secure::{AccessScope, SecureEntityExt};
use toolkit_db::{ConnectOpts, DbError, connect_db, legacy::DBProvider};
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;
use uuid::Uuid;

fn usd(cents: i64) -> PostedMoney {
    PostedMoney::try_new(
        Decimal::new(cents, 2),
        CurrencySpec::try_new("USD".to_owned(), 2).unwrap(),
    )
    .unwrap()
}

/// The production executor's refund arms: an approval posts through the handler that does
/// not gate.
struct Replay(RefundHandler);

#[async_trait]
impl ApprovalExecutor for Replay {
    async fn execute(
        &self,
        ctx: &SecurityContext,
        scope: &AccessScope,
        intent: &ApprovalIntent,
    ) -> Result<(), DomainError> {
        match intent {
            ApprovalIntent::Refund(i) => {
                let refund = RefundRequest::try_from(i)?;
                self.0.post_refund_approved(ctx, scope, refund).await?;
            }
            ApprovalIntent::RefundWithCreditNote(i) => {
                let (refund, credit_note) = i.to_requests()?;
                self.0
                    .post_refund_with_credit_note_approved(ctx, scope, refund, credit_note)
                    .await?;
            }
            other => panic!("unexpected {other:?}"),
        }
        Ok(())
    }
}

struct Books {
    provider: DBProvider<DbError>,
    tenant: Uuid,
    payer: Uuid,
    refunds: RefundHandler,
    approvals: Arc<ApprovalService>,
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

/// A seller with its chart, an open month and `payments` settled at 5,000.00 each.
async fn books(payments: &[&str]) -> Books {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    toolkit_db::migration_runner::run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .unwrap();
    let provider = DBProvider::<DbError>::new(db);
    let (tenant, payer) = (Uuid::now_v7(), Uuid::now_v7());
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
        (AccountClass::CashClearing, Side::Debit),
        (AccountClass::PspFeeExpense, Side::Debit),
        (AccountClass::ContraRevenue, Side::Debit),
        (AccountClass::Goodwill, Side::Debit),
        (AccountClass::Unallocated, Side::Credit),
        (AccountClass::RefundClearing, Side::Credit),
        (AccountClass::ReusableCredit, Side::Credit),
        (AccountClass::Revenue, Side::Credit),
        (AccountClass::ContractLiability, Side::Credit),
        (AccountClass::TaxPayable, Side::Credit),
        (AccountClass::Suspense, Side::Credit),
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
    let period = FiscalPeriodRow {
        tenant_id: tenant,
        legal_entity_id: tenant,
        period_id: yyyymm(OffsetDateTime::now_utc()),
        fiscal_tz: "UTC".to_owned(),
        status: "OPEN".to_owned(),
    };
    provider
        .transaction(move |txn| {
            Box::pin(async move {
                reference
                    .insert_fiscal_period_if_absent_txn(txn, period)
                    .await
                    .unwrap();
                Ok(())
            })
        })
        .await
        .unwrap();

    let publisher = Arc::new(LedgerEventPublisher::noop());
    let metrics: Arc<dyn LedgerMetricsPort> = Arc::new(NoopLedgerMetrics);
    let handler = || {
        RefundHandler::new(provider.clone(), Arc::clone(&publisher)).with_credit_note_handler(
            Arc::new(CreditNoteHandler::new(
                provider.clone(),
                Arc::clone(&publisher),
                Arc::clone(&metrics),
            )),
        )
    };
    let approvals = Arc::new(ApprovalService::new(
        provider.clone(),
        Arc::new(Replay(handler())),
        Arc::clone(&metrics),
    ));
    let settle = SettlementService::new(
        provider.clone(),
        Arc::clone(&publisher),
        Arc::clone(&metrics),
    );
    for payment in payments {
        settle
            .settle(
                &SecurityContext::anonymous(),
                &AccessScope::for_tenant(tenant),
                SettlementInput {
                    tenant_id: tenant,
                    payer_tenant_id: payer,
                    payment_id: (*payment).to_owned(),
                    gross: usd(500_000),
                    fee: usd(0),
                    effective_at: None,
                },
            )
            .await
            .unwrap();
    }
    let refunds = handler().with_approval(Arc::clone(&approvals));
    Books {
        provider,
        tenant,
        payer,
        refunds,
        approvals,
        preparer: context(tenant),
        approver: context(tenant),
    }
}

impl Books {
    fn scope(&self) -> AccessScope {
        AccessScope::for_tenant(self.tenant)
    }

    /// A two-stage refund of `cents` from the unallocated money of the payment `PAY`.
    fn request(&self, psp: &str, phase: RefundPhase, cents: i64) -> RefundRequest {
        RefundRequest {
            tenant_id: self.tenant,
            payer_tenant_id: self.payer,
            refund_id: format!("{psp}-{}", phase.as_str()),
            psp_refund_id: psp.to_owned(),
            phase,
            pattern: RefundPattern::AUnallocated,
            payment_id: "PAY".to_owned(),
            invoice_id: None,
            amount: usd(cents),
            two_stage: true,
            relates_to_refund_id: None,
            direction: RefundDirection::Outbound,
        }
    }

    /// Post `req`: whether it replayed, or the refusal.
    async fn post(&self, req: RefundRequest) -> Result<bool, DomainError> {
        self.refunds
            .post_refund(&self.preparer, &self.scope(), req)
            .await
            .map(|p| p.replayed)
    }

    async fn composite(
        &self,
        refund: RefundRequest,
        credit_note: CreditNoteRequest,
    ) -> Result<bool, DomainError> {
        self.refunds
            .post_refund_with_credit_note(&self.preparer, &self.scope(), refund, credit_note)
            .await
            .map(|p| p.replayed)
    }

    /// Approve the one approval that waits, as another person.
    async fn approve(&self) {
        let pending = self.pending().await;
        assert_eq!(pending.len(), 1);
        self.approvals
            .approve(&self.approver, &self.scope(), pending[0])
            .await
            .unwrap();
    }

    async fn pending(&self) -> Vec<Uuid> {
        self.approvals
            .list(&self.approver, &self.scope(), Some("PENDING"), None)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.approval_id)
            .collect()
    }

    /// Every balance that is not zero, by account class.
    async fn balances(&self) -> BTreeMap<String, String> {
        account_balance::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .into_iter()
            .filter(|b| b.balance != "0")
            .map(|b| (b.account_class, b.balance))
            .collect()
    }

    async fn refund_rows(&self) -> usize {
        refund::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .len()
    }

    async fn credit_note_rows(&self) -> usize {
        credit_note::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .all(&self.provider.conn().unwrap())
            .await
            .unwrap()
            .len()
    }

    /// An invoice of 1,500.00 deferred over a year, with 10.00 tax.
    async fn invoice(&self) {
        let today = to_naive_date(OffsetDateTime::now_utc());
        InvoicePostService::new(
            self.provider.clone(),
            Arc::new(LedgerEventPublisher::noop()),
            Arc::new(NoopLedgerMetrics),
            RecognitionConfig::default(),
            FxConfig::default(),
        )
        .post_invoice(
            &self.preparer,
            &self.scope(),
            &PostedInvoice {
                invoice_id: "INV".to_owned(),
                payer_tenant_id: self.payer,
                resource_tenant_id: None,
                seller_tenant_id: self.tenant,
                effective_at: today,
                due_date: today.succ_opt(),
                period_id: yyyymm(OffsetDateTime::now_utc()),
                items: vec![InvoiceItem {
                    amount_ex_tax: usd(150_000),
                    deferred: usd(0),
                    revenue_stream: "subscription".to_owned(),
                    catalog_class: Some(AccountClass::Revenue),
                    contract_class: None,
                    gl_code: None,
                    recognition: Some(RecognitionInput {
                        policy_ref: "policy.sl.v1".to_owned(),
                        timing: RecognitionTiming::StraightLine {
                            periods: 12,
                            first_period_id: None,
                        },
                        po_allocation_group: Some("grp-1".to_owned()),
                        multi_po: false,
                        ssp_snapshot_ref: None,
                        subscription_ref: Some("sub-1".to_owned()),
                        vc_estimate_ref: None,
                        vc_method_ref: None,
                        immaterial_one_shot_sku: false,
                    }),
                    invoice_item_ref: Some("item-1".to_owned()),
                    sku_or_plan_ref: None,
                    price_id: None,
                    pricing_snapshot_ref: None,
                }],
                tax: vec![tax(1_000)],
                posted_by_actor_id: self.preparer.subject_id(),
                correlation_id: Uuid::now_v7(),
            },
            true,
        )
        .await
        .unwrap();
    }

    /// A credit note over `ex_tax` of the deferred part plus the invoice's tax.
    fn credit_note(&self, id: &str, ex_tax: i64) -> CreditNoteRequest {
        CreditNoteRequest {
            tenant_id: self.tenant,
            payer_tenant_id: self.payer,
            credit_note_id: id.to_owned(),
            origin_invoice_id: "INV".to_owned(),
            origin_invoice_item_ref: Some("item-1".to_owned()),
            po_allocation_group: Some("grp-1".to_owned()),
            revenue_stream: "subscription".to_owned(),
            amount: usd(ex_tax + 1_000),
            tax_amount: usd(1_000),
            tax: vec![tax(1_000)],
            requested_deferred: usd(ex_tax),
            reason_code: "CUSTOMER_REQUEST".to_owned(),
            goodwill: false,
        }
    }
}

fn tax(cents: i64) -> TaxBreakdown {
    TaxBreakdown {
        amount: usd(cents),
        tax_jurisdiction: "US-CA".to_owned(),
        tax_filing_period: "2026Q4".to_owned(),
        tax_rate_ref: Some("rate-1".to_owned()),
    }
}

/// Each final phase finishes the recorded refund once. Values that are not the recorded
/// ones and a second final phase are refused; a repeat returns what was posted.
#[tokio::test]
async fn a_final_phase_finishes_the_recorded_refund_once() {
    let finals = [
        RefundPhase::Confirmed,
        RefundPhase::Rejected,
        RefundPhase::Voided,
        RefundPhase::UnknownFinal,
    ];
    for phase in finals {
        let b = books(&["PAY", "OTHER"]).await;
        let new = b.post(b.request("PSP", phase, 100)).await;
        assert!(
            matches!(new, Err(DomainError::InvalidRequest(_))),
            "{phase:?}"
        );
        assert!(
            !b.post(b.request("PSP", RefundPhase::Initiated, 100))
                .await
                .unwrap()
        );
        assert!(
            b.post(b.request("PSP", RefundPhase::Initiated, 100))
                .await
                .unwrap()
        );
        let other = b.post(b.request("PSP", RefundPhase::Initiated, 200)).await;
        assert!(matches!(other, Err(DomainError::IdempotencyConflict(_))));

        let mut payment = b.request("PSP", phase, 100);
        payment.payment_id = "OTHER".to_owned();
        let mut payer = b.request("PSP", phase, 100);
        payer.payer_tenant_id = Uuid::now_v7();
        for (field, req) in [
            ("amount", b.request("PSP", phase, 90)),
            ("payment_id", payment),
            ("payer_tenant_id", payer),
        ] {
            let Err(DomainError::InvalidRequest(detail)) = b.post(req).await else {
                panic!("{phase:?} accepted another {field}");
            };
            assert!(detail.ends_with(field), "{detail}");
        }

        assert!(!b.post(b.request("PSP", phase, 100)).await.unwrap());
        assert!(b.post(b.request("PSP", phase, 100)).await.unwrap());
        let other = b.post(b.request("PSP", phase, 90)).await;
        assert!(
            matches!(other, Err(DomainError::IdempotencyConflict(_))),
            "{phase:?}: {other:?}"
        );
        for second in finals.into_iter().filter(|p| *p != phase) {
            let refused = b.post(b.request("PSP", second, 100)).await;
            assert!(
                matches!(refused, Err(DomainError::InvalidRequest(_))),
                "{second:?} after {phase:?}"
            );
        }
        let wanted: &[(&str, &str)] = match phase {
            RefundPhase::Confirmed => &[("CASH_CLEARING", "9999"), ("UNALLOCATED", "9999")],
            RefundPhase::UnknownFinal => &[
                ("CASH_CLEARING", "10000"),
                ("SUSPENSE", "1"),
                ("UNALLOCATED", "9999"),
            ],
            _ => &[("CASH_CLEARING", "10000"), ("UNALLOCATED", "10000")],
        };
        let wanted = wanted
            .iter()
            .map(|(c, v)| ((*c).to_owned(), (*v).to_owned()))
            .collect();
        assert_eq!(b.balances().await, wanted, "{phase:?}");
        assert_eq!(b.refund_rows().await, 2);
    }
}

/// A single-step refund is finished at `initiated`, and a repeat of it replays.
#[tokio::test]
async fn a_single_step_refund_takes_no_later_phase() {
    let b = books(&["PAY"]).await;
    let single = |phase| RefundRequest {
        two_stage: false,
        ..b.request("PSP", phase, 100)
    };
    assert!(!b.post(single(RefundPhase::Initiated)).await.unwrap());
    assert!(b.post(single(RefundPhase::Initiated)).await.unwrap());
    for phase in [RefundPhase::Confirmed, RefundPhase::Rejected] {
        assert!(matches!(
            b.post(single(phase)).await,
            Err(DomainError::InvalidRequest(_))
        ));
    }
    assert_eq!(b.refund_rows().await, 1);
}

/// The rejection of a claw-back puts back what the claw-back moved.
#[tokio::test]
async fn a_rejected_clawback_restores_the_books() {
    let b = books(&["PAY"]).await;
    b.post(b.request("OUT", RefundPhase::Initiated, 400))
        .await
        .unwrap();
    let before = b.balances().await;
    let clawback = |phase| RefundRequest {
        relates_to_refund_id: Some("OUT-initiated".to_owned()),
        direction: RefundDirection::Clawback,
        ..b.request("BACK", phase, 150)
    };
    b.post(clawback(RefundPhase::Initiated)).await.unwrap();
    assert_ne!(b.balances().await, before);
    b.post(clawback(RefundPhase::Rejected)).await.unwrap();
    assert_eq!(b.balances().await, before);
    // The whole outbound refund can be clawed back again, so the counters are back too.
    let again = RefundRequest {
        psp_refund_id: "BACK2".to_owned(),
        refund_id: "BACK2".to_owned(),
        amount: usd(400),
        ..clawback(RefundPhase::Initiated)
    };
    assert!(!b.post(again).await.unwrap());
}

/// The stage-1 amount decides whether a disposition needs a second person, and a repeat
/// after an approval needs none.
#[tokio::test]
async fn a_repeat_after_an_approval_is_not_gated() {
    let b = books(&["PAY"]).await;
    for phase in [RefundPhase::Initiated, RefundPhase::UnknownFinal] {
        let held = b.post(b.request("BIG", phase, 150_000)).await;
        assert!(matches!(held, Err(DomainError::DualControlRequired(_))));
        b.approve().await;
        assert!(b.post(b.request("BIG", phase, 150_000)).await.unwrap());
        assert!(b.pending().await.is_empty());
    }
}

/// The credit note next to a `confirmed` refund is gated on its own amount. Its approval
/// posts both halves, a repeat returns them, and other values are a conflict.
#[tokio::test]
async fn a_refund_with_a_credit_note_is_approved_once() {
    let b = books(&["PAY"]).await;
    b.invoice().await;
    for (psp, phase) in [
        ("PSP", RefundPhase::Initiated),
        ("ALONE", RefundPhase::Initiated),
        ("ALONE", RefundPhase::Confirmed),
        ("NEXT", RefundPhase::Initiated),
    ] {
        b.post(b.request(psp, phase, 100)).await.unwrap();
    }
    let confirmed = |psp| b.request(psp, RefundPhase::Confirmed, 100);
    let note = b.credit_note("CN", 120_000);

    let held = b.composite(confirmed("PSP"), note.clone()).await;
    assert!(matches!(held, Err(DomainError::DualControlRequired(_))));
    assert_eq!(b.credit_note_rows().await, 0);
    b.approve().await;
    assert_eq!(b.credit_note_rows().await, 1);
    let books = b.balances().await;
    assert!(b.composite(confirmed("PSP"), note.clone()).await.unwrap());

    let change = |edit: fn(&mut CreditNoteRequest)| {
        let mut other = note.clone();
        edit(&mut other);
        other
    };
    for (field, other) in [
        ("amount", change(|n| n.amount = usd(121_001))),
        ("split", change(|n| n.requested_deferred = usd(110_000))),
        ("reason", change(|n| "OTHER".clone_into(&mut n.reason_code))),
        ("group", change(|n| n.po_allocation_group = None)),
        ("rate", change(|n| n.tax[0].tax_rate_ref = None)),
        ("payer", change(|n| n.payer_tenant_id = Uuid::now_v7())),
    ] {
        let refused = b.composite(confirmed("PSP"), other).await;
        assert!(
            matches!(refused, Err(DomainError::IdempotencyConflict(_))),
            "{field}: {refused:?}"
        );
    }

    // A refund that was confirmed alone is finished, whatever credit note comes with it.
    for id in ["CN", "NEW"] {
        let refused = b
            .composite(confirmed("ALONE"), b.credit_note(id, 100))
            .await;
        assert!(
            matches!(refused, Err(DomainError::InvalidRequest(_))),
            "{id}"
        );
    }
    assert!(b.pending().await.is_empty());
    assert_eq!(b.balances().await, books);
}

/// One credit note restores the receivable of one refund.
#[tokio::test]
async fn a_credit_note_is_paired_with_one_refund() {
    let b = books(&["PAY"]).await;
    b.invoice().await;
    let small = |psp: &str| b.request(psp, RefundPhase::Initiated, 100);
    let mut note = b.credit_note("CN", 100);
    note.amount = usd(100);
    note.tax_amount = usd(0);
    note.tax = Vec::new();
    assert!(!b.composite(small("ONE"), note.clone()).await.unwrap());
    assert!(b.composite(small("ONE"), note.clone()).await.unwrap());
    let second = b.composite(small("TWO"), note).await;
    assert!(
        matches!(second, Err(DomainError::IdempotencyConflict(_))),
        "{second:?}"
    );
    assert_eq!((b.refund_rows().await, b.credit_note_rows().await), (1, 1));
}
