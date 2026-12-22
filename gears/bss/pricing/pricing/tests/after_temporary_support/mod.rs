//! A price on the day a temporary price ends (D-566), through the doors, on either engine.
//!
//! One entry with a `region` dimension, its plan published so that `GET /resolve` says what each
//! chain sells on a day, and doors on a movable clock that starts on 2030-12-01. Every price goes
//! through its door and its unit. The fixture chain is [`World::earlier`] (P0, rate 10, from
//! 2031-01-01) and [`World::pair`] (P1, rate 5, `[2031-02-01, 2031-03-01)`, and its return R).
//!
//! "Main" in these tests is the code before D-566, whose answers and stored rows they compare with.
pub mod scenarios;
use crate::plan_support::{
    self, Catalog, Fixture,
    entry_support::{self, TestDsn, request},
};
use bss_pricing::domain::currency::CurrencyScales;
use bss_pricing::infra::clock::Clock;
use bss_pricing::infra::commercial_terms::wire;
use bss_pricing::infra::storage::repo::acceptance_repo;
use bss_products_sdk::models::SkuType;
use sea_orm::{ConnectionTrait, Database, Statement};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, AtomicUsize, Ordering},
};
use time::OffsetDateTime;
use toolkit_db::{DBProvider, DbError, secure::AccessScope};
use toolkit_security::SecurityContext;
use uuid::Uuid;

pub const PUBLISHED: &str = "gts.cf.core.events.event.v1~cf.bss.pricing.prices_published.v1~";
/// The temporary price's window: its start, its last day, its end and the day after.
pub const START: &str = "2031-02-01";
pub const EVE: &str = "2031-01-31";
pub const LAST: &str = "2031-02-28";
pub const END: &str = "2031-03-01";
pub const AFTER: &str = "2031-03-02";
/// The explicit end of an earlier price that ends after the temporary price does.
pub const LATER: &str = "2031-04-01";

/// The doors' clock: it stands still on the instant it was set to, unless it runs
/// ([`World::run_clock`]), when each read moves it on by `step` microseconds.
struct Movable {
    at: Mutex<OffsetDateTime>,
    step: AtomicI64,
}
impl Clock for Movable {
    fn now(&self) -> OffsetDateTime {
        let mut at = self.at.lock().unwrap();
        *at += time::Duration::microseconds(self.step.load(Ordering::SeqCst));
        *at
    }
}
pub struct World {
    pub f: Fixture,
    pub entry: Uuid,
    pub book: Uuid,
    revision: Uuid,
    clock: Arc<Movable>,
    /// The registry the entries' SKUs live in.
    pub catalog: Arc<Catalog>,
    keys: AtomicUsize,
    /// What the database needs beside its DSN, for as long as the world lives.
    #[allow(dead_code, reason = "held for its drop")]
    guard: Option<Box<dyn std::any::Any>>,
}
pub type Answer = (u16, Value);
/// The rows of main that [`World::damage`] writes: the cancel of a return while its temporary price
/// stood, alone, or with an end of that temporary price after it or before it.
#[derive(Clone, Copy, Debug)]
pub enum Main {
    Cancel,
    CancelThenEnd,
    EndThenCancel,
}
/// One price of a `PricesPublished` event: its id, start, end and state.
pub type Listed = (String, String, Option<String>, String);

