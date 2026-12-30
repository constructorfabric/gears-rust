"""The processes of the out-of-process Task Engine suite.

Topology (all on 127.0.0.1)::

    test-flight-control         :8087   edge, types registry, AuthN, AuthZ
                                :50051  directory, cluster gear
    task-engine-oop             :9101   the engine
    task-engine-example-worker  :9102   the report-export worker of tenant A
    task-engine-oop             :9103   a second engine, in the test that needs one

The engine links none of the platform's gears: it finds the registry, the AuthN
resolver, the AuthZ resolver and the cluster gear in the directory. The worker
does not link the engine: it finds it there too, and signs in with client
credentials. Clients of the tests go through the edge.

Ports are fixed by the configs; a port in use fails the run. The suite runs only
with TASK_ENGINE_OOP_E2E=1, which `make e2e-local SUITE=task-engine-oop` sets.
"""
from __future__ import annotations

import os
import signal
import socket
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

import httpx
import pytest

from ..task_engine import conftest as in_process

ROOT = Path(__file__).resolve().parents[4]
TARGET_DIR = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
LOG_DIR = ROOT / "testing" / "e2e" / "logs"

EDGE_URL = "http://127.0.0.1:8087"
ENGINE_URL = "http://127.0.0.1:9101"
WORKER_URL = "http://127.0.0.1:9102"
SECOND_ENGINE_URL = "http://127.0.0.1:9103"
DIRECTORY_ENDPOINT = "http://127.0.0.1:50051"

BUILD_TIMEOUT = int(os.environ.get("TASK_ENGINE_OOP_BUILD_TIMEOUT", "1800"))
BOOT_TIMEOUT = 45
# `gateway_proxy.sync_interval_secs` of the platform config, and a margin.
EDGE_SYNC_SECS = 1.5

PLATFORM = "test-flight-control"
ENGINE = "task-engine-oop"
WORKER = "task-engine-example-worker"
SECOND_ENGINE = "task-engine-oop-2"


@dataclass(frozen=True)
class Unit:
    """One process: how it is built and where it listens."""

    package: str
    features: str
    config: str
    url: str
    ports: tuple[int, ...]
    args: tuple[str, ...] = ()


UNITS = {
    PLATFORM: Unit(
        "test-flight-control",
        "event-broker-remote-cluster",
        "config/oop-task-engine-platform.yaml",
        EDGE_URL,
        (8087, 50051),
        ("run",),
    ),
    ENGINE: Unit(
        "cf-gears-task-engine",
        "oop_cluster",
        "config/oop-task-engine.yaml",
        ENGINE_URL,
        (9101,),
    ),
    WORKER: Unit(
        "cf-gears-task-engine-example",
        "oop_module",
        "config/oop-task-engine-worker.yaml",
        WORKER_URL,
        (9102,),
    ),
}


def _port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def _build(name: str) -> None:
    unit = UNITS[name]
    cmd = ["cargo", "build", "-p", unit.package, "--bin", name, "--features", unit.features]
    print(f"[task-engine-oop] {' '.join(cmd)}")
    subprocess.run(cmd, cwd=ROOT, check=True, timeout=BUILD_TIMEOUT)


def status(url: str, **kwargs) -> int:
    """The status of a GET; 0 when nobody answers."""
    try:
        return httpx.get(url, timeout=3, **kwargs).status_code
    except httpx.HTTPError:
        return 0


