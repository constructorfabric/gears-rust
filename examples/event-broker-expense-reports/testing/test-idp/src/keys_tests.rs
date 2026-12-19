//! The JWKS document the `IdP` publishes: one ES256 P-256 signing key.

use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, JwkSet, KeyAlgorithm, PublicKeyUse};

use super::Keys;

#[test]
fn the_published_jwks_names_one_es256_p256_signing_key() {
    let jwks: JwkSet = serde_json::from_str(&Keys::generate().jwks_json())
        .expect("the JWKS document is a key set");
    let [key] = jwks.keys.as_slice() else {
        panic!("the JWKS document holds exactly one key: {jwks:?}");
    };
    assert_eq!(key.common.key_id.as_deref(), Some("test-idp-signing-key"));
    assert_eq!(key.common.public_key_use, Some(PublicKeyUse::Signature));
    assert_eq!(key.common.key_algorithm, Some(KeyAlgorithm::ES256));
    let AlgorithmParameters::EllipticCurve(point) = &key.algorithm else {
        panic!("the key is an elliptic-curve key: {key:?}");
    };
    assert_eq!(point.curve, EllipticCurve::P256);
    // 32 bytes of x and of y, base64url without padding.
    assert_eq!((point.x.len(), point.y.len()), (43, 43));

    // Only the fields the key sets reach the wire: an unset optional field is
    // absent, never written as null or as an empty value.
    let document: serde_json::Value =
        serde_json::from_str(&Keys::generate().jwks_json()).expect("the JWKS document is JSON");
    let [key_object] = document["keys"]
        .as_array()
        .expect("the JWKS document holds a keys array")
        .as_slice()
    else {
        panic!("the JWKS document holds exactly one key: {document}");
    };
    let mut names: Vec<&str> = key_object
        .as_object()
        .expect("the key is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["alg", "crv", "kid", "kty", "use", "x", "y"]);
}
