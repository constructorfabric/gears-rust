"""Self-managed lifecycle for the out-of-process (loopback) E2E suite.

Boots flight-control (edge + DirectoryService) and four OoP gear processes
on loopback, waits for the edge to sync their routes from the DirectoryService,
and yields the edge base URL. Everything is torn down on session teardown.

Topology (all on 127.0.0.1):
    flight-control (edge)        :8087   + DirectoryService :50051
    hello-oop                    :9091   (anonymous REST)
    api-contracts-oop            :9092   (PaymentApi provider, REST)
                                 :9192   (the same provider, gRPC via its grpc-hub)
    api-contracts-consumer-oop   :9093   (calls PaymentApi over REST)
    api-contracts-grpc-consumer-oop :9094 (calls PaymentApi over gRPC)

Both consumers find the provider through the DirectoryService: the REST one by
the provider's REST endpoint, the gRPC one by the published gRPC service name.

This is a Profile 2 (Host + Workers) topology on loopback: flight-control runs
the DirectoryService + built-in edge, and the workers are separate OoP
processes discovered through the directory. It exercises the same OoP software
path (bootstrap, directory-resolved REST and gRPC clients, edge reverse-proxy) that a
Profile 3 (Kubernetes) deployment shares — only with processes on 127.0.0.1
instead of pods behind an external gateway. Heavy work (cargo build, process
boot, route sync) happens in the session fixture; run pytest with
`-o timeout_func_only=true` so the per-test timeout does not count fixture setup
(the `make e2e-oop` target does this).

TLS variant (`make e2e-oop-tls`, `OOP_E2E_TLS=1`): the same topology with every
inter-process hop on native mTLS (ADR-0013): `tls.between_processes: native`,
`client_auth: required` on every inter-process listener, `tls.secure_profile` on,
and the config/oop-*-tls.yaml configs. A test PKI is generated at test time into
target/oop-tls-pki (tls_pki.py). Endpoints name `localhost`, never 127.0.0.1, so
the loopback exemption of `native` cannot hide a plaintext hop. Flight Control's
edge stays plaintext (it serves external clients); the routes workers call are on
its internal listener (localhost:8443, mTLS). Worker listeners serve TLS; their
plaintext probe listeners (9291-9294) serve only /healthz, /readyz and /health.
Every test of the suite runs in both variants, except test_tls.py, which is
collected only in this one.

The suite is opt-in: it only runs when `OOP_E2E=1` is set (which `make e2e-oop`
and `make e2e-oop-tls` do). Any other session that collects it — e.g.
`make e2e-docker-smoke`, which runs `pytest -m smoke` across the whole tree under
the 10s `pytest.ini` timeout — skips it gracefully instead of tripping that
timeout inside the fixture build.
"""
from __future__ import annotations

import os
import signal
import socket
import ssl
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

import httpx
import pytest

# testing/e2e/suites/oop/conftest.py -> repo root
ROOT = Path(__file__).resolve().parents[4]
TARGET_DIR = ROOT / "target" / "debug"
# The TLS variant (`make e2e-oop-tls`); see the module docs.
TLS = os.environ.get("OOP_E2E_TLS") == "1"
CHILD_RUST_LOG = os.environ.get("RUST_LOG", "info")
# TLS tests assert INFO events from startup, discovery and publish-gts.
# Preserve debug, trace and custom filters supplied for troubleshooting.
if TLS and CHILD_RUST_LOG.strip().lower() in {"", "off", "error", "warn"}:
    CHILD_RUST_LOG = "info"
# The test PKI of the TLS variant: the bundle paths of config/oop-*-tls.yaml.
PKI_DIR = ROOT / "target" / "oop-tls-pki"

# Reuse the git-ignored shared E2E logs dir; prefix files so they are distinct.
LOG_DIR = ROOT / "testing" / "e2e" / "logs"
LOG_PREFIX = "oop-tls-" if TLS else "oop-"

EDGE_PORT = 8087
DIRECTORY_PORT = 50051
DIRECTORY_ENDPOINT = (
    f"https://localhost:{DIRECTORY_PORT}" if TLS else f"http://127.0.0.1:{DIRECTORY_PORT}"
)
# Flight Control's internal listener (TLS variant only).
INTERNAL_PORT = 8443
INTERNAL_URL = f"https://localhost:{INTERNAL_PORT}"
# The provider's grpc-hub listener (gears.grpc-hub.config.listen_addr), and the
# port a lifecycle test moves it to.
PROVIDER_GRPC_PORT = 9192
PROVIDER_GRPC_PORT_MOVED = 9193
BASE_URL = f"http://127.0.0.1:{EDGE_PORT}"
# The edge and the consumers accept any bearer (static-authn accept_all), but the
# provider re-authenticates the forwarded one against static tokens
# (config/oop-api-contracts.yaml), so every token used here is listed there.
TOKEN = "oop-e2e-token"
# Two more principals in two other tenants, for tenant-scoping checks.
TOKEN_TENANT_A = "oop-e2e-token-tenant-a"
TOKEN_TENANT_B = "oop-e2e-token-tenant-b"

