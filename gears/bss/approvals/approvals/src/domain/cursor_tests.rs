#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bss_approvals_sdk::{Order, SortField, SortKey, SourceNarrowing};
use toolkit_canonical_errors::Problem;
use uuid::Uuid;

use super::cursor::{self, DecodedCursor};
use super::query::{self, ListParams};
use crate::test_support;

fn reasons(err: &toolkit_canonical_errors::CanonicalError) -> Vec<String> {
    let problem = Problem::from_error(err).expect("problem");
    problem
        .context
        .get("field_violations")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|violation| {
            violation
                .get("reason")
                .and_then(|reason| reason.as_str())
                .map(str::to_owned)
        })
        .collect()
}

fn sample_key() -> SortKey {
    SortKey {
        submitted_at: test_support::at(5),
        id: Uuid::from_u128(7),
        escalates_at: None,
    }
}

fn sample() -> DecodedCursor {
    let mut keys = BTreeMap::new();
    keys.insert("pricing".to_owned(), Some(sample_key()));
    keys.insert("products".to_owned(), None);
    DecodedCursor {
        sort: SortField::SubmittedAt,
        order: Order::Asc,
        narrowing_hash: cursor::narrowing_hash(&SourceNarrowing::default()),
        keys,
        unavailable: Vec::new(),
    }
}

#[test]
fn the_cursor_round_trips() {
    let cursor = sample();
    let token = cursor::encode(
        cursor.sort,
        cursor.order,
        &cursor.narrowing_hash,
        &cursor.keys,
        &cursor.unavailable,
    )
    .unwrap();
    let decoded = cursor::decode(&token).unwrap();
    assert_eq!(decoded.sort, cursor.sort);
    assert_eq!(decoded.order, cursor.order);
    assert_eq!(decoded.narrowing_hash, cursor.narrowing_hash);
    assert_eq!(decoded.keys, cursor.keys);
    assert_eq!(decoded.unavailable, cursor.unavailable);
}

#[test]
fn the_default_sort_is_not_written_into_the_token_but_escalates_at_is() {
    let fields = |token: &str| -> serde_json::Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(token).unwrap()).unwrap()
    };
    let cursor = sample();
    let plain = cursor::encode(
        SortField::SubmittedAt,
        cursor.order,
        &cursor.narrowing_hash,
        &cursor.keys,
        &cursor.unavailable,
    )
    .unwrap();
    // No `sort` field, so a pod that predates the sort still accepts the token.
    assert!(fields(&plain).get("sort").is_none());
    assert_eq!(cursor::decode(&plain).unwrap().sort, SortField::SubmittedAt);

    let escalating = cursor::encode(
        SortField::EscalatesAt,
        cursor.order,
        &cursor.narrowing_hash,
        &cursor.keys,
        &cursor.unavailable,
    )
    .unwrap();
    assert_eq!(fields(&escalating)["sort"], "escalates_at");
    assert_eq!(
        cursor::decode(&escalating).unwrap().sort,
        SortField::EscalatesAt
    );
}

#[test]
fn a_different_version_is_rejected() {
    let token = cursor::encode(
        SortField::SubmittedAt,
        Order::Desc,
        "hash",
        &BTreeMap::new(),
        &[],
    )
    .unwrap();
    let mut raw: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&token).unwrap()).unwrap();
    raw["v"] = serde_json::json!(1);
    let tampered = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&raw).unwrap());
    let err = cursor::decode(&tampered).unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert_eq!(reasons(&err), vec!["INVALID_CURSOR".to_owned()]);
}

#[test]
fn tampering_is_rejected() {
    let encoded = URL_SAFE_NO_PAD.encode(b"[]");
    for token in ["!!!", encoded.as_str()] {
        let err = cursor::decode(token).unwrap_err();
        assert_eq!(err.status_code(), 400, "{token}");
        assert_eq!(reasons(&err), vec!["INVALID_CURSOR".to_owned()]);
    }
}

