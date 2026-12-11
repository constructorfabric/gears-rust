//! The non-binding purchase assessment (D-558) over the real commercial service: it shares
//! `check`'s rules, reports every result and writes nothing.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod acceptance_support;
mod plan_support;
mod seam_support;
use acceptance_support::{AcceptanceFixture, schedule_replacement};
use bss_pricing::{
    api::pricing_assessment::PricingAssessmentProvider, config::SellerHoldPolicy,
    infra::commercial_terms::errors::commercial_reason,
};
use bss_pricing_sdk::{
    acceptance::{CommercialReason as R, NewSaleQuery, SellabilityV1},
    assessment::{
        ASSESSMENT_LINES_MAX, AssessmentLineQuery, AssessmentPredicate as P,
        AssessmentVerdict as V, BasketAssessment, BasketAssessmentQuery, LineDigest,
        PricingAssessmentV1, UnevaluableCause as U,
    },
    digest::selected_bindings_digest,
    read::{CatalogRef, PricingReadV1, ResolveQuery},
};
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// A line buying exactly what the sale query buys.
fn line(key: &str, q: &NewSaleQuery) -> AssessmentLineQuery {
    AssessmentLineQuery {
        line_key: key.into(),
        plan_id: q.plan_id,
        plan_revision_id: q.plan_revision_id,
        selections: q.selections.clone(),
        quantity: q.quantity,
        market: q.market.clone(),
        start_at: Some(q.start_at),
        term: Some(q.term.clone()),
        billing_terms: Some(q.billing_terms.clone()),
    }
}

async fn assess(
    f: &AcceptanceFixture,
    lines: Vec<AssessmentLineQuery>,
) -> Result<BasketAssessment, toolkit_canonical_errors::CanonicalError> {
    PricingAssessmentProvider::new(f.service(SellerHoldPolicy::default()))
        .assess(
            &f.ctx,
            BasketAssessmentQuery {
                tenant_axes: f.query.tenant_axes.clone(),
                assessment_id: Uuid::now_v7(),
                lines,
            },
        )
        .await
}

/// The verdicts of one predicate of one line, in answer order.
fn verdicts(a: &BasketAssessment, key: &str, predicate: P) -> Vec<V> {
    a.results
        .iter()
        .filter(|r| r.line_key == key && r.predicate == predicate)
        .map(|r| r.verdict.clone())
        .collect()
}

/// The single verdict of a line-level predicate.
fn verdict(a: &BasketAssessment, key: &str, predicate: P) -> V {
    let found = verdicts(a, key, predicate);
    assert_eq!(found.len(), 1, "{predicate:?} of {key}: {found:?}");
    found[0].clone()
}

#[tokio::test]
async fn a_sellable_basket_passes_every_predicate_with_the_digest_check_accepts() {
    let f = AcceptanceFixture::new().await;
    let a = assess(&f, vec![line("a", &f.query)]).await.unwrap();
    for predicate in [
        P::RevisionAvailable,
        P::MarketConsistency,
        P::EligibilityRules,
    ] {
        assert_eq!(verdict(&a, "a", predicate), V::Passed, "{predicate:?}");
    }
    let slots: Vec<_> = a
        .results
        .iter()
        .filter(|r| r.predicate == P::DimensionMarket)
        .collect();
    assert_eq!(slots.len(), f.query.selections.len());
    for (slot, selection) in slots.iter().zip(&f.query.selections) {
        assert_eq!(slot.item_id, Some(selection.item_id));
        assert_eq!(slot.dimension_value, selection.dimension_value);
        assert_eq!(slot.verdict, V::Passed);
    }
    assert_eq!(a.observed_at, *f.clock.0.lock());
    assert_eq!(a.resolved_bindings_digests.len(), 1);
    let LineDigest { line_key, digest } = a.resolved_bindings_digests[0].clone();
    assert_eq!(line_key, "a");
    assert_eq!(digest, f.query.resolved_bindings_digest);
    // `check` accepts the digest the assessment answered.
    let mut q = f.query.clone();
    q.resolved_bindings_digest = digest;
    f.sellability
        .check(&f.ctx, q, f.meta.clone())
        .await
        .unwrap();
}

