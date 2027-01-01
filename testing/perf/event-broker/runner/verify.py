"""Run verification: merges the loadgen reports of each phase and judges them.

A phase fails on a lost acked event, a delivered event that was neither acked nor unknown,
a partition or key order violation, any duplicate, a loadgen replica that did not exit 0
with a report, a producer without acked events, a publish request that was not accepted, an
open-rate phase that acked less than 95% of its planned events, or a consumer group that did
not go quiet.
"""

import json
from dataclasses import dataclass
from pathlib import Path

import yaml

from runner import intervals

MAX_EXAMPLES = 10
EXIT_INTERRUPTED = 130
MIN_RATE_PERCENT = 95
NANOS_PER_SECOND = 10**9

# A shape is a dict (an object with exactly these keys, or at least them with `_OPEN`) or a
# `(kind, argument)` pair.
_OPEN = "..."
_INT = ("int", None)
_STR = ("str", None)
_BOOL = ("bool", None)
_RANGES = ("ranges", None)
_ANY = ("any", None)


def _nullable(shape) -> tuple:
    return ("nullable", shape)


def _list(shape) -> tuple:
    return ("list", shape)


def _map(shape) -> tuple:
    return ("map", shape)


_PROFILE = {
    "name": _STR,
    "topology": {"loadgen": {"replicas": _INT, _OPEN: None}, _OPEN: None},
    "workload": _list(_ANY),
    _OPEN: None,
}
_PHASE = {
    "run_id": _STR,
    "phase": {"index": _INT, "name": _STR, "scenario": _STR},
    "start_at_unix_ns": _INT,
    "end_at_unix_ns": _INT,
    "partition_key": ("one_of", ("tenant_id", "id")),
    "topics": _list({"id": _STR, _OPEN: None}),
    "producers": _nullable(
        {
            "count": _INT,
            "rate": {
                "kind": ("one_of", ("closed", "open")),
                "events_per_second": _nullable(_INT),
                _OPEN: None,
            },
            _OPEN: None,
        }
    ),
    "consumers": _nullable({"groups": _INT, "topics": _list(_INT), "ownership": _STR, _OPEN: None}),
    _OPEN: None,
}
_LOADGENS = _list({"replica": _INT, "exit_code": _INT})
_VIOLATIONS = {"violations": _INT, "examples": _list({_OPEN: None})}
_PRODUCER = {
    "label": _STR,
    "topic": _STR,
    "keys": _list(_STR),
    "requests": _INT,
    "sent_events": _INT,
    "acked": _RANGES,
    "unknown": _RANGES,
    "errors": _map(_INT),
    "late_sends": _INT,
    "max_lag_ns": _INT,
    "first_send_unix_ns": _nullable(_INT),
    "last_ack_unix_ns": _nullable(_INT),
}
_DECISION = {"allow": _BOOL, "deny": _BOOL}
_AUTH = {
    "policy": {"worker": _DECISION, "user": _DECISION},
    "broker": {"unauthorized": _INT},
}
_CONSUMER = {
    "group": _INT,
    "group_id": _nullable(_STR),
    "subscription_id": _nullable(_STR),
    "assigned": _list(_ANY),
    "events": _INT,
    "foreign": _INT,
    "duplicates": _INT,
    "received": _map(_RANGES),
    "partition_order": _VIOLATIONS,
    "key_order": _VIOLATIONS,
    "e2e_ns": {"count": _INT, "min": _INT, "max": _INT, "sum": _INT},
    "drained": _BOOL,
    "ended": _STR,
    "leave_error": _nullable(_STR),
    "first_event_unix_ns": _nullable(_INT),
    "last_event_unix_ns": _nullable(_INT),
}
# The loadgen skips the key-order check when every event is its own key.
_CONSUMER_UNKEYED = {**_CONSUMER, "key_order": ("one_of", ("skipped",))}


