//! The gear's three Event Broker topics and their event types.
//!
//! The cache topic with its `cache_invalidate` type, the activation topic with
//! its `change_notification` type, and the settings events topic with the seven
//! domain event types, ride the gear's manifest like the rest
//! of its link-time content: the platform registry admits them before any
//! application `init`, and the broker loads them from there on its
//! specification refresh. Nothing registers them at runtime.
//!
//! The documents are built by `crate::infra::event_schemas`, their one source;
//! this module only submits them. Each goes to the process-wide inventory and
//! to this crate's collector, as the SDK's `submit_type_schema!` does: a
//! document submitted only to the process-wide inventory is silently missing
//! from the published manifest. `toolkit_gts::local::gts_instance_raw!` takes
//! literal JSON and cannot call a builder, hence the two small macros below,
//! which name the `#[doc(hidden)]` collector `declare_gts_inventory!()`
//! generates (`crate::__toolkit_gts_inventory`).

use event_broker_sdk::gts::TopicV1;
use gts::GtsSchema as _;
use settings_service_sdk::gts::{
    ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE, DECLARATION_REACTIVATED_EVENT_TYPE,
    DECLARATION_REGISTERED_EVENT_TYPE, DECLARATION_RETIRED_EVENT_TYPE,
    DECLARATION_UPDATED_EVENT_TYPE, EVENTS_TOPIC_ID, SECRET_USED_EVENT_TYPE,
    VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
};

use crate::infra::event_schemas::{
    activation_topic_instance, cache_invalidate_event_type_schema, cache_topic_instance,
    change_notification_event_type_schema, declaration_reactivated_event_type_schema,
    declaration_registered_event_type_schema, declaration_retired_event_type_schema,
    declaration_updated_event_type_schema, events_topic_instance, secret_used_event_type_schema,
    value_change_failed_event_type_schema, value_changed_event_type_schema,
};

/// Submit one topic instance, built by `$payload_fn`, to the process-wide
/// inventory and to this crate's collector.
macro_rules! submit_topic {
    ($instance_id:expr, $payload_fn:expr) => {
        toolkit_gts::inventory::submit! {
            toolkit_gts::InventoryInstance {
                type_id: TopicV1::TYPE_ID,
                instance_id: $instance_id,
                payload_fn: $payload_fn,
            }
        }
        toolkit_gts::inventory::submit! {
            crate::__toolkit_gts_inventory::Instance(toolkit_gts::InventoryInstance {
                type_id: TopicV1::TYPE_ID,
                instance_id: $instance_id,
                payload_fn: $payload_fn,
            })
        }
    };
}

/// Submit one event type schema, built by `$schema_fn`, to the process-wide
/// inventory and to this crate's collector.
macro_rules! submit_event_type {
    ($type_id:expr, $schema_fn:expr) => {
        toolkit_gts::inventory::submit! {
            toolkit_gts::InventoryTypeSchema {
                type_id: $type_id,
                schema_fn: || $schema_fn().to_string(),
            }
        }
        toolkit_gts::inventory::submit! {
            crate::__toolkit_gts_inventory::TypeSchema(toolkit_gts::InventoryTypeSchema {
                type_id: $type_id,
                schema_fn: || $schema_fn().to_string(),
            })
        }
    };
}

// @cpt-begin:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-5
submit_topic!(CACHE_TOPIC_ID, cache_topic_instance);
submit_event_type!(
    CACHE_INVALIDATE_EVENT_TYPE,
    cache_invalidate_event_type_schema
);
// @cpt-end:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-5

// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-19
// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-11
submit_topic!(ACTIVATION_TOPIC_ID, activation_topic_instance);
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-11
// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-12
submit_event_type!(
    CHANGE_NOTIFICATION_EVENT_TYPE,
    change_notification_event_type_schema
);
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-12
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-19

// The settings events topic and the seven domain event types the Change
// Publisher puts on it (`crate::infra::domain_events`).
submit_topic!(EVENTS_TOPIC_ID, events_topic_instance);
submit_event_type!(VALUE_CHANGED_EVENT_TYPE, value_changed_event_type_schema);
submit_event_type!(
    VALUE_CHANGE_FAILED_EVENT_TYPE,
    value_change_failed_event_type_schema
);
submit_event_type!(
    DECLARATION_REGISTERED_EVENT_TYPE,
    declaration_registered_event_type_schema
);
submit_event_type!(
    DECLARATION_UPDATED_EVENT_TYPE,
    declaration_updated_event_type_schema
);
submit_event_type!(
    DECLARATION_RETIRED_EVENT_TYPE,
    declaration_retired_event_type_schema
);
submit_event_type!(
    DECLARATION_REACTIVATED_EVENT_TYPE,
    declaration_reactivated_event_type_schema
);
submit_event_type!(SECRET_USED_EVENT_TYPE, secret_used_event_type_schema);
