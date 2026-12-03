import json
import os
import stat
from pathlib import Path

import pytest
import yaml

import perf
import runner.stack as stack
from fakes import FakeClock, FakeCommands, FakeHttp
from runner.build import BrokerBuild
from runner.env import CommandResult, StackEnv
from runner.profile import load_profile
from runner.render import RenderRequest, render, write_rendered
from runner.report import render_summary
from runner.run import RunEnv, collect_inspect, run_phases
from runner.stack import StackError
from test_phases import TENANTS, VALIDATION_TOPICS
from test_stack import (
    EVENT_TYPES,
    FLIGHT_CONTROL_IMAGE,
    IMAGE,
    OK,
    POLICY_IMAGE,
    PRODUCER_NOT_FOUND,
    PROJECT,
    REPO_ROOT,
    RUN_ID,
    TOPICS,
    VALIDATION,
    compose,
    inspect,
    port,
    probe,
    ready_and_listed,
    registry,
    started,
)


@pytest.fixture(autouse=True)
def worker_token(monkeypatch) -> None:
    monkeypatch.setattr(stack, "mint_worker_token", lambda run_dir: "test-worker-token")


CAPACITY = {
    "declared_evals_per_s": 5000,
    "window_seconds": 2.0,
    "replicas": [{"port": 49160, "evals_per_s": 5000.0}],
    "floor_evals_per_s": 5000.0,
}


@pytest.fixture(autouse=True)
def preflight_probe(monkeypatch) -> None:
    monkeypatch.setattr(perf, "probe", lambda run_dir, env: CAPACITY)


NOW = 1_800_000_000_000_000_000
LOADGEN_IMAGE = "eb-perf/loadgen:test"
OTHER_RUN_ID = "00000000-0000-4000-8000-000000000002"
NO_SUCH_IMAGE = CommandResult(1, "", "Error: No such image\n")
PHASE_0 = {
    "run_id": "00000000-0000-4000-8000-000000000001",
    "phase": {"index": 0, "name": "publish", "scenario": "ingest-throughput"},
    "broker_url": "http://eb-standalone-1:8081",
    "consumers_start_at_unix_ns": 1_800_000_010_000_000_000,
    "start_at_unix_ns": 1_800_000_015_000_000_000,
    "end_at_unix_ns": 1_800_000_050_000_000_000,
    "drain_deadline_unix_ns": 1_800_000_170_000_000_000,
    "quiet_period_ms": 5000,
    "request_timeout_ms": 10000,
    "partition_key": "tenant_id",
    "tenants": TENANTS,
    "batch": {"max_size": 100, "max_payload_bytes": 1048576},
    "encoding": "text",
    "topics": VALIDATION_TOPICS,
    "producers": {
        "count": 8,
        "keys": 4,
        "mode": "stateless",
        "identity": "tenant_wide",
        "subject_type": "gts.cf.perf.identity.worker.v1~",
        "batch_size": 1,
        "rate": {"kind": "open", "events_per_second": 150, "profile": None},
        "topics": [0, 1, 2, 3],
    },
    "consumers": None,
    "prefill": None,
}
PHASE_1 = {
    "run_id": "00000000-0000-4000-8000-000000000001",
    "phase": {"index": 1, "name": "fan-out", "scenario": "fan-out"},
    "broker_url": "http://eb-standalone-1:8081",
    "consumers_start_at_unix_ns": 1_800_000_110_000_000_000,
    "start_at_unix_ns": 1_800_000_115_000_000_000,
    "end_at_unix_ns": 1_800_000_150_000_000_000,
    "drain_deadline_unix_ns": 1_800_000_270_000_000_000,
    "quiet_period_ms": 5000,
    "request_timeout_ms": 10000,
    "partition_key": "tenant_id",
    "tenants": TENANTS,
    "batch": {"max_size": 100, "max_payload_bytes": 1048576},
    "encoding": "text",
    "topics": VALIDATION_TOPICS,
    "producers": {
        "count": 4,
        "keys": 4,
        "mode": "stateless",
        "identity": "user_scoped",
        "subject_type": "gts.cf.perf.identity.user.v1~",
        "batch_size": 16,
        "rate": {"kind": "open", "events_per_second": 150, "profile": None},
        "topics": [0, 1, 2, 3],
    },
    "consumers": {
        "groups": 8,
        "members_per_group": 1,
        "transport": "multipart",
        "start": "latest",
        "ownership": "only_mine",
        "topics": [0, 1, 2, 3],
    },
    "prefill": None,
}


# The six consumer checks of a phase without consumers.
NO_CONSUMER_CHECKS = [
    {"id": check_id, "status": "skipped", "summary": "no consumers", "examples": []}
    for check_id in (
        "completeness",
        "phantoms",
        "partition_order",
        "key_order",
        "duplicates",
        "consumers.ended",
    )
]
# The four auth checks of a phase whose stack was stubbed: no evidence, no refusal.
AUTH_CHECKS = [
    {
        "id": check_id,
        "status": "skipped",
        "summary": "no preflight auth evidence",
        "examples": [],
    }
    for check_id in ("policy.evaluate_allow", "policy.evaluate_deny", "broker.auth_401")
] + [
    {
        "id": "broker.auth_401_in_window",
        "status": "pass",
        "summary": "no publish request was refused with a 403 or lost to a failed token mint",
        "examples": [],
    }
]
ACCEPTED_CHECK = {
    "id": "producers.accepted",
    "status": "pass",
    "summary": "no producer reported a failed publish request",
    "examples": [],
}
PUBLISH_RATE_CHECK = {
    "id": "producers.rate",
    "status": "pass",
    "summary": "acked 5256 of 5250 planned events (150 ev/s for 35s)",
    "examples": [],
}
NO_CONSUMER_STATS = {
    "acked_events": 5256,
    "unknown_events": 0,
    "rejected_requests": 0,
    "late_sends": 0,
    "delivered_events": 0,
    "foreign_events": 0,
    "publish_events_per_s": 154.6,
    "delivery_events_per_s": None,
    "e2e_ms": None,
}
# The fan-out phase verdict for `write_report(run, 1, ...)` and a replica that exited 0.
FAN_OUT_PASSED = {
    "index": 1,
    "name": "fan-out",
    "scenario": "fan-out",
    "verdict": "pass",
    "checks": [
        {
            "id": "loadgen.exits",
            "status": "pass",
            "summary": "all 1 replicas exited 0 with a report",
            "examples": [],
        },
        {
            "id": "producers.progress",
            "status": "pass",
            "summary": "all 4 producers acked events",
            "examples": [],
        },
        ACCEPTED_CHECK,
        {
            "id": "producers.rate",
            "status": "pass",
            "summary": "acked 5312 of 5250 planned events (150 ev/s for 35s)",
            "examples": [],
        },
        {
            "id": "completeness",
            "status": "pass",
            "summary": "8 groups received all 10624 acked events from their mirror producers",
            "examples": [],
        },
        {
            "id": "phantoms",
            "status": "pass",
            "summary": "no delivered event outside acked or unknown",
            "examples": [],
        },
        {"id": "partition_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "key_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "duplicates", "status": "pass", "summary": "none", "examples": []},
        {
            "id": "consumers.ended",
            "status": "pass",
            "summary": "all 8 groups ended quiet",
            "examples": [],
        },
        *AUTH_CHECKS,
    ],
    "stats": {
        "acked_events": 5312,
        "unknown_events": 0,
        "rejected_requests": 0,
        "late_sends": 0,
        "delivered_events": 10624,
        "foreign_events": 0,
        "publish_events_per_s": 156.2,
        "delivery_events_per_s": None,
        "e2e_ms": None,
    },
}