impl World {
    pub async fn on(db: DBProvider<DbError>, tenant: Uuid, dsn: TestDsn) -> Self {
        let clock = Arc::new(Movable {
            at: Mutex::new(stamp("2030-12-01")),
            step: AtomicI64::new(0),
        });
        let catalog = Arc::new(Catalog::default());
        let state =
            entry_support::state_with_clock(db.clone(), catalog.clone(), clock.clone()).await;
        let app = entry_support::app_for(state.clone(), tenant);
        let denied = app.clone();
        let ctx = entry_support::user_of(tenant);
        let f = Fixture {
            dsn,
            state,
            app,
            denied,
            ctx,
            db,
        };
        let (s, body, tag) = f
            .call("GET", "/dimension-keys", json!({}), None, None)
            .await;
        assert_eq!(s, 200, "{body}");
        let saved = f
            .call(
                "PUT",
                "/dimension-keys",
                json!({"items": [{"key": "region", "values": ["eu", "us"]}]}),
                Some(&tag),
                None,
            )
            .await;
        assert_eq!(saved.0, 200, "{saved:?}");
        let book = plan_support::book(&f, "eur").await;
        let sku = catalog.sku(SkuType::Recurring);
        catalog.version(sku, 1, "2020-01-01", catalog.content(sku));
        let (s, entry, _) = f
            .call(
                "POST",
                &format!("/price-books/{book}/entries"),
                json!({"sku_id": sku, "period": "month", "model": "per_unit", "dimension_key": "region"}),
                None,
                Some("entry"),
            )
            .await;
        assert_eq!(s, 201, "{entry}");
        let entry = plan_support::id_of(&entry["id"]);
        let (created, revision) = plan_support::plan(&f, "pro", book).await;
        plan_support::item(&f, revision, sku, Some(entry), "paid").await;
        plan_support::publish(&f, plan_support::id_of(&created["id"]), revision).await;
        let world = Self {
            f,
            entry,
            book,
            revision,
            clock,
            catalog,
            keys: AtomicUsize::new(0),
            guard: None,
        };
        world.quorum(0).await;
        world
    }

    /// Go on with a new entry of the same book: a usage SKU priced per package, whose successors
    /// are guarded (D-402). It is in no plan, so its chains are read from its rows
    /// ([`World::packages`]). Answers the SKU.
    pub async fn usage(&mut self) -> Uuid {
        let sku = self.catalog.sku(SkuType::Usage);
        let content = self.catalog.content(sku);
        self.catalog.version(sku, 1, "2020-01-01", content);
        let (s, entry) = self
            .post(
                &format!("/price-books/{}/entries", self.book),
                json!({
                    "sku_id": sku,
                    "model": "package",
                    "dimension_key": "region",
                    "usage_rating_policy": plan_support::entry_support::policy_support::input(),
                }),
            )
            .await;
        assert_eq!(s, 201, "{entry}");
        self.entry = plan_support::id_of(&entry["id"]);
        sku
    }

    /// Read `XTS`, a currency that ISO 4217 gives no scale, at `scale` from now on: the doors go on
    /// over a deployment whose table gives it that scale, with the same database and clock.
    pub async fn set_scale(&mut self, scale: u8) {
        let state = entry_support::state_with_clock(
            self.f.db.clone(),
            self.catalog.clone(),
            self.clock.clone(),
        )
        .await;
        let table = CurrencyScales::try_new([("XTS".to_owned(), scale)].into()).unwrap();
        let state = Arc::into_inner(state)
            .unwrap()
            .with_currency_scales(Arc::new(table));
        self.f.app = entry_support::app_for(Arc::new(state), self.f.ctx.subject_tenant_id());
    }
    /// Go on with a new entry of a new book in `XTS` ([`World::set_scale`]). It is in no plan, so its
    /// chain is read from its rows.
    pub async fn in_xts(&mut self) {
        self.book = plan_support::book_in(&self.f, "xts", "XTS").await;
        let sku = self.catalog.sku(SkuType::Recurring);
        let content = self.catalog.content(sku);
        self.catalog.version(sku, 1, "2020-01-01", content);
        let (s, entry) = self
            .post(
                &format!("/price-books/{}/entries", self.book),
                json!({"sku_id": sku, "period": "month", "model": "per_unit"}),
            )
            .await;
        assert_eq!(s, 201, "{entry}");
        self.entry = plan_support::id_of(&entry["id"]);
    }

    /// A draft of `size` units a package on the default chain of a usage entry: the temporary price
    /// or the price first, then the return when the builder made one.
    pub async fn package(&self, size: u32, from: &str, until: Option<&str>) -> Vec<String> {
        let mut body = json!({
            "price": {"package_size": size.to_string(), "package_price": "5"},
            "eligibility": "all",
            "effective_from": from,
        });
        if let Some(until) = until {
            body["temporary_until"] = json!(until);
        }
        let (s, b) = self
            .post(&format!("/price-book-entries/{}/prices", self.entry), body)
            .await;
        assert_eq!(s, 201, "{b}");
        ids(&b)
    }

