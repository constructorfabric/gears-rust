//! The setting types of this process, read from the gears' own documents.

use std::sync::Arc;

use async_trait::async_trait;
use gts::GtsId;
use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{
    SETTING_TRAIT_TEXT_MAX_CHARS, SETTING_TYPE_BASE_V2, setting_type_base_v2_schema,
};

use super::{Divergence, ProcessPublishedSettings, PublishedTypeWatch};
use crate::domain::contribution::published::declaration_of;
use crate::domain::contribution::{PublishedSetting, PublishedSettings};
use crate::domain::error::DomainError;
use crate::infra::type_validator::PublishedTypeSource as _;

const TIMING: &str = "cf.bss.pricing.default_timing.v1~";

fn id(derived: &str) -> String {
    format!("{SETTING_TYPE_BASE_V2}{derived}")
}

fn key(derived: &str) -> SettingKey {
    SettingKey::parse(&id(derived)).expect("a well-formed key")
}

/// A setting type as a gear authors it.
fn setting_type(derived: &str, traits: &Value) -> (GtsId, Value) {
    let type_id = id(derived);
    let document = json!({
        "$id": format!("gts://{type_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Default billing timing",
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }],
        "properties": {
            "value": {
                "type": "object",
                "required": ["timing"],
                "properties": {
                    "timing": {
                        "type": "string",
                        "enum": ["advance", "arrears"],
                        "default": "advance"
                    }
                },
                "additionalProperties": false
            }
        },
        "x-gts-traits": traits
    });
    (GtsId::try_new(&type_id).expect("a GTS id"), document)
}

fn guarded() -> Value {
    json!({ "scope_class": "local", "data_classification": "public", "requires_step_up": true })
}

#[tokio::test]
async fn a_setting_type_of_this_process_is_declared_from_its_own_document() {
    let process = ProcessPublishedSettings::from_documents([setting_type(
        TIMING,
        &json!({ "scope_class": "local", "data_classification": "public" }),
    )]);
    assert_eq!(process.unresolved(), []);

    let listed = process.list().await.expect("no I/O");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].type_id, id(TIMING));
    assert!(listed[0].active);
    // The defaults of the base's vocabulary are filled in, as the registry
    // fills them.
    assert_eq!(listed[0].effective_traits["mode"], "standard");
    assert_eq!(listed[0].effective_traits["requires_step_up"], true);
    assert_eq!(listed[0].effective_traits["anonymous_exposable"], false);

    let declared = declaration_of(key(TIMING), &listed[0]).expect("a declaration");
    assert_eq!(declared.default_value, json!({ "timing": "advance" }));
    assert_eq!(declared.requires_step_up, Some(true));
}

#[tokio::test]
async fn the_schema_a_value_is_checked_against_is_resolved_in_this_process() {
    let process = ProcessPublishedSettings::from_documents([setting_type(TIMING, &guarded())]);
    let published = process
        .published_type(&key(TIMING))
        .await
        .expect("no I/O")
        .expect("the type of this process");

    let validator = jsonschema::validator_for(&published.resolved_schema).expect("a schema");
    let record = |value: Value| {
        json!({
            "type": id(TIMING),
            "tenant_id": "00000000-0000-0000-0000-000000000000",
            "value": value
        })
    };
    assert!(validator.is_valid(&record(json!({ "timing": "arrears" }))));
    assert!(!validator.is_valid(&record(json!({ "timing": "never" }))));
    assert!(!validator.is_valid(&record(json!("arrears"))));
}

#[tokio::test]
async fn a_setting_no_gear_of_this_process_publishes_has_no_type_here() {
    let process = ProcessPublishedSettings::from_documents([setting_type(TIMING, &guarded())]);
    let other = key("cf.bss.pricing.default_gl.v1~");
    assert_eq!(process.published_type(&other).await.expect("no I/O"), None);
}

