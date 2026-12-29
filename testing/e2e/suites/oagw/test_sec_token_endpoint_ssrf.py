"""The OAuth2 token endpoint of an upstream must obey the SSRF policy.

Covers every client authentication method of the OAuth2 client credentials
plugin (form, basic, private_key_jwt): they share one token fetch.

Needs this suite's ``ssrf`` profile, which turns the guard on with no
loopback exemption (the base e2e config allows 127.0.0.0/8 for the mocks
other tests use). Run:
``make e2e-oagw-ssrf``.

The guard-is-on precondition is checked at runtime (an upstream pointed at
loopback must be refused), not just inferred from ``OAGW_E2E_PROFILE``, so a
lost profile ``env:`` skips cleanly instead of failing on the wrong config —
mirroring ``test_configuration_storage.py``'s ``sqlite_profile`` fixture.

The internal service is a bare TCP listener that records every connection:
the gateway reaching it at all is the defect, whether or not TLS or HTTP
then succeed, so the test holds with ``allow_http_upstream: false`` (the
production default) and ``https://`` URLs.
"""
import os
import socket
import threading
import uuid

import httpx
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec

from .helpers import (
    OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
    OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
    create_route,
    create_upstream_raw,
    unique_alias,
)

# A routable address, so the guard lets the *endpoint* through and the auth
# step is reached; the connection to it is never needed.
PUBLIC_ENDPOINT = "https://93.184.216.34:443"


