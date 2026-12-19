//! Holds the contract in `contract.rs` to its behaviour, and generates `schemas/`
//! from it.
//!
//! The same declarations produce a committed document and the schema
//! types-registry registers, so a hand-edited document would describe a contract
//! the broker does not register. Regenerate rather than edit:
//!
//! ```text
//! GTS_REGEN=1 cargo test -p reports-sdk --features serde_json/preserve_order \
//!     --lib matches_committed_file
//! ```
//!
//! The filter runs only the `*_matches_committed_file` compares:
//! `the_crate_publishes_exactly_the_topic_and_the_three_event_types` reads the
//! files they rewrite and would race the writes. `preserve_order` keeps the
//! written files' key order; the compare does not need it.
//!
//! The committed-file compares run in every pass and compare content
//! (`serde_json::Value` equality), not bytes: key order and whitespace never
//! matter. A gts library change that alters an emitted document fails them until
//! it is regenerated. Drop the `GTS_REGEN=1` to compare instead of rewrite.

use serde_json::{Value, json};
use toolkit_gts::{InventoryInstance, InventoryTypeSchema, inventory};

use crate::{ReportCompletedV1, ReportReadyV1, ReportRequestedV1};
use toolkit_gts::gts_id;

const TOPIC_ID: &str = gts_id!("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1");

/// Path of a committed document, relative to the crate root.
fn schema_path(file: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("schemas")
        .join(file)
}

fn emitted(schema: &str) -> Value {
    serde_json::from_str(schema).expect("emitted GTS schema is valid JSON")
}

fn committed(file: &str) -> Value {
    let path = schema_path(file);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("committed document is valid JSON")
}

/// Asserts the committed document at `file` equals `generated`, or rewrites it
/// when `GTS_REGEN` is set. One switch for every document, so a regeneration can
/// never be partial. Two-space JSON with a trailing newline.
fn committed_matches(file: &str, generated: &Value, source: &str) {
    if std::env::var_os("GTS_REGEN").is_some() {
        let path = schema_path(file);
        let body = serde_json::to_string_pretty(generated).expect("serialise document");
        std::fs::write(&path, format!("{body}\n"))
            .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        return;
    }
    assert_eq!(
        &committed(file),
        generated,
        "{file} is out of date; regenerate it from {source} with \
         `GTS_REGEN=1 cargo test -p reports-sdk \
         --features serde_json/preserve_order --lib matches_committed_file`"
    );
}

/// A validator over `data_contract` of the emitted, unresolved schema; the
/// broker builds its publish validator from the resolved schema, and for these
/// object values both answer the same.
fn data_validator(schema: &str) -> jsonschema::Validator {
    let contract = event_broker_sdk::gts::data_contract(&emitted(schema));
    jsonschema::validator_for(&contract).expect("data contract compiles")
}

/// The topic instance as the inventory holds it.
fn topic_instance() -> Value {
    let Some(topic) = inventory::iter::<InventoryInstance>
        .into_iter()
        .find(|instance| instance.instance_id == TOPIC_ID)
    else {
        panic!("the inventory holds no instance {TOPIC_ID}");
    };
    (topic.payload_fn)()
}

/// A whole-number float amount passes the schema: JSON Schema counts `2000.0`
/// as an integer.
#[test]
fn requested_amounts_are_admitted_only_from_1_to_1_000_000() {
    let contract = data_validator(&ReportRequestedV1::gts_schema_with_refs_as_string());

    let expected = vec![
        (json!({"travel_cents": 1, "meals_cents": 1}), true),
        (
            json!({"travel_cents": 1_000_000, "meals_cents": 1_000_000}),
            true,
        ),
        (json!({"travel_cents": 2000, "meals_cents": 1500}), true),
        (json!({"travel_cents": 2000.0, "meals_cents": 1500}), true),
        (json!({"travel_cents": 0, "meals_cents": 1500}), false),
        (
            json!({"travel_cents": 1_000_001, "meals_cents": 1500}),
            false,
        ),
        (json!({"travel_cents": 2000, "meals_cents": 0}), false),
        (
            json!({"travel_cents": 2000, "meals_cents": 1_000_001}),
            false,
        ),
        (json!({"travel_cents": 2000}), false),
        (
            json!({"travel_cents": 2000, "meals_cents": 1500, "total_cents": 3500}),
            false,
        ),
    ];
    let actual: Vec<(Value, bool)> = expected
        .iter()
        .map(|(data, _)| (data.clone(), contract.is_valid(data)))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn a_ready_event_carries_only_the_report_id() {
    let schema = emitted(&ReportReadyV1::gts_schema_with_refs_as_string());
    let Some([base, own]) = schema["allOf"].as_array().map(Vec::as_slice) else {
        panic!("Ready's schema has no two-branch allOf: {schema}");
    };
    assert_eq!(base, &json!({"$ref": "gts://gts.cf.core.events.event.v1~"}));
    assert_eq!(
        own,
        &json!({
            "type": "object",
            "properties": {
                "data": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "report_id": {"type": "string", "format": "uuid"}
                    },
                    "required": ["report_id"]
                }
            },
            "required": ["data"]
        })
    );

    let contract = data_validator(&ReportReadyV1::gts_schema_with_refs_as_string());
    let expected = vec![
        (
            json!({"report_id": "0190f1a2-0000-7000-8000-0000000000b1"}),
            true,
        ),
        (
            json!({"report_id": "0190f1a2-0000-7000-8000-0000000000b1", "total_cents": 3500}),
            false,
        ),
        (json!({}), false),
    ];
    let actual: Vec<(Value, bool)> = expected
        .iter()
        .map(|(data, _)| (data.clone(), contract.is_valid(data)))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn a_completed_event_carries_no_data() {
    let schema = emitted(&ReportCompletedV1::gts_schema_with_refs_as_string());
    let Some([base, own]) = schema["allOf"].as_array().map(Vec::as_slice) else {
        panic!("Completed's schema has no two-branch allOf: {schema}");
    };
    assert_eq!(base, &json!({"$ref": "gts://gts.cf.core.events.event.v1~"}));
    assert_eq!(
        own,
        &json!({
            "type": "object",
            "properties": {
                "data": {
                    "type": ["object", "null"],
                    "additionalProperties": false,
                    "properties": {},
                    "required": []
                }
            }
        })
    );
    assert_eq!(schema.get("required"), None);
}

