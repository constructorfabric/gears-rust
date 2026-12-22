//! The `prices` approval subject (spec §6): draft prices of one book, optionally moved to a
//! common effective date, approved together inside the caller's transaction.
//!
//! No price is locked by the database: ownership is the conditional `pending_unit_id` write,
//! and `apply` re-reads every touched chain in the door's serializable transaction.
//!
//! @cpt-dod:cpt-cf-bss-pricing-dod-chain-windows:p1
//! @cpt-dod:cpt-cf-bss-pricing-dod-pair-guard:p1
//! @cpt-dod:cpt-cf-bss-pricing-dod-prices-unit:p1
//! @cpt-dod:cpt-cf-bss-pricing-dod-sod-excludes-authors:p1
use crate::{
    domain::{
        RuleError,
        currency::CurrencyScales,
        price::{
            self, ChangeKind, Eligibility, EntryPrices, Price, PriceState, RETURN_OF, SkuMetering,
        },
        price_book_entry::{ChargeKind, Model},
        price_settle::{self, Paid, Records, Removal, Settled, Stop},
    },
    infra::{
        plan_revisions::{self, SUBSCRIPTIONS_UNAVAILABLE},
        reference_work,
        storage::{
            RepoError,
            entity::{self, price_book_entry},
            repo::{
                acceptance_repo, book_repo, dimension_repo, plan_item_repo, plan_repo,
                plan_revision_repo, price_book_entry_repo, price_repo,
            },
        },
    },
};
use bss_approval::{ApprovalError, ApprovalSubject, ItemRef, Unit};

use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};
use time::{Date, OffsetDateTime};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::{
    DbTx,
    secure::{AccessScope, DBRunner},
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// The approval kind of a batch of book prices.
pub const KIND_PRICES: &str = "prices";
/// A `prices` unit references its book.
pub const REF_TYPE: &str = "price_book";
/// Every item of a `prices` unit is one price.
pub const ITEM_TYPE: &str = "price";

/// What the pure rules need to judge a price of one entry.
pub struct PriceBookEntryContext {
    pub kind: ChargeKind,
    /// The entry's model (D-427): every price of the entry is decoded and judged in it.
    pub model: Model,
    pub values: Option<Vec<String>>,
    /// The book's currency: every price of the entry carries it, and a new or edited draft takes
    /// its current scale ([`Self::current`]).
    pub currency: String,
    pub prices: Vec<entity::price::Model>,
    pub policy: Option<crate::infra::usage_policy_wire::UsageRatingPolicy>,
}
impl PriceBookEntryContext {
    /// Read the book currency, the declared dimension values and every price of the entry.
    /// # Errors
    /// Returns storage failures or a corrupt stored vocabulary.
    pub async fn load(
        tx: &impl DBRunner,
        tenant: Uuid,
        entry: &price_book_entry::Model,
    ) -> Result<Self, RepoError> {
        let children = AccessScope::for_tenant(tenant);
        let kind = entry
            .charge_kind
            .parse()
            .map_err(|_| RepoError::CorruptRow(format!("entry {} charge_kind", entry.id)))?;
        let book = book_repo::find(tx, &children, tenant, entry.book_id)
            .await?
            .ok_or_else(|| RepoError::CorruptRow(format!("entry {} has no book", entry.id)))?;
        let values = match &entry.dimension_key {
            Some(key) => dimension_repo::find(tx, &children, tenant, key)
                .await?
                .map(|d| {
                    serde_json::from_value::<Vec<String>>(d.values)
                        .map_err(|_| RepoError::CorruptRow(format!("dimension {key} values")))
                })
                .transpose()?,
            None => None,
        };
        let prices = price_repo::for_entry(tx, &children, tenant, entry.id).await?;
        Ok(Self {
            kind,
            model: price_book_entry_repo::model_of(entry)?,
            values,
            currency: book.currency,
            prices,
            policy: crate::infra::storage::repo::usage_policy_repo::for_entries(
                tx,
                tenant,
                std::slice::from_ref(entry),
            )
            .await?
            .remove(&entry.id),
        })
    }
    /// Every price of the entry in the pure model. A `cancel` or `end` row is not a price, so it
    /// is not here (D-520, D-521); `prices` keeps every row.
    /// # Errors
    /// Returns a corrupt stored price.
    pub fn domain_prices(&self) -> Result<Vec<Price>, RepoError> {
        self.prices
            .iter()
            .filter(|m| price_repo::is_price(m))
            .map(|m| self.decode(m))
            .collect()
    }
    /// One stored price of the entry in the pure model, in the entry's model and with its stored
    /// currency spec, which must name the book's currency.
    /// # Errors
    /// A corrupt stored price, or one whose currency is not its book's.
    pub fn decode(&self, m: &entity::price::Model) -> Result<Price, RepoError> {
        price_repo::in_book(m, self.model, &self.currency)
    }
    /// The spec a new or edited draft of the entry takes: the book's currency at the scale
    /// `scales` gives it today; `None` when the table no longer knows the currency.
    #[must_use]
    pub fn current(&self, scales: &CurrencyScales) -> Option<bss_money::CurrencySpec> {
        scales.resolve(&self.currency)
    }
    /// The first pure refusal of a candidate against the entry's approved prices.
    #[must_use]
    pub fn first_refusal(
        &self,
        candidate: &Price,
        siblings: &[Price],
        today: Date,
    ) -> Option<RuleError> {
        price::validate(
            candidate,
            self.kind,
            self.values.as_deref(),
            siblings,
            today,
        )
        .first()
        .copied()
    }
}

/// What rejecting or withdrawing leaves on the unit's prices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// Withdraw: the prices are editable drafts again.
    Draft,
    /// Reject: the prices keep their review history and stay rejected.
    Rejected,
}

/// The subject of one `prices` unit of one book.
#[derive(Clone)]
pub struct PricesSubject {
    pub meter_observations: crate::infra::meter_semantics::Observations,
    /// The caller; dated SKU reads are made on its behalf.
    pub ctx: SecurityContext,
    pub hub: Arc<toolkit::ClientHub>,
    pub tenant_id: Uuid,
    pub book_id: Uuid,
    pub now: OffsetDateTime,
    /// The unit's shared start; the door copies it from the unit when voting.
    pub common_effective_date: Option<Date>,
    /// Partners that publish-changes pulled in; recorded in the snapshot.
    pub added_partner: Vec<Uuid>,
    pub release: Release,
    /// The currency table a draft's stored scale is checked against: a draft written under
    /// another scale is refused (`CURRENCY_SCALE_CHANGED`) until its author edits it, and a draft
    /// in a currency the table no longer lists is refused (`BOOK_CURRENCY_INVALID`).
    currency_scales: Arc<CurrencyScales>,
    /// A definite Products refusal met while judging, kept whole for the door: the approval
    /// error carries only static codes, and the caller must see Products' own status and code.
    refused: Arc<Mutex<Option<CanonicalError>>>,
    /// What `collect` gathers for the synchronous `snapshot` (D-408): the plans reading the
    /// unit's entries and each entry SKU's current descriptors, both outside `after`.
    review: Arc<Mutex<Review>>,
    /// The approved prices outside the unit whose window or state the last `apply` changed: the
    /// predecessors it re-closed or re-opened, the prices it cancelled or ended, the returns that
    /// went with its prices, the returns it made and the prices whose cut explicit end came back.
    /// The event lists them with the unit's prices (D-520, D-521, D-566).
    moved: Arc<Mutex<BTreeSet<Uuid>>>,
}

/// The reviewer's information about a unit that is never fingerprinted content.
#[derive(Default)]
struct Review {
    plans: Vec<Value>,
    /// The entry SKUs' descriptors, or `"unavailable"` when Products did not answer the read.
    descriptors: Value,
}

/// One entry's part of a unit, judged against the entry's current approved prices.
struct Judged {
    /// Every row of the entry, as stored.
    stored: Vec<entity::price::Model>,
    /// The unit's prices as they will be approved: shifted, not yet normalised. One in `gone` is
    /// among them and is not approved.
    proposed: Vec<Price>,
    /// Every approved price of the entry once the unit applies, normalised per chain: a price the
    /// unit removes is gone, and a return it builds is there.
    chain: Vec<Price>,
    /// Every price the unit removes (D-520, D-566): the prices its changes cancel, the returns whose
    /// place its prices take and the returns that go with them. The apply cancels an approved one,
    /// and moves one of the unit's own from pending to `cancelled`.
    gone: BTreeSet<Uuid>,
    /// The returns the unit builds on the end of a temporary price that lost it (D-566), each with
    /// the author of the item that took the old end. They are in `chain` too, normalised.
    returns: Vec<(Uuid, Uuid)>,
    /// The unit's `cancel` and `end` rows (D-520, D-521).
    changes: Vec<Change>,
    /// The chains the unit touches: its prices' and the changed prices' dimension values.
    touched: BTreeSet<Option<String>>,
}

/// A `cancel` or `end` row as its guards read it (D-520, D-521). A price (`set`) is not a change,
/// and only an end carries a new end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Cancel the approved price `target`. `id` is the change row; nil at the door that has not
    /// written it yet.
    Cancel { id: Uuid, target: Uuid },
    /// End the approved price `target` at `end`, exclusive. `id` as for a cancel.
    End { id: Uuid, target: Uuid, end: Date },
}
impl Change {
    /// The change row; nil at the door that has not written it yet.
    #[must_use]
    pub const fn id(&self) -> Uuid {
        match *self {
            Self::Cancel { id, .. } | Self::End { id, .. } => id,
        }
    }
    /// The approved price the change names.
    #[must_use]
    pub const fn target(&self) -> Uuid {
        match *self {
            Self::Cancel { target, .. } | Self::End { target, .. } => target,
        }
    }
    /// The stored `change_kind` of the row.
    #[must_use]
    pub const fn kind(&self) -> ChangeKind {
        match self {
            Self::Cancel { .. } => ChangeKind::Cancel,
            Self::End { .. } => ChangeKind::End,
        }
    }
    /// An end's new end; `None` for a cancel.
    #[must_use]
    pub const fn end(&self) -> Option<Date> {
        match *self {
            Self::Cancel { .. } => None,
            Self::End { end, .. } => Some(end),
        }
    }
    /// The change a stored row asks for; `None` for a price (`set`).
    /// # Errors
    /// A corrupt row: an unknown kind, a change that names no price, or an end with no new end.
    pub fn of(m: &entity::price::Model) -> Result<Option<Self>, RepoError> {
        let kind: ChangeKind = m
            .change_kind
            .parse()
            .map_err(|_| RepoError::CorruptRow(format!("price {} change_kind", m.id)))?;
        let target = || {
            m.target_price_id
                .ok_or_else(|| RepoError::CorruptRow(format!("change {} names no price", m.id)))
        };
        match kind {
            ChangeKind::Set => Ok(None),
            ChangeKind::Cancel => Ok(Some(Self::Cancel {
                id: m.id,
                target: target()?,
            })),
            ChangeKind::End => Ok(Some(Self::End {
                id: m.id,
                target: target()?,
                end: m
                    .effective_to
                    .ok_or_else(|| RepoError::CorruptRow(format!("end {} has no new end", m.id)))?,
            })),
        }
    }
}
/// Where a change's guards run (D-520): at its door or at submit, or at the unit's apply, where a
/// cancel's price that started since is the race's own code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Judge,
    Apply,
}