# Per-request timeout for the test HTTP calls (distinct from the lifecycle
# build/boot/route-sync timeouts below). Imported by the test modules.
REQUEST_TIMEOUT = 5.0

BUILD_TIMEOUT = int(os.environ.get("OOP_E2E_BUILD_TIMEOUT", "1800"))
FLIGHT_CONTROL_HEALTH_TIMEOUT = int(os.environ.get("OOP_E2E_FLIGHT_CONTROL_TIMEOUT", "120"))
ROUTE_SYNC_TIMEOUT = int(os.environ.get("OOP_E2E_ROUTE_TIMEOUT", "60"))


@dataclass
class Binary:
    """A binary to build and (optionally) launch."""
    name: str            # cargo bin name == target/debug/<name>
    package: str         # cargo package (-p)
    features: str        # comma-separated cargo features ("" = none)


@dataclass
class Proc:
    """A launched process + its log file handle."""
    name: str
    popen: subprocess.Popen
    log_fh: object


# flight-control binary + the four OoP gear binaries.
FLIGHT_CONTROL = Binary(name="flight-control", package="cf-gears-flight-control", features="")
GEARS = [
    Binary(name="hello-oop", package="hello", features="oop_module"),
    # `grpc-server` adds the gear that serves PaymentApi over gRPC, and grpc-hub.
    Binary(
        name="api-contracts-oop",
        package="cf-api-contracts",
        features="oop_module,grpc-server",
    ),
    Binary(
        name="api-contracts-consumer-oop",
        package="cf-api-contracts-consumer",
        features="oop_module",
    ),
    Binary(
        name="api-contracts-grpc-consumer-oop",
        package="cf-api-contracts-grpc-consumer",
        features="oop_module",
    ),
]


def _config(name: str) -> str:
    """The config of `name` (`config/oop-<name>.yaml`), or its TLS variant."""
    return f"config/oop-{name}-tls.yaml" if TLS else f"config/oop-{name}.yaml"


# Launch specs: (binary name, config path, is_flight_control).
FLIGHT_CONTROL_CONFIG = _config("flight-control")
GEAR_LAUNCH = [
    ("hello-oop", _config("hello")),
    ("api-contracts-oop", _config("api-contracts")),
    ("api-contracts-consumer-oop", _config("api-contracts-consumer")),
    ("api-contracts-grpc-consumer-oop", _config("api-contracts-grpc-consumer")),
]

# Each gear's own HTTP listener (oop_http.listen_addr in its config). Reaching a
# gear here bypasses the edge — needed only to probe framework endpoints the edge
# does not surface, such as the per-gear `/readyz` (ADR-0005). Kept in sync with
# the config files.
GEAR_PORTS = {
    "hello-oop": 9091,
    "api-contracts-oop": 9092,
    "api-contracts-consumer-oop": 9093,
    "api-contracts-grpc-consumer-oop": 9094,
}
# The plaintext probe listeners of the TLS variant (oop_http.probe_bind_addr).
GEAR_PROBE_PORTS = {
    "hello-oop": 9291,
    "api-contracts-oop": 9292,
    "api-contracts-consumer-oop": 9293,
    "api-contracts-grpc-consumer-oop": 9294,
}

# test_tls.py checks the encryption itself: nothing to test without it.
collect_ignore = [] if TLS else ["test_tls.py"]


def tls_context(identity: str | None = "installation") -> ssl.SSLContext:
    """A client TLS context of the TLS variant: trusts the installation CA and
    presents the process leaf (`installation`), the foreign CA's leaf
    (`foreign`), or no certificate (`None`)."""
    context = ssl.create_default_context(cafile=str(PKI_DIR / "ca.crt"))
    if identity == "installation":
        context.load_cert_chain(PKI_DIR / "tls.crt", PKI_DIR / "tls.key")
    elif identity == "foreign":
        context.load_cert_chain(PKI_DIR / "foreign.crt", PKI_DIR / "foreign.key")
    return context


