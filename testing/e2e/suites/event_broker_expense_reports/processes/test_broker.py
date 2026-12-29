"""The broker's own answers to users and workers.

A user's publish is read back by a consumer whose every step is answered whole. The broker lists the
event types and the topic of the contract it loaded at its start. It registers in the Directory
as `event-broker`, and authenticates through the OIDC plugin it finds in the types
registry.
"""

from __future__ import annotations

import uuid
from datetime import datetime, timedelta

import httpx

from .broker_events import PARTITIONS, TOPIC, EventStream
from .directory import gears_once_healthy
from .feed import read_frames
from .registry import AUTHN_PLUGINS, OIDC_PLUGIN, list_entities

COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
GROUP_ID_PREFIX = "gts.cf.core.events.consumer_group.v1~"


async def test_a_users_publish_is_admitted_and_read_back_by_a_consumer(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    worker_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(worker_id, tenant)
    event_id = "e1000000-0000-4000-8000-000000000001"
    report_id = "f1000000-0000-4000-8000-000000000001"

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        response = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": event_id,
                "type": REQUESTED,
                "subject_tenant": tenant,
                "source": "process-tests",
                "subject": report_id,
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": user_id,
                "occurred_at": "2026-11-20T10:00:00Z",
                "data": {"travel_cents": 12000, "meals_cents": 3500},
            },
        )
        assert response.status_code == 202, response.text
        assert response.text == ""

        response = await broker.post(
            "/event-broker/v1/consumer-groups",
            headers={"authorization": f"Bearer {worker}"},
            json={"client_agent": "process-tests"},
        )
        assert response.status_code == 201, response.text
        group = response.json()
        group_id = group["id"]
        assert group_id.startswith(GROUP_ID_PREFIX), group_id
        assert group == {
            "id": group_id,
            "kind": "anonymous",
            "tenant": tenant,
            "owner_principal": worker_id,
            "description": None,
            "created_at": group["created_at"],
        }

        response = await broker.post(
            "/event-broker/v1/subscriptions",
            headers={"authorization": f"Bearer {worker}"},
            json={
                "consumer_group": group_id,
                "client_agent": "process-tests",
                "interests": [
                    {
                        "topic": TOPIC,
                        "subject_tenant": tenant,
                        "ownership_filter": "entire_tenant",
                        "types": [REQUESTED],
                    }
                ],
            },
        )
        assert response.status_code == 201, response.text
        subscription = response.json()
        subscription_id = subscription["id"]
        assert subscription == {
            "id": subscription_id,
            "consumer_group": group_id,
            "client_agent": "process-tests",
            "interests": [
                {
                    "topic": TOPIC,
                    "subject_tenant": tenant,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": None,
                    "unmatched_types": [],
                }
            ],
            "assigned": [{"topic": TOPIC, "partition": number} for number in range(PARTITIONS)],
            "topology_version": 1,
            "created_at": subscription["created_at"],
        }

        earliest = [{"partition": number, "value": "earliest"} for number in range(PARTITIONS)]
        response = await broker.post(
            f"/event-broker/v1/subscriptions/{subscription_id}:seek",
            headers={"authorization": f"Bearer {worker}"},
            json={"topology_version": 1, "positions": {TOPIC: earliest}},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "positions": {
                TOPIC: [{"partition": number, "value": 0} for number in range(PARTITIONS)]
            }
        }

        async with broker.stream(
            "GET",
            "/event-broker/v1/events:sse",
            params={"subscription": subscription_id},
            headers={"authorization": f"Bearer {worker}"},
        ) as response:
            assert response.status_code == 200, (await response.aread()).decode()
            events = EventStream(read_frames(response))
            assert await events.next_frame() == (
                "topology",
                {
                    "kind": "topology",
                    "topology_version": 1,
                    "assigned": [
                        {"topic": TOPIC, "partition": number, "offset": 0, "last_examined": 0}
                        for number in range(PARTITIONS)
                    ],
                },
            )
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
                    "source": "process-tests",
                    "subject": report_id,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": None,
                    "data": {"travel_cents": 12000, "meals_cents": 3500},
                    # The type's partition key is `/id`: the event id hashes to partition 3 of 8.
                    "partition": 3,
                    # Other tests publish to this partition too.
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )
        assert payload["sequence"] > 0


