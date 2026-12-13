//! Pricing's non-binding purchase assessment and the seller hold-policy read (D-558, D-559).
use crate::{
    Digest,
    acceptance::{CommercialReason, Market, TenantAxes, Term},
    read::BindingSelection,
    terms::BillingTerms,
};
use rust_decimal::Decimal;
use uuid::Uuid;

/// One basket line to assess. `line_key` only correlates results; it is no order identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssessmentLineQuery {
    /// Caller-chosen correlation key, echoed on every result of this line.
    pub line_key: String,
    /// Plan the line buys.
    pub plan_id: Uuid,
    /// Plan revision the line buys.
    pub plan_revision_id: Uuid,
    /// Exactly one requested cell per item, as `NewSaleQuery::selections`.
    pub selections: Vec<BindingSelection>,
    /// Requested quantity.
    pub quantity: Decimal,
    /// Market the buyer would accept.
    pub market: Market,
    /// Proposed activation; absent on Preview without dates. The date the catalog is judged on
    /// is `start_at`'s UTC date, else today.
    pub start_at: Option<time::OffsetDateTime>,
    /// Requested term, when the caller already knows it.
    pub term: Option<Term>,
    /// Requested invoice terms, when the caller already knows them.
    pub billing_terms: Option<BillingTerms>,
}

/// The most lines one [`PricingAssessmentV1::assess`] call may name; a longer basket is refused
/// with `invalid_argument` `ASSESSMENT_LINES_TOO_MANY` on `lines`, before any authorization or read.
/// Each line fans out to the decision point, Products and price lookups, so the bound keeps one
/// call's cost known. It matches the Orders line cap, so any order Orders accepts can be assessed
/// whole.
pub const ASSESSMENT_LINES_MAX: usize = 200;

/// A basket to assess, for one seller catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasketAssessmentQuery {
    /// Independently authorized tenant axes.
    pub tenant_axes: TenantAxes,
    /// Correlates the answer; no command, idempotency key or receipt is derived from it.
    pub assessment_id: Uuid,
    /// Lines to assess, at most [`ASSESSMENT_LINES_MAX`].
    pub lines: Vec<AssessmentLineQuery>,
}

/// The Pricing predicates an assessment answers. More may be judged later, so a consumer keeps a
/// fallback arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AssessmentPredicate {
    /// The revision exists for the plan, is published and in effect on the judged date.
    RevisionAvailable,
    /// Every selected SKU is published, sellable and not retiring, and the revision's book
    /// sells both today and on the judged date, as `SellabilityV1::check` asks of a sale on the
    /// acceptance day and the activation day (D-524).
    EligibilityRules,
    /// One slot of the line: either a selected (item, dimension) whose requested cell must
    /// resolve to a binding in the line's market, or a revision item the line does not select,
    /// which fails `IncompleteSelection` (its result has `item_id` set and no
    /// `dimension_value`).
    DimensionMarket,
    /// The line's market (currency, region) is one the revision sells in.
    MarketConsistency,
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
    /// SKU the line's bindings name, or the revision's price matrix cannot be resolved.
    /// Acceptance would refuse the line too, so asking again does not help. An authorization
    /// refusal (the caller may not see something) is never this cause: it fails the whole call.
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

/// The selected bindings' digest of one fully resolved line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineDigest {
    /// [`AssessmentLineQuery::line_key`] of the line.
    pub line_key: String,
    /// The digest `SellabilityV1::check` compares, as `NewSaleQuery::resolved_bindings_digest`.
    pub digest: Digest,
}

/// The assessment of a basket: every applicable result of every line, never first-error. A
/// dependency's fault on one line makes that line's dependent predicates `Unevaluable`; only an
/// authorization refusal, an invalid basket or Pricing's own failure to read fails the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasketAssessment {
    /// Echo of [`BasketAssessmentQuery::assessment_id`].
    pub assessment_id: Uuid,
    /// Pricing's server clock when the facts were observed.
    pub observed_at: time::OffsetDateTime,
    /// Results of every line.
    pub results: Vec<AssessmentResult>,
    /// Per line whose selection resolved completely, in line order: the selected bindings'
    /// digest.
    pub resolved_bindings_digests: Vec<LineDigest>,
}

/// The deployment's seller hold policy (D-506): what `NewSaleQuery::hold_policy_version` must name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldPolicy {
    /// Policy version.
    pub version: u64,
    /// How long a hold lasts, in seconds.
    pub duration_seconds: u32,
}

/// Input of the hold-policy read.
///
/// The policy is the deployment's, so the query only says in which catalog the read is
/// authorized. `Default` names none: the caller's own tenant decides it, as before. A catalog
/// tenant other than the caller's lets a platform service subject homed elsewhere read the policy
/// a sale of that seller follows (D-556).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct HoldPolicyQuery {
    /// The seller catalog's tenant the read is authorized in; `None` is the caller's own tenant.
    pub catalog_tenant_id: Option<uuid::Uuid>,
}

impl HoldPolicyQuery {
    /// A read authorized in `tenant`'s catalog (D-556).
    #[must_use]
    pub fn in_catalog(tenant: uuid::Uuid) -> Self {
        Self {
            catalog_tenant_id: Some(tenant),
        }
    }
}

/// Non-binding assessment capability. It never writes and never issues an admission token.
#[async_trait::async_trait]
pub trait PricingAssessmentV1: Send + Sync {
    /// `SafeRead`: assess a basket without writing anything (D-558).
    async fn assess(
        &self,
        ctx: &toolkit_security::SecurityContext,
        query: BasketAssessmentQuery,
    ) -> Result<BasketAssessment, toolkit_canonical_errors::CanonicalError>;

    /// `SafeRead`: the configured seller hold policy (D-559).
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
        ];
        for (predicate, token) in all {
            assert_eq!(predicate.as_str(), token);
            assert_eq!(P::from_token(token), Some(predicate));
        }
        assert_eq!(P::from_token("unknown"), None);
    }
}
