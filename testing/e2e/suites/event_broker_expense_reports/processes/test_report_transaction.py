"""One transaction of the worker stores a report, its request's offset and its two results.

A test breaks that transaction with a statement on the worker's database, stores the report before
the worker does, or holds the lease under which the worker publishes the results.
"""

from __future__ import annotations

import asyncio
import re
import time
import uuid

import httpx

from .broker_events import TOPIC, read_from_earliest
from .worker_database import stored_groups

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"

READY_COMMITTED = "report ready committed"
ROLLED_BACK = "report transaction rolled back; the request will be delivered again"
ALREADY_PROCESSED = (
    "report request was already processed; offset committed, nothing published again"
)
WAKE_DROPPED = (
    "Wake dropped unhandled: any committed rows wait for the cold reconciler. "
    "fire() after commit, discard() on rollback."
)
SEEK_FAILED = "transactional seek after JOIN failed; re-joining"

# The first report's two results have the ids 1 and 2. A payload is in the first table; the other
# two point at it before and after the outbox orders it.
LATER_OUTBOX_ROWS = [
    "SELECT * FROM toolkit_outbox_body WHERE id > 2",
    "SELECT * FROM toolkit_outbox_incoming WHERE body_id > 2",
    "SELECT * FROM toolkit_outbox_outgoing WHERE body_id > 2",
]
REFUSE_COMPLETED = (
    "CREATE FUNCTION refuse_completed() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN "
    "RAISE EXCEPTION 'process-tests refuse a completed result'; END $$; "
    "CREATE TRIGGER refuse_completed BEFORE INSERT ON toolkit_outbox_body FOR EACH ROW "
    "WHEN (convert_from(NEW.payload, 'UTF8') LIKE '%fabrikam.finance.reports.completed.v1~%') "
    "EXECUTE FUNCTION refuse_completed()"
)

LEASE_SECONDS = 20
# 1 s covers the statement that sets the lease, which starts after the test reads its clock; the
# worker looks for unpublished results every 5 s; 15 s cover that pass, its publishes and delivery
# on a loaded runner.
HELD_RESULT_BOUND_SECONDS = LEASE_SECONDS + 1 + 5 + 15
LEASE_TAKE_BOUND_SECONDS = 5


