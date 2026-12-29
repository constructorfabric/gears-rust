"""Submissions to the api: an allowed one is stored as the user's own report request.

A bad body, a worker and a caller naming no one are refused with the whole error body, and the
tenant's stream holds nothing of theirs.
"""

from __future__ import annotations

import uuid

import httpx

from .broker_events import read_from_earliest
from .stack import NO_KEEP_ALIVE

NIL = "00000000-0000-0000-0000-000000000000"
REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
REPORT_RESOURCE = "gts.fabrikam.finance.reports.report.v1~"
HTTP_REQUEST_RESOURCE = "gts.cf.core.http.request.v1~"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_a_submission_is_stored_as_the_users_own_request(stack):
    tenant = str(uuid.uuid4())
    other_tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    other_worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    outsider = stack.identity_provider.employee_token(outsider_id, other_tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    other_worker = stack.identity_provider.worker_token(other_worker_id, other_tenant)

    async with (
        httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 12000, "meals_cents": 3500},
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        report_id = response.json()["report_id"]
        assert response.json() == {"report_id": report_id}
        assert uuid.UUID(report_id).version == 7

        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {outsider}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 8000, "meals_cents": 1200},
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        other_report_id = response.json()["report_id"]
        assert response.json() == {"report_id": other_report_id}
        assert uuid.UUID(other_report_id).version == 7

        records = await stack.api_log_records(
            "report request published", tenant, other_tenant, count=2
        )
        # The api makes the event ids.
        event_id = records[0].get("event_id")
        other_event_id = records[1].get("event_id")
        assert records == [
            {
                "message": "report request published",
                "tenant": tenant,
                "owner": user_id,
                "event_type": REQUESTED,
                "event_id": event_id,
                "outcome": "Persisted",
            },
            {
                "message": "report request published",
                "tenant": other_tenant,
                "owner": outsider_id,
                "event_type": REQUESTED,
                "event_id": other_event_id,
                "outcome": "Persisted",
            },
        ]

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
                        "id": event_id,
                        "type": REQUESTED,
                        "subject_tenant": tenant,
                        "source": "reports-api",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_id,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {"travel_cents": 12000, "meals_cents": 3500},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            )
            assert payload["partition"] in range(8)
            # An idle stream sends a heartbeat after 5 s: a second request would be this frame.
            name, idle = await events.next_frame()
            assert (name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})

        async with read_from_earliest(
            broker, other_worker, other_tenant, REQUESTED, "entire_tenant"
        ) as events:
            stored = await events.next_event()
            assert stored[0] == "event", stored
            payload = stored[1]["payload"]
            assert stored == (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": other_event_id,
                        "type": REQUESTED,
                        "subject_tenant": other_tenant,
                        "source": "reports-api",
                        "subject": other_report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": outsider_id,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {"travel_cents": 8000, "meals_cents": 1200},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            )
            assert payload["partition"] in range(8)
            name, idle = await events.next_frame()
            assert (name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})


