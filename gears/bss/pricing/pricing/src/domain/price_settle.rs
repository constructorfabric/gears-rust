//! What a `prices` unit leaves on an entry's chains around its temporary prices (D-566).
//!
//! A unit removes prices: the returns its prices take the place of, the prices it cancels, and the
//! returns of cancelled temporary prices. The chains it touches are then read again from the records:
//! every price ends on the first end that the operators recorded for it after its own start, and each
//! next start cuts it ([`Records::window_end`]). Last, a temporary price whose day has no price gets a
//! return to what the chain owes there, built as the create builds it.
//!
//! A stop (an operator's end or cancel of a return) ends only returns: what the chain sells for new
//! sales after a temporary price. It never closes or cuts the row of an ordinary or a temporary price,
//! because a holder pinned on a price reads its money from that row's own end (D-420). A unit may not
//! make subscriptions pay on a stop's days where they paid nothing, or the stopped money ([`lifted`]).
use super::{
    RuleError,
    price::{self, Price, PriceState},
    resolve,
};
use std::collections::{BTreeMap, BTreeSet};
use time::Date;
use uuid::Uuid;

/// What the operators' changes of an entry record (D-521, D-566), read by date, not by row order. An
/// explicit end that no row records is the builder's or the settlement's, and is never a recorded
/// end.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, Default)]
pub struct Records {
    /// Every end that an applied `end` row, or an `end` of the unit, gives the price it names. One of
    /// a return is also a stop.
    pub ends: BTreeMap<Uuid, BTreeSet<Date>>,
    /// The operators' stops of returns ([`Stop`]) that still count, applied or of the unit.
    pub stops: Vec<Stop>,
    /// The applied stops that the unit must not lift ([`lifted`]), as they counted before it. A stop
    /// stays held after its temporary price goes, until an operator cancels the stopped return or
    /// the stopped price; a stop on whose day the unit cancels the return itself is not among them:
    /// the unit decides about it.
    pub held: Vec<Stop>,
    /// The price each stored return brings back, in any state of the two.
    pub lines: BTreeMap<Uuid, Uuid>,
}
/// An operator's `end` or `cancel` of a return (D-566): a recorded end of the money that the return
/// brought back, on its chain, as the chain sells it after a temporary price. It names that one price,
/// so another price may sell on those days. It stays when a price takes the return's place, and it
/// counts while a temporary price ends on the day the return started.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    /// The price the return brought back, through the returns it brought back.
    pub restores: Uuid,
    /// The return's chain.
    pub dim_value: Option<String>,
    /// The day the return started: the stop ends no return that started before it.
    pub from: Date,
    /// The end the row gives, or the return's start for a cancel.
    pub at: Date,
    /// The day the money is owed again: the end of a later temporary price that still stands and
    /// whose return sold that money when the operator made the stop, or that is of the same unit
    /// with such a return.
    pub until: Option<Date>,
    /// The returns that kept the stop away until now and whose temporary price the unit cancels, each
    /// with a temporary price that ends on its day too and that stood at the stop. When such a return
    /// stays for that price, [`settle`] lets the stop end on that day, as before.
    pub heirs: BTreeSet<(Uuid, Uuid)>,
    /// The return the operator ended or cancelled.
    pub back: Uuid,
    /// Whether the operator ended it; `false`: cancelled it.
    pub ended: bool,
}
impl Records {
    /// The prices whose money `p` sells: `p` itself, then for a return its [`price::line`].
    fn line<'a>(&'a self, p: &Price) -> impl Iterator<Item = Uuid> + use<'a> {
        std::iter::once(p.id).chain(price::line(&self.lines, p.return_of_price_id))
    }
    /// The last price of [`Records::line`]: the one that is no return.
    fn origin(&self, p: &Price) -> Uuid {
        self.line(p).last().unwrap_or(p.id)
    }
    /// The stops of the money that `p` sells on its chain; with `on`, without those that are over on
    /// that day ([`Stop::until`]).
    fn stops_of(&self, p: &Price, on: Option<Date>) -> impl Iterator<Item = &Stop> {
        let origin = self.origin(p);
        self.stops
            .iter()
            .filter(move |stop| stop.restores == origin && stop.dim_value == p.dim_value)
            .filter(move |stop| on.is_none_or(|on| stop.until.is_none_or(|until| on < until)))
    }
    /// These records when return `back` stays on `on` for temporary price `promo`: each stop that it
    /// kept away is over from that day ([`Stop::heirs`]). `None` when it kept none away for `promo`.
    fn handed(&self, back: Uuid, promo: Uuid, on: Date) -> Option<Self> {
        let hands = |stop: &Stop| stop.heirs.contains(&(back, promo));
        if !self.stops.iter().any(hands) {
            return None;
        }
        let mut records = self.clone();
        for stop in records.stops.iter_mut().filter(|stop| hands(stop)) {
            stop.until = Some(stop.until.map_or(on, |until| until.min(on)));
        }
        Some(records)
    }
    /// The ends that the operators gave `p` and the prices of `chain` whose money it sells
    /// ([`Records::line`]), and the `temporary_until` of the one that is no return. The end of a
    /// return that is gone counts only as its stop, and so does that of a return that starts after `p`:
    /// a pair that a common date moved in front of the return it copied.
    fn own_ends(&self, p: &Price, chain: &[Price]) -> Vec<Date> {
        let origin = self.origin(p);
        let until = chain
            .iter()
            .chain([p])
            .find(|t| t.id == origin)
            .and_then(|t| t.temporary_until);
        self.line(p)
            .filter_map(|id| Some((id, self.ends.get(&id)?)))
            .filter(|(id, _)| {
                let stood = |c: &Price| c.id == *id && c.effective_from <= p.effective_from;
                *id == p.id || chain.iter().any(stood)
            })
            .flat_map(|(_, ends)| ends.iter().copied())
            .chain(until)
            .collect()
    }
    /// The recorded end of the money that `p` sells, as the chain owes it on `on`: the first one after
    /// the start of `p`, of the prices whose money it sells ([`Records::own_ends`]) or of a stop of
    /// that money on its chain that is not over on `on`. Each is asked against the start of `p`
    /// itself: an end that an earlier return of the line got is over by then.
    #[must_use]
    pub fn end_of(&self, p: &Price, chain: &[Price], on: Option<Date>) -> Option<Date> {
        let stops = self.stops_of(p, on).map(|stop| stop.at);
        self.own_ends(p, chain)
            .into_iter()
            .chain(stops)
            .filter(|end| *end > p.effective_from)
            .min()
    }
    /// The recorded end of the window of `p` (D-566): the first one after its start of its own ends
    /// ([`Records::own_ends`]) and, for a return, of the stops of its money that a return made on or
    /// before its start. A stop never ends a price that is no return: a holder pinned on such a price
    /// reads its money from that row's own end (D-420).
    #[must_use]
    pub fn window_end(&self, p: &Price, chain: &[Price]) -> Option<Date> {
        let stops = self
            .stops_of(p, None)
            .filter(|stop| p.return_of_price_id.is_some() && stop.from <= p.effective_from)
            .map(|stop| stop.at);
        self.own_ends(p, chain)
            .into_iter()
            .chain(stops)
            .filter(|end| *end > p.effective_from)
            .min()
    }
}

