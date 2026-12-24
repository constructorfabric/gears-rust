"""The auto demo against the running stack, and what the stack itself proves
once the demo's reports are settled: the database migrations stay applied, the
containers get their configuration only from the mount and the environment,
the run's certificates hold no CA key, and a feed outlives its own lifetime.

Needs the suite's Compose stack (the `ebxr` fixture), so it runs only when the
suite is opted in via `make e2e-event-broker-expense-reports`, and after
test_showcase.py's reports are committed (conftest.py orders the two modules).
"""
from __future__ import annotations

import json
import re
import subprocess
import sys
import threading
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest

from .conftest import API_URL, Stack, feed_records, user_token

# testing/e2e/suites/event_broker_expense_reports/test_auto_demo.py -> repo root
ROOT = Path(__file__).resolve().parents[4]
_STEPS_PATH = ROOT / "examples" / "event-broker-expense-reports" / "deploy" / "compose" / "demo" / "steps.json"
STEPS = json.loads(_STEPS_PATH.read_text())
NAMES = STEPS["names"]

# The one image compose.yaml builds and every Rust service runs.
IMAGE = "event-broker-expense-reports:dev"

# Who opens a feed and who reads the tenant's count: steps.json step 2.
_STEP_2 = next(step for step in STEPS["steps"] if step["id"] == "2")
_STEP_3 = next(step for step in STEPS["steps"] if step["id"] == "3")
_ACTIONS_2 = [action for action in _STEP_2["action"]]
_ACTIONS_3 = [action for action in _STEP_3["action"]]
_FEED_USER = next(action["open_feed"]["as"] for action in _ACTIONS_2 if "open_feed" in action)
_COUNT_USER = next(
    action["read_activity"]["as"] for action in _ACTIONS_2 if "read_activity" in action
)
_POST = next(action["post_report"] for action in _ACTIONS_3 if "post_report" in action)
_AMOUNTS = {"travel_cents": _POST["travel_cents"], "meals_cents": _POST["meals_cents"]}

# A bound on a failed auto-demo run, not a latency target: a healthy run
# finishes in about a minute, each step proving its own line within its own
# timeout.
AUTO_DEMO_TIMEOUT = 360

# The api's feed lifetime, from config/service.yaml, plus a margin for the
# close itself: bounds the wait for the close, never asserts a time.
FEED_LIFETIME_SECS = 240
FEED_LIFETIME_BOUND = 330


def _migration_line(output: str) -> str:
    """The one `DB migrations completed` line in `output`, without its prefix."""
    pattern = r'.*DB migrations completed gear="reports" applied=\d+ skipped=\d+.*'
    lines = re.findall(pattern, output)
    assert len(lines) == 1, f"expected one migration line, found {len(lines)}"
    _, message, rest = lines[0].partition("DB migrations")
    return f"{message}{rest}".rstrip()


def _completed_reports(headers) -> int:
    import httpx  # imported here so a session that never opts in needs no httpx

    response = httpx.get(f"{API_URL}/reports/v1/tenant-activity", headers=headers, timeout=30)
    response.raise_for_status()
    return response.json()["completed_reports"]


def _read_feed(
    stack: Stack, since: str, headers: dict, last_event_id: str | None, sink: list
) -> None:
    """Reads one feed to its end into `sink`: its records, or the error that
    ended it."""
    import httpx  # imported here so a session that never opts in needs no httpx

    sent = dict(headers)
    if last_event_id is not None:
        sent["Last-Event-ID"] = last_event_id
    try:
        with httpx.stream(
            "GET",
            f"{API_URL}/reports/v1/feed",
            params={"since": since},
            headers=sent,
            verify=str(stack.ca_file),
            timeout=httpx.Timeout(30.0, read=60),
        ) as stream:
            sink.extend(feed_records(stream.iter_lines()))
    except httpx.HTTPError as error:
        sink.append(error)


def _ready_records(records: list, report_id: str) -> list:
    return [
        record
        for record in records
        if record.get("event") == "report_ready" and record["data"].get("report_id") == report_id
    ]


