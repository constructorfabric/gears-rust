"""E2E tests for the OCI registry auth plugin (#6633), which another gear
supplies to OAGW (ADR-0024).

A private server runs with the plugin's allowlist naming a fake token endpoint
(HTTPS, with a CA of its own). The fake registry accepts only tokens that
endpoint issued, for the repository and the action they were issued for.
"""
from __future__ import annotations

import base64
import contextlib
import datetime
import http.server
import ipaddress
import json
import ssl
import threading
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import httpx
import pytest
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

from .helpers import AUTH_PLUGIN_SCHEMA, assert_problem, create_route, create_upstream, create_upstream_raw
from .private_server import REPO_ROOT, private_oagw

# Starting the private server may take longer than the default timeout; it has
# a limit of its own.
pytestmark = pytest.mark.timeout(60, func_only=True)

_PLUGIN = f"{AUTH_PLUGIN_SCHEMA}cf.builtin.oci_registry.auth_plugin.v1"
_GENERIC_TYPE = "gts.cf.core.credstore.credential.v1~cf.core.credstore.generic.v1~"
_SCENARIO = "positive-9.16-oci-registry-token-exchange"
_SERVICE = "registry.example.com"
_USER = "robot$puller"
_PASSWORD = "hush-registry-password"
_BASIC = base64.b64encode(f"{_USER}:{_PASSWORD}".encode()).decode()


@dataclass
class _Fakes:
    """The registry, its token endpoint and a trap no request may reach."""

    # Seconds, by repository. Usable for half of a short lifetime.
    lifetimes: dict[str, int] = field(default_factory=dict)
    token_requests: list[tuple[str, dict]] = field(default_factory=list)
    # Token -> scope.
    issued: dict[str, str] = field(default_factory=dict)
    # (method, path, authorization, body length).
    registry_requests: list[tuple[str, str, str | None, int]] = field(default_factory=list)
    trapped: list[str] = field(default_factory=list)
    ports: dict[str, int] = field(default_factory=dict)

    @property
    def registry_url(self) -> str:
        return f"http://127.0.0.1:{self.ports['registry']}"

    def token_url(self, name: str = "token", path: str = "/token") -> str:
        return f"https://127.0.0.1:{self.ports[name]}{path}"


class _Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    fakes: _Fakes

    def log_message(self, *_args):
        pass

    def _send(self, status: int, body: dict | None = None, **headers: str) -> None:
        data = json.dumps(body or {}).encode()
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)


class _TokenEndpoint(_Handler):
    def do_GET(self):
        url = urlsplit(self.path)
        query = {k: v[0] for k, v in parse_qs(url.query).items()}
        self.fakes.token_requests.append((url.path, query))
        if url.path == "/redirect":
            self._send(307, location=self.fakes.token_url("trap"))
            return
        if url.path == "/down":
            self._send(503)
            return
        if self.headers.get("authorization") != f"Basic {_BASIC}" or query.get("service") != _SERVICE:
            self._send(401, {"details": "incorrect username or password"})
            return
        scope = query.get("scope", "")
        token = f"hush-token-{uuid.uuid4().hex}"
        self.fakes.issued[token] = scope
        repository = scope.split(":")[1] if scope else ""
        self._send(200, {"token": token, "expires_in": self.fakes.lifetimes.get(repository, 300)})


class _Registry(_Handler):
    def _handle(self):
        length = 0
        if "chunked" in self.headers.get("transfer-encoding", ""):
            while size := int(self.rfile.readline().strip(), 16):
                length += size
                self.rfile.read(size + 2)
            self.rfile.readline()
        else:
            length = int(self.headers.get("content-length", 0))
            self.rfile.read(length)
        authorization = self.headers.get("authorization")
        self.fakes.registry_requests.append((self.command, self.path, authorization, length))
        scope = self.fakes.issued.get((authorization or "").removeprefix("Bearer "))
        action = "pull" if self.command in ("GET", "HEAD") else "push"
        if self.path == "/v2/":
            allowed = scope is not None
        elif scope:
            _, repository, actions = scope.split(":")
            allowed = self.path.startswith(f"/v2/{repository}/") and action in actions.split(",")
        else:
            allowed = False
        if not allowed or "/denied/" in self.path:
            # A challenge that would steer a client that follows it.
            realm = self.fakes.token_url("trap")
            self._send(401, www_authenticate=f'Bearer realm="{realm}",service="{_SERVICE}"')
            return
        self._send(200, {"path": self.path})

    do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = _handle


