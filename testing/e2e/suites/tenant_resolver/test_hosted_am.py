"""The resolver hosted beside Account Management, AM's resolver plugin as its backend.

Scenarios: scenarios/hosted.md (TR-AM-*). Tenants are created through AM's API; each
scenario works under a parent of its own.
"""
from __future__ import annotations

import uuid

import httpx
import pytest

from .conftest import HOSTED
from .helpers import BASE, REQUEST_TIMEOUT, assert_response, get, ok, post

AM_TENANTS = "/account-management/v1/tenants"
AM_ROOT = "00000000-df51-5b42-9538-d2b56b7ee953"
AM_ROOT_TOKEN = "tr-am-e2e-root-token"
PLATFORM_TYPE = "gts.cf.core.am.tenant_type.v1~cf.core.am.platform.v1~"
CUSTOMER_TYPE = "gts.cf.core.am.tenant_type.v1~cf.core.am.customer.v1~"


class Tenant:
    """A tenant this scenario created, as the resolver must report it."""

    def __init__(self, tenant_id: str, name: str, parent: str, *, tenant_type: str = CUSTOMER_TYPE,
                 status: str = "active", self_managed: bool = False):
        self.id, self.name, self.parent = tenant_id, name, parent
        self.tenant_type, self.status, self.self_managed = tenant_type, status, self_managed

    def ref(self) -> dict:
        out = {"id": self.id, "status": self.status, "type": self.tenant_type,
               "self_managed": self.self_managed}
        if self.parent is not None:
            out["parent_id"] = self.parent
        return out

    def info(self) -> dict:
        return {**self.ref(), "name": self.name}


ROOT = Tenant(AM_ROOT, "e2e-root", None, tenant_type=PLATFORM_TYPE)


def am(cluster, method: str, path: str, json: dict | None = None) -> httpx.Response:
    return httpx.request(method, f"{cluster.url(HOSTED)}{AM_TENANTS}{path}", json=json,
                         headers={"Authorization": f"Bearer {AM_ROOT_TOKEN}"},
                         timeout=REQUEST_TIMEOUT)


def am_ok(r: httpx.Response, status: int, what: str) -> httpx.Response:
    if r.status_code != status:
        pytest.fail(f"AM {what}: status {r.status_code}, expected {status}", pytrace=False)
    return r


def create(cluster, parent: str, label: str) -> Tenant:
    name = f"tr-am-e2e-{label}-{uuid.uuid4().hex[:8]}"
    r = am_ok(am(cluster, "POST", "", {"name": name, "parent_id": parent,
                                       "tenant_type": CUSTOMER_TYPE, "self_managed": False}),
              201, f"create {label}")
    return Tenant(r.json()["id"], name, parent)


def tr(cluster, path: str, **params) -> dict:
    return get(cluster.url(HOSTED), f"{BASE}{path}", params=params or None)


def page(start: Tenant, descendants: list[Tenant], limit: int = 500) -> dict:
    return ok({"tenant": start.ref(), "items": [t.ref() for t in descendants],
               "page_info": {"limit": limit}})


@pytest.mark.scenario("TR-AM-001")
def test_tenants_created_through_am_are_read_through_the_resolver(hosted):
    parent = create(hosted, AM_ROOT, "parent")
    child = create(hosted, parent.id, "child")

    assert_response(tr(hosted, "/root-tenant"), ok({"tenant": ROOT.info()}), "root tenant")
    assert_response(tr(hosted, f"/tenants/{child.id}"), ok({"tenant": child.info()}), "get_tenant")
    assert_response(tr(hosted, f"/tenants/{child.id}/ancestors"),
                    ok({"tenant": child.ref(), "ancestors": [parent.ref(), ROOT.ref()]}),
                    "ancestors")
    lookup = post(hosted.url(HOSTED), f"{BASE}/tenants/lookup", {"ids": [parent.id, child.id]})
    if lookup["status"] == 200 and isinstance(lookup["body"], dict):
        lookup["body"]["tenants"] = sorted(lookup["body"].get("tenants", []),
                                           key=lambda t: str(t.get("id")))
    assert_response(lookup, ok({"tenants": sorted([parent.info(), child.info()],
                                                  key=lambda t: t["id"])}), "lookup")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants"), page(parent, [child]),
                    "descendants")


@pytest.mark.scenario("TR-AM-002")
def test_suspend_and_unsuspend_are_seen_as_the_tenants_status(hosted):
    parent = create(hosted, AM_ROOT, "parent")
    child = create(hosted, parent.id, "child")
    grandchild = create(hosted, child.id, "grandchild")

    am_ok(am(hosted, "POST", f"/{child.id}/suspend"), 200, "suspend")
    child.status = "suspended"
    assert_response(tr(hosted, f"/tenants/{child.id}"), ok({"tenant": child.info()}),
                    "get_tenant after suspend")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants", status="suspended"),
                    page(parent, [child]), "descendants filtered by suspended")
    # The filter hides the suspended child, not its subtree: the grandchild keeps its parent_id.
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants", status="active"),
                    page(parent, [grandchild]), "descendants filtered by active")

    am_ok(am(hosted, "POST", f"/{child.id}/unsuspend"), 200, "unsuspend")
    child.status = "active"
    assert_response(tr(hosted, f"/tenants/{child.id}"), ok({"tenant": child.info()}),
                    "get_tenant after unsuspend")


