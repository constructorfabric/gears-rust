import os
import stat
import subprocess
from pathlib import Path

import pytest
import yaml

from keycloak.bootstrap import (
    ADMIN_PASSWORD_ENV,
    ADMIN_USERNAME_ENV,
    apply_bootstrap,
    bootstrap_plan,
)
from keycloak.realm import (
    discovery_url,
    realm_document,
    token_endpoint,
    user_logins,
    worker_logins,
)
from runner.profile import load_profile

SUITE = Path(__file__).resolve().parents[1]
VALIDATION = SUITE / "profiles" / "validation.yaml"
CERTS = SUITE / "keycloak" / "certs.sh"
COMPOSE = SUITE / "keycloak" / "compose.yaml"

AUTH = load_profile(VALIDATION)["auth"]
TENANT_IDS = [
    "00000000-0000-0000-0000-00000000000a",
    "00000000-0000-0000-0000-00000000000b",
    "00000000-0000-0000-0000-00000000000c",
    "00000000-0000-0000-0000-00000000000d",
]


def _all_keys(node):
    keys = []
    if isinstance(node, dict):
        for key, value in node.items():
            keys.append(key)
            keys.extend(_all_keys(value))
    elif isinstance(node, list):
        for item in node:
            keys.extend(_all_keys(item))
    return keys


def _client(realm, client_id):
    matches = [client for client in realm["clients"] if client["clientId"] == client_id]
    assert len(matches) == 1
    return matches[0]


class FakeTransport:
    def __init__(self):
        self.calls = []

    def request(self, method, url, **options):
        self.calls.append((method, url, options))
        raise AssertionError("apply_bootstrap made a request with a missing secret")


def test_the_realm_is_named_eb_perf():
    realm = realm_document(AUTH)
    assert realm["realm"] == "eb-perf"
    assert realm["enabled"] is True


def test_the_frontend_url_matches_the_issuer_host():
    realm = realm_document(AUTH)
    assert realm["attributes"]["frontendUrl"] == "https://keycloak:8443"


def test_the_access_token_lifespan_comes_from_the_profile():
    realm = realm_document(AUTH)
    assert realm["accessTokenLifespan"] == 300


@pytest.mark.parametrize(
    ("lifetime", "seconds"),
    [pytest.param("155s1ms", 156, id="part-second"), pytest.param("155s", 155, id="whole-second")],
)
def test_the_access_token_lifespan_rounds_up_to_whole_seconds(lifetime, seconds):
    auth = {**AUTH, "idp": {**AUTH["idp"], "access_token_lifetime": lifetime}}
    assert realm_document(auth)["accessTokenLifespan"] == seconds


def test_one_confidential_worker_client_per_tenant():
    realm = realm_document(AUTH)
    assert len(realm["clients"]) == 5
    for tenant in AUTH["tenants"]:
        client = _client(realm, tenant["client_id"])
        assert client["publicClient"] is False
        assert client["serviceAccountsEnabled"] is True
        assert client["standardFlowEnabled"] is False
        assert client["directAccessGrantsEnabled"] is False
        assert client["clientAuthenticatorType"] == "client-secret"


def test_each_worker_client_carries_its_tenant_and_type_claims():
    realm = realm_document(AUTH)
    for tenant in AUTH["tenants"]:
        client = _client(realm, tenant["client_id"])
        mappers = client["protocolMappers"]
        tenant_claims = [m for m in mappers if m["config"].get("claim.name") == "tenant_id"]
        assert len(tenant_claims) == 1
        assert tenant_claims[0]["protocolMapper"] == "oidc-hardcoded-claim-mapper"
        assert tenant_claims[0]["config"]["claim.value"] == tenant["id"]
        type_claims = [m for m in mappers if m["config"].get("claim.name") == "sub_type"]
        assert len(type_claims) == 1
        assert type_claims[0]["protocolMapper"] == "oidc-hardcoded-claim-mapper"
        assert type_claims[0]["config"]["claim.value"] == "gts.cf.perf.identity.worker.v1~"


