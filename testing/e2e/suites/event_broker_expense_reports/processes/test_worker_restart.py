"""A worker that is killed and started again, and a worker whose broker goes away for a while.

A worker goes on after the offsets in its database. The worker that follows a killed one uses the
same database, under a replica id of its own.
"""

from __future__ import annotations

import asyncio
import time
import uuid

import httpx
import pytest

from .broker_events import TOPIC, read_from_earliest
from .stack import START_BOUND_SECONDS
from .worker_database import stored_groups

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"

REQUEST_RECEIVED = "report request received"
READY_COMMITTED = "report ready committed"
ALREADY_PROCESSED = (
    "report request was already processed; offset committed, nothing published again"
)
SKIPPED = "report request cannot become a report; skipped"
JOINED = "worker joined its group"
WORKER_READY = "worker ready: every tenant consumer joined"
REJOIN_RESTART = "worker consumer cannot re-join its group; restarting it"
CONSUMER_NOT_STARTED = "worker consumer did not start; trying again"
GROUP_GONE = "stored consumer group is gone from the broker; creating a new one"

LEASE_SECONDS = 8
# 1 s covers the statement that sets the lease, which starts after the test reads its clock; the
# worker looks for unpublished results every 5 s; 15 s cover that pass, its publishes and delivery
# on a loaded runner.
HELD_RESULT_BOUND_SECONDS = LEASE_SECONDS + 1 + 5 + 15

# The 8th attempt to join again begins at most 17.75 s after a consumer lost its stream: the SDK's
# seven random waits before it at their longest. The rest is for a loaded runner.
RESTART_BOUND_SECONDS = 35
READYZ_BOUND_SECONDS = 10


async def test_a_restarted_worker_resumes_after_its_last_committed_offset(pod_platform):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    # The broker picks the partition by the event id: the three ids are on partition 2.
    first_id = "e5600000-0000-4000-8000-000000000003"
    skipped_id = "e5600000-0000-4000-8000-000000000001"
    next_id = "e5600000-0000-4000-8000-000000000007"
    first_report = "f5600000-0000-4000-8000-000000000003"
    next_report = "f5600000-0000-4000-8000-000000000007"
    database = pod_platform.database("reports")
    url = pod_platform.start_worker(
        "worker-resume-1", [tenant], {"REPLICA_ID": "worker-resume-1"}
    )
    pod_platform.wait_until_ready("worker-resume-1", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, first_id, first_report)
        committed = await pod_platform.log_lines("worker-resume-1", READY_COMMITTED, count=1)
        await _publish_request(broker, user, tenant, user_id, skipped_id, "not-a-report-id")
        skipped = await pod_platform.log_lines("worker-resume-1", SKIPPED, count=1)
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, first_ready = await events.next_event()
        pod_platform.kill("worker-resume-1")

        # A killed worker can leave its lease on the results behind, for up to 30 s. This one ends
        # sooner, and is there each time.
        held_at = time.monotonic()
        held = database.execute(
            "UPDATE toolkit_outbox_processor SET locked_by = 'process-tests-killed-worker', "
            f"locked_until = now() + interval '{LEASE_SECONDS} seconds' "
            f"WHERE partition_id = {_results_partition(tenant)}"
        )
        assert held == 1
        url = pod_platform.start_worker(
            "worker-resume-2", [tenant], {"REPLICA_ID": "worker-resume-2"}
        )
        pod_platform.wait_until_ready("worker-resume-2", url)

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            ready = [await events.next_event()]
            await _publish_request(broker, user, tenant, user_id, next_id, next_report)
            ready.append(
                await events.next_event(held_at + HELD_RESULT_BOUND_SECONDS - time.monotonic())
            )
            arrived_after = time.monotonic() - held_at
            # An idle stream sends a heartbeat after 5 s: a third result would be this frame.
            idle_name, idle = await events.next_frame()
            completed = [await completions.next_event() for _ in range(2)]
            completed_idle_name, completed_idle = await completions.next_frame()
        # The lease ends by the wall clock; 1 s covers a step between it and the monotonic clock.
        assert arrived_after >= LEASE_SECONDS - 1
        assert ready[0] == ("event", first_ready)
        assert ready == [
            (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": event["payload"]["id"],
                        "type": READY,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_id,
                        "occurred_at": event["payload"]["occurred_at"],
                        "trace_parent": None,
                        "data": {"report_id": report_id},
                        "partition": first_ready["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for report_id, (_, event) in zip([first_report, next_report], ready, strict=True)
        ]
        assert (idle_name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})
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
                        "partition": first_ready["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        assert (completed_idle_name, completed_idle) == (
            "heartbeat",
            {"kind": "heartbeat", "at": completed_idle.get("at")},
        )
        # On the tenant's one partition each report's completed event follows its ready event. A
        # second one, published by the restart, would come before the held result.
        sequences = [
            event["payload"]["sequence"]
            for pair in zip(ready, completed, strict=True)
            for _, event in pair
        ]
        assert sequences == sorted(set(sequences)), sequences

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(3)]
    assert [(request["id"], request["partition"]) for request in requests] == [
        (first_id, 2),
        (skipped_id, 2),
        (next_id, 2),
    ]

    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": requests[0]["sequence"],
            "report_id": first_report,
            "replica": "worker-resume-1",
        }
    ]
    assert [line["fields"] for line in skipped] == [
        {
            "message": SKIPPED,
            "tenant": tenant,
            "sequence": requests[1]["sequence"],
            "missing": "subject",
        }
    ]
    committed = await pod_platform.log_lines("worker-resume-2", READY_COMMITTED, count=1)
    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": requests[2]["sequence"],
            "report_id": next_report,
            "replica": "worker-resume-2",
        }
    ]
    # A partition is read in order, so an earlier request would be logged before this one.
    received = await pod_platform.log_lines("worker-resume-2", REQUEST_RECEIVED, count=1)
    assert [line["fields"] for line in received] == [
        {
            "message": REQUEST_RECEIVED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": REQUESTED,
            "sequence": requests[2]["sequence"],
            "replica": "worker-resume-2",
        }
    ]
    messages = pod_platform.log_messages("worker-resume-2")
    assert SKIPPED not in messages
    assert ALREADY_PROCESSED not in messages


