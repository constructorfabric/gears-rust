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
//! the local macros register their builders with both collectors.

use settings_service_sdk::gts::{
    ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE, DECLARATION_REACTIVATED_EVENT_TYPE,
    DECLARATION_REGISTERED_EVENT_TYPE, DECLARATION_RETIRED_EVENT_TYPE,
    DECLARATION_UPDATED_EVENT_TYPE, EVENTS_TOPIC_ID, SECRET_USED_EVENT_TYPE,
    VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
};
use toolkit_gts::local::{gts_instance_from_fn, gts_type_schema_raw};

use crate::infra::event_schemas::{
    activation_topic_instance, cache_invalidate_event_type_schema, cache_topic_instance,
    change_notification_event_type_schema, declaration_reactivated_event_type_schema,
    declaration_registered_event_type_schema, declaration_retired_event_type_schema,
    declaration_updated_event_type_schema, events_topic_instance, secret_used_event_type_schema,
    value_change_failed_event_type_schema, value_changed_event_type_schema,
};

// @cpt-begin:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-5
gts_instance_from_fn!(CACHE_TOPIC_ID, cache_topic_instance);
gts_type_schema_raw!(CACHE_INVALIDATE_EVENT_TYPE, || {
    cache_invalidate_event_type_schema().to_string()
});
// @cpt-end:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-5

// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-19
// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-11
gts_instance_from_fn!(ACTIVATION_TOPIC_ID, activation_topic_instance);
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-11
// @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-12
gts_type_schema_raw!(CHANGE_NOTIFICATION_EVENT_TYPE, || {
    change_notification_event_type_schema().to_string()
});
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-12
// @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-19

// The settings events topic and the seven domain event types the Change
// Publisher puts on it (`crate::infra::domain_events`).
gts_instance_from_fn!(EVENTS_TOPIC_ID, events_topic_instance);
gts_type_schema_raw!(VALUE_CHANGED_EVENT_TYPE, || {
    value_changed_event_type_schema().to_string()
});
gts_type_schema_raw!(VALUE_CHANGE_FAILED_EVENT_TYPE, || {
    value_change_failed_event_type_schema().to_string()
});
gts_type_schema_raw!(DECLARATION_REGISTERED_EVENT_TYPE, || {
    declaration_registered_event_type_schema().to_string()
});
gts_type_schema_raw!(DECLARATION_UPDATED_EVENT_TYPE, || {
    declaration_updated_event_type_schema().to_string()
});
gts_type_schema_raw!(DECLARATION_RETIRED_EVENT_TYPE, || {
    declaration_retired_event_type_schema().to_string()
});
gts_type_schema_raw!(DECLARATION_REACTIVATED_EVENT_TYPE, || {
    declaration_reactivated_event_type_schema().to_string()
});
gts_type_schema_raw!(SECRET_USED_EVENT_TYPE, || secret_used_event_type_schema()
    .to_string());
