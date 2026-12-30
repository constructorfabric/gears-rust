"""The dedicated tenant resolver's REST role, called directly with the workload token.

Scenarios: scenarios/remote.md (TR-DED-*). Expected answers are built from the tree in
helpers.py and the semantics of the tenant-resolver DESIGN.
"""
from __future__ import annotations

import pytest

from .conftest import RESOLVER
from .helpers import (
    A,
    A_DELETED,
    A_SUSPENDED,
    B,
    B_CHILD,
    BASE,
    BEHIND,
    MISSING,
    ROOT,
    SELF,
    TENANT_BEARER,
    UNDER_SUSPENDED,
    WORKLOAD_TOKEN,
    assert_response,
    get,
    info,
    ok,
    post,
    ref,
)

TENANT_TYPE = "gts.cf.core.am.tenant.v1~"
ALL = [ROOT, A, B, SELF, BEHIND, A_SUSPENDED, A_DELETED, B_CHILD, UNDER_SUSPENDED]
RESPECT_FROM_ROOT = [A, A_SUSPENDED, UNDER_SUSPENDED, A_DELETED, B, B_CHILD]
IGNORE_FROM_ROOT = [*RESPECT_FROM_ROOT, SELF, BEHIND]


def problem(status: int, category: str, title: str, detail: str, instance: str, context: dict,
            *, cache_control: str | None = "no-store") -> dict:
    """A canonical Problem, whole. The resolver's own answers carry `no-store`; the
    middleware's `401` does not."""
    return {
        "status": status,
        "content_type": "application/problem+json",
        "cache_control": cache_control,
        "body": {
            "type": f"gts://gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~",
            "title": title,
            "status": status,
            "detail": detail,
            "instance": instance,
            "context": context,
        },
    }


def invalid(instance: str, field: str, description: str, reason: str) -> dict:
    return problem(
        400, "invalid_argument", "Invalid Argument", "Request validation failed", instance,
        {"field_violations": [{"description": description, "field": field, "reason": reason}],
         "resource_type": TENANT_TYPE},
    )


def not_found(instance: str, tenant_id: str) -> dict:
    return problem(404, "not_found", "Not Found", "tenant not found", instance,
                   {"resource_name": tenant_id, "resource_type": TENANT_TYPE})


def unauthenticated(instance: str, reason: str) -> dict:
    return problem(401, "unauthenticated", "Unauthenticated", "Authentication required", instance,
                   {"reason": reason}, cache_control=None)


def page(start: str, descendants: list[str], limit: int = 500) -> dict:
    return ok({"tenant": ref(start), "items": [ref(t) for t in descendants],
               "page_info": {"limit": limit}})


def descendants(cluster, start: str, **params) -> dict:
    return get(cluster.url(RESOLVER), f"{BASE}/tenants/{start}/descendants", params=params)


@pytest.mark.scenario("TR-DED-001")
def test_the_single_tenant_reads_serve_the_tree(cluster):
    url = cluster.url(RESOLVER)
    for tenant in ALL:
        assert_response(get(url, f"{BASE}/tenants/{tenant}"), ok({"tenant": info(tenant)}),
                        f"get_tenant {tenant}")
    assert_response(get(url, f"{BASE}/root-tenant"), ok({"tenant": info(ROOT)}), "get_root_tenant")


def _sorted_lookup(actual: dict) -> dict:
    """Order is not part of the lookup's contract: compare sorted by id."""
    body = actual["body"]
    if actual["status"] == 200 and isinstance(body, dict) and isinstance(body.get("tenants"), list):
        body = {**body, "tenants": sorted(body["tenants"], key=lambda t: str(t.get("id")))}
    return {**actual, "body": body}


@pytest.mark.scenario("TR-DED-002")
def test_a_lookup_skips_missing_ids_removes_duplicates_and_filters_by_status(cluster):
    url = cluster.url(RESOLVER)
    assert_response(
        _sorted_lookup(post(url, f"{BASE}/tenants:batchGet", {"ids": [B, MISSING, ROOT, B]})),
        ok({"tenants": [info(ROOT), info(B)]}),
        "lookup with a missing and a repeated id",
    )
    assert_response(
        _sorted_lookup(post(url, f"{BASE}/tenants:batchGet",
                            {"ids": [A, A_SUSPENDED, A_DELETED],
                             "status": ["suspended", "deleted"]})),
        ok({"tenants": [info(A_SUSPENDED), info(A_DELETED)]}),
        "lookup filtered by status",
    )


@pytest.mark.scenario("TR-DED-003")
@pytest.mark.parametrize(
    "tenant, mode, ancestors",
    [
        (ROOT, None, []),
        (UNDER_SUSPENDED, None, [A_SUSPENDED, A, ROOT]),
        (BEHIND, None, [SELF]),
        (BEHIND, "ignore", [SELF, ROOT]),
        (SELF, None, []),
        (SELF, "ignore", [ROOT]),
    ],
    ids=["root", "deep", "behind-respect", "behind-ignore", "barrier-respect", "barrier-ignore"],
)
def test_ancestors_stop_at_a_barrier_only_under_respect(cluster, tenant, mode, ancestors):
    params = {"barrier_mode": mode} if mode else None
    assert_response(
        get(cluster.url(RESOLVER), f"{BASE}/tenants/{tenant}/ancestors", params=params),
        ok({"tenant": ref(tenant), "ancestors": [ref(t) for t in ancestors]}),
        f"ancestors of {tenant} ({mode or 'respect'})",
    )


