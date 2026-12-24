"""What each role of the reports service runs.

The worker answers the report routes with the listener's 404 for a path no route serves, and the api
logs none of the lines of a worker's start. Both roles register in the Directory as `reports`.
The api authenticates through the OIDC plugin it finds in the types registry.
"""

from __future__ import annotations

import uuid
from datetime import datetime

import httpx

from .directory import gears_once_healthy
from .registry import AUTHN_PLUGINS, OIDC_PLUGIN, list_entities
from .stack import NO_KEEP_ALIVE

# The lines only the worker role's start-up logs.
WORKER_JOINED = "worker joined its group"
WORKER_READY = "worker ready: every tenant consumer joined"
SIGN_IN_REFUSED = "worker service token refused by the identity provider"
START_FAILED = "worker start failed; trying again"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_the_api_starts_no_consumer_and_the_worker_serves_no_report_route(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)

    async with httpx.AsyncClient(
        base_url=stack.worker_url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as worker:
        response = await worker.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 12000, "meals_cents": 3500},
        )
        assert response.status_code == 404, response.text
        assert response.json() == {
            "type": "about:blank",
            "title": "Not Found",
            "status": 404,
            "detail": "Not Found",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {},
        }
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()

        response = await worker.get(
            "/reports/v1/sign-in",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 404, response.text
        assert response.json() == {
            "type": "about:blank",
            "title": "Not Found",
            "status": 404,
            "detail": "Not Found",
            "instance": "/reports/v1/sign-in",
            "trace_id": TRACE_ID,
            "context": {},
        }
        assert not {"www-authenticate", "cache-control"} & response.headers.keys()

    # The worker logged its start-up lines, so their absence from the api's log is the role's.
    for message in [WORKER_JOINED, WORKER_READY]:
        await stack.log_lines("reports-worker", message, count=1)
    for message in [WORKER_JOINED, WORKER_READY, SIGN_IN_REFUSED, START_FAILED]:
        assert message not in stack.api_log()


async def test_both_roles_register_in_the_directory_as_reports(stack):
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    registered = "registered with DirectoryService"
    instances = []
    for process in ["reports-api", "reports-worker"]:
        [line] = await stack.log_lines(process, registered, count=1)
        instance = line["fields"]["instance"]
        assert line["fields"] == {"message": registered, "gear": "reports", "instance": instance}
        instances.append(instance)

    gears = await gears_once_healthy(stack.flight_control_url, user, "reports", instances=2)
    assert [gear["name"] for gear in gears] == [
        "api-gateway",
        "authn-resolver",
        "authz-resolver",
        "event-broker",
        "grpc-hub",
        "oidc-authn-plugin",
        "reports",
        "service-discovery",
        "types-registry",
    ]
    [reports] = [gear for gear in gears if gear["name"] == "reports"]
    # The Directory gives the instances in no stated order.
    reports["instances"].sort(key=lambda listed: listed["instance_id"])
    assert reports == {
        "name": "reports",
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
            for instance in sorted(instances)
        ],
    }

    static = "proxy-wiring: STATIC endpoint override in use (ADR-0004) - bypasses service discovery"
    registry = f'Some("{stack.flight_control_url}")'
    policy = f'Some("{stack.policy_url}")'
    for process in ["reports-api", "reports-worker"]:
        lines = await stack.log_lines(process, static, count=5)
        overrides = [line["fields"] for line in lines]
        assert sorted(overrides, key=lambda fields: (fields["owner"], fields["dep"])) == [
            {
                "message": static,
                "owner": owner,
                "dep": dep,
                "endpoint": endpoint,
                "grpc_endpoint": "None",
            }
            for owner, dep, endpoint in [
                # Once as a consumer, and once as the publisher of its plugin schema.
                ("authn-resolver", "types-registry", registry),
                ("authn-resolver", "types-registry", registry),
                ("oidc-authn-plugin", "types-registry", registry),
                ("reports", "authz-resolver", policy),
                ("reports", "types-registry", registry),
            ]
        ]


async def test_the_api_binds_and_selects_the_oidc_plugin_of_the_registry(stack):
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))

    [bound] = await stack.log_lines(
        "reports-api", "oidc AuthN plugin admitted and bound", count=1
    )
    [registered] = await stack.log_lines(
        "reports-api", "registered with DirectoryService", count=1
    )
    assert datetime.fromisoformat(bound["timestamp"]) < datetime.fromisoformat(
        registered["timestamp"]
    )

    [instance] = await list_entities(stack.flight_control_url, AUTHN_PLUGINS, "instance")
    created_at = instance["origin"]["created_at"]
    assert instance == {
        "gts_id": OIDC_PLUGIN,
        "gts_uuid": "ce7b9b60-e7fc-5aa6-9ebf-19911dc03bbb",
        "kind": "instance",
        # The first revision: no later publication of the same document changed it.
        "origin": {
            "type": "managed",
            "resource_version": 1,
            "created_at": created_at,
            "updated_at": created_at,
        },
        "lifecycle_status": "active",
        "ownership": "global",
        "content": {
            "id": OIDC_PLUGIN,
            "vendor": "expense-reports",
            "priority": 100,
            "properties": {},
        },
    }
    # Flight-control published it at its own start, before it bound the plugin.
    [starting] = await stack.log_lines("flight-control", "cf-gears Server starting", count=1)
    [bound_there] = await stack.log_lines(
        "flight-control", "oidc AuthN plugin admitted and bound", count=1
    )
    assert (
        datetime.fromisoformat(starting["timestamp"])
        < datetime.fromisoformat(created_at)
        < datetime.fromisoformat(bound_there["timestamp"])
    )

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        response = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {user}"},
            json={"travel_cents": 12000, "meals_cents": 3500},
        )
        assert response.status_code == 202, response.text
        report_id = response.json()["report_id"]
        assert response.json() == {"report_id": report_id}
    selected = "Selected authn_resolver plugin instance"
    lines = await stack.log_lines("reports-api", selected, count=1)
    assert [line["fields"] for line in lines] == [
        {"message": selected, "plugin_gts_id": OIDC_PLUGIN}
    ]
