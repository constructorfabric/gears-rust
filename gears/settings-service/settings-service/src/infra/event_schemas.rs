//! The `cache_invalidate` broadcast: its body and the documents the Types
//! Registry holds for it. The body and its schemas live in the gear; the three
//! identifiers (`ACTIVATION_SUBJECT_TYPE`, `CACHE_TOPIC_ID`,
//! `CACHE_INVALIDATE_EVENT_TYPE`) and the subject type's schema are part of the
//! SDK, in `settings_service_sdk::gts`.
//!
//! The `change_notification` body is not defined here: it is the SDK's
//! (`settings_service_sdk::activation::ChangeNotification`), re-exported below
//! so the publisher and the consuming client read and write one definition;
//! only its event-type schema is built here.
//!
//! Every replica of the gear publishes one [`CacheInvalidation`] per tenant a
//! request touched on the cache topic and consumes the ones its peers publish.
//! The body is a thin event (ADR-003): it names *what* changed, never *to
//! what*, so a replica re-reads through its ordinary authorization.
//!
//! The event type is a derived schema of the broker's event base and the topic
//! an instance of its topic base. Both — and their activation counterparts
//! below — are published with the gear's manifest (`gts_publication(...)`),
//! admitted before any application `init`: `crate::gts` submits what these
//! builders build, and the broker loads them from the registry. The activation
//! subject type is this gear's own control-plane type, published with the
//! manifest as well, like the `setting_type` base; it is declared in the SDK,
//! beside its identifier.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use settings_service_sdk::gts::{
    ACTIVATION_SUBJECT_TYPE, ACTIVATION_TOPIC_ID, CACHE_INVALIDATE_EVENT_TYPE, CACHE_TOPIC_ID,
    CHANGE_NOTIFICATION_EVENT_TYPE, DECLARATION_REACTIVATED_EVENT_TYPE,
    DECLARATION_REGISTERED_EVENT_TYPE, DECLARATION_RETIRED_EVENT_TYPE, DECLARATION_SCHEMA,
    DECLARATION_UPDATED_EVENT_TYPE, EVENTS_TOPIC_ID, SECRET_USED_EVENT_TYPE,
    VALUE_CHANGE_FAILED_EVENT_TYPE, VALUE_CHANGED_EVENT_TYPE,
};

/// The `data` of a `cache_invalidate` event.
///
/// **Identifiers only.** There is no field for a setting value, a secret, a
/// secret reference or an actor, and none may be added: the broadcast reaches
/// every replica and the broker's retention, so what it carries must be safe
/// to read there. Unknown attributes are ignored on receipt, so an additive
/// attribute of the same event type is harmless to an older replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheInvalidation {
    /// The correlation id of the request that changed the values — or the id a
    /// reconcile pass of contributed declarations mints once per pass.
    pub change_set_id: Uuid,
    /// The tenant this broadcast covers, a bare lowercase UUID string; the root
    /// tenant's id for a platform-wide change.
    pub tenant: String,
    /// The full set of the request's changed setting keys at that tenant.
    pub changed_keys: Vec<String>,
    /// The subject's type, for a subject-scoped change. Absent in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_type: Option<String>,
    /// The subject's runtime id, for a subject-scoped change. Absent in v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<String>,
}

/// The `data` schema of [`CacheInvalidation`]. Unknown properties are allowed
/// so attributes can be added within a major version.
fn cache_invalidation_data_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "change_set_id": { "type": "string", "format": "uuid" },
            "tenant": { "type": "string" },
            "changed_keys": { "type": "array", "items": { "type": "string" } },
            "subject_type": { "type": "string" },
            "subject_id": { "type": "string" }
        },
        "required": ["change_set_id", "tenant", "changed_keys"]
    })
}

/// The derived event-type schema of [`CACHE_INVALIDATE_EVENT_TYPE`] on
/// [`CACHE_TOPIC_ID`]. It keeps the broker's default partition key
/// (`/subject_tenant`) and names [`ACTIVATION_SUBJECT_TYPE`] as its only allowed
/// subject type.
#[must_use]
pub fn cache_invalidate_event_type_schema() -> Value {
    derived_event_type_schema(
        CACHE_INVALIDATE_EVENT_TYPE,
        CACHE_TOPIC_ID,
        cache_invalidation_data_schema(),
        &[ACTIVATION_SUBJECT_TYPE],
    )
}

/// The event base's default partition key: the event's tenant.
const TENANT_POINTER: &str = "/subject_tenant";