# Plumbing: commands, scripts, run dirs and loadgen reports.


def loadgen(run: Path, *args: str) -> list[str]:
    return [
        "docker",
        "compose",
        "--project-name",
        PROJECT,
        "--file",
        str(run / "compose.yaml"),
        "--file",
        str(run / "loadgen.yaml"),
        *args,
    ]


def container(replica: int, phase: int) -> str:
    return f"{PROJECT}-loadgen-{replica}-phase-{phase}"


def run_loadgen(run: Path, phase: int, replica: int, replicas: int) -> list[str]:
    return loadgen(
        run,
        "run",
        "--detach",
        "--no-deps",
        "--name",
        container(replica, phase),
        f"loadgen-{replica}",
        "--phase",
        f"/phases/phase-{phase}.json",
        "--replica",
        str(replica),
        "--replicas",
        str(replicas),
        "--report",
        f"/phases/phase-{phase}/loadgen-{replica}.report.json",
    )


def wait_bounded(name: str, seconds: str) -> list[str]:
    return ["timeout", "--kill-after=5", seconds, "docker", "wait", name]


def stop(*names: str) -> list[str]:
    return ["docker", "stop", "--time", "30", *names]


def inspect_loadgen() -> list[str]:
    return ["docker", "image", "inspect", "--format", "{{.Id}}", LOADGEN_IMAGE]


def answer(stdout: str) -> CommandResult:
    return CommandResult(0, stdout, "")


def up_script(run: Path) -> list:
    return [
        (inspect(FLIGHT_CONTROL_IMAGE), OK),
        (inspect(POLICY_IMAGE), OK),
        (inspect(IMAGE), OK),
        (inspect_loadgen(), OK),
        (certs(run), OK),
        *started(run),
        (registry(run), OK),
    ]


def certs(run: Path) -> list[str]:
    return [str(perf.CERTS_SCRIPT), str(run / "keycloak" / "certs")]


def ready_http(run: Path) -> list:
    return [
        *ready_and_listed(run),
        *[(probe(TOPICS[t], EVENT_TYPES[2 * t]), PRODUCER_NOT_FOUND) for t in range(4)],
    ]


def loadgen_done(run: Path, phase: int, wait_seconds: str) -> list:
    """One replica's whole phase. `run` answers no container id: the runner names it."""
    name = container(0, phase)
    return [
        (run_loadgen(run, phase, 0, 1), answer("")),
        (wait_bounded(name, wait_seconds), answer("0\n")),
        (
            ["docker", "logs", name],
            CommandResult(0, f"phase-{phase} out\n", f"phase-{phase} err\n"),
        ),
        (["docker", "rm", "--force", name], answer(f"{name}\n")),
    ]


def collected(run: Path) -> list:
    return [
        (compose(run, "ps", "--all", "--quiet"), answer("pg\neb\n")),
        (["docker", "inspect", "pg", "eb"], answer('[{"Id": "pg"}, {"Id": "eb"}]\n')),
    ]


def logs_and_down(run: Path) -> list:
    return [
        (compose(run, "logs", "--no-color", "--timestamps", "postgres"), answer("postgres log\n")),
        (compose(run, "logs", "--no-color", "--timestamps", "keycloak"), answer("keycloak log\n")),
        (
            compose(run, "logs", "--no-color", "--timestamps", "flight-control"),
            answer("flight-control log\n"),
        ),
        (compose(run, "logs", "--no-color", "--timestamps", "policy"), answer("policy log\n")),
        (compose(run, "logs", "--no-color", "--timestamps", "eb-standalone-1"), answer("eb log\n")),
        (compose(run, "down", "--volumes", "--remove-orphans"), OK),
    ]


def run_argv(out: Path) -> list[str]:
    return run_argv_of(VALIDATION, out)


def run_argv_of(profile: Path, out: Path) -> list[str]:
    return ["run", str(profile), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]


def run_env(commands: FakeCommands, http: FakeHttp) -> StackEnv:
    return StackEnv(commands=commands, http=http, clock=FakeClock(0.0))


# What each producer of a phase acks in 35 s at an open 150 ev/s: 657 batches of 1 from each
# of 8 producers, 83 batches of 16 from each of 4.
ACKED_PER_PRODUCER = (657, 1328)


def producer(phase: int, label: str, topic: str) -> dict:
    events = ACKED_PER_PRODUCER[phase]
    return {
        "label": label,
        "topic": topic,
        "keys": [TENANTS[0]],
        "requests": (657, 83)[phase],
        "sent_events": events,
        "acked": [[1, events]],
        "unknown": [],
        "errors": {},
        "late_sends": 0,
        "max_lag_ns": 0,
        "first_send_unix_ns": 1_800_000_015_000_000_100,
        "last_ack_unix_ns": 1_800_000_049_000_000_000,
    }


def consumer(phase: int, group: int, labels: list[str]) -> dict:
    events = ACKED_PER_PRODUCER[phase]
    return {
        "group": group,
        "group_id": None,
        "subscription_id": None,
        "assigned": [],
        "events": events * len(labels),
        "foreign": 0,
        "duplicates": 0,
        "received": {label: [[1, events]] for label in labels},
        "partition_order": {"violations": 0, "examples": []},
        "key_order": {"violations": 0, "examples": []},
        "e2e_ns": {"count": 0, "min": 0, "max": 0, "sum": 0},
        "drained": True,
        "ended": "quiet",
        "leave_error": None,
        "first_event_unix_ns": None,
        "last_event_unix_ns": None,
    }


def write_report(run: Path, phase: int, run_id: str) -> None:
    """The report the loadgen would write: every phase-file producer acked, every group got
    its mirror's acked events."""
    count = (8, 4)[phase]
    labels = [f"ph{phase}p{p}" for p in range(count)]
    report = {
        "run_id": run_id,
        "phase": phase,
        "replica": 0,
        "replicas": 1,
        "producers": [producer(phase, label, TOPICS[p % 4]) for p, label in enumerate(labels)],
        "consumers": [
            consumer(phase, group, [f"ph{phase}p{group % count}"]) for group in range(8)
        ] if phase == 1 else [],
    }
    phase_dir = run / "phases" / f"phase-{phase}"
    phase_dir.mkdir(parents=True, exist_ok=True)
    (phase_dir / "loadgen-0.report.json").write_text(json.dumps(report))