#[test]
fn orderby_with_a_cursor_is_order_with_cursor_before_the_token_is_read() {
    let err = query::prepare_list(&ListParams {
        cursor: Some("not-a-cursor".to_owned()),
        orderby: Some("submitted_at asc".to_owned()),
        ..ListParams::default()
    })
    .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(
        reasons(&err)
            .iter()
            .all(|reason| reason == "ORDER_WITH_CURSOR")
    );
    assert_eq!(reasons(&err).len(), 2);
}

#[test]
fn a_changed_narrowing_is_filter_mismatch() {
    let hash = cursor::narrowing_hash(&SourceNarrowing::default());
    let token = cursor::encode(
        SortField::SubmittedAt,
        Order::Asc,
        &hash,
        &BTreeMap::new(),
        &[],
    )
    .unwrap();
    let err = query::prepare_list(&ListParams {
        state: Some("pending".to_owned()),
        cursor: Some(token),
        ..ListParams::default()
    })
    .unwrap_err();
    assert_eq!(reasons(&err), vec!["FILTER_MISMATCH".to_owned()]);
}

#[test]
fn the_omitted_order_is_newest_first_and_a_bare_submitted_at_is_ascending() {
    let newest = query::prepare_list(&ListParams::default()).unwrap();
    assert_eq!(newest.order, Order::Desc);
    assert!(newest.impact);
    let oldest = query::prepare_list(&ListParams {
        limit: Some(500),
        orderby: Some("submitted_at".to_owned()),
        impact: Some(false),
        ..ListParams::default()
    })
    .unwrap();
    assert_eq!(oldest.order, Order::Asc);
    assert!(!oldest.impact);
    assert_eq!(oldest.limit, 200);
    let err = query::prepare_list(&ListParams {
        orderby: Some("id desc".to_owned()),
        ..ListParams::default()
    })
    .unwrap_err();
    assert_eq!(reasons(&err), vec!["INVALID_ORDERBY_FIELD".to_owned()]);
}

#[test]
fn a_cursor_keeps_its_order_and_starts_a_new_source_at_null() {
    let mut keys = BTreeMap::new();
    keys.insert("pricing".to_owned(), Some(sample_key()));
    keys.insert("gone".to_owned(), Some(sample_key()));
    let hash = cursor::narrowing_hash(&SourceNarrowing::default());
    let token = cursor::encode(SortField::SubmittedAt, Order::Asc, &hash, &keys, &[]).unwrap();
    let prepared = query::prepare_list(&ListParams {
        cursor: Some(token),
        ..ListParams::default()
    })
    .unwrap();
    assert_eq!(prepared.order, Order::Asc);
    assert!(!prepared.keys.contains_key("products"));
    assert!(prepared.keys["pricing"].is_some());
    assert!(prepared.keys["gone"].is_some());
}

#[test]
fn a_zero_limit_is_invalid_limit() {
    let err = query::prepare_list(&ListParams {
        limit: Some(0),
        ..ListParams::default()
    })
    .unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert_eq!(reasons(&err), vec!["INVALID_LIMIT".to_owned()]);
}

/// The narrowing hash of an empty narrowing as the inbox computed it before it took `q`: the
/// SHA-256 of `{"book_id":null,"kind":null,"ref_id":null,"state":null}`. Pinned, so a cursor minted
/// then keeps matching.
const EMPTY_NARROWING_HASH: &str =
    "2ef425833aecb29015d695ce9f7a315d4876114e5b610bc411b2cd461d6e2edd";

#[test]
fn q_is_in_the_narrowing_hash_only_when_present() {
    let plain = SourceNarrowing::default();
    assert_eq!(cursor::narrowing_hash(&plain), EMPTY_NARROWING_HASH);
    let searched = SourceNarrowing {
        q: Some("gold".to_owned()),
        ..SourceNarrowing::default()
    };
    let other = SourceNarrowing {
        q: Some("silver".to_owned()),
        ..SourceNarrowing::default()
    };
    assert_ne!(cursor::narrowing_hash(&searched), EMPTY_NARROWING_HASH);
    assert_ne!(
        cursor::narrowing_hash(&searched),
        cursor::narrowing_hash(&other)
    );
}

