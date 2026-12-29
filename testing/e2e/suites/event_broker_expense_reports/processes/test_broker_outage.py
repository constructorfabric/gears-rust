"""The api while its broker is down, and an open or resumed feed once the broker is back.

An open feed goes on after its consumers' last commit. A consumer that starts after a given
sequence reads from the earliest event instead, with a `cursor_reset` first, when the broker refuses
that sequence or the stream does not open. A test that reads frames has a broker of its own: its
first event is sequence 1, and this tenant's events are on partition 5.
"""

from __future__ import annotations

import asyncio
import time
import uuid

import httpx
import pytest

from .feed import open_feed
from .stack import NO_KEEP_ALIVE

TENANT = "a0000000-0000-4000-8000-000000000001"
USER = "11000000-0000-4000-8000-000000000001"
WORKER = "22000000-0000-4000-8000-000000000001"
TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"

REPORT_1 = "f7500000-0000-4000-8000-000000000001"
REPORT_2 = "f7500000-0000-4000-8000-000000000002"
REPORT_3 = "f7500000-0000-4000-8000-000000000003"
READY = {
    "type": "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~",
    "subject_tenant": TENANT,
    "source": "process-tests",
    "subject_type": "gts.fabrikam.finance.reports.report.v1~",
    "subject_owner": USER,
    "occurred_at": "2026-12-03T10:00:00Z",
}
READY_1 = {
    "id": "e7500000-0000-4000-8000-000000000001",
    "subject": REPORT_1,
    "data": {"report_id": REPORT_1},
    **READY,
}
READY_2 = {
    "id": "e7500000-0000-4000-8000-000000000002",
    "subject": REPORT_2,
    "data": {"report_id": REPORT_2},
    **READY,
}
READY_3 = {
    "id": "e7500000-0000-4000-8000-000000000003",
    "subject": REPORT_3,
    "data": {"report_id": REPORT_3},
    **READY,
}
COMPLETED = {
    "type": "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~",
    "subject_tenant": TENANT,
    "source": "process-tests",
    "subject": TENANT,
    "subject_type": "gts.fabrikam.finance.reports.activity.v1~",
    "occurred_at": "2026-12-03T10:00:00Z",
    "data": {},
}
COMPLETED_1 = {"id": "e7510000-0000-4000-8000-000000000001", **COMPLETED}
COMPLETED_2 = {"id": "e7510000-0000-4000-8000-000000000002", **COMPLETED}

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"

CURSOR_REFUSED = "feed cursor refused by the broker; reading from earliest"
SEEK_FAILED = "seek after JOIN failed; re-joining"
SEEK_REFUSED_ERROR = "0 seek position(s) outside the admissible range"
REQUEST_REFUSED = "canonical error response (client)"

# A refused connection is answered at once, well before a client's own 10 s.
REFUSED_CONNECTION_SECONDS = 5
# A feed's consumers commit every 20 s.
COMMIT_SECONDS = 25
# A feed's two streams are open after about 0.3 s, and the api logs nothing then. A kill before that
# can lead to a `cursor_reset`.
STREAMS_OPEN_BEFORE_KILL_SECONDS = 5
CLOSE_BOUND_SECONDS = 25
# Long enough for a slow api to read an event before it expires.
RETENTION_SECONDS = 5
# The broker looks for expired events each second.
SWEEP_BOUND_SECONDS = RETENTION_SECONDS + 5


async def test_a_submission_while_the_broker_is_down_gets_the_generic_503(pod_platform, tmp_path):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    url = pod_platform.launch_api(
        "api-submit-no-broker", tmp_path / "reports.db", pod_platform.unused_url()
    )
    pod_platform.wait_until_ready("api-submit-no-broker", url)

    async with httpx.AsyncClient(
        base_url=url, timeout=REFUSED_CONNECTION_SECONDS, trust_env=False, limits=NO_KEEP_ALIVE
    ) as api:
        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 12000, "meals_cents": 3500},
        )
    assert response.status_code == 503, response.text
    assert not {"www-authenticate", "cache-control"} & response.headers.keys()
    assert response.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
        "title": "Service Unavailable",
        "status": 503,
        "detail": "Service temporarily unavailable",
        "instance": "/reports/v1/reports",
        "trace_id": TRACE_ID,
        "context": {},
    }

    message = "report request not published: the event broker cannot be reached"
    logged = await pod_platform.log_lines("api-submit-no-broker", message, count=1)
    assert [line["fields"] for line in logged] == [
        {
            "message": message,
            "tenant": TENANT,
            "owner": USER,
            "error": (
                "the event broker cannot be reached: transport: Transport error: client error "
                "(Connect)"
            ),
        }
    ]