async def test_a_rollback_after_the_report_row_stores_nothing_and_retries_until_the_offset_commits(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    # The broker picks the partition by the event id: both ids are on partition 3.
    first_id = "e5700000-0000-4000-8000-000000000003"
    second_id = "e5700000-0000-4000-8000-000000000005"
    first_report = "f5700000-0000-4000-8000-000000000003"
    second_report = "f5700000-0000-4000-8000-000000000005"
    select_second_report = f"SELECT * FROM reports WHERE report_id = '{second_report}'"
    # A database of its own: the test renames the table that holds every tenant's offsets.
    database = pod_platform.new_reports_database("worker-no-offset")
    url = pod_platform.start_worker(
        "worker-no-offset", [tenant], {"REPLICA_ID": "worker-no-offset"}, database=database
    )
    pod_platform.wait_until_ready("worker-no-offset", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, first_id, first_report)
        await pod_platform.log_lines("worker-no-offset", READY_COMMITTED, count=1)
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, first_ready = await events.next_event()

        # The report row is written first, so the transaction fails after it, at the offset.
        database.change_schema(
            "ALTER TABLE evbk_consumer_offsets RENAME TO evbk_consumer_offsets_away"
        )
        await _publish_request(broker, user, tenant, user_id, second_id, second_report)
        rolled_back = await pod_platform.log_lines("worker-no-offset", ROLLED_BACK, count=2)
        stored_while_broken = database.rows(select_second_report)
        enqueued_while_broken = [database.rows(query) for query in LATER_OUTBOX_ROWS]
        offsets = database.rows("SELECT * FROM evbk_consumer_offsets_away")
        messages_while_broken = pod_platform.log_messages("worker-no-offset")
        database.change_schema(
            "ALTER TABLE evbk_consumer_offsets_away RENAME TO evbk_consumer_offsets"
        )

        committed = await pod_platform.log_lines("worker-no-offset", READY_COMMITTED, count=2)
        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(2)]
        assert [(request["id"], request["partition"]) for request in requests] == [
            (first_id, 3),
            (second_id, 3),
        ]
        first_sequence, second_sequence = [request["sequence"] for request in requests]

        # The worker waits 1 s before the second attempt and 2 s before the third.
        rollback = {
            "message": ROLLED_BACK,
            "tenant": tenant,
            "owner": user_id,
            "sequence": second_sequence,
            "error": "offset manager error",
        }
        assert [line["fields"] for line in rolled_back] == [rollback, rollback]
        assert stored_while_broken == []
        assert enqueued_while_broken == [[], [], []]
        assert offsets == [
            {
                "consumer_group_id": stored_groups(database, tenant)[tenant],
                "topic": TOPIC,
                "partition": 3,
                "offset": first_sequence,
                "updated_at": offsets[0]["updated_at"],
            }
        ]
        assert messages_while_broken.count(READY_COMMITTED) == 1

        stored = database.rows(select_second_report)
        assert stored == [
            {
                "report_id": second_report,
                "tenant_id": tenant,
                "owner_id": user_id,
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": "worker-no-offset",
                "completed_at": stored[0]["completed_at"],
            }
        ]

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as readies,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            ready = [await readies.next_event() for _ in range(2)]
            completed = [await completions.next_event() for _ in range(2)]
            # An idle stream sends a heartbeat after 5 s: a third result would be this frame.
            idle = [await readies.next_frame(), await completions.next_frame()]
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
            for report_id, (_, event) in zip([first_report, second_report], ready, strict=True)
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
                        "partition": first_ready["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        assert idle == [
            ("heartbeat", {"kind": "heartbeat", "at": frame.get("at")}) for _, frame in idle
        ]
        _assert_each_completed_follows_its_ready(ready, completed)

    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": sequence,
            "report_id": report_id,
            "replica": "worker-no-offset",
        }
        for sequence, report_id in [
            (first_sequence, first_report),
            (second_sequence, second_report),
        ]
    ]
    assert await pod_platform.log_lines("worker-no-offset", READY_COMMITTED, count=2) == committed
    rolled_back = await pod_platform.log_lines("worker-no-offset", ROLLED_BACK, count=2)
    assert [line["fields"] for line in rolled_back] == [rollback] * len(rolled_back)
    messages = pod_platform.log_messages("worker-no-offset")
    assert WAKE_DROPPED not in messages
    # A retry keeps the stream; a worker that joined again would read the missing table.
    assert SEEK_FAILED not in messages