def test_every_client_carries_the_event_broker_audience():
    realm = realm_document(AUTH)
    for client in realm["clients"]:
        mappers = client["protocolMappers"]
        audience = [m for m in mappers if m["protocolMapper"] == "oidc-audience-mapper"]
        assert len(audience) == 1
        assert audience[0]["config"]["included.custom.audience"] == "event-broker"
        assert audience[0]["config"]["access.token.claim"] == "true"


def test_the_cli_client_is_public_and_password_grant_only():
    realm = realm_document(AUTH)
    cli = _client(realm, AUTH["users"]["client_id"])
    assert cli["publicClient"] is True
    assert cli["directAccessGrantsEnabled"] is True
    assert cli["serviceAccountsEnabled"] is False
    assert cli["standardFlowEnabled"] is False


def test_the_cli_client_maps_the_user_tenant_and_type_attributes():
    realm = realm_document(AUTH)
    cli = _client(realm, AUTH["users"]["client_id"])
    mappers = [
        m for m in cli["protocolMappers"]
        if m["protocolMapper"] == "oidc-usermodel-attribute-mapper"
    ]
    assert len(mappers) == 2
    assert {m["config"]["user.attribute"] for m in mappers} == {"tenant_id", "sub_type"}
    for mapper in mappers:
        assert mapper["config"]["claim.name"] == mapper["config"]["user.attribute"]
        assert mapper["config"]["access.token.claim"] == "true"


def test_the_user_pool_is_per_tenant_times_per_tenant():
    realm = realm_document(AUTH)
    assert len(realm["users"]) == 16
    for user in realm["users"]:
        assert len(user["attributes"]["tenant_id"]) == 1
        assert user["attributes"]["tenant_id"][0] in TENANT_IDS
        assert user["attributes"]["sub_type"] == ["gts.cf.perf.identity.user.v1~"]
        assert user["enabled"] is True
        assert user["emailVerified"] is True


def test_every_imported_user_carries_the_fields_the_default_user_profile_requires():
    realm = realm_document(AUTH)
    for user in realm["users"]:
        assert user.get("email") == f"{user['username']}@eb-perf.test"
        assert user.get("firstName") == "Perf"
        assert user.get("lastName") == "User"
    assert len({user["email"] for user in realm["users"]}) == 16


def test_user_logins_are_deterministic():
    logins = user_logins(AUTH)
    assert len(logins) == 16
    assert logins[0] == {
        "username": "eb-perf-u1-1",
        "tenant_id": "00000000-0000-0000-0000-00000000000a",
        "password_env": "EB_PERF_USER_1_1",
    }
    assert logins[-1] == {
        "username": "eb-perf-u4-4",
        "tenant_id": "00000000-0000-0000-0000-00000000000d",
        "password_env": "EB_PERF_USER_4_4",
    }


def test_worker_logins_carry_the_secret_env_from_the_profile():
    assert worker_logins(AUTH) == [
        {
            "client_id": "eb-perf-worker-a",
            "tenant_id": "00000000-0000-0000-0000-00000000000a",
            "secret_env": "EB_PERF_WORKER_A_SECRET",
        },
        {
            "client_id": "eb-perf-worker-b",
            "tenant_id": "00000000-0000-0000-0000-00000000000b",
            "secret_env": "EB_PERF_WORKER_B_SECRET",
        },
        {
            "client_id": "eb-perf-worker-c",
            "tenant_id": "00000000-0000-0000-0000-00000000000c",
            "secret_env": "EB_PERF_WORKER_C_SECRET",
        },
        {
            "client_id": "eb-perf-worker-d",
            "tenant_id": "00000000-0000-0000-0000-00000000000d",
            "secret_env": "EB_PERF_WORKER_D_SECRET",
        },
    ]


def test_the_realm_embeds_no_secret_and_no_credential():
    keys = _all_keys(realm_document(AUTH))
    assert "secret" not in keys
    assert "credentials" not in keys