/// Assembles the derived event-type schema document for `type_id`: the payload
/// contract as a narrowing of the base's `data` member, and the governing
/// metadata as `x-gts-traits`. The broker's SDK used to provide this; it now
/// declares event types through `#[gts_type_schema(base = EventV1, ..)]`, and
/// this gear keeps its payload schema hand-written, so it assembles the same
/// document itself.
///
/// A `data_schema` with no constraints of its own is rendered as the base's
/// `["object", "null"]` rather than as an empty schema: an empty schema admits
/// any JSON value, which is wider than the base's member, and a derived type
/// may only narrow.
fn derived_event_type_schema(
    type_id: &str,
    topic: &str,
    data_schema: Value,
    allowed_subject_types: &[&str],
) -> Value {
    json!({
        "$id": format!("{}{type_id}", toolkit_gts::GTS_ID_URI_PREFIX),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "x-gts-traits": {
            "topic": topic,
            "allowed_subject_types": allowed_subject_types,
            "partition_key": TENANT_POINTER,
        },
        "type": "object",
        "allOf": [
            { "$ref": toolkit_gts::gts_uri!("cf.core.events.event.v1~") },
            {
                "type": "object",
                "properties": {
                    "data": if data_schema.as_object().is_some_and(serde_json::Map::is_empty) {
                        json!({ "type": ["object", "null"] })
                    } else {
                        data_schema
                    },
                },
            },
        ],
    })
}

/// The cache topic as an instance of the broker's topic base, as the gear's
/// manifest carries it. Retention is left to the broker's configured default.
#[must_use]
pub fn cache_topic_instance() -> Value {
    json!({
        "id": CACHE_TOPIC_ID,
        "description": "Settings Service replica cache coherence: cache_invalidate broadcasts between the service's own replicas",
    })
}

// The body is the SDK's: the publishing service and the consuming SDK read and
// write one definition (`settings_service_sdk::activation`), identifiers only.
pub use settings_service_sdk::activation::{ChangeNotification, NotifiedKey};

/// The `data` schema of [`ChangeNotification`]. Unknown properties are allowed
/// so attributes can be added within a major version.
fn change_notification_data_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tenant": { "type": "string" },
            "subscriber": { "type": "string" },
            "changes": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "key": { "type": "string" },
                        "change_ref": { "type": "string", "format": "uuid" },
                        "changed_tenant": { "type": "string" }
                    },
                    "required": ["key", "change_ref"]
                }
            },
            "subject_type": { "type": "string" },
            "subject_id": { "type": "string" }
        },
        "required": ["tenant", "subscriber", "changes"]
    })
}

/// The derived event-type schema of [`CHANGE_NOTIFICATION_EVENT_TYPE`] on
/// [`ACTIVATION_TOPIC_ID`]. It keeps the broker's default partition key
/// (`/subject_tenant`) and names [`ACTIVATION_SUBJECT_TYPE`] as its only allowed
/// subject type.
#[must_use]
pub fn change_notification_event_type_schema() -> Value {
    derived_event_type_schema(
        CHANGE_NOTIFICATION_EVENT_TYPE,
        ACTIVATION_TOPIC_ID,
        change_notification_data_schema(),
        &[ACTIVATION_SUBJECT_TYPE],
    )
}

/// The activation topic as an instance of the broker's topic base, as the
/// gear's manifest carries it. Retention is left to the broker's configured
/// default.
#[must_use]
pub fn activation_topic_instance() -> Value {
    json!({
        "id": ACTIVATION_TOPIC_ID,
        "description": "Settings Service consumer activation: filtered change_notification events for the gears that subscribed to a setting",
    })
}

// The domain events' bodies are the SDK's (`settings_service_sdk::events`): the
// publishing service and a consuming gear read and write one definition.
pub use settings_service_sdk::events::{
    DeclarationChanged, SecretUsed, ValueChangeFailed, ValueChanged,
};