class _Listener:
    """A loopback TCP listener that records each accepted connection."""

    def __init__(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(16)
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.connections = 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        while not self._stop.is_set():
            try:
                conn, _ = self.sock.accept()
            except (socket.timeout, OSError):
                continue
            self.connections += 1
            conn.close()

    def close(self):
        self._stop.set()
        self._thread.join()
        self.sock.close()


# Credential type for a plain opaque secret (credstore ADR-0004).
_GENERIC_TYPE = "gts.cf.core.credstore.credential.v1~cf.core.credstore.generic.v1~"


async def _signing_key(client, base_url, headers) -> str:
    """A fresh ES256 key (PKCS#8 PEM) in credstore; returns its reference."""
    pem = ec.generate_private_key(ec.SECP256R1()).private_bytes(
        serialization.Encoding.PEM,
        serialization.PrivateFormat.PKCS8,
        serialization.NoEncryption(),
    ).decode()
    ref = f"e2e-ssrf-key-{uuid.uuid4().hex[:12]}"
    resp = await client.put(
        f"{base_url}/credstore/v1/credentials/{ref}",
        headers={
            **headers,
            "content-type": "application/json",
            "If-None-Match": "*",
        },
        json={"type": _GENERIC_TYPE, "sharing": "tenant", "secret": pem},
    )
    # Report only the reference and status, never the body.
    assert resp.status_code == 201, (
        f"could not create secret {ref!r}: HTTP {resp.status_code}"
    )
    return ref


_METHODS = {
    "form": OAUTH2_CLIENT_CRED_AUTH_PLUGIN_ID,
    "basic": OAUTH2_CLIENT_CRED_BASIC_AUTH_PLUGIN_ID,
    "private_key_jwt": OAUTH2_CLIENT_CRED_PRIVATE_KEY_JWT_AUTH_PLUGIN_ID,
}


@pytest.mark.asyncio
@pytest.mark.parametrize("method", list(_METHODS))
@pytest.mark.parametrize("field,suffix", [
    ("token_endpoint", "/internal-admin"),
    ("issuer_url", ""),
])
async def test_token_endpoint_in_loopback_is_not_contacted(
    method, field, suffix, oagw_base_url, oagw_headers, cleanup,
):
    internal = _Listener()
    url = f"https://127.0.0.1:{internal.port}"
    key_ref = None
    try:
        async with httpx.AsyncClient(timeout=15.0) as client:
            # Control: the guard is on, a loopback *endpoint* is refused.
            rc = await create_upstream_raw(
                client, oagw_base_url, oagw_headers, url,
                alias=unique_alias("ssrfctl"),
            )
            guard_on = rc.status_code == 400 and "SSRF protection" in rc.text
            if rc.status_code in (200, 201):
                # The guard is off (default profile): do not leave the row.
                cleanup.upstream(oagw_headers, rc.json())
            if os.getenv("OAGW_E2E_PROFILE") == "ssrf":
                assert guard_on, (
                    f"OAGW_E2E_PROFILE=ssrf but the guard did not refuse a loopback "
                    f"endpoint: {rc.status_code} {rc.text[:300]}"
                )
            elif not guard_on:
                pytest.skip(
                    "needs the ssrf profile (SSRF guard enabled): "
                    "run_e2e.py --suite oagw --profile ssrf"
                )

            # Attack: benign endpoint, loopback token endpoint in the auth config.
            config = {
                field: f"{url}{suffix}",
                "client_id_ref": "cred://test-oauth2-client-id",
                "scopes": f"e2e-{uuid.uuid4().hex[:8]}",
            }
            if method == "private_key_jwt":
                key_ref = await _signing_key(client, oagw_base_url, oagw_headers)
                config.update(private_key_ref=f"cred://{key_ref}", signing_alg="ES256")
            else:
                config["client_secret_ref"] = "cred://test-oauth2-client-secret"
            alias = unique_alias("ssrftok")
            auth = {"type": _METHODS[method], "sharing": "private", "config": config}
            created = await create_upstream_raw(
                client, oagw_base_url, oagw_headers, PUBLIC_ENDPOINT,
                alias=alias, auth=auth,
            )
            if created.status_code == 400:
                # First line of defence: the write is refused, naming the key.
                assert "SSRF protection" in created.text and field in created.text, (
                    f"({method}) refused for another reason: {created.text[:300]}"
                )
                outcome = f"write refused: {created.text[:200]}"
            else:
                # The write went through (a build without the write-time
                # check): the token fetch must still not reach the listener.
                assert created.status_code in (200, 201), created.text[:300]
                up = cleanup.upstream(oagw_headers, created.json())
                await create_route(
                    client, oagw_base_url, oagw_headers, up["id"], ["POST"], "/x",
                )
                r = await client.post(
                    f"{oagw_base_url}/oagw/v1/proxy/{alias}/x",
                    headers=oagw_headers, json={},
                )
                outcome = f"proxy answered {r.status_code} {r.text[:200]}"
            if key_ref:
                await client.delete(
                    f"{oagw_base_url}/credstore/v1/credentials/{key_ref}",
                    headers={**oagw_headers, "If-Match": "*"},
                )
    finally:
        internal.close()

    assert internal.connections == 0, (
        f"OAGW ({method}) connected {internal.connections}x to a loopback service "
        f"named only in the tenant's auth config `{field}` (SSRF guard on); "
        f"{outcome}"
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("method", ["form", "basic"])
@pytest.mark.parametrize("field", ["token_endpoint", "issuer_url"])
async def test_plaintext_token_endpoint_is_refused_at_write(
    method, field, oagw_base_url, oagw_headers,
):
    """Without ``allow_http_upstream`` the client secret never goes to http://."""
    if os.getenv("OAGW_E2E_PROFILE") != "ssrf":
        pytest.skip(
            "needs the ssrf profile (allow_http_upstream: false): "
            "run_e2e.py --suite oagw --profile ssrf"
        )
    auth = {
        "type": _METHODS[method],
        "sharing": "private",
        "config": {
            field: "http://login.example.com/oauth",
            "client_id_ref": "cred://test-oauth2-client-id",
            "client_secret_ref": "cred://test-oauth2-client-secret",
        },
    }
    async with httpx.AsyncClient(timeout=15.0) as client:
        resp = await create_upstream_raw(
            client, oagw_base_url, oagw_headers, PUBLIC_ENDPOINT,
            alias=unique_alias("ssrfhttp"), auth=auth,
        )
    assert resp.status_code == 400 and field in resp.text and "https://" in resp.text, (
        f"({method}) expected the plaintext {field} to be refused: "
        f"{resp.status_code} {resp.text[:300]}"
    )