def test_the_bootstrap_plan_names_one_secret_set_per_worker_client():
    plan = bootstrap_plan(AUTH)
    steps = [step for step in plan["steps"] if step["op"] == "set_client_secret"]
    assert steps == [
        {
            "op": "set_client_secret",
            "client_id": "eb-perf-worker-a",
            "secret_env": "EB_PERF_WORKER_A_SECRET",
        },
        {
            "op": "set_client_secret",
            "client_id": "eb-perf-worker-b",
            "secret_env": "EB_PERF_WORKER_B_SECRET",
        },
        {
            "op": "set_client_secret",
            "client_id": "eb-perf-worker-c",
            "secret_env": "EB_PERF_WORKER_C_SECRET",
        },
        {
            "op": "set_client_secret",
            "client_id": "eb-perf-worker-d",
            "secret_env": "EB_PERF_WORKER_D_SECRET",
        },
    ]


def test_the_bootstrap_plan_names_one_password_set_per_user():
    plan = bootstrap_plan(AUTH)
    steps = [step for step in plan["steps"] if step["op"] == "set_password"]
    assert len(steps) == 16
    assert steps[0] == {
        "op": "set_password",
        "username": "eb-perf-u1-1",
        "password_env": "EB_PERF_USER_1_1",
    }
    assert steps[-1] == {
        "op": "set_password",
        "username": "eb-perf-u4-4",
        "password_env": "EB_PERF_USER_4_4",
    }


def test_the_bootstrap_plan_carries_no_secret_value():
    keys = _all_keys(bootstrap_plan(AUTH))
    assert "secret" not in keys
    assert "password" not in keys


def test_a_missing_env_secret_is_refused_before_any_request():
    transport = FakeTransport()
    with pytest.raises(KeyError) as refused:
        apply_bootstrap(bootstrap_plan(AUTH), {}, transport=transport)
    assert "EB_PERF_WORKER_A_SECRET" in str(refused.value)
    assert transport.calls == []


def test_a_worker_client_secret_is_applied_with_a_client_update_not_a_regeneration():
    admin = "https://127.0.0.1:8443/admin/realms/eb-perf"
    bearer = {"Authorization": "Bearer admin-token"}
    uuid = "c0000000-0000-4000-8000-00000000000a"
    rep = {
        "id": uuid,
        "clientId": "eb-perf-worker-a",
        "publicClient": False,
        "serviceAccountsEnabled": True,
        "clientAuthenticatorType": "client-secret",
        "protocolMappers": [{"name": "tenant_id"}],
    }
    client_uuids = {
        "eb-perf-worker-a": uuid,
        "eb-perf-worker-b": "c0000000-0000-4000-8000-00000000000b",
        "eb-perf-worker-c": "c0000000-0000-4000-8000-00000000000c",
        "eb-perf-worker-d": "c0000000-0000-4000-8000-00000000000d",
    }
    client_ids = {value: key for key, value in client_uuids.items()}
    user_uuids = {
        login["username"]: f"d0000000-0000-4000-8000-{index:012d}"
        for index, login in enumerate(user_logins(AUTH))
    }

    class RecordingTransport:
        def __init__(self):
            self.calls = []

        def request(self, method, url, **options):
            self.calls.append((method, url, options))
            if url.endswith("/protocol/openid-connect/token"):
                return {"access_token": "admin-token"}
            if url.endswith("/clients"):
                return [{"id": client_uuids[options["params"]["clientId"]]}]
            if "/clients/" in url:
                if method == "GET":
                    client_uuid = url.rsplit("/", 1)[-1]
                    return {**rep, "id": client_uuid, "clientId": client_ids[client_uuid]}
                return None
            if url.endswith("/users"):
                return [{"id": user_uuids[options["params"]["username"]]}]
            if "/users/" in url:
                if method == "GET":
                    return {
                        "email": "eb-perf-u1-1@eb-perf.test",
                        "firstName": "Perf",
                        "lastName": "User",
                        "requiredActions": [],
                    }
                return None
            raise AssertionError(f"unexpected request {method} {url}")

    plan = bootstrap_plan(AUTH)
    plan["server"] = "https://127.0.0.1:8443"
    env = {
        "KC_BOOTSTRAP_ADMIN_USERNAME": "perf-admin",
        "KC_BOOTSTRAP_ADMIN_PASSWORD": "admin-sentinel",
    }
    for login in worker_logins(AUTH):
        env[login["secret_env"]] = f"{login['client_id']}-sentinel"
    for login in user_logins(AUTH):
        env[login["password_env"]] = f"{login['username']}-sentinel"

    transport = RecordingTransport()
    apply_bootstrap(plan, env, transport)

    assert transport.calls[1:4] == [
        (
            "GET",
            f"{admin}/clients",
            {"params": {"clientId": "eb-perf-worker-a"}, "headers": bearer},
        ),
        ("GET", f"{admin}/clients/{uuid}", {"headers": bearer}),
        (
            "PUT",
            f"{admin}/clients/{uuid}",
            {"json": {**rep, "secret": "eb-perf-worker-a-sentinel"}, "headers": bearer},
        ),
    ]
    assert not [call for call in transport.calls if call[1].endswith("/client-secret")]


