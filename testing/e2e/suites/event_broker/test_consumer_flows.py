"""Consumer-only end-to-end flow scenarios (consumer/flows/1.01-1.04).

These tests exercise multi-step journeys that don't fit neatly in a single
scenario domain:

- 1.01: Two-consumer rebalance - both consumers stream concurrently and each
  receives the events of its own partitions and of no other.
- 1.02: PositionsNotSet recovery - SDK-style re-SEEK loop after a 409.
- 1.03: Path-A consumer with persistent offset store - reconnect from exact
  last-processed offset.
- 1.04: Leave triggers gain+terminate - the stream of the member that gains the
  leaver's partitions ends; the member re-JOINs and streams from its recorded
  positions. With three members, the two that stay split every partition between
  them.
"""

from __future__ import annotations

import asyncio
import uuid
from contextlib import AsyncExitStack
from datetime import datetime, timezone

import pytest

from .conftest import (
    API_BASE,
    DEFAULT_SUBJECT_ID,
    DEFAULT_TENANT_ID,
    EVENT_TYPE_GROUP_KEYED,
    EVENT_TYPE_STREAM,
    SUBJECT_TYPE,
    TOPIC_GROUP_KEYED,
    TOPIC_STREAM,
    TRACE_ID,
)
from .test_publish_consume import _stream_instant
from .test_consumer_subscriptions import (
    _created_subscription_id,
    _member_stream,
    _subscription_created_at,
)


def _now() -> str:
    return datetime.now(timezone.utc).isoformat()


async def _publish_stored(client, event):
    """Publish `event` and return once the broker has stored it."""
    published = await client.post(
        "/events", json=event, headers={"Prefer": "wait=10"}, timeout=12
    )
    assert (
        published.status_code,
        published.content,
        published.headers.get("preference-applied"),
    ) == (201, b"", "wait=10"), published.text


