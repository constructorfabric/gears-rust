//! P-D-286: a recurring or one-time SKU may have a unit, the thing it counts (a seat, a licence).
//! Every read serves it, the head and its newest version hold the same one, and once a published
//! SKU has one it keeps it. The twin on Postgres is `tests/postgres_sku_unit.rs`.
use super::*;
use crate::infra::catalog_provider::BrowseCatalogProvider;
use crate::infra::reference_registry::LocalReferenceRegistry;
use crate::test_support::raw_string_opt;
use bss_pricing_sdk::product_catalog::ProductCatalogClientV1;
use bss_products_sdk::ReferenceRegistryV1;

/// The two types whose unit is the SKU's own.
const COUNTED: [&str; 2] = ["recurring", "one_time"];
const CODE: &str = "SKU_UNIT_IMMUTABLE";

impl F {
    /// `POST /skus` of a `kind` SKU with `unit`, which must succeed; its body.
    async fn create_kind(&self, code: &str, kind: &str, unit: Value) -> Value {
        let (status, s) = self
            .call(
                &self.app,
                &self.author,
                Method::POST,
                "/skus",
                json!({"code": code, "name": code, "type": kind, "unit": unit}),
                None,
            )
            .await;
        assert_eq!(status, 201, "{kind}: {s}");
        s
    }
    /// A published `kind` SKU with `unit`, at quorum 0; its id.
    async fn published_kind(&self, code: &str, kind: &str, unit: Value) -> Uuid {
        let s = self.create_kind(code, kind, unit).await;
        let id = Uuid::parse_str(s["id"].as_str().unwrap()).unwrap();
        self.publish(&self.app, id).await;
        id
    }
    async fn read(&self, path: &str) -> Value {
        let (status, b) = self
            .call(&self.app, &self.author, Method::GET, path, json!({}), None)
            .await;
        assert_eq!(status, 200, "{path}: {b}");
        b
    }
    /// A change that must apply at once (quorum 0).
    async fn change(&self, id: Uuid, body: Value) {
        let (status, b) = self.post(&self.app, id, "/changes", body.clone()).await;
        assert_eq!(status, 200, "{body}: {b}");
        assert_eq!(b["applied"], true, "{body}: {b}");
    }
    /// The unit the head's row stores, and the unit the newest version's snapshot stores: the rows
    /// as they are, behind every read.
    async fn stored_units(&self, id: Uuid) -> (Option<String>, Option<String>) {
        let head = raw_string_opt(
            &self.dsn,
            &format!(
                "SELECT unit AS v FROM products_sku WHERE {}",
                crate::test_support::id_matches("id", id)
            ),
        )
        .await;
        let version = raw_string_opt(
            &self.dsn,
            &format!(
                "SELECT json_extract(content, '$.unit') AS v FROM products_sku_version \
                 WHERE {} ORDER BY effective_from DESC, published_version DESC LIMIT 1",
                crate::test_support::id_matches("sku_id", id)
            ),
        )
        .await;
        (head, version)
    }
    /// Set columns of the head's row past every door, as an earlier build left them.
    async fn rewrite(&self, id: Uuid, set: &str) {
        let raw = sea_orm::Database::connect(&*self.dsn).await.unwrap();
        sea_orm::ConnectionTrait::execute_unprepared(
            &raw,
            &format!(
                "UPDATE products_sku SET {set} WHERE {}",
                crate::test_support::id_matches("id", id)
            ),
        )
        .await
        .unwrap();
        raw.close().await.unwrap();
    }
    fn registry(&self) -> LocalReferenceRegistry {
        LocalReferenceRegistry::for_owner("pricing")
            .with_runtime(self.state.clone(), Arc::new(flat_in_enforcer(self.tenant)))
    }
}

fn today() -> time::Date {
    OffsetDateTime::now_utc().date()
}

