"""Drives the ``eventctl`` binary over the session broker.

The tests are read-only.  The child process gets an environment built from
scratch, so no ``EVENTCTL_*`` variable of the machine running the suite leaks in.
``HOME`` and ``XDG_CONFIG_HOME`` point at a directory that holds no config file,
so the CLI never reads the config file of whoever runs the suite; a test that
needs a config file passes ``EVENTCTL_CONFIG``, the override the suite supports.
"""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path

import httpx

from .conftest import OWNER_SUBJECT, OWNER_TENANT, TOKEN_PRINCIPAL_A, public_headers
from .topology import _artifact

EVENTCTL_TIMEOUT = 5.0

DEMO_TOPIC_ID = "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"
DEMO_GREETING_ID = "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~"
DEMO_SPREAD_ID = "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~"

# With both unset the CLI falls back to the passwd home and reads the developer's config file.
NO_CONFIG_HOME = os.path.join(tempfile.gettempdir(), "eventctl-e2e-no-config-home")


def run_eventctl(test_env, token, *args):
    env = {
        "PATH": os.environ["PATH"],
        "HOME": NO_CONFIG_HOME,
        "XDG_CONFIG_HOME": NO_CONFIG_HOME,
        "EVENTCTL_BROKER": test_env.base_url,
        "EVENTCTL_TOKEN": token,
        "EVENTCTL_IDENTITY_SUBJECT": OWNER_SUBJECT,
        "EVENTCTL_IDENTITY_TENANT": OWNER_TENANT,
    }
    if "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    return subprocess.run(
        [str(_artifact("EVENTCTL_BINARY")), *args],
        env=env,
        capture_output=True,
        timeout=EVENTCTL_TIMEOUT,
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
    done = run_eventctl(test_env, "this-is-not-a-valid-jwt", "topic", "list")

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
