import base64
import json
import shutil
from pathlib import Path

import pytest

from fakes import FakeClock, FakeCommands, FakeHttp
from runner import preflight, stack
from runner.env import CommandResult, HttpResponse, LoadResult, StackEnv
from runner.secrets import SECRET_FILE, ensure_run_secret
from runner.stack import StackError
from test_stack import compose, port, registry, with_policy_replicas

SUITE = Path(__file__).resolve().parents[1]
GOLDEN = SUITE / "tests" / "golden" / "validation"
RUN_ID = "00000000-0000-4000-8000-000000000001"
# A fixed, non-secret value: `probe` in runner/preflight.py reads the same file, so the red prints
# this.
INTERNAL_TOKEN_SENTINEL = "perf-suite-internal-token-sentinel"
BROKER_BASE = "http://127.0.0.1:49153"
EVENTS_URL = f"{BROKER_BASE}/event-broker/v1/events"
POLICY_PORT = "127.0.0.1:49160"
PORT_POLICY = CommandResult(0, "127.0.0.1:49160\n", "")
PORT_BROKER = CommandResult(0, "127.0.0.1:49153\n", "")
OK = CommandResult(0, "", "")
WORKER_ROLE = "gts.cf.perf.identity.worker.v1~"
USER_ROLE = "gts.cf.perf.identity.user.v1~"
REQUEST_RESOURCE = "gts.cf.core.events.request.v1~"
TENANT_A = "00000000-0000-0000-0000-00000000000a"
TENANT_B = "00000000-0000-0000-0000-00000000000b"
CANARY_EVENT = {
    "type": "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~",
    "subject_tenant": TENANT_A,
}
WORKER_SUB = "11111111-1111-4111-8111-111111111111"
USER_SUB = "22222222-2222-4222-8222-222222222222"


def token(claims: dict) -> str:
    payload = json.dumps(claims).encode()
    encoded = base64.urlsafe_b64encode(payload).decode().rstrip("=")
    return f"header.{encoded}.signature"


WORKER_TOKEN = token({"sub": WORKER_SUB, "tenant_id": TENANT_A, "sub_type": WORKER_ROLE})
USER_TOKEN = token({"sub": USER_SUB, "tenant_id": TENANT_A, "sub_type": USER_ROLE})


def evaluate_body(
    subject_id: str, subject_type: str, owner_tenant_id: str, owner_id: str | None = None
) -> dict:
    properties = {"owner_tenant_id": owner_tenant_id}
    if owner_id is not None:
        properties["owner_id"] = owner_id
    return {
        "subject": {"id": subject_id, "type": subject_type, "properties": {"tenant_id": TENANT_A}},
        "action": {"name": "produce"},
        "resource": {"type": REQUEST_RESOURCE, "properties": properties},
        "context": {
            "tenant_context": {
                "mode": "root_only",
                "root_id": TENANT_A,
                "barrier_mode": "respect",
            },
            "require_constraints": False,
            "supported_properties": ["owner_tenant_id"],
        },
    }


WORKER_ALLOW_BODY = evaluate_body(WORKER_SUB, WORKER_ROLE, TENANT_A)
WORKER_DENY_BODY = evaluate_body(WORKER_SUB, WORKER_ROLE, TENANT_B)
USER_ALLOW_BODY = evaluate_body(USER_SUB, USER_ROLE, TENANT_A, owner_id=USER_SUB)
USER_DENY_BODY = evaluate_body(USER_SUB, USER_ROLE, TENANT_B, owner_id=USER_SUB)
CANARY_TYPE = "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~"


def publish_body(owner_id: str) -> dict:
    """The user's publish of an event that `owner_id` owns, in the user's own tenant."""
    return {
        "subject": {"id": USER_SUB, "type": USER_ROLE, "properties": {"tenant_id": TENANT_A}},
        "action": {"name": "produce"},
        "resource": {
            "type": CANARY_TYPE,
            "properties": {
                "event_type_id": CANARY_TYPE,
                "owner_tenant_id": TENANT_A,
                "event_subject_type": USER_ROLE,
                "owner_id": owner_id,
            },
        },
        "context": {
            "tenant_context": {
                "mode": "root_only",
                "root_id": TENANT_A,
                "barrier_mode": "respect",
            },
            "require_constraints": False,
            "supported_properties": ["owner_tenant_id"],
        },
    }


