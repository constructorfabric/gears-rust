#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::collections::{BTreeMap, HashMap};

use bss_approvals_sdk::{InboxUnit, Order, SortField, SortKey};

use super::merge::{self, SourceAnswer};
use crate::test_support::{self, page_after};

fn ids_of(units: &[InboxUnit]) -> Vec<u128> {
    units.iter().map(|unit| unit.id.as_u128()).collect()
}

fn page(
    names: &[&str],
    catalog: &HashMap<&str, Vec<InboxUnit>>,
    order: Order,
    limit: u32,
    keys: &BTreeMap<String, Option<SortKey>>,
) -> merge::MergedPage {
    page_in(names, catalog, SortField::SubmittedAt, order, limit, keys)
}

/// One merged round in `sort` and `order`, each source answering its keyset page after its key.
fn page_in(
    names: &[&str],
    catalog: &HashMap<&str, Vec<InboxUnit>>,
    sort: SortField,
    order: Order,
    limit: u32,
    keys: &BTreeMap<String, Option<SortKey>>,
) -> merge::MergedPage {
    let pages: Vec<SourceAnswer> = names
        .iter()
        .map(|name| {
            let after = keys.get(*name).copied().flatten();
            let (units, has_more) = page_after(
                catalog.get(name).map_or(&[], Vec::as_slice),
                sort,
                order,
                limit,
                after,
            );
            SourceAnswer {
                source: (*name).to_owned(),
                units,
                has_more,
            }
        })
        .collect();
    merge::merge(sort, order, limit, keys, pages)
}

fn walk(
    names: &[&str],
    catalog: &HashMap<&str, Vec<InboxUnit>>,
    order: Order,
    limit: u32,
) -> Vec<u128> {
    walk_in(names, catalog, SortField::SubmittedAt, order, limit)
}

/// Every page of a walk in `sort` and `order`, each continuation after the keys the last page
/// left.
fn walk_in(
    names: &[&str],
    catalog: &HashMap<&str, Vec<InboxUnit>>,
    sort: SortField,
    order: Order,
    limit: u32,
) -> Vec<u128> {
    let mut keys = BTreeMap::new();
    let mut out = Vec::new();
    for _ in 0..100 {
        let merged = page_in(names, catalog, sort, order, limit, &keys);
        assert!(
            !merged.units.is_empty() || !merged.has_more,
            "a cursor that takes nothing must not continue"
        );
        if merged.units.is_empty() {
            break;
        }
        out.extend(ids_of(&merged.units));
        if !merged.has_more {
            break;
        }
        keys = merged.keys;
    }
    out
}

