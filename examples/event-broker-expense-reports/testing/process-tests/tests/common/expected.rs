//! The registry documents the tests expect, behind [`super`].

use std::path::Path;

use serde_json::Value;

/// A registry document the tests expect, committed in `tests/expected/`:
/// `file` read and parsed as JSON.
///
/// # Panics
///
/// Panics naming the file if it cannot be read or is not JSON.
pub fn expected_document(file: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/expected")
        .join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {file}: {error}"))
}