async def test_an_offset_moved_back_by_one_redelivers_one_request_that_publishes_nothing(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    # The broker picks the partition by the event id: the three ids are on partition 0.
    first_id = "e5620000-0000-4000-8000-000000000002"
    second_id = "e5620000-0000-4000-8000-000000000004"
    third_id = "e5620000-0000-4000-8000-000000000007"
    first_report = "f5620000-0000-4000-8000-000000000002"
    second_report = "f5620000-0000-4000-8000-000000000004"
    third_report = "f5620000-0000-4000-8000-000000000007"
    database = pod_platform.database("reports")
    url = pod_platform.start_worker(
        "worker-moved-back-1", [tenant], {"REPLICA_ID": "worker-moved-back-1"}
    )
    pod_platform.wait_until_ready("worker-moved-back-1", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, first_id, first_report)
        await pod_platform.log_lines("worker-moved-back-1", READY_COMMITTED, count=1)
        await _publish_request(broker, user, tenant, user_id, second_id, second_report)
        committed = await pod_platform.log_lines("worker-moved-back-1", READY_COMMITTED, count=2)
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            ready_before = [await events.next_event() for _ in range(2)]
        pod_platform.kill("worker-moved-back-1")

        # The other tenants' workers use the same table.
        of_the_tenant = (
            "WHERE consumer_group_id = "
            f"(SELECT group_id FROM worker_consumer_group WHERE tenant_id = '{tenant}')"
        )
        before = database.rows(f"SELECT * FROM evbk_consumer_offsets {of_the_tenant}")
        moved = database.execute(
            f'UPDATE evbk_consumer_offsets SET "offset" = "offset" - 1 {of_the_tenant}'
        )
        assert moved == 1
        after = database.rows(f"SELECT * FROM evbk_consumer_offsets {of_the_tenant}")
        # The killed worker can leave its lease on the results behind; no result waits for it here.
        freed = database.execute(
            "UPDATE toolkit_outbox_processor SET locked_by = NULL, locked_until = NULL "
            f"WHERE partition_id = {_results_partition(tenant)}"
        )
        assert freed == 1
        url = pod_platform.start_worker(
            "worker-moved-back-2", [tenant], {"REPLICA_ID": "worker-moved-back-2"}
        )
        pod_platform.wait_until_ready("worker-moved-back-2", url)
        await pod_platform.log_lines("worker-moved-back-2", ALREADY_PROCESSED, count=1)
        await _publish_request(broker, user, tenant, user_id, third_id, third_report)

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            ready = [await events.next_event() for _ in range(3)]
            completed = [await completions.next_event() for _ in range(3)]
            # An idle stream sends a heartbeat after 5 s: a fourth result would be this frame.
            idle_name, idle = await events.next_frame()
            completed_idle_name, completed_idle = await completions.next_frame()
        assert ready[:2] == ready_before
        assert ready == [
            (
                "event",
                {
                    "kind": "event",
                    "payload": {
                        "id": event["payload"]["id"],
                        "type": READY,
                        "subject_tenant": tenant,
                        "source": "reports-worker",
                        "subject": report_id,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": user_id,
                        "occurred_at": event["payload"]["occurred_at"],
                        "trace_parent": None,
                        "data": {"report_id": report_id},
                        "partition": ready[0][1]["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for report_id, (_, event) in zip(
                [first_report, second_report, third_report], ready, strict=True
            )
        ]
        assert (idle_name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})
        # One for each request: the redelivered request added none.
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
                        "partition": ready[0][1]["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        # On the tenant's one partition each report's completed event follows its ready event. One
        # of the redelivered request would come before the third report's ready event.
        sequences = [
            event["payload"]["sequence"]
            for pair in zip(ready, completed, strict=True)
            for _, event in pair
        ]
        assert sequences == sorted(set(sequences)), sequences
        assert (completed_idle_name, completed_idle) == (
            "heartbeat",
            {"kind": "heartbeat", "at": completed_idle.get("at")},
        )

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(3)]
    assert [(request["id"], request["partition"]) for request in requests] == [
        (first_id, 0),
        (second_id, 0),
        (third_id, 0),
    ]

    stored_offset = {
        "consumer_group_id": stored_groups(database, tenant)[tenant],
        "topic": TOPIC,
        "partition": 0,
        "offset": requests[1]["sequence"],
        "updated_at": before[0]["updated_at"],
    }
    assert before == [stored_offset]
    assert after == [{**stored_offset, "offset": requests[1]["sequence"] - 1}]
    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": request["sequence"],
            "report_id": report_id,
            "replica": "worker-moved-back-1",
        }
        for request, report_id in zip(requests[:2], [first_report, second_report], strict=True)
    ]
    already = await pod_platform.log_lines("worker-moved-back-2", ALREADY_PROCESSED, count=1)
    assert [line["fields"] for line in already] == [
        {
            "message": ALREADY_PROCESSED,
            "tenant": tenant,
            "owner": user_id,
            "sequence": requests[1]["sequence"],
            "report_id": second_report,
            "replica": "worker-moved-back-2",
        }
    ]
    committed = await pod_platform.log_lines("worker-moved-back-2", READY_COMMITTED, count=1)
    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": requests[2]["sequence"],
            "report_id": third_report,
            "replica": "worker-moved-back-2",
        }
    ]


