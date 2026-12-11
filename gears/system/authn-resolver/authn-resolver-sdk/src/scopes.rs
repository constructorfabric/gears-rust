//! [`ScopeSet`] validates case-sensitive RFC 6749 §3.3 tokens without trimming.
//! Each token must contain one or more bytes from `0x21`, `0x23..=0x5B` or
//! `0x5D..=0x7E`. Whitespace is invalid.

use std::fmt;
use std::sync::Arc;

/// Non-empty, sorted `OAuth2` scopes. Deduplication makes equality and hashing
/// independent of input order and repeats. [`fmt::Display`] produces the
/// space-separated `scope` parameter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopeSet(Arc<[String]>);

/// Why scopes were rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ScopeSetError {
    /// No scopes.
    #[error("scope set is empty")]
    Empty,
    /// The item at `index` is not an RFC 6749 scope-token.
    #[error("scope at index {index} is not a valid scope token")]
    InvalidToken {
        /// Position in the input.
        index: usize,
    },
}

impl ScopeSet {
    /// Validate and canonicalize `scopes`.
    ///
    /// # Errors
    ///
    /// [`ScopeSetError`] for the first violation.
    pub fn new<I>(scopes: I) -> Result<Self, ScopeSetError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        Self::optional(scopes)?.ok_or(ScopeSetError::Empty)
    }

    /// Like [`Self::new`], but no scopes yield `None`.
    ///
    /// # Errors
    ///
    /// [`ScopeSetError`] for the first violation.
    pub fn optional<I>(scopes: I) -> Result<Option<Self>, ScopeSetError>
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        let mut items = Vec::new();
        for (index, scope) in scopes.into_iter().enumerate() {
            let scope = scope.as_ref();
            if scope.is_empty() || !scope.bytes().all(is_scope_token_byte) {
                return Err(ScopeSetError::InvalidToken { index });
            }
            items.push(scope.to_owned());
        }
        if items.is_empty() {
            return Ok(None);
        }
        items.sort_unstable();
        items.dedup();
        Ok(Some(Self(items.into())))
    }

    /// Scopes in canonical order; never empty.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// Iterate scopes in canonical order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

impl fmt::Display for ScopeSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut scopes = self.iter();
        if let Some(first) = scopes.next() {
            f.write_str(first)?;
        }
        for scope in scopes {
            f.write_str(" ")?;
            f.write_str(scope)?;
        }
        Ok(())
    }
}

/// A JSON array of scopes, in canonical order.
impl serde::Serialize for ScopeSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

/// Read through [`ScopeSet::new`]: validation and canonicalization apply, and
/// an empty array is refused. The error names the violated rule, never a scope.
impl<'de> serde::Deserialize<'de> for ScopeSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let scopes = Vec::<String>::deserialize(deserializer)?;
        Self::new(scopes).map_err(serde::de::Error::custom)
    }
}

/// RFC 6749 section 3.3: `%x21 / %x23-5B / %x5D-7E`.
const fn is_scope_token_byte(byte: u8) -> bool {
    matches!(byte, 0x21 | 0x23..=0x5B | 0x5D..=0x7E)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "scopes_tests.rs"]
mod scopes_tests;