async def test_a_failing_second_enqueue_discards_the_first_and_retries_until_both_results_commit(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    # The broker picks the partition by the event id: both ids are on partition 4.
    first_id = "e5710000-0000-4000-8000-000000000001"
    second_id = "e5710000-0000-4000-8000-000000000003"
    first_report = "f5710000-0000-4000-8000-000000000001"
    second_report = "f5710000-0000-4000-8000-000000000003"
    select_second_report = f"SELECT * FROM reports WHERE report_id = '{second_report}'"
    # A database of its own: the test reads the outbox tables whole, by row id, and refuses inserts
    # into one of them.
    database = pod_platform.new_reports_database("worker-no-result")
    url = pod_platform.start_worker(
        "worker-no-result", [tenant], {"REPLICA_ID": "worker-no-result"}, database=database
    )
    pod_platform.wait_until_ready("worker-no-result", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, first_id, first_report)
        await pod_platform.log_lines("worker-no-result", READY_COMMITTED, count=1)
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, first_ready = await events.next_event()

        # The ready result is enqueued first, so the transaction fails after it.
        database.change_schema(REFUSE_COMPLETED)
        await _publish_request(broker, user, tenant, user_id, second_id, second_report)
        rolled_back = await pod_platform.log_lines("worker-no-result", ROLLED_BACK, count=2)
        stored_while_broken = database.rows(select_second_report)
        enqueued_while_broken = [database.rows(query) for query in LATER_OUTBOX_ROWS]
        offsets = database.rows("SELECT * FROM evbk_consumer_offsets")
        messages_while_broken = pod_platform.log_messages("worker-no-result")
        database.change_schema(
            "DROP TRIGGER refuse_completed ON toolkit_outbox_body; DROP FUNCTION refuse_completed()"
        )

        committed = await pod_platform.log_lines("worker-no-result", READY_COMMITTED, count=2)
        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(2)]
        assert [(request["id"], request["partition"]) for request in requests] == [
            (first_id, 4),
            (second_id, 4),
        ]
        first_sequence, second_sequence = [request["sequence"] for request in requests]

        # The worker waits 1 s before the second attempt and 2 s before the third.
        rollback = {
            "message": ROLLED_BACK,
            "tenant": tenant,
            "owner": user_id,
            "sequence": second_sequence,
            "error": (
                "outbox: Query Error: error returned from database: "
                "process-tests refuse a completed result"
            ),
        }
        assert [
            {**line["fields"], "error": _without_source_line(line["fields"]["error"])}
            for line in rolled_back
        ] == [rollback, rollback]
        assert stored_while_broken == []
        assert enqueued_while_broken == [[], [], []]
        assert offsets == [
            {
                "consumer_group_id": stored_groups(database, tenant)[tenant],
                "topic": TOPIC,
                "partition": 4,
                "offset": first_sequence,
                "updated_at": offsets[0]["updated_at"],
            }
        ]
        assert messages_while_broken.count(READY_COMMITTED) == 1

        stored = database.rows(select_second_report)
        assert stored == [
            {
                "report_id": second_report,
                "tenant_id": tenant,
                "owner_id": user_id,
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": "worker-no-result",
                "completed_at": stored[0]["completed_at"],
            }
        ]

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as readies,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            ready = [await readies.next_event() for _ in range(2)]
            completed = [await completions.next_event() for _ in range(2)]
            # An idle stream sends a heartbeat after 5 s: a third result would be this frame.
            idle = [await readies.next_frame(), await completions.next_frame()]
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
            for report_id, (_, event) in zip([first_report, second_report], ready, strict=True)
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
                        "partition": first_ready["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        assert idle == [
            ("heartbeat", {"kind": "heartbeat", "at": frame.get("at")}) for _, frame in idle
        ]
        _assert_each_completed_follows_its_ready(ready, completed)

    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": sequence,
            "report_id": report_id,
            "replica": "worker-no-result",
        }
        for sequence, report_id in [
            (first_sequence, first_report),
            (second_sequence, second_report),
        ]
    ]
    assert await pod_platform.log_lines("worker-no-result", READY_COMMITTED, count=2) == committed
    rolled_back = await pod_platform.log_lines("worker-no-result", ROLLED_BACK, count=2)
    assert [
        {**line["fields"], "error": _without_source_line(line["fields"]["error"])}
        for line in rolled_back
    ] == [rollback] * len(rolled_back)
    assert WAKE_DROPPED not in pod_platform.log_messages("worker-no-result")


