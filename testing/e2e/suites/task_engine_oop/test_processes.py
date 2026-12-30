"""What only the out-of-process profile has: the seams between the processes."""
import asyncio
import signal
import time

import httpx
import pytest

from ..task_engine.conftest import (
    PREFIX,
    QUEUE,
    TERMINAL_STATES,
    create_task,
    get_task,
    report_id,
    wait_for,
)
from .conftest import (
    ENGINE,
    ENGINE_URL,
    SECOND_ENGINE,
    SECOND_ENGINE_URL,
    WORKER,
    Processes,
    status,
)

TENANT_A = {"Authorization": "Bearer e2e-token-tenant-a"}
TENANT_B = {"Authorization": "Bearer e2e-token-tenant-b"}
# The subject behind the client credentials of the worker.
WORKER_SUBJECT = "55555555-6a88-4768-9dfc-6bcd5187d9ed"


class TestAuthentication:
    """The engine asks the AuthN resolver of the platform, also without the edge."""

    @pytest.mark.parametrize(
        "headers", [{}, {"Authorization": "Bearer nobody-knows-this"}], ids=["none", "unknown"]
    )
    async def test_the_engine_refuses_a_caller_it_cannot_name(self, headers):
        async with httpx.AsyncClient(headers=headers, timeout=10) as client:
            resp = await client.get(f"{ENGINE_URL}{PREFIX}/queues")
        assert resp.status_code == 401, resp.text

    async def test_the_engine_knows_the_tenant_of_a_token(self, tenant_a):
        task = await create_task(tenant_a)
        url = f"{ENGINE_URL}{PREFIX}/tasks/{task['id']}"
        assert status(url, headers=TENANT_A) == 200
        assert status(url, headers=TENANT_B) == 404


class TestRemoteWorker:
    async def test_the_worker_signs_in_with_its_own_client(self, tenant_a):
        """The history names the subject of the client credentials, not the creator."""
        task = await create_task(tenant_a)
        done = await wait_for(tenant_a, task["id"], TERMINAL_STATES)
        assert done["state"] == "completed", done
        resp = await tenant_a.get(f"/tasks/{task['id']}/events")
        assert resp.status_code == 200, resp.text
        claimed = [e for e in resp.json()["items"] if e["event_type"] == "taskClaimed"]
        assert claimed and WORKER_SUBJECT in str(claimed[0]), claimed

    async def test_a_waiting_claim_gets_a_task_that_comes_later(self):
        """A claim is held open across the edge until there is work."""
        async with httpx.AsyncClient(
            base_url=f"{ENGINE_URL}{PREFIX}", headers=TENANT_B, timeout=30
        ) as client:
            started = time.monotonic()
            waiting = asyncio.create_task(
                client.post(
                    "/tasks/claim",
                    json={"queues": [QUEUE], "max_tasks": 1, "wait_secs": 20, "worker_id": "late"},
                )
            )
            await asyncio.sleep(2)
            assert not waiting.done(), "the claim did not wait"
            task = await create_task(client)
            resp = await waiting
            assert resp.status_code == 200, resp.text
            claims = resp.json()["claims"]
            assert [c["task"]["id"] for c in claims] == [task["id"]], claims
            assert time.monotonic() - started < 15, "the claim waited for its timeout"
            token = claims[0]["lease"]["lease_token"]
            released = await client.post(f"/tasks/{task['id']}/cancel", json={"reason": "e2e"})
            assert released.status_code in (200, 202), released.text
            await client.post(f"/tasks/{task['id']}/release", json={"lease_token": token})


class TestTwoEngines:
    async def test_a_claim_at_one_engine_is_woken_by_the_other(self, processes: Processes):
        """The ready signal goes through the cluster gear, which is a third process."""
        processes.start_second_engine()
        try:
            async with (
                httpx.AsyncClient(
                    base_url=f"{ENGINE_URL}{PREFIX}", headers=TENANT_B, timeout=40
                ) as first,
                httpx.AsyncClient(
                    base_url=f"{SECOND_ENGINE_URL}{PREFIX}", headers=TENANT_B, timeout=40
                ) as second,
            ):
                waiting = asyncio.create_task(
                    second.post(
                        "/tasks/claim",
                        json={"queues": [QUEUE], "max_tasks": 1, "wait_secs": 30, "worker_id": "w2"},
                    )
                )
                await asyncio.sleep(2)
                assert not waiting.done(), "the claim did not wait"
                created = time.monotonic()
                task = await create_task(first)
                claims = (await waiting).json()["claims"]
                assert [c["task"]["id"] for c in claims] == [task["id"]], claims
                assert time.monotonic() - created < 10, "nobody woke the claim"

                # A lease that one engine gave is good at the other.
                lease = {"lease_token": claims[0]["lease"]["lease_token"]}
                started = await first.post(f"/tasks/{task['id']}/start", json=lease)
                assert started.status_code == 200, started.text
                done = await first.post(
                    f"/tasks/{task['id']}/complete", json={**lease, "result": {"code": "success"}}
                )
                assert done.status_code == 200, done.text
        finally:
            processes.stop(SECOND_ENGINE)
            processes.wait_routed()


class TestRestarts:
    """Each process may go away and come back; the others stay up."""

    async def test_a_task_waits_for_the_engine_to_come_back(self, processes: Processes, tenant_a):
        """The worker is not restarted: it finds the engine again by itself."""
        done = await create_task(tenant_a)
        await wait_for(tenant_a, done["id"], TERMINAL_STATES)

        assert processes.stop(ENGINE) == 0
        assert status(f"{ENGINE_URL}/healthz") == 0
        processes.start(ENGINE)
        processes.wait_ready(ENGINE)
        processes.wait_routed()

        # What was stored is there, and new work is done.
        assert (await get_task(tenant_a, done["id"]))["state"] == "completed"
        task = await create_task(tenant_a)
        after = await _finished(tenant_a, task["id"])
        assert after["state"] == "completed", after

    async def test_a_killed_worker_loses_its_task_to_the_next_one(
        self, processes: Processes, tenant_a
    ):
        """No goodbye from the worker: the engine takes the task back by its lease."""
        task = await create_task(tenant_a, report_id("slow"))
        await wait_for(tenant_a, task["id"], {"running"})

        processes.stop(WORKER, signal.SIGKILL)
        processes.start(WORKER)
        processes.wait_ready(WORKER)

        done = await _finished(tenant_a, task["id"], timeout=80)
        assert done["state"] == "completed", done
        assert done["attempt"] == 2, done


async def _finished(client: httpx.AsyncClient, task_id: str, timeout: float = 30) -> dict:
    """Longer than ``wait_for``: a process that came back is found again first."""
    deadline = time.monotonic() + timeout
    while True:
        task = await get_task(client, task_id)
        if task["state"] in TERMINAL_STATES:
            return task
        assert time.monotonic() < deadline, f"task stayed {task['state']}: {task}"
        await asyncio.sleep(0.2)
