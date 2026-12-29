"""What a user's feed delivers, when it is refused, and what closing it removes.

A feed starts a little before the snapshot instant it is given, so it shows a report that was ready
before it opened. The broker holds two consumer groups for it while it is open. It carries the
user's own ready reports and her tenant's completions, never a colleague's report.
"""

from __future__ import annotations

import asyncio
import time
import uuid

import httpx

from .broker_events import read_from_earliest
from .feed import open_feed

READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
REPORT_RESOURCE = "gts.fabrikam.finance.reports.report.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"
LONG_AGO = "2000-01-01T00:00:00Z"
NIL = "00000000-0000-0000-0000-000000000000"
CLOSE_BOUND_SECONDS = 25

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_a_feed_delivers_a_report_that_was_ready_before_it_opened(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {user}"}
        )
        assert listed.status_code == 200, listed.text
        as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}

        published = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
            json={
                "id": "e9100000-0000-4000-8000-000000000001",
                "type": READY,
                "subject_tenant": tenant,
                "source": "process-tests",
                "subject": "f9100000-0000-4000-8000-000000000001",
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": user_id,
                "occurred_at": "2026-12-03T10:00:00Z",
                "data": {"report_id": "f9100000-0000-4000-8000-000000000001"},
            },
        )
        assert published.status_code == 201, published.text
        assert published.text == ""

        async with open_feed(api, user, as_of) as feed:
            frame = await feed.next_frame()

        # A frame's id is <partition>.<last ready>.<last completed>, by the broker's own numbers.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, stored = await events.next_event()
        partition, sequence = stored["payload"]["partition"], stored["payload"]["sequence"]
        assert frame == (
            f"{partition}.{sequence}.-",
            "report_ready",
            {"report_id": "f9100000-0000-4000-8000-000000000001"},
        )


async def test_closing_a_feed_deletes_both_its_groups(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {user}"}
        )
        assert listed.status_code == 200, listed.text
        as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}

        async with open_feed(api, user, as_of) as feed:
            groups = await broker.get(
                "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {user}"}
            )
            assert groups.status_code == 200, groups.text
            items = sorted(groups.json()["items"], key=lambda item: item["description"])
            assert len(items) == 2, groups.text
            assert {**groups.json(), "items": items} == {
                "items": [
                    {
                        "id": items[0]["id"],
                        "kind": "anonymous",
                        "tenant": tenant,
                        "owner_principal": user_id,
                        "description": "the reports api feed: my_reports",
                        "created_at": items[0]["created_at"],
                    },
                    {
                        "id": items[1]["id"],
                        "kind": "anonymous",
                        "tenant": tenant,
                        "owner_principal": user_id,
                        "description": "the reports api feed: tenant_activity",
                        "created_at": items[1]["created_at"],
                    },
                ],
                "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
            }

            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9300000-0000-4000-8000-000000000001",
                    "type": READY,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f9300000-0000-4000-8000-000000000001",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-12-03T10:00:00Z",
                    "data": {"report_id": "f9300000-0000-4000-8000-000000000001"},
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

            frame = await feed.next_frame()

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

        # Read only now: this reader adds a consumer group of its own to the user's list.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, stored = await events.next_event()
        partition, sequence = stored["payload"]["partition"], stored["payload"]["sequence"]
        assert frame == (
            f"{partition}.{sequence}.-",
            "report_ready",
            {"report_id": "f9300000-0000-4000-8000-000000000001"},
        )

    assert await stack.api_log_records("feed opened", tenant, count=1) == [
        {"message": "feed opened", "tenant": tenant, "owner": user_id, "start": as_of}
    ]
    assert await stack.api_log_records("report ready sent to the browser", tenant, count=1) == [
        {
            "message": "report ready sent to the browser",
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": sequence,
            "report_id": "f9300000-0000-4000-8000-000000000001",
        }
    ]
    assert await stack.api_log_records(
        "feed closed; consumers stopped, groups deleted", tenant, count=1
    ) == [
        {
            "message": "feed closed; consumers stopped, groups deleted",
            "tenant": tenant,
            "owner": user_id,
        }
    ]


