"""Self-managed lifecycle for the AuthN resolver remote-topology E2E suite.

Worker topology (all on 127.0.0.1):
    flight-control (edge)                    :8087  + DirectoryService :50051
                                                    (embedded resolver, accept_all,
                                                     rest.enabled false: not advertised)
    api-contracts-oop                        :9092  (PaymentApi provider; :9192 gRPC)
    authn-resolver-oop                       :9095  (the dedicated remote AuthN role)
    api-contracts-consumer-remote-authn-oop  :9096  (worker without a local resolver)

The worker's bridge gear consumes AuthNResolverApi from `authn-resolver`, found in
the directory, so every bearer reaching the worker is checked by the dedicated
resolver (static tokens, so rejections are observable). The edge accepts any bearer
and forwards it.

The gateway topology runs only Flight Control (without an embedded resolver)
and the dedicated resolver on the same ports in a separate test module.

Build, launch and wait helpers are copied from suites/oop/conftest.py, which stays
untouched. Ports are fixed by the configs; a port in use fails the run instead of
skipping it. The suite runs only with AUTHN_E2E=1, which
`make e2e-local SUITE=authn-resolver` sets through e2e.yaml.
"""
from __future__ import annotations

import os
import re
import signal
import socket
import subprocess
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

import httpx
import pytest

from .helpers import UNKNOWN_TOKEN, WHOAMI, bearer

ROOT = Path(__file__).resolve().parents[4]
TARGET_DIR = ROOT / os.environ.get("CARGO_TARGET_DIR", "target")
LOG_DIR = ROOT / "testing" / "e2e" / "logs"
LOG_PREFIX = "authn-e2e-"

EDGE_PORT = 8087
DIRECTORY_PORT = 50051
DIRECTORY_ENDPOINT = f"http://127.0.0.1:{DIRECTORY_PORT}"
BASE_URL = f"http://127.0.0.1:{EDGE_PORT}"

BUILD_TIMEOUT = int(os.environ.get("AUTHN_E2E_BUILD_TIMEOUT", "1800"))
BOOT_TIMEOUT = int(os.environ.get("AUTHN_E2E_BOOT_TIMEOUT", "120"))
SYNC_TIMEOUT = int(os.environ.get("AUTHN_E2E_SYNC_TIMEOUT", "60"))

FLIGHT_CONTROL = "flight-control"
PROVIDER = "api-contracts-oop"
RESOLVER = "authn-resolver-oop"
WORKER = "api-contracts-consumer-remote-authn-oop"


@dataclass
class Binary:
    """A binary to build: cargo bin name, package and features."""
    name: str
    package: str
    features: str


@dataclass
class Proc:
    """A launched process and its log file handle."""
    name: str
    popen: subprocess.Popen
    log_fh: object


BINARIES = [
    Binary(FLIGHT_CONTROL, "cf-gears-flight-control", ""),
    # The same features as the oop suite, so the two suites share one binary.
    Binary(PROVIDER, "cf-api-contracts", "oop_module,grpc-server"),
    Binary(RESOLVER, "cf-gears-authn-resolver", "oop_module"),
    Binary(WORKER, "cf-api-contracts-consumer", "oop_remote_authn"),
]

CONFIGS = {
    FLIGHT_CONTROL: "config/oop-flight-control.yaml",
    PROVIDER: "config/oop-api-contracts.yaml",
    RESOLVER: "config/oop-authn-resolver.yaml",
    WORKER: "config/oop-api-contracts-consumer-remote-authn.yaml",
}

# Each process's own listener (oop_http.listen_addr), kept in sync with the configs.
PORTS = {PROVIDER: 9092, RESOLVER: 9095, WORKER: 9096}
OTHER_PORTS = (EDGE_PORT, DIRECTORY_PORT, 9192)


# ── helpers (copied from suites/oop/conftest.py) ─────────────────────────────

def _port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def _cargo_build(bin_: Binary, *, remote_edge: bool) -> Path:
    cmd = ["cargo", "build", "-p", bin_.package, "--bin", bin_.name]
    target = TARGET_DIR
    env = os.environ.copy()
    if remote_edge and bin_.name == FLIGHT_CONTROL:
        # Share intermediate artifacts but keep the default flight-control executable intact.
        target = TARGET_DIR / "authn-remote-edge"
        cmd += ["--no-default-features", "--target-dir", str(target)]
        # As in the event-broker suite, preserve an explicit env override.
        # A build-dir set only in Cargo config may cause a one-time rebuild here.
        if not set("{}").intersection(str(TARGET_DIR)):
            env.setdefault("CARGO_BUILD_BUILD_DIR", str(TARGET_DIR))
    if bin_.features:
        cmd += ["--features", bin_.features]
    print(f"[authn-e2e] building {bin_.name} ({' '.join(cmd)})")
    subprocess.run(cmd, cwd=str(ROOT), env=env, check=True, timeout=BUILD_TIMEOUT)
    return target / "debug" / bin_.name


