//! Canonical bytes and identity hashes.
//!
//! Two requests are "the same" when their canonical JSON is the same:
//! object members sorted by name, no insignificant whitespace. Identities
//! are SHA-256 over length-prefixed parts, so no choice of part values can
//! make two different part lists hash alike.

use serde_json::Value;
use toolkit_security::crypto::hash::Sha256;

fn write_canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        Value::Object(members) => {
            let mut names: Vec<&String> = members.keys().collect();
            names.sort_unstable();
            out.push(b'{');
            for (index, name) in names.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(Value::String(name.clone()).to_string().as_bytes());
                out.push(b':');
                if let Some(member) = members.get(name) {
                    write_canonical(member, out);
                }
            }
            out.push(b'}');
        }
        // Null, booleans, numbers and strings have one compact form.
        scalar => out.extend_from_slice(scalar.to_string().as_bytes()),
    }
}

/// The canonical bytes of a JSON value.
#[must_use]
pub fn canonical_json(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(value, &mut out);
    out
}

/// SHA-256 over the parts, each prefixed with its length.
#[must_use]
pub fn identity_hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        hash.update(part);
    }
    hash.finalize()
}

#[cfg(test)]
#[path = "canonical_tests.rs"]
mod canonical_tests;
