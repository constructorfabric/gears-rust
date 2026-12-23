//! Config errors that are safe to log.
//!
//! serde and figment quote the offending value in their messages
//! (``invalid type: string "postgres://user:pw@host", expected ...``). In a
//! database section that value may be a DSN or a password, so these helpers
//! report where the problem is and what was expected, never what was found.

use serde::de::DeserializeOwned;

/// Message prefixes whose text after `, expected ` comes from the target type,
/// not from the input.
const KINDS_WITH_EXPECTATION: [&str; 5] = [
    "invalid type",
    "invalid value",
    "invalid length",
    "unknown variant",
    "unknown field",
];

/// Message prefixes that never quote the input.
const VALUE_FREE_KINDS: [&str; 3] = ["missing field", "duplicate field", "invalid secret:"];

/// Deserialize a config section, describing a failure without quoting the
/// offending value.
///
/// # Errors
/// Returns the path of the invalid field and what was expected there.
pub fn from_value_redacted<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, String> {
    serde_path_to_error::deserialize(value).map_err(|err| {
        let path: Vec<String> = err.path().iter().map(ToString::to_string).collect();
        redact_config_error(&path, &err.inner().to_string())
    })
}

/// Describe a serde or figment error from its field path and message, without
/// the offending value. A message of an unknown shape is dropped, not forwarded.
#[must_use]
pub fn redact_config_error(path: &[String], message: &str) -> String {
    let problem = if let Some(kind) = KINDS_WITH_EXPECTATION
        .iter()
        .find(|kind| message.starts_with(**kind))
    {
        // The last one: the quoted input may contain the same words.
        message.rsplit_once(", expected ").map_or_else(
            || (*kind).to_owned(),
            |(_, expected)| format!("{kind}, expected {expected}"),
        )
    } else if VALUE_FREE_KINDS
        .iter()
        .any(|kind| message.starts_with(kind))
    {
        message.to_owned()
    } else {
        "invalid value (details withheld)".to_owned()
    };

    let path: Vec<&str> = path
        .iter()
        .map(|segment| safe_path_segment(segment))
        .collect();
    if path.is_empty() || path == ["."] {
        problem
    } else {
        format!("{}: {problem}", path.join("."))
    }
}

/// A path segment is a config key, so it can hold a misplaced DSN as well.
fn safe_path_segment(segment: &str) -> &str {
    let is_plain = segment
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']'));
    if is_plain { segment } else { "<key withheld>" }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::{DbConnConfig, GlobalDatabaseConfig};
    use serde_json::json;

    const DSN: &str = "postgres://app:S3CRET, expected @db/app";

    #[test]
    fn describes_the_field_and_never_the_value() {
        for (value, expected) in [
            (json!(DSN), "invalid type, expected struct DbConnConfig"),
            (
                json!({ "engine": DSN }),
                "engine: unknown variant, expected",
            ),
            (json!({ DSN: 1 }), "unknown field, expected"),
            (json!({ "port": DSN }), "port: invalid type, expected u16"),
            (
                json!({ "port": 99_999 }),
                "port: invalid value, expected u16",
            ),
            (json!({ "password": 123_456 }), "password: invalid secret:"),
            (
                json!({ "pool": { "idle_timeout": DSN } }),
                "pool.idle_timeout: invalid value, expected a duration",
            ),
        ] {
            let err = from_value_redacted::<DbConnConfig>(value).unwrap_err();
            assert!(err.contains(expected), "{err}");
            for leaked in ["S3CRET", "123456", "99999"] {
                assert!(!err.contains(leaked), "{err}");
            }
        }
    }

    #[test]
    fn drops_a_message_of_an_unknown_shape() {
        assert_eq!(
            redact_config_error(&["dsn".to_owned(), DSN.to_owned()], DSN),
            "dsn.<key withheld>: invalid value (details withheld)"
        );
    }

    #[test]
    fn names_the_server_with_the_bad_section() {
        let err =
            from_value_redacted::<GlobalDatabaseConfig>(json!({ "servers": { "main": DSN } }))
                .unwrap_err();
        assert_eq!(
            err,
            "servers.main: invalid type, expected struct DbConnConfig"
        );
    }
}
