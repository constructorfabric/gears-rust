//! SDK-level unit tests for the tenant-metadata wire shapes.
//!
//! After the SDK slim-down (`MetadataSchemaId` newtype, `derive_schema_uuid`
//! helper, and the `MetadataValidationError` enum moved into the AM
//! impl crate), only the JSON-serialisable shapes are SDK
//! responsibility. The tests below pin:
//!
//! * `MetadataEntry` serde round-trip on the canonical RFC 3339 +
//!   chained-id shape.
//! * `ResolvedMetadata` wire shape (the body of the `resolved` route).
//! * `MetadataEntryFilterField` declared column set (sanity-pin
//!   against accidental wire-contract drift).

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "test helpers")]

use super::*;
use serde_json::json;
use time::macros::datetime;
use toolkit_gts::gts_id;

/// Canonical valid chained schema id used across positive-path tests.
const VALID_TYPE_ID: &str =
    gts_id!("cf.core.am.tenant_metadata.v1~vendor.app.metadata.branding.v1~");

fn valid_type_id() -> GtsTypeId {
    GtsTypeId::new(VALID_TYPE_ID)
}

#[test]
fn metadata_entry_serde_roundtrip() {
    let when = datetime!(2025-01-15 12:34:56 UTC);
    let entry = MetadataEntry::new(
        valid_type_id(),
        json!({"theme": "dark", "primary": "#3366ff"}),
        when,
    );

    let wire = serde_json::to_string(&entry).expect("serialize");
    assert!(wire.contains("\"type_id\":\""), "type_id key on wire");
    assert!(
        wire.contains("\"updated_at\":\""),
        "rfc3339 updated_at on wire"
    );

    let parsed: MetadataEntry = serde_json::from_str(&wire).expect("roundtrip");
    assert_eq!(parsed, entry);
}

#[test]
fn metadata_entry_type_id_serializes_as_plain_string() {
    // Pin the wire shape: `GtsTypeId` upstream serde forwards to
    // a plain JSON string. Switching the Rust API from `String` to
    // `GtsTypeId` MUST NOT alter the bytes on the wire.
    let entry = MetadataEntry::new(
        valid_type_id(),
        json!({"k": "v"}),
        datetime!(2025-01-01 00:00:00 UTC),
    );
    let value = serde_json::to_value(&entry).expect("serialize");
    let sid = value.get("type_id").expect("type_id key");
    assert!(
        sid.is_string(),
        "type_id MUST serialize as plain JSON string, got: {sid:?}"
    );
    assert_eq!(sid.as_str(), Some(VALID_TYPE_ID));
}

/// The REST entry body echoes `tenant_id` from the path; the SDK
/// projection ignores it rather than failing on it.
#[test]
fn metadata_entry_reads_the_rest_entry_body() {
    let tenant_id = uuid::Uuid::from_u128(0x42);
    let body = json!({
        "tenant_id": tenant_id,
        "type_id": VALID_TYPE_ID,
        "value": {"k": "v"},
        "updated_at": "2025-01-01T00:00:00Z",
    });
    let entry: MetadataEntry = serde_json::from_value(body).expect("REST entry body");
    assert_eq!(
        entry,
        MetadataEntry::new(
            valid_type_id(),
            json!({"k": "v"}),
            datetime!(2025-01-01 00:00:00 UTC),
        )
    );
}

#[test]
fn resolved_metadata_wire_shape() {
    let tenant_id = uuid::Uuid::from_u128(0x42);
    let hit = ResolvedMetadata::new(tenant_id, valid_type_id(), Some(json!({"k": "v"})));
    assert_eq!(
        serde_json::to_value(&hit).expect("serialize"),
        json!({
            "tenant_id": tenant_id,
            "type_id": VALID_TYPE_ID,
            "resolved": true,
            "value": {"k": "v"},
        })
    );

    // A miss has no `value` key at all, as the route sends it.
    let miss = ResolvedMetadata::new(tenant_id, valid_type_id(), None);
    let wire = json!({
        "tenant_id": tenant_id,
        "type_id": VALID_TYPE_ID,
        "resolved": false,
    });
    assert_eq!(serde_json::to_value(&miss).expect("serialize"), wire);
    let parsed: ResolvedMetadata = serde_json::from_value(wire).expect("deserialize");
    assert_eq!(parsed, miss);
}

#[test]
fn metadata_entry_filter_fields_are_pinned() {
    // Pinned: the `$filter` / `$orderby` allow-list is part of the
    // public SDK contract. A new column (e.g. `created_at`) is a
    // SemVer minor bump for AM SDK and SHOULD show up here.
    use toolkit_odata::filter::FilterField;

    let names: Vec<&'static str> = MetadataEntryFilterField::FIELDS
        .iter()
        .map(toolkit_odata::filter::FilterField::name)
        .collect();
    assert_eq!(
        names,
        vec!["updated_at", "schema_uuid"],
        "MetadataEntryQuery filter-field surface drifted; bump SDK minor + update doc-comment when intentional"
    );
}

#[test]
fn metadata_entry_omits_unknown_status_field_on_serialize() {
    // Pinned: the SDK shape has exactly three fields. A new field
    // appearing on the wire WITHOUT a corresponding struct addition
    // would silently round-trip as JSON. This test guards the
    // existing shape; SDK-minor field additions update the test.
    let entry = MetadataEntry::new(
        valid_type_id(),
        json!({"k": "v"}),
        datetime!(2025-01-01 00:00:00 UTC),
    );
    let value: serde_json::Value = serde_json::to_value(&entry).expect("serialize");
    let object = value.as_object().expect("object");
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    let mut keys_sorted = keys.clone();
    keys_sorted.sort_unstable();
    assert_eq!(
        keys_sorted,
        vec!["type_id", "updated_at", "value"],
        "MetadataEntry wire keys drifted"
    );
}
