use std::collections::HashSet;
use std::path::PathBuf;

use crate::enums::TaskEventType;
use crate::gts;

/// The schema documents this crate must agree with.
fn schemas_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docs/schemas")
}

fn file_names(sub: &str) -> HashSet<String> {
    let dir = schemas_dir().join(sub);
    let entries = std::fs::read_dir(&dir);
    assert!(entries.is_ok(), "cannot read {}", dir.display());
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn read_json(sub: &str, name: &str) -> serde_json::Value {
    let path = schemas_dir().join(sub).join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(!text.is_empty(), "cannot read {}", path.display());
    serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
}

#[test]
fn base_types_and_entry_types_have_schema_documents() {
    let types = file_names("types");
    for id in [
        gts::TASK_TYPE,
        gts::QUEUE_TYPE,
        gts::ENTRY_TYPE,
        gts::ENTRY_NOTE,
        gts::ENTRY_WORK,
        gts::ENTRY_ISSUE,
        gts::ENTRY_MEASUREMENT,
        gts::ENTRY_OBSERVATION,
    ] {
        assert!(id.starts_with("gts.") && id.ends_with('~'), "{id}");
        assert!(
            types.contains(&format!("{id}.schema.json")),
            "no schema for {id}"
        );
    }
}

#[test]
fn well_known_instances_have_documents_with_the_same_id() {
    let instances = file_names("instances");
    for id in [
        gts::DEFAULT_QUEUE,
        gts::SYSTEM_QUEUE,
        gts::DEAD_LETTER_QUEUE,
        gts::TASK_EVENTS_TOPIC,
        gts::TASK_ENGINE_CONSUMER_GROUP,
    ] {
        let name = format!("{id}.json");
        assert!(instances.contains(&name), "no instance document for {id}");
        assert_eq!(read_json("instances", &name)["id"], id);
    }
}

#[test]
fn every_event_type_has_a_schema_document_and_no_document_is_left_over() {
    let types = file_names("types");
    let prefix = format!("{}{}", gts::EVENT_BASE_TYPE, gts::EVENT_NAMESPACE);
    let mut expected = HashSet::new();
    for event in TaskEventType::ALL
        .iter()
        .filter(|event| event.is_published())
    {
        let id = gts::event_type_id(*event).unwrap_or_default();
        assert!(id.starts_with(&prefix), "{event}");
        let name = format!("{id}.schema.json");
        assert!(types.contains(&name), "no schema for event {event}: {name}");
        expected.insert(name);
    }
    assert_eq!(gts::event_type_id(TaskEventType::Unknown), None);
    let event_files: HashSet<String> = types
        .into_iter()
        .filter(|n| n.starts_with(&prefix))
        .collect();
    assert_eq!(
        event_files, expected,
        "event schemas and TaskEventType differ"
    );
}

#[test]
fn permissions_match_their_instance_documents() {
    let instances = file_names("instances");
    let mut ids = HashSet::new();
    for permission in gts::PERMISSIONS {
        assert!(ids.insert(permission.id), "{} is repeated", permission.id);
        let name = format!("{}.json", permission.id);
        assert!(
            instances.contains(&name),
            "no document for {}",
            permission.id
        );
        let doc = read_json("instances", &name);
        assert_eq!(doc["id"], permission.id);
        assert_eq!(doc["resource_type"], permission.resource_type);
        assert_eq!(doc["action"], permission.action);
    }
    let documents = instances
        .iter()
        .filter(|n| n.contains(".authz.permission."))
        .count();
    assert_eq!(
        documents,
        gts::PERMISSIONS.len(),
        "a permission document has no constant"
    );
}