    /// The default chain of a usage entry: each approved price's package size, start and end.
    pub async fn packages(&self) -> Vec<String> {
        let mut rows: Vec<Value> = self
            .rows()
            .await
            .into_iter()
            .filter(|r| r["state"] == "approved" && r["change_kind"] == "set")
            .collect();
        rows.sort_by_key(|r| text(&r["effective_from"]));
        rows.iter()
            .map(|r| {
                format!(
                    "{} from {} to {}",
                    r["price_json"]["package_size"].as_str().unwrap(),
                    text(&r["effective_from"]),
                    r["effective_to"].as_str().unwrap_or("-"),
                )
            })
            .collect()
    }

    #[allow(dead_code, reason = "only the binary over Postgres holds its database")]
    pub fn holding(mut self, guard: impl std::any::Any) -> Self {
        self.guard = Some(Box::new(guard));
        self
    }

    pub fn set_day(&self, day: &str) {
        *self.clock.at.lock().unwrap() = stamp(day);
    }
    /// Let the clock run: each read moves it on by one millisecond, so no two applies read one
    /// instant.
    pub fn run_clock(&self) {
        self.clock.step.store(1_000, Ordering::SeqCst);
    }
    /// Set the clock back by `minutes` on the same day, as a wall clock that a time server corrects.
    pub fn clock_back(&self, minutes: i64) {
        *self.clock.at.lock().unwrap() -= time::Duration::minutes(minutes);
    }

    pub async fn quorum(&self, quorum: u32) {
        let (_, _, tag) = self
            .f
            .call("GET", "/approval-policy", json!({}), None, None)
            .await;
        let body = json!({"quorum": quorum});
        let saved = self
            .f
            .call("PUT", "/approval-policy", body, Some(&tag), None)
            .await;
        assert_eq!(saved.0, 200, "{saved:?}");
    }

    pub async fn post(&self, path: &str, body: Value) -> Answer {
        let key = format!("k{}", self.keys.fetch_add(1, Ordering::SeqCst));
        let (s, b, _) = self.f.call("POST", path, body, None, Some(&key)).await;
        (s, b)
    }

    pub async fn patch(&self, id: &str, body: Value) -> Answer {
        let tag = format!("\"{}\"", self.row(id).await["version"]);
        let (s, b, _) = self
            .f
            .call("PATCH", &format!("/prices/{id}"), body, Some(&tag), None)
            .await;
        (s, b)
    }

    // ---------------------------------------------------------------- drafts

    /// The create door's answer for a price of `rate` from `from` on the chain `dim`.
    pub async fn try_draft(
        &self,
        dim: Option<&str>,
        rate: &str,
        from: &str,
        until: Option<&str>,
    ) -> Answer {
        self.try_price(dim, rate, (from, until), "all").await
    }

    /// The create door's answer for a price of `rate` over `[from, until)`, or from `from` on, for
    /// the subscriptions `eligibility` names.
    pub async fn try_price(
        &self,
        dim: Option<&str>,
        rate: &str,
        (from, until): (&str, Option<&str>),
        eligibility: &str,
    ) -> Answer {
        let mut body =
            json!({"price": {"rate": rate}, "eligibility": eligibility, "effective_from": from});
        if let Some(dim) = dim {
            body["dim_value"] = json!(dim);
        }
        if let Some(until) = until {
            body["temporary_until"] = json!(until);
        }
        self.post(&format!("/price-book-entries/{}/prices", self.entry), body)
            .await
    }

    pub async fn draft(&self, dim: Option<&str>, rate: &str, from: &str) -> String {
        let (s, b) = self.try_draft(dim, rate, from, None).await;
        assert_eq!(s, 201, "{b}");
        text(&b["items"][0]["id"])
    }

    /// The create door's answer for a price of rate 12 for new sales only, from `from`.
    pub async fn for_new(&self, from: &str) -> Answer {
        self.post(
            &format!("/price-book-entries/{}/prices", self.entry),
            json!({"price": {"rate": "12"}, "eligibility": "new", "effective_from": from}),
        )
        .await
    }

    /// A temporary draft's ids: the temporary price and, when the builder made one, its return.
    pub async fn temporary(
        &self,
        dim: Option<&str>,
        rate: &str,
        (from, until): (&str, &str),
    ) -> Vec<String> {
        let (s, b) = self.try_draft(dim, rate, from, Some(until)).await;
        assert_eq!(s, 201, "{b}");
        ids(&b)
    }

