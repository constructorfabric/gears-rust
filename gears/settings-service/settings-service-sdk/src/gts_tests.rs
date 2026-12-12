//! Tests for the GTS resource-type vocabulary.

use super::{CATEGORY_SCHEMA, DECLARATION_SCHEMA, Resource, VALUE_SCHEMA};

#[test]
fn every_constant_round_trips_through_the_typed_view() {
    for wire in [DECLARATION_SCHEMA, VALUE_SCHEMA, CATEGORY_SCHEMA] {
        let typed = Resource::from_wire(wire);
        assert_eq!(
            typed.as_wire(),
            wire,
            "`{wire}` must survive a round trip through the typed view"
        );
        assert!(
            !matches!(typed, Resource::Unknown(_)),
            "`{wire}` is a modelled resource and must not fall through to Unknown"
        );
    }
}

#[test]
fn an_unmodelled_resource_is_preserved_not_discarded() {
    // A resource type this SDK does not know must survive intact, so a consumer
    // can still report it and a later version can model it without data loss.
    let typed = Resource::from_wire("gts.cf.core.settings.change_set.v1~");
    assert_eq!(
        typed,
        Resource::Unknown("gts.cf.core.settings.change_set.v1~".to_owned())
    );
    assert_eq!(typed.as_wire(), "gts.cf.core.settings.change_set.v1~");
}

#[test]
fn declaration_and_value_are_different_resources() {
    // The projection leans on this distinction to tell "no such setting" from
    // "no credential configured"; if these ever collapsed, that would break.
    assert_ne!(
        Resource::from_wire(DECLARATION_SCHEMA),
        Resource::from_wire(VALUE_SCHEMA)
    );
}

#[test]
fn the_base_schema_is_identified_by_the_wire_constant() {
    // Two spellings of one identifier: the constant callers read off policies
    // and audit records, and the `$id` the registry holds. If they drift, keys
    // parse against a base that is not the one registered.
    use super::{SETTING_TYPE_BASE, setting_type_base_schema};
    let schema = setting_type_base_schema();
    assert_eq!(
        schema["$id"],
        serde_json::json!(format!("gts://{SETTING_TYPE_BASE}"))
    );
    assert_eq!(schema["x-gts-abstract"], serde_json::json!(true));
    assert_eq!(
        schema["properties"]["payload"],
        serde_json::json!({}),
        "a derived type may narrow the payload to any shape"
    );
    assert!(
        schema.get("default").is_none(),
        "the Schema Default lives on the declaration, never in the type"
    );
}

#[test]
fn the_base_is_submitted_to_the_inventory() {
    // What an embedded types registry drains at its init (the production path is
    // the crate collector, checked below). Absent from the inventory, no
    // declaration could ever register a derived type.
    use super::SETTING_TYPE_BASE;
    let wanted = serde_json::json!(format!("gts://{SETTING_TYPE_BASE}"));
    assert!(
        toolkit_gts::all_inventory_type_schemas()
            .expect("inventory renders")
            .into_iter()
            .any(|schema| schema["$id"] == wanted),
        "the setting base is in the link-time inventory"
    );
}

/// The inventory entry registered under `type_id`, rendered.
fn inventory_schema(type_id: &str) -> Option<serde_json::Value> {
    let wanted = serde_json::json!(format!("gts://{type_id}"));
    toolkit_gts::all_inventory_type_schemas()
        .expect("inventory renders")
        .into_iter()
        .find(|schema| schema["$id"] == wanted)
}

