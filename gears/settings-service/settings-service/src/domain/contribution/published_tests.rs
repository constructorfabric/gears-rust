//! What a published setting type states, read as a declaration.

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use settings_service_sdk::models::{ContributedClassification, ScopeClass, SettingMode};

use super::{PublishedSetting, declaration_of, owner_of};
use crate::domain::contribution::reason;

fn key(derived: &str) -> SettingKey {
    SettingKey::parse(&format!("{SETTING_TYPE_BASE_V2}{derived}")).expect("a well-formed key")
}

fn timing_key() -> SettingKey {
    key("cf.bss.pricing.default_timing.v1~")
}

/// A type as its gear authored it and the registry admitted it: the traits
/// are the effective ones, the base's defaults filled in.
fn published(content: Value, effective_traits: Value) -> PublishedSetting {
    PublishedSetting {
        type_id: timing_key().to_string(),
        active: true,
        content,
        effective_traits,
    }
}

fn timing_content() -> Value {
    json!({
        "$id": format!("gts://{}", timing_key()),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Default billing timing",
        "description": "Whether a charge is billed in advance or in arrears.",
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }],
        "properties": { "value": timing_value() },
        "x-gts-traits": { "scope_class": "local", "data_classification": "public" }
    })
}

fn timing_value() -> Value {
    json!({
        "type": "object",
        "required": ["timing"],
        "properties": {
            "timing": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
        },
        "additionalProperties": false
    })
}

/// The timing type with `value` as its `value`.
fn with_value(value: Value) -> Value {
    let mut content = timing_content();
    content["properties"]["value"] = value;
    content
}

fn defaulted_traits() -> Value {
    json!({
        "scope_class": "local",
        "mode": "standard",
        "data_classification": "public",
        "requires_step_up": true,
        "anonymous_exposable": false
    })
}

#[test]
fn the_declaration_is_read_off_the_type() {
    let declared = declaration_of(
        timing_key(),
        &published(timing_content(), defaulted_traits()),
    )
    .expect("the type states a declaration");

    assert_eq!(declared.key, timing_key());
    assert_eq!(
        declared.value_type_id,
        timing_key().as_str(),
        "the setting's own type is the type of its value"
    );
    assert_eq!(declared.default_value, json!({ "timing": "advance" }));
    assert_eq!(declared.scope_class, ScopeClass::Local);
    assert_eq!(declared.mode, Some(SettingMode::Standard));
    assert_eq!(
        declared.data_classification,
        Some(ContributedClassification::Public)
    );
    assert_eq!(declared.requires_step_up, Some(true));
    assert_eq!(declared.anonymous_exposable, Some(false));
    assert_eq!(
        declared.display_name.as_deref(),
        Some("Default billing timing")
    );
    assert_eq!(
        declared.description.as_deref(),
        Some("Whether a charge is billed in advance or in arrears.")
    );
    assert_eq!(declared.domain_affinity, None);
    assert_eq!(declared.licence_feature, None);
}

#[test]
fn every_trait_the_type_states_reaches_the_declaration() {
    let traits = json!({
        "scope_class": "cascading",
        "mode": "advanced",
        "data_classification": "pii",
        "requires_step_up": false,
        "anonymous_exposable": false,
        "domain_affinity": "billing",
        "licence_feature": "pricing.advanced"
    });
    let declared = declaration_of(timing_key(), &published(timing_content(), traits))
        .expect("the type states a declaration");

    assert_eq!(declared.scope_class, ScopeClass::Cascading);
    assert_eq!(declared.mode, Some(SettingMode::Advanced));
    assert_eq!(
        declared.data_classification,
        Some(ContributedClassification::Pii)
    );
    assert_eq!(declared.requires_step_up, Some(false));
    assert_eq!(declared.domain_affinity.as_deref(), Some("billing"));
    assert_eq!(
        declared.licence_feature.as_deref(),
        Some("pricing.advanced")
    );
}

fn default_of(content: Value) -> Value {
    declaration_of(timing_key(), &published(content, defaulted_traits()))
        .expect("the type states a declaration")
        .default_value
}

#[test]
fn the_schema_default_is_put_together_from_the_defaults_of_the_fields() {
    let value = json!({
        "type": "object",
        "properties": {
            "timing": { "type": "string", "default": "advance" },
            "grace_days": { "type": "integer", "default": 0 },
            "currencies": { "type": "array", "items": { "type": "string" }, "default": [] },
            "note": { "type": "string" },
            "cleared": { "type": ["string", "null"], "default": null }
        }
    });
    assert_eq!(
        default_of(with_value(value)),
        json!({ "timing": "advance", "grace_days": 0, "currencies": [], "cleared": null }),
        "a field that states no default is left out; a stated `null` is a default"
    );
}

#[test]
fn an_object_field_without_a_default_contributes_the_defaults_of_its_fields() {
    let value = json!({
        "type": "object",
        "properties": {
            "retry": {
                "type": "object",
                "properties": {
                    "attempts": { "type": "integer", "default": 3 },
                    "backoff": { "type": "object", "properties": { "seconds": { "type": "integer", "default": 5 } } },
                    "label": { "type": "string" }
                }
            },
            "window": {
                "type": "object",
                "default": { "from": "00:00" },
                "properties": { "from": { "type": "string", "default": "09:00" } }
            },
            "empty": { "type": "object", "properties": { "label": { "type": "string" } } }
        }
    });
    assert_eq!(
        default_of(with_value(value)),
        json!({
            "retry": { "attempts": 3, "backoff": { "seconds": 5 } },
            "window": { "from": "00:00" }
        }),
        "a field's own default is taken whole; an object with no default anywhere is left out"
    );
}