fn invalid(code: &'static str, detail: impl Into<String>) -> ApprovalError {
    ApprovalError::InvalidSubmit {
        code,
        field: price::field_of(code).into(),
        detail: detail.into(),
        explains: false,
    }
}
/// A failed dated SKU read: what cannot be answered now, or what Products refuses.
fn registry_refusal(error: &CanonicalError) -> ApprovalError {
    if reference_work::definite_refusal(error) {
        invalid("REGISTRY_REFUSED", "Products refused the dated SKU read")
    } else {
        invalid("REGISTRY_UNAVAILABLE", "Products reference registry")
    }
}
/// Reads the metering of a usage entry's SKU on a date.
type Metering<'a> = dyn Fn(Date) -> Result<SkuMetering, ApprovalError> + 'a;
/// A refusal whose detail tells the caller why and what to do (D-566): the door shows it.
fn told(code: &'static str, detail: impl Into<String>) -> ApprovalError {
    ApprovalError::InvalidSubmit {
        code,
        field: price::field_of(code).into(),
        detail: detail.into(),
        explains: true,
    }
}
fn rule(error: RuleError, id: Uuid) -> ApprovalError {
    invalid(error.code, format!("price {id}"))
}
/// Keep contention typed for the transaction's retry; a unique arbiter refuses the apply.
fn storage(error: RepoError) -> ApprovalError {
    match error {
        RepoError::Driver { source, .. } => ApprovalError::Db(source),
        RepoError::Conflict { code } => ApprovalError::ApplyRefused {
            code,
            detail: code.into(),
        },
        other => ApprovalError::Store(other.to_string()),
    }
}
/// A concurrent write to a price an apply re-closes, cancels or ends, or one that took the number
/// of a return it makes, is contention (409 `UNIT_CONTENDED`): the unit applies nothing, and the
/// next vote judges it again.
fn contended(error: RepoError) -> ApprovalError {
    match error {
        RepoError::Conflict { .. } => ApprovalError::Contended,
        other => storage(other),
    }
}
/// A submit-time refusal met again at apply is an environment change.
fn applied(error: ApprovalError) -> ApprovalError {
    match error {
        ApprovalError::InvalidSubmit { code, detail, .. } => {
            ApprovalError::ApplyRefused { code, detail }
        }
        other => other,
    }
}
fn date(d: Date) -> String {
    d.to_string()
}
/// Proposed business content only: never state, lock, version or recomputed columns. The model
/// is the entry's, not the price's content (D-427). The money carries its currency spec (D-539),
/// as a price read does (D-531): a review renders it from the unit alone.
fn after(r: &Price, note: Option<&str>) -> Value {
    json!({
        "price_book_entry_id": r.price_book_entry_id,
        "version_no": r.version_no,
        "dim_value": r.dim_value,
        "currency": r.currency.code(),
        "currency_scale": r.currency.scale(),
        "price": r.price,
        "min_fee": r.min_fee.map(bss_money::canonical_decimal),
        "eligibility": r.eligibility.as_str(),
        "effective_from": date(r.effective_from),
        "effective_to": r.effective_to.map(date),
        "temporary_until": r.temporary_until.map(date),
        "closed_explicitly": r.closed_explicitly,
        "paired_price_id": r.paired_price_id,
        "return_of_price_id": r.return_of_price_id,
        "note": note,
    })
}
/// What a unit does to one entry beyond its items (D-566), added to the content of `item`, the item
/// that does it: the returns it removes besides the price a cancel names (`displaces_price_ids`, by
/// start and number), what each temporary price whose end it took gets instead (`restores`: the
/// return to a price and its money, or no price), and the prices whose cut explicit end it gives
/// back (`ends_restored`). Each key is written only when there is something to say, so every other
/// item keeps the content its stored unit fingerprinted. It is approved content: a change of the
/// money that comes back refreshes the unit (`UNIT_STALE`).
fn effects(content: &mut Value, item: Uuid, named: Option<Uuid>, settled: &Settled) {
    let gone: Vec<Uuid> = settled
        .gone
        .iter()
        .filter(|(g, by)| *by == item && Some(g.id) != named)
        .map(|(g, _)| g.id)
        .collect();
    if !gone.is_empty() {
        content["displaces_price_ids"] = json!(gone);
    }
    let ends: Vec<Value> = settled
        .ends
        .iter()
        .filter(|e| e.by == item)
        .map(|e| {
            let built = e
                .returned
                .and_then(|(id, _)| settled.chain.iter().find(|r| r.id == id));
            json!({
                "temporary_price_id": e.temporary,
                "effective_from": date(e.on),
                "price_id": built.and_then(|r| r.return_of_price_id),
                "price": built.map(|r| &r.price),
                "min_fee": built.and_then(|r| r.min_fee).map(bss_money::canonical_decimal),
                "currency": built.map(|r| r.currency.code()),
                "currency_scale": built.map(|r| r.currency.scale()),
                "effective_to": e.returned.and_then(|(_, end)| end).map(date),
            })
        })
        .collect();
    if !ends.is_empty() {
        content["restores"] = json!(ends);
    }
    let back: Vec<Value> = settled
        .restored
        .iter()
        .filter(|(_, _, by)| *by == item)
        .map(|(id, end, _)| json!({"price_id": id, "effective_to": date(*end)}))
        .collect();
    if !back.is_empty() {
        content["ends_restored"] = json!(back);
    }
}
/// A `cancel` or `end` row's proposed content (D-520, D-521): what it asks of which price.
fn change_after(m: &entity::price::Model, change: &Change) -> Value {
    json!({
        "price_book_entry_id": m.price_book_entry_id,
        "currency": m.currency,
        "currency_scale": m.currency_scale,
        "change_kind": change.kind().as_str(),
        "target_price_id": change.target(),
        "dim_value": m.dim_value,
        "effective_to": change.end().map(date),
        "note": m.note,
    })
}
/// A price as the reviewer reads it beside the unit's: `built` are the returns the unit makes,
/// which have no id until the apply writes them.
fn before_of(r: &Price, built: &BTreeSet<Uuid>) -> Value {
    let mut shown = before(r);
    if built.contains(&r.id) {
        shown["price_id"] = Value::Null;
    }
    shown
}
fn before(r: &Price) -> Value {
    json!({
        "price_id": r.id,
        "version_no": r.version_no,
        "currency": r.currency.code(),
        "currency_scale": r.currency.scale(),
        "price": r.price,
        "min_fee": r.min_fee.map(bss_money::canonical_decimal),
        "eligibility": r.eligibility.as_str(),
        "effective_from": date(r.effective_from),
        "effective_to": r.effective_to.map(date),
    })
}
/// The entries a unit's prices belong to, from their proposed content.
fn entries_of(items: &[ItemRef]) -> BTreeSet<Uuid> {
    items
        .iter()
        .filter_map(|i| i.after["price_book_entry_id"].as_str())
        .filter_map(|id| id.parse().ok())
        .collect()
}
/// The impact object every read shows (D-392): the queue card and list, the publish-changes
/// listing and the stored snapshot. Plans are the revisions whose items name one of the entries
/// (`plans_reading`); subscriptions wait for the Subscriptions integration.
#[must_use]
pub fn impact_of(prices: usize, entries: usize, plans: &[Value]) -> Value {
    json!({
        "prices": prices,
        "entries": entries,
        "plans": plans,
        "subscriptions": SUBSCRIPTIONS_UNAVAILABLE,
    })
}
/// Every plan revision, in any state, whose items name one of the entries, as
/// `{ plan_id, code, revision_id, rev_no, state }`, by plan code and revision number (D-408). The
/// state is the one the revision reads on `today` among its plan's revisions (D-447): a live read
/// shows a due switch before it is persisted, and a snapshot records the state of its day, which
/// then stays its history.
/// Four statements whatever the number of revisions: the items, the revisions, their plans'
/// revisions and the plans (PS-14).
/// # Errors
/// Storage failures; a revision or plan an item points at that is gone is a corrupt row.
pub async fn plans_reading(
    tx: &impl DBRunner,
    tenant: Uuid,
    entries: &BTreeSet<Uuid>,
    today: Date,
) -> Result<Vec<Value>, RepoError> {
    Ok(PlansReading::load(tx, tenant, entries, today)
        .await?
        .rows(entries))
}
/// The plan revisions that read a set of entries, loaded once for many readers (the unit list's
/// page, D-458): which revisions name each entry, and each revision's row as [`plans_reading`]
/// answers it.
pub struct PlansReading {
    by_entry: BTreeMap<Uuid, BTreeSet<Uuid>>,
    rows: BTreeMap<Uuid, PlanRow>,
}
/// One revision's row, in its sort order: plan code, revision number, plan, revision, state.
type PlanRow = (String, i32, Uuid, Uuid, String);
impl PlansReading {
    /// The revisions naming any of `entries`, in [`plans_reading`]'s four statements.
    /// # Errors
    /// Storage failures; a revision or plan an item points at that is gone is a corrupt row.
    pub async fn load(
        tx: &impl DBRunner,
        tenant: Uuid,
        entries: &BTreeSet<Uuid>,
        today: Date,
    ) -> Result<Self, RepoError> {
        let scope = AccessScope::for_tenant(tenant);
        let ids: Vec<Uuid> = entries.iter().copied().collect();
        let mut by_entry: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
        for item in plan_item_repo::naming_entries(tx, &scope, tenant, &ids).await? {
            if let Some(entry) = item.price_book_entry_id {
                by_entry.entry(entry).or_default().insert(item.revision_id);
            }
        }
        let revisions: Vec<Uuid> = by_entry
            .values()
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let found = plan_revision_repo::find_many(tx, &scope, tenant, &revisions).await?;
        let held: BTreeSet<Uuid> = found.iter().map(|r| r.id).collect();
        if let Some(lost) = revisions.iter().find(|id| !held.contains(id)) {
            return Err(RepoError::CorruptRow(format!(
                "plan item names lost revision {lost}"
            )));
        }
        let plans: Vec<Uuid> = found
            .iter()
            .map(|r| r.plan_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let siblings = plan_revision_repo::for_plans(tx, &scope, tenant, &plans).await?;
        let effective: BTreeMap<Uuid, &'static str> =
            super::plan_revisions::effective_revisions(&siblings, today)?
                .into_iter()
                .map(|e| (e.id, e.state.as_str()))
                .collect();
        let by_id: BTreeMap<Uuid, crate::infra::storage::entity::plan::Model> =
            plan_repo::find_many(tx, &scope, tenant, &plans)
                .await?
                .into_iter()
                .map(|p| (p.id, p))
                .collect();
        let mut rows = BTreeMap::new();
        for r in found {
            let p = by_id
                .get(&r.plan_id)
                .ok_or_else(|| RepoError::CorruptRow(format!("revision {} has no plan", r.id)))?;
            let state = effective
                .get(&r.id)
                .map_or_else(|| r.state.clone(), |s| (*s).to_owned());
            rows.insert(r.id, (p.code.clone(), r.rev_no, p.id, r.id, state));
        }
        Ok(Self { by_entry, rows })
    }
    /// The rows of the revisions naming any of `entries`, each once, by plan code and revision
    /// number.
    #[must_use]
    pub fn rows(&self, entries: &BTreeSet<Uuid>) -> Vec<Value> {
        let revisions: BTreeSet<Uuid> = entries
            .iter()
            .filter_map(|e| self.by_entry.get(e))
            .flatten()
            .copied()
            .collect();
        let mut rows: Vec<_> = revisions
            .iter()
            .filter_map(|id| self.rows.get(id))
            .cloned()
            .collect();
        rows.sort();
        rows.into_iter()
            .map(|(code, rev_no, plan_id, revision_id, state)| {
                json!({
                    "plan_id": plan_id,
                    "code": code,
                    "revision_id": revision_id,
                    "rev_no": rev_no,
                    "state": state,
                })
            })
            .collect()
    }
}
/// The entries a `prices` unit's items name.
#[must_use]
pub fn entries_of_items(items: &[ItemRef]) -> BTreeSet<Uuid> {
    entries_of(items)
}
/// The live impact of a stored `prices` unit, recomputed on every read.
/// # Errors
/// Storage failures.
pub async fn live_impact(
    tx: &impl DBRunner,
    tenant: Uuid,
    items: &[ItemRef],
) -> Result<Value, RepoError> {
    let entries = entries_of(items);
    let today = OffsetDateTime::now_utc().date();
    let plans = plans_reading(tx, tenant, &entries, today).await?;
    Ok(impact_of(items.len(), entries.len(), &plans))
}
/// [`live_impact`] from a reading loaded for many units at once (D-458).
#[must_use]
pub fn impact_from(reading: &PlansReading, items: &[ItemRef]) -> Value {
    let entries = entries_of(items);
    impact_of(items.len(), entries.len(), &reading.rows(&entries))
}
fn by_entry(models: Vec<entity::price::Model>) -> BTreeMap<Uuid, Vec<entity::price::Model>> {
    let mut groups: BTreeMap<Uuid, Vec<entity::price::Model>> = BTreeMap::new();
    for m in models {
        groups.entry(m.price_book_entry_id).or_default().push(m);
    }
    groups
}

impl PricesSubject {
    /// A subject for the caller's tenant judging drafts against `currency_scales`; no shift, no
    /// pulled-in partner, withdraw semantics.
    #[must_use]
    pub fn new(
        ctx: SecurityContext,
        hub: Arc<toolkit::ClientHub>,
        book_id: Uuid,
        now: OffsetDateTime,
        currency_scales: Arc<CurrencyScales>,
    ) -> Self {
        let tenant_id = ctx.subject_tenant_id();
        Self {
            meter_observations: crate::infra::meter_semantics::Observations::default(),
            ctx,
            hub,
            tenant_id,
            book_id,
            now,
            common_effective_date: None,
            added_partner: Vec::new(),
            release: Release::Draft,
            currency_scales,
            refused: Arc::default(),
            review: Arc::default(),
            moved: Arc::default(),
        }
    }
    /// The approved prices outside the unit whose window or state the last `apply` changed, in
    /// ascending id: re-closed or re-opened predecessors, cancelled and ended prices (D-520,
    /// D-521), the returns that went with the unit's prices, the returns it made and the prices
    /// whose cut explicit end came back (D-566). Empty before an apply.
    #[must_use]
    pub fn moved(&self) -> BTreeSet<Uuid> {
        self.moved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    /// The Products refusal that ended the last judgement, if any; the door answers it as is.
    #[must_use]
    pub fn take_refusal(&self) -> Option<CanonicalError> {
        self.refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
    /// Only unavailability (5xx, timeouts, rate limits, lost races) is `REGISTRY_UNAVAILABLE`;
    /// a definite refusal (403, 404, …) passes through with its code.
    fn registry_failure(&self, error: CanonicalError) -> ApprovalError {
        let refusal = registry_refusal(&error);
        if reference_work::definite_refusal(&error) {
            *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        }
        refusal
    }
    fn scope(&self) -> AccessScope {
        AccessScope::for_tenant(self.tenant_id)
    }
    /// The plans reading the unit's entries and each entry SKU's current descriptors, read fresh
    /// for the reviewer (D-408) and kept for `snapshot`, never in `after`. The descriptors are
    /// information, so their read is best-effort (D-416): a registry that cannot answer or refuses
    /// the caller records them `"unavailable"` and never refuses the submit, vote or reject. The
    /// reads a rule needs (a usage chain's dated metering, D-402) stay hard in `judge`.
    async fn review(&self, tx: &DbTx<'_>, entries: &BTreeSet<Uuid>) -> Result<(), ApprovalError> {
        let plans = plans_reading(tx, self.tenant_id, entries, self.now.date())
            .await
            .map_err(storage)?;
        let mut skus = BTreeSet::new();
        for id in entries {
            if let Some(entry) = price_book_entry_repo::find(tx, &self.scope(), self.tenant_id, *id)
                .await
                .map_err(storage)?
            {
                skus.insert(entry.sku_id);
            }
        }
        let descriptors =
            plan_revisions::descriptors_or_unavailable(self.meter_observations.skus(skus));
        {
            let mut review = self.review.lock().unwrap_or_else(PoisonError::into_inner);
            review.plans = plans;
            review.descriptors = descriptors;
        }
        Ok(())
    }
    /// The prices, by id, in ONE statement whatever their number (PS-39); the first id, in
    /// ascending order, that the tenant does not hold is `PRICE_NOT_FOUND`.
    async fn load_all(
        &self,
        tx: &DbTx<'_>,
        ids: impl IntoIterator<Item = Uuid>,
    ) -> Result<Vec<entity::price::Model>, ApprovalError> {
        let mut ids: Vec<Uuid> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        let mut models = price_repo::find_many(tx, &self.scope(), self.tenant_id, &ids)
            .await
            .map_err(storage)?;
        let held: BTreeSet<Uuid> = models.iter().map(|m| m.id).collect();
        if let Some(id) = ids.iter().find(|id| !held.contains(id)) {
            return Err(invalid("PRICE_NOT_FOUND", format!("price {id}")));
        }
        models.sort_by_key(|m| m.id);
        Ok(models)
    }
    /// The SKU's metering in force on a date (D-402). A date before the SKU's first version
    /// reads that first version's metering, never "none".
    fn metering(&self, sku: Uuid, on: Date) -> Result<SkuMetering, ApprovalError> {
        self.meter_observations
            .metering(sku, on)
            .map_err(|e| self.registry_failure(e))
    }
    /// Whether a link from `predecessor` to `successor` keeps the package size and the metering of a
    /// usage chain (D-402): the settlement builds no return that would make another link (D-566).
    /// Always on a chain of another kind. A registry that cannot answer or refuses does not decide it,
    /// and refuses nothing here: the guard that needs the metering then refuses the unit with that
    /// failure ([`Self::guard_links`]).
    fn fits(&self, kind: ChargeKind, sku: Uuid, predecessor: &Price, successor: &Price) -> bool {
        if kind != ChargeKind::Usage {
            return true;
        }
        let metering = |p: &Price| self.meter_observations.metering(sku, p.effective_from);
        let (Ok(was), Ok(is)) = (metering(predecessor), metering(successor)) else {
            return true;
        };
        price::chain_guard(kind, predecessor, &was, successor, &is).is_ok()
    }
    /// The pair guard (D-402) over every link of a usage chain that the unit makes: one whose two
    /// prices both stood, the first until the start of the second, was judged when it was made. A
    /// link that the unit's own prices do not write, because it builds a return there or opens a
    /// price up to that start, names both sides. `metering` reads the SKU's metering on a date
    /// ([`Self::metering`]).
    fn guard_links(
        stored: &[entity::price::Model],
        settled: &Settled,
        unit: &BTreeSet<Uuid>,
        metering: impl Fn(Date) -> Result<SkuMetering, ApprovalError>,
    ) -> Result<(), ApprovalError> {
        let stood = |id: Uuid| {
            stored
                .iter()
                .find(|m| m.id == id && m.state == PriceState::Approved.as_str())
        };
        for successor in &settled.chain {
            let Some(predecessor) = price::in_force_before(&settled.chain, successor) else {
                continue;
            };
            let made = stood(successor.id).is_none()
                || stood(predecessor.id)
                    .is_none_or(|m| m.effective_to != Some(successor.effective_from));
            if !made {
                continue;
            }
            let was = metering(predecessor.effective_from)?;
            let is = metering(successor.effective_from)?;
            price::chain_guard(ChargeKind::Usage, predecessor, &was, successor, &is).map_err(
                |error| {
                    if unit.contains(&successor.id) || unit.contains(&predecessor.id) {
                        return rule(error, successor.id);
                    }
                    let name = |p: &Price| match p.paired_price_id {
                        Some(promo) if stood(p.id).is_none() => {
                            format!("the return of temporary price {promo}")
                        }
                        _ => format!("price {}", p.id),
                    };
                    let detail = format!(
                        "this unit would join {} and {} on {}, and their package size or metering \
                         differs: take one of the two away in the same unit",
                        name(predecessor),
                        name(successor),
                        successor.effective_from
                    );
                    told(error.code, detail)
                },
            )?;
        }
        Ok(())
    }
    /// Which of `prices` a consumer's binding names, in one read ([`acceptance_repo::bound_prices`]).
    async fn bound(
        &self,
        tx: &DbTx<'_>,
        prices: impl IntoIterator<Item = Uuid>,
    ) -> Result<BTreeSet<Uuid>, ApprovalError> {
        let prices: BTreeSet<Uuid> = prices.into_iter().collect();
        acceptance_repo::bound_prices(tx, &self.scope(), self.tenant_id, &prices)
            .await
            .map_err(storage)
    }
    /// Cancel every approved price that the unit removes (D-520, D-566), before its own prices are
    /// approved: the approved-start index holds one price per start.
    async fn remove_approved(
        &self,
        tx: &DbTx<'_>,
        unit: Uuid,
        judged: &Judged,
        moved: &mut BTreeSet<Uuid>,
    ) -> Result<(), ApprovalError> {
        for gone in judged
            .stored
            .iter()
            .filter(|m| m.state == PriceState::Approved.as_str() && judged.gone.contains(&m.id))
        {
            price_repo::cancel(
                tx,
                &self.scope(),
                self.tenant_id,
                gone.id,
                gone.version,
                unit,
                self.now,
            )
            .await
            .map_err(contended)?;
            moved.insert(gone.id);
        }
        Ok(())
    }
    /// Write the returns that the unit builds (D-566), before the temporary prices name them,
    /// approved at `stamp`.
    async fn insert_returns(
        &self,
        tx: &DbTx<'_>,
        (unit, stamp): (Uuid, time::OffsetDateTime),
        judged: &Judged,
        keep: &BTreeSet<Uuid>,
        moved: &mut BTreeSet<Uuid>,
    ) -> Result<(), ApprovalError> {
        for (id, author) in &judged.returns {
            let returned =
                judged.chain.iter().find(|c| c.id == *id).ok_or_else(|| {
                    ApprovalError::Store(format!("return {id} is not in its chain"))
                })?;
            let row = self.restored(returned, *author, (unit, stamp), keep.contains(id))?;
            price_repo::insert(tx, &self.scope(), row)
                .await
                .map_err(contended)?;
            moved.insert(*id);
        }
        Ok(())
    }
    /// The stored row of a return that the unit makes (D-566), approved by the unit at `stamp` and
    /// written by the author of the item that took the temporary price's old end.
    fn restored(
        &self,
        returned: &Price,
        author: Uuid,
        (unit, stamp): (Uuid, time::OffsetDateTime),
        keep_for_bound: bool,
    ) -> Result<entity::price::Model, ApprovalError> {
        let (currency, currency_scale) = price_repo::currency_columns(&returned.currency);
        Ok(entity::price::Model {
            id: returned.id,
            tenant_id: self.tenant_id,
            price_book_entry_id: returned.price_book_entry_id,
            version_no: returned.version_no,
            dim_value: returned.dim_value.clone(),
            price_json: serde_json::to_value(&returned.price)
                .map_err(|e| ApprovalError::Store(format!("return {}: {e}", returned.id)))?,
            currency,
            currency_scale,
            min_fee: returned.min_fee.map(bss_money::canonical_decimal),
            eligibility: returned.eligibility.as_str().into(),
            effective_from: returned.effective_from,
            effective_to: returned.effective_to,
            keep_for_bound,
            closed_explicitly: returned.closed_explicitly,
            temporary_until: None,
            paired_price_id: returned.paired_price_id,
            return_of_price_id: returned.return_of_price_id,
            state: PriceState::Approved.as_str().into(),
            change_kind: ChangeKind::Set.as_str().into(),
            target_price_id: None,
            cancelled_by_unit_id: None,
            pending_unit_id: None,
            approved_by_unit_id: Some(unit),
            note: None,
            created_by: author,
            approved_at: Some(stamp),
            version: 1,
            created_at: self.now,
            updated_at: self.now,
        })
    }
    /// The guards of a cancel protect a return that goes with a price the unit removes (D-566,
    /// [`guard_return`]), and no change of this unit (`named`) may name it either. `bound` are the
    /// prices a binding names.
    fn guard_taken(
        stored: &[entity::price::Model],
        settled: &Settled,
        named: &BTreeSet<Uuid>,
        unit: &BTreeSet<Uuid>,
        bound: &BTreeSet<Uuid>,
    ) -> Result<(), ApprovalError> {
        for (returned, _) in &settled.gone {
            if !settled.taken.contains(&returned.id) {
                continue;
            }
            if named.contains(&returned.id) {
                return Err(refuse_return(returned, Hold::Unit));
            }
            guard_return(returned, stored, unit, bound)?;
        }
        Ok(())
    }
    /// The entry of this book whose prices may be submitted and applied.
    async fn open_entry(
        &self,
        tx: &DbTx<'_>,
        price_book_entry_id: Uuid,
    ) -> Result<entity::price_book_entry::Model, ApprovalError> {
        let entry =
            price_book_entry_repo::find(tx, &self.scope(), self.tenant_id, price_book_entry_id)
                .await
                .map_err(storage)?
                .ok_or_else(|| {
                    invalid("ENTRY_NOT_FOUND", format!("entry {price_book_entry_id}"))
                })?;
        if entry.book_id != self.book_id {
            return Err(invalid(
                "PRICE_NOT_IN_BOOK",
                format!("entry {price_book_entry_id}"),
            ));
        }
        if entry.reference_state == crate::domain::price_book_entry::ReferenceState::Lost.as_str() {
            return Err(invalid(
                "ENTRY_REFERENCE_LOST",
                format!("entry {price_book_entry_id}"),
            ));
        }
        // D-522: a released entry's prices are not submitted or applied: `BOOK_ARCHIVED` while
        // its book is archived, else `ENTRY_REFERENCE_RELEASED` (an unarchive left it released).
        if entry.reference_state
            == crate::domain::price_book_entry::ReferenceState::Released.as_str()
        {
            let archived = book_repo::find(tx, &self.scope(), self.tenant_id, self.book_id)
                .await
                .map_err(storage)?
                .is_some_and(|book| book.archived_at.is_some());
            return Err(invalid(
                if archived {
                    "BOOK_ARCHIVED"
                } else {
                    "ENTRY_REFERENCE_RELEASED"
                },
                format!("entry {price_book_entry_id}"),
            ));
        }
        Ok(entry)
    }
    /// Shift, validate against the CURRENT approved prices, normalise and guard one entry's prices.
    async fn judge(
        &self,
        tx: &DbTx<'_>,
        price_book_entry_id: Uuid,
        prices: &[entity::price::Model],
        shift: Option<Date>,
        stage: Stage,
    ) -> Result<Judged, ApprovalError> {
        let entry = self.open_entry(tx, price_book_entry_id).await?;
        self.meter_observations.check(&entry).map_err(|error| {
            *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
            invalid("METER_POLICY_REFUSED", format!("entry {}", entry.id))
        })?;
        let pc = PriceBookEntryContext::load(tx, self.tenant_id, &entry)
            .await
            .map_err(storage)?;
        let unit: BTreeSet<Uuid> = prices.iter().map(|m| m.id).collect();
        let sets: Vec<&entity::price::Model> =
            prices.iter().filter(|m| price_repo::is_price(m)).collect();
        let changes: Vec<Change> = prices
            .iter()
            .filter_map(|m| Change::of(m).transpose())
            .collect::<Result<_, _>>()
            .map_err(storage)?;
        let siblings: Vec<Price> = pc
            .domain_prices()
            .map_err(storage)?
            .into_iter()
            .filter(|r| r.state == PriceState::Approved && !unit.contains(&r.id))
            .collect();
        let drafts = sets
            .iter()
            .map(|m| pc.decode(m))
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?;
        // A draft carries the scale of the day it was written or last edited. One the table has
        // changed since is refused and left as it is: its author edits it, which takes today's
        // scale, and submits it again. A book currency the table no longer lists takes no price
        // at all, so its drafts are refused with their own code: no edit can help them. A
        // `cancel` or `end` row keeps its price's scale and is not judged here.
        match pc.current(&self.currency_scales) {
            None => {
                if let Some(draft) = drafts.first() {
                    return Err(invalid(
                        "BOOK_CURRENCY_INVALID",
                        format!("price {}: currency {}", draft.id, pc.currency),
                    ));
                }
            }
            Some(current) => {
                if let Some(stale) = drafts.iter().find(|r| r.currency != current) {
                    return Err(invalid(
                        "CURRENCY_SCALE_CHANGED",
                        format!(
                            "price {}: stored at scale {}, the table now gives {} scale {}",
                            stale.id,
                            stale.currency.scale(),
                            current.code(),
                            current.scale()
                        ),
                    ));
                }
            }
        }
        let proposed =
            price::shift_selection(&drafts, shift).map_err(|e| rule(e, price_book_entry_id))?;
        let today = self.now.date();
        for r in &proposed {
            if let Some(error) = pc.first_refusal(r, &siblings, today) {
                return Err(refuse_draft(error, r, &siblings, today));
            }
        }
        if let Some((r, other)) = price::same_start(&proposed) {
            let pair = [r.clone(), other.clone()];
            if pair.iter().any(|p| price::new_on_a_return(p, &pair, today)) {
                return Err(told("WINDOW_OVERLAP", price::NEW_ON_A_RETURN));
            }
            return Err(invalid("WINDOW_OVERLAP", format!("price {}", r.id)));
        }
        // D-566: an ordinary price takes the place of the return on its start, an approved one
        // under the guards of a cancel or the unit's own. The chain is judged without that return.
        let moves = price::displacements(EntryPrices {
            approved: &siblings,
            proposed: &proposed,
        });
        let displaced: BTreeSet<Uuid> = moves.iter().map(|(gone, _)| gone.id).collect();
        let before = standing_chain(
            EntryPrices {
                approved: &siblings,
                proposed: &proposed,
            },
            &displaced,
        );
        let removal = removal(
            EntryPrices {
                approved: &siblings,
                proposed: &proposed,
            },
            moves.clone(),
            &changes,
            &pc.prices,
            today,
        );
        // D-566: the returns that go with what the unit removes, the window of every price of the
        // chains it touches, and the returns it builds. It is settled before the guards, which ask for
        // the bindings of every price that goes, in one read.
        let (touched, records) = (removal.touched.clone(), removal.records.clone());
        let fits = |a: &Price, b: &Price| self.fits(pc.kind, entry.sku_id, a, b);
        let settled = settle_removal(removal, &pc.prices, price_book_entry_id, fits)?;
        let bound = self
            .bound(tx, settled.gone.iter().map(|(p, _)| p.id))
            .await?;
        for (gone, _) in &moves {
            if gone.state == PriceState::Approved {
                guard_return(gone, &pc.prices, &BTreeSet::new(), &bound)?;
            }
        }
        let stands = |r: &Price| !displaced.contains(&r.id);
        let approved = siblings.clone();
        let siblings: Vec<Price> = siblings.into_iter().filter(stands).collect();
        let standing: Vec<Price> = proposed.iter().filter(|r| stands(r)).cloned().collect();
        // D-391: a return restores what the approved chain applies on the shifted end NOW; the
        // copy made at drafting is stale once another unit (or the common date) changed that.
        // The author re-drafts the pair.
        if let Some(stale) = standing
            .iter()
            .find(|r| !price::temporary_is_current(&siblings, r, &standing, &records.lines))
        {
            return Err(invalid("PAIR_RETURN_STALE", format!("price {}", stale.id)));
        }
        // D-406: a temporary window is not crossed, by the approved chain or by the unit itself.
        let mut around = siblings;
        around.extend(standing.iter().cloned());
        if let Some((r, promo)) = standing
            .iter()
            .find_map(|r| price::temporary_holding(r, &around).map(|t| (r, t)))
        {
            return Err(invalid(
                "PRICE_INSIDE_TEMPORARY",
                format!("price {} starts inside temporary price {}", r.id, promo.id),
            ));
        }
        if let Some((r, start)) = standing
            .iter()
            .find_map(|r| price::start_spanned(r, &around).map(|s| (r, s)))
        {
            return Err(invalid(
                "TEMPORARY_SPANS_A_CHANGE",
                format!(
                    "temporary price {} spans the start of price {}",
                    r.id, start.id
                ),
            ));
        }
        // D-520, D-521: each change is judged against the chain as the unit's prices leave it, and
        // one unit names a price once, as one pending change does across units. A return whose
        // place a price of the unit takes is named by that price (D-566).
        let guards = Guards::new(&before, &pc.prices, &proposed, &changes, today, stage);
        let named = named_once(&changes, &moves)?;
        for change in &changes {
            guards.change(change, bound.contains(&change.target()))?;
        }
        // D-566: what the unit does to an operator's stop, and to the returns that go with it.
        let prices_of = EntryPrices {
            approved: &approved,
            proposed: &proposed,
        };
        let lifted = lifted_stops(prices_of, &changes, &records, &settled, today);
        // A way out that keeps what every payer pays takes no return that the unit alone leaves, so
        // the bindings read above serve it too (`tests/price_chain_search.rs` checks it).
        let last = |settled: &Settled, metering: &Metering<'_>| {
            Self::guard_taken(&pc.prices, settled, &named, &unit, &bound)?;
            if pc.kind == ChargeKind::Usage {
                Self::guard_links(&pc.prices, settled, &unit, metering)?;
            }
            Ok(())
        };
        // The last guards of the unit, for a way out too. A refused metering read of a way out is kept
        // from the door: the unit is refused because of the stop.
        let speculative = |way: &Settled| {
            last(way, &|on| {
                let read = self.meter_observations.metering(entry.sku_id, on);
                read.map_err(|error| registry_refusal(&error))
            })
        };
        let outcome = (&records, &settled);
        guard_stops(
            prices_of,
            &changes,
            outcome,
            &lifted,
            &guards,
            fits,
            speculative,
        )?;
        last(&settled, &|on| self.metering(entry.sku_id, on))?;
        let returns = authors(&settled, prices)?;
        let gone = settled.gone.iter().map(|(p, _)| p.id).collect();
        Ok(Judged {
            stored: pc.prices,
            proposed,
            chain: settled.chain,
            gone,
            returns,
            changes,
            touched,
        })
    }
}

/// The stops that a unit lifts on its entries (D-566). A refusal `PAIR_RETURN_STOPPED` of one entry waits
/// until the other entries are judged: any other refusal comes first, and the stops of all entries are
/// told together. So a way out that the detail offers meets no refusal that the unit already has.
#[derive(Default)]
struct StopsTold(Vec<String>);
impl StopsTold {
    /// What `judged` leaves to apply: nothing once an entry lifts a stop, because the unit is refused.
    fn keep(
        &mut self,
        judged: Result<Judged, ApprovalError>,
    ) -> Result<Option<Judged>, ApprovalError> {
        match judged {
            Err(ApprovalError::InvalidSubmit {
                code: RETURN_STOPPED,
                detail,
                ..
            }) => {
                self.0.push(detail);
                Ok(None)
            }
            Ok(judged) => Ok(self.0.is_empty().then_some(judged)),
            Err(other) => Err(other),
        }
    }
    fn told(self) -> Result<(), ApprovalError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(told(RETURN_STOPPED, self.0.join("; also, ")))
        }
    }
}
/// The code of a unit that lifts an operator's stop (D-566).
const RETURN_STOPPED: &str = "PAIR_RETURN_STOPPED";
/// The prices that the changes of one unit name (D-520, D-521): each once, before any other guard. A
/// return whose place a price of the unit takes is named by that price (D-566).
fn named_once(
    changes: &[Change],
    displaced: &[(Price, Uuid)],
) -> Result<BTreeSet<Uuid>, ApprovalError> {
    let mut named = BTreeSet::new();
    for change in changes {
        let target = change.target();
        if let Some((gone, _)) = displaced.iter().find(|(g, _)| g.id == target) {
            return Err(refuse_return(gone, Hold::Unit));
        }
        if !named.insert(target) {
            return Err(invalid("PRICE_CHANGE_PENDING", format!("price {target}")));
        }
    }
    Ok(named)
}
/// The unit's rows of an entry for [`Removal::items`]: its prices first, then its changes.
fn unit_items(proposed: &[Price], changes: &[Change]) -> Vec<Uuid> {
    proposed
        .iter()
        .map(|r| r.id)
        .chain(changes.iter().map(Change::id))
        .collect()
}
/// The prices that the `cancel` rows of `changes` name, each with its row: a cancel is the change
/// with no new end.
fn cancels(changes: &[Change]) -> impl Iterator<Item = (Uuid, Uuid)> + '_ {
    changes
        .iter()
        .filter(|c| c.end().is_none())
        .map(|c| (c.target(), c.id()))
}
/// Settle what a unit removes from an entry (D-566): each new return takes the entry's next number
/// after every row of `stored`, and makes only links that `fits` allows.
fn settle_removal(
    removal: Removal,
    stored: &[entity::price::Model],
    price_book_entry_id: Uuid,
    fits: impl Fn(&Price, &Price) -> bool,
) -> Result<Settled, ApprovalError> {
    let last = stored.iter().map(|m| m.version_no).max().unwrap_or(0);
    price_settle::settle(removal, last, Uuid::now_v7, fits)
        .map_err(|e| rule(e, price_book_entry_id))
}
/// The returns `settled` builds, each with the author of the unit's item that took the old end:
/// the author of the return's row (D-566). `rows` are the unit's rows of the entry.
fn authors(
    settled: &Settled,
    rows: &[entity::price::Model],
) -> Result<Vec<(Uuid, Uuid)>, ApprovalError> {
    settled
        .ends
        .iter()
        .filter_map(|end| end.returned.map(|(id, _)| (id, end.by)))
        .map(|(id, by)| {
            rows.iter()
                .find(|m| m.id == by)
                .map(|m| (id, m.created_by))
                .ok_or_else(|| ApprovalError::Store(format!("item {by} lost its row")))
        })
        .collect()
}
/// An operator's `end` or `cancel`, as [`records`] weighs it.
struct Act<'a> {
    target: &'a entity::price::Model,
    /// The end an `end` gives; `None` for a cancel.
    end: Option<Date>,
    /// Its row once applied; `None` for a change of the unit, which is after every applied one.
    row: Option<&'a entity::price::Model>,
}
impl Act<'_> {
    /// Whether `m` was applied before this act, or in the same unit.
    fn saw(&self, m: &entity::price::Model) -> bool {
        self.of_its_unit(m) || self.before(m)
    }
    /// Whether `m` was applied in the unit of this act, which is applied.
    fn of_its_unit(&self, m: &entity::price::Model) -> bool {
        self.row
            .is_some_and(|row| m.approved_by_unit_id == row.approved_by_unit_id)
    }
    /// Whether `m` was applied by a unit before the one of this act ([`Act::saw`]). A row with no
    /// approval time was never applied: a return of a unit that its own price displaced is never
    /// before a stop.
    ///
    /// Units are told apart by their id and ordered by their approval time alone: the apply stamps a
    /// unit after every row of the entry ([`approval_stamp`]), so two units of one entry never share
    /// an instant, even when the clock stands still or goes back. The number orders the rows of one
    /// unit only, and this order never asks for it. Two units that were applied before D-566 may share
    /// an instant; nothing else keeps their order, so neither is before the other then.
    fn before(&self, m: &entity::price::Model) -> bool {
        m.approved_at.is_some()
            && self.row.is_none_or(|row| {
                m.approved_by_unit_id != row.approved_by_unit_id && m.approved_at < row.approved_at
            })
    }
}
/// What the operators' changes of an entry record (D-521, D-566): every end that an applied `end`
/// row of `stored`, or an `end` of the unit's own `changes`, gives the price it names; and the
/// stops of returns ([`price_settle::Stop`]).
///
/// An `end` of a return is a stop from that end. A `cancel` of a return is a stop from its start when
/// every temporary price that the return ended then has an operator's end, made before the cancel or
/// after it, whether that price still stands or not: then nothing was to follow them. A stop counts
/// while, after every unit since it, a temporary price of its chain ended on the day the return
/// started. So nothing of a pair counts once operators cancelled its temporary price, and a temporary
/// price published on that day later does not bring a stop back.
///
/// A stop does not reach a later temporary price whose return sold the stopped money when the operator
/// made it, or one of the same unit whose return sells it: the money is owed again from its end while
/// it stands, and after it while that return stays for another one that stood at the stop
/// ([`price_settle::Stop::heirs`]). `proposed` are the prices published with `changes`, at their dates of that unit.
///
/// The applied stops that the unit must not lift are kept apart, as they counted before it
/// ([`Records::held`], [`guard_stops`]): each stop that counted when the operator made it, also after
/// its temporary price went, until an operator cancels the stopped return or the stopped price. A
/// unit that cancels the return on the stop's day itself decides about that stop.
#[must_use]
pub fn records(stored: &[entity::price::Model], changes: &[Change], proposed: &[Price]) -> Records {
    let approved = |m: &&entity::price::Model| m.state == PriceState::Approved.as_str();
    let prices: BTreeMap<Uuid, &entity::price::Model> = stored
        .iter()
        .filter(|m| price_repo::is_price(m))
        .map(|m| (m.id, m))
        .collect();
    let applied = stored
        .iter()
        .filter(approved)
        .filter(|m| !price_repo::is_price(m))
        .filter_map(|m| {
            Some((
                m.target_price_id?,
                m.effective_to.filter(|_| ends(m)),
                Some(m),
            ))
        });
    let acts: Vec<Act<'_>> = applied
        .chain(changes.iter().map(|c| (c.target(), c.end(), None)))
        .filter_map(|(target, end, row)| {
            let target = prices.get(&target)?;
            Some(Act { target, end, row })
        })
        .collect();
    let lines: BTreeMap<Uuid, Uuid> = prices
        .values()
        .filter_map(|m| Some((m.id, m.return_of_price_id?)))
        .collect();
    let mut out = Records::default();
    for act in &acts {
        if let Some(end) = act.end {
            out.ends.entry(act.target.id).or_default().insert(end);
        }
    }
    let cancelled: BTreeSet<Uuid> = cancels(changes).map(|(target, _)| target).collect();
    let temporaries: Vec<&entity::price::Model> = prices
        .values()
        .copied()
        .filter(approved)
        .filter(|t| t.temporary_until.is_some())
        .collect();
    let standing: Vec<&entity::price::Model> = temporaries
        .iter()
        .copied()
        .filter(|t| !cancelled.contains(&t.id))
        .collect();
    // Whether one of `returns`, each with its temporary price, is of `t` and sells `restores`.
    let sold = |t: Uuid, restores: Uuid, returns: &[(Uuid, Option<Uuid>)]| {
        returns
            .iter()
            .any(|(id, promo)| *promo == Some(t) && price::origin(&lines, *id) == restores)
    };
    // Whether `act`, on a return that ended the temporary prices `stood`, is a stop. Those that stood
    // then decide, not those that still do: the cancel of a return beside the cancel of its temporary
    // price is none, nor a cancel before D-566 of a return whose temporary price had no end, also
    // after that price went.
    let counts = |act: &Act<'_>, stood: &BTreeSet<Uuid>| {
        let mut then = stood
            .iter()
            .filter(|t| act.row.is_some() || !cancelled.contains(*t));
        // An operator's end, applied or of the unit, before the act or after it.
        act.end.is_some() || then.all(|t| out.ends.contains_key(t))
    };
    // The stop that `act` makes; with `before`, as it counted before the unit.
    let stop = |act: &Act<'_>, before: bool| {
        let at = act.end.unwrap_or(act.target.effective_from);
        let restores = price::origin(&lines, act.target.id);
        // A return counts when units before the act applied it and its temporary price, or when the unit
        // of the act published the two: a return that the settlement built in that
        // unit was not there when the operator decided.
        let pairs: BTreeMap<Uuid, &entity::price::Model> = prices
            .values()
            .filter(|t| t.temporary_until.is_some())
            .map(|t| (t.id, *t))
            .collect();
        let counted = |m: &entity::price::Model, t: &entity::price::Model| {
            act.before(m) && act.before(t) || act.of_its_unit(m) && act.of_its_unit(t)
        };
        let seen: Vec<(Uuid, Option<Uuid>)> = prices
            .values()
            .filter(|m| m.return_of_price_id.is_some())
            .filter(|m| {
                let promo = m.paired_price_id.and_then(|t| pairs.get(&t));
                promo.is_some_and(|t| counted(m, t))
            })
            .map(|m| (m.id, m.paired_price_id))
            .collect();
        // A return whose place a price of the unit takes is never applied, so it sells nothing.
        let drafted: Vec<(Uuid, Option<Uuid>)> = proposed
            .iter()
            .filter(|m| m.return_of_price_id.is_some())
            .filter(|m| !proposed.iter().any(|p| price::takes_place_of(p, m)))
            .map(|m| (m.id, m.paired_price_id))
            .collect();
        let stood = if before { &temporaries } else { &standing };
        let stood = stood
            .iter()
            .filter(|t| t.dim_value == act.target.dim_value && act.saw(t))
            .filter(|t| sold(t.id, restores, &seen))
            .filter_map(|t| t.temporary_until);
        let of_the_unit = proposed
            .iter()
            .filter(|t| act.row.is_none() && t.dim_value == act.target.dim_value)
            .filter(|t| sold(t.id, restores, &drafted))
            .filter_map(|t| t.temporary_until);
        // The returns that lose their temporary price to this unit, with each one that may keep them: it
        // ends on the same day and stood at the act, and the return counts with it as it would with
        // its first one.
        let heirs = prices
            .values()
            .filter(|m| !before && approved(m) && m.effective_from > at)
            .filter(|m| price::origin(&lines, m.id) == restores)
            .filter(|m| m.paired_price_id.is_some_and(|t| cancelled.contains(&t)))
            .flat_map(|m| {
                let keeps = standing.iter().filter(|t| {
                    t.dim_value == act.target.dim_value
                        && t.temporary_until == Some(m.effective_from)
                        && counted(m, t)
                });
                keeps.map(|t| (m.id, t.id))
            })
            .collect();
        price_settle::Stop {
            restores,
            dim_value: act.target.dim_value.clone(),
            from: act.target.effective_from,
            at,
            until: stood.chain(of_the_unit).filter(|until| *until > at).min(),
            heirs,
            back: act.target.id,
            ended: act.end.is_some(),
        }
    };
    // A unit that cancels the return on a stop's day itself decides about that stop.
    let decides = |act: &Act<'_>| {
        cancelled.iter().filter_map(|id| prices.get(id)).any(|m| {
            m.return_of_price_id.is_some()
                && m.dim_value == act.target.dim_value
                && m.effective_from == act.target.effective_from
        })
    };
    // An operator's later cancel of the return that an end stopped, or of the price whose money the
    // return sold, takes the stop away. A cancelled return is cancelled once: another cancel row of
    // it changes nothing.
    let undone = |act: &Act<'_>| {
        let money = price::origin(&lines, act.target.id);
        stored
            .iter()
            .filter(approved)
            .filter(|m| m.change_kind == ChangeKind::Cancel.as_str())
            .filter(|m| act.row.is_none_or(|row| row.id != m.id))
            .any(|m| {
                act.end.is_some() && m.target_price_id == Some(act.target.id)
                    || m.target_price_id == Some(money)
            })
    };
    // An applied operator's end of temporary price `t`.
    let ended_before = |t: &Uuid| {
        acts.iter()
            .any(|other| other.target.id == *t && other.end.is_some() && other.row.is_some())
    };
    let (mut stops, mut held) = (Vec::new(), Vec::new());
    for act in acts
        .iter()
        .filter(|act| act.target.return_of_price_id.is_some())
    {
        let (stood, after) = lives(act, stored, &prices, &cancelled, proposed);
        if after && counts(act, &stood) {
            stops.push(stop(act, false));
        }
        // It counted when the operator made it: a temporary price ended on its day then, and for a
        // cancel each of them has an operator's end.
        let made = !stood.is_empty() && (act.end.is_some() || stood.iter().all(ended_before));
        if act.row.is_some() && made && !decides(act) && !undone(act) {
            held.push(stop(act, true));
        }
    }
    Records {
        stops,
        held,
        lines,
        ..out
    }
}
/// A publication or a cancel of a temporary price, as [`lives`] reads it: the row that made it, the
/// price, and whether the price comes (or goes).
type Event<'a> = (&'a entity::price::Model, Uuid, bool);
/// The temporary prices of its chain that ended on the day of the return of `act` when the operator
/// made it, and whether the stop it makes still counts after the unit (D-566): after every unit
/// since, and after the unit itself, such a temporary price stood. A temporary price is published by
/// the unit that approved it and goes with the unit whose `cancel` names it. `prices` are the price
/// rows of `stored`, and `cancelled` and `proposed` what the unit cancels and publishes.
fn lives(
    act: &Act<'_>,
    stored: &[entity::price::Model],
    prices: &BTreeMap<Uuid, &entity::price::Model>,
    cancelled: &BTreeSet<Uuid>,
    proposed: &[Price],
) -> (BTreeSet<Uuid>, bool) {
    let day = Some(act.target.effective_from);
    let here =
        |dim: &Option<String>, until: Option<Date>| *dim == act.target.dim_value && until == day;
    let ending: BTreeSet<Uuid> = prices
        .values()
        .filter(|t| here(&t.dim_value, t.temporary_until) && t.approved_by_unit_id.is_some())
        .map(|t| t.id)
        .collect();
    // Each approval and each cancel of one of them, with its row: (row, the price, whether it comes).
    let approvals = ending.iter().map(|id| (prices[id], *id, true));
    let cancels = stored
        .iter()
        .filter(|m| {
            m.state == PriceState::Approved.as_str() && m.change_kind == ChangeKind::Cancel.as_str()
        })
        .filter_map(|m| Some((m, m.target_price_id.filter(|t| ending.contains(t))?, false)));
    let (seen, later): (Vec<_>, Vec<_>) = approvals.chain(cancels).partition(|(m, ..)| act.saw(m));
    let apply = |stand: &mut BTreeSet<Uuid>, events: &[Event<'_>]| {
        for (_, id, _) in events.iter().filter(|(.., comes)| *comes) {
            stand.insert(*id);
        }
        for (_, id, _) in events.iter().filter(|(.., comes)| !*comes) {
            stand.remove(id);
        }
        !stand.is_empty()
    };
    let mut stand: BTreeSet<Uuid> = BTreeSet::new();
    if !apply(&mut stand, &seen) {
        return (BTreeSet::new(), false);
    }
    let stood = stand.clone();
    let mut units: BTreeMap<Uuid, Vec<Event<'_>>> = BTreeMap::new();
    for event in later {
        units
            .entry(event.0.approved_by_unit_id.unwrap_or_default())
            .or_default()
            .push(event);
    }
    let mut units: Vec<Vec<_>> = units.into_values().collect();
    units.sort_by_key(|events| events.iter().map(|(m, ..)| m.approved_at).min());
    if !units.iter().all(|events| apply(&mut stand, events)) {
        return (stood, false);
    }
    // The unit itself.
    stand.retain(|id| !cancelled.contains(id));
    stand.extend(
        proposed
            .iter()
            .filter(|t| here(&t.dim_value, t.temporary_until))
            .map(|t| t.id),
    );
    (stood, !stand.is_empty())
}
/// Whether a stored change is an `end`.
fn ends(m: &entity::price::Model) -> bool {
    m.change_kind == ChangeKind::End.as_str()
}
/// The approval time of a unit on an entry whose rows are `stored` (D-566): the clock's `now`, or one
/// microsecond after the latest approval of those rows when the clock is not later. So the units of
/// an entry are in the order of their applies, even when the clock stands still or goes back.
fn approval_stamp(
    stored: &[entity::price::Model],
    now: time::OffsetDateTime,
) -> time::OffsetDateTime {
    stored
        .iter()
        .filter_map(|m| m.approved_at)
        .max()
        .map_or(now, |last| now.max(last + time::Duration::microseconds(1)))
}
/// The records that an `end` of a unit is judged against (D-566, amends D-521): those of the entry once
/// the unit's cancels are made, without its ends. `proposed` are the unit's own prices.
fn records_of_cancels(
    stored: &[entity::price::Model],
    changes: &[Change],
    proposed: &[Price],
) -> Records {
    let cancels: Vec<Change> = changes
        .iter()
        .filter(|c| c.end().is_none())
        .copied()
        .collect();
    records(stored, &cancels, proposed)
}
/// The entry's approved prices once the unit's own prices stand, as approved: without `displaced`,
/// the returns its prices take the place of (D-566). Its ends and cancels are not made yet.
fn standing_chain(prices: EntryPrices<'_>, displaced: &BTreeSet<Uuid>) -> Vec<Price> {
    let mut chain: Vec<Price> = prices.approved.to_vec();
    chain.extend(prices.proposed.iter().cloned().map(|mut r| {
        r.state = PriceState::Approved;
        r
    }));
    chain.retain(|p| !displaced.contains(&p.id));
    chain
}
/// What a unit does to an entry's chains (D-566), for [`price_settle::settle`]. The one reading of a
/// unit: the submit and the apply settle it after their guards, and the reviewer's content and the
/// publish-changes listing settle it without them ([`preview`]), so the approved content is what
/// the apply does. `displaced` are the returns its prices take the place of, `stored` every row of
/// the entry. An `end` that its guard refuses is left out.
fn removal(
    prices: EntryPrices<'_>,
    displaced: Vec<(Price, Uuid)>,
    changes: &[Change],
    stored: &[entity::price::Model],
    today: Date,
) -> Removal {
    let mut chain = standing_chain(prices, &displaced.iter().map(|(gone, _)| gone.id).collect());
    let before = chain.clone();
    let cancels: Vec<(Uuid, Uuid)> = cancels(changes).collect();
    let judged = records_of_cancels(stored, changes, prices.proposed);
    // An end is judged as the unit's cancels leave the chain, as its guard judges it.
    for change in changes {
        if let Some(end) = change.end() {
            let against =
                price_settle::without_removed(&before, &cancels, change.target(), &judged, today);
            if let Ok(closed) = price::end_price(&against, change.target(), end)
                && let Some(slot) = chain.iter_mut().find(|p| p.id == closed.id)
            {
                *slot = closed;
            }
        }
    }
    let mut touched: BTreeSet<Option<String>> = prices
        .proposed
        .iter()
        .map(|r| r.dim_value.clone())
        .collect();
    touched.extend(
        changes
            .iter()
            .filter_map(|c| prices.approved.iter().find(|p| p.id == c.target()))
            .map(|p| p.dim_value.clone()),
    );
    Removal {
        chain,
        displaced,
        cancels,
        records: records(stored, changes, prices.proposed),
        touched,
        items: unit_items(prices.proposed, changes),
        today,
    }
}
/// What a unit of the proposed `prices` and `changes` would leave on an entry (D-566), without the
/// guards a submit runs, for the reviewer's content and the publish-changes listing. The apply of a
/// unit that passes its guards leaves the same: both read the unit with one function. `stored` is
/// every row of the entry, and `fits` judges a link of a usage chain as the apply does. What the unit
/// removes does not depend on `fits`, so a reader of that alone may allow every link. A unit that the
/// rules cannot settle leaves its plain chain.
#[must_use]
pub fn preview(
    prices: EntryPrices<'_>,
    changes: &[Change],
    stored: &[entity::price::Model],
    today: Date,
    fits: impl Fn(&Price, &Price) -> bool,
) -> Settled {
    let removal = removal(prices, price::displacements(prices), changes, stored, today);
    let mut plain = removal.chain.clone();
    let entry = plain
        .first()
        .map_or_else(Uuid::nil, |p| p.price_book_entry_id);
    settle_removal(removal, stored, entry, fits).unwrap_or_else(|_| {
        price::normalize_windows(&mut plain);
        Settled {
            chain: plain,
            ..Settled::default()
        }
    })
}
/// What keeps a return that a unit would remove (D-566).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// A pending change of another unit names it.
    Pending,
    /// A change of the same unit names it.
    Unit,
    /// A consumer's binding names it.
    Binding,
}
/// The refusal of a change or a price because of a return that would go with it (D-566): 409
/// `PRICE_CHANGE_PENDING` or `PRICE_BOUND`, with a detail that names the return, its temporary price
/// and what keeps it.
fn refuse_return(returned: &Price, hold: Hold) -> ApprovalError {
    let (code, why) = match hold {
        Hold::Pending => (
            "PRICE_CHANGE_PENDING",
            "a pending change names it: withdraw that change first",
        ),
        Hold::Unit => (
            "PRICE_CHANGE_PENDING",
            "another draft of the unit names it: take one of the two out of the unit",
        ),
        Hold::Binding => ("PRICE_BOUND", "a consumer's binding names it"),
    };
    let temporary = returned
        .paired_price_id
        .map_or_else(|| "a temporary price".to_owned(), |t| t.to_string());
    let detail = format!(
        "price {}{RETURN_OF}{temporary} and would go with this, but {why}",
        returned.id
    );
    told(code, detail)
}
/// The refusal of a price of the unit by a rule of its chain. One on the start of a return that
/// keeps its place says why (D-566, [`price::overlap_reason`]).
fn refuse_draft(error: RuleError, r: &Price, siblings: &[Price], today: Date) -> ApprovalError {
    if error.code == "WINDOW_OVERLAP"
        && let Some(why) = price::overlap_reason(r, siblings, today)
    {
        return told(error.code, why);
    }
    rule(error, r.id)
}
/// The guards of a cancel of `returned`, a return that would go with a change or whose place a price
/// takes (D-566). `stored` is every row of the entry, `unit` the rows of the unit, whose own changes
/// do not count, and `bound` the prices a consumer's binding names
/// (`acceptance_repo::bound_prices`). A return that has started is not displaced at all: the two
/// starts are `WINDOW_OVERLAP` ([`price::validate`]).
/// # Errors
/// `PRICE_CHANGE_PENDING` when a pending change names the return, `PRICE_BOUND` when a binding
/// does; the detail names the return and what keeps it.
pub fn guard_return(
    returned: &Price,
    stored: &[entity::price::Model],
    unit: &BTreeSet<Uuid>,
    bound: &BTreeSet<Uuid>,
) -> Result<(), ApprovalError> {
    if named_by_pending(stored, returned.id, unit) {
        return Err(refuse_return(returned, Hold::Pending));
    }
    if bound.contains(&returned.id) {
        return Err(refuse_return(returned, Hold::Binding));
    }
    Ok(())
}
/// Whether a pending change that is not one of the rows of `unit` names the price.
fn named_by_pending(stored: &[entity::price::Model], named: Uuid, unit: &BTreeSet<Uuid>) -> bool {
    stored.iter().any(|row| {
        !unit.contains(&row.id)
            && row.target_price_id == Some(named)
            && row.state == PriceState::Pending.as_str()
    })
}
/// The guards of the `cancel` and `end` rows of one unit (D-520, D-521): at their door, at submit and
/// again at apply. What they all read of the entry is gathered once.
///
/// A cancel names an approved price that has not started, that no other pending change names
/// and that no binding names. Its `keep_for_bound` mark is not the test: the apply sets it on the
/// price before every `new` price, whether or not anyone holds it (D-520 amended). An end names an
/// approved price that has not ended by today and that no other pending change names; its new
/// end is after today, after the price's start and no later than its current end.
///
/// A pair's return is not cancelled while its temporary price stands (D-566): an approved temporary
/// price that ends on the return's start, that no `end` names (an applied one, or one of the unit: an
/// operator's end frees the return, and its cancel then records that nothing comes back there), and
/// that no cancel of the unit names. The detail names the ways out that work.
///
/// An end's current end is read as the unit's cancels leave the chain (D-566): a price may end after
/// a start that the same unit cancels. What a unit does to an operator's stop is judged after the
/// settlement ([`guard_stops`]); the door, which does not know the unit, does not judge that.
pub struct Guards<'a> {
    /// The entry's approved prices as the unit's own prices leave them.
    chain: &'a [Price],
    /// Every row of the entry.
    stored: &'a [entity::price::Model],
    /// `chain` without the prices the unit cancels.
    standing: Vec<Price>,
    /// The unit's cancels, each with its row.
    cancels: Vec<(Uuid, Uuid)>,
    /// The rows of the unit's changes.
    changes: BTreeSet<Uuid>,
    /// The prices that an applied `end`, or one of the unit, names.
    ended: BTreeSet<Uuid>,
    /// The operators' records that an end of the unit is judged against ([`records_of_cancels`]).
    records: Records,
    today: Date,
    stage: Stage,
}
impl<'a> Guards<'a> {
    /// `unit` are the changes published together, and `proposed` the prices published with them; the
    /// door, which does not know the unit, passes the entry's draft changes and no price.
    #[must_use]
    pub fn new(
        chain: &'a [Price],
        stored: &'a [entity::price::Model],
        proposed: &[Price],
        unit: &[Change],
        today: Date,
        stage: Stage,
    ) -> Self {
        let cancels: Vec<(Uuid, Uuid)> = cancels(unit).collect();
        let applied = stored
            .iter()
            .filter(|m| m.state == PriceState::Approved.as_str() && ends(m))
            .filter_map(|m| m.target_price_id);
        Self {
            chain,
            stored,
            standing: chain
                .iter()
                .filter(|p| !cancels.iter().any(|(target, _)| *target == p.id))
                .cloned()
                .collect(),
            cancels,
            changes: unit.iter().map(Change::id).collect(),
            ended: unit
                .iter()
                .filter(|c| c.end().is_some())
                .map(Change::target)
                .chain(applied)
                .collect(),
            records: records_of_cancels(stored, unit, proposed),
            today,
            stage,
        }
    }
    /// The chain an end of `target` is judged against: without what the unit cancels, and `target`
    /// with the window that the settlement reads for it (D-566, amends D-521).
    fn against(&self, target: Uuid) -> Vec<Price> {
        let (cancels, records) = (&self.cancels, &self.records);
        price_settle::without_removed(self.chain, cancels, target, records, self.today)
    }
    /// The current end of approved price `target` as the unit's cancels leave the chain: its first
    /// recorded end after its start or the next start that stays, the earlier of the two.
    #[must_use]
    pub fn current_end(&self, target: Uuid) -> Option<Date> {
        let against = self.against(target);
        let price = against.iter().find(|p| p.id == target)?;
        price::current_end(&against, price)
    }
    /// Judge one change. `bound` says whether a consumer's binding names its price.
    /// # Errors
    /// A cancel: `PRICE_NOT_SCHEDULED` (not approved, or started; `PRICE_ALREADY_STARTED` at
    /// [`Stage::Apply`]), `PRICE_CHANGE_PENDING`, `PRICE_BOUND` (a binding names it),
    /// `TEMPORARY_PRICE_FIXED` (the return of a temporary price that stands). An end:
    /// `PRICE_ALREADY_ENDED` (not approved, or ended), `PRICE_CHANGE_PENDING`, `END_DATE_INVALID`.
    pub fn change(&self, change: &Change, bound: bool) -> Result<(), ApprovalError> {
        let named = change.target();
        let refuse = |code: &'static str| invalid(code, format!("price {named}"));
        let target = self
            .chain
            .iter()
            .find(|row| row.id == named && row.state == PriceState::Approved);
        let pending = named_by_pending(self.stored, named, &self.changes);
        match *change {
            Change::Cancel { .. } => {
                let target = target.ok_or_else(|| refuse("PRICE_NOT_SCHEDULED"))?;
                if target.effective_from <= self.today {
                    return Err(refuse(match self.stage {
                        Stage::Judge => "PRICE_NOT_SCHEDULED",
                        Stage::Apply => "PRICE_ALREADY_STARTED",
                    }));
                }
                if pending {
                    return Err(refuse("PRICE_CHANGE_PENDING"));
                }
                if bound {
                    return Err(refuse("PRICE_BOUND"));
                }
                match price_settle::held_by_temporary(target, &self.standing, &self.ended) {
                    Some(promo) => Err(told(
                        "TEMPORARY_PRICE_FIXED",
                        held(target, promo, self, self.today),
                    )),
                    None => Ok(()),
                }
            }
            Change::End { end, .. } => {
                if target.is_none_or(|t| t.effective_to.is_some_and(|end| end <= self.today)) {
                    return Err(refuse("PRICE_ALREADY_ENDED"));
                }
                if pending {
                    return Err(refuse("PRICE_CHANGE_PENDING"));
                }
                if end <= self.today {
                    return Err(refuse("END_DATE_INVALID"));
                }
                price::end_price(&self.against(named), named, end)
                    .map(|_| ())
                    .map_err(|error| rule(error, named))
            }
        }
    }
}

