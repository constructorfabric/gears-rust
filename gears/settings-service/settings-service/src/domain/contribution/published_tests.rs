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
        "properties": {
            "payload": { "type": "string", "enum": ["advance", "arrears"], "default": "advance" }
        },
        "required": ["payload"],
        "x-gts-traits": { "scope_class": "local" }
    })
}

fn defaulted_traits() -> Value {
    json!({
        "scope_class": "local",
        "mode": "standard",
        "data_classification": "public",
        "requires_step_up": true,
        "anonymous_exposable": false,
        "secret": false,
        "multiline": false,
        "regex": false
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
    assert_eq!(declared.default_value, json!("advance"));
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

#[test]
fn a_null_default_is_a_default() {
    // A setting with no meaningful default states `null` on a payload that
    // admits it; that is a stated default, unlike an absent keyword.
    let mut content = timing_content();
    content["properties"]["payload"] = json!({ "type": ["string", "null"], "default": null });
    let declared = declaration_of(timing_key(), &published(content, defaulted_traits()))
        .expect("the type states a declaration");
    assert_eq!(declared.default_value, Value::Null);
}

#[test]
fn a_type_without_a_default_makes_no_declaration() {
    let mut content = timing_content();
    content["properties"]["payload"] = json!({ "type": "string" });
    let (code, message) = declaration_of(timing_key(), &published(content, defaulted_traits()))
        .expect_err("no Schema Default");
    assert_eq!(code, reason::DEFAULT_MISSING);
    assert!(message.contains(timing_key().as_str()), "{message}");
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
    for traits in [
        json!({}),
        json!({ "scope_class": "regional" }),
        json!({ "scope_class": 1 }),
        json!({ "scope_class": "local", "mode": "expert" }),
        json!({ "scope_class": "local", "data_classification": "secret" }),
        json!({ "scope_class": "local", "requires_step_up": "no" }),
        json!({ "scope_class": "local", "anonymous_exposable": 1 }),
        json!({ "scope_class": "local", "domain_affinity": ["billing"] }),
        json!({ "scope_class": "local", "licence_feature": 7 }),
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