/// The resource types with the function each stub is published from.
fn resource_stubs() -> [(&'static str, serde_json::Value); 3] {
    [
        (CATEGORY_SCHEMA, super::category_schema()),
        (DECLARATION_SCHEMA, super::declaration_schema()),
        (VALUE_SCHEMA, super::value_schema()),
    ]
}

#[test]
fn every_resource_type_is_submitted_under_its_constant() {
    // The permission catalogue names these as `resource_type`, and the platform
    // role-definition validator resolves a rule's target type through the types
    // registry: a resource type that never reached it cannot be named by a role.
    // One document, two ways to reach it: what a consumer reads from the SDK
    // and what the gear publishes must be the same stub.
    for (type_id, stub) in resource_stubs() {
        assert_eq!(
            stub["$id"],
            serde_json::json!(format!("gts://{type_id}")),
            "{type_id}: the `$id` is the registered identifier"
        );
        assert_eq!(
            inventory_schema(type_id).as_ref(),
            Some(&stub),
            "`{type_id}` is in the link-time inventory as the stub"
        );
    }
    assert_eq!(CATEGORY_SCHEMA, "gts.cf.core.settings.category.v1~");
    assert_eq!(DECLARATION_SCHEMA, "gts.cf.core.settings.declaration.v1~");
    assert_eq!(VALUE_SCHEMA, "gts.cf.core.settings.value.v1~");
}

#[test]
fn every_resource_type_stub_is_a_valid_draft_07_schema() {
    for (type_id, stub) in resource_stubs() {
        assert_eq!(
            stub["$schema"], "http://json-schema.org/draft-07/schema#",
            "{type_id}: the gear's schemas are draft-07"
        );
        assert!(
            jsonschema::draft7::meta::is_valid(&stub),
            "{type_id} is not a valid draft-07 schema"
        );
        assert!(
            jsonschema::options()
                .with_draft(jsonschema::Draft::Draft7)
                .build(&stub)
                .is_ok(),
            "{type_id} compiles as draft-07"
        );
        for annotation in ["title", "description"] {
            assert!(
                stub[annotation]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{type_id} carries a {annotation}"
            );
        }
    }
}

#[test]
fn every_resource_type_stub_constrains_nothing() {
    // This is what makes a rollout and a rollback safe. The registry admits a
    // new revision of a published type only when it accepts everything the
    // published one accepts, and it orders no publishers: a body that tracked
    // the gear's representations would differ between two builds, and the older
    // build would be refused at publication and would not start. A body that
    // states no property is the same document in every build, so publishing it
    // again is always a repeat. Adding any of the keywords below ends that.
    for (type_id, stub) in resource_stubs() {
        assert_eq!(stub["type"], "object", "{type_id}");
        let keys: Vec<&str> = stub
            .as_object()
            .expect("a schema object")
            .keys()
            .map(String::as_str)
            .collect();
        for keyword in ["properties", "required", "additionalProperties"] {
            assert!(
                !keys.contains(&keyword),
                "{type_id}: a stub states no `{keyword}`"
            );
        }
        let mut sorted = keys;
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            ["$id", "$schema", "description", "title", "type"],
            "{type_id}: nothing but the identifier, the dialect, two annotations and the type"
        );
    }
}

#[test]
fn the_second_base_is_identified_by_its_wire_constant_and_carries_the_trait_vocabulary() {
    use super::{SETTING_TYPE_BASE_V2, setting_traits_schema, setting_type_base_v2_schema};
    let schema = setting_type_base_v2_schema();
    assert_eq!(
        schema["$id"],
        serde_json::json!(format!("gts://{SETTING_TYPE_BASE_V2}"))
    );
    assert_eq!(schema["x-gts-abstract"], serde_json::json!(true));
    assert_eq!(schema["x-gts-traits-schema"], setting_traits_schema());
    // A subject is an object of any GTS type; `type` is the setting's own.
    assert_eq!(
        schema["properties"]["subject_type"]["x-gts-type-ref"],
        serde_json::json!(format!("{}*", toolkit_gts::GTS_ID_PREFIX))
    );
    assert_eq!(
        schema["properties"]["type"]["x-gts-type-ref"],
        serde_json::json!("/$id")
    );
}

/// One value of a setting as the second base records it.
fn record(value: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": format!("{}cf.bss.pricing.default_timing.v1~", super::SETTING_TYPE_BASE_V2),
        "tenant_id": "6f1c2a0e-6c0b-4c53-9a54-3d1f0a2b7c11",
        "value": value
    })
}

#[test]
fn the_second_base_records_a_value_as_an_object_in_a_closed_record() {
    let base = jsonschema::options()
        .should_validate_formats(true)
        .build(&super::setting_type_base_v2_schema())
        .expect("the base is a JSON Schema");
    assert!(base.is_valid(&record(&serde_json::json!({ "timing": "advance" }))));
    assert!(base.is_valid(&record(&serde_json::json!({}))));
    for bare in [
        serde_json::json!("advance"),
        serde_json::json!(true),
        serde_json::json!(["USD"]),
    ] {
        assert!(!base.is_valid(&record(&bare)), "{bare} is no object");
    }

    let mut stray = record(&serde_json::json!({}));
    stray["note"] = serde_json::json!("x");
    assert!(!base.is_valid(&stray), "the record is closed");

    let mut no_tenant = record(&serde_json::json!({}));
    no_tenant
        .as_object_mut()
        .expect("a record")
        .remove("tenant_id");
    assert!(!base.is_valid(&no_tenant));
}

#[test]
fn the_second_base_names_a_subject_by_both_of_its_fields_or_by_neither() {
    let base = jsonschema::options()
        .should_validate_formats(true)
        .build(&super::setting_type_base_v2_schema())
        .expect("the base is a JSON Schema");
    let subject_type = serde_json::json!("gts.cf.core.idp.user.v1~");
    let subject_id = serde_json::json!("0b0f6d0a-2f0c-4d55-8f0e-0a5d3c1e9b22");

    let mut both = record(&serde_json::json!({}));
    both["subject_type"] = subject_type.clone();
    both["subject_id"] = subject_id.clone();
    assert!(base.is_valid(&both));

    // A subject is named in the form its type declares: most by a UUID, and
    // one keyed by a natural identifier by that.
    let mut natural = record(&serde_json::json!({}));
    natural["subject_type"] = subject_type.clone();
    natural["subject_id"] = serde_json::json!("node-a");
    assert!(base.is_valid(&natural));
    natural["subject_id"] = serde_json::json!("");
    assert!(!base.is_valid(&natural), "an empty id names no subject");

    let mut type_only = record(&serde_json::json!({}));
    type_only["subject_type"] = subject_type;
    assert!(!base.is_valid(&type_only));

    let mut id_only = record(&serde_json::json!({}));
    id_only["subject_id"] = subject_id;
    assert!(!base.is_valid(&id_only));
}

