from pathlib import Path

import pytest
import yaml

from runner.build import BrokerBuild
from runner.phases import (
    PhaseTimes,
    check_phases,
    parse_duration,
    phase_document,
    phase_times,
)
from runner.profile import ProfileError, load_profile, resolve_profile
from runner.render import RenderRequest, render
from runner.stack import expected_entities

SUITE = Path(__file__).resolve().parents[1]
REPO_ROOT = Path(__file__).resolve().parents[4]
VALIDATION = SUITE / "profiles" / "validation.yaml"
RUN_ID = "00000000-0000-4000-8000-000000000001"
NOW = 1_800_000_000_000_000_000
TIMES = PhaseTimes(
    consumers_start_at_unix_ns=1_800_000_010_000_000_000,
    start_at_unix_ns=1_800_000_015_000_000_000,
    end_at_unix_ns=1_800_000_050_000_000_000,
    drain_deadline_unix_ns=1_800_000_110_000_000_000,
)
TENANTS = [
    "00000000-0000-0000-0000-00000000000a",
    "00000000-0000-0000-0000-00000000000b",
    "00000000-0000-0000-0000-00000000000c",
    "00000000-0000-0000-0000-00000000000d",
]
VALIDATION_TOPICS = [
    {
        "id": f"gts.cf.core.events.topic.v1~cf.perf.t000{t}.topic.v1",
        "event_types": [
            {
                "id": f"gts.cf.core.events.event.v1~cf.perf.t000{t}.flat.v1~",
                "shape": "flat",
                "params": {"fields": 10},
                "weight": 4,
                "body": {"distribution": "fixed", "bytes": 512},
            },
            {
                "id": f"gts.cf.core.events.event.v1~cf.perf.t000{t}.empty.v1~",
                "shape": "empty",
                "params": {},
                "weight": 1,
                "body": None,
            },
        ],
    }
    for t in (1, 2, 3, 4)
]


def validation_document() -> dict:
    return yaml.safe_load(VALIDATION.read_text())


def test_parse_duration_reads_each_unit():
    assert [parse_duration(text) for text in ("250ms", "5s", "2m", "1h", "1m30s")] == [
        250_000_000,
        5_000_000_000,
        120_000_000_000,
        3_600_000_000_000,
        90_000_000_000,
    ]


def test_parse_duration_refuses_text_off_the_schema():
    # "1m" alone would parse; the trailing "30" without a unit must not be dropped.
    with pytest.raises(ProfileError) as refusal:
        parse_duration("1m30")

    assert str(refusal.value) == "not a duration: '1m30'"


def test_phase_times_put_the_consumer_lead_before_the_start():
    profile = load_profile(VALIDATION)

    assert phase_times(NOW, profile, 0) == PhaseTimes(
        consumers_start_at_unix_ns=1_800_000_010_000_000_000,
        start_at_unix_ns=1_800_000_015_000_000_000,
        end_at_unix_ns=1_800_000_050_000_000_000,
        drain_deadline_unix_ns=1_800_000_170_000_000_000,
    )


def test_a_written_phase_duration_replaces_warmup_plus_measure():
    document = validation_document()
    document["workload"][1]["duration"] = "2m"
    profile = resolve_profile(document)

    assert phase_times(NOW, profile, 1) == PhaseTimes(
        consumers_start_at_unix_ns=1_800_000_010_000_000_000,
        start_at_unix_ns=1_800_000_015_000_000_000,
        end_at_unix_ns=1_800_000_135_000_000_000,
        drain_deadline_unix_ns=1_800_000_255_000_000_000,
    )


