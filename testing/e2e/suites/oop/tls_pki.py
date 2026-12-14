"""Test PKI for the TLS variant of the OoP suite (ADR-0013, native mTLS).

Generated at test time with `cryptography` (already in testing/e2e/requirements.txt);
nothing is checked in. Writes into one directory:

    ca.crt                the installation CA (the `ca` of every bundle)
    tls.crt, tls.key      one leaf for every process, server and client
                          (SAN DNS:localhost and IP:127.0.0.1, EKU serverAuth + clientAuth)
    foreign-ca.crt        a second, unrelated CA
    foreign.crt, foreign.key
                          a client leaf of the foreign CA, for refusal checks

The config/oop-*-tls.yaml files read the bundle from target/oop-tls-pki/, relative
to the repository root (the processes run there). To run the TLS topology by hand:

    python3 testing/e2e/suites/oop/tls_pki.py target/oop-tls-pki
"""
from __future__ import annotations

import datetime
import ipaddress
import sys
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

# Relative to the repository root, as in the config/oop-*-tls.yaml files.
DEFAULT_DIR = Path("target") / "oop-tls-pki"
VALIDITY = datetime.timedelta(days=7)


def _key() -> ec.EllipticCurvePrivateKey:
    return ec.generate_private_key(ec.SECP256R1())


def _name(common_name: str) -> x509.Name:
    return x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, common_name)])


def _ca(common_name: str) -> tuple[x509.Certificate, ec.EllipticCurvePrivateKey]:
    key = _key()
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(_name(common_name))
        .issuer_name(_name(common_name))
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(hours=1))
        .not_valid_after(now + VALIDITY)
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .add_extension(
            x509.KeyUsage(
                digital_signature=True,
                content_commitment=False,
                key_encipherment=False,
                data_encipherment=False,
                key_agreement=False,
                key_cert_sign=True,
                crl_sign=True,
                encipher_only=False,
                decipher_only=False,
            ),
            critical=True,
        )
        .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), critical=False)
        .sign(key, hashes.SHA256())
    )
    return cert, key


def _leaf(
    common_name: str, ca: x509.Certificate, ca_key: ec.EllipticCurvePrivateKey
) -> tuple[x509.Certificate, ec.EllipticCurvePrivateKey]:
    key = _key()
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(_name(common_name))
        .issuer_name(ca.subject)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(hours=1))
        .not_valid_after(now + VALIDITY)
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .add_extension(
            x509.SubjectAlternativeName(
                [x509.DNSName("localhost"), x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]
            ),
            critical=False,
        )
        .add_extension(
            x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH, ExtendedKeyUsageOID.CLIENT_AUTH]),
            critical=False,
        )
        .add_extension(x509.SubjectKeyIdentifier.from_public_key(key.public_key()), critical=False)
        .add_extension(
            x509.AuthorityKeyIdentifier.from_issuer_public_key(ca_key.public_key()), critical=False
        )
        .sign(ca_key, hashes.SHA256())
    )
    return cert, key


def _write_cert(path: Path, cert: x509.Certificate) -> None:
    path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))


def _write_key(path: Path, key: ec.EllipticCurvePrivateKey) -> None:
    path.write_bytes(
        key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
    )
    path.chmod(0o600)


def generate(directory: Path) -> Path:
    """Write a fresh PKI into `directory` (created if missing); return it."""
    directory.mkdir(parents=True, exist_ok=True)
    ca, ca_key = _ca("gears oop-e2e installation CA")
    leaf, leaf_key = _leaf("gears oop-e2e process", ca, ca_key)
    foreign_ca, foreign_ca_key = _ca("gears oop-e2e foreign CA")
    foreign, foreign_key = _leaf("gears oop-e2e foreign client", foreign_ca, foreign_ca_key)
    _write_cert(directory / "ca.crt", ca)
    _write_cert(directory / "tls.crt", leaf)
    _write_key(directory / "tls.key", leaf_key)
    _write_cert(directory / "foreign-ca.crt", foreign_ca)
    _write_cert(directory / "foreign.crt", foreign)
    _write_key(directory / "foreign.key", foreign_key)
    return directory


if __name__ == "__main__":
    print(generate(Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT_DIR))
