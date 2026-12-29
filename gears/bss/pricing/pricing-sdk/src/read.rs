//! Typed pricing read contracts.

use uuid::Uuid;

use rust_decimal::Decimal;

use time::Date;

use crate::{
    Digest,
    meter_semantics::MeterRef,
    terms::{BillingCycle, InvoiceInputs, UsageRatingPolicy},
};

use toolkit_security::SecurityContext;

use toolkit_canonical_errors::CanonicalError;

/// `CatalogRef` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRef {
    /// Tenant id.
    pub tenant_id: Uuid,
}

/// `Tier` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier {
    /// Exclusive upper bound; the last band has no bound.
    pub up_to: Option<Decimal>,
    /// Rate.
    pub rate: Decimal,
}

/// `PriceModel` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriceModel {
    /// One flat amount.
    Flat {
        /// Exact amount in the price currency.
        amount: Decimal,
    },
    /// Rate per dated SKU unit, supplied on the binding.
    PerUnit {
        /// Exact amount per unit.
        unit_amount: Decimal,
    },
    /// The selected volume band applies to the entire quantity.
    Volume {
        /// Ordered half-open bands ending in one open band.
        tiers: Vec<Tier>,
    },
    /// Each band prices its own portion of the quantity.
    Graduated {
        /// Ordered half-open bands ending in one open band.
        tiers: Vec<Tier>,
    },
    /// Each started package of the quantity is charged whole.
    Package {
        /// Positive quantity in one package.
        package_size: Decimal,
        /// Exact amount for a package.
        package_price: Decimal,
    },
}

/// Where a price read by id stands (D-520). A cancelled price was cancelled before it started: it
/// was never in force, so no resolve, pin or binding returns it, and only the price read by id
/// serves it. More states may be added: a consumer's match keeps a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PriceState {
    /// Approved, whatever its window: open, closed or followed by a later price.
    Approved,
    /// Cancelled through its book's prices unit before it started (D-520).
    Cancelled,
}

/// `ImmutablePrice` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImmutablePrice {
    /// Price id.
    pub price_id: Uuid,

    /// Price book entry id.
    pub price_book_entry_id: Uuid,

    /// Financial-content SHA-256, excluding identity and mutable closing metadata.
    pub money_digest: Digest,

    /// The price's currency and scale as stored with the price: the book's currency at the scale
    /// the currency table gave it when the price was written. Never the current table's.
    pub currency: bss_money::CurrencySpec,

    /// Model.
    pub model: PriceModel,

    /// Minimum fee.
    pub minimum_fee: Option<Decimal>,

    /// Effective from.
    pub effective_from: Date,

    /// Observed own end of the binding, excluded from the money digest.
    pub ends_on: Option<Date>, // Eligibility observation, excluded from money_digest.

    /// Stored state: `Approved`, or `Cancelled` for a price cancelled before it started (D-520).
    /// A binding's price is always `Approved`. Excluded from both digests.
    pub state: PriceState,
}

/// `ChargeKind` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChargeKind {
    Recurring,
    Usage,
    OneTime,
}

/// `AcceptedBinding` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedBinding {
    /// Item id.
    pub item_id: Uuid,

    /// Price book entry id.
    pub price_book_entry_id: Uuid,

    /// Dimension key.
    pub dimension_key: Option<String>,

    /// `Dimension` value.
    pub dimension_value: Option<String>,

    /// Sku id.
    pub sku_id: Uuid,

    /// Sku version.
    pub sku_version: i64,

    /// Sku code.
    pub sku_code: String,

    /// Sku name.
    pub sku_name: String,

    /// Unit.
    pub unit: Option<String>, // Dated SKU unit.

    /// Dated SKU usage type. `None` for a non-usage binding. A projection, not policy storage.
    pub meter: Option<MeterRef>,

    /// Price.
    pub price: ImmutablePrice,

    /// Kind.
    pub kind: ChargeKind,

    /// Recurring period.
    pub recurring_period: Option<BillingCycle>,

    /// The requested value was covered by the default chain.
    pub via_default: bool,

    /// Usage rating policy.
    pub usage_rating_policy: Option<UsageRatingPolicy>,

    /// Invoice.
    pub invoice: InvoiceInputs,
}

/// `BindingSelection` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingSelection {
    /// Item id.
    pub item_id: Uuid,
    /// `Dimension` value.
    pub dimension_value: Option<String>,
}

/// `PricePin` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PricePin {
    /// Item id.
    pub item_id: Uuid,
    /// `Dimension` value.
    pub dimension_value: Option<String>,
    /// Price id.
    pub price_id: Uuid,
}

