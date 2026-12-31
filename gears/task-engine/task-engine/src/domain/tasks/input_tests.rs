use serde_json::json;

use super::*;

fn type_schema() -> Value {
    json!({
        "allOf": [
            {"properties": {"input": any_object(), "output": any_object()}},
            {
                "properties": {
                    "input": {
                        "type": "object",
                        "required": ["report"],
                        "additionalProperties": false,
                        "properties": {
                            "report": {"$ref": "#/$defs/name"},
                            "pages": {"type": "integer", "minimum": 1}
                        }
                    }
                }
            }
        ],
        "$defs": {"name": {"type": "string", "minLength": 1}}
    })
}

#[test]
fn a_matching_payload_passes() {
    assert_eq!(
        validate_payload(
            &type_schema(),
            "input",
            &json!({"report": "q3", "pages": 2})
        ),
        Ok(())
    );
    // Every branch applies: the base type wants an object.
    assert!(validate_payload(&type_schema(), "output", &json!([])).is_err());
    // A payload the type says nothing about is not checked.
    assert_eq!(
        validate_payload(&type_schema(), "context", &json!(42)),
        Ok(())
    );
    assert_eq!(validate_payload(&json!(null), "input", &json!(42)), Ok(()));
}

#[test]
fn a_violation_names_the_value() {
    let error = validate_payload(
        &type_schema(),
        "input",
        &json!({"report": "q3", "pages": 0}),
    )
    .expect_err("refused");
    assert_eq!(error.pointer, "/pages");
    let error =
        validate_payload(&type_schema(), "input", &json!({"report": ""})).expect_err("refused");
    assert_eq!(error.pointer, "/report");
    let error = validate_payload(&type_schema(), "input", &json!({})).expect_err("refused");
    assert_eq!(error.pointer, "");
    assert!(error.problem.contains("report"), "{}", error.problem);
    assert!(validate_payload(&type_schema(), "input", &json!({"report": "q", "x": 1})).is_err());
}

#[test]
fn a_schema_that_cannot_be_used_refuses_the_payload() {
    let broken = json!({"properties": {"input": {"type": "no-such-type"}}});
    let error = validate_payload(&broken, "input", &json!({})).expect_err("refused");
    assert!(
        error.problem.contains("cannot be used"),
        "{}",
        error.problem
    );
    // A reference to another document is not followed.
    let remote = json!({"properties": {"input": {"$ref": "https://example.invalid/schema.json"}}});
    assert!(validate_payload(&remote, "input", &json!({})).is_err());
}
