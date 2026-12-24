"""How long the api serves a feed, how many it serves at once, and what each costs the broker."""

from __future__ import annotations

import asyncio
import time
import uuid
from collections.abc import Awaitable, Callable, Iterable

import httpx

from .broker_events import read_from_earliest
from .broker_relay import relay_to
from .feed import open_feed

READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"

# The api ends a feed on time even if a stored report has not arrived yet. The report arrives after
# about 0.3 s on an idle machine; the other feed tests allow 10 s for a frame.
LIFETIME_SECONDS = 10
LIFETIME_SLACK_SECONDS = 5
LIFETIME_END = "feed closed at its lifetime; the page reconnects with a fresh token"

FEED_CAPACITY = 32
AT_CAPACITY = "browser feed not opened: the api already serves 32 feeds"
# A feed's two consumers seek at once. The broker runs a seek as many statements, one after another,
# and a consumer gives up on it after 10 s.
FEEDS_OPENED_AT_ONCE = 4
# Per consumer: its group, the event types, the join, the seek and the stream.
MAX_CALLS_PER_FEED = 10

# The api sees a closed connection at the latest at its next keep-alive, 15 s apart.
CLOSE_BOUND_SECONDS = 25
ALL_CLOSED_BOUND_SECONDS = 45

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_a_feed_ends_at_its_lifetime_and_the_next_goes_on_after_its_last_frame(
    pod_platform,
):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    worker = pod_platform.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    ready = {
        "type": READY,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-12-03T10:00:00Z",
    }
    url = pod_platform.launch_api(
        "api-short-feeds",
        env={"APP__GEARS__REPORTS__CONFIG__FEED_MAX_LIFETIME_SECS": str(LIFETIME_SECONDS)},
    )
    pod_platform.wait_until_ready("api-short-feeds", url)

    async with (
        httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=pod_platform.broker_url, timeout=10, trust_env=False) as broker,
    ):
        as_of = await _snapshot_instant(api, user)

        # Each report is stored before its feed opens, so the lifetime never races the publish.
        await _store(
            broker,
            worker,
            {
                "id": "e7600000-0000-4000-8000-000000000001",
                "subject": "f7600000-0000-4000-8000-000000000001",
                "data": {"report_id": "f7600000-0000-4000-8000-000000000001"},
                **ready,
            },
        )
        requested_at = time.monotonic()
        async with open_feed(api, user, as_of) as feed:
            first = await feed.frames_until_the_end(LIFETIME_SECONDS + LIFETIME_SLACK_SECONDS)
        assert time.monotonic() - requested_at >= LIFETIME_SECONDS
        await _wait_until_no_group_is_left(broker, user, CLOSE_BOUND_SECONDS)

        # The broker's own numbers: a frame's id is <partition>.<last ready>.<last completed>.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            stored = (await events.next_event())[1]["payload"]
        partition, sequence_1 = stored["partition"], stored["sequence"]
        assert first == [
            (
                f"{partition}.{sequence_1}.-",
                "report_ready",
                {"report_id": "f7600000-0000-4000-8000-000000000001"},
            )
        ]

        await _store(
            broker,
            worker,
            {
                "id": "e7600000-0000-4000-8000-000000000002",
                "subject": "f7600000-0000-4000-8000-000000000002",
                "data": {"report_id": "f7600000-0000-4000-8000-000000000002"},
                **ready,
            },
        )
        # From the same `since`: without the id this feed would show the first report again.
        requested_at = time.monotonic()
        async with open_feed(
            api, user, as_of, last_event_id=f"{partition}.{sequence_1}.-"
        ) as feed:
            second = await feed.frames_until_the_end(LIFETIME_SECONDS + LIFETIME_SLACK_SECONDS)
        assert time.monotonic() - requested_at >= LIFETIME_SECONDS

        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            sequences = [(await events.next_event())[1]["payload"]["sequence"] for _ in range(2)]
        assert second == [
            (
                f"{partition}.{sequences[1]}.-",
                "report_ready",
                {"report_id": "f7600000-0000-4000-8000-000000000002"},
            )
        ]

    ended = await pod_platform.log_lines("api-short-feeds", LIFETIME_END, count=2)
    assert [line["fields"] for line in ended] == [
        {"message": LIFETIME_END, "tenant": tenant, "owner": user_id, "lifetime_secs": 10},
        {"message": LIFETIME_END, "tenant": tenant, "owner": user_id, "lifetime_secs": 10},
    ]


