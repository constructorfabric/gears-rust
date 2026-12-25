"""A worker client's secret that a process logs is hidden, and fails the end of the stack."""

from __future__ import annotations

import pytest

from .postgres import PostgresServer
from .stack import Stack

LEAKY_SERVICE = """\
#!/bin/sh
echo "$WORKER_1_CLIENT_SECRET"
echo "$WORKER_A_CLIENT_SECRET"
mkdir logs
echo "$WORKER_B_CLIENT_SECRET" > logs/cf-gears.log.20260119T102030
exit 1
"""


def test_a_logged_client_secret_is_redacted_and_fails_the_teardown(tmp_path):
    binaries, folder = tmp_path / "binaries", tmp_path / "stack"
    binaries.mkdir()
    folder.mkdir()
    service = binaries / "reports-oop"
    service.write_text(LEAKY_SERVICE, encoding="utf-8")
    service.chmod(0o755)
    # Never started: the service gets a database URL, so nothing connects to it.
    stack = Stack(binaries, folder, PostgresServer())
    variables = {**stack.worker_secrets([stack.tenants[0]]), **stack.committed_worker_secrets}

    with pytest.raises(RuntimeError) as raised:
        with stack.stopped_at_the_end():
            status, log = stack.run_service_to_exit(
                "leaky", "", {**variables, "REPORTS_DATABASE_URL": "postgres://unused"}
            )

    # A failed assertion prints the log, so a secret that is still in it is replaced by its name.
    for variable, secret in variables.items():
        log = log.replace(secret, variable)
    assert (status, log) == (1, "[REDACTED]\n[REDACTED]\n")
    assert str(raised.value) == (
        "AssertionError: leaky/output.log holds the reports-worker-1 secret at lines [1]; "
        "leaky/output.log holds the reports-worker-a secret at lines [2]; "
        "leaky/logs/cf-gears.log.20260119T102030 holds the reports-worker-b secret at lines [1]"
    )
