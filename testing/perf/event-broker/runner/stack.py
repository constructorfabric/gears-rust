"""Builds, starts and removes a rendered run's docker compose stack."""

import hashlib
import json
import os
import re
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from uuid import NAMESPACE_URL, uuid5

import yaml

from keycloak.bootstrap import apply_bootstrap, bootstrap_plan
from keycloak.realm import REALM
from runner.env import Http, HttpResponse, StackEnv, real_env
from runner.render import BROKER, BROKER_PORT, EVENT_BASE, TOPIC_BASE
from runner.tokens import mint_worker

PRODUCER_RESOURCE = "gts.cf.core.events.producer.v1~"
# Unregistered producer of the profile's worker class (profiles/validation.yaml auth.tenants).
PROBE_SUBJECT_TYPE = "gts.cf.perf.identity.worker.v1~"
READYZ_TIMEOUT_SECONDS = 180
# The auth plane's bound: the Keycloak fragment's healthcheck budget (a 20s start period plus
# 60 x 2s retries) plus the services that wait on the realm.
AUTH_READYZ_TIMEOUT_SECONDS = 180
ENTITIES_TIMEOUT_SECONDS = 60
PROVISIONING_TIMEOUT_SECONDS = 60
POLL_INTERVAL_SECONDS = 0.5
# The broker's largest list page (`MAX_LIMIT` in the gear's REST pagination).
_PAGE_LIMIT = 200
# Bounds the pages one listing follows (200k ids), so a broker that keeps answering a fresh
# cursor cannot hold a poll forever.
_MAX_PAGES = 1000
# Stands for a secret in an error text, as in `inspect.json`.
_REDACTED = "<redacted>"
_PORT = re.compile(r"^127\.0\.0\.1:([0-9]+)$")
FLIGHT_CONTROL = "flight-control"
FLIGHT_CONTROL_PORT = 8087
POLICY = "policy"
POLICY_PORT = 8082
# The fragment publishes the fixed host port 8443, so one stack runs at a time.
KEYCLOAK_PUBLISHED = "https://127.0.0.1:8443"
KEYCLOAK_REALM_URL = f"{KEYCLOAK_PUBLISHED}/realms/{REALM}"
# The Keycloak probe trusts the run's own CA, not the system store.
CA_PEM = Path("keycloak") / "certs" / "ca.pem"


class StackError(Exception):
    """A stack step failed; `str(error)` is the whole message."""


@dataclass(frozen=True)
class Entities:
    topics: list[str]
    # Without the `gts://` prefix, as the broker lists them.
    event_types: list[str]
    # topic -> its first event type, the one its provisioning probe publishes.
    probe_types: dict[str, str]


@dataclass(frozen=True)
class _Poll:
    """One poll's outcome; `failure` is the timeout message if the wait ends on it."""

    done: bool
    failure: str


def image_tag(repo_root: Path, env: StackEnv) -> str:
    """The HEAD sha, plus a hash of the uncommitted changes when the tree is dirty, so an
    unchanged tree reuses its image."""
    sha = _git(repo_root, env, "rev-parse", "--short=12", "HEAD").strip()
    diff = _git(
        repo_root, env, "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--binary", "HEAD"
    )
    listed = _git(repo_root, env, "ls-files", "--others", "--exclude-standard", "-z")
    untracked = sorted(path for path in listed.split("\0") if path)
    if not diff and not untracked:
        return sha
    digest = hashlib.sha256(_raw(diff))
    for path in untracked:
        digest.update(_raw(path) + b"\0" + _untracked_content(repo_root, path) + b"\0")
    return f"{sha}-{digest.hexdigest()[:12]}"


def built_images(compose: dict) -> list[str]:
    return [service["image"] for service in compose["services"].values() if "build" in service]


def expected_entities(broker_config: dict) -> Entities:
    entities = broker_config["gears"]["types-registry"]["config"]["entities"]
    topics = [e["id"] for e in entities if e.get("id", "").startswith(TOPIC_BASE)]
    event_types = []
    probe_types = {}
    bases = {f"gts://{EVENT_BASE}", f"gts://{TOPIC_BASE}"}
    for entity in entities:
        schema_id = entity.get("$id", "")
        if schema_id in bases or not schema_id.startswith(f"gts://{EVENT_BASE}"):
            continue
        event_type = schema_id.removeprefix("gts://")
        event_types.append(event_type)
        probe_types.setdefault(entity["x-gts-traits"]["topic"], event_type)
    return Entities(topics=topics, event_types=event_types, probe_types=probe_types)


