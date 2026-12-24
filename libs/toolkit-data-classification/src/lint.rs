//! Finds misprints in one schema document.

use serde_json::{Map, Value};

use crate::schema::malformed_keywords;
use crate::{
    Issue, IssueKind, KEYWORD, REDACTED, SchemaClassification, is_mark_among_properties,
    join_pointer, parse_mark,
};

/// Keywords whose value is a map of names to schemas.
const SCHEMA_MAPS: [&str; 6] = [
    "properties",
    "patternProperties",
    "definitions",
    "$defs",
    "dependencies",
    "dependentSchemas",
];

/// Keywords whose value is a schema or a list of schemas.
const SCHEMAS: [&str; 16] = [
    "additionalItems",
    "additionalProperties",
    "allOf",
    "anyOf",
    "contains",
    "contentSchema",
    "else",
    "if",
    "items",
    "not",
    "oneOf",
    "prefixItems",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

/// [`KEYWORD`] and its likely short forms, normalized.
const KEYWORD_FORMS: [&str; 3] = [
    "xcfdataclassification",
    "xdataclassification",
    "dataclassification",
];

/// The prefix of the keywords of the platform.
const PLATFORM_PREFIX: &str = "x-cf-";

/// How similar a keyword must be to count as a misprint.
const MISPRINT_SIMILARITY: f64 = 0.8;

/// Finds misspelled keywords, invalid marks, and marks that can get lost, in a
/// schema document as it is written.
///
/// Run it on schemas that are written by hand. For a GTS type, run it on the
/// document before GTS resolves it: a mark that got lost cannot be found later,
/// and its field is then public.
#[must_use]
pub fn lint_schema(schema: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    let classification = SchemaClassification::new(schema.clone());
    lint_node(&classification, classification.schema(), "", &mut issues);
    issues
}

fn lint_node(
    classification: &SchemaClassification,
    schema: &Value,
    location: &str,
    issues: &mut Vec<Issue>,
) {
    let node = match schema {
        Value::Object(node) => node,
        Value::Bool(_) => return,
        _ => {
            issues.push(Issue {
                location: location.to_owned(),
                kind: IssueKind::NotASchema(schema.to_string()),
            });
            return;
        }
    };
    lint_marks(node, location, issues);
    let has_value = node.get("default").is_some_and(|default| {
        let hidden = classification.hidden_in_default(schema, default);
        !hidden.iter().all(is_empty)
    });
    if has_value {
        issues.push(Issue {
            location: location.to_owned(),
            kind: IssueKind::DefaultWithValue,
        });
    }
    for (keyword, value) in node {
        let location = join_pointer(location, keyword);
        match value {
            Value::Object(schemas) if SCHEMA_MAPS.contains(&keyword.as_str()) => {
                // In `dependencies`, a list has names of properties.
                for (name, schema) in schemas.iter().filter(|(name, schema)| {
                    let is_ignored = match keyword.as_str() {
                        "dependencies" => schema.is_array(),
                        "properties" => is_misplaced_mark(name, schema),
                        _ => false,
                    };
                    !is_ignored
                }) {
                    lint_node(
                        classification,
                        schema,
                        &join_pointer(&location, name),
                        issues,
                    );
                }
            }
            Value::Array(schemas) if SCHEMAS.contains(&keyword.as_str()) => {
                for (index, schema) in schemas.iter().enumerate() {
                    lint_node(
                        classification,
                        schema,
                        &join_pointer(&location, &index.to_string()),
                        issues,
                    );
                }
            }
            _ if SCHEMAS.contains(&keyword.as_str()) => {
                lint_node(classification, value, &location, issues);
            }
            _ => {}
        }
    }
}

fn lint_marks(node: &Map<String, Value>, location: &str, issues: &mut Vec<Issue>) {
    let mut report = |kind| {
        issues.push(Issue {
            location: location.to_owned(),
            kind,
        });
    };
    if let Some(mark) = node.get(KEYWORD) {
        if let Err(found) = parse_mark(mark) {
            report(IssueKind::InvalidMark(found));
        }
        if node.contains_key("$ref") {
            report(IssueKind::BesideRef);
        }
    }
    for keyword in malformed_keywords(node) {
        report(IssueKind::MalformedKeyword(keyword.to_owned()));
    }
    for keyword in node.keys().filter(|keyword| *keyword != KEYWORD) {
        if is_misprint(keyword) {
            report(IssueKind::MisspelledKeyword(keyword.clone()));
        } else if is_unknown_platform_keyword(keyword) {
            report(IssueKind::UnknownKeyword(keyword.clone()));
        }
    }
    let properties = node.get("properties").and_then(Value::as_object);
    for (name, entry) in properties.into_iter().flatten() {
        if (name == KEYWORD || is_misprint(name)) && is_mark_among_properties(entry) {
            report(IssueKind::MarkAmongProperties(name.clone()));
        }
    }
}

/// Whether an entry of `properties` is a class that must stand next to `properties`.
pub fn is_misplaced_mark(name: &str, schema: &Value) -> bool {
    (name == KEYWORD || is_misprint(name)) && is_mark_among_properties(schema)
}

/// Whether a default says nothing about a person: a value such as `""`, `0`, or `[]`.
fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => matches!(text.as_str(), "" | REDACTED),
        Value::Array(items) => items.iter().all(is_empty),
        Value::Object(map) => map.values().all(is_empty),
    }
}

/// Whether the keyword belongs to the platform, but is neither [`KEYWORD`] nor a
/// misprint of it.
pub fn is_unknown_platform_keyword(keyword: &str) -> bool {
    let normalized = keyword.to_ascii_lowercase().replace('_', "-");
    normalized.starts_with(PLATFORM_PREFIX) && keyword != KEYWORD && !is_misprint(keyword)
}

/// Whether the keyword looks like [`KEYWORD`] but is written differently.
pub fn is_misprint(keyword: &str) -> bool {
    if keyword == KEYWORD {
        return false;
    }
    let normalized: String = keyword
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    KEYWORD_FORMS
        .iter()
        .any(|form| strsim::normalized_levenshtein(&normalized, form) >= MISPRINT_SIMILARITY)
}