def _wait_for_log_line(stack: Stack, message: str, *, owner: str, bound: int) -> bool:
    """Waits until the reports-api logged `message` for `owner`, since now."""
    since = (datetime.now(timezone.utc) - timedelta(seconds=5)).strftime("%Y-%m-%dT%H:%M:%SZ")
    deadline = time.monotonic() + bound
    while time.monotonic() < deadline:
        logs = subprocess.run(
            [*stack.compose("logs", "--no-color", "--since", since, "reports-api")],
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )
        assert logs.returncode == 0, logs.stderr
        for line in logs.stdout.splitlines():
            if (
                message in line
                and f"owner={owner}" in line
                and f"lifetime_secs={FEED_LIFETIME_SECS}" in line
            ):
                return True
        time.sleep(3)
    return False


@pytest.fixture(scope="module", autouse=True)
def _settled_tenant_activity(ebxr):
    """Waits until tenant A's activity count has stopped changing, read twice
    2 s apart, so the demo's count step starts from a settled value."""
    headers = {"Authorization": f"Bearer {user_token(ebxr, _COUNT_USER)}"}
    deadline = time.monotonic() + 120
    previous = _completed_reports(headers)
    while time.monotonic() < deadline:
        time.sleep(2)
        current = _completed_reports(headers)
        if current == previous:
            return
        previous = current
    pytest.fail("tenant A's activity count did not settle")


def test_the_auto_demo_proves_every_step_of_its_scenario(ebxr):
    """`demo/auto.sh --attached` exits 0, prints its PASS line for every step
    of the attached scenario, and each step's header line appears."""
    stack: Stack = ebxr
    run = subprocess.run(
        ["bash", str(stack.copy_dir / "demo" / "auto.sh"), "--attached", stack.project],
        cwd=stack.copy_dir,
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=AUTO_DEMO_TIMEOUT,
    )
    attached = [step for step in STEPS["steps"] if step.get("mode") in (None, "attached")]
    assert run.returncode == 0, (
        f"auto.sh --attached {stack.project} failed (exit {run.returncode}):\n"
        f"{run.stdout}\n{run.stderr}"
    )
    assert f"PASS {len(attached)}/{len(attached)}" in run.stdout
    missing = [
        f"[{step['id']}] {step['pattern']}"
        for step in attached
        if f"[{step['id']}] {step['pattern']}" not in run.stdout
    ]
    assert missing == []


def test_a_migrate_run_after_the_stack_is_up_applies_nothing(ebxr):
    """Running the migrate job twice over an up-to-date database applies
    nothing: both runs skip every migration."""
    stack: Stack = ebxr
    for attempt in ("first", "second"):
        run = subprocess.run(
            [*stack.compose("run", "--rm", "reports-migrate")],
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=300,
        )
        assert run.returncode == 0, f"{attempt} migrate run failed:\n{run.stdout}\n{run.stderr}"
        assert _migration_line(run.stdout + run.stderr) == (
            'DB migrations completed gear="reports" applied=0 skipped=5'
        )


def test_a_restarted_reports_api_applies_no_migration(ebxr):
    """A reports-api restart over an up-to-date database applies nothing."""
    stack: Stack = ebxr
    since = (datetime.now(timezone.utc) - timedelta(seconds=5)).strftime("%Y-%m-%dT%H:%M:%SZ")
    restart = subprocess.run(
        [*stack.compose("restart", "reports-api")],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=120,
    )
    assert restart.returncode == 0, restart.stderr
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        logs = subprocess.run(
            [*stack.compose("logs", "--no-color", "--since", since, "reports-api")],
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )
        assert logs.returncode == 0, logs.stderr
        if "DB migrations completed" in logs.stdout:
            assert _migration_line(logs.stdout) == (
                'DB migrations completed gear="reports" applied=0 skipped=5'
            )
            return
        time.sleep(2)
    pytest.fail("the restarted reports-api logged no migration line")


def test_the_image_holds_no_configuration_and_the_mounts_are_read_only(ebxr):
    """The image holds neither the configuration nor the CA; the running
    services get them from two read-only mounts."""
    stack: Stack = ebxr
    listing = subprocess.run(
        ["docker", "run", "--rm", "--entrypoint", "sh", IMAGE, "-c", "ls -A /app"],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=60,
    )
    assert listing.returncode == 0, listing.stderr
    assert sorted(listing.stdout.split()) == [
        "cf-gears-event-broker-server",
        "cluster-oop",
        "expense-pdp-oop",
        "flight-control",
        "reports-oop",
        "ui",
    ]
    mounts = subprocess.run(
        [
            *stack.compose(
                "run", "--rm", "--no-deps", "--entrypoint", "sh", "reports-migrate", "-c", "mount"
            ),
        ],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=120,
    )
    assert mounts.returncode == 0, mounts.stderr
    app_mounts = [line for line in mounts.stdout.splitlines() if " on /app/" in line]
    assert len(app_mounts) == 2
    assert any(" on /app/config " in line and "(ro," in line for line in app_mounts)
    assert any(" on /app/certs/ca.pem " in line and "(ro," in line for line in app_mounts)


