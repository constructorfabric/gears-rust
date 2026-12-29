"""Drives the ``eventctl`` binary over the session broker.

The tests are read-only.  The child process gets an environment built from
scratch, so no ``EVENTCTL_*`` variable of the machine running the suite leaks in.
``HOME`` and ``XDG_CONFIG_HOME`` point at a directory that holds no config file,
so the CLI never reads the config file of whoever runs the suite; a test that
needs a config file passes ``EVENTCTL_CONFIG``, the override the suite supports.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import parse_qs, urlsplit

import httpx
import pytest

from .conftest import (
    API_BASE,
    EVENT_TYPE_LONGPOLL,
    EVENT_TYPE_STREAM,
    FlightControlBrokerEnv,
    OWNER_SUBJECT,
    OWNER_TENANT,
    SUBJECT_TYPE,
    TOKEN_BARRIER,
    TOKEN_PRINCIPAL_A,
    TOKEN_PRINCIPAL_B,
    TOPIC_LONGPOLL,
    _EXTRA_ENTITIES,
    _derived_event_type,
    _patch_config,
    _topic_instance,
    public_headers,
)
from .topology import UNKNOWN_TOKEN, _artifact

EVENTCTL_TIMEOUT = 5.0

DEMO_TOPIC_ID = "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"
DEMO_GREETING_ID = "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~"
DEMO_SPREAD_ID = "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~"
DEMO_GREETING_SUBJECT_TYPE = "gts.cf.core.demo.subject.v1~"

# The topology's second tenant: principal c's tenant in the committed static-token
# fixture (config/event-broker-test-flight-control.yaml). Principal a's tenant is
# OWNER_TENANT; nothing of this module stores an event in the second one - the rows
# that send it have the publish refused.
OTHER_TENANT = "00000000-0000-0000-0000-000000000003"

# A well-formed event type id no environment of this suite registers.
UNREGISTERED_TYPE_ID = "gts.cf.core.events.event.v1~cf.e2e.eventctl.unregistered.v1~"

# The subject the barrier token (`TOKEN_BARRIER`) authenticates as, in OWNER_TENANT.
# `_produce_grants_env` adds `_PRODUCE_GRANTS` below to its grants; the env's owner
# subject stays produce-capable there too.
BARRIER_SUBJECT = "dddddddd-dddd-dddd-dddd-dddddddddddd"

# The subject the second-principal token (`TOKEN_PRINCIPAL_B`) authenticates as,
# in OWNER_TENANT: the reader of the tenant-wide event the scope rows produce.
PRINCIPAL_B_SUBJECT = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"

# With both unset the CLI falls back to the passwd home and reads the developer's config file.
NO_CONFIG_HOME = os.path.join(tempfile.gettempdir(), "eventctl-e2e-no-config-home")


def _eventctl_env_vars(test_env, token, subject, tenant, data_home):
    """The environment one eventctl run runs in: built from scratch, so no
    `EVENTCTL_*` variable of the machine running the suite leaks in, with the
    data dir pointed at `data_home` when one is given (the journal of the
    consumer groups then lands inside the test's own directory)."""
    env = {
        "PATH": os.environ["PATH"],
        "HOME": NO_CONFIG_HOME,
        "XDG_CONFIG_HOME": NO_CONFIG_HOME,
        "EVENTCTL_BROKER": test_env.base_url,
        "EVENTCTL_TOKEN": token,
        "EVENTCTL_IDENTITY_SUBJECT": subject,
        "EVENTCTL_IDENTITY_TENANT": tenant,
    }
    if "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    if data_home is not None:
        env["XDG_DATA_HOME"] = str(data_home)
    return env


def run_eventctl(
    test_env,
    token,
    *args,
    stdin=None,
    timeout=EVENTCTL_TIMEOUT,
    subject=OWNER_SUBJECT,
    tenant=OWNER_TENANT,
    data_home=None,
):
    return subprocess.run(
        [str(_artifact("EVENTCTL_BINARY")), *args],
        env=_eventctl_env_vars(test_env, token, subject, tenant, data_home),
        input=stdin,
        capture_output=True,
        timeout=timeout,
    )


def spawn_eventctl(
    test_env,
    token,
    *args,
    subject=OWNER_SUBJECT,
    tenant=OWNER_TENANT,
    data_home=None,
):
    """Starts one eventctl run with its three pipes connected, for the rows
    that feed it while it runs and signal it."""
    return subprocess.Popen(
        [str(_artifact("EVENTCTL_BINARY")), *args],
        env=_eventctl_env_vars(test_env, token, subject, tenant, data_home),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


async def test_topic_list_shows_the_demo_topic(api, test_env):
    """scenario: topics/1.01-positive-list-topics.md"""
    expected = []
    cursor = None
    async with api(TOKEN_PRINCIPAL_A) as client:
        while True:
            params = {} if cursor is None else {"cursor": cursor}
            resp = await client.get("/topics", params=params)
            assert resp.status_code == 200
            body = resp.json()
            expected += [
                {
                    "id": item["id"],
                    "description": item["description"],
                    "retention": item["retention"],
                }
                for item in body["items"]
            ]
            cursor = body["page_info"]["next_cursor"]
            if cursor is None:
                break

    done = run_eventctl(test_env, TOKEN_PRINCIPAL_A, "topic", "list", "-o", "json")

    assert done.returncode == 0
    assert done.stderr == b""
    listed = json.loads(done.stdout)
    assert listed == expected
    assert {
        "id": DEMO_TOPIC_ID,
        "description": "Demo stream for the standalone quickstart.",
        "retention": None,
    } in listed


def test_an_unknown_token_exits_3(test_env):
    """scenario: auth/1.02-negative-invalid-bearer-token.md"""
    done = run_eventctl(test_env, UNKNOWN_TOKEN, "topic", "list")

    assert done.returncode == 3
    assert done.stdout == b""
    assert done.stderr == (
        b'{"error":{"category":"unauthenticated","status":401,"code":null,'
        b'"detail":"Authentication required","resource_type":null,'
        b'"resource_name":null}}\n'
    )


async def _listed_event_types(api):
    """Every event type the broker lists to principal a, all pages."""
    listed = []
    cursor = None
    async with api(TOKEN_PRINCIPAL_A) as client:
        while True:
            params = {} if cursor is None else {"cursor": cursor}
            resp = await client.get("/event-types", params=params)
            assert resp.status_code == 200
            body = resp.json()
            listed += body["items"]
            cursor = body["page_info"]["next_cursor"]
            if cursor is None:
                break
    return listed


def _type_row(item):
    """The event-type row as eventctl prints it: the REST names, no data_schema."""
    return {
        "id": item["id"],
        "topic": item["topic"],
        "description": item["description"],
        "partition_key": item["partition_key"],
        "allowed_subject_types": item["allowed_subject_types"],
    }


async def test_type_list_shows_the_demo_types(api, test_env):
    """eventctl type list --topic shows the two demo types of the demo topic."""
    listed = await _listed_event_types(api)
    expected = [_type_row(item) for item in listed if item["topic"] == DEMO_TOPIC_ID]

    done = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "type",
        "list",
        "--topic",
        DEMO_TOPIC_ID,
        "-o",
        "json",
    )

    assert done.returncode == 0
    assert done.stderr == b""
    rows = json.loads(done.stdout)
    assert rows == expected
    by_id = {row["id"]: row for row in rows}
    assert set(by_id) == {DEMO_GREETING_ID, DEMO_SPREAD_ID}
    assert by_id[DEMO_GREETING_ID] == {
        "id": DEMO_GREETING_ID,
        "topic": DEMO_TOPIC_ID,
        "description": "Demo event type for the standalone quickstart.",
        "partition_key": "/subject_tenant",
        "allowed_subject_types": ["gts.cf.core.demo.subject.v1~"],
    }
    assert by_id[DEMO_SPREAD_ID] == {
        "id": DEMO_SPREAD_ID,
        "topic": DEMO_TOPIC_ID,
        "description": "Demo event type partitioned by event id, for multi-partition fan-out.",
        "partition_key": "/id",
        "allowed_subject_types": ["gts.cf.core.demo.subject.v1~"],
    }


async def test_type_describe_shows_the_demo_greeting_type(api, test_env):
    """eventctl type describe shows the demo greeting type with its schema."""
    listed = await _listed_event_types(api)
    served = {item["id"]: item for item in listed}[DEMO_GREETING_ID]

    done = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "type",
        "describe",
        DEMO_GREETING_ID,
        "-o",
        "json",
    )

    assert done.returncode == 0
    assert done.stderr == b""
    assert json.loads(done.stdout) == {
        "id": DEMO_GREETING_ID,
        "topic": DEMO_TOPIC_ID,
        "description": "Demo event type for the standalone quickstart.",
        "partition_key": "/subject_tenant",
        "allowed_subject_types": ["gts.cf.core.demo.subject.v1~"],
        "data_schema": served["data_schema"],
    }


