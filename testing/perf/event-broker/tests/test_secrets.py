import re
import stat
from pathlib import Path

import pytest
import yaml

from runner.profile import load_profile
from runner.render import RenderRequest, render, service_environment, write_flight_control
from runner.secrets import (
    PROCESS_SECRET_ENV,
    SECRET_FILE,
    SecretError,
    ensure_run_secret,
    read_run_secret,
    secret_environment,
    write_environment,
)

SUITE = Path(__file__).resolve().parents[1]
VALIDATION = SUITE / "profiles" / "validation.yaml"


def test_ensure_run_secret_writes_a_0600_file_of_64_hex_digits(tmp_path):
    path = ensure_run_secret(tmp_path / "run")
    assert path == tmp_path / "run" / SECRET_FILE
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert re.fullmatch(r"[0-9a-f]{64}\n", path.read_text())
    assert (tmp_path / "run").stat().st_mode & 0o077 == 0


def test_ensure_run_secret_keeps_the_secret_when_called_twice(tmp_path):
    path = ensure_run_secret(tmp_path / "run")
    first = path.read_text()
    again = ensure_run_secret(tmp_path / "run")
    assert again == path
    assert path.read_text() == first
    assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_ensure_run_secret_refuses_a_file_the_group_or_others_can_read(tmp_path):
    path = tmp_path / "run" / SECRET_FILE
    path.parent.mkdir()
    path.write_text("ab\n")
    path.chmod(0o644)
    with pytest.raises(SecretError) as refused:
        ensure_run_secret(tmp_path / "run")
    assert str(refused.value) == f"{path} is mode 0644; the run secret must be 0600"
    assert path.read_text() == "ab\n"


def test_read_run_secret_refuses_a_missing_file(tmp_path):
    with pytest.raises(SecretError) as refused:
        read_run_secret(tmp_path / "run")
    assert str(refused.value) == (
        f"{tmp_path / 'run' / 'toolkit_internal_secret'} is missing; run ensure_run_secret first"
    )


def test_read_run_secret_strips_one_trailing_newline_and_refuses_an_empty_file(tmp_path):
    path = ensure_run_secret(tmp_path / "run")
    path.write_text("ab\n\n")
    assert read_run_secret(tmp_path / "run") == "ab\n"
    path.write_text("")
    with pytest.raises(SecretError) as refused:
        read_run_secret(tmp_path / "run")
    assert str(refused.value) == f"{path} is empty; an empty platform secret is refused"


def test_read_run_secret_refuses_a_file_that_holds_only_a_newline(tmp_path):
    path = ensure_run_secret(tmp_path / "run")
    path.write_text("\n")
    with pytest.raises(SecretError) as refused:
        read_run_secret(tmp_path / "run")
    assert str(refused.value) == f"{path} is empty; an empty platform secret is refused"


def test_secret_environment_gives_the_two_flight_control_variables_one_value(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    secret = read_run_secret(run_dir)
    assert secret_environment("flight-control", run_dir) == {
        "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET": secret,
        "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET": secret,
    }


def test_secret_environment_gives_the_broker_and_policy_processes_the_oop_variable(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    secret = read_run_secret(run_dir)
    assert secret_environment("event-broker", run_dir) == {
        "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": secret,
    }
    assert secret_environment("policy", run_dir) == {
        "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": secret,
    }


def test_secret_environment_refuses_an_unknown_process_and_lists_the_known_ones(tmp_path):
    with pytest.raises(SecretError) as refused:
        secret_environment("loadgen", tmp_path / "run")
    assert str(refused.value) == (
        "unknown process 'loadgen'; known: event-broker, flight-control, policy"
    )


def test_service_environment_merges_the_group_env_under_the_platform_secret(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    secret = read_run_secret(run_dir)
    merged = service_environment({"env": {"LOG_LEVEL": "debug"}}, "flight-control", run_dir)
    assert merged == {"LOG_LEVEL": "debug", **secret_environment("flight-control", run_dir)}
    policy = load_profile(VALIDATION)["auth"]["topology"]["policy"]
    assert service_environment(policy, "policy", run_dir) == {
        "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": secret,
    }


def test_service_environment_refuses_a_group_that_sets_a_secret_variable_itself(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    name = PROCESS_SECRET_ENV["flight-control"][0]
    group = {"env": {name: "leaked"}}
    with pytest.raises(SecretError) as refused:
        service_environment(group, "flight-control", run_dir)
    assert str(refused.value) == (
        f"flight-control env sets {name}; the platform secret comes from the run secret file, "
        "never a rendered group"
    )
    assert "leaked" not in str(refused.value)


def test_service_environment_refuses_an_unknown_process(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    with pytest.raises(SecretError) as refused:
        service_environment({"env": {}}, "loadgen", run_dir)
    assert str(refused.value) == (
        "unknown process 'loadgen'; known: event-broker, flight-control, policy"
    )


def test_no_suite_artifact_carries_the_run_secret_or_a_literal_compose_password(tmp_path):
    run_dir = tmp_path / "run"
    ensure_run_secret(run_dir)
    secret = read_run_secret(run_dir)
    write_flight_control(load_profile(VALIDATION), run_dir, SUITE.parents[2])
    for path in (
        run_dir / "flight-control.yaml",
        SUITE / "config" / "flight-control.yaml",
        SUITE / "config" / "policy.yaml",
        SUITE / "keycloak" / "compose.yaml",
    ):
        assert secret not in path.read_text()
    compose = yaml.safe_load((SUITE / "keycloak" / "compose.yaml").read_text())
    environment = compose["services"]["keycloak"]["environment"]
    credentials = {
        name: value
        for name, value in environment.items()
        if "SECRET" in name or "PASSWORD" in name
    }
    assert credentials == {"KC_BOOTSTRAP_ADMIN_PASSWORD": "${KC_BOOTSTRAP_ADMIN_PASSWORD:?}"}
    for value in credentials.values():
        assert re.match(r"^\$\{[A-Za-z_][A-Za-z0-9_]*(:\?[^}]*)?\}$", value)


def test_write_environment_writes_0600_key_value_lines_and_replaces_an_existing_file(tmp_path):
    path = tmp_path / "env" / "event-broker.env"

    assert write_environment(path, {"A": "1", "B": "2"}) == path
    assert path.read_text() == "A=1\nB=2\n"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700

    path.chmod(0o644)
    write_environment(path, {"C": "3"})
    assert path.read_text() == "C=3\n"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600


def test_the_three_secret_services_read_a_run_env_file_and_no_document_holds_a_secret():
    repo = SUITE.parents[2]
    run_id = "00000000-0000-4000-8000-000000000001"
    files = render(
        RenderRequest(
            profile=load_profile(VALIDATION),
            build=None,
            run_id=run_id,
            image_tag="test",
            out_dir=repo / "target" / "eb-perf" / run_id,
            repo_root=repo,
        )
    )
    services = yaml.safe_load(files["compose.yaml"])["services"]

    assert services["eb-standalone-1"]["env_file"] == ["./env/event-broker.env"]
    assert services["flight-control"]["env_file"] == ["./env/flight-control.env"]
    assert services["policy"]["env_file"] == ["./env/policy.env"]
    for name in ("postgres", "keycloak"):
        assert "env_file" not in services[name]
    assert "APP__OOP_HTTP__INTERNAL_AUTH__SECRET=" not in "".join(files.values())
