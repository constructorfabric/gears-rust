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


def page(start: Tenant, descendants: list[Tenant]) -> dict:
    return ok({"tenant": start.ref(), "descendants": [t.ref() for t in descendants]})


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

    am_ok(am(hosted, "POST", f"/{child.id}/suspend"), 200, "suspend")
    child.status = "suspended"
    assert_response(tr(hosted, f"/tenants/{child.id}"), ok({"tenant": child.info()}),
                    "get_tenant after suspend")
    assert_response(tr(hosted, f"/tenants/{parent.id}/descendants", status="suspended"),
                    page(parent, [child]), "descendants filtered by suspended")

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


@pytest.mark.scenario("TR-AM-005")
def test_paging_over_real_storage(hosted):
    parent = create(hosted, AM_ROOT, "parent")
    children = sorted((create(hosted, parent.id, f"child{i}") for i in range(5)),
                      key=lambda t: t.id)

    pages: list[list[dict]] = []
    cursor = None
    for _ in range(len(children) + 1):
        params = {"limit": 2, **({"cursor": cursor} if cursor else {})}
        r = tr(hosted, f"/tenants/{parent.id}/descendants", **params)
        body = r["body"] if isinstance(r["body"], dict) else {}
        if r["status"] != 200 or body.get("tenant") != parent.ref():
            pytest.fail(f"page {len(pages)}: status {r['status']} or another tenant",
                        pytrace=False)
        pages.append(body.get("descendants", []))
        cursor = body.get("next_cursor")
        if cursor is None:
            break
    else:
        pytest.fail("paging did not end", pytrace=False)

    if [len(p) for p in pages] != [2, 2, 1]:
        pytest.fail(f"page sizes {[len(p) for p in pages]}, expected [2, 2, 1]", pytrace=False)
    if [t for p in pages for t in p] != [c.ref() for c in children]:
        pytest.fail("the pages concatenated are not the children in id order", pytrace=False)