def _report_shape(partition_key: str) -> dict:
    consumer = _CONSUMER_UNKEYED if partition_key == "id" else _CONSUMER
    return {
        "run_id": _STR,
        "phase": _INT,
        "replica": _INT,
        "replicas": _INT,
        "producers": _list(_PRODUCER),
        "consumers": _list(consumer),
    }


class VerifyError(Exception):
    """A run directory verify refuses to judge; the message is the refusal detail."""


def verify_run(run_dir: Path) -> dict:
    """Judges every phase of the run in `run_dir` and returns the verdict document.

    Raises `VerifyError` for a run dir it cannot judge: a missing or unreadable profile,
    phase file or `loadgens.json`, a file off the contract, a phase file whose phase index
    differs from its path's or whose run differs from phase 0's, a report whose run differs
    from its phase file's, whose phase or replica differs from its path's or whose replica
    count differs from the profile's, a producer or group that two replicas report, or a
    producer or group that the phase file does not list.
    """
    profile = _load_profile(run_dir)
    replicas = profile["topology"]["loadgen"]["replicas"]
    phase_files = [
        _load_phase_file(run_dir, index) for index in range(len(profile["workload"]))
    ]
    run_id = phase_files[0]["run_id"]
    for index, phase in enumerate(phase_files):
        if phase["run_id"] != run_id:
            raise VerifyError(
                f"phases/phase-{index}.json: $.run_id is {phase['run_id']},"
                f" not phase 0's {run_id}"
            )
    phases = [
        _verify_phase(run_dir, index, phase, replicas) for index, phase in enumerate(phase_files)
    ]
    return {
        "run_id": run_id,
        "profile": profile["name"],
        "verdict": _verdict([phase["verdict"] for phase in phases]),
        "phases": phases,
    }


def write_verdict(verdict: dict, run_dir: Path) -> None:
    (run_dir / "verdict.json").write_text(json.dumps(verdict, indent=2) + "\n")


# Reading the run directory.


def _read(run_dir: Path, name: str) -> bytes:
    try:
        return (run_dir / name).read_bytes()
    except FileNotFoundError as error:
        raise VerifyError(f"no {name} in {run_dir}") from error
    except OSError as error:
        raise VerifyError(f"{name} cannot be read: {error.strerror}") from error


def _load_json(run_dir: Path, name: str, shape) -> object:
    content = _read(run_dir, name)
    try:
        document = json.loads(content)
    except ValueError as error:
        raise VerifyError(f"{name} is not valid JSON: {error}") from error
    _check_shape(document, shape, name, "$")
    return document


def _load_profile(run_dir: Path) -> dict:
    name = "profile.resolved.yaml"
    content = _read(run_dir, name)
    try:
        profile = yaml.safe_load(content)
    except yaml.YAMLError as error:
        detail = " ".join(str(error).split())
        raise VerifyError(f"{name} is not valid YAML: {detail}") from error
    _check_shape(profile, _PROFILE, name, "$")
    return profile


def _load_auth_evidence(run_dir: Path) -> dict | None:
    """The preflight's auth evidence, or `None` when this run dir carries none."""
    name = "auth.resolved.json"
    if not (run_dir / name).exists():
        return None
    return _load_json(run_dir, name, _AUTH)


def _load_phase_file(run_dir: Path, index: int) -> dict:
    name = f"phases/phase-{index}.json"
    phase = _load_json(run_dir, name, _PHASE)
    if phase["phase"]["index"] != index:
        raise VerifyError(f"{name}: $.phase.index is {phase['phase']['index']}, not {index}")
    producers, consumers = phase["producers"], phase["consumers"]
    if producers is not None:
        rate = producers["rate"]
        if rate["kind"] == "open" and rate["events_per_second"] is None:
            raise VerifyError(f"{name}: $.producers.rate is open but events_per_second is null")
    if consumers is not None:
        for position, topic in enumerate(consumers["topics"]):
            if not 0 <= topic < len(phase["topics"]):
                raise VerifyError(
                    f"{name}: $.consumers.topics[{position}] is not an index into $.topics"
                )
    return phase


