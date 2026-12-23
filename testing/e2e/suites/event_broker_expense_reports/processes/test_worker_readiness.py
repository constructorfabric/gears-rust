"""When a worker is ready, what it does without its broker, and how it stops while it starts."""

from __future__ import annotations

import asyncio

import httpx

from .worker_database import stored_groups

JOINED = "worker joined its group"
REASSIGNED = "partitions reassigned"
RESUMING = "resuming partition from the stored offset"
WORKER_READY = "worker ready: every tenant consumer joined"
START_FAILED = "worker start failed; trying again"
BROKER_REFUSED = "was not found or created: transport: Transport error: client error (Connect)"
LIFECYCLE_TASK_ERROR = "lifecycle task error"
SHUTDOWN_SIGNAL = "shutdown: signal received in OoP bootstrap"
STOP_TIMED_OUT = "lifecycle stop timed out; aborting task"

# The worker waits 1, 2 and 4 s after its first three failed attempts.
ATTEMPTS_BOUND_SECONDS = 30
SIGN_IN_BOUND_SECONDS = 30


async def test_a_worker_is_ready_only_after_every_tenant_consumer_joined(pod_platform, tmp_path):
    tenants = [pod_platform.unused_tenant(), pod_platform.unused_tenant()]
    url = pod_platform.start_worker(
        "worker-two-tenants",
        tmp_path / "reports.db",
        tenants,
        {"REPLICA_ID": "worker-two-tenants"},
    )
    pod_platform.wait_until_ready("worker-two-tenants", url)

    # Each consumer reports its partitions on its own task.
    resuming = await pod_platform.log_lines("worker-two-tenants", RESUMING, count=16)
    groups = stored_groups(tmp_path / "reports.db")
    assert sorted(groups) == sorted(tenants)

    joined = await pod_platform.log_lines("worker-two-tenants", JOINED, count=2)
    assert sorted((line["fields"] for line in joined), key=lambda line: line["tenant"]) == [
        {
            "message": JOINED,
            "replica": "worker-two-tenants",
            "tenant": tenant,
            "group": groups[tenant],
            "partitions": "0, 1, 2, 3, 4, 5, 6, 7",
        }
        for tenant in sorted(tenants)
    ]
    ready = await pod_platform.log_lines("worker-two-tenants", WORKER_READY, count=1)
    assert [line["fields"] for line in ready] == [
        {
            "message": WORKER_READY,
            "replica": "worker-two-tenants",
            "tenants": f"{tenants[0]}, {tenants[1]}",
        }
    ]
    assert sorted(
        (line["fields"] for line in resuming), key=lambda line: (line["tenant"], line["partition"])
    ) == [
        {
            "message": RESUMING,
            "replica": "worker-two-tenants",
            "tenant": tenant,
            "partition": partition,
            "position": "earliest",
        }
        for tenant in sorted(tenants)
        for partition in range(8)
    ]
    messages = pod_platform.log_messages("worker-two-tenants")
    assert [message for message in messages if message in (JOINED, REASSIGNED, WORKER_READY)] == [
        JOINED,
        JOINED,
        WORKER_READY,
    ]


async def test_a_worker_without_its_broker_stays_unready_and_keeps_trying_to_start(
    pod_platform, tmp_path
):
    tenant, other_tenant = pod_platform.unused_tenant(), pod_platform.unused_tenant()
    url = pod_platform.start_worker(
        "worker-no-broker",
        tmp_path / "reports.db",
        [tenant, other_tenant],
        {"REPLICA_ID": "worker-no-broker"},
        broker_url=pod_platform.unused_url(),
    )

    failed = await pod_platform.log_lines(
        "worker-no-broker", START_FAILED, count=3, seconds=ATTEMPTS_BOUND_SECONDS
    )
    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as worker:
        unready = await worker.get("/readyz")
    assert unready.status_code == 503, unready.text
    assert unready.json() == {"state": "starting", "ready": False}
    assert [line["fields"] for line in failed[:3]] == [
        {
            "message": START_FAILED,
            "replica": "worker-no-broker",
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": f"the consumer group of tenant {tenant} {BROKER_REFUSED}",
        }
        for attempt, retry_in_ms in [(1, 1000), (2, 2000), (3, 4000)]
    ]
    messages = pod_platform.log_messages("worker-no-broker")
    assert [message for message in messages if message in (JOINED, LIFECYCLE_TASK_ERROR)] == []


async def test_a_worker_stopped_while_it_signs_in_exits_well_within_its_stop_timeout(
    pod_platform, tmp_path
):
    tenant = pod_platform.unused_tenant()
    asked = pod_platform.identity_provider.hold(pod_platform.client_id(tenant))
    pod_platform.start_worker(
        "worker-signing-in",
        tmp_path / "reports.db",
        [tenant],
        {"REPLICA_ID": "worker-signing-in"},
    )
    assert await asyncio.to_thread(asked.wait, SIGN_IN_BOUND_SECONDS), (
        "no token request to hold; the worker logged "
        f"{pod_platform.log_messages('worker-signing-in')}"
    )

    # One sign-in may take 20 s, and the runtime gives the worker 30 s to stop.
    assert pod_platform.terminate("worker-signing-in") == 0

    stopped = await pod_platform.log_lines("worker-signing-in", SHUTDOWN_SIGNAL, count=1)
    assert [line["fields"] for line in stopped] == [{"message": SHUTDOWN_SIGNAL}]
    messages = pod_platform.log_messages("worker-signing-in")
    assert [message for message in messages if message in (STOP_TIMED_OUT, START_FAILED)] == []


async def test_a_worker_stopped_between_start_attempts_exits_well_within_its_stop_timeout(
    pod_platform, tmp_path
):
    tenant = pod_platform.unused_tenant()
    pod_platform.start_worker(
        "worker-between-attempts",
        tmp_path / "reports.db",
        [tenant],
        {"REPLICA_ID": "worker-between-attempts"},
        broker_url=pod_platform.unused_url(),
    )
    await pod_platform.log_lines(
        "worker-between-attempts", START_FAILED, count=4, seconds=ATTEMPTS_BOUND_SECONDS
    )

    # The worker now waits 8 s, longer than the 5 s that `terminate` allows.
    assert pod_platform.terminate("worker-between-attempts") == 0

    stopped = await pod_platform.log_lines("worker-between-attempts", SHUTDOWN_SIGNAL, count=1)
    assert [line["fields"] for line in stopped] == [{"message": SHUTDOWN_SIGNAL}]
    failed = await pod_platform.log_lines("worker-between-attempts", START_FAILED, count=4)
    assert [line["fields"] for line in failed] == [
        {
            "message": START_FAILED,
            "replica": "worker-between-attempts",
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": f"the consumer group of tenant {tenant} {BROKER_REFUSED}",
        }
        for attempt, retry_in_ms in [(1, 1000), (2, 2000), (3, 4000), (4, 8000)]
    ]
    assert STOP_TIMED_OUT not in pod_platform.log_messages("worker-between-attempts")
