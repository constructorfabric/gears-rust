"""E2E tests for OAGW Management API lifecycle (upstream + route CRUD).

The in-memory repositories echo their input on create, so every create is
checked again through a read (GET or list) to prove it was stored.
"""
import asyncio
import uuid

import httpx
import pytest

from .helpers import (
    GRPC_PROTOCOL_ID,
    HTTP_PROTOCOL_ID,
    NOOP_AUTH_PLUGIN_ID,
    REQUEST_ID_TRANSFORM_PLUGIN_ID,
    REQUIRED_HEADERS_GUARD_PLUGIN_ID,
    ROUTE_SCHEMA,
    UPSTREAM_SCHEMA,
    assert_problem,
    assert_problem_body,
    create_route,
    create_route_raw,
    create_upstream,
    create_upstream_raw,
    delete_upstream,
    err_type,
    list_all,
    traced,
    unique_alias,
    update_upstream_raw,
)


def _unique_host() -> str:
    return f"mgmt-{uuid.uuid4().hex[:8]}.example.com"


async def _get(client, base, headers, collection, rid):
    return await client.get(f"{base}/oagw/v1/{collection}/{rid}", headers=headers)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("port", "alias_suffix"),
    [
        # The standard port is left out of the alias.
        pytest.param(443, "", id="standard-port", marks=pytest.mark.scenario(
            "positive-2.1-create-minimal-http-upstream")),
        # A non-standard port is kept.
        pytest.param(8443, ":8443", id="non-standard-port", marks=pytest.mark.scenario(
            "positive-2.2-alias-auto-generation-non-standard-port")),
    ],
)
async def test_create_minimal_upstream_returns_201(
    port, alias_suffix, oagw_base_url, oagw_headers, mock_upstream, cleanup,
):
    """A minimal create (server + protocol only) defaults `enabled` and derives the alias."""
    _ = mock_upstream
    host = _unique_host()
    async with httpx.AsyncClient(timeout=10.0) as client:
        resp = await client.post(
            f"{oagw_base_url}/oagw/v1/upstreams",
            headers=oagw_headers,
            json={
                "server": {"endpoints": [{"scheme": "https", "host": host, "port": port}]},
                "protocol": HTTP_PROTOCOL_ID,
            },
        )
        assert resp.status_code == 201, resp.text[:500]
        created = cleanup.upstream(oagw_headers, resp.json())
        assert created["id"].startswith(UPSTREAM_SCHEMA)
        assert created["enabled"] is True
        assert created["alias"] == f"{host}{alias_suffix}"

        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", created["id"])).json()
        assert stored["alias"] == created["alias"]
        assert stored["enabled"] is True


@pytest.mark.scenario("positive-2.1-create-minimal-http-upstream")
@pytest.mark.asyncio
@pytest.mark.parametrize(("scheme", "port"), [("http", 80), ("https", 443)])
async def test_omitted_port_defaults_per_scheme(
    scheme, port, oagw_base_url, oagw_headers, mock_upstream, cleanup,
):
    """An endpoint without a port gets its scheme's default, 80 for `http`
    and 443 for `https`, and is stored with it (#4979). The e2e config
    allows `http` upstreams.
    """
    _ = mock_upstream
    host = _unique_host()
    async with httpx.AsyncClient(timeout=10.0) as client:
        resp = await client.post(
            f"{oagw_base_url}/oagw/v1/upstreams",
            headers=oagw_headers,
            json={
                "server": {"endpoints": [{"scheme": scheme, "host": host}]},
                "protocol": HTTP_PROTOCOL_ID,
            },
        )
        assert resp.status_code == 201, resp.text[:500]
        created = cleanup.upstream(oagw_headers, resp.json())
        expected = [{"scheme": scheme, "host": host, "port": port}]
        assert created["server"]["endpoints"] == expected
        assert created["alias"] == host

        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", created["id"])).json()
        assert stored["server"]["endpoints"] == expected


