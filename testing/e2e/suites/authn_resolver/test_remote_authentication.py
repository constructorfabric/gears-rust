"""Remote AuthN topology: a worker authenticates bearers through the dedicated resolver.

Scenarios: scenarios/remote.md. Whole responses are compared, Problems and readiness
included, with nothing masked. A mismatch reports the check and the statuses only.
"""
from __future__ import annotations

import pytest

from .conftest import RESOLVER, WORKER
from .helpers import (
    KNOWN_TOKEN,
    UNKNOWN_TOKEN,
    WHOAMI,
    assert_response,
    get,
    known_subject,
    post,
    problem,
)

UNAVAILABLE = problem(
    503, "service_unavailable", "Service Unavailable", "Service temporarily unavailable",
    WHOAMI, {"retry_after_seconds": 5},
)


def _readyz(cluster) -> dict:
    return get(cluster.url(WORKER), "/readyz")


@pytest.mark.scenario("AUTHN-REM-001")
def test_a_known_bearer_reaches_the_worker_as_the_subject_the_resolver_mapped(cluster):
    assert_response(get(cluster.base_url, WHOAMI, KNOWN_TOKEN), known_subject(), "whoami")


@pytest.mark.scenario("AUTHN-REM-002")
def test_an_unknown_bearer_is_refused_by_the_worker(cluster):
    assert_response(
        get(cluster.base_url, WHOAMI, UNKNOWN_TOKEN),
        problem(401, "unauthenticated", "Unauthenticated", "Authentication required",
                WHOAMI, {"reason": "AUTHN_FAILED"}),
        "whoami with an unknown bearer",
    )


@pytest.mark.scenario("AUTHN-REM-003")
@pytest.mark.parametrize(
    "path, body",
    [
        ("/authn-resolver/v1/authenticate", {"bearer_token": KNOWN_TOKEN}),
        (
            "/authn-resolver/v1/exchange-client-credentials",
            {"client_id": "authn-e2e-client", "client_secret": "authn-e2e-client-secret"},
        ),
    ],
    ids=["authenticate", "exchange-client-credentials"],
)
def test_the_resolvers_routes_are_not_served_at_the_edge(cluster, path, body):
    assert_response(
        post(cluster.base_url, path, body, KNOWN_TOKEN),
        {
            "status": 404,
            "content_type": "application/problem+json",
            "body": {
                "type": "about:blank",
                "title": "Not Found",
                "status": 404,
                "detail": f"no upstream route registered for '{path}'",
                "instance": path,
                "context": {},
            },
        },
        "the resolver's route at the edge",
    )


@pytest.mark.scenario("AUTHN-REM-004")
def test_a_worker_started_before_the_resolver_becomes_ready_when_it_registers(cluster):
    cluster.stop(WORKER)
    cluster.stop(RESOLVER)
    cluster.start(WORKER)
    try:
        cluster.wait("the worker reports authn-resolver unresolved",
                     lambda: _readyz(cluster)["status"] == 503)
        assert_response(
            _readyz(cluster),
            {
                "status": 503,
                "content_type": "application/json",
                "body": {"state": "starting", "ready": False,
                         "unresolved_deps": ["authn-resolver"]},
            },
            "the worker's readiness without a resolver",
        )
    finally:
        cluster.start(RESOLVER)

    cluster.wait("the worker becomes ready", lambda: _readyz(cluster)["status"] == 200)
    assert_response(
        _readyz(cluster),
        {"status": 200, "content_type": "application/json",
         "body": {"state": "ready", "ready": True}},
        "the worker's readiness with the resolver",
    )
    cluster.wait("the known bearer reaches the worker",
                 lambda: get(cluster.base_url, WHOAMI, KNOWN_TOKEN)["status"] == 200)
    assert_response(get(cluster.base_url, WHOAMI, KNOWN_TOKEN), known_subject(), "whoami")


@pytest.mark.scenario("AUTHN-REM-005")
def test_a_stopped_resolver_makes_requests_unavailable_not_unauthenticated(cluster):
    assert_response(get(cluster.base_url, WHOAMI, KNOWN_TOKEN), known_subject(), "whoami")

    cluster.stop(RESOLVER)
    try:
        assert_response(get(cluster.base_url, WHOAMI, KNOWN_TOKEN), UNAVAILABLE,
                        "whoami while the resolver is down")
    finally:
        cluster.start(RESOLVER)

    cluster.wait("the known bearer succeeds again",
                 lambda: get(cluster.base_url, WHOAMI, KNOWN_TOKEN)["status"] == 200)
    assert_response(get(cluster.base_url, WHOAMI, KNOWN_TOKEN), known_subject(),
                    "whoami after the restart")