/// The detail of `TEMPORARY_PRICE_FIXED` for the cancel of `returned`, which ends temporary price
/// `promo` (D-566): what it is, and only the ways out that work today. A price on its day takes its
/// place unless that day is inside another temporary window (D-406); the cancel of the temporary
/// price takes the return with it unless that price has started, another pending change names it,
/// or another temporary price that stays ends on that day too; an end of the temporary price
/// (D-521), in the same unit or before it, frees the return, whose cancel then leaves its day empty,
/// unless another pending change names that price, it has ended, or another temporary price that
/// no operator ended ends on that day too. `guards` are those of the unit.
fn held(returned: &Price, promo: &Price, guards: &Guards<'_>, today: Date) -> String {
    let (chain, stored, unit) = (&guards.standing, guards.stored, &guards.changes);
    let (id, day, temporary) = (returned.id, returned.effective_from, promo.id);
    let what = format!(
        "price {id} is the return of temporary price {temporary} and ends it on {day}, so it is \
         not cancelled alone"
    );
    let kind = if returned.eligibility == Eligibility::All {
        "an ordinary price with eligibility all"
    } else {
        "an ordinary price"
    };
    let pending = named_by_pending(stored, temporary, unit);
    // The other temporary prices that end on the return's day: each of them keeps it too.
    let others: Vec<&Price> = chain
        .iter()
        .filter(|t| {
            t.id != temporary
                && t.state == PriceState::Approved
                && t.price_book_entry_id == returned.price_book_entry_id
                && t.dim_value == returned.dim_value
                && t.temporary_until == Some(day)
        })
        .collect();
    let ways = [
        (
            !price::start_held_by_window(returned, chain),
            format!("schedule {kind} that starts on {day}, which takes its place"),
        ),
        (
            promo.effective_from > today && !pending && others.is_empty(),
            format!("cancel temporary price {temporary}, which takes this price with it"),
        ),
        (
            !pending
                && promo.effective_to.is_none_or(|end| end > today)
                && others.iter().all(|t| guards.ended.contains(&t.id)),
            format!(
                "end temporary price {temporary} on {day} or earlier, in this unit or before it, \
                 and then cancel this price"
            ),
        ),
    ];
    let open: Vec<String> = ways
        .into_iter()
        .filter_map(|(works, way)| works.then_some(way))
        .collect();
    if open.is_empty() {
        format!("{what}: it stays while that temporary price stands")
    } else {
        format!("{what}: {}", open.join(", or "))
    }
}

