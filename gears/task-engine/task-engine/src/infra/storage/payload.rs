//! Stored form of payloads (ADR-0006, DESIGN §3.7 *Portable JSON Storage
//! Contract*).
//!
//! A payload (task input, context, output, error, warnings, entry payload,
//! event payload, wait resolution) is JSON. It is stored in a binary column:
//!
//! - as the JSON bytes themselves when they are not larger than the
//!   compression threshold;
//! - otherwise as a 4-byte magic prefix, one codec byte, and the compressed
//!   bytes.
//!
//! JSON text never starts with the magic prefix, so a reader can tell the two
//! forms apart without any other column.
//!
//! Size limits are always measured on the uncompressed JSON, so they do not
//! depend on how well a payload compresses.

use std::borrow::Cow;

use serde_json::Value;

/// `0xDEADBEEF` in little-endian byte order.
pub const MAGIC: [u8; 4] = [0xEF, 0xBE, 0xAD, 0xDE];
/// Codec byte of zstd.
pub const CODEC_ZSTD: u8 = 0x01;
/// zstd level used for writing.
pub const ZSTD_LEVEL: i32 = 1;

const HEADER_LEN: usize = MAGIC.len() + 1;

/// A stored payload that cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum PayloadError {
    /// The stored bytes name a codec this version does not know.
    #[error("stored payload uses unknown codec {0:#04x}")]
    UnknownCodec(u8),
    /// The compressed bytes are damaged, or the payload is larger than the
    /// reader allows.
    #[error("stored payload cannot be decompressed (limit {limit} bytes): {source}")]
    Decompress {
        /// The size the reader allowed.
        limit: usize,
        /// The codec's error.
        #[source]
        source: std::io::Error,
    },
    /// The payload could not be compressed.
    #[error("payload cannot be compressed: {0}")]
    Compress(#[source] std::io::Error),
    /// The bytes are not JSON.
    #[error("stored payload is not JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// JSON bytes of a value, in the form whose length the size limits count.
///
/// Object keys are written in sorted order and without insignificant white
/// space, so equal values always have equal bytes.
///
/// # Errors
///
/// Returns an error when the value cannot be written as JSON.
pub fn to_json_bytes(value: &Value) -> Result<Vec<u8>, PayloadError> {
    Ok(serde_json::to_vec(value)?)
}

/// Turns JSON bytes into their stored form.
///
/// # Errors
///
/// Returns an error when compression fails.
pub fn encode(json: &[u8], compression_threshold: usize) -> Result<Vec<u8>, PayloadError> {
    if json.len() <= compression_threshold {
        return Ok(json.to_vec());
    }
    let compressed = zstd::bulk::compress(json, ZSTD_LEVEL).map_err(PayloadError::Compress)?;
    let mut stored = Vec::with_capacity(HEADER_LEN + compressed.len());
    stored.extend_from_slice(&MAGIC);
    stored.push(CODEC_ZSTD);
    stored.extend_from_slice(&compressed);
    Ok(stored)
}

/// Whether stored bytes are in the compressed form.
#[must_use]
pub fn is_compressed(stored: &[u8]) -> bool {
    stored.len() >= HEADER_LEN && stored[..MAGIC.len()] == MAGIC
}

/// Returns the JSON bytes of a stored payload.
///
/// `max_len` is the largest uncompressed size the caller accepts; it bounds
/// the memory a damaged or hostile value can make the reader allocate.
///
/// # Errors
///
/// Returns an error when the codec is unknown, the bytes are damaged, or the
/// payload is larger than `max_len`.
pub fn decode(stored: &[u8], max_len: usize) -> Result<Cow<'_, [u8]>, PayloadError> {
    if !is_compressed(stored) {
        return Ok(Cow::Borrowed(stored));
    }
    let codec = stored[MAGIC.len()];
    if codec != CODEC_ZSTD {
        return Err(PayloadError::UnknownCodec(codec));
    }
    zstd::bulk::decompress(&stored[HEADER_LEN..], max_len)
        .map(Cow::Owned)
        .map_err(|source| PayloadError::Decompress {
            limit: max_len,
            source,
        })
}

/// Stored form of a JSON value.
///
/// # Errors
///
/// See [`to_json_bytes`] and [`encode`].
pub fn encode_value(value: &Value, compression_threshold: usize) -> Result<Vec<u8>, PayloadError> {
    encode(&to_json_bytes(value)?, compression_threshold)
}

/// JSON value of a stored payload.
///
/// # Errors
///
/// See [`decode`]; also when the bytes are not JSON.
pub fn decode_value(stored: &[u8], max_len: usize) -> Result<Value, PayloadError> {
    Ok(serde_json::from_slice(&decode(stored, max_len)?)?)
}

#[cfg(test)]
#[path = "payload_tests.rs"]
mod payload_tests;
