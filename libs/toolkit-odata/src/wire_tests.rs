use std::str::FromStr as _;

use bigdecimal::BigDecimal;
use chrono::{NaiveDate, NaiveTime, TimeZone as _, Utc};
use uuid::Uuid;

use super::*;
use crate::ast::{CompareOperator, Expr, Value};
use crate::{CursorV1, ODataOrderBy, ODataQuery, OrderKey, SortDir};

fn id(name: &str) -> Expr {
    Expr::Identifier(name.to_owned())
}

fn val(v: Value) -> Expr {
    Expr::Value(v)
}

fn eq(l: Expr, r: Expr) -> Expr {
    Expr::Compare(Box::new(l), CompareOperator::Eq, Box::new(r))
}

fn s(v: &str) -> Expr {
    val(Value::String(v.to_owned()))
}

/// The encoded text and the AST it parses back to.
fn round_trip(expr: &Expr) -> String {
    let text = encode_filter(expr).expect("filter is representable");
    let parsed = crate::parse_filter_string(&text).expect("encoded filter parses");
    assert_eq!(parsed.as_expr(), expr, "round trip of `{text}`");
    text
}

#[test]
fn encodes_every_literal_kind() {
    let uid = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    let cases = [
        (Value::Null, "x eq null"),
        (Value::Bool(true), "x eq true"),
        (Value::Bool(false), "x eq false"),
        (
            Value::Number(BigDecimal::from_str("-12.50").unwrap()),
            "x eq -12.50",
        ),
        (Value::Number(BigDecimal::from(7)), "x eq 7"),
        (
            Value::Uuid(uid),
            "x eq 01234567-89ab-cdef-0123-456789abcdef",
        ),
        (
            Value::DateTime(Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()),
            "x eq 2026-01-02T03:04:05Z",
        ),
        (
            Value::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
            "x eq 2026-12-31",
        ),
        (
            Value::Time(NaiveTime::from_hms_milli_opt(23, 59, 1, 250).unwrap()),
            "x eq 23:59:01.250",
        ),
        (Value::String("O'Brien".to_owned()), "x eq 'O''Brien'"),
    ];
    for (value, expected) in cases {
        assert_eq!(round_trip(&eq(id("x"), val(value))), expected);
    }
}

#[test]
fn encodes_sub_second_datetime() {
    let dt = Utc.timestamp_opt(1_700_000_000, 123_000_000).unwrap();
    let text = round_trip(&eq(id("at"), val(Value::DateTime(dt))));
    assert_eq!(text, "at eq 2023-11-14T22:13:20.123Z");
}

#[test]
fn encodes_leap_second_times() {
    for text in ["at eq 23:59:60", "at eq 23:59:60.500"] {
        let parsed = crate::parse_filter_string(text).expect("the parser takes a leap second");
        assert_eq!(round_trip(parsed.as_expr()), text);
    }
}

#[test]
fn keeps_grouping_and_precedence() {
    let a = eq(id("a"), s("1"));
    let b = eq(id("b"), s("2"));
    let c = eq(id("c"), s("3"));
    let and = |l: &Expr, r: &Expr| Expr::And(Box::new(l.clone()), Box::new(r.clone()));
    let or = |l: &Expr, r: &Expr| Expr::Or(Box::new(l.clone()), Box::new(r.clone()));

    assert_eq!(
        round_trip(&and(&or(&a, &b), &c)),
        "(a eq '1' or b eq '2') and c eq '3'"
    );
    assert_eq!(
        round_trip(&or(&a, &and(&b, &c))),
        "a eq '1' or b eq '2' and c eq '3'"
    );
    assert_eq!(
        round_trip(&or(&or(&a, &b), &c)),
        "a eq '1' or b eq '2' or c eq '3'"
    );
    assert_eq!(
        round_trip(&or(&a, &or(&b, &c))),
        "a eq '1' or (b eq '2' or c eq '3')"
    );
    assert_eq!(
        round_trip(&and(&a, &and(&b, &c))),
        "a eq '1' and (b eq '2' and c eq '3')"
    );
    assert_eq!(round_trip(&!or(&a, &b)), "not (a eq '1' or b eq '2')");
}

