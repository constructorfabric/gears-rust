//! Strict line-negation reversal + the `MAPPING_CORRECTION` flow
//! (architecture §5.3–5.4).
//!
//! A reversal posts the **same accounts** as the original with each line's
//! **side flipped** and its **amount kept positive** (the foundation's amount
//! guard rejects negatives, so a reversal is a positive entry on the opposite
//! side, not a negative one). `source_doc_type = REVERSAL`, the `reverses_*`
//! header points back at the original, and `source_business_id = "reverses=<id>"`
//! keys the `REVERSAL` idempotency. A reversal of a reversal is rejected
//! ([`ReversalError::CannotReverseReversal`]) — you correct by re-posting, not
//! by stacking reversals.
//!
//! A `MAPPING_CORRECTION` is a reversal of the mis-mapped original together with a
//! corrected re-post. It changes a mapping and nothing else
//! ([`check_mapping_correction`]); its idempotency business id is
//! `"<invoice_id>:<correction_id>"`, where `correction_id` is a stable hash of
//! `(original_entry_id, reversal_entry_id)` so the same correction always keys
//! identically (retries replay, never double-post).
//!
//! `correction_id` reuses the foundation's hashing primitive — the toolkit-security
//! SHA-256 facade that already fingerprints the idempotency payload.

use bss_ledger_sdk::money::{MoneyError, PostedMoney};
use bss_ledger_sdk::{
    AccountClass, EntryView, MappingStatus, PostEntry, PostLine, Side, SourceDocType,
};
use toolkit_macros::domain_model;
use toolkit_security::crypto::hash::Sha256;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::invoice::builder::InvoiceItem;
use crate::domain::posting::is_functional_only;

/// Why a reversal could not be built.
#[domain_model]
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReversalError {
    /// The supplied original is itself a `REVERSAL` — reversing a reversal is
    /// forbidden (correct forward by re-posting, never stack reversals).
    #[error("cannot reverse an entry that is itself a reversal")]
    CannotReverseReversal,
    /// Header currency or stored line scales disagree.
    #[error(transparent)]
    Money(#[from] MoneyError),
    /// The original carries a `REUSABLE_CREDIT` line whose
    /// `credit_grant_event_type` the read-back `LineView` does not expose, so a
    /// faithful reversal cannot be reconstructed (it would violate the DB
    /// `chk_journal_line_credit_grant`). Slice 1 never emits this class; the
    /// payments slice that does will carry the field on `LineView`. Fail fast
    /// here rather than abort opaquely at the DB CHECK.
    #[error(
        "cannot reverse an entry with a REUSABLE_CREDIT line (credit-grant dim not reconstructible)"
    )]
    CreditGrantNotReconstructible,
}

/// The `source_business_id` of a reversal: `"reverses=<original_entry_id>"`.
/// Keys the `(tenant, REVERSAL, business_id)` idempotency so a re-issued
/// reversal of the same entry replays.
#[must_use]
pub fn reversal_business_id(original_entry_id: Uuid) -> String {
    format!("reverses={original_entry_id}")
}

