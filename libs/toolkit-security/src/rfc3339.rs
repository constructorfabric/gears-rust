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
    use std::borrow::Cow;

    use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser};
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

    // Let serde report syntax errors and EOF unchanged. A valid JSON value
    // of the wrong type gets a fixed message without the value.
    #[derive(Deserialize)]
    #[serde(untagged, expecting = "expected an RFC 3339 timestamp or null")]
    enum JsonTimestamp<'a> {
        Text(#[serde(borrow)] Cow<'a, str>),
        Null,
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
        let text = if deserializer.is_human_readable() {
            match JsonTimestamp::deserialize(deserializer)? {
                JsonTimestamp::Text(text) => text,
                JsonTimestamp::Null => return Ok(None),
            }
        } else {
            // Postcard needs the explicit option tag and string type.
            let Some(text) = Option::<Cow<'de, str>>::deserialize(deserializer)? else {
                return Ok(None);
            };
            text
        };
        OffsetDateTime::parse(&text, &Rfc3339)
            .ok()
            .and_then(OffsetDateTime::checked_to_utc)
            .filter(|instant| super::is_representable(*instant))
            .map(Some)
            .ok_or_else(|| {
                de::Error::custom("expected an RFC 3339 timestamp within years 0..=9999 in UTC")
            })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rfc3339_tests.rs"]
mod tests;
