//! Non-binding purchase assessment (D-568): the rules of `check`, every result, no write.
//!
//! An assessment resolves each line as `check` does and judges it with the same functions, but
//! it reads the stored catalog in one read-only transaction, never catches a plan's revisions
//! up, and never writes a receipt, command or audit row. Each predicate is answered on its own;
//! a predicate whose prerequisite was not observed is `Unevaluable`, never a reason to stop. A
//! dependency's fault on one line stays on that line; only an authorization refusal, an invalid
//! basket or Pricing's own failure to read the catalog fails the whole call.
//!
//! A call's cost follows the basket's distinct facts, not its lines: the plan and price
//! decisions are asked in batches, each distinct revision is read and resolved once per judged
//! day, the tenant settings once, each SKU version once per SKU and day, and the live SKUs in one
//! batch read for every line. Once Products fails to answer, no further Products call is made in
//! the call: every later line that needs Products is answered as Products' outage.
use super::{
    CommercialTermsService,
    check::{book_sells_on, judge_skus, price_on_sale, revision_available_on, selected},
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
        commercial_terms::{
            SlotRules, validate_binding_market, validate_book_market, validate_price_on_sale,
            validate_revision_on_sale,
        },
        plan::{MAX_ITEMS, RevisionState},
    },
    infra::{
        pricing_reads::{self, ReadSnapshot},
        reference_registry, reference_ticker,
        reference_work::definite_refusal,
        storage::repo::{plan_revision_repo, price_repo},
    },
};
use bss_pricing_sdk::{
    acceptance::CommercialReason as R,
    assessment::{
        ASSESSMENT_LINES_MAX, ASSESSMENT_SELECTIONS_MAX, AssessmentLineQuery,
        AssessmentPredicate as P, AssessmentResult, AssessmentVerdict as V, BasketAssessment,
        BasketAssessmentQuery, LineDigest, UnevaluableCause as U,
    },
    digest::selected_bindings_digest,
    read::{AcceptedBinding, BindingSelection, ResolvedBindings},
};
use bss_products_sdk::models::{Sku, SkuVersion};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::{AccessScope, DBRunner};
use toolkit_security::SecurityContext;
use uuid::Uuid;

// A complete selection names each item of a revision once, so the SDK's per-line bound is the
// revision's item bound: no line `check` could accept is refused by it.
const _: () = assert!(ASSESSMENT_SELECTIONS_MAX == MAX_ITEMS);

/// One distinct stored fact of a basket: a revision as judged on one day. Lines that share it
/// share its read, its resolution and its SKU versions.
type Key = (Uuid, time::Date);

/// Each distinct (judged date, SKU) version read of a call: the version, `None` when Products
/// serves none on that date, or the read's error.
type VersionReads = BTreeMap<(time::Date, Uuid), Result<Option<SkuVersion>, CanonicalError>>;

/// One distinct revision and day as the read transaction needs it.
#[derive(Clone)]
struct Wanted {
    scope: AccessScope,
    revision_id: Uuid,
    judged_on: time::Date,
}

