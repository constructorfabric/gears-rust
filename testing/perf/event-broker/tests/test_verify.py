import copy
import json
from pathlib import Path

import pytest
import yaml

import perf
from fakes import FakeClock, FakeCommands, FakeHttp
from runner.env import StackEnv
from runner.verify import VerifyError, verify_run, write_verdict

SUITE = Path(__file__).resolve().parents[1]
GOLDEN = SUITE / "tests" / "golden" / "validation"
RUN_ID = "00000000-0000-4000-8000-000000000001"
T1 = "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1"
T2 = "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1"
TENANTS = ["00000000-0000-4000-8000-0000000000a1", "00000000-0000-4000-8000-0000000000a2"]
TOPICS = [
    {
        "id": T1,
        "event_types": [
            {
                "id": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
                "shape": "flat",
                "params": {"fields": 10},
                "weight": 1,
                "body": {"distribution": "fixed", "bytes": 512},
            }
        ],
    },
    {
        "id": T2,
        "event_types": [
            {
                "id": "gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
                "shape": "flat",
                "params": {"fields": 10},
                "weight": 1,
                "body": {"distribution": "fixed", "bytes": 512},
            }
        ],
    },
]
PHASE_0 = {
    "run_id": RUN_ID,
    "phase": {"index": 0, "name": "publish", "scenario": "ingest-throughput"},
    "broker_url": "http://eb-standalone-1:8081",
    "consumers_start_at_unix_ns": 1_000_000_000,
    "start_at_unix_ns": 1_000_000_000,
    "end_at_unix_ns": 2_000_000_000,
    "drain_deadline_unix_ns": 3_000_000_000,
    "quiet_period_ms": 5000,
    "request_timeout_ms": 10000,
    "partition_key": "tenant_id",
    "tenants": TENANTS,
    "batch": {"max_size": 100, "max_payload_bytes": 1048576},
    "encoding": "text",
    "topics": TOPICS,
    "producers": {
        "count": 2,
        "keys": 2,
        "mode": "stateless",
        "batch_size": 1,
        "rate": {"kind": "closed", "events_per_second": None, "profile": None},
        "topics": [0, 1],
    },
    "consumers": None,
    "prefill": None,
}
PHASE_1 = {
    "run_id": RUN_ID,
    "phase": {"index": 1, "name": "fan-out", "scenario": "fan-out"},
    "broker_url": "http://eb-standalone-1:8081",
    "consumers_start_at_unix_ns": 3_000_000_000,
    "start_at_unix_ns": 4_000_000_000,
    "end_at_unix_ns": 5_000_000_000,
    "drain_deadline_unix_ns": 6_000_000_000,
    "quiet_period_ms": 5000,
    "request_timeout_ms": 10000,
    "partition_key": "tenant_id",
    "tenants": TENANTS,
    "batch": {"max_size": 100, "max_payload_bytes": 1048576},
    "encoding": "text",
    "topics": TOPICS,
    "producers": {
        "count": 2,
        "keys": 2,
        "mode": "stateless",
        "batch_size": 16,
        "rate": {"kind": "open", "events_per_second": 150, "profile": None},
        "topics": [0, 1],
    },
    "consumers": {
        "groups": 2,
        "members_per_group": 1,
        "transport": "multipart",
        "start": "latest",
        "ownership": "entire_tenant",
        "topics": [0, 1],
    },
    "prefill": None,
}
REPORT_0 = {
    "run_id": RUN_ID,
    "phase": 0,
    "replica": 0,
    "replicas": 1,
    "producers": [
        {
            "label": "ph0p0",
            "topic": T1,
            "keys": [TENANTS[0], TENANTS[1]],
            "requests": 200,
            "sent_events": 200,
            "acked": [[1, 200]],
            "unknown": [],
            "errors": {},
            "late_sends": 0,
            "max_lag_ns": 0,
            "first_send_unix_ns": 1_000_000_100,
            "last_ack_unix_ns": 1_900_000_000,
        },
        {
            "label": "ph0p1",
            "topic": T2,
            "keys": [TENANTS[1], TENANTS[0]],
            "requests": 180,
            "sent_events": 180,
            "acked": [[1, 180]],
            "unknown": [],
            "errors": {},
            "late_sends": 0,
            "max_lag_ns": 0,
            "first_send_unix_ns": 1_000_000_200,
            "last_ack_unix_ns": 1_950_000_000,
        },
    ],
    "consumers": [],
}
REPORT_1 = {
    "run_id": RUN_ID,
    "phase": 1,
    "replica": 0,
    "replicas": 1,
    "producers": [
        {
            "label": "ph1p0",
            "topic": T1,
            "keys": [TENANTS[0], TENANTS[1]],
            "requests": 7,
            "sent_events": 100,
            "acked": [[1, 100]],
            "unknown": [],
            "errors": {},
            "late_sends": 3,
            "max_lag_ns": 2_000_000,
            "first_send_unix_ns": 4_000_000_100,
            "last_ack_unix_ns": 4_900_000_000,
        },
        {
            "label": "ph1p1",
            "topic": T2,
            "keys": [TENANTS[1], TENANTS[0]],
            "requests": 4,
            "sent_events": 50,
            "acked": [[1, 50]],
            "unknown": [],
            "errors": {},
            "late_sends": 0,
            "max_lag_ns": 0,
            "first_send_unix_ns": 4_000_000_200,
            "last_ack_unix_ns": 4_800_000_000,
        },
    ],
    "consumers": [
        {
            "group": 0,
            "group_id": "00000000-0000-4000-8000-0000000000c0",
            "subscription_id": "00000000-0000-4000-8000-0000000000d0",
            "assigned": [[T1, 0], [T1, 1], [T2, 0], [T2, 1]],
            "events": 150,
            "foreign": 0,
            "duplicates": 0,
            "received": {"ph1p0": [[1, 100]], "ph1p1": [[1, 50]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 150, "min": 1_000_000, "max": 9_000_000, "sum": 450_000_000},
            "drained": True,
            "ended": "quiet",
            "leave_error": None,
            "first_event_unix_ns": 4_000_001_000,
            "last_event_unix_ns": 4_901_000_000,
        },
        {
            "group": 1,
            "group_id": "00000000-0000-4000-8000-0000000000c1",
            "subscription_id": "00000000-0000-4000-8000-0000000000d1",
            "assigned": [[T1, 0], [T1, 1], [T2, 0], [T2, 1]],
            "events": 150,
            "foreign": 0,
            "duplicates": 0,
            "received": {"ph1p0": [[1, 100]], "ph1p1": [[1, 50]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 150, "min": 2_000_000, "max": 8_000_000, "sum": 600_000_000},
            "drained": True,
            "ended": "quiet",
            "leave_error": None,
            "first_event_unix_ns": 4_000_002_000,
            "last_event_unix_ns": 4_902_000_000,
        },
    ],
}
EXITED_0 = [{"replica": 0, "exit_code": 0}]
AUTH_EVIDENCE = {
    "policy": {
        "worker": {"allow": True, "deny": False},
        "user": {"allow": True, "deny": False},
    },
    "broker": {"unauthorized": 401},
}
AUTH_SKIPPED_CHECKS = [
    {
        "id": check_id,
        "status": "skipped",
        "summary": "no preflight auth evidence",
        "examples": [],
    }
    for check_id in ("policy.evaluate_allow", "policy.evaluate_deny", "broker.auth_401")
]
UNAUTHORIZED_PASS = {
    "id": "broker.auth_401_in_window",
    "status": "pass",
    "summary": "no publish request was refused with a 403 or lost to a failed token mint",
    "examples": [],
}
ACCEPTED_PASS = {
    "id": "producers.accepted",
    "status": "pass",
    "summary": "no producer reported a failed publish request",
    "examples": [],
}
RATE_CLOSED = {
    "id": "producers.rate",
    "status": "skipped",
    "summary": "closed rate",
    "examples": [],
}
PASSING_PHASE_1_CHECKS = [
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
    ACCEPTED_PASS,
    {
        "id": "producers.rate",
        "status": "pass",
        "summary": "acked 150 of 150 planned events (150 ev/s for 1s)",
        "examples": [],
    },
    {
        "id": "completeness",
        "status": "pass",
        "summary": "2 groups received all 150 acked events",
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
        "summary": "all 2 groups ended quiet",
        "examples": [],
    },
    *AUTH_SKIPPED_CHECKS,
    UNAUTHORIZED_PASS,
]
NO_CONSUMER_PHASE_0_CHECKS = [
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
    ACCEPTED_PASS,
    RATE_CLOSED,
    {"id": "completeness", "status": "skipped", "summary": "no consumers", "examples": []},
    {"id": "phantoms", "status": "skipped", "summary": "no consumers", "examples": []},
    {"id": "partition_order", "status": "skipped", "summary": "no consumers", "examples": []},
    {"id": "key_order", "status": "skipped", "summary": "no consumers", "examples": []},
    {"id": "duplicates", "status": "skipped", "summary": "no consumers", "examples": []},
    {"id": "consumers.ended", "status": "skipped", "summary": "no consumers", "examples": []},
    *AUTH_SKIPPED_CHECKS,
    UNAUTHORIZED_PASS,
]


# Plumbing: a run directory written from literal documents, and lookups into a verdict.


def write_run(tmp_path: Path, phases: list[tuple], replicas: int = 1) -> Path:
    """Writes a run dir; each phase is (phase file, loadgens.json entries, {replica: report}).
    A phase file of `None` is left out, and a report given as a `str` is written verbatim."""
    run_dir = tmp_path / "run"
    (run_dir / "phases").mkdir(parents=True)
    profile = yaml.safe_load((GOLDEN / "profile.resolved.yaml").read_text())
    profile["topology"]["loadgen"]["replicas"] = replicas
    (run_dir / "profile.resolved.yaml").write_text(yaml.safe_dump(profile, sort_keys=False))
    for index, (phase, loadgens, reports) in enumerate(phases):
        if phase is not None:
            (run_dir / "phases" / f"phase-{index}.json").write_text(json.dumps(phase))
        phase_dir = run_dir / "phases" / f"phase-{index}"
        phase_dir.mkdir()
        (phase_dir / "loadgens.json").write_text(
            loadgens if isinstance(loadgens, str) else json.dumps(loadgens)
        )
        for replica, report in reports.items():
            (phase_dir / f"loadgen-{replica}.report.json").write_text(
                report if isinstance(report, str) else json.dumps(report)
            )
    return run_dir


def clean_phases() -> list[tuple]:
    return [
        (copy.deepcopy(PHASE_0), copy.deepcopy(EXITED_0), {0: copy.deepcopy(REPORT_0)}),
        (copy.deepcopy(PHASE_1), copy.deepcopy(EXITED_0), {0: copy.deepcopy(REPORT_1)}),
    ]


def only_mine_phases() -> list[tuple]:
    """Phase 1 as r11 ran it: 4 producers, 8 groups, each group reading only its mirror."""
    phases = clean_phases()
    phases[1][0]["end_at_unix_ns"] = 39_000_000_000
    phases[1][0]["drain_deadline_unix_ns"] = 40_000_000_000
    phases[1][0]["producers"]["count"] = 4
    phases[1][0]["consumers"]["groups"] = 8
    phases[1][0]["consumers"]["ownership"] = "only_mine"
    phases[1][2][0]["producers"] = [
        {
            "label": f"ph1p{p}",
            "topic": T1,
            "keys": [TENANTS[0], TENANTS[1]],
            "requests": 1328,
            "sent_events": 1328,
            "acked": [[1, 1328]],
            "unknown": [],
            "errors": {},
            "late_sends": 0,
            "max_lag_ns": 0,
            "first_send_unix_ns": 4_000_000_100,
            "last_ack_unix_ns": 4_900_000_000,
        }
        for p in range(4)
    ]
    phases[1][2][0]["consumers"] = [
        {
            "group": group,
            "group_id": f"00000000-0000-4000-8000-0000000000d{group}",
            "subscription_id": f"00000000-0000-4000-8000-0000000000e{group}",
            "assigned": [[T1, 0], [T1, 1]],
            "events": 1328,
            "foreign": 0,
            "duplicates": 0,
            "received": {f"ph1p{group % 4}": [[1, 1328]]},
            "partition_order": {"violations": 0, "examples": []},
            "key_order": {"violations": 0, "examples": []},
            "e2e_ns": {"count": 1328, "min": 1_000_000, "max": 9_000_000, "sum": 6_640_000_000},
            "drained": True,
            "ended": "quiet",
            "leave_error": None,
            "first_event_unix_ns": 4_000_001_000,
            "last_event_unix_ns": 4_901_000_000,
        }
        for group in range(8)
    ]
    return phases


def check(verdict: dict, phase: int, check_id: str) -> dict:
    [found] = [c for c in verdict["phases"][phase]["checks"] if c["id"] == check_id]
    return found


def phase_verdicts(verdict: dict) -> list[str]:
    return [verdict["verdict"]] + [phase["verdict"] for phase in verdict["phases"]]


def refusal(run_dir: Path) -> str:
    with pytest.raises(VerifyError) as refused:
        verify_run(run_dir)
    return str(refused.value)


# A clean run.


def test_a_clean_run_passes_all_fourteen_checks_and_reports_both_rates(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())

    verdict = verify_run(run_dir)

    assert verdict == {
        "run_id": RUN_ID,
        "profile": "validation",
        "verdict": "pass",
        "phases": [
            {
                "index": 0,
                "name": "publish",
                "scenario": "ingest-throughput",
                "verdict": "pass",
                "checks": NO_CONSUMER_PHASE_0_CHECKS,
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
                "checks": PASSING_PHASE_1_CHECKS,
                "stats": {
                    "acked_events": 150,
                    "unknown_events": 0,
                    "rejected_requests": 0,
                    "late_sends": 3,
                    "delivered_events": 300,
                    "foreign_events": 0,
                    "publish_events_per_s": 166.7,
                    "delivery_events_per_s": 332.6,
                    "e2e_ms": {"count": 300, "min": 1.0, "max": 9.0, "mean": 3.5},
                },
            },
        ],
    }


def test_write_verdict_writes_indented_json_with_a_trailing_newline(tmp_path):
    verdict = {"run_id": RUN_ID, "profile": "validation", "verdict": "pass", "phases": []}

    write_verdict(verdict, tmp_path)

    assert (tmp_path / "verdict.json").read_text() == (
        "{\n"
        '  "run_id": "00000000-0000-4000-8000-000000000001",\n'
        '  "profile": "validation",\n'
        '  "verdict": "pass",\n'
        '  "phases": []\n'
        "}\n"
    )


# Completeness and phantoms.


def test_a_missing_acked_range_fails_completeness(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["consumers"][1]["received"]["ph1p0"] = [[1, 39], [43, 100]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "fail",
        "summary": "1 of 2 groups miss 3 acked events",
        "examples": [{"group": 1, "producer": "ph1p0", "missing_events": 3, "missing": [[40, 42]]}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_missing_ranges_stop_at_ten_per_example(tmp_path):
    phases = clean_phases()
    received = [[1, 1], [3, 3], [5, 5], [7, 7], [9, 9], [11, 11], [13, 13], [15, 15], [17, 17]]
    received += [[19, 19], [21, 21], [23, 100]]
    phases[1][2][0]["consumers"][1]["received"]["ph1p0"] = received
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "fail",
        "summary": "1 of 2 groups miss 11 acked events",
        "examples": [
            {
                "group": 1,
                "producer": "ph1p0",
                "missing_events": 11,
                "missing": [
                    [2, 2],
                    [4, 4],
                    [6, 6],
                    [8, 8],
                    [10, 10],
                    [12, 12],
                    [14, 14],
                    [16, 16],
                    [18, 18],
                    [20, 20],
                ],
            }
        ],
    }


def test_an_unknown_seq_that_was_not_delivered_is_not_missing(tmp_path):
    phases = clean_phases()
    producer = phases[1][2][0]["producers"][0]
    producer["sent_events"] = 101
    producer["unknown"] = [[101, 101]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "pass",
        "summary": "2 groups received all 150 acked events",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_an_unknown_seq_that_was_delivered_is_not_a_phantom(tmp_path):
    phases = clean_phases()
    producer = phases[1][2][0]["producers"][0]
    producer["sent_events"] = 102
    producer["unknown"] = [[101, 102]]
    phases[1][2][0]["consumers"][0]["received"]["ph1p0"] = [[1, 102]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "phantoms") == {
        "id": "phantoms",
        "status": "pass",
        "summary": "no delivered event outside acked or unknown",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_a_delivered_seq_never_acked_is_a_phantom(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["consumers"][0]["received"]["ph1p1"] = [[1, 52]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "phantoms") == {
        "id": "phantoms",
        "status": "fail",
        "summary": "2 delivered events were neither acked nor unknown",
        "examples": [{"group": 0, "producer": "ph1p1", "phantom_events": 2, "phantom": [[51, 52]]}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_phantom_ranges_stop_at_ten_per_example(tmp_path):
    phases = clean_phases()
    received = [[1, 50], [52, 52], [54, 54], [56, 56], [58, 58], [60, 60], [62, 62], [64, 64]]
    received += [[66, 66], [68, 68], [70, 70], [72, 72]]
    phases[1][2][0]["consumers"][0]["received"]["ph1p1"] = received
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "phantoms") == {
        "id": "phantoms",
        "status": "fail",
        "summary": "11 delivered events were neither acked nor unknown",
        "examples": [
            {
                "group": 0,
                "producer": "ph1p1",
                "phantom_events": 11,
                "phantom": [
                    [52, 52],
                    [54, 54],
                    [56, 56],
                    [58, 58],
                    [60, 60],
                    [62, 62],
                    [64, 64],
                    [66, 66],
                    [68, 68],
                    [70, 70],
                ],
            }
        ],
    }


def test_a_producer_on_a_topic_no_group_consumes_is_not_expected_at_the_groups(tmp_path):
    phases = clean_phases()
    phases[1][0]["consumers"]["topics"] = [0]
    for consumer in phases[1][2][0]["consumers"]:
        consumer["received"] = {"ph1p0": [[1, 100]]}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "pass",
        "summary": "2 groups received all 100 acked events",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_phantom_examples_follow_producer_index_order(tmp_path):
    phases = clean_phases()
    phases[1][0]["producers"]["count"] = 11
    # The loadgen writes `received` from a BTreeMap, so ph1p10 comes before ph1p2.
    phases[1][2][0]["consumers"][0]["received"] = {
        "ph1p0": [[1, 100]],
        "ph1p1": [[1, 50]],
        "ph1p10": [[1, 1]],
        "ph1p2": [[1, 1]],
    }
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "phantoms") == {
        "id": "phantoms",
        "status": "fail",
        "summary": "2 delivered events were neither acked nor unknown",
        "examples": [
            {"group": 0, "producer": "ph1p2", "phantom_events": 1, "phantom": [[1, 1]]},
            {"group": 0, "producer": "ph1p10", "phantom_events": 1, "phantom": [[1, 1]]},
        ],
    }


# Order and duplicates.


def test_a_duplicate_fails_the_duplicates_check(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["consumers"][0]["duplicates"] = 3
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "duplicates") == {
        "id": "duplicates",
        "status": "fail",
        "summary": (
            "3 duplicates (the thin loadgen records no rebalance windows, so any duplicate fails)"
        ),
        "examples": [{"group": 0, "duplicates": 3}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_key_order_violation_fails_key_order(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["consumers"][1]["key_order"] = {
        "violations": 1,
        "examples": [{"producer": "ph1p0", "key": TENANTS[0], "previous": 5, "seq": 4}],
    }
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "key_order") == {
        "id": "key_order",
        "status": "fail",
        "summary": "1 violations",
        "examples": [
            {"group": 1, "producer": "ph1p0", "key": TENANTS[0], "previous": 5, "seq": 4}
        ],
    }
    assert check(verdict, 1, "partition_order") == {
        "id": "partition_order",
        "status": "pass",
        "summary": "no violation",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_partition_order_violation_fails_partition_order(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["consumers"][0]["partition_order"] = {
        "violations": 2,
        "examples": [
            {"topic": T1, "partition": 3, "previous": 9, "sequence": 8},
            {"topic": T2, "partition": 0, "previous": 4, "sequence": 4},
        ],
    }
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "partition_order") == {
        "id": "partition_order",
        "status": "fail",
        "summary": "2 violations",
        "examples": [
            {"group": 0, "topic": T1, "partition": 3, "previous": 9, "sequence": 8},
            {"group": 0, "topic": T2, "partition": 0, "previous": 4, "sequence": 4},
        ],
    }
    assert check(verdict, 1, "key_order") == {
        "id": "key_order",
        "status": "pass",
        "summary": "no violation",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_order_examples_stop_at_ten_across_groups(tmp_path):
    phases = clean_phases()
    for consumer in phases[1][2][0]["consumers"]:
        group = consumer["group"]
        consumer["partition_order"] = {
            "violations": 6,
            "examples": [
                {"topic": T1, "partition": group, "previous": 100 + n, "sequence": n}
                for n in range(6)
            ],
        }
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "partition_order") == {
        "id": "partition_order",
        "status": "fail",
        "summary": "12 violations",
        "examples": [
            {"group": 0, "topic": T1, "partition": 0, "previous": 100, "sequence": 0},
            {"group": 0, "topic": T1, "partition": 0, "previous": 101, "sequence": 1},
            {"group": 0, "topic": T1, "partition": 0, "previous": 102, "sequence": 2},
            {"group": 0, "topic": T1, "partition": 0, "previous": 103, "sequence": 3},
            {"group": 0, "topic": T1, "partition": 0, "previous": 104, "sequence": 4},
            {"group": 0, "topic": T1, "partition": 0, "previous": 105, "sequence": 5},
            {"group": 1, "topic": T1, "partition": 1, "previous": 100, "sequence": 0},
            {"group": 1, "topic": T1, "partition": 1, "previous": 101, "sequence": 1},
            {"group": 1, "topic": T1, "partition": 1, "previous": 102, "sequence": 2},
            {"group": 1, "topic": T1, "partition": 1, "previous": 103, "sequence": 3},
        ],
    }


def test_the_id_partition_key_skips_key_order(tmp_path):
    phases = clean_phases()
    phases[1][0]["partition_key"] = "id"
    for consumer in phases[1][2][0]["consumers"]:
        consumer["key_order"] = "skipped"
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "key_order") == {
        "id": "key_order",
        "status": "skipped",
        "summary": "partition_key id: every event is its own key",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_groups_are_reported_in_group_order_across_replicas(tmp_path):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    empty_0 = {
        "run_id": RUN_ID,
        "phase": 0,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [],
    }
    phase_1 = copy.deepcopy(PHASE_1)
    phase_1["consumers"]["groups"] = 3
    replica_0 = copy.deepcopy(REPORT_1)
    replica_0["replicas"] = 2
    template = replica_0.pop("consumers")[0]
    groups = {}
    for group in [0, 1, 2]:
        consumer = copy.deepcopy(template)
        consumer["group"] = group
        consumer["partition_order"] = {
            "violations": 1,
            "examples": [{"topic": T1, "partition": group, "previous": 10 + group, "sequence": 1}],
        }
        consumer["duplicates"] = 1
        consumer["drained"] = False
        consumer["ended"] = "deadline"
        groups[group] = consumer
    replica_0["consumers"] = [groups[0], groups[2]]
    replica_1 = {
        "run_id": RUN_ID,
        "phase": 1,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [groups[1]],
    }
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [
        (copy.deepcopy(PHASE_0), exited, {0: report_0, 1: empty_0}),
        (phase_1, exited, {0: replica_0, 1: replica_1}),
    ]
    run_dir = write_run(tmp_path, phases, replicas=2)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "partition_order") == {
        "id": "partition_order",
        "status": "fail",
        "summary": "3 violations",
        "examples": [
            {"group": 0, "topic": T1, "partition": 0, "previous": 10, "sequence": 1},
            {"group": 1, "topic": T1, "partition": 1, "previous": 11, "sequence": 1},
            {"group": 2, "topic": T1, "partition": 2, "previous": 12, "sequence": 1},
        ],
    }
    assert check(verdict, 1, "duplicates") == {
        "id": "duplicates",
        "status": "fail",
        "summary": (
            "3 duplicates (the thin loadgen records no rebalance windows, so any duplicate fails)"
        ),
        "examples": [
            {"group": 0, "duplicates": 1},
            {"group": 1, "duplicates": 1},
            {"group": 2, "duplicates": 1},
        ],
    }
    assert check(verdict, 1, "consumers.ended") == {
        "id": "consumers.ended",
        "status": "fail",
        "summary": "group 0 ended deadline; group 1 ended deadline; group 2 ended deadline",
        "examples": [
            {"group": 0, "ended": "deadline"},
            {"group": 1, "ended": "deadline"},
            {"group": 2, "ended": "deadline"},
        ],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


# Loadgen exits and producer progress.


def test_an_interrupted_replica_fails_loadgen_exits(tmp_path):
    phases = clean_phases()
    phases[1][1][0]["exit_code"] = 130
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "loadgen.exits") == {
        "id": "loadgen.exits",
        "status": "fail",
        "summary": "replica 0: exit 130 (interrupted)",
        "examples": [{"replica": 0, "exit_code": 130, "report": True}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_replica_exiting_with_an_error_fails_loadgen_exits(tmp_path):
    phases = clean_phases()
    phases[1][1][0]["exit_code"] = 1
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "loadgen.exits") == {
        "id": "loadgen.exits",
        "status": "fail",
        "summary": "replica 0: exit 1",
        "examples": [{"replica": 0, "exit_code": 1, "report": True}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_missing_group_is_named_in_consumers_ended_beside_completeness(tmp_path):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    report_1 = copy.deepcopy(REPORT_1)
    report_1["replicas"] = 2
    del report_1["producers"][1]
    del report_1["consumers"][1]
    empty_0 = {
        "run_id": RUN_ID,
        "phase": 0,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [],
    }
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [
        (copy.deepcopy(PHASE_0), exited, {0: report_0, 1: empty_0}),
        (copy.deepcopy(PHASE_1), exited, {0: report_1}),
    ]
    run_dir = write_run(tmp_path, phases, replicas=2)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["checks"] == [
        {
            "id": "loadgen.exits",
            "status": "fail",
            "summary": "replica 1: no report",
            "examples": [{"replica": 1, "exit_code": 0, "report": False}],
        },
        {
            "id": "producers.progress",
            "status": "fail",
            "summary": "producers without acked events: ph1p1",
            "examples": [],
        },
        ACCEPTED_PASS,
        {
            "id": "producers.rate",
            "status": "fail",
            "summary": "acked 100 of 150 planned events (150 ev/s for 1s), below 95%",
            "examples": [],
        },
        {
            "id": "completeness",
            "status": "fail",
            "summary": "1 of 2 groups miss 100 acked events",
            "examples": [
                {"group": 1, "producer": "ph1p0", "missing_events": 100, "missing": [[1, 100]]}
            ],
        },
        {
            "id": "phantoms",
            "status": "fail",
            "summary": "50 delivered events were neither acked nor unknown",
            "examples": [
                {"group": 0, "producer": "ph1p1", "phantom_events": 50, "phantom": [[1, 50]]}
            ],
        },
        {"id": "partition_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "key_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "duplicates", "status": "pass", "summary": "none", "examples": []},
        {
            "id": "consumers.ended",
            "status": "fail",
            "summary": "group 1: no report",
            "examples": [{"group": 1, "ended": None}],
        },
        *AUTH_SKIPPED_CHECKS,
        UNAUTHORIZED_PASS,
    ]
    assert check(verdict, 0, "loadgen.exits") == {
        "id": "loadgen.exits",
        "status": "pass",
        "summary": "all 2 replicas exited 0 with a report",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_replica_missing_from_loadgens_json_counts_as_no_report(tmp_path):
    phases = clean_phases()
    phases[1] = (phases[1][0], [], phases[1][2])
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "loadgen.exits") == {
        "id": "loadgen.exits",
        "status": "fail",
        "summary": "replica 0: no report",
        "examples": [{"replica": 0, "exit_code": None, "report": False}],
    }
    assert check(verdict, 1, "producers.progress") == {
        "id": "producers.progress",
        "status": "fail",
        "summary": "producers without acked events: ph1p0, ph1p1",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_producer_with_nothing_acked_fails_progress(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["producers"][1] = {
        "label": "ph1p1",
        "topic": T2,
        "keys": [TENANTS[1], TENANTS[0]],
        "requests": 4,
        "sent_events": 0,
        "acked": [],
        "unknown": [],
        "errors": {"RateLimited": 4},
        "late_sends": 0,
        "max_lag_ns": 0,
        "first_send_unix_ns": None,
        "last_ack_unix_ns": None,
    }
    for consumer in phases[1][2][0]["consumers"]:
        consumer["received"] = {"ph1p0": [[1, 100]]}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "producers.progress") == {
        "id": "producers.progress",
        "status": "fail",
        "summary": "producers without acked events: ph1p1",
        "examples": [],
    }
    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "pass",
        "summary": "2 groups received all 100 acked events",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


# Consumer endings and phases without a role.


@pytest.mark.parametrize("ended", ["deadline", "stream_closed", "terminal: rebalanced"])
def test_a_group_ending_on_the_deadline_fails_consumers_ended(tmp_path, ended):
    phases = clean_phases()
    phases[1][2][0]["consumers"][1]["ended"] = ended
    phases[1][2][0]["consumers"][1]["drained"] = False
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "consumers.ended") == {
        "id": "consumers.ended",
        "status": "fail",
        "summary": f"group 1 ended {ended}",
        "examples": [{"group": 1, "ended": ended}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_a_phase_without_consumers_skips_the_consumer_checks(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())

    verdict = verify_run(run_dir)

    assert verdict["phases"][0]["checks"] == [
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
        ACCEPTED_PASS,
        RATE_CLOSED,
        {"id": "completeness", "status": "skipped", "summary": "no consumers", "examples": []},
        {"id": "phantoms", "status": "skipped", "summary": "no consumers", "examples": []},
        {"id": "partition_order", "status": "skipped", "summary": "no consumers", "examples": []},
        {"id": "key_order", "status": "skipped", "summary": "no consumers", "examples": []},
        {"id": "duplicates", "status": "skipped", "summary": "no consumers", "examples": []},
        {"id": "consumers.ended", "status": "skipped", "summary": "no consumers", "examples": []},
        *AUTH_SKIPPED_CHECKS,
        UNAUTHORIZED_PASS,
    ]


def test_a_phase_without_producers_skips_the_producer_checks(tmp_path):
    phases = clean_phases()
    phases[1][0]["producers"] = None
    report = phases[1][2][0]
    report["producers"] = []
    for consumer in report["consumers"]:
        consumer["events"] = 0
        consumer["received"] = {}
        consumer["e2e_ns"] = {"count": 0, "min": 0, "max": 0, "sum": 0}
        consumer["first_event_unix_ns"] = None
        consumer["last_event_unix_ns"] = None
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["checks"] == [
        {
            "id": "loadgen.exits",
            "status": "pass",
            "summary": "all 1 replicas exited 0 with a report",
            "examples": [],
        },
        {
            "id": "producers.progress",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {
            "id": "producers.accepted",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {
            "id": "producers.rate",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {"id": "completeness", "status": "skipped", "summary": "no producers", "examples": []},
        {"id": "phantoms", "status": "skipped", "summary": "no producers", "examples": []},
        {"id": "partition_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "key_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "duplicates", "status": "pass", "summary": "none", "examples": []},
        {
            "id": "consumers.ended",
            "status": "pass",
            "summary": "all 2 groups ended quiet",
            "examples": [],
        },
        *AUTH_SKIPPED_CHECKS,
        {
            "id": "broker.auth_401_in_window",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
    ]
    assert verdict["phases"][1]["stats"]["e2e_ms"] is None
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_a_missing_group_fails_consumers_ended_when_completeness_is_skipped(tmp_path):
    phases = clean_phases()
    phases[1][0]["producers"] = None
    report = phases[1][2][0]
    report["producers"] = []
    del report["consumers"][1]
    consumer = report["consumers"][0]
    consumer["events"] = 0
    consumer["received"] = {}
    consumer["e2e_ns"] = {"count": 0, "min": 0, "max": 0, "sum": 0}
    consumer["first_event_unix_ns"] = None
    consumer["last_event_unix_ns"] = None
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["checks"] == [
        {
            "id": "loadgen.exits",
            "status": "pass",
            "summary": "all 1 replicas exited 0 with a report",
            "examples": [],
        },
        {
            "id": "producers.progress",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {
            "id": "producers.accepted",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {
            "id": "producers.rate",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
        {"id": "completeness", "status": "skipped", "summary": "no producers", "examples": []},
        {"id": "phantoms", "status": "skipped", "summary": "no producers", "examples": []},
        {"id": "partition_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "key_order", "status": "pass", "summary": "no violation", "examples": []},
        {"id": "duplicates", "status": "pass", "summary": "none", "examples": []},
        {
            "id": "consumers.ended",
            "status": "fail",
            "summary": "group 1: no report",
            "examples": [{"group": 1, "ended": None}],
        },
        *AUTH_SKIPPED_CHECKS,
        {
            "id": "broker.auth_401_in_window",
            "status": "skipped",
            "summary": "no producers",
            "examples": [],
        },
    ]
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_the_auth_canary_checks_pass_on_the_preflight_evidence(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "auth.resolved.json").write_text(json.dumps(AUTH_EVIDENCE, indent=2) + "\n")

    verdict = verify_run(run_dir)

    assert verdict["phases"][0]["checks"][-4:] == [
        {
            "id": "policy.evaluate_allow",
            "status": "pass",
            "summary": "the worker and user allow probes were allowed",
            "examples": [],
        },
        {
            "id": "policy.evaluate_deny",
            "status": "pass",
            "summary": "the worker and user deny probes were denied",
            "examples": [],
        },
        {
            "id": "broker.auth_401",
            "status": "pass",
            "summary": "a publish without a bearer was refused with 401",
            "examples": [],
        },
        {
            "id": "broker.auth_401_in_window",
            "status": "pass",
            "summary": "no publish request was refused with a 403 or lost to a failed token mint",
            "examples": [],
        },
    ]
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_a_denied_allow_probe_fails_the_allow_check(tmp_path):
    evidence = copy.deepcopy(AUTH_EVIDENCE)
    evidence["policy"]["worker"]["allow"] = False
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "auth.resolved.json").write_text(json.dumps(evidence, indent=2) + "\n")

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "policy.evaluate_allow") == {
        "id": "policy.evaluate_allow",
        "status": "fail",
        "summary": "allow probes denied: worker",
        "examples": [{"class": "worker", "allow": False}],
    }
    assert phase_verdicts(verdict) == ["fail", "fail", "fail"]


def test_an_allowed_deny_probe_fails_the_deny_check(tmp_path):
    evidence = copy.deepcopy(AUTH_EVIDENCE)
    evidence["policy"]["user"]["deny"] = True
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "auth.resolved.json").write_text(json.dumps(evidence, indent=2) + "\n")

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "policy.evaluate_deny") == {
        "id": "policy.evaluate_deny",
        "status": "fail",
        "summary": "deny probes allowed: user",
        "examples": [{"class": "user", "deny": True}],
    }
    assert phase_verdicts(verdict) == ["fail", "fail", "fail"]


def test_a_canary_that_was_not_a_401_fails_the_broker_check(tmp_path):
    evidence = copy.deepcopy(AUTH_EVIDENCE)
    evidence["broker"]["unauthorized"] = 200
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "auth.resolved.json").write_text(json.dumps(evidence, indent=2) + "\n")

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "broker.auth_401") == {
        "id": "broker.auth_401",
        "status": "fail",
        "summary": "a publish without a bearer answered 200, expected 401",
        "examples": [{"status": 200}],
    }
    assert phase_verdicts(verdict) == ["fail", "fail", "fail"]


def test_an_unauthorized_publish_fails_the_in_window_check(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["producers"][0]["errors"] = {"Unauthorized": 3}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "broker.auth_401_in_window") == {
        "id": "broker.auth_401_in_window",
        "status": "fail",
        "summary": "3 publish requests were refused as unauthorized"
        " (403 or a failed token mint)",
        "examples": [{"producer": "ph1p0", "unauthorized": 3}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


def test_requests_failed_as_other_pass_the_in_window_check_and_fail_accepted(tmp_path):
    """The SDK reads a 401 back as `Other`, so its count cannot fail the in-window check."""
    phases = clean_phases()
    phases[1][2][0]["producers"][0]["errors"] = {"Other": 3}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "broker.auth_401_in_window") == {
        "id": "broker.auth_401_in_window",
        "status": "pass",
        "summary": "no publish request was refused with a 403 or lost to a failed token mint",
        "examples": [],
    }
    assert check(verdict, 1, "producers.accepted") == {
        "id": "producers.accepted",
        "status": "fail",
        "summary": "publish requests not accepted: 3 (Other 3)",
        "examples": [{"producer": "ph1p0", "errors": {"Other": 3}}],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


# The planned load.


def open_phase_0(planned_events: int, acked: list) -> list[tuple]:
    """Phase 0 at an open rate of 10 ev/s over the seconds that plan `planned_events`, with
    `acked` as the ranges of its first producer and ten acked events of its second."""
    phases = clean_phases()
    phase, _, reports = phases[0]
    phase["producers"]["rate"] = {"kind": "open", "events_per_second": 10, "profile": None}
    phase["end_at_unix_ns"] = phase["start_at_unix_ns"] + planned_events * 100_000_000
    reports[0]["producers"][0]["acked"] = acked
    reports[0]["producers"][1]["acked"] = [[1, 10]]
    return phases


def test_a_phase_with_most_requests_refused_fails_accepted_and_rate(tmp_path):
    phases = clean_phases()
    phase, _, reports = phases[0]
    phase["producers"]["rate"] = {"kind": "open", "events_per_second": 150, "profile": None}
    phase["end_at_unix_ns"] = phase["start_at_unix_ns"] + 35_000_000_000
    for producer in reports[0]["producers"]:
        producer["requests"] = 2625
        producer["sent_events"] = 2625
        producer["acked"] = [[1, 1]]
        producer["errors"] = {"RateLimited": 2624}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert phase_verdicts(verdict) == ["fail", "fail", "pass"]
    assert check(verdict, 0, "producers.progress")["status"] == "pass"
    assert check(verdict, 0, "producers.accepted") == {
        "id": "producers.accepted",
        "status": "fail",
        "summary": "publish requests not accepted: 5248 (RateLimited 5248)",
        "examples": [
            {"producer": "ph0p0", "errors": {"RateLimited": 2624}},
            {"producer": "ph0p1", "errors": {"RateLimited": 2624}},
        ],
    }
    assert check(verdict, 0, "producers.rate") == {
        "id": "producers.rate",
        "status": "fail",
        "summary": "acked 2 of 5250 planned events (150 ev/s for 35s), below 95%",
        "examples": [],
    }


@pytest.mark.parametrize("error", ["RateLimited", "timeout", "Transport", "Unauthorized", "Other"])
def test_one_failed_request_in_a_phase_that_keeps_its_rate_fails_accepted(tmp_path, error):
    phases = clean_phases()
    phases[1][2][0]["producers"][1]["errors"] = {error: 1}
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]
    assert check(verdict, 1, "producers.accepted") == {
        "id": "producers.accepted",
        "status": "fail",
        "summary": f"publish requests not accepted: 1 ({error} 1)",
        "examples": [{"producer": "ph1p1", "errors": {error: 1}}],
    }
    assert check(verdict, 1, "producers.rate")["status"] == "pass"
    failed = [c["id"] for c in verdict["phases"][1]["checks"] if c["status"] == "fail"]
    in_window = ["broker.auth_401_in_window"] if error == "Unauthorized" else []
    assert failed == ["producers.accepted", *in_window]


def test_exactly_95_percent_of_the_planned_events_passes_the_rate_check(tmp_path):
    run_dir = write_run(tmp_path, open_phase_0(200, [[1, 180]]))

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "producers.rate") == {
        "id": "producers.rate",
        "status": "pass",
        "summary": "acked 190 of 200 planned events (10 ev/s for 20s)",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["pass", "pass", "pass"]


def test_one_event_below_95_percent_fails_the_rate_check(tmp_path):
    run_dir = write_run(tmp_path, open_phase_0(200, [[1, 179]]))

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "producers.rate") == {
        "id": "producers.rate",
        "status": "fail",
        "summary": "acked 189 of 200 planned events (10 ev/s for 20s), below 95%",
        "examples": [],
    }
    assert phase_verdicts(verdict) == ["fail", "fail", "pass"]


def test_a_window_with_a_fraction_of_a_second_is_planned_exactly(tmp_path):
    run_dir = write_run(tmp_path, open_phase_0(205, [[1, 185]]))

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "producers.rate") == {
        "id": "producers.rate",
        "status": "pass",
        "summary": "acked 195 of 205 planned events (10 ev/s for 20.5s)",
        "examples": [],
    }


@pytest.mark.parametrize("events_per_second", [None, 2000])
def test_a_closed_rate_phase_skips_the_rate_check(tmp_path, events_per_second):
    phases = clean_phases()
    phases[0][0]["producers"]["rate"]["events_per_second"] = events_per_second
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 0, "producers.rate") == RATE_CLOSED


# Stats.


def test_the_rates_are_null_without_an_ack_and_without_a_delivery(tmp_path):
    phases = clean_phases()
    report = phases[1][2][0]
    for producer in report["producers"]:
        producer["acked"] = []
        producer["last_ack_unix_ns"] = None
    for consumer in report["consumers"]:
        consumer["events"] = 0
        consumer["received"] = {}
        consumer["e2e_ns"] = {"count": 0, "min": 0, "max": 0, "sum": 0}
        consumer["first_event_unix_ns"] = None
        consumer["last_event_unix_ns"] = None
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["stats"] == {
        "acked_events": 0,
        "unknown_events": 0,
        "rejected_requests": 0,
        "late_sends": 3,
        "delivered_events": 0,
        "foreign_events": 0,
        "publish_events_per_s": None,
        "delivery_events_per_s": None,
        "e2e_ms": None,
    }


@pytest.mark.parametrize(
    ("producer_time", "consumer_time"),
    [
        ("first_send_unix_ns", "first_event_unix_ns"),
        ("last_ack_unix_ns", "last_event_unix_ns"),
    ],
    ids=["first", "last"],
)
def test_the_rates_are_null_when_one_end_of_the_span_is_missing(
    tmp_path, producer_time, consumer_time
):
    phases = clean_phases()
    report = phases[1][2][0]
    for producer in report["producers"]:
        producer[producer_time] = None
    for consumer in report["consumers"]:
        consumer[consumer_time] = None
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["stats"] == {
        "acked_events": 150,
        "unknown_events": 0,
        "rejected_requests": 0,
        "late_sends": 3,
        "delivered_events": 300,
        "foreign_events": 0,
        "publish_events_per_s": None,
        "delivery_events_per_s": None,
        "e2e_ms": {"count": 300, "min": 1.0, "max": 9.0, "mean": 3.5},
    }


def test_the_rates_are_null_over_a_span_of_zero(tmp_path):
    phases = clean_phases()
    report = phases[1][2][0]
    for producer in report["producers"]:
        producer["first_send_unix_ns"] = 4_500_000_000
        producer["last_ack_unix_ns"] = 4_500_000_000
    for consumer in report["consumers"]:
        consumer["first_event_unix_ns"] = 4_600_000_000
        consumer["last_event_unix_ns"] = 4_600_000_000
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["stats"] == {
        "acked_events": 150,
        "unknown_events": 0,
        "rejected_requests": 0,
        "late_sends": 3,
        "delivered_events": 300,
        "foreign_events": 0,
        "publish_events_per_s": None,
        "delivery_events_per_s": None,
        "e2e_ms": {"count": 300, "min": 1.0, "max": 9.0, "mean": 3.5},
    }


def test_stats_merge_latency_and_counts_across_reports(tmp_path):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    empty_0 = {
        "run_id": RUN_ID,
        "phase": 0,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [],
    }
    phase_1 = copy.deepcopy(PHASE_1)
    phase_1["consumers"]["groups"] = 3
    replica_0 = copy.deepcopy(REPORT_1)
    replica_0["replicas"] = 2
    [producer_0, producer_1] = replica_0.pop("producers")
    [group_0, group_1] = replica_0.pop("consumers")
    producer_0["sent_events"] = 101
    producer_0["unknown"] = [[101, 101]]
    producer_0["errors"] = {"RateLimited": 2, "Transport": 1}
    producer_1["sent_events"] = 52
    producer_1["unknown"] = [[51, 52]]
    producer_1["errors"] = {"timeout": 4}
    producer_1["late_sends"] = 1
    producer_1["first_send_unix_ns"] = None
    group_0["e2e_ns"] = {"count": 150, "min": 1_234_567, "max": 7_000_000, "sum": 450_000_000}
    group_0["foreign"] = 2
    group_1["e2e_ns"] = {"count": 150, "min": 2_000_000, "max": 8_000_001, "sum": 600_000_001}
    group_1["foreign"] = 1
    group_1["last_event_unix_ns"] = None
    group_2 = copy.deepcopy(group_1)
    group_2["group"] = 2
    group_2["e2e_ns"] = {"count": 0, "min": 0, "max": 0, "sum": 0}
    group_2["foreign"] = 0
    replica_0["producers"] = [producer_0]
    replica_0["consumers"] = [group_0]
    replica_1 = {
        "run_id": RUN_ID,
        "phase": 1,
        "replica": 1,
        "replicas": 2,
        "producers": [producer_1],
        "consumers": [group_1, group_2],
    }
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [
        (copy.deepcopy(PHASE_0), exited, {0: report_0, 1: empty_0}),
        (phase_1, exited, {0: replica_0, 1: replica_1}),
    ]
    run_dir = write_run(tmp_path, phases, replicas=2)

    verdict = verify_run(run_dir)

    assert verdict["phases"][1]["stats"] == {
        "acked_events": 150,
        "unknown_events": 3,
        "rejected_requests": 7,
        "late_sends": 4,
        "delivered_events": 450,
        "foreign_events": 3,
        "publish_events_per_s": 166.7,
        "delivery_events_per_s": 499.4,
        "e2e_ms": {"count": 300, "min": 1.235, "max": 8.0, "mean": 3.5},
    }
    assert check(verdict, 1, "producers.accepted") == {
        "id": "producers.accepted",
        "status": "fail",
        "summary": "publish requests not accepted: 7 (RateLimited 2, Transport 1, timeout 4)",
        "examples": [
            {"producer": "ph1p0", "errors": {"RateLimited": 2, "Transport": 1}},
            {"producer": "ph1p1", "errors": {"timeout": 4}},
        ],
    }
    assert phase_verdicts(verdict) == ["fail", "pass", "fail"]


# Refusals.


def test_a_run_dir_without_a_profile_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "profile.resolved.yaml").unlink()

    assert refusal(run_dir) == f"no profile.resolved.yaml in {run_dir}"


def test_an_unreadable_profile_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "profile.resolved.yaml").unlink()
    (run_dir / "profile.resolved.yaml").mkdir()

    assert refusal(run_dir) == "profile.resolved.yaml cannot be read: Is a directory"


def test_a_profile_that_is_not_yaml_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "profile.resolved.yaml").write_text("name: [validation\n")

    assert refusal(run_dir) == (
        "profile.resolved.yaml is not valid YAML: while parsing a flow sequence "
        'in "<byte string>", line 1, column 7: name: [validation ^ expected \',\' or \']\', '
        'but got \'<stream end>\' in "<byte string>", line 2, column 1: ^'
    )


def test_a_profile_without_a_loadgen_replica_count_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    del profile["topology"]["loadgen"]["replicas"]
    (run_dir / "profile.resolved.yaml").write_text(yaml.safe_dump(profile))

    assert refusal(run_dir) == (
        "profile.resolved.yaml: $.topology.loadgen.replicas is missing"
    )


def test_a_missing_phase_file_is_refused(tmp_path):
    phases = clean_phases()
    phases[1] = (None, phases[1][1], phases[1][2])
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == f"no phases/phase-1.json in {run_dir}"


def test_a_phase_file_off_the_contract_is_refused(tmp_path):
    phases = clean_phases()
    phases[1][0]["partition_key"] = "key"
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        'phases/phase-1.json: $.partition_key is not one of "tenant_id", "id"'
    )


@pytest.mark.parametrize(
    ("path", "problem"),
    [
        (["start_at_unix_ns"], "$.start_at_unix_ns is missing"),
        (["end_at_unix_ns"], "$.end_at_unix_ns is missing"),
        (["producers", "rate"], "$.producers.rate is missing"),
        (["producers", "rate", "kind"], "$.producers.rate.kind is missing"),
        (
            ["producers", "rate", "events_per_second"],
            "$.producers.rate.events_per_second is missing",
        ),
    ],
    ids=["start", "end", "rate", "rate-kind", "rate-events-per-second"],
)
def test_a_phase_file_without_its_planned_load_is_refused(tmp_path, path, problem):
    phases = clean_phases()
    *parents, last = path
    target = phases[1][0]
    for key in parents:
        target = target[key]
    del target[last]
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == f"phases/phase-1.json: {problem}"


def test_an_open_rate_without_events_per_second_is_refused(tmp_path):
    phases = clean_phases()
    phases[1][0]["producers"]["rate"]["events_per_second"] = None
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        "phases/phase-1.json: $.producers.rate is open but events_per_second is null"
    )


@pytest.mark.parametrize("topic", [2, -1])
def test_a_consumer_topic_index_outside_the_topics_is_refused(tmp_path, topic):
    phases = clean_phases()
    phases[1][0]["consumers"]["topics"] = [0, topic]
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        "phases/phase-1.json: $.consumers.topics[1] is not an index into $.topics"
    )


def test_a_phase_file_naming_another_phase_index_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][0]["phase"]["index"] = 0
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == "phases/phase-1.json: $.phase.index is 0, not 1"
    assert code == 2
    assert captured.out == ""
    assert captured.err == "verify refused: phases/phase-1.json: $.phase.index is 0, not 1\n"
    assert not (run_dir / "verdict.json").exists()


def test_a_phase_file_from_another_run_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][0]["run_id"] = "00000000-0000-4000-8000-000000000002"
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == (
        "phases/phase-1.json: $.run_id is 00000000-0000-4000-8000-000000000002, "
        "not phase 0's 00000000-0000-4000-8000-000000000001"
    )
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phases/phase-1.json: $.run_id is 00000000-0000-4000-8000-000000000002, "
        "not phase 0's 00000000-0000-4000-8000-000000000001\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_missing_loadgens_json_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "phases" / "phase-1" / "loadgens.json").unlink()

    assert refusal(run_dir) == f"no phases/phase-1/loadgens.json in {run_dir}"


def test_a_loadgens_json_that_is_not_json_is_refused(tmp_path):
    phases = clean_phases()
    phases[1] = (phases[1][0], "[{", phases[1][2])
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        "phases/phase-1/loadgens.json is not valid JSON: "
        "Expecting property name enclosed in double quotes: line 1 column 3 (char 2)"
    )


def test_a_loadgens_json_off_the_contract_is_refused(tmp_path):
    phases = clean_phases()
    phases[1] = (phases[1][0], [{"replica": 0}], phases[1][2])
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == "phases/phase-1/loadgens.json: $[0].exit_code is missing"


def test_a_replica_listed_twice_in_loadgens_json_is_refused(tmp_path):
    phases = clean_phases()
    twice = [{"replica": 0, "exit_code": 0}, {"replica": 0, "exit_code": 130}]
    phases[1] = (phases[1][0], twice, phases[1][2])
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == "phases/phase-1/loadgens.json: replica 0 is listed twice"


def test_auth_evidence_off_the_contract_is_refused(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "auth.resolved.json").write_text(
        '{"policy": {}, "broker": {"unauthorized": 401}}'
    )

    assert refusal(run_dir) == "auth.resolved.json: $.policy.worker is missing"


def test_a_report_that_is_not_json_is_refused(tmp_path):
    phases = clean_phases()
    phases[1][2][0] = '{"run_id": '
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        "phases/phase-1/loadgen-0.report.json is not valid JSON: "
        "Expecting value: line 1 column 12 (char 11)"
    )


def _set(path: list, value):
    def change(report: dict) -> None:
        *parents, last = path
        target = report
        for step in parents:
            target = target[step]
        target[last] = value

    return change


def _delete(path: list):
    def change(report: dict) -> None:
        *parents, last = path
        target = report
        for step in parents:
            target = target[step]
        del target[last]

    return change


@pytest.mark.parametrize(
    ("change", "problem"),
    [
        (_delete(["consumers", 0, "ended"]), "$.consumers[0].ended is missing"),
        (_set(["producers", 0, "extra"], 1), "$.producers[0].extra is not in the contract"),
        (_set(["consumers", 0], []), "$.consumers[0] is not an object"),
        (_set(["producers"], {}), "$.producers is not a list"),
        (_set(["consumers", 0, "events"], True), "$.consumers[0].events is not an integer"),
        (_set(["consumers", 0, "events"], None), "$.consumers[0].events is not an integer"),
        (_set(["consumers", 0, "ended"], 1), "$.consumers[0].ended is not a string"),
        (_set(["consumers", 0, "drained"], "yes"), "$.consumers[0].drained is not a boolean"),
        (_set(["consumers", 0, "group_id"], 5), "$.consumers[0].group_id is not a string"),
        (_set(["consumers", 0, "received"], []), "$.consumers[0].received is not an object"),
        (
            _set(["consumers", 0, "received", "ph1p0"], "1-100"),
            "$.consumers[0].received.ph1p0 is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[5, 6], [1, 2]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[1, 2], [3, 4]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[3, 1]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[1, 2, 3]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[1, "2"]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [[True, 2]]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], 7),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["producers", 0, "acked"], [7]),
            "$.producers[0].acked is not a list of sorted, disjoint [lo, hi] ranges",
        ),
        (
            _set(["consumers", 0, "key_order"], "skipped"),
            "$.consumers[0].key_order is not an object",
        ),
    ],
    ids=[
        "missing_key",
        "extra_key",
        "object_given_list",
        "list_given_object",
        "int_given_bool",
        "int_given_null",
        "str_given_int",
        "bool_given_str",
        "nullable_given_int",
        "map_given_list",
        "ranges_given_str",
        "ranges_unsorted",
        "ranges_adjacent",
        "ranges_reversed",
        "ranges_triple",
        "ranges_str_bound",
        "ranges_bool_bound",
        "ranges_given_int",
        "ranges_bare_value",
        "key_order_skipped",
    ],
)
def test_a_report_off_the_contract_is_refused(tmp_path, change, problem):
    phases = clean_phases()
    change(phases[1][2][0])
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == f"phases/phase-1/loadgen-0.report.json: {problem}"


def test_a_checked_key_order_in_an_id_partition_key_phase_is_refused(tmp_path):
    phases = clean_phases()
    phases[1][0]["partition_key"] = "id"
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == (
        'phases/phase-1/loadgen-0.report.json: $.consumers[0].key_order is not one of "skipped"'
    )


def test_a_label_on_two_replicas_is_refused(tmp_path):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    again = copy.deepcopy(report_0)
    again["replica"] = 1
    del again["producers"][1]
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [(copy.deepcopy(PHASE_0), exited, {0: report_0, 1: again})]
    phases.append((copy.deepcopy(PHASE_1), exited, {}))
    run_dir = write_run(tmp_path, phases, replicas=2)

    assert refusal(run_dir) == "phase 0: producer ph0p0 is in the reports of replicas 0 and 1"


def test_a_group_on_two_replicas_is_refused(tmp_path):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    empty_0 = {
        "run_id": RUN_ID,
        "phase": 0,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [],
    }
    report_1 = copy.deepcopy(REPORT_1)
    report_1["replicas"] = 2
    again = copy.deepcopy(report_1)
    again["replica"] = 1
    again["producers"] = []
    del again["consumers"][0]
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [
        (copy.deepcopy(PHASE_0), exited, {0: report_0, 1: empty_0}),
        (copy.deepcopy(PHASE_1), exited, {0: report_1, 1: again}),
    ]
    run_dir = write_run(tmp_path, phases, replicas=2)

    assert refusal(run_dir) == "phase 1: group 1 is in the reports of replicas 0 and 1"


@pytest.mark.parametrize("group", [5, 3, -1], ids=["far_above", "just_above", "below"])
def test_a_group_outside_the_phases_groups_is_refused(tmp_path, capsys, group):
    phases = clean_phases()
    phases[1][0]["consumers"]["groups"] = 3
    phases[1][2][0]["consumers"][1]["group"] = group
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == f"phase 1: group {group} is not one of the phase's 3 groups"
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        f"verify refused: phase 1: group {group} is not one of the phase's 3 groups\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_consumer_entry_in_a_phase_without_consumers_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[0][2][0]["consumers"] = [copy.deepcopy(REPORT_1["consumers"][0])]
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == "phase 0: group 0 is not one of the phase's 0 groups"
    assert code == 2
    assert captured.out == ""
    assert captured.err == "verify refused: phase 0: group 0 is not one of the phase's 0 groups\n"
    assert not (run_dir / "verdict.json").exists()


@pytest.mark.parametrize(
    "label",
    ["ph1p9", "ph1p8", "ph1p-1", "ph1p07", "ph1p+1"],
    ids=["far_above", "just_above", "below", "leading_zero", "plus_sign"],
)
def test_a_producer_outside_the_phases_producers_is_refused(tmp_path, capsys, label):
    phases = clean_phases()
    phases[1][0]["producers"]["count"] = 8
    phases[1][2][0]["producers"][1]["label"] = label
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == f"phase 1: producer {label} is not one of the phase's 8 producers"
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        f"verify refused: phase 1: producer {label} is not one of the phase's 8 producers\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_producer_entry_in_a_phase_without_producers_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phase_0 = phases[0][0]
    phase_0["producers"] = None
    phase_0["consumers"] = copy.deepcopy(PHASE_1["consumers"])
    report_0 = phases[0][2][0]
    report_0["producers"] = [copy.deepcopy(REPORT_0["producers"][0])]
    report_0["consumers"] = copy.deepcopy(REPORT_1["consumers"])
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == "phase 0: producer ph0p0 is not one of the phase's 0 producers"
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phase 0: producer ph0p0 is not one of the phase's 0 producers\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_producer_label_of_another_phase_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][2][0]["producers"][0]["label"] = "ph0p0"
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == "phase 1: producer ph0p0 is not one of the phase's 2 producers"
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phase 1: producer ph0p0 is not one of the phase's 2 producers\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_the_lowest_stray_group_is_named(tmp_path):
    phases = clean_phases()
    consumers = phases[1][2][0]["consumers"]
    consumers[0]["group"] = 7
    consumers[1]["group"] = 5
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == "phase 1: group 5 is not one of the phase's 2 groups"


def test_the_alphabetically_first_stray_producer_is_named(tmp_path):
    phases = clean_phases()
    producers = phases[1][2][0]["producers"]
    producers[0]["label"] = "ph1p9"
    producers[1]["label"] = "ph0p1"
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == "phase 1: producer ph0p1 is not one of the phase's 2 producers"


def test_a_stray_group_is_named_before_a_stray_producer(tmp_path):
    phases = clean_phases()
    phases[1][2][0]["producers"][0]["label"] = "ph0p0"
    phases[1][2][0]["consumers"][1]["group"] = 5
    run_dir = write_run(tmp_path, phases)

    assert refusal(run_dir) == "phase 1: group 5 is not one of the phase's 2 groups"


def test_a_report_from_another_run_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][2][0]["run_id"] = "00000000-0000-4000-8000-000000000002"
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == (
        "phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000002 phase 1 replica 0 of 1"
    )
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000002 phase 1 replica 0 of 1\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_report_from_another_phase_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][2][0]["phase"] = 0
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == (
        "phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 0 replica 0 of 1"
    )
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 0 replica 0 of 1\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_report_under_another_replicas_name_is_refused(tmp_path, capsys):
    report_0 = copy.deepcopy(REPORT_0)
    report_0["replicas"] = 2
    empty_0 = {
        "run_id": RUN_ID,
        "phase": 0,
        "replica": 1,
        "replicas": 2,
        "producers": [],
        "consumers": [],
    }
    report_1 = copy.deepcopy(REPORT_1)
    report_1["replicas"] = 2
    # Replica 0's report copied under replica 1's name would also share its producer labels.
    exited = [{"replica": 0, "exit_code": 0}, {"replica": 1, "exit_code": 0}]
    phases = [
        (copy.deepcopy(PHASE_0), exited, {0: report_0, 1: empty_0}),
        (copy.deepcopy(PHASE_1), exited, {0: report_1, 1: copy.deepcopy(report_1)}),
    ]
    run_dir = write_run(tmp_path, phases, replicas=2)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == (
        "phases/phase-1/loadgen-1.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 1 replica 0 of 2"
    )
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phases/phase-1/loadgen-1.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 1 replica 0 of 2\n"
    )
    assert not (run_dir / "verdict.json").exists()


def test_a_report_for_another_replica_count_is_refused(tmp_path, capsys):
    phases = clean_phases()
    phases[1][2][0]["replicas"] = 2
    run_dir = write_run(tmp_path, phases)

    refused = refusal(run_dir)
    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert refused == (
        "phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 1 replica 0 of 2"
    )
    assert code == 2
    assert captured.out == ""
    assert captured.err == (
        "verify refused: phases/phase-1/loadgen-0.report.json belongs to run "
        "00000000-0000-4000-8000-000000000001 phase 1 replica 0 of 2\n"
    )
    assert not (run_dir / "verdict.json").exists()


# The CLI.


def unused_env() -> StackEnv:
    return StackEnv(commands=FakeCommands([]), http=FakeHttp([]), clock=FakeClock(0.0))


def test_verify_prints_the_verdict_and_exits_by_it(tmp_path, capsys):
    passing = write_run(tmp_path / "passing", clean_phases())
    failing_phases = clean_phases()
    failing_phases[1][2][0]["consumers"][0]["duplicates"] = 1
    failing = write_run(tmp_path / "failing", failing_phases)

    passed = perf.main(["verify", str(passing)], unused_env())
    passed_output = capsys.readouterr()
    failed = perf.main(["verify", str(failing)], unused_env())
    failed_output = capsys.readouterr()

    assert passed == 0
    assert passed_output.out == "verdict: pass\n"
    assert passed_output.err == ""
    assert json.loads((passing / "verdict.json").read_text()) == verify_run(passing)
    assert json.loads((passing / "verdict.json").read_text())["verdict"] == "pass"
    assert failed == 1
    assert failed_output.out == "verdict: fail\n"
    assert failed_output.err == ""
    assert json.loads((failing / "verdict.json").read_text())["verdict"] == "fail"


def test_verify_refuses_a_run_dir_without_a_profile(tmp_path, capsys):
    run_dir = write_run(tmp_path, clean_phases())
    (run_dir / "profile.resolved.yaml").unlink()

    code = perf.main(["verify", str(run_dir)], unused_env())

    captured = capsys.readouterr()
    assert code == 2
    assert captured.out == ""
    assert captured.err == f"verify refused: no profile.resolved.yaml in {run_dir}\n"
    assert not (run_dir / "verdict.json").exists()


def test_entire_tenant_completeness_expects_every_group_to_receive_every_producer(tmp_path):
    phases = clean_phases()
    del phases[1][2][0]["consumers"][0]["received"]["ph1p1"]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "fail",
        "summary": "1 of 2 groups miss 50 acked events",
        "examples": [
            {"group": 0, "producer": "ph1p1", "missing_events": 50, "missing": [[1, 50]]}
        ],
    }


