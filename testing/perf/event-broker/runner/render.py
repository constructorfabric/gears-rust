"""Renders a resolved profile into the run directory's stack, broker, policy and realm
documents, and carries the flight-control registry the broker consumes (#4356)."""

import json
import os
from dataclasses import dataclass
from pathlib import Path

import yaml

from keycloak.realm import REALM, realm_document, token_endpoint, user_logins, worker_logins
from runner.build import flight_control_recipe
from runner.profile import ProfileError, parse_size
from runner.secrets import (
    PROCESS_SECRET_ENV,
    ensure_run_secret,
    secret_environment,
    write_environment,
)
from runner.validate import all_shapes

TOPIC_BASE = "gts.cf.core.events.topic.v1~"
EVENT_BASE = "gts.cf.core.events.event.v1~"
BASE_SCHEMAS = (
    "gts.cf.core.events.event.v1~.schema.json",
    "gts.cf.core.events.topic.v1~.schema.json",
)
SCHEMA_DIR = "gears/system/event-broker/docs/schemas"
BROKER = "eb-standalone-1"
SECRET_SERVICES = (
    (BROKER, "event-broker"),
    ("flight-control", "flight-control"),
    ("policy", "policy"),
)
BROKER_PORT = 8081
BACKEND_TYPES = {
    "memory": "gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~",
    "postgres": "gts.cf.core.events.backend.v1~cf.core.backend.postgres.v1~",
}
POSTGRES_URL = "postgres://postgres:postgres@postgres:5432/eb_perf"
DIRECTORY_ENDPOINT = "http://flight-control:50051"

# The long-haul server's flags (plugins/postgres-event-broker-plugin/longhaul/compose.yaml),
# scaled down to a perf container: fewer connections, a smaller WAL, and shared buffers
# at a quarter of the container's memory.
_POSTGRES_FLAGS = (
    "shared_preload_libraries=pg_stat_statements",
    "log_lock_waits=on",
    "deadlock_timeout=200ms",
    "log_min_duration_statement=200",
    "track_io_timing=on",
    "max_connections=200",
    "max_locks_per_transaction=1024",
    "shared_buffers={shared_buffers_mb}MB",
    "max_wal_size=4GB",
    "wal_compression=lz4",
    "checkpoint_timeout=15min",
    "checkpoint_completion_target=0.9",
    "bgwriter_delay=50ms",
    "bgwriter_lru_maxpages=4000",
    "bgwriter_lru_multiplier=4",
    "autovacuum_max_workers=6",
    "autovacuum_vacuum_cost_limit=8000",
    "autovacuum_vacuum_scale_factor=0.01",
    "jit=off",
)

_PARTITION_MEMBERS = {"tenant_id": "subject_tenant", "id": "id"}

_FLAT_TYPES = ("string", "integer", "number", "boolean")


class RenderError(Exception):
    """A profile the renderer refuses; the message is the refusal text."""


@dataclass(frozen=True)
class RenderRequest:
    profile: dict
    build: object  # runner.build.BrokerBuild once feat-11a lands; render does not read it
    run_id: str
    image_tag: str
    out_dir: Path
    repo_root: Path


@dataclass(frozen=True)
class ShapeType:
    """One event type per distinct shape; `name` is unique within a profile."""

    name: str
    shape: dict


def shape_types(profile: dict) -> list[ShapeType]:
    """One type per distinct `(shape, params)` in `all_shapes` order; the k-th type of a
    kind from k = 2 is named `<kind>_<k>`."""
    types = {}
    per_kind = {}
    for entry in all_shapes(profile):
        kind = entry["shape"]
        key = (kind, json.dumps(entry["params"], sort_keys=True))
        if key in types:
            continue
        per_kind[kind] = per_kind.get(kind, 0) + 1
        name = kind if per_kind[kind] == 1 else f"{kind}_{per_kind[kind]}"
        types[key] = ShapeType(name=name, shape={"shape": kind, "params": entry["params"]})
    return list(types.values())


