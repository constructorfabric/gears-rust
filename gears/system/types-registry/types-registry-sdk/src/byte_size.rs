//! [`ByteSize`]: the byte-count config value the registry's
//! `local_client.cache.max_size_bytes` and a consumer's
//! `clients.consumes.types-registry.options.cache.max_size_bytes` share.

use std::fmt;
use std::str::FromStr;

/// Binary byte count such as `256KB`, `1MB` or `1MiB`, or a plain integer
/// number of bytes. `KB`/`KiB`, `MB`/`MiB` and `GB`/`GiB` are all binary
/// multiples; the unit is case-insensitive and may follow a space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ByteSize(usize);

impl ByteSize {
    #[must_use]
    pub const fn from_bytes(bytes: usize) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn bytes(self) -> usize {
        self.0
    }
}

impl FromStr for ByteSize {
    /// Why the text is not a byte count, so the caller can name the offending
    /// key.
    type Err = String;

    /// Parse the `256KB` form; digits alone are bytes.
    fn from_str(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let split = trimmed
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(trimmed.len());
        let (digits, suffix) = trimmed.split_at(split);
        if digits.is_empty() {
            return Err(format!("'{trimmed}' does not start with a number"));
        }
        // Preserve numeric overflow as the parse error.
        let value: usize = digits
            .parse()
            .map_err(|e| format!("'{digits}' is not a byte count: {e}"))?;
        let multiplier: usize = match suffix.trim().to_ascii_uppercase().as_str() {
            "" | "B" => 1,
            "KB" | "KIB" => 1024,
            "MB" | "MIB" => 1024 * 1024,
            "GB" | "GIB" => 1024 * 1024 * 1024,
            other => return Err(format!("'{other}' is not a known unit")),
        };
        value
            .checked_mul(multiplier)
            .map(Self)
            .ok_or_else(|| format!("'{trimmed}' overflows a byte count"))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0)
    }
}

/// An integer or a string in the [`ByteSize`] form.
#[cfg(feature = "rest-client")]
impl<'de> serde::Deserialize<'de> for ByteSize {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de;

        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = ByteSize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a byte count, as an integer or a string like \"256KB\"")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<ByteSize, E> {
                usize::try_from(v)
                    .map(ByteSize)
                    .map_err(|_| E::custom(format!("{v} does not fit a byte count")))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<ByteSize, E> {
                usize::try_from(v)
                    .map(ByteSize)
                    .map_err(|_| E::custom(format!("{v} is not a byte count")))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<ByteSize, E> {
                v.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}