class _Trap(_Handler):
    def do_GET(self):
        self.fakes.trapped.append(self.path)
        self._send(200, {"token": "hush-token-trap"})


def _tls_context(directory: Path) -> tuple[ssl.SSLContext, Path]:
    """A server context for 127.0.0.1, and the CA certificate that signed it."""
    now = datetime.datetime.now(datetime.timezone.utc)

    def certificate(common_name, public_key, issuer, signing_key, extension, critical):
        return (
            x509.CertificateBuilder()
            .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, common_name)]))
            .issuer_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, issuer)]))
            .public_key(public_key)
            .serial_number(x509.random_serial_number())
            .not_valid_before(now - datetime.timedelta(hours=1))
            .not_valid_after(now + datetime.timedelta(days=1))
            .add_extension(extension, critical=critical)
            .sign(signing_key, hashes.SHA256())
        )

    ca_key = ec.generate_private_key(ec.SECP256R1())
    ca = certificate(
        "e2e-oci-ca", ca_key.public_key(), "e2e-oci-ca", ca_key,
        x509.BasicConstraints(ca=True, path_length=None), True,
    )
    key = ec.generate_private_key(ec.SECP256R1())
    leaf = certificate(
        "e2e-oci-token", key.public_key(), "e2e-oci-ca", ca_key,
        x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]), False,
    )
    pem = serialization.Encoding.PEM
    ca_file, cert_file, key_file = (directory / n for n in ("ca.pem", "cert.pem", "key.pem"))
    ca_file.write_bytes(ca.public_bytes(pem))
    cert_file.write_bytes(leaf.public_bytes(pem))
    key_file.write_bytes(key.private_bytes(
        pem, serialization.PrivateFormat.PKCS8, serialization.NoEncryption(),
    ))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(cert_file, key_file)
    return context, ca_file


@contextlib.contextmanager
def _fakes(directory: Path):
    context, ca_file = _tls_context(directory)
    fakes = _Fakes()
    servers = []
    try:
        for name, handler, tls in (
            ("token", _TokenEndpoint, True), ("trap", _Trap, True), ("registry", _Registry, False),
        ):
            bound = type(handler.__name__, (handler,), {"fakes": fakes})
            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), bound)
            servers.append(server)
            server.daemon_threads = True
            if tls:
                server.socket = context.wrap_socket(server.socket, server_side=True)
            fakes.ports[name] = server.server_address[1]
            threading.Thread(target=server.serve_forever, daemon=True).start()
        yield fakes, ca_file
    finally:
        for server in servers:
            server.shutdown()
            server.server_close()


@pytest.fixture(scope="module")
def rig(tmp_path_factory):
    """``(fakes, base_url)`` of a private server with the plugin configured."""
    with _fakes(tmp_path_factory.mktemp("oci")) as (fakes, ca_file):
        gears = {
            "oci-registry-auth-plugin": {
                "allowed_token_hosts": [f"127.0.0.1:{fakes.ports['token']}"],
                "ca_file": str(ca_file),
            },
        }
        with private_oagw(log_suffix="oagw-oci", gears=gears) as (_, base_url):
            yield fakes, base_url


@pytest.fixture(autouse=True)
def _forget(rig):
    fakes, _ = rig
    for record in (fakes.token_requests, fakes.registry_requests, fakes.trapped):
        record.clear()


