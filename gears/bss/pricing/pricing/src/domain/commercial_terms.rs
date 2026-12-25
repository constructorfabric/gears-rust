//! Pure supported-sale profile. The caller supplies independently resolved selected bindings.
use super::{RuleError, book, money, usage_policy};
use bss_pricing_sdk::{
    Digest,
    acceptance::{AcceptedTrial, CommercialReason as R, Market, NewSaleQuery, Term},
    digest::{billing_terms_digest, money_digest, policy_digest, template_digest, terms_digest},
    numeric,
    read::{AcceptedBinding, BindingSelection, ChargeKind, PriceModel, ResolvedBindings},
    terms::{BillingAnchor, BillingCycle, BillingTerms, RatingWindow, Rounding, TermsSource},
};
use std::collections::{BTreeMap, BTreeSet};
use time::{Date, Month, Time, UtcOffset};

/// Verified live facts, constructed inside Pricing, never accepted from an SDK caller.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each verified fact is an independent seam input"
)]
pub struct SaleObservation {
    pub revision_is_current: bool,
    pub revision_available: bool,
    pub sku_active: bool,
    pub sku_sellable: bool,
    pub covered: bool,
    /// The revision's book sells on the acceptance day and on the sale's start day (D-524).
    pub book_valid: bool,
}
/// Validate live new-sale eligibility; provider errors never become these booleans.
/// # Errors
/// `NotSellable` for ineligible revision, book or SKU facts, `ResolutionChanged` for coverage loss.
pub fn validate_new_sale_observation(o: &SaleObservation) -> Result<(), RuleError> {
    validate_revision_on_sale(o.revision_is_current, o.revision_available)?;
    if !o.book_valid || !o.sku_active || !o.sku_sellable {
        return Err(R::NotSellable.into());
    }
    if !o.covered {
        return Err(R::ResolutionChanged.into());
    }
    Ok(())
}
/// The revision half of [`validate_new_sale_observation`]: the revision is the plan's current
/// one and available on the sale's start day. A purchase assessment judges it on its own, before
/// any SKU is observed (D-568).
/// # Errors
/// `NotSellable` when either fact does not hold.
pub fn validate_revision_on_sale(
    revision_is_current: bool,
    revision_available: bool,
) -> Result<(), RuleError> {
    if revision_is_current && revision_available {
        Ok(())
    } else {
        Err(R::NotSellable.into())
    }
}
/// Validate shape, integrity and per-entry compatibility without choosing or rewriting terms.
/// `bindings` must contain one selected cell for every revision item; Task 5's live resolver
/// establishes that item universe and independently compares the caller's resolution digest.
/// # Errors
/// Stable typed commercial reasons identify the first violated invariant.
pub fn validate_commercial_terms(
    q: &NewSaleQuery,
    bindings: &[AcceptedBinding],
) -> Result<(), RuleError> {
    if bss_pricing_sdk::numeric::validate_positive_quantity(q.quantity).is_err() {
        return Err(R::InvalidQuantity.into());
    }
    if matches!(q.term, Term::FixedPeriods { count: 0 }) {
        return Err(R::InvalidTermCount.into());
    }
    if q.order_version == 0
        || q.hold_policy_version == 0
        || [
            q.order_id,
            q.line_id,
            q.plan_id,
            q.plan_revision_id,
            q.tenant_axes.seller_tenant_id,
            q.tenant_axes.payer_tenant_id,
            q.tenant_axes.resource_tenant_id,
        ]
        .iter()
        .any(uuid::Uuid::is_nil)
    {
        return Err(R::UnsupportedTerms.into());
    }
    validate_billing_terms(q)?;
    validate_selections(q, bindings)?;
    validate_market(&q.market)?;
    for b in bindings {
        validate_binding(q, b)?;
    }
    Ok(())
}
/// Validate an issued receipt as stored: its frozen query and bindings as
/// [`validate_commercial_terms`] does, then its terms digest recomputed from that content. Each
/// price is checked at its own stored currency spec, never the current currency table's, so a
/// receipt replays whatever the table says later; a stored field edited without its digest is
/// refused. The frozen `trial` is there exactly when the buyer took one (D-570).
///
/// The receipt was checked when it was issued, so any refusal here means the stored row is
/// corrupt. Fulfilment answers it as a corrupt row (a logged 500), never as a client error.
/// # Errors
/// The first refusal of [`validate_commercial_terms`], then `ACCEPTANCE_MISMATCH` when the trial and
/// the query's choice of one disagree, or when the stored content no longer hashes to
/// `issued_terms_digest`.
pub fn validate_stored_terms(
    q: &NewSaleQuery,
    bindings: &[AcceptedBinding],
    trial: Option<AcceptedTrial>,
    issued_terms_digest: &Digest,
) -> Result<(), RuleError> {
    validate_commercial_terms(q, bindings)?;
    if q.trial != trial.is_some() || terms_digest(q, bindings, trial) != *issued_terms_digest {
        return Err(R::AcceptanceMismatch.into());
    }
    Ok(())
}
fn validate_billing_terms(q: &NewSaleQuery) -> Result<(), RuleError> {
    let t = &q.billing_terms;
    if t.schema_version != 1
        || matches!(t.source, TermsSource::SellerPolicy { id, version } if id.is_nil() || version == 0)
    {
        return Err(R::UnsupportedTerms.into());
    }
    let at = t.anchor_at.to_offset(UtcOffset::UTC);
    if t.anchor == BillingAnchor::Calendar
        && (at.time() != Time::MIDNIGHT
            || at.day() != 1
            || (t.cycle == BillingCycle::Year && at.month() != Month::January))
    {
        return Err(R::UnalignedBillingAnchor.into());
    }
    if billing_terms_digest(t) != t.digest {
        return Err(R::BillingTermsDigestMismatch.into());
    }
    Ok(())
}
fn validate_selections(q: &NewSaleQuery, bindings: &[AcceptedBinding]) -> Result<(), RuleError> {
    let mut selected = BTreeSet::new();
    if bindings.is_empty()
        || q.selections.len() != bindings.len()
        || q.selections
            .iter()
            .any(|s| s.item_id.is_nil() || !selected.insert(s.item_id))
    {
        return Err(R::IncompleteSelection.into());
    }
    let mut bound = BTreeSet::new();
    for b in bindings {
        if !bound.insert(b.item_id) || !selected.contains(&b.item_id) {
            return Err(R::IncompleteSelection.into());
        }
        let selection = q
            .selections
            .iter()
            .find(|s| s.item_id == b.item_id)
            .ok_or_else(|| RuleError::from(R::IncompleteSelection))?;
        if selection.dimension_value != b.dimension_value {
            return Err(R::DimensionMismatch.into());
        }
    }
    Ok(())
}
/// The market's own shape: a currency code and, when given, a non-blank region.
///
/// The shape only, never the current currency table: every binding's price currency must equal
/// the market's ([`validate_binding_market`]), and each price took its currency from a book the
/// table knew when the price was written. An issued quote then replays whatever the table says
/// later.
/// # Errors
/// `CurrencyMismatch` for a currency that is no code, `MarketMismatch` for a blank region.
pub fn validate_market(market: &Market) -> Result<(), RuleError> {
    if !book::currency_code(&market.currency) {
        return Err(R::CurrencyMismatch.into());
    }
    if market.region.as_ref().is_some_and(|r| r.trim().is_empty()) {
        return Err(R::MarketMismatch.into());
    }
    Ok(())
}
/// `market-consistency` of a purchase assessment (D-568): the market's own shape
/// ([`validate_market`]), then the revision book's currency. Every price of a book is in the
/// book's currency, so a market in another currency matches no binding, as a sale refuses it per
/// binding ([`validate_binding_market`]). The region is judged per slot, not here.
/// # Errors
/// The refusal of [`validate_market`], else `CurrencyMismatch` when `book_currency` is not the
/// market's currency.
pub fn validate_book_market(book_currency: &str, market: &Market) -> Result<(), RuleError> {
    validate_market(market)?;
    if book_currency != market.currency {
        return Err(R::CurrencyMismatch.into());
    }
    Ok(())
}
/// Where one selected price stands for a new sale, before its window is judged.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceStanding {
    /// The price has a temporary end (`temporary_until`): no sale takes it.
    Temporary,
    /// The price was closed by an explicit `end`, or is not approved.
    Closed,
    /// An approved price, neither temporary nor closed explicitly.
    Open,
}
/// The stored facts of one selected price that a new sale judges (D-524): where it stands and
/// its half-open effective window.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceOnSale {
    /// Where the price stands, whatever its window.
    pub standing: PriceStanding,
    /// First day the price is in force.
    pub effective_from: Date,
    /// First day the price is no longer in force, when it ends.
    pub effective_to: Option<Date>,
}
/// Whether a selected price sells on each of `days`, as a new sale judges it on the acceptance
/// day and the activation day: `check` at commit, a purchase assessment on today and its judged
/// day (D-568).
/// # Errors
/// `UnsupportedTerms` for a temporary price; `PriceClosed` for a price closed explicitly, not
/// approved, or not in force on one of `days`.
pub fn validate_price_on_sale(p: &PriceOnSale, days: &[Date]) -> Result<(), RuleError> {
    match p.standing {
        PriceStanding::Temporary => return Err(R::UnsupportedTerms.into()),
        PriceStanding::Closed => return Err(R::PriceClosed.into()),
        PriceStanding::Open => {}
    }
    if days
        .iter()
        .any(|d| *d < p.effective_from || p.effective_to.is_some_and(|end| *d >= end))
    {
        return Err(R::PriceClosed.into());
    }
    Ok(())
}
/// The per-slot selection rules a sale and a purchase assessment share, over one line's
/// selections of one resolved revision.
#[toolkit_macros::domain_model]
pub struct SlotRules<'a> {
    resolved: &'a ResolvedBindings,
    /// The items of the resolved revision.
    items: BTreeSet<uuid::Uuid>,
    /// How many of the line's selections name each item.
    named: BTreeMap<uuid::Uuid, usize>,
}
impl<'a> SlotRules<'a> {
    #[must_use]
    pub fn new(resolved: &'a ResolvedBindings, selections: &[BindingSelection]) -> Self {
        let mut named: BTreeMap<uuid::Uuid, usize> = BTreeMap::new();
        for s in selections {
            *named.entry(s.item_id).or_default() += 1;
        }
        Self {
            resolved,
            items: resolved.cells.iter().map(|c| c.selection.item_id).collect(),
            named,
        }
    }
    /// The binding of one slot: `IncompleteSelection` for an item the revision does not hold or
    /// the selections name more than once, `ResolutionChanged` for a cell that does not exist or
    /// is not covered.
    /// # Errors
    /// The slot's commercial reason, as above.
    pub fn binding(&self, s: &BindingSelection) -> Result<AcceptedBinding, R> {
        if !self.items.contains(&s.item_id) || self.named.get(&s.item_id).copied().unwrap_or(0) > 1
        {
            return Err(R::IncompleteSelection);
        }
        self.resolved
            .cells
            .iter()
            .find(|c| c.selection == *s)
            .and_then(|c| c.binding.clone())
            .ok_or(R::ResolutionChanged)
    }
    /// The revision's items no selection names, in item order: each makes the selection
    /// incomplete.
    pub fn unselected(&self) -> impl Iterator<Item = uuid::Uuid> + '_ {
        self.items
            .iter()
            .copied()
            .filter(|item| !self.named.contains_key(item))
    }
}
/// One selected binding against the market: its price's currency, its own dimension cell, and
/// the market's region when the binding is a `region` cell.
/// # Errors
/// `CurrencyMismatch`, `DimensionMismatch` or `MarketMismatch`, the first that applies.
pub fn validate_binding_market(market: &Market, b: &AcceptedBinding) -> Result<(), RuleError> {
    if b.price.currency.code() != market.currency {
        return Err(R::CurrencyMismatch.into());
    }
    if b.dimension_key
        .as_ref()
        .is_some_and(|v| v.trim().is_empty())
        || b.dimension_value
            .as_ref()
            .is_some_and(|v| v.trim().is_empty())
        || matches!((&b.dimension_key, &b.dimension_value), (None, Some(_)))
        || (b.via_default && b.dimension_value.is_none())
    {
        return Err(R::DimensionMismatch.into());
    }
    if b.dimension_key.as_deref() == Some("region") && b.dimension_value != market.region {
        return Err(R::MarketMismatch.into());
    }
    Ok(())
}
fn validate_binding(q: &NewSaleQuery, b: &AcceptedBinding) -> Result<(), RuleError> {
    validate_catalog_binding(&q.market, b, Some(&q.billing_terms))
}

