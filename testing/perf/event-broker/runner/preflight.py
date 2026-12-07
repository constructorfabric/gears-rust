"""Proves a run's auth plane before the workload: one token per identity class, a real allow
and a real deny per class, the 8-event-type registry, and the policy capacity per replica."""

import base64
import json
import os
import time
from dataclasses import dataclass
from pathlib import Path

import yaml

from runner.env import StackEnv, real_env
from runner.render import BROKER, BROKER_PORT
from runner.secrets import read_run_secret
from runner.stack import (
    CA_PEM,
    POLICY,
    POLICY_PORT,
    StackError,
    assert_registry_complete,
    bring_up,
    build_images,
    expected_entities,
    published_ports,
    refuse_without_bearer,
    tear_down,
)
from runner.tokens import mint_user, mint_worker

CAPACITY_WINDOW_SECONDS = 2.0
AUTH_EVIDENCE = "auth.resolved.json"
# A publish body the authn layer refuses before it reads the payload.
CANARY_EVENT_TYPE = "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~"
USER_ROLE = "gts.cf.perf.identity.user.v1~"
WORKER_ROLE = "gts.cf.perf.identity.worker.v1~"
REQUEST_RESOURCE = "gts.cf.core.events.request.v1~"
OWNER_TENANT_ID = "owner_tenant_id"
OWNER_ID = "owner_id"
_INTERNAL_TOKEN_HEADER = "X-ToolKit-Internal-Token"


class PreflightError(Exception):
    """A preflight probe answered the wrong way, or a replica measured too little capacity."""


@dataclass(frozen=True)
class Tokens:
    """One minted token per identity class; neither value reaches a message or a file."""

    worker: str
    user: str


def mint_identity_tokens(run_dir: Path) -> Tokens:
    """The first tenant's worker (`client_credentials`) and first user (password) token."""
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    real = real_env()
    environment = dict(os.environ)
    ca_pem = run_dir / CA_PEM
    worker = mint_worker(
        profile, 0, env=environment, http=real.http, now_ns=time.time_ns(), ca_pem=ca_pem
    )
    user = mint_user(
        profile, 0, 1, env=environment, http=real.http, now_ns=time.time_ns(), ca_pem=ca_pem
    )
    return Tokens(worker=worker.value, user=user.value)


def probe(run_dir: Path, env: StackEnv) -> dict:
    """The post-boot preflight: one token per class, the four evaluates and the broker 401
    canary, per-replica capacity, and `auth.resolved.json` beside
    `policy.resolved.capacity`. The caller owns the stack."""
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    auth = profile["auth"]
    declared = auth["topology"]["policy"]["capacity_evals_per_s"]
    flight_control = yaml.safe_load((run_dir / "flight-control.yaml").read_text())
    assert_registry_complete(run_dir, expected_entities(flight_control), env)
    tokens = mint_identity_tokens(run_dir)
    headers = {_INTERNAL_TOKEN_HEADER: read_run_secret(run_dir)}
    bases = [
        f"http://{line}" for line in published_ports(run_dir, POLICY, POLICY_PORT, env)
    ]
    broker = f"http://{published_ports(run_dir, BROKER, BROKER_PORT, env)[0]}"
    url = f"{bases[0]}/authz-resolver/v1/evaluate"
    worker = _subject(tokens.worker)
    user = _subject(tokens.user)
    tenant = worker["properties"]["tenant_id"]
    other = _other_tenant(auth, tenant)
    worker_allow = _probe(
        url, _evaluate_body(worker, tenant), headers, env, WORKER_ROLE, expect=True
    )
    worker_deny = _probe(
        url, _evaluate_body(worker, other), headers, env, WORKER_ROLE, expect=False
    )
    user_allow = _probe(
        url,
        _evaluate_body(user, tenant, owner_id=user["id"]),
        headers,
        env,
        USER_ROLE,
        expect=True,
    )
    user_deny = _probe(
        url,
        _evaluate_body(user, other, owner_id=user["id"]),
        headers,
        env,
        USER_ROLE,
        expect=False,
    )
    try:
        canary = refuse_without_bearer(broker, _canary_event(tenant), env)
    except StackError as error:
        raise PreflightError(str(error)) from error
    replicas = [
        _capacity(base, _evaluate_body(worker, tenant), headers, env) for base in bases
    ]
    lowest = min(replicas, key=lambda replica: replica["evals_per_s"])
    if lowest["evals_per_s"] < declared:
        raise PreflightError(
            f"the policy replica on port {lowest['port']} measured "
            f"{lowest['evals_per_s']} evals/s, below the declared {declared}"
        )
    evidence = {
        "policy": {
            "worker": {"allow": worker_allow, "deny": worker_deny},
            "user": {"allow": user_allow, "deny": user_deny},
        },
        "broker": {"unauthorized": canary},
    }
    (run_dir / AUTH_EVIDENCE).write_text(json.dumps(evidence, indent=2) + "\n")
    document = {
        "declared_evals_per_s": declared,
        "window_seconds": CAPACITY_WINDOW_SECONDS,
        "replicas": replicas,
        "floor_evals_per_s": lowest["evals_per_s"],
    }
    (run_dir / "policy.resolved.capacity").write_text(json.dumps(document, indent=2) + "\n")
    return document


