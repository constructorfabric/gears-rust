//! The scenarios both engines run (D-566). Each opens the worlds it needs through `open`.
#![allow(
    clippy::cognitive_complexity,
    reason = "a scenario is one straight run of acts and assertions, as a test body is"
)]
use super::{
    AFTER, END, EVE, LAST, LATER, Listed, Main, START, World, refused, refused_at_apply, says, text,
};
use bss_pricing::api::rest::authoring::dto;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const CHAINS: [Option<&str>; 2] = [None, Some("us")];

/// A price as a test expects an event to list it: its id, window and state.
type Expected<'a> = (&'a str, &'a str, Option<&'a str>, &'a str);
/// The event lists exactly these prices, in any order.
#[track_caller]
fn announced(mut event: Vec<Listed>, expected: &[Expected<'_>]) {
    let mut expected: Vec<Listed> = expected
        .iter()
        .map(|(id, from, to, state)| {
            (
                (*id).to_owned(),
                (*from).to_owned(),
                to.map(str::to_owned),
                (*state).to_owned(),
            )
        })
        .collect();
    event.sort();
    expected.sort();
    assert_eq!(event, expected);
}

/// The bug of the report: after an approved pair, a price from the temporary price's end is
/// drafted, reviewed and applied. It takes the return's place, on the default chain and on a
/// value's. The listing and the unit's snapshot name the return that goes away, and the event
/// lists it as cancelled.
pub async fn an_ordinary_price_takes_an_approved_returns_place(open: impl AsyncFn() -> World) {
    for dim in CHAINS {
        let w = open().await;
        w.earlier(dim).await;
        let (promo, back) = w.pair(dim).await;
        w.sells(
            dim,
            [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
            "the pair",
        )
        .await;
        let next = w.draft(dim, "12", END).await;
        let (s, listing, _) =
            w.f.call(
                "GET",
                &format!("/price-books/{}/publish-changes", w.book),
                json!({}),
                None,
                None,
            )
            .await;
        assert_eq!(s, 200, "{listing}");
        let listed = &listing["prices"][0];
        assert_eq!(listed["price"]["id"], next);
        assert_eq!(
            listed["before"]["id"], promo,
            "the price in force the day before"
        );
        assert_eq!(
            listed["displaces_price_ids"],
            json!([back]),
            "the return goes away"
        );

        let unit = w.submit(&[&next]).await;
        let item = &unit["snapshot"]["prices"][0];
        assert_eq!(
            item["after"]["displaces_price_ids"],
            json!([back]),
            "{unit}"
        );
        assert_eq!(w.row(&back).await["state"], "approved", "nothing moved yet");
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["outcome"], "applied", "{b}");

        let gone = w.row(&back).await;
        assert_eq!(gone["state"], "cancelled");
        assert_eq!(gone["cancelled_by_unit_id"], unit["id"]);
        assert_eq!(w.row(&next).await["state"], "approved");
        let ended = w.row(&promo).await;
        assert_eq!(ended["effective_to"], END);
        assert_eq!(ended["closed_explicitly"], false);
        w.sells(
            dim,
            [Some("10"), Some("5"), Some("5"), Some("12"), Some("12")],
            "P2 from the end",
        )
        .await;
        announced(
            w.announced(&text(&unit["id"])).await,
            &[
                (&next, END, None, "approved"),
                (&back, END, None, "cancelled"),
            ],
        );
    }
}

/// The pair and the price from its end drafted and published together, whichever was drafted
/// first. The return is never approved: it goes from pending to cancelled and frees its lock.
pub async fn a_pair_and_the_price_on_its_end_publish_together(open: impl AsyncFn() -> World) {
    for next_first in [false, true] {
        let w = open().await;
        let first = w.earlier(None).await;
        let (next, pair) = if next_first {
            let next = w.draft(None, "12", END).await;
            (next, w.temporary(None, "5", (START, END)).await)
        } else {
            let pair = w.temporary(None, "5", (START, END)).await;
            (w.draft(None, "12", END).await, pair)
        };
        let [promo, back] = pair.as_slice() else {
            panic!("a pair: {pair:?}");
        };
        // The return is pulled in as its pair's partner.
        let unit = w.submit(&[promo, &next]).await;
        assert_eq!(unit["snapshot"]["added_partner"], json!([back]));
        let item = unit["snapshot"]["prices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["price_id"] == next)
            .unwrap();
        assert_eq!(
            item["after"]["displaces_price_ids"],
            json!([back]),
            "{unit}"
        );
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        let gone = w.row(back).await;
        assert_eq!(gone["state"], "cancelled");
        assert_eq!(gone["cancelled_by_unit_id"], unit["id"]);
        for empty in ["pending_unit_id", "approved_by_unit_id", "approved_at"] {
            assert_eq!(gone[empty], Value::Null, "{empty}: never approved");
        }
        // The pinned read serves it as cancelled, with no approval: no unit approved it.
        let (s, read, _) =
            w.f.call("GET", &format!("/prices/{back}"), json!({}), None, None)
                .await;
        assert_eq!(s, 200, "{read}");
        assert_eq!(read["status"], "cancelled");
        for empty in ["approved_by_unit_id", "approved_at"] {
            assert_eq!(read[empty], Value::Null, "{empty}: {read}");
        }
        w.sells(
            None,
            [Some("10"), Some("5"), Some("5"), Some("12"), Some("12")],
            "one unit",
        )
        .await;
        // The return that goes, the temporary price and the price on its end, and the earlier price
        // whose end moves to the temporary price's start: each with its window and its state.
        announced(
            w.announced(&text(&unit["id"])).await,
            &[
                (back, END, None, "cancelled"),
                (promo, START, Some(END), "approved"),
                (&next, END, None, "approved"),
                (&first, "2031-01-01", Some(START), "approved"),
            ],
        );
        // A later cancel of the price brings the return back, as if it had been approved.
        w.apply(&[&w.cancel(&next).await]).await;
        w.sells(
            None,
            [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
            "undone",
        )
        .await;
    }
}

/// `WINDOW_OVERLAP` stays for every other pair of prices with one start.
pub async fn every_other_shared_start_still_overlaps(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    w.pair(None).await;
    // A temporary price on the return's start.
    refused(
        &w.try_draft(None, "7", END, Some(LATER)).await,
        400,
        "WINDOW_OVERLAP",
    );
    // Two ordinary prices on the return's start, in one unit and after one of them applied.
    let (one, two) = (
        w.draft(None, "12", END).await,
        w.draft(None, "13", END).await,
    );
    refused(&w.publish(&[&one, &two]).await, 400, "WINDOW_OVERLAP");
    w.apply(&[&one]).await;
    refused(&w.publish(&[&two]).await, 400, "WINDOW_OVERLAP");
    refused(
        &w.try_draft(None, "14", END, None).await,
        400,
        "WINDOW_OVERLAP",
    );
}

/// The same in one unit: a pair's return and another temporary price on its start. A pair drafted
/// before the price on its end was approved has no place for its return either.
pub async fn a_units_own_shared_starts_still_overlap(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let pair = w.temporary(None, "5", (START, END)).await;
    let other = w.temporary(None, "6", (END, LATER)).await;
    let ids: Vec<&str> = pair.iter().chain(&other).map(String::as_str).collect();
    refused(&w.publish(&ids).await, 400, "WINDOW_OVERLAP");
    w.next(None).await;
    refused(
        &w.publish(&[&pair[0], &pair[1]]).await,
        400,
        "WINDOW_OVERLAP",
    );
}

/// The words of the refusal of a `new` price on a return's start.
const FOR_NEW: &str = "the return keeps the earlier price for existing subscriptions, so a price \
                       for new sales only (eligibility new) cannot replace it; use eligibility \
                       all, or start the price one day later";

/// A price for new sales does not take the return's place: a holder of the earlier price stays on
/// the return, which a pinned renewal needs to reach (D-420). The day after is open to it. The
/// create, the PATCH of the eligibility and the submit refuse it in the same words.
pub async fn a_price_for_new_sales_leaves_the_return_to_its_holders(open: impl AsyncFn() -> World) {
    let w = open().await;
    let held = w.earlier(None).await;
    // Drafted before the temporary price: no return stands on the day yet.
    let early = w.for_new(END).await;
    assert_eq!(early.0, 201, "{}", early.1);
    let early = text(&early.1["items"][0]["id"]);
    let (_, back) = w.pair(None).await;

    let door = w.for_new(END).await;
    refused(&door, 400, "WINDOW_OVERLAP");
    says(&door, FOR_NEW);
    let all = w.draft(None, "12", END).await;
    let patched = w.patch(&all, json!({"eligibility": "new"})).await;
    refused(&patched, 400, "WINDOW_OVERLAP");
    says(&patched, FOR_NEW);
    assert_eq!(w.row(&all).await["eligibility"], "all");
    let submitted = w.publish(&[&early]).await;
    refused(&submitted, 400, "WINDOW_OVERLAP");
    says(&submitted, FOR_NEW);
    let violation = |answer: &Value| answer["context"]["field_violations"].clone();
    assert_eq!(
        violation(&door.1),
        violation(&submitted.1),
        "the same words"
    );
    assert_eq!(violation(&door.1), violation(&patched.1), "the same words");
    // Another overlap reads its code alone.
    let (s, plain) = w.try_draft(None, "7", END, Some(LATER)).await;
    assert_eq!(s, 400, "{plain}");
    assert_eq!(violation(&plain)[0]["description"], "WINDOW_OVERLAP");

    let (s, b) = w.for_new(AFTER).await;
    assert_eq!(s, 201, "{b}");
    w.apply(&[&text(&b["items"][0]["id"])]).await;
    assert_eq!(w.rate(None, AFTER).await.as_deref(), Some("12"), "a signup");
    let renewal = w.binding(None, AFTER, Some(&held)).await;
    assert_eq!(renewal["price_id"], back, "a holder of the earlier price");
    assert_eq!(renewal["price"]["rate"], "10");
}

/// The same rule in one unit that holds both the pair and the price, and at apply when the pair
/// was approved under a pending `new` price.
pub async fn a_price_for_new_sales_is_refused_beside_the_pair_too(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let pair = w.temporary(None, "5", (START, END)).await;
    let (s, b) = w.for_new(END).await;
    assert_eq!(s, 201, "a draft return is not in its way yet: {b}");
    let next = text(&b["items"][0]["id"]);
    let together = w.publish(&[&pair[0], &pair[1], &next]).await;
    refused(&together, 400, "WINDOW_OVERLAP");
    says(&together, FOR_NEW);
    let unit = w.submit(&[&next]).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    let late = w.approve(&unit).await;
    refused_at_apply(&late, "WINDOW_OVERLAP");
    says(&late, FOR_NEW);
    // With eligibility `all` the same draft takes the place.
    let (s, b) = w
        .post(
            &format!("/approval-units/{}/withdraw", text(&unit["id"])),
            json!({}),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    let (s, b) = w.patch(&next, json!({"eligibility": "all"})).await;
    assert_eq!(s, 200, "{b}");
    w.apply(&[&next]).await;
    assert_eq!(w.row(&pair[1]).await["state"], "cancelled");
}

/// A nested pair returns to the outer temporary price: a price on that return's start is inside
/// the outer window. On the outer window's end it takes the outer return's place.
pub async fn a_price_on_a_nested_return_stays_inside_the_outer_window(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let outer = w.temporary(None, "7", ("2031-01-15", LATER)).await;
    w.apply(&[&outer[0], &outer[1]]).await;
    w.pair(None).await;
    refused(
        &w.try_draft(None, "12", END, None).await,
        400,
        "PRICE_INSIDE_TEMPORARY",
    );
    let next = w.draft(None, "12", LATER).await;
    w.apply(&[&next]).await;
    w.sells(
        None,
        [Some("7"), Some("5"), Some("5"), Some("7"), Some("7")],
        "inside the outer",
    )
    .await;
    assert_eq!(w.rate(None, LATER).await.as_deref(), Some("12"));
    assert_eq!(w.row(&outer[1]).await["state"], "cancelled");
}

/// A return that starts between the submit and the apply keeps its place: the unit changes
/// nothing, and the door refuses the next price on that day.
pub async fn a_return_that_has_started_keeps_its_place(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let next = w.draft(None, "12", END).await;
    let unit = w.submit(&[&next]).await;
    w.set_day(END);
    let late = w.approve(&unit).await;
    refused_at_apply(&late, "WINDOW_OVERLAP");
    // The refusal names the return that started, not the price that was refused.
    says(
        &late,
        &format!(
            "price {back} is the return of temporary price {promo} on {END} and has started, so \
             no price takes its place: start the price on a later day"
        ),
    );
    assert_eq!(w.row(&back).await["state"], "approved");
    assert_eq!(
        w.row(&next).await["state"],
        "pending",
        "the unit changes nothing"
    );
    refused(
        &w.try_draft(None, "13", END, None).await,
        400,
        "WINDOW_OVERLAP",
    );
}

/// A return that a pending change names keeps its place: at the door, at submit, and at apply when
/// the change was submitted in between.
pub async fn a_return_that_a_pending_change_names_keeps_its_place(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (_, back) = w.pair(None).await;
    let next = w.draft(None, "12", END).await;
    let (s, end) = w
        .try_change(&back, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    let end = text(&end["id"]);
    // One unit that names the return twice: the price that takes its place, and the end.
    refused(
        &w.publish(&[&next, &end]).await,
        409,
        "PRICE_CHANGE_PENDING",
    );
    let later = w.draft(None, "14", AFTER).await;
    let first = w.submit(&[&next]).await;
    let second = w.submit(&[&end]).await;
    refused(
        &w.patch(&later, json!({"effective_from": END})).await,
        409,
        "PRICE_CHANGE_PENDING",
    );
    refused(
        &w.try_draft(None, "13", END, None).await,
        409,
        "PRICE_CHANGE_PENDING",
    );
    let late = w.approve(&first).await;
    refused_at_apply(&late, "PRICE_CHANGE_PENDING");
    let (s, b) = w.approve(&second).await;
    assert_eq!(s, 200, "{b}");
}

/// A return that a consumer's binding names keeps its place: at the door, at submit and at apply.
pub async fn a_return_that_a_binding_names_keeps_its_place(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (_, back) = w.pair(None).await;
    let (one, two) = (
        w.draft(None, "12", END).await,
        w.draft(None, "13", END).await,
    );
    let unit = w.submit(&[&one]).await;
    w.bind(&back).await;
    refused(
        &w.try_draft(None, "14", END, None).await,
        409,
        "PRICE_BOUND",
    );
    refused(&w.publish(&[&two]).await, 409, "PRICE_BOUND");
    let late = w.approve(&unit).await;
    refused_at_apply(&late, "PRICE_BOUND");
    assert_eq!(w.row(&back).await["state"], "approved");
}

/// Which prices one cancel names besides P2.
#[derive(Clone, Copy, Debug, PartialEq)]
enum With {
    /// P2 alone.
    Alone,
    /// P2 and the temporary price, in one unit.
    Temporary,
    /// P2, after a unit of its own cancelled the temporary price.
    AfterTemporary,
}

/// Cancelling P2 brings back what the chain sells on its start without the temporary price: a new
/// return to the earlier price, built as the create builds it, until that price's own explicit end.
/// Without a temporary price nothing is made, and the earlier price sells until its explicit end
/// again (D-566 amends D-521).
pub async fn cancelling_the_price_brings_back_what_the_chain_sells(open: impl AsyncFn() -> World) {
    for ended in [false, true] {
        for with in [With::Alone, With::Temporary, With::AfterTemporary] {
            let what = format!("P0 ended: {ended}, P2 cancelled: {with:?}");
            let w = open().await;
            let first = if ended {
                w.earlier_ended(None).await
            } else {
                w.earlier(None).await
            };
            let (promo, back) = w.pair(None).await;
            let until = ended.then_some(LATER);
            assert_eq!(w.row(&back).await["effective_to"].as_str(), until, "{what}");
            let next = w.next(None).await;
            assert_eq!(w.rate(None, LATER).await.as_deref(), Some("12"), "{what}");
            if with == With::AfterTemporary {
                w.apply(&[&w.cancel(&promo).await]).await;
            }
            let mut changes = vec![w.cancel(&next).await];
            if with == With::Temporary {
                changes.push(w.cancel(&promo).await);
            }
            let ids: Vec<&str> = changes.iter().map(String::as_str).collect();
            let unit = w.apply(&ids).await;
            assert_eq!(w.row(&next).await["state"], "cancelled", "{what}");
            let made = w.made(&[]).await;
            if with == With::Alone {
                let [returned] = made.as_slice() else {
                    panic!("{what}: one return: {made:?}");
                };
                let old = w.row(&back).await;
                assert_eq!(
                    old["state"], "cancelled",
                    "{what}: the old row keeps its record"
                );
                for same in [
                    "price_json",
                    "min_fee",
                    "currency",
                    "currency_scale",
                    "eligibility",
                    "effective_to",
                    "closed_explicitly",
                ] {
                    assert_eq!(returned[same], old[same], "{what}: {same}");
                }
                assert_eq!(returned["return_of_price_id"], first, "{what}");
                assert_eq!(returned["paired_price_id"], promo, "{what}");
                assert_eq!(returned["approved_by_unit_id"], unit, "{what}");
                assert_eq!(returned["status"], "scheduled", "{what}");
                let highest = w
                    .rows()
                    .await
                    .iter()
                    .filter_map(|r| r["version_no"].as_i64())
                    .max();
                assert_eq!(returned["version_no"].as_i64(), highest, "{what}");
                let kept = w.row(&promo).await;
                assert_eq!(kept["paired_price_id"], returned["id"], "{what}");
                assert_eq!(kept["effective_to"], END, "{what}");
                assert_eq!(kept["closed_explicitly"], false, "{what}");
                w.sells(
                    None,
                    [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
                    &what,
                )
                .await;
                announced(
                    w.announced(&unit).await,
                    &[
                        (&next, END, None, "cancelled"),
                        (&text(&returned["id"]), END, until, "approved"),
                    ],
                );
            } else {
                assert!(
                    made.is_empty(),
                    "{what}: no temporary price ends there: {made:?}"
                );
                // D-520 re-opens the price before, and the explicit end that the temporary price's
                // start cut comes back from its record.
                w.sells(None, [Some("10"); 5], &what).await;
                assert_eq!(
                    w.row(&first).await["effective_to"].as_str(),
                    until,
                    "{what}"
                );
            }
            let after = if ended { None } else { Some("10".to_owned()) };
            assert_eq!(w.rate(None, LATER).await, after, "{what}");
        }
    }
}

/// The same on a value chain with nothing before the temporary price: it is closed on its end, and
/// the value falls back to the default there.
pub async fn a_lone_temporary_with_nothing_to_return_to_is_closed_on_its_end(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let next = w.next(Some("us")).await;
    let alone = w.temporary(Some("us"), "5", (START, END)).await;
    assert_eq!(alone.len(), 1);
    w.apply(&[&alone[0]]).await;
    w.apply(&[&w.cancel(&next).await]).await;
    let dim = Some("us");
    w.sells(
        dim,
        [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
        "the default",
    )
    .await;
    assert!(w.made(&[]).await.is_empty(), "nothing to return to");
    let closed = w.row(&alone[0]).await;
    assert_eq!(closed["closed_explicitly"], true);
    assert_eq!(closed["effective_to"], END);
    assert_eq!(closed["paired_price_id"], Value::Null);
}

/// The temporary price and the cancel of the price that ends it, in one unit: the unit's own
/// temporary price is approved as half of a pair.
pub async fn a_unit_builds_the_end_of_its_own_temporary_price(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let next = w.next(None).await;
    let alone = w.temporary(None, "5", (START, END)).await;
    let cancel = w.cancel(&next).await;
    w.apply(&[&alone[0], &cancel]).await;
    w.sells(
        None,
        [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
        "one unit",
    )
    .await;
    let made = w.made(&[]).await;
    assert_eq!(made.len(), 1, "{made:?}");
    assert_eq!(w.row(&alone[0]).await["paired_price_id"], made[0]["id"]);
}

/// The refusal of a change or a price that would take return `back` away (D-566), and its reasons.
fn stays(back: &str, promo: &str, why: &str) -> String {
    format!(
        "price {back} is the return of temporary price {promo} and would go with this, but {why}"
    )
}
const BOUND: &str = "a consumer's binding names it";
const NAMED: &str = "a pending change names it: withdraw that change first";
const TWICE: &str = "another draft of the unit names it: take one of the two out of the unit";
/// The first words of the refusal of a return's cancel (D-566), and its two ways out.
fn fixed(back: &str, promo: &str) -> String {
    format!(
        "price {back} is the return of temporary price {promo} and ends it on {END}, so it is not \
         cancelled alone"
    )
}
const SCHEDULE: &str = "schedule an ordinary price with eligibility all that starts on";
const WITH_IT: &str = "which takes this price with it";

/// A return is not cancelled while its temporary price stands: the refusal says what can be done
/// instead. Both are cancelled in one unit.
pub async fn a_return_is_cancelled_only_without_its_temporary_price(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let answer = w.try_change(&back, "cancel", json!({})).await;
    refused(&answer, 400, "TEMPORARY_PRICE_FIXED");
    says(&answer, &fixed(&back, &promo));
    says(&answer, &format!("{SCHEDULE} {END}, which takes its place"));
    says(
        &answer,
        &format!("or cancel temporary price {promo}, {WITH_IT}"),
    );
    // One unit of both. The door judges the return beside the author's draft cancel of its
    // temporary price; the submit of the return's cancel alone still refuses it.
    let first = w.cancel(&promo).await;
    let second = w.cancel(&back).await;
    let alone = w.publish(&[&second]).await;
    refused(&alone, 400, "TEMPORARY_PRICE_FIXED");
    says(&alone, &fixed(&back, &promo));
    w.apply(&[&first, &second]).await;
    for id in [&promo, &back] {
        assert_eq!(w.row(id).await["state"], "cancelled");
    }
    w.sells(None, [Some("10"); 5], "no temporary price is left")
        .await;
}

/// The refusal offers only a way that works: no cancel of a temporary price that has started, and
/// no price on a day inside an outer temporary window (D-406).
pub async fn the_refusal_of_a_returns_cancel_offers_only_what_works(open: impl AsyncFn() -> World) {
    let violation = |answer: &super::Answer| answer.1["context"].to_string();
    // The temporary price has started.
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    w.set_day("2031-02-10");
    let answer = w.try_change(&back, "cancel", json!({})).await;
    says(&answer, &fixed(&back, &promo));
    says(&answer, SCHEDULE);
    assert!(!violation(&answer).contains(WITH_IT), "{}", answer.1);
    // A nested return: its day is inside the outer temporary window.
    for started in [false, true] {
        let w = open().await;
        w.earlier(None).await;
        w.put(None, "7", "2031-01-15", Some(LATER)).await;
        let (promo, back) = w.pair(None).await;
        if started {
            w.set_day("2031-02-10");
        }
        let answer = w.try_change(&back, "cancel", json!({})).await;
        says(&answer, &fixed(&back, &promo));
        assert!(!violation(&answer).contains(SCHEDULE), "{}", answer.1);
        // An end of the temporary price works also after it started.
        says(&answer, &end_it(&promo));
        if started {
            assert!(!violation(&answer).contains(WITH_IT), "{}", answer.1);
        } else {
            says(
                &answer,
                &format!("cancel temporary price {promo}, {WITH_IT}"),
            );
        }
        // A pending change that names the temporary price blocks its end and its cancel.
        let (s, pending) = w
            .try_change(&promo, "end", json!({"effective_to": END}))
            .await;
        assert_eq!(s, 201, "{pending}");
        w.submit(&[&text(&pending["id"])]).await;
        let answer = w.try_change(&back, "cancel", json!({})).await;
        says(&answer, &fixed(&back, &promo));
        for way in [SCHEDULE, WITH_IT, "end temporary price"] {
            assert!(!violation(&answer).contains(way), "{way}: {}", answer.1);
        }
        says(&answer, "it stays while that temporary price stands");
    }
    // Two temporary prices end on the return's day: the cancel or the end of one of them leaves the
    // return to the other, so neither is offered, and the price on that day is.
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let other = w.put(None, "4", "2031-02-10", Some(END)).await;
    let answer = w.try_change(&back, "cancel", json!({})).await;
    refused(&answer, 400, "TEMPORARY_PRICE_FIXED");
    says(&answer, &fixed(&back, &other[0]));
    says(&answer, &format!("{SCHEDULE} {END}, which takes its place"));
    for way in [WITH_IT, "end temporary price"] {
        assert!(!violation(&answer).contains(way), "{way}: {}", answer.1);
    }
    assert!(!violation(&answer).contains(&promo), "{}", answer.1);
}

/// The way out of `TEMPORARY_PRICE_FIXED` that empties the day (D-566): end the temporary price,
/// then cancel its return.
fn end_it(promo: &str) -> String {
    format!(
        "end temporary price {promo} on {END} or earlier, in this unit or before it, and then \
         cancel this price"
    )
}

/// A temporary draft's dates move (D-443) onto an approved price that stands on the new end: the
/// return is deleted and the temporary price stands alone.
pub async fn a_temporary_draft_moves_onto_an_approved_price(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    w.next(None).await;
    let pair = w.temporary(None, "5", (START, "2031-02-20")).await;
    assert_eq!(pair.len(), 2);
    let (s, b) = w.patch(&pair[0], json!({"temporary_until": END})).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["paired_price_id"], Value::Null, "the next price ends it");
    w.apply(&[&pair[0]]).await;
    w.sells(
        None,
        [Some("10"), Some("5"), Some("5"), Some("12"), Some("12")],
        "alone",
    )
    .await;
}

/// The same onto a draft that stands on the new end: the pair moves whole, and the unit of all
/// three applies.
pub async fn a_temporary_draft_moves_onto_a_draft_price(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let next = w.draft(None, "12", END).await;
    let pair = w.temporary(None, "5", (START, "2031-02-20")).await;
    let (s, b) = w.patch(&pair[0], json!({"temporary_until": END})).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["paired_price_id"], pair[1]);
    assert_eq!(w.row(&pair[1]).await["effective_from"], END);
    w.apply(&[&pair[0], &pair[1], &next]).await;
    assert_eq!(w.row(&pair[1]).await["state"], "cancelled");
    w.sells(
        None,
        [Some("10"), Some("5"), Some("5"), Some("12"), Some("12")],
        "one unit",
    )
    .await;
}

/// An ordinary draft moves from the day after onto the return's start and takes its place.
pub async fn an_ordinary_draft_moves_onto_a_returns_start(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (_, back) = w.pair(None).await;
    let next = w.draft(None, "12", AFTER).await;
    let (s, b) = w.patch(&next, json!({"effective_from": END})).await;
    assert_eq!(s, 200, "{b}");
    w.apply(&[&next]).await;
    assert_eq!(w.row(&back).await["state"], "cancelled");
}

/// What a price takes the place of is part of what the reviewer approves: a return approved under
/// a pending price refreshes its unit, and the next vote sees the return it displaces.
pub async fn a_return_approved_under_a_pending_price_refreshes_its_unit(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let next = w.draft(None, "12", END).await;
    let unit = w.submit(&[&next]).await;
    let content = &unit["snapshot"]["prices"][0]["after"];
    assert!(
        content.get("displaces_price_ids").is_none(),
        "a price that displaces nothing keeps the content it always had: {content}"
    );
    let (_, back) = w.pair(None).await;
    refused(&w.approve(&unit).await, 400, "UNIT_STALE");
    let (s, card, _) =
        w.f.call(
            "GET",
            &format!("/approval-units/{}", text(&unit["id"])),
            json!({}),
            None,
            None,
        )
        .await;
    assert_eq!(s, 200, "{card}");
    assert_eq!(
        card["snapshot"]["prices"][0]["after"]["displaces_price_ids"],
        json!([back]),
        "{card}"
    );
    let (s, b) = w.approve_at(&unit, 2).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(w.row(&back).await["state"], "cancelled");
    assert_eq!(w.rate(None, LAST).await.as_deref(), Some("5"));
    assert_eq!(w.rate(None, EVE).await.as_deref(), Some("10"));
    assert_eq!(w.rate(None, END).await.as_deref(), Some("12"));
}

// ------------------------------------------------------------------ what comes back on the day

// ------------------------------------------------------------------ a return and its own price

/// The cancel of a temporary price takes its return with it, so the return does not bring the
/// earlier price back over a price that was scheduled since. The reviewer reads it in the
/// listing and in the unit, and the event lists it.
pub async fn the_cancel_of_a_temporary_price_takes_its_return(open: impl AsyncFn() -> World) {
    for dim in CHAINS {
        let w = open().await;
        let first = w.earlier(dim).await;
        let (promo, back) = w.pair(dim).await;
        let change = w.cancel(&promo).await;
        let (s, listing, _) =
            w.f.call(
                "GET",
                &format!("/price-books/{}/publish-changes", w.book),
                json!({}),
                None,
                None,
            )
            .await;
        assert_eq!(s, 200, "{listing}");
        assert_eq!(listing["prices"][0]["displaces_price_ids"], json!([back]));
        let unit = w.submit(&[&change]).await;
        let content = &unit["snapshot"]["prices"][0]["after"];
        assert_eq!(content["displaces_price_ids"], json!([back]), "{content}");
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        for id in [&promo, &back] {
            let row = w.row(id).await;
            assert_eq!(row["state"], "cancelled");
            assert_eq!(row["cancelled_by_unit_id"], unit["id"]);
        }
        announced(
            w.announced(&text(&unit["id"])).await,
            &[
                (&first, "2031-01-01", None, "approved"),
                (&promo, START, Some(END), "cancelled"),
                (&back, END, None, "cancelled"),
            ],
        );
        // A price scheduled into the freed window is not undone on the day the promotion ended.
        w.put(dim, "20", "2031-02-10", None).await;
        assert_eq!(
            w.rates(dim, &[EVE, "2031-02-10", LAST, END, "2031-06-01"])
                .await,
            ["10", "20", "20", "20", "20"]
        );
    }
}

// ------------------------------------------------------------------ what the reviewer reads

fn item<'a>(unit: &'a Value, id: &str) -> &'a Value {
    unit["snapshot"]["prices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["price_id"] == id)
        .unwrap_or_else(|| panic!("{id} is not an item: {unit}"))
}

/// The one entry of a content's `restores`: what a temporary price gets on its end, with the keys that
/// the served contract names.
#[track_caller]
fn restored(content: &Value) -> &Value {
    let all = content["restores"]
        .as_array()
        .unwrap_or_else(|| panic!("restores: {content}"));
    assert_eq!(all.len(), 1, "{content}");
    typed::<dto::PricingRestoredReturnDto>(&all[0]);
    &all[0]
}
/// `served` has exactly the keys of the served schema `T`: the snapshot is stored JSON, so nothing else
/// holds the two together.
#[track_caller]
fn typed<T: utoipa::PartialSchema>(served: &Value) {
    let schema = serde_json::to_value(T::schema()).unwrap();
    let keys = |value: &Value| -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(keys(served), keys(&schema["properties"]), "{served}");
}

/// The content of a cancel names the price that comes back and its money, and a later price of the
/// same unit follows that price, not the temporary one.
pub async fn the_reviewer_of_a_cancel_reads_what_comes_back(open: impl AsyncFn() -> World) {
    for paired in [true, false] {
        let w = open().await;
        let first = w.earlier(None).await;
        let (promo, next) = if paired {
            let (promo, _) = w.pair(None).await;
            (promo, w.next(None).await)
        } else {
            let next = w.next(None).await;
            (w.put(None, "5", START, Some(END)).await.remove(0), next)
        };
        let cancel = w.cancel(&next).await;
        let later = w.draft(None, "15", LATER).await;
        let unit = w.submit(&[&cancel, &later]).await;
        let content = &item(&unit, &cancel)["after"];
        let back = restored(content);
        assert_eq!(back["temporary_price_id"], promo, "{content}");
        assert_eq!(back["price_id"], first, "{content}");
        assert_eq!(back["price"], json!({"rate": "10"}));
        assert_eq!(back["effective_from"], END);
        assert_eq!(back["effective_to"], Value::Null, "no end of its own");
        let before = &item(&unit, &later)["before"];
        assert_eq!(
            before["price"],
            json!({"rate": "10"}),
            "10 becomes 15: {before}"
        );
        assert_eq!(before["effective_from"], END);
        assert_eq!(before["price_id"], Value::Null, "not made yet");
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        w.sells(
            None,
            [Some("10"), Some("5"), Some("5"), Some("10"), Some("10")],
            "as the unit said",
        )
        .await;
        assert_eq!(w.rate(None, LATER).await.as_deref(), Some("15"));
    }
}

/// The money that comes back is part of what the approver approves: a price scheduled meanwhile
/// changes it, so the unit is refreshed first.
pub async fn the_money_that_comes_back_is_approved_content(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let next = w.next(None).await;
    w.put(None, "5", START, Some(END)).await;
    let cancel = w.cancel(&next).await;
    let unit = w.submit(&[&cancel]).await;
    let newer = w.put(None, "50", "2031-01-15", None).await;
    refused(&w.approve(&unit).await, 400, "UNIT_STALE");
    let (s, card, _) =
        w.f.call(
            "GET",
            &format!("/approval-units/{}", text(&unit["id"])),
            json!({}),
            None,
            None,
        )
        .await;
    assert_eq!(s, 200, "{card}");
    let back = restored(&item(&card, &cancel)["after"]);
    assert_eq!(back["price_id"], newer[0], "{card}");
    assert_eq!(back["price"], json!({"rate": "50"}));
    let (s, b) = w.approve_at(&unit, 2).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(w.rate(None, END).await.as_deref(), Some("50"));
}

/// When nothing is in force on the day, the content says that too: the temporary price is closed
/// there, with no price. A cancel that ends nothing keeps the content it always had.
pub async fn the_reviewer_reads_that_nothing_comes_back(open: impl AsyncFn() -> World) {
    let w = open().await;
    let dim = Some("us");
    w.earlier(None).await;
    let next = w.next(dim).await;
    let promo = w.put(dim, "5", START, Some(END)).await.remove(0);
    let plain = w.put(None, "11", LATER, None).await;
    let (one, two) = (w.cancel(&next).await, w.cancel(&plain[0]).await);
    let unit = w.submit(&[&one, &two]).await;
    let content = &item(&unit, &one)["after"];
    let closed = restored(content);
    assert_eq!(closed["temporary_price_id"], promo, "{content}");
    assert_eq!(closed["effective_from"], END);
    for empty in ["price_id", "price", "effective_to"] {
        assert_eq!(closed[empty], Value::Null, "{empty}: {content}");
    }
    let content = item(&unit, &two)["after"].as_object().unwrap().clone();
    for absent in ["restores", "displaces_price_ids", "ends_restored"] {
        assert!(!content.contains_key(absent), "{absent}: {content:?}");
    }
    let (s, b) = w.approve(&unit).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(w.row(&promo).await["closed_explicitly"], true);
}

// ------------------------------------------------------------------ a price for new sales

/// After a temporary price for new sales the return is for new sales too, and no renewal stays on
/// it: a holder of the earlier price never leaves that price, and a holder of the promotion binds
/// as a signup does on its end (D-420). So a price for new sales takes its place.
pub async fn a_price_for_new_sales_follows_a_promotion_for_new_sales(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    let held = w.earlier(None).await;
    let (s, b) = w
        .post(
            &format!("/price-book-entries/{}/prices", w.entry),
            json!({"price": {"rate": "5"}, "eligibility": "new", "effective_from": START, "temporary_until": END}),
        )
        .await;
    assert_eq!(s, 201, "{b}");
    let pair = super::ids(&b);
    w.apply(&[&pair[0], &pair[1]]).await;
    assert_eq!(w.row(&pair[1]).await["eligibility"], "new");
    let (s, b) = w.for_new(END).await;
    assert_eq!(s, 201, "{b}");
    w.apply(&[&super::ids(&b)[0]]).await;
    assert_eq!(w.row(&pair[1]).await["state"], "cancelled");
    assert_eq!(w.rate(None, END).await.as_deref(), Some("12"), "a signup");
    let earlier = w.binding(None, END, Some(&held)).await;
    assert_eq!(earlier["price_id"], held, "a holder of the earlier price");
    let promo = w.binding(None, END, Some(&pair[0])).await;
    assert_eq!(
        promo["price"]["rate"], "12",
        "the promotion is over for its holder"
    );
}

// ------------------------------------------------------------------ what a cancel gives back

/// An earlier price ended explicitly (D-521) on a day after a later start: the cancel of that start
/// gives the end back from its record, so the earlier price sells until it again, and the reviewer
/// reads which end moves. The start may be an ordinary price or a temporary price, whose return
/// goes with it. A start that has begun is not cancelled, so no day that is over changes.
pub async fn a_cancel_gives_a_cut_explicit_end_back(open: impl AsyncFn() -> World) {
    let days = [EVE, START, LAST, "2031-03-31", LATER];
    for paired in [false, true] {
        let w = open().await;
        let first = w.earlier_ended(None).await;
        let (start, back) = if paired {
            let (promo, back) = w.pair(None).await;
            (promo, Some(back))
        } else {
            (w.put(None, "20", START, None).await.remove(0), None)
        };
        assert_eq!(w.row(&first).await["effective_to"], START, "cut");
        let cancel = w.cancel(&start).await;
        let unit = w.submit(&[&cancel]).await;
        let content = &item(&unit, &cancel)["after"];
        assert_eq!(
            content["ends_restored"],
            json!([{"price_id": first, "effective_to": LATER}]),
            "{content}"
        );
        typed::<dto::PricingRestoredEndDto>(&content["ends_restored"][0]);
        match &back {
            Some(back) => assert_eq!(content["displaces_price_ids"], json!([back])),
            None => assert!(content.get("displaces_price_ids").is_none(), "{content}"),
        }
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(
            w.rates(None, &days).await,
            ["10", "10", "10", "10", "-"],
            "paired: {paired}"
        );
        let row = w.row(&first).await;
        assert_eq!(row["effective_to"], LATER);
        assert_eq!(row["closed_explicitly"], true);
        let event = w.announced(&text(&unit["id"])).await;
        assert!(
            event.contains(&(
                first.clone(),
                "2031-01-01".into(),
                Some(LATER.into()),
                "approved".into()
            )),
            "{event:?}"
        );
    }
    for today in ["2031-02-15", "2031-04-15"] {
        let w = open().await;
        let first = w.earlier_ended(None).await;
        let start = w.put(None, "20", START, None).await.remove(0);
        w.set_day(today);
        refused(
            &w.try_change(&start, "cancel", json!({})).await,
            409,
            "PRICE_NOT_SCHEDULED",
        );
        assert_eq!(w.row(&first).await["effective_to"], START, "{today}");
    }
}

// ------------------------------------------------------------------ no day loses its price

/// The days of the fixture window and after: before the temporary price, inside it, after an
/// operator's early end of it, its last day, its end, the day after and long after.
const WHOLE: [&str; 7] = [EVE, START, "2031-02-20", LAST, END, AFTER, "2031-06-01"];

/// A binding or a pending change that names a return that would go with a change refuses
/// the change with its code, and the detail names that return and what to do.
pub async fn a_refusal_about_a_return_that_goes_names_it(open: impl AsyncFn() -> World) {
    let bound = |back: &str, promo: &str| stays(back, promo, BOUND);
    let pending = |back: &str, promo: &str| stays(back, promo, NAMED);
    // A binding: at the cancel door, then at apply.
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    w.bind(&back).await;
    let door = w.try_change(&promo, "cancel", json!({})).await;
    refused(&door, 409, "PRICE_BOUND");
    says(&door, &bound(&back, &promo));
    let w2 = open().await;
    w2.earlier(None).await;
    let (promo2, back2) = w2.pair(None).await;
    let drafted = w2.cancel(&promo2).await;
    let unit = w2.submit(&[&drafted]).await;
    w2.bind(&back2).await;
    let late = w2.approve(&unit).await;
    refused_at_apply(&late, "PRICE_BOUND");
    says(&late, &bound(&back2, &promo2));
    // The price that would take its place.
    let place = w.try_draft(None, "12", END, None).await;
    refused(&place, 409, "PRICE_BOUND");
    says(&place, &bound(&back, &promo));
    // The cancel of the price the return brings back.
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let drafted = w.cancel(&first).await;
    w.bind(&back).await;
    let submit = w.publish(&[&drafted]).await;
    refused(&submit, 409, "PRICE_BOUND");
    says(&submit, &stays(&back, &promo, BOUND));
    // A pending change of another unit: at the door and at submit.
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let drafted = w.cancel(&promo).await;
    let (s, end) = w
        .try_change(&back, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.submit(&[&text(&end["id"])]).await;
    let door = w.try_change(&promo, "cancel", json!({})).await;
    refused(&door, 409, "PRICE_CHANGE_PENDING");
    says(&door, &pending(&back, &promo));
    let submit = w.publish(&[&drafted]).await;
    refused(&submit, 409, "PRICE_CHANGE_PENDING");
    says(&submit, &pending(&back, &promo));
}

// ------------------------------------------------------------------ an operator's stop holds

/// A unit numbers the return it builds after every row of the entry. When another writer takes that
/// number first, the whole unit rolls back as contention, and the same unit applies afterwards.
pub async fn a_taken_number_of_a_new_return_is_contention(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, _) = w.pair(None).await;
    let next = w.next(None).await;
    let cancel = w.cancel(&next).await;
    let rows = w.rows().await;
    w.rival(true).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 409, "UNIT_CONTENDED");
    assert_eq!(w.rows().await, rows, "nothing is written");
    w.rival(false).await;
    w.apply(&[&cancel]).await;
    let made = w.made(&[]).await;
    assert_eq!(made.len(), 1, "{made:?}");
    assert_eq!(made[0]["paired_price_id"], promo);
    assert_eq!(made[0]["version_no"], rows.len() + 1);
}

/// What a chain sells after short sequences of units, each row through the doors: what it shows, the
/// units (`;` between them), and the rate on some days (`-`: no price). P0 sells 10 from 01-01.
///
/// A unit is its drafts with ` + ` between them, and ` on DAY` for a common date. `T 5 02-01..03-01`
/// is a temporary price T at 5, `P 12 03-01` an ordinary one, and `new` after either makes it a price
/// for new sales only; `xT` cancels T, `!T 03-01` ends it, and `T.r` is the return that stands on its
/// end. `today 02-05` moves the clock. A rate `P@03-05=10` is what a subscription pinned on P pays
/// that day. `price_chain_search.rs` tries every short sequence in memory; these are the ones that
/// reviews and reports named.
const SEQUENCES: &[(&str, &str, &str)] = &[
    (
        "a price from the day after leaves one day of the return",
        "T 5 02-01..03-01; P 12 03-02",
        "02-28=5 03-01=10 03-02=12",
    ),
    (
        "the return comes back as often as it goes",
        "T 5 02-01..03-01; P 12 03-01; xP; Q 14 03-01; xQ",
        "02-28=5 03-01=10",
    ),
    (
        "a price on the end of a temporary price that stood alone",
        "P 12 03-01; T 5 02-01..03-01; xP",
        "02-28=5 03-01=10 06-01=10",
    ),
    (
        "back to back, each ended by the next start",
        "P 12 03-01; A 5 02-01..03-01; B 6 01-15..02-01; xP",
        "01-20=6 02-15=5 03-01=10",
    ),
    (
        "two ends in one unit",
        "T 5 02-01..03-01; P 12 03-01; Q 14 06-01; A 6 05-01..06-01; xQ + xP",
        "02-28=5 03-01=10 05-31=6 06-01=10",
    ),
    (
        "the newer price comes back",
        "T 5 02-01..03-01; P 12 03-01; N 20 01-20; xP",
        "02-28=5 03-01=20",
    ),
    (
        "the price a pair returns to goes with another in its place",
        "T 5 02-01..03-01; xP0; N 11 01-02",
        "01-31=11 02-28=5 03-01=11",
    ),
    (
        "two temporary prices with one end",
        "T 5 02-01..03-01; I 4 02-10..03-01; xT; xI",
        "02-20=10 03-01=10",
    ),
    (
        "an outer temporary price goes, the nested one stays",
        "O 7 01-15..04-01; T 5 02-01..03-01; xO",
        "01-20=10 02-15=5 03-01=10 04-01=10",
    ),
    (
        "the same with the outer return",
        "O 7 01-15..04-01; T 5 02-01..03-01; xO + xO.r",
        "01-20=10 02-15=5 03-01=10 04-01=10",
    ),
    (
        "an ended temporary price gets its day back",
        "T 5 02-01..03-01; !T 02-15; P 12 03-01; xP",
        "02-10=5 02-20=- 03-01=10",
    ),
    (
        "an ended temporary price frees its return",
        "T 5 02-01..03-01; !T 03-01; xT.r",
        "02-28=5 03-01=- 06-01=-",
    ),
    (
        "a nested temporary price leaves the return of an ended one",
        "T 5 02-01..03-01; !T 03-01; I 4 02-10..03-01; xI",
        "02-20=5 03-01=10",
    ),
    (
        "a return keeps the end its money had",
        "!P0 04-01; T 5 02-01..03-01; C 15 03-15; !P0 01-20; xC",
        "01-25=- 02-28=5 03-20=10 04-01=-",
    ),
    // An operator's stop of a return.
    (
        "an end on a displaced return stays",
        "T 5 02-01..03-01; !T.r 04-01; P 12 03-01; xP",
        "03-01=10 03-31=10 04-01=-",
    ),
    (
        "an end on a return that another temporary price holds",
        "T 5 02-01..03-01; I 4 02-10..03-01; !T.r 04-01; P 12 03-01; xT; xP",
        "02-15=4 03-31=10 04-01=-",
    ),
    (
        "a later temporary price does not lift a stop",
        "T 5 02-01..03-01; !T 03-01; xT.r; L 6 03-01..03-10",
        "02-28=5 03-05=6 03-10=-",
    ),
    (
        "nor one that started before the stop",
        "T 5 02-01..03-01; !T 03-01; xT.r; L 6 02-20..03-10",
        "02-10=5 03-05=6 03-10=-",
    ),
    (
        "a pair that operators cancelled in one unit",
        "T 5 02-01..03-01; !T.r 04-01; xT + xT.r",
        "02-15=10 03-01=10 06-01=10",
    ),
    (
        "a built return and its temporary price cancelled together",
        "T 5 02-01..03-01; !T.r 04-01; P 12 03-01; xP; xT + xT.r",
        "02-15=10 03-01=10 06-01=10",
    ),
    (
        "a cancelled return of two temporary prices, one of which stays",
        "T 5 02-01..03-01; I 4 02-10..03-01; !I 03-01; xT; xT.r",
        "02-05=10 02-15=4 03-01=-",
    ),
    (
        "a stop names one price",
        "T 5 02-01..03-01; N 20 01-15; !T 03-01; xT.r",
        "02-28=5 03-01=20",
    ),
    // A stop does not reach a later temporary price that stood.
    (
        "the first return cancelled",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T 03-01; xT.r",
        "03-05=- 03-15=6 03-20=10",
    ),
    (
        "the later pair published first",
        "L 6 03-10..03-20; T 5 02-01..03-01; !T 03-01; xT.r",
        "03-05=- 03-15=6 03-20=10",
    ),
    (
        "the later pair in the unit of the stop",
        "T 5 02-01..03-01; !T 03-01; L 6 03-10..03-20 + xT.r",
        "03-05=- 03-15=6 03-20=10",
    ),
    (
        "the later pair moved into place by a common date",
        "T 5 02-01..03-01; !T 03-01; L 6 05-10..05-20 + xT.r on 03-10",
        "03-05=- 03-15=6 03-20=10",
    ),
    (
        "a price on the later end before the stop",
        "T 5 02-01..03-01; L 6 03-10..03-20; N 12 03-20; !T 03-01; xT.r; xN",
        "03-05=- 03-15=6 03-20=10",
    ),
    (
        "a price on the later end after the stop",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T 03-01; xT.r; N 12 03-20; xN",
        "03-05=- 03-15=6 03-20=10",
    ),
    // Only a later temporary price whose return sold the stopped money lifts a stop.
    (
        "a later temporary price that a price on its end ended",
        "T 5 02-01..03-01; N 12 04-01; L 6 03-10..04-01; !T 03-01 + xT.r; xN",
        "03-05=- 03-15=6 04-05=-",
    ),
    (
        "a later temporary price whose return sold a newer price",
        "T 5 02-01..03-01; N 12 03-05; L 6 03-10..03-20; !T 03-01 + xT.r; xN",
        "03-02=- 03-15=6 03-25=-",
    ),
    (
        "a nested temporary price whose return sold the outer one",
        "T 5 02-01..03-01; O 7 04-01..05-01; I 6 04-05..04-10; !T 03-01 + xT.r; xO",
        "03-05=- 04-07=6 04-15=- 05-05=-",
    ),
    (
        "a later return that its own unit's price displaced lifts nothing",
        "T 5 02-01..03-01; L 6 03-10..03-20 + P 12 03-20; !T 03-01 + xT.r; xP",
        "03-05=- 03-15=6 03-25=- P0@03-25=- L@03-25=-",
    ),
    (
        "a return built in the unit of the stop lifts nothing",
        "A 5 02-01..02-10; B 6 03-01..04-01; C 7 03-15..04-01 new; !A 02-10 + xA.r; xB",
        "02-15=- 03-10=- 03-20=7 04-05=-",
    ),
    (
        "a later temporary price cancelled and published again after the stop",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T 03-01 + xT.r; xL + M 7 03-11..03-20",
        "03-05=- 03-15=7 03-25=-",
    ),
    (
        "a new temporary price with the end of an earlier one",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T 03-01; xT.r; xL; M 7 03-05..03-20",
        "03-01=- 03-15=7 03-20=-",
    ),
    (
        "a stop in the middle of a row",
        "A 5 01-11..01-15; B 5 02-11..02-15; C 5 03-11..03-15; !B.r 03-01; xA",
        "01-12=10 02-20=10 03-05=- 03-12=5 03-20=10",
    ),
    (
        "a stop that went with its pair stays gone",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T.r 03-05; xT + xT.r; M 7 02-20..03-01; N 12 03-20; xN",
        "02-22=7 03-04=10 03-05=10 03-15=6 03-20=10",
    ),
    (
        "a newer price behind the stop goes",
        "T 5 02-01..03-01; N 20 01-20; L 6 03-10..03-20; !T 03-01 + xT.r; xN",
        "02-28=5 03-05=- 03-15=6 03-20=10",
    ),
    // One unit that moves a temporary price.
    (
        "a moved temporary price in front of an ended price",
        "!P0 05-01; T 5 03-01..03-10; xT + M 6 02-01..02-10",
        "01-31=10 02-05=6 02-10=10 04-30=10 05-01=-",
    ),
    (
        "a pair that is gone ends no other return",
        "T 5 02-01..03-01; F 6 01-20..02-01; L 7 03-10..03-20; !L 03-20 + xL.r; xT",
        "01-25=6 02-15=10 03-05=10 03-15=7 03-20=-",
    ),
    // An end applied between a draft and its publish ([`the_end_of_the_money_reaches_a_draft`]), and
    // what stays as it is (D-566, known behaviour).
    (
        "an end before the temporary price does not reach its return",
        "T 5 02-01..03-01; !P0 01-20",
        "01-25=- 02-28=5 03-01=10",
    ),
    (
        "nor an end of an outer temporary price before a pair inside it",
        "O 7 01-15..04-01; I 5 02-10..03-01; !O 02-05",
        "02-07=- 02-15=5 03-15=7 04-05=10",
    ),
    (
        "so the price does not come back when that return goes",
        "T 5 02-01..03-01; !P0 01-20; P 12 03-01; xP",
        "01-25=- 02-28=5 03-01=-",
    ),
    (
        "a later return brings back the price that stood when it was published",
        "T 5 02-01..03-01; P 12 03-01; L 6 04-01..04-10",
        "03-15=12 04-05=6 04-10=12",
    ),
    (
        "also when the order of the two was the other one",
        "T 5 02-01..03-01; L 6 04-01..04-10; P 12 03-01",
        "03-15=12 04-05=6 04-10=12",
    ),
];
/// A day of 2031 from its month and day.
fn on(day: &str) -> String {
    format!("2031-{day}")
}
/// The id of each `{T}` in `words`: of price T, or for `{T.r}` of the return that stands on its end.
async fn named(
    w: &World,
    words: &str,
    names: &BTreeMap<String, (String, Option<String>)>,
) -> String {
    let mut out = words.to_owned();
    while let Some((head, rest)) = out.split_once('{') {
        let (name, tail) = rest.split_once('}').unwrap();
        let id = match name.strip_suffix(".r") {
            Some(promo) => w.returns_on(names[promo].1.as_ref().unwrap()).await,
            None => names[name].0.clone(),
        };
        out = format!("{head}{id}{tail}");
    }
    out
}
/// Publish one unit of [`SEQUENCES`]. `names` are the prices so far, each with its end when it is a
/// temporary one. A unit with `=> CODE: words` is refused 400 with that code and a detail that holds
/// each of the words between ` | ` ([`named`]); its drafts are deleted, and nothing else changes.
async fn unit_of(w: &World, unit: &str, names: &mut BTreeMap<String, (String, Option<String>)>) {
    if let Some(day) = unit.strip_prefix("today ") {
        w.set_day(&on(day));
        return;
    }
    let (unit, refusal) = match unit.split_once(" => ") {
        Some((unit, refusal)) => (unit, Some(refusal)),
        None => (unit, None),
    };
    let (drafts, common) = match unit.split_once(" on ") {
        Some((drafts, day)) => (drafts, Some(on(day))),
        None => (unit, None),
    };
    let mut drafted = Vec::new();
    for draft in drafts.split(" + ") {
        let words: Vec<&str> = draft.split(' ').collect();
        let (s, b) = if let Some(change) = words[0].strip_prefix(['x', '!']) {
            let target = match change.strip_suffix(".r") {
                Some(promo) => w.returns_on(names[promo].1.as_ref().unwrap()).await,
                None => names[change].0.clone(),
            };
            match words.get(1) {
                Some(day) => {
                    let body = json!({"effective_to": on(day)});
                    w.try_change(&target, "end", body).await
                }
                None => w.try_change(&target, "cancel", json!({})).await,
            }
        } else {
            let (from, until) = match words[2].split_once("..") {
                Some((from, until)) => (from, Some(on(until))),
                None => (words[2], None),
            };
            let eligibility = words.get(3).copied().unwrap_or("all");
            let answer = w
                .try_price(None, words[1], (&on(from), until.as_deref()), eligibility)
                .await;
            if answer.0 == 201 {
                let id = text(&answer.1["items"][0]["id"]);
                names.insert(words[0].to_owned(), (id, until));
            }
            answer
        };
        assert_eq!(s, 201, "{draft}: {b}");
        match b["items"].as_array() {
            Some(items) => drafted.extend(items.iter().map(|i| text(&i["id"]))),
            None => drafted.push(text(&b["id"])),
        }
    }
    let mut body = json!({"price_ids": drafted});
    if let Some(common) = common {
        body["common_effective_date"] = json!(common);
    }
    let path = format!("/price-books/{}/publish-changes", w.book);
    let answer = w.post(&path, body).await;
    let Some(refusal) = refusal else {
        assert_eq!(
            (answer.0, &answer.1["applied"]),
            (201, &json!(true)),
            "{unit}: {}",
            answer.1
        );
        return;
    };
    let (code, words) = refusal
        .split_once(": ")
        .map_or((refusal, None), |(code, words)| (code, Some(words)));
    refused(&answer, 400, code);
    for words in words.into_iter().flat_map(|words| words.split(" | ")) {
        says(&answer, &named(w, words, names).await);
    }
    w.discard(&drafted).await;
}
/// Every row of [`SEQUENCES`].
pub async fn each_sequence_sells_what_is_owed(open: impl AsyncFn() -> World) {
    each_row(open, SEQUENCES).await;
}
/// Run every row of `rows` ([`SEQUENCES`] tells how to read one) and fail with each that differs, or
/// whose units leave a return and its temporary price that do not name each other.
async fn each_row(open: impl AsyncFn() -> World, rows: &[(&str, &str, &str)]) {
    let mut wrong = Vec::new();
    for (what, units, sells) in rows {
        let w = open().await;
        let mut names = BTreeMap::from([("P0".to_owned(), (w.earlier(None).await, None))]);
        for unit in units.split("; ") {
            unit_of(&w, unit, &mut names).await;
            if let Some(fault) = w.unpaired().await {
                wrong.push(format!("{what}\n  {units}\n  after {unit}: {fault}"));
                break;
            }
        }
        let mut sold = Vec::new();
        for check in sells.split(' ') {
            let (day, _) = check.split_once('=').unwrap();
            let (holder, day) = match day.split_once('@') {
                Some((name, day)) => (Some(name), day),
                None => (None, day),
            };
            let pin = match holder {
                Some(name) => Some(match name.strip_suffix(".r") {
                    Some(promo) => w.returns_on(names[promo].1.as_ref().unwrap()).await,
                    None => names[name].0.clone(),
                }),
                None => None,
            };
            let binding = w.binding(None, &on(day), pin.as_deref()).await;
            let rate = binding["price"]["rate"].as_str().unwrap_or("-");
            sold.push(format!("{}={rate}", check.split_once('=').unwrap().0));
        }
        if sold.join(" ") != *sells {
            wrong.push(format!(
                "{what}\n  {units}\n  {sells}\n  sold {}",
                sold.join(" ")
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An operator's stop of a return (D-566) is a recorded end of what the chain sells for new sales
/// after a temporary price, never an end of the earlier price itself: what a subscription pinned on
/// another price pays does not change, and a later return that copied the stopped one stays as it is.
/// Main pays each holder the same on every day asked here, except on the days that a newer price
/// published in front of the pair sells after the stop (the first row, and the 03-05 of the rows with
/// N): the stop names only the money that the return sold, so that price sells there, where main
/// sells nothing.
const PINNED: &[(&str, &str, &str)] = &[
    (
        "a newer price for new sales in front, a stop by an end and a cancel",
        "T 5 02-01..03-01; N 20 01-20 new; !T 03-01; xT.r",
        "01-25=20 03-05=20 P0@01-25=10 P0@02-15=10 P0@03-05=10 P0@06-01=10 T@03-05=20",
    ),
    (
        "the same with an end of the return",
        "T 5 02-01..03-01; N 20 01-20 new; !T.r 04-01",
        "03-05=10 04-05=- P0@01-25=10 P0@03-05=10 P0@04-05=10 T@03-05=10 T@04-05=-",
    ),
    (
        "the same with a later return that brings P0 back",
        "T 5 02-01..03-01; L 6 03-10..03-20; N 20 01-20 new; !T.r 03-05",
        "03-07=- 03-15=6 03-25=10 P0@02-15=10 P0@03-07=10 P0@03-15=10 P0@03-25=10",
    ),
    (
        "and a unit that does not touch the stop",
        "T 5 02-01..03-01; N 20 01-20 new; !T.r 04-01; Z 30 06-01",
        "04-05=- 06-05=30 P0@03-05=10 P0@04-05=10 P0@06-05=10",
    ),
    (
        "a promotion for new sales, its return ended",
        "T 5 02-01..03-01 new; !T.r 04-01",
        "03-05=10 04-05=- P0@02-15=10 P0@03-05=10 P0@04-05=10 T@02-15=5 T@03-05=10 T@04-05=-",
    ),
    (
        "a later promotion for new sales, its return ended",
        "T 5 02-01..03-01; L 6 03-10..03-20 new; !L.r 05-01",
        "03-15=6 03-25=10 05-05=- T@03-15=10 T@05-05=10 P0@03-15=10 P0@05-05=10",
    ),
    (
        "after the promotion started, an end of it and a cancel of its return",
        "T 5 02-01..03-01 new; !T.r 04-01; today 02-05; !T 02-20 + xT.r; Q 10 03-01",
        "02-25=- 03-05=10 P0@02-25=10 P0@03-05=10 P0@04-05=10",
    ),
    // A later return that copied the stopped return stays as it is.
    (
        "the earlier price ended before the pairs, then a stop by an end and a cancel",
        "T 5 02-01..03-01; L 6 03-10..03-20; !P0 01-20; !T 03-01 + xT.r",
        "03-05=- 03-15=6 03-25=10 P0@03-25=10 T@03-25=10 L@03-25=10",
    ),
    (
        "the same with the temporary price ended earlier",
        "T 5 02-01..03-01; L 6 03-10..03-20; !P0 01-20; !T 02-20 + xT.r",
        "02-25=- 03-05=- 03-15=6 03-25=10 P0@02-25=5 P0@03-05=- P0@03-25=10 T@02-25=5 \
         L@02-25=- L@03-25=10",
    ),
    (
        "a newer price in front published after both pairs",
        "T 5 02-01..03-01; L 6 03-10..03-20; N 20 01-20; !T 03-01 + xT.r",
        "03-05=20 03-15=6 03-25=10 P0@03-25=10 T@03-25=10 L@03-25=10 N@03-25=10",
    ),
    (
        "a newer price for new sales in front and an unrelated later price",
        "T 5 02-01..03-01; N 20 01-20 new; L 6 03-10..03-20; Z 30 06-01; !T 03-01 + xT.r",
        "03-05=20 03-15=6 03-25=10 06-05=30 P0@03-25=10 N@03-25=10 T@03-25=10 L@03-25=10 \
         Z@03-25=10",
    ),
];
/// Every row of [`PINNED`].
pub async fn a_stop_leaves_pinned_holders_their_price(open: impl AsyncFn() -> World) {
    each_row(open, PINNED).await;
}

/// A unit that makes subscriptions pay, on a day that an operator's stop of a return covers, what the
/// stop held is refused 400 `PAIR_RETURN_STOPPED` (D-566): new sales or the holders of a price that
/// stands get a price that they did not get before, that the unit does not publish, where they got
/// nothing or that sells the stopped money. One unit that ends a return and cancels its temporary
/// price is refused too. Each refused row is a shape of that case. Where the detail offers a way out,
/// the next unit takes it, and the chain then sells to new sales and to each holder what main sold
/// after the refused unit, except for a stop made by a cancel of the return (see that row). Where it
/// offers none, it says why, and the chain is as it was. A unit that changes nothing that a stop holds
/// is accepted, as main accepts it.
const STOPS: &[(&str, &str, &str)] = &[
    (
        "an end of the return of a pair for every subscription",
        "T 5 02-01..03-01; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: an operator ended return {T.r} of temporary price {T} on \
         2031-04-01: with this unit, new sales would pay price {P0} from 2031-04-01, where they pay \
         nothing now | publish the cancel together with an end of price {P0} on 2031-04-01; \
         xT + !P0 04-01",
        "02-15=10 03-15=10 04-05=- P0@02-15=10 P0@03-15=10 P0@04-05=-",
    ),
    (
        "the same for a pair for new sales",
        "T 5 02-01..03-01 new; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: temporary price {T} stays: with an end of price {P0} on \
         2031-04-01, subscriptions pinned on price {P0} would pay nothing from 2031-04-01, where they \
         pay price {P0} now",
        "02-15=5 03-15=10 04-05=- P0@02-15=10 P0@04-05=10",
    ),
    (
        "one unit cancels the temporary price and publishes another in front of it",
        "T 5 03-01..03-10; !T.r 05-01; \
         xT + M 5 02-01..02-10 => PAIR_RETURN_STOPPED: temporary price {T} stays: an end of price \
         {P0} on 2031-05-01 is refused END_DATE_INVALID: price {P0} ends on 2031-02-01, before that \
         day; \
         xT + !P0 05-01; M 5 02-01..02-10",
        "02-05=5 02-15=10 04-15=10 05-05=- P0@02-15=10 P0@04-15=10 P0@05-05=- M@04-15=10 \
         M@05-05=- M.r@04-15=10 M.r@05-05=-",
    ),
    (
        "a newer price for new sales in front, published before the pair",
        "N 20 01-20 new; T 5 02-01..03-01; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: publish the cancel together with an end of price {N} on \
         2031-04-01; \
         xT + !N 04-01",
        "01-25=20 02-15=20 03-15=20 04-05=- P0@03-15=10 P0@04-05=10 N@03-15=20 N@04-05=-",
    ),
    (
        "two pairs, the first return ended",
        "T 5 02-01..03-01; L 6 03-10..03-20; !T.r 03-05; \
         xT => PAIR_RETURN_STOPPED: temporary price {T} stays: with an end of price {P0} on \
         2031-03-05, new sales would pay nothing from 2031-03-20, where they pay price {P0} now",
        "02-15=5 03-03=10 03-07=- 03-15=6 03-25=10",
    ),
    (
        "the same with the later pair published first",
        "L 6 03-10..03-20; T 5 02-01..03-01; !T.r 03-05; \
         xT => PAIR_RETURN_STOPPED: publish the cancel together with an end of price {P0} on \
         2031-03-05; \
         xT + !P0 03-05",
        "02-15=10 03-07=- 03-15=6 03-25=10 P0@03-07=- P0@03-25=10 L@03-25=10 L.r@03-25=10",
    ),
    (
        "a nested pair, its return ended",
        "O 7 01-15..04-01; T 5 02-01..03-01; !T.r 03-20; \
         xT => PAIR_RETURN_STOPPED: temporary price {T} stays: with an end of price {O} on \
         2031-03-20, subscriptions pinned on price {P0} would pay price {O} from 2031-03-20, where \
         they pay nothing now",
        "02-15=5 03-10=7 03-25=- 04-05=10",
    ),
    (
        "an outer pair, its return ended",
        "O 7 01-15..04-01; T 5 02-01..03-01; !O.r 05-01; \
         xO => PAIR_RETURN_STOPPED: temporary price {O} stays: an end of price {P0} on 2031-05-01 \
         is refused END_DATE_INVALID: price {P0} ends on 2031-02-01, before that day",
        "01-20=7 02-15=5 03-10=7 04-15=10 05-05=-",
    ),
    (
        "an outer temporary price cancelled after a stop on the return of a pair inside it",
        "O 7 01-15..04-01; I 5 02-01..03-01; !I.r 03-20; \
         xO => PAIR_RETURN_STOPPED: an operator ended return {I.r} of temporary price {I} on \
         2031-03-20: with this unit, new sales would pay price {P0} from 2031-03-20, where they pay \
         nothing now | temporary price {O} stays: an end of price {P0} on 2031-03-20 is refused \
         END_DATE_INVALID: price {P0} ends on 2031-02-01, before that day",
        "02-15=5 03-10=7 03-25=- 04-05=10",
    ),
    (
        "the price that a stopped return sold is cancelled",
        "N 20 01-10; T 5 02-01..03-01; !T 03-01 + xT.r; \
         xN => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-03-01, where they pay \
         nothing now | price {N} stays: an end of price {P0} on 2031-03-01 is refused \
         END_DATE_INVALID: price {P0} ends on 2031-02-01, before that day; \
         xN + P 12 03-01",
        "01-15=10 02-15=5 03-05=12 P0@01-15=10 P0@03-05=12",
    ),
    (
        "two temporary prices that end on one day",
        "T 5 02-01..03-01; I 4 02-10..03-01; !T.r 04-01; xT; \
         xI => PAIR_RETURN_STOPPED: an operator ended return | publish the cancel together with an \
         end of price {P0} on 2031-04-01; \
         xI + !P0 04-01",
        "02-15=10 03-15=10 04-05=- P0@03-15=10 P0@04-05=-",
    ),
    // The cancel of the pair for every subscription takes P0's holders off it: the price for new
    // sales then stops their walk on P0, which they pay again from 04-01, where they pay nothing now
    // (main gave them 10 from 04-01 too). P0 ends where F starts, so its end on 04-01 is refused. The
    // cancel of the pair for new sales changes nothing that the stop holds, as main.
    (
        "a pair for new sales ends on the day of an ended return for every subscription",
        "T 5 02-01..03-01; !T.r 04-01; F 6 02-15..03-01 new; \
         xT => PAIR_RETURN_STOPPED: with this unit, subscriptions pinned on price {P0} would pay \
         price {P0} from 2031-04-01, where they pay nothing now | temporary price {T} stays: an end \
         of price {P0} on 2031-04-01 is refused END_DATE_INVALID: price {P0} ends on 2031-02-15, \
         before that day; \
         xF",
        "02-10=5 02-20=5 03-15=10 04-05=- P0@03-15=10 P0@04-05=-",
    ),
    (
        "a later price for new sales on the day of an ended return for every subscription",
        "T 5 02-01..03-01; Z 30 04-01 new; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: subscriptions pinned on price {P0} would pay price {P0} from \
         2031-04-01, where they pay price {Z} now | publish the cancel together with an end of price \
         {P0} on 2031-04-01; \
         xT + !P0 04-01",
        "03-15=10 04-05=30 P0@03-15=10 P0@04-05=30",
    ),
    (
        "the same published after the stop",
        "T 5 02-01..03-01; !T.r 04-01; Z 30 04-01 new; \
         xT => PAIR_RETURN_STOPPED: where they pay price {Z} now | publish the cancel together with \
         an end of price {P0} on 2031-04-01; \
         xT + !P0 04-01",
        "03-15=10 04-05=30 P0@03-15=10 P0@04-05=30",
    ),
    (
        "one unit ends the return and cancels its temporary price",
        "T 5 02-01..03-01; \
         !T.r 04-01 + xT => PAIR_RETURN_STOPPED: this unit ends return {T.r} on 2031-04-01 and \
         cancels temporary price {T}, which takes that return and its end with it | publish it \
         without the end of return {T.r}, or without the cancel; \
         xT",
        "02-15=10 03-15=10 04-05=10 P0@03-15=10 P0@04-05=10",
    ),
    (
        "one unit ends the return of a pair for new sales and cancels its temporary price",
        "T 5 02-01..03-01 new; \
         !T.r 04-01 + xT => PAIR_RETURN_STOPPED: this unit ends return {T.r} on 2031-04-01 and \
         cancels temporary price {T} | publish it without the end of return {T.r}; \
         xT",
        "02-15=10 04-05=10 P0@04-05=10",
    ),
    // A stop made by a cancel of the return: the way out keeps what every subscription paid before
    // the refused unit. Main's cancel sold P0 again for good, to new sales and to its holders.
    (
        "an end of the temporary price and a cancel of its return",
        "T 5 02-01..03-01; !T 03-01 + xT.r; \
         xT => PAIR_RETURN_STOPPED: an operator cancelled return | of temporary price {T}, which was \
         to start on 2031-03-01: with this unit, new sales would pay price {P0} from 2031-03-01, \
         where they pay nothing now | publish the cancel together with an end of price {P0} on \
         2031-03-01; \
         xT + !P0 03-01",
        "02-15=10 03-05=- P0@02-15=10 P0@03-05=-",
    ),
    (
        "the same with the temporary price ended earlier",
        "T 5 02-01..03-01; !T 02-20 + xT.r; \
         xT => PAIR_RETURN_STOPPED: publish the cancel together with an end of price {P0} on \
         2031-03-01; \
         xT + !P0 03-01",
        "02-15=10 02-25=10 03-05=- P0@02-25=10 P0@03-05=-",
    ),
    (
        "an end of the return, then an end of the temporary price and a cancel of the return",
        "T 5 02-01..03-01; !T.r 04-01; !T 03-01; xT.r; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-03-01 | publish the \
         cancel together with an end of price {P0} on 2031-03-01; \
         xT + !P0 03-01",
        "02-15=10 03-05=-",
    ),
    (
        "an early end of the earlier price, which the return of an earlier pair still sells",
        "A 6 01-10..01-20; T 5 02-01..03-01; !T.r 04-01; \
         xT + !P0 01-05 => PAIR_RETURN_STOPPED: temporary price {T} stays: new sales would pay \
         price {P0} from 2031-04-01, after the end on 2031-01-05 that this unit gives it",
        "01-07=10 01-15=6 01-25=10 02-15=5 03-15=10 04-05=-",
    ),
    // A newer price in front of the pair sells on the stop's days after the cancel, where nothing sold:
    // refused whatever price that is. The end of that price on the stop's day is the way out, and
    // gives what main gives on those days.
    (
        "a newer price in front, published after the stop",
        "T 5 02-01..03-01; !T.r 04-01; N 20 01-20; \
         xT => PAIR_RETURN_STOPPED: an operator ended return {T.r} of temporary price {T} on \
         2031-04-01: with this unit, new sales would pay price {N} from 2031-04-01, where they pay \
         nothing now | publish the cancel together with an end of price {N} on 2031-04-01; \
         xT + !N 04-01",
        "01-25=20 02-15=20 03-15=20 04-05=- P0@03-15=20 P0@04-05=- N@03-15=20 N@04-05=-",
    ),
    (
        "the same with the newer price for new sales",
        "T 5 02-01..03-01; !T.r 04-01; N 20 01-20 new; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {N} from 2031-04-01, where they pay \
         nothing now | publish the cancel together with an end of price {N} on 2031-04-01; \
         xT + !N 04-01",
        "01-25=20 03-15=20 04-05=- P0@03-15=10 P0@04-05=10 N@04-05=-",
    ),
    (
        "a newer price for new sales in front, published after the pair",
        "T 5 02-01..03-01; N 20 01-20 new; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {N} from 2031-04-01, where they pay \
         nothing now | publish the cancel together with an end of price {N} on 2031-04-01; \
         xT + !N 04-01",
        "01-25=20 02-15=20 03-15=20 04-05=- P0@03-15=10 P0@04-05=10",
    ),
    (
        "a newer price in front, published before the stop",
        "T 5 02-01..03-01; N 20 01-20; !T.r 04-01; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {N} from 2031-04-01, where they pay \
         nothing now | publish the cancel together with an end of price {N} on 2031-04-01; \
         xT + !N 04-01",
        "01-25=20 03-15=20 04-05=- P0@03-15=20 P0@04-05=-",
    ),
    // A stop stays after a unit that took its temporary price away while another price covered its
    // days: the later cancel of that price is refused. No end in that unit keeps what is paid there.
    (
        "the stop holds after its temporary price went with a price on its day",
        "T 5 02-01..03-01; !T.r 04-01; xT + P 12 04-01; \
         xP => PAIR_RETURN_STOPPED: an operator ended return | of temporary price {T} on \
         2031-04-01: with this unit, new sales would pay price {P0} from 2031-04-01, where they pay \
         price {P} now | price {P} stays: with an end of price {P0} on 2031-04-01, new sales would \
         pay nothing from 2031-04-01, where they pay price {P} now",
        "03-15=10 04-05=12 P0@04-05=12",
    ),
    (
        "the stop holds after its temporary price went with a price before its day",
        "T 5 02-01..03-01; !T.r 04-01; Z 30 03-15; xT; \
         xZ => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-04-01, where they pay \
         price {Z} now | price {Z} stays: with an end of price {P0} on 2031-04-01, new sales would \
         pay nothing from 2031-04-01, where they pay price {Z} now",
        "03-10=10 03-20=30 04-05=30",
    ),
    (
        "the stop holds after its temporary price went under a later pair",
        "T 5 02-01..03-01; L 6 03-05..03-20; !T.r 03-05; xT; \
         xL => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-03-05, where they pay \
         price {L} now | temporary price {L} stays: with an end of price {P0} on 2031-03-05, new \
         sales would pay nothing from 2031-03-05, where they pay price {L} now",
        "03-03=10 03-10=6 03-25=10",
    ),
    // A stop made by a cancel of the return of a pair inside an outer temporary price: holders are
    // asked too, because the unit cancels the temporary price that ends on the stop's day. The end of
    // the outer price would make holders of P0 pay it where they pay nothing now, so there is no way out.
    (
        "a nested pair whose return an operator cancelled after an end of its temporary price",
        "O 7 01-15..04-01; T 5 02-01..03-01; !T 03-01 + xT.r; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {O} from 2031-03-01, where they pay \
         nothing now | temporary price {T} stays: with an end of price {O} on 2031-03-01, \
         subscriptions pinned on price {P0} would pay price {O} from 2031-03-01, where they pay \
         nothing now",
        "02-15=5 03-05=- 04-05=10 P0@03-05=- O@03-05=-",
    ),
    // The earlier price has a recorded end after the stop's day, which the temporary price cut: with
    // the cancel, that end comes back, so an end on the stop's day passes its door.
    (
        "a stop made by a cancel, the earlier price with a recorded end after it",
        "!P0 05-01; T 5 02-01..03-01; !T 03-01 + xT.r; \
         xT => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-03-01, where they pay \
         nothing now | publish the cancel together with an end of price {P0} on 2031-03-01; \
         xT + !P0 03-01",
        "02-15=10 03-05=- P0@02-15=10 P0@03-05=-",
    ),
    // With the way out new sales go from nothing to 12 on 05-01: the 12 is the unit's own price, so
    // the operator decided it.
    (
        "the unit publishes a later price beside the cancel",
        "T 5 02-01..03-01; !T.r 04-01; \
         xT + P 12 05-01 => PAIR_RETURN_STOPPED: new sales would pay price {P0} from 2031-04-01, \
         where they pay nothing now | publish the cancel together with an end of price {P0} on \
         2031-04-01; \
         xT + P 12 05-01 + !P0 04-01",
        "02-15=10 03-15=10 04-15=- 05-05=12 P0@03-15=10 P0@04-15=- P0@05-05=12",
    ),
    // A unit that changes nothing that a stop holds is accepted. Each sells what main sells after
    // it, to new sales and to the holders asked, except the walk of the last row.
    (
        "the unit publishes a temporary price that ends on the stop's day",
        "T 5 02-01..03-01; !T.r 04-01; xT + M 6 02-10..03-01",
        "02-05=10 02-15=6 03-15=10 04-05=- P0@03-15=10 P0@04-05=-",
    ),
    (
        "the unit cancels the pair and its ended return",
        "T 5 02-01..03-01; !T.r 04-01; xT + xT.r",
        "02-15=10 04-05=10 P0@04-05=10",
    ),
    (
        "a price took the ended return's place",
        "T 5 02-01..03-01; !T.r 04-01; P 12 03-01; xT",
        "02-15=10 03-15=12 P0@02-15=10 P0@03-15=12",
    ),
    (
        "a later pair starts on the day of the end of the return",
        "T 5 02-01..03-01; L 6 03-05..03-20; !T.r 03-05; xT",
        "02-15=10 03-03=10 03-10=6 03-25=10 P0@03-10=6 P0@03-25=10 L@03-25=10 L.r@03-25=10",
    ),
    (
        "a price on the day of a cancelled return, published after the stop",
        "T 5 02-01..03-01; !T 03-01 + xT.r; Z 30 03-01; xT",
        "02-15=10 03-05=30 P0@02-15=10 P0@03-05=30 Z@03-05=30",
    ),
    (
        "the same with an end of P0 on that day",
        "T 5 02-01..03-01; !T 03-01 + xT.r; Z 30 03-01; xT + !P0 03-01",
        "02-15=10 03-05=30 P0@02-15=10 P0@03-05=30 Z@03-05=30",
    ),
    (
        "a price on the day of a cancelled return of a pair for new sales",
        "T 5 02-01..03-01 new; !T 03-01 + xT.r; Z 30 03-01; xT",
        "02-15=10 03-05=30 P0@02-15=10 P0@03-05=30",
    ),
    (
        "one unit cancels the temporary price and publishes a price on the day of a cancelled return",
        "T 5 02-01..03-01; !T 03-01 + xT.r; xT + P 12 03-01",
        "02-15=10 03-05=12 P0@03-05=12 P@03-05=12",
    ),
    (
        "the same at the money of P0",
        "T 5 02-01..03-01; !T 03-01 + xT.r; xT + P 10 03-01",
        "02-15=10 03-05=10 P0@03-05=10",
    ),
    (
        "a price before the day of the end of the return, published after the stop",
        "T 5 02-01..03-01; !T.r 04-01; Z 30 03-15; xT",
        "02-15=10 03-10=10 04-05=30 P0@03-10=10 P0@04-05=30 Z@04-05=30",
    ),
    (
        "the same on that day",
        "T 5 02-01..03-01; !T.r 04-01; Z 30 04-01; xT",
        "02-15=10 03-10=10 04-05=30 P0@03-10=10 P0@04-05=30",
    ),
    (
        "one unit cancels the temporary price and publishes a price on the day of the end",
        "T 5 02-01..03-01; !T.r 04-01; xT + P 12 04-01",
        "02-15=10 03-10=10 04-05=12 P0@04-05=12",
    ),
    // Main keeps the return for new sales, before which the walk of P0's holders stops: they pay 10
    // for good there. Here they walk on (D-566, cancelling a pair for new sales).
    (
        "a pair for new sales, a later price on the day of the end of its return",
        "T 5 02-01..03-01 new; !T.r 04-01; Z 30 04-01; xT",
        "03-10=10 04-05=30 P0@04-05=30",
    ), // An end in the unit of a cancel is judged against the recorded end that the cancel gives back,
    // and the next start that stays.
    (
        "an end in the unit of a cancel reads the recorded end that comes back",
        "!P0 05-01; T 5 02-01..03-01; xT + !P0 03-01",
        "02-15=10 03-05=- P0@02-15=10 P0@03-05=-",
    ),
    (
        "the same with an ordinary price in between",
        "!P0 03-20; B 20 03-10; xB + !P0 03-15",
        "03-12=10 03-17=- P0@03-12=10 P0@03-17=-",
    ),
    (
        "an end of a return in the unit of a cancel reads the end of the money that it sells",
        "!P0 05-01; T 5 02-01..03-01; N 20 04-01; xN + !T.r 04-15",
        "03-15=10 04-10=10 04-20=- T@04-10=10 T@04-20=-",
    ),
    (
        "the same where no later end stands behind the return",
        "T 5 02-01..03-01; N 20 04-01; xN + !T.r 04-15",
        "03-15=10 04-10=10 04-20=- T@04-10=10 T@04-20=-",
    ),
    (
        "the same where the return sells an outer temporary price",
        "O 7 01-15..06-01; I 5 02-01..03-01; J 4 04-01..04-10; xJ + !I.r 04-15",
        "03-15=7 04-10=7 04-20=- 06-05=10 I@04-10=7 I@04-20=-",
    ),
];
/// Every row of [`STOPS`].
pub async fn a_stop_refuses_the_cancel_of_its_temporary_price(open: impl AsyncFn() -> World) {
    each_row(open, STOPS).await;
}

/// The same on a value chain with its own price: the way out ends that price, and the value then
/// falls back to the default chain, as on main. The cancel of a pair and its return on another chain
/// decides nothing about the stop, and an end that a pending change keeps from that price is no way
/// out.
pub async fn a_stop_on_a_value_chain_refuses_the_cancel_too(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (default_promo, default_back) = w.pair(None).await;
    let own = w.draft(Some("us"), "11", "2031-01-01").await;
    w.apply(&[&own]).await;
    let pair = w.temporary(Some("us"), "6", (START, END)).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    let (promo, back) = (&pair[0], &pair[1]);
    w.close(back, LATER).await;
    let cancel = w.cancel(promo).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    says(
        &answer,
        &format!("publish the cancel together with an end of price {own} on {LATER}"),
    );
    let others = [
        w.cancel(&default_promo).await,
        w.cancel(&default_back).await,
    ];
    let answer = w.publish(&[&cancel, &others[0], &others[1]]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    w.discard(&others).await;
    let (s, pending) = w
        .try_change(&own, "end", json!({"effective_to": "2031-01-20"}))
        .await;
    assert_eq!(s, 201, "{pending}");
    let held = w.submit(&[&text(&pending["id"])]).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    says(
        &answer,
        &format!("an end of price {own} on {LATER} is refused PRICE_CHANGE_PENDING"),
    );
    let withdraw = format!("/approval-units/{}/withdraw", text(&held["id"]));
    assert_eq!(w.post(&withdraw, json!({})).await.0, 200);
    w.discard(&[text(&pending["id"])]).await;
    let (s, end) = w
        .try_change(&own, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.apply(&[&cancel, &text(&end["id"])]).await;
    let days = [LAST, "2031-03-15", "2031-04-05"];
    assert_eq!(w.rates(Some("us"), &days).await, ["11", "11", "10"]);
    for (day, rate) in days.into_iter().zip(["11", "11", "10"]) {
        let held = w.binding(Some("us"), day, Some(&own)).await;
        assert_eq!(held["price"]["rate"], rate, "{day}");
    }
}

/// The same on a usage chain: the way out keeps the package size up to the stop's day, and nothing
/// sells after it, as on main.
pub async fn a_stop_on_a_usage_chain_refuses_the_cancel_too(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    w.usage().await;
    let first = w.package(10, "2031-01-01", None).await;
    w.apply(&[&first[0]]).await;
    let pair = w.package(10, START, Some(END)).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    w.close(&pair[1], LATER).await;
    let cancel = w.cancel(&pair[0]).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    let (s, end) = w
        .try_change(&first[0], "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.apply(&[&cancel, &text(&end["id"])]).await;
    assert_eq!(
        w.packages().await,
        [format!("10 from 2031-01-01 to {LATER}")]
    );
}

/// A cancel of a temporary price submitted before an operator ended its return is refused at its vote:
/// 409 `APPLY_REFUSED` naming the stop. The submitter withdraws it, which gives the cancel back as a
/// draft, and publishes it with the way out: 10 until the stop's day, then nothing.
pub async fn a_cancel_voted_after_a_stop_is_refused(open: impl AsyncFn() -> World) {
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let cancel = w.cancel(&promo).await;
    let unit = w.submit(&[&cancel]).await;
    w.close(&back, LATER).await;
    let answer = w.approve(&unit).await;
    refused_at_apply(&answer, "PAIR_RETURN_STOPPED");
    let detail = answer.1["detail"].as_str().unwrap_or_default();
    let way = format!("publish the cancel together with an end of price {first} on {LATER}");
    assert!(detail.contains(&way), "{detail}");
    assert_eq!(w.row(&promo).await["state"], "approved");
    assert_eq!(w.rates(None, &[END, LATER]).await, ["10", "-"]);
    let withdraw = format!("/approval-units/{}/withdraw", text(&unit["id"]));
    let (s, b) = w.post(&withdraw, json!({})).await;
    assert_eq!(s, 200, "{b}");
    let released = w.row(&cancel).await;
    assert_eq!(released["state"], "draft", "{released}");
    assert_eq!(released["pending_unit_id"], Value::Null, "{released}");
    let (s, end) = w
        .try_change(&first, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.apply(&[&cancel, &text(&end["id"])]).await;
    assert_eq!(w.row(&promo).await["state"], "cancelled");
    assert_eq!(w.rates(None, &[LAST, END, LATER]).await, ["10", "10", "-"]);
}

/// A stop stays after a unit that took its temporary price away while another price covered its days
/// (D-566): the cancel of that price, submitted before the stop and voted after that unit, is refused
/// at its vote, and the chain stays as it was.
pub async fn a_stop_holds_at_the_vote_after_its_temporary_price_went(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let cover = w.put(None, "12", LATER, None).await;
    let unit = w.submit(&[&w.cancel(&cover[0]).await]).await;
    w.close(&back, LATER).await;
    w.apply(&[&w.cancel(&promo).await]).await;
    assert_eq!(w.rates(None, &[LAST, END, LATER]).await, ["10", "10", "12"]);
    let answer = w.approve(&unit).await;
    refused_at_apply(&answer, "PAIR_RETURN_STOPPED");
    let detail = answer.1["detail"].as_str().unwrap_or_default();
    let stays = format!("price {} stays", cover[0]);
    assert!(detail.contains(&stays), "{detail}");
    assert_eq!(w.row(&cover[0]).await["state"], "approved");
    assert_eq!(w.rates(None, &[LAST, END, LATER]).await, ["10", "10", "12"]);
}

/// A unit that lifts stops on two chains is offered the ends of the money of both, together, and
/// with them sells what main sells: each chain's own price until the stop's day, then nothing.
pub async fn the_way_out_of_two_stops_ends_both_prices(open: impl AsyncFn() -> World) {
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let own = w.draft(Some("us"), "11", "2031-01-01").await;
    w.apply(&[&own]).await;
    let pair = w.temporary(Some("us"), "6", (START, END)).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    w.close(&back, LATER).await;
    w.close(&pair[1], LATER).await;
    let cancels = [w.cancel(&promo).await, w.cancel(&pair[0]).await];
    let answer = w.publish(&[&cancels[0], &cancels[1]]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    says(&answer, "publish the cancel together with an end of price");
    says(&answer, &format!("an end of price {first} on {LATER}"));
    says(&answer, &format!("an end of price {own} on {LATER}"));
    let mut ends = Vec::new();
    for target in [&first, &own] {
        let (s, end) = w
            .try_change(target, "end", json!({"effective_to": LATER}))
            .await;
        assert_eq!(s, 201, "{end}");
        ends.push(text(&end["id"]));
    }
    w.apply(&[&cancels[0], &cancels[1], &ends[0], &ends[1]])
        .await;
    assert_eq!(w.rates(None, &[LAST, END, LATER]).await, ["10", "10", "-"]);
    assert_eq!(
        w.rates(Some("us"), &[LAST, END, LATER]).await,
        ["11", "11", "-"]
    );
}

/// A stop on a value chain that falls back to the default chain is lifted, from a later day, by a
/// cancel on the default chain: there the value's new sales would pay the default price where nothing
/// sold. The end of that price on the day that the check saw it is the way out of both stops, and the
/// value then pays what it paid before on its stop's days: the default's 10, then nothing.
pub async fn the_way_out_ends_the_price_that_would_sell_instead(open: impl AsyncFn() -> World) {
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let own = w.draft(Some("us"), "11", "2031-01-01").await;
    w.apply(&[&own]).await;
    let pair = w.temporary(Some("us"), "6", (START, END)).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    let (s, end) = w
        .try_change(&pair[0], "end", json!({"effective_to": END}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.apply(&[&text(&end["id"]), &w.cancel(&pair[1]).await])
        .await;
    w.close(&back, LATER).await;
    let days = [LAST, END, LATER];
    assert_eq!(w.rates(Some("us"), &days).await, ["6", "10", "-"]);
    let cancel = w.cancel(&promo).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    says(
        &answer,
        &format!("publish the cancel together with an end of price {first} on {LATER}"),
    );
    let (s, end) = w
        .try_change(&first, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    w.apply(&[&cancel, &text(&end["id"])]).await;
    assert_eq!(w.rates(None, &days).await, ["10", "10", "-"]);
    assert_eq!(w.rates(Some("us"), &days).await, ["6", "10", "-"]);
}

/// An end in the unit of a cancel is judged against the chain that the unit's cancels leave (D-566,
/// amends D-521): the recorded end that a cancelled start cut comes back, and the next start that
/// stays cuts it. P0 has a recorded end, B starts before it, and the unit cancels B and ends P0
/// between the two. The door refuses that end without the cancel, and after a recorded end before it.
pub async fn an_end_reads_the_recorded_end_that_a_cancel_gives_back(open: impl AsyncFn() -> World) {
    for (recorded, with_cancel, door) in [
        ("2031-03-20", true, 201),
        ("2031-03-12", true, 400),
        ("2031-03-20", false, 400),
    ] {
        let w = open().await;
        let first = w.earlier(None).await;
        w.close(&first, recorded).await;
        let later = w.put(None, "20", "2031-03-10", None).await;
        let cancel = if with_cancel {
            Some(w.cancel(&later[0]).await)
        } else {
            None
        };
        let answer = w
            .try_change(&first, "end", json!({"effective_to": "2031-03-15"}))
            .await;
        if door == 400 {
            refused(&answer, 400, "END_DATE_INVALID");
            continue;
        }
        assert_eq!(answer.0, 201, "{}", answer.1);
        let cancel = cancel.unwrap();
        w.apply(&[&cancel, &text(&answer.1["id"])]).await;
        let days = ["2031-03-12", "2031-03-17", "2031-03-25"];
        assert_eq!(w.rates(None, &days).await, ["10", "-", "-"]);
    }
    // A return ends where the price whose money it sells ends: P0's end on 05-01 is the return's too,
    // and one on 04-10 refuses a later end of the return. The submit and the vote read it as the door.
    // The last two end the return of a later pair, which sells P0's money through the first return.
    for (recorded, end, through, door) in [
        ("2031-05-01", "2031-04-15", false, 201),
        ("2031-04-10", "2031-04-15", false, 400),
        ("2031-04-10", "2031-04-08", false, 201),
        ("2031-04-10", "2031-04-15", true, 400),
        ("2031-05-01", "2031-04-15", true, 201),
    ] {
        let w = open().await;
        let first = w.earlier(None).await;
        w.close(&first, recorded).await;
        let (_, mut back) = w.pair(None).await;
        if through {
            let pair = w.put(None, "6", "2031-03-10", Some("2031-03-20")).await;
            assert_eq!(w.row(&pair[1]).await["return_of_price_id"], back);
            back.clone_from(&pair[1]);
        }
        let later = w.put(None, "20", LATER, None).await;
        let cancel = w.cancel(&later[0]).await;
        let answer = w
            .try_change(&back, "end", json!({"effective_to": end}))
            .await;
        if door == 400 {
            refused(&answer, 400, "END_DATE_INVALID");
            continue;
        }
        assert_eq!(answer.0, 201, "{recorded} {end}: {}", answer.1);
        let unit = w.submit(&[&cancel, &text(&answer.1["id"])]).await;
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        let days = [END, "2031-04-07", "2031-04-16"];
        assert_eq!(w.rates(None, &days).await, ["10", "10", "-"], "{recorded}");
    }
}

/// Two temporary prices end on one day and share the return there, which names the one that made it.
/// Once that one is cancelled, the return stays because the other one needs it: the two then name
/// each other, in the pinned read too, and the refusal of a price on a started return names the
/// temporary price that stands.
pub async fn a_kept_return_names_the_temporary_price_that_keeps_it(open: impl AsyncFn() -> World) {
    for stopped in [false, true] {
        let w = open().await;
        w.earlier(None).await;
        let (promo, back) = w.pair(None).await;
        let inner = w.put(None, "4", "2031-02-10", Some(END)).await;
        assert_eq!(inner.len(), 1, "the return stands on its end: {inner:?}");
        if stopped {
            w.close(&back, LATER).await;
        }
        assert_eq!(w.row(&back).await["paired_price_id"], promo);
        assert_eq!(w.row(&inner[0]).await["paired_price_id"], Value::Null);
        w.apply(&[&w.cancel(&promo).await]).await;
        assert_eq!(w.row(&back).await["state"], "approved", "the return stays");
        for (one, other) in [(&back, &inner[0]), (&inner[0], &back)] {
            assert_eq!(w.row(one).await["paired_price_id"], **other, "{stopped}");
            let path = format!("/prices/{one}");
            let (s, read, _) = w.f.call("GET", &path, json!({}), None, None).await;
            assert_eq!(s, 200, "{read}");
            assert_eq!(read["paired_price_id"], **other, "the pinned read: {read}");
        }
        w.set_day(END);
        let answer = w.try_draft(None, "12", END, None).await;
        refused(&answer, 400, "WINDOW_OVERLAP");
        let named = format!(
            "price {back} is the return of temporary price {} on {END} and has started",
            inner[0]
        );
        says(&answer, &named);
    }
}

/// A return keeps the money of a temporary price that an operator ended before the return starts,
/// as on main: T at 7 over `[02-01, 05-01)`, I at 5 over `[03-15, 04-01)` inside it, whose return
/// copies 7, then an end of T on 03-01. New sales and holders of I pay 7 on `[04-01, 05-01)`. D-566
/// lists it as a known limit; this pins the answer.
pub async fn a_return_keeps_the_money_of_a_temporary_price_ended_before_it(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let outer = w.put(None, "7", START, Some("2031-05-01")).await;
    let inner = w.put(None, "5", "2031-03-15", Some(LATER)).await;
    w.close(&outer[0], END).await;
    let days = [
        "2031-02-15",
        "2031-03-05",
        "2031-03-20",
        "2031-04-15",
        "2031-05-05",
    ];
    assert_eq!(w.rates(None, &days).await, ["7", "-", "5", "7", "10"]);
    let held = w.binding(None, "2031-04-15", Some(&inner[0])).await;
    assert_eq!(held["price"]["rate"], "7", "{held}");
}

/// A later return that would be built again stays after the scale of the book's currency changed: the
/// scale its money was stored with does not tell two returns apart. P0 is priced at scale 2 and two
/// pairs at scale 3; the cancel of the first temporary price takes its return alone.
pub async fn a_later_return_stays_after_a_change_of_the_scale(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    w.set_scale(2).await;
    w.in_xts().await;
    let first = w.earlier(None).await;
    w.set_scale(3).await;
    let (promo, back) = w.pair(None).await;
    let later = w.put(None, "6", LATER, Some("2031-04-10")).await;
    let scale = async |id: &str| w.row(id).await["currency_scale"].clone();
    assert_eq!(scale(&first).await, 2);
    assert_eq!(
        (scale(&back).await, scale(&later[1]).await),
        (json!(3), json!(3))
    );
    w.bind(&later[1]).await;
    w.apply(&[&w.cancel(&promo).await]).await;
    assert_eq!(w.row(&back).await["state"], "cancelled");
    assert_eq!(w.row(&later[1]).await["state"], "approved");
    assert_eq!(
        w.returns_on("2031-04-10").await,
        later[1],
        "the same return"
    );
}

/// A binding keeps its return, also one that the unit could take only because it took another return
/// first: the bindings are read of every price that the settlement removes. T and I end on one day, L
/// later, and L's return brings T's return back. The cancel of T, drafted before a consumer binds L's
/// return, leaves that return as it is.
pub async fn no_unit_takes_a_bound_return_behind_another_one(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    w.set_scale(2).await;
    w.in_xts().await;
    w.earlier(None).await;
    w.set_scale(3).await;
    let (promo, back) = w.pair(None).await;
    w.put(None, "4", "2031-02-10", Some(END)).await;
    let later = w.put(None, "6", LATER, Some("2031-04-10")).await;
    assert_eq!(w.row(&later[1]).await["return_of_price_id"], back);
    let cancel = w.cancel(&promo).await;
    w.bind(&later[1]).await;
    w.apply(&[&cancel]).await;
    assert_eq!(w.row(&later[1]).await["state"], "approved", "it is bound");
}

/// A return that the unit builds carries the currency spec of its temporary price, as the return of a
/// pair does. A minimum fee that is off that spec's increment, which the create refuses, keeps the
/// spec that it was approved with: a stored fee off its own scale is a corrupt row.
pub async fn a_built_return_takes_the_currency_spec_of_its_temporary_price(
    open: impl AsyncFn() -> World,
) {
    for (from, to, fee, built) in [(2, 3, "1.5", 3), (3, 2, "1.5", 2), (3, 2, "1.234", 3)] {
        let mut w = open().await;
        w.set_scale(from).await;
        w.in_xts().await;
        let path = format!("/price-book-entries/{}/prices", w.entry);
        let first = json!({"price": {"rate": "10"}, "min_fee": fee, "eligibility": "all",
                           "effective_from": "2031-01-01"});
        let (s, b) = w.post(&path, first).await;
        assert_eq!(s, 201, "{b}");
        w.apply(&[&super::ids(&b)[0]]).await;
        let next = w.next(None).await;
        w.set_scale(to).await;
        let promo = w.put(None, "5", START, Some(END)).await;
        assert_eq!(promo.len(), 1, "the price on its end ends it");
        let cancel = w.cancel(&next).await;
        let unit = w.submit(&[&cancel]).await;
        let content = restored(&item(&unit, &cancel)["after"]);
        assert_eq!(content["currency_scale"], built, "{from} {to} {fee}");
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        let back = w.row(&w.returns_on(END).await).await;
        assert_eq!(back["currency_scale"], built, "{from} {to} {fee}");
        assert_eq!(
            (&back["min_fee"], &back["price_json"]["rate"]),
            (&json!(fee), &json!("10"))
        );
    }
}

/// An operator's end of a return ends no return that started before it (D-566), also when that one
/// copied its money: a pair for new sales drafted behind another one, and published on an earlier
/// common date, returns to the other pair's return. Once an operator ends that later return, a
/// subscription pinned on the earlier one goes on paying 10 while the later promotion sells 5.
pub async fn an_end_of_a_later_return_does_not_reach_an_earlier_one(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let pair = async |rate: &str, from: &str, until: &str| {
        let window = (from, Some(until));
        let (s, b) = w.try_price(None, rate, window, "new").await;
        assert_eq!(s, 201, "{b}");
        super::ids(&b)
    };
    let later = pair("5", "2031-02-10", "2031-02-20").await;
    w.apply(&[&later[0], &later[1]]).await;
    let early = pair("6", END, "2031-03-10").await;
    let (s, b) = w
        .post(
            &format!("/price-books/{}/publish-changes", w.book),
            json!({"price_ids": early, "common_effective_date": "2031-01-15"}),
        )
        .await;
    assert_eq!((s, &b["applied"]), (201, &json!(true)), "{b}");
    let back = w.row(&early[1]).await;
    assert_eq!(back["effective_from"], "2031-01-24");
    assert_eq!(back["return_of_price_id"], later[1]);
    w.close(&later[1], "2031-03-10").await;
    for day in ["2031-01-30", "2031-02-15", "2031-03-15"] {
        let held = w.binding(None, day, Some(&early[1])).await;
        assert_eq!(held["price"]["rate"], "10", "{day}: {held}");
    }
    let days = ["2031-01-30", "2031-02-15", END, "2031-03-15"];
    assert_eq!(w.rates(None, &days).await, ["10", "5", "10", "-"]);
}

/// How the doors' clock moves between two applies.
#[derive(Clone, Copy, Debug)]
enum Moves {
    /// It stands still: every apply reads the same instant.
    Stands,
    /// It runs: each read is later than the last.
    Runs,
    /// It goes back an hour before the second apply.
    GoesBack,
}

/// The order of two applies on a chain is the order in which they were applied, whatever the clock
/// reads (D-566): each apply is stamped after every row of the entry. The end of a return drafted
/// before a later pair and published after it is a stop that the pair's return, applied first,
/// lifts at its temporary price's end, so a price published later does not take that return away.
/// A temporary price drafted before the stop's unit and published after the unit that took the
/// stopped temporary price away does not bring the stop's end back: the later cancel of the price on
/// its day is refused.
pub async fn the_order_of_applies_is_kept_whatever_the_clock_reads(open: impl AsyncFn() -> World) {
    for moves in [Moves::Stands, Moves::Runs, Moves::GoesBack] {
        let w = open().await;
        if let Moves::Runs = moves {
            w.run_clock();
        }
        w.earlier(None).await;
        let (_, back) = w.pair(None).await;
        let (s, end) = w
            .try_change(&back, "end", json!({"effective_to": "2031-03-05"}))
            .await;
        assert_eq!(s, 201, "{end}");
        w.put(None, "6", "2031-03-10", Some("2031-03-20")).await;
        if let Moves::GoesBack = moves {
            w.clock_back(60);
        }
        w.apply(&[&text(&end["id"])]).await;
        w.put(None, "30", "2031-05-01", None).await;
        let days = ["2031-03-07", "2031-03-15", "2031-03-25", "2031-05-05"];
        assert_eq!(
            w.rates(None, &days).await,
            ["-", "6", "10", "30"],
            "{moves:?}: the later pair's return stays"
        );

        let w = open().await;
        if let Moves::Runs = moves {
            w.run_clock();
        }
        w.earlier(None).await;
        let early = w.temporary(None, "6", ("2031-02-15", END)).await;
        let (promo, back) = w.pair(None).await;
        w.close(&back, LATER).await;
        let cover = w.draft(None, "12", LATER).await;
        w.apply(&[&w.cancel(&promo).await, &cover]).await;
        if let Moves::GoesBack = moves {
            w.clock_back(60);
        }
        w.apply(&[&early[0], &early[1]]).await;
        let days = ["2031-02-20", END, LATER];
        assert_eq!(w.rates(None, &days).await, ["6", "10", "12"], "{moves:?}");
        let answer = w.publish(&[&w.cancel(&cover).await]).await;
        refused(&answer, 400, "PAIR_RETURN_STOPPED");
        assert_eq!(w.rates(None, &days).await, ["6", "10", "12"], "{moves:?}");
    }
}

/// Main let an operator cancel the return of a standing temporary price, the only way to put a price
/// on its end, and then end that temporary price, or the two in the other order. Either way the
/// operators had ended the temporary price and cancelled its return, so nothing sells after it until a
/// later price, as on main: a unit that touches the chain does not bring the earlier price back.
pub async fn rows_main_wrote_for_a_stop_count_in_either_order(open: impl AsyncFn() -> World) {
    let days = [LAST, END, "2031-03-15", "2031-04-05", "2031-06-01"];
    for rows in [Main::CancelThenEnd, Main::EndThenCancel] {
        for (what, sold) in [
            ("a later price", ["5", "-", "-", "-", "30"]),
            ("a later temporary price", ["5", "-", "-", "6", "-"]),
            (
                "an earlier end of the temporary price",
                ["-", "-", "-", "-", "-"],
            ),
        ] {
            let w = open().await;
            w.earlier(None).await;
            let (promo, back) = w.pair(None).await;
            w.damage(&promo, &back, rows).await;
            let before = ["5", "-", "-", "-", "-"];
            assert_eq!(w.rates(None, &days).await, before, "{rows:?}: main's rows");
            match what {
                "a later price" => {
                    w.put(None, "30", "2031-06-01", None).await;
                }
                "a later temporary price" => {
                    w.put(None, "6", "2031-04-01", Some("2031-04-10")).await;
                }
                _ => w.close(&promo, "2031-02-20").await,
            }
            assert_eq!(w.rates(None, &days).await, sold, "{rows:?}, {what}");
        }
    }
}

/// A cancel that main applied becomes a stop only once an operator ends its temporary price. Meanwhile
/// a later return, which sold the stopped money when the cancel was made, may have stayed for another
/// temporary price. When that one stood at the cancel too, it keeps the stop away from its end, as the
/// return's first one did: 10 sells again from 04-01, as on main. One published after the cancel lifts
/// no stop, so nothing sells there, where main sells 10: D-566 lists it as a known limit.
pub async fn a_kept_return_before_a_stop_that_counts_late(open: impl AsyncFn() -> World) {
    for stood in [true, false] {
        let w = open().await;
        w.earlier(None).await;
        let (promo, back) = w.pair(None).await;
        let first = w.put(None, "6", "2031-03-10", Some(LATER)).await;
        let other = async || w.put(None, "4", "2031-03-15", Some(LATER)).await;
        if stood {
            other().await;
        }
        w.damage(&promo, &back, Main::Cancel).await;
        if !stood {
            other().await;
        }
        w.apply(&[&w.cancel(&first[0]).await]).await;
        assert_eq!(w.row(&first[1]).await["state"], "approved", "it stays");
        let days = [LAST, "2031-03-05", "2031-03-20", "2031-04-05"];
        assert_eq!(w.rates(None, &days).await, ["5", "10", "4", "10"]);
        let (s, end) = w
            .try_change(&promo, "end", json!({"effective_to": END}))
            .await;
        assert_eq!(s, 201, "{end}");
        let cancel = w.cancel(&w.returns_on(END).await).await;
        w.apply(&[&text(&end["id"]), &cancel]).await;
        let last = if stood { "10" } else { "-" };
        let sold = w.rates(None, &days).await;
        assert_eq!(sold, ["5", "-", "4", last], "stood: {stood}");
    }
}

/// An end applied after a pair was drafted reaches its return: at the publish of the draft, and at
/// the vote of a pending unit, which first shows it to the reviewer.
pub async fn the_end_of_the_money_reaches_a_draft(open: impl AsyncFn() -> World) {
    let days = [LAST, END, "2031-03-31", LATER];
    for pending in [false, true] {
        let w = open().await;
        let first = w.earlier(None).await;
        let pair = w.temporary(None, "5", (START, END)).await;
        let ids: Vec<&str> = pair.iter().map(String::as_str).collect();
        let unit = if pending {
            Some(w.submit(&ids).await)
        } else {
            None
        };
        w.close(&first, LATER).await;
        match &unit {
            None => {
                w.apply(&ids).await;
            }
            Some(unit) => {
                refused(&w.approve(unit).await, 400, "UNIT_STALE");
                let (s, b) = w.approve_at(unit, 2).await;
                assert_eq!(s, 200, "{b}");
                let read = [item(&b["unit"], &pair[1])["after"]["ends_restored"].clone()];
                assert_eq!(
                    read,
                    [json!([{"price_id": pair[1], "effective_to": LATER}])]
                );
            }
        }
        assert_eq!(
            w.rates(None, &days).await,
            ["5", "10", "10", "-"],
            "{pending}"
        );
    }
}

/// The detail of `CHAIN_MODEL_CHANGED` for two prices that the unit would join on [`END`] or `on`
/// without writing either (D-402, D-566).
fn cannot_join(first: &str, second: &str, on: &str) -> String {
    format!(
        "this unit would join {first} and {second} on {on}, and their package size or metering \
         differs: take one of the two away in the same unit"
    )
}

/// On a usage chain a return that the unit would build is judged as the unit's own prices are
/// (D-402): one that would join two package sizes that no price joined before is not built. The unit
/// applies, and nothing sells after the temporary price until the next price, as on main. Once the
/// next price fits, a later unit builds the return.
pub async fn a_return_that_would_join_two_package_sizes_is_not_built(
    open: impl AsyncFn() -> World,
) {
    let mut w = open().await;
    w.usage().await;
    let promo = w.package(10, START, Some(END)).await;
    assert_eq!(promo.len(), 1, "nothing to return to");
    w.apply(&[&promo[0]]).await;
    let next = w.package(20, LATER, None).await;
    w.apply(&[&next[0]]).await;
    let other = w.package(20, "2031-01-01", None).await;
    let answer = w.publish(&[&other[0]]).await;
    refused(&answer, 400, "CHAIN_MODEL_CHANGED");
    let earlier = w.package(10, "2031-01-01", None).await;
    let unit = w.apply(&[&earlier[0]]).await;
    assert_eq!(
        w.packages().await,
        [
            format!("10 from 2031-01-01 to {START}"),
            format!("10 from {START} to {END}"),
            format!("20 from {LATER} to -"),
        ],
        "no return between them"
    );
    let event = w.announced(&unit).await;
    assert!(event.iter().all(|(id, ..)| *id != next[0]), "{event:?}");
    let cancel = w.cancel(&next[0]).await;
    w.apply(&[&cancel]).await;
    assert_eq!(
        w.packages().await[2..],
        [format!("10 from {END} to -")],
        "the return fits now"
    );
    // A cancel that would build the return: the temporary price ends on its end, up to the 20.
    let mut w = open().await;
    w.usage().await;
    w.apply(&[&w.package(10, "2031-01-01", None).await[0]])
        .await;
    let on_end = w.package(10, END, None).await;
    w.apply(&[&on_end[0]]).await;
    w.close(&on_end[0], "2031-03-15").await;
    let promo = w.package(10, START, Some(END)).await;
    assert_eq!(promo.len(), 1, "the price on its end ends it");
    w.apply(&[&promo[0]]).await;
    let next = w.package(20, LATER, None).await;
    w.apply(&[&next[0]]).await;
    let cancel = w.cancel(&on_end[0]).await;
    let unit = w.submit(&[&cancel]).await;
    let content = &item(&unit, &cancel)["after"];
    let back = restored(content);
    assert_eq!(back["temporary_price_id"], promo[0], "{content}");
    assert_eq!(back["effective_from"], END, "{content}");
    assert_eq!(
        back["price_id"],
        Value::Null,
        "nothing comes back: {content}"
    );
    let (s, b) = w.approve(&unit).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        w.packages().await[1..],
        [
            format!("10 from {START} to {END}"),
            format!("20 from {LATER} to -"),
        ]
    );
}

/// A cut explicit end that comes back may make the same link: the price runs up to the next start
/// again, which was after a gap.
pub async fn an_end_that_comes_back_joins_no_two_package_sizes(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    w.usage().await;
    let first = w.package(10, "2031-01-01", None).await;
    w.apply(&[&first[0]]).await;
    w.close(&first[0], "2031-03-15").await;
    let cut = w.package(10, START, None).await;
    w.apply(&[&cut[0]]).await;
    w.close(&cut[0], "2031-02-20").await;
    let next = w.package(20, END, None).await;
    w.apply(&[&next[0]]).await;
    let before = w.packages().await;
    let cancel = w.cancel(&cut[0]).await;
    let answer = w.publish(&[&cancel]).await;
    refused(&answer, 400, "CHAIN_MODEL_CHANGED");
    says(
        &answer,
        &cannot_join(
            &format!("price {}", first[0]),
            &format!("price {}", next[0]),
            END,
        ),
    );
    assert_eq!(w.packages().await, before, "nothing moved");
    let other = w.cancel(&next[0]).await;
    w.apply(&[&cancel, &other]).await;
    assert_eq!(w.packages().await, ["10 from 2031-01-01 to 2031-03-15"]);
}

/// The other side of a return that the unit would build: the SKU's metering changed inside the
/// temporary window, so the return would read another metering than the temporary price before it.
/// It is not built, and the price in front applies, as on main.
pub async fn a_return_that_would_change_the_metering_is_not_built(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    let sku = w.usage().await;
    let promo = w.package(10, START, Some(END)).await;
    w.apply(&[&promo[0]]).await;
    let mut content = w.catalog.content(sku);
    content.unit = Some("GB".into());
    w.catalog.version(sku, 2, "2031-02-15", content);
    let earlier = w.package(10, "2031-01-01", None).await;
    w.apply(&[&earlier[0]]).await;
    assert_eq!(
        w.packages().await,
        [
            format!("10 from 2031-01-01 to {START}"),
            format!("10 from {START} to {END}"),
        ]
    );
}

/// The metering changes on the very day a temporary price ends. The unit that publishes a pair over
/// it is refused, because the pair's own return would change the metering. A unit that does not
/// publish the return (the cancel of the price on that day) is accepted without it: the day stays
/// empty, and the reviewer reads that nothing comes back. No guard refuses that unit. Before D-566 the
/// temporary price lost its end there and sold on.
pub async fn a_metering_that_changes_on_the_end_leaves_the_day_empty(
    open: impl AsyncFn() -> World,
) {
    let mut w = open().await;
    let sku = w.usage().await;
    let first = w.package(10, "2031-01-01", None).await;
    w.apply(&[&first[0]]).await;
    let on_end = w.package(10, END, None).await;
    w.apply(&[&on_end[0]]).await;
    let promo = w.package(10, START, Some(END)).await;
    w.apply(&[&promo[0]]).await;
    let pair = w.package(10, "2031-03-15", Some(LATER)).await;
    let mut content = w.catalog.content(sku);
    content.unit = Some("GB".into());
    w.catalog.version(sku, 2, END, content.clone());
    content.unit = Some("TB".into());
    w.catalog.version(sku, 3, LATER, content);
    let answer = w.publish(&[&pair[0], &pair[1]]).await;
    refused(&answer, 400, "CHAIN_MODEL_CHANGED");
    let cancel = w.cancel(&on_end[0]).await;
    let unit = w.submit(&[&cancel]).await;
    let nothing = restored(&item(&unit, &cancel)["after"]);
    assert_eq!(nothing["temporary_price_id"], promo[0], "{nothing}");
    assert_eq!(nothing["effective_from"], END, "{nothing}");
    assert_eq!(nothing["price_id"], Value::Null, "{nothing}");
    let (s, b) = w.approve(&unit).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        w.packages().await,
        [
            format!("10 from 2031-01-01 to {START}"),
            format!("10 from {START} to {END}"),
        ]
    );
}

/// A return that has started keeps its place, and the operator reads why at the draft door, at a
/// PATCH that moves a start there and at submit: the return, its temporary price and what to do.
pub async fn the_refusal_for_a_started_return_names_it_at_every_door(
    open: impl AsyncFn() -> World,
) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let next = w.draft(None, "12", END).await;
    let moved = w.draft(None, "13", AFTER).await;
    let started = format!(
        "price {back} is the return of temporary price {promo} on {END} and has started, so no \
         price takes its place: start the price on a later day"
    );
    w.set_day(END);
    for answer in [
        w.try_draft(None, "14", END, None).await,
        w.patch(&moved, json!({"effective_from": END})).await,
        w.publish(&[&next]).await,
    ] {
        refused(&answer, 400, "WINDOW_OVERLAP");
        says(&answer, &started);
    }
    // The listing says what the submit says: that draft removes nothing.
    let listed = w.listed(&next).await;
    assert_eq!(listed["displaces_price_ids"], json!([]), "{listed}");
    // The day before, the return had not started.
    w.set_day(LAST);
    let listed = w.listed(&next).await;
    assert_eq!(listed["displaces_price_ids"], json!([back]), "{listed}");
}

/// One unit that replaces a return and also ends it names the return twice. No change is pending, so
/// the refusal says that the two drafts exclude each other.
pub async fn a_unit_that_replaces_and_ends_a_return_is_told_so(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let next = w.draft(None, "12", END).await;
    let (s, end) = w
        .try_change(&back, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    let answer = w.publish(&[&next, &text(&end["id"])]).await;
    refused(&answer, 409, "PRICE_CHANGE_PENDING");
    says(&answer, &stays(&back, &promo, TWICE));
    w.apply(&[&next]).await;
    assert_eq!(w.row(&back).await["state"], "cancelled");
}

/// What a subscription pinned on `pin` pays on each of `days`, through `GET /resolve`.
async fn held(w: &World, pin: &str, days: &[&str]) -> Vec<String> {
    let mut rates = Vec::new();
    for day in days {
        let binding = w.binding(None, day, Some(pin)).await;
        rates.push(binding["price"]["rate"].as_str().unwrap_or("-").to_owned());
    }
    rates
}

/// Rows that the cancel of a return left before D-566, when its temporary price could stand without
/// an end. They stay as they are on a chain the unit does not touch, and on a day that is over. A unit
/// that touches the chain before that day gives the day its price: such a cancel says nothing about the
/// money, because no operator had ended the temporary price. Subscriptions pinned on the earlier price
/// and on the temporary price then pay that price from that day too, where main's rows had kept the
/// temporary price for good: the one change of what a pinned subscription pays for a day before the
/// unit's own date (D-566).
pub async fn rows_damaged_before_stay_where_no_unit_may_fill_them(open: impl AsyncFn() -> World) {
    let days = [LAST, END, "2031-03-05", "2031-06-01"];
    for (today, dim, sold) in [
        ("2031-03-10", Some("us"), ["5", "5", "5", "5"]),
        ("2031-02-10", Some("us"), ["5", "5", "5", "5"]),
        ("2031-03-10", None, ["5", "5", "5", "9"]),
        ("2031-02-10", None, ["5", "10", "10", "9"]),
    ] {
        let what = format!("today {today}, a unit on {dim:?}");
        let w = open().await;
        let first = w.earlier(None).await;
        let (promo, back) = w.pair(None).await;
        w.damage(&promo, &back, Main::Cancel).await;
        assert_eq!(w.rates(None, &days).await, ["5"; 4], "{what}");
        for pin in [&first, &promo] {
            assert_eq!(held(&w, pin, &days).await, ["5"; 4], "{what}: main's rows");
        }
        w.set_day(today);
        let price = w.draft(dim, "9", "2031-05-01").await;
        let unit = w.submit(&[&price]).await;
        let content = &item(&unit, &price)["after"];
        let (s, b) = w.approve(&unit).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(w.rates(None, &days).await, sold, "{what}");
        for pin in [&first, &promo] {
            assert_eq!(held(&w, pin, &days).await, sold, "{what}: holders");
        }
        let filled = sold[1] == "10";
        assert_eq!(
            content.get("restores").is_some(),
            filled,
            "{what}: {content}"
        );
        let event = w.announced(&text(&unit["id"])).await;
        assert_eq!(
            event.iter().any(|(id, ..)| *id == promo),
            dim.is_none(),
            "{what}: {event:?}"
        );
        if filled {
            let made = w.made(&[]).await;
            assert_eq!(made.len(), 1, "{what}: {made:?}");
            assert_eq!(made[0]["return_of_price_id"], first, "{what}");
        } else {
            assert!(w.made(&[]).await.is_empty(), "{what}");
            assert_eq!(w.row(&promo).await["paired_price_id"], back, "{what}");
        }
    }
    // The return had been cancelled to make place for a price on that day, which goes again.
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    w.damage(&promo, &back, Main::Cancel).await;
    let next = w.next(None).await;
    let cancel = w.cancel(&next).await;
    w.apply(&[&cancel]).await;
    assert_eq!(w.rates(None, &days).await, ["5", "10", "10", "10"]);
    for pin in [&first, &promo] {
        assert_eq!(held(&w, pin, &days).await, ["5", "10", "10", "10"]);
    }
}

/// The temporary price that such a cancel left without an end is ended as its window is read: after
/// its day it sells on, so an operator ends it on any later day; before its day its own end is its
/// recorded one, as the settlement reads it, so a later end is refused and an earlier one counts.
pub async fn a_damaged_temporary_price_ends_as_its_window_is_read(open: impl AsyncFn() -> World) {
    for (today, end, door) in [
        ("2031-03-10", "2031-03-20", 201),
        ("2031-02-10", "2031-03-20", 400),
        ("2031-02-10", "2031-02-20", 201),
    ] {
        let w = open().await;
        w.earlier(None).await;
        let (promo, back) = w.pair(None).await;
        w.damage(&promo, &back, Main::Cancel).await;
        w.set_day(today);
        let body = json!({"effective_to": end});
        let answer = w.try_change(&promo, "end", body).await;
        if door == 400 {
            refused(&answer, 400, "END_DATE_INVALID");
            continue;
        }
        assert_eq!(answer.0, 201, "{today} {end}: {}", answer.1);
        w.apply(&[&text(&answer.1["id"])]).await;
        assert_eq!(w.row(&promo).await["effective_to"], end, "{today}");
        assert_eq!(w.rate(None, end).await, None, "{today}");
    }
}

/// A draft end of the temporary price beside the cancel of its return frees the return, at the
/// door and in the unit, and the day after the temporary price is then empty.
pub async fn an_end_of_the_temporary_price_frees_its_return(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    let answer = w.try_change(&back, "cancel", json!({})).await;
    refused(&answer, 400, "TEMPORARY_PRICE_FIXED");
    says(&answer, &format!(", or {}", end_it(&promo)));
    let (s, end) = w
        .try_change(&promo, "end", json!({"effective_to": END}))
        .await;
    assert_eq!(s, 201, "{end}");
    let cancel = w.cancel(&back).await;
    let alone = w.publish(&[&cancel]).await;
    refused(&alone, 400, "TEMPORARY_PRICE_FIXED");
    w.apply(&[&text(&end["id"]), &cancel]).await;
    assert_eq!(w.row(&back).await["state"], "cancelled");
    assert_eq!(
        w.rates(None, &WHOLE).await,
        ["10", "5", "5", "5", "-", "-", "-"]
    );
    assert!(w.made(&[]).await.is_empty());
}

/// A later temporary price lifts a stop from its end while its return stays (D-566). When the cancel
/// of that price leaves the return to another one that ends on the same day and that stood at the
/// stop too, the stop is over there in that unit already: the return stays and 10 goes on from
/// 04-01. It stays too when the cancel is in the unit of the stop itself. One published after the stop,
/// or in its unit, does not take over: the return goes, and nothing sells.
pub async fn a_stop_is_over_where_a_later_return_changes_its_partner(
    open: impl AsyncFn() -> World,
) {
    for (ended, stood, together) in [
        (true, true, false),
        (false, true, false),
        (true, true, true),
        (false, true, true),
        (true, false, false),
        (false, false, false),
    ] {
        let what = format!("ended {ended}, stood {stood}, together {together}");
        let w = open().await;
        w.earlier(None).await;
        let (promo, back) = w.pair(None).await;
        let later = w.put(None, "6", "2031-03-10", Some(LATER)).await;
        let inner = async || w.put(None, "4", "2031-03-15", Some(LATER)).await;
        let mut other = Vec::new();
        if stood {
            other = inner().await;
            assert_eq!(other.len(), 1, "the return stands on its end");
        }
        let mut stop = Vec::new();
        if ended {
            let (s, end) = w
                .try_change(&back, "end", json!({"effective_to": "2031-03-05"}))
                .await;
            assert_eq!(s, 201, "{end}");
            stop.push(text(&end["id"]));
        } else {
            let (s, end) = w
                .try_change(&promo, "end", json!({"effective_to": END}))
                .await;
            assert_eq!(s, 201, "{end}");
            stop.extend([text(&end["id"]), w.cancel(&back).await]);
        }
        let cancel = w.cancel(&later[0]).await;
        let ids = |ids: &[String]| ids.to_vec();
        if together {
            stop.push(cancel.clone());
        }
        let unit = ids(&stop);
        w.apply(&unit.iter().map(String::as_str).collect::<Vec<_>>())
            .await;
        let days = ["2031-03-07", "2031-03-20", LATER, "2031-05-01"];
        if !together {
            if !stood {
                other = inner().await;
            }
            assert_eq!(w.rates(None, &days).await, ["-", "4", "10", "10"], "{what}");
            w.apply(&[&cancel]).await;
        }
        let last = if stood { "10" } else { "-" };
        assert_eq!(w.rates(None, &days).await, ["-", "4", last, last], "{what}");
        let state = if stood { "approved" } else { "cancelled" };
        assert_eq!(w.row(&later[1]).await["state"], state, "{what}");
        if stood {
            assert_eq!(
                w.row(&later[1]).await["paired_price_id"],
                other[0],
                "{what}"
            );
        }
        // The next unit reads the rows as this one did.
        w.put(None, "30", "2031-06-01", None).await;
        assert_eq!(w.rates(None, &days).await, ["-", "4", last, last], "{what}");
    }
    let w = open().await;
    w.earlier(None).await;
    let (_, back) = w.pair(None).await;
    let later = w.put(None, "6", "2031-03-10", Some(LATER)).await;
    let (s, end) = w
        .try_change(&back, "end", json!({"effective_to": "2031-03-05"}))
        .await;
    assert_eq!(s, 201, "{end}");
    let inner = w.temporary(None, "4", ("2031-03-15", LATER)).await;
    assert_eq!(inner.len(), 1, "the return stands on its end");
    w.apply(&[&text(&end["id"]), &inner[0]]).await;
    let days = ["2031-03-07", "2031-03-20", LATER];
    assert_eq!(w.rates(None, &days).await, ["-", "4", "10"]);
    w.apply(&[&w.cancel(&later[0]).await]).await;
    assert_eq!(w.rates(None, &days).await, ["-", "4", "-"], "in its unit");
}

/// A return stays with its own temporary price while that one stands, also when another one that ends
/// on its day started later (D-566). So a stop that the return lifts keeps its end there: after the
/// cancel of an earlier promotion, whose return the later ones copied, 10 goes on from 04-01. And after
/// the cancel of the stopped temporary price itself, the cancel of a price on 04-01 lifts no stop.
pub async fn a_return_stays_with_its_own_temporary_price(open: impl AsyncFn() -> World) {
    let w = open().await;
    w.earlier(None).await;
    let early = w.put(None, "7", "2031-01-10", Some("2031-01-15")).await;
    let (_, back) = w.pair(None).await;
    let later = w.put(None, "6", "2031-03-10", Some(LATER)).await;
    w.close(&back, "2031-03-05").await;
    let inner = w.put(None, "4", "2031-03-15", Some(LATER)).await;
    assert_eq!(inner.len(), 1, "the return stands on its end");
    w.apply(&[&w.cancel(&early[0]).await]).await;
    let days = [
        "2031-01-12",
        "2031-03-07",
        "2031-03-20",
        LATER,
        "2031-05-01",
    ];
    let sold = ["10", "-", "4", "10", "10"];
    assert_eq!(w.rates(None, &days).await, sold);
    w.put(None, "30", "2031-06-01", None).await;
    assert_eq!(w.rates(None, &days).await, sold, "the next unit");
    assert_eq!(w.row(&later[1]).await["paired_price_id"], later[0]);

    let w = open().await;
    w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    w.put(None, "6", "2031-03-10", Some(LATER)).await;
    w.close(&back, "2031-03-10").await;
    w.put(None, "4", "2031-03-15", Some(LATER)).await;
    w.apply(&[&w.cancel(&promo).await]).await;
    let next = w.put(None, "12", LATER, None).await;
    w.apply(&[&w.cancel(&next[0]).await]).await;
    assert_eq!(
        w.rates(None, &[LAST, "2031-03-20", LATER]).await,
        ["10", "4", "10"]
    );
}

/// A cancel of a return that was applied before D-566 while its temporary price stood without an
/// operator's end says nothing about the money, also once that temporary price goes: the temporary
/// prices that stood at the cancel decide whether it was a stop. Z stands on the end of A, and B ends
/// there too; when A and Z go, in one unit or one after the other, B gets a return to P0. An operator's
/// end of A, before the cancel or after it, makes the cancel a stop, also after A went.
pub async fn an_old_cancel_is_no_stop_when_its_temporary_price_goes(open: impl AsyncFn() -> World) {
    for together in [true, false] {
        for rows in [Main::Cancel, Main::CancelThenEnd, Main::EndThenCancel] {
            let w = open().await;
            w.earlier(None).await;
            let (promo, back) = w.pair(None).await;
            w.damage(&promo, &back, rows).await;
            let next = w.next(None).await;
            let inner = w.put(None, "4", "2031-02-10", Some(END)).await;
            assert_eq!(inner.len(), 1, "the price on its end ends it");
            let cancels = [w.cancel(&promo).await, w.cancel(&next).await];
            if together {
                w.apply(&[&cancels[0], &cancels[1]]).await;
            } else {
                w.apply(&[&cancels[0]]).await;
                w.apply(&[&cancels[1]]).await;
            }
            let after = if let Main::Cancel = rows { "10" } else { "-" };
            assert_eq!(
                w.rates(None, &[EVE, START, LAST, END, LATER]).await,
                ["10", "10", "4", after, after],
                "{rows:?}, together: {together}"
            );
        }
    }
}

/// A unit that a binding blocks says so, also when Products refuses the dated SKU read: the settlement
/// asks whether a return would fit a usage chain, and that question alone refuses nothing. Without the
/// binding the guard of the chain needs the metering, and the unit answers Products' refusal.
pub async fn a_refused_metering_read_does_not_hide_a_binding(open: impl AsyncFn() -> World) {
    for bound in [true, false] {
        for voted in [false, true] {
            let mut w = open().await;
            w.usage().await;
            w.apply(&[&w.package(10, "2031-01-01", None).await[0]])
                .await;
            let on_end = w.package(10, END, None).await;
            w.apply(&[&on_end[0]]).await;
            let promo = w.package(10, START, Some(END)).await;
            assert_eq!(promo.len(), 1, "the price on its end ends it");
            w.apply(&[&promo[0]]).await;
            let cancel = w.cancel(&on_end[0]).await;
            let unit = if voted {
                Some(w.submit(&[&cancel]).await)
            } else {
                None
            };
            if bound {
                w.bind(&on_end[0]).await;
            }
            w.catalog.deny_versions(true);
            let answer = match &unit {
                Some(unit) => w.approve(unit).await,
                None => w.publish(&[&cancel]).await,
            };
            match (bound, voted) {
                (true, false) => refused(&answer, 409, "PRICE_BOUND"),
                (true, true) => refused_at_apply(&answer, "PRICE_BOUND"),
                (false, _) => refused(&answer, 403, "SKU_READ_DENIED"),
            }
            assert_eq!(w.row(&on_end[0]).await["state"], "approved");
        }
    }
}

/// A way out is offered only when the guard of the returns that go passes with it too. One unit
/// cancels the temporary price of an ended return, and on another chain a temporary price whose return
/// a consumer bound after the draft: an end of the first chain's price keeps the stop, and the binding
/// still refuses the unit, so the detail names the binding. The first cancel alone is offered that end.
pub async fn a_way_out_that_a_binding_refuses_is_not_offered(open: impl AsyncFn() -> World) {
    let w = open().await;
    let first = w.earlier(None).await;
    let (promo, back) = w.pair(None).await;
    w.earlier(Some("us")).await;
    let (other, held) = w.pair(Some("us")).await;
    w.close(&back, LATER).await;
    let cancels = [w.cancel(&promo).await, w.cancel(&other).await];
    w.bind(&held).await;
    let way = format!("publish the cancel together with an end of price {first} on {LATER}");
    let answer = w.publish(&[&cancels[0], &cancels[1]]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    let detail = answer.1.to_string();
    assert!(!detail.contains("publish the cancel together"), "{detail}");
    says(&answer, &format!("with an end of price {first} on {LATER}"));
    says(&answer, &format!("price {held} is the return of"));
    says(&answer, "a consumer's binding names it");
    let alone = w.publish(&[&cancels[0]]).await;
    refused(&alone, 400, "PAIR_RETURN_STOPPED");
    says(&alone, &way);
    let (s, end) = w
        .try_change(&first, "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{end}");
    let end = text(&end["id"]);
    let answer = w.publish(&[&cancels[0], &cancels[1], &end]).await;
    refused(&answer, 409, "PRICE_BOUND");
    w.apply(&[&cancels[0], &end]).await;
    assert_eq!(w.rates(None, &[LAST, END, LATER]).await, ["10", "10", "-"]);
}

/// Two units that the code before D-566 applied at one instant of the clock have no order that the
/// rows keep, so neither counts as applied before the other (D-566 lists it as a known limit). A
/// later pair that ties with an end of the first return does not lift that stop: the next unit takes
/// the pair's return, and nothing sells until the next price. With distinct times the return stays.
pub async fn two_old_units_of_one_instant_have_no_order(open: impl AsyncFn() -> World) {
    for tied in [false, true] {
        let w = open().await;
        w.earlier(None).await;
        let (_, back) = w.pair(None).await;
        let later = w.put(None, "6", "2031-03-10", Some("2031-03-20")).await;
        w.close(&back, "2031-03-05").await;
        if tied {
            w.tie(&later, &back).await;
        }
        w.put(None, "30", "2031-05-01", None).await;
        let days = ["2031-03-07", "2031-03-15", "2031-03-25", "2031-05-05"];
        let between = if tied { "-" } else { "10" };
        assert_eq!(
            w.rates(None, &days).await,
            ["-", "6", between, "30"],
            "tied: {tied}"
        );
    }
}

/// A temporary price that ends on the day of a return and was published after a stop does not keep one
/// that stood at the stop from keeping the return (D-566). A has the return, and up to three more
/// temporary prices that end with it are published before the stop or after it, the later ones inside
/// the earlier ones (D-406). When A goes, the return stays, with its id, for one that stood at the stop
/// and is for the same subscriptions, and 10 goes on from 04-01; when that one goes too, for the next
/// such one. Without one, the return goes and nothing sells. While A stands, the return stays with it.
pub async fn a_later_temporary_price_does_not_take_a_return_away(open: impl AsyncFn() -> World) {
    // Each later temporary price, in the order of publication: whether it stood at the stop, and its
    // eligibility.
    let rows: [&[(bool, &str)]; 9] = [
        &[(true, "all"), (false, "all")],
        &[(true, "all"), (false, "new")],
        &[(true, "all"), (false, "all"), (false, "all")],
        &[(true, "all"), (true, "all"), (false, "all")],
        &[(true, "new"), (true, "all"), (false, "all")],
        &[(true, "all"), (true, "new"), (false, "new")],
        &[(true, "new"), (false, "all")],
        &[(false, "all"), (false, "all")],
        &[(true, "all"), (true, "all")],
    ];
    let days = ["2031-03-07", "2031-03-12", LATER, "2031-05-01"];
    for row in rows {
        let w = open().await;
        w.earlier(None).await;
        let (_, back) = w.pair(None).await;
        let first = w.put(None, "6", "2031-03-10", Some(LATER)).await;
        let mut others = Vec::new();
        let mut stopped = false;
        for (at, (stood, eligibility)) in row.iter().enumerate() {
            if !stood && !stopped {
                w.close(&back, "2031-03-05").await;
                stopped = true;
            }
            let from = format!("2031-03-{}", 15 + at);
            let window = (from.as_str(), Some(LATER));
            let (s, b) = w.try_price(None, "4", window, eligibility).await;
            assert_eq!(s, 201, "{b}");
            let made = super::ids(&b);
            assert_eq!(made.len(), 1, "the return stands on its end");
            w.apply(&[&made[0]]).await;
            others.push((made[0].clone(), *stood && *eligibility == "all"));
        }
        if !stopped {
            w.close(&back, "2031-03-05").await;
        }
        let pair = async || w.row(&first[1]).await["paired_price_id"].clone();
        assert_eq!(
            w.rates(None, &days).await,
            ["-", "6", "10", "10"],
            "{row:?}"
        );
        assert_eq!(pair().await, first[0], "its own one stands: {row:?}");
        w.apply(&[&w.cancel(&first[0]).await]).await;
        while let Some(at) = others.iter().position(|(_, keeps)| *keeps) {
            let sold = w.rates(None, &days).await;
            assert_eq!(
                sold,
                ["-", "-", "10", "10"],
                "{row:?}: {} left",
                others.len()
            );
            assert_eq!(w.row(&first[1]).await["state"], "approved", "{row:?}");
            assert_eq!(pair().await, others[at].0, "{row:?}");
            let (gone, _) = others.remove(at);
            w.apply(&[&w.cancel(&gone).await]).await;
        }
        assert_eq!(w.rates(None, &days).await, ["-", "-", "-", "-"], "{row:?}");
        assert_eq!(w.row(&first[1]).await["state"], "cancelled", "{row:?}");
    }
}

/// A way out is offered only when the guard of a usage chain passes with it too (D-402). One unit
/// cancels the temporary price of an ended return, and on another chain a price between two package
/// sizes: an end of the first chain's price keeps the stop, and the link still refuses the unit, so
/// the detail names the link. The first cancel alone is offered that end. When Products refuses the
/// metering that the guard needs, the unit is still refused because of the stop, without an offer.
pub async fn a_way_out_that_the_chain_refuses_is_not_offered(open: impl AsyncFn() -> World) {
    let mut w = open().await;
    w.usage().await;
    let first = w.package(10, "2031-01-01", None).await;
    w.apply(&[&first[0]]).await;
    let pair = w.package(10, START, Some(END)).await;
    w.apply(&[&pair[0], &pair[1]]).await;
    w.close(&pair[1], LATER).await;
    // The recorded end of the 10 comes back when the price that cut it goes, and reaches the 20.
    let us = async |size: &str, from: &str| {
        let body = json!({"price": {"package_size": size, "package_price": "5"},
                          "eligibility": "all", "effective_from": from, "dim_value": "us"});
        let path = format!("/price-book-entries/{}/prices", w.entry);
        let (s, b) = w.post(&path, body).await;
        assert_eq!(s, 201, "{b}");
        let id = super::ids(&b)[0].clone();
        w.apply(&[&id]).await;
        id
    };
    let small = us("10", "2031-01-01").await;
    w.close(&small, "2031-03-15").await;
    let cut = us("10", START).await;
    w.close(&cut, "2031-02-20").await;
    let large = us("20", END).await;
    let cancels = [w.cancel(&pair[0]).await, w.cancel(&cut).await];
    let end = format!("an end of price {} on {LATER}", first[0]);
    let answer = w.publish(&[&cancels[0], &cancels[1]]).await;
    refused(&answer, 400, "PAIR_RETURN_STOPPED");
    let detail = answer.1.to_string();
    assert!(!detail.contains("publish the cancel together"), "{detail}");
    says(&answer, &format!("with {end}, this unit would join"));
    says(
        &answer,
        &cannot_join(&format!("price {small}"), &format!("price {large}"), END),
    );
    w.catalog.deny_versions(true);
    let denied = w.publish(&[&cancels[0], &cancels[1]]).await;
    refused(&denied, 400, "PAIR_RETURN_STOPPED");
    let detail = denied.1.to_string();
    assert!(!detail.contains("publish the cancel together"), "{detail}");
    w.catalog.deny_versions(false);
    let alone = w.publish(&[&cancels[0]]).await;
    refused(&alone, 400, "PAIR_RETURN_STOPPED");
    says(&alone, &format!("publish the cancel together with {end}"));
    let (s, b) = w
        .try_change(&first[0], "end", json!({"effective_to": LATER}))
        .await;
    assert_eq!(s, 201, "{b}");
    let end = text(&b["id"]);
    let answer = w.publish(&[&cancels[0], &cancels[1], &end]).await;
    refused(&answer, 400, "CHAIN_MODEL_CHANGED");
    w.apply(&[&cancels[0], &end]).await;
}

/// A unit over two entries is told everything that an offered way out would meet: a refusal of the other
/// entry by any other rule comes before the stop, at submit and at the vote, and the stops of both entries
/// come together, each with its way out. With both ends the unit applies.
pub async fn a_way_out_counts_the_other_entries_of_the_unit(open: impl AsyncFn() -> World) {
    for voted in [false, true] {
        for bound in [true, false] {
            let mut w = open().await;
            let first = w.earlier(None).await;
            let (promo, back) = w.pair(None).await;
            let one = w.cancel(&promo).await;
            let entry = w.entry;
            w.usage().await;
            let small = w.package(10, "2031-01-01", None).await;
            w.apply(&[&small[0]]).await;
            let pair = w.package(10, START, Some(END)).await;
            w.apply(&[&pair[0], &pair[1]]).await;
            let two = w.cancel(&pair[0]).await;
            let unit = if voted {
                Some(w.submit(&[&one, &two]).await)
            } else {
                None
            };
            if bound {
                w.bind(&pair[1]).await;
            } else {
                w.close(&pair[1], LATER).await;
            }
            w.entry = entry;
            w.close(&back, LATER).await;
            let answer = match &unit {
                Some(unit) => w.approve(unit).await,
                None => w.publish(&[&one, &two]).await,
            };
            let ways = [&first, &small[0]].map(|target| {
                format!("publish the cancel together with an end of price {target} on {LATER}")
            });
            match (bound, voted) {
                (true, false) => refused(&answer, 409, "PRICE_BOUND"),
                (true, true) => refused_at_apply(&answer, "PRICE_BOUND"),
                (false, false) => refused(&answer, 400, "PAIR_RETURN_STOPPED"),
                (false, true) => refused_at_apply(&answer, "PAIR_RETURN_STOPPED"),
            }
            if bound {
                continue;
            }
            for way in &ways {
                says(&answer, way);
            }
            if let Some(unit) = &unit {
                let withdraw = format!("/approval-units/{}/withdraw", text(&unit["id"]));
                let (s, b) = w.post(&withdraw, json!({})).await;
                assert_eq!(s, 200, "{b}");
            }
            let mut ids = vec![one, two];
            for target in [&first, &small[0]] {
                let (s, b) = w
                    .try_change(target, "end", json!({"effective_to": LATER}))
                    .await;
                assert_eq!(s, 201, "{b}");
                ids.push(text(&b["id"]));
            }
            w.apply(&ids.iter().map(String::as_str).collect::<Vec<_>>())
                .await;
        }
    }
}

/// A return that a price of its own unit displaced was never applied, so it does not end a stop of that
/// unit (D-566). One unit stops the return of a pair and publishes a later pair, with a price of 12 on its
/// end or without one. Before D-566 the cancel of an outer temporary price left its return, which sells
/// 10 on the end of the inner one. The stop reaches that return when the price took the place of the
/// unit's own: 12 comes back there. The listing and the reviewer say so, and a later unit of the chain,
/// which reads the stop from the rows, changes nothing. When the later pair's return is approved, 10 is owed again from its
/// day, and the old return stays.
pub async fn a_displaced_return_of_the_unit_ends_no_stop(open: impl AsyncFn() -> World) {
    let (from, until, last) = ("2031-03-10", "2031-03-20", "2031-06-01");
    let days = [LAST, "2031-03-07", from, until, "2031-05-15", last];
    for ended in [true, false] {
        for displaced in [true, false] {
            let what = format!("ended: {ended}, displaced: {displaced}");
            let w = open().await;
            w.earlier(None).await;
            let (promo, back) = w.pair(None).await;
            let outer = w.put(None, "6", "2031-05-01", Some(last)).await;
            let inner = w.put(None, "4", "2031-05-10", Some(last)).await;
            assert_eq!(inner.len(), 1, "the return stands on its end");
            w.cancel_alone(&outer[0], (&back, "2031-05-10")).await;
            let sold = w.rates(None, &days).await;
            assert_eq!(sold, ["5", "10", "10", "10", "4", "10"], "{what}");
            let (target, end) = if ended {
                (&back, "2031-03-05")
            } else {
                (&promo, END)
            };
            let body = json!({"effective_to": end});
            let (s, b) = w.try_change(target, "end", body).await;
            assert_eq!(s, 201, "{b}");
            let mut unit = vec![text(&b["id"])];
            if !ended {
                unit.push(w.cancel(&back).await);
            }
            let later = w.temporary(None, "7", (from, until)).await;
            unit.extend(later.iter().cloned());
            let next = if displaced {
                Some(w.draft(None, "12", until).await)
            } else {
                None
            };
            unit.extend(next.clone());
            let ids: Vec<&str> = unit.iter().map(String::as_str).collect();
            let gone = json!([later[1], outer[1]]);
            if let Some(next) = &next {
                let listed = w.listed(next).await;
                assert_eq!(listed["displaces_price_ids"], gone, "{what}: {listed}");
            }
            let unit = w.submit(&ids).await;
            if let Some(next) = &next {
                let content = &item(&unit, next)["after"];
                assert_eq!(content["displaces_price_ids"], gone, "{what}: {content}");
            }
            let (s, b) = w.approve(&unit).await;
            assert_eq!(s, 200, "{what}: {b}");
            let again = if displaced { "12" } else { "10" };
            let sold = ["5", "-", "7", again, "4", again];
            assert_eq!(w.rates(None, &days).await, sold, "{what}");
            let state = |gone: bool| if gone { "cancelled" } else { "approved" };
            for id in [&later[1], &outer[1]] {
                assert_eq!(w.row(id).await["state"], state(displaced), "{what}");
            }
            w.put(None, "30", "2031-07-01", None).await;
            let then = w.rates(None, &days).await;
            assert_eq!(then, sold, "{what}: after a later unit");
        }
    }
}
