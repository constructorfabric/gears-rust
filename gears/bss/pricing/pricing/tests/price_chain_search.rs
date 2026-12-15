//! A bounded search over short sequences of units on one chain, in memory (D-566).
//!
//! Each unit is drafted, judged and settled with the functions the doors and the apply use, on stored
//! rows that never reach a database, so hundreds of thousands of units take seconds. After each one
//! every day of the chain is compared with a reference that reads [`Log`], what the operators
//! published, ended and cancelled, and never decides from the rows the settlement wrote which prices
//! stand: what new sales are owed ([`Log::sells`]), and what a subscription pinned on each price pays
//! ([`Behind::held`], D-420), against the code's own resolve. A day that differs fails with the sequence
//! that led there. From the rows the reference reads only what an operator acted on (the money a
//! stopped return sold, and the returns a later temporary price had then) and, where two temporary
//! prices end on one day, the subscriptions of the return there.
//!
//! "Main" in these tests is the code before D-566. Some moves write the rows it wrote when an operator
//! cancelled the return of a standing temporary price, and an end of that temporary price after it. The
//! next unit is the first one that may repair them, so the chain is checked only after it.
//!
//! [`every_short_sequence`] tries every sequence of a fixed set of units, and [`random_walks`] longer
//! ones with fixed seeds, common dates, prices for new sales and rows of temporary prices.
//! [`every_short_sequence_after_a_shared_end`] starts from temporary prices that end on one day, whose
//! return changes its partner, and [`every_order_of_a_shared_end`] from each order of them around a stop.
//! [`every_short_sequence_after_a_stop_beside_a_pair`] starts from one unit that stops a return and publishes
//! a later pair.
//! A way out that a refusal offers is tried as a unit of its own: it must work. Three more searches add what one chain on one day does not show:
//! - [`every_short_sequence_over_days`] and [`random_walks_over_days`]: the day moves on between the
//!   units, so windows end, returns start, and stops stand on today and on days that are over. No unit
//!   changes a day that is over;
//! - [`random_walks_on_a_usage_chain`]: one price in four has another package size, so some returns do
//!   not fit and are not built (D-402), and a unit that makes such a link is refused;
//! - [`random_walks_on_two_chains`]: a value's chain with the default chain behind it, which sells
//!   where the value's own chain sells nothing, and units on both.
//!
//! Each fails when it does not meet the shapes it is for. `SEARCH_DEPTH`, `SEARCH_DAYS_DEPTH` and
//! `SEARCH_WALKS` make them longer for a local run.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use bss_pricing::domain::{
    price::{self, EntryPrices, Price, PriceState},
    price_book_entry::{ChargeKind, Model},
    price_settle::{self as settle, Records, Settled},
    resolve::{self, Pin},
};
use bss_pricing::infra::{
    prices::{self, Change, Guards, Stage},
    storage::{entity::price::Model as Row, repo::price_repo},
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use time::{Date, Duration, Month, OffsetDateTime};
use uuid::Uuid;

/// Day `k` after 2031-01-01. The first apply runs before day 0.
fn date(k: i64) -> Date {
    Date::from_calendar_date(2031, Month::January, 1).unwrap() + Duration::days(k)
}
fn day(on: Date) -> i64 {
    (on - date(0)).whole_days()
}
/// The day of the first apply ([`World::today`]).
const TODAY: i64 = -5;
const ENTRY: Uuid = Uuid::from_u128(u128::MAX);

/// One draft of a unit. `true` marks a price for new sales only.
#[derive(Clone, Debug)]
enum Part {
    Ordinary(i64, bool),
    Temporary(i64, i64, bool),
    Cancel(Uuid),
    End(Uuid, i64),
    /// Main's cancel of a return while its temporary price stood, which D-566 refuses.
    MainCancel(Uuid),
    /// Main's end of a temporary price that such a cancel left without an end.
    MainEnd(Uuid, i64),
    /// The day moves on to this one. It is no draft: nothing is published.
    Today(i64),
}

/// A price the operators published: its start, its end when it is temporary, and whether it is for
/// new sales only. A temporary price also has what its return may have copied since it was published
/// ([`Log::copy`]).
#[derive(Clone)]
struct Published {
    id: Uuid,
    from: i64,
    until: Option<i64>,
    new: bool,
    /// Its package size on a usage chain ([`size`]).
    size: i32,
    copies: Vec<(Uuid, Option<usize>)>,
}
/// The package size of the price numbered `number` on a usage chain: one price in four has another
/// one than the rest. A return has that of the price whose money it sells.
fn size(number: i32) -> i32 {
    i32::from(number % 4 == 0)
}
/// What the operators did, unit by unit.
#[derive(Clone, Default)]
struct Log {
    /// In the order of publication.
    published: Vec<Published>,
    cancelled: BTreeSet<Uuid>,
    /// The earliest end an operator gave each price.
    ends: BTreeMap<Uuid, i64>,
    stops: Vec<Stop>,
    /// Whether the chain keeps its package size ([`World::usage`]).
    usage: bool,
    /// For each temporary price whose end is over, whether a return fitted there when that day came: no
    /// later unit builds one on such a day, or takes one away ([`World::pass`]).
    over: BTreeMap<Uuid, bool>,
}
/// An operator's end or cancel of a return: from `at`, the chain owes `money` no more after a
/// temporary price.
#[derive(Clone)]
struct Stop {
    /// The return the operator ended or cancelled.
    back: Uuid,
    money: Uuid,
    /// The day the return started.
    from: i64,
    at: i64,
    /// For a cancel, the temporary prices that ended on `from` then: it counts once each of them has an
    /// operator's end, made before the cancel or after it, whether it still stands or not.
    cancel_of: Option<Vec<Uuid>>,
    /// The later temporary prices whose return sold `money` then, or that are of the same unit, with
    /// their ends: from such an end `money` is owed again while that temporary price stands.
    lifters: Vec<(Uuid, i64)>,
    /// The temporary prices that stood when the operator made it: only one of them may take over from a
    /// lifter whose return stays for it ([`World::hand_over`]).
    stood: BTreeSet<Uuid>,
    /// The returns that sold `money` then, or that are of the same unit: only one of them keeps the stop
    /// away when it stays.
    returns: BTreeSet<Uuid>,
    /// After some unit no temporary price ended on `from` any more: the stop is gone for good.
    gone: bool,
}
/// A price of the reference chain ([`Log::chain`]): one the operators published, or the return
/// after a temporary price, by its start.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    Price(Uuid),
    Return(i64),
}
#[derive(Clone, Debug)]
struct Held {
    key: Key,
    from: i64,
    new: bool,
    money: Option<Uuid>,
    /// Its own end (D-420): where a pinned subscription stops on it.
    own_end: Option<i64>,
}
impl Log {
    fn stands(&self, id: Uuid) -> bool {
        !self.cancelled.contains(&id)
    }
    /// The latest standing price of the kind `temporary` that started by `on` and, for a temporary
    /// one, is not over.
    fn latest(&self, on: i64, temporary: bool) -> Option<&Published> {
        self.published
            .iter()
            .enumerate()
            .filter(|(_, p)| self.stands(p.id) && p.from <= on)
            .filter(|(_, p)| match p.until {
                Some(until) => temporary && on < until,
                None => !temporary,
            })
            .max_by_key(|(at, p)| (p.from, *at))
            .map(|(_, p)| p)
    }
    /// The price whose money the chain sells on `on` if no operator had stopped a return: the latest
    /// temporary price over that day, else the latest ordinary price, until its own end.
    fn seller(&self, on: i64) -> Option<Uuid> {
        let at = self.latest(on, true).or_else(|| self.latest(on, false))?.id;
        self.ends.get(&at).is_none_or(|end| on < *end).then_some(at)
    }
    /// The stops that count: a cancel once every temporary price it ended has an end.
    fn counting(&self) -> impl Iterator<Item = &Stop> {
        self.stops.iter().filter(|stop| !stop.gone).filter(|stop| {
            let ended = |t: &Uuid| self.ends.contains_key(t);
            let all = stop.cancel_of.as_ref();
            all.is_none_or(|all| all.iter().all(ended))
        })
    }
    /// The stops that a unit must not lift (D-566): each that counted when the operator made it (an
    /// end, or a cancel after which every temporary price that ended on its day has an operator's
    /// end), also after its temporary price went, until an operator cancels the stopped return or
    /// the price whose money it sold.
    fn holding(&self) -> impl Iterator<Item = &Stop> {
        self.stops.iter().filter(|stop| {
            let made = stop
                .cancel_of
                .as_ref()
                .is_none_or(|all| !all.is_empty() && all.iter().all(|t| self.ends.contains_key(t)));
            let undone = self.cancelled.contains(&stop.money)
                || stop.cancel_of.is_none() && self.cancelled.contains(&stop.back);
            made && !undone
        })
    }
    /// Whether a stop keeps the chain from owing `money` on `on`.
    fn stopped(&self, money: Uuid, on: i64) -> bool {
        self.counting().any(|stop| {
            let standing = stop.lifters.iter().filter(|(t, _)| self.stands(*t));
            let again = standing.map(|(_, until)| *until).min();
            stop.money == money && stop.at <= on && again.is_none_or(|until| on < until)
        })
    }
    /// The price whose money the chain owes for new sales on `on`. A stop ends only what the chain
    /// sells after a temporary price: not the latest price that started, while it is not over.
    fn owes(&self, on: i64) -> Option<Uuid> {
        let latest = self
            .published
            .iter()
            .enumerate()
            .filter(|(_, p)| self.stands(p.id) && p.from <= on)
            .max_by_key(|(at, p)| (p.from, *at))
            .map(|(_, p)| p);
        let direct = latest.is_some_and(|p| p.until.is_none_or(|until| on < until));
        self.seller(on)
            .filter(|money| direct || !self.stopped(*money, on))
    }
    /// The reference chain by start: every standing price the operators published, and on the end of
    /// a temporary price on whose day they published none, a return that sells what is owed there,
    /// for the subscriptions of the latest temporary price that ends there (D-391, D-566).
    fn chain(&self) -> Vec<Held> {
        let standing: Vec<&Published> = self
            .published
            .iter()
            .filter(|p| self.stands(p.id))
            .collect();
        let mut chain: Vec<Held> = standing
            .iter()
            .map(|p| Held {
                key: Key::Price(p.id),
                from: p.from,
                new: p.new,
                money: Some(p.id),
                own_end: p.until.or_else(|| self.ends.get(&p.id).copied()),
            })
            .collect();
        let days: BTreeSet<i64> = standing.iter().filter_map(|p| p.until).collect();
        for on in days {
            // The latest price that started before that day and is not over by then must be a
            // temporary price that ends on it: one that runs on is in force there, and so is a price
            // that starts on it.
            let Some(last) = standing
                .iter()
                .filter(|p| p.from < on && p.until.is_none_or(|until| until >= on))
                .max_by_key(|p| p.from)
                .filter(|p| p.until == Some(on))
            else {
                continue;
            };
            if standing.iter().any(|p| p.from == on) {
                continue;
            }
            let Some(money) = self.owes(on).filter(|money| self.fits(last, *money, on)) else {
                continue;
            };
            // The end of its money after `on`: an operator's end of it, the end of a temporary price
            // it brings back, or a stop made on that day or before it.
            let own_end = self.end_after(money, on);
            chain.push(Held {
                key: Key::Return(on),
                from: on,
                new: last.new,
                money: Some(money),
                own_end,
            });
        }
        chain.sort_by_key(|h| h.from);
        // An explicit end that a later start cuts ends there (D-420); a temporary price's own end is
        // its `temporary_until`, whatever cuts it.
        let starts: Vec<i64> = chain.iter().map(|h| h.from).collect();
        for (at, held) in chain.iter_mut().enumerate() {
            let temporary = matches!(held.key, Key::Price(id)
                if self.published.iter().any(|p| p.id == id && p.until.is_some()));
            if let (Some(end), Some(next), false) = (held.own_end, starts.get(at + 1), temporary) {
                held.own_end = Some(end.min(*next));
            }
        }
        chain
    }
    /// The end of the money of a return on `on` that sells `money`, as [`Log::chain`] reads it.
    fn end_after(&self, money: Uuid, on: i64) -> Option<i64> {
        let stops = self
            .counting()
            .filter(|stop| stop.money == money && stop.from <= on)
            .map(|stop| stop.at);
        let of_money = self.published.iter().find(|p| p.id == money);
        let own = self.ends.get(&money).copied().into_iter();
        own.chain(of_money.and_then(|p| p.until))
            .chain(stops)
            .filter(|end| *end > on)
            .min()
    }
    /// Whether a return on `on` that sells `money` keeps the package size of a usage chain (D-402):
    /// the size of `last`, the temporary price that ends there, unless an operator ended it before,
    /// and that of the next published price, unless the money ends before it. Any other chain takes
    /// every return.
    fn fits(&self, last: &Published, money: Uuid, on: i64) -> bool {
        if !self.usage {
            return true;
        }
        if let Some(fitted) = self.over.get(&last.id) {
            return *fitted;
        }
        let of = |id: Uuid| self.published.iter().find(|p| p.id == id).map(|p| p.size);
        let before =
            self.ends.get(&last.id).is_some_and(|end| *end < on) || of(money) == Some(last.size);
        let end = self.end_after(money, on);
        let next = self
            .published
            .iter()
            .filter(|p| self.stands(p.id) && p.from > on)
            .min_by_key(|p| p.from)
            .filter(|next| end.is_none_or(|end| next.from <= end));
        before && next.is_none_or(|next| of(money) == Some(next.size))
    }
    /// The price whose money the chain sells to new sales on `on`: what it owes, but nothing from the
    /// day of a return that does not fit up to the next start.
    fn sells(&self, on: i64) -> Option<Uuid> {
        let owed = self.owes(on)?;
        if !self.usage {
            return Some(owed);
        }
        let chain = self.chain();
        let last = chain.iter().rfind(|h| h.from <= on)?;
        let until = match last.key {
            Key::Return(_) => last.own_end,
            Key::Price(id) => self.published.iter().find(|p| p.id == id)?.until,
        };
        until.is_none_or(|until| on < until).then_some(owed)
    }
    /// Write down what the return of each standing temporary price may copy now: the money owed on
    /// its end, as a draft or a unit that builds it again reads it, with the number of prices
    /// published by then.
    fn copy(&mut self) {
        let published = self.published.len();
        let owed: Vec<Option<Uuid>> = self
            .published
            .iter()
            .map(|t| {
                t.until
                    .filter(|_| self.stands(t.id))
                    .and_then(|until| self.owes(until))
            })
            .collect();
        for (t, owed) in self.published.iter_mut().zip(owed) {
            if let Some(owed) = owed
                && !t.copies.iter().any(|(money, _)| *money == owed)
            {
                t.copies.push((owed, Some(published)));
            }
        }
    }
    /// The price that binds a subscription pinned on `chain[at]` on `on` (D-420): it walks onto each later
    /// price that started by then and is for every subscription, and stops before one for new sales
    /// only; the price it reached binds until its own end. `None` when the
    /// chain binds it as a signup.
    fn binds(chain: &[Held], at: usize, on: i64) -> Option<&Held> {
        let reached = Self::walk(chain, at, on);
        (reached.from <= on && reached.own_end.is_none_or(|end| on < end)).then_some(reached)
    }
    /// The price that the walk of a subscription pinned on `chain[at]` reaches on `on` (D-420).
    fn walk(chain: &[Held], at: usize, on: i64) -> &Held {
        let mut reached = &chain[at];
        for next in &chain[at + 1..] {
            if next.from > on || next.new {
                break;
            }
            reached = next;
        }
        reached
    }
}

