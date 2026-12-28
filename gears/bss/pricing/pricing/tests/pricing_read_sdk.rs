#![allow(clippy::expect_used, clippy::unwrap_used)]
mod plan_support;
mod seam_support;
mod service_grant_support;
use bss_pricing_sdk::read::{PriceModel, PricingReadV1};
use seam_support::ReadFixture;

#[tokio::test]
async fn approved_money_is_exact_and_authorized() {
    let f = ReadFixture::new().await;
    let price = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    match price.model {
        PriceModel::PerUnit { unit_amount } => assert_eq!(unit_amount.to_string(), "0.047"),
        other => panic!("unexpected price model: {other:?}"),
    }
    assert!(
        f.provider
            .price(&f.denied_ctx, f.price_query.clone())
            .await
            .is_err()
    );
}

/// D-520, amended: the typed read says a cancelled price is cancelled. It stays readable by id with
/// its money as approved, and it is never the price in force: resolve on a day inside its window
/// still binds the approved price before it.
#[tokio::test]
async fn a_cancelled_price_reads_cancelled_by_id_and_is_never_in_force() {
    use bss_pricing_sdk::read::{PriceQuery, PriceState};
    let f = ReadFixture::new().await;
    let approved = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    assert_eq!(approved.state, PriceState::Approved);
    let cancelled = seam_support::put(
        &f.fixture,
        approved.price_book_entry_id,
        seam_support::Row {
            price: serde_json::json!({"rate":"0.09"}),
            from: "2026-09-10",
            state: "cancelled",
            version_no: 2,
            ..seam_support::Row::default()
        },
    )
    .await;
    let read = f
        .provider
        .price(
            &f.ctx,
            PriceQuery {
                price_id: cancelled,
                ..f.price_query.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(read.state, PriceState::Cancelled);
    assert_eq!(read.effective_from, seam_support::date("2026-09-10"));
    match read.model {
        PriceModel::PerUnit { unit_amount } => assert_eq!(unit_amount.to_string(), "0.09"),
        other => panic!("unexpected price model: {other:?}"),
    }
    assert_eq!(f.resolve_query.date, seam_support::date("2026-09-15"));
    let resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let binding = resolved.cells[0].binding.as_ref().unwrap();
    assert_eq!(binding.price.price_id, approved.price_id);
    assert_eq!(binding.price.state, PriceState::Approved);
}

#[tokio::test]
async fn rest_and_sdk_resolve_the_same_stored_matrix() {
    let f = ReadFixture::new().await;
    let sdk = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let (status, rest) = seam_support::resolve(
        &f.fixture,
        &format!(
            "plan_revision_id={}&date={}",
            f.resolve_query.revision_id, f.resolve_query.date
        ),
    )
    .await;
    assert_eq!(status, 200, "{rest}");
    assert_eq!(
        sdk.cells.len(),
        rest["items"][0]["chains"].as_array().unwrap().len()
    );
    let binding = sdk.cells[0].binding.as_ref().unwrap();
    assert_eq!(
        binding.price.price_id.to_string(),
        rest["items"][0]["chains"][0]["binding"]["price_id"]
    );
    assert_eq!(binding.unit.as_deref(), Some("cloudlet_hour"));
}

#[tokio::test]
async fn read_actions_are_distinct_and_no_actor_name_bypasses_pdp() {
    use bss_pricing_sdk::read::PlanQuery;
    let f = ReadFixture::new().await;
    let plan_reader = plan_support::holding(&f.fixture, "plan:read");
    let price_reader = plan_support::holding(&f.fixture, "price:read");
    let bindings = f
        .provider
        .resolve(&plan_reader, f.resolve_query.clone())
        .await
        .unwrap();
    let plan = PlanQuery {
        catalog: f.price_query.catalog.clone(),
        plan_id: bindings.plan_id,
    };
    assert_eq!(
        f.provider
            .current_revision(&plan_reader, plan.clone())
            .await
            .unwrap()
            .revision_id,
        bindings.revision_id
    );
    assert_eq!(
        f.provider
            .price(&plan_reader, f.price_query.clone())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    f.provider
        .price(&price_reader, f.price_query.clone())
        .await
        .unwrap();
    assert_eq!(
        f.provider
            .resolve(&price_reader, f.resolve_query.clone())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(
        f.provider
            .current_revision(&price_reader, plan)
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(
        f.provider
            .price(
                &toolkit_security::SecurityContext::anonymous(),
                f.price_query.clone()
            )
            .await
            .unwrap_err()
            .status_code(),
        401
    );
    assert_eq!(
        f.provider
            .resolve(
                &toolkit_security::SecurityContext::anonymous(),
                f.resolve_query.clone()
            )
            .await
            .unwrap_err()
            .status_code(),
        401
    );
    let system = plan_support::holding(&f.fixture, "bss-rating.system");
    assert_eq!(
        f.provider
            .price(&system, f.price_query.clone())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(
        f.provider
            .resolve(&system, f.resolve_query.clone())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    let mut foreign = f.price_query.clone();
    foreign.catalog.tenant_id = uuid::Uuid::new_v4();
    assert_eq!(
        f.provider
            .price(&f.ctx, foreign)
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    let mut foreign = f.resolve_query.clone();
    foreign.catalog.tenant_id = uuid::Uuid::new_v4();
    assert_eq!(
        f.provider
            .resolve(&f.ctx, foreign)
            .await
            .unwrap_err()
            .status_code(),
        403
    );
}

#[tokio::test]
async fn closed_money_stays_readable_and_nonapproved_prices_are_indistinguishable() {
    use bss_pricing::infra::storage::repo::price_repo;
    let f = ReadFixture::new().await;
    let original = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    let conn = f.fixture.db.conn().unwrap();
    let scope = plan_support::scope(&f.fixture);
    let tenant = f.ctx.subject_tenant_id();
    let row = price_repo::find(&conn, &scope, tenant, original.price_id)
        .await
        .unwrap()
        .unwrap();
    price_repo::set_window(
        &conn,
        &scope,
        tenant,
        row.id,
        row.version,
        Some(seam_support::date("2026-10-01")),
        true,
        time::OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    update_by_id(
        &f.fixture,
        "UPDATE pricing_price SET closed_explicitly = TRUE WHERE id = ?",
        original.price_id,
    )
    .await;
    seam_support::put(
        &f.fixture,
        original.price_book_entry_id,
        seam_support::Row {
            price: serde_json::json!({"rate":"0.09"}),
            from: "2026-10-01",
            version_no: 2,
            ..seam_support::Row::default()
        },
    )
    .await;
    let closed = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    assert_eq!(closed.money_digest, original.money_digest);
    assert_eq!(closed.model, original.model);
    assert_eq!(closed.ends_on, Some(seam_support::date("2026-10-01")));
    for (index, state) in ["draft", "pending", "rejected"].into_iter().enumerate() {
        let id = seam_support::put(
            &f.fixture,
            original.price_book_entry_id,
            seam_support::Row {
                price: serde_json::json!({"rate":"0.05"}),
                state,
                version_no: i32::try_from(index).unwrap() + 3,
                ..seam_support::Row::default()
            },
        )
        .await;
        let query = bss_pricing_sdk::read::PriceQuery {
            price_id: id,
            ..f.price_query.clone()
        };
        assert_eq!(
            f.provider
                .price(&f.ctx, query)
                .await
                .unwrap_err()
                .status_code(),
            404
        );
    }
    let foreign_fixture = ReadFixture::new().await;
    for price_id in [uuid::Uuid::new_v4(), foreign_fixture.price_query.price_id] {
        assert_eq!(
            f.provider
                .price(
                    &f.ctx,
                    bss_pricing_sdk::read::PriceQuery {
                        price_id,
                        ..f.price_query.clone()
                    }
                )
                .await
                .unwrap_err()
                .status_code(),
            404
        );
    }
}

#[tokio::test]
async fn unit_and_dimension_identity_are_in_binding_digest_and_selections_are_checked() {
    use bss_pricing_sdk::digest::selected_bindings_digest;
    let f = ReadFixture::new().await;
    let mut resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let selected = vec![resolved.cells[0].selection.clone()];
    let before = selected_bindings_digest(&resolved, &selected).unwrap();
    let money = resolved.cells[0]
        .binding
        .as_ref()
        .unwrap()
        .price
        .money_digest;
    resolved.cells[0].binding.as_mut().unwrap().unit = Some("cloudlet_second".into());
    assert_ne!(
        before,
        selected_bindings_digest(&resolved, &selected).unwrap()
    );
    assert_eq!(
        money,
        resolved.cells[0]
            .binding
            .as_ref()
            .unwrap()
            .price
            .money_digest
    );
    resolved.cells[0].binding.as_mut().unwrap().dimension_key = Some("region".into());
    assert_ne!(
        before,
        selected_bindings_digest(&resolved, &selected).unwrap()
    );
    assert!(
        selected_bindings_digest(&resolved, &[selected[0].clone(), selected[0].clone()]).is_err()
    );
    let mut unknown = selected[0].clone();
    unknown.item_id = uuid::Uuid::new_v4();
    assert!(selected_bindings_digest(&resolved, &[unknown]).is_err());
    resolved.cells[0].binding = None;
    assert!(selected_bindings_digest(&resolved, &selected).is_err());
}

#[tokio::test]
async fn sdk_pins_validate_explicit_item_and_dimension() {
    use bss_pricing_sdk::read::PricePin;
    let f = ReadFixture::new().await;
    let resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let mut query = f.resolve_query.clone();
    let pin = PricePin {
        item_id: resolved.cells[0].selection.item_id,
        dimension_value: None,
        price_id: f.price_query.price_id,
    };
    query.pins.push(pin.clone());
    assert_eq!(
        f.provider.resolve(&f.ctx, query.clone()).await.unwrap(),
        resolved
    );
    query.pins.push(pin);
    assert_eq!(
        f.provider
            .resolve(&f.ctx, query.clone())
            .await
            .unwrap_err()
            .status_code(),
        400
    );
    query.pins.truncate(1);
    query.pins[0].item_id = uuid::Uuid::new_v4();
    assert_eq!(
        f.provider
            .resolve(&f.ctx, query)
            .await
            .unwrap_err()
            .status_code(),
        400
    );
}

#[tokio::test]
async fn missing_descriptors_remain_nullable_on_rest_and_typed_failure_on_sdk() {
    use bss_pricing::api::pricing_read::PricingReadProvider;
    let w = seam_support::world().await;
    let provider = PricingReadProvider::new(
        w.f.state.clone(),
        std::sync::Arc::new(plan_support::entry_support::enforcer_for(
            w.f.ctx.subject_tenant_id(),
        )),
    );
    let query = bss_pricing_sdk::read::ResolveQuery {
        catalog: bss_pricing_sdk::read::CatalogRef {
            tenant_id: w.f.ctx.subject_tenant_id(),
        },
        revision_id: w.revision,
        date: seam_support::date("2026-09-15"),
        item_id: None,
        pins: vec![],
    };
    let (status, rest) = seam_support::resolve(
        &w.f,
        &format!("plan_revision_id={}&date=2026-09-15", w.revision),
    )
    .await;
    assert_eq!(status, 200);
    assert!(rest["items"][0]["sku_version"].is_null());
    let error = provider.resolve(&w.f.ctx, query).await.unwrap_err();
    let body = serde_json::to_value(toolkit_canonical_errors::Problem::from_error(&error).unwrap())
        .unwrap();
    assert_eq!(
        body["context"]["violations"][0]["type"], "INCOMPLETE_COMMERCIAL_INPUTS",
        "{body}"
    );
    assert_eq!(body["context"]["violations"][0]["subject"], "sku_version");
}

#[tokio::test]
async fn current_revision_promotes_due_revision_even_without_ticker() {
    use bss_pricing::infra::storage::{
        entity::plan_revision,
        repo::{plan_repo, plan_revision_repo},
    };
    use bss_pricing_sdk::read::PlanQuery;
    let f = ReadFixture::new().await;
    let resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let query = PlanQuery {
        catalog: f.price_query.catalog.clone(),
        plan_id: resolved.plan_id,
    };
    let scope = plan_support::scope(&f.fixture);
    let conn = f.fixture.db.conn().unwrap();
    let tenant = f.ctx.subject_tenant_id();
    let old = plan_revision_repo::find(&conn, &scope, tenant, resolved.revision_id)
        .await
        .unwrap()
        .unwrap();
    let id = uuid::Uuid::now_v7();
    let future = time::OffsetDateTime::now_utc().date() + time::Duration::days(3);
    plan_revision_repo::insert(
        &conn,
        &scope,
        plan_revision::Model {
            id,
            rev_no: 2,
            state: "draft".into(),
            available_from: Some(future),
            pending_unit_id: None,
            approved_by_unit_id: None,
            published_at: None,
            version: 1,
            ..old
        },
    )
    .await
    .unwrap();
    let unit = plan_support::lock(&f.fixture, id).await;
    plan_revision_repo::schedule(
        &conn,
        &scope,
        tenant,
        id,
        unit,
        time::OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    assert_eq!(
        f.provider
            .current_revision(&f.ctx, query.clone())
            .await
            .unwrap()
            .revision_id,
        resolved.revision_id
    );
    update_by_id(
        &f.fixture,
        "UPDATE pricing_plan_revision SET available_from = '2020-01-01' WHERE id = ?",
        id,
    )
    .await;
    let counts = seam_support::written(&f.fixture).await;
    assert_eq!(
        f.provider
            .current_revision(&f.ctx, query.clone())
            .await
            .unwrap()
            .revision_id,
        id
    );
    assert_eq!(
        plan_repo::find(&conn, &scope, tenant, query.plan_id)
            .await
            .unwrap()
            .unwrap()
            .published_rev,
        Some(2)
    );
    let after = seam_support::written(&f.fixture).await;
    assert!(after[0] > counts[0]);
    assert!(after[2] > counts[2]);
    assert_eq!(
        f.provider
            .current_revision(&f.ctx, query)
            .await
            .unwrap()
            .revision_id,
        id
    );
    assert_eq!(
        seam_support::written(&f.fixture).await,
        after,
        "switch emits and audits once"
    );
}

/// History wins: the typed read serves the scale stored with the price, never the currency
/// table's, on the price read and on the bound price alike, and REST resolve says the same.
#[tokio::test]
async fn the_stored_scale_is_served_whatever_the_table_says() {
    let f = ReadFixture::new().await;
    let initial = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    assert_eq!(
        (initial.currency.code(), initial.currency.scale()),
        ("EUR", 2),
        "a EUR price written at the ISO scale"
    );
    // A scale the ISO table does not give EUR, as a price stored under another table would carry.
    update_by_id(
        &f.fixture,
        "UPDATE pricing_price SET currency_scale = 4 WHERE id = ?",
        initial.price_id,
    )
    .await;
    let read = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    assert_eq!(
        read.currency.scale(),
        4,
        "the price read serves the stored scale"
    );
    let resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let binding = resolved.cells[0].binding.as_ref().unwrap();
    assert_eq!(
        binding.price.currency.scale(),
        4,
        "the bound price serves the stored scale, the one its invoice line posts at"
    );
    let (status, rest) = seam_support::resolve(
        &f.fixture,
        &format!(
            "plan_revision_id={}&date={}",
            f.resolve_query.revision_id, f.resolve_query.date
        ),
    )
    .await;
    assert_eq!(status, 200, "REST resolves the same matrix");
    assert_eq!(
        rest["items"][0]["chains"][0]["binding"]["currency_scale"], 4,
        "REST serves the stored scale"
    );
}

async fn update_by_id(f: &plan_support::Fixture, sql: &str, id: uuid::Uuid) {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    let changed = Database::connect(&f.dsn)
        .await
        .unwrap()
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql,
            [id.into()],
        ))
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1);
}

#[tokio::test]
async fn dimension_matrix_default_fallback_and_uncovered_cells_match_rest() {
    let f = ReadFixture::new().await;
    let initial = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    seam_support::dimension(&f.fixture, "region", &["eu", "us"]).await;
    update_by_id(
        &f.fixture,
        "UPDATE pricing_price_book_entry SET dimension_key = 'region' WHERE id = ?",
        initial.price_book_entry_id,
    )
    .await;
    let own = seam_support::put(
        &f.fixture,
        initial.price_book_entry_id,
        seam_support::Row {
            dim: Some("eu"),
            price: serde_json::json!({"rate":"0.052"}),
            version_no: 2,
            ..seam_support::Row::default()
        },
    )
    .await;
    let resolved = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    let (status, rest) = seam_support::resolve(
        &f.fixture,
        &format!(
            "plan_revision_id={}&date={}",
            f.resolve_query.revision_id, f.resolve_query.date
        ),
    )
    .await;
    assert_eq!(status, 200);
    let chains = rest["items"][0]["chains"].as_array().unwrap();
    assert_eq!(resolved.cells.len(), chains.len());
    for (cell, chain) in resolved.cells.iter().zip(chains) {
        assert_eq!(
            serde_json::to_value(&cell.selection.dimension_value).unwrap(),
            chain["dim_value"]
        );
        let binding = cell.binding.as_ref().unwrap();
        assert_eq!(binding.dimension_key.as_deref(), Some("region"));
        assert_eq!(
            binding.price.price_id.to_string(),
            chain["binding"]["price_id"]
        );
        assert_eq!(
            binding.via_default,
            cell.selection.dimension_value.as_deref() == Some("us")
        );
    }
    assert_eq!(
        resolved.cells[1].binding.as_ref().unwrap().price.price_id,
        own
    );
    let mut query = f.resolve_query.clone();
    query.date = seam_support::date("2026-08-01");
    let uncovered = f.provider.resolve(&f.ctx, query).await.unwrap();
    assert_eq!(uncovered.cells.len(), 3);
    assert!(uncovered.cells.iter().all(|c| c.binding.is_none()));
}

/// The published plan list: only the plans that sell today, in code order, each with the revision
/// `current_revision` names; paged by the list's own cursor; under `plan:read` alone.
#[tokio::test]
async fn published_plans_list_the_selling_plans_with_their_revision_in_effect() {
    use bss_pricing_sdk::read::{PlanQuery, PublishedPlansQuery};
    let f = ReadFixture::new().await;
    let catalog = f.price_query.catalog.clone();
    let book = plan_support::book(&f.fixture, "list").await;
    // ALPHA is only drafted: it does not sell, so it is never offered.
    plan_support::plan(&f.fixture, "alpha", book).await;
    // BRAVO is published: it sells today beside the fixture's SEAM.
    let (bravo, bravo_rev) = plan_support::plan(&f.fixture, "bravo", book).await;
    let bravo_id = plan_support::id_of(&bravo["id"]);
    // Its revision offers a trial, which the list names with it (D-570).
    let (s, offered, _) = f
        .fixture
        .call(
            "PATCH",
            &format!("/plan-revisions/{bravo_rev}"),
            serde_json::json!({"trial": {"unit": "hour", "count": 48}}),
            Some("\"1\""),
            None,
        )
        .await;
    assert_eq!(s, 200, "{offered}");
    plan_support::publish(&f.fixture, bravo_id, bravo_rev).await;
    // BRAVO's next revision is drafted on a USD book: it is BRAVO's current revision, but the
    // list names the currency and the trial of the revision in effect, the one it sells (D-542).
    let dollars = plan_support::book_in(&f.fixture, "list-usd", "USD").await;
    let (s, next, _) = f
        .fixture
        .call(
            "POST",
            &format!("/plans/{bravo_id}/revisions"),
            serde_json::json!({}),
            None,
            Some("bravo-next"),
        )
        .await;
    assert_eq!(s, 201, "{next}");
    let next_path = format!("/plan-revisions/{}", plan_support::id_of(&next["id"]));
    let (_, _, tag) = f
        .fixture
        .call("GET", &next_path, serde_json::json!({}), None, None)
        .await;
    let (s, patched, _) = f
        .fixture
        .call(
            "PATCH",
            &next_path,
            serde_json::json!({"book_id": dollars, "trial": null}),
            Some(&tag),
            None,
        )
        .await;
    assert_eq!(s, 200, "{patched}");

    let all = f
        .provider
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
    let codes: Vec<&str> = all.items.iter().map(|p| p.code.as_str()).collect();
    assert_eq!(codes, ["BRAVO", "SEAM"]);
    assert_eq!(all.next_cursor, None);
    for plan in &all.items {
        let current = f
            .provider
            .current_revision(
                &f.ctx,
                PlanQuery {
                    catalog: catalog.clone(),
                    plan_id: plan.plan_id,
                },
            )
            .await
            .unwrap();
        assert_eq!(plan.revision, current, "{}", plan.code);
    }
    assert_eq!(all.items[0].revision.revision_id, bravo_rev);
    assert_eq!(all.items[0].name, "Plan bravo");
    assert_eq!(all.items[0].currency, "EUR");
    assert_eq!(
        (all.items[0].trial, all.items[1].trial),
        (
            Some(bss_pricing_sdk::read::TrialOffer {
                unit: bss_pricing_sdk::read::TrialUnit::Hour,
                count: 48,
            }),
            None
        )
    );
    assert!(
        !all.items[1].currency.is_empty(),
        "every offered plan names its currency"
    );

    // One plan per page: the cursor of the first page reads the second, which is the last.
    let first = f
        .provider
        .published_plans(
            &f.ctx,
            PublishedPlansQuery {
                catalog: catalog.clone(),
                limit: Some(1),
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].code, "BRAVO");
    let second = f
        .provider
        .published_plans(
            &f.ctx,
            PublishedPlansQuery {
                catalog: catalog.clone(),
                limit: Some(1),
                cursor: first.next_cursor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].code, "SEAM");
    assert_eq!(second.next_cursor, None);

    // A token the list did not issue is the caller's mistake.
    assert_eq!(
        f.provider
            .published_plans(
                &f.ctx,
                PublishedPlansQuery {
                    catalog: catalog.clone(),
                    limit: None,
                    cursor: Some("not-a-cursor".into()),
                },
            )
            .await
            .unwrap_err()
            .status_code(),
        400
    );

    // `plan:read` is the grant; `price:read` alone and no grant are refused.
    let plan_reader = plan_support::holding(&f.fixture, "plan:read");
    let price_reader = plan_support::holding(&f.fixture, "price:read");
    let query = PublishedPlansQuery {
        catalog,
        limit: None,
        cursor: None,
    };
    assert_eq!(
        f.provider
            .published_plans(&plan_reader, query.clone())
            .await
            .unwrap()
            .items
            .len(),
        2
    );
    for refused in [&price_reader, &f.denied_ctx] {
        assert_eq!(
            f.provider
                .published_plans(refused, query.clone())
                .await
                .unwrap_err()
                .status_code(),
            403
        );
    }
}

#[tokio::test]
async fn plan_labels_name_every_held_plan_and_say_whether_it_sells() {
    use bss_pricing_sdk::read::PlanLabelsQuery;
    use uuid::Uuid;
    let f = ReadFixture::new().await;
    let catalog = f.price_query.catalog.clone();
    let book = plan_support::book(&f.fixture, "labels").await;
    // ALPHA is only drafted: it is labelled, but does not sell.
    let (alpha, _) = plan_support::plan(&f.fixture, "alpha", book).await;
    let alpha_id = plan_support::id_of(&alpha["id"]);
    // BRAVO is published: it sells today.
    let (bravo, bravo_rev) = plan_support::plan(&f.fixture, "bravo", book).await;
    let bravo_id = plan_support::id_of(&bravo["id"]);
    plan_support::publish(&f.fixture, bravo_id, bravo_rev).await;
    // A plan the catalog does not hold.
    let stranger = Uuid::new_v4();
    let labels_of = |plan_ids: Vec<Uuid>| PlanLabelsQuery {
        catalog: catalog.clone(),
        plan_ids,
    };

    let labels = f
        .provider
        .plan_labels(&f.ctx, labels_of(vec![alpha_id, bravo_id, stranger]))
        .await
        .unwrap();
    let mut got: Vec<(Uuid, &str, &str, bool)> = labels
        .items
        .iter()
        .map(|l| (l.plan_id, l.code.as_str(), l.name.as_str(), l.selling))
        .collect();
    got.sort_unstable();
    let mut want = vec![
        (alpha_id, "ALPHA", "Plan alpha", false),
        (bravo_id, "BRAVO", "Plan bravo", true),
    ];
    want.sort_unstable();
    assert_eq!(got, want, "the unknown plan is absent");

    // No ids name no plans.
    assert!(
        f.provider
            .plan_labels(&f.ctx, labels_of(Vec::new()))
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // `plan:read` is the grant; `price:read` alone and no grant are refused.
    let plan_reader = plan_support::holding(&f.fixture, "plan:read");
    let price_reader = plan_support::holding(&f.fixture, "price:read");
    assert_eq!(
        f.provider
            .plan_labels(&plan_reader, labels_of(vec![alpha_id, bravo_id]))
            .await
            .unwrap()
            .items
            .len(),
        2
    );
    for refused in [&price_reader, &f.denied_ctx] {
        assert_eq!(
            f.provider
                .plan_labels(refused, labels_of(vec![alpha_id]))
                .await
                .unwrap_err()
                .status_code(),
            403
        );
    }
    // A caller with no authenticated subject is refused before anything else.
    assert_eq!(
        f.provider
            .plan_labels(
                &toolkit_security::SecurityContext::anonymous(),
                labels_of(vec![alpha_id])
            )
            .await
            .unwrap_err()
            .status_code(),
        401
    );
}

/// The caller names the catalog, never the authority to read it: another tenant's catalog is
/// refused, and another tenant's plan named under the caller's own catalog is absent.
#[tokio::test]
async fn plan_labels_never_read_another_tenants_plans() {
    use bss_pricing_sdk::read::PlanLabelsQuery;
    use uuid::Uuid;
    let f = ReadFixture::new().await;
    let book = plan_support::book(&f.fixture, "tenants").await;
    let (own, _) = plan_support::plan(&f.fixture, "own", book).await;
    let own_id = plan_support::id_of(&own["id"]);
    let (moved, _) = plan_support::plan(&f.fixture, "moved", book).await;
    let moved_id = plan_support::id_of(&moved["id"]);
    // The same database holds a plan of another tenant: only the tenant filter keeps it out.
    plan_support::raw(
        &f.fixture,
        &format!(
            "UPDATE pricing_plan SET tenant_id = X'{}' WHERE id = X'{}'",
            Uuid::new_v4().simple(),
            moved_id.simple()
        ),
    )
    .await;
    let labels = f
        .provider
        .plan_labels(
            &f.ctx,
            PlanLabelsQuery {
                catalog: f.price_query.catalog.clone(),
                plan_ids: vec![own_id, moved_id],
            },
        )
        .await
        .unwrap();
    let ids: Vec<Uuid> = labels.items.iter().map(|l| l.plan_id).collect();
    assert_eq!(ids, vec![own_id], "another tenant's plan is absent");

    let mut foreign = f.price_query.catalog.clone();
    foreign.tenant_id = Uuid::new_v4();
    assert_eq!(
        f.provider
            .plan_labels(
                &f.ctx,
                PlanLabelsQuery {
                    catalog: foreign,
                    plan_ids: vec![own_id],
                },
            )
            .await
            .unwrap_err()
            .status_code(),
        403
    );
}

/// A scheduled revision sells from its day on, before the switch to published is written; one
/// whose day is still ahead does not (D-484).
#[tokio::test]
async fn plan_labels_judge_a_scheduled_plan_by_its_day() {
    use bss_pricing_sdk::read::PlanLabelsQuery;
    use uuid::Uuid;
    let f = ReadFixture::new().await;
    let book = plan_support::book(&f.fixture, "scheduled").await;
    let today = time::OffsetDateTime::now_utc().date();
    let mut want = Vec::new();
    let mut ids = Vec::new();
    for (code, from, sells) in [
        ("due", today - time::Duration::days(1), true),
        ("ahead", today + time::Duration::days(30), false),
    ] {
        let (plan, revision) = plan_support::plan(&f.fixture, code, book).await;
        let id = plan_support::id_of(&plan["id"]);
        plan_support::raw(
            &f.fixture,
            &format!(
                "UPDATE pricing_plan SET scheduled_revision_id = X'{}', \
                 scheduled_from = '{from}' WHERE id = X'{}'",
                revision.simple(),
                id.simple()
            ),
        )
        .await;
        want.push((id, sells));
        ids.push(id);
    }
    let labels = f
        .provider
        .plan_labels(
            &f.ctx,
            PlanLabelsQuery {
                catalog: f.price_query.catalog.clone(),
                plan_ids: ids,
            },
        )
        .await
        .unwrap();
    let mut got: Vec<(Uuid, bool)> = labels
        .items
        .iter()
        .map(|l| (l.plan_id, l.selling))
        .collect();
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want);
}

/// The bound counts distinct plans and is judged before authorization: an oversized call is the
/// caller's mistake even without a grant, and names the refused field; repeats of one id count
/// once; the bound itself reaches the database.
#[tokio::test]
async fn plan_labels_bound_the_distinct_ids_before_authorization() {
    use bss_pricing_sdk::read::{PLAN_LABELS_MAX, PlanLabelsQuery};
    use uuid::Uuid;
    let f = ReadFixture::new().await;
    let book = plan_support::book(&f.fixture, "bound").await;
    let (held, _) = plan_support::plan(&f.fixture, "held", book).await;
    let held_id = plan_support::id_of(&held["id"]);
    let labels_of = |plan_ids: Vec<Uuid>| PlanLabelsQuery {
        catalog: f.price_query.catalog.clone(),
        plan_ids,
    };

    let over: Vec<Uuid> = (0..=PLAN_LABELS_MAX).map(|_| Uuid::new_v4()).collect();
    let refused = f
        .provider
        .plan_labels(&f.denied_ctx, labels_of(over))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 400);
    let violation =
        toolkit_canonical_errors::Problem::from(refused).context["field_violations"][0].clone();
    assert_eq!(violation["field"], "plan_ids", "{violation}");
    assert_eq!(violation["reason"], "PLAN_IDS_TOO_MANY", "{violation}");

    // Repeats of one plan are one plan.
    let repeated = f
        .provider
        .plan_labels(&f.ctx, labels_of(vec![held_id; PLAN_LABELS_MAX + 1]))
        .await
        .unwrap();
    assert_eq!(repeated.items.len(), 1);

    // At the bound, distinct ids reach the one statement and the held plan is answered.
    let mut at_bound: Vec<Uuid> = (1..PLAN_LABELS_MAX).map(|_| Uuid::new_v4()).collect();
    at_bound.push(held_id);
    assert_eq!(at_bound.len(), PLAN_LABELS_MAX);
    let answered = f
        .provider
        .plan_labels(&f.ctx, labels_of(at_bound))
        .await
        .unwrap();
    let ids: Vec<Uuid> = answered.items.iter().map(|l| l.plan_id).collect();
    assert_eq!(ids, vec![held_id]);
}

use service_grant_support::{Asked, ServiceGrant};

/// The fixture's reads under `grant`.
fn reads_under(
    f: &ReadFixture,
    grant: &std::sync::Arc<ServiceGrant>,
) -> bss_pricing::api::pricing_read::PricingReadProvider {
    bss_pricing::api::pricing_read::PricingReadProvider::new(
        f.fixture.state.clone(),
        std::sync::Arc::new(authz_resolver_sdk::PolicyEnforcer::new(grant.clone())),
    )
}

/// A principal of `home` with `subject_type`.
fn principal(subject_type: &str, home: uuid::Uuid) -> toolkit_security::SecurityContext {
    toolkit_security::SecurityContext::builder()
        .subject_id(uuid::Uuid::new_v4())
        .subject_tenant_id(home)
        .subject_type(subject_type)
        .build()
        .unwrap()
}

/// `label × action` asked under `RootOnly`, with `context` as the decision's context tenant, the
/// catalog as the owner and `id` as the resource, when the read names one.
fn asked(
    label: &str,
    action: &str,
    context: Option<uuid::Uuid>,
    catalog: uuid::Uuid,
    id: Option<uuid::Uuid>,
) -> Asked {
    (
        format!("gts.cf.bss.pricing.{label}.v1~"),
        action.to_owned(),
        context,
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
        Some(catalog),
        id,
    )
}

/// The decision of the service read path: `label × service_read` in `catalog`.
fn service_read(label: &str, catalog: uuid::Uuid, id: Option<uuid::Uuid>) -> Asked {
    asked(label, "service_read", Some(catalog), catalog, id)
}

/// The `read` gate at the caller's own tenant (D-523): no context tenant.
fn own_read(label: &str, catalog: uuid::Uuid, id: Option<uuid::Uuid>) -> Asked {
    asked(label, "read", None, catalog, id)
}

const SERVICE_GRANTS: &[&str] = &["price:service_read", "plan:service_read"];

/// The five reads of the read contract, as one caller makes them.
#[derive(Debug, PartialEq)]
struct Answers {
    price: Result<bss_pricing_sdk::read::ImmutablePrice, u16>,
    resolve: Result<bss_pricing_sdk::read::ResolvedBindings, u16>,
    current: Result<bss_pricing_sdk::read::RevisionRef, u16>,
    plans: Result<bss_pricing_sdk::read::PublishedPlanPage, u16>,
    labels: Result<bss_pricing_sdk::read::PlanLabels, u16>,
}

/// The fixture's plan, which `resolve` binds and the lists name.
async fn plan_of(f: &ReadFixture) -> uuid::Uuid {
    f.provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap()
        .plan_id
}

/// `who` makes every read of the read contract in the fixture's catalog, in the order of
/// [`every_decision`]: `price`, `resolve`, `current_revision`, `published_plans`, `plan_labels`.
/// A refusal is its status, and its resource type is checked: `price` for the price read, `plan`
/// for every other.
async fn read_all(
    reads: &bss_pricing::api::pricing_read::PricingReadProvider,
    who: &toolkit_security::SecurityContext,
    f: &ReadFixture,
    plan_id: uuid::Uuid,
) -> Answers {
    read_all_in(reads, who, f, plan_id, f.price_query.catalog.tenant_id).await
}

/// [`read_all`] with every query naming `catalog_tenant` as its catalog.
async fn read_all_in(
    reads: &bss_pricing::api::pricing_read::PricingReadProvider,
    who: &toolkit_security::SecurityContext,
    f: &ReadFixture,
    plan_id: uuid::Uuid,
    catalog_tenant: uuid::Uuid,
) -> Answers {
    use bss_pricing_sdk::read::{PlanLabelsQuery, PlanQuery, PublishedPlansQuery};
    fn status<T>(
        answer: Result<T, toolkit_canonical_errors::CanonicalError>,
        label: &str,
    ) -> Result<T, u16> {
        answer.map_err(|e| {
            if e.status_code() == 403 {
                let expected = format!("gts.cf.bss.pricing.{label}.v1~");
                assert_eq!(e.resource_type(), Some(expected.as_str()), "{e:?}");
            }
            e.status_code()
        })
    }
    let mut catalog = f.price_query.catalog.clone();
    catalog.tenant_id = catalog_tenant;
    let mut price = f.price_query.clone();
    price.catalog = catalog.clone();
    let mut resolve = f.resolve_query.clone();
    resolve.catalog = catalog.clone();
    Answers {
        price: status(reads.price(who, price).await, "price"),
        resolve: status(reads.resolve(who, resolve).await, "plan"),
        current: status(
            reads
                .current_revision(
                    who,
                    PlanQuery {
                        catalog: catalog.clone(),
                        plan_id,
                    },
                )
                .await,
            "plan",
        ),
        plans: status(
            reads
                .published_plans(
                    who,
                    PublishedPlansQuery {
                        catalog: catalog.clone(),
                        limit: None,
                        cursor: None,
                    },
                )
                .await,
            "plan",
        ),
        labels: status(
            reads
                .plan_labels(
                    who,
                    PlanLabelsQuery {
                        catalog,
                        plan_ids: vec![plan_id],
                    },
                )
                .await,
            "plan",
        ),
    }
}

/// The one decision each read of [`read_all`] asks, in order, built by `decided` from the label
/// and the resource id the read names: the price's, the revision's, the plan's, none for a list.
fn every_decision(
    f: &ReadFixture,
    plan_id: uuid::Uuid,
    decided: impl Fn(&str, Option<uuid::Uuid>) -> Asked,
) -> Vec<Asked> {
    vec![
        decided("price", Some(f.price_query.price_id)),
        decided("plan", Some(f.resolve_query.revision_id)),
        decided("plan", Some(plan_id)),
        decided("plan", None),
        decided("plan", None),
    ]
}

/// Every refusal of [`read_all`] with `status`.
fn refused(status: u16) -> Answers {
    Answers {
        price: Err(status),
        resolve: Err(status),
        current: Err(status),
        plans: Err(status),
        labels: Err(status),
    }
}

/// D-567: a platform service principal homed in another tenant (the platform root) makes every
/// read of the read contract in the seller's catalog, each on one `service_read` decision in the
/// seller's tenant with its owner and resource id, for both spellings of the service subject
/// type. It gets the answers the seller's own reader gets, and resolve reads the fixture's one
/// SKU's version exactly once, as pricing's system actor in the seller's tenant (D-424): the
/// principal needs no Products grant.
#[tokio::test]
async fn a_service_principal_of_another_tenant_reads_on_one_service_read_decision_each() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let plan_id = plan_of(&f).await;
    let own = read_all(&f.provider, &f.ctx, &f, plan_id).await;
    assert!(
        own.price.is_ok() && own.resolve.is_ok() && own.current.is_ok(),
        "{own:?}"
    );
    assert!(
        own.plans
            .as_ref()
            .is_ok_and(|p| p.items.iter().any(|p| p.plan_id == plan_id))
    );
    assert!(own.labels.as_ref().is_ok_and(|l| l.items.len() == 1));
    for subject_type in bss_pricing::authz::SERVICE_SUBJECT_TYPES {
        let grant = ServiceGrant::only(seller, SERVICE_GRANTS);
        let reads = reads_under(&f, &grant);
        let root = principal(subject_type, uuid::Uuid::new_v4());

        let before = f.catalog.version_readers.lock().unwrap().len();
        assert_eq!(
            read_all(&reads, &root, &f, plan_id).await,
            own,
            "{subject_type}"
        );
        assert_eq!(
            grant.asked(),
            every_decision(&f, plan_id, |label, id| service_read(label, seller, id)),
            "{subject_type}"
        );
        assert_eq!(
            f.catalog.version_readers.lock().unwrap()[before..].to_vec(),
            vec![(
                bss_products_sdk::PRICING_SYSTEM_ACTOR,
                Some(bss_products_sdk::PRICING_SYSTEM_SUBJECT_TYPE.to_owned()),
                seller,
            )],
            "{subject_type}: one read for the fixture's one SKU, as pricing's system actor"
        );
    }
}

/// D-567, as D-555 found: the decision point materializes a `RootOnly` scope at the tenant of
/// the matching assignment. A role assigned at the platform root answers `In([root])`, which
/// does not hold the seller, so every read is refused 403 after its one decision.
#[tokio::test]
async fn a_service_read_scope_without_the_catalog_tenant_is_refused() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let plan_id = plan_of(&f).await;
    let root = uuid::Uuid::new_v4();
    let grant = ServiceGrant::only(root, SERVICE_GRANTS);
    let reads = reads_under(&f, &grant);
    let principal = principal(bss_pricing::authz::SERVICE_SUBJECT_TYPES[0], root);

    assert_eq!(
        read_all(&reads, &principal, &f, plan_id).await,
        refused(403)
    );
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| service_read(label, seller, id))
    );
}

/// D-567: `service_read` is a permission of its own. A service principal of another tenant whose
/// role at the seller names only `price:read` and `plan:read` is refused 403: the path asks
/// `service_read`, which the role does not name. Each refused read is its own price or plan 403.
#[tokio::test]
async fn a_role_that_names_only_read_does_not_reach_the_service_read() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let plan_id = plan_of(&f).await;
    let grant = ServiceGrant::only(seller, &["price:read", "plan:read"]);
    let reads = reads_under(&f, &grant);
    let principal = principal(
        bss_pricing::authz::SERVICE_SUBJECT_TYPES[1],
        uuid::Uuid::new_v4(),
    );

    assert_eq!(
        read_all(&reads, &principal, &f, plan_id).await,
        refused(403)
    );
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| service_read(label, seller, id))
    );
}

