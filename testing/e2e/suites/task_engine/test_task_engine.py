"""Task Engine E2E: the seams only a live server shows.

One seam per test: a task run to its end by the example worker, the worker
protocol over REST, retries, cancel, idempotent create, and tenant isolation.
"""
import pytest

from .conftest import (
    ENTRY_NOTE,
    QUEUE,
    TERMINAL_STATES,
    claim,
    claim_and_start,
    create_task,
    event_types,
    get_task,
    idempotency_headers,
    report_id,
    task_body,
    wait_for,
)


class TestExampleWorker:
    """The in-process worker takes tasks through the engine."""

    @pytest.mark.smoke
    async def test_task_completes_with_a_result_and_a_history(self, tenant_a):
        report = report_id()
        task = await create_task(tenant_a, report)
        assert task["state"] == "queued", task
        assert task["queue"] == QUEUE, task

        done = await wait_for(tenant_a, task["id"], TERMINAL_STATES)
        assert done["state"] == "completed", done
        assert done["result"]["code"] == "success", done
        assert done["result"]["output"]["report_id"] == report, done
        assert done["attempt"] == 1, done

        events = await event_types(tenant_a, task["id"])
        assert events[0] == "taskCreated", events
        assert "taskClaimed" in events and "taskStarted" in events, events
        assert events[-1] == "taskCompleted", events

    async def test_retryable_failure_is_tried_again(self, tenant_a):
        """A ``flaky-`` report fails its first attempt and passes the second."""
        task = await create_task(tenant_a, report_id("flaky"))
        done = await wait_for(tenant_a, task["id"], TERMINAL_STATES)
        assert done["state"] == "completed", done
        assert done["attempt"] == 2, done
        assert "taskRetrying" in await event_types(tenant_a, task["id"])

    async def test_permanent_failure_ends_the_task(self, tenant_a):
        """A ``missing-`` report fails for good, without a retry."""
        task = await create_task(tenant_a, report_id("missing"))
        done = await wait_for(tenant_a, task["id"], TERMINAL_STATES)
        assert done["state"] == "failed", done
        assert done["attempt"] == 1, done
        assert done["result"]["error"]["code"] == "REPORT_NOT_FOUND", done

    async def test_cancel_reaches_a_running_handler(self, tenant_a):
        """The worker hears of the cancel with a heartbeat and stops."""
        task = await create_task(tenant_a, report_id("slow"))
        await wait_for(tenant_a, task["id"], {"running"})

        resp = await tenant_a.post(f"/tasks/{task['id']}/cancel", json={"reason": "e2e"})
        assert resp.status_code in (200, 202), resp.text

        done = await wait_for(tenant_a, task["id"], TERMINAL_STATES)
        assert done["state"] == "cancelled", done


class TestWorkerProtocol:
    """Claim, start, report and finish over REST."""

    @pytest.mark.smoke
    async def test_claim_start_report_and_complete(self, tenant_b):
        task = await create_task(tenant_b)
        token, session_id = await claim_and_start(tenant_b, task["id"])

        resp = await tenant_b.post(
            "/tasks/heartbeat",
            json={"session_id": session_id, "leases": [{"task_id": task["id"], "lease_token": token}]},
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["leases"][0]["task_id"] == task["id"], resp.text

        resp = await tenant_b.post(
            f"/tasks/{task['id']}/progress",
            json={"lease_token": token, "progress": {"percent": 40}},
        )
        assert resp.status_code == 204, resp.text
        assert (await get_task(tenant_b, task["id"]))["progress"]["percent"] == 40

        resp = await tenant_b.post(
            f"/tasks/{task['id']}/entries",
            json={"lease_token": token, "type": ENTRY_NOTE, "data": {"text": "half way"}},
        )
        assert resp.status_code == 201, resp.text
        entry_id = resp.json()["id"]
        resp = await tenant_b.get(f"/tasks/{task['id']}/entries/{entry_id}")
        assert resp.status_code == 200, resp.text

        resp = await tenant_b.post(
            f"/tasks/{task['id']}/complete",
            json={"lease_token": token, "result": {"code": "success", "output": {"ok": True}}},
        )
        assert resp.status_code == 200, resp.text
        assert resp.json()["state"] == "completed", resp.text
        assert resp.json()["result"]["output"] == {"ok": True}, resp.text

    async def test_release_returns_the_task_and_kills_the_old_lease(self, tenant_b):
        task = await create_task(tenant_b)
        item, _ = await claim(tenant_b, task["id"])
        token = item["lease"]["lease_token"]

        resp = await tenant_b.post(f"/tasks/{task['id']}/release", json={"lease_token": token})
        assert resp.status_code == 200, resp.text
        assert resp.json()["state"] == "queued", resp.text

        resp = await tenant_b.post(f"/tasks/{task['id']}/start", json={"lease_token": token})
        assert resp.status_code == 409, resp.text
        assert resp.headers["content-type"].startswith("application/problem+json"), resp.headers

        token, _ = await claim_and_start(tenant_b, task["id"])
        resp = await tenant_b.post(
            f"/tasks/{task['id']}/complete",
            json={"lease_token": token, "result": {"code": "success"}},
        )
        assert resp.status_code == 200, resp.text


class TestProducer:
    """Create, cancel and search."""

    async def test_same_idempotency_key_makes_one_task(self, tenant_b):
        headers = idempotency_headers()
        body = task_body()
        first = await tenant_b.post("/tasks", json=body, headers=headers)
        again = await tenant_b.post("/tasks", json=body, headers=headers)
        assert first.status_code == 201, first.text
        assert again.status_code in (200, 201), again.text
        assert again.json()["id"] == first.json()["id"], again.text

        resp = await tenant_b.post(f"/tasks/{first.json()['id']}/cancel", json={})
        assert resp.status_code in (200, 202), resp.text

    async def test_cancel_of_a_queued_task_is_final(self, tenant_b):
        task = await create_task(tenant_b)
        resp = await tenant_b.post(f"/tasks/{task['id']}/cancel", json={"reason": "e2e"})
        assert resp.status_code in (200, 202), resp.text
        done = await wait_for(tenant_b, task["id"], TERMINAL_STATES)
        assert done["state"] == "cancelled", done

    async def test_input_is_checked_against_the_task_type(self, tenant_b):
        resp = await tenant_b.post(
            "/tasks",
            json={"type": task_body()["type"], "input": {"rows": 1}},
            headers=idempotency_headers(),
        )
        assert resp.status_code == 400, resp.text
        assert resp.headers["content-type"].startswith("application/problem+json"), resp.headers


    async def test_create_without_an_idempotency_key_is_refused(self, tenant_b):
        resp = await tenant_b.post("/tasks", json=task_body())
        assert resp.status_code == 428, resp.text


class TestTenantIsolation:
    """The PDP scope reaches storage."""

    async def test_other_tenant_cannot_read_or_cancel_a_task(self, tenant_a, tenant_b):
        report = report_id("slow")
        task = await create_task(tenant_a, report)

        resp = await tenant_b.get(f"/tasks/{task['id']}")
        assert resp.status_code == 404, resp.text
        assert report not in resp.text, resp.text
        resp = await tenant_b.post(f"/tasks/{task['id']}/cancel", json={})
        assert resp.status_code == 404, resp.text

        # Leave the worker free for the other tests.
        resp = await tenant_a.post(f"/tasks/{task['id']}/cancel", json={})
        assert resp.status_code in (200, 202), resp.text