/// What a unit answered that the reference does not expect ([`World::wrong`]), and whether it was
/// refused `PAIR_RETURN_STOPPED` ([`World::stop`]).
#[derive(Default)]
struct Answer {
    wrong: Option<String>,
    stop: Option<bool>,
}
/// Publish one unit on the chains of one entry: `worlds`, the default chain first, with the parts of
/// each, moved to `common` when it is given. `olds` are the chains before it. The unit is drafted chain
/// by chain, then judged and settled over the rows of the whole entry, as the submit and the apply do.
fn publish(
    worlds: &mut [World],
    olds: &[World],
    parts: &[&[Part]],
    common: Option<i64>,
) -> Result<Answer, (String, Answer)> {
    let plain = |why: String| (why, Answer::default());
    let (mut drafts, mut changes) = (Vec::new(), Vec::new());
    for (world, parts) in worlds.iter_mut().zip(parts) {
        let (made, asked) = world.drafted(parts).map_err(plain)?;
        drafts.extend(made);
        changes.extend(asked);
    }
    let proposed =
        price::shift_selection(&drafts, common.map(date)).map_err(|e| plain(e.code.to_owned()))?;
    let of: Vec<Vec<Price>> = worlds
        .iter()
        .map(|w| {
            let here = proposed.iter().filter(|p| p.dim_value == w.dim);
            here.cloned().collect()
        })
        .collect();
    let mut whole = worlds[0].clone();
    for world in &worlds[1..] {
        whole.rows.extend(world.rows.iter().cloned());
    }
    let approved = whole.approved();
    let prices = EntryPrices {
        approved: &approved,
        proposed: &proposed,
    };
    // The refusal of a unit that lifts a stop is an answer the reference expects: it reads its own log
    // as the unit would leave it.
    let mut probes = worlds.to_vec();
    for (at, probe) in probes.iter_mut().enumerate() {
        probe.note(parts[at], &of[at], &olds[at]);
    }
    let lifts: Vec<Option<bool>> = (0..worlds.len())
        .map(|at| {
            let base = (at > 0).then(|| (&olds[0], &probes[0]));
            olds[at].refuses(parts[at], &proposed, &probes[at], base)
        })
        .collect();
    let expected = if lifts.contains(&Some(true)) {
        Some(true)
    } else {
        (!lifts.contains(&None)).then_some(false)
    };
    let judged = whole.judged(prices, &changes);
    let stopped = judged
        .as_ref()
        .is_err_and(|code| code.contains("PAIR_RETURN_STOPPED"));
    // A unit that also makes a link that a usage chain refuses has two refusals, and the one of the stop
    // comes first: the reference, which knows no such link, cannot tell.
    let today = date(whole.today);
    let left = || {
        prices::preview(prices, &changes, &whole.rows, today, |a, b| {
            whole.fits(a, b)
        })
    };
    let expected = expected.filter(|_| !stopped || whole.links(&left()).is_ok());
    let mut answer = Answer {
        wrong: None,
        stop: stopped.then_some(expected.is_some()),
    };
    if (judged.is_ok() || stopped) && expected.is_some_and(|refused| stopped != refused) {
        answer.wrong = Some(if stopped {
            format!("a unit refused PAIR_RETURN_STOPPED that the reference accepts: {parts:?}")
        } else {
            format!("a unit accepted that the reference refuses PAIR_RETURN_STOPPED: {parts:?}")
        });
    }
    let settled = match judged {
        Ok(settled) => settled,
        Err(why) => return Err((why, answer)),
    };
    let told = prices::records(&whole.rows, &changes, &proposed);
    let applied = worlds[0].unit();
    for (at, world) in worlds.iter_mut().enumerate() {
        let ours = world.rows[olds[at].rows.len()..].iter().map(|r| r.id);
        world.write(&settled, applied, &ours.collect(), &of[at]);
        if !parts[at].is_empty() {
            world.told.push(match common {
                Some(on) => format!("{:?} on {on}", parts[at]),
                None => format!("{:?}", parts[at]),
            });
        }
        world.note(parts[at], &of[at], &olds[at]);
        world.damaged = false;
        if answer.wrong.is_none() {
            answer.wrong = world
                .replaced(parts[at], &olds[at])
                .or_else(|| world.reread(&told, &changes))
                .or_else(|| world.rewritten(&olds[at], &of[at]));
        }
    }
    Ok(answer)
}
/// A return that may keep what it copied ([`World::stale`]): its day, the copied money and its temporary
/// price.
type Stale = (i64, Uuid, Uuid);
/// Whether what new sales pay on a day, `None` for nothing, is one that a stale return may sell
/// ([`World::stale`]).
type Excuse<'a> = &'a dyn Fn(i64, Option<Uuid>) -> bool;
/// What subscriptions on one chain pay: its log, and for a value's chain the default chain behind it
/// (D-420), which sells where the value's own chain sells nothing.
struct Behind<'a> {
    log: &'a Log,
    own: Vec<Held>,
    base: Option<(&'a Log, Vec<Held>)>,
}
impl<'a> Behind<'a> {
    fn of(log: &'a Log, base: Option<&'a Log>) -> Self {
        Self {
            log,
            own: log.chain(),
            base: base.map(|log| (log, log.chain())),
        }
    }
    fn signup(&self, on: i64) -> Option<Uuid> {
        let behind = || self.base.as_ref()?.0.sells(on);
        self.log.sells(on).or_else(behind)
    }
    /// What a subscription pinned on `chain[at]` of the own chain pays on `on`.
    fn held(&self, chain: &[Held], at: usize, on: i64) -> Option<Uuid> {
        match Log::binds(chain, at, on) {
            Some(reached) => reached.money,
            None => self.signup(on),
        }
    }
    /// The prices of the default chain behind a value's.
    fn default_prices(&self) -> Vec<Uuid> {
        let base = self.base.iter().flat_map(|(_, chain)| chain);
        base.filter_map(|h| match h.key {
            Key::Price(id) => Some(id),
            Key::Return(_) => None,
        })
        .collect()
    }
    /// What a subscription on the value pays on `on` when it is pinned on default price `id`: the
    /// value's own price in force when it is for every subscription and started after the pin, else what
    /// the walk on the default chain binds, else what a signup pays.
    fn walks(&self, id: Uuid, on: i64) -> Option<Uuid> {
        let (_, chain) = self.base.as_ref().expect("a default chain");
        let at = chain.iter().position(|h| h.key == Key::Price(id));
        let at = at.expect("a standing price");
        let own = self.own.iter().rfind(|h| h.from <= on);
        let own = own.filter(|h| self.log.sells(on).is_some() && !h.new && h.from > chain[at].from);
        match own.or_else(|| Log::binds(chain, at, on)) {
            Some(binds) => binds.money,
            None => self.signup(on),
        }
    }
}

