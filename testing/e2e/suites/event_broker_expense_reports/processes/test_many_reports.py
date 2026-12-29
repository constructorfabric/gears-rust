"""What the api answers about a user with 10,000 completed reports.

The rows are written to the database before the api starts; no worker runs.
"""

from __future__ import annotations

import sqlite3
import uuid
from contextlib import closing
from datetime import UTC, datetime, timedelta
from pathlib import Path

import httpx

REPORTS = 10_000
FIRST_COMPLETED_AT = datetime(2026, 12, 1, tzinfo=UTC)


async def test_a_count_over_ten_thousand_reports_is_exact(pod_platform, tmp_path):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    database = tmp_path / "reports.db"
    status, log = pod_platform.run_migrate_job("migrate-to-count", database)
    assert status == 0, log
    _write_reports(database, tenant, user_id)
    pod_platform.start_api("api-count", database)

    async with httpx.AsyncClient(base_url=pod_platform.api_url, timeout=10, trust_env=False) as api:
        response = await api.get(
            "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {user}"}
        )
    assert response.status_code == 200, response.text
    assert response.json() == {"completed_reports": 10_000}


async def test_a_first_page_of_ten_thousand_reports_holds_the_twenty_newest(pod_platform, tmp_path):
    tenant = str(uuid.uuid4())
    user_id = str(uuid.uuid4())
    user = pod_platform.identity_provider.employee_token(user_id, tenant)
    database = tmp_path / "reports.db"
    status, log = pod_platform.run_migrate_job("migrate-to-list", database)
    assert status == 0, log
    _write_reports(database, tenant, user_id)
    pod_platform.start_api("api-list", database)

    async with httpx.AsyncClient(base_url=pod_platform.api_url, timeout=10, trust_env=False) as api:
        response = await api.get("/reports/v1/reports", headers={"authorization": f"Bearer {user}"})
    assert response.status_code == 200, response.text
    assert isinstance(response.json()["as_of"], str), response.text
    assert response.json() == {
        "as_of": response.json()["as_of"],
        # Report 10,000 was completed 10,000 s after midnight, at 02:46:40.
        "items": [
            {
                "report_id": f"c1500000-0000-4000-8000-{number:012}",
                "travel_cents": number,
                "meals_cents": 500,
                "total_cents": number + 500,
                "completed_at": f"2026-12-01T02:46:{number - 9_960:02}Z",
            }
            for number in range(10_000, 9_980, -1)
        ],
        "next_before": "2026-12-01T02:46:21Z_c1500000-0000-4000-8000-000000009981",
    }


def _write_reports(database: Path, tenant: str, owner: str) -> None:
    """Reports 1 to 10,000 of `owner`, completed a second apart, as the worker writes them."""
    with closing(sqlite3.connect(database)) as connection, connection:
        connection.executemany(
            "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, "
            "total_cents, handled_by, completed_at) VALUES (?, ?, ?, ?, 500, ?, ?, ?)",
            [
                (
                    uuid.UUID(f"c1500000-0000-4000-8000-{number:012}").bytes,
                    uuid.UUID(tenant).bytes,
                    uuid.UUID(owner).bytes,
                    number,
                    number + 500,
                    "process-tests",
                    (FIRST_COMPLETED_AT + timedelta(seconds=number)).isoformat(),
                )
                for number in range(1, REPORTS + 1)
            ],
        )
