import json
from pathlib import Path

import perf
from fakes import FakeClock, FakeCommands, FakeHttp
from runner.env import StackEnv
from runner.report import render_summary, write_summary

RUN_ID = "00000000-0000-4000-8000-000000000001"
PASSING = {
    "run_id": RUN_ID,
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
                    "summary": "all 2 producers acked events",
                    "examples": [],
                },
                {
                    "id": "completeness",
                    "status": "skipped",
                    "summary": "no consumers",
                    "examples": [],
                },
            ],
            "stats": {
                "acked_events": 380,
                "unknown_events": 0,
                "rejected_requests": 0,
                "late_sends": 0,
                "delivered_events": 0,
                "foreign_events": 0,
                "publish_events_per_s": 400.0,
                "delivery_events_per_s": None,
                "e2e_ms": None,
            },
        },
        {
            "index": 1,
            "name": "fan-out",
            "scenario": "fan-out",
            "verdict": "pass",
            "checks": [
                {
                    "id": "completeness",
                    "status": "pass",
                    "summary": "2 groups received all 150 acked events",
                    "examples": [],
                },
                {"id": "duplicates", "status": "pass", "summary": "none", "examples": []},
            ],
            "stats": {
                "acked_events": 150,
                "unknown_events": 1,
                "rejected_requests": 0,
                "late_sends": 3,
                "delivered_events": 300,
                "foreign_events": 4,
                "publish_events_per_s": 166.7,
                "delivery_events_per_s": 332.6,
                "e2e_ms": {"count": 300, "min": 1.235, "max": 9.0, "mean": 3.5},
            },
        },
    ],
}
FAILING = {
    "run_id": RUN_ID,
    "profile": "validation",
    "verdict": "fail",
    "phases": [
        {
            "index": 1,
            "name": "fan-out",
            "scenario": "fan-out",
            "verdict": "fail",
            "checks": [
                {
                    "id": "consumers.ended",
                    "status": "fail",
                    "summary": "group 0 ended stream_error: a|b; group 1 ended deadline",
                    "examples": [
                        {"group": 0, "ended": "stream_error: a|b"},
                        {"group": 1, "ended": "deadline"},
                    ],
                },
            ],
            "stats": {
                "acked_events": 150,
                "unknown_events": 0,
                "rejected_requests": 0,
                "late_sends": 0,
                "delivered_events": 300,
                "foreign_events": 0,
                "publish_events_per_s": 150.1,
                "delivery_events_per_s": 300.2,
                "e2e_ms": {"count": 2, "min": 1.0, "max": 2.0, "mean": 1.5},
            },
        },
    ],
}


def unused_env() -> StackEnv:
    return StackEnv(commands=FakeCommands([]), http=FakeHttp([]), clock=FakeClock(0.0))


def test_a_passing_verdict_renders_the_full_summary():
    assert render_summary(PASSING) == (
        "# eb-perf run 00000000-0000-4000-8000-000000000001\n"
        "\n"
        "Profile: validation. Verdict: PASS.\n"
        "\n"
        "## Phase 0: publish (ingest-throughput) - PASS\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| loadgen.exits | pass | all 1 replicas exited 0 with a report |\n"
        "| producers.progress | pass | all 2 producers acked events |\n"
        "| completeness | skipped | no consumers |\n"
        "\n"
        "Acked events: 380. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 0. Foreign events: 0. "
        "Publish rate: 400.0 events/s. Delivery rate: n/a. End-to-end latency: n/a.\n"
        "\n"
        "## Phase 1: fan-out (fan-out) - PASS\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| completeness | pass | 2 groups received all 150 acked events |\n"
        "| duplicates | pass | none |\n"
        "\n"
        "Acked events: 150. Unknown: 1. Rejected requests: 0. Late sends: 3. "
        "Delivered events: 300. Foreign events: 4. "
        "Publish rate: 166.7 events/s. Delivery rate: 332.6 events/s. "
        "End-to-end latency: 1.235 / 3.5 / 9.0 ms over 300 events.\n"
    )


def test_a_failing_verdict_renders_fail_and_escapes_pipes():
    assert render_summary(FAILING) == (
        "# eb-perf run 00000000-0000-4000-8000-000000000001\n"
        "\n"
        "Profile: validation. Verdict: FAIL.\n"
        "\n"
        "## Phase 1: fan-out (fan-out) - FAIL\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| consumers.ended | fail | group 0 ended stream_error: a\\|b; group 1 ended deadline |\n"
        "\n"
        "Acked events: 150. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 300. Foreign events: 0. "
        "Publish rate: 150.1 events/s. Delivery rate: 300.2 events/s. "
        "End-to-end latency: 1.0 / 1.5 / 2.0 ms over 2 events.\n"
    )


