"""The committed configuration files load, and the settings that depend on each other agree.

No test here uses the shared stack.
"""

from __future__ import annotations

import difflib
import json
import re

from .programs import run_to_end
from .stack import CONFIGS, JSON_LOGS, PLATFORM_SECRET

# Every load of a file with `internal_auth` needs it.
PLATFORM_SECRET_VARIABLE = {"APP__OOP_HTTP__INTERNAL_AUTH__SECRET": PLATFORM_SECRET}


def test_the_committed_flight_control_configuration_loads(binaries, tmp_path):
    status, output = run_to_end(
        binaries / "flight-control",
        CONFIGS / "flight-control.yaml",
        "--print-config",
        home=tmp_path,
        env={},
    )
    assert status == 0, output
    assert output.startswith("Effective configuration:\n"), output


def test_the_committed_broker_configuration_passes_check(binaries, tmp_path):
    status, output = run_to_end(
        binaries / "cf-gears-event-broker-server",
        CONFIGS / "event-broker.yaml",
        "check",
        home=tmp_path,
        env=PLATFORM_SECRET_VARIABLE,
    )
    assert (status, output) == (0, "")


def test_the_committed_service_configurations_pass_check(binaries, tmp_path):
    # `check` expands no variable, so the worker's file needs no worker secret.
    for file in ["service.yaml", "service-worker.yaml"]:
        status, output = run_to_end(
            binaries / "reports-oop",
            CONFIGS / file,
            "check",
            home=tmp_path,
            env=PLATFORM_SECRET_VARIABLE,
        )
        assert (file, status, output) == (file, 0, "")


def test_migrate_without_the_database_variable_fails_naming_it(binaries, tmp_path):
    status, output = run_to_end(
        binaries / "reports-oop",
        CONFIGS / "service.yaml",
        "migrate",
        home=tmp_path,
        env={**PLATFORM_SECRET_VARIABLE, **JSON_LOGS, "APP__SERVER__HOME_DIR": str(tmp_path)},
    )
    assert status == 1, output
    # The log's JSON lines can stand before, after and between the lines of the report.
    report = [line for line in output.splitlines() if not line.startswith("{")]
    assert report == [
        "Error: DB migration failed for gear 'reports'",
        "",
        "Caused by:",
        '    0: Environment variable "REPORTS_DATABASE_URL": environment variable not found',
        "    1: environment variable not found",
    ], output


def _settings(file: str) -> list[str]:
    """The lines after the header comment, which ends at the first empty line."""
    return (CONFIGS / file).read_text(encoding="utf-8").partition("\n\n")[2].splitlines()


def test_the_api_and_worker_configurations_differ_only_in_role_and_tenants():
    compared = difflib.ndiff(_settings("service.yaml"), _settings("service-worker.yaml"))
    assert [line for line in compared if line.startswith(("- ", "+ "))] == [
        "-       role: api",
        "+       role: worker",
        "-       worker_tenants: []",
        "+       worker_tenants:",
        (
            "+         - { tenant_id: a0000000-0000-4000-8000-000000000001, "
            'client_id: reports-worker-a, client_secret: "${WORKER_A_CLIENT_SECRET}" }'
        ),
        (
            "+         - { tenant_id: b0000000-0000-4000-8000-000000000002, "
            'client_id: reports-worker-b, client_secret: "${WORKER_B_CLIENT_SECRET}" }'
        ),
    ]


def test_the_feed_lifetime_ends_at_least_30_seconds_before_the_realms_access_tokens():
    realm = json.loads((CONFIGS.parent / "keycloak/realm.json").read_text(encoding="utf-8"))
    assert realm["accessTokenLifespan"] == 300
    for file in ["service.yaml", "service-worker.yaml"]:
        text = (CONFIGS / file).read_text(encoding="utf-8")
        lifetimes = re.findall(r"^ *feed_max_lifetime_secs: (.*)$", text, re.MULTILINE)
        assert (file, lifetimes) == (file, ["240"])
        # A feed keeps the token it opened with for every later call to the broker.
        assert int(lifetimes[0]) <= realm["accessTokenLifespan"] - 30, file
