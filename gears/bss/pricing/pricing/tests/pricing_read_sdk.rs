#![allow(clippy::expect_used, clippy::unwrap_used)]
mod plan_support;
mod seam_support;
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
    plan_support::publish(&f.fixture, bravo_id, bravo_rev).await;
    // BRAVO's next revision is drafted on a USD book: it is BRAVO's current revision, but the
    // list names the currency of the revision in effect, the EUR one it sells (D-542).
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
            serde_json::json!({"book_id": dollars}),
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

/// One decision the service read policy was asked: the label (`price`, `plan`), the action, the
/// decision's context tenant, its tenant mode, the `owner_tenant_id` the request names and the
/// resource id.
type Asked = (
    String,
    String,
    Option<uuid::Uuid>,
    Option<authz_resolver_sdk::models::TenantMode>,
    Option<uuid::Uuid>,
    Option<uuid::Uuid>,
);

/// D-567: the decision point as the service read path meets it, recording every decision. A
/// platform service subject holds only the `label:action` grants it is given, assigned at
/// `assigned_at`; any other subject holds every grant at its own tenant. The scope is `In([t])`
/// at the tenant of the matching assignment, as the platform's decision point materializes a
/// `RootOnly` scope (D-555): `assigned_at` for a service subject, its own tenant for any other.
struct ServicePolicy {
    assigned_at: uuid::Uuid,
    grants: Vec<&'static str>,
    seen: std::sync::Mutex<Vec<Asked>>,
}
impl ServicePolicy {
    fn assigned_at(tenant: uuid::Uuid, grants: &[&'static str]) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            assigned_at: tenant,
            grants: grants.to_vec(),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }
    fn seen(&self) -> Vec<Asked> {
        self.seen.lock().unwrap().clone()
    }
}
#[async_trait::async_trait]
impl authz_resolver_sdk::AuthZResolverApi for ServicePolicy {
    async fn evaluate(
        &self,
        _: toolkit_security::PlatformSecurityContext,
        request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, toolkit_canonical_errors::CanonicalError>
    {
        use authz_resolver_sdk::{
            Constraint, EvaluationResponse, EvaluationResponseContext, InPredicate, Predicate,
        };
        use toolkit_security::pep_properties::OWNER_TENANT_ID;
        let uuid_of = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .and_then(|s| s.parse::<uuid::Uuid>().ok())
        };
        let label = request
            .resource
            .resource_type
            .trim_start_matches("gts.cf.bss.pricing.")
            .trim_end_matches(".v1~")
            .to_owned();
        let tc = request.context.tenant_context.clone();
        self.seen.lock().unwrap().push((
            label.clone(),
            request.action.name.clone(),
            tc.as_ref().and_then(|tc| tc.root_id),
            tc.map(|tc| tc.mode),
            uuid_of(request.resource.properties.get(OWNER_TENANT_ID)),
            request.resource.id,
        ));
        let service = request
            .subject
            .subject_type
            .as_deref()
            .is_some_and(|t| bss_pricing::authz::SERVICE_SUBJECT_TYPES.contains(&t));
        let grant = format!("{label}:{}", request.action.name);
        let (decision, anchor) = if service {
            (self.grants.contains(&grant.as_str()), self.assigned_at)
        } else {
            let home = uuid_of(request.subject.properties.get("tenant_id"));
            (true, home.unwrap_or_default())
        };
        Ok(EvaluationResponse {
            decision,
            context: EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        OWNER_TENANT_ID,
                        vec![anchor],
                    ))],
                }],
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, toolkit_canonical_errors::CanonicalError>
    {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// The fixture's reads under `policy`.
fn reads_under(
    f: &ReadFixture,
    policy: &std::sync::Arc<ServicePolicy>,
) -> bss_pricing::api::pricing_read::PricingReadProvider {
    bss_pricing::api::pricing_read::PricingReadProvider::new(
        f.fixture.state.clone(),
        std::sync::Arc::new(authz_resolver_sdk::PolicyEnforcer::new(policy.clone())),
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

/// The decision of the service read path: `label × service_read` in `catalog`, `RootOnly`, with
/// the catalog as the owner and `id` as the resource.
fn service_read(label: &str, catalog: uuid::Uuid, id: uuid::Uuid) -> Asked {
    (
        label.to_owned(),
        "service_read".to_owned(),
        Some(catalog),
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
        Some(catalog),
        Some(id),
    )
}

/// The `read` gate at the caller's own tenant (D-523): no context tenant, `RootOnly`, the catalog
/// named as the owner and `id` as the resource.
fn own_read(label: &str, catalog: uuid::Uuid, id: uuid::Uuid) -> Asked {
    (
        label.to_owned(),
        "read".to_owned(),
        None,
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
        Some(catalog),
        Some(id),
    )
}

const SERVICE_GRANTS: &[&str] = &["price:service_read", "plan:service_read"];

/// D-567: a platform service principal homed in another tenant (the platform root) reads a price
/// and resolves a revision of the seller's catalog, each on one `service_read` decision in the
/// seller's tenant, for both spellings of the service subject type. It gets the answers the
/// seller's own reader gets, and resolve still reads the SKU versions as pricing's system actor in
/// the seller's tenant (D-424): the principal needs no Products grant.
#[tokio::test]
async fn a_service_principal_of_another_tenant_reads_and_resolves_on_service_read() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let own_price = f
        .provider
        .price(&f.ctx, f.price_query.clone())
        .await
        .unwrap();
    let own_bindings = f
        .provider
        .resolve(&f.ctx, f.resolve_query.clone())
        .await
        .unwrap();
    for subject_type in bss_pricing::authz::SERVICE_SUBJECT_TYPES {
        let policy = ServicePolicy::assigned_at(seller, SERVICE_GRANTS);
        let reads = reads_under(&f, &policy);
        let root = principal(subject_type, uuid::Uuid::new_v4());

        let price = reads.price(&root, f.price_query.clone()).await.unwrap();
        assert_eq!(price, own_price, "{subject_type}");
        assert_eq!(
            policy.seen(),
            vec![service_read("price", seller, f.price_query.price_id)],
            "{subject_type}"
        );

        let before = f.catalog.version_readers.lock().unwrap().len();
        let bindings = reads.resolve(&root, f.resolve_query.clone()).await.unwrap();
        assert_eq!(bindings, own_bindings, "{subject_type}");
        assert_eq!(
            policy.seen(),
            vec![
                service_read("price", seller, f.price_query.price_id),
                service_read("plan", seller, f.resolve_query.revision_id),
            ],
            "{subject_type}"
        );
        let version_readers = f.catalog.version_readers.lock().unwrap()[before..].to_vec();
        assert!(!version_readers.is_empty(), "{subject_type}");
        assert!(
            version_readers.iter().all(|(id, kind, tenant)| {
                *id == bss_products_sdk::PRICING_SYSTEM_ACTOR
                    && kind.as_deref() == Some(bss_products_sdk::PRICING_SYSTEM_SUBJECT_TYPE)
                    && *tenant == seller
            }),
            "{subject_type}: {version_readers:?}"
        );
    }
}

/// D-567, as D-555 found: the decision point materializes a `RootOnly` scope at the tenant of
/// the matching assignment. A role assigned at the platform root answers `In([root])`, which
/// does not hold the seller, so both reads are refused 403 after their one decision.
#[tokio::test]
async fn a_service_read_scope_without_the_catalog_tenant_is_refused() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let root = uuid::Uuid::new_v4();
    let policy = ServicePolicy::assigned_at(root, SERVICE_GRANTS);
    let reads = reads_under(&f, &policy);
    let principal = principal(bss_pricing::authz::SERVICE_SUBJECT_TYPES[0], root);

    let refused = reads
        .price(&principal, f.price_query.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    let refused = reads
        .resolve(&principal, f.resolve_query.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        policy.seen(),
        vec![
            service_read("price", seller, f.price_query.price_id),
            service_read("plan", seller, f.resolve_query.revision_id),
        ]
    );
}

/// D-567: `service_read` is a permission of its own. A service principal of another tenant whose
/// role at the seller names only `price:read` and `plan:read` is refused 403: the path asks
/// `service_read`, which the role does not name. Each refused read is its own price or plan 403.
#[tokio::test]
async fn a_role_that_names_only_read_does_not_reach_the_service_read() {
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let policy = ServicePolicy::assigned_at(seller, &["price:read", "plan:read"]);
    let reads = reads_under(&f, &policy);
    let principal = principal(
        bss_pricing::authz::SERVICE_SUBJECT_TYPES[1],
        uuid::Uuid::new_v4(),
    );

    let refused = reads
        .price(&principal, f.price_query.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        refused.resource_type(),
        Some("gts.cf.bss.pricing.price.v1~"),
        "{refused:?}"
    );
    let refused = reads
        .resolve(&principal, f.resolve_query.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        refused.resource_type(),
        Some("gts.cf.bss.pricing.plan.v1~"),
        "{refused:?}"
    );
    assert_eq!(
        policy.seen(),
        vec![
            service_read("price", seller, f.price_query.price_id),
            service_read("plan", seller, f.resolve_query.revision_id),
        ]
    );
}

/// D-567, unchanged callers. A service subject of the catalog's own tenant asks `read` there (a
/// role that names only `service_read` does not reach it), and so does a user of another tenant,
/// which the `read` gate refuses. A service subject naming a nil catalog tenant never takes the
/// path. The root principal's `current_revision` keeps `plan:read` at its own tenant, which
/// refuses it: only `price` and `resolve` take the service read path.
#[tokio::test]
async fn other_callers_and_other_reads_keep_the_read_gate() {
    use bss_pricing_sdk::read::PlanQuery;
    let f = ReadFixture::new().await;
    let seller = f.ctx.subject_tenant_id();
    let price_id = f.price_query.price_id;
    let revision_id = f.resolve_query.revision_id;

    // A service subject of the seller's own tenant whose role names `read`: read there.
    let policy = ServicePolicy::assigned_at(seller, &["price:read", "plan:read"]);
    let reads = reads_under(&f, &policy);
    let own = principal(bss_pricing::authz::SERVICE_SUBJECT_TYPES[0], seller);
    reads.price(&own, f.price_query.clone()).await.unwrap();
    reads.resolve(&own, f.resolve_query.clone()).await.unwrap();
    assert_eq!(
        policy.seen(),
        vec![
            own_read("price", seller, price_id),
            own_read("plan", seller, revision_id),
        ]
    );

    // The same subject whose role names only `service_read`: refused, still asked `read`.
    let policy = ServicePolicy::assigned_at(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &policy);
    for refused in [
        reads.price(&own, f.price_query.clone()).await.unwrap_err(),
        reads
            .resolve(&own, f.resolve_query.clone())
            .await
            .unwrap_err(),
    ] {
        assert_eq!(refused.status_code(), 403, "{refused:?}");
    }
    assert_eq!(
        policy.seen(),
        vec![
            own_read("price", seller, price_id),
            own_read("plan", seller, revision_id),
        ]
    );

    // A user of another tenant: the `read` gate at its own tenant, which refuses it.
    let policy = ServicePolicy::assigned_at(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &policy);
    let stranger = principal("user", uuid::Uuid::new_v4());
    for refused in [
        reads
            .price(&stranger, f.price_query.clone())
            .await
            .unwrap_err(),
        reads
            .resolve(&stranger, f.resolve_query.clone())
            .await
            .unwrap_err(),
    ] {
        assert_eq!(refused.status_code(), 403, "{refused:?}");
    }
    assert_eq!(
        policy.seen(),
        vec![
            own_read("price", seller, price_id),
            own_read("plan", seller, revision_id),
        ]
    );

    // A root principal naming a nil catalog tenant: the `read` gate, which refuses it.
    let policy = ServicePolicy::assigned_at(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &policy);
    let root = principal(
        bss_pricing::authz::SERVICE_SUBJECT_TYPES[0],
        uuid::Uuid::new_v4(),
    );
    let mut nil = f.price_query.clone();
    nil.catalog.tenant_id = uuid::Uuid::nil();
    let refused = reads.price(&root, nil).await.unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(policy.seen()[0].1, "read");

    // The root principal's `current_revision`: `plan:read` at its own tenant, refused.
    let policy = ServicePolicy::assigned_at(seller, SERVICE_GRANTS);
    let reads = reads_under(&f, &policy);
    let refused = reads
        .current_revision(
            &root,
            PlanQuery {
                catalog: f.price_query.catalog.clone(),
                plan_id: f
                    .provider
                    .resolve(&f.ctx, f.resolve_query.clone())
                    .await
                    .unwrap()
                    .plan_id,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(policy.seen().len(), 1);
    assert_eq!(policy.seen()[0].0, "plan");
    assert_eq!(policy.seen()[0].1, "read");
    assert_eq!(policy.seen()[0].2, None, "no context tenant: its own");
}