def test_only_mine_completeness_expects_only_the_mirror_producer(tmp_path):
    run_dir = write_run(tmp_path, only_mine_phases())

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "pass",
        "summary": "8 groups received all 10624 acked events from their mirror producers",
        "examples": [],
    }
    assert verdict["phases"][1]["verdict"] == "pass"


def test_only_mine_completeness_still_fails_a_missing_event_from_the_mirror(tmp_path):
    phases = only_mine_phases()
    phases[1][2][0]["consumers"][5]["received"]["ph1p1"] = [[1, 1327]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "fail",
        "summary": "1 of 8 groups miss 1 acked events",
        "examples": [
            {"group": 5, "producer": "ph1p1", "missing_events": 1, "missing": [[1328, 1328]]}
        ],
    }


def test_entire_tenant_completeness_accepts_a_delivery_from_every_producer(tmp_path):
    run_dir = write_run(tmp_path, clean_phases())

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "pass",
        "summary": "2 groups received all 150 acked events",
        "examples": [],
    }
    assert verdict["phases"][1]["verdict"] == "pass"


def test_only_mine_completeness_fails_a_delivery_from_a_foreign_producer(tmp_path):
    phases = only_mine_phases()
    phases[1][2][0]["consumers"][0]["received"]["ph1p1"] = [[1, 1328]]
    run_dir = write_run(tmp_path, phases)

    verdict = verify_run(run_dir)

    assert check(verdict, 1, "completeness") == {
        "id": "completeness",
        "status": "fail",
        "summary": "1 of 8 groups received events outside their mirror producer",
        "examples": [{"group": 0, "producer": "ph1p1", "foreign_events": 1328}],
    }
    assert check(verdict, 1, "phantoms") == {
        "id": "phantoms",
        "status": "pass",
        "summary": "no delivered event outside acked or unknown",
        "examples": [],
    }
    assert verdict["phases"][1]["verdict"] == "fail"
