//! Non-binding purchase assessment (D-558): the rules of `check`, every result, no write.
//!
//! An assessment resolves each line as `check` does and judges it with the same functions, but
//! it reads the stored catalog in one read-only transaction, never catches a plan's revisions
//! up, and never writes a receipt, command or audit row. Each predicate is answered on its own;
//! a predicate whose prerequisite was not observed is `Unevaluable`, never a reason to stop. A
//! dependency's fault on one line stays on that line; only an authorization refusal, an invalid
//! basket or Pricing's own failure to read the catalog fails the whole call.
use super::{
    CommercialTermsService,
    check::{SlotRules, book_sells_on, judge_skus, revision_available_on, selected},
    errors,
};
use crate::{
    api::{
        pricing_read::{PricingReadProvider, project_resolution},
        rest::authoring::support::{self, DoorError},
    },
    authz::resource_types,
    domain::{
        RuleError,
        commercial_terms::{validate_binding_market, validate_market, validate_revision_on_sale},
        plan::RevisionState,
    },
    infra::{
        pricing_reads::{self, ReadSnapshot},
        reference_work::definite_refusal,
        storage::repo::plan_revision_repo,
    },
};
use bss_pricing_sdk::{
    acceptance::{CommercialReason as R, Market},
    assessment::{
        ASSESSMENT_LINES_MAX, AssessmentLineQuery, AssessmentPredicate as P, AssessmentResult,
        AssessmentVerdict as V, BasketAssessment, BasketAssessmentQuery, LineDigest,
        UnevaluableCause as U,
    },
    digest::selected_bindings_digest,
    read::{AcceptedBinding, BindingSelection, ResolvedBindings},
};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map},
    sync::Arc,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::{AccessScope, DBRunner};
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// One line as the read transaction needs it: the revision it names and the day it is judged on.
#[derive(Clone)]
struct Wanted {
    scope: AccessScope,
    plan_id: Uuid,
    revision_id: Uuid,
    /// The line's judged day, computed once for both the stored read and the line's predicates.
    judged_on: time::Date,
}

impl CommercialTermsService {
    /// Assess a basket without admitting it (D-558). Authorized as `resolve` is: `plan:read` on
    /// each named revision before any storage read, then `price:read` on each distinct resolved
    /// binding's price; a refusal of either fails the whole call. A platform service subject of
    /// another tenant asks `plan × service_read` in the seller's tenant instead and no price read:
    /// its prices are those that authorized resolution selected (D-556). `acceptance:create` is never
    /// asked. A basket of more than [`ASSESSMENT_LINES_MAX`] lines is refused before the decision
    /// point is asked.
    pub async fn assess(
        &self,
        ctx: &SecurityContext,
        query: BasketAssessmentQuery,
    ) -> Result<BasketAssessment, CanonicalError> {
        // An empty basket asks the PDP nothing, so the caller is authenticated first.
        if !support::authenticated(ctx) {
            return Err(CanonicalError::unauthenticated()
                .with_reason("AUTHENTICATION_REQUIRED")
                .create());
        }
        // Each line fans out to the decision point, Products and price lookups: the bound keeps
        // one call's cost known, and it is checked before any of them is asked.
        if query.lines.len() > ASSESSMENT_LINES_MAX {
            return Err(pricing_reads::plan_invalid(
                "lines",
                "ASSESSMENT_LINES_TOO_MANY",
            ));
        }
        let tenant = query.tenant_axes.seller_tenant_id;
        let reader = PricingReadProvider::new(self.state.clone(), self.enforcer.clone());
        let mut scopes = BTreeMap::new();
        for line in &query.lines {
            if let btree_map::Entry::Vacant(slot) = scopes.entry(line.plan_revision_id) {
                slot.insert(
                    reader
                        .scope(ctx, tenant, &resource_types::PLAN, line.plan_revision_id)
                        .await?,
                );
            }
        }
        let observed_at = self.clock.now();
        let today = observed_at.date();
        let wanted: Arc<Vec<Wanted>> = Arc::new(
            query
                .lines
                .iter()
                .map(|line| Wanted {
                    scope: scopes[&line.plan_revision_id].clone(),
                    plan_id: line.plan_id,
                    revision_id: line.plan_revision_id,
                    judged_on: judged_on(line, today),
                })
                .collect(),
        );
        let db = self.state.db.db();
        // One read-only transaction observes every line's revision as stored: no catch-up, so a
        // due scheduled revision is judged by the state the read computes for today (D-447).
        let read = wanted.clone();
        let mut stored = support::retry_unit_capture(&db, || {
            let wanted = read.clone();
            let db = db.clone();
            async move {
                support::unit_transaction_observed_read(&db, &self.state.outbox, move |tx, _| {
                    let wanted = wanted.clone();
                    Box::pin(async move {
                        let mut stored = Vec::with_capacity(wanted.len());
                        for w in wanted.iter() {
                            stored.push(stored_revision(tx, tenant, w, today).await?);
                        }
                        Ok(stored)
                    })
                })
                .await
            }
        })
        .await
        .map_err(read_failure)?;
        let mut assessment = BasketAssessment {
            assessment_id: query.assessment_id,
            observed_at,
            results: Vec::new(),
            resolved_bindings_digests: Vec::new(),
        };
        // Prices already authorized for an earlier line: each distinct price is asked once.
        let mut authorized = BTreeSet::new();
        for ((line, w), snapshot) in query.lines.iter().zip(wanted.iter()).zip(stored.iter_mut()) {
            let mut answer = Answer::new(&line.line_key);
            if let Some(snapshot) = snapshot.as_mut() {
                let mut judged = Judged {
                    snapshot,
                    on: w.judged_on,
                    today,
                    answer: &mut answer,
                };
                let digest = self
                    .assess_line(ctx, &reader, tenant, line, &mut judged, &mut authorized)
                    .await?;
                if let Some(digest) = digest {
                    assessment.resolved_bindings_digests.push(LineDigest {
                        line_key: line.line_key.clone(),
                        digest,
                    });
                }
            } else {
                unavailable_revision(line, &mut answer);
            }
            assessment.results.append(&mut answer.results);
        }
        Ok(assessment)
    }

