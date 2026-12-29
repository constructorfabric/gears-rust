"""Publishes the broker refuses: another tenant, another owner, a worker's type, a bad amount.

Each is answered with its whole error body and nothing of it is stored. An allowed publish beside it
is stored as sent, and is the event the tenant's stream holds.
"""

from __future__ import annotations

import uuid

import httpx

from .broker_events import TOPIC, read_from_earliest
from .stack import NO_KEEP_ALIVE

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
REQUEST_RESOURCE = "gts.cf.core.events.request.v1~"
TOPIC_RESOURCE = "gts.cf.core.events.topic.v1~"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_a_publish_into_another_tenant_is_refused_and_not_stored(stack):
    tenant = str(uuid.uuid4())
    other_tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    outsider = stack.identity_provider.employee_token(outsider_id, other_tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    request = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": {"travel_cents": 12000, "meals_cents": 3500},
    }

    async with httpx.AsyncClient(
        base_url=stack.broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as broker:
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {outsider}", "traceparent": TRACE_PARENT},
            json={
                "id": "e8100000-0000-4000-8000-000000000007",
                "subject": "f8100000-0000-4000-8000-000000000001",
                "subject_owner": outsider_id,
                **request,
            },
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/event-broker/v1/events",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "access denied by policy",
                "resource_type": REQUEST_RESOURCE,
            },
        }

        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e8100000-0000-4000-8000-000000000007",
                "subject": "f8100000-0000-4000-8000-000000000007",
                "subject_owner": user_id,
                **request,
            },
        )
        assert response.status_code == 202, response.text
        assert response.text == ""

        # A request's partition key is its id, and both have the same one. The broker stores the
        # events of one key in publish order, so a stored refused event would come first.
        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = await events.next_event()
        assert stored[0] == "event", stored
        payload = stored[1]["payload"]
        assert stored == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": "e8100000-0000-4000-8000-000000000007",
                    "type": REQUESTED,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f8100000-0000-4000-8000-000000000007",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": None,
                    "data": {"travel_cents": 12000, "meals_cents": 3500},
                    "partition": 7,
                    # Other tests publish to this partition too.
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )


async def test_a_publish_for_another_owner_or_of_a_worker_type_is_refused_and_not_stored(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    request = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": {"travel_cents": 12000, "meals_cents": 3500},
    }
    ready = {
        "type": READY,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-11-20T10:00:00Z",
    }

    async with httpx.AsyncClient(
        base_url=stack.broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as broker:
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={
                "id": "e8200000-0000-4000-8000-00000000000e",
                "subject": "f8200000-0000-4000-8000-000000000001",
                "subject_owner": colleague_id,
                **request,
            },
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/event-broker/v1/events",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "access denied by policy",
                "resource_type": REQUEST_RESOURCE,
            },
        }

        # Owned by the user herself: were it stored, she would read it.
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={
                "id": "e8200000-0000-4000-8000-0000000000f1",
                "subject": "f8200000-0000-4000-8000-0000000000f1",
                "data": {"report_id": "f8200000-0000-4000-8000-0000000000f1"},
                **ready,
            },
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/event-broker/v1/events",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "access denied by policy",
                "resource_type": REQUEST_RESOURCE,
            },
        }

        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e8200000-0000-4000-8000-00000000000e",
                "subject": "f8200000-0000-4000-8000-00000000000e",
                "subject_owner": user_id,
                **request,
            },
        )
        assert response.status_code == 202, response.text
        assert response.text == ""

        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {worker}"},
            json={
                "id": "e8200000-0000-4000-8000-0000000000f2",
                "subject": "f8200000-0000-4000-8000-0000000000f2",
                "data": {"report_id": "f8200000-0000-4000-8000-0000000000f2"},
                **ready,
            },
        )
        assert response.status_code == 202, response.text
        assert response.text == ""

        # A request's partition key is its id, and both requests have the same one. The broker
        # stores the events of one key in publish order, so a stored refused event would come
        # first.
        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = await events.next_event()
        assert stored[0] == "event", stored
        payload = stored[1]["payload"]
        assert stored == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": "e8200000-0000-4000-8000-00000000000e",
                    "type": REQUESTED,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f8200000-0000-4000-8000-00000000000e",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": None,
                    "data": {"travel_cents": 12000, "meals_cents": 3500},
                    "partition": 6,
                    # Other tests publish to this partition too.
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )

        # A ready event's partition key is its tenant, so these two have one key as well.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            stored = await events.next_event()
        assert stored[0] == "event", stored
        payload = stored[1]["payload"]
        assert stored == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": "e8200000-0000-4000-8000-0000000000f2",
                    "type": READY,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f8200000-0000-4000-8000-0000000000f2",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": None,
                    "data": {"report_id": "f8200000-0000-4000-8000-0000000000f2"},
                    # The tenant is new in each run.
                    "partition": payload["partition"],
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )


async def test_an_out_of_range_amount_is_refused_and_not_stored(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    request = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-11-20T10:00:00Z",
    }

    async with httpx.AsyncClient(
        base_url=stack.broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as broker:
        # The contract allows 1,000,000 cents at most.
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={
                "id": "e8300000-0000-4000-8000-000000000002",
                "subject": "f8300000-0000-4000-8000-000000000001",
                "data": {"travel_cents": 1_000_001, "meals_cents": 3500},
                **request,
            },
        )
        assert response.status_code == 422, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 422,
            "detail": "Request validation failed",
            "instance": "/event-broker/v1/events",
            "trace_id": TRACE_ID,
            "context": {
                "field_violations": [
                    {
                        "field": "(payload)",
                        "description": "event data does not satisfy the event type's data schema",
                        "reason": "schema_validation",
                    }
                ],
                "resource_type": TOPIC_RESOURCE,
                "resource_name": TOPIC,
            },
        }

        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e8300000-0000-4000-8000-000000000002",
                "subject": "f8300000-0000-4000-8000-000000000002",
                "data": {"travel_cents": 12000, "meals_cents": 3500},
                **request,
            },
        )
        assert response.status_code == 202, response.text
        assert response.text == ""

        # A request's partition key is its id, and both have the same one. The broker stores the
        # events of one key in publish order, so a stored refused event would come first.
        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = await events.next_event()
        assert stored[0] == "event", stored
        payload = stored[1]["payload"]
        assert stored == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": "e8300000-0000-4000-8000-000000000002",
                    "type": REQUESTED,
                    "subject_tenant": tenant,
                    "source": "process-tests",
                    "subject": "f8300000-0000-4000-8000-000000000002",
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": None,
                    "data": {"travel_cents": 12000, "meals_cents": 3500},
                    "partition": 1,
                    # Other tests publish to this partition too.
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )
