//! The non-binding purchase assessment (D-568) over the real commercial service: it shares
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
        ASSESSMENT_LINES_MAX, ASSESSMENT_SELECTIONS_MAX, AssessmentLineQuery,
        AssessmentPredicate as P, AssessmentVerdict as V, BasketAssessment, BasketAssessmentQuery,
        PricingAssessmentV1, ResolvedLine, UnevaluableCause as U,
    },
    digest::selected_bindings_digest,
    read::{CatalogRef, PricingReadV1, ResolveQuery},
};
use std::{collections::BTreeSet, sync::atomic::Ordering};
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
        trial: q.trial,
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

/// Each line's digest, by its key, in line order.
fn digests(a: &BasketAssessment) -> Vec<(String, bss_pricing_sdk::Digest)> {
    a.resolved_lines
        .iter()
        .map(|d| (d.line_key.clone(), d.digest))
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
    assert_eq!(a.resolved_lines.len(), 1);
    let ResolvedLine {
        line_key,
        digest,
        bindings,
        plan_revision_id,
        ..
    } = a.resolved_lines[0].clone();
    assert_eq!(plan_revision_id, f.query.plan_revision_id);
    assert_eq!(line_key, "a");
    assert_eq!(digest, f.query.resolved_bindings_digest);
    // The bindings the digest was computed over are the resolution's selected cells.
    let resolved = f.resolved().await;
    assert_eq!(
        bindings,
        f.query
            .selections
            .iter()
            .map(|s| resolved
                .cells
                .iter()
                .find(|c| c.selection == *s)
                .and_then(|c| c.binding.clone())
                .unwrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        selected_bindings_digest(&resolved, &f.query.selections).unwrap(),
        digest
    );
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
        digests(&a),
        vec![(
            "next".to_owned(),
            selected_bindings_digest(&resolved, &next.selections).unwrap()
        )]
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
        .resolved_lines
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
    assert!(a.resolved_lines.is_empty());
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
        // The fixture's revision offers no trial.
        (|q| q.trial = true, P::TrialOffered, R::TrialNotOffered),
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

/// D-570: a line that takes the revision's trial is judged on it, as `check` judges it at commit. A
/// line that takes none has no result about a trial, whether or not the revision offers one.
#[tokio::test]
async fn a_trial_is_judged_as_check_judges_it_and_only_for_a_line_that_takes_one() {
    let f = AcceptanceFixture::new().await;
    let mut taking = f.query.clone();
    taking.line_id = Uuid::new_v4();
    taking.trial = true;
    let mut unknown = taking.clone();
    unknown.plan_revision_id = Uuid::new_v4();
    let basket = || {
        vec![
            line("plain", &f.query),
            line("taking", &taking),
            line("unknown", &unknown),
        ]
    };
    // Another command key for each sale, since a key names one request.
    let sell = |q: &NewSaleQuery| {
        let (f, q) = (&f, q.clone());
        let meta = bss_pricing_sdk::acceptance::CommandMeta {
            idempotency_key: Uuid::new_v4().to_string(),
        };
        async move { f.sellability.check(&f.ctx, q, meta).await }
    };

    let none = assess(&f, basket()).await.unwrap();
    assert_eq!(verdicts(&none, "plain", P::TrialOffered), []);
    assert_eq!(
        verdict(&none, "taking", P::TrialOffered),
        V::Failed(R::TrialNotOffered)
    );
    assert_eq!(
        commercial_reason(&sell(&taking).await.unwrap_err()).as_deref(),
        Some(R::TrialNotOffered.as_str())
    );
    // The refused trial hides none of the line's other facts, and no revision means no verdict.
    for predicate in [
        P::RevisionAvailable,
        P::MarketConsistency,
        P::DimensionMarket,
        P::EligibilityRules,
    ] {
        assert_eq!(
            verdict(&none, "taking", predicate),
            V::Passed,
            "{predicate:?}"
        );
    }
    assert_eq!(
        verdict(&none, "unknown", P::TrialOffered),
        V::Unevaluable(U::PrerequisiteNotMet)
    );

    f.execute("UPDATE pricing_plan_revision SET trial_unit = 'day', trial_count = 14")
        .await;
    // The trial is Pricing's own fact, so a Products outage does not hide it.
    f.catalog.down.store(true, Ordering::SeqCst);
    let outage = assess(&f, basket()).await.unwrap();
    assert_eq!(verdict(&outage, "taking", P::TrialOffered), V::Passed);
    f.catalog.down.store(false, Ordering::SeqCst);
    let offered = assess(&f, basket()).await.unwrap();
    assert_eq!(verdicts(&offered, "plain", P::TrialOffered), []);
    assert_eq!(verdict(&offered, "taking", P::TrialOffered), V::Passed);
    // The trial is in no bindings digest: both lines would be sold on the same one.
    assert_eq!(
        digests(&offered),
        ["plain", "taking"].map(|key| (key.to_owned(), f.query.resolved_bindings_digest))
    );
    assert!(sell(&taking).await.unwrap().trial.is_some());
    assert_eq!(sell(&f.query).await.unwrap().trial, None);
}

/// D-570 on a package price (D-504): the assessment and the sale judge the trial alike, and the
/// trial leaves the accepted price as it is.
#[tokio::test]
async fn a_trial_on_a_package_price_is_judged_and_sold_alike() {
    use bss_pricing_sdk::read::PriceModel;
    let f = AcceptanceFixture::new().await;
    f.execute("UPDATE pricing_price_book_entry SET model='package'")
        .await;
    f.execute(r#"UPDATE pricing_price SET price_json='{"package_size":"10","package_price":"5"}'"#)
        .await;
    let mut plain = f.query.clone();
    plain.resolved_bindings_digest =
        selected_bindings_digest(&f.resolved().await, &plain.selections).unwrap();
    let mut taking = plain.clone();
    taking.line_id = Uuid::new_v4();
    taking.trial = true;
    let sell = |q: &NewSaleQuery| {
        let (f, q) = (&f, q.clone());
        let meta = bss_pricing_sdk::acceptance::CommandMeta {
            idempotency_key: Uuid::new_v4().to_string(),
        };
        async move { f.sellability.check(&f.ctx, q, meta).await }
    };
    for offered in [false, true] {
        if offered {
            f.execute("UPDATE pricing_plan_revision SET trial_unit = 'hour', trial_count = 72")
                .await;
        }
        let a = assess(&f, vec![line("plain", &plain), line("taking", &taking)])
            .await
            .unwrap();
        for key in ["plain", "taking"] {
            for predicate in [
                P::RevisionAvailable,
                P::MarketConsistency,
                P::DimensionMarket,
                P::EligibilityRules,
            ] {
                assert_eq!(
                    verdict(&a, key, predicate),
                    V::Passed,
                    "{key} {predicate:?}"
                );
            }
        }
        assert_eq!(verdicts(&a, "plain", P::TrialOffered), []);
        let sold = sell(&taking).await;
        if offered {
            assert_eq!(verdict(&a, "taking", P::TrialOffered), V::Passed);
            let taken = sold.unwrap();
            assert_eq!(taken.trial.map(|t| t.count), Some(72));
            assert!(matches!(
                taken.bindings[0].price.model,
                PriceModel::Package { package_price, .. } if !package_price.is_zero()
            ));
            assert_eq!(taken.bindings, sell(&plain).await.unwrap().bindings);
        } else {
            assert_eq!(
                verdict(&a, "taking", P::TrialOffered),
                V::Failed(R::TrialNotOffered)
            );
            assert_eq!(
                commercial_reason(&sold.unwrap_err()).as_deref(),
                Some(R::TrialNotOffered.as_str())
            );
        }
    }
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
    assert!(a.resolved_lines.is_empty());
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
    assert!(a.resolved_lines.is_empty());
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
                digests(&a),
                vec![("q".to_owned(), receipt.query.resolved_bindings_digest)]
            );
            assert_eq!(a.resolved_lines[0].bindings, receipt.bindings);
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
    assert!(a.resolved_lines.is_empty());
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
        assert!(a.resolved_lines.is_empty());
    }
    assert_eq!(f.counts().await, (0, 0, 0));
}

/// A plan [`plan_with`] built: the line buying every item (an item keyed by `region` in its
/// `eu` cell), the sale query that buys the same, and each item's SKU, in item order.
struct Built {
    line: AssessmentLineQuery,
    query: NewSaleQuery,
    skus: Vec<Uuid>,
}

/// The tenant's `region` dimension with the values `eu` and `us`, once per fixture.
async fn region_key(f: &AcceptanceFixture) {
    use bss_pricing::infra::storage::{entity::dimension_key, repo::dimension_repo};
    dimension_repo::insert(
        &f.fixture.db.conn().unwrap(),
        &plan_support::scope(&f.fixture),
        dimension_key::Model {
            tenant_id: f.ctx.subject_tenant_id(),
            key: "region".into(),
            values: serde_json::json!(["eu", "us"]),
            version: 1,
        },
    )
    .await
    .unwrap();
}

/// Key a fresh entry by `region`, as an entry created with that key is stored.
async fn key_by_region(f: &AcceptanceFixture, entry: Uuid) {
    use bss_pricing::infra::storage::{entity::price_book_entry, repo::price_book_entry_repo};
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};
    let conn = f.fixture.db.conn().unwrap();
    let stored = price_book_entry_repo::find(
        &conn,
        &plan_support::scope(&f.fixture),
        f.ctx.subject_tenant_id(),
        entry,
    )
    .await
    .unwrap()
    .unwrap();
    let mut keyed: price_book_entry::ActiveModel = stored.into_active_model();
    keyed.dimension_key = Set(Some("region".into()));
    let db = sea_orm::Database::connect(&*f.fixture.dsn).await.unwrap();
    keyed.update(&db).await.unwrap();
}