def check_images(compose: dict, env: StackEnv) -> None:
    """Refuses to start a stack whose built images are missing."""
    for image in built_images(compose):
        if not _image_exists(image, env):
            raise StackError(f"image {image} is not built; run perf.py build first")


def build_images(run_dir: Path, env: StackEnv) -> list[str]:
    compose = _compose(run_dir)
    missing = [image for image in built_images(compose) if not _image_exists(image, env)]
    if not missing:
        return []
    code = env.commands.stream(_prefix(run_dir) + ["build"])
    if code != 0:
        raise StackError(f"docker compose build failed with exit code {code}")
    return missing


def bring_up(run_dir: Path, run_id: str, env: StackEnv) -> str:
    """Starts the stack and waits until the auth plane and the broker serve their readiness,
    then until the broker serves every rendered entity on a provisioned topic; returns the
    broker's base URL."""
    compose = _compose(run_dir)
    check_images(compose, env)
    prefix = _prefix(run_dir)
    code = env.commands.stream(prefix + ["up", "--detach", "--no-build"])
    if code != 0:
        raise StackError(f"docker compose up failed with exit code {code}")
    keycloak_seconds = _wait(
        run_dir, env, AUTH_READYZ_TIMEOUT_SECONDS, lambda: _poll_keycloak(run_dir, env)
    )
    bootstrap_realm(run_dir, env)
    flight_control_base = _published_base(
        run_dir, FLIGHT_CONTROL, FLIGHT_CONTROL_PORT, env
    )
    flight_control_failure = _readyz_failure(
        FLIGHT_CONTROL, AUTH_READYZ_TIMEOUT_SECONDS, flight_control_base
    )
    flight_control_seconds = _wait(
        run_dir,
        env,
        AUTH_READYZ_TIMEOUT_SECONDS,
        lambda: _poll_readyz(flight_control_base, flight_control_failure, env),
    )
    policy_bases = [
        f"http://{line}" for line in published_ports(run_dir, POLICY, POLICY_PORT, env)
    ]
    policy_seconds = _wait(
        run_dir,
        env,
        AUTH_READYZ_TIMEOUT_SECONDS,
        lambda: _poll_all_readyz(policy_bases, POLICY, AUTH_READYZ_TIMEOUT_SECONDS, env),
    )
    base = _published_base(run_dir, BROKER, BROKER_PORT, env)
    broker_failure = f"{BROKER} not ready within {READYZ_TIMEOUT_SECONDS}s (GET /readyz)"
    readyz_seconds = _wait(
        run_dir,
        env,
        READYZ_TIMEOUT_SECONDS,
        lambda: _poll_readyz(base, broker_failure, env),
    )
    entities = expected_entities(yaml.safe_load((run_dir / "flight-control.yaml").read_text()))
    listed = _Listed(topics=[], event_types=[])
    tenant = _first_tenant(run_dir)
    entities_deadline = env.clock.monotonic() + ENTITIES_TIMEOUT_SECONDS
    entities_seconds = _wait(
        run_dir,
        env,
        ENTITIES_TIMEOUT_SECONDS,
        lambda: _poll_entities(run_dir, base, entities, listed, entities_deadline, env),
    )
    assert_registry_complete(run_dir, env)
    provisioned_seconds = _wait_provisioned(run_dir, run_id, base, entities, tenant, env)

    _write_json(
        run_dir / "stack.json",
        {"project": compose["name"], "run_id": run_id, "endpoints": {BROKER: base}},
    )
    _write_json(
        run_dir / "readiness.json",
        {
            "readyz_seconds": readyz_seconds,
            "keycloak_seconds": keycloak_seconds,
            "flight_control_seconds": flight_control_seconds,
            "policy_seconds": policy_seconds,
            "entities_seconds": entities_seconds,
            "provisioned_seconds": provisioned_seconds,
            "topics": sorted(listed.topics),
            "event_types": sorted(listed.event_types),
        },
    )
    return base