/// What a unit does to one entry's chains, as [`settle`] reads it.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone)]
pub struct Removal {
    /// The entry's approved prices once the unit's own prices stand (as approved) and its ends are
    /// made, with their stored windows: a return a price of the unit displaces is not here, and a
    /// price the unit cancels still is.
    pub chain: Vec<Price>,
    /// The returns the unit's prices take the place of, each with the price that takes it.
    pub displaced: Vec<(Price, Uuid)>,
    /// The prices the unit cancels, each with its `cancel` row.
    pub cancels: Vec<(Uuid, Uuid)>,
    /// The operators' records of the entry, the unit's own changes included.
    pub records: Records,
    /// The chains the unit touches, by dimension value. Every other chain stays as it is.
    pub touched: BTreeSet<Option<String>>,
    /// The unit's rows of the entry, its prices first: the first of them answers for what no other
    /// item explains.
    pub items: Vec<Uuid>,
    /// The day of the apply: no window that is over by then changes, and no day before it is filled.
    pub today: Date,
}

/// What the unit gives a temporary price whose day has no price any more (D-566).
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    pub temporary: Uuid,
    /// Its `temporary_until`: where the return starts, or where it is closed.
    pub on: Date,
    /// The return built for it and its recorded end. `None` when nothing must sell on `on` and the
    /// temporary price is closed there.
    pub returned: Option<(Uuid, Option<Date>)>,
    /// The item of the unit that took the price of that day, or that makes the day need one.
    pub by: Uuid,
}

