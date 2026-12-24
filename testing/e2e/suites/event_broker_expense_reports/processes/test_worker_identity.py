"""The worker's tokens at run time: it gets a new one before the broker refuses the old one."""

from __future__ import annotations

import asyncio
import uuid
from datetime import UTC, datetime, timedelta

import httpx

from .broker_events import read_from_earliest

REQUESTED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~"
READY = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~"
COMPLETED = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~"
REPORT_SUBJECT_TYPE = "gts.fabrikam.finance.reports.report.v1~"
ACTIVITY_SUBJECT_TYPE = "gts.fabrikam.finance.reports.activity.v1~"


async def test_a_worker_keeps_working_after_its_first_token_expires(pod_platform, tmp_path):
    tenant = pod_platform.unused_tenant()
    client_id = pod_platform.client_id(tenant)
    identity_provider = pod_platform.identity_provider
    identity_provider.set_token_lifetime(client_id, 3)
    user_id = str(uuid.uuid4())
    user = identity_provider.employee_token(user_id, tenant)
    url = pod_platform.start_worker(
        "worker-short-token",
        tmp_path / "reports.db",
        [tenant],
        {"REPLICA_ID": "worker-short-token"},
    )
    pod_platform.wait_until_ready("worker-short-token", url)
    # The token's 3 s, the 1 s the broker allows after them, and 1 s of rounding.
    first_token_refused_at = identity_provider.token_requests(client_id)[0] + timedelta(seconds=5)

    async with (
        httpx.AsyncClient(
            base_url=pod_platform.broker_url, timeout=10, trust_env=False
        ) as broker,
        read_from_earliest(broker, user, tenant, READY, "only_mine") as events,
    ):
        readies = []
        for number, not_before in [
            (1, datetime.now(UTC)),
            (2, first_token_refused_at),
            # A second ready event of report 2 would arrive before the one of report 3.
            (3, first_token_refused_at),
        ]:
            await asyncio.sleep(max(0, (not_before - datetime.now(UTC)).total_seconds()))
            report_id = f"f5900000-0000-4000-8000-00000000000{number}"
            published = await broker.post(
                "/event-broker/v1/events",
                headers={"authorization": f"Bearer {user}"},
                json={
                    "id": f"e5900000-0000-4000-8000-00000000000{number}",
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
            readies.append(payload)

        async with read_from_earliest(
            broker, user, tenant, COMPLETED, "entire_tenant"
        ) as completions:
            completed = [await completions.next_event() for _ in range(3)]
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
                        "partition": readies[0]["partition"],
                        "sequence": event["payload"]["sequence"],
                        "sequence_time": event["payload"]["sequence_time"],
                    },
                },
            )
            for _, event in completed
        ]
        # On the tenant's one partition each report's completed event follows its ready event. A
        # second one, of report 1 or 2, would shift the rest.
        sequences = [
            sequence
            for ready, (_, event) in zip(readies, completed, strict=True)
            for sequence in (ready["sequence"], event["payload"]["sequence"])
        ]
        assert sequences == sorted(set(sequences)), sequences

    committed = await pod_platform.log_lines(
        "worker-short-token", "report ready committed", count=3
    )
    assert [line["fields"] for line in committed] == [
        {
            "message": "report ready committed",
            "tenant": tenant,
            "owner": user_id,
            "event_type": READY,
            "sequence": line["fields"]["sequence"],
            "report_id": f"f5900000-0000-4000-8000-00000000000{number}",
            "replica": "worker-short-token",
        }
        for number, line in zip((1, 2, 3), committed, strict=True)
    ]
    assert len(identity_provider.token_requests(client_id)) >= 2