async def _store_secret(client, base_url, headers, value: str) -> str:
    ref = f"e2e-oci-{uuid.uuid4().hex[:12]}"
    resp = await client.put(
        f"{base_url}/credstore/v1/credentials/{ref}",
        headers={**headers, "If-None-Match": "*"},
        json={"type": _GENERIC_TYPE, "sharing": "tenant", "secret": value},
    )
    # Report only the reference and status, never the body.
    assert resp.status_code == 201, f"could not create secret {ref!r}: HTTP {resp.status_code}"
    return ref


async def _registry(client, rig, headers, *, password=_PASSWORD, raw=False, **config):
    """An upstream for the fake registry; the URL of its ``/v2`` API, or the
    raw response of the write."""
    fakes, base_url = rig
    alias = f"oci-{uuid.uuid4().hex[:8]}"
    auth = {
        "type": _PLUGIN,
        "sharing": "private",
        "config": {
            "token_endpoint": fakes.token_url(),
            "service": _SERVICE,
            "username_ref": f"cred://{await _store_secret(client, base_url, headers, _USER)}",
            "password_ref": f"cred://{await _store_secret(client, base_url, headers, password)}",
            **config,
        },
    }
    if raw:
        return await create_upstream_raw(
            client, base_url, headers, fakes.registry_url, alias=alias, auth=auth,
        )
    upstream = await create_upstream(
        client, base_url, headers, fakes.registry_url, alias=alias, auth=auth,
    )
    await create_route(
        client, base_url, headers, upstream["id"],
        ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"], "/v2",
    )
    return f"{base_url}/oagw/v1/proxy/{alias}/v2"


