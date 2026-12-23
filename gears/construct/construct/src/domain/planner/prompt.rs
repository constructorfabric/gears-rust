use construct_sdk::gts::record_type_schema;
use construct_sdk::linked_schema::Owner;
use serde_json::Value;
use toolkit_macros::domain_model;

use super::agent::{AgentMessage, SCREEN_TEXT_CONFIDENCE};
use super::catalog::Catalog;
use crate::domain::record_intake::ReceivedRecord;

const INSTRUCTIONS: &str = include_str!("instructions.md");
const KINDS_PLACEHOLDER: &str = "{kinds}";
const LINKS_PLACEHOLDER: &str = "{links}";
const SCREEN_CONFIDENCE_PLACEHOLDER: &str = "{screen_confidence}";
const NOT_BLANK: &str = "\\S";

/// Why a record cannot be shown to the model.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnusableRecord {
    /// No record type Construct takes has the record's type id.
    UnknownType,
    /// The record type's schema does not parse or has no payload schema.
    NoPayloadSchema,
    /// The record has no payload.
    NoPayload,
}

impl UnusableRecord {
    /// The name the planner logs.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::UnknownType => "unknown_record_type",
            Self::NoPayloadSchema => "no_payload_schema",
            Self::NoPayload => "no_payload",
        }
    }
}