def _load_exits(run_dir: Path, phase_dir: str) -> dict[int, int]:
    name = f"{phase_dir}/loadgens.json"
    exits: dict[int, int] = {}
    for entry in _load_json(run_dir, name, _LOADGENS):
        if entry["replica"] in exits:
            raise VerifyError(f"{name}: replica {entry['replica']} is listed twice")
        exits[entry["replica"]] = entry["exit_code"]
    return exits


def _check_shape(value, shape, name: str, path: str) -> None:
    """Raises `VerifyError` naming the first place where `value` departs from `shape`."""
    if isinstance(shape, dict):
        _check_object(value, shape, name, path)
        return
    kind, argument = shape
    if kind == "nullable":
        if value is not None:
            _check_shape(value, argument, name, path)
    elif kind == "list":
        if not isinstance(value, list):
            raise VerifyError(f"{name}: {path} is not a list")
        for position, item in enumerate(value):
            _check_shape(item, argument, name, f"{path}[{position}]")
    elif kind == "map":
        if not isinstance(value, dict):
            raise VerifyError(f"{name}: {path} is not an object")
        for key, item in value.items():
            _check_shape(item, argument, name, f"{path}.{key}")
    elif kind == "one_of":
        if value not in argument:
            allowed = ", ".join(json.dumps(choice) for choice in argument)
            raise VerifyError(f"{name}: {path} is not one of {allowed}")
    elif not _SCALARS[kind](value):
        raise VerifyError(f"{name}: {path} is not {_SCALAR_NAMES[kind]}")


def _check_object(value, shape: dict, name: str, path: str) -> None:
    if not isinstance(value, dict):
        raise VerifyError(f"{name}: {path} is not an object")
    for key, inner in shape.items():
        if key == _OPEN:
            continue
        if key not in value:
            raise VerifyError(f"{name}: {path}.{key} is missing")
        _check_shape(value[key], inner, name, f"{path}.{key}")
    if _OPEN not in shape:
        for key in value:
            if key not in shape:
                raise VerifyError(f"{name}: {path}.{key} is not in the contract")


def _is_int(value) -> bool:
    # `bool` is an `int` subclass, and a JSON `true` is not a count.
    return isinstance(value, int) and not isinstance(value, bool)


def _is_ranges(value) -> bool:
    if not isinstance(value, list):
        return False
    pairs = all(
        isinstance(pair, list)
        and len(pair) == 2
        and _is_int(pair[0])
        and _is_int(pair[1])
        and pair[0] <= pair[1]
        for pair in value
    )
    return pairs and value == intervals.normalize(value)


_SCALARS = {
    "int": _is_int,
    "str": lambda value: isinstance(value, str),
    "bool": lambda value: isinstance(value, bool),
    "ranges": _is_ranges,
    "any": lambda value: True,
}
_SCALAR_NAMES = {
    "int": "an integer",
    "str": "a string",
    "bool": "a boolean",
    "ranges": "a list of sorted, disjoint [lo, hi] ranges",
}


# Judging one phase.


@dataclass(frozen=True)
class _Phase:
    """One phase's expectations and its merged reports."""

    replicas: int
    exits: dict[int, int]
    reports: dict[int, dict]
    has_producers: bool
    has_consumers: bool
    labels: list[str]
    groups: list[int]
    consumed_topics: set[str]
    ownership: str
    partition_key: str
    open_events_per_second: int | None
    window_ns: int
    producers: dict[str, dict]
    consumers: dict[int, dict]


