//! The tenant pricing settings this gear declares in the Settings Service.
//!
//! Each setting is one JSON document under `schemas/settings/`: the setting's own GTS type,
//! derived from the Settings Service's `setting_type.v2~` base. The document states the whole
//! setting: its key (`$id`), the shape of its value and its default (`payload`), what an
//! administrator reads (`title`, `description`), and its scope and protection (`x-gts-traits`).
//!
//! The gear publishes the documents with its GTS manifest and calls nothing. The runtime
//! admits the manifest before any gear's `init`, and the Settings Service declares each
//! setting from the admitted type at its own `init`.

use anyhow::Context as _;
use serde_json::Value;

/// The setting type documents, one per declared setting.
const DOCUMENTS: [(&str, &str); 8] = [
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
        "invoice_line_template_recurring",
        include_str!("../../schemas/settings/invoice_line_template_recurring.v1.schema.json"),
    ),
    (
        "invoice_line_template_usage",
        include_str!("../../schemas/settings/invoice_line_template_usage.v1.schema.json"),
    ),
    (
        "invoice_line_template_one_time",
        include_str!("../../schemas/settings/invoice_line_template_one_time.v1.schema.json"),
    ),
    (
        "invoice_line_template_bundle",
        include_str!("../../schemas/settings/invoice_line_template_bundle.v1.schema.json"),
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

#[cfg(test)]
#[path = "settings_declarations_tests.rs"]
mod tests;
