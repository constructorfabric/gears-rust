//! The documents of one call read as setting types, and the types this
//! process keeps for the value check.

use serde_json::{Value, json};
use settings_service_sdk::SettingKey;
use settings_service_sdk::gts::{
    SETTING_TRAIT_TEXT_MAX_CHARS, SETTING_TYPE_BASE, SETTING_TYPE_BASE_V2,
    setting_type_base_v2_schema,
};

use super::{
    ResolvedSettingType, SettingTypes, UnreadSettingType, resolve, resolve_owned, stated_keys,
};
use crate::domain::contribution::published::declaration_of;
use crate::domain::contribution::reason;
use crate::infra::type_validator::PublishedTypeSource as _;

const TIMING: &str = "cf.bss.pricing.default_timing.v1~";

fn id(derived: &str) -> String {
    format!("{SETTING_TYPE_BASE_V2}{derived}")
}

fn key(derived: &str) -> SettingKey {
    SettingKey::parse(&id(derived)).expect("a well-formed key")
}

/// A setting type as a gear authors it.
fn setting_type(derived: &str, traits: &Value) -> Value {
    json!({
        "$id": format!("gts://{}", id(derived)),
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
    })
}

fn guarded() -> Value {
    json!({ "scope_class": "local", "data_classification": "public", "requires_step_up": true })
}

fn read(document: Value) -> ResolvedSettingType {
    let [read] = <[_; 1]>::try_from(resolve(&[document])).expect("one document, one reading");
    read.expect("a setting type")
}

/// What a refused document is named by, and why it is refused. The name is
/// the `$id` as it was written, scheme and all; here it is given without the
/// scheme every document of these tests states.
fn unread(read: &Result<ResolvedSettingType, UnreadSettingType>) -> (&str, &str) {
    let unread = read.as_ref().expect_err("not a setting type");
    let named = unread.named.as_str();
    (
        named.strip_prefix("gts://").unwrap_or(named),
        unread.refusal.0,
    )
}

#[test]
fn a_document_is_read_as_the_type_of_the_setting_its_id_names() {
    let resolved = read(setting_type(
        TIMING,
        &json!({ "scope_class": "local", "data_classification": "public" }),
    ));
    assert_eq!(resolved.key, key(TIMING));
    assert_eq!(resolved.setting.type_id, id(TIMING));
    // The defaults of the base's vocabulary are filled in, as the registry
    // fills them.
    assert_eq!(resolved.setting.effective_traits["mode"], "standard");
    assert_eq!(resolved.setting.effective_traits["requires_step_up"], true);
    assert_eq!(
        resolved.setting.effective_traits["anonymous_exposable"],
        false
    );

    let declared = declaration_of(key(TIMING), &resolved.setting).expect("a declaration");
    assert_eq!(declared.default_value, json!({ "timing": "advance" }));
    assert_eq!(declared.requires_step_up, Some(true));
}

#[test]
fn an_id_without_the_gts_scheme_is_refused_by_name() {
    // A GTS type names itself `gts://<type id>`; the bare id is the same key
    // spelt in a way no registry would admit, and is refused here too.
    let mut bare = setting_type(TIMING, &guarded());
    bare["$id"] = json!(id(TIMING));
    let reads = resolve(&[bare]);
    assert_eq!(
        unread(&reads[0]),
        (id(TIMING).as_str(), reason::SETTING_TYPE_INVALID)
    );
}