/// The stops that a unit lifts, each with what the check saw, the earliest first (D-566): what
/// [`guard_stops`] refuses. `prices` are the entry's approved prices before the unit and the unit's own,
/// `records` the unit's ([`records`]) and `settled` what it leaves.
#[must_use]
pub fn lifted_stops(
    prices: EntryPrices<'_>,
    changes: &[Change],
    records: &Records,
    settled: &Settled,
    today: Date,
) -> Vec<(Stop, Paid)> {
    price_settle::lifted(
        prices.approved,
        &settled.chain,
        &records.held,
        &own_prices(prices),
        &cancels(changes).map(|(target, _)| target).collect(),
        &records.lines,
        today,
    )
}
/// The unit's own prices, without its returns.
fn own_prices(prices: EntryPrices<'_>) -> BTreeSet<Uuid> {
    prices
        .proposed
        .iter()
        .filter(|p| p.return_of_price_id.is_none())
        .map(|p| p.id)
        .collect()
}
/// The refusal of a unit that lifts an operator's stop (D-566): 400 `PAIR_RETURN_STOPPED` at submit,
/// 409 `APPLY_REFUSED` naming it at apply. `prices` are the entry's approved prices before the unit
/// and the unit's own, `records` the unit's ([`records`]), `settled` what it leaves, `lifted` the stops
/// that it lifts ([`lifted_stops`]) and `guards` its guards. `last` are the guards that a unit passes after
/// this one, on what a settlement leaves: a way out must pass them too.
///
/// A unit lifts a stop when, on a day that the stop covers, new sales or the holders of a price that
/// stands pay a price that the unit does not publish, where they paid nothing before, or the stopped
/// money where they paid another price ([`price_settle::lifted`]). One unit that ends a return and
/// cancels the temporary price that holds it takes that end away too. The detail says what the stop
/// is and what the unit would change, and offers a way out only when the same unit with it passes
/// the guards and this check and keeps what was paid, but for the unit's own prices (`way_out`);
/// otherwise it says what stays, and why.
/// # Errors
/// `PAIR_RETURN_STOPPED`.
pub fn guard_stops(
    prices: EntryPrices<'_>,
    changes: &[Change],
    (records, settled): (&Records, &Settled),
    lifted: &[(Stop, Paid)],
    guards: &Guards<'_>,
    fits: impl Fn(&Price, &Price) -> bool,
    last: impl Fn(&Settled) -> Result<(), ApprovalError>,
) -> Result<(), ApprovalError> {
    let stored = guards.stored;
    if let Some((stop, paid)) = lifted.first() {
        let unit = Judging {
            prices,
            changes,
            stored,
            records,
            settled,
            guards,
            own: own_prices(prices),
        };
        let detail = format!(
            "{}: with this unit, {}; {}",
            stop_words(stop, stored),
            paid_words(paid),
            way_out(&unit, lifted, &fits, &last)
        );
        return Err(told(RETURN_STOPPED, detail));
    }
    // An end of a return whose temporary prices the unit cancels, which takes that return away.
    for change in changes {
        let Change::End { target, end, .. } = *change else {
            continue;
        };
        let held = |r: &Price| {
            settled
                .chain
                .iter()
                .any(|t| t.dim_value == r.dim_value && t.temporary_until == Some(r.effective_from))
        };
        let taken = settled.gone.iter().map(|(r, _)| r);
        if !taken
            .filter(|r| settled.taken.contains(&r.id))
            .any(|r| r.id == target && !held(r))
        {
            continue;
        }
        let promo = stored
            .iter()
            .find(|m| m.id == target)
            .and_then(|m| m.paired_price_id)
            .map_or_else(
                || "a temporary price".to_owned(),
                |t| format!("temporary price {t}"),
            );
        // The unit without that end leaves the same chain, which lifts no stop either: the end of
        // a return that goes counts for nothing.
        let detail = format!(
            "this unit ends return {target} on {end} and cancels {promo}, which takes that return \
             and its end with it; publish it without the end of return {target}, or without the \
             cancel"
        );
        return Err(told(RETURN_STOPPED, detail));
    }
    Ok(())
}
/// One unit as [`guard_stops`] judges it.
struct Judging<'a> {
    prices: EntryPrices<'a>,
    changes: &'a [Change],
    stored: &'a [entity::price::Model],
    records: &'a Records,
    settled: &'a Settled,
    guards: &'a Guards<'a>,
    /// The unit's own prices, without the returns it builds.
    own: BTreeSet<Uuid>,
}
/// The way out of `PAIR_RETURN_STOPPED` for a unit that lifts the stops of `lifted`, each with what
/// the check saw (D-566), in the words of the detail. For each stop the candidates are an end of the
/// stopped money on the stop's day and an end of the price that would sell instead on the day that
/// the check saw it, unless the unit cancels or ends that price; each goes through the guards of an
/// end in this unit. The same unit with one
/// candidate per stop goes through the same settlement and check ([`ways`]: at most [`WAYS_OUT`] of
/// them, each once), and it is offered when no stop is
/// lifted and every payer keeps what it paid before the unit on the stops' days, or moves there onto a
/// price of the unit's own, and, on other days,
/// what it paid before or what the unit alone leaves it ([`price_settle::departs`]), and when the
/// guards that the unit passes after this check pass with it too (`last`): of the returns that go, and
/// of the links of a usage chain. Otherwise the detail says that the prices the unit cancels stay, and
/// why: the refusal of an end, the payer that the check saw, the refusal of a later guard, or the unit's
/// own end of that price.
fn way_out(
    unit: &Judging<'_>,
    lifted: &[(Stop, Paid)],
    fits: &impl Fn(&Price, &Price) -> bool,
    last: &impl Fn(&Settled) -> Result<(), ApprovalError>,
) -> String {
    let today = unit.guards.today;
    let mut why: Option<String> = None;
    let mut choices: Vec<Ends> = Vec::new();
    for (stop, paid) in lifted {
        // The stopped money on the stop's day, and the price that would sell instead from the day
        // that the check saw it.
        let mut targets = vec![(stop.restores, stop.at)];
        if let Some(now) = paid.now
            && !targets.contains(&(now, paid.day))
        {
            targets.push((now, paid.day));
        }
        let mut passing = Vec::new();
        for (target, on) in targets {
            // A price that the unit cancels or ends is no candidate.
            if let Some(change) = unit.changes.iter().find(|c| c.target() == target) {
                if let Some(end) = change.end() {
                    why.get_or_insert_with(|| {
                        format!(
                            "{} would pay price {target} from {}, after the end on {end} that \
                             this unit gives it",
                            payer_words(paid),
                            paid.day
                        )
                    });
                }
                continue;
            }
            let end = Change::End {
                id: Uuid::nil(),
                target,
                end: on,
            };
            match unit.guards.change(&end, false) {
                Ok(()) => passing.push((target, on)),
                Err(refused) => {
                    why.get_or_insert_with(|| refused_end(unit.guards, target, on, refused));
                }
            }
        }
        if passing.is_empty() {
            return stays(
                unit,
                why.as_deref().unwrap_or("no end in this unit keeps it"),
            );
        }
        choices.push(passing);
    }
    let (ways, more) = ways(&choices);
    let mut tried: Option<(Ends, String)> = None;
    for ends in ways.iter().cloned() {
        let mut with = unit.changes.to_vec();
        with.extend(ends.iter().map(|(target, end)| Change::End {
            id: Uuid::nil(),
            target: *target,
            end: *end,
        }));
        let candidate = preview(unit.prices, &with, unit.stored, today, fits);
        let lines = &unit.records.lines;
        let stops: Vec<Stop> = lifted.iter().map(|(stop, _)| stop.clone()).collect();
        let dims: BTreeSet<Option<&str>> = stops.iter().map(|s| s.dim_value.as_deref()).collect();
        // The ends cancel nothing, so the unit's own changes say which prices it cancels.
        let failure = lifted_stops(unit.prices, unit.changes, unit.records, &candidate, today)
            .into_iter()
            .next()
            .map(|(_, paid)| paid)
            .or_else(|| {
                dims.into_iter().find_map(|dim| {
                    let states = (
                        unit.prices.approved,
                        &unit.settled.chain[..],
                        &candidate.chain[..],
                    );
                    price_settle::departs(states, dim, &stops, &unit.own, lines, today)
                })
            })
            .map(|paid| paid_words(&paid))
            .or_else(|| last(&candidate).err().map(refused_words));
        match failure {
            None => return format!("publish the cancel together with {}", ends_words(&ends)),
            Some(why) => {
                tried.get_or_insert((ends, why));
            }
        }
    }
    let Some((ends, why)) = tried else {
        return stays(unit, "no end in this unit keeps it");
    };
    stays(unit, &tried_words(&ends, &why, more.then_some(ways.len())))
}
/// Why the first way out that was tried is none, in the words of the detail, and, when the search
/// stopped at the limit after `cut` ways out with more left, that it stopped looking.
fn tried_words(ends: &[(Uuid, Date)], why: &str, cut: Option<usize>) -> String {
    let words = format!("with {}, {why}", ends_words(ends));
    match cut {
        Some(tried) => format!("{words}; only the first {tried} ways out were tried"),
        None => words,
    }
}
/// The most different ways out of `PAIR_RETURN_STOPPED` that a refusal tries (D-566): each one goes
/// through a settlement and the check.
const WAYS_OUT: usize = 8;
/// The most combinations of candidates that a refusal reads to find them: when stops share the prices
/// of their candidates, many combinations give the same ends.
const COMBINATIONS_READ: usize = 1_024;
/// The ways out to try for `choices`, in the order of [`combinations`]: at most [`WAYS_OUT`], each
/// once, whatever the order of its ends, among the first [`COMBINATIONS_READ`] combinations. With
/// whether a combination is left that was not tried.
fn ways(choices: &[Ends]) -> (Vec<Ends>, bool) {
    let (mut ways, mut seen) = (Vec::new(), BTreeSet::new());
    let mut all = combinations(choices);
    for ends in all.by_ref().take(COMBINATIONS_READ) {
        let mut same = ends.clone();
        same.sort_unstable();
        if !seen.insert(same) {
            continue;
        }
        if ways.len() == WAYS_OUT {
            return (ways, true);
        }
        ways.push(ends);
    }
    let more = all.next().is_some();
    (ways, more)
}
/// The words of a refusal that a detail quotes: its own detail, after its code when that detail does
/// not explain itself.
fn refused_words(refused: ApprovalError) -> String {
    match refused {
        ApprovalError::InvalidSubmit {
            detail,
            explains: true,
            ..
        } => detail,
        ApprovalError::InvalidSubmit { code, detail, .. } => {
            format!("the unit is refused {code}: {detail}")
        }
        other => other.to_string(),
    }
}
/// Ends that a way out adds to a unit: each price with its new end.
type Ends = Vec<(Uuid, Date)>;
/// Every way to take one item of each of `choices`, none of them empty, in their order: built as it is
/// asked for, so a unit that lifts many stops builds only the few that are tried.
fn combinations(choices: &[Ends]) -> impl Iterator<Item = Ends> + '_ {
    (0_usize..).map_while(move |at| {
        // The digits of `at`, the last choice the fastest.
        let mut rest = at;
        let mut picked = Vec::with_capacity(choices.len());
        for choice in choices.iter().rev() {
            picked.push(*choice.get(rest % choice.len().max(1))?);
            rest /= choice.len();
        }
        if rest > 0 {
            return None;
        }
        let mut ends = Ends::new();
        for (target, end) in picked.into_iter().rev() {
            // Two stops on one price take its earlier end, which covers the days of both.
            match ends.iter_mut().find(|(t, _)| *t == target) {
                Some(same) => same.1 = same.1.min(end),
                None => ends.push((target, end)),
            }
        }
        Some(ends)
    })
}
/// "an end of price X on D", for each end, with "and" between them.
fn ends_words(ends: &[(Uuid, Date)]) -> String {
    ends.iter()
        .map(|(target, end)| format!("an end of price {target} on {end}"))
        .collect::<Vec<_>>()
        .join(" and ")
}
/// Why an end of `target` on `end` is no way out: the code of its refusal and, for an end after the
/// price's current end in this unit, that end.
fn refused_end(guards: &Guards<'_>, target: Uuid, end: Date, refused: ApprovalError) -> String {
    let code = match refused {
        ApprovalError::InvalidSubmit { code, .. } => code,
        other => other.code(),
    };
    let current = guards.current_end(target).filter(|current| *current < end);
    match current {
        Some(current) => format!(
            "an end of price {target} on {end} is refused {code}: price {target} ends on {current}, \
             before that day"
        ),
        None => format!("an end of price {target} on {end} is refused {code}"),
    }
}
/// What stays when no way out exists: the prices the unit cancels, and `why`.
fn stays(unit: &Judging<'_>, why: &str) -> String {
    let cancelled: Vec<&Price> = unit
        .changes
        .iter()
        .filter(|c| c.end().is_none())
        .filter_map(|c| unit.prices.approved.iter().find(|p| p.id == c.target()))
        .filter(|p| p.return_of_price_id.is_none())
        .collect();
    let what = match cancelled.as_slice() {
        [] => "the chain stays as it is".to_owned(),
        [one] if one.temporary_until.is_some() => format!("temporary price {} stays", one.id),
        [one] => format!("price {} stays", one.id),
        many => format!(
            "prices {} stay",
            many.iter()
                .map(|p| p.id.to_string())
                .collect::<Vec<_>>()
                .join(" and ")
        ),
    };
    format!("{what}: {why}")
}
/// What an operator's stop is, in the words of `PAIR_RETURN_STOPPED` (D-566).
fn stop_words(stop: &price_settle::Stop, stored: &[entity::price::Model]) -> String {
    let promo = stored
        .iter()
        .find(|m| m.id == stop.back)
        .and_then(|m| m.paired_price_id)
        .map_or_else(String::new, |t| format!(" of temporary price {t}"));
    if stop.ended {
        format!(
            "an operator ended return {}{promo} on {}",
            stop.back, stop.at
        )
    } else {
        format!(
            "an operator cancelled return {}{promo}, which was to start on {}",
            stop.back, stop.from
        )
    }
}
/// Who pays, in the words of `PAIR_RETURN_STOPPED` (D-566).
fn payer_words(paid: &price_settle::Paid) -> String {
    paid.holders.map_or_else(
        || "new sales".to_owned(),
        |h| format!("subscriptions pinned on price {h}"),
    )
}
/// What subscriptions would pay, in the words of `PAIR_RETURN_STOPPED` (D-566).
fn paid_words(paid: &price_settle::Paid) -> String {
    let who = payer_words(paid);
    let what = |p: Option<Uuid>| p.map_or_else(|| "nothing".to_owned(), |p| format!("price {p}"));
    format!(
        "{who} would pay {} from {}, where they pay {} now",
        what(paid.now),
        paid.day,
        what(paid.was)
    )
}