#[test]
fn encodes_in_functions_and_property_paths() {
    let ids = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let expr = Expr::In(
        Box::new(id("id")),
        ids.iter().map(|u| val(Value::Uuid(*u))).collect(),
    )
    .and(Expr::Function(
        "contains".to_owned(),
        vec![id("name"), s("eng")],
    ))
    .and(eq(id("hierarchy/parent_id"), val(Value::Null)));
    assert_eq!(
        round_trip(&expr),
        "id in (00000000-0000-0000-0000-000000000001,00000000-0000-0000-0000-000000000002) \
         and contains(name,'eng') and hierarchy/parent_id eq null"
    );
    assert_eq!(round_trip(&Expr::In(Box::new(id("t")), vec![])), "t in ()");
}

/// A list that fits a server's length limit when written compactly also fits
/// when the encoder writes it.
#[test]
fn lists_carry_no_optional_whitespace() {
    let ids: Vec<Expr> = (0..216)
        .map(|i| val(Value::Uuid(Uuid::from_u128(i))))
        .collect();
    let text = round_trip(&Expr::In(Box::new(id("id")), ids));
    assert_eq!(text.len(), "id in ()".len() + 216 * 36 + 215);

    let call = Expr::Function("contains".to_owned(), vec![id("name"), s("a, b")]);
    assert_eq!(round_trip(&call), "contains(name,'a, b')");
}

/// Only the whole word is a keyword.
#[test]
fn identifiers_that_start_with_a_keyword_round_trip() {
    for name in [
        "notes",
        "nullable",
        "true_flag",
        "falsey",
        "order",
        "android",
        "not/flag",
        "x/not",
    ] {
        let expr = eq(id("a"), s("1")).and(eq(id(name), s("x")));
        assert_eq!(round_trip(&expr), format!("a eq '1' and {name} eq 'x'"));
    }
}

#[test]
fn rejects_what_does_not_round_trip() {
    // A logical expression as a comparison operand.
    let nested = Expr::Compare(
        Box::new(eq(id("a"), s("1"))),
        CompareOperator::Eq,
        Box::new(val(Value::Bool(true))),
    );
    // Not a property path.
    let bad_path = eq(id("a b"), s("1"));
    // The parser reads `not` before a space as the operator.
    let keyword = Expr::And(
        Box::new(eq(id("a"), s("1"))),
        Box::new(eq(id("not"), s("x"))),
    );
    let bad_function = Expr::Function("1st".to_owned(), vec![]);
    let far_year = val(Value::Date(NaiveDate::from_ymd_opt(12_000, 1, 1).unwrap()));
    for expr in [
        nested,
        bad_path,
        keyword,
        bad_function,
        eq(id("d"), far_year),
    ] {
        assert!(
            matches!(encode_filter(&expr), Err(Error::InvalidFilter(_))),
            "{expr:?} must not encode"
        );
    }
}

#[test]
fn orderby_is_empty_or_comma_separated() {
    assert_eq!(encode_orderby(&ODataOrderBy::empty()).unwrap(), None);
    let order = ODataOrderBy(vec![
        OrderKey {
            field: "name".to_owned(),
            dir: SortDir::Asc,
        },
        OrderKey {
            field: "id".to_owned(),
            dir: SortDir::Desc,
        },
    ]);
    assert_eq!(
        encode_orderby(&order).unwrap().as_deref(),
        Some("name asc,id desc")
    );

    let path = ODataOrderBy(vec![OrderKey {
        field: "hierarchy/depth".to_owned(),
        dir: SortDir::Asc,
    }]);
    assert_eq!(
        encode_orderby(&path).unwrap().as_deref(),
        Some("hierarchy/depth asc")
    );
}

