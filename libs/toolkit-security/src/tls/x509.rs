//! The few X.509 fields the bundle loader checks, read straight from DER.
//!
//! Nothing here verifies a signature or interprets an extension; rustls and
//! webpki do that during the handshake. This only reads the names, the
//! validity window and the subject public key of one certificate.

use std::time::Duration;

use der::asn1::{BitStringRef, GeneralizedTime, UtcTime};
use der::{Decode, Reader, SliceReader, Tag, TagNumber};

/// Fields of one certificate, borrowed from its DER encoding.
pub(super) struct CertFields<'a> {
    /// `issuer` Name, the complete TLV.
    pub issuer: &'a [u8],
    /// `subject` Name, the complete TLV.
    pub subject: &'a [u8],
    /// `notBefore`, since the Unix epoch.
    pub not_before: Duration,
    /// `notAfter`, since the Unix epoch.
    pub not_after: Duration,
    /// Contents of the SPKI `AlgorithmIdentifier`, without its SEQUENCE
    /// header: the shape of `SignatureVerificationAlgorithm::public_key_alg_id`.
    pub spki_algorithm: &'a [u8],
    /// The SPKI `subjectPublicKey` bits.
    pub spki_key: &'a [u8],
}

/// Read [`CertFields`] from one DER certificate.
pub(super) fn parse(cert: &[u8]) -> der::Result<CertFields<'_>> {
    let mut reader = SliceReader::new(cert)?;
    let fields = reader.sequence(|cert| {
        let fields = cert.sequence(|tbs| {
            let version = Tag::ContextSpecific {
                constructed: true,
                number: TagNumber::N0,
            };
            if tbs.peek_tag()? == version {
                tbs.tlv_bytes()?;
            }
            tbs.tlv_bytes()?; // serialNumber
            tbs.tlv_bytes()?; // signature AlgorithmIdentifier
            let issuer = tbs.tlv_bytes()?;
            let (not_before, not_after) = tbs.sequence(|validity| {
                let not_before = read_time(validity)?;
                let not_after = read_time(validity)?;
                Ok((not_before, not_after))
            })?;
            let subject = tbs.tlv_bytes()?;
            let (spki_algorithm, spki_key) = tbs.sequence(|spki| {
                let algorithm = spki.sequence(|alg| {
                    let len = alg.remaining_len();
                    alg.read_slice(len)
                })?;
                let key = BitStringRef::decode(spki)?;
                let key = key.as_bytes().ok_or_else(|| Tag::BitString.value_error())?;
                Ok((algorithm, key))
            })?;
            // issuerUniqueID, subjectUniqueID, extensions.
            while !tbs.is_finished() {
                tbs.tlv_bytes()?;
            }
            Ok(CertFields {
                issuer,
                subject,
                not_before,
                not_after,
                spki_algorithm,
                spki_key,
            })
        })?;
        cert.tlv_bytes()?; // signatureAlgorithm
        cert.tlv_bytes()?; // signatureValue
        Ok(fields)
    })?;
    reader.finish(fields)
}

fn read_time<'a, R: Reader<'a>>(reader: &mut R) -> der::Result<Duration> {
    match reader.peek_tag()? {
        Tag::UtcTime => Ok(UtcTime::decode(reader)?.to_unix_duration()),
        Tag::GeneralizedTime => Ok(GeneralizedTime::decode(reader)?.to_unix_duration()),
        tag => Err(tag.unexpected_error(Some(Tag::UtcTime))),
    }
}
