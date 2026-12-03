"""Proves a run's auth plane before the workload: one token per identity class, a real allow
and a real deny per class, the owner rule on a user's publish, a registry that excluded no event
type, and the policy capacity per replica."""

import base64
import json
import os
import time
from dataclasses import dataclass
from pathlib import Path

import yaml

from runner.env import HttpResponse, StackEnv, real_env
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
    published_ports,
    refuse_without_bearer,
    tear_down,
)
from runner.tokens import mint_user, mint_worker

CAPACITY_WINDOW_SECONDS = 2.0
# The shipped policy replica served more evaluates to 4 connections than to 1 or 8.
CAPACITY_CONNECTIONS = 4
AUTH_EVIDENCE = "auth.resolved.json"
# No profile renders this type, and nothing looks it up: the authn layer refuses the canary
# publish before it reads the payload, and the policy knows no event types.
CANARY_EVENT_TYPE = "gts.cf.core.events.event.v1~cf.perf.canary.flat.v1~"
USER_ROLE = "gts.cf.perf.identity.user.v1~"
WORKER_ROLE = "gts.cf.perf.identity.worker.v1~"
REQUEST_RESOURCE = "gts.cf.core.events.request.v1~"
OWNER_TENANT_ID = "owner_tenant_id"
OWNER_ID = "owner_id"
# The policy applies its owner rule only to a publish that names this property.
EVENT_SUBJECT_TYPE = "event_subject_type"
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
    """The post-boot preflight: one token per class with that class's role, an allow and a deny
    per class, the user's own event allowed and another owner's denied, the broker 401 canary,
    per-replica capacity, and `auth.resolved.json` beside `policy.resolved.capacity`. The caller
    owns the stack."""
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    auth = profile["auth"]
    declared = auth["topology"]["policy"]["capacity_evals_per_s"]
    assert_registry_complete(run_dir, env)
    tokens = mint_identity_tokens(run_dir)
    headers = {_INTERNAL_TOKEN_HEADER: read_run_secret(run_dir)}
    bases = [
        f"http://{line}" for line in published_ports(run_dir, POLICY, POLICY_PORT, env)
    ]
    broker = f"http://{published_ports(run_dir, BROKER, BROKER_PORT, env)[0]}"
    url = f"{bases[0]}/authz-resolver/v1/evaluate"
    worker = _subject("worker", tokens.worker, WORKER_ROLE)
    user = _subject("user", tokens.user, USER_ROLE)
    tenant = worker["properties"]["tenant_id"]
    other = _other_tenant(auth, tenant)
    worker_allow = _probe(
        url, _evaluate_body(worker, tenant), headers, env, "worker allow", expect=True
    )
    worker_deny = _probe(
        url, _evaluate_body(worker, other), headers, env, "worker deny", expect=False
    )
    user_allow = _probe(
        url,
        _evaluate_body(user, tenant, owner_id=user["id"]),
        headers,
        env,
        "user allow",
        expect=True,
    )
    user_deny = _probe(
        url,
        _evaluate_body(user, other, owner_id=user["id"]),
        headers,
        env,
        "user deny",
        expect=False,
    )
    # The allow proves the body is well formed; without it a malformed one would pass as the deny.
    for owner_id, expect in ((user["id"], True), (worker["id"], False)):
        _probe(url, _publish_body(user, owner_id), headers, env, "user owner", expect=expect)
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
        "connections": CAPACITY_CONNECTIONS,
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


def _subject(klass: str, token: str, role: str) -> dict:
    """The evaluate subject of `klass`'s token, which must carry `role`, or the probes would
    record the other class's rules as this one's evidence."""
    claims = _claims(token)
    if claims.get("sub_type") != role:
        raise PreflightError(
            f"the {klass} token's sub_type is {claims.get('sub_type')}, expected {role}"
        )
    return {
        "id": claims["sub"],
        "type": role,
        "properties": {"tenant_id": claims["tenant_id"]},
    }


def _evaluate_body(subject: dict, owner_tenant_id: str, owner_id: str | None = None) -> dict:
    properties = {OWNER_TENANT_ID: owner_tenant_id}
    if owner_id is not None:
        properties[OWNER_ID] = owner_id
    return _produce_body(subject, REQUEST_RESOURCE, properties)


def _publish_body(user: dict, owner_id: str) -> dict:
    """The broker's type check for `user` publishing an event of `owner_id` in its own tenant."""
    properties = {
        "event_type_id": CANARY_EVENT_TYPE,
        OWNER_TENANT_ID: user["properties"]["tenant_id"],
        EVENT_SUBJECT_TYPE: user["type"],
        OWNER_ID: owner_id,
    }
    return _produce_body(user, CANARY_EVENT_TYPE, properties)


def _produce_body(subject: dict, resource_type: str, properties: dict) -> dict:
    return {
        "subject": subject,
        "action": {"name": "produce"},
        "resource": {"type": resource_type, "properties": properties},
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
    name: str,
    *,
    expect: bool,
) -> bool:
    decision = _decide(url, body, headers, env)
    if decision != expect:
        raise PreflightError(f"the {name} probe was {'allowed' if decision else 'denied'}")
    return decision


def _decide(url: str, body: dict, headers: dict[str, str], env: StackEnv) -> bool:
    return _decision(env.http.post_json(url, body, headers=headers))


def _decision(response: HttpResponse) -> bool:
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
    """The rate of allowed evaluates that the replica on `base` serves to `CAPACITY_CONNECTIONS`
    connections at once. The probe's own client may be the limit, so it is a lower bound."""
    load = env.http.post_json_load(
        f"{base}/authz-resolver/v1/evaluate",
        body,
        headers,
        connections=CAPACITY_CONNECTIONS,
        seconds=CAPACITY_WINDOW_SECONDS,
    )
    for answer in load.answers:
        if not _decision(answer):
            raise PreflightError(f"the policy replica on {base} denied the capacity probe")
    port = int(base.rsplit(":", 1)[-1])
    return {"port": port, "evals_per_s": sum(load.answers.values()) / load.seconds}
