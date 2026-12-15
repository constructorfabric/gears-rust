//! The opaque record marker served with a value (`Secret::record`): it names
//! the stored row the value came from and nothing else.

use uuid::Uuid;

/// The marker of the row `row_id` as seen from `view_tenant`: the first 16
/// bytes of `SHA-256("cf.credstore.record.v1|{view_tenant}|{row_id}")` in hex
/// (32 characters). The row id is a fresh v4 UUID on every creation or
/// re-creation of a record and does not change when the value is replaced, so
/// the marker survives value changes and breaks on delete-and-recreate. The
/// version is deliberately not part of it. `view_tenant` is the tenant of the
/// bound for a bounded read and the caller's tenant for a plain read, so the
/// text never reveals the row id and differs between views of one row.
#[must_use]
pub fn record_marker(view_tenant: Uuid, row_id: Uuid) -> String {
    let input = format!("cf.credstore.record.v1|{view_tenant}|{row_id}");
    let digest = toolkit_security::crypto::hash::Sha256::digest(input.as_bytes());
    digest[..16]
        .iter()
        .fold(String::with_capacity(32), |mut acc, b| {
            use std::fmt::Write as _;
            // Writing into a String cannot fail.
            let _written = write!(acc, "{b:02x}");
            acc
        })
}
