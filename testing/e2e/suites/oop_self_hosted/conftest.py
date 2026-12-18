"""Self-managed lifecycle for the self-hosted (Profile 2) OoP E2E suite.

Each test boots its own throwaway Flight Control with the real
`config/oop-self-hosted.yaml`. That config links the control-plane gears in
process and spawns `hello` as a child (`runtime.type: oop`). Binaries, ports and
log helpers come from the sibling `oop` suite.

Run it via `make e2e-oop-self-hosted`. It is opt-in (`OOP_E2E=1`, set by that
target) for the same reason as the `oop` suite: a plain `pytest -m smoke` run
must skip it instead of building binaries under the 10s default timeout.
"""
from __future__ import annotations

import os
import signal
import subprocess
import time

import httpx
import pytest

from ..oop.conftest import (
    DIRECTORY_PORT,
    EDGE_PORT,
    FLIGHT_CONTROL,
    GEAR_PORTS,
    GEARS,
    LOG_DIR,
    ROOT,
    TARGET_DIR,
    _cargo_build,
    _port_in_use,
)

HELLO = GEARS[0]
assert HELLO.name == "hello-oop"
WORKER_PORT = GEAR_PORTS[HELLO.name]  # oop_http.listen_addr in config/oop-hello.yaml

HOST_CONFIG = "config/oop-self-hosted.yaml"
HOST_LOG = LOG_DIR / "oop-self-hosted-flight-control.log"
BASE_URL = f"http://127.0.0.1:{EDGE_PORT}"
REQUEST_TIMEOUT = 5.0
BOOT_TIMEOUT = int(os.environ.get("OOP_SELF_HOSTED_E2E_BOOT_TIMEOUT", "180"))
# Bound on teardown: the host's process group gone and its ports released, so
# the next test's port check does not race the previous host's shutdown.
RELEASE_TIMEOUT = 15.0
HOST_PORTS = (EDGE_PORT, DIRECTORY_PORT, WORKER_PORT)


def host_log_tail(n: int = 60) -> str:
    if not HOST_LOG.exists():
        return "(no log)"
    return "".join(HOST_LOG.read_text(errors="replace").splitlines(keepends=True)[-n:])


@pytest.fixture(scope="session", autouse=True)
def _require_oop_optin():
    """Skip unless opted in by `make e2e-oop-self-hosted`."""
    if os.environ.get("OOP_E2E") != "1":
        pytest.skip(
            "OOP_E2E not set — run via: make e2e-oop-self-hosted",
            allow_module_level=True,
        )


@pytest.fixture(scope="session")
def _binaries():
    """Build the host and the worker with the features the suite needs."""
    for b in (FLIGHT_CONTROL, HELLO):
        _cargo_build(b)
        if not (TARGET_DIR / b.name).exists():
            pytest.fail(f"binary not produced: {TARGET_DIR / b.name}")


@pytest.fixture
def self_hosted_host(_binaries, tmp_path_factory):
    """Boot Flight Control with the spawn config, wait until the spawned worker
    answers through the edge, yield the host `Popen`. Tears the host and any
    child it left behind down after the test."""
    for port in HOST_PORTS:
        if _port_in_use(port):
            message = f"port {port} already in use — another server is running"
            # In CI a skip would pass the step with no test run.
            if os.environ.get("CI") or os.environ.get("GITHUB_ACTIONS"):
                pytest.fail(message)
            pytest.skip(message)

    LOG_DIR.mkdir(parents=True, exist_ok=True)
    # Throwaway HOME: the SQLite files and `~/.cf-gears-*` state land there.
    env = {
        **os.environ,
        "HOME": str(tmp_path_factory.mktemp("oop-self-hosted-home")),
        # The spawn assertion needs the host runtime's INFO event even under RUST_LOG=warn.
        "RUST_LOG": f"{os.environ.get('RUST_LOG') or 'info'},toolkit::runtime::host_runtime=info",
    }
    # The host sets the directory endpoint for its child itself.
    env.pop("TOOLKIT_DIRECTORY_ENDPOINT", None)
    log_fh = open(HOST_LOG, "w")
    popen = subprocess.Popen(
        [str(TARGET_DIR / FLIGHT_CONTROL.name), "--config", HOST_CONFIG, "run"],
        cwd=str(ROOT),
        stdout=log_fh,
        stderr=subprocess.STDOUT,
        env=env,
        start_new_session=True,  # own process group, so cleanup reaches the child
    )
    try:
        deadline = time.monotonic() + BOOT_TIMEOUT
        while True:
            if popen.poll() is not None:
                pytest.fail(
                    f"host exited (code {popen.returncode}) during boot.\n"
                    f"--- host log ---\n{host_log_tail()}"
                )
            try:
                if httpx.get(f"{BASE_URL}/hello/v1/ping", timeout=3).status_code == 200:
                    break
            except httpx.HTTPError:
                pass
            if time.monotonic() > deadline:
                pytest.fail(
                    f"timed out after {BOOT_TIMEOUT}s waiting for /hello/v1/ping.\n"
                    f"--- host log ---\n{host_log_tail()}"
                )
            time.sleep(1)
        yield popen
    finally:
        if popen.poll() is None:
            popen.terminate()
            try:
                popen.wait(timeout=10)
            except subprocess.TimeoutExpired:
                popen.kill()
                popen.wait(timeout=3)
        try:
            os.killpg(popen.pid, signal.SIGKILL)  # a child the host failed to stop
        except (ProcessLookupError, PermissionError):
            pass
        log_fh.close()
        _wait_released(popen.pid)


def _wait_released(pgid: int) -> None:
    """Wait until the host's process group has exited and its ports are free."""
    deadline = time.monotonic() + RELEASE_TIMEOUT
    while time.monotonic() < deadline:
        try:
            os.killpg(pgid, 0)
            group_alive = True
        except (ProcessLookupError, PermissionError):
            group_alive = False
        if not group_alive and not any(_port_in_use(p) for p in HOST_PORTS):
            return
        time.sleep(0.2)
    busy = [p for p in HOST_PORTS if _port_in_use(p)]
    pytest.fail(
        f"host process group {pgid} or ports {busy} not released "
        f"{RELEASE_TIMEOUT:.0f}s after teardown"
    )
