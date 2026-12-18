//! The `IdP`'s ES256 keys: they sign tokens and make the JWKS document.

use std::time::SystemTime;

use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header};

use crate::claims::{SignedBy, TestClaims};

const SIGNING_KID: &str = "test-idp-signing-key";
const UNKNOWN_KID: &str = "test-idp-unknown-key";

/// One ES256 key pair and the public JWK that names it.
struct SigningKey {
    encoding_key: EncodingKey,
    jwk: Jwk,
}

impl SigningKey {
    fn generate(kid: &str) -> Self {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .unwrap_or_else(|error| panic!("ES256 key: {error}"));
        let encoding_key = EncodingKey::from_ec_pem(key_pair.serialize_pem().as_bytes())
            .unwrap_or_else(|error| panic!("ES256 key as a JWT signing key: {error}"));
        let mut jwk = Jwk::from_encoding_key(&encoding_key, Algorithm::ES256)
            .unwrap_or_else(|error| panic!("ES256 public JWK: {error}"));
        jwk.common.key_id = Some(kid.to_owned());
        jwk.common.public_key_use = Some(PublicKeyUse::Signature);
        Self { encoding_key, jwk }
    }

    fn sign(&self, payload: &serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid.clone_from(&self.jwk.common.key_id);
        jsonwebtoken::encode(&header, payload, &self.encoding_key)
            .unwrap_or_else(|error| panic!("sign a test token: {error}"))
    }
}

/// The key the JWKS publishes and a second key it never publishes.
pub struct Keys {
    published: SigningKey,
    unknown: SigningKey,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("published_kid", &SIGNING_KID)
            .field("unknown_kid", &UNKNOWN_KID)
            .finish_non_exhaustive()
    }
}

impl Keys {
    /// Make both key pairs.
    ///
    /// # Panics
    ///
    /// Panics if a key cannot be generated or turned into a JWK.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            published: SigningKey::generate(SIGNING_KID),
            unknown: SigningKey::generate(UNKNOWN_KID),
        }
    }

    /// The JWKS document: the published key only.
    ///
    /// # Panics
    ///
    /// Panics if the key set cannot be serialized.
    #[must_use]
    pub fn jwks_json(&self) -> String {
        let key_set = JwkSet {
            keys: vec![self.published.jwk.clone()],
        };
        serde_json::to_string(&key_set).unwrap_or_else(|error| panic!("JWKS document: {error}"))
    }

    /// A signed JWT for `claims`, issued by `issuer` at `issued_at`.
    ///
    /// # Panics
    ///
    /// Panics if the token cannot be signed.
    #[must_use]
    pub fn sign(&self, issuer: &str, claims: TestClaims, issued_at: SystemTime) -> String {
        let key = match claims.signed_by() {
            SignedBy::Idp => &self.published,
            SignedBy::UnknownKey => &self.unknown,
        };
        key.sign(&claims.into_payload(issuer, issued_at))
    }
}

#[cfg(test)]
#[path = "keys_tests.rs"]
mod keys_tests;
