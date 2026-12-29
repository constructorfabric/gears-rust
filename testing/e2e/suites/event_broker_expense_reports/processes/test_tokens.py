"""What the broker and the api answer to a token that is wrong in one claim.

Each refuses it with a 401, as the broker does a nil tenant or subject, and the api a request with
no token. The same calls with a good token succeed first. The sign-in settings need no token.
"""

from __future__ import annotations

import time
import uuid

import httpx

from .stack import NO_KEEP_ALIVE

NIL = "00000000-0000-0000-0000-000000000000"
TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"
REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
GROUP_ID_PREFIX = "gts.cf.core.events.consumer_group.v1~"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_the_broker_refuses_a_token_with_one_wrong_claim_or_an_unknown_key(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    event = {
        "type": REQUESTED,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject": "f3000000-0000-4000-8000-000000000001",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": user_id,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": {"travel_cents": 12000, "meals_cents": 3500},
    }

    async with httpx.AsyncClient(
        base_url=stack.broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as broker:
        # The user's own token is accepted: each token below differs from it in one thing.
        token = stack.identity_provider.employee_token(user_id, tenant)
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
            json={"id": "e3000000-0000-4000-8000-000000000001", **event},
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        assert response.text == ""

        for event_id, changed in [
            # Past the 60 s the processes allow for clock differences.
            ("e3000000-0000-4000-8000-000000000002", {"exp": int(time.time()) - 600}),
            ("e3000000-0000-4000-8000-000000000003", {"iss": "https://localhost/realms/other"}),
            ("e3000000-0000-4000-8000-000000000004", {"aud": "other-service"}),
            ("e3000000-0000-4000-8000-000000000005", {"tenant_id": None}),
            ("e3000000-0000-4000-8000-000000000006", {"sub": "not-a-uuid"}),
            ("e3000000-0000-4000-8000-000000000007", {"key_id": "unknown-key"}),
        ]:
            token = stack.identity_provider.employee_token(user_id, tenant, **changed)
            response = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
                json={"id": event_id, **event},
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
                "instance": "/event-broker/v1/events",
                "trace_id": TRACE_ID,
                "context": {"reason": "AUTHN_FAILED"},
            }, changed


async def test_the_broker_refuses_a_caller_whose_tenant_or_subject_is_nil(stack):
    tenant = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    report_owner_id = str(uuid.uuid4())
    ready = {
        "type": READY,
        "subject_tenant": tenant,
        "source": "process-tests",
        "subject": "f4000000-0000-4000-8000-000000000001",
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": report_owner_id,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": {"report_id": "f4000000-0000-4000-8000-000000000001"},
    }
    producer = {"mode": "chained", "client_agent": "process-tests"}
    interest = {
        "topic": TOPIC,
        "subject_tenant": tenant,
        "ownership_filter": "entire_tenant",
        "types": [REQUESTED],
    }
    worker = stack.identity_provider.worker_token(worker_id, tenant)

    async with httpx.AsyncClient(
        base_url=stack.broker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as broker:
        # The worker's own token makes all four calls.
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
            json={"id": "e4000000-0000-4000-8000-000000000001", **ready},
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        assert response.text == ""

        response = await broker.post(
            "/event-broker/v1/producers",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
            json=producer,
        )
        assert response.status_code == 201, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        producer_id = response.json()["id"]
        assert producer_id == str(uuid.UUID(producer_id))
        assert response.json() == {"id": producer_id, **producer}

        response = await broker.post(
            "/event-broker/v1/consumer-groups",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
            json={"client_agent": "process-tests"},
        )
        assert response.status_code == 201, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        group_id = response.json()["id"]
        assert group_id.startswith(GROUP_ID_PREFIX), group_id
        assert response.json() == {
            "id": group_id,
            "kind": "anonymous",
            "tenant": tenant,
            "owner_principal": worker_id,
            "description": None,
            "created_at": response.json()["created_at"],
        }

        join = {
            "consumer_group": group_id,
            "client_agent": "process-tests",
            "interests": [interest],
        }
        response = await broker.post(
            "/event-broker/v1/subscriptions",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
            json=join,
        )
        assert response.status_code == 201, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        assert response.json() == {
            "id": response.json()["id"],
            "consumer_group": group_id,
            "client_agent": "process-tests",
            "interests": [
                {**interest, "barrier_mode": "respect", "filter": None, "unmatched_types": []}
            ],
            "assigned": [{"topic": TOPIC, "partition": partition} for partition in range(8)],
            "topology_version": 1,
            "created_at": response.json()["created_at"],
        }

        # Authentication refuses these, before the broker or the policy is asked.
        for event_id, changed in [
            ("e4000000-0000-4000-8000-000000000002", {"tenant_id": NIL}),
            ("e4000000-0000-4000-8000-000000000003", {"sub": NIL}),
        ]:
            token = stack.identity_provider.worker_token(worker_id, tenant, **changed)

            response = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
                json={"id": event_id, **ready},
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
                "instance": "/event-broker/v1/events",
                "trace_id": TRACE_ID,
                "context": {"reason": "AUTHN_FAILED"},
            }, changed

            response = await broker.post(
                "/event-broker/v1/producers",
                headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
                json=producer,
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
                "instance": "/event-broker/v1/producers",
                "trace_id": TRACE_ID,
                "context": {"reason": "AUTHN_FAILED"},
            }, changed

            response = await broker.post(
                "/event-broker/v1/subscriptions",
                headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
                json=join,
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
                "instance": "/event-broker/v1/subscriptions",
                "trace_id": TRACE_ID,
                "context": {"reason": "AUTHN_FAILED"},
            }, changed


async def test_the_api_refuses_a_missing_token_and_one_with_a_wrong_claim_or_an_unknown_key(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    report = {"travel_cents": 12000, "meals_cents": 3500}

    async with httpx.AsyncClient(
        base_url=stack.api_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as api:
        # The user's own token is accepted: each token below differs from it in one thing.
        token = stack.identity_provider.employee_token(user_id, tenant)
        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {token}", "traceparent": TRACE_PARENT},
            json=report,
        )
        assert response.status_code == 202, response.text
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()
        assert response.json() == {"report_id": response.json()["report_id"]}

        response = await api.post(
            "/reports/v1/reports", headers={"traceparent": TRACE_PARENT}, json=report
        )
        assert response.status_code == 401, response.text
        assert response.headers.get_list("www-authenticate") == ['Bearer realm="api"']
        assert "cache-control" not in response.headers
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {"reason": "MISSING_BEARER"},
        }

        for changed in [
            # Past the 60 s the processes allow for clock differences.
            {"exp": int(time.time()) - 600},
            {"iss": "https://localhost/realms/other"},
            {"aud": "other-service"},
            {"tenant_id": None},
            {"sub": "not-a-uuid"},
            {"key_id": "unknown-key"},
        ]:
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


async def test_the_sign_in_settings_are_served_without_a_token(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    token = stack.identity_provider.employee_token(user_id, tenant)
    expired = stack.identity_provider.employee_token(user_id, tenant, exp=int(time.time()) - 600)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        # No token, a good one and an expired one.
        for authorization in [
            {},
            {"authorization": f"Bearer {token}"},
            {"authorization": f"Bearer {expired}"},
        ]:
            response = await api.get(
                "/reports/v1/sign-in", headers={**authorization, "traceparent": TRACE_PARENT}
            )
            assert response.status_code == 200, response.text
            assert not {"www-authenticate", "cache-control"} & response.headers.keys()
            assert response.json() == {
                "url": "https://localhost:8443",
                "realm": "expense-reports",
                "client_id": "reports-web",
            }
