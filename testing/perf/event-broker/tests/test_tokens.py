import json
import traceback
from pathlib import Path

import pytest
import yaml

from fakes import FakeHttp
from runner.env import HttpResponse
from runner.profile import load_profile, resolve_profile
from runner.tokens import Token, TokenError, mint_url, mint_user, mint_worker

SUITE = Path(__file__).resolve().parents[1]
VALIDATION = SUITE / "profiles" / "validation.yaml"
TOKEN_URL = "https://127.0.0.1:8443/realms/eb-perf/protocol/openid-connect/token"
CA_PEM = Path("/run/keycloak/certs/ca.pem")
NOW_NS = 1_700_000_000_000_000_000
ACCESS_TOKEN = "<access-token>"
LIFETIME_NS = 300 * 10**9


def profile() -> dict:
    return load_profile(VALIDATION)


def secret_env(*names: str) -> dict[str, str]:
    return {name: f"<{name}>" for name in names}


def granted(body: dict) -> HttpResponse:
    return HttpResponse(200, json.dumps(body).encode())


def test_a_worker_token_uses_the_tenants_client_credentials():
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                    CA_PEM,
                ),
                granted({"access_token": ACCESS_TOKEN, "expires_in": 300}),
            )
        ]
    )

    token = mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS, ca_pem=CA_PEM)

    http.assert_done()
    assert token == Token(value=ACCESS_TOKEN, expires_at_unix_ns=NOW_NS + LIFETIME_NS)


def test_a_user_token_uses_the_cli_client_and_the_users_password():
    env = secret_env("EB_PERF_USER_1_1")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "password",
                        "client_id": "eb-perf-cli",
                        "username": "eb-perf-u1-1",
                        "password": env["EB_PERF_USER_1_1"],
                        "audience": "event-broker",
                    },
                ),
                granted({"access_token": ACCESS_TOKEN, "expires_in": 300}),
            )
        ]
    )

    token = mint_user(profile(), 0, 1, env=env, http=http, now_ns=NOW_NS)

    http.assert_done()
    assert token == Token(value=ACCESS_TOKEN, expires_at_unix_ns=NOW_NS + LIFETIME_NS)


def test_the_mint_url_is_the_published_keycloak_host_and_the_issuer_path():
    auth = profile()["auth"]

    assert mint_url(auth) == TOKEN_URL

    issuer = "https://keycloak:8443/issue/token"
    with pytest.raises(TokenError) as refused:
        mint_url({**auth, "idp": {**auth["idp"], "issuer": issuer}})
    assert str(refused.value) == f"auth.idp.issuer {issuer} has no /realms/<realm> path"


def test_a_missing_secret_env_is_refused_naming_the_variable():
    http = FakeHttp([])

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env={}, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "environment variable EB_PERF_WORKER_A_SECRET is not set or empty"
    assert http.calls == []


def test_an_empty_worker_secret_is_refused_naming_the_variable():
    http = FakeHttp([])

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env={"EB_PERF_WORKER_A_SECRET": ""}, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "environment variable EB_PERF_WORKER_A_SECRET is not set or empty"
    assert http.calls == []


def test_an_empty_user_password_is_refused_naming_the_variable():
    http = FakeHttp([])

    with pytest.raises(TokenError) as refused:
        mint_user(profile(), 0, 1, env={"EB_PERF_USER_1_1": ""}, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "environment variable EB_PERF_USER_1_1 is not set or empty"
    assert http.calls == []


def test_a_refused_grant_is_a_token_error_carrying_the_status():
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                ),
                HttpResponse(401, b'{"error":"invalid_client"}'),
            )
        ]
    )

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "the token endpoint answered with status 401"
    assert "invalid_client" not in str(refused.value)


def test_the_grant_body_asks_for_the_profile_audience():
    document = yaml.safe_load(VALIDATION.read_text())
    document["auth"]["idp"]["audience"] = "another-audience"
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "another-audience",
                    },
                ),
                granted({"access_token": ACCESS_TOKEN, "expires_in": 300}),
            )
        ]
    )

    mint_worker(resolve_profile(document), 0, env=env, http=http, now_ns=NOW_NS)

    http.assert_done()


def test_a_token_never_appears_in_its_repr_or_str():
    token = Token(value=ACCESS_TOKEN, expires_at_unix_ns=NOW_NS)

    assert ACCESS_TOKEN not in repr(token)
    assert ACCESS_TOKEN not in str(token)


def test_an_error_message_never_carries_the_client_secret():
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                ),
                HttpResponse(500, b"boom"),
            )
        ]
    )

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS)

    assert env["EB_PERF_WORKER_A_SECRET"] not in str(refused.value)
    assert str(refused.value) == "the token endpoint answered with status 500"


def test_a_token_response_without_expires_in_uses_the_profile_lifetime():
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                ),
                granted({"access_token": ACCESS_TOKEN}),
            )
        ]
    )

    token = mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS)

    assert token == Token(value=ACCESS_TOKEN, expires_at_unix_ns=NOW_NS + LIFETIME_NS)


@pytest.mark.parametrize(
    "expires_in",
    ["expires-sentinel", ["expires-sentinel"], float("inf")],
    ids=["text", "list", "infinity"],
)
def test_an_expires_in_that_is_not_a_number_is_refused_without_its_value(expires_in):
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                ),
                granted({"access_token": ACCESS_TOKEN, "expires_in": expires_in}),
            )
        ]
    )

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "the token response has no valid expires_in"
    assert "expires-sentinel" not in "".join(traceback.format_exception(refused.value))


def test_a_user_index_outside_the_realm_pool_is_refused():
    http = FakeHttp([])

    with pytest.raises(TokenError) as refused:
        mint_user(
            profile(), 0, 5, env=secret_env("EB_PERF_USER_1_1"), http=http, now_ns=NOW_NS
        )

    assert str(refused.value) == "user index 5 is outside 1..4"
    assert http.calls == []


def test_a_tenant_index_outside_the_profile_tenants_is_refused():
    http = FakeHttp([])

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 4, env=secret_env("EB_PERF_WORKER_A_SECRET"), http=http, now_ns=NOW_NS)

    assert str(refused.value) == "tenant index 4 is outside auth.tenants (4 tenants)"
    assert http.calls == []


def test_an_idp_answer_without_an_access_token_is_refused():
    env = secret_env("EB_PERF_WORKER_A_SECRET")
    http = FakeHttp(
        [
            (
                (
                    "POST",
                    TOKEN_URL,
                    {
                        "grant_type": "client_credentials",
                        "client_id": "eb-perf-worker-a",
                        "client_secret": env["EB_PERF_WORKER_A_SECRET"],
                        "audience": "event-broker",
                    },
                ),
                granted({"expires_in": 300}),
            )
        ]
    )

    with pytest.raises(TokenError) as refused:
        mint_worker(profile(), 0, env=env, http=http, now_ns=NOW_NS)

    assert str(refused.value) == "the token response has no access_token"
