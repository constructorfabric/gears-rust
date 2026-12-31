"""HTTP helpers and the expected tree for the tenant resolver remote-topology suite."""
from __future__ import annotations

import httpx
import pytest

REQUEST_TIMEOUT = 5.0

# The workload credential of config/oop-tenant-resolver.yaml and its consumers.
WORKLOAD_TOKEN = "oop-e2e-internal-token"
TOKEN_HEADER = "x-toolkit-internal-token"
# Any bearer: the edge's AuthN accepts all; the resolver's routes never take one.
TENANT_BEARER = "tr-e2e-tenant-bearer"

BASE = "/tenant-resolver/v1/platform"
EVALUATE = "/authz-resolver/v1/evaluate"

# The static plugin's tree (config/oop-tenant-resolver.yaml):
#
#   ROOT
#   ├── A            (managed)
#   │   ├── A_SUSPENDED
#   │   │   └── UNDER_SUSPENDED
#   │   └── A_DELETED
#   ├── B            (managed)
#   │   └── B_CHILD
#   └── SELF         (self-managed: a barrier)
#       └── BEHIND
ROOT = "00000000-0000-4000-8000-00000000c001"
A = "00000000-0000-4000-8000-00000000c002"
B = "00000000-0000-4000-8000-00000000c003"
SELF = "00000000-0000-4000-8000-00000000c004"
BEHIND = "00000000-0000-4000-8000-00000000c005"
A_SUSPENDED = "00000000-0000-4000-8000-00000000c006"
A_DELETED = "00000000-0000-4000-8000-00000000c007"
B_CHILD = "00000000-0000-4000-8000-00000000c008"
UNDER_SUSPENDED = "00000000-0000-4000-8000-00000000c009"
MISSING = "00000000-0000-4000-8000-00000000c0ff"

_TENANTS = {
    ROOT: ("tr-e2e-root", "active", None, False),
    A: ("managed-a", "active", ROOT, False),
    B: ("managed-b", "active", ROOT, False),
    SELF: ("self-managed", "active", ROOT, True),
    BEHIND: ("behind-barrier", "active", SELF, False),
    A_SUSPENDED: ("suspended-mid", "suspended", A, False),
    A_DELETED: ("deleted-leaf", "deleted", A, False),
    B_CHILD: ("grandchild", "active", B, False),
    UNDER_SUSPENDED: ("under-suspended", "active", A_SUSPENDED, False),
}


def ref(tenant_id: str) -> dict:
    """A tenant as `TenantRef`: no name; `parent_id` only when there is one."""
    _, status, parent, self_managed = _TENANTS[tenant_id]
    out = {"id": tenant_id, "status": status, "self_managed": self_managed}
    if parent is not None:
        out["parent_id"] = parent
    return out


def info(tenant_id: str) -> dict:
    """A tenant as `TenantInfo`: a `TenantRef` with its name."""
    return {**ref(tenant_id), "name": _TENANTS[tenant_id][0]}


def assert_response(actual: dict, expected: dict, what: str) -> None:
    """Compare whole responses; a mismatch never formats either operand."""
    if actual != expected:
        pytest.fail(
            f"{what}: unexpected response (status {int(actual['status'])}, "
            f"expected {int(expected['status'])})",
            pytrace=False,
        )


def assert_problem(actual: dict, status: int, category: str, what: str,
                   reason: str | None = None, resource_name: str | None = None) -> None:
    """A canonical Problem of `category`; its texts are not part of the contract."""
    body = actual["body"] if isinstance(actual["body"], dict) else {}
    context = body.get("context") or {}
    ok = (
        actual["status"] == status
        and actual["content_type"] == "application/problem+json"
        and body.get("status") == status
        and body.get("type") == f"gts://gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~"
        and (reason is None or context.get("reason") == reason)
        and (resource_name is None or context.get("resource_name") == resource_name)
    )
    if not ok:
        pytest.fail(
            f"{what}: not the expected {status} {category} problem "
            f"(status {int(actual['status'])})",
            pytrace=False,
        )


def response(r: httpx.Response) -> dict:
    """Status, media type, `Cache-Control` and body: one comparable value."""
    content_type = r.headers.get("content-type", "").split(";")[0].strip() or None
    try:
        body = r.json()
    except ValueError:
        body = r.text or None
    return {
        "status": r.status_code,
        "content_type": content_type,
        "cache_control": r.headers.get("cache-control"),
        "body": body,
    }


def ok(body: dict) -> dict:
    """A served resolver answer, whole."""
    return {"status": 200, "content_type": "application/json", "cache_control": "no-store",
            "body": body}


def headers(token: str | None = WORKLOAD_TOKEN, bearer: str | None = None) -> dict:
    out = {}
    if token is not None:
        out[TOKEN_HEADER] = token
    if bearer is not None:
        out["Authorization"] = f"Bearer {bearer}"
    return out


def get(base_url: str, path: str, *, params=None, **creds) -> dict:
    return response(httpx.get(f"{base_url}{path}", params=params, headers=headers(**creds),
                              timeout=REQUEST_TIMEOUT))


def post(base_url: str, path: str, json: dict, **creds) -> dict:
    return response(httpx.post(f"{base_url}{path}", json=json, headers=headers(**creds),
                               timeout=REQUEST_TIMEOUT))


def r8_request(subject_tenant: str) -> dict:
    """An AuthZ list evaluation in subtree mode with no explicit root (rule R8): the
    plugin drains the subject tenant's descendants through the tenant resolver."""
    return {
        "subject": {"id": "00000000-0000-4000-8000-0000000000aa",
                    "properties": {"tenant_id": subject_tenant}},
        "action": {"name": "list"},
        "resource": {"type": "gts.cf.test.e2e.thing.v1~", "properties": {}},
        "context": {"tenant_context": {"mode": "subtree"}, "require_constraints": True,
                    "supported_properties": ["owner_tenant_id"]},
    }