async def test_the_33rd_feed_is_refused_until_one_closes(pod_platform):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    at_capacity = {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~",
        "title": "Resource Exhausted",
        "status": 429,
        "detail": "the api serves at most 32 browser feeds at once; try again later",
        "instance": "/reports/v1/feed",
        "trace_id": TRACE_ID,
        "context": {
            "resource_type": REPORT_SUBJECT_TYPE,
            "violations": [
                {
                    "subject": "browser_feeds",
                    "description": "at most 32 open browser feeds per api process",
                }
            ],
        },
    }

    # The relay closes last, since the deletes of the feeds' groups pass through it.
    async with (
        relay_to(pod_platform.broker_url, {user: user_id}) as relay,
        httpx.AsyncClient(base_url=pod_platform.broker_url, timeout=10, trust_env=False) as broker,
    ):
        url = pod_platform.launch_api("api-full", relay.url)
        # In a thread, since the relay runs on this loop.
        await asyncio.to_thread(pod_platform.wait_until_ready, "api-full", url)

        # Its end closes every feed that is still open.
        async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api:
            as_of = await _snapshot_instant(api, user)
            feeds = []
            while len(feeds) < FEED_CAPACITY:
                batch = await asyncio.gather(
                    *(_request_feed(api, user, as_of) for _ in range(FEEDS_OPENED_AT_ONCE))
                )
                assert [feed.status_code for feed in batch] == [200] * FEEDS_OPENED_AT_ONCE
                feeds += batch
                # This only limits the load: a consumer that joins again asks for a second stream,
                # so the wait can end while another consumer still seeks.
                await relay.calls_until_streams(user_id, 2 * len(feeds))
            assert [feed.status_code for feed in feeds] == [200] * FEED_CAPACITY

            refused = await _request_feed(api, user, as_of)
            assert refused.status_code == 429
            assert "retry-after" not in refused.headers
            assert refused.json() == at_capacity
            logged = await pod_platform.log_lines("api-full", AT_CAPACITY, count=1)
            assert [line["fields"] for line in logged] == [
                {
                    "message": AT_CAPACITY,
                    "tenant": tenant,
                    "owner": user_id,
                    "error": "the api already serves its most browser feeds",
                }
            ]
            assert [line["level"] for line in logged] == ["WARN"]

            # Two groups for each open feed, and none for the refused one.
            groups = await _groups(broker, user)
            items = sorted(groups["items"], key=lambda item: item["description"])
            assert {**groups, "items": items} == {
                "items": [
                    {
                        "id": item["id"],
                        "kind": "anonymous",
                        "tenant": tenant,
                        "owner_principal": user_id,
                        "description": f"the reports api feed: {consumer}",
                        "created_at": item["created_at"],
                    }
                    for item, consumer in zip(
                        items,
                        ["my_reports"] * FEED_CAPACITY + ["tenant_activity"] * FEED_CAPACITY,
                        strict=True,
                    )
                ],
                "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 200},
            }

            await feeds[0].aclose()
            deadline = time.monotonic() + CLOSE_BOUND_SECONDS
            while True:
                reopened = await _request_feed(api, user, as_of)
                if reopened.status_code == 200 or time.monotonic() > deadline:
                    break
                assert (reopened.status_code, reopened.json()) == (429, at_capacity)
                await asyncio.sleep(0.25)
            assert reopened.status_code == 200, reopened.text

            refused = await _request_feed(api, user, as_of)
            assert refused.status_code == 429
            assert "retry-after" not in refused.headers
            assert refused.json() == at_capacity

        await _wait_until_no_group_is_left(broker, user, ALL_CLOSED_BOUND_SECONDS)
        assert relay.failures == []


