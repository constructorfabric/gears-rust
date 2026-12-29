//! Pricing's non-binding purchase assessment and the seller hold-policy read (D-568, D-569).
use crate::{
    Digest,
    acceptance::{CommercialReason, Market, TenantAxes, Term},
    read::{AcceptedBinding, BindingSelection},
    terms::BillingTerms,
};
use rust_decimal::Decimal;
use uuid::Uuid;

/// One basket line to assess. `line_key` only correlates results; it is no order identity, but
/// it must be unique within the basket.
///
/// An assessment judges the line's revision, selections, market and dates, and the trial of a line
/// that takes one (D-570). It does not judge `quantity`, `term` or `billing_terms`: they are carried
/// so a caller can state the whole line, and only acceptance (`SellabilityV1::check`) judges them.
/// A line with a zero quantity can pass every predicate (D-568).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssessmentLineQuery {
    /// Caller-chosen correlation key, echoed on every result of this line. Unique within the
    /// basket: a repeated key is refused with `invalid_argument` `ASSESSMENT_LINE_KEY_REPEATED`
    /// on `lines`. At most [`ASSESSMENT_TEXT_MAX`] characters.
    pub line_key: String,
    /// Plan the line buys.
    pub plan_id: Uuid,
    /// Plan revision the line buys.
    pub plan_revision_id: Uuid,
    /// Exactly one requested cell per item, as `NewSaleQuery::selections`; at most
    /// [`ASSESSMENT_SELECTIONS_MAX`]. Each dimension value is bounded by [`ASSESSMENT_TEXT_MAX`].
    pub selections: Vec<BindingSelection>,
    /// Requested quantity. Not judged by an assessment.
    pub quantity: Decimal,
    /// Market the buyer would accept.
    pub market: Market,
    /// Proposed activation; absent on Preview without dates. The date the catalog is judged on
    /// is `start_at`'s UTC date, else today.
    pub start_at: Option<time::OffsetDateTime>,
    /// Requested term, when the caller already knows it. Not judged by an assessment.
    pub term: Option<Term>,
    /// Requested invoice terms, when the caller already knows them. Not judged by an assessment.
    pub billing_terms: Option<BillingTerms>,
    /// The buyer takes the free trial the revision offers, as `NewSaleQuery::trial` (D-570).
    /// `true` is judged by [`AssessmentPredicate::TrialOffered`]. `false` has no such result,
    /// whether or not the revision offers a trial.
    pub trial: bool,
}

/// The most lines one [`PricingAssessmentV1::assess`] call may name; a longer basket is refused
/// with `invalid_argument` `ASSESSMENT_LINES_TOO_MANY` on `lines`, before any authorization or read.
/// Each line fans out to the decision point, Products and price lookups, so the bound keeps one
/// call's cost known. It matches the Orders line cap, so any order Orders accepts can be assessed
/// whole.
pub const ASSESSMENT_LINES_MAX: usize = 200;

/// The most selections one [`AssessmentLineQuery`] may name; a line with more is refused with
/// `invalid_argument` `ASSESSMENT_SELECTIONS_TOO_MANY` on `lines`, before any authorization or
/// read. A complete selection names each item of the revision once, and a revision holds at most
/// this many items, so no line `check` could accept is refused.
pub const ASSESSMENT_SELECTIONS_MAX: usize = 200;

/// Maximum Unicode scalar values per correlation key, region or selected dimension.
pub const ASSESSMENT_TEXT_MAX: usize = 256;

/// A basket to assess, for one seller catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasketAssessmentQuery {
    /// Independently authorized tenant axes.
    pub tenant_axes: TenantAxes,
    /// Correlates the answer; no command, idempotency key or receipt is derived from it.
    pub assessment_id: Uuid,
    /// Lines to assess, at most [`ASSESSMENT_LINES_MAX`], each with its own `line_key`.
    pub lines: Vec<AssessmentLineQuery>,
}