async def test_a_redelivery_of_a_request_whose_report_exists_publishes_nothing(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    # The broker picks the partition by the event id: both ids are on partition 6.
    stored_id = "e5610000-0000-4000-8000-000000000001"
    next_id = "e5610000-0000-4000-8000-000000000006"
    stored_report = "f5610000-0000-4000-8000-000000000001"
    next_report = "f5610000-0000-4000-8000-000000000006"
    database = pod_platform.database("reports")
    # Other amounts than the request below, so a write over this row would show.
    inserted = database.execute(
        "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, "
        "total_cents, handled_by, completed_at) "
        f"VALUES ('{stored_report}', '{tenant}', '{user_id}', 1000, 500, 1500, "
        "'process-tests-seed', '2026-12-02T09:00:00+00:00')"
    )
    assert inserted == 1, inserted
    url = pod_platform.start_worker(
        "worker-stored-report", [tenant], {"REPLICA_ID": "worker-stored-report"}
    )
    pod_platform.wait_until_ready("worker-stored-report", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, stored_id, stored_report)
        await pod_platform.log_lines("worker-stored-report", ALREADY_PROCESSED, count=1)
        await _publish_request(broker, user, tenant, user_id, next_id, next_report)
        committed = await pod_platform.log_lines("worker-stored-report", READY_COMMITTED, count=1)
        already = await pod_platform.log_lines("worker-stored-report", ALREADY_PROCESSED, count=1)

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(2)]
        assert [(request["id"], request["partition"]) for request in requests] == [
            (stored_id, 6),
            (next_id, 6),
        ]
        assert [line["fields"] for line in already] == [
            {
                "message": ALREADY_PROCESSED,
                "tenant": tenant,
                "owner": user_id,
                "sequence": requests[0]["sequence"],
                "report_id": stored_report,
                "replica": "worker-stored-report",
            }
        ]
        assert [line["fields"] for line in committed] == [
            {
                "message": READY_COMMITTED,
                "tenant": tenant,
                "owner": user_id,
                "event_type": READY,
                "sequence": requests[1]["sequence"],
                "report_id": next_report,
                "replica": "worker-stored-report",
            }
        ]

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            name, ready = await events.next_event()
            # An idle stream sends a heartbeat after 5 s: a second result would be this frame.
            idle_name, idle = await events.next_frame()
            completed = await completions.next_event()
            completed_idle_name, completed_idle = await completions.next_frame()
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
                    "subject": next_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": user_id,
                    "occurred_at": payload["occurred_at"],
                    "trace_parent": None,
                    "data": {"report_id": next_report},
                    "partition": payload["partition"],
                    "sequence": payload["sequence"],
                    "sequence_time": payload["sequence_time"],
                },
            },
        )
        assert (idle_name, idle) == ("heartbeat", {"kind": "heartbeat", "at": idle.get("at")})
        # Only the next report's: the redelivered request added none.
        completion = completed[1]["payload"]
        assert completed == (
            "event",
            {
                "kind": "event",
                "payload": {
                    "id": completion["id"],
                    "type": COMPLETED,
                    "subject_tenant": tenant,
                    "source": "reports-worker",
                    "subject": tenant,
                    "subject_type": ACTIVITY_SUBJECT_TYPE,
                    "occurred_at": completion["occurred_at"],
                    "trace_parent": None,
                    "data": {},
                    "partition": payload["partition"],
                    "sequence": completion["sequence"],
                    "sequence_time": completion["sequence_time"],
                },
            },
        )
        # The tenant's results are on one partition: the redelivered request's would come first.
        assert completion["sequence"] > payload["sequence"]
        assert (completed_idle_name, completed_idle) == (
            "heartbeat",
            {"kind": "heartbeat", "at": completed_idle.get("at")},
        )

    reports = database.rows(
        f"SELECT * FROM reports WHERE tenant_id = '{tenant}' ORDER BY report_id"
    )
    assert reports == [
        {
            "report_id": stored_report,
            "tenant_id": tenant,
            "owner_id": user_id,
            "travel_cents": 1000,
            "meals_cents": 500,
            "total_cents": 1500,
            "handled_by": "process-tests-seed",
            "completed_at": "2026-12-02T09:00:00+00:00",
        },
        {
            "report_id": next_report,
            "tenant_id": tenant,
            "owner_id": user_id,
            "travel_cents": 12000,
            "meals_cents": 3500,
            "total_cents": 15500,
            "handled_by": "worker-stored-report",
            "completed_at": reports[-1]["completed_at"],
        },
    ]