@pytest.mark.scenario("TR-DED-004")
@pytest.mark.parametrize(
    "start, params, expected",
    [
        (ROOT, {}, RESPECT_FROM_ROOT),
        (ROOT, {"barrier_mode": "respect"}, RESPECT_FROM_ROOT),
        (ROOT, {"barrier_mode": "ignore"}, IGNORE_FROM_ROOT),
        (ROOT, {"status": "active"}, [A, UNDER_SUSPENDED, B, B_CHILD]),
        (ROOT, {"status": ["active", "deleted"]}, [A, UNDER_SUSPENDED, A_DELETED, B, B_CHILD]),
        (ROOT, {"status": "suspended", "barrier_mode": "ignore"}, [A_SUSPENDED]),
        (A_SUSPENDED, {"status": "active"}, [UNDER_SUSPENDED]),
        (ROOT, {"max_depth": 1}, [A, B]),
        (ROOT, {"max_depth": 1, "barrier_mode": "ignore"}, [A, B, SELF]),
        (ROOT, {"max_depth": 2}, [A, A_SUSPENDED, A_DELETED, B, B_CHILD]),
        (SELF, {}, [BEHIND]),
        (B_CHILD, {}, []),
    ],
    ids=["respect-default", "respect", "ignore", "active-emits-under-suspended",
         "active-and-deleted", "suspended", "start-not-filtered", "depth-1", "depth-1-ignore",
         "depth-2", "barrier-sees-own-subtree", "leaf"],
)
def test_descendants_in_pre_order_by_id_with_barriers_status_and_depth(cluster, start, params,
                                                                       expected):
    assert_response(descendants(cluster, start, **params), page(start, expected),
                    f"descendants of {start} {params}")


@pytest.mark.scenario("TR-DED-005")
@pytest.mark.parametrize(
    "ancestor, descendant, mode, expected",
    [
        (ROOT, UNDER_SUSPENDED, None, True),
        (A, B_CHILD, None, False),
        (UNDER_SUSPENDED, ROOT, None, False),
        (ROOT, ROOT, None, False),
        (ROOT, SELF, None, False),
        (ROOT, SELF, "ignore", True),
        (ROOT, BEHIND, None, False),
        (ROOT, BEHIND, "ignore", True),
        (SELF, BEHIND, None, True),
    ],
    ids=["deep", "other-branch", "reversed", "self", "barrier-respect", "barrier-ignore",
         "behind-respect", "behind-ignore", "from-the-barrier"],
)
def test_is_ancestor_in_both_barrier_modes(cluster, ancestor, descendant, mode, expected):
    body = {"ancestor_id": ancestor, "descendant_id": descendant}
    if mode:
        body["barrier_mode"] = mode
    assert_response(
        post(cluster.url(RESOLVER), f"{BASE}/tenants:checkAncestry", body),
        ok({"is_ancestor": expected}),
        f"is_ancestor {ancestor} -> {descendant} ({mode or 'respect'})",
    )


@pytest.mark.scenario("TR-DED-006")
@pytest.mark.parametrize("limit", [1, 2])
def test_paging_a_subtree_to_the_end(cluster, limit):
    emitted: list[dict] = []
    cursor = None
    for _ in range(len(IGNORE_FROM_ROOT) + 2):
        params = {"barrier_mode": "ignore", "limit": limit}
        if cursor is not None:
            params["cursor"] = cursor
        r = descendants(cluster, ROOT, **params)
        body = r["body"] if isinstance(r["body"], dict) else {}
        if r["status"] != 200 or body.get("tenant") != ref(ROOT):
            pytest.fail(f"page {len(emitted)}: status {r['status']} or another tenant",
                        pytrace=False)
        if len(body.get("items", [])) > limit:
            pytest.fail(f"a page holds more than limit {limit}", pytrace=False)
        emitted.extend(body["items"])
        page_info = body.get("page_info", {})
        if page_info.get("limit") != limit:
            pytest.fail(f"page_info does not name the limit {limit}", pytrace=False)
        cursor = page_info.get("next_cursor")
        if cursor is None:
            break
    else:
        pytest.fail("paging did not end", pytrace=False)
    if emitted != [ref(t) for t in IGNORE_FROM_ROOT]:
        pytest.fail(f"the pages concatenated are not the subtree ({len(emitted)} tenants, "
                    f"expected {len(IGNORE_FROM_ROOT)})", pytrace=False)