@pytest.mark.asyncio
async def test_get_upstream_by_id(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """GET /oagw/v1/upstreams/{id} returns the stored upstream."""
    _ = mock_upstream
    alias = unique_alias("mgmt-get")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))

        resp = await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])
        assert resp.status_code == 200
        data = resp.json()
        assert data["id"] == upstream["id"]
        assert data["alias"] == alias
        assert data["server"]["endpoints"] == upstream["server"]["endpoints"]
        assert data["enabled"] is True


@pytest.mark.scenario("positive-2.12-list-upstreams-includes-disabled-resources")
@pytest.mark.asyncio
async def test_list_upstreams_includes_created(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenarios 2.12: the list includes created upstreams, disabled ones too."""
    _ = mock_upstream
    async with httpx.AsyncClient(timeout=10.0) as client:
        enabled = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=unique_alias("mgmt-list"),
        ))
        disabled = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=unique_alias("mgmt-list-off"), enabled=False,
        ))

        items = {u["id"]: u for u in await list_all(client, oagw_base_url, oagw_headers, "upstreams")}
        assert items[enabled["id"]]["enabled"] is True
        assert items[disabled["id"]]["enabled"] is False


@pytest.mark.scenario("positive-2.5-update-upstream")
@pytest.mark.asyncio
async def test_update_upstream_persists_changes(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 2.5: a PUT that changes mutable fields is reflected by GET."""
    _ = mock_upstream
    alias = unique_alias("mgmt-upd-ok")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias, tags=["v1"],
        ))
        resp = await update_upstream_raw(
            client, oagw_base_url, oagw_headers, upstream["id"], mock_upstream_url,
            alias=alias, tags=["v2"], enabled=False,
        )
        assert resp.status_code == 200, resp.text[:500]

        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])).json()
        assert stored["tags"] == ["v2"]
        assert stored["enabled"] is False


@pytest.mark.asyncio
async def test_update_upstream_alias_immutable(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """ADR-0010: the alias is immutable once set; a PUT changing it is a 400."""
    _ = mock_upstream
    alias = unique_alias("mgmt-upd")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        uid = upstream["id"]

        # Control: a PUT that keeps the alias is accepted.
        ok = await update_upstream_raw(
            client, oagw_base_url, oagw_headers, uid, mock_upstream_url, alias=alias, tags=["v2"],
        )
        assert ok.status_code == 200, ok.text[:500]

        bad = await update_upstream_raw(
            client, oagw_base_url, oagw_headers, uid, mock_upstream_url,
            alias=unique_alias("mgmt-upd-v2"),
        )
        assert_problem(bad, 400, esrc=None, detail_contains="alias cannot be changed")

        # The rejected PUT did not partially apply.
        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", uid)).json()
        assert stored["alias"] == alias
        assert stored["tags"] == ["v2"]


@pytest.mark.asyncio
async def test_update_hostname_upstream_to_ip_rejected(
    oagw_base_url, oagw_headers, mock_upstream, cleanup,
):
    """ADR-0010: moving a hostname upstream to an IP endpoint would orphan its derived alias."""
    _ = mock_upstream
    host = _unique_host()
    async with httpx.AsyncClient(timeout=10.0) as client:
        resp = await client.post(
            f"{oagw_base_url}/oagw/v1/upstreams",
            headers=oagw_headers,
            json={
                "server": {"endpoints": [{"scheme": "https", "host": host, "port": 443}]},
                "protocol": HTTP_PROTOCOL_ID,
            },
        )
        assert resp.status_code == 201, resp.text[:500]
        upstream = cleanup.upstream(oagw_headers, resp.json())

        bad = await client.put(
            f"{oagw_base_url}/oagw/v1/upstreams/{upstream['id']}",
            headers=oagw_headers,
            json={
                # A public address: a private one is refused by the SSRF check first.
                # The PUT is refused, so nothing connects to it.
                "server": {"endpoints": [{"scheme": "https", "host": "8.8.8.8", "port": 443}]},
                "protocol": HTTP_PROTOCOL_ID,
                # A PUT must carry `enabled` and `tags` or it is a 422 (M-03).
                "enabled": True,
                "tags": [],
            },
        )
        assert_problem(bad, 400, esrc=None, detail_contains="cannot change hostname-based endpoints to IP-based")

        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])).json()
        assert stored["alias"] == host
        assert stored["server"]["endpoints"][0]["host"] == host


