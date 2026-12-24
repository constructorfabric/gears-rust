"""Two worker pods on one database share each tenant's consumer group, and so its partitions."""

from __future__ import annotations

import asyncio
import time
import uuid

import httpx
import pytest

from .broker_events import PARTITIONS, TOPIC, read_from_earliest
from .stack import START_BOUND_SECONDS
from .worker_database import stored_groups

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"
GROUP_ID_PREFIX = "gts.cf.core.events.consumer_group.v1~"

READY_COMMITTED = "report ready committed"
ALREADY_PROCESSED = (
    "report request was already processed; offset committed, nothing published again"
)

# The last digits of each request id and report id, and the partition that the broker picks by the
# request id. Each tenant has requests on every partition.
FIRST_TENANTS_REQUESTS = {
    "001": 1,
    "002": 7,
    "003": 0,
    "004": 6,
    "005": 1,
    "006": 6,
    "007": 6,
    "008": 2,
    "009": 0,
    "00a": 4,
    "00c": 2,
    "00d": 7,
    "00f": 1,
    "010": 0,
    "012": 4,
    "013": 3,
    "014": 5,
    "015": 2,
    "016": 5,
    "017": 3,
}
SECOND_TENANTS_REQUESTS = {
    "101": 4,
    "102": 2,
    "103": 2,
    "104": 6,
    "105": 0,
    "106": 6,
    "107": 1,
    "108": 7,
    "109": 2,
    "10a": 1,
    "10b": 4,
    "10c": 5,
    "10d": 7,
    "10e": 3,
    "10f": 1,
    "110": 0,
    "111": 5,
    "112": 0,
    "113": 5,
    "119": 3,
}

# A result can wait for the other pod's lease until the next look for unpublished results, every
# 5 s.
SPLIT_BOUND_SECONDS = 40


@pytest.fixture
def tenants_of_a_running_pod(pod_platform):
    """The two tenants of `worker-pod-0`, which is ready."""
    tenants = [pod_platform.unused_tenant(), pod_platform.unused_tenant()]
    url = pod_platform.start_worker("worker-pod-0", tenants, {"REPLICA_ID": "worker-pod-0"})
    pod_platform.wait_until_ready("worker-pod-0", url)
    return tenants


