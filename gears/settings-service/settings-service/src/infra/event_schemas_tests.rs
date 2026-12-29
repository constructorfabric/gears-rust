//! Tests for the `cache_invalidate` broadcast contract.
//!
//! Acceptance criteria: FEATURE `replica-coherence.md` §6 — *no broadcast
//! carries a setting value, a secret, a secret reference or an actor; `data`
//! holds `change_set_id`, `tenant` and `changed_keys` only*, and the identifier
//! constants the broker, the registry and the grants name.

use serde_json::json;
use uuid::Uuid;

use settings_service_sdk::gts::{
    ACTIVATION_SUBJECT_TYPE, ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE, activation_subject_type_schema,
};

use super::{
    CacheInvalidation, ChangeNotification, NotifiedKey, activation_topic_instance,
    cache_invalidate_event_type_schema, cache_topic_instance, change_notification_data_schema,
    change_notification_event_type_schema,
};

fn body() -> CacheInvalidation {
    CacheInvalidation {
        change_set_id: Uuid::from_u128(0x1234),
        tenant: "00000000-0000-0000-0000-0000000000aa".to_owned(),
        changed_keys: vec![
            "gts.cf.core.settings.setting_type.v1~acme.settings.network.proxy.v1~".to_owned(),
        ],
        subject_type: None,
        subject_id: None,
    }
}

#[test]
fn the_ids_are_the_ones_the_designs_fix() {
    assert_eq!(
        CACHE_TOPIC_ID,
        "gts.cf.core.events.topic.v1~cf.core.settings.cache.v1"
    );
    assert_eq!(
        CACHE_INVALIDATE_EVENT_TYPE,
        "gts.cf.core.events.event.v1~cf.core.settings.cache_invalidate.v1~"
    );
    assert_eq!(
        ACTIVATION_SUBJECT_TYPE,
        "gts.cf.core.settings.activation.v1~"
    );
}

#[test]
fn the_body_round_trips() {
    let wire = serde_json::to_value(body()).expect("serializes");
    let back: CacheInvalidation = serde_json::from_value(wire).expect("deserializes");
    assert_eq!(back, body());
}

#[test]
fn the_body_holds_identifiers_only() {
    // The whole attribute set of the v1 body, the absent subject pair omitted:
    // a value-bearing field cannot be added without this test naming it.
    let wire = serde_json::to_value(body()).expect("serializes");
    let mut names: Vec<&str> = wire
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["change_set_id", "changed_keys", "tenant"]);
}

#[test]
fn the_optional_subject_pair_travels_when_present() {
    let mut with_subject = body();
    with_subject.subject_type = Some("gts.acme.core.thing.v1~".to_owned());
    with_subject.subject_id = Some("s-1".to_owned());
    let wire = serde_json::to_value(&with_subject).expect("serializes");
    assert_eq!(wire["subject_type"], "gts.acme.core.thing.v1~");
    assert_eq!(wire["subject_id"], "s-1");
    let back: CacheInvalidation = serde_json::from_value(wire).expect("deserializes");
    assert_eq!(back, with_subject);
}

#[test]
fn an_unknown_attribute_is_ignored_on_receipt() {
    let mut wire = serde_json::to_value(body()).expect("serializes");
    wire["added_later"] = json!("x");
    let back: CacheInvalidation = serde_json::from_value(wire).expect("deserializes");
    assert_eq!(back, body());
}

#[test]
fn the_event_type_schema_keeps_the_default_partition_key_and_names_the_subject_type() {
    let schema = cache_invalidate_event_type_schema();
    assert_eq!(
        schema["$id"],
        format!("gts://{CACHE_INVALIDATE_EVENT_TYPE}")
    );
    let traits = &schema["x-gts-traits"];
    assert_eq!(traits["topic"], CACHE_TOPIC_ID);
    assert_eq!(
        traits["allowed_subject_types"],
        json!([ACTIVATION_SUBJECT_TYPE])
    );
    assert_eq!(traits["partition_key"], "/subject_tenant");
}

