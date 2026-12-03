from pathlib import Path

import perf
import pytest
import runner.stack as stack
from fakes import FakeClock, FakeCommands, FakeHttp
from runner.env import CommandResult, StackEnv
from runner.preflight import PreflightError
from test_run import NOW, RUN_ID, logs_and_down, run_argv, write_report
from test_run import (
    collected,
    loadgen_done,
    ready_http,
    run_loadgen,
    up_script,
)
from test_stack import OK, VALIDATION, compose

CAPACITY = {
    "declared_evals_per_s": 5000,
    "window_seconds": 2.0,
    "replicas": [{"port": 49160, "evals_per_s": 5000.0}],
    "floor_evals_per_s": 5000.0,
}


@pytest.fixture(autouse=True)
def worker_token(monkeypatch) -> None:
    monkeypatch.setattr(stack, "mint_worker_token", lambda run_dir: "test-worker-token")


def run_env(commands: FakeCommands, http: FakeHttp) -> StackEnv:
    return StackEnv(commands=commands, http=http, clock=FakeClock(0.0))


def preflight_argv(out: Path) -> list[str]:
    return [
        "preflight",
        str(VALIDATION),
        "--run-id",
        RUN_ID,
        "--image-tag",
        "test",
        "--out",
        str(out),
    ]


def certs(run: Path) -> list[str]:
    return [str(perf.CERTS_SCRIPT), str(run / "keycloak" / "certs")]


def test_the_preflight_command_renders_writes_the_run_generates_the_certs_and_probes(
    tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"
    events = []

    def record_preflight(run_dir, run_id, env, *, teardown=True):
        events.append(("preflight", run_dir, run_id, teardown))
        return CAPACITY

    monkeypatch.setattr(perf, "preflight", record_preflight)
    monkeypatch.setattr(
        perf, "save_logs", lambda run_dir, env: events.append(("save_logs", run_dir))
    )
    monkeypatch.setattr(
        perf, "tear_down", lambda run_dir, env: events.append(("tear_down", run_dir))
    )
    commands = FakeCommands([(certs(out), OK)])

    code = perf.main(preflight_argv(out), run_env(commands, FakeHttp([])), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, f"{out}\n", "")
    assert events == [("preflight", out, RUN_ID, False), ("save_logs", out), ("tear_down", out)]
    assert commands.calls == [certs(out)]
    assert (out / "compose.yaml").exists()
    assert (out / "keycloak" / "realm.json").exists()


def test_the_preflight_command_saves_the_logs_and_removes_the_stack_when_the_preflight_fails(
    tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"
    events = []

    def refuse_preflight(run_dir, run_id, env, *, teardown=True):
        raise PreflightError("policy capacity 12.0 evals/s is below 5000")

    monkeypatch.setattr(perf, "preflight", refuse_preflight)
    monkeypatch.setattr(
        perf, "save_logs", lambda run_dir, env: events.append(("save_logs", run_dir))
    )
    monkeypatch.setattr(
        perf, "tear_down", lambda run_dir, env: events.append(("tear_down", run_dir))
    )
    commands = FakeCommands([(certs(out), OK)])

    code = perf.main(preflight_argv(out), run_env(commands, FakeHttp([])), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "preflight failed: policy capacity 12.0 evals/s is below 5000\n",
    )
    assert events == [("save_logs", out), ("tear_down", out)]
    assert commands.calls == [certs(out)]


def test_run_generates_the_certs_before_the_boot_and_probes_the_started_stack_before_the_first_phase(
    tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"
    write_report(out, 0, RUN_ID)
    write_report(out, 1, RUN_ID)
    positions = {}

    def record_probe(run_dir, env):
        positions["calls"] = len(commands.calls)
        positions["run_dir"] = run_dir
        return CAPACITY

    commands = FakeCommands(
        up_script(out)
        + loadgen_done(out, 0, "210")
        + loadgen_done(out, 1, "200")
        + collected(out)
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))
    monkeypatch.setattr(perf, "probe", record_probe)
    clock = iter([NOW, NOW + 20 * 10**9, NOW + 100 * 10**9, NOW + 130 * 10**9])

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=clock.__next__)

    captured = capsys.readouterr()
    assert code == 0
    assert captured.err == ""
    assert positions["run_dir"] == out
    calls = commands.calls
    assert (
        calls.index(certs(out))
        < calls.index(compose(out, "up", "--detach", "--no-build"))
        < positions["calls"]
        <= calls.index(run_loadgen(out, 0, 0, 1))
    )


def test_run_saves_the_logs_and_removes_the_stack_when_the_preflight_probe_fails(
    tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"

    def refuse_probe(run_dir, env):
        raise PreflightError("policy capacity 12.0 evals/s is below 5000")

    commands = FakeCommands(up_script(out) + logs_and_down(out))
    http = FakeHttp(ready_http(out))
    monkeypatch.setattr(perf, "probe", refuse_probe)

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: preflight failed: policy capacity 12.0 evals/s is below 5000\n",
    )
    assert commands.calls[-6:] == [argv for argv, _ in logs_and_down(out)]
    assert run_loadgen(out, 0, 0, 1) not in commands.calls


def test_the_preflight_command_reports_a_failing_certs_script_and_leaves_no_stack(
    tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"
    events = []

    def record_preflight(run_dir, run_id, env, *, teardown=False):
        events.append("preflight")
        return CAPACITY

    monkeypatch.setattr(perf, "preflight", record_preflight)
    monkeypatch.setattr(perf, "save_logs", lambda run_dir, env: events.append("save_logs"))
    monkeypatch.setattr(perf, "tear_down", lambda run_dir, env: events.append("tear_down"))
    commands = FakeCommands([(certs(out), CommandResult(1, "", "openssl: boom\n"))])

    code = perf.main(preflight_argv(out), run_env(commands, FakeHttp([])), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: keycloak/certs.sh failed with exit code 1: openssl: boom\n",
    )
    assert events == []
    assert commands.calls == [certs(out)]
