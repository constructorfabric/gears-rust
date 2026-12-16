"""SEEK `fallback` scenarios (consumer/positions/1.19 and 1.20).

A SEEK entry may carry `fallback` (`"earliest"` or `"latest"`) next to an
integer `value`; the integer is still resolved strictly. A `fallback` next to a
sentinel, a `fallback` of another form, and a `value` of no accepted form are
each refused `400 InvalidSeekValue`, the refusal never quotes the input, and
the whole request writes nothing.

Every test runs against TOPIC_PREFILLED, whose `prefilled_topic` fixture
records the sequence of every seeded event, so the seeded position `v` and
the head are read from the fixture, never computed.
"""

from __future__ import annotations

import pytest

from .conftest import (
    API_BASE,
    EVENT_TYPE_PREFILLED,
    PREFILLED_TENANT_ID,
    TOPIC_PREFILLED,
    TRACE_ID,
)
from .test_consumer_subscriptions import _created_subscription_id, _member_stream


async def _join_prefilled(client) -> str:
    """Create a fresh anonymous group, join TOPIC_PREFILLED, return the subscription id."""
    group = await client.post("/consumer-groups")
    assert group.status_code == 201
    joined = await client.post(
        "/subscriptions",
        json={
            "consumer_group": group.json()["id"],
            "client_agent": "e2e-test",
            "interests": [
                {
                    "topic": TOPIC_PREFILLED,
                    "subject_tenant": PREFILLED_TENANT_ID,
                    "ownership_filter": "entire_tenant",
                    "types": [EVENT_TYPE_PREFILLED],
                }
            ],
        },
    )
    assert joined.status_code == 201
    return _created_subscription_id(joined)


async def _seek(client, sub_id: str, entry: dict):
    return await client.post(
        f"/subscriptions/{sub_id}:seek",
        json={"topology_version": 1, "positions": {TOPIC_PREFILLED: [entry]}},
    )


async def _first_frames(api, sub_id: str):
    """Open the subscription's SSE stream; return its topology frame and first event."""
    async with _member_stream(api, sub_id, "sse") as reader:
        topology = await reader.next_frame(timeout=5)
        event = await reader.await_kind("event", timeout=10)
    return topology, event


def _topology_at(cursor: int) -> tuple[str, dict]:
    return (
        "topology",
        {
            "kind": "topology",
            "topology_version": 1,
            "assigned": [
                {
                    "topic": TOPIC_PREFILLED,
                    "partition": 0,
                    "offset": cursor,
                    "last_examined": cursor,
                }
            ],
        },
    )


@pytest.mark.backend_sensitive
@pytest.mark.timeout(30, func_only=True)
async def test_seek_fallback_resolves_its_integer_strictly(api, prefilled_topic):
    """scenario: consumer/positions/1.19-positive-seek-fallback-resolves-strictly.md

    An in-range integer with `fallback: "latest"` stores the integer verbatim,
    and the response carries no `fallback`. `v` is neither 0 nor the head, so a
    strict resolution is told apart from one that applied either fallback. The
    stream then opens at `v` and delivers `events[10]` first.
    """
    v = prefilled_topic.events[9]["sequence"]
    async with api() as client:
        sub_id = await _join_prefilled(client)
        resp = await _seek(client, sub_id, {"partition": 0, "value": v, "fallback": "latest"})
    assert (resp.status_code, resp.headers["content-type"]) == (200, "application/json")
    assert resp.json() == {"positions": {TOPIC_PREFILLED: [{"partition": 0, "value": v}]}}
    assert await _first_frames(api, sub_id) == (
        _topology_at(v),
        {"kind": "event", "payload": prefilled_topic.events[10]},
    )


@pytest.mark.backend_sensitive
@pytest.mark.timeout(30, func_only=True)
async def test_seek_fallback_does_not_rescue_an_out_of_range_offset(api, prefilled_topic):
    """scenario: consumer/positions/1.19-positive-seek-fallback-resolves-strictly.md

    An integer above the head with `fallback: "earliest"` gets the same
    `400 OffsetOutOfRange` body as without a `fallback`, and the cursor an
    earlier SEEK set to `v` stays.
    """
    # Pins the interim contract: applying the fallback is not yet implemented, tracked in #6103.
    v = prefilled_topic.events[9]["sequence"]
    head = prefilled_topic.head
    async with api() as client:
        sub_id = await _join_prefilled(client)
        seeded = await _seek(client, sub_id, {"partition": 0, "value": v})
        assert (seeded.status_code, seeded.headers["content-type"]) == (200, "application/json")
        assert seeded.json() == {"positions": {TOPIC_PREFILLED: [{"partition": 0, "value": v}]}}

        resp = await _seek(
            client, sub_id, {"partition": 0, "value": head + 1, "fallback": "earliest"}
        )
    assert (resp.status_code, resp.headers["content-type"]) == (400, "application/problem+json")
    assert resp.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "Request validation failed",
        "instance": f"{API_BASE}/subscriptions/{sub_id}:seek",
        "trace_id": TRACE_ID,
        "context": {
            "field_violations": [
                {
                    "field": "positions",
                    "description": (
                        f"topic {TOPIC_PREFILLED} partition 0: the seek position is above"
                        f" the valid range [0, {head}]"
                    ),
                    "reason": "above_high_water_mark",
                }
            ],
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    }
    assert await _first_frames(api, sub_id) == (
        _topology_at(v),
        {"kind": "event", "payload": prefilled_topic.events[10]},
    )