#[test]
fn the_data_schema_admits_the_body_it_describes() {
    let schema = cache_invalidate_event_type_schema();
    let data = &schema["allOf"][1]["properties"]["data"];
    let validator = jsonschema::validator_for(data).expect("a valid schema");
    let wire = serde_json::to_value(body()).expect("serializes");
    assert!(
        validator.is_valid(&wire),
        "the body must satisfy its schema"
    );
    let mut missing = wire.clone();
    missing.as_object_mut().expect("an object").remove("tenant");
    assert!(!validator.is_valid(&missing), "`tenant` is required");
    let mut added = wire;
    added["added_later"] = json!(1);
    assert!(
        validator.is_valid(&added),
        "additive attributes stay admitted"
    );
}

#[test]
fn the_topic_instance_names_the_cache_topic() {
    let topic = cache_topic_instance();
    assert_eq!(topic["id"], CACHE_TOPIC_ID);
    assert!(topic["description"].as_str().is_some_and(|d| !d.is_empty()));
}

#[test]
fn the_subject_type_schema_is_the_activation_type() {
    let schema = activation_subject_type_schema();
    assert_eq!(schema["$id"], format!("gts://{ACTIVATION_SUBJECT_TYPE}"));
}

#[test]
fn the_activation_subject_type_is_published_with_the_gear_manifest() {
    // The SDK's collector is what the gear's `gts_publication(...)` publishes:
    // a type missing from it reaches an embedded registry at best and never a
    // remote one.
    let published = settings_service_sdk::gts_declarations();
    assert!(
        published
            .iter()
            .any(|(id, _)| id == ACTIVATION_SUBJECT_TYPE),
        "{ACTIVATION_SUBJECT_TYPE} is not in the collector the gear publishes"
    );
}

#[test]
fn the_activation_subject_type_is_in_the_link_time_inventory() {
    // The process-wide inventory is what an embedded Types Registry drains at
    // its own init.
    let schemas = toolkit_gts::all_inventory_type_schemas().expect("the inventory collects");
    let wanted = format!("gts://{ACTIVATION_SUBJECT_TYPE}");
    assert!(
        schemas.iter().any(|s| s["$id"] == wanted),
        "{ACTIVATION_SUBJECT_TYPE} is not in the link-time inventory"
    );
}

// ---------------------------------------------------------------------------
// change_notification
// ---------------------------------------------------------------------------

fn notification() -> ChangeNotification {
    ChangeNotification {
        tenant: "00000000-0000-0000-0000-0000000000aa".to_owned(),
        subscriber: "gear-x".to_owned(),
        changes: vec![NotifiedKey {
            key: "gts.cf.core.settings.setting_type.v1~acme.settings.network.proxy.v1~".to_owned(),
            change_ref: Uuid::from_u128(0xc0de),
            changed_tenant: None,
        }],
        subject_type: None,
        subject_id: None,
    }
}

#[test]
fn the_activation_ids_are_the_ones_the_designs_fix() {
    assert_eq!(
        ACTIVATION_TOPIC_ID,
        "gts.cf.core.events.topic.v1~cf.core.settings.activation.v1"
    );
    assert_eq!(
        CHANGE_NOTIFICATION_EVENT_TYPE,
        "gts.cf.core.events.event.v1~cf.core.settings.change_notification.v1~"
    );
}

#[test]
fn the_notification_body_round_trips() {
    let wire = serde_json::to_value(notification()).expect("serializes");
    let back: ChangeNotification = serde_json::from_value(wire).expect("deserializes");
    assert_eq!(back, notification());
}

#[test]
fn the_notification_body_holds_identifiers_only() {
    // The whole attribute set of the v1 body, the absent subject pair omitted:
    // a value-bearing field cannot be added without this test naming it.
    let wire = serde_json::to_value(notification()).expect("serializes");
    let mut names: Vec<&str> = wire
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["changes", "subscriber", "tenant"]);
    let entry = &wire["changes"][0];
    let mut entry_names: Vec<&str> = entry
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    entry_names.sort_unstable();
    assert_eq!(entry_names, ["change_ref", "key"]);
}