async def test_topic_describe_shows_the_demo_topic(api, test_env):
    """eventctl topic describe shows the demo topic and its two demo types."""
    listed = await _listed_event_types(api)
    expected_types = [_type_row(item) for item in listed if item["topic"] == DEMO_TOPIC_ID]

    done = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "topic",
        "describe",
        DEMO_TOPIC_ID,
        "-o",
        "json",
    )

    assert done.returncode == 0
    assert done.stderr == b""
    described = json.loads(done.stdout)
    assert described == {
        "topic": {
            "id": DEMO_TOPIC_ID,
            "description": "Demo stream for the standalone quickstart.",
            "retention": None,
        },
        "event_types": expected_types,
    }
    assert {
        row["id"] for row in described["event_types"]
    } == {DEMO_GREETING_ID, DEMO_SPREAD_ID}

_REGISTRY_PATH = "/types-registry/v2/entities"

# The projection `type list --source registry` asks the registry for: the
# mandatory fields plus the documents the row shows.
_REGISTRY_SELECT = (
    "gts_id,gts_uuid,kind,lifecycle_status,ownership,content,resolved_schema,"
    "effective_traits,effective_traits_schema"
)


def _registry_row(item):
    """The registered-schema row as eventctl prints it: the registry's field names."""
    return {
        "type_id": item["gts_id"],
        "lifecycle_status": item["lifecycle_status"],
        "ownership": item["ownership"],
        "content": item.get("content"),
        "resolved_schema": item.get("resolved_schema"),
        "effective_traits": item.get("effective_traits"),
    }


async def _registered_rows(test_env):
    """Every active Type Schema the tenant plane lists to principal a, as rows."""
    expected = []
    cursor = None
    async with httpx.AsyncClient(
        base_url=test_env.flight_control_base_url,
        headers=public_headers(TOKEN_PRINCIPAL_A),
        trust_env=False,
    ) as client:
        while True:
            params = {
                "kind": "type_schema",
                "lifecycle_status": "active",
                "$select": _REGISTRY_SELECT,
            }
            if cursor is not None:
                params["cursor"] = cursor
            resp = await client.get(_REGISTRY_PATH, params=params)
            assert resp.status_code == 200, resp.text
            body = resp.json()
            expected += [_registry_row(item) for item in body["items"]]
            # The registry omits next_cursor on the last page.
            cursor = body["page_info"].get("next_cursor")
            if cursor is None:
                break
    return expected


async def test_type_list_shows_the_registry_source(api, test_env):
    """eventctl type list --source registry shows the registry's rows, the demo type included."""
    expected = await _registered_rows(test_env)

    done = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "--registry",
        test_env.flight_control_base_url,
        "type",
        "list",
        "--source",
        "registry",
        "-o",
        "json",
    )

    assert done.returncode == 0
    assert done.stderr == b""
    rows = json.loads(done.stdout)
    assert rows == expected
    by_id = {row["type_id"]: row for row in rows}
    demo = {
        item["gts_id"]: item
        for item in json.loads(
            (Path(__file__).parent / "fixtures" / "demo_entities.json").read_text(
                encoding="utf-8",
            ),
        )["items"]
    }
    assert by_id[DEMO_GREETING_ID]["content"] == demo[DEMO_GREETING_ID]["content"]
    assert by_id[DEMO_GREETING_ID]["lifecycle_status"] == "active"


# ── produce rows ──────────────────────────────────────────────────────────

# The produce rows need the demo topic's storage, which no read row above waits
# for: a publish to a topic its backend has not provisioned yet is a 503, not a
# wait. The wait is the same observation the session fixture's provisioning probe
# ends with, a segments read of partition 0.
_PROVISION_TIMEOUT = 60.0


def _await_topic_provisioned(test_env, token, topic):
    """Blocks until `topic`'s partition 0 answers a segments read, so a publish
    to it is no longer a 503."""
    deadline = time.monotonic() + _PROVISION_TIMEOUT
    with httpx.Client(
        base_url=f"{test_env.base_url}{API_BASE}",
        headers=public_headers(token),
        trust_env=False,
    ) as client:
        while True:
            remaining = deadline - time.monotonic()
            assert remaining > 0, f"topic {topic} did not provision within {_PROVISION_TIMEOUT}s"
            response = client.get(
                "/topics/segments",
                params={"topic": topic, "partition": 0},
                timeout=min(5.0, remaining),
            )
            if response.status_code == 200:
                return
            assert response.status_code == 503, response.text
            time.sleep(min(0.2, remaining))


@pytest.fixture(scope="module", autouse=True)
def _demo_topic_provisioned(test_env):
    """The session fixture probes only the suite's own topics; the demo topic
    the produce rows publish to is waited for here, once for the module."""
    _await_topic_provisioned(test_env, TOKEN_PRINCIPAL_A, DEMO_TOPIC_ID)


# The grants `_produce_grants_env` adds for the barrier token's subject: `produce`
# on the request resource (the tenant check) and on the demo greeting and longpoll
# types, plus `consume` on those two types' topics, so the provisioning wait and
# the type reads can see them. Every other type - the stream type and any
# unregistered type id - is one the barrier principal may neither consume nor
# produce. The env's owner subject keeps its own produce grants (the committed
# fixture's, plus the narrowing env's per-document ones), so it is produce-capable
# in that environment too.
_PRODUCE_GRANTS = (
    {
        "subject_id": BARRIER_SUBJECT,
        "action": "produce",
        "resource": "gts.cf.core.events.request.v1~",
    },
    {"subject_id": BARRIER_SUBJECT, "action": "produce", "resource": DEMO_GREETING_ID},
    {"subject_id": BARRIER_SUBJECT, "action": "produce", "resource": EVENT_TYPE_LONGPOLL},
    {"subject_id": BARRIER_SUBJECT, "action": "consume", "resource": DEMO_TOPIC_ID},
    {"subject_id": BARRIER_SUBJECT, "action": "consume", "resource": TOPIC_LONGPOLL},
)