#[tokio::test]
async fn an_assessment_writes_nothing_and_never_catches_a_revision_up() {
    let f = AcceptanceFixture::new().await;
    let (revision, _) = schedule_replacement(&f).await;
    // The replacement is due: `check` would catch the plan up and publish it.
    f.clock.advance(time::Duration::days(1));
    let start = f.query.start_at + time::Duration::days(1);
    let resolved = f
        .read
        .resolve(
            &f.ctx,
            ResolveQuery {
                catalog: CatalogRef {
                    tenant_id: f.ctx.subject_tenant_id(),
                },
                revision_id: revision,
                date: start.date(),
                item_id: None,
                pins: vec![],
            },
        )
        .await
        .unwrap();
    let mut next = f.query.clone();
    next.plan_revision_id = revision;
    next.start_at = start;
    next.selections = resolved.cells.iter().map(|c| c.selection.clone()).collect();
    let mut old = f.query.clone();
    old.start_at = start;
    let before = f.counts().await;
    let a = assess(&f, vec![line("old", &old), line("next", &next)])
        .await
        .unwrap();
    // The due revision reads published and the old one superseded, without either being stored.
    assert_eq!(
        verdict(&a, "old", P::RevisionAvailable),
        V::Failed(R::NotSellable)
    );
    assert_eq!(verdict(&a, "next", P::RevisionAvailable), V::Passed);
    assert_eq!(verdict(&a, "next", P::EligibilityRules), V::Passed);
    assert_eq!(
        a.resolved_bindings_digests,
        vec![LineDigest {
            line_key: "next".to_owned(),
            digest: selected_bindings_digest(&resolved, &next.selections).unwrap()
        }]
    );
    assert_eq!(f.counts().await, before, "no receipt, command or audit row");
    let conn = f.fixture.db.conn().unwrap();
    let scope = plan_support::scope(&f.fixture);
    let tenant = f.ctx.subject_tenant_id();
    let stored = |id| {
        let (conn, scope) = (&conn, &scope);
        async move {
            bss_pricing::infra::storage::repo::plan_revision_repo::find(conn, scope, tenant, id)
                .await
                .unwrap()
                .unwrap()
                .state
        }
    };
    assert_eq!(stored(revision).await, "scheduled", "no catch-up switch");
    assert_eq!(stored(f.query.plan_revision_id).await, "published");
}