def bootstrap_realm(run_dir: Path, env: StackEnv) -> None:
    """Sets every worker client secret and every user password from the environment, against the
    published Keycloak, before the first token mint; a missing or empty variable raises before
    any request."""
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    plan = bootstrap_plan(profile["auth"])
    plan["server"] = KEYCLOAK_PUBLISHED
    environ = dict(os.environ)
    names = _bootstrap_env_names(plan)
    for name in names:
        if not environ.get(name):
            raise StackError(
                f"bootstrap needs environment variable {name}, which is not set or empty"
            )
    secrets = [environ[name] for name in names if name != plan["admin"]["username_env"]]
    try:
        apply_bootstrap(plan, environ, _KeycloakAdmin(env.http, run_dir / CA_PEM, secrets))
    except ValueError as failure:
        raise StackError(str(failure)) from failure


class _KeycloakAdmin:
    """Adapts the run's `Http` seam to `keycloak.bootstrap`'s `request(method, url, **options)`.
    A refusal's message shows neither one of `secrets` nor the request's bearer."""

    def __init__(self, http: Http, ca_pem: Path, secrets: list[str]):
        self._http = http
        self._ca_pem = ca_pem
        self._secrets = secrets

    def request(self, method, url, *, params=None, json=None, data=None, headers=None):
        if method == "GET":
            response = self._http.get_query(url, params or {}, headers, ca_pem=self._ca_pem)
        elif method == "PUT":
            response = self._http.put_json(url, json, headers, ca_pem=self._ca_pem)
        elif data is not None:
            response = self._http.post_form(url, data, ca_pem=self._ca_pem)
        else:
            response = self._http.post_json(url, json, headers, self._ca_pem)
        if not 200 <= response.status < 300:
            bearer = (headers or {}).get("Authorization", "").removeprefix("Bearer ")
            secrets = [*self._secrets, bearer] if bearer else self._secrets
            raise StackError(_refused_admin_message(method, url, response, secrets))
        return _decoded(response)


def _refused_admin_message(method, url, response, secrets):
    message = f"keycloak admin {method} {url} answered {response.status}"
    detail = _admin_error_detail(response.body, secrets)
    return f"{message}: {detail}" if detail else message


def _admin_error_detail(body, secrets):
    """The error fields of a refused admin request, without the `secrets` they may echo. A value
    is replaced before the JSON escaping and the cap, after which it would no longer match."""
    try:
        problem = json.loads(body) if body else None
    except ValueError:
        return None
    if not isinstance(problem, dict):
        return None
    allowed = {
        key: _redacted(problem[key], secrets)
        for key in ("error", "errorMessage", "error_description")
        if isinstance(problem.get(key), str)
    }
    return json.dumps(allowed)[:200] if allowed else None


def _redacted(text: str, secrets: list[str]) -> str:
    # Longest first, so a secret that starts with another one leaves no tail behind.
    for secret in sorted(secrets, key=len, reverse=True):
        text = text.replace(secret, _REDACTED)
    return text


def _decoded(response: HttpResponse):
    return json.loads(response.body) if response.body else None


def _bootstrap_env_names(plan) -> list[str]:
    names = [plan["admin"]["username_env"], plan["admin"]["password_env"]]
    for step in plan["steps"]:
        names.append(step.get("secret_env", step.get("password_env")))
    return names


def published_ports(
    run_dir: Path, service: str, private_port: int, env: StackEnv
) -> list[str]:
    """The loopback `host:port` lines `docker compose port` publishes for `service`, one per
    replica in index order. Without `--index` the command answers for one replica only."""
    replicas = _compose(run_dir)["services"][service].get("deploy", {}).get("replicas", 1)
    published = []
    for index in range(1, replicas + 1):
        args = ["port", "--index", str(index), service, str(private_port)]
        command = f"docker compose {' '.join(args)}"
        answer = env.commands.capture(_prefix(run_dir) + args)
        if answer.returncode != 0:
            raise StackError(
                f"{command} failed with exit code {answer.returncode}: {answer.stderr.strip()}"
            )
        lines = [line.strip() for line in answer.stdout.splitlines() if line.strip()]
        if not lines:
            raise StackError(f"{command} answered ''")
        for line in lines:
            if not _PORT.match(line):
                raise StackError(f"{command} answered '{line}'")
        published += lines
    return published


def mint_worker_token(run_dir: Path) -> str:
    """Mints the first tenant's worker token against the run's published Keycloak; the value
    reaches no message, no log line and no `stack.json`."""
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    real = real_env()
    return mint_worker(
        profile,
        0,
        env=dict(os.environ),
        http=real.http,
        now_ns=time.time_ns(),
        ca_pem=run_dir / CA_PEM,
    ).value


