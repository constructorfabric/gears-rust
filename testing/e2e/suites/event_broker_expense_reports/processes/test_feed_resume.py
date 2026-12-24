"""Where a user's feed resumes when the page opens it again with the id of the last frame it saw.

It then delivers exactly what was published after that frame. An id that is no cursor is ignored,
never logged, and the feed starts at the snapshot instant as on a first open.
"""

from __future__ import annotations

import uuid

import httpx

from .broker_events import read_from_earliest
from .feed import open_feed

READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"
# Stands where the last ready sequence does, so the id is no cursor. Searched for in the api's log
# with its `1a`: the digits alone could match a long number of an unrelated line.
PLANTED = "1a7314159"


async def test_a_reconnect_delivers_exactly_what_was_missed(stack):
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
    completed = {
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
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {user}"}
        )
        assert listed.status_code == 200, listed.text
        as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}

        first_open = []
        async with open_feed(api, user, as_of) as feed:
            # Each is published after the frame of the one before, so the order is fixed.
            for event in [
                {
                    "id": "e9700000-0000-4000-8000-000000000001",
                    "subject": "f9700000-0000-4000-8000-000000000001",
                    "data": {"report_id": "f9700000-0000-4000-8000-000000000001"},
                    **ready,
                },
                {"id": "e9700000-0000-4000-8000-000000000002", **completed},
            ]:
                published = await broker.post(
                    "/event-broker/v1/events",
                    headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                    json=event,
                )
                assert published.status_code == 201, published.text
                assert published.text == ""
                first_open.append(await feed.next_frame())

        # Missed: published while no feed is open.
        for event in [
            {
                "id": "e9700000-0000-4000-8000-000000000003",
                "subject": "f9700000-0000-4000-8000-000000000002",
                "data": {"report_id": "f9700000-0000-4000-8000-000000000002"},
                **ready,
            },
            {"id": "e9700000-0000-4000-8000-000000000004", **completed},
            {
                "id": "e9700000-0000-4000-8000-000000000005",
                "subject": "f9700000-0000-4000-8000-000000000003",
                "data": {"report_id": "f9700000-0000-4000-8000-000000000003"},
                **ready,
            },
        ]:
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json=event,
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

        # The broker's own numbers: a frame's id is <partition>.<last ready>.<last completed>.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            stored = [(await events.next_event())[1]["payload"] for _ in range(3)]
        partition = stored[0]["partition"]
        ready_1, ready_2, ready_3 = [event["sequence"] for event in stored]
        async with read_from_earliest(
            broker, user, tenant, COMPLETED, "entire_tenant"
        ) as events:
            stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
        completed_1, completed_2 = [event["sequence"] for event in stored]

        assert first_open == [
            (
                f"{partition}.{ready_1}.-",
                "report_ready",
                {"report_id": "f9700000-0000-4000-8000-000000000001"},
            ),
            (
                f"{partition}.{ready_1}.{completed_1}",
                "report_completed",
                {"event_id": "e9700000-0000-4000-8000-000000000002"},
            ),
        ]
        last_seen = f"{partition}.{ready_1}.{completed_1}"
        second_report = {"report_id": "f9700000-0000-4000-8000-000000000002"}
        third_report = {"report_id": "f9700000-0000-4000-8000-000000000003"}
        second_completion = {"event_id": "e9700000-0000-4000-8000-000000000004"}
        async with open_feed(api, user, as_of, last_event_id=last_seen) as feed:
            missed = [await feed.next_frame() for _ in range(3)]
            # The completion comes from a consumer of its own, so at any place among the reports.
            assert missed in (
                [
                    (f"{partition}.{ready_2}.{completed_1}", "report_ready", second_report),
                    (f"{partition}.{ready_3}.{completed_1}", "report_ready", third_report),
                    (f"{partition}.{ready_3}.{completed_2}", "report_completed", second_completion),
                ],
                [
                    (f"{partition}.{ready_2}.{completed_1}", "report_ready", second_report),
                    (f"{partition}.{ready_2}.{completed_2}", "report_completed", second_completion),
                    (f"{partition}.{ready_3}.{completed_2}", "report_ready", third_report),
                ],
                [
                    (f"{partition}.{ready_1}.{completed_2}", "report_completed", second_completion),
                    (f"{partition}.{ready_2}.{completed_2}", "report_ready", second_report),
                    (f"{partition}.{ready_3}.{completed_2}", "report_ready", third_report),
                ],
            ), missed

            # A frame sent twice, or one seen before the reconnect, would come before these.
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9700000-0000-4000-8000-000000000006",
                    "subject": "f9700000-0000-4000-8000-000000000004",
                    "data": {"report_id": "f9700000-0000-4000-8000-000000000004"},
                    **ready,
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""
            later = [await feed.next_frame()]

            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={"id": "e9700000-0000-4000-8000-000000000007", **completed},
            )
            assert published.status_code == 201, published.text
            assert published.text == ""
            later.append(await feed.next_frame())
            async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(4)]
            ready_4 = stored[3]["sequence"]
            async with read_from_earliest(
                broker, user, tenant, COMPLETED, "entire_tenant"
            ) as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(3)]
            completed_3 = stored[2]["sequence"]
            assert later == [
                (
                    f"{partition}.{ready_4}.{completed_2}",
                    "report_ready",
                    {"report_id": "f9700000-0000-4000-8000-000000000004"},
                ),
                (
                    f"{partition}.{ready_4}.{completed_3}",
                    "report_completed",
                    {"event_id": "e9700000-0000-4000-8000-000000000007"},
                ),
            ]

    assert await stack.api_log_records("feed opened", tenant, count=2) == [
        {"message": "feed opened", "tenant": tenant, "owner": user_id, "start": as_of},
        {"message": "feed opened", "tenant": tenant, "owner": user_id, "start": last_seen},
    ]


