//! Frozen acceptance F07 and fresh fulfilment through the production SDK providers.
#![allow(clippy::expect_used, clippy::unwrap_used)]
mod acceptance_support;
mod plan_support;
mod seam_support;
use acceptance_support::AcceptanceFixture;
use bss_pricing::domain::commercial_terms::{validate_activation_window, validate_hold_time};
use bss_pricing_sdk::{
    acceptance::{
        AcceptanceReceipt, CommandMeta, HeldBindings, PricingAcceptanceV1, SellabilityV1,
    },
    read::{CatalogRef, PriceModel, PricingReadV1, ResolveQuery},
};
use std::sync::atomic::Ordering;
use time::OffsetDateTime;
use uuid::Uuid;

#[test]
fn a_backdated_activation_cannot_extend_acceptance() {
    let deadline = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    assert!(validate_hold_time(deadline - time::Duration::nanoseconds(1), deadline).is_ok());
    assert_eq!(
        validate_hold_time(deadline, deadline).unwrap_err().code,
        "HOLD_EXPIRED"
    );
}

#[test]
fn workflow_delay_within_the_accepted_window_is_valid() {
    let start = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let deadline = start + time::Duration::hours(24);
    assert!(validate_activation_window(start, start, deadline).is_ok());
    assert!(
        validate_activation_window(start, start + time::Duration::minutes(3), deadline).is_ok()
    );
    assert!(
        validate_activation_window(start, start - time::Duration::nanoseconds(1), deadline)
            .is_err()
    );
    assert!(validate_activation_window(start, deadline, deadline).is_err());
}
fn meta(key: &str) -> CommandMeta {
    CommandMeta {
        idempotency_key: key.into(),
    }
}
async fn accept(f: &AcceptanceFixture) -> AcceptanceReceipt {
    f.sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap()
}
async fn hold(f: &AcceptanceFixture, a: &AcceptanceReceipt, key: &str) -> HeldBindings {
    f.acceptance
        .hold(&f.ctx, AcceptanceFixture::fulfilment_query(a), meta(key))
        .await
        .unwrap()
}
fn reason(e: &toolkit_canonical_errors::CanonicalError, expected: &str) {
    assert_eq!(
        bss_pricing::infra::commercial_terms::errors::commercial_reason(e).as_deref(),
        Some(expected),
        "{e:?}"
    );
}
#[tokio::test]
async fn submit_at_ten_first_hold_at_ten_three_and_exact_replay() {
    let f = fixture().await;
    assert_eq!(f.query.start_at.hour(), 10);
    let a = accept(&f).await;
    f.clock.advance(time::Duration::minutes(3));
    let mut q = AcceptanceFixture::fulfilment_query(&a);
    q.activation_at += time::Duration::minutes(3);
    let eligibility = f
        .sellability
        .check_fulfilment(&f.ctx, q.clone())
        .await
        .unwrap();
    assert_eq!(eligibility.checked_at, q.activation_at);
    assert_eq!(eligibility.valid_before, a.hold_until);
    let first = f
        .acceptance
        .hold(&f.ctx, q.clone(), meta("hold"))
        .await
        .unwrap();
    assert_eq!(first.activation_at, q.activation_at);
    assert_eq!(first.bindings, a.bindings);
    assert_eq!(
        f.acceptance.hold(&f.ctx, q, meta("hold")).await.unwrap(),
        first
    );
}
#[tokio::test]
async fn f07_successor_and_deprecation_keep_exact_original_bindings() {
    let f = fixture().await;
    let a = accept(&f).await;
    let b = &a.bindings[0];
    assert_eq!(b.sku_version, 3);
    assert_eq!(
        b.price.model,
        PriceModel::PerUnit {
            unit_amount: 10.into()
        }
    );
    let mut content = f.catalog.content(b.sku_id);
    content.name = "SKU v4".into();
    content.gl_code = Some("new-gl".into());
    content.invoice_line_template = Some("v4 {sku}".into());
    content.tax_category = Some("standard".into());
    content.billing_timing = Some(bss_products_sdk::models::BillingTiming::Arrears);
    f.catalog.version(b.sku_id, 4, "2026-10-02", content);
    f.execute("UPDATE pricing_price SET effective_to='2026-10-02',version=version+1")
        .await;
    let successor = seam_support::put(
        &f.fixture,
        b.price_book_entry_id,
        seam_support::Row {
            price: serde_json::json!({"rate":"12"}),
            from: "2026-10-02",
            version_no: 2,
            ..seam_support::Row::default()
        },
    )
    .await;
    f.catalog
        .skus
        .lock()
        .unwrap()
        .get_mut(&b.sku_id)
        .unwrap()
        .lifecycle = bss_products_sdk::models::Lifecycle::Deprecated;
    // The successor boundary is inside the acceptance's original 24-hour window.
    *f.clock.0.lock() = seam_support::date("2026-10-02").midnight().assume_utc();
    assert!(*f.clock.0.lock() < a.hold_until);
    let next = f
        .read
        .resolve(
            &f.ctx,
            ResolveQuery {
                catalog: CatalogRef {
                    tenant_id: f.ctx.subject_tenant_id(),
                },
                revision_id: a.query.plan_revision_id,
                date: seam_support::date("2026-10-02"),
                item_id: None,
                pins: vec![],
            },
        )
        .await
        .unwrap();
    assert_eq!(
        next.cells[0].binding.as_ref().unwrap().price.price_id,
        successor
    );
    assert_eq!(
        next.cells[0].binding.as_ref().unwrap().price.model,
        PriceModel::PerUnit {
            unit_amount: 12.into()
        }
    );
    let first = hold(&f, &a, "f07").await;
    assert_eq!(first.bindings, a.bindings);
    assert_eq!(first.bindings[0].price_book_entry_id, b.price_book_entry_id);
    assert_eq!(first.bindings[0].usage_rating_policy, b.usage_rating_policy);
    assert_eq!(first.bindings[0].invoice, b.invoice);
}

async fn fixture() -> AcceptanceFixture {
    later(AcceptanceFixture::new().await)
}
/// The sale starts at ten; the clock follows.
fn later(mut f: AcceptanceFixture) -> AcceptanceFixture {
    f.query.start_at += time::Duration::hours(10);
    f.clock.advance(time::Duration::hours(10));
    f
}

