//! Random units around temporary prices (D-566), through the doors on `SQLite`, with fixed seeds.
//!
//! `price_chain_search.rs` proves in memory which money sells on which day. This test proves that the
//! doors and the apply do the same: each random unit of one or two parts (ordinary and temporary
//! prices, for all and for new sales, on the default chain and on the value `us`, cancels and ends)
//! answers 201 or a refusal, never anything else, and the rows it leaves are what its reviewer
//! approves, no more and no less ([`as_approved`]), in whole windows ([`whole`]).
//!
//! `RANDOM_SEEDS` raises the number of seeds for a longer local run, and `RANDOM_ONLY` (seed
//! numbers, comma-separated) runs exactly the seeds it names, for example those of a failure.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod plan_support;
#[path = "after_temporary_support/mod.rs"]
#[allow(
    dead_code,
    reason = "the scenarios of the support module run in their own binaries"
)]
mod support;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use support::{World, text};

async fn open() -> World {
    let (db, _, tenant, dsn) = plan_support::entry_support::test_db().await;
    World::on(db, tenant, dsn).await
}

/// The seeds every run takes; the threads share them out.
const SEEDS: u64 = 64;
const THREADS: u64 = 4;
/// Units per seed after P0.
const STEPS: u64 = 12;
/// Starts and ends fall on this many days, ten days apart from 2031-01-01.
const GRID: u64 = 8;

/// A small xorshift generator: the same seed gives the same run on every machine.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}
fn day(k: u64) -> String {
    let base = time::Date::from_calendar_date(2031, time::Month::January, 1).unwrap();
    (base + time::Duration::days(10 * i64::try_from(k).unwrap())).to_string()
}
/// The grid step of a day the grid holds.
fn step_of(text: &str) -> u64 {
    (0..=GRID + 2).find(|k| day(*k) == text).unwrap_or(GRID)
}

/// One part of a unit.
#[derive(Clone, Debug)]
enum Part {
    Price {
        us: bool,
        rate: u64,
        at: u64,
        until: Option<u64>,
        new: bool,
    },
    Cancel(String),
    End(String, u64),
}
fn part(r: &mut Rng, rows: &[Value], rate: u64) -> Part {
    let approved: Vec<&Value> = rows
        .iter()
        .filter(|row| row["state"] == "approved" && row["change_kind"] == "set")
        .collect();
    let pick = r.below(100);
    // An end of a temporary price or of a return, inside the window it may end in.
    let paired: Vec<&&Value> = approved
        .iter()
        .filter(|row| !row["temporary_until"].is_null() || !row["return_of_price_id"].is_null())
        .collect();
    if !paired.is_empty() && pick < 12 {
        let target = paired[usize::try_from(r.below(paired.len() as u64)).unwrap()];
        let from = step_of(&text(&target["effective_from"]));
        let to = target["temporary_until"]
            .as_str()
            .or_else(|| target["effective_to"].as_str())
            .map_or(GRID, step_of)
            .max(from + 1);
        return Part::End(text(&target["id"]), from + 1 + r.below(to - from));
    }
    if !approved.is_empty() && pick < 47 {
        let target = approved[usize::try_from(r.below(approved.len() as u64)).unwrap()];
        if pick < 39 {
            return Part::Cancel(text(&target["id"]));
        }
        return Part::End(text(&target["id"]), 1 + r.below(GRID));
    }
    let at = r.below(GRID - 1);
    let until = (pick < 76).then(|| at + 1 + r.below(GRID - 1 - at));
    Part::Price {
        us: r.chance(25),
        rate,
        at,
        until,
        new: r.chance(20),
    }
}

/// The parts of one unit: mostly random ones, sometimes what operators do to a standing pair: end
/// its return, end the temporary price and cancel its return, or cancel both.
fn unit(r: &mut Rng, rows: &[Value], step: u64) -> Vec<Part> {
    let pairs: Vec<(String, String, u64)> = rows
        .iter()
        .filter(|back| back["state"] == "approved" && !back["return_of_price_id"].is_null())
        .map(|back| {
            let start = step_of(&text(&back["effective_from"]));
            (text(&back["paired_price_id"]), text(&back["id"]), start)
        })
        .collect();
    if !pairs.is_empty() && r.chance(20) {
        let (promo, back, start) =
            pairs[usize::try_from(r.below(pairs.len() as u64)).unwrap()].clone();
        return match r.below(4) {
            0 | 1 => vec![Part::End(back, start + 1 + r.below(3))],
            2 => vec![Part::End(promo, start), Part::Cancel(back)],
            _ => vec![Part::Cancel(promo), Part::Cancel(back)],
        };
    }
    (0..=r.below(2))
        .map(|i| part(r, rows, 10 * step + 10 + i))
        .collect()
}

