"""Reads the events the broker stored, the way a consumer does."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx

from .feed import read_frames

TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"
# The broker's own default; the example's event-broker.yaml names no count.
PARTITIONS = 8
FRAME_BOUND_SECONDS = 10


class EventStream:
    """Reads one subscription's frames, each as its name and its data."""

    def __init__(self, frames: AsyncIterator[tuple[str, dict]]):
        self._frames = frames

    async def next_frame(self) -> tuple[str, dict]:
        """The next frame of any kind; an idle stream sends a heartbeat after 5 s."""
        return await self._next((), FRAME_BOUND_SECONDS)

    async def next_event(self, seconds: float = FRAME_BOUND_SECONDS) -> tuple[str, dict]:
        """The next frame that is not a heartbeat."""
        return await self._next(("heartbeat",), seconds)

    async def _next(self, passed_over: tuple[str, ...], seconds: float) -> tuple[str, dict]:
        try:
            async with asyncio.timeout(seconds):
                async for name, data in self._frames:
                    if name not in passed_over:
                        return name, data
        except TimeoutError:
            raise AssertionError(f"the broker sent no such frame within {seconds:g} s") from None
        raise AssertionError("the broker ended the stream")


@asynccontextmanager
async def read_from_earliest(
    broker: httpx.AsyncClient, token: str, tenant: str, event_type: str, ownership_filter: str
) -> AsyncIterator[EventStream]:
    """The events of `event_type` in `tenant` that `token` may read, from the first one stored."""
    headers = {"authorization": f"Bearer {token}"}
    group = await broker.post(
        "/event-broker/v1/consumer-groups",
        headers=headers,
        json={"client_agent": "process-tests"},
    )
    assert group.status_code == 201, group.text
    subscription = await broker.post(
        "/event-broker/v1/subscriptions",
        headers=headers,
        json={
            "consumer_group": group.json()["id"],
            "client_agent": "process-tests",
            "interests": [
                {
                    "topic": TOPIC,
                    "subject_tenant": tenant,
                    "ownership_filter": ownership_filter,
                    "types": [event_type],
                }
            ],
        },
    )
    assert subscription.status_code == 201, subscription.text
    subscription_id = subscription.json()["id"]
    earliest = [{"partition": number, "value": "earliest"} for number in range(PARTITIONS)]
    seek = await broker.post(
        f"/event-broker/v1/subscriptions/{subscription_id}:seek",
        headers=headers,
        json={"topology_version": 1, "positions": {TOPIC: earliest}},
    )
    assert seek.status_code == 200, seek.text

    async with broker.stream(
        "GET",
        "/event-broker/v1/events:sse",
        params={"subscription": subscription_id},
        headers=headers,
    ) as response:
        if response.status_code != 200:
            body = (await response.aread()).decode()
            raise AssertionError(f"the event stream answered {response.status_code}: {body}")
        events = EventStream(read_frames(response))
        name, data = await events.next_frame()
        assert name == "topology", (name, data)
        yield events
