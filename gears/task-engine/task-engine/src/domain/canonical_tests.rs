use serde_json::json;

use super::*;

#[test]
fn member_order_and_whitespace_do_not_matter() {
    let a: Value =
        serde_json::from_str(r#"{"b": [1, {"y": null, "x": "s"}], "a": true}"#).expect("json");
    let b: Value = serde_json::from_str(r#"{"a":true,"b":[1,{"x":"s","y":null}]}"#).expect("json");
    assert_eq!(canonical_json(&a), canonical_json(&b));
    assert_eq!(
        canonical_json(&a),
        br#"{"a":true,"b":[1,{"x":"s","y":null}]}"#
    );
}

#[test]
fn different_values_have_different_bytes() {
    assert_ne!(
        canonical_json(&json!({"a": 1})),
        canonical_json(&json!({"a": "1"}))
    );
    assert_ne!(
        canonical_json(&json!([1, 2])),
        canonical_json(&json!([2, 1]))
    );
    assert_eq!(
        canonical_json(&json!({"k\"": "\u{e9}\n"})),
        "{\"k\\\"\":\"\u{e9}\\n\"}".as_bytes()
    );
}

#[test]
fn parts_cannot_be_shifted_into_each_other() {
    assert_ne!(identity_hash(&[b"ab", b"c"]), identity_hash(&[b"a", b"bc"]));
    assert_ne!(identity_hash(&[b"abc"]), identity_hash(&[b"abc", b""]));
    assert_eq!(identity_hash(&[b"ab", b"c"]), identity_hash(&[b"ab", b"c"]));
}
