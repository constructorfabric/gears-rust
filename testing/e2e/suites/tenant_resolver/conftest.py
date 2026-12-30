"""Loopback processes for the Tenant Resolver E2E suite.

Dedicated and Consumer share Flight Control, the resolver and the AuthZ worker.
Account Management runs independently in the example server.
"""
from __future__ import annotations

import json
import os
import re
import socket
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

import httpx
import pytest
import yaml

SUITE_DIR = Path(__file__).resolve().parent
ROOT_DIR = SUITE_DIR.parents[3]
LOG_DIR = ROOT_DIR / "testing" / "e2e" / "logs"
LOG_PREFIX = "tr-e2e-"

EDGE_PORT = 8087
DIRECTORY_PORT = 50051
DIRECTORY_ENDPOINT = f"http://127.0.0.1:{DIRECTORY_PORT}"
BASE_URL = f"http://127.0.0.1:{EDGE_PORT}"

BUILD_TIMEOUT = int(os.environ.get("TR_E2E_BUILD_TIMEOUT", "1800"))
BOOT_TIMEOUT = int(os.environ.get("TR_E2E_BOOT_TIMEOUT", "120"))
SYNC_TIMEOUT = int(os.environ.get("TR_E2E_SYNC_TIMEOUT", "60"))

FLIGHT_CONTROL = "flight-control"
RESOLVER = "resolver"
WORKER = "worker"
AM = "account-management"


@dataclass
class Role:
    binary: str
    config: Path
    port: int
    package: str | None = None
    features: str = ""


@dataclass
class Proc:
    """A launched process and its log file handle."""
    name: str
    popen: subprocess.Popen
    log_fh: object


ROLES = {
    FLIGHT_CONTROL: Role("flight-control", ROOT_DIR / "config/oop-flight-control.yaml",
                         EDGE_PORT, "cf-gears-flight-control"),
    RESOLVER: Role("tenant-resolver-oop", ROOT_DIR / "config/oop-tenant-resolver.yaml",
                   9096, "cf-gears-tenant-resolver", "oop_module"),
    WORKER: Role("tr-authz-worker", SUITE_DIR / "config/tr-authz-worker.yaml",
                 9097, "cf-gears-tr-authz-plugin", "e2e_worker"),
    AM: Role("cf-gears-example-server", SUITE_DIR / "config/account-management.yaml", 8089),
}


def _port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def _cargo_build(spec: Role) -> str:
    """Use Cargo's actual executable path, including with a custom target directory."""
    cmd = ["cargo", "build", "--bin", spec.binary, "--message-format=json-render-diagnostics"]
    if spec.package:
        cmd += ["-p", spec.package]
        if spec.features:
            cmd += ["--features", spec.features]
    else:
        # Match the launcher's AM build, including when pytest runs directly.
        manifest = yaml.safe_load((SUITE_DIR / "e2e.yaml").read_text(encoding="utf-8"))
        cmd += ["--no-default-features", "--features", ",".join(manifest["features"])]
    print(f"[tr-e2e] building {spec.binary} ({' '.join(cmd)})")
    out = subprocess.run(cmd, cwd=str(ROOT_DIR), check=True, timeout=BUILD_TIMEOUT,
                         stdout=subprocess.PIPE, text=True).stdout
    for line in out.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if (message.get("reason") == "compiler-artifact"
                and message.get("target", {}).get("name") == spec.binary
                and message.get("executable")):
            return message["executable"]
    pytest.fail(f"cargo reported no executable for {spec.binary}", pytrace=False)


def _log_path(role: str) -> Path:
    # Failures name the log, never quote it: a process log is not checked for
    # credentials, so its text stays out of test output.
    return LOG_DIR / f"{LOG_PREFIX}{role}.log"


def _launch(role: str, executable: str, *, child_home: str, fresh_log: bool) -> Proc:
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    spec = ROLES[role]
    env = {**os.environ, "HOME": child_home, "RUST_LOG": os.environ.get("RUST_LOG", "info")}
    if role == AM:
        # One process with everything it needs: it must not join the suite's directory.
        env.pop("TOOLKIT_DIRECTORY_ENDPOINT", None)
    else:
        env["TOOLKIT_DIRECTORY_ENDPOINT"] = DIRECTORY_ENDPOINT
    cmd = [executable, "--config", str(spec.config)]
    if role in (FLIGHT_CONTROL, AM):
        cmd.append("run")
    print(f"[tr-e2e] launching {role} -> {_log_path(role)}")
    log_fh = open(_log_path(role), "w" if fresh_log else "a")
    try:
        log_fh.write(f"\n===== [tr-e2e] launch {role} =====\n")
        log_fh.flush()
        popen = subprocess.Popen(
            cmd, cwd=str(ROOT_DIR), stdout=log_fh, stderr=subprocess.STDOUT, env=env
        )
    except Exception:
        log_fh.close()
        raise
    return Proc(name=role, popen=popen, log_fh=log_fh)