def directory_grpc_services() -> dict[str, str]:
    """The gRPC services in the directory, by name, with their endpoints. TLS
    variant only: read over Flight Control's internal listener with mTLS."""
    r = httpx.get(
        f"{INTERNAL_URL}/service-discovery/v1/gears",
        headers={"Authorization": f"Bearer {TOKEN}"},
        verify=tls_context(),
        timeout=REQUEST_TIMEOUT,
    )
    assert r.status_code == 200, r.text
    return {
        name: endpoint
        for gear in r.json()
        for instance in gear["instances"]
        for name, endpoint in instance["grpc_services"].items()
    }


# ── helpers ────────────────────────────────────────────────────────────────

def _port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def _cargo_build(bin_: Binary) -> None:
    cmd = ["cargo", "build", "-p", bin_.package, "--bin", bin_.name]
    if bin_.features:
        cmd += ["--features", bin_.features]
    print(f"[oop-e2e] building {bin_.name} ({' '.join(cmd)})")
    subprocess.run(cmd, cwd=str(ROOT), check=True, timeout=BUILD_TIMEOUT)


def _ensure_built() -> None:
    """Build every binary with the features the suite needs.

    Always through cargo, even when the binary exists: a binary left by a build
    with other features (the provider without `grpc-server`) would start and
    fail the suite in a confusing way. On an up-to-date build cargo does nothing.
    """
    for b in [FLIGHT_CONTROL, *GEARS]:
        _cargo_build(b)
        path = TARGET_DIR / b.name
        if not path.exists():
            pytest.fail(f"binary not produced: {path}")


def _launch(
    bin_name: str, config: str, *, is_flight_control: bool, child_home: str, fresh_log: bool
) -> Proc:
    LOG_DIR.mkdir(parents=True, exist_ok=True)
    log_path = LOG_DIR / f"{LOG_PREFIX}{bin_name}.log"
    # A restarted gear appends, so a failure shows every incarnation.
    # Isolate on-disk state (SQLite DBs live under `~/.cf-gears-*`) into a
    # throwaway HOME so runs are repeatable and the real home stays clean.
    env = {**os.environ, "HOME": child_home, "RUST_LOG": CHILD_RUST_LOG}
    env["TOOLKIT_DIRECTORY_ENDPOINT"] = DIRECTORY_ENDPOINT
    cmd = [str(TARGET_DIR / bin_name), "--config", config]
    if is_flight_control:
        cmd.append("run")  # flight-control uses a `run` subcommand
    print(f"[oop-e2e] launching {bin_name} -> {log_path}")
    log_fh = open(log_path, "w" if fresh_log else "a")
    try:
        log_fh.write(f"\n===== [oop-e2e] launch {bin_name} --config {config} =====\n")
        log_fh.flush()
        popen = subprocess.Popen(
            cmd, cwd=str(ROOT), stdout=log_fh, stderr=subprocess.STDOUT, env=env
        )
    except Exception:
        log_fh.close()
        raise
    return Proc(name=bin_name, popen=popen, log_fh=log_fh)


def _tail(bin_name: str, n: int = 60) -> str:
    p = LOG_DIR / f"{LOG_PREFIX}{bin_name}.log"
    if not p.exists():
        return "(no log)"
    return "".join(p.read_text(errors="replace").splitlines(keepends=True)[-n:])