def _verify_phase(run_dir: Path, index: int, phase: dict, replicas: int) -> dict:
    phase_dir = f"phases/phase-{index}"
    exits = _load_exits(run_dir, phase_dir)
    shape = _report_shape(phase["partition_key"])
    reports: dict[int, dict] = {}
    for replica in range(replicas):
        name = f"{phase_dir}/loadgen-{replica}.report.json"
        # A replica missing from loadgens.json was never started, so a report file
        # under its name is not this run's.
        if replica in exits and (run_dir / name).exists():
            reports[replica] = _load_report(
                run_dir, name, shape, phase["run_id"], index, replica, replicas
            )
    producers, consumers = phase["producers"], phase["consumers"]
    labels: list[str] = []
    open_events_per_second = None
    if producers is not None:
        labels = [f"ph{index}p{p}" for p in range(producers["count"])]
        if producers["rate"]["kind"] == "open":
            open_events_per_second = producers["rate"]["events_per_second"]
    groups: list[int] = []
    consumed_topics: set[str] = set()
    if consumers is not None:
        groups = list(range(consumers["groups"]))
        consumed_topics = {phase["topics"][t]["id"] for t in consumers["topics"]}
    merged_producers = _merged(reports, "producers", "label", f"phase {index}: producer")
    merged_consumers = _merged(reports, "consumers", "group", f"phase {index}: group")
    _refuse_strays(index, labels, groups, merged_producers, merged_consumers)
    inputs = _Phase(
        replicas=replicas,
        exits=exits,
        reports=reports,
        has_producers=producers is not None,
        has_consumers=consumers is not None,
        labels=labels,
        groups=groups,
        consumed_topics=consumed_topics,
        ownership=consumers["ownership"] if consumers is not None else "",
        partition_key=phase["partition_key"],
        open_events_per_second=open_events_per_second,
        window_ns=phase["end_at_unix_ns"] - phase["start_at_unix_ns"],
        producers=merged_producers,
        consumers=merged_consumers,
    )
    auth = _load_auth_evidence(run_dir)
    checks = [
        _loadgen_exits(inputs),
        _producers_progress(inputs),
        _producers_accepted(inputs),
        _producers_rate(inputs),
        _completeness(inputs),
        _phantoms(inputs),
        _partition_order(inputs),
        _key_order(inputs),
        _duplicates(inputs),
        _consumers_ended(inputs),
        _policy_evaluate_allow(auth),
        _policy_evaluate_deny(auth),
        _broker_auth_401(auth),
        _auth_401_in_window(inputs),
    ]
    return {
        "index": phase["phase"]["index"],
        "name": phase["phase"]["name"],
        "scenario": phase["phase"]["scenario"],
        "verdict": _verdict([check["status"] for check in checks]),
        "checks": checks,
        "stats": _stats(reports),
    }


def _load_report(
    run_dir: Path, name: str, shape: dict, run_id: str, index: int, replica: int, replicas: int
) -> dict:
    """Loads one replica's report, refusing one from another run, phase, replica or replica count.

    The run is the phase file's `run_id`, the phase and replica are the ones in `name`, and
    the replica count is the profile's.
    """
    report = _load_json(run_dir, name, shape)
    if (
        report["run_id"] != run_id
        or report["phase"] != index
        or report["replica"] != replica
        or report["replicas"] != replicas
    ):
        raise VerifyError(
            f"{name} belongs to run {report['run_id']} phase {report['phase']}"
            f" replica {report['replica']} of {report['replicas']}"
        )
    return report


def _merged(reports: dict[int, dict], role: str, key: str, what: str) -> dict:
    """Merges one role's entries of every report by `key`, refusing a key two entries share."""
    merged: dict = {}
    source: dict = {}
    for replica, report in sorted(reports.items()):
        for entry in report[role]:
            ident = entry[key]
            if ident in merged:
                raise VerifyError(
                    f"{what} {ident} is in the reports of replicas {source[ident]} and {replica}"
                )
            merged[ident] = entry
            source[ident] = replica
    return merged


def _refuse_strays(
    index: int, labels: list[str], groups: list[int], producers: dict, consumers: dict
) -> None:
    """Refuses a merged producer or group that the phase file does not list.

    The loadgen reports only the producers and groups of its own phase, so a stray entry
    comes from another phase's report. The lowest stray group is named first, then the
    alphabetically first stray label.
    """
    stray_groups = sorted(group for group in consumers if group not in groups)
    if stray_groups:
        raise VerifyError(
            f"phase {index}: group {stray_groups[0]} is not one of the phase's {len(groups)} groups"
        )
    stray_labels = sorted(label for label in producers if label not in labels)
    if stray_labels:
        raise VerifyError(
            f"phase {index}: producer {stray_labels[0]} is not one of the phase's"
            f" {len(labels)} producers"
        )


