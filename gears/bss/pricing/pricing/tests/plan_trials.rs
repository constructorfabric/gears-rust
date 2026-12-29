//! A plan revision's free trial (D-570) through the production router and the typed read: the draft
//! door authors its length, every copy of a revision keeps it, the approval shows it, and a revision
//! without one fingerprints as before. The sale that takes it is `seam_parity_support`'s.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod plan_support;
use bss_pricing::infra::storage::{
    RepoError,
    repo::{plan_revision_repo, price_book_entry_repo, price_repo},
};
use bss_pricing_sdk::read::{
    CatalogRef, PlanQuery, PricingReadV1, PublishedPlansQuery, TrialOffer, TrialUnit,
};
use bss_products_sdk::models::SkuType;
use plan_support::{Fixture, book, id_of, item, plan, policy_entry, scope, setup, text};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

async fn get(f: &Fixture, path: &str) -> (Value, String) {
    let (s, b, tag) = f.call("GET", path, json!({}), None, None).await;
    assert_eq!(s, 200, "{b}");
    (b, tag)
}
async fn revision(f: &Fixture, id: Uuid) -> Value {
    get(f, &format!("/plan-revisions/{id}")).await.0
}
/// PATCH the draft at its current version.
async fn patch(f: &Fixture, id: Uuid, body: Value) -> (u16, Value) {
    let path = format!("/plan-revisions/{id}");
    let (_, tag) = get(f, &path).await;
    let (s, b, _) = f.call("PATCH", &path, body, Some(&tag), None).await;
    (s, b)
}
async fn offer(f: &Fixture, id: Uuid, trial: Value) {
    let (s, b) = patch(f, id, json!({ "trial": trial })).await;
    assert_eq!((s, &b["trial"]), (200, &trial), "{b}");
}
async fn post(f: &Fixture, path: &str, body: Value, key: &str) -> Value {
    let (s, b, _) = f.call("POST", path, body, None, Some(key)).await;
    assert!(s == 200 || s == 201, "{path}: {s} {b}");
    b
}
/// A plan whose draft rev 1 passes its checks.
async fn green(f: &Fixture, catalog: &plan_support::Catalog, code: &str) -> (Uuid, Uuid) {
    let eur = book(f, code).await;
    let (p, rev) = plan(f, code, eur).await;
    let sku = catalog.sku(SkuType::Usage);
    let entry = policy_entry(f, eur, sku, "usage", None).await;
    let tenant = f.ctx.subject_tenant_id();
    let conn = f.db.conn().unwrap();
    let e = price_book_entry_repo::find(&conn, &scope(f), tenant, entry)
        .await
        .unwrap()
        .unwrap();
    let mut price = plan_support::entry_support::price(&e);
    price.state = "approved".into();
    price.effective_from = time::macros::date!(2020 - 01 - 01);
    price_repo::insert(&conn, &scope(f), price).await.unwrap();
    item(f, rev, sku, Some(entry), "paid").await;
    (id_of(&p["id"]), rev)
}
/// Submit at quorum 0, which applies at once, and answer the unit's snapshot.
async fn approve(f: &Fixture, rev: Uuid) -> Value {
    let receipt = post(
        f,
        &format!("/plan-revisions/{rev}/submit"),
        json!({}),
        &format!("submit-{}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(receipt["applied"], true, "{receipt}");
    receipt["unit"]["snapshot"].clone()
}
async fn quorum_zero(f: &Fixture) {
    let (_, tag) = get(f, "/approval-policy").await;
    let body = json!({"kind":"plan_revision","quorum":0});
    let (s, b, _) = f
        .call("PUT", "/approval-policy", body, Some(&tag), None)
        .await;
    assert_eq!(s, 200, "{b}");
}

#[tokio::test]
async fn the_draft_door_sets_keeps_and_removes_the_trial() {
    let (f, _) = setup().await;
    let eur = book(&f, "eur").await;
    let (p, rev) = plan(&f, "pro", eur).await;
    let plan_path = format!("/plans/{}", id_of(&p["id"]));
    let fresh = revision(&f, rev).await;
    assert_eq!(fresh["trial"], Value::Null);
    assert!(fresh.as_object().unwrap().contains_key("trial"), "{fresh}");
    assert_eq!(
        get(&f, &plan_path).await.0["revisions"][0]["trial"],
        Value::Null
    );

    let days = json!({"unit":"day","count":14});
    offer(&f, rev, days.clone()).await;
    assert_eq!(revision(&f, rev).await["trial"], days);
    assert_eq!(get(&f, &plan_path).await.0["revisions"][0]["trial"], days);

    let (s, b) = patch(&f, rev, json!({"available_from":"2031-03-01"})).await;
    assert_eq!((s, &b["trial"]), (200, &days), "omitted keeps it: {b}");
    for trial in [
        json!({"unit":"day","count":1}),
        json!({"unit":"day","count":365}),
        json!({"unit":"hour","count":1}),
        json!({"unit":"hour","count":72}),
    ] {
        offer(&f, rev, trial).await;
    }
    offer(&f, rev, Value::Null).await;
    assert_eq!(revision(&f, rev).await["trial"], Value::Null);
}

#[tokio::test]
async fn the_draft_door_refuses_another_unit_or_length_and_writes_nothing() {
    let (f, _) = setup().await;
    let eur = book(&f, "eur").await;
    let (_, rev) = plan(&f, "pro", eur).await;
    offer(&f, rev, json!({"unit":"hour","count":2})).await;
    let before = revision(&f, rev).await;
    for (trial, code) in [
        (json!({"unit":"month","count":1}), "TRIAL_UNIT_INVALID"),
        (json!({"unit":"Day","count":1}), "TRIAL_UNIT_INVALID"),
        (json!({"unit":"day","count":0}), "TRIAL_COUNT_INVALID"),
        (json!({"unit":"day","count":-1}), "TRIAL_COUNT_INVALID"),
        (json!({"unit":"day","count":366}), "TRIAL_COUNT_INVALID"),
        (json!({"unit":"hour","count":73}), "TRIAL_COUNT_INVALID"),
        (
            json!({"unit":"day","count":4_294_967_297_i64}),
            "TRIAL_COUNT_INVALID",
        ),
    ] {
        let (s, b) = patch(&f, rev, json!({"trial": trial, "available_from": null})).await;
        assert_eq!(s, 400, "{trial}: {b}");
        assert!(text(&b).contains(code), "{trial}: {b}");
        let field = if code == "TRIAL_UNIT_INVALID" {
            "trial.unit"
        } else {
            "trial.count"
        };
        assert!(text(&b).contains(field), "{trial}: {b}");
    }
    for malformed in [
        json!("14d"),
        json!({}),
        json!({"unit":"day"}),
        json!({"count":14}),
        json!({"unit":"day","count":"14"}),
        json!({"unit":"day","count":1.5}),
        json!({"unit":"day","count":14,"kind":"free_period"}),
    ] {
        let (s, b) = patch(&f, rev, json!({ "trial": malformed })).await;
        assert_eq!(s, 400, "{malformed}: {b}");
    }
    assert_eq!(revision(&f, rev).await, before);
}

/// D-413, amended: the copy of the published revision and a clone's rev 1 keep the trial, and
/// changing a copy changes no published revision.
#[tokio::test]
async fn a_copy_and_a_clone_keep_the_trial() {
    let (f, _) = setup().await;
    let eur = book(&f, "eur").await;
    let (p, rev) = plan(&f, "pro", eur).await;
    let source = id_of(&p["id"]);
    let days = json!({"unit":"day","count":30});
    offer(&f, rev, days.clone()).await;
    plan_support::publish(&f, source, rev).await;

    let copy = post(&f, &format!("/plans/{source}/revisions"), json!({}), "copy").await;
    assert_eq!(copy["trial"], days, "{copy}");
    let copy = id_of(&copy["id"]);
    assert_eq!(revision(&f, copy).await["trial"], days);
    let cloned = post(
        &f,
        &format!("/plans/{source}/clone"),
        json!({"code":"PRO-2","name":"Pro 2"}),
        "clone",
    )
    .await;
    assert_eq!(cloned["revisions"][0]["trial"], days, "{cloned}");
    let clone = id_of(&cloned["revisions"][0]["id"]);
    assert_eq!(revision(&f, clone).await["trial"], days);

    offer(&f, copy, Value::Null).await;
    assert_eq!(revision(&f, rev).await["trial"], days);
}

/// The approver reads the trial in the content and the diff. A revision without one has no such
/// member in its content, so the fingerprint of a unit that was pending before D-570 stays.
#[tokio::test]
async fn the_approval_shows_the_trial_and_content_without_one_is_unchanged() {
    let (f, catalog) = setup().await;
    quorum_zero(&f).await;
    let (plan_id, rev) = green(&f, &catalog, "pro").await;
    let copies = format!("/plans/{plan_id}/revisions");
    let plain = approve(&f, rev).await;
    for part in ["after", "diff"] {
        let part = plain[part].as_object().unwrap();
        assert!(!part.is_empty() && !part.contains_key("trial"), "{plain}");
    }

    let days = json!({"unit":"day","count":14});
    let second = id_of(&post(&f, &copies, json!({}), "second").await["id"]);
    offer(&f, second, days.clone()).await;
    let added = approve(&f, second).await;
    assert_eq!(added["after"]["trial"], days);
    assert!(added["before"].get("trial").is_none(), "{added}");
    assert_eq!(added["diff"]["trial"], json!({"before":null,"after":days}));

    let third = id_of(&post(&f, &copies, json!({}), "third").await["id"]);
    let kept = approve(&f, third).await;
    assert_eq!(kept["before"]["trial"], days);
    assert_eq!(kept["after"]["trial"], days);
    assert_eq!(kept["diff"]["trial"], Value::Null, "unchanged: {kept}");

    let fourth = id_of(&post(&f, &copies, json!({}), "fourth").await["id"]);
    offer(&f, fourth, Value::Null).await;
    let removed = approve(&f, fourth).await;
    assert!(removed["after"].get("trial").is_none(), "{removed}");
    assert_eq!(
        removed["diff"]["trial"],
        json!({"before":days,"after":null})
    );
}

/// A revision that waits for its sale date keeps its trial, back in a draft too, and the typed read
/// serves it once the revision is in effect.
#[tokio::test]
async fn a_scheduled_revision_keeps_its_trial_until_and_after_its_date() {
    let (f, catalog) = setup().await;
    quorum_zero(&f).await;
    let (plan_id, rev) = green(&f, &catalog, "pro").await;
    approve(&f, rev).await;
    let path = format!("/plans/{plan_id}/revisions");
    let next = id_of(&post(&f, &path, json!({}), "next").await["id"]);
    let hours = json!({"unit":"hour","count":72});
    let today = time::OffsetDateTime::now_utc().date();
    let later = (today + time::Duration::days(3)).to_string();
    let (s, b) = patch(&f, next, json!({"trial":hours,"available_from":later})).await;
    assert_eq!(s, 200, "{b}");
    approve(&f, next).await;
    let waiting = revision(&f, next).await;
    assert_eq!(
        (&waiting["state"], &waiting["trial"]),
        (&json!("scheduled"), &hours)
    );
    let back = format!("/plan-revisions/{next}/unschedule");
    let draft = post(&f, &back, json!({}), "back").await;
    assert_eq!(
        (&draft["state"], &draft["trial"]),
        (&json!("draft"), &hours)
    );
    approve(&f, next).await;
    plan_support::raw(
        &f,
        &format!(
            "UPDATE pricing_plan_revision SET available_from = '{today}' WHERE state = 'scheduled'"
        ),
    )
    .await;

    let tenant = f.ctx.subject_tenant_id();
    let provider = bss_pricing::api::pricing_read::PricingReadProvider::new(
        f.state.clone(),
        Arc::new(plan_support::entry_support::enforcer_for(tenant)),
    );
    let catalog = CatalogRef { tenant_id: tenant };
    let listed = provider
        .published_plans(
            &f.ctx,
            PublishedPlansQuery {
                catalog: catalog.clone(),
                limit: None,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.items[0].revision.revision_id, next);
    assert_eq!(
        listed.items[0].trial,
        Some(TrialOffer {
            unit: TrialUnit::Hour,
            count: 72
        })
    );
    let current = provider
        .current_revision(&f.ctx, PlanQuery { catalog, plan_id })
        .await
        .unwrap();
    assert_eq!(current.revision_id, next, "the switch is persisted");
    assert_eq!(revision(&f, next).await["trial"], hours);
}

/// The columns' CHECK holds the pair and its bounds; a row that got past it is corrupt and names
/// its revision, never a revision without a trial.
#[tokio::test]
async fn a_corrupt_stored_trial_is_never_read_as_none() {
    use bss_pricing::infra::plan_revisions::stored_trial;
    let (f, _) = setup().await;
    let eur = book(&f, "eur").await;
    let (_, rev) = plan(&f, "pro", eur).await;
    let mut m = plan_revision_repo::find(
        &f.db.conn().unwrap(),
        &scope(&f),
        f.ctx.subject_tenant_id(),
        rev,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stored_trial(&m).unwrap(), None);
    for (unit, count) in [
        (Some("day"), None),
        (None, Some(14)),
        (Some("day"), Some(0)),
        (Some("week"), Some(1)),
    ] {
        m.trial_unit = unit.map(str::to_owned);
        m.trial_count = count;
        assert!(
            matches!(stored_trial(&m), Err(RepoError::CorruptRow(what)) if what.contains(&rev.to_string())),
            "{unit:?} {count:?}"
        );
    }
}