#[tokio::test]
async fn the_base_is_this_services_own_whatever_a_manifest_carries_under_its_id() {
    // A manifest that states the base with step-up off by default.
    let mut base = setting_type_base_v2_schema();
    base["x-gts-traits-schema"]["properties"]["requires_step_up"]["default"] = json!(false);
    let process = ProcessPublishedSettings::from_documents([
        (
            GtsId::try_new(SETTING_TYPE_BASE_V2).expect("a GTS id"),
            base,
        ),
        setting_type(
            TIMING,
            &json!({ "scope_class": "local", "data_classification": "public" }),
        ),
    ]);
    let listed = process.list().await.expect("no I/O");
    assert_eq!(listed[0].effective_traits["requires_step_up"], true);
}

#[tokio::test]
async fn a_type_that_does_not_resolve_declares_nothing_and_is_named() {
    let process = ProcessPublishedSettings::from_documents([
        setting_type(TIMING, &guarded()),
        setting_type(
            "cf.bss.pricing.stray_trait.v1~",
            &json!({ "scope_class": "local", "data_classification": "public", "colour": "red" }),
        ),
    ]);
    let listed = process.list().await.expect("no I/O");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].type_id, id(TIMING));
    assert_eq!(process.unresolved().len(), 1);
    assert_eq!(
        process.unresolved()[0].0,
        id("cf.bss.pricing.stray_trait.v1~")
    );
}

#[tokio::test]
async fn a_type_whose_schema_builds_into_no_validator_declares_nothing_and_is_named() {
    // A pattern that is no regular expression, and a reference to a
    // definition the document does not carry: no validator builds from
    // either, so no value could be checked against it. Each is refused when
    // the types are read and costs its own setting; neither reaches the pass,
    // where a schema that does not build would fail the pass whole.
    const UNBUILT: &str = "cf.bss.pricing.unbuilt.v1~";
    for field in [
        json!({ "type": "string", "pattern": "(", "default": "advance" }),
        json!({ "$ref": "#/definitions/absent", "default": "advance" }),
    ] {
        let (unbuilt, mut document) = setting_type(UNBUILT, &guarded());
        document["properties"]["value"]["properties"]["timing"] = field.clone();
        let process = ProcessPublishedSettings::from_documents([
            setting_type(TIMING, &guarded()),
            (unbuilt, document),
        ]);
        let listed = process.list().await.expect("no I/O");
        assert_eq!(listed.len(), 1, "{field}: {listed:?}");
        assert_eq!(listed[0].type_id, id(TIMING));
        assert!(
            process
                .published_type(&key(UNBUILT))
                .await
                .expect("no I/O")
                .is_none(),
            "{field}"
        );
        assert_eq!(process.unresolved().len(), 1, "{field}");
        assert_eq!(process.unresolved()[0].0, id(UNBUILT));
    }
}

#[tokio::test]
async fn a_free_text_trait_longer_than_the_base_allows_declares_nothing() {
    // `domain_affinity` and `licence_feature` are stored with the
    // declaration, the first under an index, and a store refuses an indexed
    // text of a few kilobytes as a failure of the write, which fails the
    // pass whole. The base bounds both, so the type is refused when the
    // types are read: at the bound it is declared, one over it is not.
    const OVER: &str = "cf.bss.pricing.over_long.v1~";
    for name in ["domain_affinity", "licence_feature"] {
        let mut at_bound = guarded();
        at_bound[name] = json!("a".repeat(SETTING_TRAIT_TEXT_MAX_CHARS));
        let mut over = guarded();
        over[name] = json!("a".repeat(SETTING_TRAIT_TEXT_MAX_CHARS + 1));
        let process = ProcessPublishedSettings::from_documents([
            setting_type(TIMING, &at_bound),
            setting_type(OVER, &over),
        ]);
        let listed = process.list().await.expect("no I/O");
        assert_eq!(listed.len(), 1, "{name}: {listed:?}");
        assert_eq!(listed[0].type_id, id(TIMING), "{name}");
        assert_eq!(process.unresolved().len(), 1, "{name}");
        assert_eq!(process.unresolved()[0].0, id(OVER), "{name}");
    }
}