#[test]
fn a_cursor_minted_before_sort_and_q_decodes_as_submitted_at_and_still_matches() {
    // A token exactly as the inbox minted it before `sort`, `escalates_at` and `q`: no `sort`
    // field, keys without `escalates_at`, the hash of the narrowing without `q`.
    let raw = serde_json::json!({
        "v": 2,
        "order": "asc",
        "narrowing_hash": EMPTY_NARROWING_HASH,
        "keys": {
            "pricing": {
                "submitted_at": "1970-01-01T00:00:05Z",
                "id": "00000000-0000-0000-0000-000000000007"
            },
            "products": null
        }
    });
    let token = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&raw).unwrap());
    let decoded = cursor::decode(&token).unwrap();
    assert_eq!(decoded.sort, SortField::SubmittedAt);
    assert_eq!(decoded.keys["pricing"], Some(sample_key()));
    let prepared = query::prepare_list(&ListParams {
        cursor: Some(token),
        ..ListParams::default()
    })
    .unwrap();
    assert_eq!(prepared.sort, SortField::SubmittedAt);
    assert_eq!(prepared.order, Order::Asc);
}

#[test]
fn a_cursor_keeps_its_sort_and_an_orderby_beside_it_is_refused() {
    let hash = cursor::narrowing_hash(&SourceNarrowing::default());
    let mut keys = BTreeMap::new();
    keys.insert(
        "orders".to_owned(),
        Some(SortKey {
            escalates_at: Some(test_support::at(9)),
            ..sample_key()
        }),
    );
    let token = cursor::encode(SortField::EscalatesAt, Order::Desc, &hash, &keys, &[]).unwrap();
    let prepared = query::prepare_list(&ListParams {
        cursor: Some(token.clone()),
        ..ListParams::default()
    })
    .unwrap();
    assert_eq!(prepared.sort, SortField::EscalatesAt);
    assert_eq!(prepared.order, Order::Desc);
    assert_eq!(prepared.keys, keys);
    // A cursor cut under one sort is never read under another: as with the direction, any
    // `$orderby` beside it is refused before the token is read.
    for orderby in ["submitted_at desc", "escalates_at desc"] {
        let err = query::prepare_list(&ListParams {
            cursor: Some(token.clone()),
            orderby: Some(orderby.to_owned()),
            ..ListParams::default()
        })
        .unwrap_err();
        assert_eq!(err.status_code(), 400, "{orderby}");
        // `.all` alone holds on an empty list, so the reasons are pinned exactly: one
        // `ORDER_WITH_CURSOR` on each of the two clashing parameters, as when the token does
        // not read.
        assert_eq!(
            reasons(&err),
            vec![
                "ORDER_WITH_CURSOR".to_owned(),
                "ORDER_WITH_CURSOR".to_owned()
            ],
            "{orderby}"
        );
    }
}

#[test]
fn escalates_at_is_an_orderby_in_both_directions() {
    for (orderby, order) in [
        ("escalates_at", Order::Asc),
        ("escalates_at asc", Order::Asc),
        ("escalates_at desc", Order::Desc),
    ] {
        let prepared = query::prepare_list(&ListParams {
            orderby: Some(orderby.to_owned()),
            ..ListParams::default()
        })
        .unwrap();
        assert_eq!(prepared.sort, SortField::EscalatesAt, "{orderby}");
        assert_eq!(prepared.order, order, "{orderby}");
    }
    let default = query::prepare_list(&ListParams::default()).unwrap();
    assert_eq!(default.sort, SortField::SubmittedAt);
    let err = query::prepare_list(&ListParams {
        orderby: Some("escalates_at desc, submitted_at desc".to_owned()),
        ..ListParams::default()
    })
    .unwrap_err();
    assert_eq!(reasons(&err), vec!["INVALID_ORDERBY_FIELD".to_owned()]);
}

