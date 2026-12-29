"""The showcase flow over the running stack: one report from submit to both
readers, a publish another tenant may not make, and the identity rows of the
example's realm.

Needs the suite's Compose stack (the `ebxr` fixture), so it runs only when the
suite is opted in via `make e2e-event-broker-expense-reports`. Personas,
amounts and event shapes come from the auto demo's step file; the expected
bodies come from the example's contract and the committed realm files.
"""
from __future__ import annotations

import base64
import json
import re
import uuid
from datetime import datetime, timezone
from pathlib import Path

from .conftest import (
    API_URL,
    BROKER_URL,
    KEYCLOAK_URL,
    Stack,
    client_token,
    feed_records,
    user_token,
)

# testing/e2e/suites/event_broker_expense_reports/test_showcase.py -> repo root
ROOT = Path(__file__).resolve().parents[4]
_STEPS_PATH = ROOT / "examples" / "event-broker-expense-reports" / "deploy" / "compose" / "demo" / "steps.json"
STEPS = json.loads(_STEPS_PATH.read_text())
NAMES = STEPS["names"]

# The one report of the flow test: what the auto demo's steps.json step 3
# posts and as whom, and who reads the tenant's count around it (step 2).
_STEP_2 = next(step for step in STEPS["steps"] if step["id"] == "2")
_STEP_3 = next(step for step in STEPS["steps"] if step["id"] == "3")
_SUBMIT = next(action["post_report"] for action in _STEP_3["action"] if "post_report" in action)
_SUBMIT_USER = _SUBMIT["as"]
_COUNT_USER = next(
    action["read_activity"]["as"] for action in _STEP_2["action"] if "read_activity" in action
)

# Cara's refused publish: the event shape the auto demo's step 7 sends.
_PUBLISH = next(
    action["publish_event"]
    for step in STEPS["steps"]
    if step["id"] == "7"
    for action in step["action"]
    if "publish_event" in action
)


def _stable_body(response) -> dict:
    """The response's JSON body without its server-made `trace_id`, which this
    REST path may leave out."""
    body = response.json()
    if "trace_id" in body:
        assert isinstance(body.pop("trace_id"), str)
    return body


def _unauthenticated_problem(instance: str) -> dict:
    """The canonical problem body a refused token gets at either door."""
    return {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
        "title": "Unauthenticated",
        "status": 401,
        "detail": "Authentication required",
        "instance": instance,
        "context": {"reason": "AUTHN_FAILED"},
    }


def _claims(token: str) -> dict:
    """The decoded payload of a JWT access token."""
    payload = token.split(".")[1]
    return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))


def test_alices_report_reaches_her_feed_her_own_read_and_the_tenant_count(ebxr):
    """One report: the submit answers its id, her feed delivers it, she reads
    it whole, and the tenant's completion count grows by exactly one."""
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    alice = {"Authorization": f"Bearer {user_token(stack, _SUBMIT_USER)}"}
    bob = {"Authorization": f"Bearer {user_token(stack, _COUNT_USER)}"}
    with httpx.Client(verify=str(stack.ca_file), timeout=30) as client:
        counted = client.get(f"{API_URL}/reports/v1/tenant-activity", headers=bob)
        assert counted.status_code == 200
        count_before = counted.json()
        page = client.get(f"{API_URL}/reports/v1/reports", params={"limit": 20}, headers=alice)
        assert page.status_code == 200
        listed = page.json()
        assert set(listed) == {"as_of", "items", "next_before"}
        response = client.post(
            f"{API_URL}/reports/v1/reports",
            json={"travel_cents": _SUBMIT["travel_cents"], "meals_cents": _SUBMIT["meals_cents"]},
            headers=alice,
        )
        assert response.status_code == 202
        assert set(response.json()) == {"report_id"}
        report_id = uuid.UUID(response.json()["report_id"])
        assert report_id.version == 7

        frame = None
        with httpx.stream(
            "GET",
            f"{API_URL}/reports/v1/feed",
            params={"since": listed["as_of"]},
            headers={**alice, "Accept": "text/event-stream"},
            timeout=httpx.Timeout(30.0),
        ) as stream:
            for record in feed_records(stream.iter_lines()):
                if (
                    record["event"] == "report_ready"
                    and record["data"]["report_id"] == str(report_id)
                ):
                    frame = record
                    break
        assert frame is not None
        assert re.fullmatch(r"\d+\.\d+\.(\d+|-)", frame["id"])

        report = client.get(f"{API_URL}/reports/v1/reports/{report_id}", headers=alice)
        assert report.status_code == 200
        fetched = report.json()
        completed_at = fetched["completed_at"]
        assert fetched == {
            "report_id": str(report_id),
            "travel_cents": _SUBMIT["travel_cents"],
            "meals_cents": _SUBMIT["meals_cents"],
            "total_cents": _SUBMIT["travel_cents"] + _SUBMIT["meals_cents"],
            "completed_at": completed_at,
        }
        assert datetime.fromisoformat(completed_at).utcoffset() == timezone.utc.utcoffset(None)
        counted = client.get(f"{API_URL}/reports/v1/tenant-activity", headers=bob)
        assert counted.status_code == 200
        assert counted.json() == {"completed_reports": count_before["completed_reports"] + 1}


