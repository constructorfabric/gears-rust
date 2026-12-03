"""The phase files the runner hands each loadgen run (the loadgen's `PhaseSpec`)."""

import json
import re
from dataclasses import dataclass

from runner.profile import ProfileError, parse_size
from runner.render import BROKER, BROKER_PORT, event_type_id, shape_types, topic_id

# Room to start every loadgen container before consumers_start_at; the phase's times all
# come from one wall-clock read.
LAUNCH_SLACK_NS = 10_000_000_000
QUIET_PERIOD_MS = 5000
REQUEST_TIMEOUT_MS = 10000

_DURATION = re.compile(r"^([0-9]+(ms|s|m|h))+$")
_DURATION_PART = re.compile(r"([0-9]+)(ms|s|m|h)")
_UNIT_NS = {"ms": 10**6, "s": 10**9, "m": 60 * 10**9, "h": 3600 * 10**9}
_SIZE_KEYS = ("bytes", "min", "max", "median", "p99")


@dataclass(frozen=True)
class PhaseTimes:
    consumers_start_at_unix_ns: int
    start_at_unix_ns: int
    end_at_unix_ns: int
    drain_deadline_unix_ns: int


def parse_duration(value: str) -> int:
    """A profile duration (`1m30s`) in nanoseconds."""
    if _DURATION.match(value) is None:
        raise ProfileError(f"not a duration: {value!r}")
    return sum(
        int(amount) * _UNIT_NS[unit] for amount, unit in _DURATION_PART.findall(value)
    )


def phase_times(now_unix_ns: int, profile: dict, index: int) -> PhaseTimes:
    run = profile["run"]
    phase = profile["workload"][index]
    consumers_start_at = now_unix_ns + LAUNCH_SLACK_NS
    start_at = consumers_start_at + parse_duration(run["consumer_lead"])
    if "duration" in phase:
        duration = parse_duration(phase["duration"])
    else:
        duration = parse_duration(run["warmup"]) + parse_duration(run["measure"])
    end_at = start_at + duration
    return PhaseTimes(
        consumers_start_at_unix_ns=consumers_start_at,
        start_at_unix_ns=start_at,
        end_at_unix_ns=end_at,
        drain_deadline_unix_ns=end_at + parse_duration(run["drain_timeout"]),
    )


def check_phases(profile: dict, run_id: str) -> None:
    """Builds every phase document with placeholder times, so a phase the loadgen contract
    cannot carry is refused before anything starts."""
    placeholder = PhaseTimes(0, 0, 0, 0)
    for index in range(len(profile["workload"])):
        phase_document(profile, run_id, index, placeholder)


def phase_document(profile: dict, run_id: str, index: int, times: PhaseTimes) -> dict:
    """The phase file of phase `index`; raises `ProfileError` for an option the phase file
    cannot carry yet."""
    phase = profile["workload"][index]
    topics = profile["topics"]
    batch = profile["topology"]["batch"]
    events = phase["events"] if "events" in phase else profile["events"]
    if "churn" in phase.get("consumers", {}):
        raise ProfileError(
            f"phase {index}: consumers.churn is not supported yet (#4356 step 4, membership churn)"
        )
    if events["invalid_ratio"] > 0:
        raise ProfileError(
            f"phase {index}: events.invalid_ratio {events['invalid_ratio']} is not supported yet "
            "(#4356 step 7, invalid payloads)"
        )
    type_names = {
        (t.shape["shape"], json.dumps(t.shape["params"], sort_keys=True)): t.name
        for t in shape_types(profile)
    }
    return {
        "run_id": run_id,
        "phase": {"index": index, "name": phase["name"], "scenario": phase["scenario"]},
        "broker_url": f"http://{BROKER}:{BROKER_PORT}",
        "consumers_start_at_unix_ns": times.consumers_start_at_unix_ns,
        "start_at_unix_ns": times.start_at_unix_ns,
        "end_at_unix_ns": times.end_at_unix_ns,
        "drain_deadline_unix_ns": times.drain_deadline_unix_ns,
        "quiet_period_ms": QUIET_PERIOD_MS,
        "request_timeout_ms": REQUEST_TIMEOUT_MS,
        "partition_key": topics["partition_key"],
        "tenants": [tenant["id"] for tenant in profile["auth"]["tenants"][: topics["tenants"]]],
        "batch": {
            "max_size": batch["max_size"],
            "max_payload_bytes": parse_size(batch["max_payload_bytes"]),
        },
        "encoding": events["encoding"],
        "topics": [
            {
                "id": topic_id(t),
                "event_types": [_event_type(t, entry, type_names) for entry in events["shapes"]],
            }
            for t in range(1, topics["count"] + 1)
        ],
        "producers": _producers(profile, index, topics["count"]),
        "consumers": _consumers(profile, index, topics["count"]),
        "prefill": phase.get("prefill"),
    }


