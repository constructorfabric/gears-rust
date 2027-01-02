"""How the broker process refuses, waits, drains, limits requests and restarts."""

from __future__ import annotations

import json
import signal
import socket
import subprocess
import threading
import time

import httpx
import pytest

from lib.processes import replace_once

from .conftest import API_BASE, TRACE_ID, TRACEPARENT, patch_backend, public_headers
from .topology import REGISTRY_PATH, FlightControlBrokerEnv

_PROBE_TIMEOUT = 5.0


def _env(root, namespace, *, edit=lambda text: text, **kwargs) -> FlightControlBrokerEnv:
    return FlightControlBrokerEnv(
        root,
        broker_config=lambda text, home, sidecars: edit(
            patch_backend(text, sidecars, namespace, home),
        ),
        **kwargs,
    )


def _client(base_url: str, headers: dict[str, str] | None = None) -> httpx.Client:
    """A client that opens a new connection for every request."""
    return httpx.Client(
        base_url=base_url,
        headers={"traceparent": TRACEPARENT, **(headers or {})},
        limits=httpx.Limits(max_keepalive_connections=0),
        timeout=_PROBE_TIMEOUT,
        trust_env=False,
    )


def _answer(response: httpx.Response) -> tuple[int, str | None, object]:
    return response.status_code, response.headers.get("content-type"), response.json()


# ── A broker without a tenant authenticator ───────────────────────────────

_REFUSAL = (
    "gear 'event-broker' serves tenant operations but no tenant authenticator is available "
    "(link authn-resolver, or set oop_http.auth_disabled for development): "
)


@pytest.mark.timeout(60, func_only=True)
def test_a_broker_without_a_tenant_authenticator_refuses_to_serve_its_routes(tmp_path):
    with _env(tmp_path, "no_authenticator", fixture_auth=False, refusal=True) as env:
        try:
            exit_code = env.wait_for_broker_exit(30)
        except subprocess.TimeoutExpired:
            pytest.fail("the broker kept running without a tenant authenticator")
        log = env.log()

    assert exit_code == 1, log[-2000:]
    line = next((line for line in log.splitlines() if _REFUSAL in line), None)
    assert line is not None, log[-2000:]
    try:
        text = json.loads(line)["fields"]["error"]
    except (ValueError, KeyError, TypeError):
        text = line
    _, found, listed = text.partition(_REFUSAL)
    assert found, line
    routes, _ = json.JSONDecoder().raw_decode(listed)
    assert sorted(routes) == [
        "DELETE /event-broker/v1/consumer-groups/{id}",
        "DELETE /event-broker/v1/subscriptions/{id}",
        "GET /event-broker/v1/consumer-groups",
        "GET /event-broker/v1/consumer-groups/{id}",
        "GET /event-broker/v1/event-types",
        "GET /event-broker/v1/events:sse",
        "GET /event-broker/v1/events:stream",
        "GET /event-broker/v1/producers/{id}/cursors",
        "GET /event-broker/v1/subscriptions",
        "GET /event-broker/v1/subscriptions/{id}",
        "GET /event-broker/v1/topics",
        "GET /event-broker/v1/topics/segments",
        "POST /event-broker/v1/consumer-groups",
        "POST /event-broker/v1/events",
        "POST /event-broker/v1/events:batch",
        "POST /event-broker/v1/producers",
        "POST /event-broker/v1/producers/{id}",
        "POST /event-broker/v1/subscriptions",
        "POST /event-broker/v1/subscriptions/{id}",
    ]


# ── A broker whose remote cluster is absent ───────────────────────────────

_DEFERRED = {("event-broker", primitive) for primitive in ("cache", "leader_election", "lock")}
_APPLICATION_PENDING = {
    "state": "starting", "ready": False, "unresolved_deps": ["application/preparation"],
}


def _deferred_resolutions(log: str) -> set[tuple[str, str]]:
    """The (profile, primitive) pairs whose validation the broker deferred."""
    pairs = set()
    for line in log.splitlines():
        try:
            fields = json.loads(line)["fields"]
            if fields["message"] == "cluster resolve: validation deferred to readiness":
                pairs.add((fields["profile"], fields["primitive"]))
        except (ValueError, KeyError, TypeError):
            continue
    return pairs


