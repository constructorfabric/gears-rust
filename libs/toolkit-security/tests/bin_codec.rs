#![allow(clippy::unwrap_used, clippy::expect_used)]

use toolkit_security::{
    SECCTX_BIN_VERSION, SecCtxDecodeError, SecurityContext, decode_bin, encode_bin,
};
use uuid::Uuid;

#[test]
#[allow(clippy::unreadable_literal)] // UUID hex patterns are intentionally repeating
fn round_trips_security_ctx_binary_payload() {
    let subject_id = Uuid::from_u128(0xdeadbeefdeadbeefdeadbeefdeadbeef);
    let subject_tenant_id = Uuid::from_u128(0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb);

    let ctx = SecurityContext::builder()
        .subject_id(subject_id)
        .subject_tenant_id(subject_tenant_id)
        .token_scopes(vec!["admin".to_owned(), "read:events".to_owned()])
        .build()
        .unwrap();

    let encoded = encode_bin(&ctx).expect("security context encodes");
    let decoded = decode_bin(&encoded).expect("security context decodes");

    // Validate core fields round-trip
    assert_eq!(decoded.subject_id(), ctx.subject_id());
    assert_eq!(decoded.subject_tenant_id(), ctx.subject_tenant_id());
    assert_eq!(decoded.token_scopes(), ctx.token_scopes());
    // bearer_token is #[serde(skip)] so not included in binary encoding
    assert!(decoded.bearer_token().is_none());
}

#[test]
#[allow(clippy::unreadable_literal)] // UUID hex patterns are intentionally repeating
fn decode_rejects_unknown_version() {
    let ctx = SecurityContext::anonymous();

    let mut encoded = encode_bin(&ctx).expect("encodes context");
    encoded[0] = SECCTX_BIN_VERSION.wrapping_add(1);

    // Assert on the variant and the version it reports, not on the `Display`
    // text: rewording the `#[error(...)]` attribute must not fail this test, and
    // returning a different variant with a similar message must not pass it.
    let err = decode_bin(&encoded).expect_err("version mismatch should error");
    let bumped = SECCTX_BIN_VERSION.wrapping_add(1);
    assert!(
        matches!(err, SecCtxDecodeError::UnsupportedVersion(v) if v == bumped),
        "expected UnsupportedVersion({bumped}), got: {err:?}"
    );
}

#[test]
fn decode_rejects_an_empty_blob() {
    // Reachable from untrusted wire input: gRPC metadata can carry an empty
    // value, and there is not even a version byte to check.
    let err = decode_bin(&[]).expect_err("an empty blob has nothing to decode");
    assert!(
        matches!(err, SecCtxDecodeError::Empty),
        "expected Empty, got: {err:?}"
    );
}

#[test]
fn decode_rejects_a_correctly_versioned_garbage_payload() {
    // The version byte agreeing proves nothing about the payload behind it.
    let blob = [SECCTX_BIN_VERSION, 0xff, 0xff, 0xff, 0xff];
    let err = decode_bin(&blob).expect_err("garbage must not deserialize");
    assert!(
        matches!(err, SecCtxDecodeError::Postcard(_)),
        "expected a postcard error, got: {err:?}"
    );
}

#[test]
fn the_version_byte_pins_the_field_layout() {
    // postcard is positional and carries no field names, so adding, removing or
    // reordering a serialized field of `SecurityContext` silently changes this
    // byte string. If this assertion fails, that is the signal to bump
    // `SECCTX_BIN_VERSION` -- not to update the expected bytes.
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(1))
        .subject_tenant_id(Uuid::from_u128(2))
        .build()
        .unwrap();

    let encoded = encode_bin(&ctx).expect("encodes");

    let mut expected = vec![SECCTX_BIN_VERSION];
    // A `Uuid` encodes as a 16-byte sequence, length-prefixed by postcard.
    expected.push(16);
    expected.extend_from_slice(&1u128.to_be_bytes()); // subject_id
    expected.push(0); // subject_type: Option::None
    expected.push(16);
    expected.extend_from_slice(&2u128.to_be_bytes()); // subject_tenant_id
    expected.push(0); // token_scopes: empty sequence

    assert_eq!(
        encoded, expected,
        "v{SECCTX_BIN_VERSION} layout changed; bump SECCTX_BIN_VERSION rather than \
         editing this expectation, or an older decoder will misread the new bytes"
    );
}