@pytest.fixture(scope="module")
def _produce_grants_env(test_env, tmp_path_factory):
    """A private narrowing-policy server for the produce rows that run under
    the barrier token (`eb-e2e-barrier`): the grants it adds for that subject
    are `_PRODUCE_GRANTS` above, so a type outside them is one the barrier
    principal may neither consume nor produce. The env's owner subject keeps
    its own produce grants - the committed fixture's, plus the narrowing env's
    per-document ones - so it is produce-capable there too."""
    root = tmp_path_factory.mktemp("eventctl-produce-grants")
    namespace = f"evbk_e2e_{uuid.uuid4().hex[:8]}"
    with FlightControlBrokerEnv(
        root,
        broker_config=lambda text, home, sidecars: _patch_config(text, home, sidecars, namespace),
        documents=_EXTRA_ENTITIES,
        narrowing_policy=True,
        additional_grants=_PRODUCE_GRANTS,
        sidecars=test_env.sidecars,
    ) as pair:
        _await_topic_provisioned(pair, TOKEN_BARRIER, DEMO_TOPIC_ID)
        _await_topic_provisioned(pair, TOKEN_BARRIER, TOPIC_LONGPOLL)
        yield pair


def _produce_result_lines(stdout):
    """The result lines of a produce run's stdout, one JSON object per event."""
    return [json.loads(line) for line in stdout.splitlines()]


def _publish_batch_lines(stderr):
    """The `--debug` stderr lines of a pipe run's `events:batch` requests: one
    `publish_batch` call per request the run sent."""
    return [line for line in stderr.decode().splitlines() if "publish_batch" in line]


@pytest.mark.timeout(45, func_only=True)
def test_produce_publishes_the_full_event_body(test_env, tmp_path):
    """produce --data @event.json stores the full body the file holds, and
    consume reads it back whole (the README's "Bounding a consume in CI" recipe:
    the start position a minute early, --count 1 --idle-timeout 30s)."""
    event = json.loads(
        (Path(__file__).parent / "fixtures" / "event.json").read_text(encoding="utf-8"),
    )
    event["id"] = str(uuid.uuid4())
    path = tmp_path / "event.json"
    path.write_text(json.dumps(event), encoding="utf-8")
    t0 = (datetime.now(timezone.utc) - timedelta(minutes=1)).strftime("%Y-%m-%dT%H:%M:%SZ")

    produced = run_eventctl(test_env, TOKEN_PRINCIPAL_A, "produce", "--data", f"@{path}")
    assert produced.returncode == 0
    assert produced.stderr == b""
    assert json.loads(produced.stdout) == {"id": event["id"], "outcome": "accepted"}

    consumed = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "consume",
        "--type",
        DEMO_GREETING_ID,
        "--from",
        f"@{t0}",
        "--count",
        "1",
        "--idle-timeout",
        "30s",
        timeout=60.0,
    )
    assert consumed.returncode == 0
    assert consumed.stderr == b""
    delivered_lines = consumed.stdout.splitlines()
    assert len(delivered_lines) == 1
    delivered = json.loads(delivered_lines[0])
    assert delivered == {
        "id": event["id"],
        "type": event["type"],
        "subject_tenant": event["subject_tenant"],
        "source": event["source"],
        "subject": event["subject"],
        "subject_type": event["subject_type"],
        "subject_owner": None,
        "occurred_at": event["occurred_at"],
        "trace_parent": None,
        "data": event["data"],
        "partition": delivered["partition"],
        "sequence": delivered["sequence"],
        "sequence_time": delivered["sequence_time"],
        "meta": None,
    }
    assert type(delivered["partition"]) is int and delivered["partition"] >= 0
    assert type(delivered["sequence"]) is int and delivered["sequence"] >= 1
    assert type(delivered["sequence_time"]) is str


@pytest.mark.timeout(45, func_only=True)
def test_another_tenant_is_refused(test_env):
    """scenario: auth/1.03-negative-insufficient-permission-produce.md - the
    tenant check refuses a publish whose subject_tenant the caller does not
    reach, and nothing is stored."""
    event = {
        "type": DEMO_GREETING_ID,
        "subject_tenant": OTHER_TENANT,
        "source": "eventctl-e2e",
        "subject": "cross-tenant",
        "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        "occurred_at": "2026-06-15T10:00:00Z",
        "data": {"greeting": "wrong tenant"},
    }
    refused = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "produce",
        "--data",
        json.dumps(event),
    )
    assert refused.returncode == 4
    assert refused.stdout == b""
    assert json.loads(refused.stderr) == {
        "error": {
            "category": "permission_denied",
            "status": 403,
            "code": None,
            "detail": "You do not have permission to perform this operation",
            "resource_type": "gts.cf.core.events.event.v1~",
            "resource_name": None,
        },
    }

    # Nothing stored: the first event of the greeting type stored after this
    # test began would be the refused one, so the read idles out instead.
    t0 = datetime.now(timezone.utc).isoformat()
    read_back = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "consume",
        "--type",
        DEMO_GREETING_ID,
        "--from",
        f"@{t0}",
        "--count",
        "1",
        "--idle-timeout",
        "2s",
        timeout=30.0,
    )
    assert read_back.returncode == 10
    assert read_back.stdout == b""