async def test_a_feed_without_a_valid_since_or_for_a_nil_tenant_is_refused(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    user_without_tenant = stack.identity_provider.employee_token(user_id, tenant, tenant_id=NIL)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        for query, description, reason in [
            ("", "since is required", "REQUIRED"),
            ("?since=yesterday", "since must be an RFC 3339 time", "INVALID_FORMAT"),
            ("?since=X73141598", "since must be an RFC 3339 time", "INVALID_FORMAT"),
        ]:
            response = await api.get(
                f"/reports/v1/feed{query}",
                headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            )
            assert response.status_code == 400, (query, response.text)
            # The value sent is in no part of the body.
            assert "7314159" not in response.text, (query, response.text)
            assert response.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
                "title": "Invalid Argument",
                "status": 400,
                "detail": "Request validation failed",
                "instance": "/reports/v1/feed",
                "trace_id": TRACE_ID,
                "context": {
                    "resource_type": REPORT_RESOURCE,
                    "field_violations": [
                        {"field": "since", "description": description, "reason": reason}
                    ],
                },
            }, query

        response = await api.get(
            "/reports/v1/feed?since=2026-12-03T10:00:00.000Z",
            headers={
                "authorization": f"Bearer {user_without_tenant}",
                "traceparent": TRACE_PARENT,
            },
        )
        assert response.status_code == 401, response.text
        assert response.headers.get_list("www-authenticate") == ['Bearer error="invalid_token"']
        assert "cache-control" not in response.headers
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/reports/v1/feed",
            "trace_id": TRACE_ID,
            "context": {"reason": "AUTHN_FAILED"},
        }

        groups = await broker.get(
            "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {user}"}
        )
        assert groups.status_code == 200, groups.text
        assert groups.json() == {
            "items": [],
            "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
        }

        async with open_feed(api, user, "2026-12-03T10:00:01.000Z"):
            pass

    # The log is written in order, so a refused feed that was opened after all would be first.
    assert await stack.api_log_records("feed opened", tenant, NIL, count=1) == [
        {
            "message": "feed opened",
            "tenant": tenant,
            "owner": user_id,
            "start": "2026-12-03T10:00:01.000Z",
        }
    ]


async def test_a_report_ready_just_before_the_snapshot_still_arrives(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    ready = {
        "type": READY,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-12-03T10:00:00Z",
    }

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        published = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
            json={
                "id": "e9600000-0000-4000-8000-000000000001",
                "subject": "f9600000-0000-4000-8000-000000000001",
                "data": {"report_id": "f9600000-0000-4000-8000-000000000001"},
                **ready,
            },
        )
        assert published.status_code == 201, published.text
        assert published.text == ""

        # `as_of` is later than the stored event: only a feed that starts before it shows the event.
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {user}"}
        )
        assert listed.status_code == 200, listed.text
        as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}

        async with (
            open_feed(api, user, as_of) as feed,
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
        ):
            frame = await feed.next_frame()
            _, stored = await events.next_event()
            partition, sequence = stored["payload"]["partition"], stored["payload"]["sequence"]
            assert frame == (
                f"{partition}.{sequence}.-",
                "report_ready",
                {"report_id": "f9600000-0000-4000-8000-000000000001"},
            )

            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9600000-0000-4000-8000-000000000002",
                    "subject": "f9600000-0000-4000-8000-000000000002",
                    "data": {"report_id": "f9600000-0000-4000-8000-000000000002"},
                    **ready,
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

            # The next frame is the later report: the feed sent nothing else in between.
            frame = await feed.next_frame()
            _, stored = await events.next_event()
            partition, sequence = stored["payload"]["partition"], stored["payload"]["sequence"]
            assert frame == (
                f"{partition}.{sequence}.-",
                "report_ready",
                {"report_id": "f9600000-0000-4000-8000-000000000002"},
            )


