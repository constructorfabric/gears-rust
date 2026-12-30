#![cfg(unix)]
#![expect(clippy::unwrap_used, reason = "a test fails if a value is missing")]
//! A small schema and a small document must not make a redaction build hundreds
//! of MiB: not because an object has many properties and the schema has many
//! branches for each of them, and not because very many small values are hidden.
//!
//! The memory is freed again when the call returns, so a thread reads the size
//! of the process while the call runs. This is the only test of the file, so
//! nothing else changes the size of the process. The rules behind it are tested
//! in `rules.rs` without a measurement.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Map, Value, json};
use toolkit_data_classification::{DataClass, RedactError, SchemaClassification, lint_schema};

/// How much a redaction may add to the process if it hides nothing. It was
/// 32 MiB in these cases, and it grew with the properties multiplied by the
/// branches. It is below 1 MiB now, plus a copy of the schema in the linter.
const BUDGET: u64 = 12 << 20;
/// The same if it hides something: the 64 MiB that its paths may need. It was
/// 170 MiB in this case.
const BUDGET_OF_PATHS: u64 = 64 << 20;

/// The resident size of this process, in bytes.
///
/// On Linux this is the highest size so far (`VmHWM`), so memory that was freed
/// again counts too. Elsewhere `ps` gives the current size.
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

/// What `work` returns, and how much the process grew at most while it ran.
fn with_peak<T>(work: impl FnOnce() -> T) -> (T, u64) {
    let before = resident_bytes();
    let is_done = Arc::new(AtomicBool::new(false));
    let highest = Arc::new(AtomicU64::new(0));
    let reader = {
        let is_done = Arc::clone(&is_done);
        let highest = Arc::clone(&highest);
        std::thread::spawn(move || {
            while !is_done.load(Ordering::Relaxed) {
                highest.fetch_max(resident_bytes(), Ordering::Relaxed);
            }
        })
    };
    let result = work();
    highest.fetch_max(resident_bytes(), Ordering::Relaxed);
    is_done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    (
        result,
        highest.load(Ordering::Relaxed).saturating_sub(before),
    )
}

fn assert_is_small(value: &Value) {
    let size = serde_json::to_vec(value).unwrap().len();
    assert!(size < 512 << 10, "the value has {size} bytes");
}

/// 1,024 branches, and each of them has a schema for every property.
fn branches() -> Vec<Value> {
    (0..1_024)
        .map(|_| json!({ "additionalProperties": {} }))
        .collect()
}

/// 4,000 properties without a class.
fn wide_object() -> Value {
    let properties: Map<String, Value> = (0..4_000)
        .map(|index| (format!("p{index}"), json!("x")))
        .collect();
    Value::Object(properties)
}

#[test]
fn a_redaction_does_not_multiply_the_memory_of_a_schema_and_a_document() {
    // A list of the 1,024 schemas for each of the 4,000 properties needs 32 MiB.
    let schema = json!({ "allOf": branches() });
    let mut value = wide_object();
    assert_is_small(&schema);
    assert_is_small(&value);
    let classification = SchemaClassification::new(schema);
    let (hidden, properties) =
        with_peak(|| classification.redact("", &mut value, DataClass::Public, &json!("*")));
    assert_eq!(hidden, Ok(Vec::new()));
    assert_eq!(value, wide_object());
    drop(classification);

    // The same for a default, which the linter redacts.
    let with_default = json!({ "allOf": branches(), "default": wide_object() });
    assert_is_small(&with_default);
    let (issues, default) = with_peak(|| lint_schema(&with_default));
    assert_eq!(issues, []);

    // 2,000,000 hidden values in a document of 4 MB. Each of them has a path of
    // a few bytes, but a text and its place in a list need far more than that.
    let classification = SchemaClassification::new(json!({
        "items": { "x-cf-data-classification": "pii" }
    }));
    let mut value = Value::Array(vec![json!(1); 2_000_000]);
    let (hidden, paths) =
        with_peak(|| classification.redact("", &mut value, DataClass::Public, &Value::Null));
    // Not the paths themselves: a failure must not print millions of them.
    let hidden = hidden.map(|paths| paths.len());

    let sizes = [properties, default, paths];
    assert!(
        properties < BUDGET && default < BUDGET && paths < BUDGET_OF_PATHS,
        "added to the process, in MiB: {:?}",
        sizes.map(|size| size >> 20)
    );
    assert_eq!(hidden, Err(RedactError::TooManyPaths));
    assert_eq!(value, Value::Null);
}