async def test_a_malformed_last_event_id_is_ignored_and_the_feed_starts_at_since(stack):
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
    completed = {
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
        listed = await api.get(
            "/reports/v1/reports", headers={"authorization": f"Bearer {user}"}
        )
        assert listed.status_code == 200, listed.text
        as_of = listed.json()["as_of"]
        assert listed.json() == {"as_of": as_of, "items": [], "next_before": None}

        first_open = []
        async with open_feed(api, user, as_of) as feed:
            # Each is published after the frame of the one before, so the order is fixed.
            for event in [
                {
                    "id": "e9800000-0000-4000-8000-000000000001",
                    "subject": "f9800000-0000-4000-8000-000000000001",
                    "data": {"report_id": "f9800000-0000-4000-8000-000000000001"},
                    **ready,
                },
                {"id": "e9800000-0000-4000-8000-000000000002", **completed},
            ]:
                published = await broker.post(
                    "/event-broker/v1/events",
                    headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                    json=event,
                )
                assert published.status_code == 201, published.text
                assert published.text == ""
                first_open.append(await feed.next_frame())

        # The broker's own numbers: a frame's id is <partition>.<last ready>.<last completed>.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, stored = await events.next_event()
        partition = stored["payload"]["partition"]
        ready_1 = stored["payload"]["sequence"]
        async with read_from_earliest(
            broker, user, tenant, COMPLETED, "entire_tenant"
        ) as events:
            _, stored = await events.next_event()
        completed_1 = stored["payload"]["sequence"]

        report = {"report_id": "f9800000-0000-4000-8000-000000000001"}
        completion = {"event_id": "e9800000-0000-4000-8000-000000000002"}
        assert first_open == [
            (f"{partition}.{ready_1}.-", "report_ready", report),
            (f"{partition}.{ready_1}.{completed_1}", "report_completed", completion),
        ]
        malformed = f"{partition}.{PLANTED}.{completed_1}"
        async with open_feed(api, user, as_of, last_event_id=malformed) as feed:
            replayed = [await feed.next_frame() for _ in range(2)]
            assert replayed in (
                [
                    (f"{partition}.{ready_1}.-", "report_ready", report),
                    (f"{partition}.{ready_1}.{completed_1}", "report_completed", completion),
                ],
                [
                    (f"{partition}.-.{completed_1}", "report_completed", completion),
                    (f"{partition}.{ready_1}.{completed_1}", "report_ready", report),
                ],
            ), replayed

            # A third frame of the replay would come before these.
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={
                    "id": "e9800000-0000-4000-8000-000000000003",
                    "subject": "f9800000-0000-4000-8000-000000000002",
                    "data": {"report_id": "f9800000-0000-4000-8000-000000000002"},
                    **ready,
                },
            )
            assert published.status_code == 201, published.text
            assert published.text == ""
            later = [await feed.next_frame()]

            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {worker}", "prefer": "wait=5"},
                json={"id": "e9800000-0000-4000-8000-000000000004", **completed},
            )
            assert published.status_code == 201, published.text
            assert published.text == ""
            later.append(await feed.next_frame())
            async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
            ready_2 = stored[1]["sequence"]
            async with read_from_earliest(
                broker, user, tenant, COMPLETED, "entire_tenant"
            ) as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
            completed_2 = stored[1]["sequence"]
            assert later == [
                (
                    f"{partition}.{ready_2}.{completed_1}",
                    "report_ready",
                    {"report_id": "f9800000-0000-4000-8000-000000000002"},
                ),
                (
                    f"{partition}.{ready_2}.{completed_2}",
                    "report_completed",
                    {"event_id": "e9800000-0000-4000-8000-000000000004"},
                ),
            ]

    assert await stack.api_log_records("feed opened", tenant, count=2) == [
        {"message": "feed opened", "tenant": tenant, "owner": user_id, "start": as_of},
        {"message": "feed opened", "tenant": tenant, "owner": user_id, "start": as_of},
    ]
    assert PLANTED not in stack.api_log()
