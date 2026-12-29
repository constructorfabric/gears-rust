//! Tests for the gear's broker topics and event types (`gts::broker`).
//!
//! The broker loads topics and event types only from the platform registry,
//! which holds what the gear's manifest carries. A document submitted only to
//! the process-wide inventory reaches an embedded registry's legacy store at
//! best, and never the broker.

use settings_service_sdk::gts::{
    ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE,
};
use toolkit_gts::{InventoryInstance, InventoryTypeSchema};

use crate::infra::event_schemas::{
    activation_topic_instance, cache_invalidate_event_type_schema, cache_topic_instance,
    change_notification_event_type_schema,
};

const TOPICS: [&str; 2] = [CACHE_TOPIC_ID, ACTIVATION_TOPIC_ID];
const EVENT_TYPES: [&str; 2] = [CACHE_INVALIDATE_EVENT_TYPE, CHANGE_NOTIFICATION_EVENT_TYPE];

#[test]
fn both_topics_and_both_event_types_are_in_the_process_wide_inventory() {
    for topic in TOPICS {
        assert!(
            toolkit_gts::inventory::iter::<InventoryInstance>
                .into_iter()
                .any(|entry| entry.instance_id == topic),
            "`{topic}` is not in the process-wide inventory"
        );
    }
    for event_type in EVENT_TYPES {
        assert!(
            toolkit_gts::inventory::iter::<InventoryTypeSchema>
                .into_iter()
                .any(|entry| entry.type_id == event_type),
            "`{event_type}` is not in the process-wide inventory"
        );
    }
}

#[test]
fn both_topics_and_both_event_types_are_in_the_crate_collector() {
    let declared = crate::gts_declarations();
    for id in TOPICS.into_iter().chain(EVENT_TYPES) {
        assert!(
            declared.iter().any(|(declared, _)| declared == id),
            "`{id}` is not in the collector the gear publishes"
        );
    }
}

#[test]
fn what_is_submitted_is_what_the_builders_build() {
    let declared = crate::gts_declarations();
    let document = |id: &str| -> serde_json::Value {
        let (_, text) = declared
            .iter()
            .find(|(declared, _)| declared == id)
            .unwrap_or_else(|| panic!("`{id}` is in the collector"));
        serde_json::from_str(text).expect("the collector holds JSON")
    };
    assert_eq!(document(CACHE_TOPIC_ID), cache_topic_instance());
    assert_eq!(document(ACTIVATION_TOPIC_ID), activation_topic_instance());
    assert_eq!(
        document(CACHE_INVALIDATE_EVENT_TYPE),
        cache_invalidate_event_type_schema()
    );
    assert_eq!(
        document(CHANGE_NOTIFICATION_EVENT_TYPE),
        change_notification_event_type_schema()
    );
}

#[test]
fn the_events_topic_and_the_seven_domain_event_types_ride_the_manifest_as_built() {
    use crate::infra::event_schemas::{DOMAIN_EVENT_TYPES, events_topic_instance};
    use settings_service_sdk::gts::EVENTS_TOPIC_ID;

    let declared = crate::gts_declarations();
    let document = |id: &str| -> serde_json::Value {
        let (_, text) = declared
            .iter()
            .find(|(declared, _)| declared == id)
            .unwrap_or_else(|| panic!("`{id}` is not in the collector the gear publishes"));
        serde_json::from_str(text).expect("the collector holds JSON")
    };
    assert_eq!(document(EVENTS_TOPIC_ID), events_topic_instance());
    for (type_id, build) in DOMAIN_EVENT_TYPES {
        assert_eq!(document(type_id), build(), "{type_id}");
        assert!(
            toolkit_gts::inventory::iter::<InventoryTypeSchema>
                .into_iter()
                .any(|entry| entry.type_id == type_id),
            "`{type_id}` is not in the process-wide inventory"
        );
    }
    assert!(
        toolkit_gts::inventory::iter::<InventoryInstance>
            .into_iter()
            .any(|entry| entry.instance_id == EVENTS_TOPIC_ID),
        "the events topic is not in the process-wide inventory"
    );
}
