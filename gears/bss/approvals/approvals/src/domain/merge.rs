//! K-way merge of source pages in the asked sort ([`SortKey::cmp_in`]). No I/O.
//!
//! Every source is asked on every page, after its own key. A key becomes the last unit taken
//! from that source, or stays when none of its units were taken. There is no exhausted state.
//! `has_more` is set when any source had more, or returned a unit this page did not take.

use std::collections::BTreeMap;

use bss_approvals_sdk::{InboxUnit, Order, SortField, SortKey};

/// One source's answer for the page being merged. The merge takes the units it selects.
#[toolkit_macros::domain_model]
pub struct SourceAnswer {
    /// The configured source name.
    pub source: String,
    /// Units the source returned, already past its key.
    pub units: Vec<InboxUnit>,
    /// The source has a further unit after `units`.
    pub has_more: bool,
}

/// The merged page and the key each source carries into the next page.
#[toolkit_macros::domain_model]
pub struct MergedPage {
    /// The first `limit` units in the asked order.
    pub units: Vec<InboxUnit>,
    /// Each asked source's next key: the last unit taken from it, or the key it arrived with.
    pub keys: BTreeMap<String, Option<SortKey>>,
    /// Another page exists: some source had more, or returned a unit that was not taken.
    pub has_more: bool,
}

/// Merges one round of source answers, in `sort` and `order`.
///
/// `incoming` holds the key each source was asked after. A source with no entry starts from
/// `None`. Sources that are not in `pages` are ignored. Each source's units already come in
/// `sort` and `order`; the merge only interleaves them.
#[must_use]
pub fn merge(
    sort: SortField,
    order: Order,
    limit: u32,
    incoming: &BTreeMap<String, Option<SortKey>>,
    mut pages: Vec<SourceAnswer>,
) -> MergedPage {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut taken: Vec<Option<SortKey>> = vec![None; pages.len()];
    let mut units = Vec::new();

    while units.len() < limit {
        let Some((pick, unit)) = take_next(sort, order, &mut pages) else {
            break;
        };
        taken[pick] = Some(SortKey::of(&unit));
        units.push(unit);
    }

    let mut keys = BTreeMap::new();
    let mut has_more = false;
    for (slot, page) in pages.iter().enumerate() {
        let previous = incoming.get(&page.source).copied().flatten();
        let next_key = taken[slot].or(previous);
        keys.insert(page.source.clone(), next_key);
        if page.has_more || !page.units.is_empty() {
            has_more = true;
        }
    }

    MergedPage {
        units,
        keys,
        has_more,
    }
}

/// Moves out the unit that sorts first. The check and the take are the same `drain`, so a later
/// edit cannot index a unit this function did not just see.
fn take_next(
    sort: SortField,
    order: Order,
    pages: &mut [SourceAnswer],
) -> Option<(usize, InboxUnit)> {
    let pick = next_slot(sort, order, pages)?;
    let unit = pages[pick].units.drain(..1).next()?;
    Some((pick, unit))
}

/// The source whose next unit sorts first, if any source still has one.
fn next_slot(sort: SortField, order: Order, pages: &[SourceAnswer]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (slot, page) in pages.iter().enumerate() {
        let Some(unit) = page.units.first() else {
            continue;
        };
        let replace = match best {
            None => true,
            Some(current) => {
                let Some(current_unit) = pages[current].units.first() else {
                    continue;
                };
                comes_first(unit, current_unit, sort, order)
            }
        };
        if replace {
            best = Some(slot);
        }
    }
    best
}

/// Whether `left` sorts before `right` in `sort` and `order`. Equal keys keep the earlier source.
fn comes_first(left: &InboxUnit, right: &InboxUnit, sort: SortField, order: Order) -> bool {
    SortKey::of(left).cmp_in(&SortKey::of(right), sort, order) == std::cmp::Ordering::Less
}

/// Whether a source's page keeps the contract of [`bss_approvals_sdk::SourcePage::units`]: every
/// unit strictly after `after` and each strictly after the one before it, in `sort` and `order`
/// ([`SortKey::cmp_in`]). The merge only interleaves pages, so a page out of order would make it
/// skip or repeat units; the inbox treats such a page as a fault of its source.
#[must_use]
pub fn in_order(
    sort: SortField,
    order: Order,
    after: Option<SortKey>,
    units: &[InboxUnit],
) -> bool {
    let mut last = after;
    units.iter().all(|unit| {
        let key = SortKey::of(unit);
        let ahead =
            last.is_none_or(|last| last.cmp_in(&key, sort, order) == std::cmp::Ordering::Less);
        last = Some(key);
        ahead
    })
}
