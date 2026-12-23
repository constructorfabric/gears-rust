"""Native mTLS between the OoP processes (ADR-0013), the TLS variant only.

Collected only under `make e2e-oop-tls` (`OOP_E2E_TLS=1`, see conftest.py). The
rest of the suite runs in the same topology, so its REST and gRPC contract calls
and its edge routing already travel the encrypted hops: edge -> worker over mTLS,
consumer -> provider over REST and gRPC with mTLS, every process -> the
DirectoryService over mTLS. These tests check what the encryption itself must
guarantee:

- every inter-process listener (`LISTENERS`: each worker's oop_http, Flight
  Control's internal listener and both grpc-hubs) refuses plaintext, a client
  without a certificate and a certificate of another CA, and audits each refusal;
- the plaintext probe listener of a worker serves only the probes;
- Flight Control serves the routes workers call on its internal listener over
  mTLS, and under `tls.secure_profile` no longer on the edge;
- a worker reaches Flight Control's REST surface over the internal listener with
  its client bundle (the `publish-gts` deployment step), and refuses a
  plaintext registry;
- the directory hands out `https://` endpoints.

Restarted and moved gears over mTLS: test_lifecycle.py.
"""
from __future__ import annotations

import socket
import ssl
import time
from dataclasses import dataclass

import httpx
import pytest

from .conftest import (
    BASE_URL,
    DIRECTORY_PORT,
    GEAR_PORTS,
    GEAR_PROBE_PORTS,
    INTERNAL_PORT,
    INTERNAL_URL,
    PROVIDER_GRPC_PORT,
    REQUEST_TIMEOUT,
    TOKEN,
    directory_grpc_services,
    tls_context,
)

PING = "/hello/v1/ping"
# A tenant route of types-registry, a gear Flight Control hosts and workers call.
REGISTRY_ROUTE = "/types-registry/v1/entities"
# How long the audit line of a refused handshake may take to reach the log.
AUDIT_TIMEOUT = 10

# The first bytes of an HTTP/2 client: the preface and an empty SETTINGS frame.
H2_PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + bytes([0, 0, 0, 4, 0, 0, 0, 0, 0])
H2_FRAME_HEADER = 9
H2_SETTINGS = b"\x04"  # the frame type, byte 3 of the header
TLS_ALERT_RECORD = b"\x15"  # the content type, byte 0 of a TLS record


@dataclass(frozen=True)
class Listener:
    """An inter-process TLS listener of the topology."""
    bin_name: str  # the process
    name: str      # `listener` in its audit events
    port: int
    alpn: str

    def __str__(self) -> str:
        return f"{self.bin_name}-{self.name}"

    def connect(self) -> socket.socket:
        return socket.create_connection(("127.0.0.1", self.port), timeout=REQUEST_TIMEOUT)


HUB_LISTENERS = [
    Listener("flight-control", "grpc_hub", DIRECTORY_PORT, "h2"),
    Listener("api-contracts-oop", "grpc_hub", PROVIDER_GRPC_PORT, "h2"),
]
# Every inter-process listener: all but the edge and the probe listeners.
LISTENERS = [
    *(Listener(name, "oop_http", port, "http/1.1") for name, port in GEAR_PORTS.items()),
    Listener("flight-control", "api_gateway_internal", INTERNAL_PORT, "http/1.1"),
    *HUB_LISTENERS,
]


def _get(url: str, **kw) -> httpx.Response:
    """GET as an installation client."""
    return httpx.get(url, verify=tls_context(), timeout=REQUEST_TIMEOUT, **kw)


def _wait_for_line(cluster, bin_name: str, *needles: str) -> None:
    """A line of the process log contains every one of `needles`."""
    deadline = time.monotonic() + AUDIT_TIMEOUT
    while time.monotonic() < deadline:
        for line in cluster.log_text(bin_name).splitlines():
            if all(needle in line for needle in needles):
                return
        time.sleep(0.2)
    pytest.fail(f"{bin_name}: no log line with {needles!r} after {AUDIT_TIMEOUT}s")


def _audited(cluster, listener: Listener, client_port: int, reason: str) -> None:
    """The listener logged a `tls_handshake_failed` event with `reason` for the
    connection from `client_port`."""
    _wait_for_line(
        cluster,
        listener.bin_name,
        'event="tls_handshake_failed"',
        f'listener="{listener.name}"',
        f"peer_addr=127.0.0.1:{client_port} ",
        f'reason="{reason}"',
    )


@pytest.mark.parametrize("bin_name", list(GEAR_PORTS))
def test_worker_listener_serves_an_installation_client(oop_cluster, cluster, bin_name):
    """A client with the installation certificate completes the handshake."""
    r = _get(f"{cluster.gear_url(bin_name)}/healthz")
    assert r.status_code == 200, r.text


@pytest.mark.parametrize("listener", HUB_LISTENERS, ids=str)
def test_grpc_hub_serves_an_installation_client(oop_cluster, listener):
    """Both grpc-hub listeners complete the handshake with an installation
    client and speak HTTP/2 to it: the positive half of the refusals below."""
    context = tls_context()
    context.set_alpn_protocols([listener.alpn])
    with listener.connect() as tcp, context.wrap_socket(tcp, server_hostname="localhost") as tls:
        assert tls.selected_alpn_protocol() == "h2"
        tls.sendall(H2_PREFACE)
        reply = tls.recv(H2_FRAME_HEADER)
    assert reply[3:4] == H2_SETTINGS, reply