def _verdict(statuses: list[str]) -> str:
    return "fail" if "fail" in statuses else "pass"


def _check(check_id: str, status: str, summary: str, examples: list) -> dict:
    return {
        "id": check_id,
        "status": status,
        "summary": summary,
        "examples": examples[:MAX_EXAMPLES],
    }


def _present_groups(inputs: _Phase) -> list[int]:
    return [group for group in inputs.groups if group in inputs.consumers]


def _loadgen_exits(inputs: _Phase) -> dict:
    parts = []
    examples = []
    for replica in range(inputs.replicas):
        exit_code = inputs.exits.get(replica)
        has_report = replica in inputs.reports
        if exit_code == 0 and has_report:
            continue
        if exit_code == EXIT_INTERRUPTED:
            problem = "exit 130 (interrupted)"
        elif exit_code not in (None, 0):
            problem = f"exit {exit_code}"
        else:
            problem = "no report"
        parts.append(f"replica {replica}: {problem}")
        examples.append({"replica": replica, "exit_code": exit_code, "report": has_report})
    if parts:
        return _check("loadgen.exits", "fail", "; ".join(parts), examples)
    summary = f"all {inputs.replicas} replicas exited 0 with a report"
    return _check("loadgen.exits", "pass", summary, [])


def _producers_progress(inputs: _Phase) -> dict:
    if not inputs.has_producers:
        return _check("producers.progress", "skipped", "no producers", [])
    idle = [
        label
        for label in inputs.labels
        if label not in inputs.producers or not inputs.producers[label]["acked"]
    ]
    if idle:
        summary = f"producers without acked events: {', '.join(idle)}"
        return _check("producers.progress", "fail", summary, [])
    summary = f"all {len(inputs.labels)} producers acked events"
    return _check("producers.progress", "pass", summary, [])


def _producers_accepted(inputs: _Phase) -> dict:
    if not inputs.has_producers:
        return _check("producers.accepted", "skipped", "no producers", [])
    totals: dict[str, int] = {}
    examples = []
    for label in inputs.labels:
        errors = inputs.producers[label]["errors"] if label in inputs.producers else {}
        if errors:
            examples.append({"producer": label, "errors": errors})
        for error, count in errors.items():
            totals[error] = totals.get(error, 0) + count
    if examples:
        names = ", ".join(f"{error} {count}" for error, count in sorted(totals.items()))
        summary = f"publish requests not accepted: {sum(totals.values())} ({names})"
        return _check("producers.accepted", "fail", summary, examples)
    summary = "no producer reported a failed publish request"
    return _check("producers.accepted", "pass", summary, [])


def _producers_rate(inputs: _Phase) -> dict:
    if not inputs.has_producers:
        return _check("producers.rate", "skipped", "no producers", [])
    rate = inputs.open_events_per_second
    if rate is None:
        return _check("producers.rate", "skipped", "closed rate", [])
    acked = sum(intervals.count(producer["acked"]) for producer in inputs.producers.values())
    # Events times 10^9, so the comparison stays in integers and exactly 95% passes.
    planned = rate * inputs.window_ns
    summary = (
        f"acked {acked} of {_from_billionths(planned)} planned events"
        f" ({rate} ev/s for {_from_billionths(inputs.window_ns)}s)"
    )
    if 100 * acked * NANOS_PER_SECOND >= MIN_RATE_PERCENT * planned:
        return _check("producers.rate", "pass", summary, [])
    return _check("producers.rate", "fail", f"{summary}, below {MIN_RATE_PERCENT}%", [])