    /// A price of `rate` over `[from, until)`, or from `from` on, drafted and applied: its ids, the
    /// return last when there is one.
    pub async fn put(
        &self,
        dim: Option<&str>,
        rate: &str,
        from: &str,
        until: Option<&str>,
    ) -> Vec<String> {
        let (s, b) = self.try_draft(dim, rate, from, until).await;
        assert_eq!(s, 201, "{b}");
        let made = ids(&b);
        self.apply(&made.iter().map(String::as_str).collect::<Vec<_>>())
            .await;
        made
    }

    /// End an approved price explicitly (D-521) in a unit of its own.
    pub async fn close(&self, target: &str, on: &str) {
        let (s, b) = self
            .try_change(target, "end", json!({"effective_to": on}))
            .await;
        assert_eq!(s, 201, "{b}");
        self.apply(&[&text(&b["id"])]).await;
    }

    /// `POST /prices/{id}/cancel` or `/end`: the door's answer.
    pub async fn try_change(&self, target: &str, kind: &str, body: Value) -> Answer {
        self.post(&format!("/prices/{target}/{kind}"), body).await
    }

    /// Delete the drafts of `ids` that are still drafts, as their author does after a refusal.
    pub async fn discard(&self, ids: &[String]) {
        for id in ids {
            let rows = self.rows().await;
            // The delete of a pair's half takes its partner with it.
            let Some(row) = rows
                .iter()
                .find(|r| r["id"] == id.as_str() && r["state"] == "draft")
            else {
                continue;
            };
            let tag = format!("\"{}\"", row["version"]);
            let path = format!("/prices/{id}");
            let (s, b, _) = self
                .f
                .call("DELETE", &path, json!({}), Some(&tag), None)
                .await;
            assert_eq!(s, 204, "{b}");
        }
    }

    pub async fn cancel(&self, target: &str) -> String {
        let (s, b) = self.try_change(target, "cancel", json!({})).await;
        assert_eq!(s, 201, "{b}");
        text(&b["id"])
    }

    // ---------------------------------------------------------------- the unit

    pub async fn publish(&self, ids: &[&str]) -> Answer {
        self.post(
            &format!("/price-books/{}/publish-changes", self.book),
            json!({ "price_ids": ids }),
        )
        .await
    }

    /// Publish the drafts under quorum zero: applied at once. Answers the unit's id.
    pub async fn apply(&self, ids: &[&str]) -> String {
        let (s, b) = self.publish(ids).await;
        assert_eq!(s, 201, "{b}");
        assert_eq!(b["applied"], true, "{b}");
        text(&b["unit"]["id"])
    }

    /// Submit the drafts under quorum one: pending. Answers the unit.
    pub async fn submit(&self, ids: &[&str]) -> Value {
        self.quorum(1).await;
        let (s, b) = self.publish(ids).await;
        assert_eq!(s, 201, "{b}");
        assert_eq!(b["applied"], false, "{b}");
        self.quorum(0).await;
        b["unit"].clone()
    }

    pub async fn approve(&self, unit: &Value) -> Answer {
        self.approve_at(unit, 1).await
    }

    pub async fn approve_at(&self, unit: &Value, generation: i32) -> Answer {
        let key = format!("k{}", self.keys.fetch_add(1, Ordering::SeqCst));
        let reviewer: SecurityContext = self.f.user();
        let (s, b, _) = request(
            &self.f.app,
            &reviewer,
            "POST",
            &format!("/approval-units/{}/approve", text(&unit["id"])),
            json!({ "generation": generation }),
            None,
            Some(&key),
        )
        .await;
        (s, b)
    }

    // ---------------------------------------------------------------- the fixture chain

    /// P0: rate 10 from 2031-01-01, applied.
    pub async fn earlier(&self, dim: Option<&str>) -> String {
        let id = self.draft(dim, "10", "2031-01-01").await;
        self.apply(&[&id]).await;
        id
    }

    /// P0 ended explicitly (D-521) on [`LATER`], which is after the temporary price's end.
    pub async fn earlier_ended(&self, dim: Option<&str>) -> String {
        let id = self.earlier(dim).await;
        self.close(&id, LATER).await;
        id
    }

    /// P1 and its return R over the fixture window, applied.
    pub async fn pair(&self, dim: Option<&str>) -> (String, String) {
        let ids = self.temporary(dim, "5", (START, END)).await;
        let [promo, back] = ids.as_slice() else {
            panic!("a pair: {ids:?}");
        };
        self.apply(&[promo, back]).await;
        (promo.clone(), back.clone())
    }