@pytest.mark.timeout(60, func_only=True)
def test_a_broker_whose_remote_cluster_is_absent_stays_unready(tmp_path, monkeypatch):
    # The test makes its remote configuration from the memory one, so a run in
    # remote mode must not change that text first.
    monkeypatch.setenv("E2E_CLUSTER_MODE", "memory")
    # Bound and never listening: the address refuses connections and stays taken.
    with socket.socket() as absent:
        absent.bind(("127.0.0.1", 0))
        endpoint = json.dumps(f"http://127.0.0.1:{absent.getsockname()[1]}")

        def remote_cluster(text: str) -> str:
            text = replace_once(text, "mode: memory", "mode: remote")
            return replace_once(
                text,
                "gears:\n",
                "gears:\n"
                "  cluster-sdk:\n"
                "    clients:\n"
                "      consumes:\n"
                f"        cluster: {{ grpc_endpoint: {endpoint} }}\n",
            )

        with _env(
            tmp_path, "absent_cluster", edit=remote_cluster, health_path="/healthz",
        ) as env:
            deadline = time.monotonic() + 15
            while (deferred := _deferred_resolutions(env.log())) != _DEFERRED:
                assert deferred <= _DEFERRED, deferred
                assert env.broker_running(), env.log()[-2000:]
                assert time.monotonic() < deadline, f"only {deferred} was deferred"
                time.sleep(0.05)

            # The final body can appear before the cluster is resolved, so it is
            # only read once every deferral is in the log.
            with _client(env.base_url) as client:
                while True:
                    status, content_type, body = _answer(client.get("/readyz"))
                    assert (status, content_type) == (503, "application/json"), body
                    if body != _APPLICATION_PENDING:
                        break
                    assert time.monotonic() < deadline, f"/readyz still answers {body}"
                    time.sleep(0.05)
            assert body == {"state": "starting", "ready": False}
            assert _deferred_resolutions(env.log()) == _DEFERRED


# ── Draining ──────────────────────────────────────────────────────────────


@pytest.mark.timeout(60, func_only=True)
def test_a_draining_broker_answers_its_probes_and_exits_cleanly(tmp_path):
    # The test is the policy service, so it decides how long a request is in flight.
    with socket.socket() as policy:
        policy.bind(("127.0.0.1", 0))
        policy.listen()
        policy.settimeout(10)
        endpoint = json.dumps(f"http://127.0.0.1:{policy.getsockname()[1]}")

        def held_policy(text: str) -> str:
            anchor = "        authz-resolver:\n          endpoint: "
            return replace_once(
                text, anchor + json.dumps(env.flight_control_base_url), anchor + endpoint,
            )

        env = _env(tmp_path, "draining", edit=held_policy, health_path="/healthz")
        with env:
            env.wait_ready("/readyz")

            def create_group() -> None:
                with _client(f"{env.base_url}{API_BASE}", public_headers()) as client:
                    try:
                        client.post("/consumer-groups", timeout=10)
                    except httpx.HTTPError:
                        pass  # only its being in flight matters

            caller = threading.Thread(target=create_group, daemon=True)
            caller.start()
            try:
                connection, _ = policy.accept()
                connection.settimeout(10)
                with connection, connection.makefile("rb") as request:
                    first_line = request.readline()
                    assert first_line.startswith(b"POST /authz-resolver/v1/evaluate "), first_line

                    env.signal_broker(signal.SIGTERM)

                    deadline = time.monotonic() + 5
                    with _client(env.base_url) as client:
                        while (ready := client.get("/readyz")).status_code != 503:
                            assert ready.status_code == 200, ready.text
                            assert time.monotonic() < deadline, "/readyz never answered 503"
                            time.sleep(0.01)
                        assert ready.json() == {"state": "draining", "ready": False}
                        health = client.get("/healthz")
                        assert (health.status_code, health.text) == (200, "ok")
            finally:
                caller.join(timeout=15)
            assert not caller.is_alive(), "the request in flight never ended"
            assert env.wait_for_broker_exit(5) == 0, env.log()[-2000:]


# ── Request policy and restart, on one environment ────────────────────────


@pytest.fixture(scope="module")
def process_env(tmp_path_factory):
    """A broker with a 4096-byte body limit. A restart changes its `base_url`."""
    with _env(
        tmp_path_factory.mktemp("event-broker-process"),
        "process_checks",
        edit=lambda text: replace_once(
            text, "body_limit_bytes: 16777216", "body_limit_bytes: 4096",
        ),
    ) as env:
        yield env


_GROUPS = f"{API_BASE}/consumer-groups"
_SUBSCRIPTIONS = f"{API_BASE}/subscriptions"