def _from_billionths(amount: int) -> str:
    """`amount` divided by 10^9, to at most three decimals and without trailing zeros."""
    return f"{amount / NANOS_PER_SECOND:.3f}".rstrip("0").rstrip(".")


def _delivery_skip(inputs: _Phase) -> str:
    """Why completeness and phantoms cannot run, or "" when they can."""
    if not inputs.has_producers:
        return "no producers"
    if not inputs.has_consumers:
        return "no consumers"
    return ""


def _consumed(inputs: _Phase) -> list[tuple[str, dict]]:
    """The expected producers with a report whose topic the groups consume, in label order."""
    return [
        (label, inputs.producers[label])
        for label in inputs.labels
        if label in inputs.producers
        and inputs.producers[label]["topic"] in inputs.consumed_topics
    ]


def _expected(inputs: _Phase, group: int) -> list[tuple[str, dict]]:
    """The producers `group` is expected to have received: every consumed producer
    for `entire_tenant`, the one it mirrors for `only_mine`."""
    consumed = _consumed(inputs)
    if inputs.ownership != "only_mine":
        return consumed
    mirror = inputs.labels[group % len(inputs.labels)]
    return [(label, producer) for label, producer in consumed if label == mirror]


def _completeness(inputs: _Phase) -> dict:
    skip = _delivery_skip(inputs)
    if skip:
        return _check("completeness", "skipped", skip, [])
    consumed = _consumed(inputs)
    examples = []
    foreign_examples = []
    short_groups = 0
    missing_events = 0
    for group in inputs.groups:
        # A group without a report received nothing.
        received = inputs.consumers[group]["received"] if group in inputs.consumers else {}
        if inputs.ownership == "only_mine":
            allowed = {label for label, _ in _expected(inputs, group)}
            for label in _label_order(inputs, list(received)):
                if label not in allowed and received[label]:
                    foreign_examples.append(
                        {
                            "group": group,
                            "producer": label,
                            "foreign_events": intervals.count(received[label]),
                        }
                    )
        group_missing = 0
        for label, producer in _expected(inputs, group):
            missing = intervals.difference(producer["acked"], received.get(label, []))
            if missing:
                missing_count = intervals.count(missing)
                group_missing += missing_count
                examples.append(
                    {
                        "group": group,
                        "producer": label,
                        "missing_events": missing_count,
                        "missing": missing[:MAX_EXAMPLES],
                    }
                )
        if group_missing:
            short_groups += 1
            missing_events += group_missing
    groups = len(inputs.groups)
    if foreign_examples:
        foreign_groups = len({example["group"] for example in foreign_examples})
        summary = (
            f"{foreign_groups} of {groups} groups received events"
            " outside their mirror producer"
        )
        return _check("completeness", "fail", summary, foreign_examples)
    if short_groups:
        summary = f"{short_groups} of {groups} groups miss {missing_events} acked events"
        return _check("completeness", "fail", summary, examples)
    if inputs.ownership == "only_mine":
        total = sum(
            intervals.count(producer["acked"])
            for group in inputs.groups
            for _, producer in _expected(inputs, group)
        )
        summary = f"{groups} groups received all {total} acked events from their mirror producers"
        return _check("completeness", "pass", summary, [])
    acked = sum(intervals.count(producer["acked"]) for _, producer in consumed)
    return _check("completeness", "pass", f"{groups} groups received all {acked} acked events", [])


def _label_order(inputs: _Phase, labels: list[str]) -> list[str]:
    """Expected labels in index order, then any other label alphabetically."""
    rank = {label: position for position, label in enumerate(inputs.labels)}
    return sorted(labels, key=lambda label: (rank.get(label, len(rank)), label))


