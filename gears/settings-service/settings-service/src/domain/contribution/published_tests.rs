//! What a published setting type states, read as a declaration.

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;
use settings_service_sdk::models::{ContributedClassification, ScopeClass, SettingMode};

use super::{PublishedSetting, declaration_of};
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
fn members_of_all_of_that_state_parts_of_one_object_are_put_together() {
    let member = |value: Value| json!({ "properties": { "value": value } });
    let mut content = timing_content();
    content
        .as_object_mut()
        .expect("an object")
        .remove("properties");
    content["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        member(json!({
            "type": "object",
            "properties": { "retry": { "type": "object", "properties": {
                "attempts": { "type": "integer", "default": 3 },
                "seconds": { "type": "integer", "default": 1 }
            } } }
        })),
        // A member that is itself an `allOf`.
        { "allOf": [member(json!({
            "type": "object",
            "properties": { "retry": { "type": "object", "properties": {
                "seconds": { "type": "integer", "default": 5 },
                "jitter": { "type": "boolean", "default": false }
            } } }
        }))] }
    ]);
    assert_eq!(
        default_of(content),
        json!({ "retry": { "attempts": 3, "seconds": 5, "jitter": false } }),
        "no member's part is lost, and the later member states a shared field"
    );
}

#[test]
fn fields_stated_inside_the_all_of_of_the_value_keep_their_defaults() {
    // `value` may itself be put together from members, and so may a field
    // of it. Each field is read where it is stated.
    let content = with_value(json!({
        "type": "object",
        "required": ["timing"],
        "allOf": [
            { "properties": { "timing": { "type": "string", "default": "advance" } } },
            { "allOf": [{ "properties": { "retry": { "type": "object", "allOf": [
                { "properties": { "attempts": { "type": "integer", "default": 3 } } },
                { "properties": { "seconds": { "type": "integer", "default": 5 } } }
            ] } } }] },
            { "properties": { "retry": { "properties": {
                "jitter": { "type": "boolean", "default": false }
            } } } }
        ],
        "properties": { "currency": { "allOf": [{ "type": "string", "default": "EUR" }] } }
    }));
    assert_eq!(
        default_of(content),
        json!({
            "currency": "EUR",
            "timing": "advance",
            "retry": { "attempts": 3, "seconds": 5, "jitter": false }
        })
    );
}

#[test]
fn a_default_a_member_of_the_value_states_is_the_whole_schema_default() {
    let content = with_value(json!({
        "type": "object",
        "allOf": [{ "default": { "timing": "arrears" } }],
        "properties": { "timing": { "type": "string", "default": "advance" } }
    }));
    assert_eq!(default_of(content), json!({ "timing": "arrears" }));
}

#[test]
fn of_two_defaults_on_the_value_the_later_member_of_the_record_is_taken() {
    // The same two defaults stated inside `value` give the later one
    // (`own_default`); where the record's members state them makes no
    // difference to which is taken.
    let member =
        |timing: &str| json!({ "properties": { "value": { "default": { "timing": timing } } } });
    let mut content = timing_content();
    content["allOf"]
        .as_array_mut()
        .expect("the reference to the base")
        .extend([member("advance"), member("arrears")]);
    assert_eq!(default_of(content), json!({ "timing": "arrears" }));

    let inside = with_value(json!({
        "type": "object",
        "allOf": [
            { "default": { "timing": "advance" } },
            { "default": { "timing": "arrears" } }
        ],
        "properties": { "timing": { "type": "string" } }
    }));
    assert_eq!(default_of(inside), json!({ "timing": "arrears" }));
}

#[test]
fn a_default_on_the_value_replaces_the_field_defaults_a_later_member_states() {
    // A whole default is the whole of it wherever it stands: fields a later
    // member of the record states do not add to it.
    let mut content = with_value(json!({
        "type": "object",
        "default": { "timing": "arrears" },
        "properties": { "timing": { "type": "string" } }
    }));
    content["allOf"]
        .as_array_mut()
        .expect("the reference to the base")
        .push(json!({
            "properties": { "value": { "properties": {
                "grace_days": { "type": "integer", "default": 3 }
            } } }
        }));
    assert_eq!(default_of(content), json!({ "timing": "arrears" }));
}

