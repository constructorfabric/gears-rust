import json
from pathlib import Path

import perf
import pytest
import runner.stack as stack
from fakes import FakeClock, FakeCommands, FakeHttp
from runner.env import CommandResult, StackEnv
from runner.preflight import PreflightError
from test_run import NOW, RUN_ID, LoadgenCommands, logs_and_down, run_argv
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
    "connections": 4,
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
    positions = {}

    def record_probe(run_dir, env):
        positions["calls"] = len(commands.calls)
        positions["run_dir"] = run_dir
        return CAPACITY

    commands = LoadgenCommands(
        up_script(out)
        + loadgen_done(out, 0, "210")
        + loadgen_done(out, 1, "200")
        + collected(out)
        + logs_and_down(out),
        out,
        {0: RUN_ID, 1: RUN_ID},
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


AUTH_EVIDENCE = {
    "policy": {
        "worker": {"allow": True, "deny": False},
        "user": {"allow": True, "deny": False},
    },
    "broker": {"unauthorized": 401},
}


@pytest.mark.parametrize("command", ["run", "preflight"])
def test_a_failed_preflight_leaves_no_evidence_of_an_earlier_run_in_the_same_out(
    command, tmp_path, capsys, monkeypatch
):
    out = tmp_path / "run"

    def passing_probe(run_dir, env):
        (run_dir / "auth.resolved.json").write_text(json.dumps(AUTH_EVIDENCE))
        (run_dir / "policy.resolved.capacity").write_text(json.dumps(CAPACITY))
        return CAPACITY

    def refuse(run_dir, *args, **kwargs):
        raise PreflightError("policy capacity 12.0 evals/s is below 5000")

    monkeypatch.setattr(perf, "probe", passing_probe)
    first = LoadgenCommands(
        up_script(out)
        + loadgen_done(out, 0, "230")
        + loadgen_done(out, 1, "230")
        + collected(out)
        + logs_and_down(out),
        out,
        {0: RUN_ID, 1: RUN_ID},
    )
    argv = run_argv(out)
    env = run_env(first, FakeHttp(ready_http(out)))
    assert perf.main(argv, env, wall_ns=lambda: NOW) == 0
    evidence = [
        out / "auth.resolved.json",
        out / "policy.resolved.capacity",
        out / "verdict.json",
        out / "summary.md",
        out / "phases" / "phase-0" / "loadgens.json",
        out / "phases" / "phase-1" / "loadgens.json",
        out / "phases" / "phase-0" / "loadgen-0.report.json",
        out / "phases" / "phase-1" / "loadgen-0.report.json",
    ]
    assert [path.exists() for path in evidence] == [True] * 8
    (out / "notes.txt").write_text("mine\n")
    (out / "phases" / "phase-0" / "notes.txt").write_text("mine too\n")
    capsys.readouterr()

    monkeypatch.setattr(perf, "probe", refuse)
    monkeypatch.setattr(perf, "preflight", refuse)
    if command == "run":
        second = FakeCommands(up_script(out) + logs_and_down(out))
        code = perf.main(
            argv, run_env(second, FakeHttp(ready_http(out))), wall_ns=lambda: NOW
        )
    else:
        second = FakeCommands([(certs(out), OK)] + logs_and_down(out))
        code = perf.main(preflight_argv(out), run_env(second, FakeHttp([])), wall_ns=lambda: NOW)

    assert code == 1
    assert "policy capacity 12.0 evals/s is below 5000" in capsys.readouterr().err
    assert [path.exists() for path in evidence] == [False] * 8
    assert (out / "notes.txt").read_text() == "mine\n"
    assert (out / "phases" / "phase-0" / "notes.txt").read_text() == "mine too\n"
    assert (out / "phases" / "phase-0" / "loadgen-0.log").read_text() == "phase-0 out\n"
    second.assert_done()

    code = perf.main(["verify", str(out)], run_env(FakeCommands([]), FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        2,
        "",
        f"verify refused: no phases/phase-0/loadgens.json in {out}\n",
    )


def test_a_directory_named_like_old_evidence_is_kept(tmp_path, monkeypatch):
    out = tmp_path / "run"
    (out / "summary.md").mkdir(parents=True)
    (out / "summary.md" / "notes.txt").write_text("mine\n")
    monkeypatch.setattr(perf, "preflight", lambda run_dir, run_id, env, *, teardown: CAPACITY)
    commands = FakeCommands([(certs(out), OK)] + logs_and_down(out))

    code = perf.main(preflight_argv(out), run_env(commands, FakeHttp([])))

    assert code == 0
    assert (out / "summary.md" / "notes.txt").read_text() == "mine\n"
    commands.assert_done()


@pytest.mark.parametrize("link", ["phases", "phases/phase-0"])
def test_old_evidence_behind_a_symlinked_directory_is_kept(link, tmp_path, monkeypatch):
    out = tmp_path / "run"
    elsewhere = tmp_path / "elsewhere"
    phase_dir = elsewhere / "phase-0" if link == "phases" else elsewhere
    phase_dir.mkdir(parents=True)
    (phase_dir / "loadgens.json").write_text("[]\n")
    (phase_dir / "loadgen-0.report.json").write_text("{}\n")
    (out / link).parent.mkdir(parents=True)
    (out / link).symlink_to(elsewhere)
    monkeypatch.setattr(perf, "preflight", lambda run_dir, run_id, env, *, teardown: CAPACITY)
    commands = FakeCommands([(certs(out), OK)] + logs_and_down(out))

    code = perf.main(preflight_argv(out), run_env(commands, FakeHttp([])))

    assert code == 0
    assert (out / link).readlink() == elsewhere
    assert (phase_dir / "loadgens.json").read_text() == "[]\n"
    assert (phase_dir / "loadgen-0.report.json").read_text() == "{}\n"
    commands.assert_done()