fn catalog<'a>(rows: &'a [(&'a str, i64, u128)]) -> HashMap<&'a str, Vec<InboxUnit>> {
    let mut out: HashMap<&str, Vec<InboxUnit>> = HashMap::new();
    for (name, secs, id) in rows {
        out.entry(*name)
            .or_default()
            .push(test_support::unit(name, *secs, *id));
    }
    out
}

#[test]
fn interleaved_both_orders_for_one_two_and_three_sources() {
    let rows = [
        ("a", 1, 1),
        ("a", 4, 4),
        ("b", 2, 2),
        ("b", 5, 5),
        ("c", 3, 3),
        ("c", 6, 6),
    ];
    let full = catalog(&rows);
    for names in [vec!["a"], vec!["a", "b"], vec!["a", "b", "c"]] {
        let subset: HashMap<&str, Vec<InboxUnit>> = names
            .iter()
            .filter_map(|name| full.get(name).map(|units| (*name, units.clone())))
            .collect();
        let mut expect: Vec<u128> = subset
            .values()
            .flat_map(|units| units.iter().map(|unit| unit.id.as_u128()))
            .collect();
        expect.sort_unstable();
        let asc = walk(&names, &subset, Order::Asc, 2);
        let mut desc_expect = expect.clone();
        desc_expect.reverse();
        assert_eq!(asc, expect, "{names:?}");
        assert_eq!(
            walk(&names, &subset, Order::Desc, 2),
            desc_expect,
            "{names:?}"
        );
    }
}

#[test]
fn equal_instant_breaks_the_tie_by_id_in_the_same_direction() {
    let rows = catalog(&[("a", 5, 2), ("b", 5, 1)]);
    assert_eq!(walk(&["a", "b"], &rows, Order::Asc, 10), vec![1, 2]);
    assert_eq!(walk(&["a", "b"], &rows, Order::Desc, 10), vec![2, 1]);
}

#[test]
fn an_empty_source_does_not_drop_or_repeat_the_others() {
    let rows = catalog(&[("b", 1, 1), ("b", 2, 2)]);
    assert_eq!(walk(&["a", "b"], &rows, Order::Asc, 1), vec![1, 2]);
}

#[test]
fn a_full_page_with_has_more_advances_the_key_including_one_source() {
    let rows = catalog(&[("a", 1, 1), ("a", 2, 2), ("a", 3, 3), ("b", 10, 10)]);
    for names in [vec!["a"], vec!["a", "b"]] {
        let subset: HashMap<&str, Vec<InboxUnit>> = names
            .iter()
            .filter_map(|name| rows.get(name).map(|units| (*name, units.clone())))
            .collect();
        let first = page(&names, &subset, Order::Asc, 2, &BTreeMap::new());
        assert!(first.has_more);
        assert_eq!(ids_of(&first.units), vec![1, 2]);
        let key = first.keys.get("a").copied().flatten().expect("a moved");
        assert_eq!(key.id.as_u128(), 2);
        let second = page(&names, &subset, Order::Asc, 2, &first.keys);
        assert!(!ids_of(&second.units).contains(&1));
        assert!(!ids_of(&second.units).contains(&2));
        assert!(ids_of(&second.units).contains(&3));
    }
}

#[test]
fn an_ascending_insert_into_a_short_sources_unread_range_appears_where_its_key_falls() {
    let mut rows = catalog(&[("a", 1, 1), ("b", 2, 2), ("b", 3, 3), ("b", 4, 4)]);
    let names = ["a", "b"];
    let first = page(&names, &rows, Order::Asc, 2, &BTreeMap::new());
    assert_eq!(ids_of(&first.units), vec![1, 2]);
    rows.get_mut("a").unwrap().push(test_support::unit_at(
        "a",
        test_support::at_micros(2, 500_000),
        25,
    ));
    let second = page(&names, &rows, Order::Asc, 2, &first.keys);
    assert_eq!(ids_of(&second.units), vec![25, 3]);
}

#[test]
fn a_descending_insert_now_does_not_appear_later_in_the_walk() {
    let mut rows = catalog(&[("a", 4, 4), ("a", 3, 3), ("a", 2, 2), ("a", 1, 1)]);
    let names = ["a"];
    let first = page(&names, &rows, Order::Desc, 2, &BTreeMap::new());
    assert_eq!(ids_of(&first.units), vec![4, 3]);
    rows.get_mut("a")
        .unwrap()
        .push(test_support::unit("a", 9, 9));
    let rest = walk_from(&names, &rows, Order::Desc, 2, first.keys);
    assert!(!rest.contains(&9), "{rest:?}");
    assert_eq!(rest, vec![2, 1]);
}

fn walk_from(
    names: &[&str],
    catalog: &HashMap<&str, Vec<InboxUnit>>,
    order: Order,
    limit: u32,
    mut keys: BTreeMap<String, Option<SortKey>>,
) -> Vec<u128> {
    let mut out = Vec::new();
    for _ in 0..100 {
        let merged = page(names, catalog, order, limit, &keys);
        if merged.units.is_empty() {
            assert!(!merged.has_more);
            break;
        }
        out.extend(ids_of(&merged.units));
        if !merged.has_more {
            break;
        }
        keys = merged.keys;
    }
    out
}

#[test]
fn a_unit_that_leaves_the_narrowing_is_not_skipped_and_not_repeated() {
    let mut rows = catalog(&[("a", 1, 1), ("a", 2, 2), ("a", 3, 3), ("a", 4, 4)]);
    let names = ["a"];
    let first = page(&names, &rows, Order::Asc, 2, &BTreeMap::new());
    assert_eq!(ids_of(&first.units), vec![1, 2]);
    rows.get_mut("a")
        .unwrap()
        .retain(|unit| unit.id.as_u128() != 3);
    let rest = walk_from(&names, &rows, Order::Asc, 2, first.keys);
    assert_eq!(rest, vec![4]);
}

#[test]
fn every_unit_appears_once_for_limit_1_2_and_50() {
    let rows = catalog(&[
        ("a", 1, 1),
        ("b", 2, 2),
        ("a", 3, 3),
        ("c", 4, 4),
        ("b", 5, 5),
        ("c", 6, 6),
        ("a", 7, 7),
    ]);
    let names = ["a", "b", "c"];
    for limit in [1, 2, 50] {
        for order in [Order::Asc, Order::Desc] {
            let seen = walk(&names, &rows, order, limit);
            let mut sorted = seen.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted, vec![1, 2, 3, 4, 5, 6, 7], "{order:?} {limit}");
            assert_eq!(seen.len(), 7, "{order:?} {limit}");
            let expected: Vec<u128> = match order {
                Order::Asc => vec![1, 2, 3, 4, 5, 6, 7],
                Order::Desc => vec![7, 6, 5, 4, 3, 2, 1],
            };
            assert_eq!(seen, expected, "{order:?} {limit}");
        }
    }
}

/// `(source, submitted_at secs, id, escalates_at secs)`: one unit of a source catalog.
type EscalatingRow<'a> = (&'a str, i64, u128, Option<i64>);