/// A further published plan in the fixture's tenant, in a book of its own, with one usage item
/// per entry of `regions`, each over a SKU of its own priced at 10. An item whose flag is set has
/// an entry keyed by `region` priced in `eu` and in `us` ([`region_key`] must have run); its line
/// selects the `eu` cell and its market is in `eu`. Products answers each SKU's version as it
/// answers the fixture's own.
async fn plan_with(f: &AcceptanceFixture, code: &str, regions: &[bool]) -> Built {
    build_plan(f, code, regions, None).await.0
}

/// Insert any legacy item before publication, alongside the priced items.
async fn build_plan(
    f: &AcceptanceFixture,
    code: &str,
    regions: &[bool],
    legacy_sku: Option<Uuid>,
) -> (Built, Option<Uuid>) {
    let book = plan_support::book_in(&f.fixture, code, "EUR").await;
    let (plan, revision) = plan_support::plan(&f.fixture, code, book).await;
    let mut skus = Vec::new();
    for keyed in regions {
        let sku = f.catalog.sku(bss_products_sdk::models::SkuType::Usage);
        let entry = plan_support::policy_entry(&f.fixture, book, sku, "usage", None).await;
        let dims: &[Option<&'static str>] = if *keyed {
            key_by_region(f, entry).await;
            &[Some("eu"), Some("us")]
        } else {
            &[None]
        };
        for (version_no, dim) in (1..).zip(dims) {
            seam_support::put(
                &f.fixture,
                entry,
                seam_support::Row {
                    dim: *dim,
                    price: serde_json::json!({"rate":"10"}),
                    version_no,
                    ..seam_support::Row::default()
                },
            )
            .await;
        }
        plan_support::item(&f.fixture, revision, sku, Some(entry), "paid").await;
        let mut content = f.catalog.content(sku);
        content.gl_code = Some("usage".into());
        content.tax_category = Some("standard".into());
        content.invoice_line_template = Some("{sku}".into());
        content.billing_timing = Some(bss_products_sdk::models::BillingTiming::Arrears);
        f.catalog.version(sku, 3, "2026-09-01", content);
        skus.push(sku);
    }
    let legacy_item = if let Some(sku) = legacy_sku {
        Some(
            plan_support::item(&f.fixture, revision, sku, None, "included")
                .await
                .id,
        )
    } else {
        None
    };
    plan_support::publish(&f.fixture, plan_support::id_of(&plan["id"]), revision).await;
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
    // One cell per item: the `eu` cell of a keyed item, else its only cell.
    let mut items = BTreeSet::new();
    q.selections = resolved
        .cells
        .iter()
        .filter(|c| {
            c.binding.as_ref().is_some_and(|b| {
                b.dimension_key.is_none() || c.selection.dimension_value.as_deref() == Some("eu")
            })
        })
        .filter(|c| items.insert(c.selection.item_id))
        .map(|c| c.selection.clone())
        .collect();
    assert_eq!(q.selections.len(), regions.len(), "{resolved:?}");
    if regions.iter().any(|keyed| *keyed) {
        q.market.region = Some("eu".into());
    }
    q.resolved_bindings_digest = selected_bindings_digest(&resolved, &q.selections).unwrap();
    (
        Built {
            line: line(code, &q),
            query: q,
            skus,
        },
        legacy_item,
    )
}

