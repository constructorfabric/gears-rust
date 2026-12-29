//! Tests for the size and canonicality guards.

use serde_json::json;

use super::{MAX_SERIALIZED_BYTES, check, check_text, parse_checked};
use crate::field;

#[test]
fn a_value_at_the_cap_passes_and_one_byte_over_is_too_large() {
    // The cap is a hard bound, not a soft one: a value one byte over is refused
    // outright so nothing above it exists to plan capacity for.
    let at_cap = json!("x".repeat(MAX_SERIALIZED_BYTES - 2)); // two quotes
    assert!(check(&at_cap).is_ok());
    let over = json!("x".repeat(MAX_SERIALIZED_BYTES - 1));
    let err = check(&over).expect_err("over the cap");
    assert_eq!(err.code, field::VALUE_TOO_LARGE);
    assert_eq!(err.field, "value");
}

#[test]
fn an_integer_within_the_double_range_is_canonical() {
    assert!(check(&json!(9_007_199_254_740_992_u64)).is_ok()); // 2^53 exactly
    assert!(check(&json!(-9_007_199_254_740_992_i64)).is_ok());
    assert!(check(&json!(42)).is_ok());
}

#[test]
fn an_integer_beyond_the_double_range_is_not_canonical() {
    let err = check(&json!(9_007_199_254_740_993_u64)).expect_err("2^53 + 1");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
    assert_eq!(err.field, "value");
    assert!(check(&json!(-9_007_199_254_740_993_i64)).is_err());
}

#[test]
fn a_nested_number_is_checked_and_its_position_named() {
    // The position matters: an administrator fixing a structured value needs
    // to know which leaf failed, not that "the value" did.
    let err = check(&json!({ "limits": [1, { "max": 9_007_199_254_740_993_u64 }] }))
        .expect_err("nested overflow");
    assert_eq!(err.field, "value/limits/1/max");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
}

#[test]
fn text_with_a_decimal_finer_than_a_double_is_not_canonical() {
    // 0.1 followed by digits a double cannot hold: parsed, it becomes 0.1 and
    // the parsed-value guard could never tell; the text guard can.
    let err = check_text(r#"{"ratio": 0.10000000000000000555}"#).expect_err("finer than a double");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
    assert!(
        err.message.contains("0.10000000000000000555"),
        "{}",
        err.message
    );
}

#[test]
fn text_with_ordinary_decimals_and_exponents_is_canonical() {
    for text in [
        r#"{"a": 0.1, "b": 1.5, "c": -2.25}"#,
        r"[1e2, 1.0, 100, 2.5E-3]",
        r#"{"note": "0.10000000000000000555 in a string is not a number"}"#,
        r#"{"escaped": "a \" quote then 9007199254740993 inside the string"}"#,
    ] {
        assert!(check_text(text).is_ok(), "{text}");
    }
}

#[test]
fn text_with_an_integer_beyond_the_double_range_is_not_canonical() {
    let err = check_text("[1, 9007199254740993]").expect_err("2^53 + 1 in text");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
}

#[test]
fn text_over_the_cap_is_too_large_before_any_number_is_read() {
    let text = format!("\"{}\"", "x".repeat(MAX_SERIALIZED_BYTES));
    assert_eq!(
        check_text(&text).expect_err("over the cap").code,
        field::VALUE_TOO_LARGE
    );
}

#[test]
fn text_with_an_integer_beyond_u64_or_spelled_as_a_decimal_is_not_canonical() {
    // Both parse to an f64 the parsed-value guard waves through: one because
    // it overflows u64, the other because of the ".0".
    for text in ["99999999999999999999", "9007199254740993.0"] {
        let err = check_text(text).expect_err(text);
        assert_eq!(err.code, field::VALUE_NOT_CANONICAL, "{text}");
    }
}

#[test]
fn a_huge_exponent_is_refused_without_being_expanded() {
    // Fourteen bytes that once asked for two gigabytes of zero padding.
    for text in ["1e-2147483647", "1e2147483647", "[1, 5e-1100000]"] {
        let err = check_text(text).expect_err(text);
        assert_eq!(err.code, field::VALUE_NOT_CANONICAL, "{text}");
    }
    // The bound sits beyond anything a double reaches, so ordinary exponents
    // are untouched on either side of it.
    assert!(check_text("[1e300, 1e-300, 2.5e-3]").is_ok());
}

#[test]
fn parse_checked_yields_the_value_or_the_guards_fault() {
    let value = parse_checked(r#"{"a": [1, 2.5, "x"]}"#).expect("ordinary JSON");
    assert_eq!(value, json!({ "a": [1, 2.5, "x"] }));
    let err = parse_checked("0.10000000000000000555").expect_err("finer than a double");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
}

#[test]
fn an_integer_is_judged_by_binary64_exactness_in_either_spelling() {
    // `1e16` is written as an exponent and read back from PostgreSQL as the
    // integer; both are one double, so both are accepted.
    for text in [
        "1e16",
        "10000000000000000",
        "1152921504606846976",
        "9007199254740992",
        "-9223372036854775808",
    ] {
        parse_checked(text).unwrap_or_else(|e| panic!("{text}: {}", e.message));
        let value: serde_json::Value = serde_json::from_str(text).expect("JSON");
        assert!(check(&value).is_ok(), "{text}");
    }
    // Neither the parsed value nor the text survives binary64.
    for text in [
        "9007199254740993",
        "12345678901234567",
        "18446744073709551615",
    ] {
        let value: serde_json::Value = serde_json::from_str(text).expect("JSON");
        let err = check(&value).expect_err(text);
        assert_eq!(err.code, field::VALUE_NOT_CANONICAL, "{text}");
        let err = parse_checked(text).expect_err(text);
        assert_eq!(err.code, field::VALUE_NOT_CANONICAL, "{text}");
    }
}

/// A literal with an exponent is stored as the double it parses to, and that
/// double comes back from PostgreSQL in its shortest digits: `2^60` written
/// `1152921504606846976e0` would come back `1152921504606847000`, another
/// number, so the spelling is refused, while the bare integer — stored as the
/// integer — and the exponent spelling of the shortest digits are accepted.
#[test]
fn an_exponent_spelling_is_judged_by_the_digits_its_double_comes_back_as() {
    let err = parse_checked("1152921504606846976e0").expect_err("comes back as other digits");
    assert_eq!(err.code, field::VALUE_NOT_CANONICAL);
    for text in ["1152921504606846976", "1152921504606847000e0"] {
        parse_checked(text).unwrap_or_else(|e| panic!("{text}: {}", e.message));
    }
}

#[test]
fn an_exponent_spelling_that_denotes_no_double_is_refused_by_the_text_check() {
    // Serde parses it to a double and the value check waves it through; the
    // literal does not denote that double.
    let text = "9.007199254740993e15";
    let value: serde_json::Value = serde_json::from_str(text).expect("JSON");
    assert!(check(&value).is_ok());
    assert_eq!(
        check_text(text).expect_err(text).code,
        field::VALUE_NOT_CANONICAL
    );
}
