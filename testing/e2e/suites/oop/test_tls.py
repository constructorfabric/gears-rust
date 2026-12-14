"""Native mTLS between the OoP processes (ADR-0013), the TLS variant only.

Collected only under `make e2e-oop-tls` (`OOP_E2E_TLS=1`, see conftest.py). The
rest of the suite runs in the same topology, so its REST and gRPC contract calls
and its edge routing already travel the encrypted hops: edge -> worker over mTLS,
consumer -> provider over REST and gRPC with mTLS, every process -> the
DirectoryService over mTLS. These tests check what the encryption itself must
guarantee:

- every inter-process listener refuses plaintext, a client without a
  certificate and a certificate of another CA, and audits each refusal;
- the plaintext probe listener of a worker serves only the probes;
- Flight Control serves the routes workers call on its internal listener over
  mTLS, and under `tls.secure_profile` no longer on the edge;
- a worker reaches Flight Control's REST surface over the internal listener with
  its client bundle (the `publish-gts` deployment step), and refuses a
  plaintext registry;
- the directory hands out `https://` endpoints.
"""
from __future__ import annotations

import time

import httpx
import pytest

from .conftest import (
    BASE_URL,
    GEAR_PORTS,
    GEAR_PROBE_PORTS,
    INTERNAL_URL,
    REQUEST_TIMEOUT,
    TOKEN,
    tls_context,
)

HELLO = "hello-oop"
PING = "/hello/v1/ping"
# A tenant route of types-registry, a gear Flight Control hosts and workers call.
REGISTRY_ROUTE = "/types-registry/v1/entities"
# How long the audit line of a refused handshake may take to reach the log.
AUDIT_TIMEOUT = 10


def _get(url: str, identity: str | None = "installation", **kw) -> httpx.Response:
    return httpx.get(url, verify=tls_context(identity), timeout=REQUEST_TIMEOUT, **kw)


def _wait_for_line(cluster, bin_name: str, *needles: str) -> None:
    """A line of the process log contains every one of `needles`."""
    deadline = time.monotonic() + AUDIT_TIMEOUT
    while time.monotonic() < deadline:
        for line in cluster.log_text(bin_name).splitlines():
            if all(needle in line for needle in needles):
                return
        time.sleep(0.2)
    pytest.fail(f"{bin_name}: no log line with {needles!r} after {AUDIT_TIMEOUT}s")


def _audited(cluster, bin_name: str, listener: str, reason: str) -> None:
    """The listener logged a `tls_handshake_failed` event with `reason`."""
    _wait_for_line(
        cluster,
        bin_name,
        'event="tls_handshake_failed"',
        f'listener="{listener}"',
        f'reason="{reason}"',
    )


@pytest.mark.parametrize("bin_name", list(GEAR_PORTS))
def test_worker_listener_serves_an_installation_client(oop_cluster, cluster, bin_name):
    """A client with the installation certificate completes the handshake."""
    r = _get(f"{cluster.gear_url(bin_name)}/healthz")
    assert r.status_code == 200, r.text


def test_worker_listener_refuses_plaintext(oop_cluster, cluster):
    """Plaintext to a TLS listener fails and is audited as `not_tls`."""
    with pytest.raises(httpx.TransportError):
        httpx.get(f"http://127.0.0.1:{GEAR_PORTS[HELLO]}{PING}", timeout=REQUEST_TIMEOUT)
    _audited(cluster, HELLO, "oop_http", "not_tls")


@pytest.mark.parametrize(
    ("identity", "reason"),
    [(None, "no_client_certificate"), ("foreign", "untrusted_client_certificate")],
)
def test_worker_listener_requires_an_installation_certificate(
    oop_cluster, cluster, identity, reason
):
    """`client_auth: required`: no certificate, or one of another CA, is refused."""
    with pytest.raises(httpx.TransportError):
        _get(f"{cluster.gear_url(HELLO)}{PING}", identity).raise_for_status()
    _audited(cluster, HELLO, "oop_http", reason)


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


def test_internal_listener_serves_the_worker_routes_over_mtls(oop_cluster, cluster):
    """Flight Control's internal listener serves a Flight Control gear to an
    installation client; without a certificate the handshake is refused."""
    r = _get(f"{INTERNAL_URL}{REGISTRY_ROUTE}", headers={"Authorization": f"Bearer {TOKEN}"})
    assert r.status_code == 200, r.text
    with pytest.raises(httpx.TransportError):
        _get(f"{INTERNAL_URL}{REGISTRY_ROUTE}", None).raise_for_status()
    _audited(cluster, "flight-control", "api_gateway_internal", "no_client_certificate")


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
    r = _get(
        f"{INTERNAL_URL}/service-discovery/v1/gears",
        headers={"Authorization": f"Bearer {TOKEN}"},
    )
    assert r.status_code == 200, r.text
    grpc = {
        name: endpoint
        for gear in r.json()
        for instance in gear["instances"]
        for name, endpoint in instance["grpc_services"].items()
    }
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