/// `check`'s refusal of `q`, as its commercial reason, or its precondition type when it has none.
async fn check_refusal(f: &AcceptanceFixture, q: &NewSaleQuery) -> String {
    let refusal = f
        .sellability
        .check(&f.ctx, q.clone(), f.meta.clone())
        .await
        .unwrap_err();
    commercial_reason(&refusal).unwrap_or_else(|| {
        toolkit_canonical_errors::Problem::from(refusal).context["violations"][0]["type"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    })
}

/// Products answering one line's SKU as unknown (it no longer serves the SKU's head) leaves only
/// that line's eligibility unevaluable, as `DependencyRefused`; the basket's other line is still
/// judged. The line resolved, so its slots are judged and it carries its digest.
#[tokio::test]
async fn a_dependency_refusing_one_line_leaves_the_other_lines_judged() {
    let f = AcceptanceFixture::new().await;
    let second = plan_with(&f, "second", &[false]).await;
    f.catalog
        .absent_heads
        .lock()
        .unwrap()
        .insert(second.skus[0]);
    let a = assess(&f, vec![line("a", &f.query), second.line.clone()])
        .await
        .unwrap();
    assert!(
        a.results
            .iter()
            .filter(|r| r.line_key == "a")
            .all(|r| r.verdict == V::Passed),
        "{:?}",
        a.results
    );
    assert_eq!(verdict(&a, "second", P::RevisionAvailable), V::Passed);
    assert_eq!(verdict(&a, "second", P::MarketConsistency), V::Passed);
    assert_eq!(verdicts(&a, "second", P::DimensionMarket), vec![V::Passed]);
    assert_eq!(
        verdict(&a, "second", P::EligibilityRules),
        V::Unevaluable(U::DependencyRefused)
    );
    let keys: Vec<_> = digests(&a).into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, ["a", "second"]);
}

/// A SKU version Products no longer holds leaves the catalog's data incomplete for a sale: `check`
/// refuses the line with `INCOMPLETE_COMMERCIAL_INPUTS`, and the assessment fails each requested
/// slot with `IncompleteCommercialInputs` rather than calling it a dependency's refusal. No SKU
/// was observed, so eligibility depends on a failed prerequisite.
#[tokio::test]
async fn incomplete_catalog_data_fails_the_slots_as_check_refuses_the_line() {
    let f = AcceptanceFixture::new().await;
    let second = plan_with(&f, "second", &[false]).await;
    f.catalog.skus.lock().unwrap().remove(&second.skus[0]);
    assert_eq!(
        check_refusal(&f, &second.query).await,
        "INCOMPLETE_COMMERCIAL_INPUTS"
    );
    let a = assess(&f, vec![second.line.clone()]).await.unwrap();
    assert_eq!(verdict(&a, "second", P::RevisionAvailable), V::Passed);
    assert_eq!(
        verdicts(&a, "second", P::DimensionMarket),
        vec![V::Failed(R::IncompleteCommercialInputs)]
    );
    assert_eq!(
        verdict(&a, "second", P::EligibilityRules),
        V::Unevaluable(U::PrerequisiteNotMet)
    );
    assert!(a.resolved_lines.is_empty());
}