/// The Pricing predicates an assessment answers. More may be judged later, so a consumer keeps a
/// fallback arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AssessmentPredicate {
    /// The revision exists for the plan, is published and in effect on the judged date.
    RevisionAvailable,
    /// The revision's book sells both today and on the judged date, as `SellabilityV1::check`
    /// asks of a sale on the acceptance day and the activation day (D-524), and every selected
    /// SKU is published, sellable and not retiring. The book is judged first: a book that does
    /// not sell fails `NotSellable` whatever Products answers. When the resolved SKUs pass but a
    /// requested slot did not resolve to a binding, its SKU was never observed, so the predicate
    /// is `Unevaluable(PrerequisiteNotMet)`, never passed.
    EligibilityRules,
    /// One slot of the line: either a selected (item, dimension) whose requested cell must
    /// resolve to a binding in the line's market and whose price must sell today and on the
    /// judged date, or a revision item the line does not select, which fails
    /// `IncompleteSelection` (its result has `item_id` set and no `dimension_value`). The price
    /// rule is `check`'s: a temporary price fails `UnsupportedTerms`; a price closed, not
    /// approved, or not in force on either day fails `PriceClosed`.
    DimensionMarket,
    /// The line's market is well-formed (a currency code, and a region that is not blank when
    /// given) and its currency is the revision book's currency. Whether a region is one the
    /// revision sells in is judged per slot, by [`Self::DimensionMarket`].
    MarketConsistency,
    /// The revision offers the free trial the line takes; else `TrialNotOffered`, as
    /// `SellabilityV1::check` refuses the sale (D-570). Answered only for a line that takes a
    /// trial ([`AssessmentLineQuery::trial`]).
    TrialOffered,
}

impl AssessmentPredicate {
    /// Wire token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RevisionAvailable => "revision-available",
            Self::EligibilityRules => "eligibility-rules",
            Self::DimensionMarket => "dimension-market",
            Self::MarketConsistency => "market-consistency",
            Self::TrialOffered => "trial-offered",
        }
    }

    /// Parse a wire token.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        Some(match token {
            "revision-available" => Self::RevisionAvailable,
            "eligibility-rules" => Self::EligibilityRules,
            "dimension-market" => Self::DimensionMarket,
            "market-consistency" => Self::MarketConsistency,
            "trial-offered" => Self::TrialOffered,
            _ => return None,
        })
    }
}

/// Tri-state verdict of one predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AssessmentVerdict {
    /// The rule holds.
    Passed,
    /// The rule refused, with the reason `SellabilityV1::check` gives for the same fault. One
    /// fault has no `CommercialReason` of its own: a revision not in effect on the judged day
    /// (scheduled for a later day, or not published) fails `revision-available` with
    /// `NotSellable`, while `check` refuses it with the read's own `REVISION_NOT_YET_AVAILABLE`
    /// or `REVISION_NOT_PUBLISHED`.
    Failed(CommercialReason),
    /// A prerequisite fact was not observed (missing revision, unavailable Products, ...).
    Unevaluable(UnevaluableCause),
}

/// Why a predicate could not be evaluated. More causes may be added, so a consumer keeps a
/// fallback arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnevaluableCause {
    /// A prerequisite predicate of the same line definitely failed, or no binding resolved.
    ///
    /// Never emitted after an outage: a dependency that did not answer is
    /// [`UnevaluableCause::DependencyUnavailable`]. Consumers may treat this cause as
    /// definitive.
    PrerequisiteNotMet,
    /// A dependency the line's read needs (Products, for the SKU versions and the live SKUs) did
    /// not answer: an outage, a timeout, rate limiting or contention. Asking again may answer it.
    /// Meter semantics are not read by an assessment, so they are never this cause.
    DependencyUnavailable,
    /// A dependency refused the line's read definitely: for example Products no longer holds a
    /// SKU the line's bindings name, or the revision's price matrix cannot be resolved for the
    /// line. Acceptance would refuse the line too, so asking again does
    /// not help. An authorization refusal (the caller may not see something) is never this
    /// cause: it fails the whole call. Catalog data that is incomplete for a sale (a SKU version
    /// without the unit, template or billing timing a binding needs) is no dependency's refusal:
    /// it fails the line's slots with `IncompleteCommercialInputs`.
    DependencyRefused,
}