#[test]
fn q_is_trimmed_an_empty_one_is_absent_and_a_long_one_is_refused() {
    let q = |raw: &str| {
        query::prepare_list(&ListParams {
            q: Some(raw.to_owned()),
            ..ListParams::default()
        })
    };
    let trimmed = q("  Gold plan \t").unwrap();
    assert_eq!(trimmed.narrowing.q.as_deref(), Some("Gold plan"));
    let blank = q("   ").unwrap();
    assert_eq!(blank.narrowing.q, None);
    assert_eq!(blank.hash, EMPTY_NARROWING_HASH);
    let longest = "\u{e9}".repeat(query::MAX_Q_CHARS);
    assert_eq!(
        q(&format!(" {longest} ")).unwrap().narrowing.q,
        Some(longest.clone())
    );
    let err = q(&format!("{longest}x")).unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert_eq!(reasons(&err), vec!["INVALID_QUERY_PARAMS".to_owned()]);
}

#[test]
fn a_cursor_cut_under_one_q_is_a_filter_mismatch_under_another() {
    let searched = query::prepare_list(&ListParams {
        q: Some("gold".to_owned()),
        ..ListParams::default()
    })
    .unwrap();
    let token = cursor::encode(
        searched.sort,
        searched.order,
        &searched.hash,
        &BTreeMap::new(),
        &[],
    )
    .unwrap();
    let same = query::prepare_list(&ListParams {
        q: Some(" gold ".to_owned()),
        cursor: Some(token.clone()),
        ..ListParams::default()
    })
    .unwrap();
    assert_eq!(same.narrowing.q.as_deref(), Some("gold"));
    for other in [None, Some("silver")] {
        let err = query::prepare_list(&ListParams {
            q: other.map(str::to_owned),
            cursor: Some(token.clone()),
            ..ListParams::default()
        })
        .unwrap_err();
        assert_eq!(
            reasons(&err),
            vec!["FILTER_MISMATCH".to_owned()],
            "{other:?}"
        );
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(64))]

    #[test]
    fn a_cursor_round_trips(
        desc in proptest::bool::ANY,
        secs in -1_000_000_i64..1_000_000,
        products_key in proptest::bool::ANY,
        by_escalation in proptest::bool::ANY,
        escalates in proptest::option::of(-1_000_000_i64..1_000_000),
        down in proptest::collection::vec("[a-z]{1,6}", 0..3usize),
    ) {
        let order = if desc { Order::Desc } else { Order::Asc };
        let sort = if by_escalation { SortField::EscalatesAt } else { SortField::SubmittedAt };
        let at = time::OffsetDateTime::from_unix_timestamp(secs).unwrap();
        let escalates_at = escalates.map(|secs| time::OffsetDateTime::from_unix_timestamp(secs).unwrap());
        let mut keys = BTreeMap::new();
        keys.insert(
            "pricing".to_owned(),
            Some(SortKey {
                submitted_at: at,
                id: Uuid::from_u128(u128::from(secs.unsigned_abs())),
                escalates_at,
            }),
        );
        keys.insert(
            "products".to_owned(),
            products_key.then_some(SortKey {
                submitted_at: at,
                id: Uuid::nil(),
                escalates_at: None,
            }),
        );
        let token = cursor::encode(sort, order, "hash", &keys, &down).unwrap();
        let decoded = cursor::decode(&token).unwrap();
        proptest::prop_assert_eq!(decoded.sort, sort);
        proptest::prop_assert_eq!(decoded.order, order);
        proptest::prop_assert_eq!(decoded.narrowing_hash, "hash");
        proptest::prop_assert_eq!(decoded.keys, keys);
        proptest::prop_assert_eq!(decoded.unavailable, down);
    }

    #[test]
    fn decode_of_arbitrary_bytes_does_not_panic(raw in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..48)) {
        let token = URL_SAFE_NO_PAD.encode(&raw);
        assert!(matches!(cursor::decode(&token), Ok(_) | Err(_)));
    }
}