/// A corrupt stored price is Pricing's own failure to read: it fails the whole call, as it fails
/// `check`, never a line's dependency fault.
#[tokio::test]
async fn a_corrupt_stored_price_fails_the_whole_call() {
    let f = AcceptanceFixture::new().await;
    f.execute(r#"UPDATE pricing_price SET price_json='{"rate":"-10"}'"#)
        .await;
    let checked = f
        .sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(checked.status_code(), 500, "{checked:?}");
    let refused = assess(&f, vec![line("a", &f.query)]).await.unwrap_err();
    assert_eq!(refused.status_code(), 500, "{refused:?}");
}

/// D-524 on both days: a book that sells on only one of today and the judged day fails
/// eligibility `NotSellable`, as `check` refuses the sale. Either day alone is not enough.
#[tokio::test]
async fn a_book_selling_on_only_one_of_the_two_days_is_not_sellable() {
    let tomorrow = time::Duration::days(1);
    for (window, judged) in [
        // Opens tomorrow: the judged day sells, today does not.
        ("valid_from='2026-10-02'", tomorrow),
        // Closes tomorrow: today sells, the judged day does not.
        ("valid_until='2026-10-02'", tomorrow),
    ] {
        let f = AcceptanceFixture::new().await;
        f.execute(&format!("UPDATE pricing_price_book SET {window}"))
            .await;
        let mut q = f.query.clone();
        q.start_at += judged;
        assert_eq!(
            check_refusal(&f, &q).await,
            R::NotSellable.as_str(),
            "{window}"
        );
        let a = assess(&f, vec![line("q", &q)]).await.unwrap();
        assert_eq!(
            verdict(&a, "q", P::EligibilityRules),
            V::Failed(R::NotSellable),
            "{window}"
        );
        assert_eq!(verdict(&a, "q", P::RevisionAvailable), V::Passed);
    }
}

/// A book that does not sell is judged before Products: when Products does not answer, the line
/// still fails eligibility `NotSellable`, never a retryable unavailability.
#[tokio::test]
async fn a_book_that_does_not_sell_fails_even_when_products_does_not_answer() {
    let f = AcceptanceFixture::new().await;
    f.execute("UPDATE pricing_price_book SET valid_until='2026-10-01'")
        .await;
    f.catalog.down.store(true, Ordering::SeqCst);
    let a = assess(&f, vec![line("q", &f.query)]).await.unwrap();
    assert_eq!(
        verdicts(&a, "q", P::DimensionMarket),
        vec![V::Unevaluable(U::DependencyUnavailable)]
    );
    assert_eq!(
        verdict(&a, "q", P::EligibilityRules),
        V::Failed(R::NotSellable)
    );
}

/// The price rule `check` applies at commit is judged per slot on today and the judged day: a
/// price that starts on the activation day, tomorrow, is not yet in force today (`PriceClosed`),
/// and a temporary price is unsupported (`UnsupportedTerms`). Both fail the slot's
/// `dimension-market` with the reason `check` refuses the sale with.
#[tokio::test]
async fn the_price_rule_of_check_fails_the_slot() {
    let tomorrow = time::Duration::days(1);
    for (change, start, expected) in [
        ("effective_from='2026-10-02'", tomorrow, R::PriceClosed),
        (
            "temporary_until='2026-12-01'",
            time::Duration::ZERO,
            R::UnsupportedTerms,
        ),
    ] {
        let f = AcceptanceFixture::new().await;
        f.execute(&format!("UPDATE pricing_price SET {change}"))
            .await;
        let mut q = f.query.clone();
        q.start_at += start;
        let resolved = f
            .read
            .resolve(
                &f.ctx,
                ResolveQuery {
                    catalog: CatalogRef {
                        tenant_id: f.ctx.subject_tenant_id(),
                    },
                    revision_id: q.plan_revision_id,
                    date: q.start_at.date(),
                    item_id: None,
                    pins: vec![],
                },
            )
            .await
            .unwrap();
        q.resolved_bindings_digest = selected_bindings_digest(&resolved, &q.selections).unwrap();
        assert_eq!(check_refusal(&f, &q).await, expected.as_str(), "{change}");
        let a = assess(&f, vec![line("q", &q)]).await.unwrap();
        assert_eq!(
            verdicts(&a, "q", P::DimensionMarket),
            vec![V::Failed(expected)],
            "{change}"
        );
        assert_eq!(verdict(&a, "q", P::EligibilityRules), V::Passed, "{change}");
    }
}

/// A `region` cell is judged per slot as `check` judges its binding: the `eu` cell sells in an
/// `eu` market and fails `MarketMismatch` in a `us` one.
#[tokio::test]
async fn a_region_cell_is_judged_against_the_market_as_check_judges_it() {
    let f = AcceptanceFixture::new().await;
    region_key(&f).await;
    let built = plan_with(&f, "regional", &[true]).await;
    let a = assess(&f, vec![built.line.clone()]).await.unwrap();
    assert!(
        a.results.iter().all(|r| r.verdict == V::Passed),
        "{:?}",
        a.results
    );
    let slot = a
        .results
        .iter()
        .find(|r| r.predicate == P::DimensionMarket)
        .unwrap();
    assert_eq!(slot.dimension_value.as_deref(), Some("eu"));
    assert_eq!(digests(&a)[0].1, built.query.resolved_bindings_digest);
    let mut us = built.query.clone();
    us.market.region = Some("us".into());
    assert_eq!(check_refusal(&f, &us).await, R::MarketMismatch.as_str());
    let a = assess(&f, vec![line("us", &us)]).await.unwrap();
    assert_eq!(
        verdicts(&a, "us", P::DimensionMarket),
        vec![V::Failed(R::MarketMismatch)]
    );
    assert_eq!(verdict(&a, "us", P::MarketConsistency), V::Passed);
}

/// A line of a two-item revision whose second slot does not resolve: the first slot passes, the
/// second fails `ResolutionChanged` as `check` refuses the line, and eligibility is not a pass,
/// since the second slot's SKU was never observed.
#[tokio::test]
async fn an_unresolved_slot_leaves_eligibility_unevaluable_even_when_the_others_pass() {
    let f = AcceptanceFixture::new().await;
    let built = plan_with(&f, "pair", &[false, false]).await;
    let mut q = built.query.clone();
    // The entry has no dimension, so the requested `eu` cell does not exist.
    q.selections[1].dimension_value = Some("eu".into());
    assert_eq!(check_refusal(&f, &q).await, R::ResolutionChanged.as_str());
    let a = assess(&f, vec![line("q", &q)]).await.unwrap();
    assert_eq!(
        verdicts(&a, "q", P::DimensionMarket),
        vec![V::Passed, V::Failed(R::ResolutionChanged)]
    );
    assert_eq!(
        verdict(&a, "q", P::EligibilityRules),
        V::Unevaluable(U::PrerequisiteNotMet)
    );
    assert!(a.resolved_lines.is_empty());
}

/// `check` folds a line's slots so an incomplete selection wins over a changed resolution, in
/// whichever slot it shows: a line whose first slot's cell does not resolve and whose second slot
/// names an item the revision does not hold is refused `IncompleteSelection`. The assessment
/// answers both slots on their own.
#[tokio::test]
async fn an_incomplete_selection_wins_over_a_changed_resolution_in_check() {
    let f = AcceptanceFixture::new().await;
    let mut q = f.query.clone();
    q.selections[0].dimension_value = Some("eu".into());
    q.selections.push(bss_pricing_sdk::read::BindingSelection {
        item_id: Uuid::from_u128(999),
        dimension_value: None,
    });
    assert_eq!(check_refusal(&f, &q).await, R::IncompleteSelection.as_str());
    let a = assess(&f, vec![line("q", &q)]).await.unwrap();
    assert_eq!(
        verdicts(&a, "q", P::DimensionMarket),
        vec![
            V::Failed(R::ResolutionChanged),
            V::Failed(R::IncompleteSelection)
        ]
    );
}

/// Products not answering the live SKU read only, after the line resolved: the slots are judged
/// and the digest answered, and eligibility is `DependencyUnavailable`, where `check` answers the
/// outage.
#[tokio::test]
async fn products_failing_only_the_live_sku_read_leaves_eligibility_unevaluable() {
    let f = AcceptanceFixture::new().await;
    let sku = f.resolved().await.cells[0].binding.as_ref().unwrap().sku_id;
    f.catalog.unavailable_heads.lock().unwrap().insert(sku);
    let checked = f
        .sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(checked.status_code(), 503, "{checked:?}");
    let a = assess(&f, vec![line("a", &f.query)]).await.unwrap();
    assert_eq!(verdicts(&a, "a", P::DimensionMarket), vec![V::Passed]);
    assert_eq!(
        verdict(&a, "a", P::EligibilityRules),
        V::Unevaluable(U::DependencyUnavailable)
    );
    assert_eq!(
        digests(&a),
        vec![("a".to_owned(), f.query.resolved_bindings_digest)]
    );
}

/// The live SKUs are read as the caller and Products judges that read (D-568): a caller Products
/// refuses is refused the whole assessment, as it is refused `check`.
#[tokio::test]
async fn products_refusing_the_caller_fails_the_whole_call() {
    let f = AcceptanceFixture::new().await;
    f.catalog.readers([Uuid::new_v4()]);
    let checked = f
        .sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(checked.status_code(), 403, "{checked:?}");
    let refused = assess(&f, vec![line("a", &f.query)]).await.unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert!(
        format!("{refused:?}").contains("SKU_READ_DENIED"),
        "{refused:?}"
    );
}

/// A line without `start_at` is judged on today: it passes as a line starting today does, and a
/// revision available only from tomorrow is not available to it.
#[tokio::test]
async fn a_line_without_an_activation_is_judged_on_today() {
    let f = AcceptanceFixture::new().await;
    let mut undated = line("undated", &f.query);
    undated.start_at = None;
    let a = assess(&f, vec![undated.clone()]).await.unwrap();
    assert!(
        a.results.iter().all(|r| r.verdict == V::Passed),
        "{:?}",
        a.results
    );
    assert_eq!(
        digests(&a),
        vec![("undated".to_owned(), f.query.resolved_bindings_digest)]
    );
    f.execute("UPDATE pricing_plan_revision SET available_from='2026-10-02'")
        .await;
    let a = assess(&f, vec![undated]).await.unwrap();
    assert_eq!(
        verdict(&a, "undated", P::RevisionAvailable),
        V::Failed(R::NotSellable)
    );
}

/// A SKU Products answers as retired, retiring or not sellable fails `check` and the
/// assessment's eligibility with the same reason.
#[tokio::test]
async fn a_sku_not_on_sale_is_refused_by_check_and_fails_eligibility_alike() {
    type Age = fn(&AcceptanceFixture, Uuid);
    let cases: &[(&str, Age)] = &[
        ("retired", |f, sku| {
            f.catalog
                .age(sku, bss_products_sdk::models::Lifecycle::Retired);
        }),
        ("retiring", |f, sku| {
            f.catalog.retiring.lock().unwrap().insert(sku);
        }),
        ("not sellable", |f, sku| {
            f.catalog.unsellable.lock().unwrap().insert(sku);
        }),
    ];
    for (name, age) in cases {
        let f = AcceptanceFixture::new().await;
        let sku = f.resolved().await.cells[0].binding.as_ref().unwrap().sku_id;
        age(&f, sku);
        let refusal = check_refusal(&f, &f.query).await;
        let a = assess(&f, vec![line("q", &f.query)]).await.unwrap();
        assert_eq!(refusal, R::NotSellable.as_str(), "{name}");
        assert_eq!(
            verdict(&a, "q", P::EligibilityRules),
            V::Failed(R::NotSellable),
            "{name}"
        );
    }
}

/// A call's cost follows the basket's distinct facts, not its lines (D-568). Six lines name three
/// revisions, four prices and four SKUs, and one revision on two days: the decision point is
/// asked one batch for the revisions and one for the prices, the tenant settings are read once,
/// each SKU version once per SKU and day, and the live SKUs in one batch read.
#[tokio::test]
async fn a_calls_reads_follow_the_baskets_distinct_facts_not_its_lines() {
    let f = AcceptanceFixture::new().await;
    let bravo = plan_with(&f, "bravo", &[false]).await;
    let charlie = plan_with(&f, "charlie", &[false, false]).await;
    let mut later = f.query.clone();
    later.start_at += time::Duration::days(1);
    let mut lines = vec![
        line("a1", &f.query),
        line("a2", &f.query),
        line("a3", &later),
        bravo.line.clone(),
        charlie.line.clone(),
    ];
    let mut c2 = charlie.line.clone();
    c2.line_key = "c2".into();
    c2.selections.reverse();
    let expected: Vec<_> = c2.selections.iter().map(|s| s.item_id).collect();
    lines.push(c2);
    let (enforcer, pdp) =
        plan_support::entry_support::counting_enforcer_for(f.ctx.subject_tenant_id());
    let settings = f.fixture.settings().bulk_reads().len();
    let versions = f.catalog.version_readers.lock().unwrap().len();
    let (batches, heads) = (
        f.catalog.batch_reads.load(Ordering::SeqCst),
        f.catalog.reads(),
    );
    let a = PricingAssessmentProvider::new(f.service_with(enforcer))
        .assess(
            &f.ctx,
            BasketAssessmentQuery {
                tenant_axes: f.query.tenant_axes.clone(),
                assessment_id: Uuid::now_v7(),
                lines,
            },
        )
        .await
        .unwrap();
    assert!(
        a.results.iter().all(|r| r.verdict == V::Passed),
        "{:?}",
        a.results
    );
    assert_eq!(a.resolved_lines.len(), 6);
    assert_eq!(
        a.resolved_lines[5]
            .bindings
            .iter()
            .map(|b| b.item_id)
            .collect::<Vec<_>>(),
        expected
    );
    // (single decisions, batch calls, decisions in them): three revisions, then four prices.
    assert_eq!(pdp.counts(), (0, 2, 3 + 4));
    assert_eq!(f.fixture.settings().bulk_reads().len() - settings, 1);
    // The fixture's SKU on two days, then one SKU of bravo and two of charlie.
    assert_eq!(
        f.catalog.version_readers.lock().unwrap().len() - versions,
        5
    );
    assert_eq!(f.catalog.batch_reads.load(Ordering::SeqCst) - batches, 1);
    // The fake's batch reads each distinct id once.
    assert_eq!(f.catalog.reads() - heads, 4);
}

/// Dated reads can already be in flight when the outage is observed. No live
/// reads should follow, and every affected line must report the outage.
#[tokio::test]
async fn after_products_does_not_answer_later_lines_ask_it_nothing() {
    let f = AcceptanceFixture::new().await;
    let bravo = plan_with(&f, "bravo", &[false]).await;
    let charlie = plan_with(&f, "charlie", &[false]).await;
    f.catalog.down.store(true, Ordering::SeqCst);
    let calls = f.catalog.calls();
    let a = assess(
        &f,
        vec![
            line("a", &f.query),
            bravo.line.clone(),
            charlie.line.clone(),
        ],
    )
    .await
    .unwrap();
    assert!((1..=3).contains(&(f.catalog.calls() - calls)));
    let unavailable = V::Unevaluable(U::DependencyUnavailable);
    for key in ["a", "bravo", "charlie"] {
        assert_eq!(verdict(&a, key, P::EligibilityRules), unavailable, "{key}");
        assert_eq!(
            verdicts(&a, key, P::DimensionMarket),
            vec![unavailable.clone()],
            "{key}"
        );
    }
}

/// A basket is refused before anything is asked or read when it is longer than the contract's
/// bound, when a line names more selections than a revision can hold items, or when two lines
/// share a `line_key`, the only link from a result to its line.
#[tokio::test]
async fn a_basket_outside_its_bounds_is_refused() {
    let f = AcceptanceFixture::new().await;
    let keyed = |n: usize| -> Vec<AssessmentLineQuery> {
        (0..n).map(|i| line(&format!("l{i}"), &f.query)).collect()
    };
    let mut crowded = line("crowded", &f.query);
    crowded.selections = (0..=ASSESSMENT_SELECTIONS_MAX)
        .map(|i| bss_pricing_sdk::read::BindingSelection {
            item_id: Uuid::from_u128(i as u128 + 1),
            dimension_value: None,
        })
        .collect();
    let (enforcer, pdp) =
        plan_support::entry_support::counting_enforcer_for(f.ctx.subject_tenant_id());
    let provider = PricingAssessmentProvider::new(f.service_with(enforcer));
    let long = "x".repeat(bss_pricing_sdk::assessment::ASSESSMENT_TEXT_MAX + 1);
    let mut region = line("region", &f.query);
    region.market.region = Some(long.clone());
    let mut wide = line("wide", &f.query);
    wide.selections[0].dimension_value = Some(long.clone());
    for (lines, reason) in [
        (vec![line(&long, &f.query)], "ASSESSMENT_LINE_KEY_TOO_LONG"),
        (vec![wide], "ASSESSMENT_DIMENSION_TOO_LONG"),
        (vec![region], "ASSESSMENT_REGION_TOO_LONG"),
        (keyed(ASSESSMENT_LINES_MAX + 1), "ASSESSMENT_LINES_TOO_MANY"),
        (vec![crowded], "ASSESSMENT_SELECTIONS_TOO_MANY"),
        (
            vec![line("same", &f.query), line("same", &f.query)],
            "ASSESSMENT_LINE_KEY_REPEATED",
        ),
    ] {
        let refused = provider
            .assess(
                &f.ctx,
                BasketAssessmentQuery {
                    tenant_axes: f.query.tenant_axes.clone(),
                    assessment_id: Uuid::now_v7(),
                    lines,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.status_code(), 400);
        let violation =
            toolkit_canonical_errors::Problem::from(refused).context["field_violations"][0].clone();
        assert_eq!(violation["field"], "lines", "{violation}");
        assert_eq!(violation["reason"], reason, "{violation}");
    }
    assert_eq!(pdp.counts(), (0, 0, 0), "nothing was asked");
    // At the line bound, with distinct keys, the basket is assessed whole.
    let a = assess(&f, keyed(ASSESSMENT_LINES_MAX)).await.unwrap();
    assert_eq!(a.resolved_lines.len(), ASSESSMENT_LINES_MAX);
}

#[tokio::test]
async fn settings_outage_preserves_the_revision_verdict() {
    use bss_pricing::infra::tenant_settings::doubles::Failure;
    let f = AcceptanceFixture::new().await;
    f.fixture.settings().fail_reads(Some(Failure::Unavailable));
    let a = assess(&f, vec![line("a", &f.query)]).await.unwrap();
    assert_eq!(verdict(&a, "a", P::RevisionAvailable), V::Passed);
    assert_eq!(
        verdict(&a, "a", P::EligibilityRules),
        V::Unevaluable(U::DependencyUnavailable)
    );
    assert!(a.resolved_lines.is_empty());
}

/// Repeating a line under a fresh correlation key must not repeat the SQL
/// used to read its revision, items, dimensions or bound prices.
#[tokio::test]
async fn repeated_revision_on_one_date_has_constant_read_cost() {
    let (db, recorder, tenant, dsn) = plan_support::entry_support::recorded_db().await;
    let catalog = std::sync::Arc::new(plan_support::Catalog::default());
    let fixture = plan_support::Fixture::on(db, tenant, dsn, catalog.clone()).await;
    let f = AcceptanceFixture::on(fixture, catalog).await;
    // Publish another revision in a different plan that reuses the same price.
    // The dimension dictionary and the final visibility check are shared.
    let first = f.resolved().await;
    let binding = first.cells[0].binding.as_ref().unwrap();
    let revision = bss_pricing::infra::storage::repo::plan_revision_repo::find(
        &f.fixture.db.conn().unwrap(),
        &plan_support::scope(&f.fixture),
        tenant,
        f.query.plan_revision_id,
    )
    .await
    .unwrap()
    .unwrap();
    let (plan, second) = plan_support::plan(&f.fixture, "shared", revision.book_id).await;
    let item = plan_support::item(
        &f.fixture,
        second,
        binding.sku_id,
        Some(binding.price_book_entry_id),
        "paid",
    )
    .await;
    let plan_id = plan_support::id_of(&plan["id"]);
    plan_support::publish(&f.fixture, plan_id, second).await;
    let mut shared = line("shared", &f.query);
    shared.plan_id = plan_id;
    shared.plan_revision_id = second;
    shared.selections[0].item_id = item.id;
    let mut counts = vec![];
    for n in [1, 4] {
        recorder.clear();
        let mut lines: Vec<_> = (0..n).map(|i| line(&i.to_string(), &f.query)).collect();
        lines.push(shared.clone());
        let a = assess(&f, lines).await.unwrap();
        assert_eq!(a.resolved_lines.len(), n + 1);
        let mut reads = std::collections::BTreeMap::new();
        for table in recorder
            .events()
            .iter()
            .filter_map(|e| e.table.as_deref())
            .filter(|t| t.starts_with("pricing_"))
        {
            *reads.entry(table.to_owned()).or_insert(0usize) += 1;
        }
        assert_eq!(reads["pricing_plan_revision"], 4, "{reads:?}");
        assert_eq!(reads["pricing_dimension_key"], 1, "{reads:?}");
        assert_eq!(reads["pricing_price"], 3, "{reads:?}");
        counts.push(reads);
    }
    assert_eq!(counts[0], counts[1]);
}

#[tokio::test]
async fn refusal_of_pricings_own_sku_reader_is_internal() {
    let f = AcceptanceFixture::new().await;
    f.catalog.foreign_owner.store(true, Ordering::SeqCst);
    assert_eq!(f.try_resolved().await.unwrap_err().status_code(), 500);
    assert_eq!(
        f.sellability
            .check(&f.ctx, f.query.clone(), f.meta.clone())
            .await
            .unwrap_err()
            .status_code(),
        500
    );
    let e = assess(&f, vec![line("a", &f.query)]).await.unwrap_err();
    assert_eq!(e.status_code(), 500);
}

#[tokio::test]
async fn an_omitted_item_is_known_even_during_an_outage() {
    let f = AcceptanceFixture::new().await;
    let mut basket = plan_with(&f, "pair", &[false, false]).await.line;
    let omitted = basket.selections.pop().unwrap();
    f.catalog.down.store(true, Ordering::SeqCst);
    let a = assess(&f, vec![basket]).await.unwrap();
    assert!(
        a.results.iter().any(|r| r.item_id == Some(omitted.item_id)
            && r.verdict == V::Failed(R::IncompleteSelection))
    );
}

#[tokio::test]
async fn an_outage_after_a_resolution_skips_the_live_read() {
    let f = AcceptanceFixture::new().await;
    let first = plan_with(&f, "first", &[false]).await;
    let second = plan_with(&f, "second", &[false]).await;
    // Dated reads for a day proceed by SKU id.
    let (early, late) = if first.skus[0] < second.skus[0] {
        (first, second)
    } else {
        (second, first)
    };
    *f.catalog.unavailable_version.lock().unwrap() = Some(late.skus[0]);
    let singles = f.catalog.reads();
    let before = f.catalog.batch_reads.load(Ordering::SeqCst);
    let key = early.line.line_key.clone();
    let a = assess(&f, vec![early.line, late.line]).await.unwrap();
    assert_eq!(a.resolved_lines.len(), 1);
    assert_eq!(a.resolved_lines[0].line_key, key);
    assert_eq!(
        verdict(&a, &key, P::EligibilityRules),
        V::Unevaluable(U::DependencyUnavailable)
    );
    assert_eq!(f.catalog.batch_reads.load(Ordering::SeqCst), before);
    assert_eq!(f.catalog.reads(), singles);
}

/// A missing head leaves a gap in the batch. Its fallback must not hide
/// a definite refusal already present in the other live observations.
#[tokio::test]
async fn a_known_unsellable_sku_wins_over_a_missing_sibling_in_either_order() {
    let f = AcceptanceFixture::new().await;
    let mut pair = plan_with(&f, "pair", &[false, false]).await;
    f.catalog.absent_heads.lock().unwrap().insert(pair.skus[0]);
    f.catalog.unsellable.lock().unwrap().insert(pair.skus[1]);
    for _ in 0..2 {
        let a = assess(&f, vec![pair.line.clone()]).await.unwrap();
        assert_eq!(
            verdict(&a, "pair", P::EligibilityRules),
            V::Failed(R::NotSellable)
        );
        pair.line.selections.reverse();
    }
}

/// A corrupt head prevents decoding the whole batch, but only its own line depends on it.
#[tokio::test]
async fn a_bad_live_head_does_not_poison_an_independent_line() {
    let f = AcceptanceFixture::new().await;
    let bad = plan_with(&f, "bad", &[false]).await;
    *f.catalog.corrupt_head.lock().unwrap() = Some(bad.skus[0]);
    let a = assess(&f, vec![bad.line, line("good", &f.query)])
        .await
        .unwrap();
    assert_eq!(
        verdict(&a, "bad", P::EligibilityRules),
        V::Unevaluable(U::DependencyUnavailable)
    );
    assert_eq!(verdict(&a, "good", P::EligibilityRules), V::Passed);
}

/// A legacy revision may contain an item with no price entry and thus no resolved cell.
#[tokio::test]
async fn an_entryless_item_is_reported_without_changing_acceptance() {
    let f = AcceptanceFixture::new().await;
    let sku = f.catalog.sku(bss_products_sdk::models::SkuType::Usage);
    let (built, legacy_item) = build_plan(&f, "a", &[false], Some(sku)).await;
    let item = legacy_item.unwrap();
    // The optional diagnostic for an unpriced legacy item is independent of the
    // selection that admission accepts and the digest it checks.
    f.sellability
        .check(&f.ctx, built.query.clone(), f.meta.clone())
        .await
        .unwrap();
    let a = assess(&f, vec![built.line]).await.unwrap();
    let mut omitted = a.results.iter().filter(|r| r.item_id == Some(item));
    assert_eq!(
        omitted.next().unwrap().verdict,
        V::Failed(R::IncompleteSelection)
    );
    assert!(omitted.next().is_none());
    assert_eq!(verdict(&a, "a", P::EligibilityRules), V::Passed);
    assert_eq!(
        digests(&a),
        vec![("a".to_owned(), built.query.resolved_bindings_digest)]
    );
}

/// The local date is representable but normalization would cross the UTC boundary.
#[tokio::test]
async fn activation_and_anchor_outside_utc_range_are_invalid_arguments() {
    let f = AcceptanceFixture::new().await;
    let beyond =
        time::PrimitiveDateTime::MAX.assume_offset(time::UtcOffset::from_hms(-1, 0, 0).unwrap());
    let mut sale = f.query.clone();
    sale.start_at = beyond;
    let assessment = assess(&f, vec![line("bad-start", &sale)])
        .await
        .unwrap_err();
    let start = f
        .sellability
        .check(&f.ctx, sale, f.meta.clone())
        .await
        .unwrap_err();
    let mut sale = f.query.clone();
    sale.billing_terms.anchor_at = beyond;
    let anchor = f
        .sellability
        .check(&f.ctx, sale, f.meta.clone())
        .await
        .unwrap_err();
    for (error, reason) in [
        (assessment, "START_AT_OUT_OF_RANGE"),
        (start, "START_AT_OUT_OF_RANGE"),
        (anchor, "ANCHOR_OUT_OF_RANGE"),
    ] {
        assert_eq!(error.status_code(), 400);
        assert_eq!(
            toolkit_canonical_errors::Problem::from(error).context["field_violations"][0]["reason"],
            reason
        );
    }
}

/// Legacy catalog facts can resolve a cell and still prevent a sale.
#[tokio::test]
async fn catalog_rules_fail_the_slot_even_when_it_resolves() {
    for reason in [R::UnsupportedModel, R::IncompleteCommercialInputs] {
        let f = AcceptanceFixture::new().await;
        if reason == R::UnsupportedModel {
            f.execute("UPDATE pricing_price_book_entry SET model='flat'")
                .await;
            f.execute(r#"UPDATE pricing_price SET price_json='{"amount":"5"}'"#)
                .await;
        } else {
            f.execute("UPDATE pricing_price_book_entry SET charge_kind='one_time', usage_policy_id=NULL, usage_policy_version=NULL, usage_policy_digest=NULL, usage_sku_version=NULL").await;
            let mut versions = f.catalog.versions.lock().unwrap();
            for v in versions.as_mut().unwrap().values_mut().flatten() {
                v.content.unit = None;
                v.content.r#type = bss_products_sdk::models::SkuType::OneTime;
            }
        }
        let answer = assess(&f, vec![line("legacy", &f.query)]).await.unwrap();
        assert_eq!(answer.resolved_lines.len(), 1);
        assert_eq!(
            verdicts(&answer, "legacy", P::DimensionMarket),
            vec![V::Failed(reason)]
        );
    }
}