def data_schema(shape: ShapeType) -> dict:
    """The `data` property schema for one event type's shape."""
    kind = shape.shape["shape"]
    if kind == "empty":
        return {"type": "null"}
    if kind == "open":
        return {"type": ["object", "null"]}
    if kind == "flat":
        names = [f"f{i:02d}" for i in range(shape.shape["params"]["fields"])]
        return {
            "type": "object",
            "additionalProperties": False,
            "required": names,
            "properties": {name: {"type": _FLAT_TYPES[i % 4]} for i, name in enumerate(names)},
        }
    raise RenderError(f"events shape {shape.name} is not rendered yet (shape catalog, PR 7)")


def topic_id(index: int) -> str:
    """The id of topic `index` (1-based), as the registry registers it."""
    return f"{TOPIC_BASE}cf.perf.t{index:04d}.topic.v1"


def event_type_id(index: int, name: str) -> str:
    """The id of the event type `name` (a `shape_types` name) on topic `index` (1-based)."""
    return f"{EVENT_BASE}cf.perf.t{index:04d}.{name}.v1~"


def _subject_types(profile: dict) -> list[str]:
    subjects = {tenant["subject_type"] for tenant in profile["auth"]["tenants"]}
    subjects.add(profile["auth"]["users"]["subject_type"])
    return sorted(subjects)


def _event_type(index: int, shape: ShapeType, profile: dict) -> dict:
    return {
        "$id": f"gts://{event_type_id(index, shape.name)}",
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": f"eb-perf event type t{index:04d} {shape.name}",
        "x-gts-traits": {
            "topic": topic_id(index),
            "allowed_subject_types": _subject_types(profile),
            "partition_key": f"/{_PARTITION_MEMBERS[profile['topics']['partition_key']]}",
        },
        "type": "object",
        "allOf": [
            {"$ref": f"gts://{EVENT_BASE}"},
            {"type": "object", "properties": {"data": data_schema(shape)}},
        ],
    }


def base_schema_entities(repo_root: Path) -> list[dict]:
    """The two event base schemas the broker publishes, from the committed generated copies."""
    return [
        json.loads((repo_root / SCHEMA_DIR / name).read_text(encoding="utf-8"))
        for name in BASE_SCHEMAS
    ]


def flight_control_entities(profile: dict, repo_root: Path) -> list[dict]:
    """The registry entities: the topics first, then their event types, then the two bases."""
    indexes = range(1, profile["topics"]["count"] + 1)
    entities = [
        {
            "id": topic_id(i),
            "description": f"eb-perf topic t{i:04d}",
            "retention": profile["topics"]["retention"],
        }
        for i in indexes
    ]
    shapes = shape_types(profile)
    entities += [_event_type(i, shape, profile) for i in indexes for shape in shapes]
    entities += base_schema_entities(repo_root)
    return entities


def _oidc_plugin(auth: dict) -> dict:
    """The OIDC authn plugin's config: the profile's issuer, audience and claim mapping."""
    return {
        "vendor": "eb-perf",
        "jwt": {
            "clock_skew_leeway": "60s",
            "require_audience": True,
            "expected_audience": [auth["idp"]["audience"]],
            "trusted_issuers": [{
                "issuer": auth["idp"]["issuer"],
                "discovery_url": auth["idp"]["issuer"],
            }],
            "claim_mapping": {
                "subject_id": "sub",
                "subject_tenant_id": "tenant_id",
                "subject_type": "sub_type",
                "token_scopes": "scope",
            },
        },
        "http_client": {
            "request_timeout": "5s",
            "custom_ca_certificate_paths": auth["idp"]["ca_certificate_paths"],
        },
        "s2s_oauth": {
            "discovery_url": auth["idp"]["issuer"],
            "default_subject_type": auth["tenants"][0]["subject_type"],
        },
    }


