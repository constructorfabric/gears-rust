"""Keycloak realm import document and the shared login mappings."""

from runner.profile import parse_duration

REALM = "eb-perf"
_NS_PER_SECOND = 10**9


def realm_document(auth, *, frontend_url="https://keycloak:8443"):
    """The realm import document for `auth`, with no client secret and no user credential."""
    lifetime_ns = parse_duration(auth["idp"]["access_token_lifetime"])
    return {
        "realm": REALM,
        "enabled": True,
        "sslRequired": "external",
        "attributes": {"frontendUrl": frontend_url},
        # Rounded up: a token must not expire before the lifetime the profile declares.
        "accessTokenLifespan": -(-lifetime_ns // _NS_PER_SECOND),
        "clients": _clients(auth),
        "users": _users(auth),
    }


def worker_logins(auth):
    return [
        {
            "client_id": tenant["client_id"],
            "tenant_id": tenant["id"],
            "secret_env": tenant["client_secret_env"],
        }
        for tenant in auth["tenants"]
    ]


def user_logins(auth):
    users = auth["users"]
    logins = []
    for tenant_index, tenant in enumerate(auth["tenants"], start=1):
        for user_index in range(1, users["per_tenant"] + 1):
            logins.append(
                {
                    "username": _username(tenant_index, user_index),
                    "tenant_id": tenant["id"],
                    "password_env": f"{users['password_env_prefix']}{tenant_index}_{user_index}",
                }
            )
    return logins


def token_endpoint(auth):
    return auth["idp"]["issuer"].rstrip("/") + "/protocol/openid-connect/token"


def discovery_url(auth):
    return auth["idp"]["issuer"].rstrip("/") + "/.well-known/openid-configuration"


def _clients(auth):
    workers = [_worker_client(tenant, auth["idp"]["audience"]) for tenant in auth["tenants"]]
    return [*workers, _cli_client(auth)]


def _worker_client(tenant, audience):
    return {
        "clientId": tenant["client_id"],
        "publicClient": False,
        "serviceAccountsEnabled": True,
        "standardFlowEnabled": False,
        "directAccessGrantsEnabled": False,
        "clientAuthenticatorType": "client-secret",
        "protocolMappers": [
            _hardcoded_claim("tenant_id", tenant["id"]),
            _hardcoded_claim("sub_type", tenant["subject_type"]),
            _audience_mapper(audience),
        ],
    }


def _cli_client(auth):
    return {
        "clientId": auth["users"]["client_id"],
        "publicClient": True,
        "standardFlowEnabled": False,
        "directAccessGrantsEnabled": True,
        "serviceAccountsEnabled": False,
        "protocolMappers": [
            _user_attribute("tenant_id"),
            _user_attribute("sub_type"),
            _audience_mapper(auth["idp"]["audience"]),
        ],
    }


def _hardcoded_claim(name, value):
    return {
        "name": name,
        "protocol": "openid-connect",
        "protocolMapper": "oidc-hardcoded-claim-mapper",
        "config": {
            "claim.name": name,
            "claim.value": value,
            "access.token.claim": "true",
        },
    }


def _user_attribute(name):
    return {
        "name": name,
        "protocol": "openid-connect",
        "protocolMapper": "oidc-usermodel-attribute-mapper",
        "config": {
            "user.attribute": name,
            "claim.name": name,
            "access.token.claim": "true",
        },
    }


def _audience_mapper(audience):
    return {
        "name": "event-broker-audience",
        "protocol": "openid-connect",
        "protocolMapper": "oidc-audience-mapper",
        "config": {
            "included.custom.audience": audience,
            "access.token.claim": "true",
        },
    }


def _users(auth):
    users = auth["users"]
    entries = []
    for tenant_index, tenant in enumerate(auth["tenants"], start=1):
        for user_index in range(1, users["per_tenant"] + 1):
            username = _username(tenant_index, user_index)
            entries.append(
                {
                    "username": username,
                    "enabled": True,
                    "emailVerified": True,
                    "email": f"{username}@eb-perf.test",
                    "firstName": "Perf",
                    "lastName": "User",
                    "attributes": {
                        "tenant_id": [tenant["id"]],
                        "sub_type": [users["subject_type"]],
                    },
                }
            )
    return entries


def _username(tenant_index, user_index):
    return f"eb-perf-u{tenant_index}-{user_index}"
