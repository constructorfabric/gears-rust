"""The page's two files, which the api serves before any user signed in."""

from __future__ import annotations

import time
import uuid

import httpx

INDEX = b'<!doctype html><title>page fixture</title><script src="/app.js"></script>'
APP_JS = b'document.title = "page fixture";'

# An error body names the trace of the request it answers.
TRACE_ID = "4bf92f3577b34da6a3ce929d0e0e4736"
TRACE_PARENT = f"00-{TRACE_ID}-00f067aa0ba902b7-01"


async def test_the_page_files_are_served_without_a_token(stack):
    (stack.page_folder / "index.html").write_bytes(INDEX)
    (stack.page_folder / "app.js").write_bytes(APP_JS)
    user_id, tenant = str(uuid.uuid4()), str(uuid.uuid4())
    good = stack.identity_provider.employee_token(user_id, tenant)
    # Past the 60 s the processes allow for clock differences.
    expired = stack.identity_provider.employee_token(user_id, tenant, exp=int(time.time()) - 600)

    async with httpx.AsyncClient(base_url=stack.api_url, timeout=10, trust_env=False) as api:
        for headers in [
            {},
            {"authorization": f"Bearer {good}"},
            {"authorization": f"Bearer {expired}"},
        ]:
            index = await api.get("/", headers=headers)
            assert index.status_code == 200, index.text
            assert index.headers.get_list("content-type") == ["text/html; charset=utf-8"]
            assert index.content == INDEX

            app_js = await api.get("/app.js", headers=headers)
            assert app_js.status_code == 200, app_js.text
            assert app_js.headers.get_list("content-type") == ["text/javascript; charset=utf-8"]
            assert app_js.content == APP_JS

        # The api's own routes still ask for a token.
        response = await api.get(
            "/reports/v1/tenant-activity", headers={"traceparent": TRACE_PARENT}
        )
    assert response.status_code == 401, response.text
    assert response.headers.get_list("www-authenticate") == ['Bearer realm="api"']
    assert "cache-control" not in response.headers
    assert response.json() == {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
        "title": "Unauthenticated",
        "status": 401,
        "detail": "Authentication required",
        "instance": "/reports/v1/tenant-activity",
        "trace_id": TRACE_ID,
        "context": {"reason": "MISSING_BEARER"},
    }