/// Issue, persist, change the currency table: an issued receipt is stored as issued and its price
/// reads at the stored scale. `XTS` (no ISO scale) is configured at 2 when its price is written and
/// the receipt is issued, then a state over the same database configures it at 3. (The replay, the
/// fulfilment check and the hold under the changed table are `a_receipt_keeps_its_snapshot` in
/// `numeric_boundaries`.) A stored price scale edited without its money digest, or with it but
/// without the terms digest, is a corrupt row at fulfilment: a 500, never a client refusal.
#[tokio::test]
async fn a_currency_table_change_leaves_an_issued_receipt_as_it_was() {
    use bss_pricing::{
        api::{
            pricing_acceptance::PricingAcceptanceProvider, pricing_read::PricingReadProvider,
            rest::authoring::AuthoringState, sellability::SellabilityProvider,
        },
        config::SellerHoldPolicy,
        domain::currency::CurrencyScales,
        infra::{
            commercial_terms::{CommercialTermsService, wire},
            storage::repo::acceptance_repo,
        },
    };
    use bss_pricing_sdk::{digest::money_digest, read::PriceQuery};
    use std::sync::Arc;
    let catalog = Arc::new(plan_support::Catalog::default());
    let fixture = plan_support::Fixture::with_currency_scales(catalog.clone(), &[("XTS", 2)]).await;
    let f = later(AcceptanceFixture::in_currency(fixture, catalog, "XTS").await);
    let issued = accept(&f).await;
    let price = &issued.bindings[0].price;
    assert_eq!(
        (price.currency.code(), price.currency.scale()),
        ("XTS", 2),
        "the price is issued at the table's scale"
    );
    assert_eq!(
        price.model,
        PriceModel::PerUnit {
            unit_amount: 10.into()
        }
    );
    let tenant = f.ctx.subject_tenant_id();
    let scope = toolkit_db::secure::AccessScope::for_tenant(tenant);
    let stored = acceptance_repo::find(
        &f.fixture.db.conn().unwrap(),
        &scope,
        tenant,
        issued.acceptance_id,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        wire::decode_acceptance(&stored.receipt_json).unwrap(),
        issued,
        "the stored receipt is the issued one"
    );

    // The deployment's table changes; the database does not.
    let state = Arc::new(
        AuthoringState::new(f.fixture.db.clone(), f.fixture.state.hub.clone())
            .await
            .unwrap()
            .with_currency_scales(Arc::new(
                CurrencyScales::try_new([("XTS".to_owned(), 3)].into()).unwrap(),
            )),
    );
    assert_eq!(
        state
            .currency_scales()
            .resolve("XTS")
            .map(|spec| spec.scale()),
        Some(3),
        "the table now says 3"
    );
    let enforcer = Arc::new(plan_support::entry_support::enforcer_for(tenant));
    let service = Arc::new(CommercialTermsService::new(
        state.clone(),
        enforcer.clone(),
        f.clock.clone(),
        SellerHoldPolicy::default(),
    ));
    let sellability = SellabilityProvider::new(service.clone());
    let acceptance = PricingAcceptanceProvider::new(service);
    let read = PricingReadProvider::new(state, enforcer)
        .price(
            &f.ctx,
            PriceQuery {
                catalog: CatalogRef { tenant_id: tenant },
                price_id: price.price_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (read.currency, read.money_digest),
        (price.currency.clone(), price.money_digest),
        "the price reads at its stored scale"
    );
    let q = AcceptanceFixture::fulfilment_query(&issued);

    // A price scale edited in the stored receipt without its money digest is other money: the
    // receipt fails its own terms (`MONEY_DIGEST_MISMATCH`), so the row is corrupt.
    let edited = stored
        .receipt_json
        .replace("\"currency_scale\":\"2\"", "\"currency_scale\":\"3\"");
    assert_ne!(edited, stored.receipt_json, "the receipt stores the scale");
    store_receipt(&f, &edited).await;
    corrupt(
        &sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err(),
    );
    // With its money digest recomputed, the terms digest still names the issued content
    // (`ACCEPTANCE_MISMATCH` on the stored receipt): corrupt at the check and at the hold.
    let mut forged = wire::decode_acceptance(&edited).unwrap();
    forged.bindings[0].price.money_digest = money_digest(&forged.bindings[0].price);
    store_receipt(&f, &wire::encode_acceptance(&forged).unwrap()).await;
    corrupt(
        &sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err(),
    );
    corrupt(
        &acceptance
            .hold(&f.ctx, q, meta("another"))
            .await
            .unwrap_err(),
    );
}
/// A stored receipt that fails its own terms is a corrupt row: an internal error with no
/// commercial reason, the same answer as a receipt that does not decode.
fn corrupt(e: &toolkit_canonical_errors::CanonicalError) {
    assert_eq!(e.status_code(), 500, "a corrupt stored receipt is a 500");
    assert_eq!(
        e.diagnostic(),
        Some("invalid stored commercial receipt"),
        "the stored receipt is reported as corrupt"
    );
    assert_eq!(
        bss_pricing::infra::commercial_terms::errors::commercial_reason(e),
        None,
        "a corrupt stored receipt is no client refusal"
    );
}
/// Overwrite the one stored acceptance's receipt, as a tampered row would hold it.
async fn store_receipt(f: &AcceptanceFixture, receipt_json: &str) {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    let changed = Database::connect(&*f.fixture.dsn)
        .await
        .unwrap()
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "UPDATE pricing_acceptance SET receipt_json = ?",
            [receipt_json.into()],
        ))
        .await
        .unwrap();
    assert_eq!(changed.rows_affected(), 1, "one acceptance is stored");
}

