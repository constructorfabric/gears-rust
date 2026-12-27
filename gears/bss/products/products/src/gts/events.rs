//! The event contract of the gear (P-D-288): the catalog topic and its five event types.
//!
//! They ride the gear's manifest like its permissions: the platform registry admits them before
//! any application `init`, and the broker loads them from there. A broker that does not know the
//! topic or a type refuses the producer and every event of it.
//!
//! The payload schemas are open: an attribute may be added within a major version, and an event
//! written before it was added still passes. Every type keeps the broker's default partition key,
//! the event's tenant, so a tenant's events stay in order.
use crate::infra::broker::{
    APPROVAL_UNIT_SUBJECT_TYPE, ApprovalUnitDecided, ReferenceForceReleased, SKU_SUBJECT_TYPE,
    SkuChanged, SkuPublished, SkuRetired, TOPIC,
};
use event_broker_sdk::gts::TopicV1;
use serde_json::{Value, json};
use toolkit_gts::GtsSchema;
use toolkit_gts::local::gts_instance;

gts_instance! {
    TopicV1 {
        id: gts_id!("cf.core.events.topic.v1~cf.bss.products.catalog.v1"),
        description: "Product and SKU registry: SKU lifecycle, approval decisions and force-released references, ordered per tenant.".to_owned(),
        retention: None,
    }
}

fn uuid() -> Value {
    json!({ "type": "string", "format": "uuid" })
}
fn text() -> Value {
    json!({ "type": "string" })
}
fn integer() -> Value {
    json!({ "type": "integer" })
}

/// The event type `type_id` about a `subject_type` entity, whose `data` holds every one of `members`.
fn event_type(
    type_id: &str,
    description: &str,
    subject_type: &str,
    members: &[(&str, Value)],
) -> Value {
    let required: Vec<&str> = members.iter().map(|(name, _)| *name).collect();
    let properties: serde_json::Map<String, Value> = members
        .iter()
        .map(|(name, schema)| ((*name).to_owned(), schema.clone()))
        .collect();
    json!({
        "$id": format!("{}{type_id}", toolkit_gts::GTS_ID_URI_PREFIX),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": description,
        "x-gts-traits": {
            "topic": TOPIC,
            "allowed_subject_types": [subject_type],
            "partition_key": "/subject_tenant",
        },
        "type": "object",
        "allOf": [
            { "$ref": toolkit_gts::gts_uri!("cf.core.events.event.v1~") },
            {
                "type": "object",
                "properties": {
                    "data": {
                        "type": "object",
                        "required": required,
                        "properties": properties,
                    },
                },
            },
        ],
    })
}

fn sku_published() -> Value {
    event_type(
        SkuPublished::TYPE_ID,
        "A SKU was published.",
        SKU_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("skuId", uuid()),
            ("publishedVersion", integer()),
            ("actorRef", uuid()),
        ],
    )
}
fn sku_changed() -> Value {
    event_type(
        SkuChanged::TYPE_ID,
        "Approved business content of a SKU took effect.",
        SKU_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("skuId", uuid()),
            ("changed", json!({ "type": "array", "items": text() })),
            (
                "effectiveFrom",
                json!({ "type": "string", "format": "date" }),
            ),
            ("publishedVersion", integer()),
            ("actorRef", uuid()),
        ],
    )
}
fn sku_retired() -> Value {
    event_type(
        SkuRetired::TYPE_ID,
        "A SKU completed retirement.",
        SKU_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("skuId", uuid()),
            ("actorRef", uuid()),
        ],
    )
}
fn approval_unit_decided() -> Value {
    event_type(
        ApprovalUnitDecided::TYPE_ID,
        "An approval unit of the registry reached a terminal state.",
        APPROVAL_UNIT_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("unitId", uuid()),
            ("kind", text()),
            ("state", text()),
            ("generation", integer()),
            ("actors", json!({ "type": "array", "items": uuid() })),
        ],
    )
}
fn reference_force_released() -> Value {
    event_type(
        ReferenceForceReleased::TYPE_ID,
        "An operator released a reservation; its owner must reconcile the referenced object.",
        SKU_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("skuId", uuid()),
            ("referenceId", uuid()),
            ("owner", text()),
            ("kind", text()),
            ("refId", uuid()),
            ("actorRef", uuid()),
            ("reason", text()),
        ],
    )
}

/// Submit an event type to the process-wide inventory, which an embedded registry seeds from, and
/// to this crate's collector, which the gear publishes, as the `toolkit_gts::local` macros do.
macro_rules! submit_event_type {
    ($event:ty, $schema:path) => {
        const _: () = {
            const DECLARATION: toolkit_gts::InventoryTypeSchema =
                toolkit_gts::InventoryTypeSchema {
                    type_id: <$event>::TYPE_ID,
                    schema_fn: || $schema().to_string(),
                };
            toolkit_gts::inventory::submit! { DECLARATION }
            toolkit_gts::inventory::submit! {
                crate::__toolkit_gts_inventory::TypeSchema(DECLARATION)
            }
        };
    };
}
submit_event_type!(SkuPublished, sku_published);
submit_event_type!(SkuChanged, sku_changed);
submit_event_type!(SkuRetired, sku_retired);
submit_event_type!(ApprovalUnitDecided, approval_unit_decided);
submit_event_type!(ReferenceForceReleased, reference_force_released);