#[test]
fn a_default_inside_any_of_or_one_of_is_no_default_of_the_setting() {
    // What one alternative states holds of the values that take it.
    let content = with_value(json!({
        "type": "object",
        "anyOf": [{ "properties": { "timing": { "type": "string", "default": "advance" } } }],
        "oneOf": [{ "properties": { "retry": { "type": "integer", "default": 3 } } }]
    }));
    assert_eq!(default_of(content), json!({}));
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

    let mut nested_all_of = timing_content();
    nested_all_of["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        { "allOf": [{ "allOf": [
            { "properties": { "tenant_id": { "const": "00000000-0000-0000-0000-000000000000" } } }
        ] }] }
    ]);
    let mut nested_required = timing_content();
    nested_required["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        { "allOf": [{ "required": ["subject_id"] }] }
    ]);

    for (field, content) in [
        ("tenant_id", nested_all_of),
        ("subject_id", nested_required),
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

/// The timing type with `member` as a second member of its `allOf`.
fn with_member(member: Value) -> Value {
    let mut content = timing_content();
    content["allOf"] = Value::Array(vec![
        json!({ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }),
        member,
    ]);
    content
}

/// The timing type with `keyword` stated beside its `properties`.
fn with_keyword(keyword: &str, stated: Value) -> Value {
    let mut content = timing_content();
    content[keyword] = stated;
    content
}

#[test]
fn a_rule_on_the_tenant_or_the_subject_is_found_wherever_the_type_states_it() {
    // A value is checked in a record that carries no tenant of its own, so a
    // rule on the record that the default happens to pass would be applied
    // to no real write. Each of these is such a rule.
    let nil = "00000000-0000-0000-0000-000000000000";
    let tenant = json!({ "properties": { "tenant_id": { "const": nil } } });
    let mut referred = with_member(json!({ "$ref": "#/definitions/own_tenant" }));
    referred["definitions"] = json!({ "own_tenant": { "anyOf": [tenant] } });
    let mut referred_twice = with_member(json!({ "$ref": "#/$defs/a" }));
    referred_twice["$defs"] = json!({
        "a": { "$ref": "#/$defs/b" },
        "b": { "not": { "required": ["subject_id"] } }
    });

    for (stated, content) in [
        // A pattern that names the field, and one that names every field.
        (
            "`tenant_id` with the pattern `^tenant_`",
            with_keyword("patternProperties", json!({ "^tenant_": { "const": nil } })),
        ),
        (
            "`tenant_id` with the pattern `_id$`",
            with_member(json!({ "patternProperties": { "_id$": { "minLength": 36 } } })),
        ),
        (
            "`tenant_id` with the pattern ``",
            with_keyword(
                "patternProperties",
                json!({ "": { "type": ["string", "object"] } }),
            ),
        ),
        // A pattern this reader cannot read may name any field.
        (
            "the pattern `^(?!value$)`",
            with_keyword(
                "patternProperties",
                json!({ "^(?!value$)": { "type": "string" } }),
            ),
        ),
        // The alternatives, the negation and the condition.
        ("`tenant_id`", with_member(json!({ "anyOf": [tenant, {}] }))),
        ("`tenant_id`", with_member(json!({ "oneOf": [tenant] }))),
        (
            "`tenant_id`",
            with_keyword("anyOf", json!([{ "allOf": [{ "oneOf": [tenant] }] }])),
        ),
        (
            "`subject_id`",
            with_keyword("not", json!({ "required": ["subject_id"] })),
        ),
        ("`tenant_id`", with_keyword("if", tenant.clone())),
        (
            "`subject_type`",
            with_keyword("then", json!({ "required": ["subject_type"] })),
        ),
        (
            "`subject_id`",
            with_keyword("else", json!({ "required": ["subject_id"] })),
        ),
        // A reference inside the document, however long the way.
        ("`tenant_id`", referred),
        ("`subject_id`", referred_twice),
        // A reference out of it, other than to the base.
        (
            "a reference to `gts://gts.cf.other.gear.mixin.v1~`",
            with_member(json!({ "$ref": "gts://gts.cf.other.gear.mixin.v1~" })),
        ),
        (
            "a reference to `#/definitions/absent`",
            with_member(json!({ "$ref": "#/definitions/absent" })),
        ),
        // A dependency, as a list and as a schema.
        (
            "`subject_id` with `dependencies`",
            with_keyword("dependencies", json!({ "value": ["subject_id"] })),
        ),
        (
            "`subject_type` with `dependencies`",
            with_keyword(
                "dependencies",
                json!({ "subject_type": { "required": ["value"] } }),
            ),
        ),
        (
            "`tenant_id`",
            with_keyword("dependencies", json!({ "value": tenant })),
        ),
        // The fields the level does not name, and the record as one thing.
        (
            "with `additionalProperties`",
            with_keyword("additionalProperties", json!({ "const": nil })),
        ),
        (
            "with `additionalProperties`",
            with_member(json!({ "additionalProperties": false })),
        ),
        (
            "with `propertyNames`",
            with_keyword("propertyNames", json!({ "maxLength": 9 })),
        ),
        (
            "with `maxProperties`",
            with_keyword("maxProperties", json!(3)),
        ),
        (
            "with `minProperties`",
            with_member(json!({ "minProperties": 3 })),
        ),
        (
            "with `enum`",
            with_keyword(
                "enum",
                json!([{ "type": "x", "tenant_id": nil, "value": {} }]),
            ),
        ),
    ] {
        let (code, message) = declaration_of(timing_key(), &published(content, defaulted_traits()))
            .expect_err("a rule on the record");
        assert_eq!(code, reason::RECORD_FIELD_CONSTRAINED, "{stated}");
        assert!(message.contains(stated), "{stated}: {message}");
    }
}

#[test]
fn what_a_type_states_of_its_value_alone_is_no_rule_on_the_record() {
    // The same keywords under `value`, or stating nothing of the tenant and
    // the subject, leave the type a declaration.
    let mut referred = with_member(json!({ "$ref": "#/definitions/shape" }));
    referred["definitions"] = json!({
        "shape": { "properties": { "value": { "required": ["timing"] } } },
        // Stated and referred to from nowhere on the record.
        "unused": { "properties": { "tenant_id": { "const": "x" } } }
    });
    let mut itself = timing_content();
    itself["allOf"] = json!([
        { "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") },
        { "$ref": "#" }
    ]);

    for (case, content) in [
        (
            "the keywords under `value`",
            with_value(json!({
                "type": "object",
                "properties": {
                    "timing": { "type": "string", "default": "advance" },
                    "tenant_id": { "type": "string" }
                },
                "patternProperties": { "_id$": { "type": "string" } },
                "additionalProperties": false,
                "propertyNames": { "maxLength": 40 },
                "maxProperties": 4,
                "dependencies": { "subject_id": ["timing"] },
                "anyOf": [{ "required": ["tenant_id"] }, {}]
            })),
        ),
        (
            "an alternative on `value`",
            with_member(json!({ "anyOf": [
                { "properties": { "value": { "required": ["timing"] } } },
                {}
            ] })),
        ),
        (
            "a pattern that names `value` alone",
            with_keyword(
                "patternProperties",
                json!({ "^value$": { "type": "object" } }),
            ),
        ),
        (
            "a dependency of `value` on nothing",
            with_keyword("dependencies", json!({ "value": [] })),
        ),
        (
            "`additionalProperties` that accepts everything",
            with_keyword("additionalProperties", json!(true)),
        ),
        ("a reference to a shape of `value`", referred),
        ("a reference to the document itself", itself),
        (
            "the base without its scheme",
            with_member(json!({ "$ref": SETTING_TYPE_BASE_V2 })),
        ),
    ] {
        let declared = declaration_of(timing_key(), &published(content, defaulted_traits()));
        assert!(declared.is_ok(), "{case}: {declared:?}");
    }
}

