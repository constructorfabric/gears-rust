//! What the settlement names and leaves alone. Which money sells on which day, after any sequence of
//! units, is proved by `tests/price_chain_search.rs`.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::*;
use crate::domain::{
    money::PriceData,
    price::{Eligibility, normalize_windows, temporary},
    price_book_entry::Model,
    test_support::{date, dec, spec},
};

const ENTRY: Uuid = Uuid::from_u128(100);
const TODAY: &str = "2030-12-01";

fn id(v: i32) -> Uuid {
    Uuid::from_u128(u128::try_from(v).unwrap())
}
/// An approved ordinary price of the default chain, number `v`, at `rate` from `from`.
fn price(v: i32, rate: &str, from: &str) -> Price {
    Price {
        id: id(v),
        price_book_entry_id: ENTRY,
        version_no: v,
        dim_value: None,
        model: Model::PerUnit,
        currency: spec("EUR", 2),
        price: Some(PriceData::PerUnit { rate: dec(rate) }),
        min_fee: None,
        eligibility: Eligibility::All,
        effective_from: date(from),
        effective_to: None,
        temporary_until: None,
        paired_price_id: None,
        return_of_price_id: None,
        closed_explicitly: false,
        state: PriceState::Approved,
    }
}
/// An entry's approved prices and what its operators recorded.
#[derive(Clone, Default)]
struct Entry {
    chain: Vec<Price>,
    records: Records,
}
impl Entry {
    /// P0, number 1: rate 10 from 2031-01-01.
    fn new() -> Self {
        let mut entry = Self::default();
        entry.put(1, "10", "2031-01-01");
        entry
    }
    fn put(&mut self, v: i32, rate: &str, from: &str) {
        self.chain.push(price(v, rate, from));
        normalize_windows(&mut self.chain);
    }
    /// A temporary price as the create builds it, number `v`, and its return `v + 1`.
    fn put_temporary(&mut self, v: i32, rate: &str, (from, until): (&str, &str)) {
        let promo = price(v, rate, from);
        let built = temporary(&self.chain, promo, date(until), id(v + 1)).unwrap();
        for p in &built {
            if let Some(back) = p.return_of_price_id {
                self.records.lines.insert(p.id, back);
            }
        }
        self.chain.extend(built);
        normalize_windows(&mut self.chain);
    }
    /// An operator's end of `v`.
    fn end(&mut self, v: i32, on: &str) {
        let closed = price::end_price(&self.chain, id(v), date(on)).unwrap();
        let target = self.chain.iter_mut().find(|p| p.id == id(v)).unwrap();
        *target = closed;
        self.records.ends.entry(id(v)).or_default().insert(date(on));
        normalize_windows(&mut self.chain);
    }
    /// An operator's stop of P0's money from `at`, made on a return that started on `from`.
    fn stop(&mut self, from: &str, at: &str, until: Option<&str>) {
        self.records.stops.push(Stop {
            restores: id(1),
            dim_value: None,
            from: date(from),
            at: date(at),
            until: until.map(date),
            heirs: BTreeSet::new(),
            back: Uuid::nil(),
            ended: true,
        });
    }
    /// Settle a unit of `cancels` by number (each cancel row is number + 1000) and of the prices
    /// `own`, which stand in the chain already.
    fn settle(&self, cancels: &[i32], own: &[i32], today: &str) -> Settled {
        let mut next = 500;
        settle(
            Removal {
                chain: self.chain.clone(),
                displaced: Vec::new(),
                cancels: cancels.iter().map(|v| (id(*v), id(v + 1000))).collect(),
                records: self.records.clone(),
                touched: BTreeSet::from([None]),
                items: own
                    .iter()
                    .copied()
                    .chain(cancels.iter().map(|v| v + 1000))
                    .map(id)
                    .collect(),
                today: date(today),
            },
            100,
            || {
                next += 1;
                id(next)
            },
            |_, _| true,
        )
        .unwrap()
    }
}
/// Each price of a settled chain by start: its number, end, and whether the end is its own.
fn windows(settled: &Settled) -> Vec<(i32, Option<Date>, bool)> {
    let mut chain: Vec<&Price> = settled.chain.iter().collect();
    chain.sort_by_key(|p| p.effective_from);
    chain
        .iter()
        .map(|p| (p.version_no, p.effective_to, p.closed_explicitly))
        .collect()
}

