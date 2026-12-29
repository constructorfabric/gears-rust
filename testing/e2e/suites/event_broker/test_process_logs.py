"""A credential in a log of either process fails the teardown of its environment."""

from __future__ import annotations

import base64
from pathlib import Path

import pytest

from .topology import OWNER_TOKEN, UNKNOWN_TOKEN, FlightControlBrokerEnv

LEAKS = (
    "credentials in process logs: "
    "event-broker/broker-1.log: bearer token at lines [2, 3]; "
    "event-broker/broker-2.log: workload secret at lines [1, 2]; "
    "flight-control/core.log: bearer token at lines [1, 3]; "
    "flight-control/logs/cf-gears.log.20260119T102030: workload secret at lines [1]"
)


def _env_with_leaking_logs(root: Path) -> FlightControlBrokerEnv:
    env = FlightControlBrokerEnv(root, broker_config=lambda text, home, sidecars: text)
    workload = env.platform_headers["x-toolkit-internal-token"]
    encoded_token = base64.b64encode(OWNER_TOKEN.encode()).decode().rstrip("=")
    encoded_workload = base64.b64encode(workload.encode()).decode().rstrip("=")
    for home in (env.broker_home, env.core_home):
        (home / "logs").mkdir(parents=True)
    for path, lines in {
        env.broker_home / "broker-1.log": ["started", f"Bearer {OWNER_TOKEN}", encoded_token],
        env.broker_home / "broker-2.log": [workload, encoded_workload],
        env.broker_home / "logs" / "cf-gears.log": ["started"],
        env.core_home / "core.log": [UNKNOWN_TOKEN, "started", UNKNOWN_TOKEN],
        env.core_home / "logs" / "cf-gears.log.20260119T102030": [workload],
    }.items():
        path.write_text("".join(f"{line}\n" for line in lines), encoding="utf-8")
    return env


def test_a_credential_in_any_process_log_fails_the_teardown(tmp_path):
    env = _env_with_leaking_logs(tmp_path)

    with pytest.raises(ExceptionGroup, match="fixture cleanup failed") as caught:
        env.__exit__(None, None, None)

    assert [str(error) for error in caught.value.exceptions] == [LEAKS]


def test_a_logged_credential_is_noted_on_an_earlier_error(tmp_path):
    env = _env_with_leaking_logs(tmp_path)
    earlier = AssertionError("the test failed")

    env.__exit__(AssertionError, earlier, None)

    assert earlier.__notes__ == [f"fixture cleanup failed: {LEAKS}"]


def test_a_credential_is_redacted_in_its_raw_and_its_encoded_form(tmp_path):
    env = FlightControlBrokerEnv(tmp_path, broker_config=lambda text, home, sidecars: text)
    workload = env.platform_headers["x-toolkit-internal-token"]
    encoded = base64.b64encode(workload.encode()).decode().rstrip("=")

    assert env.redact(f"raw {workload}, encoded {encoded}, end") == (
        "raw [redacted], encoded [redacted], end"
    )
