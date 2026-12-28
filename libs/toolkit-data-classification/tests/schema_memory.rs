#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
//! A schema of about 100 KB must not grow the process by hundreds of MiB because
//! one property name is long, neither when it is read nor when it is inspected.
//!
//! This is the only test of the file, so nothing else changes the size of the
//! process. The rules behind it are tested in `rules.rs` without a measurement.

use serde_json::{Map, Value, json};
use toolkit_data_classification::SchemaClassification;

const LONG_NAME: usize = 64 << 10;
/// How much a schema below 128 KiB may add to the process. It was more than
/// 600 MiB, and it is a few MiB now.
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
    assert!(size < 128 << 10, "the schema has {size} bytes");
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

    assert!(
        construction < BUDGET && inspected < BUDGET,
        "reading the schema added {} MiB to the process, and the inspection {} MiB",
        construction >> 20,
        inspected >> 20
    );
}