def flight_control_document(profile: dict, repo_root: Path) -> dict:
    """The whole stock flight-control config for `profile`."""
    auth = profile["auth"]
    return {
        "server": {"home_dir": "/app/data"},
        "logging": {"default": {
            "console_level": "info",
            "file": "logs/flight-control.log",
            "file_level": "info",
            "max_age_days": 28,
            "max_backups": 3,
            "max_size_mb": 10,
        }},
        "database": {"servers": {}},
        "gears": {
            "api-gateway": {"config": {
                "bind_addr": "0.0.0.0:8087",
                "advertise_uri": "http://flight-control:8087",
                "auth_disabled": False,
                "require_auth_by_default": True,
                "internal_auth": {"provider": "shared_secret", "peer_name": "platform"},
            }},
            "grpc-hub": {"config": {
                "listen_addr": "0.0.0.0:50051",
                "internal_auth": {"provider": "shared_secret", "peer_name": "platform"},
                "internal_auth_enforcement": "required",
            }},
            "service-discovery": {"config": {"trusted_registrars": ["platform"]}},
            "authn-resolver": {"config": {"vendor": "eb-perf"}},
            "oidc-authn-plugin": {"config": _oidc_plugin(auth)},
            "types-registry": {
                "database": {
                    "engine": "sqlite",
                    "file": "types_registry.db",
                    "params": {"busy_timeout": "5000"},
                },
                "config": {"entities": flight_control_entities(profile, repo_root)},
            },
        },
    }


def render(request: RenderRequest) -> dict[str, str]:
    """The whole run directory: the stack, loadgen, broker, policy, flight-control, profile,
    realm and auth files."""
    profile = request.profile
    return {
        "compose.yaml": _dump(_compose(request)),
        "loadgen.yaml": _dump(loadgen_compose(request)),
        f"{BROKER}.yaml": _dump(_broker_config(profile)),
        "policy.yaml": _dump(_policy_config()),
        "flight-control.yaml": _dump(flight_control_document(profile, request.repo_root)),
        "profile.resolved.yaml": _dump(profile),
        "keycloak/realm.json": json.dumps(_realm(profile), indent=2) + "\n",
        "auth.json": json.dumps(_auth_document(profile), indent=2) + "\n",
    }


def write_rendered(files: dict[str, str], out_dir: Path) -> None:
    """Write each rendered file under `out_dir` as 0644, creating every parent directory
    first. No rendered file holds a run secret."""
    out_dir.mkdir(parents=True, exist_ok=True)
    for name, text in files.items():
        path = out_dir / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        # The containers run as their image's uid and read these files through bind mounts,
        # whatever umask the host has.
        os.chmod(path, 0o644)


def loadgen_compose(request: RenderRequest) -> dict:
    """The loadgen services, one per replica, in a second compose file: `up` reads only
    `compose.yaml`, so it never starts or requires a loadgen."""
    replicas = request.profile["topology"]["loadgen"]["replicas"]
    return {"services": {f"loadgen-{r}": _loadgen_service(request) for r in range(replicas)}}


def _loadgen_service(request: RenderRequest) -> dict:
    """A fresh dict per service, so the YAML dump writes each in full instead of an alias."""
    context = Path(os.path.relpath(request.repo_root, request.out_dir)).as_posix()
    group = request.profile["topology"]["loadgen"]
    return {
        "image": f"eb-perf/loadgen:{request.image_tag}",
        "build": {
            "context": context,
            "dockerfile": "testing/perf/event-broker/loadgen/Dockerfile",
        },
        "volumes": [
            "./phases:/phases",
            "./auth.json:/auth.json:ro",
            "./keycloak/certs/ca.pem:/keycloak-ca.pem:ro",
        ],
        "environment": _group_environment(
            "topology.loadgen", group, _loadgen_environment(request.profile["auth"])
        ),
        # Long enough for a stopped loadgen to finish its report.
        "stop_grace_period": "30s",
        **_limits(group),
    }


def _loadgen_environment(auth: dict) -> dict[str, str]:
    """The identity document, the IdP CA and every declared secret name, each required."""
    names = [login["secret_env"] for login in worker_logins(auth)]
    names += [login["password_env"] for login in user_logins(auth)]
    environment = {"EB_PERF_AUTH": "/auth.json", "EB_PERF_IDP_CA": "/keycloak-ca.pem"}
    environment.update({name: f"${{{name}:?}}" for name in names})
    return environment