class Processes:
    """Starts and stops the processes of the suite."""

    def __init__(self, home: Path):
        self._home = home
        self._running: dict[str, tuple[subprocess.Popen, object]] = {}

    @staticmethod
    def log_path(name: str) -> Path:
        return LOG_DIR / f"task-engine-oop-{name}.log"

    def start(self, name: str) -> None:
        self._spawn(name, name, UNITS[name].config)

    def start_second_engine(self) -> None:
        """Another engine on the same database, on a port of its own.

        Its parked claims look for work by themselves only once a minute, so a
        claim that ends sooner was woken by the other engine.
        """
        text = (ROOT / UNITS[ENGINE].config).read_text()
        for old, new in {
            "127.0.0.1:9101": "127.0.0.1:9103",
            "logs/oop-task-engine.log": "logs/oop-task-engine-2.log",
            "    config: {}\n    #   event_producer:": (
                "    config: { claim_poll_interval_ms: 60000 }\n    #   event_producer:"
            ),
        }.items():
            assert old in text, f"{old!r} is not in {UNITS[ENGINE].config}"
            text = text.replace(old, new)
        config = self._home / "second-engine.yaml"
        config.write_text(text)
        self._spawn(SECOND_ENGINE, ENGINE, str(config))
        self.wait(
            f"{SECOND_ENGINE} to be ready",
            lambda: status(f"{SECOND_ENGINE_URL}/readyz") == 200,
        )

    def _spawn(self, name: str, binary: str, config: str) -> None:
        LOG_DIR.mkdir(parents=True, exist_ok=True)
        log = open(self.log_path(name), "a")
        env = {
            **os.environ,
            "HOME": str(self._home),
            "RUST_LOG": os.environ.get("RUST_LOG", "info"),
            "TOOLKIT_DIRECTORY_ENDPOINT": DIRECTORY_ENDPOINT,
        }
        popen = subprocess.Popen(
            [str(TARGET_DIR / "debug" / binary), "--config", config, *UNITS[binary].args],
            cwd=ROOT,
            stdout=log,
            stderr=subprocess.STDOUT,
            env=env,
        )
        self._running[name] = (popen, log)

    def stop(self, name: str, how: signal.Signals = signal.SIGTERM) -> int:
        """Stops a process and gives its exit code."""
        popen, log = self._running.pop(name)
        popen.send_signal(how)
        try:
            code = popen.wait(timeout=45)
        except subprocess.TimeoutExpired:
            popen.kill()
            popen.wait(timeout=5)
            pytest.fail(f"{name} did not stop; see {self.log_path(name)}", pytrace=False)
        finally:
            log.close()
        return code

    def wait(self, what: str, check, timeout: float = BOOT_TIMEOUT) -> None:
        """Waits until ``check()`` holds; fails when a process ends meanwhile."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for name, (popen, _) in self._running.items():
                if popen.poll() is not None:
                    pytest.fail(
                        f"{name} ended with {popen.returncode} while waiting for {what}; "
                        f"see {self.log_path(name)}",
                        pytrace=False,
                    )
            if check():
                return
            time.sleep(0.2)
        pytest.fail(f"timed out waiting for {what}; see {LOG_DIR}/task-engine-oop-*.log",
                    pytrace=False)

    def wait_ready(self, name: str) -> None:
        self.wait(f"{name} to be ready", lambda: status(f"{UNITS[name].url}/readyz") == 200)

    def wait_routed(self) -> None:
        """The edge knows the engines that run now.

        It asks the directory once a second, so for that long it may still send
        a request to an engine that has stopped (502). It is up to date when it
        has answered well for longer than that.
        """
        headers = {"Authorization": "Bearer e2e-token-tenant-a"}
        good_since = None

        def settled() -> bool:
            nonlocal good_since
            if status(f"{EDGE_URL}{in_process.PREFIX}/queues", headers=headers) != 200:
                good_since = None
                return False
            good_since = good_since or time.monotonic()
            return time.monotonic() - good_since > EDGE_SYNC_SECS

        self.wait("the route of the engine at the edge", settled)

    def stop_all(self) -> None:
        for name in reversed(list(self._running)):
            self.stop(name)


@pytest.fixture(scope="session", autouse=True)
def processes(tmp_path_factory):
    if os.environ.get("TASK_ENGINE_OOP_E2E") != "1":
        pytest.skip(
            "TASK_ENGINE_OOP_E2E not set — run via: make e2e-local SUITE=task-engine-oop",
            allow_module_level=True,
        )
    ports = [p for unit in UNITS.values() for p in unit.ports] + [9103]
    busy = [p for p in ports if _port_in_use(p)]
    if busy:
        pytest.fail(f"ports already in use: {busy}; stop whatever holds them")
    for name in UNITS:
        _build(name)
        Processes.log_path(name).unlink(missing_ok=True)
    running = Processes(tmp_path_factory.mktemp("task-engine-oop-home"))
    # The clients of the in-process suite talk to the edge here.
    before = os.environ.get("E2E_BASE_URL")
    os.environ["E2E_BASE_URL"] = EDGE_URL
    try:
        # The worker first and the platform last would work too (every process
        # waits for what it needs); this order only starts faster.
        for name in UNITS:
            running.start(name)
            if name == PLATFORM:
                running.wait("the edge", lambda: status(f"{EDGE_URL}/healthz") == 200)
        for name in (ENGINE, WORKER):
            running.wait_ready(name)
        running.wait_routed()
        yield running
    finally:
        running.stop_all()
        if before is None:
            os.environ.pop("E2E_BASE_URL", None)
        else:
            os.environ["E2E_BASE_URL"] = before


# The clients of the in-process suite, pointed at the edge by `processes`.
tenant_a = in_process.tenant_a
tenant_b = in_process.tenant_b
