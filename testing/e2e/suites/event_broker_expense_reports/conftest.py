"""Self-managed lifecycle for the expense-reports example's Compose E2E suite.

The fixture copies the example into a per-run directory (a developer's `.env`
and `.certs/` are never read or overwritten), makes the run's TLS certificates,
writes a fresh `.env`, builds the example's image through its own compose.yaml
and starts the whole stack, Keycloak included. It yields the stack's compose
command prefix, its base URLs and the run's secret values; the teardown after
the session runs `docker compose down -v --remove-orphans`, a failed start
included.

Published ports (all on 127.0.0.1, from the example's compose.yaml):
    keycloak        :8443   (TLS; the run's local CA signs its certificate)
    flight-control  :8087
    haproxy         :8080   (the edge: / -> reports-api, /event-broker/ -> event-broker)
    reports-api             (the page and /reports/v1, served through the edge)
    event-broker    :8081

The suite is opt-in: the `ebxr` fixture skips unless `EBXR_E2E=1` is set (which
`make e2e-event-broker-expense-reports` sets), so any other session that
collects this suite skips the Compose tests instead of building the image under
pytest.ini's 10 s timeout. `test_manual_demo_text.py` uses no fixture and needs
no Docker; it always runs.

The tests in `processes/` use nothing from this file: their own conftest.py
starts the example's binaries as processes, with one PostgreSQL container for
the run, and skips unless `EBXR_BIN_DIR` is set.

Set `EBXR_E2E_FAIL_UP=1` to make the start fail (the api's command exits at
once): the teardown then runs on a failed `up`, which is how the suite's
negative control proves it leaves no container or volume behind. Set
`EBXR_E2E_RAISE_UP=1` to make the start raise (the `up` call gets a 0.01 s
bound, so `subprocess` raises `TimeoutExpired` almost at once): the teardown
then runs on a raised `up` too. Set `EBXR_E2E_SKIP=1`
to skip starting the stack.
"""
from __future__ import annotations

import json
import os
import secrets
import shutil
import socket
import string
import subprocess
import time
import uuid
from dataclasses import dataclass
from pathlib import Path

import pytest

# testing/e2e/suites/event_broker_expense_reports/conftest.py -> repo root
ROOT = Path(__file__).resolve().parents[4]
EXAMPLE = ROOT / "examples" / "event-broker-expense-reports"
STACK = EXAMPLE / "deploy" / "compose"

KEYCLOAK_PORT = 8443
FLIGHT_CONTROL_PORT = 8087
API_PORT = 8080
BROKER_PORT = 8081
API_URL = f"http://127.0.0.1:{API_PORT}"
BROKER_URL = f"http://127.0.0.1:{BROKER_PORT}"
KEYCLOAK_URL = "https://localhost:8443"
REALM = "expense-reports"

# The names run.sh writes; Keycloak fills the realm files' placeholders with
# them and the demo scripts read them from the copy's .env.
SECRET_NAMES = (
    "ALICE_PASSWORD",
    "BOB_PASSWORD",
    "CARA_PASSWORD",
    "WORKER_A_CLIENT_SECRET",
    "WORKER_B_CLIENT_SECRET",
    "KEYCLOAK_ADMIN_PASSWORD",
    "POSTGRES_PASSWORD",
    "REPORTS_DB_PASSWORD",
    "TYPES_REGISTRY_DB_PASSWORD",
    "EVENT_BROKER_DB_PASSWORD",
    "CLUSTER_DB_PASSWORD",
    "KEYCLOAK_DB_PASSWORD",
    "TOOLKIT_INTERNAL_SECRET",
)

# Copied into the run's directory. Not copied: the crates, the page's sources,
# the process tests, and a developer's `.env` and `.certs/`.
COPY_ENTRIES = (
    "compose.yaml",
    "config",
    "haproxy",
    "keycloak",
    "postgres",
    "certs.sh",
    "run.sh",
    "demo",
)

# A bound on a start that did not come up, not a latency target: every service
# healthcheck (90 checks 2 s apart) fits well inside it.
UP_WAIT_TIMEOUT = 900

# A bound on the image build that `up --build` runs first, not a latency
# target: a build whose cargo cache is cold (new toolkit sources) takes tens of
# minutes on one machine.
UP_BUILD_TIMEOUT = 3600