/// The create's answer, the card, the list, the unit under review, the versions, the version in
/// force on a date and the three in-process reads pricing makes all serve the stored unit.
#[tokio::test]
async fn every_read_serves_the_unit_of_a_recurring_and_a_one_time_sku() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let created = f.create_kind(kind, kind, json!("seat")).await;
        assert_eq!(created["unit"], "seat", "{kind}: the create's answer");
        let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
        assert_eq!(f.card(id).await["unit"], "seat", "{kind}: the draft's card");

        f.policy(1).await;
        let (status, unit) = f.post(&f.app, id, "/submit", json!({})).await;
        assert_eq!(status, 200, "{unit}");
        assert_eq!(unit["sku"]["unit"], "seat", "{kind}: the receipt");
        let reviewed = f
            .read(&format!(
                "/approval-units/{}",
                unit["unit"]["id"].as_str().unwrap()
            ))
            .await;
        assert_eq!(
            reviewed["snapshot"]["skus"][0]["unit"], "seat",
            "{kind}: the reviewer sees the unit: {reviewed}"
        );
        let (status, b) = f.approve(&unit, 1).await;
        assert_eq!(status, 200, "{b}");

        assert_eq!(f.card(id).await["unit"], "seat", "{kind}: the card");
        let listed = f
            .read(&format!("/skus?$filter=id eq {id}").replace(' ', "%20"))
            .await;
        assert_eq!(listed["items"][0]["unit"], "seat", "{kind}: {listed}");
        let found = f.read("/skus?q=seat").await;
        assert!(
            found["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["id"] == json!(id)),
            "{kind}: q finds the unit it shows: {found}"
        );
        let versions = f.read(&format!("/skus/{id}/versions")).await;
        assert_eq!(versions[0]["content"]["unit"], "seat", "{kind}: {versions}");
        let dated = f
            .read(&format!("/skus/{id}/versions/as-of?date={}", today()))
            .await;
        assert_eq!(dated["content"]["unit"], "seat", "{kind}: {dated}");

        let registry = f.registry();
        let head = registry
            .sku_for_write(&f.author, f.tenant, id)
            .await
            .unwrap();
        assert_eq!(head.unit.as_deref(), Some("seat"), "{kind}");
        let heads = registry
            .skus_for_write(&f.author, f.tenant, &[id])
            .await
            .unwrap();
        assert_eq!(heads[0].unit.as_deref(), Some("seat"), "{kind}");
        let version = registry
            .sku_version_as_of(&f.author, f.tenant, id, today())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version.content.unit.as_deref(), Some("seat"), "{kind}");
    }
}

/// The browse catalog's `metering_unit` says "this SKU is metered": pricing's contract has no other
/// flag. So a recurring SKU's own unit is not served there.
#[tokio::test]
async fn the_browse_catalog_serves_a_metering_unit_for_a_usage_sku_only() {
    let f = F::new(Leg::Unconfigured).await;
    let seat = f.published_kind("SEAT", "recurring", json!("seat")).await;
    let cloudlet = f.draft(&f.app, "CL", AT_1, CLOUDLET_UNIT).await;
    f.publish(&f.app, cloudlet).await;
    let catalog = BrowseCatalogProvider::new(f.state.db.db(), Arc::new(flat_in_enforcer(f.tenant)));
    let rows = catalog
        .get_skus(&f.author, &[seat, cloudlet])
        .await
        .unwrap();
    let of = |id: Uuid| rows.iter().find(|s| s.sku_id == id).unwrap();
    assert_eq!(of(seat).metering_unit, None);
    assert_eq!(of(seat).usage_type_ref, None);
    assert_eq!(of(cloudlet).metering_unit.as_deref(), Some(CLOUDLET_UNIT));
}

/// A usage SKU serves its type's unit and stores none, and a bundle has none: neither changes.
#[tokio::test]
async fn a_usage_sku_and_a_bundle_keep_their_units() {
    let f = F::new(Leg::Unconfigured).await;
    let usage = f.draft(&f.app, "U", AT_1, CLOUDLET_UNIT).await;
    f.publish(&f.app, usage).await;
    assert_eq!(f.card(usage).await["unit"], CLOUDLET_UNIT);
    assert_eq!(f.stored_units(usage).await, (None, None));
    let versions = f.read(&format!("/skus/{usage}/versions")).await;
    assert_eq!(versions[0]["content"]["unit"], CLOUDLET_UNIT);

    let bundle = f.create_kind("B", "bundle", json!("box")).await;
    assert_eq!(bundle["unit"], Value::Null);
    let bundle = Uuid::parse_str(bundle["id"].as_str().unwrap()).unwrap();
    f.publish(&f.app, bundle).await;
    assert_eq!(f.card(bundle).await["unit"], Value::Null);
    let (status, b) = f
        .post(&f.app, bundle, "/changes", json!({"unit": "box"}))
        .await;
    refused(status, &b, "BUNDLE_HAS_NO_METER", "unit", f.leg);
}

