import base64
import json
import shutil
from pathlib import Path

import pytest

from fakes import FakeCommands, FakeHttp
from runner import preflight, stack
from runner.env import CommandResult, HttpResponse, StackEnv
from runner.secrets import SECRET_FILE, ensure_run_secret
from runner.stack import StackError
from test_stack import compose, registry

SUITE = Path(__file__).resolve().parents[1]
GOLDEN = SUITE / "tests" / "golden" / "validation"
RUN_ID = "00000000-0000-4000-8000-000000000001"
# A fixed, non-secret value: runner/preflight.py:80 reads the same file, so the red prints this.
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
# 5000 evals/s over the 2.0s window: one evaluate every 0.2ms of the stepped clock.
CAPACITY_EVALS = 10000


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
ALLOW = HttpResponse(200, b'{"decision": true, "context": {"constraints": []}}')
DENY = HttpResponse(200, b'{"decision": false, "context": {"constraints": []}}')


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


class SteppingClock:
    """`monotonic` returns the next scripted value, so a capacity window ends on a known count."""

    def __init__(self, values: list[float]):
        self._values = iter(values)

    def monotonic(self) -> float:
        return next(self._values)

    def sleep(self, seconds: float) -> None:
        raise AssertionError(f"unexpected sleep {seconds}")


def capacity_window(start: float, evals: int = CAPACITY_EVALS) -> list[float]:
    """One replica's clock: `start`, then each evaluate's end, the last exactly `start + 2.0`."""
    return [start] + [start + 2.0 * i / evals for i in range(1, evals + 1)]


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


def env_of(commands: FakeCommands, http: FakeHttp, clock: SteppingClock) -> StackEnv:
    return StackEnv(commands=commands, http=http, clock=clock)


def headers_of(run: Path) -> dict[str, str]:
    return {"X-ToolKit-Internal-Token": INTERNAL_TOKEN_SENTINEL}


def commands_script(run: Path, port_answer: CommandResult = PORT_POLICY) -> list:
    return [
        (registry(run), OK),
        (compose(run, "port", "policy", "8082"), port_answer),
        (compose(run, "port", "eb-standalone-1", "8081"), PORT_BROKER),
    ]


def evaluate_script(run: Path, ports: list[str], evals: int = CAPACITY_EVALS) -> list:
    headers = headers_of(run)
    entries = [
        (call(worker_allow_url(), WORKER_ALLOW_BODY, headers), ALLOW),
        (call(worker_allow_url(), WORKER_DENY_BODY, headers), DENY),
        (call(worker_allow_url(), USER_ALLOW_BODY, headers), ALLOW),
        (call(worker_allow_url(), USER_DENY_BODY, headers), DENY),
        (("POST", EVENTS_URL, CANARY_EVENT), HttpResponse(401, b"")),
    ]
    for port in ports:
        url = worker_allow_url(port)
        entries += [(call(url, WORKER_ALLOW_BODY, headers), ALLOW)] * evals
    return entries


def test_preflight_mints_one_token_of_each_identity_class(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    tokens = FakeTokens()
    monkeypatch.setattr(preflight, "mint_identity_tokens", tokens)
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))
    clock = SteppingClock(capacity_window(0.0))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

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
    clock = SteppingClock(capacity_window(0.0))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    headers = headers_of(run_dir)
    assert http.calls[:4] == [
        ("POST", worker_allow_url(), WORKER_ALLOW_BODY, headers),
        ("POST", worker_allow_url(), WORKER_DENY_BODY, headers),
        ("POST", worker_allow_url(), USER_ALLOW_BODY, headers),
        ("POST", worker_allow_url(), USER_DENY_BODY, headers),
    ]
    commands.assert_done()
    http.assert_done()


def test_preflight_measures_the_policy_capacity_per_replica(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    ports = ["127.0.0.1:49160", "127.0.0.1:49161"]
    commands = FakeCommands(
        commands_script(run_dir, CommandResult(0, "127.0.0.1:49160\n127.0.0.1:49161\n", ""))
    )
    http = FakeHttp(evaluate_script(run_dir, ports))
    clock = SteppingClock(capacity_window(0.0) + capacity_window(2.0))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    assert document["replicas"] == [
        {"port": 49160, "evals_per_s": 5000.0},
        {"port": 49161, "evals_per_s": 5000.0},
    ]
    assert document["floor_evals_per_s"] == 5000.0
    commands.assert_done()
    http.assert_done()


def test_preflight_writes_the_resolved_capacity_document(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT]))
    clock = SteppingClock(capacity_window(0.0))

    document = preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    assert document == {
        "declared_evals_per_s": 2000,
        "window_seconds": 2.0,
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
    clock = SteppingClock([])

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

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
    clock = SteppingClock([])

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    assert str(error.value) == "the worker deny probe was allowed"
    commands.assert_done()
    http.assert_done()


def test_a_measured_capacity_below_the_declared_value_fails_preflight(run_dir, monkeypatch):
    boot(monkeypatch)
    stop_quietly(monkeypatch)
    monkeypatch.setattr(preflight, "mint_identity_tokens", FakeTokens())
    commands = FakeCommands(commands_script(run_dir))
    http = FakeHttp(evaluate_script(run_dir, [POLICY_PORT], evals=10))
    clock = SteppingClock(capacity_window(0.0, evals=10))

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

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
    clock = SteppingClock(capacity_window(0.0))

    preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    assert http.calls[4] == ("POST", EVENTS_URL, CANARY_EVENT)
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
            (("POST", EVENTS_URL, CANARY_EVENT), HttpResponse(200, b"{}")),
        ]
    )
    clock = SteppingClock([])

    with pytest.raises(preflight.PreflightError) as error:
        preflight.preflight(run_dir, RUN_ID, env_of(commands, http, clock))

    assert str(error.value) == "a publish without a bearer answered 200, expected 401"
    assert not (run_dir / "auth.resolved.json").exists()
    commands.assert_done()
    http.assert_done()


def test_a_publish_without_a_bearer_is_refused_with_401():
    body = {"type": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "tenant_id": TENANT_A}
    http = FakeHttp([(("POST", EVENTS_URL, body), HttpResponse(401, b""))])
    clock = SteppingClock([])

    status = stack.refuse_without_bearer(
        BROKER_BASE, body, env_of(FakeCommands([]), http, clock)
    )

    assert status == 401
    assert http.calls == [("POST", "http://127.0.0.1:49153/event-broker/v1/events", body)]
    http.assert_done()


def test_the_401_probe_reports_any_other_status_instead_of_treating_it_as_a_refusal():
    body = {"type": "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~", "tenant_id": TENANT_A}
    http = FakeHttp([(("POST", EVENTS_URL, body), HttpResponse(403, b""))])
    clock = SteppingClock([])

    with pytest.raises(StackError) as error:
        stack.refuse_without_bearer(BROKER_BASE, body, env_of(FakeCommands([]), http, clock))

    assert str(error.value) == "a publish without a bearer answered 403, expected 401"
    http.assert_done()