# Written into the run's copy: the build context is the repository this run
# checked out, not the copy's parent (the example's own `../../../..` points
# elsewhere in the copy). Named compose.override.yaml so the demo scripts,
# which run plain `docker compose -p <project>` in the copy, pick it up too.
_OVERRIDE_TEXT = """\
services:
  flight-control:
    build:
      context: {root}
      dockerfile: examples/event-broker-expense-reports/deploy/docker/event-broker-expense-reports.Dockerfile
"""

# Written into the run's copy when EBXR_E2E_FAIL_UP=1: the api's command exits
# at once, so `up --wait` fails.
_FAIL_UP_TEXT = """\
services:
  reports-api:
    command: ["/usr/bin/false"]
"""


@dataclass
class Stack:
    """The running example: its compose prefix, its base URLs, its run's secrets."""

    project: str
    copy_dir: Path
    env: dict[str, str]
    up_seconds: float
    api_url: str = API_URL
    broker_url: str = BROKER_URL
    keycloak_url: str = KEYCLOAK_URL

    def compose(self, *args: str) -> list[str]:
        """The compose command prefix of the run's project, plus `args`."""
        return [
            "docker",
            "compose",
            "-p",
            self.project,
            "-f",
            str(self.copy_dir / "compose.yaml"),
            "-f",
            str(self.copy_dir / "compose.override.yaml"),
            *args,
        ]

    @property
    def ca_file(self) -> Path:
        """The run's local CA, which signed Keycloak's certificate."""
        return self.copy_dir / ".certs" / "ca.pem"


def _port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        return s.connect_ex(("127.0.0.1", port)) == 0


def _run(
    cmd: list[str], *, cwd: Path | None = None, timeout: float
) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd, cwd=cwd, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=timeout
    )


def _copy_example(dest: Path) -> None:
    for entry in COPY_ENTRIES:
        source = STACK / entry
        target = dest / entry
        if source.is_dir():
            shutil.copytree(source, target)
        else:
            shutil.copy2(source, target)


def _write_env(dest: Path) -> dict[str, str]:
    """Writes a fresh `.env` (readable by the owner only); returns its values."""
    alphabet = string.ascii_letters + string.digits
    values = {name: "".join(secrets.choice(alphabet) for _ in range(32)) for name in SECRET_NAMES}
    path = dest / ".env"
    path.write_text("".join(f"{name}={value}\n" for name, value in values.items()))
    path.chmod(0o600)
    return values


def _tear_down(compose: list[str], project: str) -> None:
    """Removes the run's project with its volumes; retries once, then raises."""
    for attempt in (1, 2):
        down = _run([*compose, "down", "-v", "--remove-orphans", "--timeout", "1"], timeout=300)
        if down.returncode == 0:
            return
        last = down
    raise AssertionError(
        f"tearing down compose project {project} failed twice "
        f"(exit {last.returncode}):\n{last.stdout[-2000:]}\n{last.stderr[-2000:]}"
    )