def test_a_user_password_is_applied_through_reset_password_not_a_user_update():
    admin = "https://127.0.0.1:8443/admin/realms/eb-perf"
    bearer = {"Authorization": "Bearer admin-token"}
    client_uuids = {
        "eb-perf-worker-a": "c0000000-0000-4000-8000-00000000000a",
        "eb-perf-worker-b": "c0000000-0000-4000-8000-00000000000b",
        "eb-perf-worker-c": "c0000000-0000-4000-8000-00000000000c",
        "eb-perf-worker-d": "c0000000-0000-4000-8000-00000000000d",
    }
    user_uuids = {
        login["username"]: f"d0000000-0000-4000-8000-{index:012d}"
        for index, login in enumerate(user_logins(AUTH))
    }

    class RecordingTransport:
        def __init__(self):
            self.calls = []

        def request(self, method, url, **options):
            self.calls.append((method, url, options))
            if url.endswith("/protocol/openid-connect/token"):
                return {"access_token": "admin-token"}
            if url.endswith("/clients"):
                return [{"id": client_uuids[options["params"]["clientId"]]}]
            if "/clients/" in url:
                if method == "GET":
                    return {"id": url.rsplit("/", 1)[-1]}
                return None
            if url.endswith("/users"):
                return [{"id": user_uuids[options["params"]["username"]]}]
            if "/users/" in url:
                if method == "GET":
                    return {
                        "email": "eb-perf-u1-1@eb-perf.test",
                        "firstName": "Perf",
                        "lastName": "User",
                        "requiredActions": [],
                    }
                return None
            raise AssertionError(f"unexpected request {method} {url}")

    plan = bootstrap_plan(AUTH)
    plan["server"] = "https://127.0.0.1:8443"
    env = {
        "KC_BOOTSTRAP_ADMIN_USERNAME": "perf-admin",
        "KC_BOOTSTRAP_ADMIN_PASSWORD": "admin-sentinel",
    }
    for login in worker_logins(AUTH):
        env[login["secret_env"]] = f"{login['client_id']}-sentinel"
    for login in user_logins(AUTH):
        env[login["password_env"]] = f"{login['username']}-sentinel"

    transport = RecordingTransport()
    apply_bootstrap(plan, env, transport)

    uuid = user_uuids["eb-perf-u1-1"]
    after_clients = 1 + 3 * len(worker_logins(AUTH))
    assert transport.calls[after_clients:after_clients + 3] == [
        (
            "GET",
            f"{admin}/users",
            {"params": {"username": "eb-perf-u1-1"}, "headers": bearer},
        ),
        (
            "PUT",
            f"{admin}/users/{uuid}/reset-password",
            {
                "json": {
                    "type": "password",
                    "value": "eb-perf-u1-1-sentinel",
                    "temporary": False,
                },
                "headers": bearer,
            },
        ),
        ("GET", f"{admin}/users/{uuid}", {"headers": bearer}),
    ]
    assert not [
        call
        for call in transport.calls
        if call[0] == "PUT"
        and "/users/" in call[1]
        and not call[1].endswith("/reset-password")
        and "credentials" in call[2].get("json", {})
    ]