# Its wait for the restarts alone can take 35 s of the 60 s that every test here has.
@pytest.mark.timeout(90, func_only=True)
async def test_a_worker_restarts_a_consumer_that_cannot_rejoin_and_is_unready_meanwhile(
    pod_platform,
):
    tenants = [pod_platform.unused_tenant(), pod_platform.unused_tenant()]
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenants[0])
    report_id = "f6500000-0000-4000-8000-000000000001"
    database = pod_platform.database("reports")
    broker_url = pod_platform.launch_broker("broker-rejoin")
    pod_platform.wait_until_ready("broker-rejoin", broker_url)
    worker_url = pod_platform.start_worker(
        "worker-rejoin",
        tenants,
        {"REPLICA_ID": "worker-rejoin"},
        broker_url=broker_url,
    )
    pod_platform.wait_until_ready("worker-rejoin", worker_url)
    groups = stored_groups(database, *tenants)

    pod_platform.kill("broker-rejoin")
    restarts = await pod_platform.log_lines(
        "worker-rejoin", REJOIN_RESTART, count=2, seconds=RESTART_BOUND_SECONDS
    )
    await _wait_for_readyz(worker_url, 503)
    # The worker itself starts new consumers now: the broker stays away until one of each tenant
    # failed to start.
    not_started = [
        (await pod_platform.log_lines("worker-rejoin", CONSUMER_NOT_STARTED, tenant, count=1))[0]
        for tenant in tenants
    ]
    pod_platform.launch_broker("broker-rejoin-again", url=broker_url, data_of="broker-rejoin")
    pod_platform.wait_until_ready("broker-rejoin-again", broker_url)
    readies = await pod_platform.log_lines(
        "worker-rejoin", WORKER_READY, count=2, seconds=START_BOUND_SECONDS
    )
    await _wait_for_readyz(worker_url, 200)

    async with httpx.AsyncClient(base_url=broker_url, timeout=10, trust_env=False) as broker:
        await _publish_request(
            broker,
            user,
            tenants[0],
            user_id,
            "e6500000-0000-4000-8000-000000000001",
            report_id,
        )
        async with read_from_earliest(broker, user, tenants[0], READY, "only_mine") as events:
            name, ready = await events.next_event()
    payload = ready["payload"]
    assert (name, ready) == (
        "event",
        {
            "kind": "event",
            "payload": {
                "id": payload["id"],
                "type": READY,
                "subject_tenant": tenants[0],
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

    assert _by_tenant(restarts, tenants) == [
        {
            "message": REJOIN_RESTART,
            "replica": "worker-rejoin",
            "tenant": tenant,
            "attempts": 8,
        }
        for tenant in tenants
    ]
    assert [line["fields"] for line in not_started] == [
        {
            "message": CONSUMER_NOT_STARTED,
            "replica": "worker-rejoin",
            "tenant": tenant,
            "attempt": 2,
            "retry_in_ms": 2000,
            "error": (
                f"the consumer group of tenant {tenant} was not found or created: "
                "transport: Transport error: client error (Connect)"
            ),
        }
        for tenant in tenants
    ]
    assert [line["fields"] for line in readies] == [
        {"message": WORKER_READY, "replica": "worker-rejoin", "tenants": ", ".join(tenants)}
    ] * 2
    joined = await pod_platform.log_lines("worker-rejoin", JOINED, count=4)
    for joins in (joined[:2], joined[2:]):
        assert _by_tenant(joins, tenants) == [
            {
                "message": JOINED,
                "replica": "worker-rejoin",
                "tenant": tenant,
                "group": groups[tenant],
                "partitions": "0, 1, 2, 3, 4, 5, 6, 7",
            }
            for tenant in tenants
        ]
    messages = pod_platform.log_messages("worker-rejoin")
    assert messages.count(REJOIN_RESTART) == 2
    assert messages.count(JOINED) == 4
    assert GROUP_GONE not in messages
    await _wait_for_readyz(worker_url, 200)


def _results_partition(tenant: str) -> str:
    """The subquery for the one partition of the tenant's queue of results."""
    return (
        "(SELECT id FROM toolkit_outbox_partitions "
        f"WHERE queue = 'report-results-{tenant}' AND partition = 0)"
    )


async def _publish_request(
    broker: httpx.AsyncClient, token: str, tenant: str, user_id: str, event_id: str, subject: str
) -> None:
    published = await broker.post(
        "/event-broker/v1/events",
        headers={"authorization": f"Bearer {token}"},
        json={
            "id": event_id,
            "type": REQUESTED,
            "subject_tenant": tenant,
            "source": "process-tests",
            "subject": subject,
            "subject_type": REPORT_SUBJECT_TYPE,
            "subject_owner": user_id,
            "occurred_at": "2026-12-02T10:00:00Z",
            "data": {"travel_cents": 12000, "meals_cents": 3500},
        },
    )
    assert published.status_code == 202, published.text
    assert published.text == ""


async def _wait_for_readyz(url: str, status: int) -> None:
    """A service reuses its last health report for 2 s, so `/readyz` follows a change late."""
    deadline = time.monotonic() + READYZ_BOUND_SECONDS
    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as service:
        while (answer := await service.get("/readyz")).status_code != status:
            assert time.monotonic() < deadline, (
                f"/readyz answered no {status} within {READYZ_BOUND_SECONDS} s; "
                f"last: {answer.status_code} {answer.text}"
            )
            await asyncio.sleep(0.1)


def _by_tenant(lines: list[dict], tenants: list[str]) -> list[dict]:
    """The fields of `lines`, in the order of `tenants`: the tenants' consumers log on their own."""
    fields = [line["fields"] for line in lines]
    return sorted(fields, key=lambda line: tenants.index(line["tenant"]))
