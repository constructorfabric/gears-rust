use super::*;
use serde_json::json;

const THRESHOLD: usize = 1024;
const LIMIT: usize = 65_536;

fn large_value() -> Value {
    json!({ "items": (0..400).map(|i| json!({"index": i, "name": "an item"})).collect::<Vec<_>>() })
}

#[test]
fn a_small_payload_is_stored_as_its_json_bytes() {
    let value = json!({"b": 1, "a": [true, null, "text"]});
    let stored = encode_value(&value, THRESHOLD).expect("encodes");
    assert_eq!(stored, br#"{"a":[true,null,"text"],"b":1}"#);
    assert!(!is_compressed(&stored));
    assert_eq!(decode_value(&stored, LIMIT).expect("decodes"), value);
}

#[test]
fn a_payload_of_exactly_the_threshold_is_not_compressed() {
    let json = vec![b'1'; THRESHOLD];
    assert_eq!(encode(&json, THRESHOLD).expect("encodes"), json);
    let one_more = vec![b'1'; THRESHOLD + 1];
    assert!(is_compressed(
        &encode(&one_more, THRESHOLD).expect("encodes")
    ));
}

#[test]
fn a_large_payload_is_compressed_with_the_header_and_reads_back() {
    let value = large_value();
    let json = to_json_bytes(&value).expect("serializes");
    assert!(json.len() > THRESHOLD);
    let stored = encode(&json, THRESHOLD).expect("encodes");
    assert_eq!(&stored[..4], &[0xEF, 0xBE, 0xAD, 0xDE]);
    assert_eq!(
        u32::from_le_bytes([stored[0], stored[1], stored[2], stored[3]]),
        0xDEAD_BEEF
    );
    assert_eq!(stored[4], CODEC_ZSTD);
    assert!(stored.len() < json.len());
    assert_eq!(
        decode(&stored, LIMIT).expect("decodes").as_ref(),
        json.as_slice()
    );
    assert_eq!(decode_value(&stored, LIMIT).expect("decodes"), value);
}

#[test]
fn equal_values_have_equal_bytes() {
    let one: Value = serde_json::from_str(r#"{"z": 1, "a": {"y": 2, "b": 3}}"#).expect("json");
    let two: Value = serde_json::from_str(r#"{"a": {"b": 3, "y": 2}, "z": 1}"#).expect("json");
    assert_eq!(
        to_json_bytes(&one).expect("ok"),
        to_json_bytes(&two).expect("ok")
    );
}

#[test]
fn a_payload_above_the_readers_limit_is_refused() {
    let json = to_json_bytes(&large_value()).expect("serializes");
    let stored = encode(&json, THRESHOLD).expect("encodes");
    let error = decode(&stored, json.len() - 1).expect_err("too large for the limit");
    assert!(matches!(error, PayloadError::Decompress { limit, .. } if limit == json.len() - 1));
    assert!(decode(&stored, json.len()).is_ok());
}

#[test]
fn damaged_bytes_and_unknown_codecs_are_errors() {
    let mut stored = encode(&to_json_bytes(&large_value()).expect("ok"), THRESHOLD).expect("ok");
    let mut unknown = stored.clone();
    unknown[4] = 0x7F;
    assert!(matches!(
        decode(&unknown, LIMIT),
        Err(PayloadError::UnknownCodec(0x7F))
    ));

    stored.truncate(stored.len().div_euclid(2));
    assert!(matches!(
        decode(&stored, LIMIT),
        Err(PayloadError::Decompress { .. })
    ));

    assert!(matches!(
        decode_value(b"not json", LIMIT),
        Err(PayloadError::Json(_))
    ));
}

#[test]
fn the_magic_prefix_alone_is_not_a_compressed_payload() {
    // Four bytes cannot hold the codec byte, so they are read as they are.
    assert!(!is_compressed(&MAGIC));
    assert_eq!(decode(&MAGIC, LIMIT).expect("raw").as_ref(), &MAGIC);
    assert!(!is_compressed(b""));
}