def _phantoms(inputs: _Phase) -> dict:
    skip = _delivery_skip(inputs)
    if skip:
        return _check("phantoms", "skipped", skip, [])
    examples = []
    phantom_events = 0
    for group in _present_groups(inputs):
        received = inputs.consumers[group]["received"]
        for label in _label_order(inputs, list(received)):
            producer = inputs.producers.get(label)
            known = []
            if producer is not None:
                known = intervals.union(producer["acked"], producer["unknown"])
            phantom = intervals.difference(received[label], known)
            if phantom:
                phantom_count = intervals.count(phantom)
                phantom_events += phantom_count
                examples.append(
                    {
                        "group": group,
                        "producer": label,
                        "phantom_events": phantom_count,
                        "phantom": phantom[:MAX_EXAMPLES],
                    }
                )
    if phantom_events:
        summary = f"{phantom_events} delivered events were neither acked nor unknown"
        return _check("phantoms", "fail", summary, examples)
    return _check("phantoms", "pass", "no delivered event outside acked or unknown", [])


def _order_check(check_id: str, inputs: _Phase) -> dict:
    violations = 0
    examples = []
    for group in _present_groups(inputs):
        tally = inputs.consumers[group][check_id]
        violations += tally["violations"]
        examples += [{"group": group, **example} for example in tally["examples"]]
    if violations:
        return _check(check_id, "fail", f"{violations} violations", examples)
    return _check(check_id, "pass", "no violation", [])


def _partition_order(inputs: _Phase) -> dict:
    if not inputs.has_consumers:
        return _check("partition_order", "skipped", "no consumers", [])
    return _order_check("partition_order", inputs)


def _key_order(inputs: _Phase) -> dict:
    if not inputs.has_consumers:
        return _check("key_order", "skipped", "no consumers", [])
    if inputs.partition_key == "id":
        summary = "partition_key id: every event is its own key"
        return _check("key_order", "skipped", summary, [])
    return _order_check("key_order", inputs)


def _duplicates(inputs: _Phase) -> dict:
    if not inputs.has_consumers:
        return _check("duplicates", "skipped", "no consumers", [])
    examples = [
        {"group": group, "duplicates": inputs.consumers[group]["duplicates"]}
        for group in _present_groups(inputs)
        if inputs.consumers[group]["duplicates"]
    ]
    duplicates = sum(example["duplicates"] for example in examples)
    if duplicates:
        summary = (
            f"{duplicates} duplicates "
            "(the thin loadgen records no rebalance windows, so any duplicate fails)"
        )
        return _check("duplicates", "fail", summary, examples)
    return _check("duplicates", "pass", "none", [])


def _consumers_ended(inputs: _Phase) -> dict:
    if not inputs.has_consumers:
        return _check("consumers.ended", "skipped", "no consumers", [])
    parts = []
    examples = []
    for group in inputs.groups:
        # Completeness also names a group without a report, but it is skipped without producers.
        ended = inputs.consumers[group]["ended"] if group in inputs.consumers else None
        if ended is None:
            parts.append(f"group {group}: no report")
            examples.append({"group": group, "ended": None})
        elif ended != "quiet":
            parts.append(f"group {group} ended {ended}")
            examples.append({"group": group, "ended": ended})
    if parts:
        return _check("consumers.ended", "fail", "; ".join(parts), examples)
    summary = f"all {len(inputs.groups)} groups ended quiet"
    return _check("consumers.ended", "pass", summary, [])


_AUTH_EVIDENCE_SKIPPED = "no preflight auth evidence"


def _policy_evaluate_allow(auth: dict | None) -> dict:
    if auth is None:
        return _check("policy.evaluate_allow", "skipped", _AUTH_EVIDENCE_SKIPPED, [])
    denied = [klass for klass in ("worker", "user") if not auth["policy"][klass]["allow"]]
    if denied:
        return _check(
            "policy.evaluate_allow",
            "fail",
            f"allow probes denied: {', '.join(denied)}",
            [{"class": klass, "allow": False} for klass in denied],
        )
    summary = "the worker and user allow probes were allowed"
    return _check("policy.evaluate_allow", "pass", summary, [])