@pytest.mark.scenario("TR-AM-003")
def test_a_tenant_converted_to_self_managed_is_behind_a_barrier(hosted):
    parent = create(hosted, AM_ROOT, "parent")
    child = create(hosted, parent.id, "child")

    request = am_ok(am(hosted, "POST", f"/{child.id}/conversions",
                       {"target_mode": "self_managed"}), 201, "request conversion")
    am_ok(am(hosted, "PATCH", f"/{parent.id}/child-conversions/{request.json()['id']}",
             {"status": "approved"}), 200, "approve conversion")
    child.self_managed = True

    assert_response(tr(hosted, f"/tenants/{child.id}"), ok({"tenant": child.info()}),
                    "get_tenant after conversion")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants"), page(parent, []),
                    "descendants under respect")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants", barrier_mode="ignore"),
                    page(parent, [child]), "descendants under ignore")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants/{child.id}"),
                    ok({"is_ancestor": False}), "is_ancestor under respect")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants/{child.id}",
                       barrier_mode="ignore"),
                    ok({"is_ancestor": True}), "is_ancestor under ignore")
    assert_response(tr(hosted, f"/tenants/{child.id}/ancestors"),
                    ok({"tenant": child.ref(), "ancestors": []}), "ancestors under respect")


@pytest.mark.scenario("TR-AM-004")
def test_a_soft_deleted_tenant_reads_as_deleted(hosted):
    parent = create(hosted, AM_ROOT, "parent")
    kept = create(hosted, parent.id, "kept")
    leaf = create(hosted, parent.id, "leaf")

    am_ok(am(hosted, "DELETE", f"/{leaf.id}"), 204, "soft delete")
    leaf.status = "deleted"

    assert_response(tr(hosted, f"/tenants/{leaf.id}"), ok({"tenant": leaf.info()}),
                    "get_tenant after soft delete")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants", status="deleted"),
                    page(parent, [leaf]), "descendants filtered by deleted")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants"),
                    page(parent, sorted([kept, leaf], key=lambda t: t.id)),
                    "descendants without a filter")


def pre_order(parent: Tenant, tenants: list[Tenant]) -> list[Tenant]:
    """The descendants of `parent` among `tenants`: each before its children, siblings by id."""
    out: list[Tenant] = []
    for child in sorted((t for t in tenants if t.parent == parent.id), key=lambda t: t.id):
        out += [child, *pre_order(child, tenants)]
    return out


def create_two_branches(cluster) -> tuple[Tenant, list[Tenant]]:
    """A parent with two branches of one shape, each branch -> middle -> two leaves, and its
    descendants in pre-order. Created level by level."""
    parent = create(cluster, AM_ROOT, "parent")
    branches = [create(cluster, parent.id, f"branch{i}") for i in range(2)]
    middles = [create(cluster, b.id, "middle") for b in branches]
    leaves = [create(cluster, m.id, f"leaf{i}") for i in range(2) for m in middles]
    return parent, pre_order(parent, [*branches, *middles, *leaves])


@pytest.mark.scenario("TR-AM-005")
def test_paging_over_real_storage(hosted):
    # AM picks the ids, so the scenario assumes nothing about them; that pre-order is not id order
    # is checked with fixed ids by the SDK's conformance suite.
    parent, expected = create_two_branches(hosted)
    path = f"/tenants/{parent.id}/descendants"
    assert_response(tr(hosted, path), page(parent, expected), "descendants in one page")

    # Both branches have one shape, so whatever the ids are, a page ends at a middle tenant and
    # the next one starts at its child: after page 0 with limit 2, after page 1 with limit 3.
    for limit in (2, 3):
        chunks = [expected[i:i + limit] for i in range(0, len(expected), limit)]
        params: dict = {"limit": limit}
        for number, chunk in enumerate(chunks):
            what = f"limit {limit}, page {number}"
            r = tr(hosted, path, **params)
            # The last page is compared whole: a cursor on it is a mismatch.
            if number < len(chunks) - 1 and isinstance(r["body"], dict):
                cursor = r["body"].get("page_info", {}).pop("next_cursor", None)
                if r["status"] == 200 and not (isinstance(cursor, str) and cursor):
                    pytest.fail(f"{what}: no next_cursor before the last page", pytrace=False)
                params["cursor"] = cursor
            assert_response(r, page(parent, chunk, limit), what)
