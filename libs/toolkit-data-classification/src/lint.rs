//! Finds misprints in one schema document.

use serde_json::{Map, Value};

use crate::{
    Issue, IssueKind, IssueLocation, KEYWORD, REDACTED, SchemaClassification,
    is_mark_among_properties,
    schema::{Location, MAX_SIZE_OF_PATHS, Place},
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
///
/// If the locations of the issues need more than 64 MiB, the rest of the schema is
/// not read, and the last issue is [`IssueKind::TooManyFields`]. This needs very
/// long names.
#[must_use]
pub fn lint_schema(schema: &Value) -> Vec<Issue> {
    let mut issues = Issues::default();
    let classification = SchemaClassification::new(schema.clone());
    let root = classification.schema();
    let field = classification.field(root);
    lint_node(&classification, root, &field, &Location::Root, &mut issues);
    if issues.is_full {
        issues.list.push(Issue {
            location: IssueLocation::Schema(String::new()),
            kind: IssueKind::TooManyFields,
        });
    }
    issues.list
}

/// The issues that were found. Each one keeps its location as a text, so many
/// issues below a long name need the length of the name for each of them.
#[derive(Default)]
struct Issues {
    list: Vec<Issue>,
    size_of_locations: usize,
    /// The locations are too large, so nothing more is added.
    is_full: bool,
}

impl Issues {
    fn push(&mut self, location: &Location<'_>, kind: IssueKind) {
        if self.is_full {
            return;
        }
        let location = location.to_pointer();
        self.size_of_locations = self.size_of_locations.saturating_add(location.len());
        if self.size_of_locations > MAX_SIZE_OF_PATHS {
            self.is_full = true;
        } else {
            self.list.push(Issue {
                location: IssueLocation::Schema(location),
                kind,
            });
        }
    }
}

/// `field` is what the whole document says about the field that `schema` describes.
fn lint_node<'a>(
    classification: &'a SchemaClassification,
    schema: &'a Value,
    field: &Place<'a>,
    location: &Location<'_>,
    issues: &mut Issues,
) {
    let node = match schema {
        Value::Object(node) => node,
        Value::Bool(_) => return,
        _ => {
            issues.push(location, IssueKind::NotASchema(schema.to_string()));
            return;
        }
    };
    lint_marks(classification, node, location, issues);
    let has_value = node.get("default").is_some_and(|default| {
        let hidden = classification.hidden_in_default(field, default);
        !hidden.iter().all(is_empty)
    });
    if has_value {
        issues.push(location, IssueKind::DefaultWithValue);
    }
    for (keyword, value) in node {
        // The location is a text only in an issue. A text for each node copies a
        // long name for everything below it.
        let location = Location::Name(location, keyword);
        let lint = |issues: &mut Issues, name: &str, schema: &'a Value, location: &Location<'_>| {
            // Nothing more can be reported, so the rest of a large schema is not
            // read for nothing.
            if issues.is_full {
                return;
            }
            let part = match keyword.as_str() {
                // They describe the same field.
                "allOf" | "anyOf" | "oneOf" | "if" | "then" | "else" | "dependencies"
                | "dependentSchemas" => None,
                // A definition can be used in other places.
                "$defs" | "definitions" => Some(classification.field(schema)),
                _ => Some(classification.part(field, keyword, name, schema)),
            };
            let field = part.as_ref().unwrap_or(field);
            lint_node(classification, schema, field, location, issues);
        };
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
                    lint(issues, name, schema, &Location::Name(&location, name));
                }
            }
            Value::Array(schemas) if SCHEMAS.contains(&keyword.as_str()) => {
                for (index, schema) in schemas.iter().enumerate() {
                    let name = index.to_string();
                    lint(issues, &name, schema, &Location::Index(&location, index));
                }
            }
            _ if SCHEMAS.contains(&keyword.as_str()) => lint(issues, "", value, &location),
            _ => {}
        }
        if issues.is_full {
            return;
        }
    }
}

/// The mistakes that the redactor also knows, see
/// [`SchemaClassification::mark_issues`], and the ones that only matter in a
/// document as it is written.
fn lint_marks(
    classification: &SchemaClassification,
    node: &Map<String, Value>,
    location: &Location<'_>,
    issues: &mut Issues,
) {
    let mut kinds = classification.mark_issues(node);
    if node.contains_key(KEYWORD) && node.contains_key("$ref") {
        // After the issue of the mark itself.
        let position = usize::from(matches!(kinds.first(), Some(IssueKind::InvalidMark(_))));
        kinds.insert(position, IssueKind::BesideRef);
    }
    // Sorted: the order of a map depends on the feature `preserve_order` of
    // `serde_json`, which another crate of the build can turn on.
    let mut patterns: Vec<_> = classification.unusable_patterns(node).collect();
    patterns.sort_unstable_by_key(|(pattern, _)| *pattern);
    kinds.extend(
        patterns
            .into_iter()
            .map(|(pattern, problem)| IssueKind::UnusablePattern(pattern.clone(), problem)),
    );
    for kind in kinds {
        issues.push(location, kind);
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