/// One chain as its stored rows, with the log of what the operators did to it.
#[derive(Clone, Default)]
struct World {
    /// The value whose chain it is; `None`: the entry's default chain.
    dim: Option<String>,
    /// The day of the next apply.
    today: i64,
    /// Whether it is a chain of a usage entry: a link between two package sizes ([`size`]) is refused
    /// for the unit's own prices, and no return makes one (D-402).
    usage: bool,
    rows: Vec<Row>,
    log: Log,
    ids: u128,
    units: i64,
    /// The returns the last unit built itself.
    built: BTreeSet<Uuid>,
    /// Main's rows stand that no unit has repaired yet.
    damaged: bool,
    /// The units so far, for a failure.
    told: Vec<String>,
    /// What the last unit answered that the reference does not: a refusal, or what it left.
    wrong: Option<String>,
    /// Whether the last unit was refused `PAIR_RETURN_STOPPED`: `Some(true)` when the reference
    /// refuses it too, `Some(false)` when the reference cannot tell (a return that keeps its copy).
    stop: Option<bool>,
}
impl World {
    /// The chain with P0, an ordinary price from day 0.
    fn new() -> Self {
        let mut world = Self::empty();
        world.apply(&[Part::Ordinary(0, false)], None).unwrap();
        world
    }
    fn empty() -> Self {
        Self {
            today: TODAY,
            ..Self::default()
        }
    }
    /// The chain with P0 of a usage entry.
    fn of_usage() -> Self {
        let mut world = Self::empty();
        (world.usage, world.log.usage) = (true, true);
        world.apply(&[Part::Ordinary(0, false)], None).unwrap();
        world
    }
    /// Whether a link between two prices keeps the package size.
    fn fits(&self, a: &Price, b: &Price) -> bool {
        !self.usage || self.size(a) == self.size(b)
    }
    /// The package size of the price whose money `p` sells.
    fn size(&self, p: &Price) -> i32 {
        let back = p.return_of_price_id.map(|id| self.money(id));
        let number = back.and_then(|id| self.rows.iter().find(|r| r.id == id));
        size(number.map_or(p.version_no, |r| r.version_no))
    }
    fn id(&mut self) -> Uuid {
        self.ids += 1;
        Uuid::from_u128(self.ids)
    }
    /// The approved prices by start.
    fn chain(&self) -> Vec<&Row> {
        let mut chain: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| price_repo::is_price(r) && r.state == "approved")
            .collect();
        chain.sort_by_key(|r| (r.effective_from, r.version_no));
        chain
    }
    fn approved(&self) -> Vec<Price> {
        self.chain().into_iter().map(decoded).collect()
    }
    /// The price whose money a price sells, through the returns.
    fn money(&self, id: Uuid) -> Uuid {
        let back = |id: &Uuid| self.rows.iter().find(|r| r.id == *id)?.return_of_price_id;
        std::iter::successors(Some(id), back).last().unwrap()
    }
    /// A new draft row: a price of its own rate from `from`, or a change of `target`.
    fn draft(&mut self, kind: &str, from: i64, target: Option<Uuid>) -> Row {
        let (id, now) = (self.id(), OffsetDateTime::UNIX_EPOCH);
        let number = self.rows.iter().map(|r| r.version_no).max().unwrap_or(0) + 1;
        Row {
            id,
            tenant_id: ENTRY,
            price_book_entry_id: ENTRY,
            version_no: number,
            dim_value: self.dim.clone(),
            price_json: serde_json::json!({"rate": number.to_string()}),
            currency: "EUR".into(),
            currency_scale: 2,
            min_fee: None,
            eligibility: "all".into(),
            effective_from: date(from),
            effective_to: None,
            keep_for_bound: false,
            closed_explicitly: false,
            temporary_until: None,
            paired_price_id: None,
            return_of_price_id: None,
            state: "draft".into(),
            change_kind: kind.into(),
            target_price_id: target,
            cancelled_by_unit_id: None,
            pending_unit_id: None,
            approved_by_unit_id: None,
            note: None,
            created_by: ENTRY,
            approved_at: None,
            version: 1,
            created_at: now,
            updated_at: now,
        }
    }
    /// A new unit: its id and the moment it applies.
    fn unit(&mut self) -> (Uuid, OffsetDateTime) {
        self.units += 1;
        let now = OffsetDateTime::UNIX_EPOCH + Duration::days(20_000 + self.units);
        (self.id(), now)
    }
    /// Publish one unit, moved to `common` when it is given. A refusal leaves the world as it was,
    /// but for [`World::wrong`].
    fn apply(&mut self, parts: &[Part], common: Option<i64>) -> Result<(), String> {
        let old = self.clone();
        (self.wrong, self.stop) = (None, None);
        let done = match parts {
            [Part::MainCancel(back)] => self.main_cancel(*back),
            [Part::MainEnd(promo, end)] => self.main_end(*promo, *end),
            [Part::Today(on)] => self.pass(*on),
            _ => self.publish(parts, common, &old),
        };
        if done.is_err() {
            let (wrong, stop) = (self.wrong.take(), self.stop);
            *self = old;
            (self.wrong, self.stop) = (wrong, stop);
        }
        done
    }
    fn publish(&mut self, parts: &[Part], common: Option<i64>, old: &Self) -> Result<(), String> {
        let (worlds, olds) = (std::slice::from_mut(self), std::slice::from_ref(old));
        let (done, answer) = match publish(worlds, olds, &[parts], common) {
            Ok(answer) => (Ok(()), answer),
            Err((why, answer)) => (Err(why), answer),
        };
        (self.wrong, self.stop) = (answer.wrong, answer.stop);
        done
    }
    /// The day moves on to `on`. Main's rows are repaired only before the day they lost, so none waits.
    fn pass(&mut self, on: i64) -> Result<(), String> {
        if on <= self.today || self.damaged {
            return Err("no later day".into());
        }
        let ended: Vec<(Uuid, bool)> = self
            .log
            .published
            .iter()
            .filter(|t| !self.log.over.contains_key(&t.id))
            .filter_map(|t| Some((t, t.until.filter(|until| *until <= on)?)))
            .filter_map(|(t, until)| Some((t.id, self.log.fits(t, self.log.owes(until)?, until))))
            .collect();
        self.log.over.extend(ended);
        self.today = on;
        self.told.push(format!("today is {on}"));
        Ok(())
    }
    /// What the chain sold on a day that is over and sells no more, or the other way round, since `old`:
    /// no unit changes such a day, nor today unless it publishes a price that starts today.
    fn rewritten(&self, old: &Self, proposed: &[Price]) -> Option<String> {
        let sold = |world: &Self, on: i64| {
            let there = world.chain().into_iter().find(|r| {
                day(r.effective_from) <= on && r.effective_to.is_none_or(|end| on < day(end))
            });
            there.map(|r| r.id)
        };
        let starts = proposed.iter().any(|p| day(p.effective_from) == self.today);
        (0..=self.today)
            .filter(|on| *on < self.today || !starts)
            .find(|on| sold(self, *on) != sold(old, *on))
            .map(|on| format!("another price sells on day {on}, which is over"))
    }
    /// Write what `settled`, applied by `unit` at `now`, leaves on this chain. `ours` are the rows that
    /// the unit drafted here and `proposed` its prices, at their dates.
    fn write(
        &mut self,
        settled: &Settled,
        (unit, now): (Uuid, OffsetDateTime),
        ours: &BTreeSet<Uuid>,
        proposed: &[Price],
    ) {
        for row in self.rows.iter_mut().filter(|r| ours.contains(&r.id)) {
            row.state = "approved".into();
            (row.approved_at, row.approved_by_unit_id) = (Some(now), Some(unit));
            if let Some(moved) = proposed.iter().find(|p| p.id == row.id) {
                (row.effective_from, row.temporary_until) =
                    (moved.effective_from, moved.temporary_until);
            }
        }
        for (gone, _) in settled.gone.iter().filter(|(g, _)| g.dim_value == self.dim) {
            let row = self.rows.iter_mut().find(|r| r.id == gone.id).unwrap();
            row.state = "cancelled".into();
            row.cancelled_by_unit_id = Some(unit);
            // A row of the unit that goes with it was never approved.
            if ours.contains(&gone.id) {
                (row.approved_at, row.approved_by_unit_id) = (None, None);
            }
        }
        self.built.clear();
        let dim = self.dim.clone();
        for p in settled.chain.iter().filter(|p| p.dim_value == dim) {
            if !self.rows.iter().any(|r| r.id == p.id) {
                let mut row = self.draft("set", day(p.effective_from), None);
                row.id = p.id;
                row.version_no = p.version_no;
                row.price_json = serde_json::to_value(&p.price).unwrap();
                row.eligibility = p.eligibility.as_str().into();
                row.return_of_price_id = p.return_of_price_id;
                row.state = "approved".into();
                (row.approved_at, row.approved_by_unit_id) = (Some(now), Some(unit));
                self.built.insert(p.id);
                self.rows.push(row);
            }
            let row = self.rows.iter_mut().find(|r| r.id == p.id).unwrap();
            row.effective_to = p.effective_to;
            row.closed_explicitly = p.closed_explicitly;
            row.paired_price_id = p.paired_price_id;
        }
    }
    /// What the unit of `parts` did to a return that it should have left as it was (D-566): a unit of
    /// stops only removes no return that starts after a stopped return and that the stop does not
    /// reach, and no unit replaces a return by one with the same start, money and subscriptions.
    fn replaced(&self, parts: &[Part], old: &Self) -> Option<String> {
        let named: BTreeSet<Uuid> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Cancel(t) | Part::End(t, _) => Some(*t),
                _ => None,
            })
            .collect();
        let gone: Vec<&Row> = old
            .chain()
            .into_iter()
            .filter(|r| r.return_of_price_id.is_some() && !named.contains(&r.id))
            .filter(|r| !self.chain().iter().any(|now| now.id == r.id))
            .collect();
        for r in &gone {
            let money = old.money(r.id);
            let same = self.chain().into_iter().any(|now| {
                self.built.contains(&now.id)
                    && now.effective_from == r.effective_from
                    && now.eligibility == r.eligibility
                    && self.money(now.id) == money
            });
            if same {
                return Some(format!(
                    "a return on day {} replaced by the same one",
                    day(r.effective_from)
                ));
            }
        }
        // The returns that the unit's stops ended or cancelled, by start.
        let stops: Vec<i64> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Cancel(t) | Part::End(t, _) => old.rows.iter().find(|r| r.id == *t),
                Part::Ordinary(..)
                | Part::Temporary(..)
                | Part::MainCancel(_)
                | Part::MainEnd(..)
                | Part::Today(_) => None,
            })
            .filter(|r| r.return_of_price_id.is_some())
            .map(|r| day(r.effective_from))
            .collect();
        // Ends of returns and of temporary prices, and cancels of returns.
        let stop = |part: &Part| match part {
            Part::Cancel(t) => old
                .rows
                .iter()
                .any(|r| r.id == *t && r.return_of_price_id.is_some()),
            Part::End(t, _) => old.rows.iter().any(|r| {
                r.id == *t && (r.return_of_price_id.is_some() || r.temporary_until.is_some())
            }),
            _ => false,
        };
        let first = stops.iter().min()?;
        if !parts.iter().all(stop) {
            return None;
        }
        gone.iter()
            .filter(|r| day(r.effective_from) > *first)
            .find(|r| !self.log.stopped(old.money(r.id), day(r.effective_from)))
            .map(|r| {
                format!(
                    "a stop removed the return on day {} that it does not reach",
                    day(r.effective_from)
                )
            })
    }
    /// Whether the rows that the unit of `changes` left tell of its stops what `told`, its own records,
    /// did: until which day each of them holds. Every later unit reads them from the rows. A stop of money
    /// that the unit cancels holds nothing back, and one that a return which stays may end
    /// ([`settle::Stop::heirs`]) is over only once the unit is settled.
    fn reread(&self, told: &Records, changes: &[Change]) -> Option<String> {
        let rows = prices::records(&self.rows, &[], &[]);
        let gone = |id: Uuid| {
            let there = |r: &Row| r.id == id && r.state == "approved";
            !self.rows.iter().any(there)
        };
        changes.iter().find_map(|change| {
            // The last of two equal stops is the one of the unit.
            let of_it = |stop: &&settle::Stop| {
                let end = stop.ended.then_some(stop.at);
                (stop.back, end) == (change.target(), change.end())
            };
            let stop = told.stops.iter().rfind(of_it)?;
            let read = rows.stops.iter().rfind(of_it)?;
            let sure = stop.heirs.is_empty() && !gone(stop.restores);
            (sure && read.until != stop.until).then(|| {
                let (unit, rows) = (stop.until.map(day), read.until.map(day));
                format!("a stop of the unit until {unit:?} that its rows read until {rows:?}")
            })
        })
    }
    /// Whether the reference refuses the unit of `parts`, published as `proposed`, on this world
    /// (D-566, `PAIR_RETURN_STOPPED`), from its own log before the unit and as the unit leaves it
    /// (`probe`). A stop that the log holds ([`Log::holding`]) is lifted when, on one of its days, a
    /// payer pays after the unit a price that the unit does not publish, where it paid nothing before,
    /// or the stopped money where it paid another price. Payers are new sales and, when the unit takes
    /// the return on the stop's day away or cancels a temporary price that ends there, the holders of
    /// each published price that stands before and after it. A stop on whose day the unit cancels the
    /// return itself is the operator's own decision. The unit is also refused when it ends a return and
    /// takes it away. `None` when the answer turns on a return that may keep its copy
    /// ([`World::stale`]), on the subscriptions of a return that two temporary prices end on, or on
    /// main's rows that the unit is the first to repair.
    ///
    /// `base` is the default chain behind a value's, before the unit and after it: a subscription on the
    /// value pays the default chain where its own sells nothing ([`Behind`]), and a holder of a default
    /// price walks there (D-420).
    fn refuses(
        &self,
        parts: &[Part],
        proposed: &[Price],
        probe: &Self,
        base: Option<(&Self, &Self)>,
    ) -> Option<bool> {
        // What main's rows sell before the unit that repairs them is not what the log owes.
        if self.damaged {
            return None;
        }
        let (log, after, days) = (&self.log, &probe.log, 60);
        let own: BTreeSet<Uuid> = proposed.iter().map(|p| p.id).collect();
        let returns: BTreeMap<Uuid, i64> = self
            .rows
            .iter()
            .filter(|r| r.return_of_price_id.is_some() && r.state == "approved")
            .map(|r| (r.id, day(r.effective_from)))
            .collect();
        let ends_there = |log: &Log, on: i64| {
            log.published
                .iter()
                .filter(|t| log.stands(t.id) && t.until == Some(on))
                .map(|t| t.new)
                .collect::<Vec<bool>>()
        };
        // One unit that ends a return and takes it away.
        let taken = parts.iter().any(|part| match part {
            Part::End(target, _) => returns
                .get(target)
                .is_some_and(|from| ends_there(after, *from).is_empty()),
            _ => false,
        });
        if taken {
            return Some(true);
        }
        let cancels: BTreeSet<Uuid> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Cancel(target) => Some(*target),
                _ => None,
            })
            .collect();
        let decides = |from: i64| {
            cancels
                .iter()
                .any(|target| returns.get(target) == Some(&from))
        };
        let both = [
            Some(self),
            Some(probe),
            base.map(|b| b.0),
            base.map(|b| b.1),
        ];
        let excused: Vec<i64> = both
            .into_iter()
            .flatten()
            .flat_map(Self::stale)
            .map(|(on, ..)| on)
            .collect();
        let (before, then) = (
            Behind::of(log, base.map(|b| &b.0.log)),
            Behind::of(after, base.map(|b| &b.1.log)),
        );
        let (was, now) = (log.chain(), after.chain());
        let unknown_day = |on: i64| {
            excused.iter().any(|from| *from <= on)
                || both.into_iter().flatten().any(|world| {
                    let log = &world.log;
                    let news = ends_there(log, on);
                    news.iter().any(|n| *n) && news.iter().any(|n| !*n)
                })
        };
        let holders: Vec<Uuid> = log
            .published
            .iter()
            .filter(|p| log.stands(p.id) && after.stands(p.id))
            .map(|p| p.id)
            .collect();
        let at = |chain: &[Held], id: Uuid| chain.iter().position(|h| h.key == Key::Price(id));
        let mut unknown = false;
        for stop in log.holding().filter(|stop| !decides(stop.from)) {
            let standing = stop.lifters.iter().filter(|(t, _)| log.stands(*t));
            let to = standing.map(|(_, until)| *until).min().unwrap_or(days);
            // A holder pays what the stop holds through the return on its day, or through the
            // temporary price that ends there.
            let returned = |chain: &[Held]| chain.iter().any(|h| h.key == Key::Return(stop.from));
            let ended = log
                .published
                .iter()
                .any(|t| t.until == Some(stop.from) && log.stands(t.id) && cancels.contains(&t.id));
            let read = ended || returned(&was) && !returned(&now);
            for on in stop.at.max(self.today + 1).max(0)..to.min(days) {
                let mut paid = vec![(before.signup(on), then.signup(on))];
                for id in holders.iter().filter(|_| read) {
                    if let (Some(a), Some(b)) = (at(&was, *id), at(&now, *id)) {
                        paid.push((before.held(&was, a, on), then.held(&now, b, on)));
                    }
                }
                let stand = then.default_prices();
                for id in before.default_prices().into_iter().filter(|_| read) {
                    if stand.contains(&id) {
                        paid.push((before.walks(id, on), then.walks(id, on)));
                    }
                }
                let lifts = paid.iter().any(|(before, then)| match (before, then) {
                    (_, None) => false,
                    (_, Some(then)) if own.contains(then) => false,
                    (None, Some(_)) => true,
                    (Some(before), Some(then)) => before != then && *then == stop.money,
                });
                if unknown_day(on) {
                    unknown = true;
                } else if lifts {
                    return Some(true);
                }
            }
        }
        (!unknown).then_some(false)
    }
    /// Draft the parts at their doors.
    fn drafted(&mut self, parts: &[Part]) -> Result<(Vec<Price>, Vec<Change>), String> {
        let approved = self.approved();
        let (mut drafts, mut changes) = (Vec::new(), Vec::new());
        for part in parts {
            let (made, new) = match part {
                Part::Ordinary(from, new) => {
                    let row = self.draft("set", *from, None);
                    (vec![decoded(&row)], *new)
                }
                Part::Temporary(from, until, new) => {
                    let mut row = self.draft("set", *from, None);
                    row.eligibility = if *new { "new" } else { "all" }.into();
                    let back = self.id();
                    let made = price::temporary(&approved, decoded(&row), date(*until), back)
                        .map_err(|e| e.code.to_owned())?;
                    (made, *new)
                }
                Part::Cancel(target) | Part::End(target, _) => {
                    let price = approved.iter().find(|p| p.id == *target).ok_or("gone")?;
                    let from = day(price.effective_from);
                    let (kind, end) = match part {
                        Part::End(_, end) => ("end", Some(date(*end))),
                        _ => ("cancel", None),
                    };
                    let mut row = self.draft(kind, from, Some(*target));
                    row.effective_to = end;
                    changes.push(Change::of(&row).unwrap().unwrap());
                    self.rows.push(row);
                    continue;
                }
                Part::MainCancel(_) | Part::MainEnd(..) | Part::Today(_) => {
                    return Err("no draft".into());
                }
            };
            let mut around = approved.clone();
            around.extend(made.iter().cloned());
            for p in &made {
                let mut row = self.draft("set", day(p.effective_from), None);
                row.eligibility = if new { "new" } else { "all" }.into();
                row.id = p.id;
                row.version_no = p.version_no;
                row.price_json = serde_json::to_value(&p.price).unwrap();
                row.effective_to = p.effective_to;
                row.closed_explicitly = p.closed_explicitly;
                row.temporary_until = p.temporary_until;
                row.paired_price_id = p.paired_price_id;
                row.return_of_price_id = p.return_of_price_id;
                let p = decoded(&row);
                rules(&p, &approved, &around, self.today)?;
                self.rows.push(row);
                drafts.push(p);
            }
        }
        Ok((drafts, changes))
    }
    /// Judge the unit as the submit does, and answer what it leaves. The rows are those of the whole
    /// entry.
    fn judged(&self, prices: EntryPrices<'_>, changes: &[Change]) -> Result<Settled, String> {
        let EntryPrices { approved, proposed } = prices;
        if price::same_start(proposed).is_some() {
            return Err("WINDOW_OVERLAP".into());
        }
        let displaced: BTreeSet<Uuid> = price::displacements(prices)
            .iter()
            .map(|(gone, _)| gone.id)
            .collect();
        let stands = |p: &&Price| !displaced.contains(&p.id);
        let siblings: Vec<Price> = approved.iter().filter(stands).cloned().collect();
        let standing: Vec<Price> = proposed.iter().filter(stands).cloned().collect();
        let lines: BTreeMap<Uuid, Uuid> = self
            .rows
            .iter()
            .filter_map(|r| Some((r.id, r.return_of_price_id?)))
            .collect();
        let mut chain = siblings.clone();
        chain.extend(standing.iter().cloned().map(|mut p| {
            p.state = PriceState::Approved;
            p
        }));
        for p in &standing {
            if !price::temporary_is_current(&siblings, p, &standing, &lines) {
                return Err("PAIR_RETURN_STALE".into());
            }
            rules(p, approved, &chain, self.today)?;
        }
        let records = prices::records(&self.rows, changes, proposed);
        let guards = Guards::new(
            &chain,
            &self.rows,
            proposed,
            changes,
            date(self.today),
            Stage::Judge,
        );
        let mut named = displaced;
        for change in changes {
            if !named.insert(change.target()) {
                return Err("PRICE_CHANGE_PENDING".into());
            }
        }
        for change in changes {
            guards
                .change(change, false)
                .map_err(|e| format!("{e:?}").chars().take(60).collect::<String>())?;
        }
        let fits = |a: &Price, b: &Price| self.fits(a, b);
        let settled = prices::preview(prices, changes, &self.rows, date(self.today), fits);
        let today = date(self.today);
        let lifted = prices::lifted_stops(prices, changes, &records, &settled, today);
        let outcome = (&records, &settled);
        // The guards after this one, for a way out too ([`World::offered`]). No binding names a price here.
        // A way out takes no return that the unit alone leaves: the submit has read no binding of such
        // a one.
        let last = |way: &Settled| {
            let alone = |id: &Uuid| settled.gone.iter().any(|(gone, _)| gone.id == *id);
            assert!(
                way.taken.iter().all(alone),
                "a way out takes another return"
            );
            let refused = |code: &'static str| bss_approval::ApprovalError::InvalidSubmit {
                code,
                field: "price".into(),
                detail: "a way out".into(),
                explains: false,
            };
            if way.taken.iter().any(|id| named.contains(id)) {
                return Err(refused("PRICE_CHANGE_PENDING"));
            }
            self.links(way).map_err(|_| refused("CHAIN_MODEL_CHANGED"))
        };
        prices::guard_stops(prices, changes, outcome, &lifted, &guards, fits, last).map_err(
            |e| {
                let told = format!("{e:?}");
                self.offered(prices, changes, &told);
                told.chars().take(60).collect::<String>()
            },
        )?;
        if settled.taken.iter().any(|id| named.contains(id)) {
            return Err("PRICE_CHANGE_PENDING".into());
        }
        self.links(&settled)?;
        Ok(settled)
    }
    /// The way out that the refusal `told` offers, if any, works: the same unit with those ends passes
    /// every guard of a submit.
    fn offered(&self, prices: EntryPrices<'_>, changes: &[Change], told: &str) {
        let Some((_, way)) = told.split_once("publish the cancel together with ") else {
            return;
        };
        let ends = way.split("an end of price ").skip(1).map(|end| {
            let (target, on) = end.split_once(" on ").unwrap();
            let format = time::macros::format_description!("[year]-[month]-[day]");
            Change::End {
                id: Uuid::nil(),
                target: target.parse().unwrap(),
                end: Date::parse(&on[..10], &format).unwrap(),
            }
        });
        let with: Vec<Change> = changes.iter().copied().chain(ends).collect();
        if let Err(why) = self.judged(prices, &with) {
            panic!(
                "{}\n  {changes:?}",
                self.shown(&format!("{why} with {way}"))
            );
        }
    }
    /// The guard of a usage chain (D-402) over every link that the unit makes.
    fn links(&self, settled: &Settled) -> Result<(), String> {
        let stood = |id: Uuid| {
            self.rows
                .iter()
                .find(|r| r.id == id && r.state == "approved")
        };
        for next in &settled.chain {
            let Some(last) = price::in_force_before(&settled.chain, next) else {
                continue;
            };
            let stood = stood(next.id).is_some()
                && stood(last.id).is_some_and(|r| r.effective_to == Some(next.effective_from));
            if !stood && !self.fits(last, next) {
                return Err("CHAIN_MODEL_CHANGED".into());
            }
        }
        Ok(())
    }
    /// Main's cancel of return `back` while its temporary price stood: the return cancelled by a unit
    /// of its own with its applied `cancel` row, and main's normalisation of the chain, which leaves
    /// the temporary price without an end.
    fn main_cancel(&mut self, back: Uuid) -> Result<(), String> {
        let old = self.clone();
        let target = self
            .rows
            .iter()
            .find(|r| r.id == back)
            .filter(|r| day(r.effective_from) > self.today)
            .ok_or("gone")?
            .clone();
        let (unit, now) = self.unit();
        let mut row = self.draft("cancel", day(target.effective_from), Some(back));
        (row.state, row.approved_at, row.approved_by_unit_id) =
            ("approved".into(), Some(now), Some(unit));
        self.rows.push(row);
        let gone = self.rows.iter_mut().find(|r| r.id == back).unwrap();
        (gone.state, gone.cancelled_by_unit_id) = ("cancelled".into(), Some(unit));
        self.as_main(&[Part::MainCancel(back)], &old);
        Ok(())
    }
    /// Main's end of temporary price `promo` on `end`, applied by a unit of its own.
    fn main_end(&mut self, promo: Uuid, end: i64) -> Result<(), String> {
        let old = self.clone();
        price::end_price(&self.approved(), promo, date(end)).map_err(|e| e.code.to_owned())?;
        let target = self
            .rows
            .iter()
            .find(|r| r.id == promo)
            .filter(|_| end > self.today)
            .ok_or("gone")?
            .clone();
        let (unit, now) = self.unit();
        let mut row = self.draft("end", day(target.effective_from), Some(promo));
        (row.state, row.approved_at, row.approved_by_unit_id) =
            ("approved".into(), Some(now), Some(unit));
        row.effective_to = Some(date(end));
        self.rows.push(row);
        let ended = self.rows.iter_mut().find(|r| r.id == promo).unwrap();
        (ended.effective_to, ended.closed_explicitly) = (Some(date(end)), true);
        self.as_main(&[Part::MainEnd(promo, end)], &old);
        Ok(())
    }
    /// Main's normalisation after one of its changes, and the log of it.
    fn as_main(&mut self, parts: &[Part], old: &Self) {
        let mut chain = self.approved();
        price::normalize_windows(&mut chain);
        for p in chain {
            let row = self.rows.iter_mut().find(|r| r.id == p.id).unwrap();
            row.effective_to = p.effective_to;
        }
        self.told.push(format!("{parts:?}"));
        self.note(parts, &[], old);
        self.damaged = true;
    }
    /// Write down what the operators did with `parts`, published as `proposed`; `old` is the world
    /// before the unit.
    fn note(&mut self, parts: &[Part], proposed: &[Price], old: &Self) {
        // What the return of each temporary price of the unit copied: the money that the chain owed on
        // its end before the unit, which the draft read, or the copy of a return that kept it there.
        let kept = old.stale();
        let before = old.log.published.len();
        let first = self.log.published.len();
        for p in proposed.iter().filter(|p| p.return_of_price_id.is_none()) {
            self.log.published.push(Published {
                id: p.id,
                from: day(p.effective_from),
                until: p.temporary_until.map(day),
                new: p.eligibility == price::Eligibility::New,
                size: size(p.version_no),
                copies: Vec::new(),
            });
        }
        let starts: Vec<i64> = old.log.chain().iter().map(|h| h.from).collect();
        for at in first..self.log.published.len() {
            let Some(until) = self.log.published[at].until else {
                continue;
            };
            let next = |u: i64| starts.iter().copied().filter(|s| *s > u).min();
            if let Some(owed) = old.log.owes(until) {
                self.log.published[at].copies.push((owed, Some(before)));
            }
            for (u, money, _) in &kept {
                if *u <= until && next(*u).is_none_or(|n| until < n) {
                    self.log.published[at].copies.push((*money, None));
                }
            }
        }
        let cancels: BTreeSet<Uuid> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Cancel(target) | Part::MainCancel(target) => Some(*target),
                _ => None,
            })
            .collect();
        for part in parts {
            let (target, end) = match part {
                Part::Cancel(target) | Part::MainCancel(target) => (*target, None),
                Part::End(target, end) | Part::MainEnd(target, end) => (*target, Some(*end)),
                Part::Ordinary(..) | Part::Temporary(..) | Part::Today(_) => continue,
            };
            if let Some(end) = end {
                let known = self.log.ends.entry(target).or_insert(end);
                *known = end.min(*known);
            } else {
                self.log.cancelled.insert(target);
            }
            let Some(back) = old.rows.iter().find(|r| r.id == target) else {
                continue;
            };
            if back.return_of_price_id.is_none() {
                continue;
            }
            let from = day(back.effective_from);
            let at = end.unwrap_or(from);
            let money = old.money(target);
            // The temporary prices that stood before the unit, and those that it did not cancel.
            let before: Vec<&Published> = old
                .log
                .published
                .iter()
                .filter(|p| old.log.stands(p.id))
                .collect();
            let stood: Vec<&Published> = before
                .iter()
                .copied()
                .filter(|p| !cancels.contains(&p.id))
                .collect();
            // A return counts once a unit applied it: one that its own unit's price displaced was
            // never applied.
            let sold = |rows: &[Row], t: Uuid| {
                rows.iter().any(|r| {
                    r.return_of_price_id.is_some()
                        && r.paired_price_id == Some(t)
                        && r.approved_at.is_some()
                        && old.money(r.id) == money
                })
            };
            let mut returns: BTreeSet<Uuid> = old
                .rows
                .iter()
                .filter(|r| r.return_of_price_id.is_some() && r.approved_at.is_some())
                .filter(|r| old.money(r.id) == money)
                .map(|r| r.id)
                .collect();
            // One that the unit cancels lifts nothing, but another one may take over from it.
            let mut lifters: Vec<(Uuid, i64)> = before
                .iter()
                .filter(|t| sold(&old.rows, t.id))
                .filter_map(|t| Some((t.id, t.until?)))
                .collect();
            let drafted: Vec<Row> = self
                .rows
                .iter()
                .filter(|r| proposed.iter().any(|p| p.id == r.id))
                .cloned()
                .collect();
            let displaced = |id: Uuid| {
                let mut back = proposed.iter().filter(|p| p.id == id);
                back.any(|r| proposed.iter().any(|p| price::takes_place_of(p, r)))
            };
            for t in proposed.iter().filter(|p| p.temporary_until.is_some()) {
                let back = drafted.iter().find(|r| {
                    r.paired_price_id == Some(t.id)
                        && r.return_of_price_id.is_some()
                        && self.money(r.id) == money
                        && !displaced(r.id)
                });
                if let Some(back) = back {
                    returns.insert(back.id);
                    lifters.push((t.id, day(t.temporary_until.unwrap())));
                }
            }
            lifters.retain(|(_, until)| *until > at);
            let cancel_of = end.is_none().then(|| {
                stood
                    .iter()
                    .filter(|t| t.until == Some(from))
                    .map(|t| t.id)
                    .collect()
            });
            self.log.stops.push(Stop {
                back: target,
                money,
                from,
                at,
                cancel_of,
                lifters,
                stood: stood.iter().map(|t| t.id).collect(),
                returns,
                gone: false,
            });
        }
        // A stop is gone once, after a unit, no temporary price ends on the day its return started.
        let log = self.log.clone();
        for stop in &mut self.log.stops {
            let ends = log
                .published
                .iter()
                .any(|p| log.stands(p.id) && p.until == Some(stop.from));
            stop.gone |= !ends;
        }
        self.hand_over(&cancels, old);
        self.log.copy();
    }
    /// A return that stays for another temporary price of its day, once the unit cancels one that lifted a
    /// stop by it, keeps the stop away as it did (D-566). `old` is the chain before the unit: which
    /// return stands on the day is read there. Whether it stays is told by the log alone, never by the
    /// rows that the unit left: it stays when no price is published on its day and, for any of the
    /// temporary prices that end there and are for its subscriptions, the chain owes its money there once
    /// the stops are over at which that one stood. It stays for the one that keeps the most stops away,
    /// the first published of several.
    fn hand_over(&mut self, cancels: &BTreeSet<Uuid>, old: &Self) {
        let mut days: BTreeMap<i64, BTreeSet<Uuid>> = BTreeMap::new();
        for t in old.log.published.iter().filter(|t| cancels.contains(&t.id)) {
            if let Some(until) = t.until {
                days.entry(until).or_default().insert(t.id);
            }
        }
        for (on, gone) in days {
            let chain = old.chain();
            let back = chain
                .iter()
                .find(|r| r.return_of_price_id.is_some() && day(r.effective_from) == on)
                .filter(|r| !cancels.contains(&r.id));
            let standing: Vec<&Published> = self
                .log
                .published
                .iter()
                .filter(|p| self.log.stands(p.id))
                .collect();
            let Some(back) = back.filter(|_| !standing.iter().any(|p| p.from == on)) else {
                continue;
            };
            let (money, new) = (old.money(back.id), back.eligibility == "new");
            let ending = standing
                .iter()
                .filter(|t| t.until == Some(on) && t.new == new);
            // The log when the return stays for `t`, and how many stops that keeps away.
            let handed = |t: Uuid| {
                let (mut log, mut kept) = (self.log.clone(), 0);
                for stop in &mut log.stops {
                    let lifted = stop.lifters.iter().any(|(t, _)| gone.contains(t));
                    if lifted && stop.returns.contains(&back.id) && stop.stood.contains(&t) {
                        stop.lifters.push((t, on));
                        kept += 1;
                    }
                }
                (kept, log)
            };
            let stays = ending.rev().map(|t| handed(t.id));
            let stays = stays.filter(|(_, log)| log.owes(on) == Some(money));
            if let Some((_, log)) = stays.max_by_key(|(kept, _)| *kept) {
                self.log = log;
            }
        }
    }
    /// The returns that may keep what they copied (D-566, known limits), read from the log: each with
    /// its day, the copied money, and its temporary price. A standing temporary price whose day has no
    /// price of its own keeps money that was owed on its end since it was published ([`Log::copy`]),
    /// once a newer price came in front of it after that, or an operator ended that money on the
    /// return's day or before: an end is asked against the return's own start. It keeps the copy of a
    /// return that kept its copy on that day when its draft copied it.
    fn stale(&self) -> Vec<Stale> {
        let log = &self.log;
        let standing = |p: &&Published| log.stands(p.id);
        log.published
            .iter()
            .filter(|t| log.stands(t.id))
            .flat_map(|t| {
                let Some(until) = t.until else {
                    return Vec::new();
                };
                if log
                    .published
                    .iter()
                    .filter(standing)
                    .any(|p| p.from == until)
                {
                    return Vec::new();
                }
                let kept = |(copied, since): &&(Uuid, Option<usize>)| {
                    let Some(since) = since else {
                        return true;
                    };
                    let Some(copy) = log.published.iter().find(|p| p.id == *copied) else {
                        return false;
                    };
                    let newer = log.published[*since..]
                        .iter()
                        .filter(standing)
                        .any(|n| n.until.is_none() && copy.from < n.from && n.from < t.from);
                    newer || log.ends.get(copied).is_some_and(|end| *end <= until)
                };
                t.copies
                    .iter()
                    .filter(kept)
                    .map(|(money, _)| (until, *money, t.id))
                    .collect()
            })
            .collect()
    }
    /// What is wrong with the chain, if anything.
    fn fault(&self, days: i64) -> Option<String> {
        self.fault_before(days, None)
    }
    /// The same for a value's chain with `base`, the default chain behind it.
    fn fault_before(&self, days: i64, base: Option<&Self>) -> Option<String> {
        if let Some(wrong) = &self.wrong {
            return Some(wrong.clone());
        }
        if self.damaged {
            return None;
        }
        let chain = self.chain();
        for r in &chain {
            if r.effective_to.is_some_and(|end| end <= r.effective_from) {
                return Some("a window ends on its start".into());
            }
            if r.temporary_until
                .is_some_and(|until| r.effective_to.is_none_or(|end| end > until))
            {
                return Some("a temporary price runs past its end".into());
            }
            let follows = |t: &&Row| t.temporary_until == Some(r.effective_from);
            if r.return_of_price_id.is_some() && !chain.iter().any(follows) {
                return Some("a return follows no temporary price".into());
            }
            let there = |id: Uuid| chain.iter().find(|p| p.id == id);
            let named =
                |id: Uuid| there(id).is_some_and(|p| Some(p.effective_from) == r.temporary_until);
            if r.temporary_until.is_some() && !r.paired_price_id.is_none_or(named) {
                return Some("a temporary price names a return that does not end it".into());
            }
            // The return and the temporary price that ends on its start name each other.
            let pair = r.paired_price_id.and_then(there);
            let paired = pair.is_some_and(|t| {
                t.paired_price_id == Some(r.id) && t.temporary_until == Some(r.effective_from)
            });
            if r.return_of_price_id.is_some() && (!paired || there(self.money(r.id)).is_none()) {
                return Some("a return without its pair or its price".into());
            }
        }
        for pair in chain.windows(2) {
            if pair[0]
                .effective_to
                .is_none_or(|end| end > pair[1].effective_from)
            {
                return Some("two windows overlap".into());
            }
        }
        let sold_on = |chain: &[&Row], on: i64| {
            let there = |r: &&Row| {
                day(r.effective_from) <= on && r.effective_to.is_none_or(|end| on < day(end))
            };
            chain.iter().copied().find(there).map(|r| r.id)
        };
        let behind = base.map(|b| b.chain());
        let stale_behind = base.map_or_else(Vec::new, Self::stale);
        let unsure = |on: i64| stale_behind.iter().any(|(from, ..)| *from <= on);
        // What a stale return may sell on a day (D-566, known limits), besides what is owed: its copy,
        // or nothing, from its day to the next start.
        let stale = self.stale();
        let starts: Vec<i64> = self.log.chain().iter().map(|h| h.from).collect();
        let excused = |on: i64, sold: Option<Uuid>| {
            stale.iter().any(|(from, copied, _)| {
                let to = starts.iter().copied().filter(|s| s > from).min();
                *from <= on
                    && to.is_none_or(|to| on < to)
                    && sold.is_none_or(|sold| sold == *copied)
            })
        };
        let ctx = self.context(base);
        let wrong = (self.ahead()..=days).find_map(|on| {
            let window = sold_on(&chain, on);
            let sold = window.map(|id| self.money(id));
            // A signup binds through the resolve what the windows sell, the own chain first.
            let bound = resolve::matrix(&ctx, date(on), &[]).unwrap()[0]
                .chains
                .last()
                .unwrap()
                .binding
                .as_ref()
                .map(|b| b.price.id);
            let window = window.or_else(|| sold_on(behind.as_ref()?, on));
            if bound != window {
                return Some(format!(
                    "a signup binds another price than the window on day {on}"
                ));
            }
            match (sold, self.log.sells(on)) {
                _ if excused(on, sold) => None,
                (None, Some(_)) => Some(format!("no price on day {on}, where one is owed")),
                (Some(_), None) => Some(format!("a price on day {on} that nobody owes")),
                (Some(sold), Some(owed)) if sold != owed => {
                    Some(format!("the money of another price on day {on}"))
                }
                _ => None,
            }
        });
        wrong.or_else(|| self.pinned(days, (&stale, &excused), base, &unsure))
    }
    /// The reference chain of the log. Where two temporary prices end on one day, the return is for the
    /// subscriptions of the pair that made it, which the log does not say: they are read from that
    /// return. A return that stays inside an outer temporary price, because another temporary price ends
    /// on its day, sells the outer price's money from its own start, until the outer price ends.
    fn reference(&self) -> Vec<Held> {
        let mut reference = self.log.chain();
        for r in self.chain() {
            let on = day(r.effective_from);
            let outer = self.log.latest(on, true).filter(|t| t.from < on);
            if r.return_of_price_id.is_some()
                && let Some(outer) = outer
                && !reference.iter().any(|h| h.from == on)
            {
                reference.push(Held {
                    key: Key::Return(on),
                    from: on,
                    new: r.eligibility == "new",
                    money: Some(outer.id),
                    own_end: outer.until,
                });
            }
        }
        reference.sort_by_key(|h| h.from);
        for held in &mut reference {
            let Key::Return(on) = held.key else {
                continue;
            };
            let ending = self
                .log
                .published
                .iter()
                .filter(|p| self.log.stands(p.id) && p.until == Some(on));
            if ending.count() > 1
                && let Some(made) = self
                    .chain()
                    .into_iter()
                    .find(|r| r.return_of_price_id.is_some() && day(r.effective_from) == on)
            {
                held.new = made.eligibility == "new";
            }
        }
        reference
    }
    /// What each holder of a standing price pays on each day, through the code's resolve, against
    /// [`Behind::held`]. Both change only where a price of either chain starts or ends, so only those
    /// days are asked. A holder of a stale return ([`World::stale`]) or of a price before it may, from
    /// that return's day on, pay its copied money, nothing, or what new sales are owed; a holder that binds
    /// as a signup on a day that `excused` names for new sales may pay what a new sale may.
    fn pinned(
        &self,
        days: i64,
        (stale, excused): (&[Stale], Excuse<'_>),
        base: Option<&Self>,
        unsure: &dyn Fn(i64) -> bool,
    ) -> Option<String> {
        let mut reads = Behind::of(&self.log, base.map(|b| &b.log));
        if let (Some((_, chain)), Some(base)) = (&mut reads.base, base) {
            *chain = base.reference();
        }
        let reference = self.reference();
        reads.own.clone_from(&reference);
        let ctx = self.context(base);
        let mut turns: BTreeSet<i64> = BTreeSet::from([self.ahead()]);
        for r in self.chain() {
            let ends = [r.effective_to, r.temporary_until].into_iter().flatten();
            turns.extend(std::iter::once(r.effective_from).chain(ends).map(day));
        }
        for h in reference
            .iter()
            .chain(reads.base.iter().flat_map(|(_, c)| c))
        {
            turns.extend(std::iter::once(h.from).chain(h.own_end));
        }
        turns.retain(|on| (self.ahead()..=days).contains(on));
        for holder in self.chain() {
            let key = if holder.return_of_price_id.is_some() {
                Key::Return(day(holder.effective_from))
            } else {
                Key::Price(holder.id)
            };
            let Some(at) = reference.iter().position(|h| h.key == key) else {
                continue;
            };
            for on in turns.iter().copied() {
                let pays = self.pays(&ctx, (holder.id, None), on, base);
                // A holder of a stale return, or of a price before it, may walk onto it from its day
                // on, and then pays the copy, nothing, or past the copy's end what new sales pay.
                let start = day(holder.effective_from);
                // Where a stale return ends, the default chain behind a value sells.
                let behind = reads.base.as_ref().and_then(|(log, _)| log.sells(on));
                let walked = stale.iter().any(|(from, copied, _)| {
                    let owed = [Some(*copied), None, self.log.sells(on), behind];
                    // The default chain behind a value may sell what it copied too.
                    let paid = owed.contains(&pays) || unsure(on);
                    start <= *from && *from <= on && paid
                }) || (Log::binds(&reference, at, on).is_none()
                    && (excused(on, pays) || excused(on, None) && pays == behind || unsure(on)));
                if pays != reads.held(&reference, at, on) && !walked {
                    return Some(format!(
                        "a holder of {} pays another price on day {on}",
                        holder.id.as_u128()
                    ));
                }
            }
        }
        // A subscription on the value that is pinned on a price of the default chain.
        for id in reads.default_prices() {
            for on in turns.iter().copied() {
                let sure = !unsure(on) && !stale.iter().any(|(from, ..)| *from <= on);
                let pays = self.pays(&ctx, (id, self.dim.clone()), on, base);
                if sure && reads.walks(id, on) != pays {
                    return Some(format!(
                        "a holder of default {} pays another price on day {on}",
                        id.as_u128()
                    ));
                }
            }
        }
        None
    }
    /// The price whose money the subscription with the pin `(price, value)` pays on this chain on `on`,
    /// through the code's resolve.
    fn pays(
        &self,
        ctx: &resolve::ResolveContext,
        (price_id, dim_value): (Uuid, Option<String>),
        on: i64,
        base: Option<&Self>,
    ) -> Option<Uuid> {
        let pin = Pin {
            price_id,
            dim_value,
        };
        let matrix = resolve::matrix(ctx, date(on), &[pin]).unwrap();
        let bound = matrix[0].chains.last().unwrap().binding.as_ref()?.price.id;
        let own = self.rows.iter().any(|r| r.id == bound);
        Some(match base {
            Some(base) if !own => base.money(bound),
            _ => self.money(bound),
        })
    }
    /// Whether a day after a standing temporary price is empty although the chain owes it a price: its
    /// return does not fit ([`Log::fits`]).
    fn empty_days(&self) -> bool {
        let ends = self.log.published.iter().filter(|t| self.log.stands(t.id));
        ends.filter_map(|t| t.until).any(|until| {
            until > self.today && self.log.owes(until).is_some() && self.log.sells(until).is_none()
        })
    }
    /// The first day that the reference judges: the day after the last apply, from day 0 on.
    fn ahead(&self) -> i64 {
        (self.today + 1).max(0)
    }
    /// The approved chain as the resolve reads it, behind a value's chain the default one `base`.
    fn context(&self, base: Option<&Self>) -> resolve::ResolveContext {
        let mut prices = self.approved();
        prices.extend(base.into_iter().flat_map(Self::approved));
        resolve::ResolveContext {
            items: vec![resolve::Item {
                id: ENTRY,
                sku_id: ENTRY,
                entry: Some(resolve::Entry {
                    id: ENTRY,
                    charge_kind: ChargeKind::Recurring,
                    period: Some("month".into()),
                    model: Model::PerUnit,
                    invoice_line_override: None,
                    values: self.dim.iter().cloned().collect(),
                    prices,
                }),
            }],
            keep_for_bound: BTreeSet::new(),
        }
    }
    /// The failure with its sequence, and the chain it left.
    fn shown(&self, fault: &str) -> String {
        let chain: Vec<String> = self
            .chain()
            .iter()
            .map(|r| {
                let end = r
                    .effective_to
                    .map_or_else(String::new, |end| day(end).to_string());
                let new = if r.eligibility == "new" { "n" } else { "" };
                let closed = if r.closed_explicitly { "!" } else { "" };
                format!(
                    "{}{new}[{}..{end}{closed})",
                    r.id.as_u128(),
                    day(r.effective_from)
                )
            })
            .collect();
        format!(
            "{fault}\n  {}\n  => {}",
            self.told.join("\n  "),
            chain.join(" ")
        )
    }
}
fn decoded(row: &Row) -> Price {
    price_repo::in_book(row, Model::PerUnit, "EUR").unwrap()
}
/// The rules of the draft door and the submit for one price: against the approved prices, and against
/// the chain it would stand in.
fn rules(p: &Price, approved: &[Price], around: &[Price], today: i64) -> Result<(), String> {
    let values = p.dim_value.as_ref().map(std::slice::from_ref);
    let refused = price::validate(p, ChargeKind::Recurring, values, approved, date(today));
    match refused
        .first()
        .copied()
        .or_else(|| price::window_crossing(p, around))
    {
        Some(error) => Err(error.code.into()),
        None => Ok(()),
    }
}

