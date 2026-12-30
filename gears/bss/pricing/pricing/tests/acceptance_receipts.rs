//! Durable commercial receipts and the authorized acceptance transaction.
#![allow(clippy::expect_used, clippy::unwrap_used)]
use bss_pricing::infra::{
    commercial_terms::wire,
    storage::repo::{acceptance_repo, commercial_command_repo, hold_repo},
};
use toolkit::contracts::DatabaseCapability;
use toolkit_db::{ConnectOpts, DbError, legacy::DBProvider, secure::AccessScope};
use uuid::Uuid;

async fn pool(dsn: &str) -> DBProvider<DbError> {
    DBProvider::new(
        toolkit_db::connect_db(
            dsn,
            ConnectOpts {
                max_conns: Some(2),
                min_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    )
}
async fn database() -> (DBProvider<DbError>, tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.path().join("receipts.db"))
            .expect("SQLite test path is UTF-8")
    );
    let db = toolkit_db::connect_db(&dsn, ConnectOpts::default())
        .await
        .unwrap();
    toolkit_db::migration_runner::run_migrations_for_testing(
        &db,
        bss_pricing::module::BssPricingGear::default().migrations(),
    )
    .await
    .unwrap();
    (DBProvider::new(db), dir, dsn)
}
mod commercial_support;
use commercial_support::{command, held, row};
#[test]
fn golden_v1_decodes_and_reencodes_byte_identically_without_rehashing() {
    let raw = include_str!("commercial_receipts/acceptance-v1.json");
    let receipt = wire::decode_acceptance(raw).unwrap();
    assert!(
        receipt.plan_label.is_none(),
        "a receipt written before the plan label reads without one"
    );
    assert_eq!(wire::encode_acceptance(&receipt).unwrap(), raw);
    assert_eq!(receipt.query.order_version, u64::MAX);
    assert_eq!(receipt.accepted_at.nanosecond(), 123_456_789);
    let mut stored = receipt;
    stored.request_digest = [0xab; 32];
    stored.terms_digest = [0xcd; 32];
    stored.query.billing_terms.digest = [0xef; 32];
    assert_eq!(
        wire::decode_acceptance(&wire::encode_acceptance(&stored).unwrap()).unwrap(),
        stored,
        "decoding preserves issued digests rather than reinterpreting them"
    );
    assert!(
        wire::decode_acceptance(&raw.replacen(
            "\"schema_version\":\"1\"",
            "\"schema_version\":\"2\"",
            1
        ))
        .is_err()
    );
}
/// The golden is a genuine issued receipt, never hand-written hashes: every digest it carries
/// recomputes from its own content, the price's stored scale included, and the scale is the
/// price's: the invoice inputs carry none.
#[test]
fn golden_v1_digests_recompute_from_its_content() {
    use bss_pricing_sdk::{
        digest::{
            billing_terms_digest, money_digest, request_digest, selected_bindings_digest,
            template_digest, terms_digest,
        },
        read::{ResolvedBindings, ResolvedCell},
    };
    let raw = include_str!("commercial_receipts/acceptance-v1.json");
    assert!(
        raw.contains("\"currency\":\"EUR\",\"currency_scale\":\"2\""),
        "the price stores its scale"
    );
    assert!(
        !raw.contains("\"timing\":\"arrears\",\"currency_scale\""),
        "the invoice inputs carry no scale"
    );
    let receipt = wire::decode_acceptance(raw).unwrap();
    let q = &receipt.query;
    let binding = &receipt.bindings[0];
    assert_eq!(
        (
            binding.price.currency.code(),
            binding.price.currency.scale()
        ),
        ("EUR", 2)
    );
    assert_eq!(binding.price.money_digest, money_digest(&binding.price));
    assert_eq!(
        binding.invoice.template_digest,
        template_digest(&binding.invoice.template)
    );
    assert_eq!(
        q.billing_terms.digest,
        billing_terms_digest(&q.billing_terms)
    );
    let resolved = ResolvedBindings {
        plan_id: q.plan_id,
        revision_id: q.plan_revision_id,
        cells: vec![ResolvedCell {
            selection: q.selections[0].clone(),
            binding: Some(binding.clone()),
        }],
        trial: None,
    };
    assert_eq!(
        q.resolved_bindings_digest,
        selected_bindings_digest(&resolved, &q.selections).unwrap()
    );
    assert_eq!(receipt.request_digest, request_digest(q));
    assert_eq!(
        receipt.terms_digest,
        terms_digest(q, &receipt.bindings, None)
    );
    assert!(receipt.plan_label.is_none());
    assert!(!q.trial && receipt.trial.is_none());
    assert!(
        bss_pricing::domain::commercial_terms::validate_stored_terms(
            q,
            &receipt.bindings,
            None,
            &receipt.terms_digest
        )
        .is_ok(),
        "the golden is a valid stored receipt"
    );
}
#[tokio::test]
async fn unique_business_identity_rejects_a_second_insert() {
    let (db, _dir, _) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let mut duplicate = a.clone();
    duplicate.id = Uuid::new_v4();
    let mut receipt = wire::decode_acceptance(&duplicate.receipt_json).unwrap();
    receipt.acceptance_id = duplicate.id;
    duplicate.receipt_json = wire::encode_acceptance(&receipt).unwrap();
    assert!(
        acceptance_repo::insert(&db.conn().unwrap(), &scope, duplicate)
            .await
            .is_err()
    );
    assert_eq!(
        acceptance_repo::find_business(
            &db.conn().unwrap(),
            &scope,
            a.tenant_id,
            a.order_id,
            &a.order_version,
            a.line_id
        )
        .await
        .unwrap(),
        Some(a)
    );
}
#[tokio::test]
async fn command_scope_is_unique_and_another_caller_has_an_independent_key() {
    let (db, _dir, _) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let c = command(&a);
    commercial_command_repo::insert(&db.conn().unwrap(), &scope, c.clone())
        .await
        .unwrap();
    let mut duplicate = c.clone();
    duplicate.id = Uuid::new_v4();
    assert!(
        commercial_command_repo::insert(&db.conn().unwrap(), &scope, duplicate.clone())
            .await
            .is_err()
    );
    duplicate.caller_id = Uuid::new_v4();
    commercial_command_repo::insert(&db.conn().unwrap(), &scope, duplicate.clone())
        .await
        .unwrap();
    assert_eq!(
        commercial_command_repo::find_scope(
            &db.conn().unwrap(),
            &scope,
            &commercial_command_repo::CommandScope::from(&c)
        )
        .await
        .unwrap(),
        Some(c)
    );
    assert_eq!(
        commercial_command_repo::find_scope(
            &db.conn().unwrap(),
            &scope,
            &commercial_command_repo::CommandScope::from(&duplicate)
        )
        .await
        .unwrap(),
        Some(duplicate)
    );
}
#[tokio::test]
async fn every_lookup_and_insert_enforces_tenant_scope() {
    let (db, _dir, _) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let h = held(&a);
    hold_repo::insert(&db.conn().unwrap(), &scope, h.clone())
        .await
        .unwrap();
    let c = command(&a);
    commercial_command_repo::insert(&db.conn().unwrap(), &scope, c.clone())
        .await
        .unwrap();
    let foreign = Uuid::new_v4();
    let denied = AccessScope::for_tenant(foreign);
    assert!(
        acceptance_repo::find(&db.conn().unwrap(), &denied, a.tenant_id, a.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        acceptance_repo::find(&db.conn().unwrap(), &scope, foreign, a.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        acceptance_repo::find_business(
            &db.conn().unwrap(),
            &denied,
            a.tenant_id,
            a.order_id,
            &a.order_version,
            a.line_id
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        hold_repo::find_acceptance(&db.conn().unwrap(), &denied, a.tenant_id, a.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        commercial_command_repo::find_scope(
            &db.conn().unwrap(),
            &denied,
            &commercial_command_repo::CommandScope::from(&c)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        acceptance_repo::insert(&db.conn().unwrap(), &denied, a)
            .await
            .is_err()
    );
    assert!(
        hold_repo::insert(&db.conn().unwrap(), &denied, h)
            .await
            .is_err()
    );
    assert!(
        commercial_command_repo::insert(&db.conn().unwrap(), &denied, c)
            .await
            .is_err()
    );
}
#[tokio::test]
async fn racing_business_inserts_reread_one_committed_winner() {
    let (db, _dir, dsn) = database().await;
    let other = pool(&dsn).await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    let mut receipt = wire::decode_acceptance(&a.receipt_json).unwrap();
    receipt.acceptance_id = Uuid::new_v4();
    let b = acceptance_repo::from_receipt(&receipt, a.created_by).unwrap();
    let barrier = tokio::sync::Barrier::new(2);
    let first = async {
        barrier.wait().await;
        acceptance_repo::insert_or_get(&db.conn().unwrap(), &scope, a.clone())
            .await
            .unwrap()
    };
    let second = async {
        barrier.wait().await;
        acceptance_repo::insert_or_get(&other.conn().unwrap(), &scope, b)
            .await
            .unwrap()
    };
    let (left, right) = tokio::join!(first, second);
    assert_eq!(left, right);
    assert_eq!(
        acceptance_repo::find_business(
            &db.conn().unwrap(),
            &scope,
            a.tenant_id,
            a.order_id,
            &a.order_version,
            a.line_id
        )
        .await
        .unwrap(),
        Some(left)
    );
    let mut changed = receipt;
    changed.request_digest = [0xff; 32];
    assert!(
        acceptance_repo::insert_or_get(
            &db.conn().unwrap(),
            &scope,
            acceptance_repo::from_receipt(&changed, a.created_by).unwrap()
        )
        .await
        .is_err()
    );
}
#[tokio::test]
async fn fresh_pool_reads_committed_acceptance_hold_and_command_byte_identically() {
    let (db, _dir, dsn) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let h = held(&a);
    hold_repo::insert(&db.conn().unwrap(), &scope, h.clone())
        .await
        .unwrap();
    let c = command(&a);
    commercial_command_repo::insert(&db.conn().unwrap(), &scope, c.clone())
        .await
        .unwrap();
    drop(db);
    let reopened = pool(&dsn).await;
    assert_eq!(
        acceptance_repo::find(&reopened.conn().unwrap(), &scope, a.tenant_id, a.id)
            .await
            .unwrap(),
        Some(a.clone())
    );
    assert_eq!(
        hold_repo::find_acceptance(&reopened.conn().unwrap(), &scope, a.tenant_id, a.id)
            .await
            .unwrap(),
        Some(h.clone())
    );
    assert_eq!(
        wire::encode_hold(&wire::decode_hold(&h.receipt_json).unwrap()).unwrap(),
        h.receipt_json
    );
    assert_eq!(
        commercial_command_repo::find_scope(
            &reopened.conn().unwrap(),
            &scope,
            &commercial_command_repo::CommandScope::from(&c)
        )
        .await
        .unwrap(),
        Some(c)
    );
}
#[tokio::test]
async fn holds_are_unique_and_receipt_foreign_keys_are_tenant_qualified() {
    let (db, _dir, _) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let h = held(&a);
    hold_repo::insert(&db.conn().unwrap(), &scope, h.clone())
        .await
        .unwrap();
    assert!(
        hold_repo::insert(&db.conn().unwrap(), &scope, held(&a))
            .await
            .is_err()
    );
    let foreign = Uuid::new_v4();
    let foreign_scope = AccessScope::for_tenant(foreign);
    let mut wrong = held(&a);
    wrong.tenant_id = foreign;
    assert!(
        hold_repo::insert(&db.conn().unwrap(), &foreign_scope, wrong)
            .await
            .is_err()
    );
    let mut c = command(&a);
    c.tenant_id = foreign;
    assert!(
        commercial_command_repo::insert(&db.conn().unwrap(), &foreign_scope, c)
            .await
            .is_err()
    );
    let mut c = command(&a);
    c.operation = "hold".into();
    c.receipt_kind = "hold".into();
    c.receipt_id = h.id;
    c.acceptance_id = None;
    c.hold_id = Some(h.id);
    commercial_command_repo::insert(&db.conn().unwrap(), &scope, c.clone())
        .await
        .unwrap();
    c.id = Uuid::new_v4();
    c.tenant_id = foreign;
    assert!(
        commercial_command_repo::insert(&db.conn().unwrap(), &foreign_scope, c)
            .await
            .is_err()
    );
}

#[test]
fn versioned_decode_refuses_lossy_or_ambiguous_wire_values() {
    let raw = include_str!("commercial_receipts/acceptance-v1.json");
    for bad in [
        raw.replacen(
            "\"schema_version\":\"1\",",
            "\"schema_version\":\"1\",\"schema_version\":\"1\",",
            1,
        ),
        raw.replace(
            "\"billing_terms\":{\"schema_version\":\"1\"",
            "\"billing_terms\":{\"schema_version\":\"2\"",
        ),
        raw.replace("\"quantity\":\"1\"", "\"quantity\":1.0"),
        raw.replace(
            "\"quantity\":\"1\"",
            "\"quantity\":\"1.00000000000000000000000000001\"",
        ),
        raw.replace("\"quantity\":\"1\"", "\"quantity\":\"1e0\""),
        raw.replace(
            "\"order_version\":\"18446744073709551615\"",
            "\"order_version\":\"18446744073709551616\"",
        ),
        raw.replace(".123456789Z", ".123456789+00:00"),
        raw.replace("\"dimension_key\":\"region\",", ""),
        raw.replace(
            "\"quantity\":\"1\"",
            "\"quantity\":\"1\",\"quantity\":\"2\"",
        ),
        raw.replace(
            "\"quantity\":\"1\"",
            "\"quantity\":\"1\",\"future_addition\":true",
        ),
    ] {
        assert!(wire::decode_acceptance(&bad).is_err(), "{bad}");
    }
    let good = wire::decode_acceptance(raw).unwrap();
    let again = wire::decode_acceptance(&wire::encode_acceptance(&good).unwrap()).unwrap();
    assert_eq!(again, good);
}

/// A stored receipt's price carries its own currency spec, so a scale over 28, a scale past a `u8`,
/// a missing scale and a price currency the spec refuses make the receipt unreadable, in an
/// acceptance and in a hold alike.
#[test]
fn both_decoders_refuse_a_receipt_whose_currency_spec_is_invalid() {
    use bss_pricing_sdk::acceptance::HeldBindings;
    let acceptance = include_str!("commercial_receipts/acceptance-v1.json");
    let receipt = wire::decode_acceptance(acceptance).unwrap();
    let hold = wire::encode_hold(&HeldBindings {
        hold_id: Uuid::from_u128(7),
        acceptance_id: receipt.acceptance_id,
        terms_digest: receipt.terms_digest,
        activation_at: receipt.query.start_at,
        bindings: receipt.bindings,
    })
    .unwrap();
    assert!(
        wire::decode_hold(&hold).is_ok(),
        "the hold reads as written"
    );
    for (written, bad) in [
        ("\"currency_scale\":\"2\"", "\"currency_scale\":\"29\""),
        ("\"currency_scale\":\"2\"", "\"currency_scale\":\"256\""),
        ("\"currency_scale\":\"2\"", "\"currency_scale\":2"),
        ("\"currency_scale\":\"2\",", ""),
        (
            "\"currency\":\"EUR\",\"currency_scale\"",
            "\"currency\":\"eur\",\"currency_scale\"",
        ),
    ] {
        let refused = acceptance.replace(written, bad);
        assert_ne!(refused, acceptance, "the acceptance carries the value");
        assert!(
            wire::decode_acceptance(&refused).is_err(),
            "the acceptance decoder refuses an invalid currency spec"
        );
        let refused = hold.replace(written, bad);
        assert_ne!(refused, hold, "the hold carries the value");
        assert!(
            wire::decode_hold(&refused).is_err(),
            "the hold decoder refuses an invalid currency spec"
        );
    }
    // A spec that does not build is a corrupt row whose cause names the price, its code and its
    // scale, so the row can be found from the log.
    let named = "price 00000000-0000-0000-0000-000000000001: currency \"EUR\" at scale 29";
    let rescaled = |raw: &str| raw.replace("\"currency_scale\":\"2\"", "\"currency_scale\":\"29\"");
    for refused in [
        wire::decode_acceptance(&rescaled(acceptance)).map(|_| ()),
        wire::decode_hold(&rescaled(&hold)).map(|_| ()),
    ] {
        let Err(bss_pricing::infra::storage::RepoError::CorruptRow(cause)) = refused else {
            panic!("a currency spec that does not build is a corrupt row");
        };
        assert!(
            cause.contains(named),
            "the cause names the price, its code and its scale"
        );
    }
}

/// Decoding never recomputes an issued digest, so a stored price scale edited without its money
/// digest still decodes, as stored; the stored-receipt check then refuses it as other money. The
/// invoice inputs have no scale of their own to edit.
#[test]
fn a_price_scale_edited_without_its_digest_is_refused() {
    use bss_pricing_sdk::acceptance::CommercialReason;
    let raw = include_str!("commercial_receipts/acceptance-v1.json");
    let issued = wire::decode_acceptance(raw).unwrap();
    let edited = raw.replace("\"currency_scale\":\"2\"", "\"currency_scale\":\"3\"");
    assert_ne!(edited, raw, "the golden stores the price scale");
    let stored = wire::decode_acceptance(&edited).unwrap();
    let (price, original) = (&stored.bindings[0].price, &issued.bindings[0].price);
    assert_eq!(price.currency.scale(), 3, "decoded as stored");
    assert_eq!(
        (price.money_digest, stored.terms_digest),
        (original.money_digest, issued.terms_digest),
        "decoding keeps the issued digests"
    );
    let refused = bss_pricing::domain::commercial_terms::validate_stored_terms(
        &stored.query,
        &stored.bindings,
        stored.trial,
        &stored.terms_digest,
    )
    .unwrap_err();
    assert_eq!(refused.reason, Some(CommercialReason::MoneyDigestMismatch));
    assert!(
        wire::decode_acceptance(&raw.replace(
            "\"timing\":\"arrears\",",
            "\"timing\":\"arrears\",\"currency_scale\":\"2\","
        ))
        .is_err(),
        "an invoice scale is an unknown field"
    );
}

/// The labelled twin adds only the plan label. Its request and terms digests stay the unlabelled
/// golden's, and an unknown member inside the label, or an explicit null, does not decode.
#[test]
fn labelled_v1_decodes_and_reencodes_without_changing_digests() {
    use bss_pricing_sdk::{
        acceptance::AcceptedPlanLabel,
        digest::{request_digest, terms_digest},
    };
    let raw = include_str!("commercial_receipts/acceptance-v1-labelled.json");
    let twin = include_str!("commercial_receipts/acceptance-v1.json");
    let receipt = wire::decode_acceptance(raw).unwrap();
    assert_eq!(wire::encode_acceptance(&receipt).unwrap(), raw);
    assert_eq!(
        receipt.plan_label,
        Some(AcceptedPlanLabel {
            code: "PLAN".into(),
            name: "Cloud plan".into(),
            revision_no: 1,
        })
    );
    let plain = wire::decode_acceptance(twin).unwrap();
    assert_eq!(
        (receipt.request_digest, receipt.terms_digest),
        (plain.request_digest, plain.terms_digest)
    );
    assert_eq!(receipt.request_digest, request_digest(&receipt.query));
    assert_eq!(
        receipt.terms_digest,
        terms_digest(&receipt.query, &receipt.bindings, None)
    );
    let unknown = raw.replace(
        "\"revision_no\":\"1\"",
        "\"revision_no\":\"1\",\"extra\":true",
    );
    assert!(
        wire::decode_acceptance(&unknown).is_err(),
        "an unknown member inside the label is corrupt"
    );
    let null = raw.replace(
        "\"plan_label\":{\"code\":\"PLAN\",\"name\":\"Cloud plan\",\"revision_no\":\"1\"}",
        "\"plan_label\":null",
    );
    assert_ne!(null, raw);
    assert!(
        wire::decode_acceptance(&null).is_err(),
        "an explicit null label is corrupt"
    );
}
/// D-570: a receipt with a trial decodes and re-encodes byte for byte, its digests cover the trial,
/// and a trial in any other spelling is corrupt, never dropped.
#[test]
fn a_trial_receipt_decodes_and_reencodes_and_a_malformed_trial_is_corrupt() {
    use bss_pricing::domain::commercial_terms::validate_stored_terms;
    use bss_pricing_sdk::{
        acceptance::{AcceptedTrial, CommercialReason, TrialKind},
        digest::{request_digest, terms_digest},
        read::TrialUnit,
    };
    const MEMBER: &str = r#","trial":{"kind":"free_period","unit":"day","count":"14"}"#;
    const CHOICE: &str = r#","trial":true"#;
    let raw = include_str!("commercial_receipts/acceptance-v1-trial.json");
    let twin = include_str!("commercial_receipts/acceptance-v1-labelled.json");
    let receipt = wire::decode_acceptance(raw).unwrap();
    assert_eq!(wire::encode_acceptance(&receipt).unwrap(), raw);
    let trial = AcceptedTrial {
        kind: TrialKind::FreePeriod,
        unit: TrialUnit::Day,
        count: 14,
    };
    assert_eq!((receipt.query.trial, receipt.trial), (true, Some(trial)));
    let plain = wire::decode_acceptance(twin).unwrap();
    assert_eq!((plain.query.trial, plain.trial), (false, None));
    assert_ne!(receipt.request_digest, plain.request_digest);
    assert_ne!(receipt.terms_digest, plain.terms_digest);
    assert_eq!(receipt.request_digest, request_digest(&receipt.query));
    assert_eq!(
        receipt.terms_digest,
        terms_digest(&receipt.query, &receipt.bindings, Some(trial))
    );
    let judge = |receipt: &bss_pricing_sdk::acceptance::AcceptanceReceipt| {
        validate_stored_terms(
            &receipt.query,
            &receipt.bindings,
            receipt.trial,
            &receipt.terms_digest,
        )
    };
    assert_eq!(judge(&receipt), Ok(()));
    let spelled = |from: &str, to: &str| {
        let changed = raw.replacen(from, to, 1);
        assert_ne!(changed, raw, "{from}");
        wire::decode_acceptance(&changed)
    };
    for member in [
        r#","trial":null"#,
        r#","trial":true"#,
        r#","trial":{"kind":"free_period","unit":"day"}"#,
        r#","trial":{"kind":"free_period","unit":"day","count":14}"#,
        r#","trial":{"kind":"free_period","unit":"day","count":"014"}"#,
        r#","trial":{"kind":"free_period","unit":"day","count":"-1"}"#,
        // Under no limits is zero a trial: this is the choice without one.
        r#","trial":{"kind":"free_period","unit":"day","count":"0"}"#,
        r#","trial":{"kind":"free_period","unit":"hour","count":"0"}"#,
        r#","trial":{"kind":"free_period","unit":"month","count":"1"}"#,
        r#","trial":{"kind":"discount","unit":"day","count":"14"}"#,
        r#","trial":{"kind":"free_period","unit":"day","count":"14","ends_at":"x"}"#,
    ] {
        assert!(spelled(MEMBER, member).is_err(), "{member}");
    }
    for choice in [
        r#","trial":false"#,
        r#","trial":null"#,
        r#","trial":"true""#,
    ] {
        assert!(spelled(CHOICE, choice).is_err(), "{choice}");
    }
    // Half of the pair does not decode, so no read and no replay answers it.
    for half in [MEMBER, CHOICE] {
        let refused = spelled(half, "").unwrap_err().to_string();
        assert!(
            refused.contains("query.trial and trial disagree"),
            "{half}: {refused}"
        );
    }
    // Each decodes, and its digest says that the stored row is corrupt.
    for (from, to) in [
        (r#""count":"14""#, r#""count":"15""#),
        (r#""unit":"day""#, r#""unit":"hour""#),
    ] {
        let edited = spelled(from, to).unwrap();
        assert_eq!(
            judge(&edited).unwrap_err().reason,
            Some(CommercialReason::AcceptanceMismatch),
            "{from}"
        );
    }
    // The pair is judged on its own too: a digest recomputed over half of it does not save it.
    let mut half = receipt;
    half.trial = None;
    half.terms_digest = terms_digest(&half.query, &half.bindings, None);
    assert_eq!(
        judge(&half).unwrap_err().reason,
        Some(CommercialReason::AcceptanceMismatch)
    );
}
/// D-570: a trial in hours is stored in hours and read back in hours. The golden receipt has a trial
/// in days, so it does not show how the encoder writes the other unit.
#[test]
fn a_trial_in_hours_is_stored_and_read_back_in_hours() {
    use bss_pricing_sdk::{
        acceptance::{AcceptedTrial, TrialKind},
        digest::terms_digest,
        read::TrialUnit,
    };
    let raw = include_str!("commercial_receipts/acceptance-v1-trial.json");
    let mut receipt = wire::decode_acceptance(raw).unwrap();
    receipt.trial = Some(AcceptedTrial {
        kind: TrialKind::FreePeriod,
        unit: TrialUnit::Hour,
        count: 72,
    });
    receipt.terms_digest = terms_digest(&receipt.query, &receipt.bindings, receipt.trial);
    let stored = wire::encode_acceptance(&receipt).unwrap();
    let document: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        document["receipt"]["trial"],
        serde_json::json!({"kind": "free_period", "unit": "hour", "count": "72"})
    );
    assert_eq!(wire::decode_acceptance(&stored).unwrap(), receipt);
}
/// D-570: how long a trial may be is a rule for its author. A reader takes the length as issued, so
/// a build from before wider limits still reads the receipts issued after them.
#[test]
fn a_trial_longer_than_todays_limits_is_read_as_issued() {
    use bss_pricing::domain::{commercial_terms::validate_stored_terms, trial};
    use bss_pricing_sdk::{
        acceptance::{AcceptedTrial, TrialKind},
        digest::terms_digest,
        read::TrialUnit,
    };
    let raw = include_str!("commercial_receipts/acceptance-v1-trial.json");
    let mut receipt = wire::decode_acceptance(raw).unwrap();
    for (unit, count) in [
        (TrialUnit::Day, trial::MAX_DAYS + 1),
        (TrialUnit::Hour, trial::MAX_HOURS + 1),
    ] {
        receipt.trial = Some(AcceptedTrial {
            kind: TrialKind::FreePeriod,
            unit,
            count,
        });
        receipt.terms_digest = terms_digest(&receipt.query, &receipt.bindings, receipt.trial);
        let stored = wire::encode_acceptance(&receipt).unwrap();
        assert_eq!(wire::decode_acceptance(&stored).unwrap(), receipt);
        assert_eq!(
            validate_stored_terms(
                &receipt.query,
                &receipt.bindings,
                receipt.trial,
                &receipt.terms_digest,
            ),
            Ok(()),
            "{count} {unit:?}"
        );
    }
}
#[tokio::test]
async fn labelled_receipt_bytes_survive_the_repository() {
    let (db, _dir, _) = database().await;
    let a = commercial_support::labelled_row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let stored = acceptance_repo::find(&db.conn().unwrap(), &scope, a.tenant_id, a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.receipt_json, a.receipt_json);
    assert_eq!(
        stored.receipt_json,
        include_str!("commercial_receipts/acceptance-v1-labelled.json")
    );
}

proptest::proptest! {
    #[test]
    fn decoders_do_not_panic(raw in "\\PC{0,80}") {
        match bss_pricing::infra::commercial_terms::wire::decode_acceptance(&raw) {
            Ok(_) | Err(_) => {}
        }
        match bss_pricing::infra::commercial_terms::wire::decode_hold(&raw) {
            Ok(_) | Err(_) => {}
        }
    }
}
#[tokio::test]
async fn hold_and_command_rereads_preserve_winners_and_refuse_changed_intent() {
    let (db, _dir, _) = database().await;
    let a = row();
    let scope = AccessScope::for_tenant(a.tenant_id);
    acceptance_repo::insert(&db.conn().unwrap(), &scope, a.clone())
        .await
        .unwrap();
    let h = held(&a);
    assert_eq!(
        hold_repo::insert_or_get(&db.conn().unwrap(), &scope, h.clone())
            .await
            .unwrap(),
        h
    );
    assert_eq!(
        hold_repo::insert_or_get(&db.conn().unwrap(), &scope, held(&a))
            .await
            .unwrap(),
        h
    );
    let mut receipt = wire::decode_hold(&h.receipt_json).unwrap();
    receipt.hold_id = Uuid::new_v4();
    receipt.activation_at += time::Duration::minutes(1);
    let changed = hold_repo::from_receipt(
        a.tenant_id,
        &receipt,
        a.created_by,
        wire::decode_acceptance(&a.receipt_json)
            .unwrap()
            .accepted_at,
    )
    .unwrap();
    assert!(
        hold_repo::insert_or_get(&db.conn().unwrap(), &scope, changed)
            .await
            .is_err()
    );
    let c = command(&a);
    assert_eq!(
        commercial_command_repo::insert_or_get(&db.conn().unwrap(), &scope, c.clone())
            .await
            .unwrap(),
        c
    );
    let mut retry = c.clone();
    retry.id = Uuid::new_v4();
    assert_eq!(
        commercial_command_repo::insert_or_get(&db.conn().unwrap(), &scope, retry.clone())
            .await
            .unwrap(),
        c
    );
    retry.request_digest = "ff".repeat(32);
    assert!(
        commercial_command_repo::insert_or_get(&db.conn().unwrap(), &scope, retry)
            .await
            .is_err()
    );
}

#[path = "acceptance_boundary/mod.rs"]
mod boundary;

mod acceptance_support;
mod plan_support;
mod seam_support;
use acceptance_support::AcceptanceFixture;
use bss_pricing_sdk::acceptance::SellabilityV1;

/// The hold-policy read writes nothing: no receipt, command or audit row (D-569).
#[tokio::test]
async fn hold_policy_read_writes_nothing() {
    let f = AcceptanceFixture::new().await;
    let before = f.counts().await;
    let policy = bss_pricing::config::SellerHoldPolicy {
        version: std::num::NonZeroU64::new(7).unwrap(),
        duration_seconds: std::num::NonZeroU32::new(3600).unwrap(),
    };
    let answer = f.service(policy).hold_policy(&f.ctx, None).await.unwrap();
    assert_eq!((answer.version, answer.duration_seconds), (7, 3600));
    assert_eq!(f.counts().await, before);
}

#[tokio::test]
async fn acceptance_retry_does_not_refresh_the_deadline() {
    let f = AcceptanceFixture::new().await;
    let first = f
        .sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap();
    f.clock.advance(time::Duration::hours(25));
    let replay = f
        .sellability
        .check(&f.ctx, f.query.clone(), f.meta.clone())
        .await
        .unwrap();
    assert_eq!(replay.acceptance_id, first.acceptance_id);
    assert_eq!(replay.hold_until, first.hold_until);
    let mut changed = f.query.clone();
    changed.quantity = "2".parse().unwrap();
    let changed = f
        .sellability
        .check(&f.ctx, changed, f.meta.clone())
        .await
        .unwrap_err();
    assert_eq!(
        bss_pricing::infra::commercial_terms::errors::commercial_reason(&changed).as_deref(),
        Some("IdempotencyConflict"),
        "{changed:?}"
    );
}
mod acceptance_transaction;

/// A restart test drops this runtime to cancel all old outbox work before reopening storage.
fn restart_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
