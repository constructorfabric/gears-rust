"""An OIDC provider on loopback, with a private CA, for the expense-reports processes."""

from __future__ import annotations

import base64
import binascii
import json
import ssl
import threading
import time
from collections.abc import Iterable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature
from cryptography.x509.oid import NameOID

REALM_PATH = "/realms/expense-reports"
DISCOVERY_PATH = f"{REALM_PATH}/.well-known/openid-configuration"
JWKS_PATH = f"{REALM_PATH}/protocol/openid-connect/certs"
TOKEN_PATH = f"{REALM_PATH}/protocol/openid-connect/token"

AUDIENCE = "expense-reports"
EMPLOYEE = "gts.fabrikam.finance.reports.employee.v1~"
WORKER = "gts.fabrikam.finance.reports.worker.v1~"
SIGNING_KEY_ID = "test-idp-signing-key"
TOKEN_LIFETIME_SECONDS = 300
HANDSHAKE_TIMEOUT_SECONDS = 5


@dataclass(frozen=True)
class WorkerClient:
    """The OAuth2 client the reports worker signs in as for one tenant."""

    tenant: str
    client_id: str
    subject: str


class IdentityProvider:
    """Signs tokens for tests, and answers discovery, JWKS and client-credentials requests."""

    def __init__(self, folder: Path, workers: Iterable[WorkerClient], worker_secret: str):
        self._workers = {worker.client_id: worker for worker in workers}
        self._worker_secret = worker_secret
        self._token_lifetimes: dict[str, int] = {}
        self._refused_clients: set[str] = set()
        self._held_clients: dict[str, threading.Event] = {}
        self._stopping = threading.Event()
        self._token_requests: dict[str, list[datetime]] = {name: [] for name in self._workers}
        self._signing_key = ec.generate_private_key(ec.SECP256R1())
        self.ca_path = folder / "ca.pem"
        self._server = _TlsServer(("127.0.0.1", 0), _handler_for(self), _tls_context(folder))
        self.issuer = f"https://localhost:{self._server.server_port}{REALM_PATH}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stopping.set()
        if self._thread.is_alive():
            self._server.shutdown()
            self._thread.join()
        self._server.server_close()

    def refuse(self, client_id: str) -> None:
        """Answers the worker client's next token requests with 401, until `accept`."""
        self._refused_clients.add(client_id)

    def accept(self, client_id: str) -> None:
        self._refused_clients.discard(client_id)

    def hold(self, client_id: str) -> threading.Event:
        """Leaves the worker client's next token requests without an answer.

        The event is set once the first of them has arrived.
        """
        self._held_clients[client_id] = threading.Event()
        return self._held_clients[client_id]

    def set_token_lifetime(self, client_id: str, seconds: int) -> None:
        """For the tokens the worker client gets from now on."""
        self._token_lifetimes[client_id] = seconds

    def token_requests(self, client_id: str) -> list[datetime]:
        """When the worker client asked for a token, the refused requests included."""
        return list(self._token_requests[client_id])

    def employee_token(
        self, subject: str, tenant: str, key_id: str = SIGNING_KEY_ID, **changed_claims
    ) -> str:
        """`changed_claims` replace the token's claims by name; None leaves a claim out."""
        return self._sign(subject, EMPLOYEE, tenant, key_id, changed_claims)

    def worker_token(
        self, subject: str, tenant: str, key_id: str = SIGNING_KEY_ID, **changed_claims
    ) -> str:
        """As `employee_token`, for a worker."""
        return self._sign(subject, WORKER, tenant, key_id, changed_claims)

    def discovery(self) -> dict:
        origin = self.issuer.removesuffix(REALM_PATH)
        return {
            "issuer": self.issuer,
            "jwks_uri": f"{origin}{JWKS_PATH}",
            "token_endpoint": f"{origin}{TOKEN_PATH}",
        }

    def jwks(self) -> dict:
        public = self._signing_key.public_key().public_numbers()
        return {
            "keys": [
                {
                    "kty": "EC",
                    "crv": "P-256",
                    "alg": "ES256",
                    "use": "sig",
                    "kid": SIGNING_KEY_ID,
                    "x": _base64url(public.x.to_bytes(32, "big")),
                    "y": _base64url(public.y.to_bytes(32, "big")),
                }
            ]
        }

    def client_credentials(
        self, authorization: str, form: dict[str, list[str]]
    ) -> tuple[int, dict]:
        """The status and body the token endpoint answers."""
        client_id, secret = _basic_credentials(authorization)
        worker = self._workers.get(client_id)
        if worker is not None:
            self._token_requests[client_id].append(datetime.now(UTC))
        held = self._held_clients.get(client_id)
        if held is not None:
            held.set()
            # Until the provider stops; every process of the stack has ended by then.
            self._stopping.wait()
        if (
            worker is None
            or secret != self._worker_secret
            or client_id in self._refused_clients
        ):
            return 401, {"error": "invalid_client"}
        if form.get("grant_type") != ["client_credentials"]:
            return 400, {"error": "unsupported_grant_type"}
        lifetime = self._token_lifetimes.get(client_id, TOKEN_LIFETIME_SECONDS)
        expires_at = int(time.time()) + lifetime
        return 200, {
            "access_token": self.worker_token(worker.subject, worker.tenant, exp=expires_at),
            "token_type": "Bearer",
            "expires_in": lifetime,
        }

    def _sign(
        self, subject: str, subject_type: str, tenant: str, key_id: str, changed_claims: dict
    ) -> str:
        issued_at = int(time.time())
        header = {"typ": "JWT", "alg": "ES256", "kid": key_id}
        claims = {
            "iss": self.issuer,
            "sub": subject,
            "sub_type": subject_type,
            "aud": AUDIENCE,
            "iat": issued_at,
            "exp": issued_at + TOKEN_LIFETIME_SECONDS,
            "tenant_id": tenant,
            **changed_claims,
        }
        claims = {name: value for name, value in claims.items() if value is not None}
        signed = ".".join(_base64url(json.dumps(part).encode()) for part in (header, claims))
        # A JWS carries r and s as 32 bytes each; the library signs in DER.
        r, s = decode_dss_signature(
            self._signing_key.sign(signed.encode(), ec.ECDSA(hashes.SHA256()))
        )
        return f"{signed}.{_base64url(r.to_bytes(32, 'big') + s.to_bytes(32, 'big'))}"