/// The units the search tries after each other: temporary prices that nest, meet and follow one
/// another, ordinary prices before, between and on their ends, prices for new sales, an end of P0,
/// and for each standing price its cancel; for each pair the three ways to empty or drop it, the move
/// of its temporary price in one unit, and main's cancel of its return; for each return an early end;
/// and main's end of a temporary price that main's cancel left without one.
fn moves(world: &World) -> Vec<Vec<Part>> {
    let mut moves: Vec<Vec<Part>> = [(2, 4), (5, 7), (3, 7), (1, 2), (2, 7)]
        .map(|(from, until)| vec![Part::Temporary(from, until, false)])
        .into();
    moves.push(vec![Part::Temporary(5, 7, true)]);
    moves.extend([1, 4, 7].map(|from| vec![Part::Ordinary(from, false)]));
    moves.push(vec![Part::Ordinary(1, true)]);
    let chain = world.chain();
    if let Some(first) = chain.first() {
        moves.push(vec![Part::End(first.id, 9)]);
    }
    for r in chain.into_iter().skip(1) {
        moves.push(vec![Part::Cancel(r.id)]);
        if let Some(until) = r.temporary_until {
            if let Some(back) = r.paired_price_id {
                moves.push(vec![Part::End(r.id, day(until)), Part::Cancel(back)]);
                moves.push(vec![Part::Cancel(r.id), Part::Cancel(back)]);
                if !world.log.ends.contains_key(&r.id) {
                    moves.push(vec![Part::MainCancel(back)]);
                }
            }
            moves.push(vec![Part::Cancel(r.id), Part::Temporary(1, 2, false)]);
            if r.effective_to.is_none_or(|end| end > until) {
                moves.push(vec![Part::MainEnd(r.id, day(until))]);
            }
        }
        if r.return_of_price_id.is_some() {
            moves.push(vec![Part::End(r.id, day(r.effective_from) + 1)]);
        }
    }
    moves.extend(ways_out(world));
    moves
}
/// For each stop that the log holds, the cancel of a temporary price that ends on its day together
/// with an end on the stop's day of the stopped money, or of the latest ordinary price published
/// before that day, which may sell there after the cancel: the ways out of `PAIR_RETURN_STOPPED`
/// (D-566).
fn ways_out(world: &World) -> Vec<Vec<Part>> {
    let chain = world.chain();
    let log = &world.log;
    let mut ways = Vec::new();
    for stop in log.holding() {
        let Some(promo) = chain
            .iter()
            .find(|t| t.temporary_until.map(day) == Some(stop.from))
        else {
            continue;
        };
        let latest = log
            .published
            .iter()
            .filter(|p| log.stands(p.id) && p.until.is_none() && p.from < stop.at)
            .max_by_key(|p| p.from)
            .map(|p| p.id);
        for money in std::iter::once(stop.money).chain(latest.filter(|id| *id != stop.money)) {
            if chain.iter().any(|r| r.id == money) {
                ways.push(vec![Part::Cancel(promo.id), Part::End(money, stop.at)]);
            }
        }
    }
    ways
}
/// What a search found.
#[derive(Default)]
struct Found {
    applied: AtomicUsize,
    /// Units refused `PAIR_RETURN_STOPPED`: the reference refuses them too, or cannot tell.
    stopped: [AtomicUsize; 2],
    /// What the applied units met, by a name ([`Found::met`]).
    met: Mutex<BTreeMap<&'static str, usize>>,
    faults: Mutex<BTreeMap<String, (usize, String)>>,
}
impl Found {
    /// Count a shape that a search is there to reach.
    fn met(&self, shape: &'static str) {
        *self.met.lock().unwrap().entry(shape).or_default() += 1;
    }
    /// Fail unless every one of `shapes` was met.
    fn reached(&self, shapes: &[&str]) {
        let met = self.met.lock().unwrap();
        for (shape, count) in met.iter() {
            println!("met {shape}: {count}");
        }
        for shape in shapes {
            assert!(met.contains_key(shape), "never met: {shape}");
        }
    }
    /// Count an applied unit. Answers whether the chain is right.
    fn right(&self, world: &World, days: i64) -> bool {
        self.applied.fetch_add(1, Ordering::Relaxed);
        let Some(fault) = world.fault(days) else {
            return true;
        };
        self.record(world, &fault);
        false
    }
    /// Count a refused unit: a refusal that the reference does not expect is a fault.
    fn refused(&self, world: &World) {
        if let Some(sure) = world.stop {
            self.stopped[usize::from(sure)].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(wrong) = &world.wrong {
            self.record(world, wrong);
        }
    }
    /// Keep the shortest sequence of each kind of fault.
    fn record(&self, world: &World, fault: &str) {
        let kind: Vec<&str> = fault.split(" on day").collect();
        let kind = kind[0].split(" of ").next().unwrap_or(kind[0]);
        let mut faults = self.faults.lock().unwrap();
        let (count, first) = faults.entry(kind.to_owned()).or_default();
        *count += 1;
        if first.is_empty() || world.shown(fault).len() < first.len() {
            *first = world.shown(fault);
        }
    }
    /// Print what was tried, and fail with the shortest sequence of each fault.
    fn report(&self, least: usize) {
        let applied = self.applied.load(Ordering::Relaxed);
        println!("applied units: {applied}");
        let [unsure, sure] = &self.stopped;
        println!(
            "refused PAIR_RETURN_STOPPED: {} as the reference refuses, {} where it cannot tell",
            sure.load(Ordering::Relaxed),
            unsure.load(Ordering::Relaxed)
        );
        let faults = self.faults.lock().unwrap();
        for (kind, (count, _)) in faults.iter() {
            println!("{kind}: {count}");
        }
        let shown: Vec<&str> = faults.values().map(|(_, first)| first.as_str()).collect();
        assert!(shown.is_empty(), "{}", shown.join("\n\n"));
        assert!(applied >= least, "only {applied} units applied");
    }
}
/// Every sequence of up to `depth` more units after `world`.
fn deeper(world: &World, depth: usize, found: &Found) {
    if depth == 0 {
        return;
    }
    for unit in moves(world) {
        let mut next = world.clone();
        match next.apply(&unit, None) {
            Ok(()) if found.right(&next, 12) && depth > 1 => deeper(&next, depth - 1, found),
            Ok(()) => {}
            Err(_) => found.refused(&next),
        }
    }
}
/// Run `work` on eight threads with the stack a debug build of the search needs.
fn on_threads(work: impl Fn(u64) + Send + Sync + 'static) {
    let work = Arc::new(work);
    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            let work = work.clone();
            let thread = std::thread::Builder::new().stack_size(32 << 20);
            thread.spawn(move || work(t)).unwrap()
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
}
const THREADS: u64 = 8;
fn from_env(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |v| v.parse().expect("a number"))
}