def _launch(executable: Path, *, config: str, child_home: str, log_path: Path, fresh_log: bool) -> Proc:
    bin_name = executable.name
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "HOME": child_home, "RUST_LOG": os.environ.get("RUST_LOG", "info")}
    env["TOOLKIT_DIRECTORY_ENDPOINT"] = DIRECTORY_ENDPOINT
    cmd = [str(executable), "--config", config]
    if bin_name == FLIGHT_CONTROL:
        cmd.append("run")
    print(f"[authn-e2e] launching {bin_name} -> {log_path}")
    log_fh = open(log_path, "w" if fresh_log else "a")
    try:
        log_fh.write(f"\n===== [authn-e2e] launch {bin_name} =====\n")
        log_fh.flush()
        popen = subprocess.Popen(
            cmd, cwd=str(ROOT), stdout=log_fh, stderr=subprocess.STDOUT, env=env
        )
    except Exception:
        log_fh.close()
        raise
    return Proc(name=bin_name, popen=popen, log_fh=log_fh)


def _status(url: str, **kw) -> int:
    try:
        return httpx.get(url, timeout=3, **kw).status_code
    except httpx.HTTPError:
        return 0


class Cluster:
    """Owns the launched processes; lifecycle scenarios stop and start them."""

    def __init__(self, child_home: str, binaries: dict[str, Path], *, remote_edge: bool):
        self._binaries = binaries
        self._log_prefix = LOG_PREFIX + ("gateway-" if remote_edge else "")
        self._configs = CONFIGS.copy()
        if remote_edge:
            self._configs[FLIGHT_CONTROL] = "config/oop-flight-control-remote-authn.yaml"
        self.base_url = BASE_URL
        self._child_home = child_home
        self._procs: dict[str, Proc] = {}
        self._launched: set[str] = set()

    def _log_path(self, bin_name: str) -> Path:
        return LOG_DIR / f"{self._log_prefix}{bin_name}.log"

    def start(self, bin_name: str) -> None:
        self._procs[bin_name] = _launch(
            self._binaries[bin_name], config=self._configs[bin_name], log_path=self._log_path(bin_name),
            child_home=self._child_home, fresh_log=bin_name not in self._launched
        )
        self._launched.add(bin_name)

    def stop(self, bin_name: str) -> None:
        """Gracefully stop a process (SIGTERM), so it drains and deregisters."""
        pr = self._procs.pop(bin_name, None)
        if pr is None:
            return
        pr.popen.terminate()
        try:
            pr.popen.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pr.popen.kill()
            pr.popen.wait(timeout=3)
        pr.log_fh.close()

    def url(self, bin_name: str) -> str:
        """A process's own listener, bypassing the edge."""
        return f"http://127.0.0.1:{PORTS[bin_name]}"

    def wait(self, desc: str, fn, *, timeout: int = SYNC_TIMEOUT) -> None:
        """Poll fn() until it is true; fail with log paths on timeout or a crash."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for pr in self._procs.values():
                if pr.popen.poll() is not None:
                    pytest.fail(
                        f"process {pr.name} exited (code {pr.popen.returncode}) while "
                        f"waiting for {desc}; see {self._log_path(pr.name)}",
                        pytrace=False,
                    )
            try:
                if fn():
                    return
            except httpx.HTTPError:
                pass
            time.sleep(0.5)
        logs = ", ".join(str(self._log_path(n)) for n in self._procs)
        pytest.fail(f"timed out after {timeout}s waiting for {desc}; see {logs}", pytrace=False)

    def shutdown_all(self) -> None:
        for name in reversed(list(self._procs)):
            self.stop(name)


# ── scenario binding (as in suites/types_registry/conftest.py) ───────────────

SCENARIO_TESTS = pytest.StashKey[dict]()


def pytest_configure(config):
    config.addinivalue_line(
        "markers", "scenario(id): stable scenario ID from a scenarios/*.md document"
    )


def _check_bindings(config, associations: dict[str, list]) -> None:
    """Every documented scenario is bound to exactly one collected test function.

    Parametrized cases of one function count once. This hook runs before -k/-m
    deselection, so those runs see every item; only explicit node IDs narrow
    collection, and then a scenario may have no test, never two.
    """
    explicit = any("::" in str(arg) for arg in config.args)
    for scenario_id, items in associations.items():
        functions = {(item.path, item.originalname) for item in items}
        if len(functions) > 1 or (len(functions) == 0 and not explicit):
            raise pytest.UsageError(
                f"Scenario {scenario_id} must be bound to exactly one test, "
                f"found {len(functions)}"
            )


@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(config, items):
    """Bind tests to scenario IDs; unknown, duplicate or unbound IDs fail collection."""
    associations: dict[str, list[str]] = {}
    for document in sorted((Path(__file__).parent / "scenarios").glob("*.md")):
        for scenario_id in re.findall(
            r"^### (AUTHN-[A-Z]+-\d{3}) —", document.read_text(encoding="utf-8"), re.M
        ):
            if scenario_id in associations:
                raise pytest.UsageError(f"Duplicate scenario ID {scenario_id} in {document}")
            associations[scenario_id] = []
    for item in items:
        if Path(__file__).parent not in item.path.parents:
            continue
        for marker in item.iter_markers("scenario"):
            if len(marker.args) != 1 or marker.args[0] not in associations:
                raise pytest.UsageError(f"Unknown scenario on {item.nodeid}: {marker.args}")
            associations[marker.args[0]].append(item)
            item.user_properties.append(("scenario", marker.args[0]))
    _check_bindings(config, associations)
    config.stash[SCENARIO_TESTS] = {
        scenario_id: [item.nodeid for item in items]
        for scenario_id, items in associations.items()
    }


def pytest_terminal_summary(terminalreporter):
    """Report each scenario's outcome; a scenario without a test says so."""
    associations = terminalreporter.config.stash.get(SCENARIO_TESTS, {})
    if not associations:
        return
    terminalreporter.section("AuthN resolver scenarios")
    reports = [
        report
        for group in terminalreporter.stats.values()
        for report in group
        if isinstance(report, pytest.TestReport)
    ]
    for scenario_id, nodeids in associations.items():
        if not nodeids:
            terminalreporter.write_line(f"{scenario_id}: no test collected")
        for nodeid in nodeids:
            results = [report for report in reports if report.nodeid == nodeid]
            if any(report.failed for report in results):
                outcome = "failed"
            elif any(report.skipped for report in results):
                outcome = "skipped"
            elif any(report.when == "call" and report.passed for report in results):
                outcome = "passed"
            else:
                outcome = "not run"
            terminalreporter.write_line(f"{scenario_id}: {outcome} — {nodeid}")


