"""Profile loading: JSON Schema check, defaults, size and duration parsing."""

import copy
import json
import re
from pathlib import Path

import yaml
from jsonschema import Draft202012Validator
from jsonschema.exceptions import best_match

SCHEMA_PATH = Path(__file__).resolve().parents[1] / "profile.schema.json"

_SIZE = re.compile(r"^([0-9]+)(KiB|MiB|GiB)?$")
_UNITS = {None: 1, "KiB": 1 << 10, "MiB": 1 << 20, "GiB": 1 << 30}

_DURATION = re.compile(r"^([0-9]+(ms|s|m|h))+$")
_DURATION_PART = re.compile(r"([0-9]+)(ms|s|m|h)")
_UNIT_NS = {"ms": 10**6, "s": 10**9, "m": 60 * 10**9, "h": 3600 * 10**9}

_SHAPE_PARAMS = {
    "flat": {"fields": 10},
    "nested": {"depth": 4, "fan_out": 3},
    "array": {"item_shape": "flat", "max_items": 10000},
    "pattern": {"fields": 10},
    "composite": {"variants": 3},
}


class ProfileError(Exception):
    """A profile the suite refuses; the message is the refusal text."""


def _schema() -> dict:
    return json.loads(SCHEMA_PATH.read_text())


def parse_size(value: int | str) -> int:
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    match = _SIZE.match(str(value))
    if match is None:
        raise ProfileError(f"not a size: {value!r}")
    return int(match.group(1)) * _UNITS[match.group(2)]


def parse_duration(value: str) -> int:
    """A profile duration (`1m30s`) in nanoseconds."""
    if _DURATION.match(value) is None:
        raise ProfileError(f"not a duration: {value!r}")
    return sum(int(amount) * _UNIT_NS[unit] for amount, unit in _DURATION_PART.findall(value))


def load_profile(path: Path) -> dict:
    return resolve_profile(yaml.safe_load(path.read_text()))


def resolve_profile(document: dict) -> dict:
    """Checks `document` against the schema and returns a copy with every default filled."""
    schema = _schema()
    error = best_match(Draft202012Validator(schema).iter_errors(document))
    if error is not None:
        raise ProfileError(f"{_json_path(error.absolute_path)}: {error.message}")
    profile = copy.deepcopy(document)
    _fill_defaults(profile)
    return _ordered(profile, schema, schema)


def _json_path(path) -> str:
    return "$" + "".join(f"[{p}]" if isinstance(p, int) else f".{p}" for p in path)


def _fill_defaults(profile: dict) -> None:
    profile.setdefault("description", "")
    profile.setdefault("tier", "validation")
    profile.setdefault("seed", 1)
    run = profile.setdefault("run", {})
    run.setdefault("warmup", "10s")
    run.setdefault("measure", "1m")
    run.setdefault("drain_timeout", "2m")
    run.setdefault("consumer_lead", "5s")
    run.setdefault("metric_export_interval", "5s")
    run.setdefault("target", "direct")

    topology = profile["topology"]
    groups = [
        *topology["event_broker"].values(),
        *(topology[key] for key in ("flight_control", "loadgen") if key in topology),
        *topology.get("infrastructure", {}).values(),
    ]
    for group in groups:
        group.setdefault("replicas", 1)
        group.setdefault("env", {})
    topology.setdefault("gear_database", {}).setdefault("engine", "postgres")
    provider = "standalone" if topology["mode"] == "standalone" else "postgres"
    topology.setdefault("cluster_cache", {}).setdefault("provider", provider)
    topology["backend"].setdefault("settings", {})
    batch = topology.setdefault("batch", {})
    batch.setdefault("max_size", 100)
    batch.setdefault("max_payload_bytes", "1MiB")

    auth = profile["auth"]
    auth["idp"].setdefault("ca_certificate_paths", [])
    auth["topology"]["idp"].setdefault("replicas", 1)
    auth["topology"]["idp"].setdefault("env", {})

    topics = profile["topics"]
    topics.setdefault("partitions", 8)
    topics.setdefault("retention", "P1D")
    topics.setdefault("partition_key", "tenant_id")
    topics.setdefault("tenants", 1)

    _fill_events(profile["events"])
    health = profile.setdefault("health", {})
    health.setdefault("interval", "15s")
    health.setdefault("checks", {})

    for phase in profile["workload"]:
        if "events" in phase:
            _fill_events(phase["events"])
        if "producers" in phase:
            producers = phase["producers"]
            producers.setdefault("keys", 4)
            producers.setdefault("mode", "stateless")
            producers.setdefault("batch_size", 1)
            producers.setdefault("identity", "tenant_wide")
            producers.setdefault("rate", {}).setdefault("kind", "closed")
            producers.setdefault("topics", "all")
        if "consumers" in phase:
            consumers = phase["consumers"]
            consumers.setdefault("members_per_group", 1)
            consumers.setdefault("ownership", "entire_tenant")
            consumers.setdefault("transport", "multipart")
            consumers.setdefault("start", "latest")
            consumers.setdefault("topics", "all")
        if "prefill" in phase:
            phase["prefill"].setdefault("producers", 16)
            phase["prefill"].setdefault("batch_size", 100)


def _fill_events(events: dict) -> None:
    for shape in events["shapes"]:
        shape.setdefault("weight", 1)
        shape["params"] = {**_SHAPE_PARAMS.get(shape["shape"], {}), **shape.get("params", {})}
    events.setdefault("invalid_ratio", 0)
    events.setdefault("encoding", "text")


def _ordered(value, node: dict, schema: dict):
    """A copy of `value` whose mapping keys follow the schema's property order."""
    while "$ref" in node:
        node = schema["$defs"][node["$ref"].removeprefix("#/$defs/")]
    if isinstance(value, list):
        items = node.get("items", {})
        return [_ordered(item, items, schema) for item in value]
    if not isinstance(value, dict):
        return value
    properties = node.get("properties", {})
    extra = node.get("additionalProperties")
    keys = [key for key in properties if key in value]
    keys += [key for key in value if key not in properties]
    return {
        key: _ordered(
            value[key],
            properties.get(key, extra if isinstance(extra, dict) else {}),
            schema,
        )
        for key in keys
    }
