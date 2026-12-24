"""The consumer group that a tenant's workers share: stored in their database, held by the broker.

A test puts a group into the database that the worker did not create: before its start, or with a
trigger that acts as another worker and stores its group just before this one does.
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from contextlib import contextmanager

import httpx

from .broker_events import read_from_earliest
from .postgres import Database
from .stack import START_BOUND_SECONDS
from .worker_database import stored_groups

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
GROUP_ID_PREFIX = "gts.cf.core.events.consumer_group.v1~"

GROUP_GONE = "stored consumer group is gone from the broker; creating a new one"
READY_COMMITTED = "report ready committed"
START_FAILED = "worker start failed; trying again"
WORKER_READY = "worker ready: every tenant consumer joined"


async def test_a_stored_group_the_broker_does_not_know_is_replaced_by_a_new_one(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker_id = pod_platform.worker_subject(tenant)
    worker = pod_platform.identity_provider.worker_token(worker_id, tenant)
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    lost_group = "9a580000-0000-4000-8000-000000000001"
    report_id = "f5800000-0000-4000-8000-000000000001"
    database = pod_platform.database("reports")
    database.execute(
        "INSERT INTO worker_consumer_group (tenant_id, group_id) "
        f"VALUES ('{tenant}', '{lost_group}')"
    )

    url = pod_platform.start_worker(
        "worker-lost-group", [tenant], {"REPLICA_ID": "worker-lost-group"}
    )
    pod_platform.wait_until_ready("worker-lost-group", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        published = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e5800000-0000-4000-8000-000000000001",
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
        committed = await pod_platform.log_lines("worker-lost-group", READY_COMMITTED, count=1)

        groups = stored_groups(database, tenant)
        assert list(groups) == [tenant]
        assert groups[tenant] != lost_group
        # Listed before the first read below: a reader's group is one of the tenant's too.
        listed = await broker.get(
            "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {worker}"}
        )
        assert listed.status_code == 200, listed.text
        assert listed.json() == {
            "items": [
                {
                    "id": f"{GROUP_ID_PREFIX}{groups[tenant]}",
                    "kind": "anonymous",
                    "tenant": tenant,
                    "owner_principal": worker_id,
                    "description": None,
                    "created_at": listed.json()["items"][0]["created_at"],
                }
            ],
            "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
        }

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            _, request = await events.next_event()
        assert [line["fields"] for line in committed] == [
            {
                "message": READY_COMMITTED,
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": request["payload"]["sequence"],
                "report_id": report_id,
                "replica": "worker-lost-group",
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

    gone = await pod_platform.log_lines("worker-lost-group", GROUP_GONE, count=1)
    assert [line["fields"] for line in gone] == [
        {"message": GROUP_GONE, "tenant": tenant, "group": lost_group}
    ]


async def test_a_pod_that_loses_the_store_race_deletes_its_group_and_takes_the_stored_one(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker_id = pod_platform.worker_subject(tenant)
    worker = pod_platform.identity_provider.worker_token(worker_id, tenant)
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    report_id = "f5800000-0000-4000-8000-000000000002"
    database = pod_platform.database("reports")

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        created = await broker.post(
            "/event-broker/v1/consumer-groups",
            headers={"authorization": f"Bearer {worker}"},
            json={"client_agent": "process-tests"},
        )
        assert created.status_code == 201, created.text
        assert created.json()["id"].startswith(GROUP_ID_PREFIX), created.text
        other_pods_group = created.json()["id"].removeprefix(GROUP_ID_PREFIX)
        assert created.json() == {
            "id": f"{GROUP_ID_PREFIX}{other_pods_group}",
            "kind": "anonymous",
            "tenant": tenant,
            "owner_principal": worker_id,
            "description": None,
            "created_at": created.json()["created_at"],
        }
        with _another_pod_stores_first(database, tenant, other_pods_group):
            url = pod_platform.start_worker(
                "worker-lost-race", [tenant], {"REPLICA_ID": "worker-lost-race"}
            )
            pod_platform.wait_until_ready("worker-lost-race", url)
        published = await broker.post(
            "/event-broker/v1/events",
            headers={"authorization": f"Bearer {user}"},
            json={
                "id": "e5800000-0000-4000-8000-000000000002",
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
        committed = await pod_platform.log_lines("worker-lost-race", READY_COMMITTED, count=1)

        assert stored_groups(database, tenant) == {tenant: other_pods_group}
        # Listed before the first read below: a reader's group is one of the tenant's too.
        listed = await broker.get(
            "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {worker}"}
        )
        assert listed.status_code == 200, listed.text
        assert listed.json() == {
            "items": [
                {
                    "id": f"{GROUP_ID_PREFIX}{other_pods_group}",
                    "kind": "anonymous",
                    "tenant": tenant,
                    "owner_principal": worker_id,
                    "description": None,
                    "created_at": listed.json()["items"][0]["created_at"],
                }
            ],
            "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
        }

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            _, request = await events.next_event()
        assert [line["fields"] for line in committed] == [
            {
                "message": READY_COMMITTED,
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": request["payload"]["sequence"],
                "report_id": report_id,
                "replica": "worker-lost-race",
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

    assert GROUP_GONE not in pod_platform.log_messages("worker-lost-race")


async def test_a_worker_that_cannot_store_its_group_keeps_trying_and_is_ready_once_it_can(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker_id = pod_platform.worker_subject(tenant)
    worker = pod_platform.identity_provider.worker_token(worker_id, tenant)
    unknown_group = "9a580000-0000-4000-8000-000000000003"
    database = pod_platform.database("reports")
    with _another_pod_stores_first(database, tenant, unknown_group):
        url = pod_platform.start_worker(
            "worker-no-store", [tenant], {"REPLICA_ID": "worker-no-store"}
        )
        # Counted from the start of the process.
        failed = await pod_platform.log_lines(
            "worker-no-store", START_FAILED, count=2, seconds=START_BOUND_SECONDS
        )
        gone = await pod_platform.log_lines("worker-no-store", GROUP_GONE, count=5)
        async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as service:
            unready = await service.get("/readyz")

    assert unready.status_code == 503, unready.text
    assert unready.json() == {"state": "starting", "ready": False}
    # A third attempt may have begun before the trigger was dropped.
    assert [line["fields"] for line in failed[:2]] == [
        {
            "message": START_FAILED,
            "replica": "worker-no-store",
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": (
                f"the consumer group of tenant {tenant} was not found or created: "
                "no consumer group was stored for the tenant in 3 rounds"
            ),
        }
        for attempt, retry_in_ms in [(1, 1000), (2, 2000)]
    ]
    # An attempt has 3 rounds. The first round of the first attempt finds no stored group.
    assert [line["fields"] for line in gone[:5]] == [
        {"message": GROUP_GONE, "tenant": tenant, "group": unknown_group}
    ] * 5

    joined = await pod_platform.log_lines("worker-no-store", WORKER_READY, count=1)
    assert [line["fields"] for line in joined] == [
        {"message": WORKER_READY, "replica": "worker-no-store", "tenants": tenant}
    ]
    pod_platform.wait_until_ready("worker-no-store", url)
    groups = stored_groups(database, tenant)
    assert list(groups) == [tenant]
    assert groups[tenant] != unknown_group
    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        listed = await broker.get(
            "/event-broker/v1/consumer-groups", headers={"authorization": f"Bearer {worker}"}
        )
    assert listed.status_code == 200, listed.text
    assert listed.json() == {
        "items": [
            {
                "id": f"{GROUP_ID_PREFIX}{groups[tenant]}",
                "kind": "anonymous",
                "tenant": tenant,
                "owner_principal": worker_id,
                "description": None,
                "created_at": listed.json()["items"][0]["created_at"],
            }
        ],
        "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
    }


@contextmanager
def _another_pod_stores_first(database: Database, tenant: str, group: str) -> Iterator[None]:
    """Stores `group` for `tenant` just before each insert of the worker, until the block ends.

    The worker's own insert then finds the row and stores nothing.
    """
    name = f"another_pod_stores_first_{uuid.UUID(tenant).hex}"
    # The function's own insert must not fire the trigger again: only the worker's is at depth 0.
    database.change_schema(
        f"CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN "
        "INSERT INTO worker_consumer_group (tenant_id, group_id) "
        f"VALUES (NEW.tenant_id, '{group}'); RETURN NEW; END $$; "
        f"CREATE TRIGGER {name} BEFORE INSERT ON worker_consumer_group FOR EACH ROW "
        f"WHEN (NEW.tenant_id = '{tenant}' AND pg_trigger_depth() = 0) "
        f"EXECUTE FUNCTION {name}()"
    )
    try:
        yield
    finally:
        database.change_schema(
            f"DROP TRIGGER {name} ON worker_consumer_group; DROP FUNCTION {name}()"
        )