#[test]
fn every_short_sequence() {
    let depth = usize::try_from(from_env("SEARCH_DEPTH", 4)).unwrap();
    // The threads start from every sequence of two units.
    assert!(depth >= 2, "SEARCH_DEPTH={depth}: at least 2");
    let found = Arc::new(Found::default());
    // The threads share out the sequences by their first two units.
    let mut starts = Vec::new();
    let first = World::new();
    for one in moves(&first) {
        let mut world = first.clone();
        if world.apply(&one, None).is_err() {
            found.refused(&world);
            continue;
        }
        if !found.right(&world, 12) {
            continue;
        }
        for two in moves(&world) {
            let mut next = world.clone();
            match next.apply(&two, None) {
                Ok(()) if found.right(&next, 12) => starts.push(next),
                Ok(()) => {}
                Err(_) => found.refused(&next),
            }
        }
    }
    let (next, shared) = (AtomicUsize::new(0), found.clone());
    on_threads(move |_| {
        while let Some(world) = starts.get(next.fetch_add(1, Ordering::SeqCst)) {
            deeper(world, depth - 2, &shared);
        }
    });
    found.report(if depth > 2 { 1_000 } else { 100 });
}

/// Every short sequence again, after units that the search from P0 reaches late: temporary prices
/// that end on one day, of which the first has the return. Behind an earlier pair, whose stop the
/// return lifts; the same with another one published after the stop, and with the return built
/// again after the stop; and on the rows that main wrote when an operator cancelled that return, with
/// a price on its day. The first unit after them may also be any two acts on two prices.
#[test]
fn every_short_sequence_after_a_shared_end() {
    let depth = usize::try_from(from_env("SEARCH_SHARED_DEPTH", 3)).unwrap();
    let found = Arc::new(Found::default());
    let apply = |world: &mut World, part: Part| {
        world.apply(&[part], None).unwrap();
        assert!(found.right(world, 12));
    };
    let back = |world: &World, on: i64| {
        let chain = world.chain();
        let there = chain.iter().find(|r| day(r.effective_from) == on);
        there.unwrap().id
    };
    let mut starts = Vec::new();
    let mut lifted = World::new();
    for (from, until) in [(1, 2), (3, 7), (4, 7), (5, 7)] {
        apply(&mut lifted, Part::Temporary(from, until, false));
    }
    // The return of the later pair is built again after the stop.
    let mut again = lifted.clone();
    let stopped = back(&again, 2);
    apply(&mut again, Part::End(stopped, 3));
    apply(&mut again, Part::Ordinary(7, false));
    let price = back(&again, 7);
    apply(&mut again, Part::Cancel(price));
    starts.extend([lifted, again]);
    // Another temporary price is published after the stop.
    let mut late = World::new();
    apply(&mut late, Part::Temporary(1, 2, false));
    apply(&mut late, Part::Temporary(3, 7, false));
    let stopped = back(&late, 2);
    apply(&mut late, Part::End(stopped, 3));
    apply(&mut late, Part::Temporary(5, 7, false));
    starts.push(late);
    let mut old = World::new();
    old.apply(&[Part::Temporary(2, 7, false)], None).unwrap();
    let gone = back(&old, 7);
    for unit in [
        Part::MainCancel(gone),
        Part::Ordinary(7, false),
        Part::Temporary(5, 7, false),
    ] {
        apply(&mut old, unit);
    }
    starts.push(old);
    after_starts(starts, depth, &found);
    found.report(100);
}
/// Every sequence of up to `depth` units after each of `starts`, the first of them one of the moves or any
/// two acts on two prices.
fn after_starts(starts: Vec<World>, depth: usize, found: &Arc<Found>) {
    let (next, shared) = (AtomicUsize::new(0), found.clone());
    let starts: Vec<(World, Vec<Part>)> = starts
        .into_iter()
        .flat_map(|world| {
            let units = moves(&world).into_iter().chain(pairs_of_acts(&world));
            units.map(move |unit| (world.clone(), unit))
        })
        .collect();
    on_threads(move |_| {
        while let Some((world, unit)) = starts.get(next.fetch_add(1, Ordering::SeqCst)) {
            let mut then = world.clone();
            match then.apply(unit, None) {
                Ok(()) if shared.right(&then, 12) => deeper(&then, depth - 1, &shared),
                Ok(()) => {}
                Err(_) => shared.refused(&then),
            }
        }
    });
}
/// Every short sequence after every order of temporary prices that end on one day around a stop
/// ([`shared_ends`]).
#[test]
fn every_order_of_a_shared_end() {
    let depth = usize::try_from(from_env("SEARCH_ORDER_DEPTH", 2)).unwrap();
    let found = Arc::new(Found::default());
    let starts = shared_ends(&found, from_env("SEARCH_ORDER_PRICES", 3));
    after_starts(starts, depth, &found);
    found.report(1_000);
}
/// Every order of up to `most` temporary prices that end on day 7 around a stop that the return there
/// lifts: each of them published before the stop or after it, for every subscription or for new sales,
/// the first one before it. The stop is an end of the return of an earlier pair, or a cancel of it with
/// an end of its temporary price. Later ones start inside earlier ones: D-406 takes no other order.
fn shared_ends(found: &Found, most: u64) -> Vec<World> {
    let mut made = Vec::new();
    for count in 2..=i64::try_from(most).unwrap() {
        for (stood, news) in (1..=count).flat_map(|at| (0..1 << count).map(move |n| (at, n))) {
            for ended in [true, false] {
                let mut world = World::new();
                let mut units = vec![vec![Part::Temporary(1, 2, false)]];
                for at in 0..count {
                    units.push(vec![Part::Temporary(3 + at, 7, news >> at & 1 == 1)]);
                }
                for (at, unit) in units.into_iter().enumerate() {
                    world.apply(&unit, None).unwrap();
                    assert!(found.right(&world, 12), "{}", world.shown("a start"));
                    if at == usize::try_from(stood).unwrap() {
                        let (promo, back) = {
                            let chain = world.chain();
                            let there = |on| chain.iter().find(|r| day(r.effective_from) == on);
                            (there(1).unwrap().id, there(2).unwrap().id)
                        };
                        let stop = if ended {
                            vec![Part::End(back, 3)]
                        } else {
                            vec![Part::End(promo, 2), Part::Cancel(back)]
                        };
                        world.apply(&stop, None).unwrap();
                        assert!(found.right(&world, 12), "{}", world.shown("a start"));
                    }
                }
                made.push(world);
            }
        }
    }
    made
}
/// Every short sequence after one unit that stops a return and publishes a later pair: with a price on the
/// end of that pair, which takes the place of its return, and without one. Only a return that was applied
/// ends the stop, in the unit itself ([`World::reread`]) and for every unit after it.
#[test]
fn every_short_sequence_after_a_stop_beside_a_pair() {
    let depth = usize::try_from(from_env("SEARCH_BESIDE_DEPTH", 2)).unwrap();
    let found = Arc::new(Found::default());
    let mut starts = Vec::new();
    for (ended, new) in [(true, false), (true, true), (false, false), (false, true)] {
        for price in [None, Some(false), Some(true)]
            .into_iter()
            .filter(|n| new || *n != Some(true))
        {
            for follows in [false, true] {
                let mut world = World::new();
                world.apply(&[Part::Temporary(1, 2, false)], None).unwrap();
                if follows {
                    world.apply(&[Part::Temporary(8, 9, false)], None).unwrap();
                }
                let chain = world.chain();
                let there = |on| {
                    chain
                        .iter()
                        .find(|r| day(r.effective_from) == on)
                        .unwrap()
                        .id
                };
                let mut unit = if ended {
                    vec![Part::End(there(2), 3)]
                } else {
                    vec![Part::End(there(1), 2), Part::Cancel(there(2))]
                };
                unit.push(Part::Temporary(4, 6, new));
                unit.extend(price.map(|new| Part::Ordinary(6, new)));
                world.apply(&unit, None).unwrap();
                assert!(
                    found.right(&world, 12),
                    "{}",
                    world.shown(&world.fault(12).unwrap())
                );
                starts.push(world);
            }
        }
    }
    after_starts(starts, depth, &found);
    found.report(1_000);
}
/// One unit of two acts, for each two different acts on one price each: cancels, and the early ends of
/// returns and ends of temporary prices on their own end.
fn pairs_of_acts(world: &World) -> Vec<Vec<Part>> {
    let acts: Vec<(Uuid, Part)> = world
        .chain()
        .into_iter()
        .skip(1)
        .flat_map(|r| {
            let end = match r.temporary_until {
                Some(until) => Some(day(until)),
                None => r.return_of_price_id.map(|_| day(r.effective_from) + 1),
            };
            let end = end.map(|end| (r.id, Part::End(r.id, end)));
            std::iter::once((r.id, Part::Cancel(r.id))).chain(end)
        })
        .collect();
    let mut units = Vec::new();
    for (at, (one, first)) in acts.iter().enumerate() {
        for (other, second) in &acts[at + 1..] {
            if one != other {
                units.push(vec![first.clone(), second.clone()]);
            }
        }
    }
    units
}

