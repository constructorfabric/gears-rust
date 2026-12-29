"""The broker and the api while flight-control is down, and once it is back.

Each reads its sign-in plugin from flight-control's registry at its first call, and publishes its
own documents there before it serves.
"""

from __future__ import annotations

import uuid
from datetime import datetime

import httpx

from .registry import OIDC_PLUGIN
from .stack import NO_KEEP_ALIVE

TOPIC = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"

UNAVAILABLE = "bearer token validation: authentication backend unavailable"
SELECTED = "Selected authn_resolver plugin instance"
PUBLICATION_RETRIED = "startup publication not admitted yet; retrying"


async def test_a_broker_answers_503_while_flight_control_is_down_and_recovers_once_it_returns(
    pod_platform,
):
    user = pod_platform.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    headers = {"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT}
    url = pod_platform.launch_broker("broker-in-outage")
    pod_platform.wait_until_ready("broker-in-outage", url)

    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as broker:
        with pod_platform.flight_control_down("flight-control-after-broker"):
            # The broker's first call, so it has no sign-in plugin yet.
            down = await broker.get("/event-broker/v1/topics", headers=headers)
            assert down.status_code == 503, down.text
            assert down.headers.get_list("retry-after") == ["5"]
            assert down.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
                "title": "Service Unavailable",
                "status": 503,
                "detail": "Service temporarily unavailable",
                "instance": "/event-broker/v1/topics",
                "trace_id": TRACE_ID,
                "context": {"retry_after_seconds": 5},
            }
            [warned] = await pod_platform.log_lines("broker-in-outage", UNAVAILABLE, count=1)
            assert warned["fields"] == {"message": UNAVAILABLE}
            alive = await broker.get("/healthz")
            assert alive.status_code == 200, alive.text
            assert alive.text == "ok"

        up = await broker.get("/event-broker/v1/topics", headers=headers)
    assert up.status_code == 200, up.text
    assert up.json() == {
        "items": [
            {
                "id": TOPIC,
                "description": "Expense report processing, every tenant",
                "retention": None,
            }
        ],
        "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
    }
    [selected] = await pod_platform.log_lines("broker-in-outage", SELECTED, count=1)
    assert selected["fields"] == {"message": SELECTED, "plugin_gts_id": OIDC_PLUGIN}
    assert datetime.fromisoformat(warned["timestamp"]) < datetime.fromisoformat(
        selected["timestamp"]
    )


async def test_an_api_answers_503_while_flight_control_is_down_and_recovers_once_it_returns(
    pod_platform, tmp_path
):
    user = pod_platform.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    headers = {"authorization": f"Bearer {user}", "traceparent": TRACE_PARENT}
    amounts = {"travel_cents": 12000, "meals_cents": 3500}
    url = pod_platform.launch_api("api-in-outage", tmp_path / "reports.db")
    pod_platform.wait_until_ready("api-in-outage", url)

    async with httpx.AsyncClient(
        base_url=url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
    ) as api:
        with pod_platform.flight_control_down("flight-control-after-api"):
            # The api's first call, so it has no sign-in plugin yet.
            down = await api.post("/reports/v1/reports", headers=headers, json=amounts)
            assert down.status_code == 503, down.text
            assert down.headers.get_list("retry-after") == ["5"]
            assert down.json() == {
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
                "title": "Service Unavailable",
                "status": 503,
                "detail": "Service temporarily unavailable",
                "instance": "/reports/v1/reports",
                "trace_id": TRACE_ID,
                "context": {"retry_after_seconds": 5},
            }
            [warned] = await pod_platform.log_lines("api-in-outage", UNAVAILABLE, count=1)
            assert warned["fields"] == {"message": UNAVAILABLE}

        up = await api.post("/reports/v1/reports", headers=headers, json=amounts)
    assert up.status_code == 202, up.text
    assert up.json() == {"report_id": up.json()["report_id"]}
    [selected] = await pod_platform.log_lines("api-in-outage", SELECTED, count=1)
    assert selected["fields"] == {"message": SELECTED, "plugin_gts_id": OIDC_PLUGIN}
    assert datetime.fromisoformat(warned["timestamp"]) < datetime.fromisoformat(
        selected["timestamp"]
    )


async def test_a_broker_started_while_flight_control_is_down_serves_once_it_returns(pod_platform):
    user = pod_platform.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    headers = {"authorization": f"Bearer {user}"}

    with pod_platform.flight_control_down("flight-control-after-broker-start"):
        url = pod_platform.launch_broker("broker-before-registry")
        await pod_platform.log_lines("broker-before-registry", PUBLICATION_RETRIED, count=1)
        async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as broker:
            starting = await broker.get("/event-broker/v1/topics", headers=headers)
            assert starting.status_code == 503, starting.text
            assert starting.headers.get_list("retry-after") == ["1"]
            assert starting.text == "starting"
            unready = await broker.get("/readyz")
            assert unready.status_code == 503, unready.text
            assert unready.json() == {
                "state": "starting",
                "ready": False,
                "unresolved_deps": ["application/preparation"],
            }

    pod_platform.wait_until_ready("broker-before-registry", url)

    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as broker:
        served = await broker.get("/event-broker/v1/topics", headers=headers)
    assert served.status_code == 200, served.text
    assert served.json() == {
        "items": [
            {
                "id": TOPIC,
                "description": "Expense report processing, every tenant",
                "retention": None,
            }
        ],
        "page_info": {"next_cursor": None, "prev_cursor": None, "limit": 25},
    }


async def test_an_api_started_while_flight_control_is_down_serves_once_it_returns(
    pod_platform, tmp_path
):
    user = pod_platform.identity_provider.employee_token(str(uuid.uuid4()), str(uuid.uuid4()))
    headers = {"authorization": f"Bearer {user}"}
    amounts = {"travel_cents": 12000, "meals_cents": 3500}

    with pod_platform.flight_control_down("flight-control-after-api-start"):
        url = pod_platform.launch_api("api-before-registry", tmp_path / "reports.db")
        await pod_platform.log_lines("api-before-registry", PUBLICATION_RETRIED, count=1)
        async with httpx.AsyncClient(
            base_url=url, timeout=10, trust_env=False, limits=NO_KEEP_ALIVE
        ) as api:
            for starting in [
                await api.post("/reports/v1/reports", headers=headers, json=amounts),
                await api.get("/reports/v1/sign-in"),
            ]:
                assert starting.status_code == 503, starting.text
                assert starting.headers.get_list("retry-after") == ["1"]
                assert starting.text == "starting"
            alive = await api.get("/healthz")
            assert alive.status_code == 200, alive.text
            assert alive.text == "ok"
            unready = await api.get("/readyz")
            assert unready.status_code == 503, unready.text
            assert unready.json() == {
                "state": "starting",
                "ready": False,
                "unresolved_deps": ["application/preparation"],
            }

    pod_platform.wait_until_ready("api-before-registry", url)

    async with httpx.AsyncClient(base_url=url, timeout=10, trust_env=False) as api:
        submitted = await api.post("/reports/v1/reports", headers=headers, json=amounts)
        assert submitted.status_code == 202, submitted.text
        assert isinstance(submitted.json()["report_id"], str), submitted.text
        assert submitted.json() == {"report_id": submitted.json()["report_id"]}
        sign_in = await api.get("/reports/v1/sign-in")
    assert sign_in.status_code == 200, sign_in.text
    assert sign_in.json() == {
        "url": "https://localhost:8443",
        "realm": "expense-reports",
        "client_id": "reports-web",
    }