#[tokio::test]
async fn independent_failures_are_all_reported() {
    let f = AcceptanceFixture::new().await;
    let sku = f.resolved().await.cells[0].binding.as_ref().unwrap().sku_id;
    f.catalog
        .age(sku, bss_products_sdk::models::Lifecycle::Retired);
    let mut usd = f.query.clone();
    usd.market.currency = "USD".into();
    let mut unknown = f.query.clone();
    unknown.plan_revision_id = Uuid::new_v4();
    let a = assess(
        &f,
        vec![
            line("usd", &usd),
            line("retired", &f.query),
            line("unknown", &unknown),
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        verdict(&a, "usd", P::MarketConsistency),
        V::Failed(R::CurrencyMismatch)
    );
    assert_eq!(
        verdicts(&a, "usd", P::DimensionMarket),
        vec![V::Failed(R::CurrencyMismatch)]
    );
    // The wrong currency does not hide the line's other facts.
    assert_eq!(
        verdict(&a, "usd", P::EligibilityRules),
        V::Failed(R::NotSellable)
    );
    assert_eq!(verdict(&a, "retired", P::MarketConsistency), V::Passed);
    assert_eq!(verdicts(&a, "retired", P::DimensionMarket), vec![V::Passed]);
    assert_eq!(
        verdict(&a, "retired", P::EligibilityRules),
        V::Failed(R::NotSellable)
    );
    assert_eq!(
        verdict(&a, "unknown", P::RevisionAvailable),
        V::Failed(R::NotSellable)
    );
    let prerequisite = V::Unevaluable(U::PrerequisiteNotMet);
    assert_eq!(verdict(&a, "unknown", P::MarketConsistency), prerequisite);
    assert_eq!(verdict(&a, "unknown", P::EligibilityRules), prerequisite);
    assert_eq!(
        verdicts(&a, "unknown", P::DimensionMarket),
        vec![prerequisite; unknown.selections.len()]
    );
    // Every slot of the two known lines resolved, so both carry a digest.
    let keys: Vec<_> = a
        .resolved_bindings_digests
        .iter()
        .map(|d| d.line_key.as_str())
        .collect();
    assert_eq!(keys, ["usd", "retired"]);
}

#[tokio::test]
async fn products_not_answering_leaves_the_products_predicates_unevaluable() {
    let f = AcceptanceFixture::new().await;
    f.catalog.down.store(true, Ordering::SeqCst);
    let a = assess(&f, vec![line("a", &f.query)]).await.unwrap();
    let unavailable = V::Unevaluable(U::DependencyUnavailable);
    assert_eq!(verdict(&a, "a", P::RevisionAvailable), V::Passed);
    assert_eq!(verdict(&a, "a", P::MarketConsistency), V::Passed);
    assert_eq!(
        verdicts(&a, "a", P::DimensionMarket),
        vec![unavailable.clone()]
    );
    assert_eq!(verdict(&a, "a", P::EligibilityRules), unavailable);
    assert!(a.resolved_bindings_digests.is_empty());
}

#[tokio::test]
async fn every_refusal_check_gives_for_an_assessed_fact_is_the_assessment_failure() {
    type Mutation = fn(&mut NewSaleQuery);
    // The mutations of `each_query_mutation_has_one_stable_refusal` (tests/sellability.rs) that
    // the assessment's predicates judge, with the predicate that judges each. The reason is the
    // one the real `check` gives on the frozen basket.
    let cases: &[(Mutation, P, R)] = &[
        (
            |q| q.selections.push(q.selections[0].clone()),
            P::DimensionMarket,
            R::IncompleteSelection,
        ),
        (
            |q| q.selections[0].item_id = Uuid::from_u128(999),
            P::DimensionMarket,
            R::IncompleteSelection,
        ),
        // The fixture's entry has no dimension, so the requested cell does not exist: `check`
        // refuses the uncovered selection as a changed resolution.
        (
            |q| q.selections[0].dimension_value = Some("eu".into()),
            P::DimensionMarket,
            R::ResolutionChanged,
        ),
        (
            |q| q.market.currency = "USD".into(),
            P::MarketConsistency,
            R::CurrencyMismatch,
        ),
        (
            |q| q.market.currency = "eur".into(),
            P::MarketConsistency,
            R::CurrencyMismatch,
        ),
        (
            |q| q.market.region = Some(String::new()),
            P::MarketConsistency,
            R::MarketMismatch,
        ),
    ];
    let f = AcceptanceFixture::new().await;
    for (mutate, predicate, expected) in cases {
        let mut q = f.query.clone();
        mutate(&mut q);
        let refusal = f
            .sellability
            .check(&f.ctx, q.clone(), f.meta.clone())
            .await
            .unwrap_err();
        assert_eq!(
            commercial_reason(&refusal).as_deref(),
            Some(expected.as_str()),
            "check: {predicate:?} {refusal:?}"
        );
        let a = assess(&f, vec![line("q", &q)]).await.unwrap();
        assert!(
            verdicts(&a, "q", *predicate).contains(&V::Failed(*expected)),
            "assess: {predicate:?} {expected:?} in {:?}",
            a.results
        );
        assert_eq!(verdict(&a, "q", P::RevisionAvailable), V::Passed);
    }
    assert_eq!(f.counts().await, (0, 0, 0));
}

#[tokio::test]
async fn a_line_without_selections_fails_each_revision_item_and_has_no_digest() {
    let f = AcceptanceFixture::new().await;
    let mut q = f.query.clone();
    q.selections.clear();
    // `check` refuses the empty selection; the assessment fails each item the line leaves out.
    let refusal = f
        .sellability
        .check(&f.ctx, q.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(
        commercial_reason(&refusal).as_deref(),
        Some(R::IncompleteSelection.as_str())
    );
    let a = assess(&f, vec![line("q", &q)]).await.unwrap();
    let unselected: Vec<_> = a
        .results
        .iter()
        .filter(|r| r.predicate == P::DimensionMarket)
        .map(|r| (r.item_id, r.dimension_value.clone(), r.verdict.clone()))
        .collect();
    let expected: Vec<_> = f
        .query
        .selections
        .iter()
        .map(|s| (Some(s.item_id), None, V::Failed(R::IncompleteSelection)))
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(unselected, expected);
    assert_eq!(verdict(&a, "q", P::RevisionAvailable), V::Passed);
    assert_eq!(verdict(&a, "q", P::MarketConsistency), V::Passed);
    assert_eq!(
        verdict(&a, "q", P::EligibilityRules),
        V::Unevaluable(U::PrerequisiteNotMet)
    );
    assert!(a.resolved_bindings_digests.is_empty());
}

#[tokio::test]
async fn a_revision_of_another_plan_is_not_available() {
    let f = AcceptanceFixture::new().await;
    let mut q = f.query.clone();
    q.plan_id = Uuid::new_v4();
    let a = assess(&f, vec![line("q", &q)]).await.unwrap();
    assert_eq!(
        verdict(&a, "q", P::RevisionAvailable),
        V::Failed(R::NotSellable)
    );
    let prerequisite = V::Unevaluable(U::PrerequisiteNotMet);
    assert_eq!(verdict(&a, "q", P::MarketConsistency), prerequisite);
    assert_eq!(verdict(&a, "q", P::EligibilityRules), prerequisite);
    assert_eq!(
        verdicts(&a, "q", P::DimensionMarket),
        vec![prerequisite; q.selections.len()]
    );
    assert!(a.resolved_bindings_digests.is_empty());
}

/// An activation with an offset near midnight is judged on its UTC day by both `assess` and
/// `check`: the revision becomes available on 2026-10-01, so an activation whose local date is
/// that day but whose UTC date is the day before is refused by both, and one whose local date
/// is the day before but whose UTC date is that day passes both.
#[tokio::test]
async fn an_offset_activation_is_judged_on_the_same_day_as_check() {
    let f = AcceptanceFixture::new().await;
    // The fixture holds one revision, the published one the sale buys.
    f.execute("UPDATE pricing_plan_revision SET available_from='2026-10-01'")
        .await;
    let at = |text: &str| {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).unwrap()
    };
    // The refusal first: a successful `check` stores a receipt under the shared idempotency key.
    for (start, expected) in [
        (at("2026-10-01T01:00:00+03:00"), Some(R::NotSellable)),
        (at("2026-09-30T23:00:00-03:00"), None),
    ] {
        let mut q = f.query.clone();
        q.start_at = start;
        let a = assess(&f, vec![line("q", &q)]).await.unwrap();
        let checked = f.sellability.check(&f.ctx, q, f.meta.clone()).await;
        if let Some(reason) = expected {
            assert_eq!(
                verdict(&a, "q", P::RevisionAvailable),
                V::Failed(reason),
                "{start}"
            );
            assert_eq!(
                commercial_reason(&checked.unwrap_err()).as_deref(),
                Some(reason.as_str()),
                "{start}"
            );
        } else {
            assert!(
                a.results.iter().all(|r| r.verdict == V::Passed),
                "{start}: {:?}",
                a.results
            );
            let receipt = checked.unwrap();
            assert_eq!(
                a.resolved_bindings_digests,
                vec![LineDigest {
                    line_key: "q".to_owned(),
                    digest: receipt.query.resolved_bindings_digest
                }]
            );
        }
    }
}

/// Results are keyed on the line's distinct slots plus each revision item the line leaves out:
/// a slot named twice is answered once, and an unselected item fails `IncompleteSelection` with
/// no dimension value, as `check` refuses the line.
#[tokio::test]
async fn slot_results_answer_the_lines_distinct_selections_and_its_unselected_items() {
    let f = AcceptanceFixture::new().await;
    let held = f.query.selections[0].item_id;
    // "other" names an item the revision does not hold, leaving the revision's own item out;
    // "twice" names the revision's item twice.
    let mut other = f.query.clone();
    other.selections[0].item_id = Uuid::from_u128(999);
    let mut twice = f.query.clone();
    twice.selections.push(twice.selections[0].clone());
    for q in [&other, &twice] {
        let refusal = f
            .sellability
            .check(&f.ctx, q.clone(), f.meta.clone())
            .await
            .unwrap_err();
        assert_eq!(
            commercial_reason(&refusal).as_deref(),
            Some(R::IncompleteSelection.as_str())
        );
    }
    let a = assess(&f, vec![line("other", &other), line("twice", &twice)])
        .await
        .unwrap();
    let slots = |key: &str| -> Vec<(Option<Uuid>, V)> {
        a.results
            .iter()
            .filter(|r| r.line_key == key && r.predicate == P::DimensionMarket)
            .map(|r| (r.item_id, r.verdict.clone()))
            .collect()
    };
    assert_eq!(
        slots("other"),
        vec![
            (
                Some(Uuid::from_u128(999)),
                V::Failed(R::IncompleteSelection)
            ),
            (Some(held), V::Failed(R::IncompleteSelection)),
        ],
        "the foreign slot, then the unselected revision item"
    );
    let unselected = a
        .results
        .iter()
        .find(|r| r.line_key == "other" && r.item_id == Some(held))
        .unwrap();
    assert_eq!(unselected.dimension_value, None);
    assert_eq!(
        slots("twice"),
        vec![(Some(held), V::Failed(R::IncompleteSelection))],
        "a slot named twice is answered once"
    );
    assert!(a.resolved_bindings_digests.is_empty());
}

/// A revision that is not in effect on the judged day fails `revision-available` with
/// `NotSellable`: `CommercialReason` has no reason of its own for it, while `check` refuses it
/// with the read's own code. Both a scheduled revision before its availability day and a draft
/// are such revisions.
#[tokio::test]
async fn a_revision_not_in_effect_fails_not_sellable_where_check_refuses_with_the_read_code() {
    use bss_pricing::infra::storage::{entity::plan_revision, repo::plan_revision_repo};
    let f = AcceptanceFixture::new().await;
    // Available from the day after the sale's activation, which is the judged day.
    let (scheduled, _) = schedule_replacement(&f).await;
    let conn = f.fixture.db.conn().unwrap();
    let scope = plan_support::scope(&f.fixture);
    let tenant = f.ctx.subject_tenant_id();
    let published = plan_revision_repo::find(&conn, &scope, tenant, f.query.plan_revision_id)
        .await
        .unwrap()
        .unwrap();
    let draft = Uuid::new_v4();
    plan_revision_repo::insert(
        &conn,
        &scope,
        plan_revision::Model {
            id: draft,
            rev_no: 3,
            state: "draft".into(),
            available_from: None,
            pending_unit_id: None,
            approved_by_unit_id: None,
            published_at: None,
            version: 1,
            ..published
        },
    )
    .await
    .unwrap();
    for (revision, code) in [
        (scheduled, "REVISION_NOT_YET_AVAILABLE"),
        (draft, "REVISION_NOT_PUBLISHED"),
    ] {
        let mut q = f.query.clone();
        q.plan_revision_id = revision;
        let refusal = f
            .sellability
            .check(&f.ctx, q.clone(), f.meta.clone())
            .await
            .unwrap_err();
        assert_eq!(commercial_reason(&refusal).as_deref(), Some(code), "{code}");
        let a = assess(&f, vec![line("q", &q)]).await.unwrap();
        assert_eq!(
            verdict(&a, "q", P::RevisionAvailable),
            V::Failed(R::NotSellable),
            "{code}"
        );
        let prerequisite = V::Unevaluable(U::PrerequisiteNotMet);
        assert_eq!(verdict(&a, "q", P::MarketConsistency), prerequisite);
        assert_eq!(verdict(&a, "q", P::EligibilityRules), prerequisite);
        assert!(a.resolved_bindings_digests.is_empty());
    }
    assert_eq!(f.counts().await, (0, 0, 0));
}

/// A second published plan in the fixture's tenant, over a SKU of its own: the line buying it
/// and the catalog's own SKU of that line.
async fn second_plan(f: &AcceptanceFixture) -> (AssessmentLineQuery, Uuid) {
    let book = plan_support::book_in(&f.fixture, "second", "EUR").await;
    let sku = f.catalog.sku(bss_products_sdk::models::SkuType::Usage);
    let entry = plan_support::policy_entry(&f.fixture, book, sku, "usage", None).await;
    seam_support::put(
        &f.fixture,
        entry,
        seam_support::Row {
            price: serde_json::json!({"rate":"10"}),
            ..seam_support::Row::default()
        },
    )
    .await;
    let (plan, revision) = plan_support::plan(&f.fixture, "second", book).await;
    plan_support::item(&f.fixture, revision, sku, Some(entry), "paid").await;
    plan_support::publish(&f.fixture, plan_support::id_of(&plan["id"]), revision).await;
    // Products answers the SKU's version as it answers the fixture's own SKU's.
    let mut content = f.catalog.content(sku);
    content.gl_code = Some("usage".into());
    content.tax_category = Some("standard".into());
    content.invoice_line_template = Some("{sku}".into());
    content.billing_timing = Some(bss_products_sdk::models::BillingTiming::Arrears);
    f.catalog.version(sku, 3, "2026-09-01", content);
    let resolved = f
        .read
        .resolve(
            &f.ctx,
            ResolveQuery {
                catalog: CatalogRef {
                    tenant_id: f.ctx.subject_tenant_id(),
                },
                revision_id: revision,
                date: f.query.start_at.date(),
                item_id: None,
                pins: vec![],
            },
        )
        .await
        .unwrap();
    let mut q = f.query.clone();
    q.plan_id = resolved.plan_id;
    q.plan_revision_id = resolved.revision_id;
    q.selections = resolved.cells.iter().map(|c| c.selection.clone()).collect();
    (line("second", &q), sku)
}

/// Products refusing one line's SKU definitely (it no longer holds it) leaves only that line's
/// dependent predicates unevaluable, as `DependencyRefused`; the basket's other line is still
/// judged. Products refuses the SKU's version read while the line resolves, so neither its slots
/// nor its eligibility can be judged, and it has no digest.
#[tokio::test]
async fn a_dependency_refusing_one_line_leaves_the_other_lines_judged() {
    let f = AcceptanceFixture::new().await;
    let (second, sku) = second_plan(&f).await;
    let slots = second.selections.len();
    // Products deleted the second line's SKU: its reads are Products' 404.
    f.catalog.skus.lock().unwrap().remove(&sku);
    let a = assess(&f, vec![line("a", &f.query), second]).await.unwrap();
    assert!(
        a.results
            .iter()
            .filter(|r| r.line_key == "a")
            .all(|r| r.verdict == V::Passed),
        "{:?}",
        a.results
    );
    let refused = V::Unevaluable(U::DependencyRefused);
    assert_eq!(verdict(&a, "second", P::RevisionAvailable), V::Passed);
    assert_eq!(verdict(&a, "second", P::MarketConsistency), V::Passed);
    assert_eq!(
        verdicts(&a, "second", P::DimensionMarket),
        vec![refused.clone(); slots]
    );
    assert_eq!(verdict(&a, "second", P::EligibilityRules), refused);
    let keys: Vec<_> = a
        .resolved_bindings_digests
        .iter()
        .map(|d| d.line_key.as_str())
        .collect();
    assert_eq!(keys, ["a"]);
}

/// A basket longer than the contract's bound is refused before anything is asked or read.
#[tokio::test]
async fn a_basket_over_the_line_bound_is_refused() {
    let f = AcceptanceFixture::new().await;
    let over = vec![line("a", &f.query); ASSESSMENT_LINES_MAX + 1];
    let refused = assess(&f, over).await.unwrap_err();
    assert_eq!(refused.status_code(), 400);
    let violation =
        toolkit_canonical_errors::Problem::from(refused).context["field_violations"][0].clone();
    assert_eq!(violation["field"], "lines", "{violation}");
    assert_eq!(
        violation["reason"], "ASSESSMENT_LINES_TOO_MANY",
        "{violation}"
    );
    let at_bound = vec![line("a", &f.query); ASSESSMENT_LINES_MAX];
    let a = assess(&f, at_bound).await.unwrap();
    assert_eq!(a.resolved_bindings_digests.len(), ASSESSMENT_LINES_MAX);
}