/// Build the reversing entry for `original`: same accounts, every line's side
/// flipped, amounts unchanged (positive), header pointing back at the original.
///
/// The reversal posts into `into_period_id` (a reversal may land in a later,
/// still-OPEN period than the original) with `effective_at = effective_on`.
///
/// # Errors
/// [`ReversalError::CannotReverseReversal`] when `original.source_doc_type` is
/// already [`SourceDocType::Reversal`]; [`ReversalError::CreditGrantNotReconstructible`]
/// when the original carries a `REUSABLE_CREDIT` line.
pub fn build_reversal(
    original: &EntryView,
    into_period_id: String,
    effective_on: chrono::NaiveDate,
    posted_by_actor_id: Uuid,
    correlation_id: Uuid,
) -> Result<PostEntry, ReversalError> {
    if original.source_doc_type == SourceDocType::Reversal {
        return Err(ReversalError::CannotReverseReversal);
    }
    // A `REUSABLE_CREDIT` line requires `credit_grant_event_type`
    // (`chk_journal_line_credit_grant`), which the read-back `LineView` does not
    // expose — `flip_line` cannot reconstruct it. Reject before posting rather
    // than abort opaquely at the DB CHECK. (Slice 1 never emits this class.)
    if original
        .lines
        .iter()
        .any(|l| l.account_class == AccountClass::ReusableCredit)
    {
        return Err(ReversalError::CreditGrantNotReconstructible);
    }
    validate_money(
        &original.entry_currency,
        original
            .lines
            .iter()
            .map(|l| (&l.money, l.functional_money.as_ref())),
    )?;
    let entry_id = Uuid::now_v7();
    let lines = original.lines.iter().map(flip_line).collect();

    Ok(PostEntry {
        entry_id,
        tenant_id: original.tenant_id,
        period_id: into_period_id,
        entry_currency: original.entry_currency.clone(),
        source_doc_type: SourceDocType::Reversal,
        source_business_id: reversal_business_id(original.entry_id),
        effective_at: effective_on,
        posted_by_actor_id,
        correlation_id,
        reverses_entry_id: Some(original.entry_id),
        reverses_period_id: Some(original.period_id.clone()),
        lines,
    })
}

/// One mapping correction to post: `items` replace the item lines
/// ([`is_item_class`]) of `original`, in the period and on the date both halves use.
#[domain_model]
#[derive(Clone, Debug)]
pub struct MappingCorrection {
    pub into_period_id: String,
    pub effective_on: chrono::NaiveDate,
    pub posted_by_actor_id: Uuid,
    pub items: Vec<InvoiceItem>,
    pub original: EntryView,
}

/// The classes an invoice item posts to: `REVENUE` when it is mapped, `SUSPENSE` when
/// its mapping is missing. The lines of an entry on any other class (the receivable, tax,
/// the deferred part) are not a mapping, so a correction leaves them as posted.
#[must_use]
pub fn is_item_class(class: AccountClass) -> bool {
    matches!(class, AccountClass::Revenue | AccountClass::Suspense)
}

/// Check that `items` correct the mapping of `original` and nothing else (design 01a,
/// Suspense Remap): the entry holds a `SUSPENSE` line whose mapping is `PENDING`, and
/// the items add up to exactly the item lines they replace. A wrong amount is corrected
/// with a reversal and a new invoice, or with a note.
///
/// # Errors
/// [`DomainError::InvalidRequest`] when either does not hold;
/// [`DomainError::CurrencyMismatch`] / [`DomainError::InconsistentScale`] when an item is
/// in another currency or scale than the entry; [`DomainError::FxOperationUnsupported`]
/// for a cross-currency original.
pub fn check_mapping_correction(
    original: &EntryView,
    items: &[InvoiceItem],
) -> Result<(), DomainError> {
    // Not yet supported: the reversal clears the original's functional amounts at the
    // original rate, but the corrected item lines are rebuilt and would carry none — a
    // silent functional drift on their grains. Refused until Slice 7 carries the
    // functional onto them; single-currency corrections are unaffected.
    if original.lines.iter().any(|l| l.functional_money.is_some()) {
        return Err(DomainError::FxOperationUnsupported(format!(
            "cross-currency mapping correction for entry {} is not yet supported \
             (the corrected re-post cannot carry the original functional rate — Slice 7)",
            original.entry_id
        )));
    }
    let item_lines = || {
        original
            .lines
            .iter()
            .filter(|l| l.side == Side::Credit && is_item_class(l.account_class))
    };
    let pending = item_lines().find(|l| {
        l.account_class == AccountClass::Suspense && l.mapping_status == MappingStatus::Pending
    });
    let Some(pending) = pending else {
        return Err(DomainError::InvalidRequest(format!(
            "entry {} has no SUSPENSE line pending its mapping; a mapping correction clears one",
            original.entry_id
        )));
    };
    let spec = pending.money.currency();
    let total = |amounts: Vec<&PostedMoney>| {
        crate::domain::exact_money::sum_posted(amounts, spec.clone())
            .map_err(crate::domain::exact_money::map_exact_error)
    };
    let posted = total(item_lines().map(|l| &l.money).collect())?;
    let corrected = total(items.iter().map(|i| &i.amount_ex_tax).collect())?;
    if posted != corrected {
        return Err(DomainError::InvalidRequest(format!(
            "corrected_items add up to {corrected}, but the item lines of entry {} add up to \
             {posted}; a mapping correction cannot change the amount",
            original.entry_id
        )));
    }
    Ok(())
}