/// A `data` schema of string properties, each required. Unknown properties are
/// allowed, so attributes can be added within a major version.
fn strings_schema(required: &[&str], uuids: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    for name in required {
        let schema = if uuids.contains(name) {
            json!({ "type": "string", "format": "uuid" })
        } else {
            json!({ "type": "string" })
        };
        properties.insert((*name).to_owned(), schema);
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

/// [`strings_schema`] for a value event: `actor` is a string that may be
/// absent, and `actor_withheld` says it was withheld — the actor acted from
/// another tenant than the event's (`settings_service_sdk::events`).
fn actor_event_schema(required: &[&str]) -> Value {
    let mut schema = strings_schema(required, &["change_set_id"]);
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert("actor".to_owned(), json!({ "type": "string" }));
        properties.insert("actor_withheld".to_owned(), json!({ "type": "boolean" }));
    }
    schema
}

/// The `data` schema of [`ValueChanged`].
fn value_changed_data_schema() -> Value {
    actor_event_schema(&["key", "tenant", "change_set_id"])
}

/// The `data` schema of [`ValueChangeFailed`].
fn value_change_failed_data_schema() -> Value {
    actor_event_schema(&["key", "tenant", "reason", "change_set_id"])
}

/// The `data` schema of [`DeclarationChanged`].
fn declaration_changed_data_schema() -> Value {
    strings_schema(&["key", "actor"], &[])
}

/// The `data` schema of [`SecretUsed`].
fn secret_used_data_schema() -> Value {
    strings_schema(&["key", "tenant", "resolving_service", "request_id"], &[])
}

/// The derived event-type schema of a domain event type on [`EVENTS_TOPIC_ID`]:
/// the broker's default partition key (`/subject_tenant`) and the setting
/// declaration ([`DECLARATION_SCHEMA`]) as its only allowed subject type — a
/// domain event is about one setting, its `subject` the setting key.
fn domain_event_type_schema(type_id: &str, data_schema: Value) -> Value {
    derived_event_type_schema(type_id, EVENTS_TOPIC_ID, data_schema, &[DECLARATION_SCHEMA])
}

/// The derived event-type schema of [`VALUE_CHANGED_EVENT_TYPE`].
#[must_use]
pub fn value_changed_event_type_schema() -> Value {
    domain_event_type_schema(VALUE_CHANGED_EVENT_TYPE, value_changed_data_schema())
}

/// The derived event-type schema of [`VALUE_CHANGE_FAILED_EVENT_TYPE`].
#[must_use]
pub fn value_change_failed_event_type_schema() -> Value {
    domain_event_type_schema(
        VALUE_CHANGE_FAILED_EVENT_TYPE,
        value_change_failed_data_schema(),
    )
}

/// The derived event-type schema of [`DECLARATION_REGISTERED_EVENT_TYPE`].
#[must_use]
pub fn declaration_registered_event_type_schema() -> Value {
    domain_event_type_schema(
        DECLARATION_REGISTERED_EVENT_TYPE,
        declaration_changed_data_schema(),
    )
}

/// The derived event-type schema of [`DECLARATION_UPDATED_EVENT_TYPE`].
#[must_use]
pub fn declaration_updated_event_type_schema() -> Value {
    domain_event_type_schema(
        DECLARATION_UPDATED_EVENT_TYPE,
        declaration_changed_data_schema(),
    )
}

/// The derived event-type schema of [`DECLARATION_RETIRED_EVENT_TYPE`].
#[must_use]
pub fn declaration_retired_event_type_schema() -> Value {
    domain_event_type_schema(
        DECLARATION_RETIRED_EVENT_TYPE,
        declaration_changed_data_schema(),
    )
}

/// The derived event-type schema of [`DECLARATION_REACTIVATED_EVENT_TYPE`].
#[must_use]
pub fn declaration_reactivated_event_type_schema() -> Value {
    domain_event_type_schema(
        DECLARATION_REACTIVATED_EVENT_TYPE,
        declaration_changed_data_schema(),
    )
}

/// The derived event-type schema of [`SECRET_USED_EVENT_TYPE`].
#[must_use]
pub fn secret_used_event_type_schema() -> Value {
    domain_event_type_schema(SECRET_USED_EVENT_TYPE, secret_used_data_schema())
}

/// A builder of one event-type schema.
pub type SchemaBuilder = fn() -> Value;

/// Every domain event type on [`EVENTS_TOPIC_ID`] with the builder of its
/// schema, in the order the design lists them.
pub const DOMAIN_EVENT_TYPES: [(&str, SchemaBuilder); 7] = [
    (VALUE_CHANGED_EVENT_TYPE, value_changed_event_type_schema),
    (
        VALUE_CHANGE_FAILED_EVENT_TYPE,
        value_change_failed_event_type_schema,
    ),
    (
        DECLARATION_REGISTERED_EVENT_TYPE,
        declaration_registered_event_type_schema,
    ),
    (
        DECLARATION_UPDATED_EVENT_TYPE,
        declaration_updated_event_type_schema,
    ),
    (
        DECLARATION_RETIRED_EVENT_TYPE,
        declaration_retired_event_type_schema,
    ),
    (
        DECLARATION_REACTIVATED_EVENT_TYPE,
        declaration_reactivated_event_type_schema,
    ),
    (SECRET_USED_EVENT_TYPE, secret_used_event_type_schema),
];

/// The domain events topic as an instance of the broker's topic base, as the
/// gear's manifest carries it. Retention is left to the broker's configured
/// default.
#[must_use]
pub fn events_topic_instance() -> Value {
    json!({
        "id": EVENTS_TOPIC_ID,
        "description": "Settings Service domain events: values changed or refused, declarations registered, updated, retired or reactivated, and machine secret uses; identifiers only, never a value",
    })
}

#[cfg(test)]
#[path = "event_schemas_tests.rs"]
mod event_schemas_tests;
