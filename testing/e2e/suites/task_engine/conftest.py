"""Pytest fixtures and helpers for Task Engine E2E tests.

The suite runs on a focused server built from ``e2e.yaml``. Tokens map to
static identities (static-authn-plugin)::

    e2e-token-tenant-a  -> the tenant of the example worker
    e2e-token-tenant-b  -> an unrelated tenant; its tasks are claimed only by
                           the tests
"""
from __future__ import annotations

import asyncio
import os
import time
import uuid

import httpx
import pytest

PREFIX = "/task-engine/v1"

TASK_TYPE = "gts.cf.core.tasks.task.v1~cf.examples.reports.export.v1~"
QUEUE = "gts.cf.core.tasks.queue.v1~cf.core.tasks.default.v1"
ENTRY_NOTE = "gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_note.v1~"

TERMINAL_STATES = {"completed", "failed", "cancelled", "dead_lettered"}
# Under the suite's pytest timeout, which also covers fixture setup.
DEADLINE_SECS = 8.0
POLL_SECS = 0.1


@pytest.fixture(scope="session", autouse=True)
def _check_task_engine_enabled():
    """Skip all tests unless the focused Task Engine server runs.

    The shared ``make e2e-local`` server does not link the engine. Run via:
    make e2e-local SUITE=task-engine (which sets E2E_TASK_ENGINE=1).
    """
    if not os.getenv("E2E_TASK_ENGINE"):
        pytest.skip(
            "Task Engine tests require E2E_TASK_ENGINE=1 — run via "
            "make e2e-local SUITE=task-engine",
            allow_module_level=True,
        )


def _base_url() -> str:
    return os.getenv("E2E_BASE_URL", "http://localhost:8086")


@pytest.fixture(scope="session", autouse=True)
def engine_ready(_check_task_engine_enabled):
    """Wait until the engine has read its types and answers a search."""
    headers = {"Authorization": "Bearer e2e-token-tenant-a"}
    deadline = time.monotonic() + DEADLINE_SECS
    last = None
    while time.monotonic() < deadline:
        try:
            last = httpx.get(f"{_base_url()}{PREFIX}/queues", headers=headers, timeout=2.0)
            if last.status_code == 200:
                return
        except httpx.TransportError as error:
            last = error
        time.sleep(POLL_SECS)
    pytest.fail(f"task-engine never became ready: {getattr(last, 'text', last)}")


def _client(token: str) -> httpx.AsyncClient:
    return httpx.AsyncClient(
        base_url=f"{_base_url()}{PREFIX}",
        headers={"Authorization": f"Bearer {token}"},
        timeout=10.0,
    )


@pytest.fixture
async def tenant_a():
    """Client of the tenant whose tasks the example worker runs."""
    async with _client(os.getenv("E2E_AUTH_TOKEN", "e2e-token-tenant-a")) as client:
        yield client


@pytest.fixture
async def tenant_b():
    """Client of a tenant whose tasks only the tests claim."""
    async with _client("e2e-token-tenant-b") as client:
        yield client


def report_id(prefix: str = "r") -> str:
    return f"{prefix}-{uuid.uuid4().hex[:12]}"


def task_body(report: str | None = None, **over) -> dict:
    """A request to create one report export."""
    body = {"type": TASK_TYPE, "input": {"report_id": report or report_id(), "rows": 10}}
    body.update(over)
    return body


def idempotency_headers() -> dict:
    """A create needs an idempotency key."""
    return {"Idempotency-Key": uuid.uuid4().hex}


async def create_task(client: httpx.AsyncClient, report: str | None = None, **over) -> dict:
    resp = await client.post(
        "/tasks", json=task_body(report, **over), headers=idempotency_headers()
    )
    assert resp.status_code == 201, resp.text
    return resp.json()


async def get_task(client: httpx.AsyncClient, task_id: str) -> dict:
    resp = await client.get(f"/tasks/{task_id}")
    assert resp.status_code == 200, resp.text
    return resp.json()


async def wait_for(client: httpx.AsyncClient, task_id: str, states: set[str]) -> dict:
    """Poll the task until it reaches one of ``states``."""
    deadline = time.monotonic() + DEADLINE_SECS
    task = await get_task(client, task_id)
    while task["state"] not in states:
        assert time.monotonic() < deadline, f"task stayed {task['state']}: {task}"
        await asyncio.sleep(POLL_SECS)
        task = await get_task(client, task_id)
    return task


async def claim(client: httpx.AsyncClient, task_id: str) -> tuple[dict, str]:
    """Claim ``task_id`` and give back any other task the claim took.

    Returns the claim of the task and the session of the worker.
    """
    deadline = time.monotonic() + DEADLINE_SECS
    while time.monotonic() < deadline:
        resp = await client.post(
            "/tasks/claim",
            json={"queues": [QUEUE], "max_tasks": 10, "wait_secs": 1, "worker_id": "e2e-worker"},
        )
        assert resp.status_code == 200, resp.text
        claimed = resp.json()
        mine = None
        for item in claimed["claims"]:
            if item["task"]["id"] == task_id:
                mine = item
                continue
            released = await client.post(
                f"/tasks/{item['task']['id']}/release",
                json={"lease_token": item["lease"]["lease_token"]},
            )
            assert released.status_code == 200, released.text
        if mine is not None:
            return mine, claimed["session_id"]
        await asyncio.sleep(POLL_SECS)
    pytest.fail(f"task {task_id} was never claimed")


async def claim_and_start(client: httpx.AsyncClient, task_id: str) -> tuple[str, str]:
    """Claim and start a task; return its lease token and the session."""
    item, session_id = await claim(client, task_id)
    token = item["lease"]["lease_token"]
    resp = await client.post(f"/tasks/{task_id}/start", json={"lease_token": token})
    assert resp.status_code == 200, resp.text
    assert resp.json()["state"] == "running", resp.text
    return token, session_id


async def event_types(client: httpx.AsyncClient, task_id: str) -> list[str]:
    """The names of the events of a task, oldest first."""
    resp = await client.get(f"/tasks/{task_id}/events")
    assert resp.status_code == 200, resp.text
    return [item["event_type"] for item in resp.json()["items"]]