/// Pricing judges the head when a price is authored and the sale reads the dated version, so the
/// two hold one unit after every act that writes them. Read from the rows, not through a door.
#[tokio::test]
async fn the_head_and_its_newest_version_store_the_same_unit() {
    let seat = || Some("seat".to_owned());
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let with = f
            .published_kind(&format!("{kind}-with"), kind, json!("seat"))
            .await;
        assert_eq!(
            f.stored_units(with).await,
            (seat(), seat()),
            "{kind}: publish"
        );
        f.change(with, json!({"gl_code": "4000"})).await;
        assert_eq!(
            f.stored_units(with).await,
            (seat(), seat()),
            "{kind}: a change that does not name the unit keeps it"
        );

        let without = f
            .published_kind(&format!("{kind}-without"), kind, Value::Null)
            .await;
        assert_eq!(f.stored_units(without).await, (None, None), "{kind}");
        f.change(without, json!({"unit": "seat"})).await;
        assert_eq!(
            f.stored_units(without).await,
            (seat(), seat()),
            "{kind}: a change that adds the unit"
        );

        // A row cannot store a unit beside a derived ref (P-D-259), whatever the SKU's type: the
        // SKU has no unit until it drops the ref, on the head and on the version alike.
        let (status, s) = f
            .call(
                &f.app,
                &f.author,
                Method::POST,
                "/skus",
                json!({"code": format!("{kind}-ref"), "name": format!("{kind}-ref"), "type": kind,
                       "usage_type_ref": AT_1}),
                None,
            )
            .await;
        assert_eq!(status, 201, "{s}");
        let metered = Uuid::parse_str(s["id"].as_str().unwrap()).unwrap();
        f.publish(&f.app, metered).await;
        assert_eq!(f.stored_units(metered).await, (None, None), "{kind}");
        let (status, b) = f
            .post(&f.app, metered, "/changes", json!({"unit": "seat"}))
            .await;
        refused(status, &b, "DERIVED_UNIT_MISMATCH", "unit", f.leg);
        f.change(metered, json!({"usage_type_ref": null, "unit": "seat"}))
            .await;
        assert_eq!(f.stored_units(metered).await, (seat(), seat()), "{kind}");
    }
}

/// A published SKU without a unit gets one through the change door. The head serves it at once, the
/// version from its date: a sale before that date still reads none.
#[tokio::test]
async fn a_published_sku_gets_its_unit_through_the_change_door() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let id = f.published_kind(kind, kind, Value::Null).await;
        let from = today() + time::Duration::days(7);
        f.change(
            id,
            json!({"unit": "seat", "effective_from": from.to_string()}),
        )
        .await;
        let card = f.card(id).await;
        assert_eq!(card["unit"], "seat", "{kind}: {card}");
        assert_eq!(card["published_version"], 2, "{kind}: {card}");
        for (day, unit) in [
            (today(), Value::Null),
            (from.previous_day().unwrap(), Value::Null),
            (from, json!("seat")),
        ] {
            let dated = f
                .read(&format!("/skus/{id}/versions/as-of?date={day}"))
                .await;
            assert_eq!(dated["content"]["unit"], unit, "{kind} on {day}: {dated}");
        }
    }
}

/// Once a published recurring or one-time SKU has a unit, a change that renames or removes it is
/// 400 `SKU_UNIT_IMMUTABLE` on `unit` at the change door, before any catalog is asked, and at
/// submit's own judgement, and nothing is recorded. A change that sends the same unit again, or does not name it, applies.
#[tokio::test]
async fn a_published_unit_is_neither_renamed_nor_removed() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let id = f.published_kind(kind, kind, json!("seat")).await;
        let units = f.units().await;
        let other = if kind == "recurring" {
            "one_time"
        } else {
            "recurring"
        };
        for body in [
            json!({"unit": "pack"}),
            json!({"unit": null}),
            json!({"unit": "  "}),
            json!({"unit": "seat "}),
            json!({"unit": "pack", "gl_code": "4000"}),
            json!({"unit": "pack", "type": other}),
            json!({"unit": null, "type": other}),
            // The catalog cannot answer for this ref: the door refuses the unit before it asks.
            json!({"unit": "pack", "usage_type_ref": GTS}),
        ] {
            let (status, b) = f.post(&f.app, id, "/changes", body.clone()).await;
            refused(status, &b, CODE, "unit", f.leg);
            match f.at_apply(id, body.clone()).await {
                Err(bss_approval::ApprovalError::InvalidSubmit { code, field, .. }) => {
                    assert_eq!((code, &*field), (CODE, "unit"), "{body}");
                }
                unexpected => panic!("{kind} {body}: submit judged {unexpected:?}"),
            }
            let card = f.card(id).await;
            assert_eq!(card["unit"], "seat", "{body}");
            assert_eq!(
                card["type_change_pending"], false,
                "{body}: no fence is left"
            );
            assert_eq!(card["published_version"], 1, "{body}");
        }
        assert_eq!(f.units().await, units, "{kind}: no unit was recorded");
        f.assert_never_asked();
        f.change(id, json!({"unit": "seat", "gl_code": "4000"}))
            .await;
        assert_eq!(f.card(id).await["unit"], "seat");

        // A deprecated SKU is a published one here.
        f.change(id, json!({"lifecycle": "deprecated"})).await;
        let (status, b) = f
            .post(&f.app, id, "/changes", json!({"unit": "pack"}))
            .await;
        refused(status, &b, CODE, "unit", f.leg);
    }
}