async def test_a_feed_while_the_broker_is_down_gets_the_generic_503(pod_platform, tmp_path):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    url = pod_platform.launch_api(
        "api-feed-no-broker", tmp_path / "reports.db", pod_platform.unused_url()
    )
    pod_platform.wait_until_ready("api-feed-no-broker", url)

    async with httpx.AsyncClient(
        base_url=url, timeout=REFUSED_CONNECTION_SECONDS, trust_env=False
    ) as api:
        response = await api.get(
            "/reports/v1/feed",
            params={"since": await _snapshot_instant(api, user)},
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
    assert response.status_code == 503, response.text
    assert response.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
        "title": "Service Unavailable",
        "status": 503,
        "detail": "Service temporarily unavailable",
        "instance": "/reports/v1/feed",
        "trace_id": TRACE_ID,
        "context": {},
    }

    message = "browser feed not opened: the event broker cannot be reached"
    logged = await pod_platform.log_lines("api-feed-no-broker", message, count=1)
    assert [line["fields"] for line in logged] == [
        {
            "message": message,
            "tenant": TENANT,
            "owner": USER,
            "error": (
                "the browser feed could not be opened: transport: Transport error: client error "
                "(Connect)"
            ),
        }
    ]


@pytest.fixture
def broker_to_restart(pod_platform, tmp_path):
    """The URLs of the broker `broker-drop` and of `api-drop` on it; both are ready."""
    broker_url = pod_platform.launch_broker("broker-drop")
    pod_platform.wait_until_ready("broker-drop", broker_url)
    api_url = pod_platform.launch_api("api-drop", tmp_path / "reports.db", broker_url)
    pod_platform.wait_until_ready("api-drop", api_url)
    return broker_url, api_url