def test_a_user_left_with_a_required_action_fails_the_bootstrap_naming_it():
    client_uuids = {
        "eb-perf-worker-a": "c0000000-0000-4000-8000-00000000000a",
        "eb-perf-worker-b": "c0000000-0000-4000-8000-00000000000b",
        "eb-perf-worker-c": "c0000000-0000-4000-8000-00000000000c",
        "eb-perf-worker-d": "c0000000-0000-4000-8000-00000000000d",
    }
    user_uuids = {
        login["username"]: f"d0000000-0000-4000-8000-{index:012d}"
        for index, login in enumerate(user_logins(AUTH))
    }
    repr_with_action = {
        "username": "eb-perf-u1-1",
        "email": "eb-perf-u1-1@eb-perf.test",
        "firstName": "Perf",
        "lastName": "User",
        "requiredActions": ["VERIFY_PROFILE"],
    }

    class RecordingTransport:
        def __init__(self):
            self.calls = []

        def request(self, method, url, **options):
            self.calls.append((method, url, options))
            if url.endswith("/protocol/openid-connect/token"):
                return {"access_token": "admin-token"}
            if url.endswith("/clients"):
                return [{"id": client_uuids[options["params"]["clientId"]]}]
            if "/clients/" in url:
                if method == "GET":
                    return {"id": url.rsplit("/", 1)[-1]}
                return None
            if url.endswith("/users"):
                return [{"id": user_uuids[options["params"]["username"]]}]
            if "/users/" in url:
                if method == "GET":
                    return repr_with_action
                return None
            raise AssertionError(f"unexpected request {method} {url}")

    plan = bootstrap_plan(AUTH)
    plan["server"] = "https://127.0.0.1:8443"
    env = {
        "KC_BOOTSTRAP_ADMIN_USERNAME": "perf-admin",
        "KC_BOOTSTRAP_ADMIN_PASSWORD": "admin-sentinel",
    }
    for login in worker_logins(AUTH):
        env[login["secret_env"]] = f"{login['client_id']}-sentinel"
    for login in user_logins(AUTH):
        env[login["password_env"]] = f"{login['username']}-sentinel"

    transport = RecordingTransport()
    with pytest.raises(ValueError, match="pending required actions VERIFY_PROFILE"):
        apply_bootstrap(plan, env, transport)


def test_a_user_missing_a_profile_field_fails_the_bootstrap_naming_it():
    client_uuids = {
        "eb-perf-worker-a": "c0000000-0000-4000-8000-00000000000a",
        "eb-perf-worker-b": "c0000000-0000-4000-8000-00000000000b",
        "eb-perf-worker-c": "c0000000-0000-4000-8000-00000000000c",
        "eb-perf-worker-d": "c0000000-0000-4000-8000-00000000000d",
    }
    user_uuids = {
        login["username"]: f"d0000000-0000-4000-8000-{index:012d}"
        for index, login in enumerate(user_logins(AUTH))
    }
    repr_without_email = {
        "username": "eb-perf-u1-1",
        "firstName": "Perf",
        "lastName": "User",
        "requiredActions": [],
    }

    class RecordingTransport:
        def __init__(self):
            self.calls = []

        def request(self, method, url, **options):
            self.calls.append((method, url, options))
            if url.endswith("/protocol/openid-connect/token"):
                return {"access_token": "admin-token"}
            if url.endswith("/clients"):
                return [{"id": client_uuids[options["params"]["clientId"]]}]
            if "/clients/" in url:
                if method == "GET":
                    return {"id": url.rsplit("/", 1)[-1]}
                return None
            if url.endswith("/users"):
                return [{"id": user_uuids[options["params"]["username"]]}]
            if "/users/" in url:
                if method == "GET":
                    return repr_without_email
                return None
            raise AssertionError(f"unexpected request {method} {url}")

    plan = bootstrap_plan(AUTH)
    plan["server"] = "https://127.0.0.1:8443"
    env = {
        "KC_BOOTSTRAP_ADMIN_USERNAME": "perf-admin",
        "KC_BOOTSTRAP_ADMIN_PASSWORD": "admin-sentinel",
    }
    for login in worker_logins(AUTH):
        env[login["secret_env"]] = f"{login['client_id']}-sentinel"
    for login in user_logins(AUTH):
        env[login["password_env"]] = f"{login['username']}-sentinel"

    transport = RecordingTransport()
    with pytest.raises(ValueError, match="no email"):
        apply_bootstrap(plan, env, transport)


