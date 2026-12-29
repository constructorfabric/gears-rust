//! The setting type documents: what each states, and what its `value` admits.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{
    SETTING_TYPE_BASE_V2, setting_traits_schema, setting_type_base_v2_schema,
};

use super::setting_types;

const DEFAULT_TIMING: &str = "default_timing";
const DEFAULT_GL: &str = "default_gl";
const DEFAULT_TAX_CATEGORY: &str = "default_tax_category";
const TEMPLATES: &str = "invoice_line_templates";
const OFFERED_CURRENCIES: &str = "offered_currencies";

/// The SKU types a tenant template exists for: the fields of the templates setting.
const SKU_TYPES: [&str; 4] = ["recurring", "usage", "one_time", "bundle"];

/// The settings whose value is one short code, each with the field that holds it.
const SHORT_CODES: [(&str, &str); 2] = [(DEFAULT_GL, "code"), (DEFAULT_TAX_CATEGORY, "category")];

/// Every declared setting as a stored value names it: its leaf name, its full key and the
/// default a tenant that stored nothing reads. Written out, never composed: a tenant's stored
/// values are filed under these keys, so a rename here is a new setting that reads its default.
fn frozen() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        (
            DEFAULT_TIMING,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_timing.v1~",
            json!({ "timing": "advance" }),
        ),
        (
            DEFAULT_GL,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_gl.v1~",
            json!({}),
        ),
        (
            DEFAULT_TAX_CATEGORY,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.default_tax_category.v1~",
            json!({}),
        ),
        (
            TEMPLATES,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.invoice_line_templates.v1~",
            json!({}),
        ),
        (
            OFFERED_CURRENCIES,
            "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.offered_currencies.v1~",
            json!({ "currencies": [] }),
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

/// The validator of a value of the setting named `name`: its type's `value`.
fn validator_of(name: &str) -> jsonschema::Validator {
    validator(&document(name)["properties"]["value"])
}

/// A value of one field.
fn one(field: &str, value: &Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert(field.to_owned(), value.clone());
    Value::Object(object)
}

/// The default the fields of a setting's `value` state, put together as the Settings Service
/// puts it together: each field's own `default`, a field without one left out.
fn stated_default(name: &str) -> Value {
    let document = document(name);
    let fields = document["properties"]["value"]["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("`{name}` states no fields"));
    Value::Object(
        fields
            .iter()
            .filter_map(|(field, schema)| Some((field.clone(), schema.get("default")?.clone())))
            .collect(),
    )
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
    }
}

#[test]
fn every_document_states_its_value_and_nothing_else_of_the_record() {
    // The tenant and the subject of a value are the Settings Service's own to place: a type
    // that constrains one is not declared.
    for (id, document) in documents() {
        let stated: Vec<&String> = document["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{id}: no properties"))
            .keys()
            .collect();
        assert_eq!(stated, ["value"], "{id}");
        assert!(document.get("required").is_none(), "{id}");
    }
}

#[test]
fn every_value_is_a_closed_object() {
    // The base records a value as an object, and the registry refuses a type that narrows it to
    // anything else. Closed, so a misspelt field is refused and a later field is a revision.
    for (id, document) in documents() {
        let value = &document["properties"]["value"];
        assert_eq!(value["type"], json!("object"), "{id}");
        assert_eq!(value["additionalProperties"], json!(false), "{id}");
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
        assert_eq!(stated_default(name), default, "{name}");
    }
}

#[test]
fn every_default_is_a_value_of_its_own_type() {
    for (name, _, default) in frozen() {
        assert!(validator_of(name).is_valid(&default), "{name}: {default}");
    }
}