OWN_EVENT_BODY = publish_body(USER_SUB)
FOREIGN_EVENT_BODY = publish_body(WORKER_SUB)
ALLOW = HttpResponse(200, b'{"decision": true, "context": {"constraints": []}}')
DENY = HttpResponse(200, b'{"decision": false, "context": {"constraints": []}}')
ALL_ALLOWED = LoadResult({ALLOW: 10000}, 2.0)


def worker_allow_url(port: str = POLICY_PORT) -> str:
    return f"http://{port}/authz-resolver/v1/evaluate"


def call(url: str, body: dict, headers: dict[str, str]) -> tuple[str, str, dict, dict]:
    return ("POST", url, body, headers)


class FakeTokens:
    def __init__(self):
        self.calls: list[Path] = []

    def __call__(self, run_dir: Path) -> "preflight.Tokens":
        self.calls.append(run_dir)
        return preflight.Tokens(worker=WORKER_TOKEN, user=USER_TOKEN)


@pytest.fixture
def run_dir(tmp_path: Path) -> Path:
    run = tmp_path / "run"
    run.mkdir()
    for name in ("compose.yaml", "profile.resolved.yaml"):
        shutil.copy(GOLDEN / name, run / name)
    shutil.copy(SUITE / "config" / "flight-control.yaml", run / "flight-control.yaml")
    ensure_run_secret(run)
    (run / SECRET_FILE).write_text(INTERNAL_TOKEN_SENTINEL + "\n")
    return run


def boot(monkeypatch) -> None:
    monkeypatch.setattr(preflight, "build_images", lambda run_dir, env: [])
    monkeypatch.setattr(
        preflight, "bring_up", lambda run_dir, run_id, env: "http://127.0.0.1:49153"
    )


def stop_quietly(monkeypatch) -> None:
    monkeypatch.setattr(preflight, "tear_down", lambda run_dir, env: None)


def env_of(commands: FakeCommands, http: FakeHttp) -> StackEnv:
    return StackEnv(commands=commands, http=http, clock=FakeClock(0.0))


def headers_of(run: Path) -> dict[str, str]:
    return {"X-ToolKit-Internal-Token": INTERNAL_TOKEN_SENTINEL}


def commands_script(run: Path) -> list:
    return [
        (registry(run), OK),
        (port(run, "policy", "8082"), PORT_POLICY),
        (port(run, "eb-standalone-1", "8081"), PORT_BROKER),
    ]


def load_call(run: Path, port: str) -> tuple[str, str, dict, dict, int, float]:
    return ("LOAD", worker_allow_url(port), WORKER_ALLOW_BODY, headers_of(run), 4, 2.0)


def evaluate_script(run: Path, ports: list[str], load: LoadResult = ALL_ALLOWED) -> list:
    headers = headers_of(run)
    entries = [
        (call(worker_allow_url(), WORKER_ALLOW_BODY, headers), ALLOW),
        (call(worker_allow_url(), WORKER_DENY_BODY, headers), DENY),
        (call(worker_allow_url(), USER_ALLOW_BODY, headers), ALLOW),
        (call(worker_allow_url(), USER_DENY_BODY, headers), DENY),
        (call(worker_allow_url(), OWN_EVENT_BODY, headers), ALLOW),
        (call(worker_allow_url(), FOREIGN_EVENT_BODY, headers), DENY),
        (("POST", EVENTS_URL, CANARY_EVENT), HttpResponse(401, b"")),
    ]
    return entries + [(load_call(run, port), load) for port in ports]