/// Build the corrected re-post half of a `MAPPING_CORRECTION`: the
/// caller-supplied `corrected_lines` (already re-mapped to the right accounts)
/// posted under `source_doc_type = MAPPING_CORRECTION`, keyed
/// `"<invoice_id>:<correction_id>"`, with the header still pointing back at the
/// original (the reversal cleared it; this re-books it correctly).
///
/// `correction_id` is [`correction_id`]`(original.entry_id, reversal_entry_id)`.
///
/// # Errors
/// [`ReversalError::Money`] when a corrected line's currency metadata disagrees with the
/// original entry currency.
#[allow(clippy::too_many_arguments)] // each is a distinct, non-confusable field
pub fn build_mapping_correction(
    original: &EntryView,
    reversal_entry_id: Uuid,
    invoice_id: &str,
    into_period_id: String,
    effective_on: chrono::NaiveDate,
    posted_by_actor_id: Uuid,
    correlation_id: Uuid,
    corrected_lines: Vec<PostLine>,
) -> Result<PostEntry, ReversalError> {
    validate_money(
        &original.entry_currency,
        corrected_lines
            .iter()
            .map(|l| (&l.money, l.functional_money.as_ref())),
    )?;
    Ok(PostEntry {
        entry_id: Uuid::now_v7(),
        tenant_id: original.tenant_id,
        entry_currency: original.entry_currency.clone(),
        source_doc_type: SourceDocType::MappingCorrection,
        source_business_id: mapping_correction_business_id(original, reversal_entry_id, invoice_id),
        effective_at: effective_on,
        posted_by_actor_id,
        correlation_id,
        // The correction re-books the original invoice; it points back at the
        // reversal that cleared the bad mapping, which both halves' period holds.
        reverses_entry_id: Some(reversal_entry_id),
        reverses_period_id: Some(into_period_id.clone()),
        period_id: into_period_id,
        lines: corrected_lines,
    })
}

/// The idempotency business id of the mapping correction of `original` that
/// `reversal_entry_id` cleared: `"<invoice_id>:<correction_id>"`.
#[must_use]
pub fn mapping_correction_business_id(
    original: &EntryView,
    reversal_entry_id: Uuid,
    invoice_id: &str,
) -> String {
    let correction = correction_id(original.entry_id, reversal_entry_id);
    format!("{invoice_id}:{correction}")
}

