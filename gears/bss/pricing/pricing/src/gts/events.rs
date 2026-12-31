//! The event contract of the gear (D-576): the catalog topic and its five event types.
//!
//! They ride the gear's manifest like its permissions: the platform registry admits them before
//! any application `init`, and the broker loads them from there. A broker that does not know the
//! topic or a type refuses the producer and every event of it.
//!
//! The payload schemas are open: an attribute may be added within a major version, and an event
//! written before it was added still passes. Every type keeps the broker's default partition key,
//! the event's tenant, so a tenant's events stay in order.
use crate::infra::{
    events::{
        APPROVAL_UNIT_SUBJECT_TYPE, ApprovalUnitDecided, PLAN_SUBJECT_TYPE,
        PRICE_BOOK_SUBJECT_TYPE, PlanRevisionPublished, PricesPublished, TOPIC,
    },
    reference_events::{
        PLAN_ITEM_SUBJECT_TYPE, PRICE_BOOK_ENTRY_SUBJECT_TYPE, PlanReferenceLost,
        PriceBookEntryReferenceLost,
    },
};
use event_broker_sdk::gts::TopicV1;
use serde_json::{Value, json};
use toolkit_gts::GtsSchema;
use toolkit_gts::local::gts_instance;

gts_instance! {
    TopicV1 {
        id: gts_id!("cf.core.events.topic.v1~cf.bss.pricing.catalog.v1"),
        description: "Pricing catalog: published prices and plan revisions, approval decisions and lost SKU references, ordered per tenant.".to_owned(),
        retention: None,
    }
}

fn uuid() -> Value {
    json!({ "type": "string", "format": "uuid" })
}
fn text() -> Value {
    json!({ "type": "string" })
}
/// A member that is written as `null` when there is no value.
fn nullable(mut schema: Value) -> Value {
    schema["type"] = json!([schema["type"], "null"]);
    schema
}
fn date() -> Value {
    json!({ "type": "string", "format": "date" })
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

fn prices_published() -> Value {
    let price = json!({
        "type": "object",
        "required": [
            "priceId", "priceBookEntryId", "dimValue", "effectiveFrom", "effectiveTo",
            "eligibility",
        ],
        "properties": {
            "priceId": uuid(),
            "priceBookEntryId": uuid(),
            "dimValue": nullable(text()),
            "effectiveFrom": date(),
            "effectiveTo": nullable(date()),
            "eligibility": text(),
            // Absent from an event written before the member was added.
            "state": text(),
        },
    });
    event_type(
        PricesPublished::TYPE_ID,
        "A prices unit was applied: every price whose window or state it changed.",
        PRICE_BOOK_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("bookId", uuid()),
            ("unitId", uuid()),
            ("prices", json!({ "type": "array", "items": price })),
            ("actorRef", uuid()),
        ],
    )
}
fn plan_revision_published() -> Value {
    event_type(
        PlanRevisionPublished::TYPE_ID,
        "A plan revision became the plan's published one.",
        PLAN_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("planId", uuid()),
            ("revisionId", uuid()),
            ("revNo", integer()),
            ("bookId", uuid()),
            ("supersededRevisionId", nullable(uuid())),
            ("unitId", uuid()),
            ("actorRef", uuid()),
        ],
    )
}
fn approval_unit_decided() -> Value {
    event_type(
        ApprovalUnitDecided::TYPE_ID,
        "An approval unit of pricing reached a terminal state.",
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
fn price_book_entry_reference_lost() -> Value {
    event_type(
        PriceBookEntryReferenceLost::TYPE_ID,
        "A price book entry lost its SKU reservation.",
        PRICE_BOOK_ENTRY_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("priceBookEntryId", uuid()),
            ("skuId", uuid()),
            ("reservationId", uuid()),
            ("actorRef", uuid()),
        ],
    )
}
fn plan_reference_lost() -> Value {
    event_type(
        PlanReferenceLost::TYPE_ID,
        "A plan item lost its SKU reservation, or a copied item never took one.",
        PLAN_ITEM_SUBJECT_TYPE,
        &[
            ("tenantId", uuid()),
            ("planId", uuid()),
            ("revisionId", uuid()),
            ("itemId", uuid()),
            ("skuId", uuid()),
            ("reservationId", nullable(uuid())),
            ("actorRef", uuid()),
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
submit_event_type!(PricesPublished, prices_published);
submit_event_type!(PlanRevisionPublished, plan_revision_published);
submit_event_type!(ApprovalUnitDecided, approval_unit_decided);
submit_event_type!(PriceBookEntryReferenceLost, price_book_entry_reference_lost);
submit_event_type!(PlanReferenceLost, plan_reference_lost);