#[test]
fn every_default_is_a_record_the_base_and_the_type_both_admit() {
    // What the Settings Service checks: the value inside the record the base describes. The
    // type's reference to the base is answered with the base the SDK publishes.
    let base = validator(&setting_type_base_v2_schema());
    for (name, key, default) in frozen() {
        let record = json!({
            "type": key,
            "tenant_id": "00000000-0000-0000-0000-000000000000",
            "value": default
        });
        assert!(base.is_valid(&record), "{name}");
        assert!(validator_of(name).is_valid(&record["value"]), "{name}");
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
fn no_setting_takes_a_value_that_is_not_an_object() {
    for (name, _, _) in frozen() {
        let value = validator_of(name);
        for refused in [
            json!("advance"),
            json!(null),
            json!(1),
            json!(true),
            json!(["USD"]),
        ] {
            assert!(!value.is_valid(&refused), "{name}: {refused}");
        }
    }
}

#[test]
fn no_setting_takes_a_field_it_does_not_state() {
    for (name, _, default) in frozen() {
        let mut stray = default;
        stray["note"] = json!("x");
        assert!(!validator_of(name).is_valid(&stray), "{name}");
    }
}

#[test]
fn the_timing_is_advance_or_arrears_and_must_be_stated() {
    let timing = validator_of(DEFAULT_TIMING);
    for admitted in ["advance", "arrears"] {
        assert!(
            timing.is_valid(&json!({ "timing": admitted })),
            "{admitted}"
        );
    }
    for refused in [
        json!("monthly"),
        json!("Advance"),
        json!(""),
        json!(null),
        json!(1),
        json!(["advance"]),
    ] {
        assert!(!timing.is_valid(&one("timing", &refused)), "{refused}");
    }
    assert!(
        !timing.is_valid(&json!({})),
        "a timing is always one of the two"
    );
}

#[test]
fn a_short_code_is_a_string_of_at_most_64_characters_or_absent() {
    for (name, field) in SHORT_CODES {
        let code = validator_of(name);
        assert!(code.is_valid(&json!({})), "{name}: no code is no default");
        for admitted in [json!(""), json!("4000-REV"), json!("x".repeat(64))] {
            assert!(code.is_valid(&one(field, &admitted)), "{name}: {admitted}");
        }
        for refused in [
            json!("x".repeat(65)),
            json!(null),
            json!(4000),
            json!(["x"]),
        ] {
            assert!(!code.is_valid(&one(field, &refused)), "{name}: {refused}");
        }
    }
}

#[test]
fn the_templates_are_one_text_per_sku_type_and_every_one_may_be_absent() {
    let fields: BTreeSet<String> = document(TEMPLATES)["properties"]["value"]["properties"]
        .as_object()
        .expect("the fields")
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        fields,
        SKU_TYPES.iter().map(|kind| (*kind).to_owned()).collect()
    );
    let templates = validator_of(TEMPLATES);
    assert!(templates.is_valid(&json!({})));
    assert!(templates.is_valid(&json!({ "usage": "{sku} for {period}" })));
    assert!(templates.is_valid(&json!({
        "recurring": "{plan}",
        "usage": "{sku} per {unit}",
        "one_time": "Setup",
        "bundle": "{sku_code}"
    })));
    assert!(
        !templates.is_valid(&json!({ "subscription": "{sku}" })),
        "no template exists for a type no SKU has"
    );
}

#[test]
fn a_line_template_is_a_string_of_at_most_2000_characters() {
    let templates = validator_of(TEMPLATES);
    for kind in SKU_TYPES {
        for admitted in [
            json!(""),
            json!("{sku} for {period}"),
            json!("x".repeat(2000)),
        ] {
            assert!(templates.is_valid(&one(kind, &admitted)), "{kind}");
        }
        for refused in [json!("x".repeat(2001)), json!(null), json!(7), json!({})] {
            assert!(!templates.is_valid(&one(kind, &refused)), "{kind}");
        }
    }
}

#[test]
fn a_line_template_is_text_and_the_placeholders_a_line_fills_in() {
    let templates = validator_of(TEMPLATES);
    for kind in SKU_TYPES {
        for admitted in [
            "",
            "Monthly charge",
            "{sku} for {period}",
            "{sku_code}: {plan}, {dimension} per {unit}",
            "first line\nsecond line {sku}",
            "{sku}{period}",
        ] {
            assert!(
                templates.is_valid(&one(kind, &json!(admitted))),
                "{kind}: {admitted:?}"
            );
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
            assert!(
                !templates.is_valid(&one(kind, &json!(refused))),
                "{kind}: {refused:?}"
            );
        }
    }
}

/// The schema and the rule an entry's own template is judged by agree on what a template is. An
/// empty text is the one difference: an entry may carry none, and a setting takes it as unset.
#[test]
fn a_tenant_template_is_admitted_exactly_when_an_entry_could_carry_it() {
    use crate::domain::price_book_entry::validate_template;

    let templates = validator_of(TEMPLATES);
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
            templates.is_valid(&one(SKU_TYPES[0], &json!(text))),
            validate_template(text).is_ok(),
            "{text:?}"
        );
    }
}

#[test]
fn a_text_with_a_nul_character_is_no_value() {
    let texts = SHORT_CODES
        .into_iter()
        .chain(SKU_TYPES.into_iter().map(|kind| (TEMPLATES, kind)));
    for (name, field) in texts {
        let value = validator_of(name);
        for refused in ["\u{0}", "gl\u{0}x", "line\u{0}"] {
            assert!(
                !value.is_valid(&one(field, &json!(refused))),
                "{name}.{field}: {refused:?}"
            );
        }
    }
}

#[test]
fn the_offered_currencies_are_unique_three_letter_uppercase_codes() {
    let currencies = validator_of(OFFERED_CURRENCIES);
    for admitted in [json!([]), json!(["USD"]), json!(["USD", "EUR", "JPY"])] {
        assert!(
            currencies.is_valid(&one("currencies", &admitted)),
            "{admitted}"
        );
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
        assert!(
            !currencies.is_valid(&one("currencies", &refused)),
            "{refused}"
        );
    }
    assert!(
        !currencies.is_valid(&json!({})),
        "the list is always stated; the empty list offers every currency"
    );
}