def _poll(desc: str, fn, *, timeout: int, procs: list[Proc]) -> None:
    """Poll fn() until it returns True; fail with log tails on timeout/crash."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        for pr in procs:
            if pr.popen.poll() is not None:
                pytest.fail(
                    f"process {pr.name} exited (code {pr.popen.returncode}) "
                    f"while waiting for {desc}.\n--- {pr.name} log ---\n{_tail(pr.name)}"
                )
        try:
            if fn():
                return
        except httpx.HTTPError:
            pass
        time.sleep(1)
    tails = "\n".join(f"--- {pr.name} log ---\n{_tail(pr.name)}" for pr in procs)
    pytest.fail(f"timed out after {timeout}s waiting for {desc}.\n{tails}")


def _status(method: str, path: str, **kw) -> int:
    try:
        r = httpx.request(method, f"{BASE_URL}{path}", timeout=3, **kw)
        return r.status_code
    except httpx.HTTPError:
        return 0


# ── cluster controller ───────────────────────────────────────────────────────

class Cluster:
    """Owns the launched processes and exposes per-gear start/stop.

    `oop_cluster` yields only `base_url` (back-compat for the steady-state
    tests); lifecycle tests take the `cluster` fixture to stop/start an
    individual gear and re-check the edge.
    """

    def __init__(self, child_home: str):
        self.base_url = BASE_URL
        self._child_home = child_home
        self._procs: dict[str, Proc] = {}
        # bin_name -> (config, is_flight_control), so a stopped gear can restart.
        self._specs: dict[str, tuple[str, bool]] = {}
        self._launched: set[str] = set()

    @property
    def procs(self) -> list[Proc]:
        """Currently-tracked (expected-alive) processes, for crash detection."""
        return list(self._procs.values())

    def launch(self, bin_name: str, config: str, *, is_flight_control: bool = False) -> Proc:
        self._specs[bin_name] = (config, is_flight_control)
        pr = _launch(
            bin_name,
            config,
            is_flight_control=is_flight_control,
            child_home=self._child_home,
            fresh_log=bin_name not in self._launched,
        )
        self._launched.add(bin_name)
        self._procs[bin_name] = pr
        return pr

    def is_running(self, bin_name: str) -> bool:
        pr = self._procs.get(bin_name)
        return pr is not None and pr.popen.poll() is None

    def stop_gear(self, bin_name: str) -> None:
        """Gracefully stop a gear (SIGTERM) so it drains + deregisters."""
        pr = self._procs.pop(bin_name, None)
        if pr is None:
            return
        pr.popen.send_signal(signal.SIGCONT)  # in case a test left it paused
        pr.popen.terminate()
        try:
            pr.popen.wait(timeout=10)  # time to drain + deregister from the directory
        except subprocess.TimeoutExpired:
            pr.popen.kill()
            try:
                pr.popen.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass
        try:
            pr.log_fh.close()
        except Exception:
            pass

    def start_gear(self, bin_name: str, config: str | None = None) -> Proc:
        """Relaunch a stopped gear, with its usual config or with `config`.

        A `config` given here is used for this launch only: the next plain
        `start_gear` goes back to the usual one.
        """
        usual, is_flight_control = self._specs[bin_name]
        pr = self.launch(bin_name, config or usual, is_flight_control=is_flight_control)
        self._specs[bin_name] = (usual, is_flight_control)
        return pr

    def variant_config(self, bin_name: str, name: str, edit) -> str:
        """Write a copy of the gear's usual config changed by `edit(text) -> text`.

        Returns its path. The copy lives in the session's throwaway home.
        """
        usual, _ = self._specs[bin_name]
        text = (ROOT / usual).read_text()
        changed = edit(text)
        assert changed != text, f"variant {name!r} of {usual} changed nothing"
        path = Path(self._child_home) / f"{bin_name}-{name}.yaml"
        path.write_text(changed)
        return str(path)

    def pause_gear(self, bin_name: str) -> None:
        """SIGSTOP: the process keeps its sockets but answers nothing."""
        self._procs[bin_name].popen.send_signal(signal.SIGSTOP)

    def resume_gear(self, bin_name: str) -> None:
        self._procs[bin_name].popen.send_signal(signal.SIGCONT)

    def status(self, method: str, path: str, **kw) -> int:
        return _status(method, path, **kw)

    def gear_url(self, bin_name: str) -> str:
        """Base URL of a gear's own listener (bypasses the edge); `https` in the
        TLS variant, which needs a client certificate (`tls_context`)."""
        if TLS:
            return f"https://localhost:{GEAR_PORTS[bin_name]}"
        return f"http://127.0.0.1:{GEAR_PORTS[bin_name]}"

    def probe_url(self, bin_name: str) -> str:
        """Base URL that answers a gear's `/readyz` to a client without a
        certificate: its plaintext probe listener in the TLS variant, else its
        own listener."""
        if TLS:
            return f"http://127.0.0.1:{GEAR_PROBE_PORTS[bin_name]}"
        return self.gear_url(bin_name)

    def log_text(self, bin_name: str) -> str:
        """Everything a process has logged so far."""
        path = LOG_DIR / f"{LOG_PREFIX}{bin_name}.log"
        return path.read_text(errors="replace") if path.exists() else ""

    def run_once(self, bin_name: str, *args: str, timeout: int = 30) -> subprocess.CompletedProcess:
        """Run a gear binary to completion (a one-shot subcommand such as
        `publish-gts`) with its usual config and the suite's environment."""
        config, _ = self._specs[bin_name]
        env = {
            **os.environ,
            "HOME": self._child_home,
            "RUST_LOG": CHILD_RUST_LOG,
            "TOOLKIT_DIRECTORY_ENDPOINT": DIRECTORY_ENDPOINT,
        }
        return subprocess.run(
            [str(TARGET_DIR / bin_name), "--config", config, *args],
            cwd=str(ROOT),
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )

    def wait(self, desc: str, fn, *, timeout: int = ROUTE_SYNC_TIMEOUT) -> None:
        _poll(desc, fn, timeout=timeout, procs=self.procs)

    def shutdown_all(self) -> None:
        procs = list(self._procs.values())
        for pr in reversed(procs):
            # A paused process cannot act on SIGTERM.
            pr.popen.send_signal(signal.SIGCONT)
            pr.popen.terminate()
        for pr in reversed(procs):
            try:
                pr.popen.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pr.popen.kill()
                try:
                    pr.popen.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    pass
            try:
                pr.log_fh.close()
            except Exception:
                pass
        self._procs.clear()


