from pathlib import Path

from runner.phases import PhaseTimes, check_phases, phase_document
from runner.profile import load_profile

SUITE = Path(__file__).resolve().parents[1]
VALIDATION = SUITE / "profiles" / "validation.yaml"
RUN_ID = "00000000-0000-4000-8000-000000000001"
TIMES = PhaseTimes(
    consumers_start_at_unix_ns=1_800_000_010_000_000_000,
    start_at_unix_ns=1_800_000_015_000_000_000,
    end_at_unix_ns=1_800_000_050_000_000_000,
    drain_deadline_unix_ns=1_800_000_110_000_000_000,
)


def test_the_validation_profile_schedules_s1_in_both_identity_classes():
    profile = load_profile(VALIDATION)

    assert [
        (
            phase["name"],
            phase["scenario"],
            phase["producers"]["identity"],
            phase["producers"]["batch_size"],
            phase["producers"]["rate"],
            None if "consumers" not in phase else phase["consumers"]["ownership"],
        )
        for phase in profile["workload"]
    ] == [
        (
            "publish",
            "ingest-throughput",
            "tenant_wide",
            1,
            {"kind": "open", "events_per_second": 150},
            None,
        ),
        (
            "fan-out",
            "fan-out",
            "user_scoped",
            16,
            {"kind": "open", "events_per_second": 150},
            "only_mine",
        ),
    ]


def test_a_user_scoped_phase_binds_no_more_users_than_the_realm_creates():
    profile = load_profile(VALIDATION)
    pool = profile["auth"]["users"]["per_tenant"] * len(profile["auth"]["tenants"])

    for phase in profile["workload"]:
        if phase["producers"]["identity"] != "user_scoped":
            continue
        assert phase["producers"]["count"] <= pool
        if "consumers" in phase:
            assert phase["consumers"]["groups"] <= pool
            assert phase["consumers"]["groups"] % phase["producers"]["count"] == 0


def test_each_validation_phase_document_carries_its_identity_and_ownership():
    profile = load_profile(VALIDATION)

    publish = phase_document(profile, RUN_ID, 0, TIMES)
    fan_out = phase_document(profile, RUN_ID, 1, TIMES)

    assert (publish["producers"]["identity"], publish["consumers"]) == ("tenant_wide", None)
    assert (fan_out["producers"]["identity"], fan_out["consumers"]["ownership"]) == (
        "user_scoped",
        "only_mine",
    )


def test_check_phases_accepts_the_validation_profile():
    assert check_phases(load_profile(VALIDATION), RUN_ID) is None