def test_preflight_mints_one_token_of_each_identity_class(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    tokens = FakeTokens()
    monkeypatch.setattr(preflight, "mint_identity_tokens", tokens)
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert tokens.calls == [run_dir]
    assert document["floor_evals_per_s"] == 5000.0
    commands.assert_done()
    http.assert_done()


def test_preflight_sends_an_allowed_and_a_denied_evaluate_per_class(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    headers = headers_of(run_dir)
    assert http.calls[:4] == [
        ("POST", worker_allow_url(), WORKER_ALLOW_BODY, headers),
        ("POST", worker_allow_url(), WORKER_DENY_BODY, headers),
        ("POST", worker_allow_url(), USER_ALLOW_BODY, headers),
        ("POST", worker_allow_url(), USER_DENY_BODY, headers),
    ]
    commands.assert_done()
    http.assert_done()


def test_preflight_sends_the_users_own_event_then_one_of_another_owner(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    headers = {"X-ToolKit-Internal-Token": "perf-suite-internal-token-sentinel"}
    url = "http://127.0.0.1:49160/authz-resolver/v1/evaluate"
    context = {
        "tenant_context": {
            "mode": "root_only",
            "root_id": "00000000-0000-0000-0000-00000000000a",
            "barrier_mode": "respect",
        },
        "require_constraints": False,
        "supported_properties": ["owner_tenant_id"],
    }
    subject = {
        "id": "22222222-2222-4222-8222-222222222222",
        "type": "gts.cf.perf.identity.user.v1~",
        "properties": {"tenant_id": "00000000-0000-0000-0000-00000000000a"},
    }
    assert http.calls[4:6] == [
        (
            "POST",
            url,
            {
                "subject": subject,
                "action": {"name": "produce"},
                "resource": {
                    "type": "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~",
                    "properties": {
                        "event_type_id": "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~",
                        "owner_tenant_id": "00000000-0000-0000-0000-00000000000a",
                        "event_subject_type": "gts.cf.perf.identity.user.v1~",
                        "owner_id": "22222222-2222-4222-8222-222222222222",
                    },
                },
                "context": context,
            },
            headers,
        ),
        (
            "POST",
            url,
            {
                "subject": subject,
                "action": {"name": "produce"},
                "resource": {
                    "type": "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~",
                    "properties": {
                        "event_type_id": "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~",
                        "owner_tenant_id": "00000000-0000-0000-0000-00000000000a",
                        "event_subject_type": "gts.cf.perf.identity.user.v1~",
                        "owner_id": "11111111-1111-4111-8111-111111111111",
                    },
                },
                "context": context,
            },
            headers,
        ),
    ]
    commands.assert_done()
    http.assert_done()


@pytest.mark.parametrize(
    ("owner_answers", "message"),
    [
        ([DENY], "the user owner probe was denied"),
        ([ALLOW, ALLOW], "the user owner probe was allowed"),
    ],
    ids=["own-event-denied", "foreign-owner-allowed"],
)
def test_a_policy_without_the_owner_rule_fails_preflight(
    owner_answers, message, run_dir, monkeypatch
):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    headers = headers_of(run_dir)
    owner_calls = [
        call(worker_allow_url(), OWN_EVENT_BODY, headers),
        call(worker_allow_url(), FOREIGN_EVENT_BODY, headers),
    ]
    http = FakeHttp(
        evaluate_script(run_dir, [])[:4] + list(zip(owner_calls, owner_answers))
    )

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == message
    assert not (run_dir / "auth.resolved.json").exists()
    commands.assert_done()
    http.assert_done()


NO_ROLE_TOKEN = token({"sub": USER_SUB, "tenant_id": TENANT_A})


@pytest.mark.parametrize(
    ("tokens", "message"),
    [
        (
            preflight.Tokens(worker=WORKER_TOKEN, user=WORKER_TOKEN),
            "the user token's sub_type is gts.cf.perf.identity.worker.v1~, "
            "expected gts.cf.perf.identity.user.v1~",
        ),
        (
            preflight.Tokens(worker=USER_TOKEN, user=USER_TOKEN),
            "the worker token's sub_type is gts.cf.perf.identity.user.v1~, "
            "expected gts.cf.perf.identity.worker.v1~",
        ),
        (
            preflight.Tokens(worker=WORKER_TOKEN, user=NO_ROLE_TOKEN),
            "the user token's sub_type is None, expected gts.cf.perf.identity.user.v1~",
        ),
    ],
    ids=["user-with-the-worker-role", "worker-with-the-user-role", "user-without-a-role"],
)
def test_a_token_with_another_role_is_refused_before_any_evaluate(
    tokens, message, run_dir, monkeypatch
):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", lambda run_dir: tokens)
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp([])

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == message
    assert http.calls == []
    assert not (run_dir / "auth.resolved.json").exists()
    commands.assert_done()


def test_preflight_measures_the_policy_capacity_per_replica(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    ports = ["127.0.0.1:49160", "127.0.0.1:49161"]
    with_policy_replicas(run_dir, 2)
    commands = FakeCommands(
        [
            (registry(run_dir), OK),
            (port(run_dir, "policy", "8082", index=1), PORT_POLICY),
            (
                port(run_dir, "policy", "8082", index=2),
                CommandResult(0, "127.0.0.1:49161\n", ""),
            ),
            (port(run_dir, "eb-standalone-1", "8081"), PORT_BROKER),
        ]
    )
    http = FakeHttp(evaluate_script(run_dir, ports))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert document["connections"] == 4
    assert document["replicas"] == [
        {"port": 49160, "evals_per_s": 5000.0},
        {"port": 49161, "evals_per_s": 5000.0},
    ]
    assert document["floor_evals_per_s"] == 5000.0
    commands.assert_done()
    http.assert_done()


def test_preflight_measures_the_policy_over_four_connections_at_once(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert http.calls[7:] == [
        (
            "LOAD",
            "http://127.0.0.1:49160/authz-resolver/v1/evaluate",
            {
                "subject": {
                    "id": "11111111-1111-4111-8111-111111111111",
                    "type": "gts.cf.perf.identity.worker.v1~",
                    "properties": {"tenant_id": "00000000-0000-0000-0000-00000000000a"},
                },
                "action": {"name": "produce"},
                "resource": {
                    "type": "gts.cf.core.events.request.v1~",
                    "properties": {"owner_tenant_id": "00000000-0000-0000-0000-00000000000a"},
                },
                "context": {
                    "tenant_context": {
                        "mode": "root_only",
                        "root_id": "00000000-0000-0000-0000-00000000000a",
                        "barrier_mode": "respect",
                    },
                    "require_constraints": False,
                    "supported_properties": ["owner_tenant_id"],
                },
            },
            {"X-ToolKit-Internal-Token": "perf-suite-internal-token-sentinel"},
            4,
            2.0,
        )
    ]
    commands.assert_done()
    http.assert_done()


def test_one_denied_answer_among_the_allowed_fails_preflight(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    load = LoadResult({ALLOW: 9999, DENY: 1}, 2.0)
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT], load=load))

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == (
        "the policy replica on http://127.0.0.1:49160 denied the capacity probe"
    )
    assert not (run_dir / "policy.resolved.capacity").exists()
    commands.assert_done()
    http.assert_done()


def test_a_refused_answer_under_load_fails_preflight(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    load = LoadResult({ALLOW: 9999, HttpResponse(503, b""): 1}, 2.0)
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT], load=load))

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == "the policy evaluate answered 503"
    assert not (run_dir / "policy.resolved.capacity").exists()
    commands.assert_done()
    http.assert_done()


def test_preflight_writes_the_resolved_capacity_document(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert document == {
        "declared_evals_per_s": 2000,
        "window_seconds": 2.0,
        "connections": 4,
        "replicas": [{"port": 49160, "evals_per_s": 5000.0}],
        "floor_evals_per_s": 5000.0,
    }
    written = (run_dir / "policy.resolved.capacity").read_text()
    assert written == json.dumps(document, indent=2) + "\n"
    commands.assert_done()
    http.assert_done()


def test_an_allow_probe_the_policy_denies_fails_preflight_and_still_tears_down(
    run_dir, monkeypatch
):
    boot(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(
        commands_script(run_dir)
        + [(compose(run_dir, "down", "--volumes", "--remove-orphans"), OK)]
    )
    headers = headers_of(run_dir)
    http = FakeHttp([(call(worker_allow_url(), WORKER_ALLOW_BODY, headers), DENY)])

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == "the worker allow probe was denied"
    assert commands.calls[-1] == compose(run_dir, "down", "--volumes", "--remove-orphans")
    commands.assert_done()
    http.assert_done()


def test_a_deny_probe_the_policy_allows_fails_preflight(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    headers = headers_of(run_dir)
    http = FakeHttp(
        [
            (call(worker_allow_url(), WORKER_ALLOW_BODY, headers), ALLOW),
            (call(worker_allow_url(), WORKER_DENY_BODY, headers), ALLOW),
        ]
    )

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == "the worker deny probe was allowed"
    commands.assert_done()
    http.assert_done()


def test_a_measured_capacity_below_the_declared_value_fails_preflight(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(
        evaluate_script(run_dir, [POLICY_PORT], load=LoadResult({ALLOW: 10}, 2.0))
    )

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == (
        "the policy replica on port 49160 measured 5.0 evals/s, below the declared 2000"
    )
    assert not (run_dir / "policy.resolved.capacity").exists()
    commands.assert_done()
    http.assert_done()


def test_preflight_records_the_allow_deny_and_401_canary_evidence(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert http.calls[6] == ("POST", EVENTS_URL, CANARY_EVENT)
    assert (run_dir / "auth.resolved.json").read_text() == (
        "{\n"
        '  "policy": {\n'
        '    "worker": {\n'
        '      "allow": true,\n'
        '      "deny": false\n'
        "    },\n"
        '    "user": {\n'
        '      "allow": true,\n'
        '      "deny": false\n'
        "    }\n"
        "  },\n"
        '  "broker": {\n'
        '    "unauthorized": 401\n'
        "  }\n"
        "}\n"
    )
    commands.assert_done()
    http.assert_done()


def test_a_broker_that_lets_a_publish_without_a_bearer_through_fails_preflight(
    run_dir, monkeypatch
):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    headers = headers_of(run_dir)
    http = FakeHttp(
        [
            (call(worker_allow_url(), WORKER_ALLOW_BODY, headers), ALLOW),
            (call(worker_allow_url(), WORKER_DENY_BODY, headers), DENY),
            (call(worker_allow_url(), USER_ALLOW_BODY, headers), ALLOW),
            (call(worker_allow_url(), USER_DENY_BODY, headers), DENY),
            (call(worker_allow_url(), OWN_EVENT_BODY, headers), ALLOW),
            (call(worker_allow_url(), FOREIGN_EVENT_BODY, headers), DENY),
            (("POST", EVENTS_URL, CANARY_EVENT), HttpResponse(200, b"{}")),
        ]
    )

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http))

    assert str(error.value) == "a publish without a bearer answered 200, expected 401"
    assert not (run_dir / "auth.resolved.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_publish_without_a_bearer_is_refused_with_401():
    body = {"type": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "tenant_id": TENANT_A}
    http = FakeHttp([(("POST", EVENTS_URL, body), HttpResponse(401, b""))])

    status = stack.refuse_without_bearer(
        BROKER_BASE, body, env_of(FakeCommands([]), http)
    )

    assert status == 401
    assert http.calls == [("POST", "http://127.0.0.1:49153/event-broker/v1/events", body)]
    http.assert_done()


def test_the_401_probe_reports_any_other_status_instead_of_treating_it_as_a_refusal():
    body = {"type": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "tenant_id": TENANT_A}
    http = FakeHttp([(("POST", EVENTS_URL, body), HttpResponse(403, b""))])

    with pytest.raises(StackError) as error:
        stack.refuse_without_bearer(BROKER_BASE, body, env_of(FakeCommands([]), http))

    assert str(error.value) == "a publish without a bearer answered 403, expected 401"
    http.assert_done()