/// A price ends on the first end recorded after its own start. For the last return of a row of
/// temporary prices that is the end of the price behind the row, however long the row is; an end that
/// an earlier return got is over before the last one starts.
#[test]
fn the_last_return_of_any_row_ends_where_its_money_ends() {
    for promotions in 1..=20 {
        for stopped in [false, true] {
            let mut entry = Entry::new();
            entry.end(1, "2032-06-01");
            for k in 0..promotions {
                let from = date("2031-01-11") + time::Duration::days(i64::from(10 * k));
                let until = from + time::Duration::days(5);
                let window = (from.to_string(), until.to_string());
                entry.put_temporary(10 + 2 * k, "5", (&window.0, &window.1));
            }
            // An operator ended the first return, before the second temporary price.
            if stopped && promotions > 1 {
                entry.stop("2031-01-16", "2031-01-19", Some("2031-01-26"));
            }
            let last = 11 + 2 * (promotions - 1);
            entry.put(400, "20", "2032-01-01");
            let settled = entry.settle(&[400], &[], TODAY);
            let expected = (id(last), date("2032-06-01"), id(1400));
            assert!(
                settled.restored.contains(&expected),
                "{promotions}, {stopped}: {:?}",
                settled.restored
            );
        }
    }
}

/// An outer temporary price that an operator ended early ends the return of a pair inside it there.
#[test]
fn a_nested_return_ends_with_the_early_end_of_its_outer_price() {
    let mut entry = Entry::new();
    entry.put_temporary(10, "7", ("2031-01-15", "2031-04-01"));
    entry.end(10, "2031-03-15");
    entry.put_temporary(20, "5", ("2031-02-01", "2031-03-01"));
    let settled = entry.settle(&[], &[20, 21], TODAY);
    let nested = settled.chain.iter().find(|p| p.id == id(21)).unwrap();
    assert_eq!(nested.effective_to, Some(date("2031-03-15")));
    assert_eq!(
        settled.restored,
        [(id(21), date("2031-03-15"), id(21))],
        "the reviewer reads it in the content of the return itself"
    );
}

/// A cancelled temporary price takes its return, and not the returns after it: each of them would be
/// built again as it is, so it stays. A price in front of the row replaces all of them.
#[test]
fn a_return_that_would_be_built_again_stays() {
    let mut entry = Entry::new();
    entry.put_temporary(10, "5", ("2031-02-01", "2031-02-10"));
    entry.put_temporary(20, "6", ("2031-03-01", "2031-03-10"));
    entry.put_temporary(30, "7", ("2031-04-01", "2031-04-10"));
    let settled = entry.settle(&[10], &[], TODAY);
    assert_eq!(settled.taken, BTreeSet::from([id(11)]));
    assert!(settled.ends.is_empty());
    let stays: Vec<i32> = windows(&settled).iter().map(|(v, ..)| *v).collect();
    assert_eq!(stays, [1, 20, 21, 30, 31]);
    // The line now starts with a return that is gone: its price still takes the row with it.
    let mut later = entry.clone();
    later.chain = settled.chain;
    let gone = later.settle(&[1], &[], TODAY);
    assert_eq!(gone.taken, BTreeSet::from([id(21), id(31)]));
    // A price that takes the place of the first return: the returns after it bring that price back.
    let back = entry.chain.iter().position(|p| p.id == id(11)).unwrap();
    let back = entry.chain.remove(back);
    entry.put(40, "12", "2031-02-10");
    let mut next = 500;
    let settled = settle(
        Removal {
            chain: entry.chain.clone(),
            displaced: vec![(back, id(40))],
            cancels: Vec::new(),
            records: entry.records.clone(),
            touched: BTreeSet::from([None]),
            items: vec![id(40)],
            today: date(TODAY),
        },
        100,
        || {
            next += 1;
            id(next)
        },
        |_, _| true,
    )
    .unwrap();
    assert_eq!(settled.taken, BTreeSet::from([id(21), id(31)]));
    let built: Vec<_> = settled.ends.iter().map(|e| (e.temporary, e.by)).collect();
    assert_eq!(built, [(id(20), id(40)), (id(30), id(40))]);
    for p in settled.chain.iter().filter(|p| p.version_no > 100) {
        assert_eq!(p.return_of_price_id, Some(id(40)));
    }
}

/// Two temporary prices that end on one day, for other subscriptions: the one that started later has
/// the return. When the return loses a return that it copied, it stays with that one, and the other
/// one does not replace it with a return for its own subscriptions.
#[test]
fn a_return_stays_with_the_temporary_price_that_started_last() {
    let mut entry = Entry::new();
    entry.put_temporary(10, "6", ("2031-01-10", "2031-01-20"));
    let mut lone = price(20, "5", "2031-02-01");
    lone.temporary_until = Some(date("2031-03-01"));
    lone.eligibility = Eligibility::New;
    let mut last = price(30, "4", "2031-02-10");
    last.temporary_until = Some(date("2031-03-01"));
    last.paired_price_id = Some(id(31));
    let mut back = price(31, "10", "2031-03-01");
    (back.paired_price_id, back.return_of_price_id) = (Some(id(30)), Some(id(11)));
    entry.records.lines.insert(id(31), id(11));
    entry.chain.extend([lone, last, back]);
    normalize_windows(&mut entry.chain);
    let settled = entry.settle(&[10], &[], TODAY);
    assert_eq!(settled.taken, BTreeSet::from([id(11)]), "the return stays");
    let pair = |v: i32| {
        let p = settled.chain.iter().find(|p| p.id == id(v)).unwrap();
        p.paired_price_id
    };
    assert_eq!((pair(30), pair(31)), (Some(id(31)), Some(id(30))));
    assert_eq!(pair(20), None);
}