def _policy_evaluate_deny(auth: dict | None) -> dict:
    if auth is None:
        return _check("policy.evaluate_deny", "skipped", _AUTH_EVIDENCE_SKIPPED, [])
    allowed = [klass for klass in ("worker", "user") if auth["policy"][klass]["deny"]]
    if allowed:
        return _check(
            "policy.evaluate_deny",
            "fail",
            f"deny probes allowed: {', '.join(allowed)}",
            [{"class": klass, "deny": True} for klass in allowed],
        )
    summary = "the worker and user deny probes were denied"
    return _check("policy.evaluate_deny", "pass", summary, [])


def _broker_auth_401(auth: dict | None) -> dict:
    if auth is None:
        return _check("broker.auth_401", "skipped", _AUTH_EVIDENCE_SKIPPED, [])
    status = auth["broker"]["unauthorized"]
    if status != 401:
        summary = f"a publish without a bearer answered {status}, expected 401"
        return _check("broker.auth_401", "fail", summary, [{"status": status}])
    summary = "a publish without a bearer was refused with 401"
    return _check("broker.auth_401", "pass", summary, [])


def _auth_401_in_window(inputs: _Phase) -> dict:
    if not inputs.has_producers:
        return _check("broker.auth_401_in_window", "skipped", "no producers", [])
    refusals = 0
    examples = []
    for label in inputs.labels:
        producer = inputs.producers.get(label)
        if producer is None:
            continue
        count = producer["errors"].get("Unauthorized", 0)
        if count:
            refusals += count
            examples.append({"producer": label, "unauthorized": count})
    if refusals:
        summary = (
            f"{refusals} publish requests were refused as unauthorized"
            " (403 or a failed token mint)"
        )
        return _check("broker.auth_401_in_window", "fail", summary, examples)
    summary = "no publish request was refused with a 403 or lost to a failed token mint"
    return _check("broker.auth_401_in_window", "pass", summary, [])


def _ms(nanoseconds: float) -> float:
    return round(nanoseconds / 1_000_000, 3)


def _events_per_s(events: int, starts: list, ends: list) -> float | None:
    """`events` per second from the earliest start to the latest end; `None` entries are roles
    that saw no event, and without a positive span there is no rate."""
    known_starts = [start for start in starts if start is not None]
    known_ends = [end for end in ends if end is not None]
    if not known_starts or not known_ends:
        return None
    span_ns = max(known_ends) - min(known_starts)
    if span_ns <= 0:
        return None
    return round(events * NANOS_PER_SECOND / span_ns, 1)


def _stats(reports: dict[int, dict]) -> dict:
    producers = [p for _, report in sorted(reports.items()) for p in report["producers"]]
    consumers = [c for _, report in sorted(reports.items()) for c in report["consumers"]]
    # A consumer without latency samples reports min 0, which is not a sample.
    latencies = [c["e2e_ns"] for c in consumers if c["e2e_ns"]["count"]]
    samples = sum(latency["count"] for latency in latencies)
    e2e_ms = None
    if samples:
        e2e_ms = {
            "count": samples,
            "min": _ms(min(latency["min"] for latency in latencies)),
            "max": _ms(max(latency["max"] for latency in latencies)),
            "mean": _ms(sum(latency["sum"] for latency in latencies) / samples),
        }
    acked_events = sum(intervals.count(p["acked"]) for p in producers)
    delivered_events = sum(c["events"] for c in consumers)
    return {
        "acked_events": acked_events,
        "unknown_events": sum(intervals.count(p["unknown"]) for p in producers),
        "rejected_requests": sum(sum(p["errors"].values()) for p in producers),
        "late_sends": sum(p["late_sends"] for p in producers),
        "delivered_events": delivered_events,
        "foreign_events": sum(c["foreign"] for c in consumers),
        "publish_events_per_s": _events_per_s(
            acked_events,
            [p["first_send_unix_ns"] for p in producers],
            [p["last_ack_unix_ns"] for p in producers],
        ),
        "delivery_events_per_s": _events_per_s(
            delivered_events,
            [c["first_event_unix_ns"] for c in consumers],
            [c["last_event_unix_ns"] for c in consumers],
        ),
        "e2e_ms": e2e_ms,
    }
