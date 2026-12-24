"""What the api answers about a user with 10,000 completed reports.

The rows are written to the database before the api starts; no worker serves their tenant.
"""

from __future__ import annotations

import uuid

import httpx
import pytest

REPORTS = 10_000


@pytest.fixture(scope="module")
def many_reports(pod_platform):
    """The URL of an api, and the token of a user who owns every report of the tenant.

    Reports 1 to 10,000, completed a second apart, as the worker writes them. They are written
    once, since the tests only read.
    """
    tenant, user_id = str(uuid.uuid4()), str(uuid.uuid4())
    database = pod_platform.database("reports")
    written = database.execute(
        "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, "
        "total_cents, handled_by, completed_at) "
        "SELECT CAST('c1500000-0000-4000-8000-' || lpad(CAST(number AS text), 12, '0') AS uuid), "
        f"'{tenant}', '{user_id}', number, 500, number + 500, 'process-tests', "
        "TIMESTAMPTZ '2026-12-01T00:00:00Z' + number * INTERVAL '1 second' "
        f"FROM generate_series(1, {REPORTS}) AS number"
    )
    assert written == REPORTS
    # The policy bounds the page by owner too, so only a row of the same owner checks the tenant.
    # It is the newest, so a page without the tenant filter would start with it.
    written = database.execute(
        "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, "
        "total_cents, handled_by, completed_at) "
        f"VALUES ('c1500000-0000-4000-8000-000000010001', '{uuid.uuid4()}', '{user_id}', "
        "10001, 500, 10501, 'process-tests', "
        "TIMESTAMPTZ '2026-12-01T00:00:00Z' + 10001 * INTERVAL '1 second')"
    )
    assert written == 1
    url = pod_platform.launch_api("api-many-reports")
    pod_platform.wait_until_ready("api-many-reports", url)
    return url, pod_platform.identity_provider.employee_token(user_id, tenant)


async def test_a_count_over_ten_thousand_reports_is_exact(many_reports):
    url, user = many_reports

    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api:
        response = await api.get(
            "/reports/v1/tenant-activity", headers={"authorization": f"Bearer {user}"}
        )
    assert response.status_code == 200, response.text
    assert response.json() == {"completed_reports": 10_000}


async def test_a_first_page_of_ten_thousand_reports_holds_the_twenty_newest(many_reports):
    url, user = many_reports

    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api:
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