#[test]
fn the_published_notification_satisfies_its_data_schema() {
    let validator =
        jsonschema::validator_for(&change_notification_data_schema()).expect("a valid schema");
    let wire = serde_json::to_value(notification()).expect("serializes");
    assert!(
        validator.is_valid(&wire),
        "the serialized body must satisfy the schema the event type registers"
    );
    // The optional subject pair, when set, is admitted too.
    let mut scoped = notification();
    scoped.subject_type = Some("user".to_owned());
    scoped.subject_id = Some("u-1".to_owned());
    assert!(validator.is_valid(&serde_json::to_value(scoped).expect("serializes")));
    // And the schema still rejects a body without its required identifiers.
    let mut missing = wire.clone();
    missing
        .as_object_mut()
        .expect("an object")
        .remove("subscriber");
    assert!(!validator.is_valid(&missing), "`subscriber` is required");
    let mut bad_ref = wire;
    bad_ref["changes"][0]["change_ref"] = json!(7);
    assert!(!validator.is_valid(&bad_ref), "`change_ref` is a string");
}

#[test]
fn unknown_attributes_of_a_notification_are_ignored_on_receipt() {
    let mut wire = serde_json::to_value(notification()).expect("serializes");
    wire["a_later_attribute"] = json!(true);
    let back: ChangeNotification = serde_json::from_value(wire).expect("deserializes");
    assert_eq!(back, notification());
}

#[test]
fn the_notification_type_is_derived_on_the_activation_topic_with_the_subject_type() {
    let schema = change_notification_event_type_schema().to_string();
    assert!(schema.contains(CHANGE_NOTIFICATION_EVENT_TYPE), "{schema}");
    assert!(schema.contains(ACTIVATION_TOPIC_ID), "{schema}");
    assert!(schema.contains(ACTIVATION_SUBJECT_TYPE), "{schema}");
    assert!(schema.contains("change_ref"), "{schema}");
    assert!(schema.contains("subscriber"), "{schema}");
    // The tenant a subtree subscription's entry is answered for: optional.
    assert!(schema.contains("changed_tenant"), "{schema}");
    let entry = &change_notification_event_type_schema()["allOf"][1]["properties"]["data"]["properties"]
        ["changes"]["items"];
    assert_eq!(entry["required"], json!(["key", "change_ref"]));
}

#[test]
fn the_activation_topic_instance_is_named_by_its_id() {
    assert_eq!(activation_topic_instance()["id"], ACTIVATION_TOPIC_ID);
}

// ---------------------------------------------------------------------------
// Domain events
// ---------------------------------------------------------------------------

use settings_service_sdk::gts::{
    DECLARATION_REACTIVATED_EVENT_TYPE, DECLARATION_REGISTERED_EVENT_TYPE,
    DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA, DECLARATION_UPDATED_EVENT_TYPE,
    EVENTS_TOPIC_ID, SECRET_USED_EVENT_TYPE, VALUE_CHANGE_FAILED_EVENT_TYPE,
    VALUE_CHANGED_EVENT_TYPE,
};

use super::{
    DOMAIN_EVENT_TYPES, DeclarationChanged, SecretUsed, ValueChangeFailed, ValueChanged,
    events_topic_instance,
};

/// Every domain event type with its built schema.
fn domain_event_type_schemas() -> Vec<(&'static str, serde_json::Value)> {
    DOMAIN_EVENT_TYPES
        .into_iter()
        .map(|(id, build)| (id, build()))
        .collect()
}

/// The `data` member of the registered schema of `type_id`.
fn domain_data_schema(type_id: &str) -> serde_json::Value {
    let (_, schema) = domain_event_type_schemas()
        .into_iter()
        .find(|(id, _)| *id == type_id)
        .expect("the type is registered");
    schema["allOf"][1]["properties"]["data"].clone()
}

