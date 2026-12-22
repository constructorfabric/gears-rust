//! A price on the day a temporary price ends (D-566): it takes the return's place, and cancelling
//! it restores what stood there. `postgres_price_after_temporary.rs` runs the same scenarios.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod plan_support;
#[path = "after_temporary_support/mod.rs"]
mod support;
use support::{World, scenarios};

async fn open() -> World {
    let (db, _, tenant, dsn) = plan_support::entry_support::test_db().await;
    World::on(db, tenant, dsn).await
}

/// One test per scenario.
macro_rules! run {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                scenarios::$name(open).await;
            }
        )+
    };
}
run![
    an_ordinary_price_takes_an_approved_returns_place,
    a_pair_and_the_price_on_its_end_publish_together,
    every_other_shared_start_still_overlaps,
    a_units_own_shared_starts_still_overlap,
    a_price_for_new_sales_leaves_the_return_to_its_holders,
    a_price_for_new_sales_is_refused_beside_the_pair_too,
    a_price_on_a_nested_return_stays_inside_the_outer_window,
    a_return_that_has_started_keeps_its_place,
    a_return_that_a_pending_change_names_keeps_its_place,
    a_return_that_a_binding_names_keeps_its_place,
    cancelling_the_price_brings_back_what_the_chain_sells,
    a_lone_temporary_with_nothing_to_return_to_is_closed_on_its_end,
    a_unit_builds_the_end_of_its_own_temporary_price,
    a_return_is_cancelled_only_without_its_temporary_price,
    the_refusal_of_a_returns_cancel_offers_only_what_works,
    a_temporary_draft_moves_onto_an_approved_price,
    a_temporary_draft_moves_onto_a_draft_price,
    an_ordinary_draft_moves_onto_a_returns_start,
    a_return_approved_under_a_pending_price_refreshes_its_unit,
    the_cancel_of_a_temporary_price_takes_its_return,
    the_reviewer_of_a_cancel_reads_what_comes_back,
    the_money_that_comes_back_is_approved_content,
    the_reviewer_reads_that_nothing_comes_back,
    a_price_for_new_sales_follows_a_promotion_for_new_sales,
    a_cancel_gives_a_cut_explicit_end_back,
    a_refusal_about_a_return_that_goes_names_it,
    a_taken_number_of_a_new_return_is_contention,
    each_sequence_sells_what_is_owed,
    the_end_of_the_money_reaches_a_draft,
    a_return_that_would_join_two_package_sizes_is_not_built,
    an_end_that_comes_back_joins_no_two_package_sizes,
    a_return_that_would_change_the_metering_is_not_built,
    a_metering_that_changes_on_the_end_leaves_the_day_empty,
    the_refusal_for_a_started_return_names_it_at_every_door,
    a_unit_that_replaces_and_ends_a_return_is_told_so,
    rows_damaged_before_stay_where_no_unit_may_fill_them,
    a_damaged_temporary_price_ends_as_its_window_is_read,
    an_end_of_the_temporary_price_frees_its_return,
    a_stop_leaves_pinned_holders_their_price,
    rows_main_wrote_for_a_stop_count_in_either_order,
    a_kept_return_before_a_stop_that_counts_late,
    a_stop_refuses_the_cancel_of_its_temporary_price,
    a_stop_on_a_value_chain_refuses_the_cancel_too,
    a_stop_on_a_usage_chain_refuses_the_cancel_too,
    a_cancel_voted_after_a_stop_is_refused,
    a_stop_holds_at_the_vote_after_its_temporary_price_went,
    the_way_out_of_two_stops_ends_both_prices,
    the_way_out_ends_the_price_that_would_sell_instead,
    an_end_reads_the_recorded_end_that_a_cancel_gives_back,
    a_kept_return_names_the_temporary_price_that_keeps_it,
    a_return_keeps_the_money_of_a_temporary_price_ended_before_it,
    an_end_of_a_later_return_does_not_reach_an_earlier_one,
    the_order_of_applies_is_kept_whatever_the_clock_reads,
    a_later_return_stays_after_a_change_of_the_scale,
    no_unit_takes_a_bound_return_behind_another_one,
    a_built_return_takes_the_currency_spec_of_its_temporary_price,
    a_stop_is_over_where_a_later_return_changes_its_partner,
    a_return_stays_with_its_own_temporary_price,
    an_old_cancel_is_no_stop_when_its_temporary_price_goes,
    a_refused_metering_read_does_not_hide_a_binding,
    a_way_out_that_a_binding_refuses_is_not_offered,
    two_old_units_of_one_instant_have_no_order,
    a_later_temporary_price_does_not_take_a_return_away,
    a_way_out_that_the_chain_refuses_is_not_offered,
    a_way_out_counts_the_other_entries_of_the_unit,
    a_displaced_return_of_the_unit_ends_no_stop,
];

/// The cancel of a price that a whole row of returns brings back takes all of them. It asks for their
/// bindings at once at its door and at each judgement of the unit, in one statement up to 200 prices:
/// the receipts are text, so each statement reads every acceptance of the tenant.
#[tokio::test]
async fn the_bindings_of_everything_a_unit_removes_are_read_at_once() {
    let (db, recorder, tenant, dsn) = plan_support::entry_support::recorded_db().await;
    let w = World::on(db, tenant, dsn).await;
    let first = w.earlier(None).await;
    for (from, until) in [
        ("2031-01-11", "2031-01-15"),
        ("2031-02-11", "2031-02-15"),
        ("2031-03-11", "2031-03-15"),
        ("2031-04-11", "2031-04-15"),
    ] {
        w.put(None, "5", from, Some(until)).await;
    }
    let scans = || {
        recorder
            .events()
            .iter()
            .filter(|e| e.sql.contains("pricing_acceptance") && e.sql.contains("LIKE"))
            .count()
    };
    recorder.clear();
    let cancel = w.cancel(&first).await;
    assert_eq!(scans(), 1, "the door");
    recorder.clear();
    let unit = w.submit(&[&cancel]).await;
    assert_eq!(scans(), 1, "the submit");
    assert_eq!(
        unit["snapshot"]["prices"][0]["after"]["displaces_price_ids"]
            .as_array()
            .unwrap()
            .len(),
        4,
        "four returns go"
    );
    recorder.clear();
    let (s, b) = w.approve(&unit).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(scans(), 1, "the apply");
    // A unit that removes nothing asks for none.
    recorder.clear();
    w.put(None, "12", "2031-06-01", None).await;
    assert_eq!(scans(), 0);
}
