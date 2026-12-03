"""Mints the worker (`client_credentials`) and user (password) tokens of a run from the
profile's `auth` block, against the published Keycloak.

The secret and the password travel in the form body only; no error message, no `repr` and no
`str` of a token carries either, or the minted value.
"""

import json
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urlsplit

from keycloak.realm import user_logins
from runner.env import Http, HttpResponse
from runner.profile import parse_duration

_NS_PER_SECOND = 10**9
_PUBLISHED_KEYCLOAK = "https://127.0.0.1:8443"
_TOKEN_PATH = "/protocol/openid-connect/token"


class TokenError(Exception):
    """A refused mint; the text names a variable, an index, a status or the issuer, never a
    secret or a token."""


@dataclass(frozen=True)
class Token:
    value: str = field(repr=False)
    expires_at_unix_ns: int


def mint_url(auth: dict) -> str:
    """The token endpoint on the published Keycloak host, keeping the issuer's path."""
    issuer = auth["idp"]["issuer"]
    path = urlsplit(issuer).path.rstrip("/")
    parts = [part for part in path.split("/") if part]
    if len(parts) < 2 or parts[0] != "realms":
        raise TokenError(f"auth.idp.issuer {issuer} has no /realms/<realm> path")
    return f"{_PUBLISHED_KEYCLOAK}{path}{_TOKEN_PATH}"


def mint_worker(
    profile: dict,
    tenant_index: int,
    *,
    env: dict[str, str],
    http: Http,
    now_ns: int,
    ca_pem: Path | None = None,
) -> Token:
    """Mints `auth.tenants[tenant_index]`'s client-credentials worker token."""
    auth = profile["auth"]
    tenant = _tenant(auth, tenant_index)
    secret = _env_value(env, tenant["client_secret_env"])
    fields = {
        "grant_type": "client_credentials",
        "client_id": tenant["client_id"],
        "client_secret": secret,
        "audience": auth["idp"]["audience"],
    }
    return _mint(auth, fields, http, now_ns, ca_pem)


def mint_user(
    profile: dict,
    tenant_index: int,
    user_index: int,
    *,
    env: dict[str, str],
    http: Http,
    now_ns: int,
    ca_pem: Path | None = None,
) -> Token:
    """Mints user `user_index` (1-based) of `auth.tenants[tenant_index]` through the CLI client."""
    auth = profile["auth"]
    tenant = _tenant(auth, tenant_index)
    per_tenant = auth["users"]["per_tenant"]
    if not 1 <= user_index <= per_tenant:
        raise TokenError(f"user index {user_index} is outside 1..{per_tenant}")
    login = user_logins(auth)[tenant_index * per_tenant + (user_index - 1)]
    assert login["tenant_id"] == tenant["id"]
    password = _env_value(env, login["password_env"])
    fields = {
        "grant_type": "password",
        "client_id": auth["users"]["client_id"],
        "username": login["username"],
        "password": password,
        "audience": auth["idp"]["audience"],
    }
    return _mint(auth, fields, http, now_ns, ca_pem)


def _tenant(auth: dict, tenant_index: int) -> dict:
    tenants = auth["tenants"]
    if not 0 <= tenant_index < len(tenants):
        raise TokenError(
            f"tenant index {tenant_index} is outside auth.tenants ({len(tenants)} tenants)"
        )
    return tenants[tenant_index]


def _env_value(env: dict[str, str], name: str) -> str:
    value = env.get(name)
    if not value:
        raise TokenError(f"environment variable {name} is not set or empty")
    return value


def _mint(
    auth: dict,
    fields: dict[str, str],
    http: Http,
    now_ns: int,
    ca_pem: Path | None,
) -> Token:
    url = mint_url(auth)
    response = http.post_form(url, fields, ca_pem=ca_pem)
    return _token(response, auth, now_ns)


def _token(response: HttpResponse, auth: dict, now_ns: int) -> Token:
    if not 200 <= response.status < 300:
        raise TokenError(f"the token endpoint answered with status {response.status}")
    try:
        body = json.loads(response.body)
    except ValueError as error:
        raise TokenError("the token response is not JSON") from error
    value = body.get("access_token")
    if not isinstance(value, str) or not value:
        raise TokenError("the token response has no access_token")
    expires_in = body.get("expires_in")
    if expires_in is None:
        lifetime_ns = parse_duration(auth["idp"]["access_token_lifetime"])
    else:
        try:
            lifetime_ns = int(expires_in) * _NS_PER_SECOND
        except (TypeError, ValueError, OverflowError):
            raise TokenError("the token response has no valid expires_in") from None
    return Token(value=value, expires_at_unix_ns=now_ns + lifetime_ns)
