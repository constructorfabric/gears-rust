"""Where the example's stack keeps its state: one Postgres server, one
database per component, and no component-local store left behind.

Needs the suite's Compose stack (the `ebxr` fixture), so it runs only when the
suite is opted in via `make e2e-event-broker-expense-reports`. The databases
come from postgres/init.sh; the broker's own database, its event log, the
cluster plugin's cache and Keycloak's store are all Postgres databases there.
"""
from __future__ import annotations

import subprocess

from .conftest import Stack


def test_every_component_has_its_own_database(ebxr):
    """The stack's postgres holds one database per component: the reports
    service, flight-control's types registry, the broker's own database, the
    broker's event log, the cluster plugin's cache and Keycloak's store, plus
    the server's own default databases."""
    stack: Stack = ebxr
    listed = subprocess.run(
        [
            *stack.compose(
                "exec", "-T", "postgres", "psql", "-U", "postgres", "-d", "postgres",
                "-tAc", "SELECT datname FROM pg_database",
            )
        ],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=30,
    )
    assert listed.returncode == 0, listed.stderr
    assert sorted(listed.stdout.split()) == sorted(
        [
            "reports",
            "types_registry",
            "event_broker",
            "event_broker_log",
            "cluster",
            "keycloak",
            # The server's own: the default database and the two templates.
            "postgres",
            "template0",
            "template1",
        ]
    )


def test_the_broker_keeps_no_sqlite_file(ebxr):
    """The broker's home directory holds no .db file: neither the gear's own
    SQLite database nor the sqlite event-log backend's file survive the switch.
    The directory itself may be gone once nothing writes under it; an absent
    directory is the same pass as an empty one."""
    stack: Stack = ebxr
    found = subprocess.run(
        [*stack.compose("exec", "-T", "event-broker", "find", "/data", "-name", "*.db")],
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=30,
    )
    assert found.returncode == 0 or "No such file or directory" in found.stderr, (
        found.stdout,
        found.stderr,
    )
    assert found.stdout.strip() == ""


def test_compose_declares_no_broker_data_volume(ebxr):
    """The run's compose.yaml (the fixture's copy of the example's) names no
    broker-data volume: neither a service mounts it nor is it declared."""
    stack: Stack = ebxr
    text = (stack.copy_dir / "compose.yaml").read_text()
    assert "broker-data" not in text


def test_a_role_cannot_open_another_components_database(ebxr):
    """Cross-database CONNECT is revoked by postgres/init.sh: only a role's
    own database accepts it, and the pair of wrong-role/database logins
    fails with a privilege error."""
    stack: Stack = ebxr
    for role, database in (("reports", "event_broker_log"), ("keycloak", "cluster")):
        attempt = subprocess.run(
            [
                *stack.compose(
                    "exec", "-T", "postgres", "psql", "-U", role,
                    "-d", database, "-c", "select 1",
                )
            ],
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
            timeout=60,
        )
        assert attempt.returncode != 0, (
            f"psql -U {role} -d {database} succeeded; PUBLIC still has CONNECT"
        )
        assert "permission denied" in attempt.stderr