#[test]
fn a_secret_setting_declares_no_classification_of_its_own() {
    // `secret` is derived by the reconcile from the type's traits, as it is
    // for a value type that carries the trait.
    let mut traits = defaulted_traits();
    traits["data_classification"] = json!("secret");
    let mut content = timing_content();
    content["properties"]["value"] = json!({
        "type": "object",
        "properties": { "token": { "type": "string", "default": "" } }
    });
    let declared = declaration_of(timing_key(), &published(content, traits))
        .expect("the type states a declaration");
    assert_eq!(declared.data_classification, None);
}

#[test]
fn a_secret_states_no_default_anywhere_in_the_document_it_publishes() {
    // The default read off the type is empty in each of these: a `default`
    // on `value` itself is the whole of it and hides what a field states.
    // The document is still what the registry is handed, so a credential
    // written into it would be published to whoever reads types.
    let mut traits = defaulted_traits();
    traits["data_classification"] = json!("secret");
    let hidden = [
        json!({
            "type": "object",
            "default": {},
            "properties": { "token": { "type": "string", "default": "hunter2" } }
        }),
        json!({
            "type": "object",
            "default": {},
            "properties": { "nested": { "type": "object", "properties": {
                "token": { "type": "string", "default": "hunter2" }
            } } }
        }),
        json!({
            "type": "object",
            "default": {},
            "allOf": [{ "properties": { "token": { "default": "hunter2" } } }]
        }),
    ];
    for value in hidden {
        let mut content = timing_content();
        content["properties"]["value"] = value.clone();
        let refusal = declaration_of(timing_key(), &published(content, traits.clone()))
            .expect_err("a secret with a default in its document");
        assert_eq!(refusal.0, reason::SECRET_DEFAULT_NOT_EMPTY, "{value}");
        assert!(!refusal.1.contains("hunter2"), "{}", refusal.1);
    }

    // A field named `default` is a field, and an empty placeholder is what a
    // secret may state.
    let mut content = timing_content();
    content["properties"]["value"] = json!({
        "type": "object",
        "properties": {
            "default": { "type": "string", "default": "" },
            "token": { "type": "string", "enum": ["a", "b"] }
        }
    });
    declaration_of(timing_key(), &published(content, traits)).expect("a declaration");

    // The same document of a setting that is no secret is declared.
    let mut content = timing_content();
    content["properties"]["value"] = json!({
        "type": "object",
        "default": {},
        "properties": { "token": { "type": "string", "default": "hunter2" } }
    });
    declaration_of(timing_key(), &published(content, defaulted_traits())).expect("a declaration");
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
fn an_abstract_type_makes_no_declaration() {
    let mut content = timing_content();
    content["x-gts-abstract"] = json!(true);

    let (code, message) = declaration_of(timing_key(), &published(content, defaulted_traits()))
        .expect_err("an abstract type");

    assert_eq!(code, reason::NOT_A_VALUE_TYPE);
    assert!(message.contains("abstract"), "{message}");
}

#[test]
fn a_type_that_says_it_is_not_abstract_is_declared() {
    // The marker is refused for what it says, not for being stated.
    let mut content = timing_content();
    content["x-gts-abstract"] = json!(false);

    declaration_of(timing_key(), &published(content, defaulted_traits())).expect("a declaration");
}

#[test]
fn a_type_versioned_with_a_minor_is_refused_by_name() {
    // The GTS grammar admits `…v2.0~`, and the major of such a key is read
    // as 1: beside a declared `v1` it would be taken for another revision of
    // it. A setting is versioned by its major alone.
    let minor = key("cf.bss.pricing.default_timing.v2.0~");
    assert_eq!(minor.major(), 1, "what the reconcile would have read");
    let mut listed = published(timing_content(), defaulted_traits());
    listed.type_id = minor.to_string();
    let (code, message) = declaration_of(minor.clone(), &listed).expect_err("refused");
    assert_eq!(code, reason::KEY_NOT_NAMESPACED);
    assert!(message.contains(minor.as_str()), "{message}");

    // A major of any number of digits is a major.
    for derived in [
        "cf.bss.pricing.default_timing.v2~",
        "cf.bss.pricing.default_timing.v10~",
    ] {
        let bare = key(derived);
        let mut listed = published(timing_content(), defaulted_traits());
        listed.type_id = bare.to_string();
        declaration_of(bare, &listed).expect("a bare major is declared");
    }
}