async def test_two_consumer_rebalance(api, group_keys):
    """scenario: consumer/flows/1.01-flow-two-consumer-rebalance.md"""
    topic = TOPIC_GROUP_KEYED
    event_type = EVENT_TYPE_GROUP_KEYED
    partitions = list(range(4))
    interest = {
        "topic": topic,
        "subject_tenant": DEFAULT_TENANT_ID,
        "ownership_filter": "entire_tenant",
        "types": [event_type],
    }
    event = {
        "type": event_type,
        "subject_tenant": DEFAULT_TENANT_ID,
        "source": "e2e-test",
        "subject": "s1",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-01-19T10:20:30Z",
    }
    async with api() as client, AsyncExitStack() as stack:
        heads = {}
        for partition in partitions:
            manifest = await client.get(
                "/topics/segments", params={"topic": topic, "partition": partition}
            )
            assert (manifest.status_code, manifest.headers["content-type"]) == (
                200,
                "application/json",
            )
            snapshot = manifest.json()
            assert snapshot["topic"] == topic and snapshot["partition"] == partition
            assert set(snapshot) == {
                "topic",
                "partition",
                "start_sequence",
                "end_sequence",
                "start_time",
                "end_time",
                "segments",
            }
            assert isinstance(snapshot["segments"], list)
            head = snapshot["end_sequence"]
            assert type(head) is int and head >= 0
            heads[partition] = head
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        sub_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{sub_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        member = {
            "id": sub_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == member
        assert joined.json() == {
            **member,
            "interests": [{**member["interests"][0], "unmatched_types": []}],
        }
        requested = [{"partition": p, "value": "latest"} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{sub_id}:seek",
            json={"topology_version": 1, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": heads[p]} for p in partitions]},
        }
        reader = await stack.enter_async_context(_member_stream(api, sub_id, "sse"))
        baseline = await reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {"topic": topic, "partition": p, "offset": heads[p], "last_examined": heads[p]}
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        positions = {}
        for p in partitions:
            sent = {
                **event,
                "id": f"17e20000-0000-4000-8000-{4100 + p:012d}",
                "data": {"k": group_keys[p]},
            }
            await _publish_stored(client, sent)
            frame = await reader.await_kind("event", timeout=5)
            payload = frame["payload"]
            assert type(payload["sequence"]) is int and payload["sequence"] > heads[p]
            assert _stream_instant(payload["occurred_at"]) == _stream_instant(sent["occurred_at"])
            _stream_instant(payload["sequence_time"])
            assert frame == {
                "kind": "event",
                "payload": {
                    **sent,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "partition": p,
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            }
            positions[p] = payload["sequence"]
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-b",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        peer_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{peer_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        assert peer_id != sub_id
        kept, gained = partitions[:2], partitions[2:]
        if uuid.UUID(sub_id) > uuid.UUID(peer_id):
            kept, gained = gained, kept
        peer = {
            "id": peer_id,
            "consumer_group": group_id,
            "client_agent": "consumer-b",
            "assigned": [{"topic": topic, "partition": p} for p in gained],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 2,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == peer
        assert joined.json() == {
            **peer,
            "interests": [{**peer["interests"][0], "unmatched_types": []}],
        }
        current = await client.get(f"/subscriptions/{sub_id}")
        assert (current.status_code, current.headers["content-type"]) == (200, "application/json")
        assert current.json() == {
            **member,
            "topology_version": 2,
            "assigned": [{"topic": topic, "partition": p} for p in kept],
        }
        first_parts = {a["partition"] for a in current.json()["assigned"]}
        second_parts = {a["partition"] for a in peer["assigned"]}
        assert first_parts.isdisjoint(second_parts)
        assert first_parts | second_parts == set(partitions)
        pushed = await reader.await_kind("topology", timeout=10)
        assert pushed == {
            "kind": "topology",
            "topology_version": 2,
            "assigned": [
                {"topic": topic, "partition": p,
                 "offset": positions[p], "last_examined": positions[p]}
                for p in kept
            ],
        }
        requested = [{"partition": p, "value": "latest"} for p in gained]
        seek = await client.post(
            f"/subscriptions/{peer_id}:seek",
            json={"topology_version": 2, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": positions[p]} for p in gained]},
        }
        peer_reader = await stack.enter_async_context(_member_stream(api, peer_id, "sse"))
        baseline = await peer_reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 2,
            "assigned": [
                {"topic": topic, "partition": p,
                 "offset": positions[p], "last_examined": positions[p]}
                for p in gained
            ],
        }
        assert baseline == ("topology", topology)
        owners = {
            p: member_reader
            for member_reader, own in ((reader, kept), (peer_reader, gained))
            for p in own
        }
        # A session reads every partition that has events once before it reads one of them
        # again. A member still reading a partition it lost would get that partition's event
        # of turn 0, which the owner has received by then, before its own event of turn 2.
        for turn in range(3):
            for p in partitions:
                sent = {
                    **event,
                    "id": f"17e20000-0000-4000-8000-{4110 + 10 * turn + p:012d}",
                    "data": {"k": group_keys[p]},
                }
                await _publish_stored(client, sent)
                frame = await owners[p].await_kind("event", timeout=5)
                payload = frame["payload"]
                assert frame == {
                    "kind": "event",
                    "payload": {
                        **sent,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "partition": p,
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                }
                assert type(payload["sequence"]) is int and payload["sequence"] > positions[p]
                assert _stream_instant(payload["occurred_at"]) == _stream_instant(
                    sent["occurred_at"]
                )
                _stream_instant(payload["sequence_time"])
                positions[p] = payload["sequence"]


@pytest.mark.timeout(5, func_only=True)
async def test_positions_not_set_recovery(api):
    """scenario: consumer/flows/1.02-flow-positions-not-set-recovery.md"""
    topic = TOPIC_STREAM
    event_type = EVENT_TYPE_STREAM
    partitions = [0]
    interest = {
        "topic": topic,
        "subject_tenant": DEFAULT_TENANT_ID,
        "ownership_filter": "entire_tenant",
        "types": [event_type],
    }
    async with api() as client, AsyncExitStack() as stack:
        event = {
            "id": "17e20000-0000-4000-8000-000000003001",
            "type": event_type,
            "subject_tenant": DEFAULT_TENANT_ID,
            "source": "e2e-test",
            "subject": "s1",
            "subject_type": SUBJECT_TYPE,
            "occurred_at": "2026-01-19T10:20:30Z",
        }
        marker = {**event, "id": "17e20000-0000-4000-8000-000000003000"}
        fence = await client.post("/events", json=marker, headers={"Prefer": "wait=10"}, timeout=12)
        assert (fence.status_code, fence.content, fence.headers.get("preference-applied")) == (
            201,
            b"",
            "wait=10",
        )
        heads = {}
        for partition in partitions:
            manifest = await client.get(
                "/topics/segments", params={"topic": topic, "partition": partition}
            )
            assert (manifest.status_code, manifest.headers["content-type"]) == (
                200,
                "application/json",
            )
            snapshot = manifest.json()
            assert snapshot["topic"] == topic and snapshot["partition"] == partition
            assert set(snapshot) == {
                "topic",
                "partition",
                "start_sequence",
                "end_sequence",
                "start_time",
                "end_time",
                "segments",
            }
            assert isinstance(snapshot["segments"], list)
            head = snapshot["end_sequence"]
            assert type(head) is int and head >= 0
            heads[partition] = head
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        sub_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{sub_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        member = {
            "id": sub_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == member
        assert joined.json() == {
            **member,
            "interests": [{**member["interests"][0], "unmatched_types": []}],
        }
        for _ in range(2):
            async with client.stream(
                "GET",
                "/events:stream",
                params={"subscription": sub_id},
                headers={"Accept": "multipart/mixed"},
            ) as refused:
                assert refused.status_code == 409
                await refused.aread()
            assert (refused.status_code, refused.headers["content-type"]) == (
                409,
                "application/problem+json",
            )
            assert refused.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
                "title": "Failed Precondition",
                "status": 409,
                "detail": "Operation precondition not met",
                "instance": f"{API_BASE}/events:stream",
                "trace_id": TRACE_ID,
                "context": {
                    "resource_type": "gts.cf.core.events.subscription.v1~",
                    "violations": [
                        {
                            "type": "positions_not_set",
                            "subject": f"{topic}:{p}",
                            "description": (
                                f"call POST /v1/subscriptions/{sub_id}:seek "
                                "before re-opening the stream"
                            ),
                        }
                        for p in partitions
                    ],
                },
            }
        requested = [{"partition": p, "value": "earliest"} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{sub_id}:seek",
            json={"topology_version": 1, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": 0} for p in partitions]},
        }
        reader = await stack.enter_async_context(_member_stream(api, sub_id, "stream"))
        baseline = await reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {"topic": topic, "partition": p, "offset": 0, "last_examined": 0}
                for p in partitions
            ],
        }
        assert baseline == topology
        original_group = group_id
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        assert group_id != original_group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "history-reader",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        witness_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{witness_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        witness = {
            "id": witness_id,
            "consumer_group": group_id,
            "client_agent": "history-reader",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == witness
        assert joined.json() == {
            **witness,
            "interests": [{**witness["interests"][0], "unmatched_types": []}],
        }
        requested = [{"partition": p, "value": "earliest"} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{witness_id}:seek",
            json={"topology_version": 1, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": 0} for p in partitions]},
        }
        witness_reader = await stack.enter_async_context(_member_stream(api, witness_id, "sse"))
        baseline = await witness_reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {"topic": topic, "partition": p, "offset": 0, "last_examined": 0}
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        group_id = original_group
        deadline = asyncio.get_running_loop().time() + 5
        sequence = 0
        while sequence < heads[0]:
            remaining = deadline - asyncio.get_running_loop().time()
            assert remaining > 0
            stored = await witness_reader.await_kind("event", timeout=remaining)
            remaining = deadline - asyncio.get_running_loop().time()
            assert remaining > 0
            observed = await reader.await_kind("event", timeout=remaining)
            assert observed == stored
            assert set(stored) == {"kind", "payload"} and stored["kind"] == "event"
            payload = stored["payload"]
            assert payload["partition"] == 0 and type(payload["sequence"]) is int
            assert sequence < payload["sequence"] <= heads[0]
            sequence = payload["sequence"]
        assert sequence == heads[0] and sequence > 0
        assert _stream_instant(payload["occurred_at"]) == _stream_instant(marker["occurred_at"])
        _stream_instant(payload["sequence_time"])
        assert stored == {
            "kind": "event",
            "payload": {
                **marker,
                "occurred_at": payload["occurred_at"],
                "partition": 0,
                "sequence": sequence,
                "sequence_time": payload["sequence_time"],
                "trace_parent": None,
                "data": None,
            },
        }
        event["id"] = "17e20000-0000-4000-8000-000000003001"
        publish = await client.post("/events", json=event)
        assert (publish.status_code, publish.content) == (202, b"")
        deadline = asyncio.get_running_loop().time() + 5
        stored = await witness_reader.await_kind("event", timeout=5)
        remaining = deadline - asyncio.get_running_loop().time()
        assert remaining > 0
        delivered = await reader.await_kind("event", timeout=remaining)
        payload = stored["payload"]
        assert type(payload["sequence"]) is int and payload["sequence"] > sequence
        assert _stream_instant(payload["occurred_at"]) == _stream_instant(event["occurred_at"])
        _stream_instant(payload["sequence_time"])
        assert (
            delivered
            == stored
            == {
                "kind": "event",
                "payload": {
                    **event,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": None,
                    "partition": 0,
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            }
        )
        sequence = delivered["payload"]["sequence"]


@pytest.mark.backend_sensitive
@pytest.mark.timeout(5, func_only=True)
async def test_path_a_consumer_reconnects_from_exact_offset(api, test_env):
    """scenario: consumer/flows/1.03-flow-path-a-consumer-with-db.md"""
    topic = TOPIC_STREAM
    event_type = EVENT_TYPE_STREAM
    partitions = [0]
    interest = {
        "topic": topic,
        "subject_tenant": DEFAULT_TENANT_ID,
        "ownership_filter": "entire_tenant",
        "types": [event_type],
    }
    async with api() as client, AsyncExitStack() as stack:
        event = {
            "id": "17e20000-0000-4000-8000-000000003101",
            "type": event_type,
            "subject_tenant": DEFAULT_TENANT_ID,
            "source": "e2e-test",
            "subject": "s1",
            "subject_type": SUBJECT_TYPE,
            "occurred_at": "2026-01-19T10:20:30Z",
        }
        marker = {**event, "id": "17e20000-0000-4000-8000-000000003100"}
        fence = await client.post("/events", json=marker, headers={"Prefer": "wait=10"}, timeout=12)
        assert (fence.status_code, fence.content, fence.headers.get("preference-applied")) == (
            201,
            b"",
            "wait=10",
        )
        heads = {}
        for partition in partitions:
            manifest = await client.get(
                "/topics/segments", params={"topic": topic, "partition": partition}
            )
            assert (manifest.status_code, manifest.headers["content-type"]) == (
                200,
                "application/json",
            )
            snapshot = manifest.json()
            assert snapshot["topic"] == topic and snapshot["partition"] == partition
            assert set(snapshot) == {
                "topic",
                "partition",
                "start_sequence",
                "end_sequence",
                "start_time",
                "end_time",
                "segments",
            }
            assert isinstance(snapshot["segments"], list)
            head = snapshot["end_sequence"]
            assert type(head) is int and head >= 0
            heads[partition] = head
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        sub_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{sub_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        member = {
            "id": sub_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == member
        assert joined.json() == {
            **member,
            "interests": [{**member["interests"][0], "unmatched_types": []}],
        }
        requested = [{"partition": p, "value": "earliest"} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{sub_id}:seek",
            json={"topology_version": 1, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": 0} for p in partitions]},
        }
        original_stream = await stack.enter_async_context(AsyncExitStack())
        reader = await original_stream.enter_async_context(_member_stream(api, sub_id, "sse"))
        baseline = await reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {"topic": topic, "partition": p, "offset": 0, "last_examined": 0}
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        original_group = group_id
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        assert group_id != original_group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "history-reader",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        witness_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{witness_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        witness = {
            "id": witness_id,
            "consumer_group": group_id,
            "client_agent": "history-reader",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == witness
        assert joined.json() == {
            **witness,
            "interests": [{**witness["interests"][0], "unmatched_types": []}],
        }
        requested = [{"partition": p, "value": "earliest"} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{witness_id}:seek",
            json={"topology_version": 1, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": 0} for p in partitions]},
        }
        witness_reader = await stack.enter_async_context(_member_stream(api, witness_id, "sse"))
        baseline = await witness_reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {"topic": topic, "partition": p, "offset": 0, "last_examined": 0}
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        group_id = original_group
        deadline = asyncio.get_running_loop().time() + 5
        sequence = 0
        while sequence < heads[0]:
            remaining = deadline - asyncio.get_running_loop().time()
            assert remaining > 0
            stored = await witness_reader.await_kind("event", timeout=remaining)
            remaining = deadline - asyncio.get_running_loop().time()
            assert remaining > 0
            observed = await reader.await_kind("event", timeout=remaining)
            assert observed == stored
            assert set(stored) == {"kind", "payload"} and stored["kind"] == "event"
            payload = stored["payload"]
            assert payload["partition"] == 0 and type(payload["sequence"]) is int
            assert sequence < payload["sequence"] <= heads[0]
            sequence = payload["sequence"]
        assert sequence == heads[0] and sequence > 0
        assert _stream_instant(payload["occurred_at"]) == _stream_instant(marker["occurred_at"])
        _stream_instant(payload["sequence_time"])
        assert stored == {
            "kind": "event",
            "payload": {
                **marker,
                "occurred_at": payload["occurred_at"],
                "partition": 0,
                "sequence": sequence,
                "sequence_time": payload["sequence_time"],
                "trace_parent": None,
                "data": None,
            },
        }
        event["id"] = "17e20000-0000-4000-8000-000000003101"
        publish = await client.post("/events", json=event)
        assert (publish.status_code, publish.content) == (202, b"")
        deadline = asyncio.get_running_loop().time() + 5
        stored = await witness_reader.await_kind("event", timeout=5)
        remaining = deadline - asyncio.get_running_loop().time()
        assert remaining > 0
        delivered = await reader.await_kind("event", timeout=remaining)
        payload = stored["payload"]
        assert type(payload["sequence"]) is int and payload["sequence"] > sequence
        assert _stream_instant(payload["occurred_at"]) == _stream_instant(event["occurred_at"])
        _stream_instant(payload["sequence_time"])
        assert (
            delivered
            == stored
            == {
                "kind": "event",
                "payload": {
                    **event,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": None,
                    "partition": 0,
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            }
        )
        sequence = delivered["payload"]["sequence"]
        persisted = sequence
        await original_stream.aclose()
        # A stale SEEK passes the lease check only after release, then fails before any write.
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 1
        async with asyncio.timeout_at(deadline):
            while True:
                probe = await client.post(
                    f"/subscriptions/{sub_id}:seek",
                    json={
                        "topology_version": member["topology_version"] + 1,
                        "positions": {topic: [{"partition": 0, "value": "earliest"}]},
                    },
                    timeout=deadline - loop.time(),
                )
                assert probe.headers["content-type"] == "application/problem+json"
                assert probe.status_code in (409, 412)
                held = probe.status_code == 409
                reason, description = (
                    (
                        "streaming_in_progress",
                        "one stream per subscription; a second stream or a SEEK "
                        "is refused while it is open",
                    )
                    if held
                    else (
                        "topology_version_mismatch",
                        "subscription topology changed; re-read the subscription and re-seek",
                    )
                )
                assert probe.json() == {
                    "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
                    "title": "Failed Precondition",
                    "status": 409 if held else 412,
                    "detail": "Operation precondition not met",
                    "instance": f"{API_BASE}/subscriptions/{sub_id}:seek",
                    "trace_id": TRACE_ID,
                    "context": {
                        "resource_type": "gts.cf.core.events.subscription.v1~",
                        "violations": [
                            {"type": reason, "subject": sub_id, "description": description}
                        ],
                    },
                }
                if not held:
                    break
                await asyncio.sleep(0.05)
        event["id"] = "17e20000-0000-4000-8000-000000003102"
        publish = await client.post("/events", json=event)
        assert (publish.status_code, publish.content) == (202, b"")
        kind, stored = await witness_reader.next_frame(timeout=5)
        assert kind == "event"
        payload = stored["payload"]
        assert type(payload["sequence"]) is int and payload["sequence"] > sequence
        assert _stream_instant(payload["occurred_at"]) == _stream_instant(event["occurred_at"])
        _stream_instant(payload["sequence_time"])
        assert stored == {
            "kind": "event",
            "payload": {
                **event,
                "occurred_at": payload["occurred_at"],
                "trace_parent": None,
                "data": None,
                "partition": 0,
                "sequence": payload["sequence"],
                "sequence_time": payload["sequence_time"],
            },
        }
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        replacement_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{replacement_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        replacement = {
            "id": replacement_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 2,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == replacement
        assert joined.json() == {
            **replacement,
            "interests": [{**replacement["interests"][0], "unmatched_types": []}],
        }
        assert replacement_id != sub_id
        absent = await client.get(f"/subscriptions/{sub_id}")
        assert (absent.status_code, absent.headers["content-type"]) == (
            404,
            "application/problem+json",
        )
        assert absent.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": f"subscription '{sub_id}' does not exist",
            "instance": f"{API_BASE}/subscriptions/{sub_id}",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.cf.core.events.subscription.v1~",
                "resource_name": sub_id,
            },
        }
        requested = [{"partition": p, "value": persisted} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{replacement_id}:seek",
            json={
                "topology_version": replacement["topology_version"],
                "positions": {topic: requested},
            },
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": persisted} for p in partitions]},
        }
        reader = await stack.enter_async_context(_member_stream(api, replacement_id, "sse"))
        baseline = await reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 2,
            "assigned": [
                {"topic": topic, "partition": p, "offset": persisted, "last_examined": persisted}
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        assert await reader.next_frame(timeout=5) == ("event", stored)


@pytest.mark.parametrize("disconnect", [False, True], ids=["delete", "disconnect"])
@pytest.mark.timeout(20, func_only=True)
async def test_gain_and_terminate(api, group_keys, disconnect):
    """scenario: consumer/flows/1.04-flow-leave-triggers-gain-terminate.md"""
    topic = TOPIC_GROUP_KEYED
    event_type = EVENT_TYPE_GROUP_KEYED
    partitions = list(range(4))
    interest = {
        "topic": topic,
        "subject_tenant": DEFAULT_TENANT_ID,
        "ownership_filter": "entire_tenant",
        "types": [event_type],
    }
    event = {
        "type": event_type,
        "subject_tenant": DEFAULT_TENANT_ID,
        "source": "e2e-test",
        "subject": "s1",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-01-19T10:20:30Z",
    }
    first_id = 4310 if disconnect else 4300
    async with api() as client, AsyncExitStack() as stack:
        heads = {}
        for partition in partitions:
            manifest = await client.get(
                "/topics/segments", params={"topic": topic, "partition": partition}
            )
            assert (manifest.status_code, manifest.headers["content-type"]) == (
                200,
                "application/json",
            )
            snapshot = manifest.json()
            assert snapshot["topic"] == topic and snapshot["partition"] == partition
            assert set(snapshot) == {
                "topic",
                "partition",
                "start_sequence",
                "end_sequence",
                "start_time",
                "end_time",
                "segments",
            }
            assert isinstance(snapshot["segments"], list)
            head = snapshot["end_sequence"]
            assert type(head) is int and head >= 0
            heads[partition] = head
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == (201, "application/json")
        group_id = created.headers["location"].removeprefix(f"{API_BASE}/consumer-groups/")
        assert created.headers["location"] == f"{API_BASE}/consumer-groups/{group_id}"
        group_uuid = group_id.removeprefix("gts.cf.core.events.consumer_group.v1~")
        assert group_id == f"gts.cf.core.events.consumer_group.v1~{uuid.UUID(group_uuid)}"
        read = await client.get(f"/consumer-groups/{group_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        group = {
            "id": group_id,
            "kind": "anonymous",
            "tenant": DEFAULT_TENANT_ID,
            "owner_principal": DEFAULT_SUBJECT_ID,
            "description": None,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == created.json() == group
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        sub_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{sub_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        member = {
            "id": sub_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 1,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == member
        assert joined.json() == {
            **member,
            "interests": [{**member["interests"][0], "unmatched_types": []}],
        }
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-b",
                "interests": [interest],
                **({"session_timeout": "PT2S"} if disconnect else {}),
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        peer_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{peer_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        assert peer_id != sub_id
        kept, gained = partitions[:2], partitions[2:]
        if uuid.UUID(sub_id) > uuid.UUID(peer_id):
            kept, gained = gained, kept
        peer = {
            "id": peer_id,
            "consumer_group": group_id,
            "client_agent": "consumer-b",
            "assigned": [{"topic": topic, "partition": p} for p in gained],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 2,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == peer
        assert joined.json() == {
            **peer,
            "interests": [{**peer["interests"][0], "unmatched_types": []}],
        }
        current = await client.get(f"/subscriptions/{sub_id}")
        assert (current.status_code, current.headers["content-type"]) == (200, "application/json")
        assert current.json() == {
            **member,
            "topology_version": 2,
            "assigned": [{"topic": topic, "partition": p} for p in kept],
        }
        first_parts = {a["partition"] for a in current.json()["assigned"]}
        second_parts = {a["partition"] for a in peer["assigned"]}
        assert first_parts.isdisjoint(second_parts)
        assert first_parts | second_parts == set(partitions)
        requested = [{"partition": p, "value": "latest"} for p in kept]
        seek = await client.post(
            f"/subscriptions/{sub_id}:seek",
            json={"topology_version": 2, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": heads[p]} for p in kept]},
        }
        requested = [{"partition": p, "value": "latest"} for p in gained]
        seek = await client.post(
            f"/subscriptions/{peer_id}:seek",
            json={"topology_version": 2, "positions": {topic: requested}},
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": heads[p]} for p in gained]},
        }
        reader = await stack.enter_async_context(_member_stream(api, sub_id, "sse"))
        baseline = await reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 2,
            "assigned": [
                {"topic": topic, "partition": p, "offset": heads[p], "last_examined": heads[p]}
                for p in kept
            ],
        }
        assert baseline == ("topology", topology)
        if disconnect:
            async with AsyncExitStack() as connection:
                peer_reader = await connection.enter_async_context(
                    _member_stream(api, peer_id, "sse")
                )
                baseline = await peer_reader.next_frame(timeout=5)
                topology = {
                    "kind": "topology",
                    "topology_version": 2,
                    "assigned": [
                        {
                            "topic": topic,
                            "partition": p,
                            "offset": heads[p],
                            "last_examined": heads[p],
                        }
                        for p in gained
                    ],
                }
                assert baseline == ("topology", topology)
        else:
            left = await client.delete(f"/subscriptions/{peer_id}")
            assert (left.status_code, left.content) == (204, b"")
        terminal = await reader.await_kind("control", timeout=10)
        assert terminal == {
            "kind": "control",
            "code": "terminal",
            "reason": "rebalanced",
            "positions": [
                {"topic": topic, "partition": p, "offset": heads[p], "last_examined": heads[p]}
                for p in kept
            ],
        }
        with pytest.raises(StopAsyncIteration):
            await reader.next_frame(timeout=10)
        recorded = {p: heads[p] for p in gained}
        recorded.update(
            {item["partition"]: item["last_examined"] for item in terminal["positions"]}
        )
        joined = await client.post(
            "/subscriptions",
            json={
                "consumer_group": group_id,
                "client_agent": "consumer-a",
                "interests": [interest],
            },
        )
        assert (joined.status_code, joined.headers["content-type"]) == (201, "application/json")
        replacement_id = _created_subscription_id(joined)
        read = await client.get(f"/subscriptions/{replacement_id}")
        assert (read.status_code, read.headers["content-type"]) == (200, "application/json")
        replacement = {
            "id": replacement_id,
            "consumer_group": group_id,
            "client_agent": "consumer-a",
            "assigned": [{"topic": topic, "partition": p} for p in partitions],
            "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
            "topology_version": 4,
            "created_at": _subscription_created_at(read.json()),
        }
        assert read.json() == replacement
        assert joined.json() == {
            **replacement,
            "interests": [{**replacement["interests"][0], "unmatched_types": []}],
        }
        assert replacement_id not in (sub_id, peer_id)
        requested = [{"partition": p, "value": recorded[p]} for p in partitions]
        seek = await client.post(
            f"/subscriptions/{replacement_id}:seek",
            json={
                "topology_version": replacement["topology_version"],
                "positions": {topic: requested},
            },
        )
        assert (seek.status_code, seek.headers["content-type"]) == (200, "application/json")
        assert seek.json() == {
            "positions": {topic: [{"partition": p, "value": recorded[p]} for p in partitions]},
        }
        replacement_reader = await stack.enter_async_context(
            _member_stream(api, replacement_id, "sse")
        )
        baseline = await replacement_reader.next_frame(timeout=5)
        topology = {
            "kind": "topology",
            "topology_version": 4,
            "assigned": [
                {
                    "topic": topic,
                    "partition": p,
                    "offset": recorded[p],
                    "last_examined": recorded[p],
                }
                for p in partitions
            ],
        }
        assert baseline == ("topology", topology)
        for p in partitions:
            sent = {
                **event,
                "id": f"17e20000-0000-4000-8000-{first_id + p:012d}",
                "data": {"k": group_keys[p]},
            }
            await _publish_stored(client, sent)
            frame = await replacement_reader.await_kind("event", timeout=5)
            payload = frame["payload"]
            assert type(payload["sequence"]) is int and payload["sequence"] > recorded[p]
            assert _stream_instant(payload["occurred_at"]) == _stream_instant(sent["occurred_at"])
            _stream_instant(payload["sequence_time"])
            assert frame == {
                "kind": "event",
                "payload": {
                    **sent,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "partition": p,
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            }
        async with client.stream(
            "GET",
            "/events:stream",
            params={"subscription": sub_id},
            headers={"Accept": "multipart/mixed"},
        ) as absent:
            assert absent.status_code == 404
            await absent.aread()
        assert (absent.status_code, absent.headers["content-type"]) == (
            404,
            "application/problem+json",
        )
        assert absent.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": f"subscription '{sub_id}' does not exist",
            "instance": f"{API_BASE}/events:stream",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.cf.core.events.subscription.v1~",
                "resource_name": sub_id,
            },
        }


@pytest.mark.timeout(20, func_only=True)
async def test_a_member_leaving_a_group_of_three_leaves_each_partition_with_one_survivor(
    api, group_keys,
):
    """scenario: consumer/flows/1.04-flow-leave-triggers-gain-terminate.md

    The variant with three members. Partitions are split by range over the member
    ids in sorted order: `[0], [1], [2, 3]` for three, `[0, 1], [2, 3]` for two.
    """
    topic = TOPIC_GROUP_KEYED
    partitions = [0, 1, 2, 3]
    interest = {
        "topic": topic,
        "subject_tenant": DEFAULT_TENANT_ID,
        "ownership_filter": "entire_tenant",
        "types": [EVENT_TYPE_GROUP_KEYED],
    }
    event = {
        "type": EVENT_TYPE_GROUP_KEYED,
        "subject_tenant": DEFAULT_TENANT_ID,
        "source": "e2e-test",
        "subject": "s1",
        "subject_type": SUBJECT_TYPE,
        "occurred_at": "2026-01-19T10:20:30Z",
    }
    json_ok = (200, "application/json")
    json_created = (201, "application/json")
    clock = asyncio.get_running_loop().time
    # One deadline for every frame of the test: the number of re-JOINs is random.
    deadline = clock() + 18
    async with api() as client, AsyncExitStack() as stack:
        positions = {}
        for p in partitions:
            manifest = await client.get("/topics/segments", params={"topic": topic, "partition": p})
            assert (manifest.status_code, manifest.headers["content-type"]) == json_ok, (
                manifest.text
            )
            positions[p] = manifest.json()["end_sequence"]
            assert type(positions[p]) is int and positions[p] >= 0
        created = await client.post("/consumer-groups")
        assert (created.status_code, created.headers["content-type"]) == json_created, created.text
        group_id = created.json()["id"]

        members = {}
        for version, ranges in (
            (1, ([0, 1, 2, 3],)),
            (2, ([0, 1], [2, 3])),
            (3, ([0], [1], [2, 3])),
        ):
            joined = await client.post(
                "/subscriptions",
                json={
                    "consumer_group": group_id,
                    "client_agent": f"consumer-{version}",
                    "interests": [interest],
                },
            )
            assert (joined.status_code, joined.headers["content-type"]) == json_created, joined.text
            sub_id = _created_subscription_id(joined)
            assert sub_id not in members
            members[sub_id] = {
                "id": sub_id,
                "consumer_group": group_id,
                "client_agent": f"consumer-{version}",
                "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
                "created_at": _subscription_created_at(joined.json()),
            }
            assigned = dict(zip(sorted(members, key=uuid.UUID), ranges, strict=True))
            assert joined.json() == {
                **members[sub_id],
                "interests": [{**members[sub_id]["interests"][0], "unmatched_types": []}],
                "assigned": [{"topic": topic, "partition": p} for p in assigned[sub_id]],
                "topology_version": version,
            }

        readers = {}
        for sub_id, own in assigned.items():
            seek = await client.post(
                f"/subscriptions/{sub_id}:seek",
                json={
                    "topology_version": 3,
                    "positions": {topic: [{"partition": p, "value": "latest"} for p in own]},
                },
            )
            assert (seek.status_code, seek.headers["content-type"]) == json_ok, seek.text
            assert seek.json() == {
                "positions": {topic: [{"partition": p, "value": positions[p]} for p in own]},
            }
            readers[sub_id] = await stack.enter_async_context(_member_stream(api, sub_id, "sse"))
            assert await readers[sub_id].next_frame(timeout=deadline - clock()) == ("topology", {
                "kind": "topology",
                "topology_version": 3,
                "assigned": [
                    {"topic": topic, "partition": p,
                     "offset": positions[p], "last_examined": positions[p]}
                    for p in own
                ],
            })

        for sub_id, own in assigned.items():
            for p in own:
                sent = {
                    **event,
                    "id": f"17e20000-0000-4000-8000-{4200 + p:012d}",
                    "data": {"k": group_keys[p]},
                }
                await _publish_stored(client, sent)
                frame = await readers[sub_id].await_kind("event", timeout=deadline - clock())
                payload = frame["payload"]
                assert type(payload["sequence"]) is int and payload["sequence"] > positions[p]
                assert _stream_instant(payload["occurred_at"]) == _stream_instant(
                    sent["occurred_at"]
                )
                _stream_instant(payload["sequence_time"])
                assert frame == {
                    "kind": "event",
                    "payload": {
                        **sent,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "partition": p,
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                }
                positions[p] = payload["sequence"]

        lowest, middle, highest = sorted(members, key=uuid.UUID)
        left = await client.delete(f"/subscriptions/{lowest}")
        assert (left.status_code, left.content) == (204, b""), left.text
        version = 4
        assert await readers[highest].await_kind("topology", timeout=deadline - clock()) == {
            "kind": "topology",
            "topology_version": 4,
            "assigned": [
                {"topic": topic, "partition": p,
                 "offset": positions[p], "last_examined": positions[p]}
                for p in (2, 3)
            ],
        }
        assert await readers[middle].await_kind("control", timeout=deadline - clock()) == {
            "kind": "control",
            "code": "terminal",
            "reason": "rebalanced",
            "positions": [
                {"topic": topic, "partition": 1,
                 "offset": positions[1], "last_examined": positions[1]},
            ],
        }
        with pytest.raises(StopAsyncIteration):
            await readers[middle].next_frame(timeout=deadline - clock())

        # The id of a re-JOIN is random. When it sorts above the streaming member's, that
        # member moves from [2, 3] to [0, 1], which ends its stream, and it re-JOINs in
        # turn. The member still streaming holds [2, 3] at the start of every pass.
        ended, streaming = middle, highest
        while True:
            version += 1
            agent = members[ended]["client_agent"]
            joined = await client.post(
                "/subscriptions",
                json={
                    "consumer_group": group_id,
                    "client_agent": agent,
                    "interests": [interest],
                },
            )
            assert (joined.status_code, joined.headers["content-type"]) == json_created, joined.text
            sub_id = _created_subscription_id(joined)
            assert sub_id not in members
            members[sub_id] = {
                "id": sub_id,
                "consumer_group": group_id,
                "client_agent": agent,
                "interests": [{**interest, "barrier_mode": "respect", "filter": None}],
                "created_at": _subscription_created_at(joined.json()),
            }
            live = sorted((sub_id, streaming), key=uuid.UUID)
            assigned = dict(zip(live, ([0, 1], [2, 3]), strict=True))
            own = assigned[sub_id]
            assert joined.json() == {
                **members[sub_id],
                "interests": [{**members[sub_id]["interests"][0], "unmatched_types": []}],
                "assigned": [{"topic": topic, "partition": p} for p in own],
                "topology_version": version,
            }
            recorded = [{"partition": p, "value": positions[p]} for p in own]
            seek = await client.post(
                f"/subscriptions/{sub_id}:seek",
                json={"topology_version": version, "positions": {topic: recorded}},
            )
            assert (seek.status_code, seek.headers["content-type"]) == json_ok, seek.text
            assert seek.json() == {"positions": {topic: recorded}}
            readers[sub_id] = await stack.enter_async_context(_member_stream(api, sub_id, "sse"))
            assert await readers[sub_id].next_frame(timeout=deadline - clock()) == ("topology", {
                "kind": "topology",
                "topology_version": version,
                "assigned": [
                    {"topic": topic, "partition": p,
                     "offset": positions[p], "last_examined": positions[p]}
                    for p in own
                ],
            })
            if assigned[streaming] == [2, 3]:
                assert await readers[streaming].await_kind(
                    "topology", timeout=deadline - clock()
                ) == {
                    "kind": "topology",
                    "topology_version": version,
                    "assigned": [
                        {"topic": topic, "partition": p,
                         "offset": positions[p], "last_examined": positions[p]}
                        for p in (2, 3)
                    ],
                }
                break
            assert await readers[streaming].await_kind("control", timeout=deadline - clock()) == {
                "kind": "control",
                "code": "terminal",
                "reason": "rebalanced",
                "positions": [
                    {"topic": topic, "partition": p,
                     "offset": positions[p], "last_examined": positions[p]}
                    for p in (2, 3)
                ],
            }
            with pytest.raises(StopAsyncIteration):
                await readers[streaming].next_frame(timeout=deadline - clock())
            ended, streaming = streaming, sub_id

        owners = {p: readers[sub_id] for sub_id, own in assigned.items() for p in own}
        # A session reads every partition that has events once before it reads one of them
        # again. A member also reading a partition it does not hold, from its owner's
        # position, would get that partition's event of turn 0, which the owner has received
        # by then, before its own event of turn 2.
        for turn in range(3):
            for p in partitions:
                sent = {
                    **event,
                    "id": f"17e20000-0000-4000-8000-{4210 + 10 * turn + p:012d}",
                    "data": {"k": group_keys[p]},
                }
                await _publish_stored(client, sent)
                frame = await owners[p].await_kind("event", timeout=deadline - clock())
                payload = frame["payload"]
                assert frame == {
                    "kind": "event",
                    "payload": {
                        **sent,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "partition": p,
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                }
                assert type(payload["sequence"]) is int and payload["sequence"] > positions[p]
                assert _stream_instant(payload["occurred_at"]) == _stream_instant(
                    sent["occurred_at"]
                )
                _stream_instant(payload["sequence_time"])
                positions[p] = payload["sequence"]

        for sub_id, own in assigned.items():
            read = await client.get(f"/subscriptions/{sub_id}")
            assert (read.status_code, read.headers["content-type"]) == json_ok, read.text
            assert read.json() == {
                **members[sub_id],
                "assigned": [{"topic": topic, "partition": p} for p in own],
                "topology_version": version,
            }
