"""What the api answers from the reports the worker stored.

A user reads her own reports, one or a page at a time, and how many reports her tenant completed.
Nobody reads another user's report. A worker, and a caller whose tenant is the nil UUID, read
nothing.
"""

from __future__ import annotations

import uuid
from datetime import UTC, datetime

import httpx

from .feed import wait_until_ready
from .stack import WORKER_REPLICA_ID

NIL_TENANT = "00000000-0000-0000-0000-000000000000"
MISSING_REPORT = "c0ffee00-0000-4000-8000-000000000001"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_another_users_report_is_answered_like_a_missing_one(stack, tenant, other_tenant):
    owner_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    owner = stack.identity_provider.employee_token(owner_id, tenant)
    colleague = stack.identity_provider.employee_token(colleague_id, tenant)
    outsider = stack.identity_provider.employee_token(outsider_id, other_tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    owner_without_tenant = stack.identity_provider.employee_token(owner_id, NIL_TENANT)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        submitted = await api.post(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
            json={"travel_cents": 12000, "meals_cents": 3500},
        )
        assert submitted.status_code == 202, submitted.text
        report_id = submitted.json()["report_id"]
        assert submitted.json() == {"report_id": report_id}
        await wait_until_ready(api, owner, report_id)

        rows = stack.report_rows(tenant, other_tenant)
        assert len(rows) == 1, rows
        stored_completed_at = rows[0]["completed_at"]
        assert rows == [
            {
                "report_id": report_id,
                "tenant_id": tenant,
                "owner_id": owner_id,
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": WORKER_REPLICA_ID,
                "completed_at": stored_completed_at,
            }
        ]
        # The row holds UTC as `+00:00`; the api writes it as `Z`.
        assert stored_completed_at.endswith("+00:00")
        completed_at = stored_completed_at.removesuffix("+00:00") + "Z"

        # The owner reads her report.
        response = await api.get(
            f"/reports/v1/reports/{report_id}",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "report_id": report_id,
            "travel_cents": 12000,
            "meals_cents": 3500,
            "total_cents": 15500,
            "completed_at": completed_at,
        }

        # A colleague, in the same tenant, reads it.
        response = await api.get(
            f"/reports/v1/reports/{report_id}",
            headers={"authorization": f"Bearer {colleague}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 404, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": "report not found",
            "instance": f"/reports/v1/reports/{report_id}",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "resource_name": "report",
            },
        }

        # A user of another tenant reads it.
        response = await api.get(
            f"/reports/v1/reports/{report_id}",
            headers={"authorization": f"Bearer {outsider}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 404, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": "report not found",
            "instance": f"/reports/v1/reports/{report_id}",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "resource_name": "report",
            },
        }

        # The owner reads an id no report has: the same answer, but for the path.
        response = await api.get(
            f"/reports/v1/reports/{MISSING_REPORT}",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 404, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": "report not found",
            "instance": f"/reports/v1/reports/{MISSING_REPORT}",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "resource_name": "report",
            },
        }

        # The tenant's worker reads the report.
        response = await api.get(
            f"/reports/v1/reports/{report_id}",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": f"/reports/v1/reports/{report_id}",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "the policy does not let the caller read this report",
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
            },
        }

        # The owner, with the nil UUID as her tenant, is refused at authentication.
        response = await api.get(
            f"/reports/v1/reports/{report_id}",
            headers={
                "authorization": f"Bearer {owner_without_tenant}",
                "traceparent": TRACE_PARENT,
            },
        )
        assert response.status_code == 401, response.text
        assert response.headers.get_list("www-authenticate") == ['Bearer error="invalid_token"']
        assert "cache-control" not in response.headers
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": f"/reports/v1/reports/{report_id}",
            "trace_id": TRACE_ID,
            "context": {"reason": "AUTHN_FAILED"},
        }

        # An id that is not a UUID: the answer repeats it only as the request's own path.
        response = await api.get(
            "/reports/v1/reports/x7314159",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 400, response.text
        assert response.text.count("7314159") == 1
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": "/reports/v1/reports/x7314159",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "field_violations": [
                    {
                        "field": "report_id",
                        "description": "report_id must be a UUID",
                        "reason": "INVALID_FORMAT",
                    }
                ],
            },
        }

    # The api logs each 404 with the caller and the id asked for, and the one read it answered.
    not_found = await stack.api_log_records(
        "report not found for the caller", tenant, other_tenant, count=3
    )
    assert not_found == [
        {
            "message": "report not found for the caller",
            "tenant": tenant,
            "owner": colleague_id,
            "report_id": report_id,
        },
        {
            "message": "report not found for the caller",
            "tenant": other_tenant,
            "owner": outsider_id,
            "report_id": report_id,
        },
        {
            "message": "report not found for the caller",
            "tenant": tenant,
            "owner": owner_id,
            "report_id": MISSING_REPORT,
        },
    ]
    assert await stack.api_log_records("report read", tenant, other_tenant, count=1) == [
        {"message": "report read", "tenant": tenant, "owner": owner_id, "report_id": report_id},
    ]