@pytest.mark.backend_sensitive
@pytest.mark.timeout(30, func_only=True)
async def test_seek_fallback_on_a_sentinel_refuses_and_keeps_the_cursor(api, prefilled_topic):
    """scenario: consumer/positions/1.20-negative-seek-fallback-invalid.md

    A `fallback` next to a sentinel is refused, and the cursor an earlier SEEK
    set stays: the stream opens at `v` and delivers `events[10]` first. A
    refused SEEK that applied "latest" would deliver nothing, and one that
    applied "earliest" would deliver `events[0]`.
    """
    v = prefilled_topic.events[9]["sequence"]
    async with api() as client:
        sub_id = await _join_prefilled(client)
        seeded = await _seek(client, sub_id, {"partition": 0, "value": v})
        assert (seeded.status_code, seeded.headers["content-type"]) == (200, "application/json")
        assert seeded.json() == {"positions": {TOPIC_PREFILLED: [{"partition": 0, "value": v}]}}

        resp = await _seek(
            client, sub_id, {"partition": 0, "value": "latest", "fallback": "earliest"}
        )
    assert (resp.status_code, resp.headers["content-type"]) == (400, "application/problem+json")
    assert resp.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "InvalidSeekValue: a SEEK fallback is allowed only with an integer value",
        "instance": f"{API_BASE}/subscriptions/{sub_id}:seek",
        "trace_id": TRACE_ID,
        "context": {
            "format": "InvalidSeekValue: a SEEK fallback is allowed only with an integer value",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    }
    assert await _first_frames(api, sub_id) == (
        _topology_at(v),
        {"kind": "event", "payload": prefilled_topic.events[10]},
    )


_INVALID_FALLBACK = 'InvalidSeekValue: a SEEK fallback must be "earliest" or "latest"'
_INVALID_VALUE = (
    'InvalidSeekValue: a SEEK value must be an integer, "earliest", "latest" or "at:<ISO-8601>"'
)


@pytest.mark.backend_sensitive
@pytest.mark.timeout(30, func_only=True)
@pytest.mark.parametrize(
    ("entry", "refused_input", "detail"),
    [
        (
            lambda v: {"partition": 0, "value": v, "fallback": "by_duration:PT1H"},
            "by_duration:PT1H",
            _INVALID_FALLBACK,
        ),
        (lambda v: {"partition": 0, "value": "yesterday"}, "yesterday", _INVALID_VALUE),
    ],
    ids=["fallback", "value"],
)
async def test_seek_value_or_fallback_refusals_do_not_echo_the_input(
    api, prefilled_topic, entry, refused_input, detail
):
    """scenario: consumer/positions/1.20-negative-seek-fallback-invalid.md

    A `fallback` of neither accepted form, and a `value` of no accepted form,
    are refused `400 InvalidSeekValue`; the body names the rule and never
    quotes the input. `entry` takes the seeded position `v`; the cursor an
    earlier SEEK set to `v` stays.
    """
    v = prefilled_topic.events[9]["sequence"]
    async with api() as client:
        sub_id = await _join_prefilled(client)
        seeded = await _seek(client, sub_id, {"partition": 0, "value": v})
        assert (seeded.status_code, seeded.headers["content-type"]) == (200, "application/json")
        assert seeded.json() == {"positions": {TOPIC_PREFILLED: [{"partition": 0, "value": v}]}}

        resp = await _seek(client, sub_id, entry(v))
    assert (resp.status_code, resp.headers["content-type"]) == (400, "application/problem+json")
    assert refused_input not in resp.text
    assert resp.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": detail,
        "instance": f"{API_BASE}/subscriptions/{sub_id}:seek",
        "trace_id": TRACE_ID,
        "context": {"format": detail, "resource_type": "gts.cf.core.events.request.v1~"},
    }
    assert await _first_frames(api, sub_id) == (
        _topology_at(v),
        {"kind": "event", "payload": prefilled_topic.events[10]},
    )