@pytest.mark.scenario("negative-2.8-alias-uniqueness-enforced-per-tenant")
@pytest.mark.asyncio
async def test_duplicate_alias_rejected(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 2.8: a second upstream with the same alias in a tenant is rejected."""
    _ = mock_upstream
    alias = unique_alias("mgmt-dup")
    async with httpx.AsyncClient(timeout=10.0) as client:
        cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        resp = await create_upstream_raw(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        )
        if resp.status_code == 201:
            cleanup.upstream(oagw_headers, resp.json())
        assert_problem(resp, 409, esrc=None, category="already_exists")

        matching = [
            u for u in await list_all(client, oagw_base_url, oagw_headers, "upstreams")
            if u["alias"] == alias
        ]
        assert len(matching) == 1


@pytest.mark.asyncio
async def test_delete_upstream_returns_204(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """DELETE /oagw/v1/upstreams/{id} returns 204 and the resource is gone."""
    _ = mock_upstream
    alias = unique_alias("mgmt-del")
    async with httpx.AsyncClient(timeout=10.0) as client:
        # Registered so a failure before the DELETE still cleans up.
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        resp = await delete_upstream(client, oagw_base_url, oagw_headers, upstream["id"])
        assert resp.status_code == 204

        resp = await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])
        assert_problem(resp, 404, esrc=None, category="not_found")


def _assert_etag(resp) -> str:
    """The response's strong ETag, which is its body's quoted revision."""
    etag = resp.headers["etag"]
    assert etag == f'"{resp.json()["revision"]}"'
    return etag


@pytest.mark.asyncio
@pytest.mark.parametrize("collection", ["upstreams", "routes"])
async def test_conditional_writes(
    collection, oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """`If-Match` limits PUT and DELETE to the ETag the client read. A stale
    write is 412, a malformed header 400, and both change nothing; without
    the header a write is unconditional."""
    _ = mock_upstream
    alias = unique_alias("mgmt-etag")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        if collection == "upstreams":
            rid = upstream["id"]
            body = {"server": upstream["server"], "protocol": upstream["protocol"], "alias": alias}
        else:
            route = await create_route(
                client, oagw_base_url, oagw_headers, upstream["id"], ["GET"], "/v1/etag",
            )
            rid = route["id"]
            body = {"match": {"http": {"methods": ["GET"], "path": "/v1/etag"}}, "priority": 0}
        url = f"{oagw_base_url}/oagw/v1/{collection}/{rid}"

        async def put(tags, if_match=None):
            headers = oagw_headers if if_match is None else {**oagw_headers, "If-Match": if_match}
            return await client.put(url, headers=headers, json={**body, "tags": tags, "enabled": True})

        async def delete(if_match):
            return await client.delete(url, headers={**oagw_headers, "If-Match": if_match})

        first = _assert_etag(await client.get(url, headers=oagw_headers))
        resp = await put(["first"], first)
        assert resp.status_code == 200, resp.text[:500]
        second = _assert_etag(resp)
        assert second != first

        for value, status, category in [
            (first, 412, "failed_precondition"),
            (f"W/{second}", 412, "failed_precondition"),
            (second.strip('"'), 400, "invalid_argument"),
            (f"{first} {second}", 400, "invalid_argument"),
        ]:
            for resp in (await put(["lost"], value), await delete(value)):
                problem = assert_problem(resp, status, esrc=None, category=category)
                if status == 412:
                    violation = problem["context"]["violations"][0]
                    assert (violation["type"], violation["subject"]) == ("VERSION", "revision")
                else:
                    violation = problem["context"]["field_violations"][0]
                    assert violation["field"] == "If-Match"
                    assert violation["reason"] == "INVALID_IF_MATCH"
        stored = await client.get(url, headers=oagw_headers)
        assert _assert_etag(stored) == second
        assert stored.json()["tags"] == ["first"]

        resp = await put(["unconditional"])
        assert resp.status_code == 200, resp.text[:500]
        third = _assert_etag(resp)
        assert third not in (first, second)
        deleted = await delete(third)
        assert deleted.status_code == 204, deleted.text[:500]
        missing = await delete(third)
        assert missing.status_code == 404, missing.text[:500]


@pytest.mark.asyncio
async def test_concurrent_writes_with_one_etag_apply_once(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Of concurrent replaces with the same `If-Match` exactly one applies."""
    _ = mock_upstream
    alias = unique_alias("mgmt-race")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        responses = await asyncio.gather(*(
            update_upstream_raw(
                client, oagw_base_url, {**oagw_headers, "If-Match": f'"{upstream["revision"]}"'},
                upstream["id"], mock_upstream_url, alias=alias, tags=[f"writer-{n}"],
            )
            for n in range(8)
        ))
        won = [r for r in responses if r.status_code == 200]
        assert len(won) == 1, [r.status_code for r in responses]
        assert all(r.status_code == 412 for r in responses if r is not won[0])

        stored = await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])
        assert stored.json() == won[0].json()