/// The planner's instructions, with every node kind and link kind of the profile schema and the form of its values,
/// and the confidence of a screen text's steps.
///
/// @cpt-dod:cpt-cf-construct-dod-planner-prompt:p1
#[must_use]
pub fn instructions(catalog: &Catalog) -> String {
    let kinds = catalog
        .kind_names()
        .filter_map(|name| catalog.kind(name))
        .map(|spec| {
            let kind = spec.kind();
            let owner = match &kind.owner {
                Owner::Root => "owned by the person".to_owned(),
                Owner::Kinds(owners) => format!("owned by a node of: {}", owners.join(", ")),
            };
            let one = if kind.single { ", only one" } else { "" };
            format!(
                "- {} ({owner}{one}): {} Value: {} Two with the same `{}` are the same.",
                kind.name,
                kind.description,
                form(spec.schema()),
                kind.key
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let links = catalog
        .link_names()
        .filter_map(|name| catalog.link(name))
        .map(|spec| {
            let kind = spec.kind();
            let fields = if kind.fields.is_empty() {
                String::new()
            } else {
                format!(" Fields: {}", form(spec.schema()))
            };
            format!(
                "- {}: from {} to {}. {}{fields}",
                kind.name,
                kind.from.join(" | "),
                kind.to.join(" | "),
                kind.description
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    INSTRUCTIONS
        .replace(KINDS_PLACEHOLDER, &kinds)
        .replace(LINKS_PLACEHOLDER, &links)
        .replace(
            SCREEN_CONFIDENCE_PLACEHOLDER,
            &SCREEN_TEXT_CONFIDENCE.to_string(),
        )
}

/// The record and the numbered profile as the model gets them, marked as data, with no field named `id` or `*_id`.
/// The data holds no `<` or `>`, so it cannot close its block or open another.
///
/// # Errors
///
/// [`UnusableRecord`] when the record's type or payload cannot be shown.
pub fn record_input(
    record: &ReceivedRecord,
    numbered_profile: &str,
) -> Result<String, UnusableRecord> {
    let schema = record_type_schema(&record.envelope.type_id).ok_or(UnusableRecord::UnknownType)?;
    let payload_schema = schema
        .pointer("/allOf/1/properties/payload")
        .ok_or(UnusableRecord::NoPayloadSchema)?;
    let payload = record
        .record
        .get("payload")
        .ok_or(UnusableRecord::NoPayload)?;
    let kind = schema
        .get("description")
        .and_then(Value::as_str)
        .and_then(|description| description.split(". ").next())
        .unwrap_or("A record");
    let profile = if numbered_profile.is_empty() {
        "(empty)"
    } else {
        numbered_profile
    };
    Ok(format!(
        "<record>\nType: {kind}.\nPayload schema: {}\nPayload: {}\n</record>\n\n<profile>\n{}\n</profile>",
        as_data(&schema_without_ids(payload_schema).to_string()),
        as_data(&without_ids(payload).to_string()),
        as_data(profile)
    ))
}

/// What the subject told an agent and the recent conversation, with the numbered profile, as the model gets them,
/// marked as data. Both texts are JSON strings, so neither can close its block or open another.
#[must_use]
pub fn message_input(message: &AgentMessage, numbered_profile: &str) -> String {
    let profile = if numbered_profile.is_empty() {
        "(empty)"
    } else {
        numbered_profile
    };
    let conversation = if message.conversation.trim().is_empty() {
        "(none)".to_owned()
    } else {
        Value::from(message.conversation.as_str()).to_string()
    };
    format!(
        "<message>\nThe person said: {}\nRecent conversation: {}\n</message>\n\n<profile>\n{}\n</profile>",
        as_data(&Value::from(message.message.as_str()).to_string()),
        as_data(&conversation),
        as_data(profile)
    )
}

/// `text` with each `<` and `>` written as its JSON escape. Every one of them is inside a JSON string, where the escape
/// means the same character.
fn as_data(text: &str) -> String {
    text.replace('<', "\\u003c").replace('>', "\\u003e")
}

fn is_id(name: &str) -> bool {
    name == "id" || name.ends_with("_id")
}

fn without_ids(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(name, _)| !is_id(name))
                .map(|(name, field)| (name.clone(), without_ids(field)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_ids).collect()),
        other => other.clone(),
    }
}

fn schema_without_ids(schema: &Value) -> Value {
    let Value::Object(keywords) = schema else {
        return schema.clone();
    };
    Value::Object(
        keywords
            .iter()
            .map(|(keyword, value)| {
                let value = match (keyword.as_str(), value) {
                    ("properties", Value::Object(properties)) => Value::Object(
                        properties
                            .iter()
                            .filter(|(name, _)| !is_id(name))
                            .map(|(name, property)| (name.clone(), schema_without_ids(property)))
                            .collect(),
                    ),
                    ("required", Value::Array(names)) => Value::Array(
                        names
                            .iter()
                            .filter(|name| name.as_str().is_none_or(|name| !is_id(name)))
                            .cloned()
                            .collect(),
                    ),
                    (_, value) => schema_without_ids(value),
                };
                (keyword.clone(), value)
            })
            .collect(),
    )
}

fn form(schema: &Value) -> String {
    let base = if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        values
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" | ")
    } else {
        match schema.get("type").and_then(Value::as_str) {
            Some("object") => object_form(schema),
            Some("integer") => "integer".to_owned(),
            Some("number") => "number".to_owned(),
            Some("boolean") => "true or false".to_owned(),
            _ if schema.get("format").and_then(Value::as_str) == Some("uri") => "URL".to_owned(),
            _ => match schema.get("pattern").and_then(Value::as_str) {
                Some(pattern) if pattern != NOT_BLANK && schema.get("description").is_none() => {
                    format!("text matching {pattern}")
                }
                _ => "text".to_owned(),
            },
        }
    };
    match schema.get("description").and_then(Value::as_str) {
        Some(description) => format!("{base} ({description})"),
        None => base,
    }
}

fn object_form(schema: &Value) -> String {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let fields = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            let mut fields: Vec<(&String, &Value)> = properties.iter().collect();
            fields.sort_by_key(|(name, _)| *name);
            fields
                .into_iter()
                .map(|(name, field)| {
                    let marker = if required.contains(&name.as_str()) {
                        " (required)"
                    } else {
                        ""
                    };
                    format!("{name}{marker}: {}", form(field))
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    format!("{{{fields}}}")
}