#[test]
fn orderby_rejects_fields_that_are_not_property_paths() {
    for field in [
        "name desc, id",
        "a b",
        "",
        "x/",
        "/x",
        "1st",
        "na-me",
        "x,y",
    ] {
        let order = ODataOrderBy(vec![OrderKey {
            field: field.to_owned(),
            dir: SortDir::Asc,
        }]);
        assert!(
            matches!(encode_orderby(&order), Err(Error::InvalidOrderByField(f)) if f == field),
            "{field:?} must be rejected"
        );
        let query = ODataQuery::default().with_order(order);
        assert!(serde_json::to_value(&query).is_err(), "{field:?}");
    }
}

#[test]
fn query_serializes_as_the_extractor_options() {
    let query = ODataQuery::default()
        .with_filter(eq(id("type"), s("gts.x~")))
        .with_order(ODataOrderBy(vec![OrderKey {
            field: "name".to_owned(),
            dir: SortDir::Desc,
        }]))
        .with_limit(25)
        .with_select(vec!["id".to_owned(), "name".to_owned()]);
    let json = serde_json::to_value(&query).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "$filter": "type eq 'gts.x~'",
            "$orderby": "name desc",
            "limit": 25,
            "$select": "id,name",
        })
    );

    assert_eq!(
        serde_json::to_value(ODataQuery::default()).unwrap(),
        serde_json::json!({})
    );
}

#[test]
fn query_with_cursor_sends_filter_and_cursor_but_no_order() {
    let cursor = CursorV1 {
        k: vec!["k".to_owned()],
        o: SortDir::Asc,
        s: "+id".to_owned(),
        f: Some("hash".to_owned()),
        d: "fwd".to_owned(),
    };
    let query = ODataQuery::default()
        .with_filter(eq(id("a"), s("1")))
        .with_order(ODataOrderBy(vec![OrderKey {
            field: "id".to_owned(),
            dir: SortDir::Asc,
        }]))
        .with_cursor(cursor.clone());
    let json = serde_json::to_value(&query).unwrap();
    assert_eq!(json["$filter"], "a eq '1'");
    assert!(json.get("$orderby").is_none(), "{json}");
    let token = json["cursor"].as_str().unwrap();
    assert_eq!(CursorV1::decode(token).unwrap(), cursor);
}

#[test]
fn query_with_unrepresentable_filter_fails_to_serialize() {
    let query = ODataQuery::default().with_filter(eq(id("a b"), s("1")));
    assert!(serde_json::to_value(&query).is_err());
}

#[test]
fn long_chains_keep_their_groups() {
    for text in [
        "a eq 1 or b eq 2 or c eq 3",
        "a eq 1 or (b eq 2 or c eq 3)",
        "a eq 1 and b eq 2 or c eq 3 and d eq 4",
        "(a eq 1 or b eq 2) and c eq 3 and (d eq 4 and e eq 5)",
        "((a eq 1 or b eq 2) and (c eq 3 or d eq 4) or e eq 5) and f eq 6",
        "not ((a eq 1 or b eq 2) and c eq 3) or d eq 4",
    ] {
        let parsed = crate::parse_filter_string(text).unwrap();
        assert_eq!(round_trip(parsed.as_expr()), text);
    }
}

/// A chain is as deep as it is long. An overflow of the stack aborts the test process.
#[test]
fn a_chain_of_any_length_needs_little_stack() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            for join in [Expr::and, Expr::or] {
                let chain = |operators: usize| {
                    (0..operators).fold(eq(id("a"), s("0")), |left, _| {
                        join(left, eq(id("a"), s("1")))
                    })
                };
                // The most the parser accepts.
                round_trip(&chain(1000));
                // A filter built in code can be longer. It is an error, not an overflow.
                encode_filter(&chain(1500)).expect_err("the parser refuses 1500 operators");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