def assert_registry_complete(run_dir: Path, env: StackEnv) -> None:
    """The broker must have excluded no event type from its registry. That it lists every
    rendered one is `bring_up`'s entity wait."""
    answer = env.commands.capture(_prefix(run_dir) + ["logs", "--no-color", BROKER])
    excluded = [line for line in answer.stdout.splitlines() if "event type excluded" in line]
    if excluded:
        raise StackError("the broker log names an excluded event type: " + "; ".join(excluded))


def refuse_without_bearer(base: str, body: dict, env: StackEnv) -> int:
    """POSTs a publish with no `Authorization`; the broker must answer 401."""
    response = env.http.post_json(f"{base}/event-broker/v1/events", body)
    if response.status != 401:
        raise StackError(
            f"a publish without a bearer answered {response.status}, expected 401"
        )
    return response.status


def save_logs(run_dir: Path, env: StackEnv) -> None:
    """A failed `logs` call saves its stderr as the log instead of raising."""
    logs = run_dir / "logs"
    logs.mkdir(exist_ok=True)
    for service in _compose(run_dir)["services"]:
        argv = _prefix(run_dir) + ["logs", "--no-color", "--timestamps", service]
        result = env.commands.capture(argv)
        text = result.stdout if result.returncode == 0 else result.stderr
        (logs / f"{service}.log").write_bytes(_raw(text))


def tear_down(run_dir: Path, env: StackEnv) -> None:
    result = env.commands.capture(_prefix(run_dir) + ["down", "--volumes", "--remove-orphans"])
    if result.returncode != 0:
        raise StackError(
            f"docker compose down failed with exit code {result.returncode}: "
            f"{result.stderr.strip()}"
        )


@dataclass
class _Listed:
    """What the entity polls last saw, updated in place."""

    topics: list[str]
    event_types: list[str]
    # Why the last token mint could not connect; `None` when it did.
    mint_failure: str | None = None


def _git(repo_root: Path, env: StackEnv, subcommand: str, *args: str) -> str:
    result = env.commands.capture(["git", "-C", str(repo_root), subcommand, *args])
    if result.returncode != 0:
        raise StackError(f"git {subcommand} failed: {result.stderr.strip()}")
    return result.stdout


def _raw(text: str) -> bytes:
    """The bytes `text` was decoded from; `capture` and `os` keep undecodable bytes as
    surrogates."""
    return text.encode("utf-8", "surrogateescape")


def _untracked_content(repo_root: Path, path: str) -> bytes:
    """A file's bytes, a symlink's target as git stores it, or a marker for a nested repo
    (`ls-files` lists one as a directory), whose own state is not part of this tree's."""
    full = repo_root / path
    try:
        if full.is_symlink():
            return b"symlink:" + _raw(os.readlink(full))
        if full.is_dir():
            return b"nested-repo"
        return full.read_bytes()
    except OSError as error:
        raise StackError(f"cannot read untracked file {path}: {error}") from error


def _image_exists(image: str, env: StackEnv) -> bool:
    argv = ["docker", "image", "inspect", "--format", "{{.Id}}", image]
    result = env.commands.capture(argv)
    if result.returncode == 0:
        return True
    if "No such image" in result.stderr:
        return False
    raise StackError(
        f"docker image inspect {image} failed with exit code {result.returncode}: "
        f"{result.stderr.strip()}"
    )


def _compose(run_dir: Path) -> dict:
    return yaml.safe_load((run_dir / "compose.yaml").read_text())


def _prefix(run_dir: Path) -> list[str]:
    compose_file = os.path.abspath(run_dir / "compose.yaml")
    project = _compose(run_dir)["name"]
    return ["docker", "compose", "--project-name", project, "--file", compose_file]


def _write_json(path: Path, document: dict) -> None:
    path.write_text(json.dumps(document, indent=2) + "\n")


def _wait(run_dir: Path, env: StackEnv, timeout: float, poll: Callable[[], _Poll]) -> float:
    """Polls until done; returns the seconds it waited. Each failed poll first checks for
    a container that exited, so a crashed broker fails at once instead of at the timeout."""
    clock = env.clock
    start = clock.monotonic()
    while True:
        outcome = poll()
        if outcome.done:
            return clock.monotonic() - start
        _raise_if_exited(run_dir, env)
        if clock.monotonic() - start >= timeout:
            raise StackError(outcome.failure)
        clock.sleep(POLL_INTERVAL_SECONDS)