/// Stable correction id for a `(original, reversal)` entry pair: the hex SHA-256
/// of `"<original_entry_id>:<reversal_entry_id>"`. Deterministic (the same pair
/// always yields the same id — retries replay) and order-sensitive (swapping the
/// two ids yields a different id). Uses the foundation's FIPS SHA-256.
#[must_use]
pub fn correction_id(original_entry_id: Uuid, reversal_entry_id: Uuid) -> String {
    let canon = format!("{original_entry_id}:{reversal_entry_id}");
    let digest = Sha256::digest(canon.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Negate one read-back line into its reversing [`PostLine`]: flip the side,
/// keep the (positive) amount, preserve the account + invoice/tax dims so the
/// reversal lands on exactly the grains the original moved. The read DTO does
/// not carry seller/resource/source-ref columns, so those are left `None` on the
/// reversal (it nets the original; lineage lives on the original line).
fn flip_line(line: &bss_ledger_sdk::LineView) -> PostLine {
    PostLine {
        line_id: Uuid::now_v7(),
        payer_tenant_id: line.payer_tenant_id,
        seller_tenant_id: None,
        resource_tenant_id: None,
        account_id: line.account_id,
        account_class: line.account_class,
        gl_code: line.gl_code.clone(),
        side: flip(line.side),
        money: line.money.clone(),
        invoice_id: line.invoice_id.clone(),
        due_date: line.due_date,
        revenue_stream: line.revenue_stream.clone(),
        mapping_status: line.mapping_status,
        // Reverse at the ORIGINAL locked rate: copy the original line's functional
        // translation (kept positive, like `money`); the flipped DR/CR side
        // makes the functional delta net the original to zero. NO re-lock (spec
        // §4.2 F-8c) — a reversal must not synthesize FX gain/loss. Cross-currency
        // lines carry a functional value; single-currency lines carry `None`.
        functional_money: line.functional_money.clone(),
        tax_jurisdiction: line.tax_jurisdiction.clone(),
        tax_filing_period: line.tax_filing_period.clone(),
        tax_rate_ref: None,
        invoice_item_ref: None,
        sku_or_plan_ref: None,
        price_id: None,
        pricing_snapshot_ref: None,
        po_allocation_group: None,
        credit_grant_event_type: None,
        // Preserve the AR sub-class so a reversal nets the original disputed
        // delta on the same `ar_invoice_balance` sub-grain (disputed balance).
        ar_status: line.ar_status.clone(),
    }
}

/// The governed magnitude of reversing `original` (its dual-control comparand):
/// the exact debit total in the entry currency. A functional-only line in
/// another currency carries no transaction value and is left out, by the same
/// classification [`build_reversal`] validates with.
///
/// `None` when no debit line carries transaction value.
///
/// # Errors
/// [`DomainError::Internal`] naming the entry when its stored lines disagree with
/// its header (another currency, two scales) or their debit total is not
/// representable: stored history the caller cannot fix, the same category
/// `build_reversal`'s stored money disagreement maps to.
pub fn reverse_governed_amount(original: &EntryView) -> Result<Option<PostedMoney>, DomainError> {
    let stored = |detail: String| {
        DomainError::Internal(format!(
            "stored entry {} money metadata is inconsistent: {detail}",
            original.entry_id
        ))
    };
    let header = original.entry_currency.as_str();
    validate_money(
        header,
        original
            .lines
            .iter()
            .map(|l| (&l.money, l.functional_money.as_ref())),
    )
    .map_err(|e| stored(e.to_string()))?;
    let mut debits = original.lines.iter().filter(|l| {
        l.side == Side::Debit
            && !foreign_functional_only(header, &l.money, l.functional_money.as_ref())
    });
    let Some(first) = debits.next() else {
        return Ok(None);
    };
    crate::domain::exact_money::sum_posted(
        std::iter::once(&first.money).chain(debits.map(|l| &l.money)),
        first.money.currency(),
    )
    .map(Some)
    .map_err(|e| stored(e.to_string()))
}

/// A functional-only line ([`is_functional_only`]) in a currency other than the
/// entry's `header`: the posting engine admits it, it carries no transaction
/// value, and its own scale belongs to that other currency.
fn foreign_functional_only(
    header: &str,
    money: &PostedMoney,
    functional_money: Option<&PostedMoney>,
) -> bool {
    is_functional_only(money, functional_money) && money.currency().code() != header
}

/// Check transaction metadata against the header before building a copied entry.
/// Each item is a line's transaction money and its functional money.
fn validate_money<'a>(
    header: &str,
    lines: impl Iterator<Item = (&'a PostedMoney, Option<&'a PostedMoney>)>,
) -> Result<(), MoneyError> {
    let mut scale = None;
    for (value, functional) in lines {
        if foreign_functional_only(header, value, functional) {
            continue;
        }
        if value.currency().code() != header {
            return Err(MoneyError::CurrencyMismatch);
        }
        if scale.is_some_and(|stored| stored != value.currency().scale()) {
            return Err(MoneyError::ScaleMismatch);
        }
        scale = Some(value.currency().scale());
    }
    Ok(())
}

/// The opposite posting side.
const fn flip(side: Side) -> Side {
    match side {
        Side::Debit => Side::Credit,
        Side::Credit => Side::Debit,
    }
}

#[cfg(test)]
#[path = "reversal_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "reversal_governed_tests.rs"]
mod governed_tests;