def _group_environment(
    path: str, group: dict, environment: dict[str, str], process: str | None = None
) -> dict[str, str]:
    """A service's `environment` plus the `env` of its instance group at profile `path`. Names
    are upper case letters, digits and `_` (the schema's rule). The group may replace the
    default `RUST_LOG`; any other name the suite sets itself, the platform secret of `process`
    included, is refused, and so is a parent or child of it (parts are separated by `__`)."""
    owned = {*environment, *PROCESS_SECRET_ENV.get(process, ())} - {"RUST_LOG"}
    for name in group["env"]:
        if any(_same_or_nested(name, other) for other in owned):
            raise ProfileError(f"{path}.env sets {name}, which the suite sets itself")
    # Compose interpolates `$` in an environment value; `$$` is a literal `$`.
    escaped = {name: value.replace("$", "$$") for name, value in group["env"].items()}
    return {**environment, **escaped}


def _same_or_nested(a: str, b: str) -> bool:
    """Whether one name is the other or its parent. The toolkit's config loader reads a `{...}`
    value as a whole section, so a parent can carry the value of `b`, and a child replaces it."""
    return a == b or a.startswith(b + "__") or b.startswith(a + "__")


def _limits(group: dict) -> dict:
    resources = group["resources"]
    limits = {"cpus": resources["cpus"], "mem_limit": parse_size(resources["memory"])}
    if "cpuset" in resources:
        limits["cpuset"] = resources["cpuset"]
    return limits


def _idp_ca_binds(profile: dict) -> list[str]:
    """One read-only bind per `auth.idp.ca_certificate_paths` entry: the run's `ca.pem`, the
    only CA `keycloak/certs.sh` writes, at the container path the OIDC client config points
    at."""
    return [
        f"./keycloak/certs/ca.pem:{path}:ro"
        for path in profile["auth"]["idp"]["ca_certificate_paths"]
    ]


def _compose(request: RenderRequest) -> dict:
    profile = request.profile
    topology = profile["topology"]
    context = Path(os.path.relpath(request.repo_root, request.out_dir)).as_posix()
    fragment = yaml.safe_load(
        (Path(__file__).resolve().parents[1] / "keycloak" / "compose.yaml").read_text()
    )
    keycloak = fragment["services"]["keycloak"]
    keycloak["image"] = profile["auth"]["idp"]["image"]
    idp = profile["auth"]["topology"]["idp"]
    keycloak["environment"] = _group_environment(
        "auth.topology.idp", idp, keycloak["environment"]
    )
    keycloak.update(_limits(idp))
    services = {
        "postgres": _postgres_service(topology["infrastructure"]["postgres"]),
        "keycloak": keycloak,
    }
    # The build context is relative to the run dir, so the golden compose stays portable.
    flight_control = flight_control_recipe(Path(context), request.image_tag)
    flight_control.update({
        "volumes": [
            "./flight-control.yaml:/app/config/flight-control.yaml:ro",
            "flight-control-data:/app/data",
            *_idp_ca_binds(profile),
        ],
        "env_file": ["./env/flight-control.env"],
        "environment": {"RUST_LOG": "info"},
        "ports": ["127.0.0.1::8087"],
    })
    if "flight_control" in topology:
        group = topology["flight_control"]
        flight_control["environment"] = _group_environment(
            "topology.flight_control", group, flight_control["environment"], "flight-control"
        )
        flight_control.update(_limits(group))
    services["flight-control"] = flight_control
    policy = profile["auth"]["topology"]["policy"]
    services["policy"] = {
        "image": f"eb-perf/perf-pdp:{request.image_tag}",
        "build": {
            "context": context,
            "dockerfile": "deploy/docker/oop-gear.Dockerfile",
            "args": {
                "GEAR_PACKAGE": "perf-pdp",
                "GEAR_BIN": "perf-pdp",
                "GEAR_FEATURES": "",
                "GEAR_CONFIG": "testing/perf/event-broker/config/policy.yaml",
                "GEAR_PORT": "8082",
                "BUILD_PROFILE": "release",
            },
        },
        "volumes": ["./policy.yaml:/app/config/gear.yaml:ro"],
        "env_file": ["./env/policy.env"],
        "environment": {"RUST_LOG": "info", "TOOLKIT_DIRECTORY_ENDPOINT": DIRECTORY_ENDPOINT},
        "ports": ["127.0.0.1::8082"],
        **_limits(policy),
        "deploy": {"replicas": policy["replicas"]},
    }
    standalone = topology["event_broker"]["standalone"]
    broker = {
        "image": f"eb-perf/event-broker:{request.image_tag}",
        "build": {
            "context": context,
            "dockerfile": "deploy/docker/oop-gear.Dockerfile",
            "args": {
                "GEAR_PACKAGE": "cf-gears-event-broker-server",
                "GEAR_BIN": "cf-gears-event-broker-server",
                # The Dockerfile's default features belong to other gears; this package's
                # toolkit default features already include otel.
                "GEAR_FEATURES": "oidc-authn",
                "GEAR_CONFIG": "config/event-broker-standalone.yaml",
                "GEAR_PORT": "8081",
                "BUILD_PROFILE": "release",
            },
        },
        "volumes": [f"./{BROKER}.yaml:/app/config/gear.yaml:ro", *_idp_ca_binds(profile)],
        "env_file": ["./env/event-broker.env"],
        "environment": _group_environment(
            "topology.event_broker.standalone",
            standalone,
            {"RUST_LOG": "info", "TOOLKIT_DIRECTORY_ENDPOINT": DIRECTORY_ENDPOINT},
            "event-broker",
        ),
        "ports": ["127.0.0.1::8081"],
        "depends_on": {
            "postgres": {"condition": "service_healthy"},
            "keycloak": {"condition": "service_healthy"},
            "flight-control": {"condition": "service_started"},
        },
    }
    broker.update(_limits(standalone))
    services[BROKER] = broker
    return {
        "name": f"eb-perf-{request.run_id}",
        "services": services,
        "volumes": {"flight-control-data": None},
    }