    /// P2: an ordinary price of rate 12 from the temporary price's end, applied.
    pub async fn next(&self, dim: Option<&str>) -> String {
        let id = self.draft(dim, "12", END).await;
        self.apply(&[&id]).await;
        id
    }

    // ---------------------------------------------------------------- reads

    pub async fn rows(&self) -> Vec<Value> {
        let (s, b, _) = self
            .f
            .call(
                "GET",
                &format!("/price-book-entries/{}/prices", self.entry),
                json!({}),
                None,
                None,
            )
            .await;
        assert_eq!(s, 200, "{b}");
        b["items"].as_array().unwrap().clone()
    }

    pub async fn row(&self, id: &str) -> Value {
        self.rows()
            .await
            .into_iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("{id} is not a row of the entry"))
    }

    /// What the publish-changes listing says of the draft `id`.
    pub async fn listed(&self, id: &str) -> Value {
        let (s, b, _) = self
            .f
            .call(
                "GET",
                &format!("/price-books/{}/publish-changes", self.book),
                json!({}),
                None,
                None,
            )
            .await;
        assert_eq!(s, 200, "{b}");
        b["prices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["price"]["id"] == id)
            .unwrap_or_else(|| panic!("{id} is not listed: {b}"))
            .clone()
    }

    /// The first approved return that does not name a standing temporary price of its chain that ends
    /// on its start and names it back, if any (D-566).
    pub async fn unpaired(&self) -> Option<String> {
        let rows = self.rows().await;
        let standing = |r: &&Value| r["state"] == "approved" && r["change_kind"] == "set";
        let approved: Vec<&Value> = rows.iter().filter(standing).collect();
        approved
            .iter()
            .filter(|r| !r["return_of_price_id"].is_null())
            .find(|r| {
                !approved.iter().any(|t| {
                    t["id"] == r["paired_price_id"]
                        && t["paired_price_id"] == r["id"]
                        && t["dim_value"] == r["dim_value"]
                        && t["temporary_until"] == r["effective_from"]
                })
            })
            .map(|r| {
                format!(
                    "return {} on {} names no pair",
                    r["id"], r["effective_from"]
                )
            })
    }

    /// The approved return that starts on `day`.
    pub async fn returns_on(&self, day: &str) -> String {
        let rows = self.rows().await;
        let standing = rows.iter().find(|r| {
            r["state"] == "approved"
                && r["change_kind"] == "set"
                && r["effective_from"] == day
                && !r["return_of_price_id"].is_null()
        });
        text(&standing.unwrap_or_else(|| panic!("no return on {day}"))["id"])
    }

    /// The approved return the last apply made on [`END`], which none of `known` names.
    pub async fn made(&self, known: &[&str]) -> Vec<Value> {
        self.rows()
            .await
            .into_iter()
            .filter(|r| {
                r["state"] == "approved"
                    && r["change_kind"] == "set"
                    && r["effective_from"] == END
                    && !known.contains(&r["id"].as_str().unwrap())
            })
            .collect()
    }

    /// The rate the chain sells at on `day`; `None` when nothing binds it.
    pub async fn rate(&self, dim: Option<&str>, day: &str) -> Option<String> {
        let binding = self.binding(dim, day, None).await;
        binding["price"]["rate"].as_str().map(str::to_owned)
    }

    /// What binds the chain on `day`, through `GET /resolve`, for a signup or for the holder of
    /// the price `pin`.
    pub async fn binding(&self, dim: Option<&str>, day: &str, pin: Option<&str>) -> Value {
        let mut path = format!("/resolve?plan_revision_id={}&date={day}", self.revision);
        if let Some(pin) = pin {
            path = format!("{path}&pins={pin}");
        }
        let (s, b, _) = self.f.call("GET", &path, json!({}), None, None).await;
        assert_eq!(s, 200, "{b}");
        b["items"][0]["chains"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["dim_value"].as_str() == dim)
            .unwrap_or_else(|| panic!("no chain {dim:?}: {b}"))["binding"]
            .clone()
    }

    /// The rates on `days`, each `-` when nothing binds the chain.
    pub async fn rates(&self, dim: Option<&str>, days: &[&str]) -> Vec<String> {
        let mut rates = Vec::new();
        for day in days {
            rates.push(self.rate(dim, day).await.unwrap_or_else(|| "-".to_owned()));
        }
        rates
    }

    /// The rates on the day before the temporary price, on its first and last day, on its end and
    /// on the day after.
    #[track_caller]
    pub fn sells<'a>(
        &'a self,
        dim: Option<&'a str>,
        expected: [Option<&'a str>; 5],
        what: &'a str,
    ) -> impl Future<Output = ()> + 'a {
        let at = std::panic::Location::caller();
        async move {
            let mut rates = Vec::new();
            for day in [EVE, START, LAST, END, AFTER] {
                rates.push(self.rate(dim, day).await);
            }
            let expected: Vec<Option<String>> =
                expected.iter().map(|r| r.map(str::to_owned)).collect();
            assert_eq!(rates, expected, "{what} ({at})");
        }
    }

    /// The prices of the one `PricesPublished` event of `unit`, in the event's order.
    pub async fn announced(&self, unit: &str) -> Vec<Listed> {
        // The payload is bytes on both engines, so it is read as bytes.
        let raw = Database::connect(&self.f.dsn).await.unwrap();
        let mut events: Vec<Value> = raw
            .query_all_raw(Statement::from_string(
                raw.get_database_backend(),
                "SELECT payload FROM bss_pricing_outbox_body ORDER BY id",
            ))
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.try_get::<Vec<u8>>("", "payload").unwrap()).unwrap())
            .filter(|e: &Value| e["type"] == PUBLISHED && e["data"]["unitId"] == unit)
            .collect();
        assert_eq!(events.len(), 1, "one event of unit {unit}");
        let event = events.remove(0);
        event["data"]["prices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    text(&p["priceId"]),
                    text(&p["effectiveFrom"]),
                    p["effectiveTo"].as_str().map(str::to_owned),
                    text(&p["state"]),
                )
            })
            .collect()
    }

    /// Write the rows that main wrote when an operator cancelled return `back` while its temporary
    /// price `promo` stood, which D-566 no longer allows: `rows` says whether an end of `promo` on
    /// [`END`] came too, and in which order. Each change is drafted at its door, so it has the row and
    /// the number main gave it, and is then applied as main applied it ([`World::as_main`]).
    pub async fn damage(&self, promo: &str, back: &str, rows: Main) {
        if let Main::EndThenCancel = rows {
            let end = self.ending(promo).await;
            self.as_main(&end, Some(promo)).await;
            let cancel = self.cancel(back).await;
            self.as_main(&cancel, Some(promo)).await;
            return;
        }
        // The door takes the cancel of a return only beside a draft end of its temporary price,
        // which main never asked for.
        let end = self.ending(promo).await;
        let cancel = self.cancel(back).await;
        let tag = format!("\"{}\"", self.row(&end).await["version"]);
        let (s, b, _) = self
            .f
            .call(
                "DELETE",
                &format!("/prices/{end}"),
                json!({}),
                Some(&tag),
                None,
            )
            .await;
        assert!(s < 300, "{s} {b}");
        self.as_main(&cancel, Some(promo)).await;
        if let Main::CancelThenEnd = rows {
            let end = self.ending(promo).await;
            self.as_main(&end, Some(promo)).await;
        }
    }
    /// Write the rows that main wrote when an operator cancelled temporary price `promo` alone: its
    /// return stayed, and `before`, the price in force before it, ran on to `until`, the next start.
    pub async fn cancel_alone(&self, promo: &str, (before, until): (&str, &str)) {
        let cancel = self.cancel(promo).await;
        self.as_main(&cancel, None).await;
        let format = time::macros::format_description!("[year]-[month]-[day]");
        self.bound(
            "UPDATE pricing_price SET effective_to = $1, version = version + 1 WHERE id = $2",
            vec![
                time::Date::parse(until, &format).unwrap().into(),
                before.parse::<Uuid>().unwrap().into(),
            ],
        )
        .await;
    }
    /// Give the rows `ids` the approval time of the applied end of `ended`, as main stamped two units
    /// whose applies read one instant of the clock.
    pub async fn tie(&self, ids: &[String], ended: &str) {
        for id in ids {
            let row = |id: &str| -> sea_orm::Value { id.parse::<Uuid>().unwrap().into() };
            self.bound(
                "UPDATE pricing_price SET approved_at = (SELECT approved_at FROM pricing_price WHERE \
                 target_price_id = $1 AND change_kind = 'end') WHERE id = $2",
                vec![row(ended), row(id)],
            )
            .await;
        }
    }
    /// A draft end of `promo` on [`END`].
    async fn ending(&self, promo: &str) -> String {
        let (s, b) = self
            .try_change(promo, "end", json!({"effective_to": END}))
            .await;
        assert_eq!(s, 201, "{b}");
        text(&b["id"])
    }
    /// Apply the draft change `change` as main's apply wrote it, in a unit of its own: the row
    /// approved by that unit, at its time, and its target ended or cancelled by it. After a cancel,
    /// main's normalisation re-opened `promo`, a temporary price without an end of its own. The unit
    /// is a real one, applied for a price on the `us` chain, which no unit of the default chain reads.
    async fn as_main(&self, change: &str, promo: Option<&str>) {
        let day = 1 + self.keys.fetch_add(1, Ordering::SeqCst) % 28;
        let host = self
            .put(Some("us"), "21", &format!("2031-01-{day:02}"), None)
            .await;
        let host = self.row(&host[0]).await;
        let unit: Uuid = text(&host["approved_by_unit_id"]).parse().unwrap();
        let now = OffsetDateTime::parse(
            &text(&host["approved_at"]),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let row = self.row(change).await;
        let id = |value: &Value| -> sea_orm::Value { text(value).parse::<Uuid>().unwrap().into() };
        self.bound(
            "UPDATE pricing_price SET state = 'approved', approved_by_unit_id = $1, approved_at = $2, \
             version = version + 1, updated_at = $3 WHERE id = $4",
            vec![unit.into(), now.into(), now.into(), id(&row["id"])],
        )
        .await;
        if row["change_kind"] == "cancel" {
            self.bound(
                "UPDATE pricing_price SET state = 'cancelled', cancelled_by_unit_id = $1, \
                 version = version + 1, updated_at = $2 WHERE id = $3",
                vec![unit.into(), now.into(), id(&row["target_price_id"])],
            )
            .await;
            if let Some(promo) = promo {
                self.bound(
                    "UPDATE pricing_price SET effective_to = NULL, version = version + 1, \
                     updated_at = $1 WHERE id = $2 AND closed_explicitly = $3",
                    vec![now.into(), id(&json!(promo)), false.into()],
                )
                .await;
            }
        } else {
            let format = time::macros::format_description!("[year]-[month]-[day]");
            let end = time::Date::parse(&text(&row["effective_to"]), &format).unwrap();
            self.bound(
                "UPDATE pricing_price SET effective_to = $1, closed_explicitly = $2, \
                 version = version + 1, updated_at = $3 WHERE id = $4",
                vec![
                    end.into(),
                    true.into(),
                    now.into(),
                    id(&row["target_price_id"]),
                ],
            )
            .await;
        }
    }
    /// Run one statement with `values` for its numbered parameters, on either engine.
    async fn bound(&self, sql: &str, values: Vec<sea_orm::Value>) {
        let raw = Database::connect(&self.f.dsn).await.unwrap();
        let backend = raw.get_database_backend();
        let mut sql = sql.to_owned();
        if backend == sea_orm::DbBackend::Sqlite {
            for n in (1..=values.len()).rev() {
                sql = sql.replace(&format!("${n}"), "?");
            }
        }
        raw.execute_raw(Statement::from_sql_and_values(backend, sql, values))
            .await
            .unwrap();
    }
    async fn sqlite(&self) -> bool {
        let raw = Database::connect(&self.f.dsn).await.unwrap();
        raw.get_database_backend() == sea_orm::DbBackend::Sqlite
    }
    async fn execute(&self, statements: &[String]) {
        let raw = Database::connect(&self.f.dsn).await.unwrap();
        for sql in statements {
            let statement = Statement::from_string(raw.get_database_backend(), sql.clone());
            raw.execute_raw(statement).await.unwrap();
        }
    }

    /// Another writer takes the entry's next number while a unit applies: as soon as the apply
    /// cancels a price, a draft with that number stands in the table, until `on` is false again.
    pub async fn rival(&self, on: bool) {
        let sqlite = self.sqlite().await;
        let id = if sqlite {
            "randomblob(16)"
        } else {
            "gen_random_uuid()"
        };
        let draft = format!(
            "INSERT INTO pricing_price (id, tenant_id, price_book_entry_id, version_no, price_json, \
             currency, currency_scale, eligibility, effective_from, state, created_by, created_at, \
             updated_at) SELECT {id}, tenant_id, price_book_entry_id, (SELECT MAX(version_no) + 1 \
             FROM pricing_price WHERE price_book_entry_id = NEW.price_book_entry_id), price_json, \
             currency, currency_scale, eligibility, effective_from, 'draft', created_by, created_at, \
             updated_at FROM pricing_price WHERE id = NEW.id;"
        );
        let event = "AFTER UPDATE OF state ON pricing_price";
        let when = "WHEN (NEW.state = 'cancelled' AND OLD.state = 'approved')";
        let statements = match (sqlite, on) {
            (true, true) => vec![format!(
                "CREATE TRIGGER rival {event} {when} BEGIN {draft} END"
            )],
            (true, false) => vec!["DROP TRIGGER rival".to_owned()],
            (false, true) => vec![
                format!(
                    "CREATE FUNCTION rival() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {draft} \
                     RETURN NEW; END $$"
                ),
                format!(
                    "CREATE TRIGGER rival {event} FOR EACH ROW {when} EXECUTE FUNCTION rival()"
                ),
            ],
            (false, false) => vec![
                "DROP TRIGGER rival ON pricing_price".to_owned(),
                "DROP FUNCTION rival()".to_owned(),
            ],
        };
        self.execute(&statements).await;
    }

    /// A consumer's binding of `price`: an acceptance whose receipt names it (D-520).
    pub async fn bind(&self, price: &str) {
        let tenant = self.f.ctx.subject_tenant_id();
        let mut receipt =
            wire::decode_acceptance(include_str!("../commercial_receipts/acceptance-v1.json"))
                .unwrap();
        receipt.acceptance_id = Uuid::now_v7();
        receipt.query.tenant_axes.seller_tenant_id = tenant;
        receipt.query.order_id = Uuid::new_v4();
        receipt.bindings[0].price_book_entry_id = self.entry;
        receipt.bindings[0].price.price_book_entry_id = self.entry;
        receipt.bindings[0].price.price_id = price.parse().unwrap();
        let row = acceptance_repo::from_receipt(&receipt, self.f.ctx.subject_id()).unwrap();
        acceptance_repo::insert(
            &self.f.db.conn().unwrap(),
            &AccessScope::for_tenant(tenant),
            row,
        )
        .await
        .unwrap();
    }
}