/// One predicate result. `item_id`/`dimension_value` are set only for `DimensionMarket`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssessmentResult {
    /// Line the result belongs to.
    pub line_key: String,
    /// Predicate answered.
    pub predicate: AssessmentPredicate,
    /// Item of the selected slot (`DimensionMarket` only).
    pub item_id: Option<Uuid>,
    /// Requested dimension value of the selected slot (`DimensionMarket` only).
    pub dimension_value: Option<String>,
    /// Outcome.
    pub verdict: AssessmentVerdict,
}

/// The selected bindings of one fully resolved line and their digest.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedLine {
    /// [`AssessmentLineQuery::line_key`] of the line.
    pub line_key: String,
    /// Revision observed when projecting these bindings.
    pub plan_revision_id: Uuid,
    /// The digest `SellabilityV1::check` compares, as `NewSaleQuery::resolved_bindings_digest`.
    pub digest: Digest,
    /// The bindings the digest was computed over: one per selection, in the line's selection
    /// order, as `check` would select them. A caller matches them with its own inputs (for
    /// example a rating request) without a second `PricingReadV1::resolve`, which could observe
    /// another catalog.
    pub bindings: Vec<AcceptedBinding>,
}

/// The assessment of a basket: every applicable result of every line, never first-error. A
/// dependency fault leaves affected predicates `Unevaluable`. A Products outage stops further
/// Products reads for this basket, so it can affect other lines too. Only an
/// authorization refusal, an invalid basket or Pricing's own failure to read fails the call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BasketAssessment {
    /// Echo of [`BasketAssessmentQuery::assessment_id`].
    pub assessment_id: Uuid,
    /// Pricing's server clock when the facts were observed.
    pub observed_at: time::OffsetDateTime,
    /// Results of every line.
    pub results: Vec<AssessmentResult>,
    /// Per line whose selection resolved completely, in line order: the selected bindings and
    /// their digest.
    pub resolved_lines: Vec<ResolvedLine>,
}

/// The deployment's seller hold policy (D-506): what `NewSaleQuery::hold_policy_version` must name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HoldPolicy {
    /// Policy version.
    pub version: u64,
    /// How long a hold lasts, in seconds.
    pub duration_seconds: u32,
    /// Pricing's server clock when the policy was read (D-569): the instant the answer held at.
    pub observed_at: time::OffsetDateTime,
}

impl ResolvedLine {
    /// Capture the selected bindings and digest from one observation.
    #[must_use]
    pub fn new(line: &AssessmentLineQuery, digest: Digest, bindings: Vec<AcceptedBinding>) -> Self {
        Self::from_parts(
            line.line_key.clone(),
            line.plan_revision_id,
            digest,
            bindings,
        )
    }

    /// Build the response from its identity and resolution without requiring an input basket.
    #[must_use]
    pub fn from_parts(
        line_key: String,
        plan_revision_id: Uuid,
        digest: Digest,
        bindings: Vec<AcceptedBinding>,
    ) -> Self {
        Self {
            line_key,
            plan_revision_id,
            digest,
            bindings,
        }
    }
}

impl BasketAssessment {
    /// Begin the response before appending each line's results in input order.
    #[must_use]
    pub fn new(assessment_id: Uuid, observed_at: time::OffsetDateTime) -> Self {
        Self {
            assessment_id,
            observed_at,
            results: Vec::new(),
            resolved_lines: Vec::new(),
        }
    }
}