class LoadgenCommands(FakeCommands):
    """Scripted commands whose loadgen writes its report of `reports[phase]`'s run when it is
    started; a phase left out of `reports` gets none."""

    def __init__(self, script: list, run: Path, reports: dict[int, str]):
        super().__init__(script)
        self._run = run
        self._reports = reports

    def capture(self, argv: list[str]) -> CommandResult:
        result = super().capture(argv)
        for phase, run_id in self._reports.items():
            if argv == run_loadgen(self._run, phase, 0, 1):
                write_report(self._run, phase, run_id)
        return result


def read_json(path: Path) -> object:
    return json.loads(path.read_text())


def rendered_run(tmp_path: Path, profile: dict) -> Path:
    out = tmp_path / "run"
    files = render(
        RenderRequest(
            profile=profile,
            build=BrokerBuild.SINGLE_PROCESS,
            run_id=RUN_ID,
            image_tag="test",
            out_dir=out,
            repo_root=REPO_ROOT,
        )
    )
    write_rendered(files, out)
    return out


def one_phase_profile(replicas: int) -> dict:
    profile = load_profile(VALIDATION)
    profile["workload"] = profile["workload"][:1]
    profile["topology"]["loadgen"]["replicas"] = replicas
    return profile


def write_profile(tmp_path: Path, replicas: int) -> Path:
    document = yaml.safe_load(VALIDATION.read_text())
    document["topology"]["loadgen"]["replicas"] = replicas
    return write_document(tmp_path, document)


def write_document(tmp_path: Path, document: dict) -> Path:
    path = tmp_path / "profile.yaml"
    path.write_text(yaml.safe_dump(document))
    return path


# perf.py run


def test_run_drives_every_phase_then_verifies_and_reports(tmp_path, capsys):
    out = tmp_path / "run"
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
    # Each phase reads the clock once for its times, then once to bound its replica's wait.
    clock = iter([NOW, NOW + 20 * 10**9, NOW + 100 * 10**9, NOW + 130 * 10**9])

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=clock.__next__)

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == f"verdict: pass\n{out}/summary.md\n"
    assert captured.err == ""
    assert list(clock) == []
    assert commands.calls == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/loadgen:test"],
        certs(out),
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        compose(out, "up", "--detach", "--no-build"),
        port(out, "flight-control", "8087"),
        port(out, "policy", "8082"),
        port(out, "eb-standalone-1", "8081"),
        registry(out),
        loadgen(
            out,
            "run",
            "--detach",
            "--no-deps",
            "--name",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
            "loadgen-0",
            "--phase",
            "/phases/phase-0.json",
            "--replica",
            "0",
            "--replicas",
            "1",
            "--report",
            "/phases/phase-0/loadgen-0.report.json",
        ),
        [
            "timeout",
            "--kill-after=5",
            "210",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        loadgen(
            out,
            "run",
            "--detach",
            "--no-deps",
            "--name",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-1",
            "loadgen-0",
            "--phase",
            "/phases/phase-1.json",
            "--replica",
            "0",
            "--replicas",
            "1",
            "--report",
            "/phases/phase-1/loadgen-0.report.json",
        ),
        [
            "timeout",
            "--kill-after=5",
            "200",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-1",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-1"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-1",
        ],
        compose(out, "ps", "--all", "--quiet"),
        ["docker", "inspect", "pg", "eb"],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0.json") == PHASE_0
    assert read_json(out / "phases" / "phase-1.json") == PHASE_1
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    assert read_json(out / "phases" / "phase-1" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    assert (out / "phases" / "phase-0" / "loadgen-0.log").read_text() == "phase-0 out\n"
    assert (out / "phases" / "phase-0" / "loadgen-0.stderr.log").read_text() == "phase-0 err\n"
    assert (out / "phases" / "phase-1" / "loadgen-0.log").read_text() == "phase-1 out\n"
    assert (out / "phases" / "phase-1" / "loadgen-0.stderr.log").read_text() == "phase-1 err\n"
    assert read_json(out / "inspect.json") == [{"Id": "pg"}, {"Id": "eb"}]
    verdict = read_json(out / "verdict.json")
    assert verdict == {
        "run_id": "00000000-0000-4000-8000-000000000001",
        "profile": "validation",
        "verdict": "pass",
        "phases": [
            {
                "index": 0,
                "name": "publish",
                "scenario": "ingest-throughput",
                "verdict": "pass",
                "checks": [
                    {
                        "id": "loadgen.exits",
                        "status": "pass",
                        "summary": "all 1 replicas exited 0 with a report",
                        "examples": [],
                    },
                    {
                        "id": "producers.progress",
                        "status": "pass",
                        "summary": "all 8 producers acked events",
                        "examples": [],
                    },
                    ACCEPTED_CHECK,
                    PUBLISH_RATE_CHECK,
                    *NO_CONSUMER_CHECKS,
                    *AUTH_CHECKS,
                ],
                "stats": NO_CONSUMER_STATS,
            },
            FAN_OUT_PASSED,
        ],
    }
    assert (out / "summary.md").read_text() == render_summary(verdict)
    commands.assert_done()
    http.assert_done()


def test_run_with_keep_leaves_the_finished_stack_running(tmp_path, capsys):
    out = tmp_path / "run"
    commands = LoadgenCommands(
        up_script(out)
        + loadgen_done(out, 0, "230")
        + loadgen_done(out, 1, "230")
        + collected(out)
        + logs_and_down(out)[:-1],
        out,
        {0: RUN_ID, 1: RUN_ID},
    )
    http = FakeHttp(ready_http(out))

    code = perf.main([*run_argv(out), "--keep"], run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, f"verdict: pass\n{out}/summary.md\n", "")
    assert commands.calls[-5:] == [
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
    ]
    commands.assert_done()


def test_a_replica_that_fails_to_start_is_left_out_of_loadgens_json(tmp_path, capsys):
    out = tmp_path / "run"
    commands = LoadgenCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), CommandResult(1, "", "no such service: loadgen-0\n")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
        + loadgen_done(out, 1, "230")
        + collected(out)
        + logs_and_down(out),
        out,
        {1: RUN_ID},
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == f"verdict: fail\n{out}/summary.md\n"
    assert captured.err == "phase 0: loadgen-0 did not start: no such service: loadgen-0\n"
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    assert read_json(out / "phases" / "phase-1" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    assert read_json(out / "verdict.json") == {
        "run_id": "00000000-0000-4000-8000-000000000001",
        "profile": "validation",
        "verdict": "fail",
        "phases": [
            {
                "index": 0,
                "name": "publish",
                "scenario": "ingest-throughput",
                "verdict": "fail",
                "checks": [
                    {
                        "id": "loadgen.exits",
                        "status": "fail",
                        "summary": "replica 0: no report",
                        "examples": [{"replica": 0, "exit_code": None, "report": False}],
                    },
                    {
                        "id": "producers.progress",
                        "status": "fail",
                        "summary": "producers without acked events: "
                        "ph0p0, ph0p1, ph0p2, ph0p3, ph0p4, ph0p5, ph0p6, ph0p7",
                        "examples": [],
                    },
                    ACCEPTED_CHECK,
                    {
                        "id": "producers.rate",
                        "status": "fail",
                        "summary": "acked 0 of 5250 planned events (150 ev/s for 35s), below 95%",
                        "examples": [],
                    },
                    *NO_CONSUMER_CHECKS,
                    *AUTH_CHECKS,
                ],
                "stats": {
                    "acked_events": 0,
                    "unknown_events": 0,
                    "rejected_requests": 0,
                    "late_sends": 0,
                    "delivered_events": 0,
                    "foreign_events": 0,
                    "publish_events_per_s": None,
                    "delivery_events_per_s": None,
                    "e2e_ms": None,
                },
            },
            FAN_OUT_PASSED,
        ],
    }
    commands.assert_done()
    http.assert_done()


def test_a_failed_docker_wait_records_exit_code_minus_one(tmp_path, capsys):
    out = tmp_path / "run"
    no_container = "Error response from daemon: No such container: c0\n"
    commands = LoadgenCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), CommandResult(1, "", no_container)),
            (["docker", "logs", container(0, 0)], CommandResult(1, "", no_container)),
            (["docker", "rm", "--force", container(0, 0)], answer(f"{container(0, 0)}\n")),
        ]
        + loadgen_done(out, 1, "230")
        + collected(out)
        + logs_and_down(out),
        out,
        {0: RUN_ID, 1: RUN_ID},
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert code == 1
    assert captured.out == f"verdict: fail\n{out}/summary.md\n"
    assert captured.err == (
        "phase 0: docker wait for loadgen-0 failed with exit code 1: "
        "Error response from daemon: No such container: c0\n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": -1}
    ]
    assert (out / "phases" / "phase-0" / "loadgen-0.log").read_text() == ""
    assert (out / "phases" / "phase-0" / "loadgen-0.stderr.log").read_text() == no_container
    assert read_json(out / "verdict.json") == {
        "run_id": "00000000-0000-4000-8000-000000000001",
        "profile": "validation",
        "verdict": "fail",
        "phases": [
            {
                "index": 0,
                "name": "publish",
                "scenario": "ingest-throughput",
                "verdict": "fail",
                "checks": [
                    {
                        "id": "loadgen.exits",
                        "status": "fail",
                        "summary": "replica 0: exit -1",
                        "examples": [{"replica": 0, "exit_code": -1, "report": True}],
                    },
                    {
                        "id": "producers.progress",
                        "status": "pass",
                        "summary": "all 8 producers acked events",
                        "examples": [],
                    },
                    ACCEPTED_CHECK,
                    PUBLISH_RATE_CHECK,
                    *NO_CONSUMER_CHECKS,
                    *AUTH_CHECKS,
                ],
                "stats": NO_CONSUMER_STATS,
            },
            FAN_OUT_PASSED,
        ],
    }
    commands.assert_done()
    http.assert_done()