@pytest.mark.scenario("positive-3.1-create-http-route-method-path")
# ---------------------------------------------------------------------------
# Route lifecycle
# ---------------------------------------------------------------------------

@pytest.mark.asyncio
async def test_create_route_returns_201(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 3.1: a created route is stored and routes proxy traffic."""
    _ = mock_upstream
    alias = unique_alias("mgmt-rte")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        route = await create_route(
            client, oagw_base_url, oagw_headers, upstream["id"], ["GET"], "/v1/models",
        )
        assert route["id"].startswith(ROUTE_SCHEMA)
        assert route["upstream_id"] == upstream["id"]
        assert route["match"]["http"]["methods"] == ["GET"]
        assert route["match"]["http"]["path"] == "/v1/models"

        stored = await _get(client, oagw_base_url, oagw_headers, "routes", route["id"])
        assert stored.status_code == 200
        assert stored.json()["match"] == route["match"]

        resp = await client.get(
            f"{oagw_base_url}/oagw/v1/proxy/{alias}/v1/models", headers=oagw_headers,
        )
        assert resp.status_code == 200
        assert resp.headers.get("x-oagw-error-source") == "upstream"


@pytest.mark.scenario("positive-2.7-delete-upstream-cascades-routes")
@pytest.mark.asyncio
async def test_delete_upstream_cascades_routes(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 2.7: deleting an upstream deletes its routes."""
    _ = mock_upstream
    alias = unique_alias("mgmt-cascade")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        uid = upstream["id"]
        route = await create_route(client, oagw_base_url, oagw_headers, uid, ["GET"], "/test")
        by_upstream = {"upstream_id": uid}
        before = await list_all(client, oagw_base_url, oagw_headers, "routes", **by_upstream)
        assert [r["id"] for r in before] == [route["id"]]

        resp = await delete_upstream(client, oagw_base_url, oagw_headers, uid)
        assert resp.status_code == 204

        resp = await _get(client, oagw_base_url, oagw_headers, "routes", route["id"])
        assert_problem(resp, 404, esrc=None, category="not_found")
        assert await list_all(client, oagw_base_url, oagw_headers, "routes", **by_upstream) == []


@pytest.mark.scenario("negative-3.11-overlapping-route-rejected-409")
@pytest.mark.asyncio
async def test_overlapping_route_rejected(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 3.11: an enabled route with the same path, priority and a shared
    method on the same upstream is a 409 that names the route resource."""
    _ = mock_upstream
    alias = unique_alias("mgmt-overlap")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url, alias=alias,
        ))
        uid = upstream["id"]
        first = await create_route(
            client, oagw_base_url, oagw_headers, uid, ["GET", "POST"], "/v1/models",
        )

        resp = await create_route_raw(
            client, oagw_base_url, oagw_headers, uid, ["POST", "PUT"], "/v1/models",
        )
        body = assert_problem(
            resp, 409, esrc=None,
            category="already_exists",
            resource_type=ROUTE_SCHEMA,
            detail_contains="route overlap",
        )
        # The detail names the upstream (its UUID), the path, the priority and
        # the shared method.
        upstream_uuid = uid.rsplit("~", 1)[-1]
        for part in (f"upstream '{upstream_uuid}'", "path '/v1/models'", "priority 0"):
            assert part in body["detail"], body["detail"]
        assert "method post" in body["detail"].lower(), body["detail"]
        by_upstream = {"upstream_id": uid}
        listed = await list_all(client, oagw_base_url, oagw_headers, "routes", **by_upstream)
        assert [r["id"] for r in listed] == [first["id"]]

        # No shared method, or another priority, on the same path is not an overlap.
        other_method = await create_route(
            client, oagw_base_url, oagw_headers, uid, ["DELETE"], "/v1/models",
        )
        other_priority = await create_route(
            client, oagw_base_url, oagw_headers, uid, ["POST"], "/v1/models", priority=1,
        )
        listed = await list_all(client, oagw_base_url, oagw_headers, "routes", **by_upstream)
        assert sorted(r["id"] for r in listed) == sorted(
            [first["id"], other_method["id"], other_priority["id"]],
        )


@pytest.mark.scenario("positive-2.9-tags-support-discovery-filtering")
# ---------------------------------------------------------------------------
# Tags
# ---------------------------------------------------------------------------

@pytest.mark.asyncio
async def test_create_upstream_with_tags(
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 2.9 (discovery half): tags are stored and returned by GET and list.

    The filtering half is not implemented (no tag filter exists).
    """
    _ = mock_upstream
    alias = unique_alias("mgmt-tags")
    async with httpx.AsyncClient(timeout=10.0) as client:
        upstream = cleanup.upstream(oagw_headers, await create_upstream(
            client, oagw_base_url, oagw_headers, mock_upstream_url,
            alias=alias, tags=["openai", "llm"],
        ))

        stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])).json()
        assert sorted(stored["tags"]) == ["llm", "openai"]

        listed = [
            u for u in await list_all(client, oagw_base_url, oagw_headers, "upstreams")
            if u["id"] == upstream["id"]
        ]
        assert len(listed) == 1 and sorted(listed[0]["tags"]) == ["llm", "openai"]