#[tokio::test]
async fn a_type_of_this_process_that_does_not_resolve_is_still_this_processs() {
    // It declares nothing and no value is checked against it, and the
    // registry's copy of it is compared with the gear's document all the
    // same: it is not reported as a type no gear of this process publishes.
    const STRAY: &str = "cf.bss.pricing.stray_trait.v1~";
    let stray = json!({ "scope_class": "local", "data_classification": "public", "colour": "red" });
    let process = Arc::new(ProcessPublishedSettings::from_documents([setting_type(
        STRAY, &stray,
    )]));
    assert_eq!(process.unresolved().len(), 1);
    assert!(process.list().await.expect("no I/O").is_empty());
    assert!(
        process
            .published_type(&key(STRAY))
            .await
            .expect("no I/O")
            .is_none()
    );

    let as_authored = PublishedTypeWatch::new(
        Arc::new(Listed(vec![held(STRAY, &stray, true)])),
        Arc::clone(&process),
    );
    assert_eq!(
        as_authored
            .divergences()
            .await
            .expect("the registry answers"),
        []
    );

    let revised = PublishedTypeWatch::new(
        Arc::new(Listed(vec![held(STRAY, &guarded(), true)])),
        Arc::clone(&process),
    );
    assert_eq!(
        revised.divergences().await.expect("the registry answers"),
        [(id(STRAY), Divergence::Revised)]
    );

    let deleted =
        PublishedTypeWatch::new(Arc::new(Listed(vec![held(STRAY, &stray, false)])), process);
    assert_eq!(
        deleted.divergences().await.expect("the registry answers"),
        [(id(STRAY), Divergence::Deleted)]
    );
}

/// A registry that lists what it is given.
struct Listed(Vec<PublishedSetting>);

#[async_trait]
impl PublishedSettings for Listed {
    async fn list(&self) -> Result<Vec<PublishedSetting>, DomainError> {
        Ok(self.0.clone())
    }
}

fn held(derived: &str, traits: &Value, active: bool) -> PublishedSetting {
    let (type_id, content) = setting_type(derived, traits);
    PublishedSetting {
        type_id: type_id.id().to_owned(),
        active,
        content,
        effective_traits: traits.clone(),
    }
}

#[tokio::test]
async fn what_the_registry_holds_otherwise_is_reported_and_changes_nothing() {
    let process = Arc::new(ProcessPublishedSettings::from_documents([
        setting_type(TIMING, &guarded()),
        setting_type("cf.bss.pricing.default_gl.v1~", &guarded()),
        setting_type("cf.bss.pricing.default_tax.v1~", &guarded()),
    ]));
    let lowered = json!({ "scope_class": "local", "data_classification": "public", "requires_step_up": false });
    let registry = Arc::new(Listed(vec![
        // Another publisher revised it: step-up dropped.
        held(TIMING, &lowered, true),
        // Another publisher deleted it.
        held("cf.bss.pricing.default_gl.v1~", &guarded(), false),
        // As its gear authored it.
        held("cf.bss.pricing.default_tax.v1~", &guarded(), true),
        // Published by a gear of another process.
        held("cf.other.gear.flag.v1~", &guarded(), true),
    ]));
    let watch = PublishedTypeWatch::new(registry, Arc::clone(&process));

    assert_eq!(
        watch.divergences().await.expect("the registry answers"),
        [
            (id(TIMING), Divergence::Revised),
            (id("cf.bss.pricing.default_gl.v1~"), Divergence::Deleted),
            (id("cf.other.gear.flag.v1~"), Divergence::NotOfThisProcess),
        ]
    );
    // The declaration is still the gear's own.
    let listed = process.list().await.expect("no I/O");
    let timing = listed
        .iter()
        .find(|setting| setting.type_id == id(TIMING))
        .expect("declared");
    assert_eq!(
        declaration_of(key(TIMING), timing)
            .expect("a declaration")
            .requires_step_up,
        Some(true)
    );
}
