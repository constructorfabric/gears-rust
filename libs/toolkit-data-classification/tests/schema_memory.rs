#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
//! A small schema must not grow the process by hundreds of MiB, neither when it
//! is read nor when it is inspected: not because one property name is long, and
//! not because many fields have the same many schemas.
//!
//! This is the only test of the file, so nothing else changes the size of the
//! process. The rules behind it are tested in `rules.rs` without a measurement.

use serde_json::{Map, Value, json};
use toolkit_data_classification::{DataClass, IssueKind, SchemaClassification};

const LONG_NAME: usize = 64 << 10;
/// How much a small schema may add to the process. It was 200 to 600 MiB in each
/// of these cases. It is a few MiB now, and at most the 64 MiB that an inspection
/// may use before it stops.
const BUDGET: u64 = 100 << 20;

/// The resident size of this process, in bytes.
///
/// On Linux this is the highest size so far (`VmHWM`), so memory that was freed
/// again counts too. Elsewhere `ps` gives the current size, and the callers ask
/// while the result is still alive.
fn resident_bytes() -> u64 {
    let high_water = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status
                .lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))?;
            line.split_whitespace().next()?.parse::<u64>().ok()
        });
    let kib = high_water.unwrap_or_else(|| {
        let pid = std::process::id().to_string();
        let output = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap()
    });
    kib * 1024
}

fn assert_is_small(schema: &Value) {
    let size = serde_json::to_vec(schema).unwrap().len();
    assert!(size < 512 << 10, "the schema has {size} bytes");
}

#[test]
fn a_long_property_name_does_not_multiply_the_memory_of_a_schema() {
    let name = "a".repeat(LONG_NAME);

    // An embedded document with its own `$id` below the long name, and 10,000
    // nodes in it. Each of them belongs to this document.
    let branches: Vec<Value> = (0..10_000).map(|_| json!({})).collect();
    let embedded = json!({
        "properties": { name.clone(): { "$id": "http://example.com/a", "allOf": branches } }
    });
    assert_is_small(&embedded);
    let before = resident_bytes();
    let classification = SchemaClassification::new(embedded);
    let construction = resident_bytes().saturating_sub(before);
    drop(classification);

    // 3,000 embedded documents below the long name, next to each other. The way
    // to each of them starts with the name.
    let documents: Vec<Value> = (0..3_000)
        .map(|index| json!({ "$id": index.to_string() }))
        .collect();
    let siblings = json!({ "properties": { name.clone(): { "allOf": documents } } });
    assert_is_small(&siblings);
    let before = resident_bytes();
    let classification = SchemaClassification::new(siblings);
    let many_documents = resident_bytes().saturating_sub(before);
    drop(classification);

    // 5,000 fields below the long name. The location of each of them starts
    // with the name.
    let fields: Map<String, Value> = (0..5_000)
        .map(|index| (index.to_string(), json!({})))
        .collect();
    let many_fields = json!({ "properties": { name: { "properties": fields } } });
    assert_is_small(&many_fields);
    let classification = SchemaClassification::new(many_fields);
    let before = resident_bytes();
    let inspection = classification.inspect("");
    let inspected = resident_bytes().saturating_sub(before);
    drop(inspection);

    // 5,000 fields, and each of them has the same 5,000 schemas. Last, because
    // an inspection may use its whole budget before it stops.
    let branches: Vec<Value> = (0..5_000)
        .map(|index| {
            json!({
                "additionalProperties": { "x-cf-data-classification": "public" },
                "properties": { format!("a{index}"): {} }
            })
        })
        .collect();
    let combinations = json!({ "allOf": branches });
    assert_is_small(&combinations);
    let classification = SchemaClassification::new(combinations);
    let before = resident_bytes();
    let inspection = classification.inspect("");
    let combined = resident_bytes().saturating_sub(before);
    // A list of 5,000 schemas for each of the 5,000 fields needs 200 MiB, so the
    // inspection stops before.
    assert_eq!(inspection.strictest, DataClass::Secret);
    assert!(
        inspection
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::TooManyFields)
    );
    drop(inspection);

    let sizes = [construction, many_documents, inspected, combined];
    assert!(
        sizes.iter().all(|size| *size < BUDGET),
        "added to the process, in MiB: {:?}",
        sizes.map(|size| size >> 20)
    );
}