#[test]
fn a_type_whose_fields_state_no_default_has_the_empty_object_for_one() {
    let value = json!({ "type": "object", "properties": { "code": { "type": "string" } } });
    assert_eq!(default_of(with_value(value)), json!({}));

    let mut bare = timing_content();
    bare.as_object_mut()
        .expect("an object")
        .remove("properties");
    assert_eq!(
        default_of(bare),
        json!({}),
        "a type that leaves `value` as the base has it"
    );
}

#[test]
fn a_default_on_the_value_itself_is_the_whole_schema_default() {
    let mut value = timing_value();
    value["default"] = json!({ "timing": "arrears" });
    assert_eq!(
        default_of(with_value(value)),
        json!({ "timing": "arrears" })
    );
}

#[test]
fn a_type_that_states_its_value_inside_all_of_is_read_the_same() {
    // The other spelling of a derived type the registry admits: the base and
    // the type's own constraints as two members of `allOf`.
    let content = json!({
        "$id": format!("gts://{}", timing_key()),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Default billing timing",
        "type": "object",
        "allOf": [
            { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
            {
                "type": "object",
                "properties": {
                    "type": { "const": timing_key().as_str() },
                    "value": timing_value()
                }
            }
        ],
        "x-gts-traits": { "scope_class": "local", "data_classification": "public" }
    });
    assert_eq!(default_of(content), json!({ "timing": "advance" }));
}

#[test]
fn a_type_that_constrains_the_tenant_or_the_subject_makes_no_declaration() {
    // Which tenant and which subject a value is for is decided where it is
    // written. A type stating a rule on them would be declared without it.
    let narrowed = |field: &str| {
        let mut content = timing_content();
        content["properties"][field] = json!({ "type": "string" });
        content
    };
    let mut required = timing_content();
    required["required"] = json!(["subject_type", "subject_id"]);
    let mut inside_all_of = timing_content();
    inside_all_of["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        { "properties": { "subject_type": { "const": "gts.cf.core.idp.user.v1~" } } }
    ]);

    for (field, content) in [
        ("tenant_id", narrowed("tenant_id")),
        ("subject_type", narrowed("subject_type")),
        ("subject_id", narrowed("subject_id")),
        ("subject_type", required),
        ("subject_type", inside_all_of),
    ] {
        let (code, message) = declaration_of(timing_key(), &published(content, defaulted_traits()))
            .expect_err("a constrained record field");
        assert_eq!(code, reason::RECORD_FIELD_CONSTRAINED, "{field}");
        assert!(message.contains(&format!("`{field}`")), "{message}");
    }
}

#[test]
fn a_secret_setting_declares_no_classification_of_its_own() {
    // `secret` is derived by the reconcile from the type's traits, as it is
    // for a value type that carries the trait.
    let mut traits = defaulted_traits();
    traits["data_classification"] = json!("secret");
    let declared = declaration_of(timing_key(), &published(timing_content(), traits))
        .expect("the type states a declaration");
    assert_eq!(declared.data_classification, None);
}

#[test]
fn a_type_without_a_title_or_a_description_has_neither() {
    let mut content = timing_content();
    let object = content.as_object_mut().expect("an object");
    object.remove("title");
    object.remove("description");
    let declared = declaration_of(timing_key(), &published(content, defaulted_traits()))
        .expect("the type states a declaration");
    assert_eq!(declared.display_name, None);
    assert_eq!(declared.description, None);
}

#[test]
fn traits_this_reader_cannot_take_make_no_declaration() {
    // The registry checks the traits against the base's vocabulary, so each of
    // these means the base and this reader have drifted apart. None is
    // guessed around.
    let stated = |extra: Value| {
        let mut traits = json!({ "scope_class": "local", "data_classification": "public" });
        for (name, value) in extra.as_object().expect("an object") {
            traits[name] = value.clone();
        }
        traits
    };
    for traits in [
        json!({}),
        json!({ "data_classification": "public" }),
        json!({ "scope_class": "local" }),
        stated(json!({ "scope_class": "regional" })),
        stated(json!({ "scope_class": 1 })),
        stated(json!({ "mode": "expert" })),
        stated(json!({ "data_classification": "internal" })),
        stated(json!({ "data_classification": true })),
        stated(json!({ "requires_step_up": "no" })),
        stated(json!({ "anonymous_exposable": 1 })),
        stated(json!({ "domain_affinity": ["billing"] })),
        stated(json!({ "licence_feature": 7 })),
        Value::Null,
    ] {
        let (code, _) = declaration_of(timing_key(), &published(timing_content(), traits.clone()))
            .expect_err("unusable traits");
        assert_eq!(code, reason::TRAITS_INVALID, "{traits}");
    }
}

#[test]
fn the_owner_is_the_vendor_and_the_package_of_the_key() {
    assert_eq!(owner_of(&timing_key()), "cf.bss");
    assert_eq!(
        owner_of(&key("acme.billing_engine.invoices.footer.v3~")),
        "acme.billing_engine"
    );
}
