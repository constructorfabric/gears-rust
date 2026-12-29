"""A protected route served by Flight Control itself isolates the gateway decision."""
from __future__ import annotations

import pytest

from .conftest import RESOLVER
from .helpers import KNOWN_TOKEN, UNKNOWN_TOKEN, assert_response, get, problem

GEARS = "/service-discovery/v1/gears"


@pytest.mark.scenario("AUTHN-REM-006")
def test_gateway_uses_the_dedicated_resolver(remote_gateway):
    edge = remote_gateway.base_url

    # Wait for the final router, so a bootstrap 503 alone cannot satisfy this check.
    remote_gateway.wait("tenant authentication enabled at the edge",
                        lambda: get(edge, GEARS)["status"] == 401)
    # The gateway wraps the readiness probe's bare 503 in a canonical Problem.
    assert_response(
        get(edge, "/readyz"),
        problem(503, "internal", "Internal", "An internal error occurred. Please retry later.",
                "/readyz", {}),
        "edge waiting for resolver discovery",
    )
    remote_gateway.start(RESOLVER)
    remote_gateway.wait("edge discovers the resolver", lambda: get(edge, "/readyz")["status"] == 200)

    result = get(edge, GEARS, KNOWN_TOKEN)
    if result["status"] != 200 or result["content_type"] != "application/json":
        pytest.fail(f"unexpected directory response (status {result['status']})", pytrace=False)
    modes = {gear["name"]: gear["deployment_mode"] for gear in result["body"]}
    if modes.get("api-gateway") != "compiled_in" or modes.get("authn-resolver") != "out_of_process":
        pytest.fail("unexpected gateway or resolver deployment mode", pytrace=False)
    assert_response(
        get(edge, GEARS, UNKNOWN_TOKEN),
        problem(401, "unauthenticated", "Unauthenticated", "Authentication required",
                GEARS, {"reason": "AUTHN_FAILED"}),
        "gateway rejects an unknown bearer",
    )

    remote_gateway.stop(RESOLVER)
    assert_response(
        get(edge, GEARS, KNOWN_TOKEN),
        problem(503, "service_unavailable", "Service Unavailable", "Service temporarily unavailable",
                GEARS, {"retry_after_seconds": 5}),
        "gateway without a reachable resolver",
    )

    remote_gateway.start(RESOLVER)
    remote_gateway.wait("gateway accepts the bearer after resolver restart",
                        lambda: get(edge, GEARS, KNOWN_TOKEN)["status"] == 200)