def test_a_verdict_without_latency_says_n_a():
    verdict = json.loads(json.dumps(FAILING))
    verdict["phases"][0]["stats"]["e2e_ms"] = None

    assert render_summary(verdict) == (
        "# eb-perf run 00000000-0000-4000-8000-000000000001\n"
        "\n"
        "Profile: validation. Verdict: FAIL.\n"
        "\n"
        "## Phase 1: fan-out (fan-out) - FAIL\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| consumers.ended | fail | group 0 ended stream_error: a\\|b; group 1 ended deadline |\n"
        "\n"
        "Acked events: 150. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 300. Foreign events: 0. "
        "Publish rate: 150.1 events/s. Delivery rate: 300.2 events/s. End-to-end latency: n/a.\n"
    )


def test_a_verdict_without_rates_says_n_a():
    verdict = json.loads(json.dumps(FAILING))
    verdict["phases"][0]["stats"]["publish_events_per_s"] = None
    verdict["phases"][0]["stats"]["delivery_events_per_s"] = None

    assert render_summary(verdict).splitlines()[-1] == (
        "Acked events: 150. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 300. Foreign events: 0. "
        "Publish rate: n/a. Delivery rate: n/a. "
        "End-to-end latency: 1.0 / 1.5 / 2.0 ms over 2 events."
    )


def test_write_summary_writes_the_text_as_summary_md(tmp_path):
    write_summary("# eb-perf run x\n", tmp_path)

    assert (tmp_path / "summary.md").read_text() == "# eb-perf run x\n"


def test_report_writes_the_summary_of_the_saved_verdict(tmp_path, capsys):
    (tmp_path / "verdict.json").write_text(json.dumps(FAILING, indent=2) + "\n")

    code = perf.main(["report", str(tmp_path)], unused_env())

    captured = capsys.readouterr()
    assert code == 0
    assert captured.out == f"{tmp_path / 'summary.md'}\n"
    assert captured.err == ""
    assert (tmp_path / "summary.md").read_text() == render_summary(FAILING)


def test_report_refuses_a_run_dir_without_a_verdict(tmp_path, capsys):
    code = perf.main(["report", str(tmp_path)], unused_env())

    captured = capsys.readouterr()
    assert code == 2
    assert captured.out == ""
    assert captured.err == f"report refused: no verdict.json in {tmp_path}\n"
    assert not (tmp_path / "summary.md").exists()
    assert sorted(path.name for path in Path(tmp_path).iterdir()) == []


def test_a_summary_with_a_newline_stays_on_one_table_row():
    verdict = json.loads(json.dumps(FAILING))
    verdict["phases"][0]["checks"][0]["summary"] = "stream_error: a\nb\r\nc|d"

    assert render_summary(verdict) == (
        "# eb-perf run 00000000-0000-4000-8000-000000000001\n"
        "\n"
        "Profile: validation. Verdict: FAIL.\n"
        "\n"
        "## Phase 1: fan-out (fan-out) - FAIL\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| consumers.ended | fail | stream_error: a b c\\|d |\n"
        "\n"
        "Acked events: 150. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 300. Foreign events: 0. "
        "Publish rate: 150.1 events/s. Delivery rate: 300.2 events/s. "
        "End-to-end latency: 1.0 / 1.5 / 2.0 ms over 2 events.\n"
    )


def test_a_summary_with_a_lone_carriage_return_stays_on_one_table_row():
    verdict = json.loads(json.dumps(FAILING))
    verdict["phases"][0]["checks"][0]["summary"] = "stream_error: a\rb"

    assert render_summary(verdict) == (
        "# eb-perf run 00000000-0000-4000-8000-000000000001\n"
        "\n"
        "Profile: validation. Verdict: FAIL.\n"
        "\n"
        "## Phase 1: fan-out (fan-out) - FAIL\n"
        "\n"
        "| Check | Status | Summary |\n"
        "|---|---|---|\n"
        "| consumers.ended | fail | stream_error: a b |\n"
        "\n"
        "Acked events: 150. Unknown: 0. Rejected requests: 0. Late sends: 0. "
        "Delivered events: 300. Foreign events: 0. "
        "Publish rate: 150.1 events/s. Delivery rate: 300.2 events/s. "
        "End-to-end latency: 1.0 / 1.5 / 2.0 ms over 2 events.\n"
    )
