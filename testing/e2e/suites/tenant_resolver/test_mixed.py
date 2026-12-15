"""Mixed: a second resolver with the REST role off is never listed.

Scenarios: scenarios/remote.md (TR-MIX-*).
"""
from __future__ import annotations

import time

import httpx
import pytest

from .conftest import EMBEDDED
from .helpers import BASE, REQUEST_TIMEOUT, TENANT_BEARER, assert_response, get
from .test_consumer import allowed_subtree, evaluate

GEARS = "/service-discovery/v1/gears"

# Registration is asynchronous: the listing is sampled over this window, not once. With
# the REST role on, the second instance is listed well within it.
STABLE_WINDOW_SECS = 5.0
SAMPLE_EVERY_SECS = 0.5


def listed_instances(cluster) -> list[str]:
    """Instance ids the directory lists under `tenant-resolver` (the edge accepts any bearer)."""
    r = httpx.get(f"{cluster.base_url}{GEARS}", headers={"Authorization": f"Bearer {TENANT_BEARER}"},
                  timeout=REQUEST_TIMEOUT)
    if r.status_code != 200:
        pytest.fail(f"listing gears: status {r.status_code}", pytrace=False)
    for gear in r.json():
        if gear.get("name") == "tenant-resolver":
            return sorted(i["instance_id"] for i in gear.get("instances", []))
    return []


def assert_listing_stays(cluster, expected: list[str], what: str) -> None:
    deadline = time.monotonic() + STABLE_WINDOW_SECS
    while True:
        if listed_instances(cluster) != expected:
            pytest.fail(f"{what}: the instances listed under tenant-resolver changed",
                        pytrace=False)
        if time.monotonic() >= deadline:
            return
        time.sleep(SAMPLE_EVERY_SECS)


@pytest.mark.scenario("TR-MIX-001")
def test_a_resolver_with_the_rest_role_off_is_not_listed(cluster):
    before = listed_instances(cluster)
    if len(before) != 1:
        pytest.fail(f"expected the dedicated resolver alone, found {len(before)} instances",
                    pytrace=False)

    cluster.start(EMBEDDED)
    try:
        cluster.wait_ready(EMBEDDED)
        assert_listing_stays(cluster, before, "after the second resolver is ready")

        # Its listener serves no resolver route: register_rest mounted nothing.
        own = get(cluster.url(EMBEDDED), f"{BASE}/root-tenant")
        if own["status"] != 404:
            pytest.fail(f"the second resolver's own route: status {own['status']}, expected 404",
                        pytrace=False)

        # Its tree has an extra tenant under the root: an answer that came from it would
        # not be the dedicated resolver's subtree.
        assert_response(evaluate(cluster), allowed_subtree(),
                        "R8 evaluation beside the second resolver")
        assert_listing_stays(cluster, before, "after the evaluation")
    finally:
        cluster.stop(EMBEDDED)