/// A small xorshift generator: the same seed gives the same walk on every machine.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 11) % u64::try_from(n).unwrap()).unwrap()
    }
    fn upto(&mut self, n: i64) -> i64 {
        i64::try_from(self.below(usize::try_from(n.max(1)).unwrap())).unwrap()
    }
}
/// One random unit on a chain whose starts lie on the first `span` days, or on as many days from today
/// on.
fn random_unit(world: &World, r: &mut Rng, span: i64) -> Vec<Part> {
    let chain = world.chain();
    let low = world.today.max(0);
    let pick = r.below(100);
    let new = r.below(4) == 0;
    if pick < 35 {
        let from = low + r.upto(span);
        return vec![Part::Temporary(from, from + 1 + r.upto(5), new)];
    }
    if pick < 50 || chain.is_empty() {
        return vec![Part::Ordinary(low + r.upto(span + 1), new)];
    }
    let one = chain[r.below(chain.len())];
    if pick < 64 {
        return vec![Part::Cancel(one.id)];
    }
    if pick < 70 {
        let ways = ways_out(world);
        if ways.is_empty() {
            return vec![Part::Cancel(one.id)];
        }
        return ways[r.below(ways.len())].clone();
    }
    if pick < 80 {
        let from = day(one.effective_from).max(world.today);
        let until = one.temporary_until.or(one.effective_to);
        let last = until.map_or(span + 4, day);
        return vec![Part::End(one.id, from + 1 + r.upto(last - from))];
    }
    let pairs: Vec<(Uuid, i64, Uuid)> = chain
        .iter()
        .filter_map(|t| Some((t.id, day(t.temporary_until?), t.paired_price_id?)))
        .collect();
    if pairs.is_empty() {
        return vec![Part::Cancel(one.id)];
    }
    let (promo, until, back) = pairs[r.below(pairs.len())];
    if pick < 90 {
        vec![Part::End(promo, until), Part::Cancel(back)]
    } else if pick < 97 {
        vec![Part::Cancel(promo), Part::Cancel(back)]
    } else if world.log.ends.contains_key(&promo) {
        let open = chain
            .iter()
            .any(|t| t.id == promo && t.effective_to.is_none_or(|end| day(end) > until));
        if !open {
            return vec![Part::Cancel(one.id)];
        }
        vec![Part::MainEnd(promo, until)]
    } else {
        vec![Part::MainCancel(back)]
    }
}
/// One seed: some start with a long row of temporary prices, one after another, each with its return.
fn walk(seed: u64, found: &Found) {
    let mix = seed.wrapping_add(1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ mix);
    let mut world = World::new();
    let row = if seed % 8 == 7 { 9 + r.upto(4) } else { 0 };
    let span = 8 + 3 * row;
    for at in 0..row {
        let promo = Part::Temporary(1 + 3 * at, 2 + 3 * at, false);
        world.apply(&[promo], None).unwrap();
        if !found.right(&world, span + 8) {
            return;
        }
    }
    for _ in 0..10 {
        let mut unit = random_unit(&world, &mut r, span);
        let main = matches!(unit[0], Part::MainCancel(_) | Part::MainEnd(..));
        if !main && r.below(4) == 0 {
            let more = random_unit(&world, &mut r, span);
            if !matches!(more[0], Part::MainCancel(_) | Part::MainEnd(..)) {
                unit.extend(more);
            }
        }
        let common = (!main && r.below(8) == 0).then(|| r.upto(span));
        match world.apply(&unit, common) {
            Ok(()) if !found.right(&world, span + 8) => return,
            Ok(()) => {}
            Err(_) => {
                found.refused(&world);
                if world.wrong.is_some() {
                    return;
                }
            }
        }
    }
}
#[test]
fn random_walks() {
    let walks = from_env("SEARCH_WALKS", 4_000);
    let found = Arc::new(Found::default());
    let shared = found.clone();
    on_threads(move |thread| {
        for seed in (0..walks).filter(|seed| seed % THREADS == thread) {
            walk(seed, &shared);
        }
    });
    found.report(usize::try_from(walks).unwrap() * 2);
}