def test_a_user_of_another_tenant_cannot_publish_into_tenant_a(ebxr):
    """Cara's publish names tenant A as the subject's tenant; the broker
    refuses it with the permission problem and stores nothing. That it stores
    nothing is proven by the auto demo's step 7, `report not found for the
    caller`."""
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    token = user_token(stack, _PUBLISH["as"])
    event = {
        "id": str(uuid.uuid4()),
        "type": _PUBLISH["type"],
        "subject_tenant": NAMES[_PUBLISH["subject_tenant"].removeprefix("$")],
        "source": "e2e",
        "subject": str(uuid.uuid4()),
        "subject_type": _PUBLISH["subject_type"],
        "subject_owner": NAMES[_PUBLISH["as"].upper()],
        "occurred_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "data": _PUBLISH["data"],
    }
    response = httpx.post(
        f"{BROKER_URL}/event-broker/v1/events",
        json=event,
        headers={"Authorization": f"Bearer {token}"},
        verify=str(stack.ca_file),
        timeout=30,
    )
    assert response.status_code == 403
    assert _stable_body(response) == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
        "title": "Permission Denied",
        "status": 403,
        "detail": "You do not have permission to perform this operation",
        "instance": "/event-broker/v1/events",
        "context": {
            "reason": "access denied by policy",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    }


def test_the_sign_in_route_tells_the_page_where_to_sign_in(ebxr):
    """`GET /reports/v1/sign-in` without a token answers the realm settings,
    none of them a secret."""
    import httpx  # imported here so a session that never opts in needs no httpx

    response = httpx.get(f"{API_URL}/reports/v1/sign-in", timeout=10)
    assert response.status_code == 200
    assert response.json() == {
        "url": "https://localhost:8443",
        "realm": "expense-reports",
        "client_id": "reports-web",
    }


def test_a_token_of_a_foreign_realm_is_refused_at_the_api_and_at_the_broker(ebxr):
    """Alice's token from the second realm names another issuer; both doors
    refuse it with the unauthenticated problem and the same `invalid_token`
    challenge the gateway sends."""
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    token = user_token(stack, "alice", realm="foreign")
    for url, instance in (
        (f"{API_URL}/reports/v1/reports", "/reports/v1/reports"),
        (f"{BROKER_URL}/event-broker/v1/topics", "/event-broker/v1/topics"),
    ):
        response = httpx.get(
            url,
            headers={"Authorization": f"Bearer {token}"},
            verify=str(stack.ca_file),
            timeout=30,
        )
        assert response.status_code == 401
        assert response.headers.get_list("www-authenticate") == [
            'Bearer error="invalid_token"'
        ]
        assert _stable_body(response) == _unauthenticated_problem(instance)


def test_an_admin_cli_token_is_refused_at_the_api(ebxr):
    """A token of Keycloak's built-in admin client names another audience; the
    api refuses it with the unauthenticated problem."""
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    token = user_token(stack, "alice", client_id="admin-cli")
    response = httpx.get(
        f"{API_URL}/reports/v1/reports",
        headers={"Authorization": f"Bearer {token}"},
        verify=str(stack.ca_file),
        timeout=30,
    )
    assert response.status_code == 401
    assert _stable_body(response) == _unauthenticated_problem("/reports/v1/reports")


def test_alices_tenant_id_cannot_be_changed_through_the_account_api(ebxr):
    """Alice's own update of her `tenant_id` attribute is refused, and her next
    token still names tenant A.

    The committed realm gives imported users no roles, so the account API
    refuses every call before the user profile is reached.
    """
    import httpx  # imported here so a session that never opts in needs no httpx

    stack: Stack = ebxr
    token = user_token(stack, "alice")
    response = httpx.post(
        f"{KEYCLOAK_URL}/realms/expense-reports/account/",
        json={"attributes": {"tenant_id": [NAMES["TENANT_B"]]}, "username": "alice"},
        headers={"Authorization": f"Bearer {token}"},
        verify=str(stack.ca_file),
        timeout=30,
    )
    assert response.status_code == 401
    assert response.json() == {"error": "HTTP 401 Unauthorized"}
    claims = _claims(user_token(stack, "alice"))
    assert claims["tenant_id"] == NAMES["TENANT_A"]


def test_a_worker_clients_token_carries_its_service_identity(ebxr):
    """The reports-worker-a client-credentials token names the worker subject
    type and tenant A, and nothing else but the realm's fixed claims."""
    stack: Stack = ebxr
    claims = _claims(client_token(stack, "reports-worker-a"))
    lifetime = {name: claims.pop(name) for name in ("exp", "iat", "jti")}
    assert lifetime["exp"] - lifetime["iat"] == 300  # the realm's access-token lifespan
    assert isinstance(lifetime["jti"], str) and lifetime["jti"]
    # Keycloak's own order of the two scopes is not a contract; their set is.
    assert sorted(claims.pop("scope").split()) == ["email", "profile"]
    assert claims == {
        "acr": "1",
        "aud": "expense-reports",
        "azp": "reports-worker-a",
        "email_verified": False,
        "iss": f"{KEYCLOAK_URL}/realms/expense-reports",
        "preferred_username": "service-account-reports-worker-a",
        # The service account user's id, fixed in the realm file.
        "sub": "22000000-0000-4000-8000-000000000001",
        "sub_type": "gts.fabrikam.finance.reports.worker.v1~",
        "tenant_id": NAMES["TENANT_A"],
        "typ": "Bearer",
    }