def status_of(url: str, **kw) -> int:
    try:
        return httpx.get(url, timeout=3, **kw).status_code
    except httpx.HTTPError:
        return 0


class Cluster:
    """Owns the launched processes; lifecycle scenarios stop and start them."""

    def __init__(self, child_home: str, *roles: str):
        ports = [ROLES[role].port for role in roles]
        if FLIGHT_CONTROL in roles:
            ports.append(DIRECTORY_PORT)
        busy = [port for port in ports if _port_in_use(port)]
        if busy:
            pytest.fail(f"ports already in use: {busy}; stop whatever holds them")
        self._executables = {role: _cargo_build(ROLES[role]) for role in roles}
        self.base_url = BASE_URL
        self._child_home = child_home
        self._procs: dict[str, Proc] = {}
        self._launched: set[str] = set()

    def start(self, role: str) -> None:
        self._procs[role] = _launch(
            role, self._executables[role], child_home=self._child_home,
            fresh_log=role not in self._launched,
        )
        self._launched.add(role)

    def stop(self, role: str) -> None:
        """Gracefully stop a process (SIGTERM), so it drains and deregisters."""
        pr = self._procs.pop(role, None)
        if pr is None:
            return
        pr.popen.terminate()
        try:
            pr.popen.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pr.popen.kill()
            pr.popen.wait(timeout=3)
        pr.log_fh.close()

    def url(self, role: str) -> str:
        """A process's own listener, bypassing the edge."""
        return f"http://127.0.0.1:{ROLES[role].port}"

    def wait(self, desc: str, fn, *, timeout: int = SYNC_TIMEOUT) -> None:
        """Poll fn() until it is true; fail naming the logs on timeout or a crash."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for pr in self._procs.values():
                if pr.popen.poll() is not None:
                    pytest.fail(
                        f"process {pr.name} exited (code {pr.popen.returncode}) while "
                        f"waiting for {desc}; see {_log_path(pr.name)}",
                        pytrace=False,
                    )
            try:
                if fn():
                    return
            except httpx.HTTPError:
                pass
            time.sleep(0.5)
        logs = ", ".join(str(_log_path(n)) for n in self._procs)
        pytest.fail(f"timed out after {timeout}s waiting for {desc}; see {logs}", pytrace=False)

    def wait_ready(self, role: str) -> None:
        self.wait(f"{role} /readyz", lambda: status_of(f"{self.url(role)}/readyz") == 200,
                  timeout=BOOT_TIMEOUT)

    def shutdown_all(self) -> None:
        for name in reversed(list(self._procs)):
            self.stop(name)


# ── scenario binding (as in suites/authn_resolver/conftest.py) ───────────────

SCENARIO_TESTS = pytest.StashKey[dict]()


def pytest_configure(config):
    config.addinivalue_line(
        "markers", "scenario(id): stable scenario ID from a scenarios/*.md document"
    )


def _check_bindings(config, associations: dict[str, list]) -> None:
    """Every documented scenario is bound to exactly one collected test function."""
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
    associations: dict[str, list] = {}
    for document in sorted((Path(__file__).parent / "scenarios").glob("*.md")):
        for scenario_id in re.findall(
            r"^### (TR-[A-Z]+-\d{3}) —", document.read_text(encoding="utf-8"), re.M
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
    terminalreporter.section("Tenant resolver scenarios")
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
    """Skip unless opted in (`make e2e-local SUITE=tenant-resolver` sets TR_E2E=1)."""
    if os.environ.get("TR_E2E") != "1":
        pytest.skip(
            "TR_E2E not set — run via: make e2e-local SUITE=tenant-resolver",
            allow_module_level=True,
        )


@pytest.fixture(scope="session")
def cluster(tmp_path_factory):
    """Shared processes for the Dedicated and Consumer scenarios."""
    c = Cluster(str(tmp_path_factory.mktemp("tr-e2e-home")), FLIGHT_CONTROL, RESOLVER, WORKER)
    try:
        c.start(FLIGHT_CONTROL)
        c.wait("edge /healthz", lambda: status_of(f"{BASE_URL}/healthz") == 200,
               timeout=BOOT_TIMEOUT)
        for role in (RESOLVER, WORKER):
            c.start(role)
        for role in (RESOLVER, WORKER):
            c.wait_ready(role)
        yield c
    finally:
        c.shutdown_all()


@pytest.fixture(scope="module")
def am_url(tmp_path_factory):
    """AM and Tenant Resolver share a listener and use a private SQLite database."""
    server = Cluster(str(tmp_path_factory.mktemp("tr-am-home")), AM)
    try:
        server.start(AM)
        server.wait_ready(AM)
        yield server.url(AM)
    finally:
        server.shutdown_all()