/// Every short sequence again, while the day moves on between the units: into a temporary price, onto
/// its end and past it, so stops stand on today and on days that are over. A shorter depth than
/// [`every_short_sequence`]: there are more moves.
#[test]
fn every_short_sequence_over_days() {
    let depth = usize::try_from(from_env("SEARCH_DAYS_DEPTH", 3)).unwrap();
    let found = Found::default();
    over_days(&World::new(), depth, &found);
    found.report(1_000);
    found.reached(&[OVER]);
}
/// A shape of the searches over days: a unit applied while a stop holds whose day is today or over.
const OVER: &str = "a stop whose day is over";
/// Every sequence of up to `depth` units after `world`, the day moving on before any of them.
fn over_days(world: &World, depth: usize, found: &Found) {
    for today in [world.today, 3, 4, 6] {
        let mut then = world.clone();
        if today != world.today && then.apply(&[Part::Today(today)], None).is_err() {
            continue;
        }
        for unit in moves(&then) {
            let mut next = then.clone();
            match next.apply(&unit, None) {
                Ok(()) if found.right(&next, 12) => {
                    if then.log.holding().any(|stop| stop.at <= then.today) {
                        found.met(OVER);
                    }
                    if depth > 1 {
                        over_days(&next, depth - 1, found);
                    }
                }
                Ok(()) => {}
                Err(_) => found.refused(&next),
            }
        }
    }
}
/// The random walk of `seed` over the chains of one entry, the default chain first: units on one of them
/// or on both, while the day may move on.
fn walk_on(mut worlds: Vec<World>, seed: u64, moves_on: bool, found: &Found) {
    let mix = seed.wrapping_add(1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ mix);
    let span = 8;
    for _ in 0..12 {
        if moves_on && r.below(3) == 0 {
            let on = worlds[0].today.max(0) + 1 + r.upto(3);
            if worlds.iter().all(|w| !w.damaged) {
                for world in &mut worlds {
                    world.pass(on).unwrap();
                }
            }
        }
        let at = r.below(worlds.len() + 1);
        let mut parts: Vec<Vec<Part>> = vec![Vec::new(); worlds.len()];
        for (chain, parts) in parts.iter_mut().enumerate() {
            if at == chain || at == worlds.len() {
                *parts = random_unit(&worlds[chain], &mut r, span);
                if r.below(4) == 0 {
                    parts.extend(random_unit(&worlds[chain], &mut r, span));
                }
            }
        }
        // Main had neither the day's order nor the links of these searches to repair.
        let main = |part: &Part| matches!(part, Part::MainCancel(_) | Part::MainEnd(..));
        if parts.iter().flatten().any(main) {
            continue;
        }
        let low = worlds[0].today.max(0);
        let common = (r.below(8) == 0).then(|| low + r.upto(span));
        let olds = worlds.clone();
        let units = olds.iter().map(|w| w.units).max().unwrap();
        for world in &mut worlds {
            world.units = units;
        }
        let each: Vec<&[Part]> = parts.iter().map(Vec::as_slice).collect();
        let (answer, applied) = match publish(&mut worlds, &olds, &each, common) {
            Ok(answer) => (answer, true),
            Err((why, answer)) => {
                worlds.clone_from(&olds);
                if why == "CHAIN_MODEL_CHANGED" {
                    found.met(REFUSED_LINK);
                }
                (answer, false)
            }
        };
        let last = worlds.len() - 1;
        let shown = worlds[..last]
            .iter()
            .flat_map(|w| w.told.iter().cloned())
            .collect::<Vec<_>>();
        (worlds[last].wrong, worlds[last].stop) = (answer.wrong, answer.stop);
        if !applied {
            found.refused(&worlds[last]);
            if worlds[last].wrong.is_some() {
                return;
            }
            continue;
        }
        for (chain, old) in olds.iter().enumerate() {
            let base = (chain > 0).then(|| &worlds[0]);
            let horizon = span + 8 + low;
            if let Some(fault) = worlds[chain].fault_before(horizon, base) {
                let shown = format!("{fault}\n  the default chain: {}", shown.join("\n  "));
                found.record(&worlds[chain], &shown);
                return;
            }
            if old.log.holding().any(|stop| stop.at <= old.today) {
                found.met(OVER);
            }
        }
        found.applied.fetch_add(1, Ordering::Relaxed);
        for (chain, world) in worlds.iter().enumerate() {
            if !parts[chain].is_empty() && world.empty_days() {
                found.met(EMPTY_DAY);
            }
            if chain > 0 && (0..span + low).any(|on| world.log.sells(on).is_none()) {
                found.met(FALLS_BACK);
            }
        }
        if parts.iter().all(|p| !p.is_empty()) && parts.len() > 1 {
            found.met(JOINT);
        }
    }
}
/// Shapes of the searches on a usage chain and on two chains.
const REFUSED_LINK: &str = "a unit whose link is refused";
const EMPTY_DAY: &str = "a day left empty because its return does not fit";
const FALLS_BACK: &str = "a value that falls back to the default chain";
const JOINT: &str = "a unit on both chains";
/// Run `SEARCH_WALKS` walks, or `or`, of `one` on eight threads.
fn walks(
    or: u64,
    least: usize,
    shapes: &[&str],
    one: impl Fn(u64, &Found) + Send + Sync + 'static,
) {
    let walks = from_env("SEARCH_WALKS", or);
    let found = Arc::new(Found::default());
    let shared = found.clone();
    on_threads(move |thread| {
        for seed in (0..walks).filter(|seed| seed % THREADS == thread) {
            one(seed, &shared);
        }
    });
    found.report(least);
    found.reached(shapes);
}
/// Random walks while the day moves on: windows end, returns start and stops are over between units.
#[test]
fn random_walks_over_days() {
    walks(2_000, 4_000, &[OVER], |seed, found| {
        walk_on(vec![World::new()], seed, true, found);
    });
}
/// Random walks on a usage chain, where a return that would join two package sizes is not built and a
/// unit that makes such a link is refused.
#[test]
fn random_walks_on_a_usage_chain() {
    walks(2_000, 4_000, &[REFUSED_LINK, EMPTY_DAY], |seed, found| {
        walk_on(vec![World::of_usage()], seed, seed % 2 == 1, found);
    });
}
/// Random walks on a value's chain with the default chain behind it: units on either and on both, and
/// every second value without a price of its own at first.
#[test]
fn random_walks_on_two_chains() {
    walks(2_000, 4_000, &[FALLS_BACK, JOINT], |seed, found| {
        let mut value = World::empty();
        (value.dim, value.ids) = (Some("v".into()), 1_000_000);
        if seed % 2 == 1 {
            value.apply(&[Part::Ordinary(0, false)], None).unwrap();
        }
        walk_on(vec![World::new(), value], seed, seed % 4 > 1, found);
    });
}