#[test]
fn the_schema_a_value_is_checked_against_is_resolved_in_this_process() {
    let published = read(setting_type(TIMING, &guarded())).published;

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

#[test]
fn a_document_that_is_not_a_setting_type_is_named_and_costs_no_other_its_reading() {
    let mut nameless = setting_type(TIMING, &guarded());
    nameless.as_object_mut().expect("an object").remove("$id");
    // The base itself, a type under the call-declared base, and a type that
    // is no setting at all.
    let mut base = setting_type_base_v2_schema();
    base["$id"] = json!(format!("gts://{SETTING_TYPE_BASE_V2}"));
    let mut by_call = setting_type(TIMING, &guarded());
    by_call["$id"] = json!(format!("gts://{SETTING_TYPE_BASE}{TIMING}"));
    let other = json!({ "$id": "gts://gts.cf.bss.pricing.money.v1~", "type": "object" });

    let reads = resolve(&[
        nameless,
        base,
        by_call,
        other,
        setting_type(TIMING, &guarded()),
    ]);
    assert_eq!(reads.len(), 5);
    assert_eq!(unread(&reads[0]), ("#0", reason::NOT_A_SETTING_TYPE));
    assert_eq!(
        unread(&reads[1]),
        (SETTING_TYPE_BASE_V2, reason::NOT_A_SETTING_TYPE)
    );
    assert_eq!(unread(&reads[2]).1, reason::NOT_A_SETTING_TYPE);
    assert_eq!(
        unread(&reads[3]),
        ("gts.cf.bss.pricing.money.v1~", reason::NOT_A_SETTING_TYPE)
    );
    assert_eq!(reads[4].as_ref().expect("a setting type").key, key(TIMING));
}

#[test]
fn a_type_handed_in_twice_in_one_call_is_read_once() {
    let lowered = json!({ "scope_class": "local", "data_classification": "public", "requires_step_up": false });
    let reads = resolve(&[
        setting_type(TIMING, &guarded()),
        setting_type(TIMING, &lowered),
    ]);
    // The first is the type; the second is refused, not read in its place.
    let first = reads[0].as_ref().expect("a setting type");
    assert_eq!(first.setting.effective_traits["requires_step_up"], true);
    assert_eq!(
        unread(&reads[1]),
        (id(TIMING).as_str(), reason::NOT_A_SETTING_TYPE)
    );
}

#[test]
fn the_base_is_this_services_own_whatever_a_caller_hands_in_under_its_id() {
    // A caller that states the base with step-up off by default.
    let mut base = setting_type_base_v2_schema();
    base["$id"] = json!(format!("gts://{SETTING_TYPE_BASE_V2}"));
    base["x-gts-traits-schema"]["properties"]["requires_step_up"]["default"] = json!(false);
    let reads = resolve(&[
        base,
        setting_type(
            TIMING,
            &json!({ "scope_class": "local", "data_classification": "public" }),
        ),
    ]);
    assert_eq!(unread(&reads[0]).1, reason::NOT_A_SETTING_TYPE);
    let timing = reads[1].as_ref().expect("a setting type");
    assert_eq!(timing.setting.effective_traits["requires_step_up"], true);
}

#[test]
fn a_type_that_does_not_resolve_is_named_and_costs_no_other_its_reading() {
    const STRAY: &str = "cf.bss.pricing.stray_trait.v1~";
    let reads = resolve(&[
        setting_type(TIMING, &guarded()),
        setting_type(
            STRAY,
            &json!({ "scope_class": "local", "data_classification": "public", "colour": "red" }),
        ),
    ]);
    assert_eq!(reads[0].as_ref().expect("a setting type").key, key(TIMING));
    assert_eq!(
        unread(&reads[1]),
        (id(STRAY).as_str(), reason::SETTING_TYPE_INVALID)
    );
}

#[test]
fn a_type_that_names_a_type_the_call_does_not_carry_does_not_resolve() {
    // A setting type is resolved over this service's base, the types the
    // code of this process declares and the setting types of the same call.
    // A type only the registry holds is not one of them: it is not asked.
    const MONEY: &str = "cf.bss.pricing.rounding.v1~";
    let mut document = setting_type(MONEY, &guarded());
    document["properties"]["value"]["properties"]["timing"] =
        json!({ "$ref": "gts://gts.cf.bss.pricing.money.v1~" });
    let reads = resolve(&[document]);
    assert_eq!(
        unread(&reads[0]),
        (id(MONEY).as_str(), reason::SETTING_TYPE_INVALID)
    );
}

/// A setting type the code of this process declares at link time, as a gear's
/// code does for the type it publishes: without the step-up the document
/// handed in below asks for.
#[test]
fn a_document_under_another_modules_key_is_not_what_the_others_are_resolved_over() {
    // A gear hands in a document under a key another module declared, and a
    // type of its own that names it. The first is that module's to state: it
    // is refused before it is read, so the second is not resolved over a
    // substitute for a type its owner handed in.
    const NAMING: &str = "cf.bss.pricing.rounding.v1~";
    let substitute = setting_type(TIMING, &guarded());
    let mut naming = setting_type(NAMING, &guarded());
    naming["properties"]["value"]["properties"]["timing"] =
        json!({ "$ref": format!("gts://{}", id(TIMING)) });
    let documents = [substitute, naming];
    assert_eq!(stated_keys(&documents), [key(TIMING), key(NAMING)]);

    // Both the caller's own: the second resolves over the first.
    let own = resolve(&documents);
    assert_eq!(own[1].as_ref().expect("a setting type").key, key(NAMING));

    let foreign = std::collections::BTreeSet::from([id(TIMING)]);
    let reads = resolve_owned(&documents, &foreign);
    assert_eq!(unread(&reads[0]), (id(TIMING).as_str(), reason::NOT_OWNER));
    assert_eq!(
        unread(&reads[1]),
        (id(NAMING).as_str(), reason::SETTING_TYPE_INVALID)
    );
}

const LINKED: &str = "cf.bss.pricing.linked.v1~";

fn linked_in_code() -> String {
    setting_type(
        LINKED,
        &json!({ "scope_class": "local", "data_classification": "public" }),
    )
    .to_string()
}

toolkit_gts::inventory::submit! {
    toolkit_gts::InventoryTypeSchema {
        type_id: "gts.cf.core.settings.setting_type.v2~cf.bss.pricing.linked.v1~",
        schema_fn: linked_in_code,
    }
}

#[test]
fn a_setting_type_is_the_document_handed_in_whatever_the_code_declares_under_its_id() {
    // The types the code declares are there to be named by a setting type.
    // A setting type among them is not read: the declaration is the document
    // of the call, and one that differs from the code's is not a conflict.
    let handed = setting_type(LINKED, &guarded());
    let resolved = read(handed.clone());
    assert_eq!(resolved.key, key(LINKED));
    assert_eq!(resolved.setting.content, handed);
    assert_eq!(
        resolved.published.effective_traits["requires_step_up"],
        json!(true)
    );

    // Nor does another setting type get it by naming it: a setting type is
    // known to a call only when the call carries it.
    let mut naming = setting_type(TIMING, &guarded());
    naming["properties"]["value"]["properties"]["timing"] =
        json!({ "$ref": format!("gts://{}", id(LINKED)) });
    let reads = resolve(&[naming]);
    assert_eq!(
        unread(&reads[0]),
        (id(TIMING).as_str(), reason::SETTING_TYPE_INVALID)
    );
}

#[test]
fn a_type_whose_schema_builds_into_no_validator_is_refused_when_it_is_read() {
    // A pattern that is no regular expression, and a reference to a
    // definition the document does not carry: no validator builds from
    // either, so no value could be checked against it. Each is refused when
    // the document is read and costs its own setting; neither reaches the
    // reconcile, where a schema that does not build would fail the call
    // whole.
    const UNBUILT: &str = "cf.bss.pricing.unbuilt.v1~";
    for field in [
        json!({ "type": "string", "pattern": "(", "default": "advance" }),
        json!({ "$ref": "#/definitions/absent", "default": "advance" }),
    ] {
        let mut document = setting_type(UNBUILT, &guarded());
        document["properties"]["value"]["properties"]["timing"] = field.clone();
        let reads = resolve(&[setting_type(TIMING, &guarded()), document]);
        assert_eq!(
            reads[0].as_ref().expect("a setting type").key,
            key(TIMING),
            "{field}"
        );
        assert_eq!(
            unread(&reads[1]),
            (id(UNBUILT).as_str(), reason::SETTING_TYPE_INVALID),
            "{field}"
        );
    }
}

#[test]
fn a_free_text_trait_longer_than_the_base_allows_is_refused_when_it_is_read() {
    // `domain_affinity` and `licence_feature` are stored with the
    // declaration, the first under an index, and a store refuses an indexed
    // text of a few kilobytes as a failure of the write, which fails the
    // call whole. The base bounds both, so the type is refused when it is
    // read: at the bound it is a setting type, one over it is not.
    const OVER: &str = "cf.bss.pricing.over_long.v1~";
    for name in ["domain_affinity", "licence_feature"] {
        let mut at_bound = guarded();
        at_bound[name] = json!("a".repeat(SETTING_TRAIT_TEXT_MAX_CHARS));
        let mut over = guarded();
        over[name] = json!("a".repeat(SETTING_TRAIT_TEXT_MAX_CHARS + 1));
        let reads = resolve(&[setting_type(TIMING, &at_bound), setting_type(OVER, &over)]);
        assert_eq!(
            reads[0].as_ref().expect("a setting type").key,
            key(TIMING),
            "{name}"
        );
        assert_eq!(
            unread(&reads[1]),
            (id(OVER).as_str(), reason::SETTING_TYPE_INVALID),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_setting_no_gear_of_this_process_handed_in_has_no_type_here() {
    let types = SettingTypes::new();
    assert_eq!(
        types.published_type(&key(TIMING)).await.expect("no I/O"),
        None
    );

    let resolved = read(setting_type(TIMING, &guarded()));
    types.hold(&resolved.key, resolved.published.clone());
    assert_eq!(
        types.published_type(&key(TIMING)).await.expect("no I/O"),
        Some(resolved.published)
    );
    let other = key("cf.bss.pricing.default_gl.v1~");
    assert_eq!(types.published_type(&other).await.expect("no I/O"), None);
}

#[tokio::test]
async fn a_staged_type_is_read_by_the_reconcile_of_its_call_and_by_no_value_write() {
    let types = std::sync::Arc::new(SettingTypes::new());
    let reconcile = types.during_reconcile();
    let earlier = read(setting_type(TIMING, &guarded()));
    assert!(types.hold(&earlier.key, earlier.published.clone()));
    assert!(
        !types.hold(&earlier.key, earlier.published.clone()),
        "the same type again changes nothing"
    );

    // The next call hands in another document for the key.
    let mut loose = guarded();
    loose["requires_step_up"] = json!(false);
    let next = read(setting_type(TIMING, &loose));
    types.stage(&next.key, next.published.clone());

    assert_eq!(
        reconcile
            .published_type(&key(TIMING))
            .await
            .expect("no I/O"),
        Some(next.published)
    );
    assert_eq!(
        types.published_type(&key(TIMING)).await.expect("no I/O"),
        Some(earlier.published.clone()),
        "a value write reads the type held"
    );

    // The call is over and its declaration was refused: nothing is left of
    // the staged type, for the reconcile of the next call either.
    types.unstage_all();
    assert_eq!(
        reconcile
            .published_type(&key(TIMING))
            .await
            .expect("no I/O"),
        Some(earlier.published)
    );
}

#[tokio::test]
async fn the_type_handed_in_last_is_the_one_a_value_is_checked_against() {
    let types = SettingTypes::new();
    let first = read(setting_type(TIMING, &guarded()));
    types.hold(&first.key, first.published);

    let mut widened = setting_type(TIMING, &guarded());
    widened["properties"]["value"]["properties"]["timing"]["enum"] =
        json!(["advance", "arrears", "on_delivery"]);
    let second = read(widened);
    types.hold(&second.key, second.published.clone());

    assert_eq!(
        types.published_type(&key(TIMING)).await.expect("no I/O"),
        Some(second.published)
    );
}