# ── session fixtures ──────────────────────────────────────────────────────────

@pytest.fixture(scope="session", autouse=True)
def _require_oop_optin():
    """Skip the whole suite unless it is opted in via `make e2e-oop`.

    This suite is self-managed: its `oop_cluster` fixture runs a `cargo build`
    and orchestrates several processes, work that only `make e2e-oop` sets up
    (it pre-builds the binaries and runs pytest with `-o timeout_func_only=true`
    so the per-test timeout does not count the heavy fixture setup). Any other
    session that collects this suite — notably `make e2e-docker-smoke`, which
    runs `pytest -m smoke` across the whole tree under `pytest.ini`'s 10s
    timeout — would trip that timeout during the fixture build. Gate collection
    on the opt-in env var `make e2e-oop` sets so those runs skip gracefully
    (mirrors mini-chat/usage-collector gating on `E2E_BINARY`).
    """
    if os.environ.get("OOP_E2E") != "1":
        pytest.skip(
            "OOP_E2E not set — run the OoP loopback suite via: make e2e-oop",
            allow_module_level=True,
        )


@pytest.fixture(scope="session")
def cluster(tmp_path_factory):
    """Build, boot, and tear down the loopback OoP cluster; yield its controller."""
    if os.environ.get("OOP_E2E_SKIP") == "1":
        pytest.skip("OOP_E2E_SKIP=1")
    tls_ports = (INTERNAL_PORT, *GEAR_PROBE_PORTS.values()) if TLS else ()
    for port in (
        EDGE_PORT,
        DIRECTORY_PORT,
        PROVIDER_GRPC_PORT,
        PROVIDER_GRPC_PORT_MOVED,
        *GEAR_PORTS.values(),
        *tls_ports,
    ):
        if _port_in_use(port):
            message = (
                f"port {port} already in use — another server is running; "
                f"stop it or set OOP_E2E_SKIP=1"
            )
            # In CI, and in the TLS variant, which CI runs right after the
            # loopback suite on the same ports, a busy port fails the run: a
            # skip would pass the step with no test run.
            if TLS or os.environ.get("CI") or os.environ.get("GITHUB_ACTIONS"):
                pytest.fail(message)
            pytest.skip(message)

    _ensure_built()
    if TLS:
        from .tls_pki import generate

        generate(PKI_DIR)
    c = Cluster(str(tmp_path_factory.mktemp("oop-home")))
    try:
        # 1) flight-control (edge + DirectoryService)
        c.launch("flight-control", FLIGHT_CONTROL_CONFIG, is_flight_control=True)
        c.wait(
            "edge /healthz",
            lambda: _status("GET", "/healthz") == 200,
            timeout=FLIGHT_CONTROL_HEALTH_TIMEOUT,
        )

        # 2) OoP gears (register with the DirectoryService)
        for bin_name, cfg in GEAR_LAUNCH:
            c.launch(bin_name, cfg)

        # 3) wait for the edge to sync each gear's routes from the directory,
        #    and for each consumer to reach the provider: 200, not just routed.
        c.wait("hello route synced at edge", lambda: _status("GET", "/hello/v1/ping") == 200)
        for consumer in ("api-contracts-consumer", "api-contracts-grpc-consumer"):
            c.wait(
                f"{consumer} charges through the edge",
                lambda consumer=consumer: _status(
                    "POST",
                    f"/{consumer}/v1/charge",
                    headers={"Authorization": f"Bearer {TOKEN}"},
                    json={"amount_cents": 1, "currency": "USD", "description": "warmup"},
                ) == 200,
            )

        yield c
    finally:
        c.shutdown_all()


@pytest.fixture(scope="session")
def oop_cluster(cluster):
    """Edge base URL — the steady-state tests only need this."""
    return cluster.base_url


@pytest.fixture(scope="session")
def auth():
    """Bearer header of the suite's default principal."""
    return {"Authorization": f"Bearer {TOKEN}"}


@pytest.fixture(scope="session")
def auth_tenant_a():
    return {"Authorization": f"Bearer {TOKEN_TENANT_A}"}


@pytest.fixture(scope="session")
def auth_tenant_b():
    return {"Authorization": f"Bearer {TOKEN_TENANT_B}"}