def test_the_validation_publish_phase_document():
    profile = load_profile(VALIDATION)

    assert phase_document(profile, RUN_ID, 0, TIMES) == {
        "run_id": "00000000-0000-4000-8000-000000000001",
        "phase": {"index": 0, "name": "publish", "scenario": "ingest-throughput"},
        "broker_url": "http://eb-standalone-1:8081",
        "consumers_start_at_unix_ns": 1_800_000_010_000_000_000,
        "start_at_unix_ns": 1_800_000_015_000_000_000,
        "end_at_unix_ns": 1_800_000_050_000_000_000,
        "drain_deadline_unix_ns": 1_800_000_110_000_000_000,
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


def test_the_validation_fan_out_phase_document():
    profile = load_profile(VALIDATION)

    assert phase_document(profile, RUN_ID, 1, TIMES) == {
        "run_id": "00000000-0000-4000-8000-000000000001",
        "phase": {"index": 1, "name": "fan-out", "scenario": "fan-out"},
        "broker_url": "http://eb-standalone-1:8081",
        "consumers_start_at_unix_ns": 1_800_000_010_000_000_000,
        "start_at_unix_ns": 1_800_000_015_000_000_000,
        "end_at_unix_ns": 1_800_000_050_000_000_000,
        "drain_deadline_unix_ns": 1_800_000_110_000_000_000,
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


def test_a_phase_events_override_lists_its_own_shapes_with_their_type_ids():
    document = validation_document()
    document["workload"][0]["events"] = {
        "shapes": [
            {
                "shape": "flat",
                "weight": 2,
                "params": {"fields": 3},
                "body": {"distribution": "fixed", "bytes": "4KiB"},
            },
            {"shape": "flat", "body": {"distribution": "fixed", "bytes": "1KiB"}},
        ],
        "encoding": "base64",
    }
    profile = resolve_profile(document)

    document_0 = phase_document(profile, RUN_ID, 0, TIMES)
    document_1 = phase_document(profile, RUN_ID, 1, TIMES)

    assert (document_0["encoding"], document_0["topics"]) == (
        "base64",
        [
            {
                "id": f"gts.cf.core.events.topic.v1~cf.perf.t000{t}.topic.v1",
                "event_types": [
                    {
                        "id": f"gts.cf.core.events.event.v1~cf.perf.t000{t}.flat_2.v1~",
                        "shape": "flat",
                        "params": {"fields": 3},
                        "weight": 2,
                        "body": {"distribution": "fixed", "bytes": 4096},
                    },
                    {
                        "id": f"gts.cf.core.events.event.v1~cf.perf.t000{t}.flat.v1~",
                        "shape": "flat",
                        "params": {"fields": 10},
                        "weight": 1,
                        "body": {"distribution": "fixed", "bytes": 1024},
                    },
                ],
            }
            for t in (1, 2, 3, 4)
        ],
    )
    assert (document_1["encoding"], document_1["topics"]) == ("text", VALIDATION_TOPICS)


def test_a_fixed_body_keeps_only_its_distribution_and_bytes():
    document = validation_document()
    document["events"]["shapes"] = [
        {"shape": "flat", "body": {"distribution": "fixed", "bytes": "2KiB", "min": "1KiB"}},
    ]
    profile = resolve_profile(document)

    event_types = phase_document(profile, RUN_ID, 0, TIMES)["topics"][0]["event_types"]

    assert event_types == [
        {
            "id": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
            "shape": "flat",
            "params": {"fields": 10},
            "weight": 1,
            "body": {"distribution": "fixed", "bytes": 2048},
        },
    ]


def test_a_body_of_another_distribution_is_written_with_its_sizes_parsed():
    document = validation_document()
    document["events"]["shapes"] = [
        {"shape": "flat", "body": {"distribution": "uniform", "min": "1KiB", "max": "4KiB"}},
        {
            "shape": "flat",
            "body": {
                "distribution": "lognormal",
                "median": "2KiB",
                "p99": "8KiB",
                "min": 100,
                "max": "16KiB",
            },
        },
        {
            "shape": "flat",
            "body": {
                "distribution": "weighted",
                "buckets": [{"bytes": "1KiB", "weight": 3}, {"bytes": 200, "weight": 1}],
            },
        },
    ]
    profile = resolve_profile(document)

    event_types = phase_document(profile, RUN_ID, 0, TIMES)["topics"][0]["event_types"]

    assert [event_type["body"] for event_type in event_types] == [
        {"distribution": "uniform", "min": 1024, "max": 4096},
        {"distribution": "lognormal", "median": 2048, "p99": 8192, "min": 100, "max": 16384},
        {
            "distribution": "weighted",
            "buckets": [{"bytes": 1024, "weight": 3}, {"bytes": 200, "weight": 1}],
        },
    ]


def test_a_prefill_phase_writes_its_block_and_null_roles():
    document = validation_document()
    document["workload"] = [
        {"name": "fill", "scenario": "backlog-catch-up", "prefill": {"events": 1000}},
    ]
    profile = resolve_profile(document)

    phase = phase_document(profile, RUN_ID, 0, TIMES)

    assert (phase["producers"], phase["consumers"], phase["prefill"]) == (
        None,
        None,
        {"events": 1000, "producers": 16, "batch_size": 100},
    )


def test_written_topic_indexes_are_kept_as_written():
    document = validation_document()
    document["workload"][1]["producers"]["topics"] = [2, 0]
    document["workload"][1]["consumers"]["topics"] = [3]
    profile = resolve_profile(document)

    phase = phase_document(profile, RUN_ID, 1, TIMES)

    assert (phase["producers"]["topics"], phase["consumers"]["topics"]) == ([2, 0], [3])


@pytest.mark.parametrize(
    ("role", "topics", "refusal"),
    [
        pytest.param(
            "producers",
            [3, 4],
            "phase 1: producers.topics names topic 4, but topics.count is 4",
            id="producers-at-the-count",
        ),
        pytest.param(
            "consumers",
            [3, 4],
            "phase 1: consumers.topics names topic 4, but topics.count is 4",
            id="consumers-at-the-count",
        ),
        pytest.param("producers", [], "phase 1: producers.topics is empty", id="producers-empty"),
        pytest.param("consumers", [], "phase 1: consumers.topics is empty", id="consumers-empty"),
    ],
)
def test_a_phase_with_no_topic_or_one_past_the_count_is_refused(role, topics, refusal):
    document = validation_document()
    document["workload"][1][role]["topics"] = topics
    profile = resolve_profile(document)

    with pytest.raises(ProfileError) as refused:
        check_phases(profile, RUN_ID)

    assert str(refused.value) == refusal


def test_phase_file_ids_are_the_rendered_entity_ids():
    document = validation_document()
    document["workload"][0]["events"] = {
        "shapes": [
            {
                "shape": "flat",
                "params": {"fields": 3},
                "body": {"distribution": "fixed", "bytes": 64},
            },
            {"shape": "open"},
            {"shape": "empty"},
        ],
    }
    profile = resolve_profile(document)
    files = render(
        RenderRequest(
            profile=profile,
            build=BrokerBuild.SINGLE_PROCESS,
            run_id=RUN_ID,
            image_tag="test",
            out_dir=REPO_ROOT / "target" / "eb-perf" / RUN_ID,
            repo_root=REPO_ROOT,
        )
    )
    config = yaml.safe_load(files["flight-control.yaml"])
    entities = expected_entities(config)
    topic_of_type = {
        entity["$id"].removeprefix("gts://"): entity["x-gts-traits"]["topic"]
        for entity in config["gears"]["types-registry"]["config"]["entities"]
        if "x-gts-traits" in entity
    }

    for index in range(len(profile["workload"])):
        phase = phase_document(profile, RUN_ID, index, TIMES)
        assert [topic["id"] for topic in phase["topics"]] == entities.topics
        for topic in phase["topics"]:
            for event_type in topic["event_types"]:
                assert event_type["id"] in entities.event_types
                assert topic_of_type[event_type["id"]] == topic["id"]


def test_the_phase_tenants_are_the_profile_auth_tenants():
    profile = load_profile(VALIDATION)

    assert phase_document(profile, RUN_ID, 0, TIMES)["tenants"] == [
        "00000000-0000-0000-0000-00000000000a",
        "00000000-0000-0000-0000-00000000000b",
        "00000000-0000-0000-0000-00000000000c",
        "00000000-0000-0000-0000-00000000000d",
    ]
    assert phase_document(profile, "00000000-0000-4000-8000-000000000002", 0, TIMES)[
        "tenants"
    ] == [
        "00000000-0000-0000-0000-00000000000a",
        "00000000-0000-0000-0000-00000000000b",
        "00000000-0000-0000-0000-00000000000c",
        "00000000-0000-0000-0000-00000000000d",
    ]


def test_a_profile_whose_tenants_carry_two_subject_types_is_refused():
    profile = resolve_profile(validation_document())
    profile["auth"]["tenants"][1]["subject_type"] = "gts.cf.perf.identity.user.v1~"

    with pytest.raises(ProfileError) as refused:
        phase_document(profile, RUN_ID, 0, TIMES)

    assert str(refused.value) == (
        "producers.identity tenant_wide: the tenants carry 2 subject types, "
        "but the phase file carries one"
    )