@pytest.mark.timeout(45, func_only=True)
def test_produce_lines_in_batches_per_topic(test_env, _produce_grants_env):
    """250 lines of one type go out as fewer requests than lines, and never more
    than the broker's 100-event batch cap per request; lines alternating two
    types of two topics each go as their own request, one per line. The count is
    the produce run's own `--debug` call log, one `publish_batch` line per
    events:batch request. The exact request count is the unit tier's (the
    batcher's cuts under a controlled clock); against this broker it moves with
    the publish latency, which exceeds the CLI's 100 ms batch linger and flushes
    the open batch early."""
    lines = [
        json.dumps({
            "type": DEMO_GREETING_ID,
            "subject": f"batched-{number}",
            "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        })
        for number in range(1, 251)
    ]
    batched = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "produce",
        "--debug",
        stdin=("\n".join(lines) + "\n").encode(),
        timeout=60.0,
    )
    assert batched.returncode == 0
    results = _produce_result_lines(batched.stdout)
    assert len(results) == 250
    assert [line["line"] for line in results] == list(range(1, 251))
    assert len({line["id"] for line in results}) == 250
    assert {line["outcome"] for line in results} == {"accepted"}
    requests = len(_publish_batch_lines(batched.stderr))
    assert 3 <= requests < 250

    alternated = [
        json.dumps({
            "type": DEMO_GREETING_ID if number % 2 == 1 else EVENT_TYPE_LONGPOLL,
            "subject": f"alternated-{number}",
            "subject_type": (
                DEMO_GREETING_SUBJECT_TYPE if number % 2 == 1 else SUBJECT_TYPE
            ),
        })
        for number in range(1, 7)
    ]
    run = run_eventctl(
        _produce_grants_env,
        TOKEN_BARRIER,
        "produce",
        "--debug",
        stdin=("\n".join(alternated) + "\n").encode(),
        timeout=60.0,
    )
    assert run.returncode == 0
    results = _produce_result_lines(run.stdout)
    assert [line["line"] for line in results] == list(range(1, 7))
    assert len({line["id"] for line in results}) == 6
    assert {line["outcome"] for line in results} == {"accepted"}
    assert len(_publish_batch_lines(run.stderr)) == 6


@pytest.mark.timeout(45, func_only=True)
def test_a_refused_batch_stops_the_run_and_names_its_lines(test_env):
    """A batch carrying an event whose subject_tenant the caller does not reach
    is refused whole: the lines before it are stored, nothing after them is
    sent, and the run names the refused range and the line to re-run from. The
    refused batch is the one carrying line 120, the only line of the second
    tenant; where the batcher cuts, at 100 events or earlier on its linger,
    decides the range's ends (see the batching row), so the row asserts the
    range it names against the stdout it left and the bounds no cut can
    pass."""
    # The lines are of the demo spread type, which no other test and no other
    # row of this module publishes, so the read-back below sees exactly this
    # run's stored events and no other row's.
    lines = []
    for number in range(1, 151):
        event = {
            "type": DEMO_SPREAD_ID,
            "subject": f"refused-batch-{number}",
            "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        }
        if number == 120:
            event["subject_tenant"] = OTHER_TENANT
        lines.append(json.dumps(event))
    t1 = datetime.now(timezone.utc).isoformat()
    run = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "produce",
        stdin=("\n".join(lines) + "\n").encode(),
        timeout=60.0,
    )
    assert run.returncode == 4
    stderr_lines = run.stderr.decode().splitlines()
    assert len(stderr_lines) == 2
    refused = re.fullmatch(
        r"eventctl: lines (\d+)-(\d+) were refused by the broker and are not stored; "
        r"re-run from line (\d+)",
        stderr_lines[0],
    )
    assert refused is not None, stderr_lines[0]
    first, last, rerun = (int(group) for group in refused.groups())
    # The linger may send a batch before it is full, so the refused batch has no
    # fixed start. The first batch starts at line 1 and holds at most 100 events,
    # so it never carries line 120: the refused batch starts after line 1. It
    # carries line 120 and at most 100 lines, and the input ends at line 150, so
    # it cannot end later.
    assert first == rerun and 1 < first <= 120 <= last <= 150 and last - first < 100
    results = _produce_result_lines(run.stdout)
    assert [line["line"] for line in results] == list(range(1, first))
    assert len({line["id"] for line in results}) == first - 1
    assert {line["outcome"] for line in results} == {"accepted"}
    assert json.loads(stderr_lines[1]) == {
        "error": {
            "category": "permission_denied",
            "status": 403,
            "code": None,
            "detail": "You do not have permission to perform this operation",
            "resource_type": "gts.cf.core.events.event.v1~",
            "resource_name": None,
        },
    }

    # The stored spread events after this test began are exactly the accepted
    # lines'. The spread type partitions on the event id, so the events span
    # partitions and the read-back's sequence order is not the publish order;
    # the stored set is what the row pins.
    read_back = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "consume",
        "--type",
        DEMO_SPREAD_ID,
        "--from",
        f"@{t1}",
        "--idle-timeout",
        "3s",
        timeout=60.0,
    )
    assert read_back.returncode == 0
    events = [json.loads(line) for line in read_back.stdout.splitlines()]
    assert sorted(event["id"] for event in events) == sorted(
        line["id"] for line in results
    )


