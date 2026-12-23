"""A request no report can be made of is skipped, and its partition moves on.

The broker admits it, but the worker commits past it, logs why, and completes the next request on
the same partition.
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


async def test_a_request_with_a_subject_that_is_no_report_id_is_skipped_for_good(stack, tenant):
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    request = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-12-02T10:00:00Z",
        "data": {"travel_cents": 12000, "meals_cents": 3500},
    }

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        # A subject is free text for the broker and the policy; both ids are on partition 1.
        for event_id, subject in [
            ("e5400000-0000-4000-8000-000000000004", "not-a-report-id"),
            (
                "e5400000-0000-4000-8000-000000000005",
                "f5400000-0000-4000-8000-000000000005",
            ),
        ]:
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {user}", "prefer": "wait=5"},
                json={"id": event_id, "subject": subject, **request},
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
        assert [(event["id"], event["partition"]) for event in stored] == [
            ("e5400000-0000-4000-8000-000000000004", 1),
            ("e5400000-0000-4000-8000-000000000005", 1),
        ]
        skipped_sequence, next_sequence = [event["sequence"] for event in stored]

        skipped = "report request cannot become a report; skipped"
        skipped_records = [
            {
                "message": skipped,
                "tenant": tenant,
                "sequence": skipped_sequence,
                "missing": "subject",
            }
        ]
        assert await stack.worker_log_records(skipped, tenant, count=1) == skipped_records
        assert await stack.worker_log_records("report ready committed", tenant, count=1) == [
            {
                "message": "report ready committed",
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": next_sequence,
                "report_id": "f5400000-0000-4000-8000-000000000005",
                "replica": WORKER_REPLICA_ID,
            }
        ]
        # Logged before the report above, so a record of the skipped request would be here.
        assert await stack.worker_log_records("report request received", tenant, count=1) == [
            {
                "message": "report request received",
                "tenant": tenant,
                "owner": user_id,
                "event_type": REQUESTED,
                "sequence": next_sequence,
                "replica": WORKER_REPLICA_ID,
            }
        ]
        # Still the only one, now that the next request is done.
        assert await stack.worker_log_records(skipped, tenant, count=1) == skipped_records

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            name, ready = await events.next_event()
            completed = await completions.next_event()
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
                    "subject": "f5400000-0000-4000-8000-000000000005",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": {"report_id": "f5400000-0000-4000-8000-000000000005"},
                    "partition": payload["partition"],
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )
        completion = completed[1]["payload"]
        assert completed == (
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
                    "partition": payload["partition"],
                    "sequence": completion["sequence"],
                    "sequence_time": completion["sequence_time"],
                },
            },
        )
        # The tenant's results are on one partition: one of the skipped request would come first.
        assert completion["sequence"] > payload["sequence"]


async def test_an_undecodable_request_is_skipped_and_the_next_one_completes(stack, tenant):
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    request = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-12-02T10:00:00Z",
    }

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        # To JSON Schema a number with a zero fraction is an integer, so the broker admits
        # `2000.0`; the worker cannot decode it into whole cents. Both ids are on partition 4.
        for event_id, subject, travel_cents in [
            (
                "e5410000-0000-4000-8000-000000000001",
                "f5410000-0000-4000-8000-000000000001",
                2000.0,
            ),
            (
                "e5410000-0000-4000-8000-000000000005",
                "f5410000-0000-4000-8000-000000000005",
                2000,
            ),
        ]:
            data = {"travel_cents": travel_cents, "meals_cents": 1500}
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {user}", "prefer": "wait=5"},
                json={"id": event_id, "subject": subject, "data": data, **request},
            )
            assert published.status_code == 201, published.text
            assert published.text == ""

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = [(await events.next_event())[1]["payload"] for _ in range(2)]
        assert [(event["id"], event["partition"]) for event in stored] == [
            ("e5410000-0000-4000-8000-000000000001", 4),
            ("e5410000-0000-4000-8000-000000000005", 4),
        ]
        skipped_sequence, next_sequence = [event["sequence"] for event in stored]

        skipped = "report request cannot be decoded; skipped"
        skipped_records = [
            {
                "message": skipped,
                "tenant": tenant,
                "sequence": skipped_sequence,
                "event_type": REQUESTED,
            }
        ]
        assert await stack.worker_log_records(skipped, tenant, count=1) == skipped_records
        assert await stack.worker_log_records("report ready committed", tenant, count=1) == [
            {
                "message": "report ready committed",
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": next_sequence,
                "report_id": "f5410000-0000-4000-8000-000000000005",
                "replica": WORKER_REPLICA_ID,
            }
        ]
        # Logged before the report above, so a record of the skipped request would be here.
        assert await stack.worker_log_records("report request received", tenant, count=1) == [
            {
                "message": "report request received",
                "tenant": tenant,
                "owner": user_id,
                "event_type": REQUESTED,
                "sequence": next_sequence,
                "replica": WORKER_REPLICA_ID,
            }
        ]
        # Still the only one, now that the next request is done.
        assert await stack.worker_log_records(skipped, tenant, count=1) == skipped_records

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            name, ready = await events.next_event()
            completed = await completions.next_event()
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
                    "subject": "f5410000-0000-4000-8000-000000000005",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": {"report_id": "f5410000-0000-4000-8000-000000000005"},
                    "partition": payload["partition"],
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )
        completion = completed[1]["payload"]
        assert completed == (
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
                    "partition": payload["partition"],
                    "sequence": completion["sequence"],
                    "sequence_time": completion["sequence_time"],
                },
            },
        )
        # The tenant's results are on one partition: one of the skipped request would come first.
        assert completion["sequence"] > payload["sequence"]