def _event_type(topic: int, entry: dict, type_names: dict) -> dict:
    name = type_names[(entry["shape"], json.dumps(entry["params"], sort_keys=True))]
    return {
        "id": event_type_id(topic, name),
        "shape": entry["shape"],
        "params": entry["params"],
        "weight": entry["weight"],
        "body": _body(entry["body"]) if "body" in entry else None,
    }


def _body(body: dict) -> dict:
    """A fixed body is exactly the loadgen's `BodySpec`; any other distribution is passed on
    with its sizes parsed, and the loadgen refuses the phase file."""
    if body["distribution"] == "fixed":
        return {"distribution": "fixed", "bytes": parse_size(body["bytes"])}
    parsed = {key: parse_size(value) if key in _SIZE_KEYS else value for key, value in body.items()}
    if "buckets" in body:
        parsed["buckets"] = [
            {"bytes": parse_size(bucket["bytes"]), "weight": bucket["weight"]}
            for bucket in body["buckets"]
        ]
    return parsed


def _topic_indexes(phase: int, field: str, topics: str | list[int], count: int) -> list[int]:
    """The 0-based topic indexes of `field` in phase `phase`; the loadgen refuses an empty list
    and an index at or above `count`, so both are refused here."""
    if topics == "all":
        return list(range(count))
    if not topics:
        raise ProfileError(f"phase {phase}: {field} is empty")
    for topic in topics:
        if topic >= count:
            raise ProfileError(
                f"phase {phase}: {field} names topic {topic}, but topics.count is {count}"
            )
    return list(topics)


def _producers(profile: dict, index: int, topic_count: int) -> dict | None:
    phase = profile["workload"][index]
    if "producers" not in phase:
        return None
    producers = phase["producers"]
    rate = producers["rate"]
    return {
        "count": producers["count"],
        "keys": producers["keys"],
        "mode": producers["mode"],
        "identity": producers["identity"],
        "subject_type": _subject_type(profile, producers["identity"]),
        "batch_size": producers["batch_size"],
        "rate": {
            "kind": rate["kind"],
            "events_per_second": rate.get("events_per_second"),
            "profile": rate.get("profile"),
        },
        "topics": _topic_indexes(index, "producers.topics", producers["topics"], topic_count),
    }


def _subject_type(profile: dict, identity: str) -> str:
    """The event subject's kind for a producer identity class: the bound user's type for
    `user_scoped`, the tenant workers' single type for `tenant_wide`."""
    if identity == "user_scoped":
        return profile["auth"]["users"]["subject_type"]
    tenants = profile["auth"]["tenants"][: profile["topics"]["tenants"]]
    types = {tenant["subject_type"] for tenant in tenants}
    if len(types) != 1:
        raise ProfileError(
            f"producers.identity {identity}: the tenants carry {len(types)} subject types, "
            "but the phase file carries one"
        )
    return types.pop()


def _consumers(profile: dict, index: int, topic_count: int) -> dict | None:
    phase = profile["workload"][index]
    if "consumers" not in phase:
        return None
    consumers = phase["consumers"]
    return {
        "groups": consumers["groups"],
        "members_per_group": consumers["members_per_group"],
        "transport": consumers["transport"],
        "start": consumers["start"],
        "ownership": consumers["ownership"],
        "topics": _topic_indexes(index, "consumers.topics", consumers["topics"], topic_count),
    }