/// A change that added a unit when it was submitted is judged again at apply. A concurrent writer
/// gave the head another unit meanwhile, so the approve would rename it: 409, the head as the
/// writer left it, the unit still pending.
#[tokio::test]
async fn a_stale_change_cannot_rename_a_unit_at_apply() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let id = f.published_kind(kind, kind, Value::Null).await;
        f.policy(1).await;
        let (status, unit) = f
            .post(&f.app, id, "/changes", json!({"unit": "seat"}))
            .await;
        assert_eq!(status, 200, "{kind}: {unit}");
        assert_eq!(unit["applied"], false, "{unit}");
        {
            let (db, scope) = repo_connection(&f.dsn, f.tenant).await;
            let conn = db.conn().unwrap();
            let mut content = bss_products_sdk::models::SkuContent::from(
                &repo::find_sku(&conn, &scope, f.tenant, id)
                    .await
                    .unwrap()
                    .unwrap(),
            );
            content.unit = Some("pack".to_owned());
            repo::write_sku_content(
                &conn,
                &scope,
                f.tenant,
                id,
                &content,
                OffsetDateTime::now_utc(),
            )
            .await
            .unwrap();
        }
        let left = f.card(id).await;
        let (status, b) = f.approve(&unit, 1).await;
        assert_eq!(status, 409, "{kind}: {b}");
        assert_eq!(problem_code(&b), CODE, "{kind}: {b}");
        let card = f.card(id).await;
        assert_eq!(card, left, "the head as the writer left it");
        assert_eq!(card["unit"], "pack", "{card}");
        assert_eq!(card["pending_unit_id"], unit["unit"]["id"], "still pending");
    }
}

/// A publish that was submitted to an earlier build: the draft's row held a unit that no read
/// served, so the reviewed content has none. The approve is a business refusal, `UNIT_STALE`, and
/// the next generation shows the unit and publishes it.
#[tokio::test]
async fn a_publish_pending_since_an_earlier_build_is_shown_with_its_unit_before_it_applies() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let s = f.create_kind(kind, kind, Value::Null).await;
        let id = Uuid::parse_str(s["id"].as_str().unwrap()).unwrap();
        f.policy(1).await;
        let (status, unit) = f.post(&f.app, id, "/submit", json!({})).await;
        assert_eq!(status, 200, "{unit}");
        f.rewrite(id, "unit = 'seat'").await;
        let (status, b) = f.approve(&unit, 1).await;
        assert_eq!(status, 400, "{kind}: {b}");
        assert_eq!(problem_code(&b), "UNIT_STALE", "{kind}: {b}");
        let reviewed = f
            .read(&format!(
                "/approval-units/{}",
                unit["unit"]["id"].as_str().unwrap()
            ))
            .await;
        assert_eq!(
            reviewed["snapshot"]["skus"][0]["unit"], "seat",
            "{kind}: the reviewer now sees the unit: {reviewed}"
        );
        let (status, b) = f.approve(&unit, 2).await;
        assert_eq!(status, 200, "{kind}: {b}");
        let seat = || Some("seat".to_owned());
        assert_eq!(f.stored_units(id).await, (seat(), seat()), "{kind}");
    }
}