#[async_trait::async_trait]
impl<'a> ApprovalSubject<DbTx<'a>> for PricesSubject {
    fn kind(&self) -> &'static str {
        KIND_PRICES
    }
    fn ref_type(&self) -> &'static str {
        REF_TYPE
    }
    /// The prices, their pair partners, and each price's chain predecessor on its new start.
    async fn collect(&self, tx: &DbTx<'a>, ids: &[Uuid]) -> Result<Vec<ItemRef>, ApprovalError> {
        // The asked prices once, then only the partners they name that were not asked (PS-39).
        let mut models = self.load_all(tx, ids.iter().copied()).await?;
        let asked: BTreeSet<Uuid> = models.iter().map(|m| m.id).collect();
        let partners: BTreeSet<Uuid> = models
            .iter()
            .filter_map(|m| m.paired_price_id)
            .filter(|partner| !asked.contains(partner))
            .collect();
        models.extend(self.load_all(tx, partners).await?);
        models.sort_by_key(|m| m.id);
        let mut items = Vec::new();
        let grouped = by_entry(models);
        self.review(tx, &grouped.keys().copied().collect()).await?;
        // Each entry's book currency, read once per book: every price decodes as every read of a
        // price decodes it, with its stored currency checked against its book's.
        let mut currencies: BTreeMap<Uuid, String> = BTreeMap::new();
        for (price_book_entry_id, prices) in grouped {
            let unit: BTreeSet<Uuid> = prices.iter().map(|m| m.id).collect();
            let entry =
                price_book_entry_repo::find(tx, &self.scope(), self.tenant_id, price_book_entry_id)
                    .await
                    .map_err(storage)?
                    .ok_or_else(|| {
                        invalid("ENTRY_NOT_FOUND", format!("entry {price_book_entry_id}"))
                    })?;
            let model = price_book_entry_repo::model_of(&entry).map_err(storage)?;
            let currency: &str = match currencies.entry(entry.book_id) {
                std::collections::btree_map::Entry::Occupied(known) => known.into_mut(),
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let book = book_repo::find(tx, &self.scope(), self.tenant_id, entry.book_id)
                        .await
                        .map_err(storage)?
                        .ok_or_else(|| {
                            storage(RepoError::CorruptRow(format!(
                                "entry {} has no book",
                                entry.id
                            )))
                        })?;
                    slot.insert(book.currency)
                }
            };
            let stored =
                price_repo::for_entry(tx, &self.scope(), self.tenant_id, price_book_entry_id)
                    .await
                    .map_err(storage)?;
            let approved: Vec<Price> = stored
                .iter()
                .filter(|m| {
                    m.state == PriceState::Approved.as_str()
                        && price_repo::is_price(m)
                        && !unit.contains(&m.id)
                })
                .map(|m| price_repo::in_book(m, model, currency))
                .collect::<Result<_, _>>()
                .map_err(storage)?;
            let sets: Vec<&entity::price::Model> =
                prices.iter().filter(|m| price_repo::is_price(m)).collect();
            let drafts = sets
                .iter()
                .map(|m| price_repo::in_book(m, model, currency))
                .collect::<Result<Vec<_>, _>>()
                .map_err(storage)?;
            let proposed = price::shift_selection(&drafts, self.common_effective_date)
                .map_err(|e| rule(e, price_book_entry_id))?;
            let mut changes = Vec::new();
            for m in &prices {
                if let Some(change) = Change::of(m).map_err(storage)? {
                    changes.push((m, change));
                }
            }
            // D-566: what the apply would leave, read as the apply reads it: the returns that go,
            // what each temporary price that lost its end gets, the ends that come back. Each
            // price's predecessor is read from that chain, with the returns back.
            let kind: ChargeKind = entry.charge_kind.parse().map_err(|_| {
                storage(RepoError::CorruptRow(format!(
                    "entry {} charge_kind",
                    entry.id
                )))
            })?;
            let settled = preview(
                EntryPrices {
                    approved: &approved,
                    proposed: &proposed,
                },
                &changes.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
                &stored,
                self.now.date(),
                |a: &Price, b: &Price| self.fits(kind, entry.sku_id, a, b),
            );
            let built: BTreeSet<Uuid> = settled
                .ends
                .iter()
                .filter_map(|e| e.returned.map(|(id, _)| id))
                .collect();
            for (m, r) in sets.iter().zip(&proposed) {
                let predecessor = price::in_force_before(&settled.chain, r);
                let mut content = after(r, m.note.as_deref());
                effects(&mut content, r.id, None, &settled);
                items.push(ItemRef {
                    item_type: ITEM_TYPE.into(),
                    item_id: m.id,
                    created_by: m.created_by,
                    before: predecessor.map(|p| before_of(p, &built)),
                    after: content,
                });
            }
            // D-520, D-521: a change shows the price it names as `before`, and what it asks.
            for (m, change) in changes {
                let mut content = change_after(m, &change);
                effects(&mut content, m.id, Some(change.target()), &settled);
                items.push(ItemRef {
                    item_type: ITEM_TYPE.into(),
                    item_id: m.id,
                    created_by: m.created_by,
                    before: approved
                        .iter()
                        .find(|r| r.id == change.target())
                        .map(before),
                    after: content,
                });
            }
        }
        Ok(items)
    }
    /// Drafts only, whole pairs only, one book, and the pure rules against the current chains.
    async fn validate_submit(&self, tx: &DbTx<'a>, items: &[ItemRef]) -> Result<(), ApprovalError> {
        let ids: BTreeSet<Uuid> = items.iter().map(|i| i.item_id).collect();
        let models = self.load_all(tx, ids.iter().copied()).await?;
        for m in &models {
            if m.state != PriceState::Draft.as_str() || m.pending_unit_id.is_some() {
                return Err(invalid("PRICE_NOT_DRAFT", format!("price {}", m.id)));
            }
            if m.paired_price_id.is_some_and(|p| !ids.contains(&p)) {
                return Err(invalid("PAIR_SPLIT", format!("price {}", m.id)));
            }
        }
        let mut stops = StopsTold::default();
        for (price_book_entry_id, prices) in by_entry(models) {
            let judged = self
                .judge(
                    tx,
                    price_book_entry_id,
                    &prices,
                    self.common_effective_date,
                    Stage::Judge,
                )
                .await;
            stops.keep(judged)?;
        }
        stops.told()
    }
    /// Conditional ownership in ascending price id; a lost write refuses the whole submit.
    async fn lock(
        &self,
        tx: &DbTx<'a>,
        unit_id: Uuid,
        items: &[ItemRef],
    ) -> Result<(), ApprovalError> {
        for m in self.load_all(tx, items.iter().map(|i| i.item_id)).await? {
            if !price_repo::try_lock(tx, &self.scope(), self.tenant_id, m.id, unit_id, m.version)
                .await
                .map_err(storage)?
            {
                return Err(ApprovalError::Locked {
                    item_type: ITEM_TYPE.into(),
                    item_id: m.id,
                });
            }
        }
        Ok(())
    }
    fn snapshot(&self, items: &[ItemRef], common_effective_date: Option<Date>) -> Value {
        let (plans, descriptors) = {
            let r = self.review.lock().unwrap_or_else(PoisonError::into_inner);
            (r.plans.clone(), r.descriptors.clone())
        };
        json!({
            "meter_evidence": self.meter_observations.audit(),
            "book_id": self.book_id,
            "common_effective_date": common_effective_date.map(date),
            "prices": items
                .iter()
                .map(|i| json!({"price_id": i.item_id, "before": i.before, "after": i.after}))
                .collect::<Vec<_>>(),
            "added_partner": self.added_partner,
            "impact": impact_of(items.len(), entries_of(items).len(), &plans),
            "descriptors": descriptors,
            "computed_at": self
                .now
                .format(&time::format_description::well_known::Rfc3339)
                .ok(),
        })
    }
    /// Re-judge every touched chain, then cancel the prices the unit removes, write the returns it
    /// builds, approve its own prices and store every window that moved (D-520, D-521, D-566), with
    /// the `keep_for_bound` marks; any refusal rolls the whole unit back as `APPLY_REFUSED`. The
    /// prices outside the unit whose window or state moved are kept for the event
    /// ([`Self::moved`]).
    async fn apply(
        &self,
        tx: &DbTx<'a>,
        unit: &Unit,
        items: &[ItemRef],
    ) -> Result<(), ApprovalError> {
        self.moved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let models = self.load_all(tx, items.iter().map(|i| i.item_id)).await?;
        if let Some(m) = models
            .iter()
            .find(|m| m.pending_unit_id != Some(unit.id) || m.state != PriceState::Pending.as_str())
        {
            return Err(ApprovalError::ApplyRefused {
                code: "PRICE_NOT_PENDING",
                detail: format!("price {}", m.id),
            });
        }
        let mut moved = BTreeSet::new();
        let mut stops = StopsTold::default();
        // Entries in ascending id: two batches over the same entries meet in one order.
        for (price_book_entry_id, prices) in by_entry(models) {
            let judged = self
                .judge(
                    tx,
                    price_book_entry_id,
                    &prices,
                    unit.common_effective_date,
                    Stage::Apply,
                )
                .await;
            let Some(judged) = stops.keep(judged).map_err(applied)? else {
                continue;
            };
            let normalised = |id: Uuid| judged.chain.iter().find(|c| c.id == id);
            // The current predecessor of EVERY `new` price of a touched chain binds renewals,
            // whether the `new` price is in this unit or was approved earlier and a price of this
            // unit now sits in front of it, or a price this unit cancels no longer does. A mark
            // is never cleared.
            let mut keep = BTreeSet::new();
            for c in judged.chain.iter().filter(|c| {
                c.eligibility == Eligibility::New && judged.touched.contains(&c.dim_value)
            }) {
                if let Some(predecessor) = price::in_force_before(&judged.chain, c) {
                    keep.insert(predecessor.id);
                }
            }
            self.remove_approved(tx, unit.id, &judged, &mut moved)
                .await?;
            let stamp = approval_stamp(&judged.stored, self.now);
            self.insert_returns(tx, (unit.id, stamp), &judged, &keep, &mut moved)
                .await?;
            let window = |id: Uuid, kept: bool| {
                normalised(id).map(|c| price_repo::Window {
                    effective_to: c.effective_to,
                    closed_explicitly: c.closed_explicitly,
                    paired_price_id: c.paired_price_id,
                    keep_for_bound: kept || keep.contains(&id),
                })
            };
            for r in &judged.proposed {
                // The unit's own return that a price of the unit displaces, or that goes with a
                // price the unit cancels, is never approved (D-566).
                if judged.gone.contains(&r.id) {
                    price_repo::displace_pending(
                        tx,
                        &self.scope(),
                        self.tenant_id,
                        r.id,
                        unit.id,
                        self.now,
                    )
                    .await
                    .map_err(storage)?;
                    continue;
                }
                price_repo::approve(
                    tx,
                    &self.scope(),
                    self.tenant_id,
                    r.id,
                    unit.id,
                    price_repo::Approval {
                        effective_from: r.effective_from,
                        temporary_until: r.temporary_until,
                        window: window(r.id, false).ok_or_else(|| {
                            ApprovalError::Store(format!("price {} is not in its chain", r.id))
                        })?,
                    },
                    stamp,
                )
                .await
                .map_err(storage)?;
            }
            // Every price outside the unit whose window the unit moved, in one write each: a
            // predecessor it closed or opened, a price it ended (D-521), one that got its recorded
            // end back and a temporary price that names another return (D-566).
            let ended: BTreeSet<Uuid> = judged
                .changes
                .iter()
                .filter(|c| c.end().is_some())
                .map(Change::target)
                .collect();
            for stored in judged
                .stored
                .iter()
                .filter(|m| m.state == PriceState::Approved.as_str() && price_repo::is_price(m))
            {
                let Some(now) = window(stored.id, stored.keep_for_bound) else {
                    continue;
                };
                // Only a moved end and an operator's end are news for the event; a new
                // `keep_for_bound` mark is not.
                if now.effective_to != stored.effective_to || ended.contains(&stored.id) {
                    moved.insert(stored.id);
                }
                if now != price_repo::Window::of(stored) {
                    price_repo::set_window(
                        tx,
                        &self.scope(),
                        self.tenant_id,
                        (stored.id, stored.version),
                        now,
                        self.now,
                    )
                    .await
                    .map_err(contended)?;
                }
            }
            // A change row is approved as it was written: it is the record of what the unit did,
            // and the approved-start index does not count it (D-520, D-521).
            for m in prices.iter().filter(|m| !price_repo::is_price(m)) {
                price_repo::approve(
                    tx,
                    &self.scope(),
                    self.tenant_id,
                    m.id,
                    unit.id,
                    price_repo::Approval {
                        effective_from: m.effective_from,
                        temporary_until: None,
                        window: price_repo::Window::of(m),
                    },
                    stamp,
                )
                .await
                .map_err(storage)?;
            }
        }
        stops.told().map_err(applied)?;
        *self.moved.lock().unwrap_or_else(PoisonError::into_inner) = moved;
        Ok(())
    }
    async fn unlock(
        &self,
        tx: &DbTx<'a>,
        unit: &Unit,
        items: &[ItemRef],
        approved: bool,
    ) -> Result<(), ApprovalError> {
        // D-566: apply cancelled the unit's own returns whose place its prices took or that went
        // with a price it cancelled, so they are not approved.
        let displaced: BTreeSet<Uuid> = if approved {
            self.load_all(tx, items.iter().map(|i| i.item_id))
                .await?
                .into_iter()
                .filter(|m| m.state == PriceState::Cancelled.as_str())
                .map(|m| m.id)
                .collect()
        } else {
            BTreeSet::new()
        };
        for item in items {
            let outcome = match (approved, self.release) {
                (true, _) if displaced.contains(&item.item_id) => price_repo::Unlock::Displaced,
                (true, _) => price_repo::Unlock::Approved,
                (false, Release::Draft) => price_repo::Unlock::Draft,
                (false, Release::Rejected) => price_repo::Unlock::Rejected,
            };
            price_repo::unlock(
                tx,
                &self.scope(),
                self.tenant_id,
                item.item_id,
                unit.id,
                outcome,
            )
            .await
            .map_err(|e| match e {
                RepoError::Conflict { .. } => {
                    ApprovalError::Store("price lock is not owned by this unit".into())
                }
                other => storage(other),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "prices_tests.rs"]
mod tests;
