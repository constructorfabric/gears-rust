//! The tenant pricing settings this gear declares in the Settings Service.
//!
//! Each setting is one JSON document under `schemas/settings/`: the setting's own GTS type,
//! derived from the Settings Service's `setting_type.v2~` base. The document states the whole
//! setting: its key (`$id`), the fields of its value and their defaults (`value`), what an
//! administrator reads (`title`, `description`), and its scope and protection (`x-gts-traits`).
//! A value is always an object, so a setting of one text is an object of one field.
//!
//! The gear publishes the documents with its GTS manifest and calls nothing. The runtime
//! admits the manifest before any gear's `init`, and the Settings Service declares each
//! setting at its own `init`, from the document this gear carries in the process.

use std::sync::LazyLock;

use anyhow::Context as _;
use serde_json::Value;
use settings_service_sdk::SettingKey;

/// The setting type documents, one per declared setting.
const DOCUMENTS: [(&str, &str); 5] = [
    (
        "default_timing",
        include_str!("../../schemas/settings/default_timing.v1.schema.json"),
    ),
    (
        "default_gl",
        include_str!("../../schemas/settings/default_gl.v1.schema.json"),
    ),
    (
        "default_tax_category",
        include_str!("../../schemas/settings/default_tax_category.v1.schema.json"),
    ),
    (
        "invoice_line_templates",
        include_str!("../../schemas/settings/invoice_line_templates.v1.schema.json"),
    ),
    (
        "offered_currencies",
        include_str!("../../schemas/settings/offered_currencies.v1.schema.json"),
    ),
];

/// The setting types the gear publishes, each as its GTS id and its document.
///
/// The id is read from the document's `$id`, so a document is published under the key it
/// states.
///
/// # Errors
///
/// When a document is not JSON, names no `$id`, or names one that is not a GTS id: a defect
/// in this gear.
pub fn setting_types() -> anyhow::Result<Vec<(gts::GtsId, Value)>> {
    DOCUMENTS
        .iter()
        .map(|(name, text)| {
            let document: Value = serde_json::from_str(text)
                .with_context(|| format!("bss-pricing: the setting type `{name}` is not JSON"))?;
            let id = document
                .get("$id")
                .and_then(Value::as_str)
                .and_then(|id| id.strip_prefix("gts://"))
                .with_context(|| {
                    format!("bss-pricing: the setting type `{name}` names no `$id`")
                })?;
            let id = gts::GtsId::try_new(id).with_context(|| {
                format!("bss-pricing: the `$id` of the setting type `{name}` is not a GTS id")
            })?;
            Ok((id, document))
        })
        .collect()
}

/// The default the fields of a setting's `value` state, as the Settings Service puts it together:
/// each field's own `default`, a field that states none left out.
fn default_of(document: &Value) -> Value {
    let fields = document
        .pointer("/properties/value/properties")
        .and_then(Value::as_object);
    Value::Object(
        fields
            .into_iter()
            .flatten()
            .filter_map(|(field, schema)| Some((field.clone(), schema.get("default")?.clone())))
            .collect(),
    )
}

/// Each declared setting as a read names it: its key, and the default a tenant that stored
/// nothing reads, both taken from the setting's document.
///
/// # Errors
///
/// When a document does not parse or its `$id` is not a setting key: a defect in this gear.
pub fn declared_settings() -> anyhow::Result<Vec<(SettingKey, Value)>> {
    setting_types()?
        .into_iter()
        .map(|(id, document)| {
            let key = SettingKey::parse(id.as_ref())
                .with_context(|| format!("bss-pricing: `{id}` is not a setting key"))?;
            Ok((key, default_of(&document)))
        })
        .collect()
}

/// The keys of the declared settings, built once: every read of a tenant's settings asks for them.
///
/// # Errors
///
/// When a document's `$id` is not a setting key, which is a defect in this gear.
pub fn setting_keys() -> Result<&'static [SettingKey], &'static str> {
    static KEYS: LazyLock<Result<Vec<SettingKey>, String>> = LazyLock::new(|| {
        declared_settings()
            .map(|declared| declared.into_iter().map(|(key, _)| key).collect())
            .map_err(|error| format!("{error:#}"))
    });
    match &*KEYS {
        Ok(keys) => Ok(keys),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "settings_declarations_tests.rs"]
mod tests;