async def test_the_list_holds_only_the_callers_reports_newest_first_a_page_at_a_time(
    stack, tenant, other_tenant
):
    owner_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    owner = stack.identity_provider.employee_token(owner_id, tenant)
    colleague = stack.identity_provider.employee_token(colleague_id, tenant)
    outsider = stack.identity_provider.employee_token(outsider_id, other_tenant)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        # Each report is completed before the next is submitted, so they complete in this order.
        items = []
        for submitter, travel_cents, total_cents in [
            (colleague, 1100, 1600),
            (outsider, 1200, 1700),
            (owner, 1300, 1800),
            (owner, 1400, 1900),
            (owner, 1500, 2000),
        ]:
            submitted = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {submitter}", "traceparent": TRACE_PARENT},
                json={"travel_cents": travel_cents, "meals_cents": 500},
            )
            assert submitted.status_code == 202, submitted.text
            report_id = submitted.json()["report_id"]
            assert submitted.json() == {"report_id": report_id}
            await wait_until_ready(api, submitter, report_id)

            read = await api.get(
                f"/reports/v1/reports/{report_id}",
                headers={"authorization": f"Bearer {submitter}", "traceparent": TRACE_PARENT},
            )
            assert read.status_code == 200, read.text
            item = {
                "report_id": report_id,
                "travel_cents": travel_cents,
                "meals_cents": 500,
                "total_cents": total_cents,
                "completed_at": read.json()["completed_at"],
            }
            assert read.json() == item
            items.append(item)
        colleagues, outsiders, owners_first, owners_second, owners_third = items
        assert len(stack.report_rows(tenant, other_tenant)) == 5

        # The owner's first page: her two newest, and a cursor to the rest.
        before = datetime.now(UTC)
        response = await api.get(
            "/reports/v1/reports?limit=2",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        after = datetime.now(UTC)
        assert response.status_code == 200, response.text
        as_of = response.json()["as_of"]
        cursor = f"{owners_second['completed_at']}_{owners_second['report_id']}"
        assert response.json() == {
            "as_of": as_of, "items": [owners_third, owners_second], "next_before": cursor
        }
        # `as_of` is the time of the request, in milliseconds.
        assert as_of == utc_milliseconds(datetime.fromisoformat(as_of))
        assert utc_milliseconds(before) <= as_of <= utc_milliseconds(after)

        # Her second page, from that cursor, is the last.
        response = await api.get(
            f"/reports/v1/reports?limit=2&before={cursor}",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "as_of": response.json()["as_of"], "items": [owners_first], "next_before": None
        }

        # Without a limit she gets all three.
        response = await api.get(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "as_of": response.json()["as_of"],
            "items": [owners_third, owners_second, owners_first],
            "next_before": None,
        }

        # A page that is exactly full has no cursor.
        response = await api.get(
            "/reports/v1/reports?limit=3",
            headers={"authorization": f"Bearer {owner}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "as_of": response.json()["as_of"],
            "items": [owners_third, owners_second, owners_first],
            "next_before": None,
        }

        # The colleague lists her one report.
        response = await api.get(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {colleague}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "as_of": response.json()["as_of"], "items": [colleagues], "next_before": None
        }

        # The user of the other tenant lists her one report.
        response = await api.get(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {outsider}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {
            "as_of": response.json()["as_of"], "items": [outsiders], "next_before": None
        }

    # The api logs each page with its number of reports.
    listed = await stack.api_log_records(
        "reports listed for the page", tenant, other_tenant, count=6
    )
    assert listed == [
        {"message": "reports listed for the page", "tenant": tenant, "owner": owner_id, "count": 2},
        {"message": "reports listed for the page", "tenant": tenant, "owner": owner_id, "count": 1},
        {"message": "reports listed for the page", "tenant": tenant, "owner": owner_id, "count": 3},
        {"message": "reports listed for the page", "tenant": tenant, "owner": owner_id, "count": 3},
        {
            "message": "reports listed for the page",
            "tenant": tenant,
            "owner": colleague_id,
            "count": 1,
        },
        {
            "message": "reports listed for the page",
            "tenant": other_tenant,
            "owner": outsider_id,
            "count": 1,
        },
    ]


async def test_a_list_by_a_worker_a_nil_caller_or_with_a_bad_query_is_refused(stack, tenant):
    user_id = str(uuid.uuid4())
    user = stack.identity_provider.employee_token(user_id, tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    user_without_tenant = stack.identity_provider.employee_token(user_id, NIL_TENANT)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        # The tenant's worker lists.
        response = await api.get(
            "/reports/v1/reports",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "reason": "the policy does not let the caller list her reports",
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
            },
        }

        # The user, with the nil UUID as her tenant, is refused at authentication.
        response = await api.get(
            "/reports/v1/reports",
            headers={
                "authorization": f"Bearer {user_without_tenant}",
                "traceparent": TRACE_PARENT,
            },
        )
        assert response.status_code == 401, response.text
        assert response.headers.get_list("www-authenticate") == ['Bearer error="invalid_token"']
        assert "cache-control" not in response.headers
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {"reason": "AUTHN_FAILED"},
        }

        # A limit below the range.
        response = await api.get(
            "/reports/v1/reports?limit=0",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 400, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "field_violations": [
                    {
                        "field": "limit",
                        "description": "limit must be from 1 to 20",
                        "reason": "OUT_OF_RANGE",
                    }
                ],
            },
        }

        # A limit above the range.
        response = await api.get(
            "/reports/v1/reports?limit=21",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 400, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "field_violations": [
                    {
                        "field": "limit",
                        "description": "limit must be from 1 to 20",
                        "reason": "OUT_OF_RANGE",
                    }
                ],
            },
        }

        # A limit that is not a number: the answer does not repeat it.
        response = await api.get(
            "/reports/v1/reports?limit=x7314159",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 400, response.text
        assert "7314159" not in response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "field_violations": [
                    {
                        "field": "limit",
                        "description": "limit must be a whole number",
                        "reason": "INVALID_FORMAT",
                    }
                ],
            },
        }

        # A cursor the api never issued: the answer does not repeat it.
        response = await api.get(
            "/reports/v1/reports?before=X73141599",
            headers={"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 400, response.text
        assert "7314159" not in response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": "/reports/v1/reports",
            "trace_id": TRACE_ID,
            "context": {
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
                "field_violations": [
                    {
                        "field": "before",
                        "description": "before is not a cursor this service issued",
                        "reason": "INVALID_FORMAT",
                    }
                ],
            },
        }


async def test_a_count_is_the_tenants_and_is_refused_to_a_worker_or_a_nil_caller(
    stack, tenant, other_tenant
):
    owner_id = str(uuid.uuid4())
    colleague_id = str(uuid.uuid4())
    outsider_id = str(uuid.uuid4())
    owner = stack.identity_provider.employee_token(owner_id, tenant)
    colleague = stack.identity_provider.employee_token(colleague_id, tenant)
    outsider = stack.identity_provider.employee_token(outsider_id, other_tenant)
    worker = stack.identity_provider.worker_token(str(uuid.uuid4()), tenant)
    owner_without_tenant = stack.identity_provider.employee_token(owner_id, NIL_TENANT)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        # The owner completes two reports in one tenant, the outsider one in the other.
        for submitter, travel_cents in [(owner, 1100), (owner, 1200), (outsider, 1300)]:
            submitted = await api.post(
                "/reports/v1/reports",
                headers={"authorization": f"Bearer {submitter}", "traceparent": TRACE_PARENT},
                json={"travel_cents": travel_cents, "meals_cents": 500},
            )
            assert submitted.status_code == 202, submitted.text
            report_id = submitted.json()["report_id"]
            assert submitted.json() == {"report_id": report_id}
            await wait_until_ready(api, submitter, report_id)

        # A colleague, who submitted none, counts the tenant's.
        response = await api.get(
            "/reports/v1/tenant-activity",
            headers={"authorization": f"Bearer {colleague}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {"completed_reports": 2}

        # The user of the other tenant counts hers.
        response = await api.get(
            "/reports/v1/tenant-activity",
            headers={"authorization": f"Bearer {outsider}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 200, response.text
        assert response.json() == {"completed_reports": 1}

        # The tenant's worker counts.
        response = await api.get(
            "/reports/v1/tenant-activity",
            headers={"authorization": f"Bearer {worker}", "traceparent": TRACE_PARENT},
        )
        assert response.status_code == 403, response.text
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/reports/v1/tenant-activity",
            "trace_id": TRACE_ID,
            "context": {
                "reason": (
                    "the policy does not let the caller count her tenant's completed reports"
                ),
                "resource_type": "gts.fabrikam.finance.reports.report.v1~",
            },
        }

        # The owner, with the nil UUID as her tenant, is refused at authentication.
        response = await api.get(
            "/reports/v1/tenant-activity",
            headers={
                "authorization": f"Bearer {owner_without_tenant}",
                "traceparent": TRACE_PARENT,
            },
        )
        assert response.status_code == 401, response.text
        assert response.headers.get_list("www-authenticate") == ['Bearer error="invalid_token"']
        assert "cache-control" not in response.headers
        assert response.json() == {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": "/reports/v1/tenant-activity",
            "trace_id": TRACE_ID,
            "context": {"reason": "AUTHN_FAILED"},
        }

    # The api logs each count it answered.
    counted = await stack.api_log_records("tenant activity read", tenant, other_tenant, count=2)
    assert counted == [
        {"message": "tenant activity read", "tenant": tenant, "owner": colleague_id, "count": 2},
        {
            "message": "tenant activity read",
            "tenant": other_tenant,
            "owner": outsider_id,
            "count": 1,
        },
    ]


def utc_milliseconds(at: datetime) -> str:
    return at.astimezone(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")
