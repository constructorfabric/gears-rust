"""A consumer without a resolver: tr-authz-worker reaches the dedicated resolver.

Scenarios: scenarios/remote.md (TR-CON-*).
"""
from __future__ import annotations

import pytest

from .conftest import RESOLVER, WORKER
from .helpers import (
    A,
    A_DELETED,
    A_SUSPENDED,
    B,
    B_CHILD,
    EVALUATE,
    ROOT,
    UNDER_SUSPENDED,
    assert_problem,
    assert_response,
    post,
    r8_request,
)

# ROOT and its descendants under respect, in the resolver's pre-order.
SUBTREE = [ROOT, A, A_SUSPENDED, UNDER_SUSPENDED, A_DELETED, B, B_CHILD]


def evaluate(cluster) -> dict:
    return post(cluster.url(WORKER), EVALUATE, r8_request(ROOT))


def allowed_subtree() -> dict:
    return {
        "status": 200,
        "content_type": "application/json",
        "cache_control": None,
        "body": {
            "decision": True,
            "context": {"constraints": [{"predicates": [
                {"op": "in", "property": "owner_tenant_id", "values": SUBTREE},
            ]}]},
        },
    }


@pytest.mark.scenario("TR-CON-001")
def test_a_subtree_evaluation_drains_descendants_through_the_dedicated_resolver(cluster):
    assert_response(evaluate(cluster), allowed_subtree(), "R8 evaluation")


@pytest.mark.scenario("TR-CON-002")
def test_a_stopped_resolver_fails_the_evaluation_closed_and_a_restart_recovers_it(cluster):
    assert_response(evaluate(cluster), allowed_subtree(), "R8 evaluation before the stop")

    cluster.stop(RESOLVER)
    try:
        assert_problem(evaluate(cluster), 503, "service_unavailable",
                       "R8 evaluation while the resolver is down")
    finally:
        cluster.start(RESOLVER)

    cluster.wait_ready(RESOLVER)
    cluster.wait("the evaluation succeeds again", lambda: evaluate(cluster)["status"] == 200)
    assert_response(evaluate(cluster), allowed_subtree(), "R8 evaluation after the restart")