/// What a unit's publish answered: 201 applies it, and a 4xx of a door or of the publish is a
/// refusal. Any other status is a failure, also another 2xx, which would skip the checks.
enum Outcome {
    /// The unit, with the content its reviewer reads.
    Applied(Value),
    Refused,
    Failed(String),
}
/// The door's answer to one part: a draft price, or a draft cancel or end.
async fn draft(w: &World, part: &Part) -> support::Answer {
    match part {
        Part::Price {
            us,
            rate,
            at,
            until,
            new,
        } => {
            let mut body = json!({
                "price": {"rate": rate.to_string()},
                "eligibility": if *new { "new" } else { "all" },
                "effective_from": day(*at),
            });
            if *us {
                body["dim_value"] = json!("us");
            }
            if let Some(until) = until {
                body["temporary_until"] = json!(day(*until));
            }
            w.post(&format!("/price-book-entries/{}/prices", w.entry), body)
                .await
        }
        Part::Cancel(target) => w.try_change(target, "cancel", json!({})).await,
        Part::End(target, at) => {
            w.try_change(target, "end", json!({"effective_to": day(*at)}))
                .await
        }
    }
}
async fn run(w: &World, parts: &[Part]) -> Outcome {
    let mut ids: Vec<String> = Vec::new();
    let mut refused = false;
    for p in parts {
        let (s, b) = draft(w, p).await;
        match s {
            201 => {}
            400..=499 => {
                refused = true;
                break;
            }
            _ => return Outcome::Failed(format!("the door answered {s} on {p:?}: {b}")),
        }
        match b["items"].as_array() {
            Some(items) => ids.extend(items.iter().map(|i| text(&i["id"]))),
            None => ids.push(text(&b["id"])),
        }
    }
    if !refused {
        let listed: Vec<&str> = ids.iter().map(String::as_str).collect();
        let (s, b) = w.publish(&listed).await;
        match s {
            201 if b["applied"] == true => return Outcome::Applied(b["unit"].clone()),
            400..=499 => {}
            _ => return Outcome::Failed(format!("the publish answered {s} on {parts:?}: {b}")),
        }
    }
    // A refused unit leaves no draft behind.
    for row in w.rows().await {
        if row["state"] == "draft" && ids.contains(&text(&row["id"])) {
            let tag = format!("\"{}\"", row["version"]);
            let (s, b, _) =
                w.f.call(
                    "DELETE",
                    &format!("/prices/{}", text(&row["id"])),
                    json!({}),
                    Some(&tag),
                    None,
                )
                .await;
            // A draft return goes with its temporary price, so it may be gone already.
            assert!(s == 204 || s == 404, "{s}: {b}");
        }
    }
    Outcome::Refused
}
/// The entry's rows, one line each, for a failure to show.
fn shown(rows: &[Value]) -> String {
    let short = |v: &Value| {
        v.as_str()
            .map_or("-".to_owned(), |s| s[s.len() - 4..].to_owned())
    };
    let mut rows: Vec<&Value> = rows.iter().collect();
    rows.sort_by_key(|r| {
        (
            r["dim_value"].as_str().unwrap_or("").to_owned(),
            text(&r["effective_from"]),
            r["version_no"].as_i64(),
        )
    });
    rows.iter()
        .map(|r| {
            format!(
                "{} {} {} {} {} [{} .. {}] until={} closed={} return_of={} paired={} target={} rate={}",
                short(&r["id"]),
                r["dim_value"].as_str().unwrap_or("default"),
                r["change_kind"].as_str().unwrap_or(""),
                r["state"].as_str().unwrap_or(""),
                r["eligibility"].as_str().unwrap_or(""),
                text(&r["effective_from"]),
                r["effective_to"].as_str().unwrap_or("open"),
                r["temporary_until"].as_str().unwrap_or("-"),
                r["closed_explicitly"],
                short(&r["return_of_price_id"]),
                short(&r["paired_price_id"]),
                short(&r["target_price_id"]),
                r["price_json"]["rate"].as_str().unwrap_or("-"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n    ")
}

/// The approved prices of one chain, by start.
fn chain(rows: &[Value], us: bool) -> Vec<&Value> {
    let mut chain: Vec<&Value> = rows
        .iter()
        .filter(|r| {
            r["state"] == "approved" && r["change_kind"] == "set" && r["dim_value"].is_null() != us
        })
        .collect();
    chain.sort_by_key(|r| text(&r["effective_from"]));
    chain
}
fn date_of(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}
/// Where the approved price `row` ends on its chain: `own`, its explicit end, or the next start.
fn ends_on(rows: &[Value], row: &Value, own: Option<String>) -> Option<String> {
    let from = text(&row["effective_from"]);
    chain(rows, !row["dim_value"].is_null())
        .iter()
        .map(|r| text(&r["effective_from"]))
        .filter(|start| *start > from)
        .chain(own)
        .min()
}
/// The content that the unit's reviewer reads beside its items is what the apply did, no more and no
/// less: the returns that go (`displaces_price_ids`), the returns it built or the ends it gave
/// temporary prices instead (`restores`), and the ends that came back (`ends_restored`). `was` are
/// the rows before the unit, `rows` after it.
fn as_approved(unit: &Value, parts: &[Part], was: &[Value], rows: &[Value]) -> Vec<String> {
    let mut bad = Vec::new();
    let id = &unit["id"];
    let row = |id: &str| rows.iter().find(|r| r["id"] == id);
    let old = |r: &Value| was.iter().find(|o| o["id"] == r["id"]).cloned();
    let content: Vec<&Value> = unit["snapshot"]["prices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["after"])
        .collect();
    let all = |key: &str| -> Vec<Value> {
        content
            .iter()
            .filter_map(|after| after.get(key).and_then(Value::as_array))
            .flatten()
            .cloned()
            .collect()
    };
    // What goes: the returns the content names and the prices the cancels name, each once.
    let mut said: Vec<String> = all("displaces_price_ids").iter().map(text).collect();
    let mut ended = BTreeSet::new();
    for part in parts {
        match part {
            Part::Cancel(target) => said.push(target.clone()),
            Part::End(target, _) => {
                ended.insert(target.clone());
            }
            Part::Price { .. } => {}
        }
    }
    let mut gone: Vec<String> = rows
        .iter()
        .filter(|r| r["cancelled_by_unit_id"] == *id)
        .map(|r| text(&r["id"]))
        .collect();
    said.sort();
    gone.sort();
    if said != gone {
        bad.push(format!(
            "the content says {said:?} go, the apply took {gone:?}"
        ));
    }
    bad.extend(owners(unit, was, rows));
    // What is built: a row the apply wrote itself is at its first version.
    let mut built: BTreeSet<String> = rows
        .iter()
        .filter(|r| r["approved_by_unit_id"] == *id && r["version"] == 1)
        .map(|r| text(&r["id"]))
        .collect();
    let mut closed = BTreeSet::new();
    let mut paired = BTreeSet::new();
    for said in all("restores") {
        let promo = text(&said["temporary_price_id"]);
        let on = &said["effective_from"];
        if said["price_id"].is_null() {
            closed.insert(promo.clone());
            // Nothing follows it: when no start of its chain cuts it, its own row ends exactly
            // there, as an explicit end.
            if let Some(t) = row(&promo) {
                let (from, day) = (text(&t["effective_from"]), on.as_str().unwrap_or_default());
                let cut = chain(rows, !t["dim_value"].is_null()).iter().any(|r| {
                    let start = text(&r["effective_from"]);
                    start > from && start.as_str() < day
                });
                let exact = t["effective_to"] == *on && t["closed_explicitly"] == true;
                if !cut && !exact {
                    bad.push(format!(
                        "the content closes {promo} on {on}, the row is {t}"
                    ));
                }
            }
            let empty = row(&promo).is_some_and(|t| {
                let day = on.as_str().unwrap();
                t["paired_price_id"].is_null()
                    && !chain(rows, !t["dim_value"].is_null()).iter().any(|r| {
                        text(&r["effective_from"]).as_str() <= day
                            && date_of(&r["effective_to"]).is_none_or(|to| to.as_str() > day)
                    })
            });
            if !empty {
                bad.push(format!("the content says nothing follows {promo} on {on}"));
            }
            continue;
        }
        let made = rows.iter().find(|r| {
            built.contains(&text(&r["id"]))
                && r["paired_price_id"] == promo.as_str()
                && r["effective_from"] == *on
        });
        let Some(made) = made else {
            bad.push(format!(
                "the content builds a return of {promo} on {on}, no row"
            ));
            continue;
        };
        built.remove(&text(&made["id"]));
        paired.insert(promo.clone());
        let own = date_of(&said["effective_to"]);
        for (what, same) in [
            ("price", made["return_of_price_id"] == said["price_id"]),
            ("money", made["price_json"] == said["price"]),
            ("fee", made["min_fee"] == said["min_fee"]),
            ("own end", made["closed_explicitly"] == own.is_some()),
            (
                "end",
                date_of(&made["effective_to"]) == ends_on(rows, made, own),
            ),
        ] {
            if !same {
                bad.push(format!(
                    "the {what} of a built return: said {said}, made {made}"
                ));
            }
        }
    }
    if !built.is_empty() {
        bad.push(format!(
            "the apply built {built:?}, the content says nothing"
        ));
    }
    // The ends that came back. A temporary price that also got a return is half of a pair again, so
    // its return ends it on that day and it has no explicit end.
    let mut back = BTreeSet::new();
    for said in all("ends_restored") {
        let id = text(&said["price_id"]);
        let good = row(&id).is_some_and(|r| {
            (r["closed_explicitly"] == true || paired.contains(&id))
                && date_of(&r["effective_to"]) == ends_on(rows, r, date_of(&said["effective_to"]))
        });
        if !good {
            bad.push(format!(
                "the end that came back: said {said}, the row {:?}",
                row(&id)
            ));
        }
        back.insert(id);
    }
    for r in rows.iter().filter(|r| {
        r["state"] == "approved" && r["change_kind"] == "set" && r["closed_explicitly"] == true
    }) {
        let id = text(&r["id"]);
        let Some(old) = old(r).filter(|old| old["state"] == "approved") else {
            continue;
        };
        let (now, then) = (date_of(&r["effective_to"]), date_of(&old["effective_to"]));
        // Until its own end: up to the next start a price just opens again (D-520).
        let own = !chain(rows, !r["dim_value"].is_null())
            .iter()
            .any(|next| date_of(&next["effective_from"]) == now);
        let later = then.is_some() && now > then && own;
        if later && !back.contains(&id) && !closed.contains(&id) && !ended.contains(&id) {
            bad.push(format!(
                "{id} sells until {now:?} again, not {then:?}: not in the content"
            ));
        }
    }
    bad
}
/// Each return that goes is named by the item of the unit that takes it away, when one item alone
/// does: a price of the unit that starts on its start on its chain takes its place, and the cancel of
/// its own temporary price takes it with it. `was` are the rows before the unit, `rows` after it.
fn owners(unit: &Value, was: &[Value], rows: &[Value]) -> Vec<String> {
    let mut bad = Vec::new();
    let items = unit["snapshot"]["prices"].as_array().unwrap();
    let find = |rows: &[Value], id: &Value| rows.iter().find(|r| r["id"] == *id).cloned();
    for item in items {
        for named in item["after"]["displaces_price_ids"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let Some(back) = find(was, named) else {
                continue;
            };
            let takes = |item: &Value| {
                let after = &item["after"];
                if after["change_kind"] == "cancel" {
                    return find(was, &after["target_price_id"]).is_some_and(|t| {
                        t["paired_price_id"] == back["id"]
                            && t["temporary_until"] == back["effective_from"]
                    });
                }
                after.get("change_kind").is_none()
                    && find(rows, &item["price_id"]).is_some_and(|p| {
                        p["return_of_price_id"].is_null()
                            && p["effective_from"] == back["effective_from"]
                            && p["dim_value"] == back["dim_value"]
                    })
            };
            let owners: Vec<&Value> = items.iter().filter(|i| takes(i)).collect();
            if let [owner] = owners.as_slice()
                && owner["price_id"] != item["price_id"]
            {
                bad.push(format!(
                    "return {named} is named by item {}, it goes with item {}",
                    item["price_id"], owner["price_id"]
                ));
            }
        }
    }
    bad
}
/// The approved windows of each chain follow one another: none ends on or before its start or runs
/// into the next, and no temporary price runs past its end.
fn whole(rows: &[Value]) -> Vec<String> {
    let mut bad = Vec::new();
    for us in [false, true] {
        let c = chain(rows, us);
        for (at, r) in c.iter().enumerate() {
            let (from, to) = (text(&r["effective_from"]), date_of(&r["effective_to"]));
            let next = c.get(at + 1).map(|next| text(&next["effective_from"]));
            let until = date_of(&r["temporary_until"]);
            let last = next.into_iter().chain(until).min();
            let late = last.is_some_and(|last| to.as_ref().is_none_or(|to| *to > last));
            if late || to.is_some_and(|to| to <= from) {
                bad.push(format!("the window of {r}"));
            }
        }
    }
    bad
}

/// Run one seed. Answers the units applied, or what went wrong with the units before it.
async fn seed_of(seed: u64) -> Result<u64, String> {
    let mix = seed.wrapping_add(1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ mix);
    let w = open().await;
    w.put(None, "10", &day(0), None).await;
    let (mut told, mut moves, mut applied) = (vec![format!("seed {seed}")], 0, 0);
    for step in 1..=STEPS {
        if moves < 2 && r.chance(8) {
            moves += 1;
            w.set_day(&day(moves * 2 - 1));
            told.push(format!("today is {}", day(moves * 2 - 1)));
        }
        let rows = w.rows().await;
        let parts = unit(&mut r, &rows, step);
        let unit = match run(&w, &parts).await {
            Outcome::Applied(unit) => unit,
            Outcome::Refused => continue,
            Outcome::Failed(e) => return Err(format!("{}\n  {e}", told.join("\n  "))),
        };
        applied += 1;
        told.push(format!("{parts:?}"));
        let after = w.rows().await;
        let mut bad = whole(&after);
        bad.extend(as_approved(&unit, &parts, &rows, &after));
        if !bad.is_empty() {
            let (told, bad) = (told.join("\n  "), bad.join("\n  "));
            return Err(format!("{told}\n  {bad}\n  rows:\n    {}", shown(&after)));
        }
    }
    Ok(applied)
}

#[test]
fn every_applied_unit_is_what_its_reviewer_approved() {
    let replay = only();
    let chosen: Vec<u64> = replay.clone().unwrap_or_else(|| {
        let seeds: u64 = std::env::var("RANDOM_SEEDS")
            .ok()
            .map_or(SEEDS, |s| s.parse().expect("RANDOM_SEEDS is a number"));
        assert!(seeds > 0, "RANDOM_SEEDS=0 runs no seed");
        (0..seeds).collect()
    });
    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            let mine = chosen.iter().copied().skip(usize::try_from(t).unwrap());
            let mine: Vec<u64> = mine.step_by(usize::try_from(THREADS).unwrap()).collect();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                runtime.block_on(async move {
                    let mut runs = Vec::new();
                    for seed in mine {
                        runs.push(seed_of(seed).await);
                    }
                    runs
                })
            })
        })
        .collect();
    let mut runs = Vec::new();
    for thread in threads {
        runs.extend(thread.join().unwrap());
    }
    let (right, wrong): (Vec<_>, Vec<_>) = runs.into_iter().partition(Result::is_ok);
    let applied: u64 = right.iter().flatten().sum();
    println!(
        "seeds: {}, units applied: {applied}",
        right.len() + wrong.len()
    );
    let wrong: Vec<String> = wrong.into_iter().filter_map(Result::err).collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    assert_eq!(right.len(), chosen.len(), "every seed ran");
    // A replay of named seeds runs them as they are; the quota is for the ordinary run.
    if replay.is_none() {
        assert!(applied >= chosen.len() as u64 * 2, "too few units applied");
    }
}

/// The seeds `RANDOM_ONLY` names, when it is set: seed numbers with commas between them, at least
/// one.
fn only() -> Option<Vec<u64>> {
    let named = std::env::var("RANDOM_ONLY").ok()?;
    let seeds: Result<Vec<u64>, _> = named.split(',').map(|x| x.trim().parse()).collect();
    Some(seeds.unwrap_or_else(|e| panic!("RANDOM_ONLY={named}: seed numbers with commas: {e}")))
}
