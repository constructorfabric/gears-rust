#![no_main]

//! The HTML document parser must turn any byte string into a parsed document
//! or a limit error that names the limit, never a panic: these bytes arrive
//! untrusted at the file-parser upload surface (raw body with a
//! caller-supplied Content-Type hint), where the hand-rolled tokenizer, the
//! entity decoder and the block converter all run on attacker-controlled
//! input.

use bytes::Bytes;
use file_parser::infra::parsers::html::Html;
use file_parser::infra::parsers::{DocumentFormat, ParseLimits};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Bound the input: the parser's own `ParseLimits` cap what one document
    // may cost, and small inputs keep fuzzer iterations fast.
    if data.len() > 64 * 1024 {
        return;
    }
    // The first byte picks the caller's Content-Type hint, which the charset
    // sniffer honors for declared encodings.
    let Some((&hint, body)) = data.split_first() else {
        return;
    };
    let content_type: Option<String> = match hint % 3 {
        0 => None,
        1 => Some("text/html; charset=utf-8".to_owned()),
        _ => Some("text/html; charset=windows-1252".to_owned()),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fuzzer runtime");
    let document = runtime.block_on(<Html as DocumentFormat>::read(
        Bytes::copy_from_slice(body),
        content_type,
        ParseLimits::default(),
    ));
    // A parsed document and a limit error are both fine; a panic is a finding.
    let _ = document;
});