async def test_a_result_committed_under_another_processors_lease_is_published_once_it_runs_out(
    pod_platform,
):
    tenant = pod_platform.unused_tenant()
    worker = pod_platform.identity_provider.worker_token(
        pod_platform.worker_subject(tenant), tenant
    )
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    first_id = "e5500000-0000-4000-8000-000000000004"
    second_id = "e5500000-0000-4000-8000-000000000005"
    first_report = "f5500000-0000-4000-8000-000000000004"
    second_report = "f5500000-0000-4000-8000-000000000005"
    results_lease = (
        "partition_id = (SELECT id FROM toolkit_outbox_partitions "
        f"WHERE queue = 'report-results-{tenant}' AND partition = 0)"
    )
    # Takes the lease only where the worker itself could, so never from a running pass of it.
    hold_lease = (
        "UPDATE toolkit_outbox_processor SET locked_by = 'process-tests-crashed-predecessor', "
        f"locked_until = now() + interval '{LEASE_SECONDS} seconds' "
        f"WHERE {results_lease} AND (locked_by IS NULL OR locked_until < now())"
    )
    database = pod_platform.database("reports")
    url = pod_platform.start_worker(
        "worker-held-lease", [tenant], {"REPLICA_ID": "worker-held-lease"}
    )
    pod_platform.wait_until_ready("worker-held-lease", url)

    async with httpx.AsyncClient(
        base_url=pod_platform.broker_url, timeout=10, trust_env=False
    ) as broker:
        await _publish_request(broker, user, tenant, user_id, first_id, first_report)
        # Opened before the hold, so the held result is read when the broker delivers it.
        async with read_from_earliest(broker, user, tenant, READY, "only_mine") as events:
            _, first_ready = await events.next_event()
            deadline = time.monotonic() + LEASE_TAKE_BOUND_SECONDS
            while True:
                held_at = time.monotonic()
                changed = database.execute(hold_lease)
                if changed == 1:
                    break
                # 0 rows: a pass of the worker holds the lease.
                assert changed == 0, changed
                assert time.monotonic() < deadline, "the worker did not free the lease in time"
                await asyncio.sleep(0.1)
            holder = database.rows(
                f"SELECT locked_by FROM toolkit_outbox_processor WHERE {results_lease}"
            )

            await _publish_request(broker, user, tenant, user_id, second_id, second_report)
            committed = await pod_platform.log_lines("worker-held-lease", READY_COMMITTED, count=2)
            _, second_ready = await events.next_event(
                held_at + HELD_RESULT_BOUND_SECONDS - time.monotonic()
            )
            arrived_after = time.monotonic() - held_at
        assert holder == [{"locked_by": "process-tests-crashed-predecessor"}]
        # The lease ends by the wall clock; 1 s covers a step between it and the monotonic clock.
        assert arrived_after >= LEASE_SECONDS - 1

        async with (
            read_from_earliest(broker, user, tenant, READY, "only_mine") as readies,
            read_from_earliest(broker, user, tenant, COMPLETED, "entire_tenant") as completions,
        ):
            ready = [await readies.next_event() for _ in range(2)]
            completed = [await completions.next_event() for _ in range(2)]
            # An idle stream sends a heartbeat after 5 s: a third result would be this frame.
            idle = [await readies.next_frame(), await completions.next_frame()]
        assert ready == [("event", first_ready), ("event", second_ready)]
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
            for report_id, (_, event) in zip([first_report, second_report], ready, strict=True)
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
                        "partition": first_ready["payload"]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        assert idle == [
            ("heartbeat", {"kind": "heartbeat", "at": frame.get("at")}) for _, frame in idle
        ]
        _assert_each_completed_follows_its_ready(ready, completed)

        async with read_from_earliest(
            broker, worker, tenant, REQUESTED, "entire_tenant"
        ) as events:
            requests = [(await events.next_event())[1]["payload"] for _ in range(2)]
    assert [request["id"] for request in requests] == [first_id, second_id]
    assert [line["fields"] for line in committed] == [
        {
            "message": READY_COMMITTED,
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": request["sequence"],
            "report_id": report_id,
            "replica": "worker-held-lease",
        }
        for request, report_id in zip(requests, [first_report, second_report], strict=True)
    ]
    assert await pod_platform.log_lines("worker-held-lease", READY_COMMITTED, count=2) == committed


async def _publish_request(
    broker: httpx.AsyncClient, token: str, tenant: str, user_id: str, event_id: str, report_id: str
) -> None:
    published = await broker.post(
        "/event-broker/v1/events",
        headers={"authorization": f"Bearer {token}"},
        json={
            "id": event_id,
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


def _assert_each_completed_follows_its_ready(
    ready: list[tuple[str, dict]], completed: list[tuple[str, dict]]
) -> None:
    """On the tenant's one partition, a report's completed event comes after its ready event."""
    (_, ready_1), (_, ready_2) = ready
    (_, completed_1), (_, completed_2) = completed
    sequences = [
        event["payload"]["sequence"] for event in (ready_1, completed_1, ready_2, completed_2)
    ]
    assert sequences == sorted(set(sequences)), sequences


def _without_source_line(error: str) -> str:
    """A database error without its line in PostgreSQL's own source, which differs by release."""
    match = re.fullmatch(r"(.*) at line \d+", error)
    assert match, error
    return match[1]