/// Assessment has no billing terms. Keep admission's rule order while checking
/// every catalog fact even when the buyer has yet to choose a cycle and anchor.
/// # Errors
/// Returns the first invalid binding fact in admission order.
pub fn validate_catalog_binding(
    market: &Market,
    b: &AcceptedBinding,
    sale: Option<&BillingTerms>,
) -> Result<(), RuleError> {
    if b.price_book_entry_id.is_nil() || b.price_book_entry_id != b.price.price_book_entry_id {
        return Err(R::BindingEntryMismatch.into());
    }
    validate_binding_market(market, b)?;
    validate_model_and_policy(sale, b)?;
    validate_money(b)?;
    validate_invoice(b)?;
    Ok(())
}
fn validate_model_and_policy(
    sale: Option<&BillingTerms>,
    b: &AcceptedBinding,
) -> Result<(), RuleError> {
    let scalar = matches!(
        b.price.model,
        PriceModel::Flat { .. } | PriceModel::PerUnit { .. }
    );
    match b.kind {
        ChargeKind::Recurring | ChargeKind::OneTime => {
            if !scalar {
                return Err(R::UnsupportedModel.into());
            }
            if b.usage_rating_policy.is_some() {
                return Err(R::UnsupportedTerms.into());
            }
            if b.kind == ChargeKind::Recurring {
                if sale.is_some_and(|q| b.recurring_period.as_ref() != Some(&q.cycle)) {
                    return Err(R::BillingCycleMismatch.into());
                }
            } else if b.recurring_period.is_some() {
                return Err(R::UnsupportedTerms.into());
            }
        }
        ChargeKind::Usage => {
            if !matches!(
                b.price.model,
                PriceModel::PerUnit { .. }
                    | PriceModel::Volume { .. }
                    | PriceModel::Graduated { .. }
                    | PriceModel::Package { .. }
            ) {
                return Err(R::UnsupportedModel.into());
            }
            if b.recurring_period.is_some() {
                return Err(R::UnsupportedTerms.into());
            }
            let p = b
                .usage_rating_policy
                .as_ref()
                .ok_or_else(|| RuleError::from(R::MissingRatingPolicy))?;
            usage_policy::validate_policy_shape(&p.content)
                .map_err(|_| RuleError::from(R::MeterPolicyMismatch))?;
            if p.policy_id.is_nil()
                || p.version == 0
                || policy_digest(&p.content) != p.digest
                || b.unit.as_deref().is_none_or(|unit| unit.trim().is_empty())
            {
                return Err(R::MeterPolicyMismatch.into());
            }
            let Some(q) = sale else { return Ok(()) };
            let hourly = matches!(p.content.rating_window, RatingWindow::CalendarHour { .. });
            let at = q.anchor_at.to_offset(UtcOffset::UTC);
            if hourly
                && q.anchor == BillingAnchor::SubscriptionStart
                && (at.minute() != 0 || at.second() != 0 || at.nanosecond() != 0)
            {
                return Err(R::UnalignedBillingAnchor.into());
            }
        }
    }
    Ok(())
}
/// The price's money at its own stored currency spec. The spec itself is valid by type: a stored
/// receipt whose currency or scale `CurrencySpec` refuses does not decode. Every value must
/// satisfy the pricing profile, the minimum fee must be a multiple of the increment of that
/// scale, and the money digest must match the content, scale included.
fn validate_money(b: &AcceptedBinding) -> Result<(), RuleError> {
    match &b.price.model {
        PriceModel::Flat { amount }
        | PriceModel::PerUnit {
            unit_amount: amount,
        } => {
            if numeric::validate_rate(*amount).is_err() {
                return Err(R::InvalidMoney.into());
            }
        }
        PriceModel::Package {
            package_size,
            package_price,
        } => {
            if numeric::validate_positive_quantity(*package_size).is_err()
                || numeric::validate_rate(*package_price).is_err()
            {
                return Err(R::InvalidMoney.into());
            }
        }
        PriceModel::Volume { tiers } | PriceModel::Graduated { tiers } => {
            let tiers: Vec<_> = tiers
                .iter()
                .map(|t| money::Tier {
                    up_to: t.up_to,
                    rate: t.rate,
                })
                .collect();
            if !money::validate_tiers(&tiers).is_empty() {
                return Err(R::InvalidTiers.into());
            }
        }
    }
    if b.price
        .minimum_fee
        .is_some_and(|fee| numeric::validate_minimum_fee(fee, &b.price.currency).is_err())
    {
        return Err(R::InvalidMoney.into());
    }
    if money_digest(&b.price) != b.price.money_digest {
        return Err(R::MoneyDigestMismatch.into());
    }
    Ok(())
}
fn validate_invoice(b: &AcceptedBinding) -> Result<(), RuleError> {
    if b.sku_id.is_nil()
        || b.price.price_id.is_nil()
        || b.sku_version <= 0
        || [
            &b.sku_code,
            &b.sku_name,
            &b.invoice.template,
            &b.invoice.gl_code,
            &b.invoice.tax_category,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        || (matches!(b.price.model, PriceModel::PerUnit { .. })
            && b.unit.as_ref().is_none_or(|u| u.trim().is_empty()))
    {
        return Err(R::IncompleteCommercialInputs.into());
    }
    // The line rounds half even at the price's own stored scale; the invoice has no scale of its
    // own to disagree with it.
    if b.invoice.rounding != Rounding::HalfEven {
        return Err(R::UnsupportedTerms.into());
    }
    if template_digest(&b.invoice.template) != b.invoice.template_digest {
        return Err(R::TemplateDigestMismatch.into());
    }
    Ok(())
}

/// Server-time expiry is half-open and independent of requested activation time.
/// # Errors
/// `HOLD_EXPIRED` at and after the persisted acceptance deadline.
pub fn validate_hold_time(
    now: time::OffsetDateTime,
    hold_until: time::OffsetDateTime,
) -> Result<(), RuleError> {
    if now >= hold_until {
        return Err(R::HoldExpired.into());
    }
    Ok(())
}
/// A first hold may choose any instant inside the accepted activation window.
/// # Errors
/// `ACTIVATION_OUTSIDE_ACCEPTED_WINDOW` before start or at/after the deadline.
pub fn validate_activation_window(
    start_at: time::OffsetDateTime,
    activation_at: time::OffsetDateTime,
    hold_until: time::OffsetDateTime,
) -> Result<(), RuleError> {
    if activation_at < start_at || activation_at >= hold_until {
        return Err(R::ActivationOutsideAcceptedWindow.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    fn open(from: Date, to: Option<Date>) -> PriceOnSale {
        PriceOnSale {
            standing: PriceStanding::Open,
            effective_from: from,
            effective_to: to,
        }
    }

    fn reason(result: Result<(), RuleError>) -> Option<R> {
        result.err().and_then(|e| e.reason)
    }

    /// A price sells only when it is open and in force on every asked day; its end day is the
    /// first day it no longer sells.
    #[test]
    fn a_price_sells_only_when_open_and_in_force_on_every_day() {
        let (today, later) = (date!(2026 - 10 - 01), date!(2026 - 10 - 05));
        assert!(validate_price_on_sale(&open(today, None), &[today, later]).is_ok());
        assert!(
            validate_price_on_sale(&open(today, Some(date!(2026 - 10 - 06))), &[today, later])
                .is_ok()
        );
        assert_eq!(
            reason(validate_price_on_sale(
                &open(today, Some(later)),
                &[today, later]
            )),
            Some(R::PriceClosed),
            "ends on the later day"
        );
        assert_eq!(
            reason(validate_price_on_sale(&open(later, None), &[today, later])),
            Some(R::PriceClosed),
            "starts after today"
        );
        let mut temporary = open(today, None);
        temporary.standing = PriceStanding::Temporary;
        assert_eq!(
            reason(validate_price_on_sale(&temporary, &[today])),
            Some(R::UnsupportedTerms)
        );
        let mut closed = open(today, None);
        closed.standing = PriceStanding::Closed;
        assert_eq!(
            reason(validate_price_on_sale(&closed, &[today])),
            Some(R::PriceClosed)
        );
    }

    /// The book's market rule: the market's own shape first, then the book's currency.
    #[test]
    fn a_book_market_needs_a_well_formed_market_in_the_book_currency() {
        let market = |currency: &str, region: Option<&str>| Market {
            currency: currency.to_owned(),
            region: region.map(str::to_owned),
        };
        assert!(validate_book_market("EUR", &market("EUR", Some("eu"))).is_ok());
        assert!(validate_book_market("EUR", &market("EUR", None)).is_ok());
        assert_eq!(
            reason(validate_book_market("EUR", &market("USD", None))),
            Some(R::CurrencyMismatch)
        );
        assert_eq!(
            reason(validate_book_market("EUR", &market("EUR", Some(" ")))),
            Some(R::MarketMismatch)
        );
        assert_eq!(
            reason(validate_book_market("EUR", &market("eur", None))),
            Some(R::CurrencyMismatch)
        );
    }
}