@pytest.mark.parametrize("chunked", [False, True], ids=["sized", "chunked"])
def test_the_configured_body_limit_applies_to_sized_and_chunked_bodies(process_env, chunked):
    def post(size: int) -> tuple[int, str | None, object]:
        body = b'{"client_agent":"agent/"}'.ljust(size)
        headers = {**public_headers(), "content-type": "application/json"}
        with _client(process_env.base_url, headers) as client:
            return _answer(client.post(_GROUPS, content=iter([body]) if chunked else body))

    assert post(4096) == (400, "application/problem+json", {
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "Request validation failed",
        "instance": _GROUPS,
        "trace_id": TRACE_ID,
        "context": {
            "field_violations": [{
                "field": "client_agent",
                "description": (
                    "must follow the RFC 9110 User-Agent grammar: "
                    "product *( SP ( product / comment ) )"
                ),
                "reason": "user_agent_grammar",
            }],
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    })
    assert post(4097) == (413, "application/problem+json", {
        "type": "about:blank",
        "title": "Payload Too Large",
        "status": 413,
        "detail": "Payload Too Large",
        "instance": _GROUPS,
        "trace_id": TRACE_ID,
        "context": {},
    })


def test_a_json_route_rejects_other_media_types_before_it_parses_the_body(process_env):
    for content_type, status, title in (
        (None, 415, "Unsupported Media Type"),
        ("text/plain", 415, "Unsupported Media Type"),
        ("application/json", 400, "Bad Request"),
        ("application/json; charset=utf-8", 400, "Bad Request"),
    ):
        headers = public_headers()
        if content_type is not None:
            headers["content-type"] = content_type
        with _client(process_env.base_url, headers) as client:
            response = client.post(_SUBSCRIPTIONS, content=b"!")

        assert _answer(response) == (status, "application/problem+json", {
            "type": "about:blank",
            "title": title,
            "status": status,
            "detail": title,
            "instance": _SUBSCRIPTIONS,
            "trace_id": TRACE_ID,
            "context": {},
        }), content_type


def test_a_workload_credential_never_stands_in_for_a_bearer_token(process_env):
    for headers, reason in (
        (process_env.platform_headers, "MISSING_BEARER"),
        ({**process_env.platform_headers, **public_headers()}, "MIXED_CREDENTIALS"),
    ):
        with _client(process_env.base_url, headers) as client:
            response = client.get(_GROUPS)

        assert _answer(response) == (401, "application/problem+json", {
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~",
            "title": "Unauthenticated",
            "status": 401,
            "detail": "Authentication required",
            "instance": _GROUPS,
            "trace_id": TRACE_ID,
            "context": {"reason": reason},
        }), reason


def _registry_snapshot(env: FlightControlBrokerEnv) -> tuple[dict, dict[str, str]]:
    """The registry's event entities and each one's ETag."""
    with _client(env.flight_control_base_url, env.platform_headers) as client:
        listed = client.get(
            f"{REGISTRY_PATH}?pattern=gts.cf.core.events.*"
            "&$select=content,origin&lifecycle_status=all&limit=10",
        )
        assert listed.status_code == 200, listed.text
        inventory = listed.json()
        etags = {}
        for item in inventory["items"]:
            entity = client.get(f"{REGISTRY_PATH}/{item['gts_id']}?$select=content")
            assert entity.status_code == 200, entity.text
            etags[item["gts_id"]] = entity.headers["etag"]
    return inventory, etags


def _catalogue(env: FlightControlBrokerEnv) -> tuple[dict, dict]:
    """The public topics page and event types page."""
    with _client(f"{env.base_url}{API_BASE}", public_headers()) as client:
        topics = client.get("/topics")
        assert topics.status_code == 200, topics.text
        event_types = client.get("/event-types")
        assert event_types.status_code == 200, event_types.text
    return topics.json(), event_types.json()


@pytest.mark.timeout(60, func_only=True)
def test_a_broker_restart_leaves_its_registered_entities_unchanged(process_env):
    inventory, etags = _registry_snapshot(process_env)
    assert [
        (item["gts_id"], item["origin"]["resource_version"]) for item in inventory["items"]
    ] == [
        ("gts.cf.core.events.event.v1~", 1),
        ("gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~", 1),
        ("gts.cf.core.events.event.v1~cf.core.demo.spread.v1~", 1),
        ("gts.cf.core.events.topic.v1~", 1),
        ("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1", 1),
    ]
    assert inventory["page_info"] == {"limit": 10}
    catalogue = _catalogue(process_env)
    topics, event_types = catalogue
    assert [item["id"] for item in topics["items"]] == [
        "gts.cf.core.events.topic.v1~cf.core.demo.topic.v1",
    ]
    assert sorted(item["id"] for item in event_types["items"]) == [
        "gts.cf.core.events.event.v1~cf.core.demo.greeting.v1~",
        "gts.cf.core.events.event.v1~cf.core.demo.spread.v1~",
    ]

    process_env.signal_broker(signal.SIGTERM)
    assert process_env.wait_for_broker_exit(5) == 0, process_env.log()[-2000:]
    process_env.restart_broker()

    assert _registry_snapshot(process_env) == (inventory, etags)
    assert _catalogue(process_env) == catalogue