async def test_an_amount_out_of_bounds_or_a_malformed_body_is_refused_and_not_stored(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)

    async with (
        httpx.AsyncClient(
            base_url=stack.api_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        for field, travel, meals in [
            ("travel_cents", 0, 3500),
            ("travel_cents", 1_000_001, 3500),
            ("travel_cents", -1, 3500),
            ("travel_cents", 7_314_159, 3500),
            ("meals_cents", 12000, 0),
            ("meals_cents", 12000, 1_000_001),
            ("meals_cents", 12000, 7_314_159),
            # Both out of bounds: travel is checked first.
            ("travel_cents", 0, 0),
        ]:
            case = (travel, meals)
            response = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
                json={"travel_cents": travel, "meals_cents": meals},
            )
            assert response.status_code == 400, (case, response.text)
            assert not {"www-authenticate", "cache-control"} & response.headers.keys(), case
            # The amount appears nowhere else, so a body that echoed it would show it.
            assert "7314159" not in response.text, case
            assert response.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
                "title": "Invalid Argument",
                "status": 400,
                "detail": "Request validation failed",
                "instance": "/reports/v1/reports",
                "trace_id": TRACE_ID,
                "context": {
                    "resource_type": REPORT_RESOURCE,
                    "field_violations": [
                        {
                            "field": field,
                            "description": f"{field} must be from 1 to 1000000 cents",
                            "reason": "OUT_OF_RANGE",
                        }
                    ],
                },
            }, case

        for case, content_type, body, status, resource, field, description, reason in [
            (
                "no meals_cents",
                "application/json",
                '{"travel_cents":12000}',
                400,
                REPORT_RESOURCE,
                "meals_cents",
                "meals_cents is required",
                "REQUIRED",
            ),
            (
                "travel_cents a string",
                "application/json",
                '{"travel_cents":"12000","meals_cents":3500}',
                400,
                REPORT_RESOURCE,
                "travel_cents",
                "travel_cents must be a whole number of cents",
                "INVALID_TYPE",
            ),
            (
                "travel_cents a fraction",
                "application/json",
                '{"travel_cents":1.5,"meals_cents":3500}',
                400,
                REPORT_RESOURCE,
                "travel_cents",
                "travel_cents must be a whole number of cents",
                "INVALID_TYPE",
            ),
            (
                "not JSON",
                "application/json",
                '{"travel_cents": XPLANTED7, "meals_cents": 1}',
                400,
                HTTP_REQUEST_RESOURCE,
                "body",
                (
                    "Failed to parse the request body as JSON: travel_cents: expected value at "
                    "line 1 column 18"
                ),
                "json_syntax_error",
            ),
            (
                "text/plain",
                "text/plain",
                '{"travel_cents":12000,"meals_cents":3500}',
                415,
                HTTP_REQUEST_RESOURCE,
                "body",
                "Expected request with `Content-Type: application/json`",
                "missing_json_content_type",
            ),
        ]:
            response = await api.post(
                "/reports/v1/reports",
                headers={
                    "authorization": f"Bearer {user}",
                    "traceparent": TRACE_PARENT,
                    "content-type": content_type,
                },
                content=body,
            )
            assert response.status_code == status, (case, response.text)
            assert not {"www-authenticate", "cache-control"} & response.headers.keys(), case
            assert "XPLANTED7" not in response.text, case
            assert response.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
                "title": "Invalid Argument",
                "status": status,
                "detail": "Request validation failed",
                "instance": "/reports/v1/reports",
                "trace_id": TRACE_ID,
                "context": {
                    "resource_type": resource,
                    "field_violations": [
                        {"field": field, "description": description, "reason": reason}
                    ],
                },
            }, case

        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 1, "meals_cents": 1_000_000},
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        report_id = response.json()["report_id"]
        assert response.json() == {"report_id": report_id}
        assert uuid.UUID(report_id).version == 7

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
                        "id": payload["id"],
                        "type": REQUESTED,
                        "subject_tenant": tenant,
                        "source": "reports-api",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_id,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {"travel_cents": 1, "meals_cents": 1_000_000},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            )
            assert payload["partition"] in range(8)
            # An idle stream sends a heartbeat after 5 s: a refused body stored after all would come
            # before it.
            name, idle = await events.next_frame()
            assert (name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})


async def test_a_worker_and_a_caller_with_a_nil_tenant_or_subject_cannot_submit(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    report = {"travel_cents": 12000, "meals_cents": 3500}

    async with (
        httpx.AsyncClient(
            base_url=stack.api_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as api,
        httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker,
    ):
        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json=report,
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        report_id = response.json()["report_id"]
        assert response.json() == {"report_id": report_id}
        assert uuid.UUID(report_id).version == 7

        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
            json=report,
        )
        assert response.status_code == 403, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "the event broker refused to publish this report request as the caller",
                "resource_type": REPORT_RESOURCE,
            },
        }

        for changed in [{"tenant_id": NIL}, {"sub": NIL}]:
            token = stack.identity_provider.employee_token(user_id, tenant, **changed)
            response = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
                json=report,
            )
            assert response.status_code == 401, (changed, response.text)
            assert response.headers.get_list("www-authenticate") == [
                'Bearer error="invalid_token"'
            ], changed
            assert "cache-control" not in response.headers, changed
            assert response.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                "title": "Unauthenticated",
                "status": 401,
                "detail": "Authentication required",
                "instance": "/reports/v1/reports",
                "trace_id": TRACE_ID,
                "context": {"reason": "AUTHN_FAILED"},
            }, changed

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
                        "id": payload["id"],
                        "type": REQUESTED,
                        "subject_tenant": tenant,
                        "source": "reports-api",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_id,
                        "occurred_at": payload["occurred_at"],
                        "trace_parent": None,
                        "data": {"travel_cents": 12000, "meals_cents": 3500},
                        "partition": payload["partition"],
                        "sequence": payload["sequence"],
                        "sequence_time": payload["sequence_time"],
                    },
                },
            )
            assert payload["partition"] in range(8)
            # An idle stream sends a heartbeat after 5 s: a refused request stored after all would
            # come before it.
            name, idle = await events.next_frame()
            assert (name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})