/// Each return the unit builds takes the next number, by day, and names the item that took the price
/// of that day away, else the unit's own price that it brings back.
#[test]
fn a_built_return_names_its_number_and_its_item() {
    let mut entry = Entry::new();
    entry.put(2, "12", "2031-03-01");
    entry.put(3, "13", "2031-05-01");
    entry.put_temporary(10, "5", ("2031-02-01", "2031-03-01"));
    entry.put_temporary(20, "6", ("2031-04-01", "2031-05-01"));
    let settled = entry.settle(&[3, 2], &[], TODAY);
    let built: Vec<_> = settled
        .ends
        .iter()
        .map(|e| (e.temporary, e.on, e.by))
        .collect();
    assert_eq!(
        built,
        [
            (id(10), date("2031-03-01"), id(1002)),
            (id(20), date("2031-05-01"), id(1003)),
        ]
    );
    assert_eq!(
        windows(&settled),
        [
            (1, Some(date("2031-02-01")), false),
            (10, Some(date("2031-03-01")), false),
            (101, Some(date("2031-04-01")), false),
            (20, Some(date("2031-05-01")), false),
            (102, None, false),
        ]
    );
    // A lone temporary price, and a price published in front of it.
    let mut lone = Entry::default();
    lone.put_temporary(10, "5", ("2031-02-01", "2031-03-01"));
    lone.put(1, "10", "2031-01-01");
    let settled = lone.settle(&[], &[1], TODAY);
    assert_eq!(settled.ends[0].by, id(1));
    assert!(settled.ends[0].returned.is_some());
}

/// A temporary price that loses the price of its day, where nothing is owed, is closed there, and the
/// unit says so. One that an operator ended is not: the operator asked for the empty day.
#[test]
fn a_day_that_owes_nothing_is_closed_and_said() {
    for ended in [false, true] {
        let mut entry = Entry::default();
        entry.put(2, "12", "2031-03-01");
        entry.put_temporary(10, "5", ("2031-02-01", "2031-03-01"));
        if ended {
            entry.end(10, "2031-03-01");
        }
        let settled = entry.settle(&[2], &[], TODAY);
        assert_eq!(windows(&settled), [(10, Some(date("2031-03-01")), true)]);
        let said = End {
            temporary: id(10),
            on: date("2031-03-01"),
            returned: None,
            by: id(1002),
        };
        assert_eq!(settled.ends, if ended { vec![] } else { vec![said] });
    }
}

/// Windows that are over stay as they are stored, and so do the rows of a chain the unit does not
/// touch: no day that is over changes its price. Until its day, a temporary price that lost its end
/// before D-566 gets it back.
#[test]
fn a_day_that_is_over_keeps_its_price() {
    let mut entry = Entry::new();
    entry.put_temporary(10, "5", ("2031-02-01", "2031-03-01"));
    entry.chain.retain(|p| p.id != id(11));
    normalize_windows(&mut entry.chain);
    let left = (10, None, false);
    for (today, touched, is) in [
        ("2031-03-10", None, left),
        ("2031-02-10", Some("us"), left),
        ("2031-02-10", None, (10, Some(date("2031-03-01")), false)),
    ] {
        let settled = settle(
            Removal {
                chain: entry.chain.clone(),
                displaced: Vec::new(),
                cancels: Vec::new(),
                records: entry.records.clone(),
                touched: BTreeSet::from([touched.map(str::to_owned)]),
                items: vec![id(9)],
                today: date(today),
            },
            100,
            || id(501),
            |_, _| true,
        )
        .unwrap();
        assert_eq!(windows(&settled)[1], is, "{today} {touched:?}");
    }
}

/// The cancel of a return: refused while an approved temporary price ends on its start, not when an
/// operator ended that temporary price (D-521).
#[test]
fn a_return_is_held_by_the_temporary_price_that_ends_on_its_start() {
    let mut entry = Entry::new();
    entry.put_temporary(10, "5", ("2031-02-01", "2031-03-01"));
    let back = entry.chain[2].clone();
    let none = BTreeSet::new();
    let held = held_by_temporary(&back, &entry.chain, &none);
    assert_eq!(held.map(|p| p.id), Some(id(10)));
    let alone = held_by_temporary(&back, &entry.chain[..1], &none);
    assert!(alone.is_none(), "cancelled with it");
    let ended = BTreeSet::from([id(10)]);
    assert!(held_by_temporary(&back, &entry.chain, &ended).is_none());
    let ordinary = price(30, "12", "2031-03-01");
    assert!(held_by_temporary(&ordinary, &entry.chain, &none).is_none());
}
