"""Post-import Keycloak bootstrap: env-only client secrets and user passwords.

`transport` is an HTTP client exposing `request(method, url, *, params=..., json=...,
data=..., headers=...)`; the runner supplies the real one, and a test supplies a fake.
"""

from typing import Mapping

from keycloak.realm import REALM, user_logins, worker_logins

ADMIN_USERNAME_ENV = "KC_BOOTSTRAP_ADMIN_USERNAME"
ADMIN_PASSWORD_ENV = "KC_BOOTSTRAP_ADMIN_PASSWORD"
_ADMIN_CLIENT_ID = "admin-cli"


def bootstrap_plan(auth):
    """The ordered admin-API steps, naming only env variables and never a secret value."""
    return {
        "realm": REALM,
        "server": _server(auth),
        "admin": {"username_env": ADMIN_USERNAME_ENV, "password_env": ADMIN_PASSWORD_ENV},
        "steps": [
            *_worker_steps(auth),
            *_user_steps(auth),
        ],
    }


def apply_bootstrap(plan, env: Mapping[str, str], transport):
    """Read every named variable before any request, so a missing one raises first."""
    secrets = []
    for step in plan["steps"]:
        if step["op"] == "set_client_secret":
            secrets.append((step, env[step["secret_env"]]))
        elif step["op"] == "set_password":
            secrets.append((step, env[step["password_env"]]))
        else:
            raise ValueError(f"unknown bootstrap step: {step['op']!r}")
    admin_username = env[plan["admin"]["username_env"]]
    admin_password = env[plan["admin"]["password_env"]]

    token = _admin_token(plan["server"], admin_username, admin_password, transport)
    headers = {"Authorization": f"Bearer {token}"}
    for step, value in secrets:
        if step["op"] == "set_client_secret":
            _set_client_secret(plan, step["client_id"], value, headers, transport)
        else:
            user_id = _set_password(plan, step["username"], value, headers, transport)
            _verify_login_ready(plan, step["username"], user_id, headers, transport)


def _server(auth):
    issuer = auth["idp"]["issuer"].rstrip("/")
    suffix = f"/realms/{REALM}"
    if issuer.endswith(suffix):
        return issuer[: -len(suffix)]
    return issuer.split("/realms/", 1)[0]


def _worker_steps(auth):
    return [
        {
            "op": "set_client_secret",
            "client_id": login["client_id"],
            "secret_env": login["secret_env"],
        }
        for login in worker_logins(auth)
    ]


def _user_steps(auth):
    return [
        {
            "op": "set_password",
            "username": login["username"],
            "password_env": login["password_env"],
        }
        for login in user_logins(auth)
    ]


def _admin_token(server, username, password, transport):
    response = transport.request(
        "POST",
        f"{server}/realms/master/protocol/openid-connect/token",
        data={
            "grant_type": "password",
            "client_id": _ADMIN_CLIENT_ID,
            "username": username,
            "password": password,
        },
    )
    return response["access_token"]


def _set_client_secret(plan, client_id, value, headers, transport):
    """Apply a chosen secret through the client update, which is how the Admin REST API sets
    one; its secret-regeneration call generates a new value and ignores one supplied here.
    """
    clients = transport.request(
        "GET",
        _admin_url(plan, "/clients"),
        params={"clientId": client_id},
        headers=headers,
    )
    client = transport.request(
        "GET",
        _admin_url(plan, f"/clients/{clients[0]['id']}"),
        headers=headers,
    )
    client["secret"] = value
    transport.request(
        "PUT",
        _admin_url(plan, f"/clients/{clients[0]['id']}"),
        json=client,
        headers=headers,
    )


def _set_password(plan, username, value, headers, transport):
    """Set a chosen password through the reset-password endpoint; Keycloak takes an embedded
    password only on user create, so a password sent with an update leaves the account unset.
    """
    users = transport.request(
        "GET",
        _admin_url(plan, "/users"),
        params={"username": username},
        headers=headers,
    )
    user_id = users[0]["id"]
    transport.request(
        "PUT",
        _admin_url(plan, f"/users/{user_id}/reset-password"),
        json={"type": "password", "value": value, "temporary": False},
        headers=headers,
    )
    return user_id


def _verify_login_ready(plan, username, user_id, headers, transport):
    """Refuse a user the login profile would reject: Keycloak 26 adds a pending VERIFY_PROFILE
    action to any login whose user has no email, first name or last name, and the direct grant
    then refuses before it checks the password. The stored repr is read back as a guard and a
    diagnostic; no required action is cleared here, since this suite sets none."""
    user = transport.request(
        "GET",
        _admin_url(plan, f"/users/{user_id}"),
        headers=headers,
    )
    problems = [
        f"no {field}" for field in ("email", "firstName", "lastName") if not user.get(field)
    ]
    actions = user.get("requiredActions") or []
    if actions:
        problems.append(f"pending required actions {' '.join(actions)}")
    if problems:
        raise ValueError(f"user {username} is not login-ready: {', '.join(problems)}")


def _admin_url(plan, path):
    return f"{plan['server']}/admin/realms/{plan['realm']}{path}"