/// One golden v1 blob from `tests/fixtures/secctx_bin_v1/` and the context it encodes.
struct Golden {
    file: &'static str,
    subject_type: Option<&'static str>,
    scopes: &'static [&'static str],
}

const GOLDEN_SUBJECT: Uuid = Uuid::from_u128(0x0b6f_0000_0000_4000_8000_0000_0000_0001);
const GOLDEN_TENANT: Uuid = Uuid::from_u128(0x7c1e_0000_0000_4000_8000_0000_0000_0002);

const GOLDEN: &[Golden] = &[
    Golden {
        file: "no_subject_type_empty_scopes.bin",
        subject_type: None,
        scopes: &[],
    },
    Golden {
        file: "no_subject_type_wildcard.bin",
        subject_type: None,
        scopes: &["*"],
    },
    Golden {
        file: "no_subject_type_narrow.bin",
        subject_type: None,
        scopes: &["read:events", "write:events"],
    },
    Golden {
        file: "user_empty_scopes.bin",
        subject_type: Some("user"),
        scopes: &[],
    },
    Golden {
        file: "user_wildcard.bin",
        subject_type: Some("user"),
        scopes: &["*"],
    },
    Golden {
        file: "service_narrow.bin",
        subject_type: Some("service"),
        scopes: &["billing.read", "orders.write"],
    },
];

fn golden_bytes(file: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/secctx_bin_v1")
        .join(file);
    std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn golden_context(golden: &Golden) -> SecurityContext {
    let mut builder = SecurityContext::builder()
        .subject_id(GOLDEN_SUBJECT)
        .subject_tenant_id(GOLDEN_TENANT)
        .token_scopes(golden.scopes.iter().map(|s| (*s).to_owned()).collect())
        .bearer_token("golden-bearer-never-encoded");
    if let Some(subject_type) = golden.subject_type {
        builder = builder.subject_type(subject_type);
    }
    builder.build().unwrap()
}

#[test]
fn encoding_matches_the_v1_golden_blobs_from_main_byte_for_byte() {
    for golden in GOLDEN {
        let encoded = encode_bin(&golden_context(golden)).unwrap();
        assert_eq!(
            encoded,
            golden_bytes(golden.file),
            "{}: the v1 layout changed; never regenerate the fixtures, bump the codec version",
            golden.file
        );
    }
}

#[test]
fn decoding_the_v1_golden_blobs_from_main_yields_their_contexts() {
    for golden in GOLDEN {
        let decoded = decode_bin(&golden_bytes(golden.file)).unwrap();
        assert_eq!(decoded.subject_id(), GOLDEN_SUBJECT, "{}", golden.file);
        assert_eq!(
            decoded.subject_tenant_id(),
            GOLDEN_TENANT,
            "{}",
            golden.file
        );
        assert_eq!(
            decoded.subject_type(),
            golden.subject_type,
            "{}",
            golden.file
        );
        assert_eq!(decoded.token_scopes(), golden.scopes, "{}", golden.file);
        assert!(decoded.bearer_token().is_none(), "{}", golden.file);
        // Re-encoding what was decoded gives the same bytes back.
        assert_eq!(
            encode_bin(&decoded).unwrap(),
            golden_bytes(golden.file),
            "{}",
            golden.file
        );
    }
}

#[test]
fn the_codec_version_stays_one() {
    assert_eq!(SECCTX_BIN_VERSION, 1);
}

#[test]
fn expires_at_and_the_bearer_never_cross_the_v1_codec() {
    let golden = &GOLDEN[5];
    let mut builder = SecurityContext::builder()
        .subject_id(GOLDEN_SUBJECT)
        .subject_tenant_id(GOLDEN_TENANT)
        .subject_type("service")
        .token_scopes(golden.scopes.iter().map(|s| (*s).to_owned()).collect())
        .bearer_token("golden-bearer-never-encoded");
    builder = builder.expires_at(time::UtcDateTime::from_unix_timestamp(1_893_499_200).unwrap());
    let ctx = builder.build().unwrap();

    let encoded = encode_bin(&ctx).unwrap();
    assert_eq!(
        encoded,
        golden_bytes(golden.file),
        "expires_at must not change the v1 bytes"
    );

    let decoded = decode_bin(&encoded).unwrap();
    assert!(decoded.expires_at().is_none());
    assert!(decoded.bearer_token().is_none());
}