def _postgres_service(group: dict) -> dict:
    shared_buffers_mb = parse_size(group["resources"]["memory"]) // 4 // (1 << 20)
    command = ["postgres"]
    for flag in _POSTGRES_FLAGS:
        command += ["-c", flag.format(shared_buffers_mb=shared_buffers_mb)]
    return {
        "image": "postgres:${GEARS_TEST_PG_TAG:-18-alpine}",
        "environment": _group_environment(
            "topology.infrastructure.postgres",
            group,
            {"POSTGRES_PASSWORD": "postgres", "POSTGRES_DB": "eb_perf"},
        ),
        "command": command,
        # /dev/shm backs PostgreSQL's dynamic shared memory (parallel query); Docker's
        # 64MB default is too small for this server.
        "shm_size": f"{shared_buffers_mb + 512}m",
        **_limits(group),
        "healthcheck": {
            "test": ["CMD", "pg_isready", "-U", "postgres", "-d", "eb_perf"],
            "interval": "2s",
            "timeout": "2s",
            "retries": 30,
        },
    }


def broker_url(profile: dict) -> str:
    """The standalone broker's REST endpoint, as its consumers reach it."""
    _require_standalone(profile)
    return f"http://{BROKER}:{BROKER_PORT}"


def _require_standalone(profile: dict) -> None:
    mode = profile["topology"]["mode"]
    if mode != "standalone":
        raise RenderError(
            f"topology.mode {mode} needs the OOP cluster roles (#5717); "
            "this render is the standalone broker"
        )


def _broker_config(profile: dict) -> dict:
    _require_standalone(profile)
    topology = profile["topology"]
    topics = profile["topics"]
    indexes = range(1, topics["count"] + 1)
    backend = topology["backend"]
    main = {"type": BACKEND_TYPES[backend["type"]]}
    if backend["type"] == "postgres":
        main.update({"url": POSTGRES_URL, "schema": "evbk_perf"})
    main.update(backend["settings"])
    topic_settings = {TOPIC_BASE: {}}
    topic_settings.update({topic_id(i): {"partitions": topics["partitions"]} for i in indexes})
    document = {
        "server": {"home_dir": "/app/data"},
        "oop_http": {
            "listen_addr": "0.0.0.0:8081",
            "advertise_uri": "http://eb-standalone-1:8081",
            "auth_disabled": False,
            "internal_auth": {"provider": "shared_secret", "peer_name": "platform"},
        },
        # Without a global database section the per-gear database below is ignored.
        "database": {"servers": {}},
        "gears": {
            "event-broker": {
                "clients": {
                    "consumes": {
                        "types-registry": {"endpoint": "http://flight-control:8087"},
                        "authz-resolver": {"endpoint": "http://policy:8082"},
                    },
                },
                "database": {
                    "engine": topology["gear_database"]["engine"],
                    "dsn": POSTGRES_URL,
                },
                "config": {
                    "mode": "standalone",
                    "process": {"cluster": {"mode": "memory"}},
                    "batch": {
                        "max_size": topology["batch"]["max_size"],
                        "max_payload_bytes": parse_size(topology["batch"]["max_payload_bytes"]),
                    },
                    "backends": {"main": main},
                    "backend_routing": {TOPIC_BASE: "main"},
                    "topics": topic_settings,
                },
            },
            "authn-resolver": {"config": {"vendor": "eb-perf"}},
            "oidc-authn-plugin": {"config": _oidc_plugin(profile["auth"])},
        },
    }
    check_issuer_audience(document, profile)
    return document