async def test_the_broker_lists_the_contract_it_loaded_at_its_start(stack):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        response = await broker.get(
            "/event-broker/v1/event-types", headers={"authorization": f"Bearer {user}"}
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "items": [
                {
                    "id": COMPLETED,
                    "topic": TOPIC,
                    "description": "An expense report was completed in the tenant.",
                    "allowed_subject_types": [ACTIVITY_SUBJECT_TYPE],
                    "partition_key": "/subject_tenant",
                    "data_schema": {
                        "allOf": [
                            {"type": ["object", "null"]},
                            {
                                "type": ["object", "null"],
                                "additionalProperties": False,
                                "properties": {},
                                "required": [],
                            },
                        ]
                    },
                },
                {
                    "id": READY,
                    "topic": TOPIC,
                    "description": "A user's expense report is ready to read.",
                    "allowed_subject_types": [REPORT_SUBJECT_TYPE],
                    "partition_key": "/subject_tenant",
                    "data_schema": {
                        "allOf": [
                            {"type": ["object", "null"]},
                            {
                                "type": "object",
                                "additionalProperties": False,
                                "properties": {
                                    "report_id": {"type": "string", "format": "uuid"}
                                },
                                "required": ["report_id"],
                            },
                        ]
                    },
                },
                {
                    "id": REQUESTED,
                    "topic": TOPIC,
                    "description": (
                        "A user submitted travel and meal amounts for an expense report."
                    ),
                    "allowed_subject_types": [REPORT_SUBJECT_TYPE],
                    "partition_key": "/id",
                    "data_schema": {
                        "allOf": [
                            {"type": ["object", "null"]},
                            {
                                "type": "object",
                                "additionalProperties": False,
                                "properties": {
                                    "travel_cents": {
                                        "type": "integer",
                                        "format": "uint32",
                                        "minimum": 1,
                                        "maximum": 1_000_000,
                                    },
                                    "meals_cents": {
                                        "type": "integer",
                                        "format": "uint32",
                                        "minimum": 1,
                                        "maximum": 1_000_000,
                                    },
                                },
                                "required": ["travel_cents", "meals_cents"],
                            },
                        ]
                    },
                },
            ],
            "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
        }

        response = await broker.get(
            "/event-broker/v1/topics", headers={"authorization": f"Bearer {user}"}
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "items": [
                {
                    "id": TOPIC,
                    "description": "Expense report processing, every tenant",
                    "retention": None,
                }
            ],
            "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
        }

    # The broker reads the registry again 60 s after its first load at the earliest. A topic
    # provisioned before that was in the first load, so the contract was too.
    [started] = await stack.log_lines("event-broker", "OoP gear bootstrap starting", count=1)
    [provisioned] = await stack.log_lines("event-broker", "topic provisioned", count=1)
    assert provisioned["fields"] == {
        "message": "topic provisioned",
        "topic": TOPIC,
        "log_id": provisioned["fields"]["log_id"],
        "partitions": 8,
    }
    started_at = datetime.fromisoformat(started["timestamp"])
    provisioned_at = datetime.fromisoformat(provisioned["timestamp"])
    assert provisioned_at - started_at < timedelta(seconds=60)