/// A change that was submitted to an earlier build may name a unit on a SKU whose row cannot store
/// one, because the SKU still names a derived usage type. Its apply is a 409 that says so, and the
/// unit stays pending.
#[tokio::test]
async fn a_unit_pending_beside_a_derived_ref_is_refused_at_apply() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let id = f.published_kind(kind, kind, Value::Null).await;
        f.policy(1).await;
        let (status, unit) = f
            .post(&f.app, id, "/changes", json!({"unit": "seat"}))
            .await;
        assert_eq!(status, 200, "{kind}: {unit}");
        // The door refuses such a change now, so the ref arrives after the submit. The refresh that
        // follows leaves the unit as the earlier build recorded it: a unit beside the ref.
        f.rewrite(id, &format!("usage_type_ref = '{AT_1}'")).await;
        let (status, b) = f.approve(&unit, 1).await;
        assert_eq!(status, 400, "{kind}: {b}");
        assert_eq!(problem_code(&b), "UNIT_STALE", "{kind}: {b}");
        let (status, b) = f.approve(&unit, 2).await;
        assert_eq!(status, 409, "{kind}: {b}");
        assert_eq!(problem_code(&b), "DERIVED_UNIT_MISMATCH", "{kind}: {b}");
        let card = f.card(id).await;
        assert_eq!(card["pending_unit_id"], unit["unit"]["id"], "still pending");
        assert_eq!(f.stored_units(id).await, (None, None), "{kind}");
    }
}

/// A recurring or one-time draft that names a derived usage type cannot store a unit beside it, so
/// any unit is refused at the save, the usage type's own included: none is dropped without a word.
#[tokio::test]
async fn a_draft_beside_a_derived_ref_refuses_any_unit() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        for unit in [CLOUDLET_UNIT, "seat"] {
            let (status, b) = f
                .call(
                    &f.app,
                    &f.author,
                    Method::POST,
                    "/skus",
                    json!({
                        "code": "X", "name": "X", "type": kind, "usage_type_ref": AT_1, "unit": unit
                    }),
                    None,
                )
                .await;
            refused(status, &b, "DERIVED_UNIT_MISMATCH", "unit", f.leg);
        }
        // Either half of the pair may arrive in a patch, and so may the type.
        let metered = f.create_kind(&format!("M-{kind}"), kind, Value::Null).await;
        let metered = Uuid::parse_str(metered["id"].as_str().unwrap()).unwrap();
        let (status, b) = f.patch(metered, json!({"usage_type_ref": AT_1})).await;
        assert_eq!(status, 200, "{kind}: the ref alone stays allowed: {b}");
        let counted = f
            .create_kind(&format!("C-{kind}"), kind, json!(CLOUDLET_UNIT))
            .await;
        let counted = Uuid::parse_str(counted["id"].as_str().unwrap()).unwrap();
        let usage = f
            .create_kind(&format!("U-{kind}"), "usage", Value::Null)
            .await;
        let usage = Uuid::parse_str(usage["id"].as_str().unwrap()).unwrap();
        let (status, b) = f.patch(usage, json!({"usage_type_ref": AT_1})).await;
        assert_eq!(status, 200, "{kind}: {b}");
        for (id, patch) in [
            (metered, json!({"unit": CLOUDLET_UNIT})),
            (counted, json!({"usage_type_ref": AT_1})),
            (usage, json!({"type": kind, "unit": CLOUDLET_UNIT})),
        ] {
            let before = f.card(id).await;
            let (status, b) = f.patch(id, patch.clone()).await;
            refused(status, &b, "DERIVED_UNIT_MISMATCH", "unit", f.leg);
            assert_eq!(
                f.card(id).await,
                before,
                "{kind}: {patch}: nothing is written"
            );
        }
        // Clearing the ref in the same request is the way out.
        let (status, b) = f
            .patch(metered, json!({"usage_type_ref": null, "unit": "seat"}))
            .await;
        assert_eq!(status, 200, "{kind}: {b}");
        assert_eq!(b["unit"], "seat", "{kind}");
    }
}

