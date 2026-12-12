"""HTTP helpers for the AuthN resolver remote-topology suite."""
from __future__ import annotations

import httpx
import pytest

REQUEST_TIMEOUT = 5.0

# The static plugin of config/oop-authn-resolver.yaml.
KNOWN_TOKEN = "authn-e2e-user-token"
KNOWN_SUBJECT = "00000000-0000-4000-8000-00000000a001"
KNOWN_TENANT = "00000000-0000-4000-8000-00000000b001"
UNKNOWN_TOKEN = "authn-e2e-unknown-token"

WHOAMI = "/api-contracts-consumer/v1/whoami"


def assert_response(actual: dict, expected: dict, what: str) -> None:
    """Compare whole responses; a mismatch never formats either operand.

    A plain `assert actual == expected` would print bodies, header values and keys,
    all server-controlled and able to carry a credential. The failure names the check
    and the numeric statuses only; the process logs hold the rest.
    """
    if actual != expected:
        pytest.fail(
            f"{what}: unexpected response (status {int(actual['status'])}, "
            f"expected {int(expected['status'])})",
            pytrace=False,
        )


def bearer(token: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {token}"}


def response(r: httpx.Response) -> dict:
    """The whole response as one comparable value: status, media type and body.

    Nothing is masked: every body in this suite is deterministic.
    """
    content_type = r.headers.get("content-type", "").split(";")[0].strip() or None
    try:
        body = r.json()
    except ValueError:
        body = r.text or None
    return {"status": r.status_code, "content_type": content_type, "body": body}


def get(base_url: str, path: str, token: str | None = None) -> dict:
    headers = bearer(token) if token else {}
    return response(httpx.get(f"{base_url}{path}", headers=headers, timeout=REQUEST_TIMEOUT))


def post(base_url: str, path: str, json: dict, token: str | None = None) -> dict:
    headers = bearer(token) if token else {}
    return response(
        httpx.post(f"{base_url}{path}", json=json, headers=headers, timeout=REQUEST_TIMEOUT)
    )


def known_subject() -> dict:
    return {
        "status": 200,
        "content_type": "application/json",
        "body": {"subject_id": KNOWN_SUBJECT, "subject_tenant_id": KNOWN_TENANT},
    }


def problem(status: int, category: str, title: str, detail: str, instance: str,
            context: dict) -> dict:
    """A canonical Problem response, whole."""
    return {
        "status": status,
        "content_type": "application/problem+json",
        "body": {
            "type": f"gts://gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~",
            "title": title,
            "status": status,
            "detail": detail,
            "instance": instance,
            "context": context,
        },
    }
