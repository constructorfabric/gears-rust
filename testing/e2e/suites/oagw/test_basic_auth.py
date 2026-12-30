"""E2E tests for the HTTP Basic auth plugin (#6484)."""
import base64

import httpx
import pytest

from .helpers import (
    BASIC_AUTH_PLUGIN_ID,
    assert_problem,
    create_route,
    create_upstream,
    create_upstream_raw,
    unique_alias,
    update_upstream_raw,
)

_SCENARIO = "positive-9.3-basic-auth-injection"


def _basic_auth(**config) -> dict:
    base = {
        "username_ref": "cred://test-basic-username",
        "password_ref": "cred://test-basic-password",
    }
    base.update(config)
    return {
        "type": BASIC_AUTH_PLUGIN_ID,
        "sharing": "private",
        "config": {k: v for k, v in base.items() if v is not None},
    }


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_basic_auth_injects_credentials(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 9.3: the upstream receives the stored pair, base64-encoded as
    UTF-8, in place of the client's own gateway token. The password holds a
    colon and a non-ASCII character."""
    _ = mock_upstream
    alias = unique_alias("auth-basic")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=alias, auth=_basic_auth(),
        ))
        await create_route(
            client, oagw_base_url, oagw_headers, upstream["id"], ["POST"], "/echo",
        )
        resp = await client.post(
            f"{oagw_base_url}/oagw/v1/proxy/{alias}/echo",
            headers={**oagw_headers, "content-type": "application/json"},
            json={"test": True},
        )
        assert resp.status_code == 200, f"Expected 200, got {resp.status_code}: {resp.text[:500]}"
        assert resp.headers.get("x-oagw-error-source") == "upstream"
        scheme, _, encoded = resp.json()["headers"]["authorization"].partition(" ")
        assert scheme == "Basic"
        assert base64.b64decode(encoded, validate=True).decode() == "e2e-user:e2e:pass-£"


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.parametrize(
    ("config", "category", "field"),
    [
        pytest.param(
            {"username_ref": None}, "invalid_argument", "auth.config.username_ref",
            id="no-username",
        ),
        pytest.param(
            {"password_ref": None}, "invalid_argument", "auth.config.password_ref",
            id="no-password",
        ),
        pytest.param(
            {"password_ref": "cred://e2e/basic"}, "invalid_argument", "auth.config.password_ref",
            id="malformed-ref",
        ),
        pytest.param(
            {"password_ref": "cred://e2e-basic-missing"}, "failed_precondition",
            "auth.config.password_ref", id="unreachable-ref",
        ),
    ],
)
@pytest.mark.asyncio
async def test_basic_auth_invalid_config_rejected_on_write(
    oagw_base_url, oagw_headers, mock_upstream_url, cleanup, config, category, field,
):
    """A missing, malformed or unreachable reference is a 400 that names the
    config key and does not repeat the reference."""
    async with httpx.AsyncClient(timeout=10.0) as client:
        resp = await create_upstream_raw(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=unique_alias("auth-basic-bad"), auth=_basic_auth(**config),
        )
        if resp.status_code < 300:
            cleanup.upstream(oagw_headers, resp.json())
        context = assert_problem(resp, 400, esrc=None, category=category)["context"]
        if category == "invalid_argument":
            named = [v["field"] for v in context["field_violations"]]
        else:
            named = [v["subject"] for v in context["violations"]]
        assert named == [field], resp.text[:500]
        for ref in ("e2e/basic", "e2e-basic-missing"):
            assert ref not in resp.text, resp.text[:500]


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.asyncio
async def test_basic_auth_invalid_config_rejected_on_update(
    oagw_base_url, oagw_headers, mock_upstream_url, cleanup,
):
    """An update gets the same checks as a create."""
    alias = unique_alias("auth-basic-put")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=alias, auth=_basic_auth(),
        ))
        resp = await update_upstream_raw(
            client, oagw_base_url, oagw_headers, upstream["id"], mock_upstream_url,
            alias=alias, auth=_basic_auth(password_ref=None),
        )
        context = assert_problem(resp, 400, esrc=None, category="invalid_argument")["context"]
        named = [(v["field"], v["reason"]) for v in context["field_violations"]]
        assert named == [("auth.config.password_ref", "REQUIRED")], resp.text[:500]


@pytest.mark.scenario(_SCENARIO)
@pytest.mark.parametrize(
    "config",
    [
        pytest.param({"username_ref": "cred://test-basic-username-colon"}, id="username-colon"),
        pytest.param({"password_ref": "cred://test-basic-password-newline"}, id="password-newline"),
    ],
)
@pytest.mark.asyncio
async def test_basic_auth_unusable_secret_stops_the_request(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup, config,
):
    """A secret Basic auth cannot carry passes the write, then fails each
    request with a 500 that does not repeat it. The upstream gets nothing."""
    _ = mock_upstream
    alias = unique_alias("auth-basic-unusable")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=alias, auth=_basic_auth(**config),
        ))
        await create_route(
            client, oagw_base_url, oagw_headers, upstream["id"], ["GET"], "/flaky",
        )
        # The mock counts every call to /flaky/{key}/0.
        resp = await client.get(
            f"{oagw_base_url}/oagw/v1/proxy/{alias}/flaky/{alias}/0", headers=oagw_headers,
        )
        assert_problem(resp, 500, category="internal")
        assert "hush" not in resp.text, resp.text[:500]
        counted = await client.get(f"{mock_upstream_url}/counters/flaky:{alias}")
        counted.raise_for_status()
        assert counted.json()["count"] == 0
