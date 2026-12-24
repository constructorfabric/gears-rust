"""What the api and the worker do at their start: migrations, sign-in and the replica id.

A worker signs in the client of each of its tenants, and keeps trying while one is refused.
"""

from __future__ import annotations

import socket
from datetime import datetime

import httpx

from .stack import WORKER_REPLICA_ID

READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"

MIGRATED = "DB migrations completed"
SIGN_IN_REFUSED = "worker service token refused by the identity provider"
START_FAILED = "worker start failed; trying again"
WORKER_READY = "worker ready: every tenant consumer joined"


async def test_a_service_on_a_fresh_database_applies_every_migration_in_both_roles(
    pod_platform,
):
    # Each needs an empty database; the shared one is migrated.
    pod_platform.start_api("api-fresh", pod_platform.new_reports_database("api-fresh"))
    pod_platform.start_worker(
        "worker-fresh",
        [pod_platform.unused_tenant()],
        {"REPLICA_ID": "worker-fresh"},
        database=pod_platform.new_reports_database("worker-fresh"),
    )

    for name in ("api-fresh", "worker-fresh"):
        migrated = await pod_platform.log_lines(name, MIGRATED, count=1)
        assert [line["fields"] for line in migrated] == [
            {"message": MIGRATED, "gear": "reports", "applied": 6, "skipped": 0}
        ]


async def test_migrating_twice_before_run_leaves_nothing_to_apply_at_start(pod_platform):
    # The first job needs an empty database; the shared one is migrated.
    database = pod_platform.new_reports_database("migrated-twice")
    for name in ("migrate-first", "migrate-second"):
        status, log = pod_platform.run_migrate_job(name, database)
        assert status == 0, log
        assert [line for line in log.splitlines() if not line.startswith("{")] == [], log

    pod_platform.start_api("api-migrated", database)

    migrated = await pod_platform.log_lines("api-migrated", MIGRATED, count=1)
    assert [line["fields"] for line in migrated] == [
        {"message": MIGRATED, "gear": "reports", "applied": 0, "skipped": 6}
    ]


async def test_a_worker_signs_each_tenants_client_in_once_at_start(stack):
    [ready] = await stack.log_lines("reports-worker", WORKER_READY, count=1)
    assert ready["fields"] == {
        "message": WORKER_READY,
        "replica": WORKER_REPLICA_ID,
        "tenants": ", ".join(stack.tenants),
    }

    # A later request only replaces a token that runs out.
    ready_at = datetime.fromisoformat(ready["timestamp"])
    signed_in = {
        tenant: len(
            [
                requested_at
                for requested_at in stack.identity_provider.token_requests(
                    stack.client_id(tenant)
                )
                if requested_at < ready_at
            ]
        )
        for tenant in stack.tenants
    }
    assert signed_in == {tenant: 1 for tenant in stack.tenants}


async def test_a_worker_without_replica_id_uses_its_host_name(pod_platform):
    tenant = pod_platform.unused_tenant()

    pod_platform.start_worker("worker-unnamed", [tenant], {})

    prepared = await pod_platform.log_lines("worker-unnamed", "event types prepared", count=1)
    assert [line["fields"] for line in prepared] == [
        {
            "message": "event types prepared",
            "tenant": tenant,
            "types": f"{READY}, {COMPLETED}",
            "replica": socket.gethostname(),
        }
    ]


async def test_a_refused_worker_client_is_retried_and_the_worker_is_ready_once_accepted(
    pod_platform,
):
    refused, accepted = pod_platform.unused_tenant(), pod_platform.unused_tenant()
    refused_client = pod_platform.client_id(refused)
    accepted_client = pod_platform.client_id(accepted)
    identity_provider = pod_platform.identity_provider
    identity_provider.refuse(refused_client)

    url = pod_platform.start_worker(
        "worker-refused", [refused, accepted], {"REPLICA_ID": "worker-refused"}
    )

    failed = await pod_platform.log_lines("worker-refused", START_FAILED, count=2)
    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as worker:
        unready = await worker.get("/readyz")
    # The third attempt starts 2 s after the second one failed.
    assert [line["fields"] for line in failed[:2]] == [
        {
            "message": START_FAILED,
            "replica": "worker-refused",
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": (
                f"worker sign-in for tenant {refused} as client {refused_client} failed: "
                "refused (HTTP 401)"
            ),
        }
        for attempt, retry_in_ms in [(1, 1000), (2, 2000)]
    ]
    assert unready.status_code == 503, unready.text
    assert unready.json() == {"state": "starting", "ready": False}

    identity_provider.accept(refused_client)

    ready = await pod_platform.log_lines("worker-refused", WORKER_READY, count=1)
    assert [line["fields"] for line in ready] == [
        {
            "message": WORKER_READY,
            "replica": "worker-refused",
            "tenants": f"{refused}, {accepted}",
        }
    ]
    pod_platform.wait_until_ready("worker-refused", url)
    refusals = await pod_platform.log_lines("worker-refused", SIGN_IN_REFUSED, count=2)
    assert [line["fields"] for line in refusals] == [
        {
            "message": SIGN_IN_REFUSED,
            "tenant": refused,
            "client_id": refused_client,
            "kind": "refused (HTTP 401)",
        }
        for _ in refusals
    ]
    assert len(identity_provider.token_requests(refused_client)) == len(refusals) + 1
    assert len(identity_provider.token_requests(accepted_client)) == 1


async def test_a_worker_with_the_secrets_of_two_tenants_swapped_is_refused_for_both(
    pod_platform,
):
    first, second = pod_platform.unused_tenant(), pod_platform.unused_tenant()
    first_client = pod_platform.client_id(first)
    second_client = pod_platform.client_id(second)
    variables = pod_platform.worker_secrets([first, second])
    swapped = dict(zip(variables, reversed(variables.values()), strict=True))

    url = pod_platform.start_worker(
        "worker-swapped-secrets",
        [first, second],
        {"REPLICA_ID": "worker-swapped-secrets", **swapped},
    )

    failed = await pod_platform.log_lines("worker-swapped-secrets", START_FAILED, count=1)
    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as worker:
        unready = await worker.get("/readyz")
    assert failed[0]["fields"] == {
        "message": START_FAILED,
        "replica": "worker-swapped-secrets",
        "attempt": 1,
        "retry_in_ms": 1000,
        "error": (
            f"worker sign-in for tenant {first} as client {first_client} failed: "
            "refused (HTTP 401); "
            f"worker sign-in for tenant {second} as client {second_client} failed: "
            "refused (HTTP 401)"
        ),
    }
    refusals = await pod_platform.log_lines("worker-swapped-secrets", SIGN_IN_REFUSED, count=2)
    # A second attempt can already have logged its own refusals.
    assert [line["fields"] for line in refusals[:2]] == [
        {
            "message": SIGN_IN_REFUSED,
            "tenant": tenant,
            "client_id": client_id,
            "kind": "refused (HTTP 401)",
        }
        for tenant, client_id in [(first, first_client), (second, second_client)]
    ]
    assert unready.status_code == 503, unready.text
    assert unready.json() == {"state": "starting", "ready": False}