#[test]
fn each_event_type_names_the_reports_topic_and_its_subject_type() {
    let requested = emitted(&ReportRequestedV1::gts_schema_with_refs_as_string());
    let ready = emitted(&ReportReadyV1::gts_schema_with_refs_as_string());
    let completed = emitted(&ReportCompletedV1::gts_schema_with_refs_as_string());

    assert_eq!(
        requested["x-gts-traits"],
        json!({
            "topic": "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
            "partition_key": "/id"
        })
    );
    assert_eq!(
        ready["x-gts-traits"],
        json!({
            "topic": "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
            "partition_key": "/subject_tenant"
        })
    );
    assert_eq!(
        completed["x-gts-traits"],
        json!({
            "topic": "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            "allowed_subject_types": ["gts.fabrikam.finance.reports.activity.v1~"],
            "partition_key": "/subject_tenant"
        })
    );
}

/// The inventory is what types-registry registers at start, in any process that
/// links this crate.
#[test]
fn the_inventory_holds_the_topic_and_the_three_event_types() {
    let mut types: Vec<&str> = inventory::iter::<InventoryTypeSchema>
        .into_iter()
        .map(|schema| schema.type_id)
        .filter(|id| id.starts_with("gts.cf.core.events.event.v1~fabrikam.finance.reports."))
        .collect();
    types.sort_unstable();
    assert_eq!(
        types,
        vec![
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~",
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~",
        ]
    );

    let topics: Vec<(&str, Value)> = inventory::iter::<InventoryInstance>
        .into_iter()
        .filter(|instance| {
            instance
                .instance_id
                .starts_with("gts.cf.core.events.topic.v1~fabrikam.finance.reports.")
        })
        .map(|instance| (instance.instance_id, (instance.payload_fn)()))
        .collect();
    assert_eq!(
        topics,
        vec![(
            "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
            json!({
                "id": "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1",
                "description": "Expense report processing, every tenant",
                "retention": null
            }),
        )]
    );
}

/// This crate's own collector is what the reports gear publishes to the
/// platform registry before it starts: the four declarations, each the
/// committed document, and nothing else.
#[test]
fn the_crate_publishes_exactly_the_topic_and_the_three_event_types() {
    let declarations: Vec<(String, Value)> = crate::gts_declarations()
        .into_iter()
        .map(|(id, text)| {
            let document = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{id} is not valid JSON: {e}"));
            (id, document)
        })
        .collect();
    assert_eq!(
        declarations,
        vec![
            (
                "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~".to_owned(),
                committed(
                    "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~.schema.json"
                ),
            ),
            (
                "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~".to_owned(),
                committed(
                    "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~.schema.json"
                ),
            ),
            (
                "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~".to_owned(),
                committed(
                    "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~.schema.json"
                ),
            ),
            (
                TOPIC_ID.to_owned(),
                committed("gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1.json"),
            ),
        ]
    );
}

#[test]
fn requested_schema_matches_committed_file() {
    committed_matches(
        "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~.schema.json",
        &emitted(&ReportRequestedV1::gts_schema_with_refs_as_string()),
        "`ReportRequestedV1`",
    );
}

#[test]
fn ready_schema_matches_committed_file() {
    committed_matches(
        "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~.schema.json",
        &emitted(&ReportReadyV1::gts_schema_with_refs_as_string()),
        "`ReportReadyV1`",
    );
}

#[test]
fn completed_schema_matches_committed_file() {
    committed_matches(
        "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~.schema.json",
        &emitted(&ReportCompletedV1::gts_schema_with_refs_as_string()),
        "`ReportCompletedV1`",
    );
}

#[test]
fn topic_instance_matches_committed_file() {
    committed_matches(
        "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1.json",
        &topic_instance(),
        "the topic's `gts_instance!`",
    );
}