async def test_an_open_feed_goes_on_after_its_last_commit_when_the_broker_restarts(
    pod_platform, broker_to_restart
):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    worker = pod_platform.identity_provider.worker_token(WORKER, TENANT)
    broker_url, api_url = broker_to_restart

    async with (
        httpx.AsyncClient(base_url=api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(
            base_url=broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as broker,
        open_feed(api, user, await _snapshot_instant(api, user)) as feed,
    ):
        await _store(broker, worker, READY_1)
        assert await feed.next_frame() == ("5.1.-", "report_ready", {"report_id": REPORT_1})
        await asyncio.sleep(COMMIT_SECONDS)

        pod_platform.kill("broker-drop")
        pod_platform.launch_broker("broker-drop-again", url=broker_url, data_of="broker-drop")
        pod_platform.wait_until_ready("broker-drop-again", broker_url)

        # Without the commit the first frame would be report 1 again.
        frames = []
        for event in (READY_2, COMPLETED_1, READY_3):
            await _store(broker, worker, event)
            frames.append(await feed.next_frame())
    assert frames == [
        ("5.2.-", "report_ready", {"report_id": REPORT_2}),
        ("5.2.3", "report_completed", {"event_id": COMPLETED_1["id"]}),
        ("5.4.3", "report_ready", {"report_id": REPORT_3}),
    ]


async def test_a_resumed_feed_sends_no_reset_when_the_broker_restarts(pod_platform, tmp_path):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    worker = pod_platform.identity_provider.worker_token(WORKER, TENANT)
    broker_url = pod_platform.launch_broker("broker-resumed")
    pod_platform.wait_until_ready("broker-resumed", broker_url)
    api_url = pod_platform.launch_api("api-resumed", tmp_path / "reports.db", broker_url)
    pod_platform.wait_until_ready("api-resumed", api_url)

    async with (
        httpx.AsyncClient(base_url=api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(
            base_url=broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as broker,
    ):
        as_of = await _snapshot_instant(api, user)
        async with open_feed(api, user, as_of) as feed:
            await _store(broker, worker, READY_1)
            assert await feed.next_frame() == ("5.1.-", "report_ready", {"report_id": REPORT_1})
            await _store(broker, worker, COMPLETED_1)
            assert await feed.next_frame() == (
                "5.1.2",
                "report_completed",
                {"event_id": COMPLETED_1["id"]},
            )
        # So that only the resumed feed's consumers meet the restart.
        await _wait_until_the_feed_is_closed(broker, user)

        async with open_feed(api, user, as_of, last_event_id="5.1.2") as feed:
            # Before the 20 s commit: only the streams' opening can have confirmed the start.
            await asyncio.sleep(STREAMS_OPEN_BEFORE_KILL_SECONDS)
            pod_platform.kill("broker-resumed")
            pod_platform.launch_broker(
                "broker-resumed-again", url=broker_url, data_of="broker-resumed"
            )
            pod_platform.wait_until_ready("broker-resumed-again", broker_url)

            # A reset, or a frame seen before, would come before these.
            frames = []
            for event in (READY_2, COMPLETED_2, READY_3):
                await _store(broker, worker, event)
                frames.append(await feed.next_frame())
    assert frames == [
        ("5.3.2", "report_ready", {"report_id": REPORT_2}),
        ("5.3.4", "report_completed", {"event_id": COMPLETED_2["id"]}),
        ("5.5.4", "report_ready", {"report_id": REPORT_3}),
    ]
    assert await pod_platform.log_lines("api-resumed", CURSOR_REFUSED, count=0) == []
    assert await pod_platform.log_lines("api-resumed", SEEK_FAILED, count=0) == []


async def test_a_cursor_above_the_head_resets_both_consumers_and_the_next_report_arrives(
    pod_platform, tmp_path
):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    worker = pod_platform.identity_provider.worker_token(WORKER, TENANT)
    broker_url = pod_platform.launch_broker("broker-lost")
    pod_platform.wait_until_ready("broker-lost", broker_url)
    api_url = pod_platform.launch_api("api-lost", tmp_path / "reports.db", broker_url)
    pod_platform.wait_until_ready("api-lost", api_url)

    async with (
        httpx.AsyncClient(base_url=api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(
            base_url=broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as broker,
    ):
        as_of = await _snapshot_instant(api, user)
        async with open_feed(api, user, as_of) as feed:
            await _store(broker, worker, READY_1)
            assert await feed.next_frame() == ("5.1.-", "report_ready", {"report_id": REPORT_1})
            await _store(broker, worker, COMPLETED_1)
            assert await feed.next_frame() == (
                "5.1.2",
                "report_completed",
                {"event_id": COMPLETED_1["id"]},
            )
        # So that only the resumed feed's consumers meet the new broker.
        await _wait_until_the_feed_is_closed(broker, user)

        pod_platform.kill("broker-lost")
        # Without the old one's databases: a broker that lost its data.
        pod_platform.launch_broker("broker-lost-again", url=broker_url)
        pod_platform.wait_until_ready("broker-lost-again", broker_url)

        async with open_feed(api, user, as_of, last_event_id="5.1.2") as feed:
            resets = [await feed.next_frame() for _ in range(2)]
            assert resets in (
                [
                    ("5.-.2", "cursor_reset", {"consumer": "my_reports"}),
                    ("5.-.-", "cursor_reset", {"consumer": "tenant_activity"}),
                ],
                [
                    ("5.1.-", "cursor_reset", {"consumer": "tenant_activity"}),
                    ("5.-.-", "cursor_reset", {"consumer": "my_reports"}),
                ],
            ), resets

            frames = []
            for event in (READY_2, COMPLETED_2, READY_3):
                await _store(broker, worker, event)
                frames.append(await feed.next_frame())
    assert frames == [
        ("5.1.-", "report_ready", {"report_id": REPORT_2}),
        ("5.1.2", "report_completed", {"event_id": COMPLETED_2["id"]}),
        ("5.3.2", "report_ready", {"report_id": REPORT_3}),
    ]

    refused = await pod_platform.log_lines("api-lost", CURSOR_REFUSED, count=2)
    assert sorted((line["fields"] for line in refused), key=lambda line: line["consumer"]) == [
        {
            "message": CURSOR_REFUSED,
            "tenant": TENANT,
            "owner": USER,
            "consumer": consumer,
            "partitions": "[5]",
        }
        for consumer in ("my_reports", "tenant_activity")
    ]
    failed = await pod_platform.log_lines("api-lost", SEEK_FAILED, count=2)
    assert [line["fields"] for line in failed] == [
        {"message": SEEK_FAILED, "slot_idx": 0, "error": SEEK_REFUSED_ERROR},
        {"message": SEEK_FAILED, "slot_idx": 0, "error": SEEK_REFUSED_ERROR},
    ]
    # The two seeks, and no other request.
    answered = await pod_platform.log_lines("broker-lost-again", REQUEST_REFUSED, count=2)
    subscriptions = [_subscription_of_seek(line["fields"]["instance"]) for line in answered]
    assert [line["fields"] for line in answered] == [
        {
            "message": REQUEST_REFUSED,
            "status": 400,
            "problem_type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "instance": f"/event-broker/v1/subscriptions/{subscription}:seek",
        }
        for subscription in subscriptions
    ]
    assert len(answered) == 2


async def test_a_cursor_below_the_retention_floor_resets_my_reports_and_the_next_report_arrives(
    pod_platform, tmp_path
):
    user = pod_platform.identity_provider.employee_token(USER, TENANT)
    worker = pod_platform.identity_provider.worker_token(WORKER, TENANT)
    broker_url = pod_platform.launch_broker("broker-expiry", retention=f"{RETENTION_SECONDS}s")
    pod_platform.wait_until_ready("broker-expiry", broker_url)
    api_url = pod_platform.launch_api("api-expiry", tmp_path / "reports.db", broker_url)
    pod_platform.wait_until_ready("api-expiry", api_url)

    async with (
        httpx.AsyncClient(base_url=api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(
            base_url=broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as broker,
    ):
        as_of = await _snapshot_instant(api, user)
        async with open_feed(api, user, as_of) as feed:
            await _store(broker, worker, READY_1)
            assert await feed.next_frame() == ("5.1.-", "report_ready", {"report_id": REPORT_1})
        await _wait_until_the_feed_is_closed(broker, user)

        # Expires before the page comes back, so the page never sees report 2.
        await _store(broker, worker, READY_2)
        deadline = time.monotonic() + SWEEP_BOUND_SECONDS
        while True:
            bounds = pod_platform.partition_bounds("broker-expiry", TOPIC, 5)
            if bounds == [{"hwm": 2, "floor": 2}] or time.monotonic() > deadline:
                break
            await asyncio.sleep(0.25)
        assert bounds == [{"hwm": 2, "floor": 2}]

        async with open_feed(api, user, as_of, last_event_id="5.1.-") as feed:
            assert await feed.next_frame() == (
                "5.-.-",
                "cursor_reset",
                {"consumer": "my_reports"},
            )
            # A reset of the other consumer would come before the completion.
            frames = []
            for event in (READY_3, COMPLETED_1):
                await _store(broker, worker, event)
                frames.append(await feed.next_frame())
    assert frames == [
        ("5.3.-", "report_ready", {"report_id": REPORT_3}),
        ("5.3.4", "report_completed", {"event_id": COMPLETED_1["id"]}),
    ]

    refused = await pod_platform.log_lines("api-expiry", CURSOR_REFUSED, count=1)
    assert [line["fields"] for line in refused] == [
        {
            "message": CURSOR_REFUSED,
            "tenant": TENANT,
            "owner": USER,
            "consumer": "my_reports",
            "partitions": "[5]",
        }
    ]
    failed = await pod_platform.log_lines("api-expiry", SEEK_FAILED, count=1)
    assert [line["fields"] for line in failed] == [
        {"message": SEEK_FAILED, "slot_idx": 0, "error": SEEK_REFUSED_ERROR}
    ]
    [answered] = await pod_platform.log_lines("broker-expiry", REQUEST_REFUSED, count=1)
    subscription = _subscription_of_seek(answered["fields"]["instance"])
    assert answered["fields"] == {
        "message": REQUEST_REFUSED,
        "status": 400,
        "problem_type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "instance": f"/event-broker/v1/subscriptions/{subscription}:seek",
    }


async def _snapshot_instant(api: httpx.AsyncClient, user: str) -> str:
    """The `as_of` of the user's list, which is still empty."""
    listed = await api.get("/reports/v1/reports", headers={"authorization": f"Bearer {user}"})
    assert listed.status_code == 200, listed.text
    as_of = listed.json()["as_of"]
    assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}
    return as_of


async def _store(broker: httpx.AsyncClient, worker: str, event: dict) -> None:
    published = await broker.post(
        "/event-broker/v1/events",
        headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
        json=event,
    )
    assert published.status_code == 201, published.text
    assert published.text == ""


async def _wait_until_the_feed_is_closed(broker: httpx.AsyncClient, user: str) -> None:
    """Returns once the broker holds no consumer group of the user's feed."""
    # The api sees the closed connection at the latest at its next keep-alive, 15 s apart.
    deadline = time.monotonic() + CLOSE_BOUND_SECONDS
    while True:
        groups = await broker.get(
            "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {user}"}
        )
        assert groups.status_code == 200, groups.text
        if groups.json()["items"] == [] or time.monotonic() > deadline:
            break
        await asyncio.sleep(0.25)
    assert groups.json() == {
        "items": [],
        "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
    }


def _subscription_of_seek(path: str) -> uuid.UUID:
    """The subscription's id, which the broker chose; any other path fails."""
    start, end = "/event-broker/v1/subscriptions/", ":seek"
    assert path.startswith(start) and path.endswith(end), path
    return uuid.UUID(path.removeprefix(start).removesuffix(end))
