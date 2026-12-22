//! `OAuth2` client IDs for the resolver, SDK configuration and plugin logs.
//!
//! RFC 6749 §2.2 and Appendix A.1 allow `*VSCHAR` (`%x20-7E`). The issuer
//! sets the length limit. Only [`LoggedClientId`] truncates the value;
//! `Debug` output of the SDK's types shows its length only.

use std::fmt;

/// The most bytes of a `client_id` a log field carries.
pub const LOGGED_CLIENT_ID_MAX_BYTES: usize = 64;

/// Whether `client_id` is usable: not blank, and printable ASCII only
/// (RFC 6749 `VSCHAR`).
#[must_use]
pub fn is_well_formed_client_id(client_id: &str) -> bool {
    !client_id.trim().is_empty() && client_id.bytes().all(is_vschar)
}

const fn is_vschar(byte: u8) -> bool {
    matches!(byte, 0x20..=0x7E)
}

/// A `client_id` as a log field: the value itself up to
/// [`LOGGED_CLIENT_ID_MAX_BYTES`], a marker for the rest, and never a byte
/// outside `VSCHAR` (a malformed value is reported by its length only).
#[derive(Clone, Copy)]
pub struct LoggedClientId<'a>(pub &'a str);

impl fmt::Display for LoggedClientId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = self.0;
        if !id.bytes().all(is_vschar) {
            return write!(f, "<malformed client_id, {} bytes>", id.len());
        }
        // ASCII only, so every byte index is a char boundary.
        match id.get(..LOGGED_CLIENT_ID_MAX_BYTES) {
            Some(prefix) if prefix.len() < id.len() => {
                write!(f, "{prefix}...(+{} bytes)", id.len() - prefix.len())
            }
            _ => f.write_str(id),
        }
    }
}

impl fmt::Debug for LoggedClientId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// A `client_id` in `Debug` output: its length only. A secret mounted as the
/// id by mistake must not reach a debug print, not even truncated.
pub(crate) struct DebugClientId<'a>(
    /// The `client_id` whose length is printed.
    pub(crate) &'a str,
);

impl fmt::Debug for DebugClientId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

#[cfg(test)]
#[path = "client_id_tests.rs"]
mod client_id_tests;