def test_the_runs_certificates_hold_no_ca_key(ebxr):
    """The run's `.certs/` holds the CA certificate and Keycloak's certificate
    pair, and no CA key: certs.sh deletes it after signing."""
    stack: Stack = ebxr
    certs = sorted(path.name for path in (stack.copy_dir / ".certs").iterdir())
    assert certs == ["ca.pem", "keycloak-key.pem", "keycloak.pem"]


def test_a_feed_reopens_with_its_last_event_id_after_its_lifetime_ends(ebxr):
    """A feed that stayed open past the api's feed lifetime is ended by the api
    (its close is logged, with no error frame), and a reopen with a fresh token
    and the last event id delivers the next report exactly once."""
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    token = user_token(stack, _FEED_USER)
    headers = {"Authorization": f"Bearer {token}", "Accept": "text/event-stream"}
    with httpx.Client(verify=str(stack.ca_file), timeout=30) as client:
        page = client.get(f"{API_URL}/reports/v1/reports", params={"limit": 20}, headers=headers)
        assert page.status_code == 200
        listed = page.json()
        response = client.post(f"{API_URL}/reports/v1/reports", json=_AMOUNTS, headers=headers)
        assert response.status_code == 202
        first_report = response.json()["report_id"]

        seen: list = []
        reader = threading.Thread(
            target=_read_feed, args=(stack, listed["as_of"], headers, None, seen), daemon=True
        )
        reader.start()
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and not _ready_records(seen, first_report):
            time.sleep(0.5)
        matches = _ready_records(seen, first_report)
        assert matches != []
        last_event_id = matches[0]["id"]

        assert _wait_for_log_line(
            stack,
            "feed closed at its lifetime; the page reconnects with a fresh token",
            owner=NAMES[_FEED_USER.upper()],
            bound=FEED_LIFETIME_BOUND,
        )
        reader.join(timeout=30)
        assert not reader.is_alive()
        assert [record for record in seen if isinstance(record, Exception)] == []
        ready_first = [
            record["data"]["report_id"] for record in seen if record.get("event") == "report_ready"
        ]
        assert ready_first == [first_report]
        assert all(record.get("event") not in ("cursor_reset", "error") for record in seen)

        token = user_token(stack, _FEED_USER)  # a fresh token for the reopen
        headers = {"Authorization": f"Bearer {token}", "Accept": "text/event-stream"}
        page = client.get(f"{API_URL}/reports/v1/reports", params={"limit": 20}, headers=headers)
        assert page.status_code == 200
        listed = page.json()
        reopened: list = []
        second = threading.Thread(
            target=_read_feed,
            args=(stack, listed["as_of"], headers, last_event_id, reopened),
            daemon=True,
        )
        second.start()
        response = client.post(f"{API_URL}/reports/v1/reports", json=_AMOUNTS, headers=headers)
        assert response.status_code == 202
        second_report = response.json()["report_id"]
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and not _ready_records(reopened, second_report):
            time.sleep(0.5)
        ready_second = [
            record["data"]["report_id"]
            for record in reopened
            if record.get("event") == "report_ready"
        ]
        assert ready_second == [second_report]
        assert all(record.get("event") not in ("cursor_reset", "error") for record in reopened)


def test_the_stack_up_time_and_keycloaks_memory_are_recorded(ebxr):
    """The start-up time and Keycloak's memory are printed, never asserted."""
    stack: Stack = ebxr
    container = subprocess.run(
        [*stack.compose("ps", "-q", "keycloak")],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=60,
    )
    assert container.returncode == 0
    stats = subprocess.run(
        ["docker", "stats", "--no-stream", "--format", "{{.MemUsage}}", container.stdout.strip()],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=60,
    )
    assert stats.returncode == 0
    memory = stats.stdout.strip()
    print(f"stack up in {stack.up_seconds:.0f} s (bound 180 s); keycloak memory {memory}")
    if stack.up_seconds > 180:
        print(
            f"WARNING: the stack took {stack.up_seconds:.0f} s to become healthy (bound 180 s)",
            file=sys.stderr,
        )