class _TlsServer(ThreadingHTTPServer):
    """Handshakes in the connection's own thread, so a stalled client blocks no other."""

    def __init__(self, address: tuple[str, int], handler: type, tls: ssl.SSLContext):
        super().__init__(address, handler)
        self.socket = tls.wrap_socket(self.socket, server_side=True, do_handshake_on_connect=False)

    def finish_request(self, request, client_address) -> None:
        try:
            request.settimeout(HANDSHAKE_TIMEOUT_SECONDS)
            request.do_handshake()
            request.settimeout(None)
            super().finish_request(request, client_address)
        except OSError:
            # A failed handshake or a dropped connection ends only this connection.
            return


def _handler_for(provider: IdentityProvider) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            if self.path == DISCOVERY_PATH:
                self._answer(200, provider.discovery())
            elif self.path == JWKS_PATH:
                self._answer(200, provider.jwks())
            else:
                self._answer(404, {"error": "not_found"})

        def do_POST(self) -> None:
            body = self.rfile.read(int(self.headers.get("content-length", 0)))
            if self.path == TOKEN_PATH:
                authorization = self.headers.get("authorization", "")
                form = parse_qs(body.decode())
                self._answer(*provider.client_credentials(authorization, form))
            else:
                self._answer(404, {"error": "not_found"})

        def _answer(self, status: int, document: dict) -> None:
            body = json.dumps(document).encode()
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args) -> None:
            pass

    return Handler


def _basic_credentials(authorization: str) -> tuple[str, str]:
    """The client id and secret of an HTTP Basic header; empty when it holds none."""
    scheme, _, encoded = authorization.partition(" ")
    if scheme.lower() != "basic":
        return "", ""
    try:
        client_id, _, secret = base64.b64decode(encoded, validate=True).decode().partition(":")
    except (binascii.Error, UnicodeDecodeError):
        return "", ""
    return client_id, secret


def _tls_context(folder: Path) -> ssl.SSLContext:
    """Presents a `localhost` certificate; the CA that signed it is written to `ca.pem`."""
    now = datetime.now(UTC)
    ca_key = ec.generate_private_key(ec.SECP256R1())
    ca_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "expense-reports test CA")])
    ca = (
        x509.CertificateBuilder()
        .subject_name(ca_name)
        .issuer_name(ca_name)
        .public_key(ca_key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - timedelta(hours=1))
        .not_valid_after(now + timedelta(days=1))
        .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
        .sign(ca_key, hashes.SHA256())
    )
    leaf_key = ec.generate_private_key(ec.SECP256R1())
    leaf = (
        x509.CertificateBuilder()
        .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")]))
        .issuer_name(ca_name)
        .public_key(leaf_key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - timedelta(hours=1))
        .not_valid_after(now + timedelta(days=1))
        .add_extension(x509.SubjectAlternativeName([x509.DNSName("localhost")]), critical=False)
        .sign(ca_key, hashes.SHA256())
    )
    (folder / "ca.pem").write_bytes(ca.public_bytes(serialization.Encoding.PEM))
    chain = folder / "localhost.pem"
    chain.write_bytes(
        leaf_key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
        + leaf.public_bytes(serialization.Encoding.PEM)
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(chain)
    return context


def _base64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()