/// D-567, unchanged callers. A service subject of the catalog's own tenant asks `read` there (a
/// role that names only `service_read` does not reach it), and so does a user of another tenant,
/// which the `read` gate at its own tenant refuses. A service subject naming a nil catalog tenant
/// never takes the path, on any of the five reads: the `read` gate, which refuses it.
#[tokio::test]
async fn other_callers_keep_the_read_gate() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let plan_id = plan_of(&f).await;
    let own = read_all(&f.provider, &f.ctx, &f, plan_id).await;

    // A service subject of the seller's own tenant whose role names `read`: read there.
    let grant = ServiceGrant::only(seller, &["price:read", "plan:read"]);
    let reads = reads_under(&f, &grant);
    let own_service = principal(bss_pricing::authz::SERVICE_SUBJECT_TYPES[0], seller);
    assert_eq!(read_all(&reads, &own_service, &f, plan_id).await, own);
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| own_read(label, seller, id))
    );

    // The same subject whose role names only `service_read`: refused, still asked `read`.
    let grant = ServiceGrant::only(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &grant);
    assert_eq!(
        read_all(&reads, &own_service, &f, plan_id).await,
        refused(403)
    );
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| own_read(label, seller, id))
    );

    // A user of another tenant: the `read` gate at its own tenant, which refuses it.
    let grant = ServiceGrant::only(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &grant);
    let stranger = principal("user", uuid::Uuid::new_v4());
    assert_eq!(read_all(&reads, &stranger, &f, plan_id).await, refused(403));
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| own_read(label, seller, id))
    );

    // A root principal naming a nil catalog tenant: the `read` gate, which refuses it.
    let grant = ServiceGrant::only(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &grant);
    let root = principal(
        bss_pricing::authz::SERVICE_SUBJECT_TYPES[0],
        uuid::Uuid::new_v4(),
    );
    assert_eq!(
        read_all_in(&reads, &root, &f, plan_id, uuid::Uuid::nil()).await,
        refused(403)
    );
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| own_read(
            label,
            uuid::Uuid::nil(),
            id
        ))
    );
}

/// D-567: a decision point that cannot be reached is 503 on the service read path, for every
/// read, as it is on the `read` gate (D-497): never a 403, never an answer. Each read still asked
/// its `service_read` in the seller's tenant, so the 503 is the service path's.
#[tokio::test]
async fn an_unreachable_pdp_on_the_service_path_is_503() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let plan_id = plan_of(&f).await;
    let grant = ServiceGrant::unreachable(seller);
    let reads = reads_under(&f, &grant);
    let root = principal(
        bss_pricing::authz::SERVICE_SUBJECT_TYPES[0],
        uuid::Uuid::new_v4(),
    );
    assert_eq!(read_all(&reads, &root, &f, plan_id).await, refused(503));
    assert_eq!(
        grant.asked(),
        every_decision(&f, plan_id, |label, id| service_read(label, seller, id))
    );
}