async def test_a_users_feed_never_carries_a_colleagues_ready_report(stack, tenant):
    owner_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    owner = stack.identity_provider.employee_token(owner_id, tenant)
    colleague = stack.identity_provider.employee_token(colleague_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {owner}"}
        )
        assert listed.status_code == 200, listed.text
        owner_as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": owner_as_of, "items": [], "next_before": None}
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {colleague}"}
        )
        assert listed.status_code == 200, listed.text
        colleague_as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": colleague_as_of, "items": [], "next_before": None}

        async with (
            open_feed(api, owner, owner_as_of) as owner_feed,
            open_feed(api, colleague, colleague_as_of) as colleague_feed,
        ):
            submitted = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {owner}"},
                json={"travel_cents": 12000, "meals_cents": 3500},
            )
            assert submitted.status_code == 202, submitted.text
            report_id = submitted.json()["report_id"]
            assert submitted.json() == {"report_id": report_id}
            frames = [await owner_feed.next_frame() for _ in range(2)]

            # The broker's own numbers: a frame's id is <partition>.<last ready>.<last completed>.
            async with read_from_earliest(broker, owner, tenant, READY, "only_mine") as events:
                _, stored = await events.next_event()
            partition = stored["payload"]["partition"]
            ready = stored["payload"]["sequence"]
            async with read_from_earliest(
                broker, owner, tenant, COMPLETED, "entire_tenant"
            ) as events:
                _, stored = await events.next_event()
            completed = stored["payload"]["sequence"]
            event_id = stored["payload"]["id"]
            assert str(uuid.UUID(event_id)) == event_id

            report = {"report_id": report_id}
            completion = {"event_id": event_id}
            assert frames in (
                [
                    (f"{partition}.{ready}.-", "report_ready", report),
                    (f"{partition}.{ready}.{completed}", "report_completed", completion),
                ],
                [
                    (f"{partition}.-.{completed}", "report_completed", completion),
                    (f"{partition}.{ready}.{completed}", "report_ready", report),
                ],
            ), frames

            frame = await colleague_feed.next_frame()
            assert frame == (f"{partition}.-.{completed}", "report_completed", completion)

            # The owner's report is stored before this one on the same partition, so a feed
            # that carried it would show it first.
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9200000-0000-4000-8000-000000000001",
                    "type": READY,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f9200000-0000-4000-8000-000000000001",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": colleague_id,
                    "occurred_at": "2026-12-03T10:00:00Z",
                    "data": {"report_id": "f9200000-0000-4000-8000-000000000001"},
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

            frame = await colleague_feed.next_frame()
            async with read_from_earliest(broker, colleague, tenant, READY, "only_mine") as events:
                _, stored = await events.next_event()
            colleague_ready = stored["payload"]["sequence"]
            assert frame == (
                f"{partition}.{colleague_ready}.{completed}",
                "report_ready",
                {"report_id": "f9200000-0000-4000-8000-000000000001"},
            )

    records = await stack.api_log_records("tenant activity sent to the browser", tenant, count=2)
    assert sorted(records, key=lambda record: record["owner"]) == [
        {
            "message": "tenant activity sent to the browser",
            "tenant": tenant,
            "owner": reader_id,
            "event_type": COMPLETED,
            "sequence": completed,
            "event_id": event_id,
        }
        for reader_id in sorted([owner_id, colleague_id])
    ]
    assert await stack.api_log_records("report ready sent to the browser", tenant, count=2) == [
        {
            "message": "report ready sent to the browser",
            "tenant": tenant,
            "owner": owner_id,
            "event_type": READY,
            "sequence": ready,
            "report_id": report_id,
        },
        {
            "message": "report ready sent to the browser",
            "tenant": tenant,
            "owner": colleague_id,
            "event_type": READY,
            "sequence": colleague_ready,
            "report_id": "f9200000-0000-4000-8000-000000000001",
        },
    ]


async def test_a_since_far_in_the_past_replays_only_the_users_own_ready_reports(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    ready = {
        "type": READY,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "occurred_at": "2026-12-03T10:00:00Z",
    }
    users_ready = {
        "id": "e9500000-0000-4000-8000-000000000001",
        "subject": "f9500000-0000-4000-8000-000000000001",
        "subject_owner": user_id,
        "data": {"report_id": "f9500000-0000-4000-8000-000000000001"},
        **ready,
    }
    colleagues_ready = {
        "id": "e9500000-0000-4000-8000-000000000002",
        "subject": "f9500000-0000-4000-8000-000000000002",
        "subject_owner": colleague_id,
        "data": {"report_id": "f9500000-0000-4000-8000-000000000002"},
        **ready,
    }
    completion_event = {
        "id": "e9500000-0000-4000-8000-000000000003",
        "type": COMPLETED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject": tenant,
        "subject_type": ACTIVITY_SUBJECT_TYPE,
        "occurred_at": "2026-12-03T10:00:00Z",
        "data": {},
    }

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        for event in [users_ready, colleagues_ready, completion_event]:
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json=event,
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

        async with open_feed(api, user, LONG_AGO) as feed:
            replayed = [await feed.next_frame() for _ in range(2)]

            # The broker's own numbers: a frame's id is <partition>.<last ready>.<last completed>.
            async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
                _, stored = await events.next_event()
            partition = stored["payload"]["partition"]
            sequence = stored["payload"]["sequence"]
            async with read_from_earliest(
                broker, user, tenant, COMPLETED, "entire_tenant"
            ) as events:
                _, stored = await events.next_event()
            completed = stored["payload"]["sequence"]

            report = {"report_id": "f9500000-0000-4000-8000-000000000001"}
            completion = {"event_id": "e9500000-0000-4000-8000-000000000003"}
            assert replayed in (
                [
                    (f"{partition}.{sequence}.-", "report_ready", report),
                    (f"{partition}.{sequence}.{completed}", "report_completed", completion),
                ],
                [
                    (f"{partition}.-.{completed}", "report_completed", completion),
                    (f"{partition}.{sequence}.{completed}", "report_ready", report),
                ],
            ), replayed

            # The colleague's report is stored before this one on the same partition, so a feed
            # that carried it would show it before this one.
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9500000-0000-4000-8000-000000000004",
                    "subject": "f9500000-0000-4000-8000-000000000003",
                    "subject_owner": user_id,
                    "data": {"report_id": "f9500000-0000-4000-8000-000000000003"},
                    **ready,
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

            frame = await feed.next_frame()
            async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
            later_sequence = stored[1]["sequence"]
            assert frame == (
                f"{partition}.{later_sequence}.{completed}",
                "report_ready",
                {"report_id": "f9500000-0000-4000-8000-000000000003"},
            )