fn admits(type_id: &str, body: &impl serde::Serialize) -> bool {
    let validator =
        jsonschema::validator_for(&domain_data_schema(type_id)).expect("a valid schema");
    validator.is_valid(&serde_json::to_value(body).expect("serializes"))
}

#[test]
fn the_domain_event_ids_are_the_seven_the_design_lists_on_the_events_topic() {
    assert_eq!(
        EVENTS_TOPIC_ID,
        "gts.cf.core.events.topic.v1~cf.core.settings.events.v1"
    );
    let ids: Vec<&str> = domain_event_type_schemas()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        ids,
        [
            "gts.cf.core.events.event.v1~cf.core.settings.value_changed.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.value_change_failed.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.declaration_registered.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.declaration_updated.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.declaration_retired.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.declaration_reactivated.v1~",
            "gts.cf.core.events.event.v1~cf.core.settings.secret_used.v1~",
        ]
    );
    assert_eq!(events_topic_instance()["id"], EVENTS_TOPIC_ID);
}

#[test]
fn every_domain_event_type_is_derived_on_the_events_topic_about_a_declaration() {
    for (type_id, schema) in domain_event_type_schemas() {
        assert_eq!(schema["$id"], format!("gts://{type_id}"));
        let traits = &schema["x-gts-traits"];
        assert_eq!(traits["topic"], EVENTS_TOPIC_ID, "{type_id}");
        assert_eq!(
            traits["allowed_subject_types"],
            json!([DECLARATION_SCHEMA]),
            "{type_id}"
        );
        assert_eq!(traits["partition_key"], "/subject_tenant", "{type_id}");
    }
}

#[test]
fn each_domain_event_schema_admits_its_body_and_requires_its_identifiers() {
    let changed = ValueChanged {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: Some("a".to_owned()),
        actor_withheld: false,
        change_set_id: Uuid::from_u128(1),
    };
    assert!(admits(VALUE_CHANGED_EVENT_TYPE, &changed));
    let failed = ValueChangeFailed {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        actor: Some("a".to_owned()),
        actor_withheld: false,
        reason: "r".to_owned(),
        change_set_id: Uuid::from_u128(1),
    };
    assert!(admits(VALUE_CHANGE_FAILED_EVENT_TYPE, &failed));
    // A withheld actor is absent from the body, and the schema admits that.
    let withheld = ValueChanged {
        actor: None,
        actor_withheld: true,
        ..changed
    };
    assert!(admits(VALUE_CHANGED_EVENT_TYPE, &withheld));
    let withheld = ValueChangeFailed {
        actor: None,
        actor_withheld: true,
        ..failed
    };
    assert!(admits(VALUE_CHANGE_FAILED_EVENT_TYPE, &withheld));
    let declaration = DeclarationChanged {
        key: "k".to_owned(),
        actor: "m".to_owned(),
    };
    for type_id in [
        DECLARATION_REGISTERED_EVENT_TYPE,
        DECLARATION_UPDATED_EVENT_TYPE,
        DECLARATION_RETIRED_EVENT_TYPE,
        DECLARATION_REACTIVATED_EVENT_TYPE,
    ] {
        assert!(admits(type_id, &declaration), "{type_id}");
    }
    let secret = SecretUsed {
        key: "k".to_owned(),
        tenant: "t".to_owned(),
        resolving_service: "s".to_owned(),
        request_id: "r".to_owned(),
    };
    assert!(admits(SECRET_USED_EVENT_TYPE, &secret));

    // A missing identifier, a change set that is not a string, and an added
    // attribute.
    assert!(!admits(
        VALUE_CHANGED_EVENT_TYPE,
        &json!({ "key": "k", "tenant": "t", "actor": "a" })
    ));
    assert!(!admits(
        VALUE_CHANGED_EVENT_TYPE,
        &json!({ "key": "k", "tenant": "t", "actor": "a", "change_set_id": 7 })
    ));
    assert!(admits(
        DECLARATION_RETIRED_EVENT_TYPE,
        &json!({ "key": "k", "actor": "m", "added_later": 1 })
    ));
}