def test_an_interrupt_during_a_phase_stops_the_started_loadgens_and_tears_down(
    tmp_path, capsys
):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), KeyboardInterrupt()),
            (stop(container(0, 0)), answer(f"{container(0, 0)}\n")),
            (["docker", "logs", container(0, 0)], CommandResult(0, "", "stopped\n")),
            (["docker", "rm", "--force", container(0, 0)], answer(f"{container(0, 0)}\n")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert code == 130
    assert captured.out == ""
    assert captured.err == "stack failed: interrupted\n"
    assert commands.calls[-11:] == [
        run_loadgen(out, 0, 0, 1),
        wait_bounded(container(0, 0), "230"),
        stop(container(0, 0)),
        ["docker", "logs", container(0, 0)],
        ["docker", "rm", "--force", container(0, 0)],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    assert (out / "phases" / "phase-0" / "loadgen-0.stderr.log").read_text() == "stopped\n"
    assert (out / "logs" / "eb-standalone-1.log").read_text() == "eb log\n"
    assert not (out / "phases" / "phase-1.json").exists()
    assert not (out / "verdict.json").exists()
    assert not (out / "summary.md").exists()
    commands.assert_done()
    http.assert_done()


def test_an_interrupt_stops_every_pending_loadgen_in_one_command(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(0, 0), "230"), KeyboardInterrupt()),
            (stop(container(0, 0), container(1, 0)), answer("")),
            (["docker", "logs", container(0, 0)], answer("replica 0\n")),
            (["docker", "logs", container(1, 0)], answer("replica 1\n")),
            (["docker", "rm", "--force", container(0, 0), container(1, 0)], answer("")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(
        run_argv_of(write_profile(tmp_path, 2), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (130, "", "stack failed: interrupted\n")
    assert commands.calls[13:] == [
        run_loadgen(out, 0, 0, 2),
        run_loadgen(out, 0, 1, 2),
        [
            "timeout",
            "--kill-after=5",
            "230",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        [
            "docker",
            "stop",
            "--time",
            "30",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0"],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    assert (out / "phases" / "phase-0" / "loadgen-0.log").read_text() == "replica 0\n"
    assert (out / "phases" / "phase-0" / "loadgen-1.log").read_text() == "replica 1\n"
    commands.assert_done()
    http.assert_done()


def test_a_failure_after_a_start_stops_and_removes_every_pending_loadgen(tmp_path, capsys):
    out = tmp_path / "run"
    # Replica 0 is waited before its logs fail, so the handler stops only replica 1 but
    # removes both.
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("0\n")),
            (["docker", "logs", container(0, 0)], RuntimeError("logs broke")),
            (stop(container(1, 0)), answer("")),
            (["docker", "logs", container(1, 0)], CommandResult(0, "out 1\n", "err 1\n")),
            (["docker", "rm", "--force", container(0, 0), container(1, 0)], answer("")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(
        run_argv_of(write_profile(tmp_path, 2), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: unexpected RuntimeError: logs broke\n",
    )
    assert commands.calls[13:] == [
        run_loadgen(out, 0, 0, 2),
        run_loadgen(out, 0, 1, 2),
        [
            "timeout",
            "--kill-after=5",
            "230",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0"],
        [
            "docker",
            "stop",
            "--time",
            "30",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    assert (out / "phases" / "phase-0" / "loadgen-1.log").read_text() == "out 1\n"
    assert (out / "phases" / "phase-0" / "loadgen-1.stderr.log").read_text() == "err 1\n"
    assert not (out / "verdict.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_failing_stop_in_the_failure_handler_still_removes_and_keeps_the_original_error(
    tmp_path, capsys
):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), RuntimeError("wait broke")),
            (stop(container(0, 0)), OSError("stop broke")),
            (["docker", "logs", container(0, 0)], RuntimeError("logs broke")),
            (["docker", "rm", "--force", container(0, 0)], CommandResult(1, "", "rm refused\n")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "phase 0: docker stop for loadgen-0 raised OSError: stop broke\n"
        "phase 0: docker logs for loadgen-0 raised RuntimeError: logs broke\n"
        "phase 0: docker rm for loadgen-0 failed with exit code 1: rm refused\n"
        "stack failed: unexpected RuntimeError: wait broke\n",
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    commands.assert_done()
    http.assert_done()


def test_a_container_whose_logs_raise_after_its_wait_is_still_removed(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("0\n")),
            (["docker", "logs", container(0, 0)], RuntimeError("logs broke")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: unexpected RuntimeError: logs broke\n",
    )
    assert commands.calls[13:] == [
        run_loadgen(out, 0, 0, 1),
        [
            "timeout",
            "--kill-after=5",
            "230",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    commands.assert_done()
    http.assert_done()


def test_an_interrupt_during_a_start_removes_the_container_being_started(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), KeyboardInterrupt()),
            (stop(container(0, 0)), answer("")),
            (["docker", "logs", container(0, 0)], answer("replica 0\n")),
            (["docker", "rm", "--force", container(0, 0), container(1, 0)], answer("")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(
        run_argv_of(write_profile(tmp_path, 2), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (130, "", "stack failed: interrupted\n")
    assert commands.calls[13:] == [
        run_loadgen(out, 0, 0, 2),
        run_loadgen(out, 0, 1, 2),
        [
            "docker",
            "stop",
            "--time",
            "30",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        ["docker", "logs", "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0"],
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    assert (out / "phases" / "phase-0" / "loadgen-0.log").read_text() == "replica 0\n"
    assert not (out / "phases" / "phase-0" / "loadgen-1.log").exists()
    commands.assert_done()
    http.assert_done()


def test_consumers_churn_is_refused_before_anything_starts(tmp_path, capsys):
    out = tmp_path / "run"
    document = yaml.safe_load(VALIDATION.read_text())
    document["workload"][1]["consumers"]["churn"] = {"every": "10s", "leave_fraction": 0.5}
    commands = FakeCommands([])
    http = FakeHttp([])

    code = perf.main(
        run_argv_of(write_document(tmp_path, document), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "profile refused: phase 1: consumers.churn is not supported yet "
        "(#4356 step 4, membership churn)\n",
    )
    assert commands.calls == []
    assert http.calls == []
    assert not out.exists()


def test_a_nonzero_invalid_ratio_in_a_phase_override_is_refused_before_anything_starts(
    tmp_path, capsys
):
    out = tmp_path / "run"
    document = yaml.safe_load(VALIDATION.read_text())
    document["workload"][1]["events"] = {
        "shapes": [{"shape": "empty"}],
        "invalid_ratio": 0.1,
    }
    commands = FakeCommands([])
    http = FakeHttp([])

    code = perf.main(
        run_argv_of(write_document(tmp_path, document), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "profile refused: phase 1: events.invalid_ratio 0.1 is not supported yet "
        "(#4356 step 7, invalid payloads)\n",
    )
    assert commands.calls == []
    assert http.calls == []
    assert not out.exists()


def test_a_nonzero_top_level_invalid_ratio_is_refused_before_anything_starts(
    tmp_path, capsys
):
    out = tmp_path / "run"
    document = yaml.safe_load(VALIDATION.read_text())
    document["events"]["invalid_ratio"] = 0.25
    commands = FakeCommands([])
    http = FakeHttp([])

    code = perf.main(
        run_argv_of(write_document(tmp_path, document), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "profile refused: phase 0: events.invalid_ratio 0.25 is not supported yet "
        "(#4356 step 7, invalid payloads)\n",
    )
    assert commands.calls == []
    assert http.calls == []
    assert not out.exists()


def test_run_checks_the_shared_loadgen_image_once(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), OK),
            (certs(out), OK),
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(out, "up", "--detach", "--no-build"), 3),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp([])

    code = perf.main(
        run_argv_of(write_profile(tmp_path, 2), out),
        run_env(commands, http),
        wall_ns=lambda: NOW,
    )

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: docker compose up failed with exit code 3\n",
    )
    assert commands.calls[:4] == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/loadgen:test"],
    ]
    assert commands.calls[4] == certs(out)
    assert commands.calls[5:8] == [
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/flight-control:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/perf-pdp:test"],
        ["docker", "image", "inspect", "--format", "{{.Id}}", "eb-perf/event-broker:test"],
    ]
    commands.assert_done()


def test_an_unexpected_error_during_a_phase_tears_down_and_exits_1(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        up_script(out)
        + [
            (run_loadgen(out, 0, 0, 1), RuntimeError("boom")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: unexpected RuntimeError: boom\n",
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == []
    assert commands.calls[-7:] == [
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        compose(out, "logs", "--no-color", "--timestamps", "postgres"),
        compose(out, "logs", "--no-color", "--timestamps", "keycloak"),
        compose(out, "logs", "--no-color", "--timestamps", "flight-control"),
        compose(out, "logs", "--no-color", "--timestamps", "policy"),
        compose(out, "logs", "--no-color", "--timestamps", "eb-standalone-1"),
        compose(out, "down", "--volumes", "--remove-orphans"),
    ]
    assert not (out / "verdict.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_failed_bring_up_tears_down_without_phases(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), OK),
            (certs(out), OK),
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (compose(out, "up", "--detach", "--no-build"), 3),
        ]
        + logs_and_down(out)
    )
    http = FakeHttp([])

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: docker compose up failed with exit code 3\n",
    )
    assert not (out / "phases").exists()
    assert not (out / "verdict.json").exists()
    commands.assert_done()


def test_a_failed_certs_script_fails_the_run_before_anything_starts(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), OK),
            (certs(out), CommandResult(3, "", "openssl: no entropy\n")),
        ]
    )
    http = FakeHttp([])

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: keycloak/certs.sh failed with exit code 3: openssl: no entropy\n",
    )
    assert commands.calls[-1] == certs(out)
    assert not (out / "phases").exists()
    assert not (out / "verdict.json").exists()
    commands.assert_done()
    http.assert_done()


def test_run_refuses_a_missing_loadgen_image_before_writing_anything(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), NO_SUCH_IMAGE),
        ]
    )
    http = FakeHttp([])

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: image eb-perf/loadgen:test is not built; run perf.py build first\n",
    )
    assert not out.exists()
    assert http.calls == []
    commands.assert_done()


def test_a_verify_refusal_after_teardown_exits_2(tmp_path, capsys):
    out = tmp_path / "run"
    commands = LoadgenCommands(
        up_script(out)
        + loadgen_done(out, 0, "230")
        + loadgen_done(out, 1, "230")
        + collected(out)
        + logs_and_down(out),
        out,
        {0: OTHER_RUN_ID, 1: RUN_ID},
    )
    http = FakeHttp(ready_http(out))

    code = perf.main(run_argv(out), run_env(commands, http), wall_ns=lambda: NOW)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        2,
        "",
        "verify refused: phases/phase-0/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000002 phase 0 replica 0 of 1\n",
    )
    assert commands.calls[-1] == compose(out, "down", "--volumes", "--remove-orphans")
    assert not (out / "verdict.json").exists()
    assert not (out / "summary.md").exists()
    commands.assert_done()
    http.assert_done()


# run_phases and collect_inspect


def test_a_docker_wait_answer_that_is_not_an_integer_records_exit_code_minus_one(
    tmp_path, capsys
):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("exited\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == "phase 0: docker wait for loadgen-0 answered 'exited'\n"
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": -1}
    ]
    commands.assert_done()


def test_a_failed_docker_rm_is_logged_and_the_phase_goes_on(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(2))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("130\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (
                ["docker", "rm", "--force", container(0, 0)],
                CommandResult(1, "", "removal in progress\n"),
            ),
            (wait_bounded(container(1, 0), "230"), answer("0\n")),
            (["docker", "logs", container(1, 0)], answer("")),
            (["docker", "rm", "--force", container(1, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(2),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: docker rm for loadgen-0 failed with exit code 1: removal in progress\n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 130},
        {"replica": 1, "exit_code": 0},
    ]
    commands.assert_done()


def test_an_interrupt_stops_only_the_loadgens_not_yet_waited_and_logs_a_failed_stop(
    tmp_path, capsys
):
    out = rendered_run(tmp_path, one_phase_profile(3))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 3), answer("")),
            (run_loadgen(out, 0, 1, 3), answer("")),
            (run_loadgen(out, 0, 2, 3), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
            (wait_bounded(container(1, 0), "230"), KeyboardInterrupt()),
            (
                stop(container(1, 0), container(2, 0)),
                CommandResult(1, "", "no such container\n"),
            ),
            (["docker", "logs", container(1, 0)], answer("")),
            (["docker", "logs", container(2, 0)], answer("")),
            (["docker", "rm", "--force", container(1, 0), container(2, 0)], answer("")),
        ]
    )

    with pytest.raises(KeyboardInterrupt):
        run_phases(
            out,
            one_phase_profile(3),
            RUN_ID,
            RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
        )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: docker stop for loadgen-1, loadgen-2 failed with exit code 1: "
        "no such container\n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    commands.assert_done()


def test_a_loadgen_still_running_after_the_bound_is_stopped_then_waited(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), CommandResult(124, "", "")),
            (stop(container(0, 0)), answer("")),
            (wait_bounded(container(0, 0), "40"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: loadgen-0 still running 60s past the drain deadline; stopping it\n"
    )
    assert commands.calls[1:4] == [
        [
            "timeout",
            "--kill-after=5",
            "230",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        [
            "docker",
            "stop",
            "--time",
            "30",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        [
            "timeout",
            "--kill-after=5",
            "40",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    commands.assert_done()


def test_a_failed_stop_after_the_bound_is_logged_and_the_loadgen_still_waited(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), CommandResult(124, "", "")),
            (stop(container(0, 0)), CommandResult(1, "", "daemon busy\n")),
            (wait_bounded(container(0, 0), "40"), answer("137\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: loadgen-0 still running 60s past the drain deadline; stopping it\n"
        "phase 0: docker stop for loadgen-0 failed with exit code 1: daemon busy\n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 137}
    ]
    commands.assert_done()


def test_a_kill_after_timeout_stops_the_loadgen(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), CommandResult(137, "", "")),
            (stop(container(0, 0)), answer("")),
            (wait_bounded(container(0, 0), "40"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: loadgen-0 still running 60s past the drain deadline; stopping it\n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    commands.assert_done()


def test_a_post_stop_wait_that_times_out_records_minus_one_and_forces_rm(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), CommandResult(124, "", "")),
            (stop(container(0, 0)), CommandResult(1, "", "daemon busy\n")),
            (wait_bounded(container(0, 0), "40"), CommandResult(124, "", "")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: loadgen-0 still running 60s past the drain deadline; stopping it\n"
        "phase 0: docker stop for loadgen-0 failed with exit code 1: daemon busy\n"
        "phase 0: docker wait for loadgen-0 failed with exit code 124: \n"
    )
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": -1}
    ]
    commands.assert_done()


def test_a_loadgen_that_exits_124_is_not_a_timeout(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("124\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(1),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    assert capsys.readouterr().err == ""
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 124}
    ]
    commands.assert_done()


def test_a_failed_start_removes_its_named_container(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(2))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 2), CommandResult(1, "", "no such service: loadgen-0\n")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(1, 0), "230"), answer("0\n")),
            (["docker", "logs", container(1, 0)], answer("")),
            (["docker", "rm", "--force", container(1, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(2),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
    )

    captured = capsys.readouterr()
    assert captured.err == "phase 0: loadgen-0 did not start: no such service: loadgen-0\n"
    assert commands.calls[:3] == [
        run_loadgen(out, 0, 0, 2),
        [
            "docker",
            "rm",
            "--force",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        run_loadgen(out, 0, 1, 2),
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 1, "exit_code": 0}
    ]
    commands.assert_done()


def test_a_container_whose_rm_failed_is_removed_again_when_the_phase_fails(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(2))
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (
                ["docker", "rm", "--force", container(0, 0)],
                CommandResult(1, "", "removal in progress\n"),
            ),
            (wait_bounded(container(1, 0), "230"), KeyboardInterrupt()),
            (stop(container(1, 0)), answer("")),
            (["docker", "logs", container(1, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0), container(1, 0)], answer("")),
        ]
    )

    with pytest.raises(KeyboardInterrupt):
        run_phases(
            out,
            one_phase_profile(2),
            RUN_ID,
            RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
        )

    captured = capsys.readouterr()
    assert captured.err == (
        "phase 0: docker rm for loadgen-0 failed with exit code 1: removal in progress\n"
    )
    assert commands.calls[-1] == [
        "docker",
        "rm",
        "--force",
        "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
    ]
    assert read_json(out / "phases" / "phase-0" / "loadgens.json") == [
        {"replica": 0, "exit_code": 0}
    ]
    commands.assert_done()


def test_the_wait_bound_is_the_drain_deadline_plus_grace(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(2))
    # The drain deadline is NOW + 170 s. Replica 0 is waited with 119.5 s left, which rounds
    # up to 120; replica 1 is waited 30 s past the deadline, which keeps the 1 s floor.
    clock = iter([NOW, NOW + 50_500_000_000, NOW + 200 * 10**9])
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 2), answer("")),
            (run_loadgen(out, 0, 1, 2), answer("")),
            (wait_bounded(container(0, 0), "180"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
            (wait_bounded(container(1, 0), "61"), answer("0\n")),
            (["docker", "logs", container(1, 0)], answer("")),
            (["docker", "rm", "--force", container(1, 0)], answer("")),
        ]
    )

    run_phases(
        out,
        one_phase_profile(2),
        RUN_ID,
        RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=clock.__next__),
    )

    assert [argv for argv in commands.calls if argv[0] == "timeout"] == [
        [
            "timeout",
            "--kill-after=5",
            "180",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-0-phase-0",
        ],
        [
            "timeout",
            "--kill-after=5",
            "61",
            "docker",
            "wait",
            "eb-perf-00000000-0000-4000-8000-000000000001-loadgen-1-phase-0",
        ],
    ]
    assert list(clock) == []
    assert capsys.readouterr().err == ""
    commands.assert_done()


def test_phase_directories_are_world_writable_and_the_phase_file_is_world_readable(tmp_path):
    out = rendered_run(tmp_path, one_phase_profile(1))
    # A `phases/` that already exists with a closed mode is opened up as well.
    (out / "phases").mkdir(mode=0o700)
    commands = FakeCommands(
        [
            (run_loadgen(out, 0, 0, 1), answer("")),
            (wait_bounded(container(0, 0), "230"), answer("0\n")),
            (["docker", "logs", container(0, 0)], answer("")),
            (["docker", "rm", "--force", container(0, 0)], answer("")),
        ]
    )
    umask = os.umask(0o077)
    try:
        run_phases(
            out,
            one_phase_profile(1),
            RUN_ID,
            RunEnv(stack=run_env(commands, FakeHttp([])), wall_ns=lambda: NOW),
        )
    finally:
        os.umask(umask)

    assert (
        stat.S_IMODE((out / "phases").stat().st_mode),
        stat.S_IMODE((out / "phases" / "phase-0").stat().st_mode),
        stat.S_IMODE((out / "phases" / "phase-0.json").stat().st_mode),
    ) == (0o777, 0o777, 0o644)
    commands.assert_done()


def test_an_empty_ps_skips_docker_inspect(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands([(compose(out, "ps", "--all", "--quiet"), answer("\n"))])

    collect_inspect(out, run_env(commands, FakeHttp([])))

    assert capsys.readouterr().err == ""
    assert (out / "inspect.json").read_text() == "[]\n"
    assert commands.calls == [compose(out, "ps", "--all", "--quiet")]
    commands.assert_done()


def test_a_failed_ps_collect_writes_an_empty_list(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [(compose(out, "ps", "--all", "--quiet"), CommandResult(1, "", "daemon down\n"))]
    )

    collect_inspect(out, run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert captured.err == (
        "inspect collect failed: docker compose ps failed with exit code 1: daemon down\n"
    )
    assert (out / "inspect.json").read_text() == "[]\n"
    commands.assert_done()


def test_a_failed_inspect_collect_writes_an_empty_list(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    commands = FakeCommands(
        [
            (compose(out, "ps", "--all", "--quiet"), answer("pg\n")),
            (["docker", "inspect", "pg"], CommandResult(1, "[]\n", "No such object: pg\n")),
        ]
    )

    collect_inspect(out, run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert captured.err == (
        "inspect collect failed: docker inspect failed with exit code 1: No such object: pg\n"
    )
    assert (out / "inspect.json").read_text() == "[]\n"
    commands.assert_done()


def test_collected_inspect_replaces_every_secret_env_value_with_a_marker(tmp_path, capsys):
    out = rendered_run(tmp_path, one_phase_profile(1))
    secret = "0123456789abcdef" * 4
    body = json.dumps(
        [
            {
                "Id": "eb",
                "Config": {
                    "Env": [
                        "PATH=/usr/local/bin:/usr/bin",
                        "RUST_LOG=info",
                        "POSTGRES_DB=eb_perf",
                        f"APP__OOP_HTTP__INTERNAL_AUTH__SECRET={secret}",
                        f"APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET={secret}",
                        f"APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET={secret}",
                        f"KC_BOOTSTRAP_ADMIN_PASSWORD={secret}",
                        f"POSTGRES_PASSWORD={secret}",
                    ]
                },
            }
        ]
    )
    commands = FakeCommands(
        [
            (compose(out, "ps", "--all", "--quiet"), answer("eb\n")),
            (["docker", "inspect", "eb"], answer(body)),
        ]
    )

    collect_inspect(out, run_env(commands, FakeHttp([])))

    assert capsys.readouterr().err == ""
    written = (out / "inspect.json").read_text()
    assert read_json(out / "inspect.json") == [
        {
            "Id": "eb",
            "Config": {
                "Env": [
                    "PATH=/usr/local/bin:/usr/bin",
                    "RUST_LOG=info",
                    "POSTGRES_DB=eb_perf",
                    "APP__OOP_HTTP__INTERNAL_AUTH__SECRET=<redacted>",
                    "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET=<redacted>",
                    "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET=<redacted>",
                    "KC_BOOTSTRAP_ADMIN_PASSWORD=<redacted>",
                    "POSTGRES_PASSWORD=<redacted>",
                ]
            },
        }
    ]
    assert secret not in written
    assert "RUST_LOG=info" in written
    assert "POSTGRES_DB=eb_perf" in written
    commands.assert_done()


def test_collected_inspect_hides_every_login_of_a_loadgen_that_was_not_removed(tmp_path):
    profile = one_phase_profile(1)
    # The profile names these variables, so a name need not say that it holds a secret.
    profile["auth"]["tenants"][0]["client_secret_env"] = "EB_PERF_WORKER_A_LOGIN"
    out = rendered_run(tmp_path, profile)
    body = json.dumps(
        [
            {
                "Id": "loadgen",
                "Config": {
                    "Env": [
                        "PATH=/usr/bin",
                        "EB_PERF_AUTH=/auth.json",
                        "EB_PERF_IDP_CA=/keycloak-ca.pem",
                        "EB_PERF_WORKER_A_LOGIN=worker-a-sentinel",
                        "EB_PERF_WORKER_B_SECRET=worker-b-sentinel",
                        "EB_PERF_USER_1_1=user-1-1-sentinel",
                        "EB_PERF_USER_4_4=user-4-4=sentinel",
                    ]
                },
            }
        ]
    )
    commands = FakeCommands(
        [
            (compose(out, "ps", "--all", "--quiet"), answer("loadgen\n")),
            (["docker", "inspect", "loadgen"], answer(body)),
        ]
    )

    collect_inspect(out, run_env(commands, FakeHttp([])))

    assert read_json(out / "inspect.json") == [
        {
            "Id": "loadgen",
            "Config": {
                "Env": [
                    "PATH=/usr/bin",
                    "EB_PERF_AUTH=/auth.json",
                    "EB_PERF_IDP_CA=/keycloak-ca.pem",
                    "EB_PERF_WORKER_A_LOGIN=<redacted>",
                    "EB_PERF_WORKER_B_SECRET=<redacted>",
                    "EB_PERF_USER_1_1=<redacted>",
                    "EB_PERF_USER_4_4=<redacted>",
                ]
            },
        }
    ]
    commands.assert_done()


def test_the_render_command_creates_the_run_dir_private_under_a_permissive_umask(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands([])
    argv = ["render", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    umask = os.umask(0o002)
    try:
        code = perf.main(argv, run_env(commands, FakeHttp([])))
    finally:
        os.umask(umask)

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == f"{out}\n"
    assert captured.err == ""
    assert stat.S_IMODE(out.stat().st_mode) == 0o700
    assert stat.S_IMODE((out / "env").stat().st_mode) == 0o700
    assert stat.S_IMODE((out / "toolkit_internal_secret").stat().st_mode) == 0o600
    commands.assert_done()


def test_the_render_command_opens_only_the_mounted_files_under_a_strict_umask(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands([])
    argv = ["render", str(VALIDATION), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]

    umask = os.umask(0o077)
    try:
        code = perf.main(argv, run_env(commands, FakeHttp([])))
    finally:
        os.umask(umask)

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, f"{out}\n", "")
    assert stat.S_IMODE(out.stat().st_mode) == 0o700
    assert {
        path.relative_to(out).as_posix(): stat.S_IMODE(path.stat().st_mode)
        for path in out.rglob("*")
        if path.is_file()
    } == {
        "auth.json": 0o644,
        "compose.yaml": 0o644,
        "eb-standalone-1.yaml": 0o644,
        "flight-control.yaml": 0o644,
        "keycloak/realm.json": 0o644,
        "loadgen.yaml": 0o644,
        "policy.yaml": 0o644,
        "profile.resolved.yaml": 0o644,
        "env/event-broker.env": 0o600,
        "env/flight-control.env": 0o600,
        "env/policy.env": 0o600,
        "toolkit_internal_secret": 0o600,
    }
    commands.assert_done()


def test_the_render_command_refuses_an_issuer_without_the_suite_realm(tmp_path, capsys):
    out = tmp_path / "run"
    document = yaml.safe_load(VALIDATION.read_text())
    document["auth"]["idp"]["issuer"] = "https://keycloak:8443/realms/other"
    commands = FakeCommands([])
    argv = ["render", str(write_document(tmp_path, document)), "--run-id", RUN_ID]

    code = perf.main([*argv, "--out", str(out)], run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "profile refused: auth.idp.issuer https://keycloak:8443/realms/other "
        "does not end with /realms/eb-perf\n",
    )
    assert not out.exists()
    commands.assert_done()


# perf.py validate


def default_runs() -> list[str]:
    """The run dirs a command without `--out` writes to."""
    return sorted(path.name for path in (REPO_ROOT / "target" / "eb-perf").glob("*"))


def test_validate_accepts_the_shipped_profile_and_writes_nothing(capsys):
    commands = FakeCommands([])
    http = FakeHttp([])
    before = default_runs()

    code = perf.main(["validate", str(VALIDATION)], run_env(commands, http))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, "profile ok: validation\n", "")
    assert default_runs() == before
    assert commands.calls == []
    assert http.calls == []


def with_a_secret_name_in_a_group_env(document: dict) -> None:
    document["topology"]["event_broker"]["standalone"]["env"] = {
        "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": "leaked"
    }


def with_another_realm(document: dict) -> None:
    document["auth"]["idp"]["issuer"] = "https://keycloak:8443/realms/other"


def with_consumer_churn(document: dict) -> None:
    document["workload"][1]["consumers"]["churn"] = {"every": "10s", "leave_fraction": 0.5}


def with_a_consumer_topic_past_the_count(document: dict) -> None:
    document["workload"][1]["consumers"]["topics"] = [99]


@pytest.mark.parametrize(
    ("change", "refusal"),
    [
        pytest.param(
            with_a_secret_name_in_a_group_env,
            "topology.event_broker.standalone.env sets APP__OOP_HTTP__INTERNAL_AUTH__SECRET, "
            "which the suite sets itself",
            id="group-env-secret",
        ),
        pytest.param(
            with_another_realm,
            "auth.idp.issuer https://keycloak:8443/realms/other does not end with /realms/eb-perf",
            id="issuer-realm",
        ),
        pytest.param(
            with_consumer_churn,
            "phase 1: consumers.churn is not supported yet (#4356 step 4, membership churn)",
            id="churn",
        ),
        pytest.param(
            with_a_consumer_topic_past_the_count,
            "phase 1: consumers.topics names topic 99, but topics.count is 4",
            id="topic-index",
        ),
    ],
)
def test_validate_refuses_what_a_run_refuses_and_writes_nothing(change, refusal, tmp_path, capsys):
    document = yaml.safe_load(VALIDATION.read_text())
    change(document)
    profile = write_document(tmp_path, document)
    commands = FakeCommands([])
    http = FakeHttp([])
    before = default_runs()

    code = perf.main(["validate", str(profile)], run_env(commands, http))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (1, "", f"profile refused: {refusal}\n")
    assert default_runs() == before
    assert list(tmp_path.iterdir()) == [profile]
    assert commands.calls == []
    assert http.calls == []


# perf.py build


def build_argv(profile: Path, out: Path) -> list[str]:
    return ["build", str(profile), "--run-id", RUN_ID, "--image-tag", "test", "--out", str(out)]


def test_build_also_builds_a_missing_loadgen_image(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), NO_SUCH_IMAGE),
            (loadgen(out, "build", "loadgen-0"), 0),
        ]
    )

    code = perf.main(build_argv(VALIDATION, out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, "image eb-perf/loadgen:test built\n", "")
    commands.assert_done()


def test_build_skips_a_present_loadgen_image(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), OK),
        ]
    )

    code = perf.main(build_argv(VALIDATION, out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, "images up to date: test\n", "")
    commands.assert_done()


def test_build_prints_the_broker_and_the_loadgen_image_when_it_built_both(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), NO_SUCH_IMAGE),
            (compose(out, "build"), 0),
            (inspect_loadgen(), NO_SUCH_IMAGE),
            (loadgen(out, "build", "loadgen-0"), 0),
        ]
    )

    code = perf.main(build_argv(VALIDATION, out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        0,
        "image eb-perf/event-broker:test built\nimage eb-perf/loadgen:test built\n",
        "",
    )
    commands.assert_done()


def test_build_inspects_a_loadgen_image_shared_by_two_replicas_once(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), NO_SUCH_IMAGE),
            (loadgen(out, "build", "loadgen-0"), 0),
        ]
    )

    code = perf.main(build_argv(write_profile(tmp_path, 2), out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (0, "image eb-perf/loadgen:test built\n", "")
    commands.assert_done()


def test_a_loadgen_image_inspect_failure_other_than_a_missing_image_is_reported(
    tmp_path, capsys
):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), CommandResult(1, "", "daemon down\n")),
        ]
    )

    code = perf.main(build_argv(VALIDATION, out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: docker image inspect eb-perf/loadgen:test failed with exit code 1: "
        "daemon down\n",
    )
    commands.assert_done()


def test_a_failed_loadgen_build_fails_the_build_command(tmp_path, capsys):
    out = tmp_path / "run"
    commands = FakeCommands(
        [
            (inspect(FLIGHT_CONTROL_IMAGE), OK),
            (inspect(POLICY_IMAGE), OK),
            (inspect(IMAGE), OK),
            (inspect_loadgen(), NO_SUCH_IMAGE),
            (loadgen(out, "build", "loadgen-0"), 17),
        ]
    )

    code = perf.main(build_argv(VALIDATION, out), run_env(commands, FakeHttp([])))

    captured = capsys.readouterr()
    assert (code, captured.out, captured.err) == (
        1,
        "",
        "stack failed: docker compose build failed with exit code 17\n",
    )
    commands.assert_done()