# ── session fixture ──────────────────────────────────────────────────────────

@pytest.fixture(scope="session", autouse=True)
def _require_optin():
    """Skip unless opted in (`make e2e-local SUITE=authn-resolver` sets AUTHN_E2E=1)."""
    if os.environ.get("AUTHN_E2E") != "1":
        pytest.skip(
            "AUTHN_E2E not set — run via: make e2e-local SUITE=authn-resolver",
            allow_module_level=True,
        )


@contextmanager
def _flight_control(tmp_path_factory, *, remote_edge: bool):
    """Build and start one topology at a time. Both use the same local ports."""
    ports = ((EDGE_PORT, DIRECTORY_PORT, PORTS[RESOLVER]) if remote_edge
             else (*OTHER_PORTS, *PORTS.values()))
    busy = [p for p in ports if _port_in_use(p)]
    if busy:
        pytest.fail(f"ports already in use: {busy}; stop whatever holds them")
    binaries = {
        b.name: _cargo_build(b, remote_edge=remote_edge)
        for b in BINARIES if not remote_edge or b.name in (FLIGHT_CONTROL, RESOLVER)
    }
    c = Cluster(str(tmp_path_factory.mktemp("authn-e2e-home")), binaries, remote_edge=remote_edge)
    try:
        c.start(FLIGHT_CONTROL)
        c.wait("edge /healthz", lambda: _status(f"{BASE_URL}/healthz") == 200, timeout=BOOT_TIMEOUT)
        yield c
    finally:
        c.shutdown_all()


@pytest.fixture(scope="module")
def remote_gateway(tmp_path_factory):
    with _flight_control(tmp_path_factory, remote_edge=True) as c:
        yield c


@pytest.fixture(scope="module")
def cluster(tmp_path_factory):
    with _flight_control(tmp_path_factory, remote_edge=False) as c:
        for name in (PROVIDER, RESOLVER, WORKER):
            c.start(name)
        for name in (PROVIDER, RESOLVER, WORKER):
            c.wait(f"{name} /readyz", lambda n=name: _status(f"{c.url(n)}/readyz") == 200,
                   timeout=BOOT_TIMEOUT)
        # A ready worker is not yet routable: until the edge syncs routes from the directory
        # it answers 404 or 502. The edge accepts any bearer, so the probe carries one the
        # worker's resolver does not know and waits for the worker's own 401.
        c.wait("the worker's route at the edge",
               lambda: _status(f"{BASE_URL}{WHOAMI}", headers=bearer(UNKNOWN_TOKEN)) == 401,
               timeout=BOOT_TIMEOUT)
        yield c