@pytest.mark.scenario("TR-DED-007")
def test_a_garbage_or_foreign_cursor_is_refused(cluster):
    first = descendants(cluster, ROOT, barrier_mode="ignore", limit=1)
    cursor = (first["body"].get("page_info", {}).get("next_cursor")
              if isinstance(first["body"], dict) else None)
    if first["status"] != 200 or not cursor:
        pytest.fail("the first page of ROOT/ignore carries no cursor", pytrace=False)

    def refused(start):
        return invalid(f"{BASE}/tenants/{start}/descendants", "cursor",
                       "the cursor is not a cursor of this query", "INVALID_CURSOR")

    assert_response(descendants(cluster, ROOT, cursor="garbage"), refused(ROOT), "garbage cursor")
    assert_response(descendants(cluster, ROOT, barrier_mode="respect", cursor=cursor),
                    refused(ROOT), "a cursor of another barrier mode")
    assert_response(descendants(cluster, A, barrier_mode="ignore", cursor=cursor),
                    refused(A), "a cursor of another tenant")
    assert_response(
        descendants(cluster, ROOT, limit=0),
        invalid(f"{BASE}/tenants/{ROOT}/descendants", "limit", "limit must be between 1 and 5000",
                "INVALID_LIMIT"),
        "limit 0",
    )


@pytest.mark.scenario("TR-DED-008")
@pytest.mark.parametrize(
    "path, body",
    [
        (f"/tenants/{MISSING}", None),
        (f"/tenants/{MISSING}/ancestors", None),
        (f"/tenants/{MISSING}/descendants", None),
        ("/tenants:checkAncestry", {"ancestor_id": MISSING, "descendant_id": A}),
        ("/tenants:checkAncestry", {"ancestor_id": A, "descendant_id": MISSING}),
        ("/tenants:checkAncestry", {"ancestor_id": MISSING,
                                    "descendant_id": "00000000-0000-4000-8000-00000000c0fe"}),
    ],
    ids=["get-tenant", "ancestors", "descendants", "is-ancestor-ancestor",
         "is-ancestor-descendant", "is-ancestor-both-reports-the-ancestor"],
)
def test_a_missing_tenant_is_404_in_every_operation(cluster, path, body):
    url = cluster.url(RESOLVER)
    route = f"{BASE}{path}"
    actual = get(url, route) if body is None else post(url, route, body)
    assert_response(actual, not_found(route, MISSING), f"missing tenant in {path}")


@pytest.mark.scenario("TR-DED-009")
def test_more_than_1000_ids_are_refused(cluster):
    ids = [f"00000000-0000-4000-8000-{i:012x}" for i in range(1001)]
    assert_response(
        post(cluster.url(RESOLVER), f"{BASE}/tenants:batchGet", {"ids": ids}),
        invalid(f"{BASE}/tenants:batchGet", "ids", "at most 1000 ids per request", "TOO_MANY_IDS"),
        "lookup of 1001 ids",
    )


@pytest.mark.scenario("TR-DED-010")
@pytest.mark.parametrize(
    "path, creds, reason, body",
    [
        ("/root-tenant", {"token": None}, "MISSING_INTERNAL_TOKEN", None),
        ("/root-tenant", {"token": None, "bearer": TENANT_BEARER}, "MISSING_INTERNAL_TOKEN", None),
        ("/root-tenant", {"token": "not-the-workload-token"}, "INTERNAL_AUTH_FAILED", None),
        ("/root-tenant", {"token": WORKLOAD_TOKEN, "bearer": TENANT_BEARER}, "MIXED_CREDENTIALS", None),
        (f"/tenants/{ROOT}/descendants?barrier_mode=ignore", {"token": None},
         "MISSING_INTERNAL_TOKEN", None),
        ("/tenants:checkAncestry", {"token": None}, "MISSING_INTERNAL_TOKEN",
         {"ancestor_id": ROOT, "descendant_id": BEHIND, "barrier_mode": "ignore"}),
    ],
    ids=["no-credential", "tenant-bearer", "wrong-token", "mixed", "ignore-without-token",
         "ancestry-ignore-without-token"],
)
def test_only_the_workload_token_is_accepted(cluster, path, creds, reason, body):
    url = cluster.url(RESOLVER)
    actual = (get(url, f"{BASE}{path}", **creds) if body is None
              else post(url, f"{BASE}{path}", body, **creds))
    assert_response(actual,
                    unauthenticated(f"{BASE}{path.split('?')[0]}", reason),
                    f"{path} with {sorted(k for k, v in creds.items() if v)}")


@pytest.mark.scenario("TR-DED-011")
def test_the_resolvers_routes_are_not_served_at_the_edge(cluster):
    path = f"{BASE}/root-tenant"
    assert_response(
        get(cluster.base_url, path, token=None, bearer=TENANT_BEARER),
        {
            "status": 404,
            "content_type": "application/problem+json",
            "cache_control": None,
            "body": {
                "type": "about:blank",
                "title": "Not Found",
                "status": 404,
                "detail": f"no upstream route registered for '{path}'",
                "instance": path,
                "context": {},
            },
        },
        "the resolver's route at the edge",
    )
