//! The setting type documents: what each states, and what its `payload` admits.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{SETTING_TYPE_BASE_V2, setting_traits_schema};

use super::setting_types;

const DEFAULT_TIMING: &str = "default_timing";
const DEFAULT_GL: &str = "default_gl";
const DEFAULT_TAX_CATEGORY: &str = "default_tax_category";
const OFFERED_CURRENCIES: &str = "offered_currencies";

/// The invoice line template settings, one per SKU kind.
const TEMPLATES: [&str; 4] = [
    "invoice_line_template_recurring",
    "invoice_line_template_usage",
    "invoice_line_template_one_time",
    "invoice_line_template_bundle",
];

/// The settings whose value is a short code.
const SHORT_CODES: [&str; 2] = [DEFAULT_GL, DEFAULT_TAX_CATEGORY];

/// Every declared setting as a stored value names it: its leaf name, its full key and the
/// default a tenant that stored nothing reads. Written out, never composed: a tenant's stored
/// values are filed under these keys, so a rename here is a new setting that reads its default.
fn frozen() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            DEFAULT_TIMING,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_timing.v1~",
            json!("advance"),
        ),
        (
            DEFAULT_GL,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_gl.v1~",
            json!(""),
        ),
        (
            DEFAULT_TAX_CATEGORY,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_tax_category.v1~",
            json!(""),
        ),
        (
            "invoice_line_template_recurring",
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.invoice_line_template_recurring.v1~",
            json!(""),
        ),
        (
            "invoice_line_template_usage",
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.invoice_line_template_usage.v1~",
            json!(""),
        ),
        (
            "invoice_line_template_one_time",
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.invoice_line_template_one_time.v1~",
            json!(""),
        ),
        (
            "invoice_line_template_bundle",
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.invoice_line_template_bundle.v1~",
            json!(""),
        ),
        (
            OFFERED_CURRENCIES,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.offered_currencies.v1~",
            json!([]),
        ),
    ]
}

const DRAFT_07: &str = "http://json-schema.org/draft-07/schema#";

/// The published documents, by key.
fn documents() -> Vec<(String, Value)> {
    setting_types()
        .expect("every document parses")
        .into_iter()
        .map(|(id, document)| (id.to_string(), document))
        .collect()
}

/// The document of the setting named `name`.
fn document(name: &str) -> Value {
    let (_, key, _) = frozen()
        .into_iter()
        .find(|(frozen, _, _)| *frozen == name)
        .unwrap_or_else(|| panic!("`{name}` is not a setting"));
    documents()
        .into_iter()
        .find(|(id, _)| id == key)
        .map_or_else(
            || panic!("`{name}` is not published"),
            |(_, document)| document,
        )
}

/// A validator over `schema`, built as the Settings Service builds one: formats asserted, the
/// draft taken from the schema's own `$schema`.
fn validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::options()
        .should_validate_formats(true)
        .build(schema)
        .unwrap_or_else(|error| panic!("the schema {schema} does not build: {error}"))
}

/// The validator of a value of the setting named `name`: its type's `payload`.
fn validator_of(name: &str) -> jsonschema::Validator {
    validator(&document(name)["properties"]["payload"])
}

// ── The documents ───────────────────────────────────────────────────────────

#[test]
fn the_published_keys_are_the_frozen_ones() {
    let published: BTreeSet<String> = documents().into_iter().map(|(id, _)| id).collect();
    let expected: BTreeSet<String> = frozen()
        .into_iter()
        .map(|(_, key, _)| key.to_owned())
        .collect();
    assert_eq!(published, expected);
    assert_eq!(
        documents().len(),
        expected.len(),
        "no key is published twice"
    );
}

#[test]
fn every_key_is_a_setting_declared_by_its_type_in_the_pricing_category() {
    for (name, key, _) in frozen() {
        let key = SettingKey::parse(key).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(key.is_declared_by_type(), "{name}");
        assert_eq!(key.category_slug(), "pricing", "{name}");
        assert_eq!(key.leaf_slug(), name);
        assert_eq!(key.major(), 1, "{name}");
    }
}

#[test]
fn every_document_in_the_schemas_folder_is_published() {
    // A document that is written and not listed would never reach the registry.
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schemas/settings");
    let on_disk: BTreeSet<String> = std::fs::read_dir(&folder)
        .expect("the schemas folder")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .into_string()
                .expect("a name")
        })
        .collect();
    let published: BTreeSet<String> = frozen()
        .into_iter()
        .map(|(name, _, _)| format!("{name}.v1.schema.json"))
        .collect();
    assert_eq!(on_disk, published);
}

#[test]
fn every_document_is_a_draft_07_type_derived_from_the_setting_base() {
    for (id, document) in documents() {
        assert_eq!(document["$id"], json!(format!("gts://{id}")), "{id}");
        assert_eq!(document["$schema"], json!(DRAFT_07), "{id}");
        assert_eq!(
            document["allOf"],
            json!([{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }]),
            "{id}"
        );
        assert_eq!(document["required"], json!(["payload"]), "{id}");
    }
}

#[test]
fn every_setting_belongs_to_one_tenant_is_public_and_changes_only_after_a_step_up() {
    // Stated, not left to the base's defaults: a tenant's pricing follows its own settings
    // only, and a change to them is a protected act.
    let vocabulary = validator(&setting_traits_schema());
    for (id, document) in documents() {
        let traits = &document["x-gts-traits"];
        assert!(vocabulary.is_valid(traits), "{id}: {traits}");
        assert_eq!(
            traits,
            &json!({
                "scope_class": "local",
                "data_classification": "public",
                "requires_step_up": true
            }),
            "{id}"
        );
    }
}

