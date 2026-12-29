"""Reads server-sent events: the api's feed, as the example's page does, and the broker's stream."""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from datetime import UTC, datetime

import httpx

READY_BOUND_SECONDS = 10
FRAME_BOUND_SECONDS = 10


async def wait_until_ready(api: httpx.AsyncClient, token: str, report_id: str) -> None:
    """Returns once the feed of `token`'s user says that the worker completed `report_id`.

    The feed starts 5 s before `since`, so a report completed before this call still arrives.
    """
    since = datetime.now(UTC).isoformat()
    try:
        async with asyncio.timeout(READY_BOUND_SECONDS):
            async with api.stream(
                "GET",
                "/reports/v1/feed",
                params={"since": since},
                headers={"authorization": f"Bearer {token}"},
                timeout=None,
            ) as feed:
                if feed.status_code != 200:
                    body = (await feed.aread()).decode()
                    raise AssertionError(f"the feed answered {feed.status_code}: {body}")
                async for frame in read_frames(feed):
                    if frame == ("report_ready", {"report_id": report_id}):
                        return
    except TimeoutError:
        raise AssertionError(
            f"no report_ready frame for {report_id} within {READY_BOUND_SECONDS} s"
        ) from None
    raise AssertionError(f"the feed ended before a report_ready frame for {report_id}")


class FeedFrames:
    """Reads one open feed's frames, each as its id, its name and its data."""

    def __init__(self, response: httpx.Response):
        self._frames = _frame_fields(response)

    async def next_frame(self) -> tuple[str, str, dict]:
        try:
            async with asyncio.timeout(FRAME_BOUND_SECONDS):
                async for fields in self._frames:
                    return fields["id"], fields["event"], json.loads(fields["data"])
        except TimeoutError:
            raise AssertionError(f"the feed sent no frame within {FRAME_BOUND_SECONDS} s") from None
        raise AssertionError("the feed ended")

    async def frames_until_the_end(self, seconds: float) -> list[tuple[str, str, dict]]:
        """Every frame that is left; fails when the feed is still open after `seconds`."""
        try:
            async with asyncio.timeout(seconds):
                return [
                    (fields["id"], fields["event"], json.loads(fields["data"]))
                    async for fields in self._frames
                ]
        except TimeoutError:
            raise AssertionError(f"the feed did not end within {seconds} s") from None


@asynccontextmanager
async def open_feed(
    api: httpx.AsyncClient, token: str, since: str, last_event_id: str | None = None
) -> AsyncIterator[FeedFrames]:
    """The open feed of `token`'s user, resumed after `last_event_id` when given; closed on exit."""
    headers = {"authorization": f"Bearer {token}"}
    if last_event_id is not None:
        headers["last-event-id"] = last_event_id
    # No timeout of the client's own: an idle feed is silent for 15 s, and each wait has a bound.
    request = api.build_request(
        "GET", "/reports/v1/feed", params={"since": since}, headers=headers, timeout=None
    )
    try:
        async with asyncio.timeout(FRAME_BOUND_SECONDS):
            response = await api.send(request, stream=True)
            if response.status_code != 200:
                await response.aread()
    except TimeoutError:
        raise AssertionError(f"the feed did not answer within {FRAME_BOUND_SECONDS} s") from None
    try:
        if response.status_code != 200:
            raise AssertionError(f"the feed answered {response.status_code}: {response.text}")
        yield FeedFrames(response)
    finally:
        await response.aclose()


async def read_frames(response: httpx.Response) -> AsyncIterator[tuple[str, dict]]:
    """The name and data of each frame; keep-alive comments are passed over."""
    async for fields in _frame_fields(response):
        yield fields["event"], json.loads(fields["data"])


async def _frame_fields(response: httpx.Response) -> AsyncIterator[dict[str, str]]:
    """The fields of each frame by name; keep-alive comments are passed over."""
    fields: dict[str, str] = {}
    async for line in response.aiter_lines():
        if line:
            name, _, value = line.partition(":")
            fields[name] = value.removeprefix(" ")
            continue
        if "event" in fields:
            yield fields
        fields = {}
