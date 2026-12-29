"""A request on its way through the running worker to the user's report and her tenant's count.

The report can be read as soon as its ready event arrives, and each completed report adds one to
the count of its tenant only. The worker logs the request and its report under its replica id.
"""

from __future__ import annotations

import uuid

import httpx

from .broker_events import read_from_earliest
from .stack import WORKER_REPLICA_ID

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"


async def test_a_ready_event_carries_only_the_id_and_the_report_is_readable_at_once(
    stack, tenant
):
    owner_id = str(uuid.uuid4())
    owner = stack.identity_provider.employee_token(owner_id, tenant)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
        # Open before the first submission, so each read follows its event.
        read_from_earliest(broker, owner, tenant, READY, "only_mine") as events,
    ):
        submitted = {}
        for number in range(1, 21):
            amounts = {"travel_cents": 1000 + number, "meals_cents": 100 + number}
            response = await api.post(
                "/reports/v1/reports", headers={"authorization": f"Bearer {owner}"}, json=amounts
            )
            assert response.status_code == 202, response.text
            report_id = response.json()["report_id"]
            assert response.json() == {"report_id": report_id}
            submitted[report_id] = amounts

        arrived = []
        for _ in range(20):
            name, ready = await events.next_event()
            payload = ready["payload"]
            report_id = payload["subject"]
            # The worker stores the report before the event is published, so this is never a 404.
            response = await api.get(
                f"/reports/v1/reports/{report_id}", headers={"authorization": f"Bearer {owner}"}
            )
            assert (name, ready) == (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": payload["id"],
                        "type": READY,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": owner_id,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {"report_id": report_id},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            )
            assert response.status_code == 200, response.text
            assert report_id in submitted
            amounts = submitted[report_id]
            assert response.json() == {
                "report_id": report_id,
                **amounts,
                "total_cents": amounts["travel_cents"] + amounts["meals_cents"],
                "completed_at": response.json()["completed_at"],
            }
            arrived.append(report_id)

    # Each report arrived once.
    assert sorted(arrived) == sorted(submitted)


async def test_the_tenants_count_grows_by_one_per_completed_report(stack, tenant):
    owner = stack.identity_provider.employee_token(str(uuid.uuid4()), tenant)
    colleague = stack.identity_provider.employee_token(str(uuid.uuid4()), tenant)
    outsider = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
        # Open before the first submission, so each count read follows its event.
        read_from_earliest(broker, colleague, tenant, COMPLETED, "entire_tenant") as events,
    ):
        response = await api.get(
            "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {colleague}"}
        )
        assert response.status_code == 200, response.text
        assert response.json() == {"completed_reports": 0}
        response = await api.get(
            "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {outsider}"}
        )
        assert response.status_code == 200, response.text
        assert response.json() == {"completed_reports": 0}

        partitions = []
        for completed in range(1, 4):
            response = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {owner}"},
                json={"travel_cents": 1000 + completed, "meals_cents": 100},
            )
            assert response.status_code == 202, response.text
            assert response.json() == {"report_id": response.json()["report_id"]}

            name, activity = await events.next_event()
            payload = activity["payload"]
            assert (name, activity) == (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": payload["id"],
                        "type": COMPLETED,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": tenant,
                        "subject_type": ACTIVITY_SUBJECT_TYPE,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            ), completed
            partitions.append(payload["partition"])

            response = await api.get(
                "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {colleague}"}
            )
            assert response.status_code == 200, response.text
            assert response.json() == {"completed_reports": completed}
            response = await api.get(
                "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {outsider}"}
            )
            assert response.status_code == 200, response.text
            assert response.json() == {"completed_reports": 0}, completed

    assert partitions == [partitions[0]] * 3


async def test_a_request_becomes_the_users_ready_report_and_the_tenants_activity(stack, tenant):
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    report_id = "f5300000-0000-4000-8000-000000000001"

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        published = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e5300000-0000-4000-8000-000000000001",
                "type": REQUESTED,
                "subject_tenant": tenant,
                "source": "process-tests",
                "subject": report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": user_id,
                "occurred_at": "2026-12-02T10:00:00Z",
                "data": {"travel_cents": 12000, "meals_cents": 3500},
            },
        )
        assert published.status_code == 202, published.text
        assert published.text == ""

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            _, stored = await events.next_event()
        request_sequence = stored["payload"]["sequence"]

        assert len(WORKER_REPLICA_ID.encode()) == 64
        assert await stack.worker_log_records("report request received", tenant, count=1) == [
            {
                "message": "report request received",
                "tenant": tenant,
                "owner": user_id,
                "event_type": REQUESTED,
                "sequence": request_sequence,
                "replica": WORKER_REPLICA_ID,
            }
        ]
        assert await stack.worker_log_records("report ready committed", tenant, count=1) == [
            {
                "message": "report ready committed",
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": request_sequence,
                "report_id": report_id,
                "replica": WORKER_REPLICA_ID,
            }
        ]

        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            name, ready = await events.next_event()
        payload = ready["payload"]
        assert (name, ready) == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": payload["id"],
                    "type": READY,
                    "subject_tenant": tenant,
                    "source": "reports-worker",
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": {"report_id": report_id},
                    "partition": payload["partition"],
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )

        async with read_from_earliest(
            broker, user, tenant, COMPLETED, "entire_tenant"
        ) as events:
            name, activity = await events.next_event()
        completion = activity["payload"]
        assert (name, activity) == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": completion["id"],
                    "type": COMPLETED,
                    "subject_tenant": tenant,
                    "source": "reports-worker",
                    "subject": tenant,
                    "subject_type": ACTIVITY_SUBJECT_TYPE,
                    "occurred_at": completion["occurred_at"],
                    "trace_parent": None,
                    "data": {},
                    "partition": completion["partition"],
                    "sequence": completion["sequence"],
                    "sequence_time": completion["sequence_time"],
                },
            },
        )

    assert completion["id"] != payload["id"]
    assert completion["partition"] == payload["partition"]
    assert completion["sequence"] > payload["sequence"]