/// A type change keeps its own rules. Between recurring and one-time the unit stays. A bundle has
/// none and a usage SKU has its type's, so a change onto either drops it without being told to, and
/// a SKU that comes back from a bundle takes a new one.
#[tokio::test]
async fn a_type_change_keeps_or_drops_the_unit_as_its_type_requires() {
    let f = F::new(Leg::Unconfigured).await;
    let id = f.published_kind("T", "recurring", json!("seat")).await;
    f.change(id, json!({"type": "one_time"})).await;
    assert_eq!(f.card(id).await["unit"], "seat", "recurring to one-time");
    f.change(id, json!({"type": "recurring"})).await;
    assert_eq!(f.card(id).await["unit"], "seat", "one-time to recurring");

    f.change(id, json!({"type": "bundle"})).await;
    let card = f.card(id).await;
    assert_eq!(
        (&card["type"], &card["unit"]),
        (&json!("bundle"), &Value::Null)
    );
    assert_eq!(f.stored_units(id).await, (None, None));
    f.change(id, json!({"type": "recurring", "unit": "pack"}))
        .await;
    assert_eq!(
        f.card(id).await["unit"],
        "pack",
        "a bundle had no unit to keep"
    );
    let versions = f.read(&format!("/skus/{id}/versions")).await;
    let units: Vec<_> = versions
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["content"]["unit"].clone())
        .collect();
    assert_eq!(
        units,
        [
            json!("seat"),
            json!("seat"),
            json!("seat"),
            Value::Null,
            json!("pack")
        ]
    );

    let (status, b) = f
        .post(
            &f.app,
            id,
            "/changes",
            json!({"type": "bundle", "unit": "pack"}),
        )
        .await;
    refused(status, &b, "BUNDLE_HAS_NO_METER", "unit", f.leg);
    assert_eq!(f.card(id).await["type_change_pending"], false);

    f.change(id, json!({"type": "usage", "usage_type_ref": AT_1}))
        .await;
    let card = f.card(id).await;
    assert_eq!(
        (&card["type"], &card["unit"]),
        (&json!("usage"), &json!(CLOUDLET_UNIT))
    );
    assert_eq!(f.stored_units(id).await, (None, None));
}

/// A draft may change and clear its unit, and its type with it: the unit of a meter is not the unit
/// of the recurring SKU the draft becomes.
#[tokio::test]
async fn a_draft_edits_its_unit_freely() {
    let f = F::new(Leg::Unconfigured).await;
    let s = f.create_kind("D", "recurring", json!("seat")).await;
    let id = Uuid::parse_str(s["id"].as_str().unwrap()).unwrap();
    for (patch, unit) in [
        (json!({"unit": "pack"}), json!("pack")),
        (json!({"name": "renamed"}), json!("pack")),
        (json!({"type": "one_time"}), json!("pack")),
        (json!({"unit": null}), Value::Null),
        (json!({"unit": "seat"}), json!("seat")),
        (json!({"type": "bundle"}), Value::Null),
        (json!({"type": "recurring"}), Value::Null),
        (json!({"unit": "licence"}), json!("licence")),
        (
            json!({"type": "usage", "usage_type_ref": AT_1}),
            json!(CLOUDLET_UNIT),
        ),
        (
            json!({"type": "recurring", "usage_type_ref": null}),
            Value::Null,
        ),
        (json!({"type": "one_time", "unit": "piece"}), json!("piece")),
    ] {
        let (status, b) = f.patch(id, patch.clone()).await;
        assert_eq!(status, 200, "{patch}: {b}");
        assert_eq!(b["unit"], unit, "{patch}: {b}");
        assert_eq!(f.card(id).await["unit"], unit, "{patch}");
    }
    // The change door is not a draft's: it answers its own refusal, not the published unit's.
    let (status, b) = f
        .post(&f.app, id, "/changes", json!({"unit": "pack"}))
        .await;
    assert_eq!(status, 400, "{b}");
    assert_eq!(problem_code(&b), "ILLEGAL_TRANSITION", "{b}");
}

/// A blank unit is no unit, as it is on a usage SKU (P-D-232): it is stored as none.
#[tokio::test]
async fn a_blank_unit_is_no_unit() {
    let f = F::new(Leg::Unconfigured).await;
    for kind in COUNTED {
        let s = f.create_kind(kind, kind, json!("  ")).await;
        assert_eq!(s["unit"], Value::Null, "{kind}: {s}");
        let id = Uuid::parse_str(s["id"].as_str().unwrap()).unwrap();
        assert_eq!(f.patch(id, json!({"unit": "seat"})).await.1["unit"], "seat");
        assert_eq!(
            f.patch(id, json!({"unit": ""})).await.1["unit"],
            Value::Null
        );
        f.publish(&f.app, id).await;
        f.change(id, json!({"unit": " ", "gl_code": "4000"})).await;
        assert_eq!(f.card(id).await["unit"], Value::Null, "{kind}");
        assert_eq!(f.stored_units(id).await, (None, None), "{kind}");
    }
    // A row an earlier build stored with a blank unit reads as a SKU without one.
    let (db, scope) = repo_connection(&f.dsn, f.tenant).await;
    let conn = db.conn().unwrap();
    let id = f.published_kind("OLD", "recurring", Value::Null).await;
    f.rewrite(id, "unit = ' '").await;
    let sku = repo::find_sku(&conn, &scope, f.tenant, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sku.unit, None);
}
