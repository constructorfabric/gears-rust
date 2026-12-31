//! Validation of a payload against the schema of the task type.
//!
//! The schema comes from the registry and is untrusted: it is used only to
//! validate, references to other documents are not followed, and a schema
//! that cannot be compiled refuses the request instead of being skipped.

use serde_json::{Map, Value, json};
use toolkit_macros::domain_model;

/// A payload the schema refuses.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadViolation {
    /// JSON pointer of the refused value inside the payload; empty for the
    /// payload itself.
    pub pointer: String,
    /// What the schema says.
    pub problem: String,
}

/// Collects what the type's schema says about one payload (`input`,
/// `output` or `context`), across `allOf` branches.
fn collect(schema: &Value, part: &str, depth: u8, found: &mut Vec<Value>) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(sub) = object.get("properties").and_then(|p| p.get(part)) {
        found.push(sub.clone());
    }
    if depth == 0 {
        return;
    }
    if let Some(branches) = object.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            collect(branch, part, depth - 1, found);
        }
    }
}

/// The schema of one payload of a task type; `None` when the type says
/// nothing about it.
#[must_use]
pub fn payload_schema(type_schema: &Value, part: &str) -> Option<Value> {
    let mut found = Vec::new();
    collect(type_schema, part, 8, &mut found);
    if found.is_empty() {
        return None;
    }
    let mut schema = Map::new();
    schema.insert("allOf".to_owned(), Value::Array(found));
    // Local references of the type's schema keep working.
    for shared in ["$defs", "definitions"] {
        if let Some(definitions) = type_schema.get(shared) {
            schema.insert(shared.to_owned(), definitions.clone());
        }
    }
    Some(Value::Object(schema))
}

/// Validates one payload of a task against the type's schema.
///
/// # Errors
///
/// Returns the first violation, or a violation of the whole payload when the
/// schema itself cannot be used.
pub fn validate_payload(
    type_schema: &Value,
    part: &str,
    payload: &Value,
) -> Result<(), PayloadViolation> {
    let Some(schema) = payload_schema(type_schema, part) else {
        return Ok(());
    };
    let validator = jsonschema::validator_for(&schema).map_err(|error| PayloadViolation {
        pointer: String::new(),
        problem: format!("the {part} schema of the task type cannot be used: {error}"),
    })?;
    match validator.iter_errors(payload).next() {
        None => Ok(()),
        Some(error) => Err(PayloadViolation {
            pointer: error.instance_path().to_string(),
            problem: error.to_string(),
        }),
    }
}

/// A schema that accepts any object; the base task type declares this for
/// each payload.
#[must_use]
pub fn any_object() -> Value {
    json!({"type": "object"})
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod input_tests;