impl CommercialTermsService {
    /// Assess a basket without admitting it (D-568). Authorized as `resolve` is: `plan:read` on
    /// each distinct named revision before any storage read, then `price:read` on each distinct
    /// resolved binding's price, each asked in the decision point's batch call; a refusal of
    /// either fails the whole call. The live SKUs are read from Products as the caller, so
    /// Products' refusal of the caller fails the call too. `acceptance:create` is never asked.
    /// An invalid basket ([`validate_basket`]) is refused before the decision point is asked.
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
        validate_basket(&query.lines)?;
        let tenant = query.tenant_axes.seller_tenant_id;
        let mut call = Call {
            assessment_id: query.assessment_id,
            tenant,
            faults: BTreeMap::new(),
        };
        let reader = PricingReadProvider::new(self.state.clone(), self.enforcer.clone());
        let revisions = distinct_ids(query.lines.iter().map(|l| l.plan_revision_id));
        let scopes: BTreeMap<Uuid, AccessScope> = revisions
            .iter()
            .copied()
            .zip(
                reader
                    .scopes(ctx, tenant, &resource_types::PLAN, &revisions)
                    .await?,
            )
            .collect();
        let observed_at = self.clock.now();
        let today = observed_at.date();
        let mut lines: Vec<Assessed<'_>> = query
            .lines
            .iter()
            .map(|line| Assessed::new(line, judged_on(line, today)))
            .collect();
        let mut stored = self.read_revisions(tenant, &scopes, &lines, today).await?;
        // The revision facts of each line; only a line whose revision passed is resolved.
        for a in &mut lines {
            a.judge_revision(stored.get(&a.key).and_then(Option::as_ref))?;
        }
        let needed: BTreeSet<Key> = lines
            .iter()
            .filter(|a| a.eligibility.is_none())
            .map(|a| a.key)
            .collect();
        let mut products = Products::default();
        let resolutions = self
            .resolve_revisions(tenant, &mut stored, &needed, &mut products)
            .await?;
        let days = |a: &Assessed<'_>| [today, a.judged_on];
        for a in lines.iter_mut().filter(|a| a.eligibility.is_none()) {
            let Some(snapshot) = stored.get(&a.key).and_then(Option::as_ref) else {
                continue;
            };
            let book_valid = book_sells_on(snapshot, days(a));
            match resolutions.get(&a.key) {
                Some(Resolution::Resolved(resolved)) => {
                    a.judge_slots(snapshot, resolved, days(a), book_valid)?;
                }
                Some(Resolution::Incomplete) => a.incomplete(book_valid),
                Some(Resolution::Fault(error)) => {
                    let cause = call.cause(a.line, "catalog resolution", error)?;
                    a.unresolved(cause, book_valid);
                }
                None => a.unresolved(U::PrerequisiteNotMet, book_valid),
            }
        }
        self.authorize_assessed_prices(ctx, &reader, tenant, &lines)
            .await?;
        let wanted = distinct_ids(
            lines
                .iter()
                .flat_map(|a| a.awaiting_products().unwrap_or_default())
                .map(|b| b.sku_id),
        );
        let live = self
            .read_live_skus(ctx, tenant, &wanted, &mut products)
            .await?;
        let mut assessment = BasketAssessment {
            assessment_id: query.assessment_id,
            observed_at,
            results: Vec::new(),
            resolved_bindings_digests: Vec::new(),
        };
        for mut a in lines {
            if let Some(eligibility) = a.eligibility.take() {
                let verdict = match eligibility {
                    Eligibility::Decided(verdict) => verdict,
                    Eligibility::Products { bindings, complete } => {
                        let snapshot =
                            stored.get(&a.key).and_then(Option::as_ref).ok_or_else(|| {
                                CanonicalError::internal("assessed line lost its read").create()
                            })?;
                        judge_live(&mut call, &a, snapshot, &bindings, complete, &live)?
                    }
                };
                a.answer.verdict(P::EligibilityRules, verdict);
            }
            assessment.results.append(&mut a.answer.results);
            assessment.resolved_bindings_digests.extend(a.digest);
        }
        call.report();
        Ok(assessment)
    }

    /// Every distinct revision and judged day of the basket as stored, in one read-only
    /// transaction (D-447): no catch-up, so a due scheduled revision is judged by the state the
    /// read computes for today.
    async fn read_revisions(
        &self,
        tenant: Uuid,
        scopes: &BTreeMap<Uuid, AccessScope>,
        lines: &[Assessed<'_>],
        today: time::Date,
    ) -> Result<BTreeMap<Key, Option<ReadSnapshot>>, CanonicalError> {
        let mut seen = BTreeSet::new();
        let wanted: Arc<Vec<Wanted>> = Arc::new(
            lines
                .iter()
                .filter(|a| seen.insert(a.key))
                .map(|a| Wanted {
                    scope: scopes[&a.line.plan_revision_id].clone(),
                    revision_id: a.line.plan_revision_id,
                    judged_on: a.judged_on,
                })
                .collect(),
        );
        let db = self.state.db.db();
        let read = wanted.clone();
        let stored = support::retry_unit_capture(&db, || {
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
        Ok(wanted
            .iter()
            .map(|w| (w.revision_id, w.judged_on))
            .zip(stored)
            .collect())
    }

    /// Resolve each needed revision on its judged day, as `check` finishes its snapshot: the
    /// matrix, the tenant settings (read once for the call), each SKU version as Pricing's system
    /// actor (D-424, read once per distinct SKU and day), then the projection to bindings.
    /// # Errors
    /// Pricing's own fault in the projection (a corrupt row), which fails the call.
    async fn resolve_revisions(
        &self,
        tenant: Uuid,
        stored: &mut BTreeMap<Key, Option<ReadSnapshot>>,
        needed: &BTreeSet<Key>,
        products: &mut Products,
    ) -> Result<BTreeMap<Key, Resolution>, CanonicalError> {
        let mut resolutions = BTreeMap::new();
        if needed.is_empty() {
            return Ok(resolutions);
        }
        let settings = self.state.tenant_settings(tenant).await;
        let mut skus_by_day: BTreeMap<time::Date, BTreeSet<Uuid>> = BTreeMap::new();
        for key in needed {
            let Some(snapshot) = stored.get_mut(key).and_then(Option::as_mut) else {
                continue;
            };
            match pricing_reads::resolve_matrix(snapshot, key.1, None, &[]) {
                Ok(()) => skus_by_day
                    .entry(key.1)
                    .or_default()
                    .extend(snapshot.resolved.iter().map(|r| r.sku_id)),
                Err(error) => {
                    resolutions.insert(*key, Resolution::Fault(error));
                }
            }
        }
        let versions = match &settings {
            Ok(_) => self.read_versions(tenant, &skus_by_day, products).await,
            Err(_) => BTreeMap::new(),
        };
        for key in needed {
            if resolutions.contains_key(key) {
                continue;
            }
            let Some(snapshot) = stored.get_mut(key).and_then(Option::as_mut) else {
                continue;
            };
            let resolution = match &settings {
                Err(error) => Resolution::Fault(error.clone()),
                Ok(settings) => match versions_of(snapshot, key.1, &versions) {
                    Err(error) => Resolution::Fault(error),
                    Ok(of_key) => {
                        pricing_reads::project_inputs(snapshot, of_key, &settings.defaults);
                        match project_resolution(snapshot) {
                            Ok(resolved) => Resolution::Resolved(resolved),
                            // The catalog's own data is not enough for a sale: `check` refuses
                            // the line for it, so it is a failed predicate, not a fault.
                            Err(error) if incomplete_inputs(&error) => Resolution::Incomplete,
                            // A corrupt stored row is Pricing's own failure to read: it fails
                            // the call, as a corrupt row read in the transaction does.
                            Err(error) => return Err(error),
                        }
                    }
                },
            };
            resolutions.insert(*key, resolution);
        }
        Ok(resolutions)
    }

    /// Each wanted SKU's version as of each day, as Pricing's system actor (D-424): one read per
    /// distinct SKU and day. A SKU Products does not know (404) has no version. After Products
    /// fails to answer, the remaining SKUs are answered with that failure without a call.
    async fn read_versions(
        &self,
        tenant: Uuid,
        wanted: &BTreeMap<time::Date, BTreeSet<Uuid>>,
        products: &mut Products,
    ) -> VersionReads {
        let mut answers = BTreeMap::new();
        let mut every: Vec<(time::Date, Uuid)> = Vec::new();
        for (day, skus) in wanted {
            every.extend(skus.iter().map(|sku| (*day, *sku)));
        }
        let reads = reference_registry::resolve(&self.state.hub)
            .map_err(|e| products.unanswered(&e))
            .and_then(|registry| Ok((registry, reference_ticker::system_actor(tenant)?)));
        let (registry, actor) = match reads {
            Ok(reads) => reads,
            Err(error) => {
                return every
                    .into_iter()
                    .map(|at| (at, Err(error.clone())))
                    .collect();
            }
        };
        for (day, sku) in every {
            let answer = if let Some(down) = &products.down {
                Err(down.clone())
            } else {
                match registry.sku_version_as_of(&actor, tenant, sku, day).await {
                    Ok(version) => Ok(version),
                    Err(error) if error.status_code() == 404 => Ok(None),
                    Err(error) if definite_refusal(&error) => Err(error),
                    Err(error) => Err(products.unanswered(&error)),
                }
            };
            answers.insert((day, sku), answer);
        }
        answers
    }

    /// `price:read` on each distinct price the basket's resolved lines bind, asked in the
    /// decision point's batch call, each price then visible in its scope. A price several lines
    /// bind is asked once; the first refusal fails the whole call.
    async fn authorize_assessed_prices(
        &self,
        ctx: &SecurityContext,
        reader: &PricingReadProvider,
        tenant: Uuid,
        lines: &[Assessed<'_>],
    ) -> Result<(), CanonicalError> {
        let prices = distinct_ids(
            lines
                .iter()
                .flat_map(|a| a.bound.iter().map(|b| b.price.price_id)),
        );
        if prices.is_empty() {
            return Ok(());
        }
        let scopes = reader
            .scopes(ctx, tenant, &resource_types::PRICE, &prices)
            .await?;
        let conn = self
            .state
            .db
            .conn()
            .map_err(|e| read_failure(DoorError::from(e)))?;
        for (price, scope) in prices.iter().zip(&scopes) {
            price_repo::find(&conn, scope, tenant, *price)
                .await
                .map_err(|e| read_failure(DoorError::Repo(e)))?
                .ok_or_else(|| CanonicalError::from(R::PermissionDenied))?;
        }
        Ok(())
    }

    /// The live SKU of each wanted id, read from Products as the caller in the catalog tenant:
    /// one batch read, then a single read for each id the batch left out. After Products fails to
    /// answer, the remaining ids are answered with that failure without a call.
    /// # Errors
    /// Products' refusal of the caller (401, 403), which fails the whole call as it fails
    /// `check`.
    async fn read_live_skus(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        wanted: &[Uuid],
        products: &mut Products,
    ) -> Result<BTreeMap<Uuid, Result<Sku, CanonicalError>>, CanonicalError> {
        let mut live = BTreeMap::new();
        if wanted.is_empty() {
            return Ok(live);
        }
        if let Some(down) = &products.down {
            return Ok(wanted.iter().map(|id| (*id, Err(down.clone()))).collect());
        }
        let registry = match reference_registry::resolve(&self.state.hub) {
            Ok(registry) => registry,
            Err(error) => {
                let error = products.unanswered(&error);
                return Ok(wanted.iter().map(|id| (*id, Err(error.clone()))).collect());
            }
        };
        match registry.skus_for_write(ctx, tenant, wanted).await {
            Ok(found) => live.extend(found.into_iter().map(|sku| (sku.id, Ok(sku)))),
            Err(error) => {
                let error = products.answered(errors::products(error))?;
                return Ok(wanted.iter().map(|id| (*id, Err(error.clone()))).collect());
            }
        }
        for id in wanted {
            if live.contains_key(id) {
                continue;
            }
            let answer = match &products.down {
                Some(down) => Err(down.clone()),
                None => match registry.sku_for_write(ctx, tenant, *id).await {
                    Ok(sku) => Ok(sku),
                    Err(error) => Err(products.answered(errors::products(error))?),
                },
            };
            live.insert(*id, answer);
        }
        Ok(live)
    }
}

/// The call an assessed line belongs to, named in the logs of a line's dependency fault.
struct Call {
    assessment_id: Uuid,
    /// The seller catalog's tenant.
    tenant: Uuid,
    /// Each distinct dependency fault the call met, with the lines it left unevaluable, logged
    /// once by [`Call::report`]: one outage met by every line of a basket is one warning.
    faults: BTreeMap<FaultKey, Fault>,
}

/// What makes two lines' dependency faults the same fault: the dependency and its error.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct FaultKey {
    dependency: &'static str,
    status: u16,
    error: String,
}

/// One distinct dependency fault of a call.
struct Fault {
    cause: U,
    diagnostic: String,
    /// How many lines it left unevaluable.
    lines: usize,
    /// The first such line, as an example to look for.
    first_line_key: String,
    first_plan_revision_id: Uuid,
}

impl Call {
    /// The cause a dependency's error on one line's read leaves the line's dependent predicates
    /// with: a definite refusal is [`U::DependencyRefused`], anything else (an outage, a timeout,
    /// rate limiting, contention) [`U::DependencyUnavailable`]. The fault is noted for
    /// [`Call::report`], so an outage and a refusal stay apart in the logs; the line itself is
    /// logged at debug.
    /// # Errors
    /// An authorization refusal, unchanged: the caller may not see something the line needs,
    /// which fails the whole call as it fails `check`.
    fn cause(
        &mut self,
        line: &AssessmentLineQuery,
        dependency: &'static str,
        error: &CanonicalError,
    ) -> Result<U, CanonicalError> {
        if denies_caller(error) {
            return Err(error.clone());
        }
        let cause = if definite_refusal(error) {
            U::DependencyRefused
        } else {
            U::DependencyUnavailable
        };
        tracing::debug!(
            assessment_id = %self.assessment_id,
            line_key = %line.line_key,
            plan_revision_id = %line.plan_revision_id,
            dependency,
            status = error.status_code(),
            ?cause,
            "pricing assessment left a line's dependent predicates unevaluable"
        );
        let key = FaultKey {
            dependency,
            status: error.status_code(),
            error: error.to_string(),
        };
        self.faults
            .entry(key)
            .or_insert_with(|| Fault {
                cause,
                diagnostic: error.diagnostic().unwrap_or_default().to_owned(),
                lines: 0,
                first_line_key: line.line_key.clone(),
                first_plan_revision_id: line.plan_revision_id,
            })
            .lines += 1;
        Ok(cause)
    }

    /// Logs each distinct dependency fault of the call once, with how many lines it left
    /// unevaluable and the first of them.
    fn report(&self) {
        for (key, fault) in &self.faults {
            tracing::warn!(
                assessment_id = %self.assessment_id,
                seller_tenant_id = %self.tenant,
                dependency = key.dependency,
                status = key.status,
                error = %key.error,
                diagnostic = %fault.diagnostic,
                cause = ?fault.cause,
                lines = fault.lines,
                first_line_key = %fault.first_line_key,
                first_plan_revision_id = %fault.first_plan_revision_id,
                "pricing assessment left lines' dependent predicates unevaluable"
            );
        }
    }
}

/// Products as one call has seen it: once it fails to answer, it is not asked again in the call.
#[derive(Default)]
struct Products {
    /// The first failure to answer, which every later Products read of the call takes.
    down: Option<CanonicalError>,
}

impl Products {
    /// An error that is no answer from Products (an outage, a timeout, rate limiting,
    /// contention), as the call keeps it: the registry's unavailability, noted as the call's.
    fn unanswered(&mut self, error: &CanonicalError) -> CanonicalError {
        let error = support::registry_unavailable(error);
        self.down.get_or_insert_with(|| error.clone());
        error
    }

    /// An error Products answered (already classified by [`errors::products`]): a refusal of the
    /// caller fails the call; an unavailability is noted as the call's; a definite refusal of
    /// the read stays the read's own.
    fn answered(&mut self, error: CanonicalError) -> Result<CanonicalError, CanonicalError> {
        if denies_caller(&error) {
            return Err(error);
        }
        if !definite_refusal(&error) {
            self.down.get_or_insert_with(|| error.clone());
        }
        Ok(error)
    }
}

/// How one distinct revision and day resolved.
enum Resolution {
    /// Every cell of the revision projected to its binding, or to none.
    Resolved(ResolvedBindings),
    /// The catalog's data is not enough for a sale (`INCOMPLETE_COMMERCIAL_INPUTS`).
    Incomplete,
    /// A dependency's error while resolving: the matrix, the tenant settings or a SKU version.
    Fault(CanonicalError),
}

/// What decides a line's `eligibility-rules` once its revision is judged.
enum Eligibility {
    /// Decided without the live SKUs.
    Decided(V),
    /// The live SKUs of `bindings` decide it; `complete` is whether every requested slot
    /// resolved to a binding.
    Products {
        bindings: Vec<AcceptedBinding>,
        complete: bool,
    },
}

/// One basket line as it is judged across the call's phases.
struct Assessed<'q> {
    line: &'q AssessmentLineQuery,
    /// The line's judged day ([`judged_on`]).
    judged_on: time::Date,
    key: Key,
    answer: Answer,
    /// `None` until the line's revision passed and its slots are judged; once taken, the
    /// eligibility result is the line's last.
    eligibility: Option<Eligibility>,
    /// The bindings the line's requested slots resolved to, whose prices are authorized.
    bound: Vec<AcceptedBinding>,
    digest: Option<LineDigest>,
}

impl<'q> Assessed<'q> {
    fn new(line: &'q AssessmentLineQuery, judged_on: time::Date) -> Self {
        Self {
            line,
            judged_on,
            key: (line.plan_revision_id, judged_on),
            answer: Answer::new(&line.line_key),
            eligibility: None,
            bound: Vec::new(),
            digest: None,
        }
    }

    /// `revision-available` and `market-consistency`. A line whose revision is not one it may
    /// buy has every other predicate answered here, and needs no resolution.
    fn judge_revision(&mut self, snapshot: Option<&ReadSnapshot>) -> Result<(), CanonicalError> {
        let Some(snapshot) = snapshot.filter(|s| s.revision.plan_id == self.line.plan_id) else {
            self.answer
                .verdict(P::RevisionAvailable, V::Failed(R::NotSellable));
            self.unevaluable_after_revision();
            return Ok(());
        };
        // The read judged the revision's state for today without persisting it (D-447).
        let current = snapshot.state == RevisionState::Published;
        let revision =
            validate_revision_on_sale(current, revision_available_on(snapshot, self.judged_on));
        self.answer.rule(P::RevisionAvailable, revision)?;
        if revision.is_err() {
            self.unevaluable_after_revision();
            return Ok(());
        }
        self.answer.rule(
            P::MarketConsistency,
            validate_book_market(&snapshot.currency, &self.line.market),
        )
    }

    /// The predicates after `revision-available`, all `Unevaluable(PrerequisiteNotMet)`.
    fn unevaluable_after_revision(&mut self) {
        let cause = V::Unevaluable(U::PrerequisiteNotMet);
        self.answer.verdict(P::MarketConsistency, cause.clone());
        self.answer.slots_answered(self.line, &cause);
        self.eligibility = Some(Eligibility::Decided(cause));
    }

    /// A line whose revision did not resolve for `cause`. The book is judged first: a book that
    /// does not sell fails eligibility whatever the dependency answered.
    fn unresolved(&mut self, cause: U, book_valid: bool) {
        self.answer
            .slots_answered(self.line, &V::Unevaluable(cause));
        self.eligibility = Some(Eligibility::Decided(if book_valid {
            V::Unevaluable(cause)
        } else {
            V::Failed(R::NotSellable)
        }));
    }

    /// A line whose revision's catalog data is not enough for a sale: each requested slot fails
    /// `IncompleteCommercialInputs`, as `check` refuses the line. No SKU was observed, so
    /// eligibility depends on a failed prerequisite unless the book already fails it.
    fn incomplete(&mut self, book_valid: bool) {
        self.answer
            .slots_answered(self.line, &V::Failed(R::IncompleteCommercialInputs));
        self.eligibility = Some(Eligibility::Decided(if book_valid {
            V::Unevaluable(U::PrerequisiteNotMet)
        } else {
            V::Failed(R::NotSellable)
        }));
    }

    /// One `dimension-market` per distinct requested slot, judged by the per-slot rules `check`'s
    /// [`selected`] folds ([`SlotRules`]), then by the market and by the price rule `check`
    /// applies at commit on `days`; then one `Failed(IncompleteSelection)` per revision item the
    /// line does not select, keyed by that item with no dimension value. The line's digest and
    /// selected bindings are kept when `check` would accept its selection.
    fn judge_slots(
        &mut self,
        snapshot: &ReadSnapshot,
        resolved: &ResolvedBindings,
        days: [time::Date; 2],
        book_valid: bool,
    ) -> Result<(), CanonicalError> {
        let rules = SlotRules::new(resolved, &self.line.selections);
        let mut bindings = Vec::new();
        let mut complete = true;
        for s in distinct(&self.line.selections) {
            let verdict = match rules.binding(s) {
                Err(reason) => {
                    complete = false;
                    V::Failed(reason)
                }
                Ok(binding) => {
                    let verdict = match validate_binding_market(&self.line.market, &binding) {
                        Ok(()) => price_verdict(snapshot, &binding, days)?,
                        Err(refusal) => refused(refusal)?,
                    };
                    bindings.push(binding);
                    verdict
                }
            };
            self.answer
                .slot(Some(s.item_id), s.dimension_value.clone(), verdict);
        }
        // An item no selection names has no requested cell, so its result carries no dimension
        // value; no requested slot shares its item, so the key stays unique.
        for item in rules.unselected() {
            self.answer
                .slot(Some(item), None, V::Failed(R::IncompleteSelection));
        }
        // `selected` folds the same per-slot rules the results above came from, so a digest is
        // answered exactly when `check` would accept the line's selection.
        if let Ok(selected) = selected(self.line.plan_id, &self.line.selections, resolved) {
            self.digest = Some(LineDigest {
                line_key: self.line.line_key.clone(),
                digest: selected_bindings_digest(resolved, &self.line.selections)?,
                bindings: selected,
            });
        }
        self.bound.clone_from(&bindings);
        // D-524: the book sells today and on the judged day, judged before any live SKU.
        self.eligibility = Some(if !book_valid {
            Eligibility::Decided(V::Failed(R::NotSellable))
        } else if bindings.is_empty() {
            Eligibility::Decided(V::Unevaluable(U::PrerequisiteNotMet))
        } else {
            Eligibility::Products { bindings, complete }
        });
        Ok(())
    }

    /// The bindings whose live SKUs decide this line's eligibility, if any.
    fn awaiting_products(&self) -> Option<&[AcceptedBinding]> {
        match &self.eligibility {
            Some(Eligibility::Products { bindings, .. }) => Some(bindings),
            _ => None,
        }
    }
}

/// `eligibility-rules` from the live SKUs, as `check` judges each binding's observation. The
/// revision facts and the book already passed. A requested slot that did not resolve names a SKU
/// that was never observed, so a pass of the resolved ones is not a pass of the line.
fn judge_live(
    call: &mut Call,
    a: &Assessed<'_>,
    snapshot: &ReadSnapshot,
    bindings: &[AcceptedBinding],
    complete: bool,
    live: &BTreeMap<Uuid, Result<Sku, CanonicalError>>,
) -> Result<V, CanonicalError> {
    let mut skus = Vec::with_capacity(bindings.len());
    for b in bindings {
        match live.get(&b.sku_id) {
            Some(Ok(sku)) => skus.push(sku.clone()),
            Some(Err(error)) => return call.cause(a.line, "products", error).map(V::Unevaluable),
            None => {
                return Err(CanonicalError::internal("a live SKU was not read").create());
            }
        }
    }
    // The revision is current: `revision-available` passed before eligibility is judged.
    match judge_skus(snapshot, true, &skus, a.judged_on, true) {
        Ok(()) if complete => Ok(V::Passed),
        Ok(()) => Ok(V::Unevaluable(U::PrerequisiteNotMet)),
        Err(refusal) => refused(refusal),
    }
}

/// The price rule of one resolved binding on `days` ([`validate_price_on_sale`]), as `check`
/// applies it at commit. A price the snapshot does not hold is a changed resolution.
fn price_verdict(
    snapshot: &ReadSnapshot,
    binding: &AcceptedBinding,
    days: [time::Date; 2],
) -> Result<V, CanonicalError> {
    match snapshot.rows.get(&binding.price.price_id) {
        None => Ok(V::Failed(R::ResolutionChanged)),
        Some(row) => match validate_price_on_sale(&price_on_sale(row), &days) {
            Ok(()) => Ok(V::Passed),
            Err(refusal) => refused(refusal),
        },
    }
}

/// The basket's own bounds, judged after authentication and before any authorization or read:
/// at most [`ASSESSMENT_LINES_MAX`] lines, at most [`ASSESSMENT_SELECTIONS_MAX`] selections per
/// line, and no `line_key` twice, since the key is the only link from a result to its line.
/// # Errors
/// `invalid_argument` on `lines`: `ASSESSMENT_LINES_TOO_MANY`, `ASSESSMENT_SELECTIONS_TOO_MANY`
/// or `ASSESSMENT_LINE_KEY_REPEATED`, the first that applies.
fn validate_basket(lines: &[AssessmentLineQuery]) -> Result<(), CanonicalError> {
    if lines.len() > ASSESSMENT_LINES_MAX {
        return Err(pricing_reads::plan_invalid(
            "lines",
            "ASSESSMENT_LINES_TOO_MANY",
        ));
    }
    if lines
        .iter()
        .any(|l| l.selections.len() > ASSESSMENT_SELECTIONS_MAX)
    {
        return Err(pricing_reads::plan_invalid(
            "lines",
            "ASSESSMENT_SELECTIONS_TOO_MANY",
        ));
    }
    let mut keys = BTreeSet::new();
    if !lines.iter().all(|l| keys.insert(l.line_key.as_str())) {
        return Err(pricing_reads::plan_invalid(
            "lines",
            "ASSESSMENT_LINE_KEY_REPEATED",
        ));
    }
    Ok(())
}

/// The SKU versions one revision's matrix needs on `day`, taken from the call's reads.
/// # Errors
/// The first SKU's read error, in SKU order, as `check`'s one read per SKU meets it.
fn versions_of(
    snapshot: &ReadSnapshot,
    day: time::Date,
    versions: &VersionReads,
) -> Result<BTreeMap<Uuid, SkuVersion>, CanonicalError> {
    let skus: BTreeSet<Uuid> = snapshot.resolved.iter().map(|r| r.sku_id).collect();
    let mut of_key = BTreeMap::new();
    for sku in skus {
        match versions.get(&(day, sku)) {
            Some(Ok(Some(version))) => {
                of_key.insert(sku, version.clone());
            }
            Some(Ok(None)) => {}
            Some(Err(error)) => return Err(error.clone()),
            None => {
                return Err(CanonicalError::internal("a SKU version was not read").create());
            }
        }
    }
    Ok(of_key)
}

/// Whether a projection error is the catalog's incomplete data for a sale
/// (`IncompleteCommercialInputs` of the read contract), rather than a corrupt row.
fn incomplete_inputs(error: &CanonicalError) -> bool {
    matches!(
        error,
        CanonicalError::FailedPrecondition { ctx, .. }
            if ctx.violations.iter().any(|v| v.type_ == "INCOMPLETE_COMMERCIAL_INPUTS")
    )
}

/// The ids of `ids` without repeats, in first-appearance order.
fn distinct_ids(ids: impl IntoIterator<Item = Uuid>) -> Vec<Uuid> {
    let mut seen = BTreeSet::new();
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// The day a line is judged on: its activation's UTC date, else today. `check` normalizes
/// `start_at` to UTC before it takes any date of it, so both judge an offset activation on the
/// same day.
fn judged_on(line: &AssessmentLineQuery, today: time::Date) -> time::Date {
    line.start_at
        .map_or(today, |at| at.to_offset(time::UtcOffset::UTC).date())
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
        DoorError::Repo(e) => errors::catalog_storage(e),
        other => other.into(),
    }
}

/// The revision as stored, or `None` when it is not one a line may buy: absent from the caller's
/// scope, or not in effect on the judged day. Whether it is of the line's plan is the line's.
async fn stored_revision(
    tx: &impl DBRunner,
    tenant: Uuid,
    w: &Wanted,
    today: time::Date,
) -> Result<Option<ReadSnapshot>, DoorError> {
    if plan_revision_repo::find(tx, &w.scope, tenant, w.revision_id)
        .await?
        .is_none()
    {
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

/// A domain refusal as a failed verdict, with its commercial reason.
/// # Errors
/// A refusal without a commercial reason, as `check` answers it: `invalid_argument` with the
/// rule's code, which fails the whole call. Every rule an assessment shares with `check` refuses
/// with a reason, so this is a rule that is no sale rule, and the call fails as `check` would.
fn refused(refusal: RuleError) -> Result<V, CanonicalError> {
    if let Some(reason) = refusal.reason {
        return Ok(V::Failed(reason));
    }
    tracing::error!(
        code = refusal.code,
        "a shared sale rule refused without a commercial reason"
    );
    Err(refusal.into())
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

    fn rule(&mut self, predicate: P, rule: Result<(), RuleError>) -> Result<(), CanonicalError> {
        let verdict = match rule {
            Ok(()) => V::Passed,
            Err(refusal) => refused(refusal)?,
        };
        self.verdict(predicate, verdict);
        Ok(())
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

    /// One `dimension-market` per distinct requested slot, all `verdict`. The revision's items
    /// are not known before it resolves, so an unselected item has no result.
    fn slots_answered(&mut self, line: &AssessmentLineQuery, verdict: &V) {
        for s in distinct(&line.selections) {
            self.slot(Some(s.item_id), s.dimension_value.clone(), verdict.clone());
        }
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