/// A long entry: `segments` times an ordinary price, a pair on it and an operator's end of that pair's
/// return in the first `stopped` of them. No later temporary price sells the money of a stop, so every
/// stop covers every later day.
fn long_entry(segments: i64, stopped: i64) -> World {
    let mut world = World::new();
    for at in 0..segments {
        let start = 10 * at + 1;
        for part in [
            Part::Ordinary(start, false),
            Part::Temporary(start + 2, start + 4, false),
        ] {
            world.apply(&[part], None).unwrap();
        }
        if at < stopped {
            let back = world
                .chain()
                .into_iter()
                .find(|r| r.effective_from == date(start + 4))
                .unwrap()
                .id;
            world.apply(&[Part::End(back, start + 6)], None).unwrap();
        }
    }
    world
}
/// The check of the stops stays fast on an entry with 301 prices when one unit lifts eight stops: it
/// runs in the transaction of a submit and of an apply. An optimised build takes some 80 milliseconds
/// and a debug build some 900. The bound is far above both, also on a busy machine: it fails only when
/// the cost grows by an order of magnitude.
#[test]
fn many_stops_on_a_long_entry_are_judged_in_time() {
    let (segments, stopped) = (from_env("LONG_SEGMENTS", 100), from_env("LONG_STOPS", 8));
    let mut world = long_entry(
        i64::try_from(segments).unwrap(),
        i64::try_from(stopped).unwrap(),
    );
    let prices = world.chain().len();
    let cancels: Vec<Part> = world
        .chain()
        .into_iter()
        .filter(|t| t.temporary_until.is_some())
        .take(usize::try_from(stopped).unwrap())
        .map(|t| Part::Cancel(t.id))
        .collect();
    let (drafts, changes) = world.drafted(&cancels).unwrap();
    let approved = world.approved();
    let prices_of = EntryPrices {
        approved: &approved,
        proposed: &drafts,
    };
    let began = std::time::Instant::now();
    let refused = world.judged(prices_of, &changes).unwrap_err();
    let took = began.elapsed();
    println!("{prices} prices, {stopped} stops: {} ms", took.as_millis());
    assert!(refused.contains("PAIR_RETURN_STOPPED"), "{refused}");
    assert!(took.as_secs() < 60, "{} ms", took.as_millis());
}