#[tokio::test]
async fn expiry_after_successful_hold_replays_only_exact_commands_and_history() {
    let f = fixture().await;
    let a = accept(&f).await;
    let first = hold(&f, &a, "original").await;
    *f.clock.0.lock() = a.hold_until;
    assert_eq!(hold(&f, &a, "original").await, first);
    let q = AcceptanceFixture::fulfilment_query(&a);
    reason(
        &f.sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err(),
        "HoldExpired",
    );
    reason(
        &f.acceptance
            .hold(&f.ctx, q, meta("new-key"))
            .await
            .unwrap_err(),
        "HoldExpired",
    );
    assert_eq!(
        f.acceptance
            .acceptance(&f.ctx, receipt_query(&a))
            .await
            .unwrap(),
        a
    );
    assert_eq!(accept(&f).await, a);
}
fn receipt_query(a: &AcceptanceReceipt) -> bss_pricing_sdk::acceptance::AcceptanceQuery {
    bss_pricing_sdk::acceptance::AcceptanceQuery {
        catalog: CatalogRef {
            tenant_id: a.query.tenant_axes.seller_tenant_id,
        },
        acceptance_id: a.acceptance_id,
    }
}
#[tokio::test]
async fn new_key_keeps_original_hold_and_deadline_and_activation_is_pinned() {
    let f = fixture().await;
    let a = accept(&f).await;
    let first = hold(&f, &a, "one").await;
    f.clock.advance(time::Duration::hours(12));
    assert_eq!(hold(&f, &a, "two").await, first);
    assert_eq!(
        f.acceptance
            .acceptance(&f.ctx, receipt_query(&a))
            .await
            .unwrap(),
        a
    );
    *f.clock.0.lock() = a.hold_until;
    reason(
        &f.sellability
            .check_fulfilment(&f.ctx, AcceptanceFixture::fulfilment_query(&a))
            .await
            .unwrap_err(),
        "HoldExpired",
    );
    *f.clock.0.lock() = a.accepted_at;
    let mut changed = AcceptanceFixture::fulfilment_query(&a);
    changed.activation_at += time::Duration::minutes(1);
    reason(
        &f.acceptance
            .hold(&f.ctx, changed.clone(), meta("one"))
            .await
            .unwrap_err(),
        "IdempotencyConflict",
    );
    reason(
        &f.acceptance
            .hold(&f.ctx, changed.clone(), meta("three"))
            .await
            .unwrap_err(),
        "AcceptanceMismatch",
    );
    reason(
        &f.sellability
            .check_fulfilment(&f.ctx, changed)
            .await
            .unwrap_err(),
        "AcceptanceMismatch",
    );
}
#[tokio::test]
async fn backdated_and_deadline_activation_and_expired_first_hold_are_refused() {
    let f = fixture().await;
    let a = accept(&f).await;
    for at in [
        a.query.start_at - time::Duration::nanoseconds(1),
        a.hold_until,
    ] {
        let mut q = AcceptanceFixture::fulfilment_query(&a);
        q.activation_at = at;
        reason(
            &f.sellability
                .check_fulfilment(&f.ctx, q.clone())
                .await
                .unwrap_err(),
            "ActivationOutsideAcceptedWindow",
        );
        reason(
            &f.acceptance
                .hold(&f.ctx, q, meta("invalid"))
                .await
                .unwrap_err(),
            "ActivationOutsideAcceptedWindow",
        );
    }
    *f.clock.0.lock() = a.hold_until;
    reason(
        &f.acceptance
            .hold(
                &f.ctx,
                AcceptanceFixture::fulfilment_query(&a),
                meta("expired"),
            )
            .await
            .unwrap_err(),
        "HoldExpired",
    );
    assert_eq!(hold_counts(&f).await, (0, 0));
}
#[tokio::test]
async fn exact_market_axes_digest_and_authorization_are_required_even_for_replay() {
    let f = fixture().await;
    let a = accept(&f).await;
    let first = hold(&f, &a, "one").await;
    for field in 0..6 {
        let mut q = AcceptanceFixture::fulfilment_query(&a);
        let expected = match field {
            0 => {
                q.current_market.currency = "USD".into();
                "MarketChanged"
            }
            1 => {
                q.current_market.region = Some("elsewhere".into());
                "MarketChanged"
            }
            2 => {
                q.tenant_axes.payer_tenant_id = uuid::Uuid::new_v4();
                "AcceptanceMismatch"
            }
            3 => {
                q.tenant_axes.resource_tenant_id = uuid::Uuid::new_v4();
                "AcceptanceMismatch"
            }
            4 => {
                q.acceptance.terms_digest[0] ^= 1;
                "AcceptanceMismatch"
            }
            _ => {
                q.acceptance.acceptance_id = uuid::Uuid::new_v4();
                "ReceiptNotFound"
            }
        };
        reason(
            &f.sellability
                .check_fulfilment(&f.ctx, q.clone())
                .await
                .unwrap_err(),
            expected,
        );
        reason(
            &f.acceptance
                .hold(&f.ctx, q.clone(), meta("other"))
                .await
                .unwrap_err(),
            expected,
        );
        reason(
            &f.acceptance.hold(&f.ctx, q, meta("one")).await.unwrap_err(),
            if field == 5 {
                "ReceiptNotFound"
            } else {
                "IdempotencyConflict"
            },
        );
    }
    let mut q = AcceptanceFixture::fulfilment_query(&a);
    q.tenant_axes.seller_tenant_id = uuid::Uuid::new_v4();
    assert_eq!(
        f.sellability
            .check_fulfilment(&f.ctx, q)
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(
        f.acceptance
            .hold(
                &f.denied_ctx,
                AcceptanceFixture::fulfilment_query(&a),
                meta("one")
            )
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(hold(&f, &a, "one").await, first);
}
#[tokio::test]
async fn retired_sku_refuses_fresh_checks_without_rewriting_history() {
    let f = fixture().await;
    let a = accept(&f).await;
    let historical = f.resolved().await;
    f.catalog
        .skus
        .lock()
        .unwrap()
        .get_mut(&a.bindings[0].sku_id)
        .unwrap()
        .lifecycle = bss_products_sdk::models::Lifecycle::Retired;
    let q = AcceptanceFixture::fulfilment_query(&a);
    reason(
        &f.sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err(),
        "SkuRetired",
    );
    reason(
        &f.acceptance
            .hold(&f.ctx, q, meta("retired"))
            .await
            .unwrap_err(),
        "SkuRetired",
    );
    assert_eq!(f.resolved().await, historical);
    assert_eq!(
        f.acceptance
            .acceptance(&f.ctx, receipt_query(&a))
            .await
            .unwrap(),
        a
    );
}
#[tokio::test]
async fn explicit_close_and_temporary_end_bound_server_and_activation_at_midnight() {
    for temporary in [false, true] {
        let f = fixture().await;
        let a = accept(&f).await;
        let price_id = a.bindings[0].price.price_id;
        let before = f
            .read
            .price(
                &f.ctx,
                bss_pricing_sdk::read::PriceQuery {
                    catalog: receipt_query(&a).catalog.clone(),
                    price_id,
                },
            )
            .await
            .unwrap();
        // New sales reject promotions; this injects authoritative current closing metadata
        // after a real acceptance to exercise defensive fulfilment of an original price.
        let change = if temporary {
            "temporary_until='2026-10-02'"
        } else {
            "closed_explicitly=TRUE"
        };
        f.execute(&format!(
            "UPDATE pricing_price SET {change},effective_to='2026-10-02',version=version+1"
        ))
        .await;
        let end = seam_support::date("2026-10-02").midnight().assume_utc();
        let mut q = AcceptanceFixture::fulfilment_query(&a);
        let eligible = f
            .sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap();
        assert_eq!(eligible.valid_before, end);
        *f.clock.0.lock() = end - time::Duration::nanoseconds(1);
        assert!(
            f.sellability
                .check_fulfilment(&f.ctx, q.clone())
                .await
                .is_ok()
        );
        q.activation_at = end;
        reason(
            &f.acceptance
                .hold(&f.ctx, q.clone(), meta("end"))
                .await
                .unwrap_err(),
            "PriceClosed",
        );
        q.activation_at = a.query.start_at;
        *f.clock.0.lock() = end;
        reason(
            &f.sellability
                .check_fulfilment(&f.ctx, q.clone())
                .await
                .unwrap_err(),
            "PriceClosed",
        );
        reason(
            &f.acceptance
                .hold(&f.ctx, q, meta("backdated"))
                .await
                .unwrap_err(),
            "PriceClosed",
        );
        let after = f
            .read
            .price(
                &f.ctx,
                bss_pricing_sdk::read::PriceQuery {
                    catalog: receipt_query(&a).catalog,
                    price_id,
                },
            )
            .await
            .unwrap();
        assert_eq!(before.money_digest, after.money_digest);
        assert_eq!(before.model, after.model);
        assert_eq!(
            f.acceptance
                .acceptance(&f.ctx, receipt_query(&a))
                .await
                .unwrap(),
            a
        );
    }
}
#[tokio::test]
async fn provider_outage_and_denial_fail_fresh_checks_but_exact_hold_replays() {
    let f = fixture().await;
    let a = accept(&f).await;
    let first = hold(&f, &a, "one").await;
    f.catalog.down.store(true, Ordering::SeqCst);
    let q = AcceptanceFixture::fulfilment_query(&a);
    assert_eq!(
        f.sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err()
            .status_code(),
        503
    );
    assert_eq!(
        f.acceptance
            .hold(&f.ctx, q.clone(), meta("two"))
            .await
            .unwrap_err()
            .status_code(),
        503
    );
    assert_eq!(hold(&f, &a, "one").await, first);
    f.catalog.down.store(false, Ordering::SeqCst);
    f.catalog.readers([]);
    assert_eq!(
        f.sellability
            .check_fulfilment(&f.ctx, q.clone())
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    assert_eq!(
        f.acceptance
            .hold(&f.ctx, q, meta("two"))
            .await
            .unwrap_err()
            .status_code(),
        403
    );
}
async fn hold_counts(f: &AcceptanceFixture) -> (i64, i64) {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    let db = Database::connect(&*f.fixture.dsn).await.unwrap();
    let row = db.query_one_raw(Statement::from_string(DbBackend::Sqlite, "SELECT (SELECT count(*) FROM pricing_hold) AS h,(SELECT count(*) FROM pricing_commercial_command WHERE operation='hold') AS c")).await.unwrap().unwrap();
    (row.try_get("", "h").unwrap(), row.try_get("", "c").unwrap())
}
#[tokio::test]
async fn concurrent_holds_have_one_durable_winner_and_one_activation() {
    let f = fixture().await;
    let a = accept(&f).await;
    let q = AcceptanceFixture::fulfilment_query(&a);
    let (one, two) = tokio::join!(
        f.acceptance.hold(&f.ctx, q.clone(), meta("one")),
        f.acceptance.hold(&f.ctx, q.clone(), meta("one"))
    );
    assert_eq!(one.unwrap(), two.unwrap());
    assert_eq!(hold_counts(&f).await, (1, 1));
    let (one, two) = tokio::join!(
        f.acceptance.hold(&f.ctx, q.clone(), meta("two")),
        f.acceptance.hold(&f.ctx, q, meta("three"))
    );
    assert_eq!(one.unwrap(), two.unwrap());
    assert_eq!(hold_counts(&f).await, (1, 3));
    let mut another = f.query.clone();
    another.order_version = 2;
    let a = f
        .sellability
        .check(&f.ctx, another, meta("accept-2"))
        .await
        .unwrap();
    let q = AcceptanceFixture::fulfilment_query(&a);
    let mut other = q.clone();
    other.activation_at += time::Duration::minutes(1);
    let (one, two) = tokio::join!(
        f.acceptance.hold(&f.ctx, q, meta("four")),
        f.acceptance.hold(&f.ctx, other, meta("five"))
    );
    assert_ne!(one.is_ok(), two.is_ok());
    reason(&one.err().or(two.err()).unwrap(), "AcceptanceMismatch");
    assert_eq!(hold_counts(&f).await, (2, 4));
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}
#[test]
fn crash_rolls_back_hold_and_command_and_restart_replays_committed_receipt() {
    let (first, a, dsn, ctx, catalog, clock) = runtime().block_on(async {
        let f = fixture().await;
        let a = accept(&f).await;
        f.execute("CREATE TRIGGER crash_hold BEFORE INSERT ON pricing_commercial_command WHEN NEW.operation='hold' BEGIN SELECT RAISE(ABORT,'response crash'); END").await;
        assert!(f.acceptance.hold(&f.ctx, AcceptanceFixture::fulfilment_query(&a), meta("hold")).await.is_err());
        assert_eq!(hold_counts(&f).await, (0, 0));
        f.execute("DROP TRIGGER crash_hold").await;
        let first = hold(&f, &a, "hold").await;
        (first, a, f.fixture.dsn.clone(), f.ctx, f.catalog, f.clock)
    });
    runtime().block_on(async {
        let db = toolkit_db::legacy::DBProvider::new(
            toolkit_db::connect_db(&dsn, toolkit_db::ConnectOpts::default())
                .await
                .unwrap(),
        );
        let state = plan_support::entry_support::state_on(db, catalog.clone()).await;
        catalog.down.store(true, Ordering::SeqCst);
        clock.advance(time::Duration::hours(25));
        let service = std::sync::Arc::new(
            bss_pricing::infra::commercial_terms::CommercialTermsService::new(
                state,
                std::sync::Arc::new(plan_support::entry_support::enforcer_for(
                    ctx.subject_tenant_id(),
                )),
                clock,
                bss_pricing::config::SellerHoldPolicy::default(),
            ),
        );
        let provider =
            bss_pricing::api::pricing_acceptance::PricingAcceptanceProvider::new(service.clone());
        assert_eq!(
            provider
                .hold(&ctx, AcceptanceFixture::fulfilment_query(&a), meta("hold"))
                .await
                .unwrap(),
            first
        );
        let sell = bss_pricing::api::sellability::SellabilityProvider::new(service);
        reason(
            &sell
                .check_fulfilment(&ctx, AcceptanceFixture::fulfilment_query(&a))
                .await
                .unwrap_err(),
            "HoldExpired",
        );
    });
}

async fn publish_replacement(f: &AcceptanceFixture) -> (Uuid, Uuid) {
    use bss_pricing::infra::storage::{
        entity::plan_revision,
        repo::{plan_revision_repo, price_book_entry_repo},
    };
    let tenant = f.ctx.subject_tenant_id();
    let scope = crate::plan_support::scope(&f.fixture);
    let conn = f.fixture.db.conn().unwrap();
    let old = plan_revision_repo::find(&conn, &scope, tenant, f.query.plan_revision_id)
        .await
        .unwrap()
        .unwrap();
    let binding = f.resolved().await.cells[0].binding.clone().unwrap();
    let entry = price_book_entry_repo::find(&conn, &scope, tenant, binding.price_book_entry_id)
        .await
        .unwrap()
        .unwrap();
    let policy = crate::plan_support::entry_support::policy_support::input();
    let mut content: bss_pricing::infra::usage_policy_wire::UsageRatingPolicyInput =
        serde_json::from_value(policy).unwrap();
    content.rating_window = bss_pricing::infra::usage_policy_wire::RatingWindow::CalendarHour {
        timezone: bss_pricing::infra::usage_policy_wire::Timezone::Utc,
    };
    let policy = bss_pricing::infra::storage::repo::usage_policy_repo::intern(
        &conn,
        &scope,
        tenant,
        f.ctx.subject_id(),
        &content,
        f.query.start_at,
    )
    .await
    .unwrap();
    let new_entry = crate::plan_support::entry_with_policy(
        &f.fixture,
        entry.book_id,
        entry.sku_id,
        "usage",
        None,
        "per_unit",
        Some(policy),
    )
    .await;
    crate::seam_support::put(
        &f.fixture,
        new_entry,
        crate::seam_support::Row {
            price: serde_json::json!({"rate":"12"}),
            ..Default::default()
        },
    )
    .await;
    let id = Uuid::new_v4();
    plan_revision_repo::insert(
        &conn,
        &scope,
        plan_revision::Model {
            id,
            rev_no: 2,
            state: "draft".into(),
            available_from: Some(f.query.start_at.date()),
            pending_unit_id: None,
            approved_by_unit_id: None,
            published_at: None,
            version: 1,
            ..old
        },
    )
    .await
    .unwrap();
    crate::plan_support::item(&f.fixture, id, entry.sku_id, Some(new_entry), "paid").await;
    crate::plan_support::publish(&f.fixture, f.query.plan_id, id).await;
    (id, new_entry)
}

#[tokio::test]
async fn successor_revision_with_different_window_cannot_replace_accepted_entry() {
    let f = fixture().await;
    let a = accept(&f).await;
    let (revision, entry) = publish_replacement(&f).await;
    let resolved = f
        .read
        .resolve(
            &f.ctx,
            ResolveQuery {
                catalog: receipt_query(&a).catalog,
                revision_id: revision,
                date: a.query.start_at.date(),
                item_id: None,
                pins: vec![],
            },
        )
        .await
        .unwrap();
    let next = resolved.cells[0].binding.as_ref().unwrap();
    assert_eq!(next.price_book_entry_id, entry);
    assert_ne!(
        next.usage_rating_policy.as_ref().unwrap().digest,
        a.bindings[0].usage_rating_policy.as_ref().unwrap().digest
    );
    assert_ne!(next.price.price_id, a.bindings[0].price.price_id);
    assert_eq!(hold(&f, &a, "old-revision").await.bindings, a.bindings);
}

mod fulfilment_support;
mod service_grant_support;
#[tokio::test]
async fn off_sale_allows_old_descriptors_and_no_meter_or_dated_sku_refresh() {
    let f = fixture().await;
    let a = accept(&f).await;
    let dated = f.catalog.version_readers.lock().unwrap().len();
    let meter =
        std::sync::Arc::new(plan_support::entry_support::policy_support::MeterProvider::default());
    meter.failure.store(1, Ordering::SeqCst);
    f.fixture
        .state
        .hub
        .register::<dyn bss_pricing_sdk::meter_semantics::UsageMeterSemanticsV1>(meter);
    let probe = fulfilment_support::Probe::install(&f, None, None, false);
    assert_eq!(hold(&f, &a, "off-sale").await.bindings, a.bindings);
    assert!(probe.calls.load(Ordering::SeqCst) > 0);
    let readers = f.catalog.version_readers.lock().unwrap().len();
    assert_eq!(readers, dated);
}
#[tokio::test]
async fn hold_recaptures_local_drift_and_samples_commit_clock_with_bounded_retry() {
    for repeat in [false, true] {
        let f = fixture().await;
        let a = accept(&f).await;
        let probe = fulfilment_support::Probe::install(
            &f,
            Some("UPDATE pricing_price SET version=version+1"),
            None,
            repeat,
        );
        let result = f
            .acceptance
            .hold(
                &f.ctx,
                AcceptanceFixture::fulfilment_query(&a),
                meta("drift"),
            )
            .await;
        if repeat {
            reason(&result.unwrap_err(), "ResolutionChanged");
            assert_eq!(
                probe.calls.load(Ordering::SeqCst),
                toolkit_db::DEFAULT_TX_RETRY_ATTEMPTS as usize
            );
            assert_eq!(hold_counts(&f).await, (0, 0));
        } else {
            assert_eq!(result.unwrap().bindings, a.bindings);
            assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        }
    }
    let f = fixture().await;
    let a = accept(&f).await;
    fulfilment_support::Probe::install(&f, None, Some(time::Duration::hours(24)), false);
    reason(
        &f.acceptance
            .hold(
                &f.ctx,
                AcceptanceFixture::fulfilment_query(&a),
                meta("clock"),
            )
            .await
            .unwrap_err(),
        "HoldExpired",
    );
    assert_eq!(hold_counts(&f).await, (0, 0));
}
#[tokio::test]
async fn explicit_close_during_detached_observation_is_not_admitted() {
    let f = fixture().await;
    let a = accept(&f).await;
    fulfilment_support::Probe::install(
        &f,
        Some(
            "UPDATE pricing_price SET closed_explicitly=TRUE,effective_to='2026-10-01',version=version+1",
        ),
        None,
        false,
    );
    reason(
        &f.acceptance
            .hold(
                &f.ctx,
                AcceptanceFixture::fulfilment_query(&a),
                meta("close-race"),
            )
            .await
            .unwrap_err(),
        "PriceClosed",
    );
    assert_eq!(hold_counts(&f).await, (0, 0));
}

#[tokio::test]
async fn receipt_id_scoped_grant_applies_to_parent_before_child_rows_or_replay() {
    use std::sync::Arc;
    let f = fixture().await;
    let a = accept(&f).await;
    let grant = Arc::new(fulfilment_support::ReceiptGrant {
        acceptance_id: parking_lot::Mutex::new(a.acceptance_id),
        tenant: f.ctx.subject_tenant_id(),
    });
    let service = Arc::new(
        bss_pricing::infra::commercial_terms::CommercialTermsService::new(
            f.fixture.state.clone(),
            Arc::new(authz_resolver_sdk::PolicyEnforcer::new(grant.clone())),
            f.clock.clone(),
            bss_pricing::config::SellerHoldPolicy::default(),
        ),
    );
    let provider =
        bss_pricing::api::pricing_acceptance::PricingAcceptanceProvider::new(service.clone());
    let sell = bss_pricing::api::sellability::SellabilityProvider::new(service);
    let q = AcceptanceFixture::fulfilment_query(&a);
    let first = provider
        .hold(&f.ctx, q.clone(), meta("scoped"))
        .await
        .unwrap();
    assert_eq!(
        provider
            .hold(&f.ctx, q.clone(), meta("another"))
            .await
            .unwrap(),
        first
    );
    assert!(sell.check_fulfilment(&f.ctx, q.clone()).await.is_ok());
    *f.clock.0.lock() = a.hold_until;
    assert_eq!(
        provider
            .hold(&f.ctx, q.clone(), meta("scoped"))
            .await
            .unwrap(),
        first
    );
    *grant.acceptance_id.lock() = Uuid::new_v4();
    assert_eq!(
        provider
            .hold(&f.ctx, q.clone(), meta("scoped"))
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    assert_eq!(
        sell.check_fulfilment(&f.ctx, q)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    assert_eq!(hold_counts(&f).await, (1, 2));
}

/// D-524: the book must sell on the acceptance day and on the start day. The fixture accepts on
/// 2026-10-01 at 10:00 UTC. Closing the book before that day refuses a fresh check as
/// `NotSellable`; opening it only after that day does too; the receipt already written still
/// reads back and still holds (owner, 2026-10-06: only the new sale is refused). A fresh sale is a
/// new order version; the accepted order line replays its original receipt.
#[tokio::test]
async fn book_outside_its_window_refuses_a_fresh_sale_and_keeps_the_receipt() {
    for (column, value, key) in [
        ("valid_until", "2026-10-01", "closed"),
        ("valid_from", "2026-10-02", "not-yet"),
    ] {
        let f = fixture().await;
        let a = accept(&f).await;
        f.execute(&format!(
            "UPDATE pricing_price_book SET {column}='{value}', version=version+1"
        ))
        .await;
        let mut fresh = f.query.clone();
        fresh.order_version = 2;
        reason(
            &f.sellability
                .check(&f.ctx, fresh, meta(key))
                .await
                .unwrap_err(),
            "NotSellable",
        );
        assert_eq!(
            f.counts().await.0,
            1,
            "{key}: the refused check wrote no acceptance"
        );
        assert_eq!(
            f.sellability
                .check(&f.ctx, f.query.clone(), meta(&format!("replay-{key}")))
                .await
                .unwrap(),
            a,
            "{key}: the accepted order line replays its receipt"
        );
        assert_eq!(
            f.acceptance
                .acceptance(&f.ctx, receipt_query(&a))
                .await
                .unwrap(),
            a,
            "{key}"
        );
        let held = hold(&f, &a, &format!("hold-{key}")).await;
        assert_eq!(held.bindings, a.bindings, "{key}");
    }
}

/// D-524: each day is judged alone. The start-day leg accepts on 2026-10-01 at 10:00 a sale that
/// starts on 2026-10-02 at 09:00: a book closing on 2026-10-02 refuses it, one open to 2026-10-03
/// sells it. The acceptance-day leg accepts on 2026-09-30 at 23:00 a sale that starts on 2026-10-01
/// at 10:00: a book opening on 2026-10-01 refuses it, one open from 2026-09-30 sells it.
#[tokio::test]
async fn book_window_judges_the_acceptance_day_and_the_start_day_each_alone() {
    let at = |day: &str, hour: i64| {
        seam_support::date(day).midnight().assume_utc() + time::Duration::hours(hour)
    };
    for (leg, now, start, column, refused, sells) in [
        (
            "start-day",
            at("2026-10-01", 10),
            at("2026-10-02", 9),
            "valid_until",
            "2026-10-02",
            "2026-10-03",
        ),
        (
            "acceptance-day",
            at("2026-09-30", 23),
            at("2026-10-01", 10),
            "valid_from",
            "2026-10-01",
            "2026-09-30",
        ),
    ] {
        let f = fixture().await;
        *f.clock.0.lock() = now;
        let mut q = f.query.clone();
        q.start_at = start;
        f.execute(&format!(
            "UPDATE pricing_price_book SET {column}='{refused}', version=version+1"
        ))
        .await;
        reason(
            &f.sellability
                .check(&f.ctx, q.clone(), meta(leg))
                .await
                .expect_err(leg),
            "NotSellable",
        );
        assert_eq!(
            f.counts().await.0,
            0,
            "{leg}: the refused check wrote no acceptance"
        );
        f.execute(&format!(
            "UPDATE pricing_price_book SET {column}='{sells}', version=version+1"
        ))
        .await;
        let accepted = f
            .sellability
            .check(&f.ctx, q, meta(&format!("{leg}-control")))
            .await
            .unwrap();
        assert_eq!(
            (accepted.accepted_at, accepted.query.start_at),
            (now, start),
            "{leg}: the window covering both days sells"
        );
    }
}

/// D-524: the commit judges the window again on its own clock. Observed at 2026-10-01 23:30 for a
/// sale starting then, the book (closing on 2026-10-02) sells; the meter answer moves the clock past
/// midnight, so the commit's day is 2026-10-02 and the receipt would be dated on a day the book does
/// not sell: `NotSellable`, and nothing is written.
#[tokio::test]
async fn book_window_is_judged_again_on_the_commit_clock() {
    let mut f = AcceptanceFixture::new().await;
    let late = time::Duration::minutes(23 * 60 + 30);
    f.query.start_at += late;
    f.clock.advance(late);
    f.execute("UPDATE pricing_price_book SET valid_until='2026-10-02', version=version+1")
        .await;
    f.hook(vec![], Some(time::Duration::hours(1)), false);
    reason(
        &f.sellability
            .check(&f.ctx, f.query.clone(), meta("midnight"))
            .await
            .unwrap_err(),
        "NotSellable",
    );
    assert_eq!(
        f.counts().await.0,
        0,
        "the refused commit wrote no acceptance"
    );
}

/// D-524: the observation judges the window on its own day. Observed at 2026-10-01 23:30 for a sale
/// starting on 2026-10-02 at 00:30, a book opening on 2026-10-02 does not sell on the observation
/// day; the meter answer moves the clock past midnight, so the commit alone would find both days
/// inside the window. The observation refuses it: `NotSellable`, and nothing is written.
#[tokio::test]
async fn book_window_is_judged_on_the_observation_day() {
    let mut f = AcceptanceFixture::new().await;
    let late = time::Duration::minutes(23 * 60 + 30);
    f.query.start_at += late + time::Duration::hours(1);
    f.clock.advance(late);
    f.execute("UPDATE pricing_price_book SET valid_from='2026-10-02', version=version+1")
        .await;
    f.hook(vec![], Some(time::Duration::hours(1)), false);
    reason(
        &f.sellability
            .check(&f.ctx, f.query.clone(), meta("before-opening"))
            .await
            .unwrap_err(),
        "NotSellable",
    );
    assert_eq!(
        f.counts().await.0,
        0,
        "the refused observation wrote no acceptance"
    );
}

/// D-525 end to end: a stored minimum fee on the fixture's usage price (its billing-cycle,
/// subscription-line policy) is sold through the real check and frozen in the receipt's binding.
#[tokio::test]
async fn a_minimum_fee_reaches_the_receipt_through_the_real_check() {
    let f = fixture().await;
    // Stored as canonical text (D-527): no trailing fractional zero.
    f.execute("UPDATE pricing_price SET min_fee='0.1', version=version+1")
        .await;
    let resolved = f.resolved().await;
    let mut q = f.query.clone();
    q.resolved_bindings_digest =
        bss_pricing_sdk::digest::selected_bindings_digest(&resolved, &q.selections).unwrap();
    let a = f.sellability.check(&f.ctx, q, meta("floor")).await.unwrap();
    assert_eq!(
        a.bindings[0].price.minimum_fee,
        Some("0.1".parse::<rust_decimal::Decimal>().unwrap())
    );
}

#[path = "review_fix/mod.rs"]
mod review_fix;

/// D-555: the receipt providers on a policy of one [`service_grant_support::ServiceGrant`].
fn on_grant(
    f: &AcceptanceFixture,
    grant: std::sync::Arc<service_grant_support::ServiceGrant>,
) -> (
    bss_pricing::api::sellability::SellabilityProvider,
    bss_pricing::api::pricing_acceptance::PricingAcceptanceProvider,
) {
    let service = std::sync::Arc::new(
        bss_pricing::infra::commercial_terms::CommercialTermsService::new(
            f.fixture.state.clone(),
            std::sync::Arc::new(authz_resolver_sdk::PolicyEnforcer::new(grant)),
            f.clock.clone(),
            bss_pricing::config::SellerHoldPolicy::default(),
        ),
    );
    (
        bss_pricing::api::sellability::SellabilityProvider::new(service.clone()),
        bss_pricing::api::pricing_acceptance::PricingAcceptanceProvider::new(service),
    )
}
/// A platform service subject homed in `tenant`.
fn service_principal(tenant: Uuid) -> toolkit_security::SecurityContext {
    toolkit_security::SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant)
        .subject_type(bss_pricing::authz::SERVICE_SUBJECT_TYPES[0])
        .build()
        .unwrap()
}
fn decision(
    resource: &str,
    action: &str,
    context_tenant: Option<Uuid>,
) -> service_grant_support::Decision {
    (
        format!("gts.cf.bss.pricing.{resource}.v1~"),
        action.to_owned(),
        context_tenant,
        Some(authz_resolver_sdk::models::TenantMode::RootOnly),
    )
}
/// Include the owner and resource id so a collection grant cannot silently
/// replace a decision on an individual receipt or plan revision.
fn asked(
    resource: &str,
    action: &str,
    context_tenant: Option<Uuid>,
    owner: Uuid,
    id: impl Into<Option<Uuid>>,
) -> service_grant_support::Asked {
    let (rt, action, context, mode) = decision(resource, action, context_tenant);
    (rt, action, context, mode, Some(owner), id.into())
}

/// Who Products saw on each SKU read since `from`: subject id, subject type and tenant.
fn sku_readers_since(f: &AcceptanceFixture, from: usize) -> Vec<plan_support::Caller> {
    f.catalog.sku_readers.lock().unwrap()[from..].to_vec()
}
/// `principal` asking for `tenant`, as Products records a SKU read.
fn as_caller(principal: &toolkit_security::SecurityContext, tenant: Uuid) -> plan_support::Caller {
    (
        principal.subject_id(),
        principal.subject_type().map(str::to_owned),
        tenant,
    )
}

/// D-555: a service principal homed in another tenant (the platform root) checks a receipt's
/// fulfilment and reads it on one `acceptance × service_read` decision in the catalog tenant.
/// It needs no price read: the receipt's prices are read in its catalog tenant. Its SKUs are read
/// as the caller, in the catalog tenant, and Products admits it on its own `sku × service_read`
/// grant at the seller (products P-D-283), not as pricing's system actor. A hold stays on its
/// own gate.
#[tokio::test]
async fn a_service_principal_of_another_tenant_checks_and_reads_in_the_catalog_tenant() {
    let f = fixture().await;
    let a = accept(&f).await;
    let seller = f.ctx.subject_tenant_id();
    let grant = service_grant_support::ServiceGrant::new(seller);
    let (sell, receipts) = on_grant(&f, grant.clone());
    let principal = service_principal(Uuid::new_v4());
    f.catalog
        .service_readers([(principal.subject_id(), seller)]);
    let from = f.catalog.sku_readers.lock().unwrap().len();
    let q = AcceptanceFixture::fulfilment_query(&a);

    let eligibility = sell.check_fulfilment(&principal, q.clone()).await.unwrap();
    assert_eq!(eligibility.acceptance_id, a.acceptance_id);
    assert_eq!(eligibility.valid_before, a.hold_until);
    assert_eq!(
        grant.asked(),
        vec![asked(
            "acceptance",
            "service_read",
            Some(seller),
            seller,
            a.acceptance_id
        )],
        "one decision, in the catalog tenant, on the receipt"
    );
    let seen = sku_readers_since(&f, from);
    assert!(!seen.is_empty(), "the check reads the live SKUs");
    assert!(
        seen.iter().all(|c| *c == as_caller(&principal, seller)),
        "Products saw the caller in the catalog tenant: {seen:?}"
    );

    let read = receipts
        .acceptance(&principal, receipt_query(&a))
        .await
        .unwrap();
    assert!(
        read.plan_label.is_some(),
        "the service read returns the frozen plan label"
    );
    assert_eq!(read.plan_label, a.plan_label);
    assert_eq!(read, a);
    assert_eq!(
        grant.asked()[1],
        asked(
            "acceptance",
            "service_read",
            Some(seller),
            seller,
            a.acceptance_id
        )
    );

    let refused = receipts
        .hold(&principal, q, meta("service"))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        grant.seen().last().cloned(),
        Some(decision("acceptance", "hold", None)),
        "a hold is asked at the caller's own tenant"
    );
    assert_eq!(hold_counts(&f).await, (0, 0));
}

/// D-555: a service-path scope that does not hold the catalog tenant (the role assigned at the
/// platform root answers `In([root])`) is refused before any receipt, price or SKU is read.
#[tokio::test]
async fn a_service_path_scope_without_the_catalog_tenant_is_refused() {
    let f = fixture().await;
    let a = accept(&f).await;
    let seller = f.ctx.subject_tenant_id();
    let root = Uuid::new_v4();
    let grant = service_grant_support::ServiceGrant::new(root);
    let (sell, receipts) = on_grant(&f, grant.clone());
    let principal = service_principal(root);
    let reads = f.catalog.reads.load(Ordering::SeqCst);

    let refused = sell
        .check_fulfilment(&principal, AcceptanceFixture::fulfilment_query(&a))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    let refused = receipts
        .acceptance(&principal, receipt_query(&a))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");

    assert_eq!(
        grant.asked(),
        vec![
            asked(
                "acceptance",
                "service_read",
                Some(seller),
                seller,
                a.acceptance_id
            );
            2
        ]
    );
    assert_eq!(f.catalog.reads.load(Ordering::SeqCst), reads);
}

/// D-555, D-567: a service principal naming a nil catalog tenant never takes the service read
/// path (`authz::takes_service_read`): a fresh check and a receipt read each ask the `read` gate
/// at its own tenant, which refuses it, before any receipt, price or SKU is read.
#[tokio::test]
async fn a_service_principal_naming_a_nil_catalog_tenant_keeps_the_read_gate() {
    let f = fixture().await;
    let a = accept(&f).await;
    let grant = service_grant_support::ServiceGrant::new(f.ctx.subject_tenant_id());
    let (sell, receipts) = on_grant(&f, grant.clone());
    let principal = service_principal(Uuid::new_v4());
    let reads = f.catalog.reads.load(Ordering::SeqCst);

    let mut q = AcceptanceFixture::fulfilment_query(&a);
    q.tenant_axes.seller_tenant_id = Uuid::nil();
    let refused = sell.check_fulfilment(&principal, q).await.unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    let mut r = receipt_query(&a);
    r.catalog.tenant_id = Uuid::nil();
    let refused = receipts.acceptance(&principal, r).await.unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");

    assert_eq!(
        grant.asked(),
        vec![asked("acceptance", "read", None, Uuid::nil(), a.acceptance_id); 2]
    );
    assert_eq!(f.catalog.reads.load(Ordering::SeqCst), reads);
}

/// D-555, products P-D-283: the same principal without Products' `sku × service_read` grant at
/// the seller (it holds one at its own tenant) passes pricing's gate, and Products refuses its SKU
/// read: a 403 that `check_fulfilment` returns unchanged, as it returns a Products refusal to a
/// caller of the catalog's tenant without products `read`. Nothing is written.
#[tokio::test]
async fn a_service_principal_without_the_products_grant_is_refused_by_products() {
    let f = fixture().await;
    let a = accept(&f).await;
    let seller = f.ctx.subject_tenant_id();
    let grant = service_grant_support::ServiceGrant::new(seller);
    let (sell, _) = on_grant(&f, grant.clone());
    let root = Uuid::new_v4();
    let principal = service_principal(root);
    f.catalog.service_readers([(principal.subject_id(), root)]);
    let from = f.catalog.sku_readers.lock().unwrap().len();
    let before = f.counts().await;

    let refused = sell
        .check_fulfilment(&principal, AcceptanceFixture::fulfilment_query(&a))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        bss_pricing::infra::commercial_terms::errors::commercial_reason(&refused).as_deref(),
        Some("SKU_SERVICE_READ_DENIED"),
        "Products' refusal, unchanged"
    );
    assert_eq!(
        grant.asked(),
        vec![asked(
            "acceptance",
            "service_read",
            Some(seller),
            seller,
            a.acceptance_id
        )]
    );
    assert_eq!(
        sku_readers_since(&f, from),
        vec![as_caller(&principal, seller)],
        "asked once, as the caller"
    );
    assert_eq!(f.counts().await, before);
    assert_eq!(hold_counts(&f).await, (0, 0));
}

/// D-555: a caller of the catalog's own tenant keeps the `read` gate of a fresh check (D-506,
/// D-511): the receipt and each price are decided at its own tenant, with no context tenant. A
/// service subject of that tenant asks `read` too, so a role that names only `service_read`
/// does not reach it.
#[tokio::test]
async fn an_own_tenant_caller_keeps_the_read_gate_of_a_fresh_check() {
    let f = fixture().await;
    let a = accept(&f).await;
    let seller = f.ctx.subject_tenant_id();
    let grant = service_grant_support::ServiceGrant::new(seller);
    let (sell, _) = on_grant(&f, grant.clone());
    let q = AcceptanceFixture::fulfilment_query(&a);

    sell.check_fulfilment(&f.ctx, q.clone()).await.unwrap();
    assert_eq!(
        grant.seen(),
        vec![
            decision("acceptance", "read", None),
            decision("price", "read", None),
        ]
    );

    let refused = sell
        .check_fulfilment(&service_principal(seller), q)
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        grant.seen().last().cloned(),
        Some(decision("acceptance", "read", None))
    );
}

/// `check` freezes the plan's code, name and `rev_no`. A later rename changes `plan_labels` and
/// leaves the receipt, including a replay of the same key, on the name it was sold under.
#[tokio::test]
async fn check_freezes_the_plan_label_and_a_rename_does_not_change_it() {
    use bss_pricing_sdk::read::{PlanLabelsQuery, PlanQuery};
    let f = fixture().await;
    let catalog = CatalogRef {
        tenant_id: f.ctx.subject_tenant_id(),
    };
    let path = format!("/plans/{}", f.query.plan_id);
    let (status, plan, tag) = f
        .fixture
        .call("GET", &path, serde_json::json!({}), None, None)
        .await;
    assert_eq!(status, 200, "{plan}");
    let code = plan["code"].as_str().unwrap().to_owned();
    let name = plan["name"].as_str().unwrap().to_owned();
    let revision = f
        .read
        .current_revision(
            &f.ctx,
            PlanQuery {
                catalog: catalog.clone(),
                plan_id: f.query.plan_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(revision.revision_id, f.query.plan_revision_id);

    let issued = accept(&f).await;
    let label = issued.plan_label.clone().unwrap();
    assert_eq!(
        (label.code.as_str(), label.name.as_str(), label.revision_no),
        (code.as_str(), name.as_str(), revision.revision_no)
    );
    assert_eq!(
        f.acceptance
            .acceptance(&f.ctx, receipt_query(&issued))
            .await
            .unwrap()
            .plan_label,
        Some(label.clone())
    );
    assert_eq!(accept(&f).await.plan_label, Some(label.clone()));

    let renamed = "Sold under another name";
    let (status, body, _) = f
        .fixture
        .call(
            "PATCH",
            &path,
            serde_json::json!({"name": renamed}),
            Some(&tag),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["name"], renamed);
    let labels = f
        .read
        .plan_labels(
            &f.ctx,
            PlanLabelsQuery {
                catalog,
                plan_ids: vec![f.query.plan_id],
            },
        )
        .await
        .unwrap();
    let live = labels
        .items
        .iter()
        .find(|item| item.plan_id == f.query.plan_id)
        .unwrap();
    assert_eq!(live.name, renamed);
    assert_eq!(live.code, code);
    assert_eq!(
        f.acceptance
            .acceptance(&f.ctx, receipt_query(&issued))
            .await
            .unwrap()
            .plan_label,
        Some(label.clone())
    );
    assert_eq!(accept(&f).await.plan_label, Some(label));
}

/// A row written before the label existed replays and reads with no label: the stored document
/// is this acceptance's own receipt without the member.
#[tokio::test]
async fn a_pre_label_row_replays_and_reads_without_a_label() {
    use bss_pricing::infra::commercial_terms::wire;
    let f = fixture().await;
    let issued = accept(&f).await;
    assert!(issued.plan_label.is_some());
    let unlabelled = AcceptanceReceipt {
        plan_label: None,
        ..issued.clone()
    };
    let stored = wire::encode_acceptance(&unlabelled).unwrap();
    assert!(!stored.contains("plan_label"), "{stored}");
    store_receipt(&f, &stored).await;
    assert_eq!(accept(&f).await, unlabelled);
    let read = f
        .acceptance
        .acceptance(&f.ctx, receipt_query(&issued))
        .await
        .unwrap();
    assert_eq!(read, unlabelled);
}

/// Allow acceptance and receipt replay without granting any direct price reads.
fn commercial_grant(tenant: Uuid) -> std::sync::Arc<service_grant_support::ServiceGrant> {
    service_grant_support::ServiceGrant::only(
        tenant,
        &[
            "acceptance:service_create",
            "plan:service_read",
            "acceptance:service_read",
        ],
    )
}

/// D-572: the acceptance providers on a policy of `grant`, with a fresh meter provider in the hub
/// that records the catalog tenant each meter read is asked for.
fn on_create_grant(
    f: &AcceptanceFixture,
    grant: std::sync::Arc<service_grant_support::ServiceGrant>,
) -> (
    bss_pricing::api::sellability::SellabilityProvider,
    bss_pricing::api::pricing_acceptance::PricingAcceptanceProvider,
    std::sync::Arc<plan_support::entry_support::policy_support::MeterProvider>,
) {
    let meter =
        std::sync::Arc::new(plan_support::entry_support::policy_support::MeterProvider::default());
    f.fixture
        .state
        .hub
        .register::<dyn bss_pricing_sdk::meter_semantics::UsageMeterSemanticsV1>(meter.clone());
    let (sell, receipts) = on_grant(f, grant);
    (sell, receipts, meter)
}

/// The receipt identifies the seller. Check the durable command and audit
/// independently of the receipt payload to verify who acted for that seller.
async fn assert_sale_attribution(
    f: &AcceptanceFixture,
    acceptance_id: Uuid,
    principal: &toolkit_security::SecurityContext,
) {
    use sea_orm::{ConnectionTrait, Database, Statement};
    let db = Database::connect(&f.fixture.dsn).await.unwrap();
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT c.tenant_id, c.caller_tenant_id, c.caller_id, a.actor_ref
         FROM pricing_commercial_command c
         JOIN pricing_audit a ON a.subject_id = c.receipt_id AND a.tenant_id = c.tenant_id
         WHERE c.operation = 'check' AND c.receipt_id = ?
           AND a.subject_kind = 'acceptance' AND a.action = 'accept'",
            [acceptance_id.into()],
        ))
        .await
        .unwrap()
        .unwrap();
    let seller = f.ctx.subject_tenant_id();
    assert_eq!(row.try_get::<Uuid>("", "tenant_id").unwrap(), seller);
    assert_eq!(
        row.try_get::<Uuid>("", "caller_tenant_id").unwrap(),
        principal.subject_tenant_id()
    );
    assert_eq!(
        row.try_get::<Uuid>("", "caller_id").unwrap(),
        principal.subject_id()
    );
    assert_eq!(
        row.try_get::<Uuid>("", "actor_ref").unwrap(),
        principal.subject_id()
    );
}

/// D-572: a service principal homed in another tenant (the platform root) accepts a sale in the
/// seller's catalog on one `acceptance × service_create` decision in the seller's tenant, its
/// plan read on `plan × service_read` there (D-571). It needs no price read: the bound prices are
/// read in the catalog tenant. Products admits its SKU reads on `sku × service_read` at the seller
/// (P-D-283), and the meter is read in the seller's catalog (P-D-285). The same key replays the
/// same receipt, and the principal reads it back on its service read (D-555).
#[tokio::test]
async fn a_service_principal_of_another_tenant_accepts_in_the_catalog_tenant() {
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let grant = commercial_grant(seller);
    let (sell, receipts, meter) = on_create_grant(&f, grant.clone());
    let principal = service_principal(Uuid::new_v4());
    f.catalog
        .service_readers([(principal.subject_id(), seller)]);
    let from = f.catalog.sku_readers.lock().unwrap().len();

    let a = sell
        .check(&principal, f.query.clone(), f.meta.clone())
        .await
        .unwrap();
    assert_eq!(a.query.tenant_axes.seller_tenant_id, seller);
    assert_sale_attribution(&f, a.acceptance_id, &principal).await;
    assert_eq!(
        grant.asked(),
        vec![
            asked("acceptance", "service_create", Some(seller), seller, None),
            asked(
                "plan",
                "service_read",
                Some(seller),
                seller,
                f.query.plan_revision_id
            ),
        ],
        "the command and its plan read are decided in the seller's tenant, and no price read"
    );
    let seen = sku_readers_since(&f, from);
    assert!(!seen.is_empty(), "the check reads the live SKUs");
    assert!(
        seen.iter().all(|c| *c == as_caller(&principal, seller)),
        "Products saw the caller in the catalog tenant: {seen:?}"
    );
    let tenants = meter.tenants.lock().unwrap().clone();
    assert!(!tenants.is_empty(), "the usage line's meter is read");
    assert!(tenants.iter().all(|t| *t == seller), "{tenants:?}");

    let again = sell
        .check(&principal, f.query.clone(), f.meta.clone())
        .await
        .unwrap();
    assert_eq!(again, a, "the same key replays the same receipt");
    assert_eq!(
        receipts
            .acceptance(&principal, receipt_query(&a))
            .await
            .unwrap(),
        a
    );
}

/// A grant at the service home tenant does not authorize a SKU read at the seller.
/// Products must refuse the sale before Pricing persists any acceptance state.
#[tokio::test]
async fn acceptance_requires_the_products_service_grant_at_the_seller() {
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let principal = service_principal(Uuid::new_v4());
    let grant = service_grant_support::ServiceGrant::only(
        seller,
        &["acceptance:service_create", "plan:service_read"],
    );
    let (sell, _, _) = on_create_grant(&f, grant);
    f.catalog
        .service_readers([(principal.subject_id(), principal.subject_tenant_id())]);
    let before = f.counts().await;
    let refused = sell
        .check(&principal, f.query.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403, "{refused:?}");
    assert_eq!(
        bss_pricing::infra::commercial_terms::errors::commercial_reason(&refused).as_deref(),
        Some("SKU_SERVICE_READ_DENIED"),
    );
    assert_eq!(f.counts().await, before, "acceptances, commands and audits");
}

/// A read grant cannot admit a sale, and a create grant alone cannot authorize its plan.
#[tokio::test]
async fn acceptance_requires_both_commercial_grants() {
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let principal = service_principal(Uuid::new_v4());
    let create = decision("acceptance", "service_create", Some(seller));
    let plan = decision("plan", "service_read", Some(seller));
    for (permission, expected) in [
        ("plan:service_read", vec![create.clone()]),
        ("acceptance:service_create", vec![create, plan]),
    ] {
        let grant = service_grant_support::ServiceGrant::only(seller, &[permission]);
        let (sell, _, _) = on_create_grant(&f, grant.clone());
        let refused = sell
            .check(&principal, f.query.clone(), f.meta.clone())
            .await
            .unwrap_err();
        assert_eq!(refused.status_code(), 403);
        assert_eq!(grant.seen(), expected);
    }
}

/// D-572, as D-555 found: a role assigned at the platform root answering `In([root])` does
/// not hold the seller's tenant, so the command is refused with 403 before anything is read.
#[tokio::test]
async fn a_service_create_scope_without_the_catalog_tenant_is_refused() {
    let f = fixture().await;
    let root = Uuid::new_v4();
    let grant = commercial_grant(root);
    let (sell, _, _) = on_create_grant(&f, grant.clone());
    let principal = service_principal(root);
    let refused = sell
        .check(&principal, f.query.clone(), f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert_eq!(
        grant.seen(),
        vec![decision(
            "acceptance",
            "service_create",
            Some(f.ctx.subject_tenant_id())
        )]
    );
}

/// D-572 changes only who takes the service path: a service subject of the seller's own tenant,
/// and a user of another tenant, keep `acceptance:create` with no context tenant (D-523).
#[tokio::test]
async fn other_callers_keep_the_create_question() {
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let grant = commercial_grant(seller);
    let (sell, _, _) = on_create_grant(&f, grant.clone());
    for caller in [service_principal(seller), plan_support::stranger()] {
        // The mock policy's answer is beside the point; the first question asked is pinned.
        drop(sell.check(&caller, f.query.clone(), f.meta.clone()).await);
        let seen = grant.seen();
        assert_eq!(
            seen.first(),
            Some(&decision("acceptance", "create", None)),
            "{:?}",
            caller.subject_type()
        );
        grant.clear();
    }
}

/// D-571 (assessment and hold policy): the non-binding providers on a policy of `grant`.
fn assessment_on_grant(
    f: &AcceptanceFixture,
    grant: std::sync::Arc<service_grant_support::ServiceGrant>,
) -> bss_pricing::api::pricing_assessment::PricingAssessmentProvider {
    bss_pricing::api::pricing_assessment::PricingAssessmentProvider::new(std::sync::Arc::new(
        bss_pricing::infra::commercial_terms::CommercialTermsService::new(
            f.fixture.state.clone(),
            std::sync::Arc::new(authz_resolver_sdk::PolicyEnforcer::new(grant)),
            f.clock.clone(),
            bss_pricing::config::SellerHoldPolicy::default(),
        ),
    ))
}

/// The fixture's sale as a one-line basket of the seller's catalog.
fn basket(f: &AcceptanceFixture) -> bss_pricing_sdk::assessment::BasketAssessmentQuery {
    let q = &f.query;
    bss_pricing_sdk::assessment::BasketAssessmentQuery {
        tenant_axes: q.tenant_axes.clone(),
        assessment_id: Uuid::now_v7(),
        lines: vec![bss_pricing_sdk::assessment::AssessmentLineQuery {
            line_key: "a".into(),
            plan_id: q.plan_id,
            plan_revision_id: q.plan_revision_id,
            selections: q.selections.clone(),
            quantity: q.quantity,
            market: q.market.clone(),
            start_at: Some(q.start_at),
            term: Some(q.term.clone()),
            billing_terms: Some(q.billing_terms.clone()),
            trial: q.trial,
        }],
    }
}

/// D-571 (assessment and hold policy): a service principal homed in another tenant (the platform
/// root) assesses a basket of the seller's catalog on one `plan × service_read` decision in the
/// seller's tenant, with no price read: the bound prices are those that read selected, as at
/// acceptance (D-572). It reads the hold policy a sale of that seller follows on the same
/// question, naming no resource. Products sees the caller in the seller's tenant.
#[tokio::test]
async fn a_service_principal_of_another_tenant_assesses_and_reads_the_hold_policy_in_the_catalog_tenant()
 {
    use bss_pricing_sdk::assessment::{AssessmentVerdict, HoldPolicyQuery, PricingAssessmentV1};
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let grant = service_grant_support::ServiceGrant::new(seller);
    let provider = assessment_on_grant(&f, grant.clone());
    let principal = service_principal(Uuid::new_v4());
    f.catalog
        .service_readers([(principal.subject_id(), seller)]);
    let from = f.catalog.sku_readers.lock().unwrap().len();

    let answer = provider.assess(&principal, basket(&f)).await.unwrap();
    assert!(
        answer
            .results
            .iter()
            .all(|r| r.verdict == AssessmentVerdict::Passed),
        "{answer:?}"
    );
    assert_eq!(answer.resolved_lines.len(), 1);
    assert_eq!(
        answer.resolved_lines[0].digest,
        f.query.resolved_bindings_digest
    );
    assert_eq!(
        grant.asked(),
        vec![asked(
            "plan",
            "service_read",
            Some(seller),
            seller,
            f.query.plan_revision_id
        )],
        "the plan read is decided in the seller's tenant, and no price read"
    );
    let seen = sku_readers_since(&f, from);
    assert!(!seen.is_empty(), "the assessment reads the live SKUs");
    assert!(
        seen.iter().all(|c| *c == as_caller(&principal, seller)),
        "Products saw the caller in the catalog tenant: {seen:?}"
    );

    let policy = provider
        .hold_policy(&principal, HoldPolicyQuery::in_catalog(seller))
        .await
        .unwrap();
    assert_eq!(
        policy.version,
        bss_pricing::config::SellerHoldPolicy::default()
            .version
            .get()
    );
    assert_eq!(
        grant.asked(),
        vec![
            asked(
                "plan",
                "service_read",
                Some(seller),
                seller,
                f.query.plan_revision_id
            ),
            asked("plan", "service_read", Some(seller), seller, None),
        ]
    );
}

/// D-571 (assessment and hold policy), as D-555 found: a role assigned at the platform root
/// answers `In([root])`, which does not hold the seller's tenant, so both reads are refused with
/// 403.
#[tokio::test]
async fn an_assessment_service_scope_without_the_catalog_tenant_is_refused() {
    use bss_pricing_sdk::assessment::{HoldPolicyQuery, PricingAssessmentV1};
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let root = Uuid::new_v4();
    let grant = service_grant_support::ServiceGrant::new(root);
    let provider = assessment_on_grant(&f, grant.clone());
    let principal = service_principal(root);

    let refused = provider.assess(&principal, basket(&f)).await.unwrap_err();
    assert_eq!(refused.status_code(), 403);
    let refused = provider
        .hold_policy(&principal, HoldPolicyQuery::in_catalog(seller))
        .await
        .unwrap_err();
    assert_eq!(refused.status_code(), 403);
    assert_eq!(
        grant.seen(),
        vec![
            decision("plan", "service_read", Some(seller)),
            decision("plan", "service_read", Some(seller)),
        ]
    );
}

/// D-571 (assessment and hold policy): only a platform service subject of another tenant takes
/// the service path. A service subject of the seller's own tenant and a user of another tenant
/// keep `plan:read` on both reads, so neither skips the price read of an assessment.
#[tokio::test]
async fn other_callers_keep_the_plan_read_question_on_the_assessment_and_the_hold_policy() {
    use bss_pricing_sdk::assessment::{HoldPolicyQuery, PricingAssessmentV1};
    let f = fixture().await;
    let seller = f.ctx.subject_tenant_id();
    let grant = service_grant_support::ServiceGrant::new(seller);
    let provider = assessment_on_grant(&f, grant.clone());
    for caller in [service_principal(seller), plan_support::stranger()] {
        // The mock policy's answer is beside the point; the first question asked is pinned.
        drop(provider.assess(&caller, basket(&f)).await);
        assert_eq!(
            grant.seen().first(),
            Some(&decision("plan", "read", None)),
            "assess: {:?}",
            caller.subject_type()
        );
        grant.clear();
        drop(
            provider
                .hold_policy(&caller, HoldPolicyQuery::in_catalog(seller))
                .await,
        );
        assert_eq!(
            grant.seen().first(),
            Some(&decision("plan", "read", None)),
            "hold policy: {:?}",
            caller.subject_type()
        );
        grant.clear();
    }
}