def _scopes(fakes: _Fakes) -> list[str | None]:
    return [query.get("scope") for _, query in fakes.token_requests]


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_a_pull_exchanges_credentials_once_per_repository(rig, oagw_headers):
    """The registry gets a token for the repository of each request, never the
    password; the token is reused, and the caller sees neither."""
    fakes, _ = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(client, rig, oagw_headers)
        for method, path in (
            ("HEAD", "/library/alpine/manifests/latest"),
            ("GET", "/library/alpine/manifests/latest"),
            ("GET", "/library/alpine/blobs/sha256:abc"),
            ("GET", "/team/app/tags/list"),
        ):
            resp = await client.request(method, f"{url}{path}", headers=oagw_headers)
            assert resp.status_code == 200, f"{method} {path}: {resp.status_code} {resp.text[:500]}"
            assert "hush" not in f"{resp.headers}{resp.text}"
    assert _scopes(fakes) == ["repository:library/alpine:pull", "repository:team/app:pull"]
    assert len(fakes.registry_requests) == 4
    assert all(auth.startswith("Bearer hush-token-") for _, _, auth, _ in fakes.registry_requests)
    assert fakes.trapped == []


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_a_push_asks_for_push_access_and_streams_the_layer(rig, oagw_headers):
    fakes, _ = rig

    async def layer():
        for _ in range(8):
            yield b"x" * 65536

    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(client, rig, oagw_headers)
        resp = await client.post(f"{url}/team/push/blobs/uploads", headers=oagw_headers)
        assert resp.status_code == 200, resp.text[:500]
        resp = await client.patch(
            f"{url}/team/push/blobs/uploads/session-1",
            headers={**oagw_headers, "content-type": "application/octet-stream"},
            content=layer(),
        )
        assert resp.status_code == 200, resp.text[:500]
    assert _scopes(fakes) == ["repository:team/push:pull,push"]
    assert fakes.registry_requests[-1][3] == 8 * 65536


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_an_expired_token_is_replaced(rig, oagw_headers):
    fakes, _ = rig
    # Usable for half of it: one second.
    fakes.lifetimes["team/short"] = 2
    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(client, rig, oagw_headers)
        first = await client.get(f"{url}/team/short/tags/list", headers=oagw_headers)
        # Past the lifetime of the first token.
        threading.Event().wait(2.1)
        second = await client.get(f"{url}/team/short/tags/list", headers=oagw_headers)
        assert (first.status_code, second.status_code) == (200, 200)
    assert len(fakes.token_requests) == 2
    assert fakes.registry_requests[0][2] != fakes.registry_requests[1][2]


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_the_registrys_challenge_is_not_followed(rig, oagw_headers):
    """A 401 from the registry is the caller's to see. The realm it names gets
    no request."""
    fakes, _ = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(client, rig, oagw_headers)
        resp = await client.get(f"{url}/team/denied/manifests/latest", headers=oagw_headers)
    assert resp.status_code == 401
    assert resp.headers.get("x-oagw-error-source") == "upstream"
    assert len(fakes.registry_requests) == 1
    assert fakes.trapped == []


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("password", "path", "status", "reason"),
    [
        pytest.param("hush-wrong", "/token", 401, "AUTH_PLUGIN_FAILED", id="wrong-password"),
        pytest.param(_PASSWORD, "/redirect", 502, None, id="redirect"),
        pytest.param(_PASSWORD, "/down", 503, "IDENTITY_PROVIDER_UNAVAILABLE", id="down"),
    ],
)
async def test_a_failed_exchange_stops_the_request(
    rig, oagw_headers, password, path, status, reason,
):
    """Nothing reaches the registry, and a redirect gets no credentials."""
    fakes, _ = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(
            client, rig, oagw_headers, password=password, token_endpoint=fakes.token_url(path=path),
        )
        resp = await client.get(f"{url}/team/app/manifests/latest", headers=oagw_headers)
    assert_problem(resp, status, reason=reason)
    assert "hush" not in resp.text
    assert fakes.registry_requests == []
    assert fakes.trapped == []


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
@pytest.mark.parametrize("path", ["/_catalog", "/Team/app/tags/list", "/a%3Apull,push/tags/list"])
async def test_a_path_without_a_repository_is_refused(rig, oagw_headers, path):
    fakes, _ = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        url = await _registry(client, rig, oagw_headers)
        resp = await client.get(f"{url}{path}", headers=oagw_headers)
    assert_problem(resp, 400, category="invalid_argument")
    assert fakes.token_requests == []
    assert fakes.registry_requests == []


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_only_an_allowlisted_https_endpoint_can_be_configured(rig, oagw_headers):
    fakes, _ = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        for endpoint in (
            # Same host, another port.
            fakes.token_url("trap"),
            fakes.token_url().replace("https://", "http://"),
            f"https://127.0.0.1:{fakes.ports['token']}@auth.example.com/token",
            "https://auth.example.com/token",
        ):
            resp = await _registry(client, rig, oagw_headers, raw=True, token_endpoint=endpoint)
            problem = assert_problem(resp, 400, esrc=None, category="invalid_argument")
            fields = [v["field"] for v in problem["context"]["field_violations"]]
            assert fields == ["auth.config.token_endpoint"], (endpoint, resp.text[:500])


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_the_server_log_shows_no_secret(rig, oagw_headers):
    """After an exchange that works and one that is refused."""
    fakes, base_url = rig
    async with httpx.AsyncClient(timeout=10.0) as client:
        for password, status in ((_PASSWORD, 200), ("hush-wrong", 401)):
            url = await _registry(client, rig, oagw_headers, password=password)
            resp = await client.get(f"{url}/team/logged/tags/list", headers=oagw_headers)
            assert resp.status_code == status, resp.text[:500]
    port = urlsplit(base_url).port
    log = REPO_ROOT / "testing" / "e2e" / "logs" / f"cf-gears-e2e-{port}-oagw-oci.log"
    text = log.read_text()
    assert "token request refused" in text
    # Not in the assertion message: it would print the log.
    leaked = [s for s in ("hush-token", _PASSWORD, "hush-wrong", _BASIC) if s in text]
    assert not leaked