@pytest.mark.timeout(45, func_only=True)
def test_an_unknown_type_exits_5_and_a_refused_one_exits_4(test_env, _produce_grants_env):
    """A pipe line of an unregistered type ends 5: the publish answers 404 after
    the PDP; a line of the loaded stream type, which the barrier principal may
    neither consume nor produce, ends 4: the publish answers 403 (scenario:
    auth/1.03-negative-insufficient-permission-produce.md)."""
    unknown = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "produce",
        stdin=json.dumps({
            "type": UNREGISTERED_TYPE_ID,
            "subject": "unknown-type",
            "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        }).encode() + b"\n",
        timeout=30.0,
    )
    assert unknown.returncode == 5
    assert unknown.stdout == b""
    stderr_lines = unknown.stderr.decode().splitlines()
    assert len(stderr_lines) == 2
    assert stderr_lines[0] == (
        "eventctl: lines 1-1 were refused by the broker and are not stored; "
        "re-run from line 1"
    )
    assert json.loads(stderr_lines[1]) == {
        "error": {
            "category": "not_found",
            "status": 404,
            "code": None,
            "detail": f"event type '{UNREGISTERED_TYPE_ID}' is not registered",
            "resource_type": "gts.cf.core.events.event_type.v1~",
            "resource_name": UNREGISTERED_TYPE_ID,
        },
    }

    refused = run_eventctl(
        _produce_grants_env,
        TOKEN_BARRIER,
        "produce",
        stdin=json.dumps({
            "type": EVENT_TYPE_STREAM,
            "subject_tenant": OWNER_TENANT,
            "subject": "refused-type",
            "subject_type": SUBJECT_TYPE,
        }).encode() + b"\n",
        timeout=30.0,
    )
    assert refused.returncode == 4
    assert refused.stdout == b""
    stderr_lines = refused.stderr.decode().splitlines()
    assert len(stderr_lines) == 2
    assert stderr_lines[0] == (
        "eventctl: lines 1-1 were refused by the broker and are not stored; "
        "re-run from line 1"
    )
    assert json.loads(stderr_lines[1]) == {
        "error": {
            "category": "permission_denied",
            "status": 403,
            "code": None,
            "detail": "You do not have permission to perform this operation",
            "resource_type": "gts.cf.core.events.event.v1~",
            "resource_name": None,
        },
    }


@pytest.mark.timeout(45, func_only=True)
def test_a_single_publish_of_an_unknown_type_answers_in_the_broker_order(
    test_env,
    _produce_grants_env,
):
    """A --data publish of an unregistered type answers in the broker's order:
    under the shipped policy, which allows the type check of the caller's own
    tenant, the 404 comes after the PDP and the run exits 5; under the private
    environment's grants, which refuse the type id, the 403 comes first and the
    run exits 4."""
    allowed = run_eventctl(
        test_env,
        TOKEN_PRINCIPAL_A,
        "produce",
        "--data",
        json.dumps({
            "type": UNREGISTERED_TYPE_ID,
            "subject": "unknown-type",
            "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        }),
        timeout=30.0,
    )
    assert allowed.returncode == 5
    assert allowed.stdout == b""
    assert json.loads(allowed.stderr) == {
        "error": {
            "category": "not_found",
            "status": 404,
            "code": None,
            "detail": f"event type '{UNREGISTERED_TYPE_ID}' is not registered",
            "resource_type": "gts.cf.core.events.event_type.v1~",
            "resource_name": UNREGISTERED_TYPE_ID,
        },
    }

    refused = run_eventctl(
        _produce_grants_env,
        TOKEN_BARRIER,
        "produce",
        "--data",
        json.dumps({
            "type": UNREGISTERED_TYPE_ID,
            "subject": "unknown-type",
            "subject_type": DEMO_GREETING_SUBJECT_TYPE,
        }),
        timeout=30.0,
    )
    assert refused.returncode == 4
    assert refused.stdout == b""
    assert json.loads(refused.stderr) == {
        "error": {
            "category": "permission_denied",
            "status": 403,
            "code": None,
            "detail": "You do not have permission to perform this operation",
            "resource_type": "gts.cf.core.events.event.v1~",
            "resource_name": None,
        },
    }


# ── consume rows ──────────────────────────────────────────────────────────

# The private consume environment's own topics and the event types of them the
# consume rows read: no row but theirs ever publishes to these, so a
# `--from start` read holds exactly the events the running row published, and
# the killed-run rows hold a stream nothing feeds. The pipe-produce part has two
# types of its own, so no other row reads what it publishes. The ids sit under
# the registration policy's `cf.e2e.event_broker.*` namespace like every suite
# topic's, and every type partitions on `/subject_tenant`, so one tenant's
# events land on one partition in publish order.
_EVENTCTL_TOPIC_ID = "gts.cf.core.events.topic.v1~cf.e2e.event_broker.eventctl.v1"
_EVENTCTL_OTHER_TOPIC_ID = (
    "gts.cf.core.events.topic.v1~cf.e2e.event_broker.eventctl_other.v1"
)
_EVENT_TYPE_SCOPE = "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_scope.v1~"
_EVENT_TYPE_OTHER_USER = (
    "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_other_user.v1~"
)
_EVENT_TYPE_POSITIONS = (
    "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_positions.v1~"
)
_EVENT_TYPE_SIGNALS = "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_signals.v1~"
_EVENT_TYPE_INTERRUPT = (
    "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_interrupt.v1~"
)
_EVENT_TYPE_INTERRUPT_OTHER = (
    "gts.cf.core.events.event.v1~cf.e2e.event_broker.eventctl_interrupt_other.v1~"
)


@pytest.fixture(scope="module")
def _eventctl_env(test_env, tmp_path_factory):
    """A private narrowing-policy server with two topics and six event types of
    its own for the consume rows and the pipe-produce part: principal a holds
    the per-document grants the narrowing policy gives the fixture's owner
    subject (consume on the topics, produce on the types), and principal b the
    one added grant the other-user row reads through (`consume` on the first
    topic)."""
    root = tmp_path_factory.mktemp("eventctl-consume")
    namespace = f"evbk_e2e_{uuid.uuid4().hex[:8]}"
    with FlightControlBrokerEnv(
        root,
        broker_config=lambda text, home, sidecars: _patch_config(text, home, sidecars, namespace),
        documents=[
            *_EXTRA_ENTITIES,
            _topic_instance(_EVENTCTL_TOPIC_ID),
            _topic_instance(_EVENTCTL_OTHER_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_SCOPE, _EVENTCTL_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_OTHER_USER, _EVENTCTL_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_POSITIONS, _EVENTCTL_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_SIGNALS, _EVENTCTL_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_INTERRUPT, _EVENTCTL_TOPIC_ID),
            _derived_event_type(_EVENT_TYPE_INTERRUPT_OTHER, _EVENTCTL_OTHER_TOPIC_ID),
        ],
        narrowing_policy=True,
        additional_grants=[
            {
                "subject_id": PRINCIPAL_B_SUBJECT,
                "action": "consume",
                "resource": _EVENTCTL_TOPIC_ID,
            },
        ],
        sidecars=test_env.sidecars,
    ) as pair:
        _await_topic_provisioned(pair, TOKEN_PRINCIPAL_A, _EVENTCTL_TOPIC_ID)
        _await_topic_provisioned(pair, TOKEN_PRINCIPAL_A, _EVENTCTL_OTHER_TOPIC_ID)
        yield pair


def _journal_files(data_home):
    """The journal file names in `data_home`'s one context directory, the group
    ids the CLI journaled there; empty when nothing was journaled."""
    root = Path(data_home) / "eventctl" / "ephemeral-groups"
    if not root.is_dir():
        return []
    context_dirs = list(root.iterdir())
    assert len(context_dirs) == 1, f"expected one journal context directory: {context_dirs}"
    return sorted(path.name for path in context_dirs[0].iterdir())


def _listed_group_uuids(env, token=TOKEN_PRINCIPAL_A):
    """The consumer groups the broker lists to `token`, all pages, as the bare
    UUIDs the CLI's journal file names and its kept-group warning carry."""
    prefix = "gts.cf.core.events.consumer_group.v1~"
    uuids = []
    cursor = None
    with httpx.Client(
        base_url=f"{env.base_url}{API_BASE}",
        headers=public_headers(token),
        trust_env=False,
    ) as client:
        while True:
            params = {} if cursor is None else {"cursor": cursor}
            response = client.get("/consumer-groups", params=params)
            assert response.status_code == 200, response.text
            body = response.json()
            uuids += [item["id"].removeprefix(prefix) for item in body["items"]]
            cursor = body["page_info"]["next_cursor"]
            if cursor is None:
                return uuids


def _group_has_a_subscription(env, group_id, token=TOKEN_PRINCIPAL_A):
    """Whether the group holds a subscription - the JOIN a consume run makes.
    The read pins membership only; no assignment is ever read from this
    route."""
    wire_id = f"gts.cf.core.events.consumer_group.v1~{group_id}"
    cursor = None
    with httpx.Client(
        base_url=f"{env.base_url}{API_BASE}",
        headers=public_headers(token),
        trust_env=False,
    ) as client:
        while True:
            params = {"$filter": f"consumer_group eq '{wire_id}'"}
            if cursor is not None:
                params["cursor"] = cursor
            response = client.get("/subscriptions", params=params)
            assert response.status_code == 200, response.text
            body = response.json()
            if body["items"]:
                return True
            cursor = body["page_info"]["next_cursor"]
            if cursor is None:
                return False


def _wait_until(predicate, timeout, description):
    """Polls `predicate` until it holds or `timeout` passes."""
    deadline = time.monotonic() + timeout
    while True:
        if predicate():
            return
        remaining = deadline - time.monotonic()
        assert remaining > 0, f"{description} did not happen within {timeout}s"
        time.sleep(min(0.2, remaining))


def _read_stderr_until(process, count, text, deadline, description):
    """Reads stderr until `count` lines contain `text`, with a deadline so a
    run that never writes them cannot hold the row past its own bound;
    returns the complete lines and the bytes read past the last one."""
    lines = []
    buffer = b""
    while True:
        if sum(text in line for line in lines) >= count:
            return lines, buffer
        remaining = deadline - time.monotonic()
        assert remaining > 0, (
            f"{description} never wrote {count} {text!r} lines: {lines!r}"
        )
        ready, _, _ = select.select([process.stderr], [], [], min(1.0, remaining))
        if not ready:
            continue
        chunk = os.read(process.stderr.fileno(), 65536)
        if not chunk:
            raise AssertionError(
                f"{description} ended before {count} {text!r} lines: {lines!r}"
            )
        buffer += chunk
        while b"\n" in buffer:
            line, _, buffer = buffer.partition(b"\n")
            lines.append(line.decode())


def _produce_event(env, event, *flags):
    """Produces one event with `--data` and asserts the run's own result."""
    produced = run_eventctl(env, TOKEN_PRINCIPAL_A, "produce", "--data", json.dumps(event), *flags)
    assert produced.returncode == 0
    assert produced.stderr == b""
    assert json.loads(produced.stdout) == {"id": event["id"], "outcome": "accepted"}


def _consume(
    env,
    token,
    event_type,
    *from_values,
    count=None,
    idle_timeout="30s",
    scope=None,
    subject=OWNER_SUBJECT,
    timeout=60.0,
):
    """One consume run over `event_type`, with every `--from` value as given."""
    args = ["consume", "--type", event_type]
    for value in from_values:
        args += ["--from", value]
    if scope is not None:
        args += ["--scope", scope]
    if count is not None:
        args += ["--count", str(count)]
    args += ["--idle-timeout", idle_timeout]
    return run_eventctl(env, token, *args, subject=subject, timeout=timeout)


def _delivered_events(read):
    """The events one consume run printed, one full JSON body per line."""
    assert read.returncode == 0
    assert read.stderr == b""
    return [json.loads(line) for line in read.stdout.splitlines()]


@pytest.mark.timeout(120, func_only=True)
def test_scope_user_never_shows_tenant_wide_events(_eventctl_env):
    """`consume --scope user` reads only the caller's own events and never a
    tenant-wide one, while `--scope tenant` (the default) reads every event of
    the caller's tenant (the README's "Consuming" scopes and "The two event
    terms"). Principal a produces one event of each kind of the private
    environment's scope type and reads them back both ways."""
    tenant_wide = {
        "type": _EVENT_TYPE_SCOPE,
        "id": str(uuid.uuid4()),
        "source": "eventctl-e2e",
        "subject": "scope-tenant-wide",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-06-15T10:00:00Z",
        "data": {"greeting": "tenant-wide"},
    }
    user_scoped = {
        "type": _EVENT_TYPE_SCOPE,
        "id": str(uuid.uuid4()),
        "source": "eventctl-e2e",
        "subject": "scope-owned",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-06-15T10:00:01Z",
        "data": {"greeting": "user-scoped"},
    }
    _produce_event(_eventctl_env, tenant_wide, "--scope", "tenant")
    _produce_event(_eventctl_env, user_scoped, "--scope", "user")

    tenant_read = _delivered_events(
        _consume(_eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_SCOPE, "start", count=2),
    )
    assert len(tenant_read) == 2
    partition = tenant_read[0]["partition"]
    expected_tenant_wide = {
        "id": tenant_wide["id"],
        "type": _EVENT_TYPE_SCOPE,
        "subject_tenant": OWNER_TENANT,
        "source": tenant_wide["source"],
        "subject": tenant_wide["subject"],
        "subject_type": SUBJECT_TYPE,
        "subject_owner": None,
        "occurred_at": tenant_wide["occurred_at"],
        "trace_parent": None,
        "data": tenant_wide["data"],
        "partition": partition,
        "sequence": tenant_read[0]["sequence"],
        "sequence_time": tenant_read[0]["sequence_time"],
        "meta": None,
    }
    expected_user_scoped = {
        "id": user_scoped["id"],
        "type": _EVENT_TYPE_SCOPE,
        "subject_tenant": OWNER_TENANT,
        "source": user_scoped["source"],
        "subject": user_scoped["subject"],
        "subject_type": SUBJECT_TYPE,
        "subject_owner": OWNER_SUBJECT,
        "occurred_at": user_scoped["occurred_at"],
        "trace_parent": None,
        "data": user_scoped["data"],
        "partition": partition,
        "sequence": tenant_read[1]["sequence"],
        "sequence_time": tenant_read[1]["sequence_time"],
        "meta": None,
    }
    assert tenant_read == [expected_tenant_wide, expected_user_scoped]
    assert type(partition) is int and partition >= 0
    assert tenant_read[1]["sequence"] > tenant_read[0]["sequence"] >= 1
    assert type(tenant_read[0]["sequence_time"]) is str
    assert type(tenant_read[1]["sequence_time"]) is str

    owned_read = _delivered_events(
        _consume(
            _eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_SCOPE, "start",
            scope="user", count=1,
        ),
    )
    # The tenant-wide event never matches an `only_mine` interest, so the one
    # event the run prints is the owned one, not merely the first of two.
    assert owned_read == [expected_user_scoped]


@pytest.mark.timeout(120, func_only=True)
def test_another_user_reads_the_tenant_wide_event(_eventctl_env):
    """A second principal of the same tenant reads the tenant-wide event with
    `--scope tenant` (the README's "The two event terms"). The module grants
    principal b `consume` on the environment's topic, and an `entire_tenant`
    interest delivers every event of the interest tenant, owned or not - so b
    reads the user-scoped event principal a produced as well, and the row
    asserts both deliveries in full."""
    tenant_wide = {
        "type": _EVENT_TYPE_OTHER_USER,
        "id": str(uuid.uuid4()),
        "source": "eventctl-e2e",
        "subject": "other-user-tenant-wide",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-06-15T10:00:00Z",
        "data": {"greeting": "for the whole tenant"},
    }
    user_scoped = {
        "type": _EVENT_TYPE_OTHER_USER,
        "id": str(uuid.uuid4()),
        "source": "eventctl-e2e",
        "subject": "other-user-owned",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-06-15T10:00:01Z",
        "data": {"greeting": "for principal a alone"},
    }
    _produce_event(_eventctl_env, tenant_wide, "--scope", "tenant")
    _produce_event(_eventctl_env, user_scoped, "--scope", "user")

    delivered = _delivered_events(
        _consume(
            _eventctl_env, TOKEN_PRINCIPAL_B, _EVENT_TYPE_OTHER_USER, "start",
            scope="tenant", count=2, subject=PRINCIPAL_B_SUBJECT,
        ),
    )
    assert len(delivered) == 2
    partition = delivered[0]["partition"]
    assert delivered == [
        {
            "id": tenant_wide["id"],
            "type": _EVENT_TYPE_OTHER_USER,
            "subject_tenant": OWNER_TENANT,
            "source": tenant_wide["source"],
            "subject": tenant_wide["subject"],
            "subject_type": SUBJECT_TYPE,
            "subject_owner": None,
            "occurred_at": tenant_wide["occurred_at"],
            "trace_parent": None,
            "data": tenant_wide["data"],
            "partition": partition,
            "sequence": delivered[0]["sequence"],
            "sequence_time": delivered[0]["sequence_time"],
            "meta": None,
        },
        {
            "id": user_scoped["id"],
            "type": _EVENT_TYPE_OTHER_USER,
            "subject_tenant": OWNER_TENANT,
            "source": user_scoped["source"],
            "subject": user_scoped["subject"],
            "subject_type": SUBJECT_TYPE,
            "subject_owner": OWNER_SUBJECT,
            "occurred_at": user_scoped["occurred_at"],
            "trace_parent": None,
            "data": user_scoped["data"],
            "partition": partition,
            "sequence": delivered[1]["sequence"],
            "sequence_time": delivered[1]["sequence_time"],
            "meta": None,
        },
    ]
    assert delivered[1]["sequence"] > delivered[0]["sequence"] >= 1


@pytest.mark.timeout(120, func_only=True)
def test_consume_starts_where_from_says(_eventctl_env):
    """`--from start` reads from the partition's retention floor, `--from P:N`
    resumes after the offset N a previous run printed, and `--from @RFC3339`
    starts at the first event the broker stored at or after that instant, by
    storage time (the README's "Consuming" positions). Three events of the
    private environment's positions type are read back by all three forms."""
    events = [
        {
            "type": _EVENT_TYPE_POSITIONS,
            "id": str(uuid.uuid4()),
            "source": "eventctl-e2e",
            "subject": f"positions-{number}",
            "subject_type": SUBJECT_TYPE,
            "occurred_at": "2026-06-15T10:00:00Z",
            "data": {"greeting": f"positions-{number}"},
        }
        for number in (1, 2, 3)
    ]
    _produce_event(_eventctl_env, events[0])
    # The instant the `@RFC3339` read starts from: after the first event's
    # storage is observed and before the second publish, so the first event is
    # stored before it and the second after it. A publish's own answer does
    # not prove storage: the broker's ingest pipeline drains the accepted
    # event and the backend stamps its `sequence_time` at the append, which
    # can lie after the run that published it has returned.
    first_stored = _delivered_events(
        _consume(_eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_POSITIONS, "start", count=1),
    )
    assert len(first_stored) == 1 and first_stored[0]["id"] == events[0]["id"]
    after_first = datetime.now(timezone.utc).isoformat()
    for event in events[1:]:
        _produce_event(_eventctl_env, event)

    start_read = _delivered_events(
        _consume(_eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_POSITIONS, "start", count=3),
    )
    assert len(start_read) == 3
    partition = start_read[0]["partition"]
    expected = [
        {
            "id": event["id"],
            "type": _EVENT_TYPE_POSITIONS,
            "subject_tenant": OWNER_TENANT,
            "source": event["source"],
            "subject": event["subject"],
            "subject_type": SUBJECT_TYPE,
            "subject_owner": None,
            "occurred_at": event["occurred_at"],
            "trace_parent": None,
            "data": event["data"],
            "partition": partition,
            "sequence": delivered["sequence"],
            "sequence_time": delivered["sequence_time"],
            "meta": None,
        }
        for event, delivered in zip(events, start_read)
    ]
    assert start_read == expected
    sequences = [row["sequence"] for row in start_read]
    assert sequences == sorted(sequences) and len(set(sequences)) == 3

    after_first_read = _delivered_events(
        _consume(
            _eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_POSITIONS,
            f"{partition}:{sequences[0]}", count=2,
        ),
    )
    assert after_first_read == expected[1:]

    at_read = _delivered_events(
        _consume(
            _eventctl_env, TOKEN_PRINCIPAL_A, _EVENT_TYPE_POSITIONS,
            f"@{after_first}", count=2,
        ),
    )
    assert at_read == expected[1:]


# The parts of the interrupt-and-kill row, one parametrized case each. The
# signals are Unix-only.
_INTERRUPT_PARTS = (
    "an_interrupted_consume_deletes_its_group",
    "a_killed_consume_leaves_its_group_and_journal",
    "the_next_consume_sweeps_a_dead_group_after_its_session",
    "a_live_consume_is_never_swept",
    "an_interrupted_pipe_produce_names_its_unsent_lines",
)

# How long one dead consume run's group stays unsweepable after its stream
# died: the JOIN's session_timeout, which the consume CLI's consumer sends at
# the SDK builder's default of 60 s, plus one retry run's own bound (a 2 s
# idle and the 5 s cleanup, with the prepare phase), plus slack.
_SWEEP_DEADLINE_S = 90


def _spawn_held_consume(env, data_home):
    """Starts a consume run that holds: the one event `--count 1` asks for is
    of a type nothing publishes, so the run stays on its open stream until a
    signal ends it or its 60 s idle backstop fires."""
    return spawn_eventctl(
        env,
        TOKEN_PRINCIPAL_A,
        "consume",
        "--type",
        _EVENT_TYPE_SIGNALS,
        "--count",
        "1",
        "--idle-timeout",
        "60s",
        data_home=data_home,
    )


def _wait_for_the_run_to_hold(env, data_home):
    """Waits until the run's ephemeral group exists and its member has JOINed:
    the journal file names the group, and the group list and the group's
    subscription confirm it server-side. Returns the group id."""
    _wait_until(lambda: _journal_files(data_home), 15, "the run's journal file")
    group_id = _journal_files(data_home)[0]
    _wait_until(
        lambda: group_id in _listed_group_uuids(env), 15, f"group {group_id} in the list",
    )
    _wait_until(
        lambda: _group_has_a_subscription(env, group_id),
        15,
        f"group {group_id}'s subscription",
    )
    return group_id


def _kill(process):
    """Ends `process` with SIGKILL and returns its negative-signal status."""
    process.kill()
    return process.wait(timeout=10)


def _an_interrupted_consume_deletes_its_group(env, tmp_path):
    """A SIGINT during a held consume ends the run at 130 within 10 s (the 5 s
    cleanup bound plus 5 s slack) and deletes the group: the group list no
    longer shows it and the journal file is gone."""
    process = _spawn_held_consume(env, tmp_path)
    try:
        group_id = _wait_for_the_run_to_hold(env, tmp_path)
        process.send_signal(signal.SIGINT)
        assert process.wait(timeout=10) == 130
        assert group_id not in _listed_group_uuids(env)
        assert _journal_files(tmp_path) == []
    finally:
        if process.poll() is None:
            _kill(process)


def _a_killed_consume_leaves_its_group_and_journal(env, tmp_path):
    """A SIGKILLed consume cannot clean up: its group still shows in the group
    list and its journal file is still in place."""
    process = _spawn_held_consume(env, tmp_path)
    try:
        group_id = _wait_for_the_run_to_hold(env, tmp_path)
        assert _kill(process) == -signal.SIGKILL
        assert group_id in _listed_group_uuids(env)
        assert _journal_files(tmp_path) == [group_id]
    finally:
        if process.poll() is None:
            _kill(process)


def _the_next_consume_sweeps_a_dead_group_after_its_session(env, tmp_path):
    """The next consume on the context sweeps the dead group and removes its
    journal file, but only once the dead member's session has expired: the
    delete is refused while the session lives, so the run warns, keeps the
    file and goes on. The row retries the consume until the file is gone
    within the session timeout plus one run's own bound."""
    killed = _spawn_held_consume(env, tmp_path)
    try:
        group_id = _wait_for_the_run_to_hold(env, tmp_path)
        assert _kill(killed) == -signal.SIGKILL
    finally:
        if killed.poll() is None:
            _kill(killed)

    kept = run_eventctl(
        env,
        TOKEN_PRINCIPAL_A,
        "consume",
        "--type",
        _EVENT_TYPE_SIGNALS,
        "--count",
        "1",
        "--idle-timeout",
        "2s",
        data_home=tmp_path,
        timeout=30.0,
    )
    assert kept.returncode == 10
    assert kept.stderr.decode().splitlines() == [
        f"eventctl: cannot delete the group {group_id}; "
        "its journal file is kept for the next run's sweep",
        "eventctl: --idle-timeout reached after 0 of 1 events",
    ]
    assert _journal_files(tmp_path) == [group_id]
    assert group_id in _listed_group_uuids(env)

    killed_at = time.monotonic()
    while _journal_files(tmp_path):
        assert time.monotonic() - killed_at < _SWEEP_DEADLINE_S, (
            f"the dead group {group_id} was not swept within {_SWEEP_DEADLINE_S}s"
        )
        retry = run_eventctl(
            env,
            TOKEN_PRINCIPAL_A,
            "consume",
            "--type",
            _EVENT_TYPE_SIGNALS,
            "--count",
            "1",
            "--idle-timeout",
            "2s",
            data_home=tmp_path,
            timeout=30.0,
        )
        assert retry.returncode == 10
        assert retry.stderr.decode().splitlines()[-1] == (
            "eventctl: --idle-timeout reached after 0 of 1 events"
        )
    assert group_id not in _listed_group_uuids(env)


def _a_live_consume_is_never_swept(env, tmp_path):
    """A second consume on the context skips the journal file a live run still
    holds the lock on: no delete is attempted, the live group stays and the
    live run goes on, and it still cleans up its own group when it ends."""
    live = _spawn_held_consume(env, tmp_path)
    try:
        group_id = _wait_for_the_run_to_hold(env, tmp_path)
        second = run_eventctl(
            env,
            TOKEN_PRINCIPAL_A,
            "consume",
            "--type",
            _EVENT_TYPE_SIGNALS,
            "--count",
            "1",
            "--idle-timeout",
            "2s",
            data_home=tmp_path,
            timeout=30.0,
        )
        assert second.returncode == 10
        assert second.stderr.decode().splitlines() == [
            "eventctl: --idle-timeout reached after 0 of 1 events",
        ]
        assert live.poll() is None
        assert group_id in _listed_group_uuids(env)
        assert _journal_files(tmp_path) == [group_id]

        live.send_signal(signal.SIGINT)
        assert live.wait(timeout=10) == 130
        assert _journal_files(tmp_path) == []
        assert group_id not in _listed_group_uuids(env)
    finally:
        if live.poll() is None:
            _kill(live)


# The bound on each step of the pipe-produce part before its signal, and on each
# request its relay forwards.
_PIPE_STEP_BOUND_S = 30

# The headers that describe one connection or the framing of one message: the
# relay's two sides each write their own.
_PER_CONNECTION_HEADERS = {"connection", "content-length", "host", "transfer-encoding"}


class _HoldingRelay(ThreadingHTTPServer):
    """Forwards every request to the broker at `base_url` and its answer back,
    except the type read of `held_type`: that one sets `holding` and stays
    unanswered until `free` is set."""

    # Closing the server joins the request threads.
    daemon_threads = False

    def __init__(self, base_url, held_type):
        self.broker = urlsplit(base_url).netloc
        self.held_type = held_type
        self.holding = threading.Event()
        self.free = threading.Event()
        self.failures = []
        super().__init__(("127.0.0.1", 0), _RelayedRequest)

    @property
    def host(self):
        return f"127.0.0.1:{self.server_port}"

    def handle_error(self, request, client_address):
        # The exception's type only: its text could quote a request header.
        self.failures.append(f"a request ended in {sys.exc_info()[0].__name__}")


class _RelayedRequest(BaseHTTPRequestHandler):
    def do_GET(self):
        url = urlsplit(self.path)
        type_filter = "".join(parse_qs(url.query).get("$filter", []))
        if url.path == f"{API_BASE}/event-types" and self.server.held_type in type_filter:
            self.server.holding.set()
            self.server.free.wait()
            return
        self._forward()

    def do_POST(self):
        self._forward()

    def _forward(self):
        body = self.rfile.read(int(self.headers.get("content-length", "0")))
        broker = http.client.HTTPConnection(self.server.broker, timeout=_PIPE_STEP_BOUND_S)
        try:
            broker.request(self.command, self.path, body or None, self._end_to_end(self.headers))
            answer = broker.getresponse()
            answer_body = answer.read()
        finally:
            broker.close()
        self.send_response_only(answer.status, answer.reason)
        for name, value in self._end_to_end(answer.headers).items():
            self.send_header(name, value)
        self.send_header("content-length", str(len(answer_body)))
        self.end_headers()
        self.wfile.write(answer_body)

    @staticmethod
    def _end_to_end(headers):
        return {
            name: value
            for name, value in headers.items()
            if name.lower() not in _PER_CONNECTION_HEADERS
        }

    def log_message(self, format, *args):
        pass


@contextmanager
def _holding_relay(base_url, held_type):
    relay = _HoldingRelay(base_url, held_type)
    thread = threading.Thread(target=relay.serve_forever, kwargs={"poll_interval": 0.05})
    thread.start()
    try:
        yield relay
    finally:
        relay.free.set()
        relay.shutdown()
        relay.server_close()
        thread.join()


def _an_interrupted_pipe_produce_names_its_unsent_lines(env):
    """A SIGINT while a line is read and not sent ends the run at 130 and names
    the line to re-run from (`tail -n +N`, the README's "Re-running a pipe
    produce"). Line 1 is published and reported. Line 2 is of another type, and
    a relay between the CLI and the broker never answers the read of that type.
    While that read runs, the pipe loop waits only for its answer or a signal,
    and line 2 is in no batch yet, so no linger runs. Each step waits for a
    fact: line 2 is written after the `--debug` line of line 1's publish, the
    signal is sent once the relay holds the type read, and stdin stays open
    until the run has ended, so no end of input competes with the signal."""
    first_line, second_line = (
        json.dumps({
            "type": event_type,
            "subject": subject,
            "subject_type": SUBJECT_TYPE,
        }).encode() + b"\n"
        for event_type, subject in (
            (_EVENT_TYPE_INTERRUPT, "interrupted-1"),
            (_EVENT_TYPE_INTERRUPT_OTHER, "interrupted-2"),
        )
    )
    with _holding_relay(env.base_url, _EVENT_TYPE_INTERRUPT_OTHER) as relay:
        process = spawn_eventctl(
            SimpleNamespace(base_url=f"http://{relay.host}"),
            TOKEN_PRINCIPAL_A,
            "produce",
            "--debug",
        )
        try:
            process.stdin.write(first_line)
            process.stdin.flush()
            debug_lines, stderr_buffer = _read_stderr_until(
                process,
                1,
                "publish_batch",
                time.monotonic() + _PIPE_STEP_BOUND_S,
                "the interrupted pipe produce",
            )
            process.stdin.write(second_line)
            process.stdin.flush()
            assert relay.holding.wait(_PIPE_STEP_BOUND_S), (
                f"no type read of line 2: exit {process.poll()}, relay {relay.failures}"
            )
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=10) == 130
            process.stdin.close()
            stderr_lines = debug_lines + (
                (stderr_buffer + process.stderr.read()).decode().splitlines()
            )
            out_lines = process.stdout.read().splitlines()
        finally:
            if process.poll() is None:
                _kill(process)
    assert relay.failures == []

    assert len(stderr_lines) == 2, stderr_lines
    assert re.fullmatch(
        rf"eventctl debug: publish_batch {re.escape(relay.host)}: ok in \d+ms", stderr_lines[0]
    ), stderr_lines
    assert stderr_lines[1] == "eventctl: lines 2-2 were read and not sent; re-run from line 2"

    assert len(out_lines) == 1, out_lines
    result = json.loads(out_lines[0])
    assert result == {"line": 1, "id": str(uuid.UUID(result["id"])), "outcome": "accepted"}


@pytest.mark.skipif(sys.platform == "win32", reason="the parts use Unix signals and pipes")
@pytest.mark.timeout(240, func_only=True)
@pytest.mark.parametrize("part", _INTERRUPT_PARTS, ids=_INTERRUPT_PARTS)
def test_interrupt_and_kill_leave_no_group_behind(part, tmp_path, _eventctl_env):
    """A signal or a kill never leaves the ephemeral group of a consume behind
    (the README's "Consuming" journal and sweep): an interrupted consume
    deletes its group within 10 s; a SIGKILLed one leaves its group and its
    journal file; the next consume on the context sweeps them, but only once
    the dead member's session has expired, within 90 s of the kill; a live
    consume's file is never swept; and an interrupt during a pipe produce names
    the unsent lines and the line to re-run from. Every part runs in the
    private environment: the consume parts hold on its signals type, which
    nothing publishes to, and the pipe-produce part publishes one event of the
    first of its two interrupt types."""
    if part == "an_interrupted_consume_deletes_its_group":
        _an_interrupted_consume_deletes_its_group(_eventctl_env, tmp_path)
    elif part == "a_killed_consume_leaves_its_group_and_journal":
        _a_killed_consume_leaves_its_group_and_journal(_eventctl_env, tmp_path)
    elif part == "the_next_consume_sweeps_a_dead_group_after_its_session":
        _the_next_consume_sweeps_a_dead_group_after_its_session(_eventctl_env, tmp_path)
    elif part == "a_live_consume_is_never_swept":
        _a_live_consume_is_never_swept(_eventctl_env, tmp_path)
    else:
        assert part == "an_interrupted_pipe_produce_names_its_unsent_lines"
        _an_interrupted_pipe_produce_names_its_unsent_lines(_eventctl_env)