#[test]
fn the_trait_vocabulary_requires_what_is_never_guessed_and_defaults_the_protective_choices() {
    // A type that says nothing more is protected and never served
    // anonymously; where its values may exist and how they are shown are the
    // two things it must say.
    let vocabulary = super::setting_traits_schema();
    assert_eq!(
        vocabulary["required"],
        serde_json::json!(["scope_class", "data_classification"])
    );
    for required in ["scope_class", "data_classification"] {
        assert!(
            vocabulary["properties"][required].get("default").is_none(),
            "{required}"
        );
    }
    assert_eq!(
        vocabulary["properties"]["requires_step_up"]["default"],
        serde_json::json!(true)
    );
    assert_eq!(
        vocabulary["properties"]["anonymous_exposable"]["default"],
        serde_json::json!(false)
    );
    assert_eq!(
        vocabulary["properties"]["data_classification"]["enum"],
        serde_json::json!(["public", "pii", "secret"])
    );
    assert!(
        vocabulary["properties"].get("secret").is_none(),
        "a secret setting says so in its classification alone"
    );
    // Closed: the registry refuses a trait outside it, and admits a revision
    // of the base that adds an optional one.
    assert_eq!(vocabulary["additionalProperties"], serde_json::json!(false));
}

#[test]
fn a_trait_set_is_checked_by_the_vocabulary() {
    let vocabulary = jsonschema::validator_for(&super::setting_traits_schema())
        .expect("the vocabulary is a JSON Schema");
    let stated = |extra: serde_json::Value| {
        let mut traits =
            serde_json::json!({ "scope_class": "local", "data_classification": "public" });
        for (name, value) in extra.as_object().expect("an object") {
            traits[name] = value.clone();
        }
        traits
    };
    assert!(vocabulary.is_valid(&stated(serde_json::json!({}))));
    assert!(
        !vocabulary.is_valid(&serde_json::json!({ "data_classification": "public" })),
        "no scope class"
    );
    assert!(
        !vocabulary.is_valid(&serde_json::json!({ "scope_class": "local" })),
        "no classification"
    );
    assert!(
        !vocabulary.is_valid(&stated(serde_json::json!({ "colour": "red" }))),
        "a trait outside the vocabulary"
    );
    assert!(vocabulary.is_valid(&stated(
        serde_json::json!({ "data_classification": "secret" })
    )));
    assert!(
        !vocabulary.is_valid(&stated(serde_json::json!({ "multiline": true }))),
        "a trait of a catalogue value type"
    );
}

/// What the types registry is handed for this crate: the crate's own collector,
/// which the gear's publication merges into its manifest.
fn collector_ids() -> Vec<String> {
    crate::gts_declarations()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn the_crate_collector_holds_every_declaration() {
    // The gear publishes these through `gts_publication(...)`: a declaration
    // that reached only the process-wide inventory would not be published.
    let ids = collector_ids();
    for wanted in [
        super::SETTING_TYPE_BASE,
        super::SETTING_TYPE_BASE_V2,
        DECLARATION_SCHEMA,
        VALUE_SCHEMA,
        CATEGORY_SCHEMA,
    ] {
        assert!(ids.iter().any(|id| id == wanted), "`{wanted}` is published");
    }
    for value_type in crate::catalogue::CATALOGUE {
        assert!(
            ids.iter().any(|id| id == value_type.id),
            "`{}` is published",
            value_type.id
        );
    }
}

#[test]
fn the_crate_collector_holds_nothing_else() {
    // The two setting bases, the resource types and the value-type
    // catalogue: a stray entry would be published under this gear's name.
    assert_eq!(
        collector_ids().len(),
        5 + crate::catalogue::CATALOGUE.len(),
        "{:?}",
        collector_ids()
    );
}

#[test]
fn every_settings_schema_in_the_inventory_is_in_the_collector() {
    // The gear publishes the collector, not the process-wide inventory: a
    // schema of this namespace that was submitted only the plain way would
    // reach an embedded registry and never a remote one.
    let ids = collector_ids();
    for entry in toolkit_gts::inventory::iter::<toolkit_gts::InventoryTypeSchema> {
        if entry.type_id.starts_with("gts.cf.core.settings.") {
            assert!(
                ids.iter().any(|id| id == entry.type_id),
                "`{}` is in the process-wide inventory but not in the crate collector",
                entry.type_id
            );
        }
    }
}