#[test]
fn the_defaults_are_what_a_tenant_without_stored_settings_had() {
    for (name, _, default) in frozen() {
        assert_eq!(
            document(name)["properties"]["payload"]["default"],
            default,
            "{name}"
        );
    }
}

#[test]
fn every_default_is_a_value_of_its_own_payload() {
    for (name, _, default) in frozen() {
        assert!(validator_of(name).is_valid(&default), "{name}: {default}");
    }
}

#[test]
fn every_setting_carries_a_label_and_a_description() {
    for (id, document) in documents() {
        for field in ["title", "description"] {
            let text = document[field].as_str().unwrap_or_default();
            assert!(!text.trim().is_empty(), "{id}: no {field}");
        }
    }
}

#[test]
fn the_labels_tell_the_settings_apart() {
    let labels: BTreeSet<String> = documents()
        .into_iter()
        .map(|(_, document)| document["title"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(labels.len(), frozen().len());
}

// ── What a value may be ─────────────────────────────────────────────────────

#[test]
fn the_timing_type_admits_advance_and_arrears_and_nothing_else() {
    let timing = validator_of(DEFAULT_TIMING);
    for admitted in [json!("advance"), json!("arrears")] {
        assert!(timing.is_valid(&admitted), "{admitted}");
    }
    for refused in [
        json!("monthly"),
        json!("Advance"),
        json!(""),
        json!(null),
        json!(1),
        json!(["advance"]),
    ] {
        assert!(!timing.is_valid(&refused), "{refused}");
    }
}

#[test]
fn a_short_code_is_a_string_of_at_most_64_characters() {
    for name in SHORT_CODES {
        let code = validator_of(name);
        for admitted in [json!(""), json!("4000-REV"), json!("x".repeat(64))] {
            assert!(code.is_valid(&admitted), "{name}: {admitted}");
        }
        for refused in [
            json!("x".repeat(65)),
            json!(null),
            json!(4000),
            json!(["x"]),
        ] {
            assert!(!code.is_valid(&refused), "{name}: {refused}");
        }
    }
}

#[test]
fn a_text_with_a_nul_character_is_no_value() {
    for name in SHORT_CODES.iter().chain(TEMPLATES.iter()) {
        let text = validator_of(name);
        for refused in ["\u{0}", "gl\u{0}x", "line\u{0}"] {
            assert!(!text.is_valid(&json!(refused)), "{name}: {refused:?}");
        }
    }
}

#[test]
fn a_line_template_is_a_string_of_at_most_2000_characters() {
    for name in TEMPLATES {
        let template = validator_of(name);
        for admitted in [
            json!(""),
            json!("{sku} for {period}"),
            json!("x".repeat(2000)),
        ] {
            assert!(template.is_valid(&admitted), "{name}");
        }
        for refused in [json!("x".repeat(2001)), json!(null), json!(7), json!({})] {
            assert!(!template.is_valid(&refused), "{name}");
        }
    }
}

#[test]
fn a_line_template_is_text_and_the_placeholders_a_line_fills_in() {
    for name in TEMPLATES {
        let template = validator_of(name);
        for admitted in [
            "",
            "Monthly charge",
            "{sku} for {period}",
            "{sku_code}: {plan}, {dimension} per {unit}",
            "first line\nsecond line {sku}",
            "{sku}{period}",
        ] {
            assert!(template.is_valid(&json!(admitted)), "{name}: {admitted:?}");
        }
        for refused in [
            "Charge {foo}",
            "}",
            "{sku",
            "{{sku}}",
            "{}",
            "{SKU}",
            "{ sku }",
            "{sku} for {period}}",
            "{sku.name}",
        ] {
            assert!(!template.is_valid(&json!(refused)), "{name}: {refused:?}");
        }
    }
}

/// The schema and the rule an entry's own template is judged by agree on what a template is. An
/// empty text is the one difference: an entry may carry none, and a setting says "unset" by it.
#[test]
fn a_tenant_template_is_admitted_exactly_when_an_entry_could_carry_it() {
    use crate::domain::price_book_entry::validate_template;

    let template = validator_of(TEMPLATES[0]);
    for text in [
        "Monthly charge",
        "{sku} for {period}",
        "{sku}{sku_code}{unit}{plan}{period}{dimension}",
        "Charge {foo}",
        "}",
        "{",
        "{sku",
        "sku}",
        "{{sku}}",
        "{}",
        "{sku}}",
        "{period} {",
        "a\n{unit}\nb",
    ] {
        assert_eq!(
            template.is_valid(&json!(text)),
            validate_template(text).is_ok(),
            "{text:?}"
        );
    }
}

#[test]
fn the_offered_currencies_are_unique_three_letter_uppercase_codes() {
    let currencies = validator_of(OFFERED_CURRENCIES);
    for admitted in [json!([]), json!(["USD"]), json!(["USD", "EUR", "JPY"])] {
        assert!(currencies.is_valid(&admitted), "{admitted}");
    }
    for refused in [
        json!(["usd"]),
        json!(["USD", "USD"]),
        json!(["USDD"]),
        json!(["US"]),
        json!([" USD"]),
        json!(["USD", 978]),
        json!("USD"),
        json!(null),
    ] {
        assert!(!currencies.is_valid(&refused), "{refused}");
    }
}
