//! The broker documents the gear publishes are accepted by the real types
//! registry: the two topics and the two event types are in the link-time
//! inventory beside the platform's and the activation subject type, and every
//! entity validates when the registry switches to ready.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use cf_gears_settings_service::infra::event_schemas::cache_invalidate_event_type_schema;
use serde_json::Value;
use settings_service_sdk::gts::{
    ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE,
};
use types_registry::config::TypesRegistryConfig;
use types_registry::domain::TypesRegistryService;
use types_registry::infra::InMemoryGtsRepository;
use types_registry_sdk::RegisterResult;

/// The identifier a document carries: an instance's `id`, a schema's `$id`.
fn id_of(document: &Value) -> Option<&str> {
    document
        .get("$id")
        .or_else(|| document.get("id"))
        .and_then(Value::as_str)
        .map(|id| id.trim_start_matches(toolkit_gts::GTS_ID_URI_PREFIX))
}

/// The process-wide inventory: the platform's (the event and topic bases are
/// linked through `event_broker_sdk`) and this gear's.
fn inventory() -> Vec<Value> {
    use event_broker_sdk as _;

    let mut entities = toolkit_gts::all_inventory_type_schemas().unwrap();
    entities.extend(toolkit_gts::all_inventory_instances().unwrap());
    entities
}

/// Registers `entities` in a fresh registry and switches it to ready, which
/// validates every entity.
fn register_and_validate(entities: Vec<Value>) -> Result<(), String> {
    let config = TypesRegistryConfig::default();
    let service = TypesRegistryService::new(
        Arc::new(InMemoryGtsRepository::new(config.to_gts_config())),
        config,
    );
    for result in service.register(entities) {
        if let RegisterResult::Err { gts_id, error } = result {
            return Err(format!("{gts_id:?} rejected: {error:?}"));
        }
    }
    service
        .switch_to_ready()
        .map_err(|err| format!("validation failed: {err:?}"))
}

#[test]
fn the_topics_and_event_types_in_the_inventory_validate_in_the_real_registry() {
    let entities = inventory();
    for id in [
        CACHE_TOPIC_ID,
        ACTIVATION_TOPIC_ID,
        CACHE_INVALIDATE_EVENT_TYPE,
        CHANGE_NOTIFICATION_EVENT_TYPE,
    ] {
        assert!(
            entities.iter().any(|entity| id_of(entity) == Some(id)),
            "`{id}` is in the link-time inventory"
        );
    }
    register_and_validate(entities).unwrap();
}

#[test]
fn a_data_schema_that_widens_the_base_is_refused() {
    // Control: the registry does check `data` against the event base, so the
    // test above would catch an incompatible generated schema.
    let mut widened = cache_invalidate_event_type_schema();
    widened["allOf"][1]["properties"]["data"] = serde_json::json!({ "type": "string" });
    let mut entities: Vec<Value> = inventory()
        .into_iter()
        .filter(|entity| id_of(entity) != Some(CACHE_INVALIDATE_EVENT_TYPE))
        .collect();
    entities.push(widened);
    assert!(register_and_validate(entities).is_err());
}