/// `ResolveQuery` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveQuery {
    /// Catalog.
    pub catalog: CatalogRef,

    /// Revision id.
    pub revision_id: Uuid,

    /// Date.
    pub date: Date,

    /// Item id.
    pub item_id: Option<Uuid>,

    /// Pins.
    pub pins: Vec<PricePin>,
}

/// `ResolvedCell` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCell {
    /// Selection.
    pub selection: BindingSelection,

    /// Binding.
    pub binding: Option<AcceptedBinding>, // None means uncovered, never free.
}

/// The unit a trial's length is counted in (D-570).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialUnit {
    /// Days.
    Day,
    /// Hours.
    Hour,
}

/// The free trial a plan revision offers (D-570): its length, and nothing else.
///
/// Pricing states the unit and the count. The consumer that runs the subscription places the
/// trial on the clock. A sale has the trial only when its buyer takes it
/// ([`crate::acceptance::NewSaleQuery::trial`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrialOffer {
    /// The unit of `count`.
    pub unit: TrialUnit,
    /// The length: 1 to 365 days, or 1 to 72 hours.
    pub count: u32,
}

/// `ResolvedBindings` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBindings {
    /// Plan id.
    pub plan_id: Uuid,

    /// Revision id.
    pub revision_id: Uuid,

    /// Cells.
    pub cells: Vec<ResolvedCell>,

    /// The free trial the revision offers; `None` when it offers none (D-570). It is outside
    /// [`crate::digest::selected_bindings_digest`]: a published revision's trial never changes.
    pub trial: Option<TrialOffer>,
}

/// `RevisionRef` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionRef {
    /// Plan id.
    pub plan_id: Uuid,
    /// Revision id.
    pub revision_id: Uuid,
    /// Revision no.
    pub revision_no: i32,
}

/// `PriceQuery` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceQuery {
    /// Catalog.
    pub catalog: CatalogRef,
    /// Price id.
    pub price_id: Uuid,
}

/// `PlanQuery` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanQuery {
    /// Catalog.
    pub catalog: CatalogRef,
    /// Plan id.
    pub plan_id: Uuid,
}

/// `PublishedPlansQuery` value in the versioned pricing read contract: one page of the plans a
/// catalog sells today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedPlansQuery {
    /// Catalog.
    pub catalog: CatalogRef,
    /// The page size; `None` takes the list's default, and a larger value is clamped to its cap.
    pub limit: Option<u64>,
    /// The `next_cursor` of the previous page; `None` reads the first page.
    pub cursor: Option<String>,
}

/// `PublishedPlan` value in the versioned pricing read contract: a plan that sells today and the
/// published revision in effect today, the one a line names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedPlan {
    /// Plan id.
    pub plan_id: Uuid,
    /// The plan's code.
    pub code: String,
    /// The plan's display name.
    pub name: String,
    /// The published revision in effect today.
    pub revision: RevisionRef,
    /// The ISO 4217 code of the book that revision prices on (D-542): every price it sells is in
    /// this currency. Not the book of a draft, pending or scheduled revision still to come.
    pub currency: String,
    /// The free trial that revision offers; `None` when it offers none (D-570).
    pub trial: Option<TrialOffer>,
}

/// `PublishedPlanPage` value in the versioned pricing read contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedPlanPage {
    /// The page's plans, in the list's default order (by code).
    pub items: Vec<PublishedPlan>,
    /// The cursor of the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// The most distinct plan ids one [`PricingReadV1::plan_labels`] call may name; a longer list is
/// refused with `invalid_argument` `PLAN_IDS_TOO_MANY` on `plan_ids`. A repeated id counts once.
pub const PLAN_LABELS_MAX: usize = 200;

/// `PlanLabelsQuery` value in the versioned pricing read contract: the labels of named plans of
/// one catalog, whatever their state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLabelsQuery {
    /// The catalog the plans belong to.
    pub catalog: CatalogRef,
    /// The plans, at most [`PLAN_LABELS_MAX`] distinct ids; a repeated id names one plan.
    pub plan_ids: Vec<Uuid>,
}

/// `PlanLabel` value in the versioned pricing read contract: what a consumer that stores a plan
/// id shows for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLabel {
    /// Plan id.
    pub plan_id: Uuid,
    /// The plan's code.
    pub code: String,
    /// The plan's display name.
    pub name: String,
    /// Whether the plan sells today: the rule of [`PricingReadV1::published_plans`] and
    /// `GET /plans?selling=true`.
    pub selling: bool,
}

/// `PlanLabels` value in the versioned pricing read contract: one label per named plan the
/// catalog holds; a plan it does not hold is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLabels {
    /// The labels, in no particular order.
    pub items: Vec<PlanLabel>,
}

