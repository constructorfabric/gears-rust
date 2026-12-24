#![allow(clippy::unwrap_used, clippy::needless_raw_string_hashes)]
//! The GTS example of the guide.
//!
//! It is not a documentation test, because those sometimes fail to link the
//! indirect dependencies of `gts` after a `cargo check` in the same target
//! directory. A test below compares this file with the guide instead.

use gts::store::GtsStore;
use serde_json::{Value, json};
use toolkit_data_classification::{DataClass, Exposed, PiiString, SchemaClassification};
use toolkit_gts::{GtsInstanceId, GtsSchema, gts_type_schema_template};

#[gts_type_schema_template(
    dir_path = "schemas",
    type_id = gts_id!("example.core.app.audit_event.v1~"),
    description = "Base type of all audit events",
    properties = "id,actor_email,subject_label,payload",
    base = true,
    gts_abstract = true
)]
pub struct AuditEventV1<P> {
    pub id: GtsInstanceId,
    pub actor_email: Exposed<PiiString>, // Audit needs the value
    pub subject_label: String,           // public in most events
    pub payload: P,
}

#[gts_type_schema_template(
    dir_path = "schemas",
    base = AuditEventV1,
    type_id = gts_id!("example.core.app.audit_event.v1~example.core.app.message_sent.v1~"),
    description = "A message was sent",
    properties = "template,recipient",
    // In this event the label is the name of a person. This describes the field again for
    // the JSON Schema of this event. The Rust field stays the `String` of the base type.
    overrides(AuditEventV1 = {
        subject_label: PiiString,
    })
    // Alternative with the same JSON Schema: keep the Rust type and add only the mark.
    // overrides(AuditEventV1 = {
    //     #[schemars(transform = toolkit_data_classification::classify::pii)]
    //     subject_label: String,
    // })
)]
pub struct MessageSentV1 {
    pub template: String,
    pub recipient: Exposed<PiiString>,
}

#[test]
fn the_example_works() -> Result<(), Box<dyn std::error::Error>> {
    // A gear gets the resolved schema from Types Registry (`resolved_schema`).
    // This example resolves it itself.
    let base = AuditEventV1::<()>::gts_schema_with_refs();
    let derived = MessageSentV1::gts_schema_with_refs();
    let mut store = GtsStore::new();
    for schema in [&base, &derived] {
        let id = schema["$id"].as_str().unwrap().trim_start_matches("gts://");
        store.register_schema(id, schema)?;
    }
    let resolved_schema = store.resolve_schema_refs(&derived)?;

    let classification = SchemaClassification::new(resolved_schema);
    let mut event = json!({
        "id": "example",
        "actor_email": "admin@example.com",
        "subject_label": "Maria Keller",
        "payload": { "template": "welcome", "recipient": "maria@example.com" }
    });
    classification.redact("", &mut event, DataClass::Public, &Value::Null);

    assert_eq!(
        event,
        json!({
            "id": "example",
            "actor_email": null,
            "subject_label": null,
            "payload": { "template": "welcome", "recipient": null }
        })
    );
    Ok(())
}

#[test]
fn the_guide_shows_this_example() {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let guide = include_str!("../../../docs/toolkit_unified_system/17_data_classification.md");
    let shown = guide
        .split("## GTS types")
        .nth(1)
        .and_then(|section| section.split("```rust,ignore\n").nth(1))
        .and_then(|rest| rest.split("```").next())
        .unwrap();
    let source = include_str!("guide_gts.rs");
    let (types, code) = shown.split_once("// A gear gets").unwrap();

    assert!(words(source).contains(&words(types)));
    assert!(words(source).contains(&words(code)));
}

#[test]
fn the_guide_shows_the_generated_schemas() {
    let guide = include_str!("../../../docs/toolkit_unified_system/17_data_classification.md");
    let section = guide.split("\n## GTS types\n").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    let shown: Vec<Value> = section
        .split("```json\n")
        .skip(1)
        .map(|rest| serde_json::from_str(rest.split("```").next().unwrap()).unwrap())
        .collect();

    assert_eq!(
        shown,
        [
            AuditEventV1::<()>::gts_schema_with_refs(),
            MessageSentV1::gts_schema_with_refs()
        ]
    );
}