/// What a unit leaves on an entry.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, Default)]
pub struct Settled {
    /// Every approved price of the entry once the unit applies, normalised: without the prices it
    /// removes, with the returns it builds.
    pub chain: Vec<Price>,
    /// The prices the unit removes, by start and number, each with the item of the unit that
    /// removes it.
    pub gone: Vec<(Price, Uuid)>,
    /// The returns of `gone` that go with another price: no price takes their place and no item
    /// names them.
    pub taken: BTreeSet<Uuid>,
    /// The temporary prices whose day the unit settles, and what each gets.
    pub ends: Vec<End>,
    /// The prices that now sell until their recorded end and did not before, with that end and the
    /// item that gives it.
    pub restored: Vec<(Uuid, Date, Uuid)>,
}

/// Settle what a unit leaves on an entry's chains (D-566).
///
/// 1. The displaced returns and the cancelled prices go, and the return on the end of a cancelled
///    temporary price, unless another temporary price that stays ends on that day.
/// 2. Every price of a touched chain takes its window from the records ([`Records::window_end`]).
/// 3. For each temporary price of a touched chain that ends after today, the earliest first: when no
///    price is in force on its `temporary_until`, it gets a return to the price the chain owes there, or
///    ends there when nothing is owed. A return there that lost what it stands on
///    stays when it is the one that would be built for any temporary price that ends there, and it and
///    that one then name each other: its own one while that stands, else the first that started. Else
///    the new one takes its place. One that stays keeps a stop away for the temporary price that keeps
///    it, when that one stood at the stop ([`Stop::heirs`]).
///
/// Each new return takes the next number after `last_version` and an id from `new_id`. `fits`
/// judges a link that a new return would make, its predecessor first (D-402): a return that would make
/// a link it refuses is not built, and the temporary price ends there as it would with nothing owed.
/// # Errors
/// `VERSION_EXHAUSTED`.
pub fn settle(
    removal: Removal,
    last_version: i32,
    mut new_id: impl FnMut() -> Uuid,
    fits: impl Fn(&Price, &Price) -> bool,
) -> Result<Settled, RuleError> {
    let Removal {
        chain,
        displaced,
        cancels,
        mut records,
        touched,
        items,
        today,
    } = removal;
    let named: BTreeSet<Uuid> = displaced
        .iter()
        .map(|(p, _)| p.id)
        .chain(cancels.iter().map(|(id, _)| *id))
        .collect();
    let mut gone = gone_with(&chain, displaced, &cancels);
    let mut after: Vec<Price> = chain
        .iter()
        .filter(|p| !removed(&gone, p.id))
        .cloned()
        .collect();
    set_windows(&mut after, &records, &touched, today);
    let mut ends = Vec::new();
    let mut kept = BTreeSet::new();
    let mut version = last_version;
    for (promo, on) in ending(&after, &touched, today) {
        let here = after.iter().position(|p| {
            same_chain(p, &promo)
                && p.effective_from <= on
                && p.effective_to.is_none_or(|end| on < end)
        });
        if here.is_some_and(|at| {
            after[at].effective_from < on
                || kept.contains(&after[at].id)
                || !loosened(&records, &gone, &after, &after[at])
        }) {
            continue;
        }
        // A return that stays for one of the temporary prices of its day keeps the stops away that it
        // kept away before. All of them are asked before it goes.
        if let Some(at) = here
            && let Some((keeps, handed)) = keeper(&records, &after, &after[at])
        {
            records = handed.unwrap_or(records);
            let id = after[at].id;
            after[at].paired_price_id = Some(keeps);
            if let Some(t) = after.iter_mut().find(|t| t.id == keeps) {
                t.paired_price_id = Some(id);
            }
            kept.insert(id);
            continue;
        }
        let back = owed(&after, &records, &promo, on).cloned();
        let left = here
            .and_then(|at| taker(&records, &gone, &after[at]))
            .or_else(|| starter(&gone, &promo, on));
        let by = left
            .or_else(|| back.as_ref().map(|b| b.id).filter(|id| items.contains(id)))
            .or_else(|| {
                gone.iter()
                    .find(|(g, _)| same_chain(g, &promo))
                    .map(|(_, by)| *by)
            })
            .or_else(|| items.first().copied())
            .unwrap_or(promo.id);
        if let Some(at) = here {
            gone.push((after.remove(at), by));
        }
        let returned = match &back {
            Some(back) => {
                let returned = Price {
                    version_no: version
                        .checked_add(1)
                        .ok_or_else(|| RuleError::new("VERSION_EXHAUSTED"))?,
                    currency: built_spec(back, &promo).clone(),
                    state: PriceState::Approved,
                    ..price::return_to(back, &promo, on, new_id())
                };
                links_fit(&after, &records, &returned, &fits).then(|| {
                    version = returned.version_no;
                    returned
                })
            }
            None => None,
        };
        if let Some(t) = after.iter_mut().find(|t| t.id == promo.id) {
            t.paired_price_id = returned.as_ref().map(|r| r.id);
        }
        // An operator who ended the temporary price and took its return away asked for that.
        if returned.is_some()
            || ((here.is_some() || left.is_some()) && !records.ends.contains_key(&promo.id))
        {
            let own = returned
                .as_ref()
                .and_then(|r| records.window_end(r, &after));
            ends.push(End {
                temporary: promo.id,
                on,
                returned: returned.as_ref().map(|r| (r.id, own)),
                by,
            });
        }
        after.extend(returned);
        set_windows(&mut after, &records, &touched, today);
    }
    // A temporary price of a touched chain whose end is to come names the return that stands on its
    // end, or nothing.
    let standing: BTreeSet<Uuid> = after.iter().map(|p| p.id).collect();
    for t in after.iter_mut().filter(|p| {
        p.temporary_until.is_some_and(|until| until > today) && touched.contains(&p.dim_value)
    }) {
        t.paired_price_id = t.paired_price_id.filter(|id| standing.contains(id));
    }
    let restored = after
        .iter()
        .filter(|p| p.closed_explicitly && !ends.iter().any(|e| e.temporary == p.id))
        .filter_map(|p| {
            let was = chain.iter().find(|c| c.id == p.id)?;
            let now = p
                .effective_to
                .filter(|now| was.effective_to != Some(*now))?;
            let by = was
                .effective_to
                .and_then(|cut| starter(&gone, p, cut))
                .or_else(|| items.contains(&p.id).then_some(p.id))
                .or_else(|| items.first().copied())?;
            (records.window_end(p, &after) == Some(now)).then_some((p.id, now, by))
        })
        .collect();
    gone.sort_by_key(|(p, _)| (p.effective_from, p.version_no));
    let taken = gone
        .iter()
        .map(|(p, _)| p.id)
        .filter(|id| !named.contains(id))
        .collect();
    Ok(Settled {
        chain: after,
        gone,
        taken,
        ends,
        restored,
    })
}