@pytest.fixture(scope="session")
def ebxr(tmp_path_factory):
    """Builds and starts the example's stack; tears it down on every exit path."""
    if os.environ.get("EBXR_E2E") != "1":
        pytest.skip(
            "EBXR_E2E not set - run the expense-reports suite via:"
            " make e2e-event-broker-expense-reports"
        )
    if os.environ.get("EBXR_E2E_SKIP") == "1":
        pytest.skip("EBXR_E2E_SKIP=1")
    for port in (KEYCLOAK_PORT, FLIGHT_CONTROL_PORT, BROKER_PORT, API_PORT):
        if _port_in_use(port):
            pytest.skip(
                f"port {port} already in use - the example's published ports are fixed; "
                f"stop what holds it or set EBXR_E2E_SKIP=1"
            )

    run_dir = Path(tmp_path_factory.mktemp("ebxr"))
    copy_dir = run_dir / "ex"
    copy_dir.mkdir()
    _copy_example(copy_dir)
    _run(["bash", str(copy_dir / "certs.sh")], timeout=60)
    env = _write_env(copy_dir)
    (copy_dir / "compose.override.yaml").write_text(_OVERRIDE_TEXT.format(root=ROOT))
    project = f"ebxr-{uuid.uuid4()}"
    files = [
        "-p",
        project,
        "-f",
        str(copy_dir / "compose.yaml"),
        "-f",
        str(copy_dir / "compose.override.yaml"),
    ]
    if os.environ.get("EBXR_E2E_FAIL_UP") == "1":
        (copy_dir / "compose.fail-up.yaml").write_text(_FAIL_UP_TEXT)
        files += ["-f", str(copy_dir / "compose.fail-up.yaml")]

    try:
        started = time.monotonic()
        # EBXR_E2E_RAISE_UP=1 is the raise path's control: the `up` call gets a
        # 0.01 s bound, so `subprocess` raises `TimeoutExpired` almost at once,
        # proving the teardown below runs when `up` raises.
        up_timeout: float = UP_WAIT_TIMEOUT + UP_BUILD_TIMEOUT
        if os.environ.get("EBXR_E2E_RAISE_UP") == "1":
            up_timeout = 0.01
        up = _run(
            [
                "docker",
                "compose",
                *files,
                "up",
                "-d",
                "--build",
                "--wait",
                "--wait-timeout",
                str(UP_WAIT_TIMEOUT),
            ],
            timeout=up_timeout,
        )
        up_seconds = time.monotonic() - started
        if up.returncode != 0:
            pytest.fail(
                f"docker compose up --wait failed (exit {up.returncode}):\n"
                f"{up.stdout[-4000:]}\n{up.stderr[-4000:]}"
            )
        yield Stack(project=project, copy_dir=copy_dir, env=env, up_seconds=up_seconds)
    finally:
        _tear_down(["docker", "compose", *files], project)


def user_token(
    stack: Stack, username: str, realm: str = REALM, client_id: str = "reports-cli"
) -> str:
    """An access token for `username`, from the run's Keycloak (reports-cli)."""
    return _token(
        stack,
        realm,
        {
            "grant_type": "password",
            "client_id": client_id,
            "username": username,
            "password": stack.env[f"{username.upper()}_PASSWORD"],
        },
    )


def client_token(stack: Stack, client_id: str) -> str:
    """An access token for a confidential worker client (client credentials)."""
    return _token(
        stack,
        REALM,
        {
            "grant_type": "client_credentials",
            "client_id": client_id,
            # reports-worker-a's secret is WORKER_A_CLIENT_SECRET in .env.
            "client_secret": stack.env[
                f"{client_id.removeprefix('reports-').upper().replace('-', '_')}_CLIENT_SECRET"
            ],
        },
    )


def _token(stack: Stack, realm: str, data: dict[str, str]) -> str:
    import httpx  # imported here so a session that never opts in needs no httpx

    response = httpx.post(
        f"{stack.keycloak_url}/realms/{realm}/protocol/openid-connect/token",
        data=data,
        verify=str(stack.ca_file),
        timeout=10,
    )
    response.raise_for_status()
    return response.json()["access_token"]


def feed_records(lines):
    """Parses SSE lines into `{"id", "event", "data"}` records, in order.

    Keep-alive comment lines are skipped; `data` holds the parsed JSON body.
    """
    record: dict[str, object] = {}
    for line in lines:
        line = line.rstrip("\r\n")
        if line.startswith(":"):
            continue
        if not line:
            if record:
                record["data"] = json.loads(record["data"])
                yield record
                record = {}
            continue
        field, _, value = line.partition(":")
        record[field] = value.lstrip(" ")


# The auto-demo module posts its own reports; the showcase module's flow test
# reads the tenant's activity count around one report, so the showcase module
# must run first. pytest would otherwise order the two modules alphabetically.
_MODULE_ORDER = ("test_showcase", "test_auto_demo")


def pytest_collection_modifyitems(items):
    """Runs the showcase module before the auto-demo module.

    Only these two modules' own items move, and only within the slots
    collection gave them, so the rest of the session's order is untouched.
    """
    rank = {name: index for index, name in enumerate(_MODULE_ORDER)}

    def order(item):
        return rank.get(item.module.__name__.rsplit(".", maxsplit=1)[-1], len(rank))

    mine = [(index, item) for index, item in enumerate(items) if order(item) < len(rank)]
    ordered = sorted((item for _, item in mine), key=order)
    for (position, _), item in zip(mine, ordered):
        items[position] = item