def _raise_if_exited(run_dir: Path, env: StackEnv) -> None:
    argv = _prefix(run_dir) + ["ps", "--all", "--status", "exited", "--services"]
    services = [line for line in env.commands.capture(argv).stdout.splitlines() if line.strip()]
    if services:
        service = services[0].strip()
        log = run_dir / "logs" / f"{service}.log"
        raise StackError(f"{service} exited during startup; its log is {log}")


def _poll_readyz(base: str, failure: str, env: StackEnv) -> _Poll:
    try:
        status = env.http.get(f"{base}/readyz").status
    except OSError:
        return _Poll(done=False, failure=failure)
    return _Poll(done=status == 200, failure=failure)


def _poll_all_readyz(
    bases: list[str], service: str, timeout: float, env: StackEnv
) -> _Poll:
    """Every replica's `/readyz`; the first one that is not 200 names its own port."""
    for base in bases:
        poll = _poll_readyz(base, _readyz_failure(service, timeout, base), env)
        if not poll.done:
            return poll
    return _Poll(done=True, failure="")


def _readyz_failure(service: str, timeout: float, base: str) -> str:
    port = base.rsplit(":", 1)[-1]
    return f"{service} not ready within {timeout}s on port {port} (GET /readyz)"


def _poll_keycloak(run_dir: Path, env: StackEnv) -> _Poll:
    failure = (
        f"keycloak not ready within {AUTH_READYZ_TIMEOUT_SECONDS}s (GET /realms/{REALM})"
    )
    try:
        status = env.http.get(KEYCLOAK_REALM_URL, ca_pem=run_dir / CA_PEM).status
    except OSError:
        return _Poll(done=False, failure=failure)
    return _Poll(done=status == 200, failure=failure)


def _published_base(
    run_dir: Path, service: str, private_port: int, env: StackEnv
) -> str:
    """The first published port of a single-replica service, as a URL."""
    return f"http://{published_ports(run_dir, service, private_port, env)[0]}"


def _first_tenant(run_dir: Path) -> str:
    profile = yaml.safe_load((run_dir / "profile.resolved.yaml").read_text())
    return profile["auth"]["tenants"][0]["id"]


def _poll_entities(
    run_dir: Path,
    base: str,
    entities: Entities,
    listed: _Listed,
    deadline: float,
    env: StackEnv,
) -> _Poll:
    """Lists the topics and the event types with a token of its own, which a short
    `access_token_lifetime` cannot expire between polls. A mint that cannot connect fails the
    poll. A listing not asked for before `deadline` keeps its last answer, so the timeout names
    what the broker really left out."""
    if env.clock.monotonic() < deadline:
        _refresh_listed(run_dir, base, listed, deadline, env)
    missing_topics = [t for t in entities.topics if t not in listed.topics]
    missing_types = [t for t in entities.event_types if t not in listed.event_types]
    failure = (
        f"entities not listed within {ENTITIES_TIMEOUT_SECONDS}s: "
        f"topics missing [{', '.join(missing_topics)}], "
        f"event types missing [{', '.join(missing_types)}]"
    )
    if listed.mint_failure is not None:
        failure += f"; the last token mint failed: {listed.mint_failure}"
    return _Poll(done=not missing_topics and not missing_types, failure=failure)


def _refresh_listed(
    run_dir: Path, base: str, listed: _Listed, deadline: float, env: StackEnv
) -> None:
    try:
        token = mint_worker_token(run_dir)
    except OSError as error:
        listed.mint_failure = str(error)
        return
    listed.mint_failure = None
    for ids, path in ((listed.topics, "topics"), (listed.event_types, "event-types")):
        if env.clock.monotonic() < deadline:
            ids[:] = _list_ids(f"{base}/event-broker/v1/{path}", token, deadline, env)


def _list_ids(url: str, token: str, deadline: float, env: StackEnv) -> list[str]:
    """The ids of a paginated list; the broker's listing routes require the worker bearer. The
    listing ends early on a page that fails to arrive, is not 200 or is not the documented
    shape, on a cursor it already followed, after `_MAX_PAGES` pages, or at `deadline`, from
    which on it asks for no further page; an entity it then misses fails the poll."""
    ids = []
    followed = set()
    params = {"limit": str(_PAGE_LIMIT)}
    for _ in range(_MAX_PAGES):
        try:
            response = env.http.get_query(url, params, {"Authorization": f"Bearer {token}"})
        except OSError:
            return ids
        if response.status != 200:
            return ids
        page = _parse_page(response.body)
        if page is None:
            return ids
        ids += page.ids
        if page.next_cursor is None or page.next_cursor in followed:
            return ids
        if env.clock.monotonic() >= deadline:
            return ids
        followed.add(page.next_cursor)
        params = {"limit": str(_PAGE_LIMIT), "cursor": page.next_cursor}
    return ids


