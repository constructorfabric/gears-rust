//! The composite cursor: base64 JSON, one key per source, the sort and the order beside the
//! narrowing hash.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bss_approvals_sdk::{Order, SortField, SortKey, SourceNarrowing};
use serde::{Deserialize, Serialize};
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::Error as ODataError;
use toolkit_security::crypto::hash::Sha256;
use uuid::Uuid;

const CURSOR_VERSION: u32 = 2;

/// A cursor the inbox minted, after it has been checked.
#[toolkit_macros::domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedCursor {
    /// The sort the cursor was cut in. A continuation keeps it.
    pub sort: SortField,
    /// The order the cursor was cut in.
    pub order: Order,
    /// Hash of the narrowing the cursor was cut under.
    pub narrowing_hash: String,
    /// Each source's last taken key. `None` means that source is still at the start.
    pub keys: BTreeMap<String, Option<SortKey>>,
    /// Sources that were down when this cursor was cut. A continuation does not ask them.
    pub unavailable: Vec<String>,
}

/// Whether `sort` is the default, which a token leaves out: the sort is written only when it is
/// not the default. A pod that predates the sort refuses an unknown top-level field (the stored
/// cursor denies them), so a `submitted_at` walk's token stays readable by it during a rolling
/// deploy. Each key in the token still records `escalates_at` whatever the sort (see
/// [`SortKey::of`]); an older pod reads those keys too, because [`SortKey`] ignores a field it
/// does not know. Decode accepts a token with or without the sort.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` hands the field by reference"
)]
fn is_default_sort(sort: &SortField) -> bool {
    *sort == SortField::default()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCursor {
    v: u32,
    /// Absent on a token minted before the inbox could sort by anything else, which was cut by
    /// `submitted_at`; the field's default is that sort, so such a token still continues.
    #[serde(default, skip_serializing_if = "is_default_sort")]
    sort: SortField,
    order: Order,
    narrowing_hash: String,
    keys: BTreeMap<String, Option<SortKey>>,
    /// Absent on a token this version does not mint. Decode still requires version 2.
    #[serde(default)]
    unavailable: Vec<String>,
}

/// The narrowing fields, in a fixed order, with absent values as JSON null, except `q`: an absent
/// `q` is left out, so a narrowing without one hashes exactly as it did before the inbox took
/// `q`, and every cursor minted then still matches.
#[derive(Serialize)]
struct NarrowingCanon<'a> {
    book_id: Option<Uuid>,
    kind: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    q: Option<&'a str>,
    ref_id: Option<Uuid>,
    state: Option<&'a str>,
}

/// The narrowing's identity. The sort and the order are not part of it.
#[must_use]
pub fn narrowing_hash(narrowing: &SourceNarrowing) -> String {
    let canonical = NarrowingCanon {
        book_id: narrowing.book_id,
        kind: narrowing.kind.as_deref(),
        q: narrowing.q.as_deref(),
        ref_id: narrowing.ref_id,
        state: narrowing.state.as_deref(),
    };
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    hex_digest(Sha256::digest(&bytes).as_ref())
}

/// Encodes the cursor the next page sends back.
///
/// # Errors
/// The cursor value could not be encoded, which is an internal error.
pub fn encode(
    sort: SortField,
    order: Order,
    narrowing_hash: &str,
    keys: &BTreeMap<String, Option<SortKey>>,
    unavailable: &[String],
) -> Result<String, CanonicalError> {
    let stored = StoredCursor {
        v: CURSOR_VERSION,
        sort,
        order,
        narrowing_hash: narrowing_hash.to_owned(),
        keys: keys.clone(),
        unavailable: unavailable.to_vec(),
    };
    let raw = serde_json::to_vec(&stored).map_err(|err| {
        CanonicalError::internal(format!("bss-approvals: cursor did not encode: {err}")).create()
    })?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

/// Decodes a cursor token.
///
/// # Errors
/// 400 `INVALID_CURSOR` when the token is not this version's JSON.
pub fn decode(token: &str) -> Result<DecodedCursor, CanonicalError> {
    let raw = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| CanonicalError::from(ODataError::CursorInvalidBase64))?;
    let stored: StoredCursor = serde_json::from_slice(&raw)
        .map_err(|_| CanonicalError::from(ODataError::CursorInvalidJson))?;
    if stored.v != CURSOR_VERSION {
        return Err(ODataError::CursorInvalidVersion.into());
    }
    Ok(DecodedCursor {
        sort: stored.sort,
        order: stored.order,
        narrowing_hash: stored.narrowing_hash,
        keys: stored.keys,
        unavailable: stored.unavailable,
    })
}

fn hex_digest(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}
