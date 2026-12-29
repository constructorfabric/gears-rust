"""Who may ask the example's policy for a decision.

It decides only for a caller with the platform credential: a user's bearer, both credentials at once
and a wrong platform secret are each answered 401. The policy registers in the Directory as
`authz-resolver`, and publishes its plugin instance to the types registry.
"""

from __future__ import annotations

import uuid
from datetime import datetime

import httpx

from .directory import gears_once_healthy
from .identity_provider import EMPLOYEE
from .registry import list_entities
from .stack import (
    INTERNAL_TOKEN,
    NO_KEEP_ALIVE,
    PLATFORM_SECRET,
    WRONG_PLATFORM_SECRET,
)

POLICY_PLUGIN = (
    "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~"
    "fabrikam.finance.expense_pdp.plugin.v1"
)
# Every instance of the authz-resolver plugin type.
AUTHZ_PLUGINS = "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~*"
REQUEST_RESOURCE = "gts.cf.core.events.request.v1~"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_the_policy_answers_evaluate_only_with_the_platform_credential(stack):
    tenant = str(uuid.uuid4())
    other_tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    # What the broker asks before it lets a user publish in `tenant`.
    question = {
        "action": {"name": "produce"},
        "resource": {
            "type": REQUEST_RESOURCE,
            "properties": {"owner_tenant_id": tenant},
        },
        "context": {
            "tenant_context": {
                "mode": "root_only",
                "root_id": tenant,
                "barrier_mode": "respect",
            },
            "token_scopes": [],
            "require_constraints": False,
            "capabilities": [],
            "supported_properties": ["owner_tenant_id"],
        },
    }
    users_question = {
        "subject": {
            "id": user_id,
            "type": EMPLOYEE,
            "properties": {"tenant_id": tenant},
        },
        **question,
    }

    async with httpx.AsyncClient(
        base_url=stack.policy_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as policy:
        response = await policy.post(
            "/authz-resolver/v1/evaluate",
            headers={INTERNAL_TOKEN: PLATFORM_SECRET, "traceparent": TRACE_PARENT},
            json=users_question,
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "decision": True,
            "context": {
                "constraints": [
                    {"predicates": [{"op": "eq", "property": "owner_tenant_id", "value": tenant}]}
                ]
            },
        }
        selected = "Selected authz_resolver plugin instance"
        assert [line["fields"] for line in await stack.log_lines("policy", selected, count=1)] == [
            {"message": selected, "plugin_gts_id": POLICY_PLUGIN}
        ]

        response = await policy.post(
            "/authz-resolver/v1/evaluate",
            headers={INTERNAL_TOKEN: PLATFORM_SECRET, "traceparent": TRACE_PARENT},
            json={
                "subject": {
                    "id": outsider_id,
                    "type": EMPLOYEE,
                    "properties": {"tenant_id": other_tenant},
                },
                **question,
            },
        )
        assert response.status_code == 200, response.text
        assert response.json() == {"decision": False, "context": {"constraints": []}}

        for headers, reason in [
            ({"authorization": f"Bearer {user}"}, "MISSING_INTERNAL_TOKEN"),
            (
                {"authorization": f"Bearer {user}", INTERNAL_TOKEN: PLATFORM_SECRET},
                "MIXED_CREDENTIALS",
            ),
            ({INTERNAL_TOKEN: WRONG_PLATFORM_SECRET}, "INTERNAL_AUTH_FAILED"),
        ]:
            response = await policy.post(
                "/authz-resolver/v1/evaluate",
                headers={"traceparent": TRACE_PARENT, **headers},
                json=users_question,
            )
            assert response.status_code == 401, (reason, response.text)
            assert response.headers.get_list("www-authenticate") == [], reason
            assert "cache-control" not in response.headers, reason
            assert response.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
                "title": "Unauthenticated",
                "status": 401,
                "detail": "Authentication required",
                "instance": "/authz-resolver/v1/evaluate",
                "trace_id": TRACE_ID,
                "context": {"reason": reason},
            }


async def test_the_policy_registers_in_the_directory_as_authz_resolver(stack):
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    registered = "registered with DirectoryService"
    [line] = await stack.log_lines("policy", registered, count=1)
    instance = line["fields"]["instance"]
    assert line["fields"] == {"message": registered, "gear": "authz-resolver", "instance": instance}

    gears = await gears_once_healthy(
        stack.flight_control_url, user, "authz-resolver", instances=1
    )
    [authz_resolver] = [gear for gear in gears if gear["name"] == "authz-resolver"]
    assert authz_resolver == {
        "name": "authz-resolver",
        "version": "0.1.0",
        "capabilities": [],
        "dependencies": [],
        "deployment_mode": "out_of_process",
        "instances": [
            {
                "instance_id": instance,
                "version": "0.1.0",
                "state": "healthy",
                "grpc_services": {},
            }
        ],
    }


async def test_the_policy_publishes_its_plugin_instance_to_the_registry(stack):
    [instance] = await list_entities(stack.flight_control_url, AUTHZ_PLUGINS, "instance")
    created_at = instance["origin"]["created_at"]
    assert instance == {
        "gts_id": POLICY_PLUGIN,
        "gts_uuid": "b65ff844-bc53-5f95-a8c2-0b20af433c30",
        "kind": "instance",
        "origin": {
            "type": "managed",
            "resource_version": 1,
            "created_at": created_at,
            "updated_at": created_at,
        },
        "lifecycle_status": "active",
        "ownership": "global",
        "content": {
            "id": POLICY_PLUGIN,
            "vendor": "expense-reports",
            "priority": 100,
            "properties": {},
        },
    }
    # The policy published it itself: after its start and before it registered.
    [started] = await stack.log_lines("policy", "OoP gear bootstrap starting", count=1)
    [registered] = await stack.log_lines("policy", "registered with DirectoryService", count=1)
    assert (
        datetime.fromisoformat(started["timestamp"])
        < datetime.fromisoformat(created_at)
        < datetime.fromisoformat(registered["timestamp"])
    )
