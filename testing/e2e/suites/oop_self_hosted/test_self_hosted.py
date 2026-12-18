"""Self-hosted (Profile 2) coverage: Flight Control spawns a `runtime.type: oop`
gear as a child process, the child registers, the edge proxies to it, and
stopping the host stops the child.

Each test boots its own host through the `self_hosted_host` fixture. The sibling
`oop` suite covers the worker-side seams with hand-started processes.
"""
from __future__ import annotations

import re
import subprocess
import time

import httpx
import pytest

from ..oop.conftest import _port_in_use
from .conftest import BASE_URL, HOST_LOG, REQUEST_TIMEOUT, WORKER_PORT

SHUTDOWN_TIMEOUT = 20
SPAWN_LINE = re.compile(r"^.*Spawned OoP gear via backend.*\bgear=hello(?:\s|$)", re.MULTILINE)


def test_host_spawns_child_and_it_registers(self_hosted_host):
    """The host's spawn phase launched hello-oop, and it registered: its own
    listener is up and the edge serves its route from the directory."""
    log = HOST_LOG.read_text(errors="replace")
    # Both on the one spawn line, and `hello` as the whole field value.
    assert SPAWN_LINE.search(log), log[-2000:]
    assert _port_in_use(WORKER_PORT)


def test_edge_call_reaches_spawned_child(self_hosted_host):
    r = httpx.get(f"{BASE_URL}/hello/v1/ping", timeout=REQUEST_TIMEOUT)
    assert r.status_code == 200
    body = r.json()
    assert body["message"] == "pong"
    # `served_by` names the serving process: the child, not the host.
    assert "hello-oop" in str(body.get("served_by", "")), body


def test_stopping_host_stops_child(self_hosted_host):
    """SIGTERM to the host must stop the spawned child, not orphan it."""
    assert _port_in_use(WORKER_PORT)
    # One bound for host exit and child exit, under the 30s pytest timeout of
    # `make e2e-oop-self-hosted`, so a failure reports this message.
    deadline = time.monotonic() + SHUTDOWN_TIMEOUT
    self_hosted_host.terminate()
    try:
        self_hosted_host.wait(timeout=SHUTDOWN_TIMEOUT)
    except subprocess.TimeoutExpired:
        pytest.fail(f"host did not exit within {SHUTDOWN_TIMEOUT}s of SIGTERM")

    while _port_in_use(WORKER_PORT) and time.monotonic() < deadline:
        time.sleep(0.5)
    assert not _port_in_use(WORKER_PORT), (
        "worker port still listening after host shutdown: the child was orphaned"
    )