async def test_two_worker_pods_split_each_tenants_requests_through_one_stored_group(
    pod_platform, tenants_of_a_running_pod
):
    tenants = tenants_of_a_running_pod
    requests_of = dict(
        zip(tenants, [FIRST_TENANTS_REQUESTS, SECOND_TENANTS_REQUESTS], strict=True)
    )
    user_ids = {tenant: str(uuid.uuid4()) for tenant in tenants}
    users = {
        tenant: pod_platform.identity_provider.employee_token(user_ids[tenant], tenant)
        for tenant in tenants
    }
    workers = {
        tenant: pod_platform.identity_provider.worker_token(
            pod_platform.worker_subject(tenant), tenant
        )
        for tenant in tenants
    }
    database = pod_platform.database("reports")

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        alone = {tenant: await _members(broker, workers[tenant], 1) for tenant in tenants}
        url = pod_platform.start_worker("worker-pod-1", tenants, {"REPLICA_ID": "worker-pod-1"})
        pod_platform.wait_until_ready("worker-pod-1", url)
        members = {tenant: await _members(broker, workers[tenant], 2) for tenant in tenants}

        groups = stored_groups(database, *tenants)
        assert groups.keys() == set(tenants)
        # Listed before the first read below: a reader's group is one of the tenant's too.
        for tenant in tenants:
            listed = await broker.get(
                "/event-broker/v1/consumer-groups",
                headers={"authorization": f"Bearer {workers[tenant]}"},
            )
            assert listed.status_code == 200, listed.text
            assert listed.json() == {
                "items": [
                    {
                        "id": f"{GROUP_ID_PREFIX}{groups[tenant]}",
                        "kind": "anonymous",
                        "tenant": tenant,
                        "owner_principal": pod_platform.worker_subject(tenant),
                        "description": None,
                        "created_at": listed.json()["items"][0]["created_at"],
                    }
                ],
                "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
            }

        # The pod that handles each request, by its tenant and its partition.
        pods = {}
        for tenant in tenants:
            held = [
                sorted(assigned["partition"] for assigned in member["assigned"])
                for member in members[tenant]
            ]
            # The newest member comes first.
            ids = [members[tenant][0]["id"], alone[tenant][0]["id"]]
            assert members[tenant] == [
                {
                    "id": member_id,
                    "consumer_group": f"{GROUP_ID_PREFIX}{groups[tenant]}",
                    "client_agent": "reports-worker",
                    "interests": [
                        {
                            "topic": TOPIC,
                            "subject_tenant": tenant,
                            "ownership_filter": "entire_tenant",
                            "barrier_mode": "respect",
                            "types": [REQUESTED],
                            "filter": None,
                        }
                    ],
                    "assigned": [{"topic": TOPIC, "partition": number} for number in partitions],
                    "topology_version": 2,
                    "created_at": member["created_at"],
                }
                for member_id, partitions, member in zip(ids, held, members[tenant], strict=True)
            ]
            assert [len(partitions) for partitions in held] == [4, 4]
            assert sorted(held[0] + held[1]) == list(range(PARTITIONS))
            pods |= {(tenant, number): "worker-pod-1" for number in held[0]}
            pods |= {(tenant, number): "worker-pod-0" for number in held[1]}

        async def publish_requests(tenant: str) -> None:
            for digits in requests_of[tenant]:
                published = await broker.post(
                    "/event-broker/v1/events",
                    headers={"authorization": f"Bearer {users[tenant]}"},
                    json={
                        "id": f"e6000000-0000-4000-8000-000000000{digits}",
                        "type": REQUESTED,
                        "subject_tenant": tenant,
                        "source": "process-tests",
                        "subject": f"f6000000-0000-4000-8000-000000000{digits}",
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_ids[tenant],
                        "occurred_at": "2026-12-02T10:00:00Z",
                        "data": {"travel_cents": 12000, "meals_cents": 3500},
                    },
                )
                assert published.status_code == 202, published.text
                assert published.text == ""

        await asyncio.gather(*(publish_requests(tenant) for tenant in tenants))

        handled_by = {
            f"f6000000-0000-4000-8000-000000000{digits}": pods[tenant, partition]
            for tenant in tenants
            for digits, partition in requests_of[tenant].items()
        }
        committed = {
            pod: await pod_platform.log_lines(
                pod,
                READY_COMMITTED,
                count=list(handled_by.values()).count(pod),
                seconds=SPLIT_BOUND_SECONDS,
            )
            for pod in ("worker-pod-0", "worker-pod-1")
        }
        assert {tenant: await _members(broker, workers[tenant], 2) for tenant in tenants} == members

        sequences = {}
        for tenant in tenants:
            async with read_from_earliest(
                broker, workers[tenant], tenant, REQUESTED, "entire_tenant"
            ) as events:
                stored = [(await events.next_event())[1]["payload"] for _ in range(20)]
            assert {event["id"][-3:]: event["partition"] for event in stored} == requests_of[tenant]
            sequences |= {event["subject"]: event["sequence"] for event in stored}
        for pod, lines in committed.items():
            assert sorted(
                (line["fields"] for line in lines), key=lambda line: line["report_id"]
            ) == [
                {
                    "message": READY_COMMITTED,
                    "tenant": tenant,
                    "owner": user_ids[tenant],
                    "event_type": READY,
                    "sequence": sequences[f"f6000000-0000-4000-8000-000000000{digits}"],
                    "report_id": f"f6000000-0000-4000-8000-000000000{digits}",
                    "replica": pod,
                }
                for tenant in tenants
                for digits, partition in requests_of[tenant].items()
                if pods[tenant, partition] == pod
            ]
            assert ALREADY_PROCESSED not in pod_platform.log_messages(pod)

        both = ", ".join(f"'{tenant}'" for tenant in tenants)
        reports = database.rows(
            f"SELECT * FROM reports WHERE tenant_id IN ({both}) ORDER BY report_id"
        )
        assert reports == [
            {
                "report_id": f"f6000000-0000-4000-8000-000000000{digits}",
                "tenant_id": tenant,
                "owner_id": user_ids[tenant],
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": pods[tenant, partition],
                "completed_at": report["completed_at"],
            }
            for (tenant, digits, partition), report in zip(
                [
                    (tenant, digits, partition)
                    for tenant in tenants
                    for digits, partition in requests_of[tenant].items()
                ],
                reports,
                strict=True,
            )
        ]

        results = await asyncio.gather(
            *(_results(broker, users[tenant], tenant) for tenant in tenants)
        )
    for tenant, (ready, completed, idle) in zip(tenants, results, strict=True):
        partition = ready[0][1]["payload"]["partition"]
        ready_by_report = sorted(ready, key=lambda frame: frame[1]["payload"]["subject"])
        assert ready_by_report == [
            (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": event["payload"]["id"],
                        "type": READY,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": f"f6000000-0000-4000-8000-000000000{digits}",
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_ids[tenant],
                        "occurred_at": event["payload"]["occurred_at"],
                        "trace_parent": None,
                        "data": {"report_id": f"f6000000-0000-4000-8000-000000000{digits}"},
                        "partition": partition,
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for digits, (_, event) in zip(requests_of[tenant], ready_by_report, strict=True)
        ]
        assert completed == [
            (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": event["payload"]["id"],
                        "type": COMPLETED,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": tenant,
                        "subject_type": ACTIVITY_SUBJECT_TYPE,
                        "occurred_at": event["payload"]["occurred_at"],
                        "trace_parent": None,
                        "data": {},
                        "partition": partition,
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        assert len({event["payload"]["sequence"] for _, event in ready + completed}) == 40
        assert idle == [
            ("heartbeat", {"kind": "heartbeat", "at": frame.get("at")}) for _, frame in idle
        ]
        # The stream shows a user only the results they own. The broker's log shows all of them.
        assert pod_platform.stored_event_counts("event-broker", tenant) == {
            REQUESTED: 20,
            READY: 20,
            COMPLETED: 20,
        }


async def _members(broker: httpx.AsyncClient, token: str, count: int) -> list[dict]:
    """The subscriptions of the token's tenant, once there are `count`."""
    deadline = time.monotonic() + START_BOUND_SECONDS
    while True:
        listed = await broker.get(
            "/event-broker/v1/subscriptions", headers={"authorization": f"Bearer {token}"}
        )
        assert listed.status_code == 200, listed.text
        items = listed.json()["items"]
        if len(items) >= count:
            return items
        assert time.monotonic() < deadline, f"expected {count} subscriptions: {items}"
        await asyncio.sleep(0.1)


async def _results(
    broker: httpx.AsyncClient, user: str, tenant: str
) -> tuple[list[tuple[str, dict]], list[tuple[str, dict]], list[tuple[str, dict]]]:
    """The tenant's 20 ready and 20 completed events, and the frame after each 20."""
    async with (
        read_from_earliest(broker, user, tenant, READY, "only_mine") as readies,
        read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
    ):
        ready = [await readies.next_event() for _ in range(20)]
        completed = [await completions.next_event() for _ in range(20)]
        # An idle stream sends a heartbeat after 5 s: a result stored twice would be this frame.
        return ready, completed, [await readies.next_frame(), await completions.next_frame()]