@dataclass(frozen=True)
class _Page:
    ids: list[str]
    next_cursor: str | None


def _parse_page(body: bytes) -> _Page | None:
    """The page's ids and cursor, or `None` when the body is not a JSON list page."""
    try:
        page = json.loads(body)
    except ValueError:
        return None
    if not isinstance(page, dict):
        return None
    items = page.get("items")
    if not isinstance(items, list):
        return None
    if not all(isinstance(item, dict) and isinstance(item.get("id"), str) for item in items):
        return None
    page_info = page.get("page_info")
    if not isinstance(page_info, dict):
        return None
    if "next_cursor" not in page_info:
        return None
    cursor = page_info["next_cursor"]
    if not isinstance(cursor, str | None):
        return None
    return _Page(ids=[item["id"] for item in items], next_cursor=cursor)


def _wait_provisioned(
    run_dir: Path,
    run_id: str,
    base: str,
    entities: Entities,
    tenant: str,
    env: StackEnv,
) -> float:
    """Probes each topic until it is provisioned. One timeout covers every topic's retries: none
    starts at or after it. A first attempt always runs, so a provisioned topic passes however
    late its turn comes."""
    clock = env.clock
    start = clock.monotonic()
    for topic in entities.topics:
        body = _probe_body(run_id, topic, entities.probe_types[topic], tenant)
        problem = _provisioning_problem(run_dir, base, topic, body, env)
        while problem is not None:
            _raise_if_exited(run_dir, env)
            if clock.monotonic() - start >= PROVISIONING_TIMEOUT_SECONDS:
                raise StackError(
                    f"topic {topic} not provisioned within {PROVISIONING_TIMEOUT_SECONDS}s: "
                    f"{problem}"
                )
            clock.sleep(POLL_INTERVAL_SECONDS)
            if clock.monotonic() - start < PROVISIONING_TIMEOUT_SECONDS:
                problem = _provisioning_problem(run_dir, base, topic, body, env)
    return clock.monotonic() - start


def _provisioning_problem(
    run_dir: Path, base: str, topic: str, body: dict, env: StackEnv
) -> str | None:
    """Publishes `topic`'s probe as an unregistered producer, as the first tenant's worker, with
    a fresh token: the retries can outlast a short `access_token_lifetime`. Returns why the topic
    is not provisioned yet, or `None` once it is. The broker checks a topic's provisioning (503)
    before the producer (404), so the producer's 404 means provisioned and nothing is stored. A
    404 for any other resource means the entity is not loaded."""
    try:
        token = mint_worker_token(run_dir)
    except OSError as error:
        return f"token mint failed: {error}"
    headers = {"Authorization": f"Bearer {token}"}
    try:
        response = env.http.post_json(f"{base}/event-broker/v1/events", body, headers=headers)
    except OSError as error:
        return f"connection failed: {error}"
    if response.status == 404 and _is_producer_not_found(response.body):
        return None
    text = _redacted(response.body.decode("utf-8", errors="replace"), [token])
    if response.status != 503:
        raise StackError(f"provisioning probe for topic {topic} answered {response.status}: {text}")
    return text


def _is_producer_not_found(body: bytes) -> bool:
    try:
        problem = json.loads(body)
    except ValueError:
        return False
    if not isinstance(problem, dict):
        return False
    context = problem.get("context")
    return isinstance(context, dict) and context.get("resource_type") == PRODUCER_RESOURCE


def _probe_body(run_id: str, topic: str, event_type: str, tenant: str) -> dict:
    # Fixed per run and topic; the producer is never registered, so nothing persists.
    def probe_uuid(name: str) -> str:
        return str(uuid5(NAMESPACE_URL, f"eb-perf-probe:{run_id}:{name}"))

    return {
        "id": probe_uuid(topic),
        "type": event_type,
        "subject_tenant": tenant,
        "source": "eb-perf-probe",
        "subject": "probe",
        "subject_type": PROBE_SUBJECT_TYPE,
        "occurred_at": "2000-01-01T00:00:00Z",
        "data": {},
        "meta": {
            "version": 1,
            "producer": probe_uuid("producer"),
            "previous": 0,
            "sequence": 1,
        },
    }