def test_the_token_and_discovery_urls_follow_the_issuer():
    assert token_endpoint(AUTH) == (
        "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token"
    )
    assert discovery_url(AUTH) == (
        "https://keycloak:8443/realms/eb-perf/.well-known/openid-configuration"
    )


def test_certs_script_writes_the_ca_and_server_material(tmp_path):
    subprocess.run([str(CERTS), str(tmp_path)], check=True, capture_output=True)
    for name in ("ca.pem", "ca.key", "server.crt", "server.key"):
        assert (tmp_path / name).is_file()


def test_certs_script_opens_all_but_the_ca_key_to_the_container_under_a_strict_umask(tmp_path):
    out = tmp_path / "certs"
    umask = os.umask(0o077)
    try:
        subprocess.run([str(CERTS), str(out)], check=True, capture_output=True)
    finally:
        os.umask(umask)

    assert {path.name: stat.S_IMODE(path.stat().st_mode) for path in [out, *out.iterdir()]} == {
        "certs": 0o755,
        "ca.key": 0o600,
        "ca.pem": 0o644,
        "server.crt": 0o644,
        "server.key": 0o644,
    }


def test_the_ca_verifies_the_server_certificate(tmp_path):
    subprocess.run([str(CERTS), str(tmp_path)], check=True, capture_output=True)
    verified = subprocess.run(
        ["openssl", "verify", "-CAfile", str(tmp_path / "ca.pem"), str(tmp_path / "server.crt")],
        capture_output=True,
        text=True,
    )
    assert verified.returncode == 0
    assert "OK" in verified.stdout


def test_the_server_certificate_names_keycloak(tmp_path):
    subprocess.run([str(CERTS), str(tmp_path)], check=True, capture_output=True)
    extensions = subprocess.run(
        [
            "openssl", "x509", "-noout", "-ext", "subjectAltName",
            "-in", str(tmp_path / "server.crt"),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    assert "DNS:keycloak" in extensions.stdout


def test_the_compose_fragment_takes_the_image_from_the_environment():
    compose = yaml.safe_load(COMPOSE.read_text())
    service = compose["services"]["keycloak"]
    assert service["image"] == "${EB_PERF_KEYCLOAK_IMAGE:?auth.idp.image must be set}"


def test_the_compose_fragment_serves_tls_on_8443():
    compose = yaml.safe_load(COMPOSE.read_text())
    service = compose["services"]["keycloak"]
    environment = service["environment"]
    assert environment["KC_HOSTNAME"] == "https://keycloak:8443"
    assert environment["KC_HTTPS_PORT"] == "8443"
    assert environment["KC_HTTPS_CERTIFICATE_FILE"] == "/opt/keycloak/certs/server.crt"
    assert environment["KC_HTTPS_CERTIFICATE_KEY_FILE"] == "/opt/keycloak/certs/server.key"
    assert service["ports"] == ["127.0.0.1:8443:8443"]


def test_the_compose_fragment_mounts_realm_and_certs_read_only():
    compose = yaml.safe_load(COMPOSE.read_text())
    volumes = compose["services"]["keycloak"]["volumes"]
    assert "./keycloak/realm.json:/opt/keycloak/data/import/realm.json:ro" in volumes
    assert "./keycloak/certs:/opt/keycloak/certs:ro" in volumes


def test_the_compose_fragment_takes_admin_credentials_from_env():
    compose = yaml.safe_load(COMPOSE.read_text())
    environment = compose["services"]["keycloak"]["environment"]
    assert environment[ADMIN_USERNAME_ENV] == "${KC_BOOTSTRAP_ADMIN_USERNAME:?}"
    assert environment[ADMIN_PASSWORD_ENV] == "${KC_BOOTSTRAP_ADMIN_PASSWORD:?}"


def test_the_compose_fragment_healthcheck_reads_the_management_port():
    compose = yaml.safe_load(COMPOSE.read_text())
    healthcheck = compose["services"]["keycloak"]["healthcheck"]
    assert healthcheck["test"] == ["CMD-SHELL", "exec 3<>/dev/tcp/127.0.0.1/9000"]
    assert "/dev/tcp/127.0.0.1/9000" in healthcheck["test"][1]
