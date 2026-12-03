use std::num::NonZeroUsize;

use serde_json::json;

use super::{ShapeGenerator, WeightedPicker, flat_min_bytes};

fn fields(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

/// The `data` schema `tests/golden/validation/eb-standalone-1.yaml` renders for a
/// `flat` shape with 10 fields.
fn rendered_schema_10_fields() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["f00", "f01", "f02", "f03", "f04", "f05", "f06", "f07", "f08", "f09"],
        "properties": {
            "f00": {"type": "string"},
            "f01": {"type": "integer"},
            "f02": {"type": "number"},
            "f03": {"type": "boolean"},
            "f04": {"type": "string"},
            "f05": {"type": "integer"},
            "f06": {"type": "number"},
            "f07": {"type": "boolean"},
            "f08": {"type": "string"},
            "f09": {"type": "integer"}
        }
    })
}

/// The same rendering for a `flat` shape with 3 fields.
fn rendered_schema_3_fields() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["f00", "f01", "f02"],
        "properties": {
            "f00": {"type": "string"},
            "f01": {"type": "integer"},
            "f02": {"type": "number"}
        }
    })
}

#[test]
fn a_flat_value_has_exactly_the_requested_size() {
    let minimums: Vec<usize> = [1, 3, 10, 100].map(|n| flat_min_bytes(fields(n))).to_vec();
    assert_eq!(minimums, vec![10, 28, 94, 951]);

    for n in [1, 3, 10, 100] {
        let min = flat_min_bytes(fields(n));
        for bytes in (min..=min + 2000).step_by(37) {
            let value = ShapeGenerator::flat(fields(n), bytes).unwrap().value();
            assert_eq!(
                serde_json::to_vec(&value).unwrap().len(),
                bytes,
                "fields {n}, bytes {bytes}"
            );
        }
    }
}

#[test]
fn padding_is_spread_evenly_with_the_remainder_in_f00() {
    assert_eq!(
        ShapeGenerator::flat(fields(3), 31).unwrap().value(),
        json!({"f00": "x".repeat(3), "f01": 0, "f02": 0.5})
    );
    assert_eq!(
        ShapeGenerator::flat(fields(10), 101).unwrap().value(),
        json!({
            "f00": "x".repeat(3), "f01": 0, "f02": 0.5, "f03": true,
            "f04": "xx", "f05": 0, "f06": 0.5, "f07": true,
            "f08": "xx", "f09": 0
        })
    );
}

#[test]
fn a_thousand_flat_values_pass_the_rendered_schema() {
    for (n, schema) in [
        (10, rendered_schema_10_fields()),
        (3, rendered_schema_3_fields()),
    ] {
        let validator = jsonschema::validator_for(&schema).unwrap();
        let min = flat_min_bytes(fields(n));
        for bytes in min..min + 1000 {
            let value = ShapeGenerator::flat(fields(n), bytes).unwrap().value();
            assert!(validator.is_valid(&value), "fields {n}, bytes {bytes}");
        }
    }
}

#[test]
fn an_empty_value_is_null_and_passes_its_schema() {
    let value = ShapeGenerator::empty().value();

    assert_eq!(value, serde_json::Value::Null);
    let validator = jsonschema::validator_for(&json!({"type": "null"})).unwrap();
    assert!(validator.is_valid(&value));
}

#[test]
fn a_flat_size_below_its_minimum_is_refused() {
    let refused = ShapeGenerator::flat(fields(10), 93).unwrap_err();

    assert_eq!(
        refused.to_string(),
        "phase file invalid: flat body of 93 bytes is below the 94-byte minimum for 10 fields"
    );
    assert_eq!(
        ShapeGenerator::flat(fields(10), 94).unwrap().value(),
        json!({
            "f00": "", "f01": 0, "f02": 0.5, "f03": true,
            "f04": "", "f05": 0, "f06": 0.5, "f07": true,
            "f08": "", "f09": 0
        })
    );
}

#[test]
fn smooth_weighted_round_robin_picks_four_to_one_as_a_a_b_a_a() {
    let mut four_to_one = WeightedPicker::new(vec![4, 1]);
    let mut single = WeightedPicker::new(vec![1]);

    let picks: Vec<usize> = (0..10).map(|_| four_to_one.pick()).collect();
    let single_picks: Vec<usize> = (0..3).map(|_| single.pick()).collect();

    assert_eq!(picks, vec![0, 0, 1, 0, 0, 0, 0, 1, 0, 0]);
    assert_eq!(single_picks, vec![0, 0, 0]);
}