@pytest.mark.parametrize("listener", LISTENERS, ids=str)
def test_listener_refuses_plaintext(oop_cluster, cluster, listener):
    """Plaintext to a TLS listener gets no application data, at most a TLS
    alert, and is audited as `not_tls`."""
    request = H2_PREFACE if listener.alpn == "h2" else b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n"
    reply = b""
    with listener.connect() as tcp:
        client_port = tcp.getsockname()[1]
        tcp.sendall(request)
        try:
            while chunk := tcp.recv(4096):
                reply += chunk
        except ConnectionError:
            pass  # closed with a reset
    assert reply[:1] in (b"", TLS_ALERT_RECORD), reply
    _audited(cluster, listener, client_port, "not_tls")


@pytest.mark.parametrize(
    ("identity", "reason"),
    [
        pytest.param(None, "no_client_certificate", id="no-certificate"),
        pytest.param("foreign", "untrusted_client_certificate", id="foreign-ca"),
    ],
)
@pytest.mark.parametrize("listener", LISTENERS, ids=str)
def test_listener_requires_an_installation_certificate(
    oop_cluster, cluster, listener, identity, reason
):
    """`client_auth: required`: no certificate, or one of another CA, is refused
    in the handshake, before any request. For Flight Control's grpc-hub this is
    the refusal of a directory registration: registering takes a connection to
    that listener."""
    context = tls_context(identity)
    context.set_alpn_protocols([listener.alpn])
    with listener.connect() as tcp:
        client_port = tcp.getsockname()[1]
        # In TLS 1.3 the client's side of the handshake ends before the server
        # has checked the certificate: the refusal arrives with the first read.
        with pytest.raises((ssl.SSLError, ConnectionError)):
            with context.wrap_socket(tcp, server_hostname="localhost") as tls:
                tls.recv(1)
    _audited(cluster, listener, client_port, reason)


@pytest.mark.parametrize("bin_name", list(GEAR_PROBE_PORTS))
def test_probe_listener_serves_only_the_probes(oop_cluster, bin_name):
    """The plaintext probe listener answers the probes and nothing else."""
    base = f"http://127.0.0.1:{GEAR_PROBE_PORTS[bin_name]}"
    for path in ("/healthz", "/readyz", "/health"):
        r = httpx.get(f"{base}{path}", timeout=REQUEST_TIMEOUT)
        assert r.status_code == 200, f"{path}: {r.status_code} {r.text}"
    for path in ("/.well-known/openapi.json", "/openapi.json", PING):
        r = httpx.get(f"{base}{path}", timeout=REQUEST_TIMEOUT)
        assert r.status_code == 404, f"{path}: {r.status_code}"


def test_internal_listener_serves_the_worker_routes_over_mtls(oop_cluster):
    """Flight Control's internal listener serves a Flight Control gear to an
    installation client."""
    r = _get(f"{INTERNAL_URL}{REGISTRY_ROUTE}", headers={"Authorization": f"Bearer {TOKEN}"})
    assert r.status_code == 200, r.text


def test_secure_profile_drops_the_internal_routes_from_the_edge(oop_cluster):
    """`internal_routes_on_edge` defaults to true; the secure profile turns it off."""
    for path in (REGISTRY_ROUTE, "/service-discovery/v1/gears"):
        r = httpx.get(
            f"{BASE_URL}{path}",
            headers={"Authorization": f"Bearer {TOKEN}"},
            timeout=REQUEST_TIMEOUT,
        )
        assert r.status_code == 404, f"{path}: {r.status_code} {r.text}"


def test_directory_hands_out_https_endpoints(oop_cluster, cluster):
    """Registration under native: the directory's gRPC endpoints are `https://`,
    Flight Control publishes its internal listener for the REST gears it hosts,
    and the edge proxies each worker at its advertised `localhost` endpoint."""
    grpc = directory_grpc_services()
    assert grpc["directory.v1.DirectoryService"] == "https://localhost:50051", grpc
    assert grpc["api_contracts.payment.v1.PaymentApi"] == "https://localhost:9192", grpc
    _wait_for_line(
        cluster,
        "flight-control",
        "registered REST provider via presence manager",
        'gear="types-registry"',
        'endpoint="https://localhost:8443"',
    )
    for bin_name, port in GEAR_PORTS.items():
        _wait_for_line(
            cluster,
            "flight-control",
            "registering gear proxy routes",
            f"gear={bin_name.removesuffix('-oop')} ",
            f"endpoint=localhost:{port} ",
        )


def test_worker_publishes_to_flight_control_over_the_internal_listener(oop_cluster, cluster):
    """Worker -> Flight Control REST: `publish-gts` sends the GTS documents of the
    worker's authn stack to types-registry on the internal listener, with the
    worker's client bundle and platform credential; a plaintext registry is
    refused before any request."""
    done = cluster.run_once(
        "api-contracts-consumer-oop", "publish-gts", "--registry", INTERNAL_URL
    )
    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert "static-authn-plugin: published" in output, output

    refused = cluster.run_once(
        "api-contracts-consumer-oop", "publish-gts", "--registry", "http://localhost:8087"
    )
    assert refused.returncode != 0
    assert "registry endpoint is not https" in refused.stdout + refused.stderr


@pytest.mark.parametrize("bin_name", ["flight-control", *GEAR_PORTS])
def test_every_process_runs_the_secure_profile(oop_cluster, cluster, bin_name):
    """Each process checked the secure profile at start-up."""
    _wait_for_line(
        cluster, bin_name, "secure profile: inter-process traffic is protected by native mTLS"
    )