/// The rows as source catalogs.
fn escalating<'a>(rows: &'a [EscalatingRow<'a>]) -> HashMap<&'a str, Vec<InboxUnit>> {
    let mut out: HashMap<&str, Vec<InboxUnit>> = HashMap::new();
    for (name, secs, id, escalates) in rows {
        let mut unit = test_support::unit(name, *secs, *id);
        unit.escalates_at = escalates.map(test_support::at);
        out.entry(*name).or_default().push(unit);
    }
    out
}

#[test]
fn escalates_at_orders_by_escalation_then_submission_then_id() {
    // Ids 1..=3 escalate (3 and 2 at the same instant, so `submitted_at` decides between them);
    // 4 and 5 never do.
    let rows = escalating(&[
        ("a", 10, 1, Some(300)),
        ("a", 20, 2, Some(100)),
        ("a", 30, 3, Some(100)),
        ("a", 40, 4, None),
        ("a", 50, 5, None),
    ]);
    assert_eq!(
        walk_in(&["a"], &rows, SortField::EscalatesAt, Order::Asc, 10),
        vec![2, 3, 1, 4, 5]
    );
    assert_eq!(
        walk_in(&["a"], &rows, SortField::EscalatesAt, Order::Desc, 10),
        vec![1, 3, 2, 5, 4]
    );
}

#[test]
fn a_null_escalates_at_is_last_in_both_directions() {
    // The units that never escalate are the oldest and the newest submitted: neither end of the
    // submitted order pulls them ahead of a unit that escalates.
    let rows = escalating(&[
        ("a", 1, 1, None),
        ("a", 5, 2, Some(50)),
        ("a", 6, 3, Some(60)),
        ("a", 9, 4, None),
    ]);
    // The whole walk is pinned, every unit exactly once: the units that escalate by
    // `escalates_at`, then the null group by `(submitted_at, id)`, both in the asked direction.
    // A page of one and a page that takes everything walk the same order.
    for limit in [1, 50] {
        assert_eq!(
            walk_in(&["a"], &rows, SortField::EscalatesAt, Order::Asc, limit),
            vec![2, 3, 1, 4],
            "asc {limit}"
        );
        assert_eq!(
            walk_in(&["a"], &rows, SortField::EscalatesAt, Order::Desc, limit),
            vec![3, 2, 4, 1],
            "desc {limit}"
        );
    }
}

#[test]
fn escalates_at_merges_mixed_sources_and_one_without_escalation() {
    // `orders` escalates; `pricing` has no escalation, so all its keys are null and its page is
    // its submitted order, which the null group keeps.
    let rows = escalating(&[
        ("orders", 30, 1, Some(500)),
        ("orders", 10, 2, Some(200)),
        ("orders", 20, 3, None),
        ("pricing", 5, 4, None),
        ("pricing", 25, 5, None),
        ("products", 15, 6, Some(200)),
    ]);
    let names = ["orders", "pricing", "products"];
    for limit in [1, 2, 50] {
        assert_eq!(
            walk_in(&names, &rows, SortField::EscalatesAt, Order::Asc, limit),
            vec![2, 6, 1, 4, 3, 5],
            "asc {limit}"
        );
        assert_eq!(
            walk_in(&names, &rows, SortField::EscalatesAt, Order::Desc, limit),
            vec![1, 6, 2, 5, 3, 4],
            "desc {limit}"
        );
    }
}

#[test]
fn an_escalates_at_page_continues_across_two_rounds_without_a_gap_or_a_repeat() {
    let rows = escalating(&[
        ("a", 1, 1, Some(40)),
        ("a", 2, 2, None),
        ("a", 3, 3, Some(10)),
        ("b", 4, 4, Some(30)),
        ("b", 5, 5, None),
        ("b", 6, 6, Some(20)),
    ]);
    let names = ["a", "b"];
    let first = page_in(
        &names,
        &rows,
        SortField::EscalatesAt,
        Order::Asc,
        3,
        &BTreeMap::new(),
    );
    assert_eq!(ids_of(&first.units), vec![3, 6, 4]);
    assert!(first.has_more);
    // Each source's key is the last unit taken from it, escalation included.
    let a = first.keys["a"].expect("a moved");
    assert_eq!(
        (a.id.as_u128(), a.escalates_at),
        (3, Some(test_support::at(10)))
    );
    let b = first.keys["b"].expect("b moved");
    assert_eq!(
        (b.id.as_u128(), b.escalates_at),
        (4, Some(test_support::at(30)))
    );
    let second = page_in(
        &names,
        &rows,
        SortField::EscalatesAt,
        Order::Asc,
        3,
        &first.keys,
    );
    assert_eq!(ids_of(&second.units), vec![1, 2, 5]);
    assert!(!second.has_more);
}

#[test]
fn submitted_at_ignores_escalates_at() {
    let rows = escalating(&[("a", 1, 1, None), ("a", 2, 2, Some(1)), ("b", 3, 3, None)]);
    assert_eq!(
        walk_in(&["a", "b"], &rows, SortField::SubmittedAt, Order::Asc, 1),
        vec![1, 2, 3]
    );
}

/// A source page is in order when every unit sorts strictly after the asked key and after the
/// unit before it; a page out of order, one repeating a unit, and one starting at or before the
/// key are not.
#[test]
fn a_page_is_in_order_only_when_each_unit_sorts_strictly_after_the_last() {
    let units = |rows: &[(i64, u128)]| -> Vec<InboxUnit> {
        rows.iter()
            .map(|(secs, id)| test_support::unit("p", *secs, *id))
            .collect()
    };
    let key = |secs, id| Some(SortKey::of(&test_support::unit("p", secs, id)));
    let asc = |after, rows: &[(i64, u128)]| {
        merge::in_order(SortField::SubmittedAt, Order::Asc, after, &units(rows))
    };
    assert!(asc(None, &[]));
    assert!(asc(None, &[(1, 1), (2, 2), (2, 3)]));
    assert!(asc(key(1, 1), &[(2, 2)]));
    assert!(!asc(None, &[(2, 2), (1, 1)]), "out of order");
    assert!(!asc(None, &[(1, 1), (1, 1)]), "a repeated unit");
    assert!(!asc(key(2, 2), &[(2, 2)]), "the asked key itself");
    assert!(!asc(key(2, 2), &[(1, 1)]), "before the asked key");
    // The same rows read newest first are in order descending.
    assert!(merge::in_order(
        SortField::SubmittedAt,
        Order::Desc,
        key(3, 3),
        &units(&[(2, 3), (2, 2), (1, 1)])
    ));
    // Under `escalates_at` a unit that escalates comes before every unit that does not.
    let mut escalating = test_support::unit("p", 5, 5);
    escalating.escalates_at = Some(test_support::at(9));
    let plain = test_support::unit("p", 1, 1);
    assert!(merge::in_order(
        SortField::EscalatesAt,
        Order::Asc,
        None,
        &[escalating.clone(), plain.clone()]
    ));
    assert!(!merge::in_order(
        SortField::EscalatesAt,
        Order::Asc,
        None,
        &[plain, escalating]
    ));
}