    /// The predicates of one line whose revision was read. Answers the selected bindings' digest
    /// when every slot resolved, as `check` compares it.
    async fn assess_line(
        &self,
        ctx: &SecurityContext,
        reader: &PricingReadProvider,
        tenant: Uuid,
        line: &AssessmentLineQuery,
        judged: &mut Judged<'_>,
        authorized: &mut BTreeSet<Uuid>,
    ) -> Result<Option<bss_pricing_sdk::Digest>, CanonicalError> {
        // The read judged the revision's state for today without persisting it (D-447).
        let current = judged.snapshot.state == RevisionState::Published;
        let revision =
            validate_revision_on_sale(current, revision_available_on(judged.snapshot, judged.on));
        judged.answer.rule(P::RevisionAvailable, revision);
        if revision.is_err() {
            unevaluable_after_revision(line, U::PrerequisiteNotMet, judged.answer);
            return Ok(None);
        }
        judged.answer.rule(
            P::MarketConsistency,
            market_consistency(judged.snapshot, &line.market),
        );
        let resolved = match self.resolve_line(ctx, tenant, judged).await {
            Ok(resolved) => resolved,
            Err(error) => {
                let cause = dependency_fault(line, "catalog resolution", error)?;
                judged.answer.slots_unevaluable(line, cause);
                judged
                    .answer
                    .verdict(P::EligibilityRules, V::Unevaluable(cause));
                return Ok(None);
            }
        };
        let bindings = judged.answer.slots(line, &resolved);
        // Only the prices no earlier line asked for; a refusal of any fails the whole call.
        let fresh: Vec<AcceptedBinding> = bindings
            .iter()
            .filter(|b| authorized.insert(b.price.price_id))
            .cloned()
            .collect();
        // A service principal homed elsewhere read every plan on the service path (D-556),
        // so its prices are those that authorized resolution selected, as at acceptance (D-557).
        let service = crate::api::pricing_read::plan_service(ctx, tenant);
        self.authorize_prices(ctx, reader, tenant, &fresh, service)
            .await
            .map_err(read_failure)?;
        // D-524: the book sells today and on the judged day, as `check` asks of a sale.
        let book_valid = book_sells_on(judged.snapshot, [judged.today, judged.on]);
        let eligibility = self
            .eligibility(ctx, tenant, line, judged, &bindings, book_valid)
            .await?;
        judged.answer.verdict(P::EligibilityRules, eligibility);
        // `selected` folds the same per-slot rules the results above came from, so a digest is
        // answered exactly when `check` would accept the line's selection.
        match selected(line.plan_id, &line.selections, &resolved) {
            Ok(_) => Ok(Some(selected_bindings_digest(&resolved, &line.selections)?)),
            Err(_) => Ok(None),
        }
    }

    /// The line's matrix and SKU versions, as `check` finishes its snapshot, projected to the
    /// revision's resolved bindings.
    async fn resolve_line(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        judged: &mut Judged<'_>,
    ) -> Result<ResolvedBindings, CanonicalError> {
        pricing_reads::finish(
            &self.state,
            judged.snapshot,
            ctx,
            tenant,
            judged.on,
            None,
            &[],
        )
        .await?;
        project_resolution(judged.snapshot)
    }