/// What subscriptions of one kind pay on a day, before a unit and after it (D-420, D-566): each the
/// price whose money it is ([`price::origin`]), or `None` for nothing.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paid {
    /// The price that the subscriptions are pinned on; `None`: new sales.
    pub holders: Option<Uuid>,
    pub day: Date,
    pub was: Option<Uuid>,
    pub now: Option<Uuid>,
}
/// The approved prices of one entry in two states, as subscriptions on chain `dim` read them
/// ([`resolve::ChainReader`]).
struct Compared<'a> {
    was: &'a [Price],
    now: &'a [Price],
    dim: Option<&'a str>,
    /// Each state as its subscriptions read it, `was` first.
    read: [resolve::ChainReader<'a>; 2],
    /// The price whose money each return sells, those of both states included ([`price::origin`]).
    money: BTreeMap<Uuid, Uuid>,
}
impl<'a> Compared<'a> {
    fn new(
        was: &'a [Price],
        now: &'a [Price],
        dim: Option<&'a str>,
        lines: &BTreeMap<Uuid, Uuid>,
    ) -> Self {
        let mut lines = lines.clone();
        lines.extend(
            was.iter()
                .chain(now)
                .filter_map(|p| Some((p.id, p.return_of_price_id?))),
        );
        let money = lines
            .keys()
            .map(|id| (*id, price::origin(&lines, *id)))
            .collect();
        let entry = was.first().or(now.first());
        let entry = entry.map_or_else(Uuid::nil, |p| p.price_book_entry_id);
        Self {
            was,
            now,
            dim,
            read: [was, now].map(|prices| resolve::ChainReader::new(prices, entry, dim)),
            money,
        }
    }
    /// What the subscriptions that `holders` names pay on `on` in one state.
    fn pays(
        &self,
        state: &resolve::ChainReader<'_>,
        holders: Option<Uuid>,
        on: Date,
    ) -> Option<Uuid> {
        let pin = match holders {
            Some(id) => Some(state.price(id)?),
            None => None,
        };
        let binds = state.binding(pin, on)?.id;
        Some(self.money.get(&binds).copied().unwrap_or(binds))
    }
    /// What they pay on `on` in the first state and in the second.
    fn both(&self, holders: Option<Uuid>, on: Date) -> (Option<Uuid>, Option<Uuid>) {
        let [was, now] = &self.read;
        (self.pays(was, holders, on), self.pays(now, holders, on))
    }
    /// New sales, then the holders of each price of the chain, or of the default chain for a value,
    /// that stands in both states.
    fn payers(&self) -> Vec<Option<Uuid>> {
        let approved = |prices: &[Price], id: Uuid| {
            prices
                .iter()
                .any(|p| p.id == id && p.state == PriceState::Approved)
        };
        let held = self.was.iter().filter(|p| {
            (p.dim_value.as_deref() == self.dim || p.dim_value.is_none())
                && approved(self.was, p.id)
                && approved(self.now, p.id)
        });
        std::iter::once(None)
            .chain(held.map(|p| Some(p.id)))
            .collect()
    }
    /// The days from `from` up to `to` on which what a subscription pays may change: `from`, and each
    /// start and end of a price of either state.
    fn days(&self, from: Date, to: Option<Date>) -> BTreeSet<Date> {
        let mut days: BTreeSet<Date> = self
            .was
            .iter()
            .chain(self.now)
            .flat_map(|p| [Some(p.effective_from), p.effective_to, p.temporary_until])
            .flatten()
            .collect();
        days.insert(from);
        days.retain(|day| *day >= from && to.is_none_or(|to| *day < to));
        days
    }
}
/// Each stop of `held` that a unit lifts (D-566, `PAIR_RETURN_STOPPED`), with the earliest payer and
/// day, the earliest first. On each day after `today` that a stop covers (from [`Stop::at`] up to
/// [`Stop::until`]), new sales and the holders of each price that stands `before` and `after` the
/// unit are asked what they pay. The unit lifts the stop when they pay a price that is not one of the
/// unit's `own` prices, where they paid nothing before it, or the stopped money where they paid
/// another price. A holder reads a stop through the own end of the return on its day, or of the
/// temporary price that ends there (D-420): holders are asked when the unit takes that return away or
/// cancels such a temporary price (`cancelled`). `lines` names what each stored return brings back.
#[must_use]
pub fn lifted(
    before: &[Price],
    after: &[Price],
    held: &[Stop],
    own: &BTreeSet<Uuid>,
    cancelled: &BTreeSet<Uuid>,
    lines: &BTreeMap<Uuid, Uuid>,
    today: Date,
) -> Vec<(Stop, Paid)> {
    let Some(first) = today.next_day() else {
        return Vec::new();
    };
    let mut lifted: Vec<(Stop, Paid)> = held
        .iter()
        .filter_map(|stop| {
            let here = |p: &Price| p.dim_value == stop.dim_value;
            let returned = |prices: &[Price]| {
                prices.iter().any(|p| {
                    p.return_of_price_id.is_some()
                        && p.state == PriceState::Approved
                        && here(p)
                        && p.effective_from == stop.from
                })
            };
            let ended = before.iter().any(|t| {
                here(t) && t.temporary_until == Some(stop.from) && cancelled.contains(&t.id)
            });
            let read = ended || returned(before) && !returned(after);
            let compared = Compared::new(before, after, stop.dim_value.as_deref(), lines);
            let mut payers = compared.payers();
            payers.retain(|holders| holders.is_none() || read);
            let days = compared.days(stop.at.max(first), stop.until);
            days.into_iter().find_map(|day| {
                payers.iter().find_map(|holders| {
                    let (was, now) = compared.both(*holders, day);
                    let now = now?;
                    let lifts = Some(now) != was
                        && !own.contains(&now)
                        && (was.is_none() || now == stop.restores);
                    lifts.then(|| {
                        let paid = Paid {
                            holders: *holders,
                            day,
                            was,
                            now: Some(now),
                        };
                        (stop.clone(), paid)
                    })
                })
            })
        })
        .collect();
    lifted.sort_by_key(|(stop, paid)| (paid.day, stop.from, stop.dim_value.clone()));
    lifted
}
/// The first day after `today` on which `candidate`, a way out of `PAIR_RETURN_STOPPED`, leaves
/// subscriptions of chain `dim` paying what they paid neither `before` the unit nor with the unit
/// alone (`plain`) (D-566). On the days of the lifted `stops` of that chain it keeps what they paid
/// before the unit; there, only a price of the unit's own (`own`) may come instead, as with the unit
/// alone.
#[must_use]
pub fn departs(
    (before, plain, candidate): (&[Price], &[Price], &[Price]),
    dim: Option<&str>,
    stops: &[Stop],
    own: &BTreeSet<Uuid>,
    lines: &BTreeMap<Uuid, Uuid>,
    today: Date,
) -> Option<Paid> {
    let compared = Compared::new(before, candidate, dim, lines);
    let alone = Compared::new(plain, candidate, dim, lines);
    let first = today.next_day()?;
    let stops: Vec<&Stop> = stops
        .iter()
        .filter(|stop| stop.dim_value.as_deref() == dim)
        .collect();
    let covered = |day: Date| {
        stops
            .iter()
            .any(|stop| stop.at <= day && stop.until.is_none_or(|until| day < until))
    };
    let bounds = stops
        .iter()
        .flat_map(|stop| [Some(stop.at), stop.until])
        .flatten()
        .filter(|day| *day >= first);
    let days: BTreeSet<Date> = compared
        .days(first, None)
        .into_iter()
        .chain(alone.days(first, None))
        .chain(bounds)
        .collect();
    let payers = compared.payers();
    days.into_iter().find_map(|day| {
        payers.iter().find_map(|holders| {
            let (was, now) = compared.both(*holders, day);
            let as_alone = now == alone.both(*holders, day).0;
            let kept = now == was
                || as_alone && (!covered(day) || now.is_some_and(|now| own.contains(&now)));
            (!kept).then_some(Paid {
                holders: *holders,
                day,
                was,
                now,
            })
        })
    })
}
/// `chain` without the prices that `cancels` names and the returns that go with them (D-566): the
/// chain an `end` of the same unit is judged against (D-521), so a price may end after a start that
/// the unit cancels. `keep`, the price that the `end` names, stays, also when it would go, and has the
/// window that the settlement gives it before the next start cuts it: its recorded end
/// ([`Records::window_end`]), or none. One that is over by `today` stays as it is stored. `records` are
/// those of the unit's cancels, without its ends.
#[must_use]
pub fn without_removed(
    chain: &[Price],
    cancels: &[(Uuid, Uuid)],
    keep: Uuid,
    records: &Records,
    today: Date,
) -> Vec<Price> {
    let gone = gone_with(chain, Vec::new(), cancels);
    let mut left: Vec<Price> = chain
        .iter()
        .filter(|p| p.id == keep || !removed(&gone, p.id))
        .cloned()
        .collect();
    if let Some(at) = left.iter().position(|p| p.id == keep) {
        let end = records.window_end(&left[at], &left);
        if reads(&left[at], end, today) {
            left[at].effective_to = end;
            left[at].closed_explicitly = end.is_some();
        }
    }
    left
}
/// The temporary price that keeps `price` from being cancelled alone (D-566): `price` is a pair's
/// return, an approved temporary price of its chain ends on its start, and no operator ended that one
/// (it is not in `ended`, the prices that an `end` names, D-521). A temporary price an operator ended
/// keeps that end without the return, so its return is cancelled as any scheduled price, and the
/// cancel records that nothing comes back on that day. The latest of them when two end together.
/// `chain` is without the prices cancelled together with `price`.
#[must_use]
pub fn held_by_temporary<'a>(
    price: &Price,
    chain: &'a [Price],
    ended: &BTreeSet<Uuid>,
) -> Option<&'a Price> {
    price.return_of_price_id?;
    chain
        .iter()
        .filter(|t| {
            t.state == PriceState::Approved
                && same_chain(t, price)
                && t.temporary_until == Some(price.effective_from)
                && !ended.contains(&t.id)
        })
        .max_by_key(|t| (t.effective_from, t.version_no))
}
/// Whether two prices are of one chain: one entry, one dimension value.
fn same_chain(a: &Price, b: &Price) -> bool {
    a.price_book_entry_id == b.price_book_entry_id && a.dim_value == b.dim_value
}
fn removed(gone: &[(Price, Uuid)], id: Uuid) -> bool {
    gone.iter().any(|(g, _)| g.id == id)
}
/// The item that removed the price of `of`'s chain that started on `day`.
fn starter(gone: &[(Price, Uuid)], of: &Price, day: Date) -> Option<Uuid> {
    gone.iter()
        .find(|(g, _)| same_chain(g, of) && g.effective_from == day)
        .map(|(_, by)| *by)
}
/// `displaced`, the prices `cancels` names, and the returns that go with them, each with the item
/// that removes it: the return on the end of a cancelled temporary price goes unless another
/// temporary price that stays ends on that day too, also one that an operator ended, because the day
/// after it still needs the price.
fn gone_with(
    chain: &[Price],
    displaced: Vec<(Price, Uuid)>,
    cancels: &[(Uuid, Uuid)],
) -> Vec<(Price, Uuid)> {
    let mut gone = displaced;
    for (target, by) in cancels {
        if let Some(p) = chain.iter().find(|p| p.id == *target) {
            gone.push((p.clone(), *by));
        }
    }
    let taken: Vec<(Price, Uuid)> = chain
        .iter()
        .filter(|r| r.return_of_price_id.is_some() && !removed(&gone, r.id))
        .filter(|r| {
            !chain
                .iter()
                .any(|t| ends_there(t, r) && !removed(&gone, t.id))
        })
        .filter_map(|r| {
            let (_, by) = gone.iter().find(|(t, _)| ends_there(t, r))?;
            Some((r.clone(), *by))
        })
        .collect();
    gone.extend(taken);
    gone
}
/// Whether return `r` of `chain` lost what it stands on: a price of its line ([`Records::line`])
/// goes, its own temporary price goes while another one ends there too, a stop of its money holds on
/// its start, because the later temporary price that kept the stop away goes, or the temporary price
/// whose money it sells is over by its start (a pair drafted on rows that were written before D-566 without that
/// end, D-566).
fn loosened(records: &Records, gone: &[(Price, Uuid)], chain: &[Price], r: &Price) -> bool {
    let origin = records.origin(r);
    let over = chain
        .iter()
        .find(|t| t.id == origin)
        .and_then(|t| t.temporary_until)
        .is_some_and(|until| until <= r.effective_from);
    r.return_of_price_id.is_some()
        && (over
            || taker(records, gone, r).is_some()
            || records
                .stops_of(r, Some(r.effective_from))
                .any(|stop| stop.at <= r.effective_from))
}
/// The item that removes a price of the line of `r`, or its own temporary price. An operator's cancel
/// of a return that is a stop is not one: a stop ends only what D-566 lists, so a later return that
/// copied the stopped return stays as it is.
fn taker(records: &Records, gone: &[(Price, Uuid)], r: &Price) -> Option<Uuid> {
    let line: BTreeSet<Uuid> = records.line(r).skip(1).collect();
    let stopped = |id: Uuid| records.stops.iter().any(|s| s.back == id && !s.ended);
    gone.iter()
        .filter(|(g, _)| !stopped(g.id))
        .find(|(g, _)| line.contains(&g.id) || r.paired_price_id == Some(g.id))
        .map(|(_, by)| *by)
}
/// Whether temporary price `t` ends on the start of `r`, a price of its chain.
fn ends_there(t: &Price, r: &Price) -> bool {
    same_chain(t, r) && t.temporary_until == Some(r.effective_from)
}
/// The temporary price of `chain` that keeps return `r` as it is, with the records that then hold when
/// they change ([`Records::handed`]): one that ends on its start, for which the same return would be
/// built ([`same_return`]). Its own one while that stands: a return that moved off a price that stands
/// would take away the end that this price gives a stop ([`Stop::until`]). Else the one that started
/// first. Of temporary prices that end together the first to start was the first to be published,
/// because a later one starts inside it (D-406), so it stood at each stop at which a later one stood.
fn keeper(records: &Records, chain: &[Price], r: &Price) -> Option<(Uuid, Option<Records>)> {
    let mut ending: Vec<&Price> = chain
        .iter()
        .filter(|t| t.temporary_until.is_some() && ends_there(t, r))
        .collect();
    ending.sort_by_key(|t| {
        (
            r.paired_price_id != Some(t.id),
            t.effective_from,
            t.version_no,
        )
    });
    ending.into_iter().find_map(|t| {
        let handed = records.handed(r.id, t.id, r.effective_from);
        let then = handed.as_ref().unwrap_or(records);
        let back = owed(chain, then, t, r.effective_from)?;
        same_return(then, r, t, back).then_some((t.id, handed))
    })
}
/// Whether standing return `r` is the one that would be built for `promo` to `back`: the money of the
/// same price, for the same subscriptions. Their ends are the same then, because the records give a
/// return its end by that price. The scale of its currency spec does not count: it says when the row
/// was written, so a later return stays after the currency's scale changed.
fn same_return(records: &Records, r: &Price, promo: &Price, back: &Price) -> bool {
    records.origin(r) == back.id
        && (&r.price, r.min_fee) == (&back.price, back.min_fee)
        && r.currency.code() == back.currency.code()
        && r.eligibility == promo.eligibility
}
/// The currency spec of the return of `promo` that brings `back` back: that of `promo`, as the create
/// gives the return of a pair ([`price::return_to`]). A minimum fee that is off its increment keeps the
/// spec it was approved with: the create refuses such a pair, and a stored fee off its own scale is a
/// corrupt row.
fn built_spec<'a>(back: &'a Price, promo: &'a Price) -> &'a bss_money::CurrencySpec {
    let off = |fee| bss_pricing_sdk::numeric::validate_minimum_fee(fee, &promo.currency).is_err();
    if back.min_fee.is_some_and(off) {
        &back.currency
    } else {
        &promo.currency
    }
}
/// The temporary prices of the `touched` chains that end after `today`, each with that day, the
/// earliest first. Of two that end together the one that started later comes first: it gets the
/// return.
fn ending(prices: &[Price], touched: &BTreeSet<Option<String>>, today: Date) -> Vec<(Price, Date)> {
    let mut ending: Vec<(Price, Date)> = prices
        .iter()
        .filter(|t| touched.contains(&t.dim_value))
        .filter_map(|t| Some((t.clone(), t.temporary_until.filter(|on| *on > today)?)))
        .collect();
    ending.sort_by_key(|(t, on)| (*on, std::cmp::Reverse((t.effective_from, t.version_no))));
    ending
}
/// The price that the chain of `promo` sells on `on` without the temporary prices that are over by
/// then: the latest that started before, an ordinary price or a temporary one that runs on, unless
/// its recorded end is by then ([`Records::end_of`]). `None`: the chain owes nothing that day.
fn owed<'a>(prices: &'a [Price], records: &Records, promo: &Price, on: Date) -> Option<&'a Price> {
    prices
        .iter()
        .filter(|p| same_chain(p, promo) && p.effective_from < on)
        .filter(|p| p.return_of_price_id.is_none())
        .filter(|p| p.temporary_until.is_none_or(|until| until > on))
        .max_by_key(|p| (p.effective_from, p.version_no))
        .filter(|p| {
            records
                .end_of(p, prices, Some(on))
                .is_none_or(|end| end > on)
        })
}
/// Whether the links that `returned` would make on its chain are ones `fits` allows: from the price in
/// force on the day before it, and to the next start, unless its recorded end comes first.
fn links_fit(
    after: &[Price],
    records: &Records,
    returned: &Price,
    fits: &impl Fn(&Price, &Price) -> bool,
) -> bool {
    let before = price::in_force_before(after, returned).is_none_or(|p| fits(p, returned));
    let end = records.window_end(returned, after);
    let next = after
        .iter()
        .filter(|p| same_chain(p, returned) && p.effective_from > returned.effective_from)
        .min_by_key(|p| (p.effective_from, p.version_no))
        .filter(|next| end.is_none_or(|end| next.effective_from <= end));
    before && next.is_none_or(|next| fits(returned, next))
}
/// Whether a price whose recorded end is `end` takes it: not when its window is over by `today`, nor
/// when it would be over by then. Such a window stays as it is stored: no day that is over changes.
fn reads(p: &Price, end: Option<Date>, today: Date) -> bool {
    let over = |end: Option<Date>| end.is_some_and(|end| end <= today);
    !over(p.effective_to) && !over(end)
}
/// Give every price of the `touched` chains its window: until its recorded end, or the next start
/// when that is earlier, unless that window is over ([`reads`]). A temporary price that the next start
/// ends has no explicit end of its own, unless an operator gave it one.
fn set_windows(
    prices: &mut [Price],
    records: &Records,
    touched: &BTreeSet<Option<String>>,
    today: Date,
) {
    let ends: Vec<Option<Date>> = prices
        .iter()
        .map(|p| records.window_end(p, prices))
        .collect();
    let mut read = BTreeSet::new();
    for (p, end) in prices.iter_mut().zip(ends) {
        if touched.contains(&p.dim_value) && reads(p, end, today) {
            p.effective_to = end;
            p.closed_explicitly = end.is_some();
            read.insert(p.id);
        }
    }
    price::normalize_windows(prices);
    let starts: Vec<Price> = prices.to_vec();
    for t in prices.iter_mut().filter(|t| {
        t.temporary_until.is_some() && read.contains(&t.id) && !records.ends.contains_key(&t.id)
    }) {
        let next = |p: &Price| same_chain(p, t) && Some(p.effective_from) == t.effective_to;
        if starts.iter().any(next) {
            t.closed_explicitly = false;
        }
    }
}

#[cfg(test)]
#[path = "price_settle_tests.rs"]
mod tests;