def check_issuer_audience(document: dict, profile: dict) -> None:
    """Refuse a broker document whose rendered issuer or audience drifted from the profile."""
    jwt = document["gears"]["oidc-authn-plugin"]["config"]["jwt"]
    issuer = profile["auth"]["idp"]["issuer"]
    if jwt["trusted_issuers"][0]["issuer"] != issuer:
        raise RenderError(
            f"rendered trusted_issuers[0].issuer {jwt['trusted_issuers'][0]['issuer']} "
            f"does not equal the profile issuer {issuer}"
        )
    audience = [profile["auth"]["idp"]["audience"]]
    if jwt["expected_audience"] != audience:
        raise RenderError(
            f"rendered expected_audience {jwt['expected_audience']} "
            f"does not equal the profile audience {audience}"
        )


def _policy_config() -> dict:
    path = Path(__file__).resolve().parents[1] / "config" / "policy.yaml"
    document = yaml.safe_load(path.read_text())
    gears = document["gears"]
    gears["authz-resolver"]["clients"]["consumes"]["types-registry"]["endpoint"] = (
        "http://flight-control:8087"
    )
    gears["perf-pdp"]["clients"]["consumes"]["types-registry"]["endpoint"] = (
        "http://flight-control:8087"
    )
    return document


def _realm(profile: dict) -> dict:
    return realm_document(profile["auth"], frontend_url=_frontend_url(profile))


def _auth_document(profile: dict) -> dict:
    """The container's identity document: ids, usernames and variable names only."""
    auth = profile["auth"]
    return {
        "token_endpoint": token_endpoint(auth),
        "audience": auth["idp"]["audience"],
        "user_client_id": auth["users"]["client_id"],
        "workers": [
            {
                "tenant": login["tenant_id"],
                "client_id": login["client_id"],
                "secret_env": login["secret_env"],
            }
            for login in worker_logins(auth)
        ],
        "users": [
            {
                "tenant": login["tenant_id"],
                "username": login["username"],
                "password_env": login["password_env"],
            }
            for login in user_logins(auth)
        ],
    }


def _frontend_url(profile: dict) -> str:
    issuer = profile["auth"]["idp"]["issuer"].rstrip("/")
    suffix = f"/realms/{REALM}"
    if not issuer.endswith(suffix):
        raise RenderError(f"auth.idp.issuer {issuer} does not end with {suffix}")
    return issuer.removesuffix(suffix)


def _dump(document: dict) -> str:
    return yaml.safe_dump(document, sort_keys=False)


def write_flight_control(profile: dict, out_dir: Path, repo_root: Path) -> Path:
    """Write `flight-control.yaml` from `profile` into `out_dir` and return its path."""
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / "flight-control.yaml"
    path.write_text(
        yaml.safe_dump(flight_control_document(profile, repo_root), sort_keys=False)
    )
    return path


def write_run_secret_envs(run_dir: Path) -> dict[str, Path]:
    """Create the run secret and the per-process env files `_compose` names."""
    ensure_run_secret(run_dir)
    written = {}
    for _service, process in SECRET_SERVICES:
        path = run_dir / "env" / f"{process}.env"
        written[process] = write_environment(path, secret_environment(process, run_dir))
    return written