    /// Whether every resolved binding's SKU is on sale and the book sells (D-524), as `check`
    /// judges each binding's observation. The revision facts already passed.
    async fn eligibility(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        line: &AssessmentLineQuery,
        judged: &Judged<'_>,
        bindings: &[AcceptedBinding],
        book_valid: bool,
    ) -> Result<V, CanonicalError> {
        if !book_valid {
            return Ok(V::Failed(R::NotSellable));
        }
        if bindings.is_empty() {
            return Ok(V::Unevaluable(U::PrerequisiteNotMet));
        }
        let skus = match self.live_skus(ctx, tenant, bindings).await {
            Ok(skus) => skus,
            Err(error) => return dependency_fault(line, "products", error).map(V::Unevaluable),
        };
        // The revision is current: `revision-available` passed before eligibility is judged.
        Ok(
            match judge_skus(judged.snapshot, true, &skus, judged.on, book_valid) {
                Ok(()) => V::Passed,
                Err(refusal) => refused(&refusal),
            },
        )
    }
}

/// One read line as its predicates are judged: its snapshot, the day it is judged on, today, and
/// the results answered so far.
struct Judged<'a> {
    snapshot: &'a mut ReadSnapshot,
    /// The line's judged day ([`judged_on`]).
    on: time::Date,
    /// The service clock's day, on which the book must also sell (D-524).
    today: time::Date,
    answer: &'a mut Answer,
}

/// The day a line is judged on: its activation's UTC date, else today. `check` normalizes
/// `start_at` to UTC before it takes any date of it, so both judge an offset activation on the
/// same day.
fn judged_on(line: &AssessmentLineQuery, today: time::Date) -> time::Date {
    line.start_at
        .map_or(today, |at| at.to_offset(time::UtcOffset::UTC).date())
}

/// The cause a dependency's error on one line's read leaves the line's dependent predicates
/// with, logged with the line so an outage and a refusal stay apart in the logs: a definite
/// refusal is [`U::DependencyRefused`], anything else (an outage, a timeout, rate limiting,
/// contention) [`U::DependencyUnavailable`].
/// # Errors
/// An authorization refusal, unchanged: the caller may not see something the line needs, which
/// fails the whole call as it fails `check`.
fn dependency_fault(
    line: &AssessmentLineQuery,
    dependency: &'static str,
    error: CanonicalError,
) -> Result<U, CanonicalError> {
    if denies_caller(&error) {
        return Err(error);
    }
    let cause = if definite_refusal(&error) {
        U::DependencyRefused
    } else {
        U::DependencyUnavailable
    };
    tracing::warn!(
        line_key = %line.line_key,
        plan_revision_id = %line.plan_revision_id,
        dependency,
        status = error.status_code(),
        error = %error,
        diagnostic = error.diagnostic().unwrap_or_default(),
        ?cause,
        "pricing assessment left a line's dependent predicates unevaluable"
    );
    Ok(cause)
}

/// Whether an error refuses the caller rather than the line: not authenticated, or not allowed
/// to see something the line needs.
fn denies_caller(error: &CanonicalError) -> bool {
    matches!(error.status_code(), 401 | 403)
}

/// Pricing's own failure to read, as an assessment answers it. Unlike `check`, an assessment pins
/// no resolution, so contention that outlasted the retries (a moved selection included) stays
/// the retryable `UNIT_CONTENDED` conflict rather than becoming `ResolutionChanged`.
fn read_failure(e: DoorError) -> CanonicalError {
    match e {
        DoorError::Repo(e) => errors::storage(e),
        other => other.into(),
    }
}