@pytest.mark.scenario("positive-2.9-tags-support-discovery-filtering")
@pytest.mark.asyncio
@pytest.mark.parametrize("param", ["$filter", "$orderby", "tags"])
@pytest.mark.parametrize(
    ("collection", "resource_type", "supported"),
    [
        ("upstreams", UPSTREAM_SCHEMA, "limit, offset"),
        ("routes", ROUTE_SCHEMA, "upstream_id, limit, offset"),
    ],
)
async def test_list_rejects_unsupported_query_parameters(
    param, collection, resource_type, supported, oagw_base_url, oagw_headers,
):
    """Scenario 2.9 (filter half): an unsupported list parameter is a 400, not a silent no-op."""
    async with httpx.AsyncClient(timeout=10.0) as client:
        resp = await client.get(
            f"{oagw_base_url}/oagw/v1/{collection}",
            headers=traced(oagw_headers),
            params={param: "llm"},
        )
        assert_problem_body(resp, {
            "type": err_type("invalid_argument"),
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "instance": f"/oagw/v1/{collection}",
            "context": {
                "field_violations": [{
                    "field": param,
                    "reason": "UNSUPPORTED_QUERY_PARAM",
                    "description": (
                        f"query parameter '{param}' is not supported; supported: {supported}"
                    ),
                }],
                "resource_type": resource_type,
            },
        })


