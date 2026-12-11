//! RFC 3339 [`time::UtcDateTime`] codec for [`SecurityContext`](crate::SecurityContext)
//! and `AuthN` wire types in JSON and `x-secctx-bin`.
//!
//! Write UTC (`Z`) and accept any offset. Check [`is_representable`](crate::rfc3339::is_representable)
//! after UTC conversion because the year can leave the range `0..=9999`.
//! Builders and readers reject out-of-range instants. Errors never echo input.

use time::UtcDateTime;

/// Whether `instant` has an RFC 3339 form (UTC year in `0..=9999`).
#[must_use]
pub fn is_representable(instant: UtcDateTime) -> bool {
    (0..=9999).contains(&instant.year())
}

/// `#[serde(with = "toolkit_security::rfc3339::option")]` for `Option<UtcDateTime>`.
///
/// `None` serializes as `null`. Add `#[serde(default)]` for missing fields.
pub mod option {
    use serde::{Deserializer, Serialize, Serializer, de, ser};
    use time::format_description::well_known::Rfc3339;
    use time::{OffsetDateTime, UtcDateTime};

    /// Serialize as an RFC 3339 UTC string, or `null`.
    ///
    /// # Errors
    ///
    /// Fails when the instant has no RFC 3339 form (see
    /// [`is_representable`](super::is_representable)).
    pub fn serialize<S: Serializer>(
        value: &Option<UtcDateTime>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .map(|instant| {
                instant
                    .format(&Rfc3339)
                    .map_err(|_| ser::Error::custom("instant has no RFC 3339 form"))
            })
            .transpose()?
            .serialize(serializer)
    }

    /// Read `null` or an RFC 3339 string with any offset, normalized to UTC.
    ///
    /// # Errors
    ///
    /// Reject other types, malformed text and UTC years outside `0..=9999`
    /// without quoting the input.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<UtcDateTime>, D::Error> {
        deserializer.deserialize_option(OptionVisitor)
    }

    const EXPECTED: &str = "an RFC 3339 timestamp within years 0..=9999 in UTC";

    fn refused<E: de::Error>() -> E {
        E::custom(format_args!("expected {EXPECTED}"))
    }

    struct OptionVisitor;

    impl<'de> de::Visitor<'de> for OptionVisitor {
        type Value = Option<UtcDateTime>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(EXPECTED)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            // Use `deserialize_any` for JSON so the visitor can redact type
            // errors. `deserialize_str` can quote the offending value first.
            // Postcard requires a positional string.
            if deserializer.is_human_readable() {
                deserializer.deserialize_any(InstantVisitor).map(Some)
            } else {
                deserializer.deserialize_str(InstantVisitor).map(Some)
            }
        }
    }

    /// Accepts a string only. Every other `visit_*` whose serde default quotes
    /// the value is overridden with the fixed description; sequences, maps and
    /// enums are reported by kind only, so their defaults are kept.
    struct InstantVisitor;

    impl de::Visitor<'_> for InstantVisitor {
        type Value = UtcDateTime;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(EXPECTED)
        }

        fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
            OffsetDateTime::parse(text, &Rfc3339)
                .ok()
                // RFC 3339 parsing checks the local date-time only; the UTC
                // instant can still leave the representable years
                // (`…T00:00:00+01:00` in year 0 is year -1 in UTC).
                .and_then(OffsetDateTime::checked_to_utc)
                .filter(|instant| super::is_representable(*instant))
                .ok_or_else(refused)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_i128<E: de::Error>(self, _: i128) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_u128<E: de::Error>(self, _: u128) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Err(refused())
        }

        fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<Self::Value, E> {
            Err(refused())
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rfc3339_tests.rs"]
mod tests;