/// The line's revision as stored, or `None` when it is not one the line may buy: absent from
/// the caller's scope, of another plan, or not in effect on the judged day.
async fn stored_revision(
    tx: &impl DBRunner,
    tenant: Uuid,
    w: &Wanted,
    today: time::Date,
) -> Result<Option<ReadSnapshot>, DoorError> {
    let found = plan_revision_repo::find(tx, &w.scope, tenant, w.revision_id)
        .await?
        .is_some_and(|v| v.plan_id == w.plan_id);
    if !found {
        return Ok(None);
    }
    match pricing_reads::read_stored_at(
        tx,
        &w.scope,
        tenant,
        w.revision_id,
        None,
        w.judged_on,
        today,
    )
    .await
    {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(DoorError::Api(error)) if not_in_effect(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The read's refusals of a revision that is not in effect on the judged day: scheduled for a
/// later day, or not published. `CommercialReason` has no reason of its own for them, so the
/// assessment fails `revision-available` with `NotSellable`, where `check` refuses with these
/// codes unchanged.
fn not_in_effect(error: &CanonicalError) -> bool {
    matches!(
        error,
        CanonicalError::Aborted { ctx, .. }
            if ctx.reason == "REVISION_NOT_YET_AVAILABLE" || ctx.reason == "REVISION_NOT_PUBLISHED"
    )
}

/// `market-consistency`: the market's own shape, then the revision's book currency.
fn market_consistency(snapshot: &ReadSnapshot, market: &Market) -> Result<(), RuleError> {
    validate_market(market)?;
    // Every price of the book is in the book's currency, so a market in another currency
    // matches no binding, as `check` refuses it per binding.
    if snapshot.currency != market.currency {
        return Err(R::CurrencyMismatch.into());
    }
    Ok(())
}

/// A line whose revision is not one it may buy: every other predicate depends on it.
fn unavailable_revision(line: &AssessmentLineQuery, answer: &mut Answer) {
    answer.verdict(P::RevisionAvailable, V::Failed(R::NotSellable));
    unevaluable_after_revision(line, U::PrerequisiteNotMet, answer);
}

/// The predicates after `revision-available`, all unevaluable for `cause`.
fn unevaluable_after_revision(line: &AssessmentLineQuery, cause: U, answer: &mut Answer) {
    answer.verdict(P::MarketConsistency, V::Unevaluable(cause));
    answer.slots_unevaluable(line, cause);
    answer.verdict(P::EligibilityRules, V::Unevaluable(cause));
}

/// A domain refusal as a failed verdict, with its commercial reason.
fn refused(refusal: &RuleError) -> V {
    // Every rule an assessment shares with `check` refuses with a commercial reason; a reasonless
    // refusal would be a rule that is no sale rule, which `check` answers as unsupported terms.
    V::Failed(refusal.reason.unwrap_or_else(|| {
        tracing::error!(
            code = refusal.code,
            "a shared sale rule refused without a commercial reason; answered as unsupported terms"
        );
        R::UnsupportedTerms
    }))
}

/// The results of one line, in the order they are answered.
struct Answer {
    line_key: String,
    results: Vec<AssessmentResult>,
}

impl Answer {
    fn new(line_key: &str) -> Self {
        Self {
            line_key: line_key.to_owned(),
            results: Vec::new(),
        }
    }

    fn verdict(&mut self, predicate: P, verdict: V) {
        self.results.push(AssessmentResult {
            line_key: self.line_key.clone(),
            predicate,
            item_id: None,
            dimension_value: None,
            verdict,
        });
    }

    fn rule(&mut self, predicate: P, rule: Result<(), RuleError>) {
        self.verdict(
            predicate,
            match rule {
                Ok(()) => V::Passed,
                Err(refusal) => refused(&refusal),
            },
        );
    }

    fn slot(&mut self, item_id: Option<Uuid>, dimension_value: Option<String>, verdict: V) {
        self.results.push(AssessmentResult {
            line_key: self.line_key.clone(),
            predicate: P::DimensionMarket,
            item_id,
            dimension_value,
            verdict,
        });
    }

    /// One `dimension-market` per distinct requested slot, all unevaluable for `cause`. The
    /// revision's items are not known before it resolves, so an unselected item has no result.
    fn slots_unevaluable(&mut self, line: &AssessmentLineQuery, cause: U) {
        for s in distinct(&line.selections) {
            self.slot(
                Some(s.item_id),
                s.dimension_value.clone(),
                V::Unevaluable(cause),
            );
        }
    }

    /// One `dimension-market` per distinct requested slot, judged by the per-slot rules `check`'s
    /// [`selected`] folds ([`SlotRules`]), then one `Failed(IncompleteSelection)` per revision
    /// item the line does not select, keyed by that item with no dimension value. Answers the
    /// bindings the requested slots resolved to, whatever their market verdict, for the
    /// eligibility rules.
    fn slots(
        &mut self,
        line: &AssessmentLineQuery,
        resolved: &ResolvedBindings,
    ) -> Vec<AcceptedBinding> {
        let rules = SlotRules::new(resolved, &line.selections);
        let mut bindings = Vec::new();
        for s in distinct(&line.selections) {
            let verdict = match rules.binding(s) {
                Err(reason) => V::Failed(reason),
                Ok(binding) => {
                    let verdict = match validate_binding_market(&line.market, &binding) {
                        Ok(()) => V::Passed,
                        Err(refusal) => refused(&refusal),
                    };
                    bindings.push(binding);
                    verdict
                }
            };
            self.slot(Some(s.item_id), s.dimension_value.clone(), verdict);
        }
        // An item no selection names has no requested cell, so its result carries no dimension
        // value; no requested slot shares its item, so the key stays unique.
        for item in rules.unselected() {
            self.slot(Some(item), None, V::Failed(R::IncompleteSelection));
        }
        bindings
    }
}

/// The line's selections without repeats, in request order: a slot named twice is answered once.
fn distinct(selections: &[BindingSelection]) -> Vec<&BindingSelection> {
    let mut seen = BTreeSet::new();
    selections
        .iter()
        .filter(|s| seen.insert((s.item_id, s.dimension_value.clone())))
        .collect()
}