# ---------------------------------------------------------------------------
# Field limits
# ---------------------------------------------------------------------------

_FIELD_LIMITS = "negative-2.14-field-limits-rejected-400"


def _limit_case(case_id, part, target, at_limit, over_limit, detail):
    return pytest.param(
        target, at_limit, over_limit, detail,
        id=case_id, marks=pytest.mark.scenario(_FIELD_LIMITS, part=part),
    )


def _http_match(path: str, **fields) -> dict:
    return {"http": {"methods": ["GET"], "path": path, **fields}}


def _grpc_match(service: str, method: str) -> dict:
    return {"grpc": {"service": service, "method": method}}


def _plugins(plugin_ref: str) -> dict:
    return {"items": [{"plugin_ref": plugin_ref}]}


def _assert_stored(stored, expected, field="body"):
    """The fields of ``expected`` are stored as sent; tags in any order, and
    fields the server adds (defaults such as ``sharing``) are ignored."""
    if isinstance(expected, dict):
        for key, value in expected.items():
            _assert_stored(stored[key], value, f"{field}.{key}")
    elif field.endswith(".tags"):
        assert sorted(stored) == sorted(expected), field
    elif isinstance(expected, list) and expected and isinstance(expected[0], dict):
        assert len(stored) == len(expected), field
        for i, (s, e) in enumerate(zip(stored, expected)):
            _assert_stored(s, e, f"{field}[{i}]")
    else:
        assert stored == expected, field


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("target", "at_limit", "over_limit", "detail"),
    [
        _limit_case(
            "65-tags", "A", "upstream",
            {"tags": [f"t{i}" for i in range(64)]}, {"tags": [f"t{i}" for i in range(65)]},
            "at most 64 tags are allowed, got 65",
        ),
        _limit_case(
            "129-byte-tag", "A", "upstream",
            {"tags": ["a" * 128]}, {"tags": ["a" * 129]},
            "tags[0] must not exceed 128 bytes, got 129",
        ),
        _limit_case(
            "control-character-tag", "A", "upstream",
            {"tags": ["a-b"]}, {"tags": ["a\tb"]},
            "tags[0] must not contain control characters",
        ),
        # Bytes, not characters: both paths are 1025 characters.
        _limit_case(
            "2049-byte-path", "B", "route",
            {"match": _http_match("/" + "\u00e9" * 1023 + "a")},
            {"match": _http_match("/" + "\u00e9" * 1024)},
            "match.http.path must not exceed 2048 bytes, got 2049",
        ),
        _limit_case(
            "257-byte-grpc-service", "B", "grpc-route",
            {"match": _grpc_match("s" * 256, "Get")}, {"match": _grpc_match("s" * 257, "Get")},
            "match.grpc.service must not exceed 256 bytes, got 257",
        ),
        _limit_case(
            "257-byte-grpc-method", "B", "grpc-route",
            {"match": _grpc_match("pkg.Service", "m" * 256)},
            {"match": _grpc_match("pkg.Service", "m" * 257)},
            "match.grpc.method must not exceed 256 bytes, got 257",
        ),
        _limit_case(
            "65-query-parameters", "B", "route",
            {"match": _http_match("/q", query_allowlist=[f"q{i}" for i in range(64)])},
            {"match": _http_match("/q", query_allowlist=[f"q{i}" for i in range(65)])},
            "match.http.query_allowlist allows at most 64 parameters, got 65",
        ),
        _limit_case(
            "129-byte-query-parameter", "B", "route",
            {"match": _http_match("/q", query_allowlist=["\u00e9" * 64])},
            {"match": _http_match("/q", query_allowlist=["\u00e9" * 64 + "a"])},
            "match.http.query_allowlist[0] must not exceed 128 bytes, got 129",
        ),
        _limit_case(
            "257-byte-protocol", "C", "upstream",
            {"protocol": "p" * 256}, {"protocol": "p" * 257},
            "protocol must not exceed 256 bytes, got 257",
        ),
        # Plugin ids must name an implemented plugin, and none is 256 bytes
        # long: the accepted value is a real id.
        _limit_case(
            "257-byte-auth-type", "C", "upstream",
            {"auth": {"type": NOOP_AUTH_PLUGIN_ID}}, {"auth": {"type": "a" * 257}},
            "auth.type must not exceed 256 bytes, got 257",
        ),
        _limit_case(
            "control-character-upstream-plugin-ref", "C", "upstream",
            {"plugins": _plugins(REQUEST_ID_TRANSFORM_PLUGIN_ID)}, {"plugins": _plugins("p\u0000")},
            "plugins.items[0].plugin_ref must not contain control characters",
        ),
        _limit_case(
            "257-byte-route-plugin-ref", "C", "route",
            {"match": _http_match("/p"), "plugins": _plugins(REQUIRED_HEADERS_GUARD_PLUGIN_ID)},
            {"match": _http_match("/p"), "plugins": _plugins("p" * 257)},
            "plugins.items[0].plugin_ref must not exceed 256 bytes, got 257",
        ),
    ],
)
async def test_field_limits_rejected(
    target, at_limit, over_limit, detail,
    oagw_base_url, oagw_headers, mock_upstream_url, mock_upstream, cleanup,
):
    """Scenario 2.14: a value one past a stored-field limit is a 400 and is not
    stored; the value at the limit is accepted."""
    _ = mock_upstream
    async with httpx.AsyncClient(timeout=10.0) as client:
        if target == "upstream":
            over_alias = unique_alias("mgmt-limit")
            resp = await create_upstream_raw(
                client, oagw_base_url, oagw_headers, mock_upstream_url,
                alias=over_alias, **over_limit,
            )
            if resp.status_code == 201:
                cleanup.upstream(oagw_headers, resp.json())
            assert_problem(
                resp, 400, esrc=None, category="invalid_argument", detail_contains=detail,
            )
            upstreams = await list_all(client, oagw_base_url, oagw_headers, "upstreams")
            assert not [u for u in upstreams if u["alias"] == over_alias]

            upstream = cleanup.upstream(oagw_headers, await create_upstream(
                client, oagw_base_url, oagw_headers, mock_upstream_url,
                alias=unique_alias("mgmt-limit"), **at_limit,
            ))
            stored = (await _get(client, oagw_base_url, oagw_headers, "upstreams", upstream["id"])).json()
            _assert_stored(stored, at_limit)
        else:
            protocol = GRPC_PROTOCOL_ID if target == "grpc-route" else HTTP_PROTOCOL_ID
            upstream = cleanup.upstream(oagw_headers, await create_upstream(
                client, oagw_base_url, oagw_headers, mock_upstream_url,
                alias=unique_alias("mgmt-limit"), protocol=protocol,
            ))
            uid = upstream["id"]
            resp = await create_route_raw(
                client, oagw_base_url, oagw_headers, uid, [], "", **over_limit,
            )
            assert_problem(
                resp, 400, esrc=None, category="invalid_argument", detail_contains=detail,
            )
            by_upstream = {"upstream_id": uid}
            assert await list_all(client, oagw_base_url, oagw_headers, "routes", **by_upstream) == []

            resp = await create_route_raw(
                client, oagw_base_url, oagw_headers, uid, [], "", **at_limit,
            )
            assert resp.status_code == 201, resp.text[:500]
            stored = (await _get(client, oagw_base_url, oagw_headers, "routes", resp.json()["id"])).json()
            _assert_stored(stored, at_limit)