/// Authorized read capability. Every method is a `SafeRead` with no idempotency key.
#[async_trait::async_trait]
pub trait PricingReadV1: Send + Sync {
    /// Resolve the revision's full dimension matrix on a date.
    /// # Errors
    /// Authorization, invalid pins, unavailable dependencies, or incomplete commercial inputs.
    async fn resolve(
        &self,
        ctx: &SecurityContext,
        query: ResolveQuery,
    ) -> Result<ResolvedBindings, CanonicalError>;
    /// Read approved immutable money, including closed historical prices, and a cancelled price
    /// with its money as approved and `state` `Cancelled` (D-520).
    /// # Errors
    /// Authorization or a tenant-scoped missing price, or one that is neither approved nor
    /// cancelled.
    async fn price(
        &self,
        ctx: &SecurityContext,
        query: PriceQuery,
    ) -> Result<ImmutablePrice, CanonicalError>;
    /// Promote due scheduled revisions and return the published revision in effect.
    /// # Errors
    /// Authorization, missing plan/published revision, or unavailable storage.
    async fn current_revision(
        &self,
        ctx: &SecurityContext,
        query: PlanQuery,
    ) -> Result<RevisionRef, CanonicalError>;
    /// One page of the catalog's plans that sell today, each with the published revision in
    /// effect today: the plans `GET /plans?selling=true` lists, under the same `plan:read`
    /// authorization as [`Self::current_revision`]. It reads only; a due scheduled revision is
    /// reported as in effect before its switch is persisted, as the REST list reports it.
    ///
    /// The default answers `UNIMPLEMENTED`, so an implementation written before this method
    /// keeps compiling and tells its caller it has no list.
    /// # Errors
    /// Authorization, a cursor the list refuses, or unavailable storage.
    async fn published_plans(
        &self,
        ctx: &SecurityContext,
        query: PublishedPlansQuery,
    ) -> Result<PublishedPlanPage, CanonicalError> {
        let _ = (ctx, query);
        Err(PlanResource::unimplemented(
            "this PricingReadV1 implementation has no published plan list",
        )
        .create())
    }
    /// The code, name and selling state of the named plans of `query.catalog`, whatever their
    /// state. A plan is absent from the answer when the catalog does not hold it, or when it is
    /// outside the caller's `plan:read` scope; absence is not an error. It reads only, under the
    /// same `plan:read` authorization in the catalog tenant as [`Self::published_plans`].
    ///
    /// The default answers `UNIMPLEMENTED`, so an implementation written before this method
    /// keeps compiling and tells its caller it has no labels.
    /// # Errors
    /// `unauthenticated` without an authenticated subject; `invalid_argument` `PLAN_IDS_TOO_MANY`
    /// above [`PLAN_LABELS_MAX`] distinct ids, judged before authorization; `permission_denied`
    /// without `plan:read` in the catalog tenant; `aborted` `CONTENDED` when the read keeps
    /// meeting contention; `internal` on a storage failure; `unimplemented` from an
    /// implementation without it.
    async fn plan_labels(
        &self,
        ctx: &SecurityContext,
        query: PlanLabelsQuery,
    ) -> Result<PlanLabels, CanonicalError> {
        let _ = (ctx, query);
        Err(
            PlanResource::unimplemented("this PricingReadV1 implementation has no plan labels")
                .create(),
        )
    }
}

#[toolkit_canonical_errors::resource_error(gts_id!("cf.bss.pricing.plan.v1~"))]
struct PlanResource;
/// A priced cell cannot be projected into a complete commercial binding.
#[derive(Debug, thiserror::Error)]
#[error("incomplete commercial inputs: {field}")]
pub struct IncompleteCommercialInputs {
    /// The absent or unsupported input.
    pub field: &'static str,
}
impl From<IncompleteCommercialInputs> for CanonicalError {
    fn from(value: IncompleteCommercialInputs) -> Self {
        PlanResource::failed_precondition()
            .with_precondition_violation(
                value.field,
                format!("incomplete commercial inputs: {}", value.field),
                "INCOMPLETE_COMMERCIAL_INPUTS",
            )
            .create()
    }
}

/// Explicit IR preserves the established V1 name and classifies all methods as safe reads.
#[must_use]
pub fn pricing_read_v1_ir() -> toolkit_contract::ir::contract::ContractIr {
    crate::acceptance::commercial_ir(
        "PricingReadV1",
        &[
            ("resolve", "ResolveQuery", "ResolvedBindings", false),
            ("price", "PriceQuery", "ImmutablePrice", false),
            ("current_revision", "PlanQuery", "RevisionRef", false),
            (
                "published_plans",
                "PublishedPlansQuery",
                "PublishedPlanPage",
                false,
            ),
            ("plan_labels", "PlanLabelsQuery", "PlanLabels", false),
        ],
    )
}