/// The ids of a create's answer.
pub fn ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| text(&p["id"]))
        .collect()
}
pub fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_else(|| panic!("text, not {value}"))
        .to_owned()
}
fn stamp(day: &str) -> OffsetDateTime {
    OffsetDateTime::parse(
        &format!("{day}T12:00:00Z"),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap()
}
/// The text a person reads in a refusal: its detail and each violation's description.
fn told(body: &Value) -> String {
    let violations = body["context"]["field_violations"].as_array();
    violations
        .into_iter()
        .flatten()
        .filter_map(|v| v["description"].as_str())
        .chain(body["detail"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
/// The answer refuses with `status` and the structured reason `code`, never read from the text a
/// person reads: the reason of the first violation of a 400 that names a field, else the reason of
/// the response.
#[track_caller]
pub fn refused(answer: &Answer, status: u16, code: &str) {
    assert_eq!(answer.0, status, "{}", answer.1);
    let context = &answer.1["context"];
    let reason = match context["field_violations"].as_array() {
        Some(violations) if status == 400 => &violations[0]["reason"],
        _ => &context["reason"],
    };
    assert_eq!(reason.as_str(), Some(code), "{}", answer.1);
}
/// The vote that would apply a unit refuses: 409 `APPLY_REFUSED` as the structured reason, and
/// `cause`, the code of the rule it broke, leads the detail.
#[track_caller]
pub fn refused_at_apply(answer: &Answer, cause: &str) {
    refused(answer, 409, "APPLY_REFUSED");
    let detail = answer.1["detail"].as_str().unwrap_or_default();
    assert!(
        detail.starts_with(&format!("{cause}: ")),
        "{cause}: {detail}"
    );
}
/// The refusal tells its reader `words`.
#[track_caller]
pub fn says(answer: &Answer, words: &str) {
    let told = told(&answer.1);
    assert!(told.contains(words), "{words}\n  not in: {told}");
}