async def test_each_of_32_feeds_costs_the_broker_at_most_ten_calls(pod_platform):
    tenant = str(uuid.uuid4())
    # A user for each feed, so the relay can tell whose calls it sees.
    tokens = {
        user_id: pod_platform.identity_provider.employee_token(user_id, tenant)
        for user_id in [str(uuid.uuid4()) for _ in range(FEED_CAPACITY)]
    }
    first_token = next(iter(tokens.values()))

    async with (
        relay_to(
            pod_platform.broker_url, {token: user_id for user_id, token in tokens.items()}
        ) as relay,
        httpx.AsyncClient(base_url=pod_platform.broker_url, timeout=10, trust_env=False) as broker,
    ):
        url = pod_platform.launch_api("api-relayed", relay.url)
        # In a thread, since the relay runs on this loop.
        await asyncio.to_thread(pod_platform.wait_until_ready, "api-relayed", url)

        async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api:
            as_of = await _snapshot_instant(api, first_token)

            async def open_until_it_streams(user_id: str) -> None:
                feed = await _request_feed(api, tokens[user_id], as_of)
                assert feed.status_code == 200, feed.text
                # Before that, a feed's calls are not all made yet.
                await relay.calls_until_streams(user_id, 2)

            await _a_few_at_a_time(open_until_it_streams, tokens)
            # Not when a feed's streams opened: a call it repeats while later feeds open counts too.
            # Not after the api closes: its deletes of the groups are not part of the cost.
            calls = [
                [call for caller, call in relay.calls if caller == user_id] for user_id in tokens
            ]

        assert len(calls) == FEED_CAPACITY
        assert [made for made in calls if len(made) > MAX_CALLS_PER_FEED] == []
        # A call without the token of one of the users would be missing from the lists above.
        assert [call for user_id, call in relay.calls if user_id not in tokens] == []
        assert relay.failures == []

        # A user's list holds the groups of the whole tenant.
        await _wait_until_no_group_is_left(broker, first_token, ALL_CLOSED_BOUND_SECONDS)


async def _a_few_at_a_time(open_feed_for: Callable[..., Awaitable], given: Iterable) -> None:
    """Awaits `open_feed_for` for each of `given`, `FEEDS_OPENED_AT_ONCE` of them at once."""
    waiting = list(given)
    while waiting:
        batch, waiting = waiting[:FEEDS_OPENED_AT_ONCE], waiting[FEEDS_OPENED_AT_ONCE:]
        await asyncio.gather(*(open_feed_for(one) for one in batch))


async def _snapshot_instant(api: httpx.AsyncClient, user: str) -> str:
    """The `as_of` of the user's list, which is still empty."""
    listed = await api.get("/reports/v1/reports", headers={"authorization": f"Bearer {user}"})
    assert listed.status_code == 200, listed.text
    as_of = listed.json()["as_of"]
    assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}
    return as_of


async def _request_feed(api: httpx.AsyncClient, user: str, since: str) -> httpx.Response:
    """The answer: an open feed that nobody reads, or a refusal read to its end."""
    response = await api.send(
        api.build_request(
            "GET",
            "/reports/v1/feed",
            params={"since": since},
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        ),
        stream=True,
    )
    if response.status_code != 200:
        await response.aread()
    return response


async def _store(broker: httpx.AsyncClient, worker: str, event: dict) -> None:
    published = await broker.post(
        "/event-broker/v1/events",
        headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
        json=event,
    )
    assert published.status_code == 201, published.text
    assert published.text == ""


async def _groups(broker: httpx.AsyncClient, user: str) -> dict:
    """The consumer groups that the user sees, on the broker's largest page."""
    groups = await broker.get(
        "/event-broker/v1/consumer-groups?limit=200", headers={"authorization": f"Bearer {user}"}
    )
    assert groups.status_code == 200, groups.text
    return groups.json()


async def _wait_until_no_group_is_left(
    broker: httpx.AsyncClient, user: str, seconds: float
) -> None:
    deadline = time.monotonic() + seconds
    while (groups := await _groups(broker, user))["items"] and time.monotonic() < deadline:
        await asyncio.sleep(0.25)
    assert groups == {
        "items": [],
        "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 200},
    }