impl HoldPolicy {
    /// Record the deployed policy and the instant at which it was read.
    #[must_use]
    pub fn new(version: u64, duration_seconds: u32, observed_at: time::OffsetDateTime) -> Self {
        Self {
            version,
            duration_seconds,
            observed_at,
        }
    }
}

/// Input of the hold-policy read.
///
/// The deployment sets the policy. The catalog selects where the read is authorized.
/// By default this is the caller's tenant. An ordinary caller needs `plan:read` in
/// its own tenant and receives 403 for another catalog. Only a platform service
/// subject with `plan:service_read` in the seller's tenant can read across tenants.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct HoldPolicyQuery {
    /// The catalog to authorize. Omission selects the caller's tenant.
    pub catalog: Option<crate::read::CatalogRef>,
}

impl HoldPolicyQuery {
    /// A read authorized in `tenant`'s catalog (D-569).
    #[must_use]
    pub fn in_catalog(tenant: Uuid) -> Self {
        Self {
            catalog: Some(crate::read::CatalogRef { tenant_id: tenant }),
        }
    }
}

/// Non-binding assessment capability. It never writes and never issues an admission token.
#[async_trait::async_trait]
pub trait PricingAssessmentV1: Send + Sync {
    /// `SafeRead`: assess a basket without writing anything (D-568).
    ///
    /// In the caller's tenant, assessment requires `plan:read` on each revision,
    /// `price:read` on each selected price and Products' SKU `read`. A platform service
    /// subject from another tenant needs `plan:service_read` on each revision and
    /// `sku:service_read` in Products at the seller. Its plan grant covers only the
    /// bound prices selected by resolution. Any refusal fails the whole call.
    ///
    /// Before authorization, assessment rejects baskets over [`ASSESSMENT_LINES_MAX`] lines,
    /// lines over [`ASSESSMENT_SELECTIONS_MAX`] selections and repeated `line_key` values.
    /// Text over [`ASSESSMENT_TEXT_MAX`] characters is refused with `ASSESSMENT_LINE_KEY_TOO_LONG`,
    /// `ASSESSMENT_REGION_TOO_LONG` or `ASSESSMENT_DIMENSION_TOO_LONG`. An activation outside
    /// the representable UTC range is refused with `START_AT_OUT_OF_RANGE`.
    async fn assess(
        &self,
        ctx: &toolkit_security::SecurityContext,
        query: BasketAssessmentQuery,
    ) -> Result<BasketAssessment, toolkit_canonical_errors::CanonicalError>;

    /// `SafeRead`: the configured seller hold policy (D-569). The collection-level
    /// gate requires `plan:read` in the caller's tenant or, for a platform service
    /// subject reading another catalog, `plan:service_read` in that catalog's tenant.
    async fn hold_policy(
        &self,
        ctx: &toolkit_security::SecurityContext,
        query: HoldPolicyQuery,
    ) -> Result<HoldPolicy, toolkit_canonical_errors::CanonicalError>;
}

/// Contract IR of [`PricingAssessmentV1`] (both methods `SafeRead`).
#[must_use]
pub fn pricing_assessment_v1_ir() -> toolkit_contract::ir::contract::ContractIr {
    crate::acceptance::commercial_ir(
        "PricingAssessmentV1",
        &[
            ("assess", "BasketAssessmentQuery", "BasketAssessment", false),
            ("hold_policy", "HoldPolicyQuery", "HoldPolicy", false),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::AssessmentPredicate as P;

    #[test]
    fn predicate_tokens_round_trip_and_are_pinned() {
        let all = [
            (P::RevisionAvailable, "revision-available"),
            (P::EligibilityRules, "eligibility-rules"),
            (P::DimensionMarket, "dimension-market"),
            (P::MarketConsistency, "market-consistency"),
            (P::TrialOffered, "trial-offered"),
        ];
        for (predicate, token) in all {
            assert_eq!(predicate.as_str(), token);
            assert_eq!(P::from_token(token), Some(predicate));
        }
        assert_eq!(P::from_token("unknown"), None);
    }
}