def preflight(
    run_dir: Path, run_id: str, env: StackEnv, *, teardown: bool = True
) -> dict:
    """Builds the images, brings the stack up and probes it; `teardown` removes it."""
    build_images(run_dir, env)
    bring_up(run_dir, run_id, env)
    try:
        return probe(run_dir, env)
    finally:
        if teardown:
            tear_down(run_dir, env)


def _claims(token: str) -> dict:
    """A token's payload; the run's own IdP minted it one call earlier, so no signature
    check and no JWT dependency."""
    payload = token.split(".")[1]
    padded = payload + "=" * (-len(payload) % 4)
    return json.loads(base64.urlsafe_b64decode(padded))


def _subject(token: str) -> dict:
    claims = _claims(token)
    return {
        "id": claims["sub"],
        "type": claims["sub_type"],
        "properties": {"tenant_id": claims["tenant_id"]},
    }


def _evaluate_body(subject: dict, owner_tenant_id: str, owner_id: str | None = None) -> dict:
    properties = {OWNER_TENANT_ID: owner_tenant_id}
    if owner_id is not None:
        properties[OWNER_ID] = owner_id
    return {
        "subject": subject,
        "action": {"name": "produce"},
        "resource": {"type": REQUEST_RESOURCE, "properties": properties},
        "context": {
            "tenant_context": {
                "mode": "root_only",
                "root_id": subject["properties"]["tenant_id"],
                "barrier_mode": "respect",
            },
            "require_constraints": False,
            "supported_properties": [OWNER_TENANT_ID],
        },
    }


def _canary_event(tenant: str) -> dict:
    """A publish the authn layer refuses before it reads the payload; the tenant is the
    worker's, so the request is one the measured identity could make."""
    return {"type": CANARY_EVENT_TYPE, "subject_tenant": tenant}


def _other_tenant(auth: dict, tenant: str) -> str:
    for entry in auth["tenants"]:
        if entry["id"] != tenant:
            return entry["id"]
    raise PreflightError("the profile carries one tenant; a deny probe needs two")


def _probe(
    url: str,
    body: dict,
    headers: dict[str, str],
    env: StackEnv,
    role: str,
    *,
    expect: bool,
) -> bool:
    decision = _decide(url, body, headers, env)
    klass = role.removeprefix("gts.cf.perf.").removesuffix(".v1~").rsplit(".", 1)[-1]
    if expect and not decision:
        raise PreflightError(f"the {klass} allow probe was denied")
    if not expect and decision:
        raise PreflightError(f"the {klass} deny probe was allowed")
    return decision


def _decide(url: str, body: dict, headers: dict[str, str], env: StackEnv) -> bool:
    response = env.http.post_json(url, body, headers=headers)
    if not 200 <= response.status < 300:
        raise PreflightError(f"the policy evaluate answered {response.status}")
    try:
        decision = json.loads(response.body)["decision"]
    except (ValueError, KeyError, TypeError) as error:
        raise PreflightError("the policy evaluate is not a decision") from error
    if not isinstance(decision, bool):
        raise PreflightError("the policy evaluate is not a decision")
    return decision


def _capacity(base: str, body: dict, headers: dict[str, str], env: StackEnv) -> dict:
    """Allowed evaluates in a tight loop for the window; `count / elapsed` is the rate."""
    url = f"{base}/authz-resolver/v1/evaluate"
    start = env.clock.monotonic()
    now = start
    count = 0
    while now - start < CAPACITY_WINDOW_SECONDS:
        if not _decide(url, body, headers, env):
            raise PreflightError(f"the policy replica on {base} denied the capacity probe")
        count += 1
        now = env.clock.monotonic()
    port = int(base.rsplit(":", 1)[-1])
    return {"port": port, "evals_per_s": count / (now - start)}