async def test_the_broker_registers_in_the_directory_as_event_broker(stack):
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    registered = "registered with DirectoryService"
    [line] = await stack.log_lines("event-broker", registered, count=1)
    instance = line["fields"]["instance"]
    assert line["fields"] == {"message": registered, "gear": "event-broker", "instance": instance}

    gears = await gears_once_healthy(
        stack.flight_control_url, user, "event-broker", instances=1
    )
    [event_broker] = [gear for gear in gears if gear["name"] == "event-broker"]
    version = stack.broker_version()
    assert event_broker == {
        "name": "event-broker",
        "version": version,
        "capabilities": [],
        "dependencies": [],
        "deployment_mode": "out_of_process",
        "instances": [
            {
                "instance_id": instance,
                "version": version,
                "state": "healthy",
                "grpc_services": {},
            }
        ],
    }

    static = "proxy-wiring: STATIC endpoint override in use (ADR-0004) - bypasses service discovery"
    registry = f'Some("{stack.flight_control_url}")'
    policy = f'Some("{stack.policy_url}")'
    lines = await stack.log_lines("event-broker", static, count=7)
    overrides = [line["fields"] for line in lines]
    assert sorted(overrides, key=lambda fields: (fields["owner"], fields["dep"])) == [
        {
            "message": static,
            "owner": owner,
            "dep": dep,
            "endpoint": endpoint,
            "grpc_endpoint": grpc_endpoint,
        }
        for owner, dep, endpoint, grpc_endpoint in [
            # authn-resolver and event-broker name it as a consumer and as a publisher.
            ("authn-resolver", "types-registry", registry, "None"),
            ("authn-resolver", "types-registry", registry, "None"),
            # The committed endpoint of a remote cluster; this broker's cluster is in memory.
            ("cluster-sdk", "cluster", "None", 'Some("http://cluster:9090")'),
            ("event-broker", "authz-resolver", policy, "None"),
            ("event-broker", "types-registry", registry, "None"),
            ("event-broker", "types-registry", registry, "None"),
            ("oidc-authn-plugin", "types-registry", registry, "None"),
        ]
    ]

    validated = "cluster resolve: validated inline"
    lines = await stack.log_lines("event-broker", validated, count=3)
    assert [line["fields"] for line in lines] == [
        {"message": validated, "profile": "event-broker", "primitive": primitive}
        for primitive in ["cache", "leader_election", "lock"]
    ]


async def test_the_broker_binds_and_selects_the_oidc_plugin_of_the_registry(stack):
    user = stack.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))

    [bound] = await stack.log_lines(
        "event-broker", "oidc AuthN plugin admitted and bound", count=1
    )
    [registered] = await stack.log_lines(
        "event-broker", "registered with DirectoryService", count=1
    )
    assert datetime.fromisoformat(bound["timestamp"]) < datetime.fromisoformat(
        registered["timestamp"]
    )

    # Each publisher of the broker found its documents already published.
    finished = await stack.log_lines("event-broker", "reconciliation finished", count=3)
    finished.sort(key=lambda line: line["span"]["publisher"])
    assert [(line["span"]["publisher"], line["fields"]) for line in finished] == [
        (
            publisher,
            {
                "message": "reconciliation finished",
                "log_kind": "reconcile_finished",
                "stop": "up_to_date",
                "elapsed_ms": line["fields"]["elapsed_ms"],
                "desired": documents,
                "admitted": documents,
                "rejected": 0,
                "pending": 0,
                "undecided": 0,
                "passes": 1,
            },
        )
        for line, (publisher, documents) in zip(
            finished,
            [("authn-resolver", 1), ("event-broker", 2), ("oidc-authn-plugin", 1)],
            strict=True,
        )
    ]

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

    async with httpx.AsyncClient(base_url=stack.broker_url, timeout=10, trust_env=False) as broker:
        response = await broker.get(
            "/event-broker/v1/topics", headers={"authorization": f"Bearer {user}"}
        )
        assert response.status_code == 200, response.text
    selected = "Selected authn_resolver plugin instance"
    lines = await stack.log_lines("event-broker", selected, count=1)
    assert [line["fields"] for line in lines] == [
        {"message": selected, "plugin_gts_id": OIDC_PLUGIN}
    ]
