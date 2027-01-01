import json
from pathlib import Path

import pytest
import yaml

from runner.profile import ProfileError, load_profile, resolve_profile
from runner.render import (
    RenderError,
    RenderRequest,
    broker_url,
    check_issuer_audience,
    event_type_id,
    flight_control_entities,
    render,
    topic_id,
    write_rendered,
)
from runner.validate import validate_profile

SUITE = Path(__file__).resolve().parents[1]
REPO_ROOT = Path(__file__).resolve().parents[4]
VALIDATION = SUITE / "profiles" / "validation.yaml"
GOLDEN = SUITE / "tests" / "golden" / "validation"
RUN_ID = "00000000-0000-4000-8000-000000000001"


def render_profile(profile: dict) -> dict[str, str]:
    validate_profile(profile)
    return render(
        RenderRequest(
            profile=profile,
            build=None,
            run_id=RUN_ID,
            image_tag="test",
            out_dir=REPO_ROOT / "target" / "eb-perf" / RUN_ID,
            repo_root=REPO_ROOT,
        )
    )


def render_document(document: dict) -> dict[str, str]:
    return render_profile(resolve_profile(document))


def validation_document() -> dict:
    return yaml.safe_load(VALIDATION.read_text())


def golden(name: str) -> object:
    return yaml.safe_load((GOLDEN / name).read_text())


def golden_json(name: str) -> object:
    return json.loads((GOLDEN / name).read_text())


def test_the_validation_profile_renders_the_golden_compose_file():
    files = render_profile(load_profile(VALIDATION))

    assert yaml.safe_load(files["compose.yaml"]) == golden("compose.yaml")


def test_the_validation_profile_renders_the_golden_broker_config():
    files = render_profile(load_profile(VALIDATION))

    assert yaml.safe_load(files["eb-standalone-1.yaml"]) == golden("eb-standalone-1.yaml")


def test_the_validation_profile_renders_the_golden_loadgen_file():
    files = render_profile(load_profile(VALIDATION))

    assert yaml.safe_load(files["loadgen.yaml"]) == golden("loadgen.yaml")


def test_the_validation_profile_renders_the_golden_policy_file():
    files = render_profile(load_profile(VALIDATION))

    assert yaml.safe_load(files["policy.yaml"]) == golden("policy.yaml")


def test_the_validation_profile_renders_the_golden_resolved_profile():
    files = render_profile(load_profile(VALIDATION))

    assert yaml.safe_load(files["profile.resolved.yaml"]) == golden("profile.resolved.yaml")


def test_the_validation_profile_renders_the_golden_realm_import():
    files = render_profile(load_profile(VALIDATION))

    assert json.loads(files["keycloak/realm.json"]) == golden_json("keycloak/realm.json")


def test_the_broker_config_consumes_the_flight_control_registry_and_the_policy_endpoint():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["eb-standalone-1.yaml"])

    assert broker["gears"]["event-broker"]["clients"] == {
        "consumes": {
            "types-registry": {"endpoint": "http://flight-control:8087"},
            "authz-resolver": {"endpoint": "http://policy:8082"},
        }
    }


def test_the_broker_config_trusts_the_profile_issuer_and_audience():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["eb-standalone-1.yaml"])

    assert broker["gears"]["oidc-authn-plugin"]["config"]["jwt"] == {
        "clock_skew_leeway": "60s",
        "require_audience": True,
        "expected_audience": ["event-broker"],
        "trusted_issuers": [{
            "issuer": "https://keycloak:8443/realms/eb-perf",
            "discovery_url": "https://keycloak:8443/realms/eb-perf",
        }],
        "claim_mapping": {
            "subject_id": "sub",
            "subject_tenant_id": "tenant_id",
            "subject_type": "sub_type",
            "token_scopes": "scope",
        },
    }


def test_the_broker_image_is_built_with_the_oidc_feature_from_the_server_package():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["compose.yaml"])["services"]["eb-standalone-1"]

    assert broker["build"]["args"] == {
        "GEAR_PACKAGE": "cf-gears-event-broker-server",
        "GEAR_BIN": "cf-gears-event-broker-server",
        "GEAR_FEATURES": "oidc-authn",
        "GEAR_CONFIG": "config/event-broker-standalone.yaml",
        "GEAR_PORT": "8081",
        "BUILD_PROFILE": "release",
    }


def test_the_broker_config_hosts_the_memory_cluster_under_the_process_section():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["eb-standalone-1.yaml"])

    assert broker["gears"]["event-broker"]["config"]["process"] == {
        "cluster": {"mode": "memory"}
    }
    assert "cluster" not in broker["gears"]


def test_a_trusted_issuer_that_differs_from_the_profile_issuer_is_refused():
    profile = load_profile(VALIDATION)
    files = render_profile(profile)
    broker = yaml.safe_load(files["eb-standalone-1.yaml"])
    broker["gears"]["oidc-authn-plugin"]["config"]["jwt"]["trusted_issuers"][0]["issuer"] = (
        "https://other:8443/realms/eb-perf"
    )

    with pytest.raises(RenderError, match="trusted_issuers"):
        check_issuer_audience(broker, profile)


def test_an_expected_audience_that_differs_from_the_profile_audience_is_refused():
    profile = load_profile(VALIDATION)
    files = render_profile(profile)
    broker = yaml.safe_load(files["eb-standalone-1.yaml"])
    broker["gears"]["oidc-authn-plugin"]["config"]["jwt"]["expected_audience"] = ["other"]

    with pytest.raises(RenderError, match="expected_audience"):
        check_issuer_audience(broker, profile)


def test_an_id_partition_key_renders_the_id_trait():
    document = validation_document()
    document["topics"]["partition_key"] = "id"
    profile = resolve_profile(document)

    render_profile(profile)
    entities = flight_control_entities(profile, REPO_ROOT)

    assert entities[4] == {
        "$id": "gts://gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "eb-perf event type t0001 flat",
        "x-gts-traits": {
            "topic": "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "allowed_subject_types": [
                "gts.cf.perf.identity.user.v1~",
                "gts.cf.perf.identity.worker.v1~",
            ],
            "partition_key": "/id",
        },
        "type": "object",
        "allOf": [
            {"$ref": "gts://gts.cf.core.events.event.v1~"},
            {"type": "object", "properties": {"data": {
                "type": "object",
                "additionalProperties": False,
                "required": [
                    "f00", "f01", "f02", "f03", "f04", "f05", "f06", "f07", "f08", "f09",
                ],
                "properties": {
                    "f00": {"type": "string"},
                    "f01": {"type": "integer"},
                    "f02": {"type": "number"},
                    "f03": {"type": "boolean"},
                    "f04": {"type": "string"},
                    "f05": {"type": "integer"},
                    "f06": {"type": "number"},
                    "f07": {"type": "boolean"},
                    "f08": {"type": "string"},
                    "f09": {"type": "integer"},
                },
            }}},
        ],
    }


def test_the_realm_frontend_url_strips_the_realm_path_from_the_issuer():
    document = validation_document()
    document["auth"]["idp"]["issuer"] = "https://idp.example:8443/realms/eb-perf"
    files = render_document(document)

    assert json.loads(files["keycloak/realm.json"])["attributes"] == {
        "frontendUrl": "https://idp.example:8443",
    }


def test_an_issuer_that_names_another_realm_is_refused():
    document = validation_document()
    document["auth"]["idp"]["issuer"] = "https://idp.example:8443/realms/other"

    with pytest.raises(RenderError, match="/realms/eb-perf"):
        render_document(document)


def test_write_rendered_creates_a_missing_parent_directory(tmp_path):
    out = tmp_path / "run"

    write_rendered({"keycloak/realm.json": "{}\n", "compose.yaml": "services: {}\n"}, out)

    assert (out / "keycloak" / "realm.json").is_file()
    assert (out / "keycloak" / "realm.json").read_text() == "{}\n"
    assert (out / "compose.yaml").is_file()
    assert (out / "compose.yaml").read_text() == "services: {}\n"


def test_render_returns_exactly_the_rendered_files():
    files = render_profile(load_profile(VALIDATION))

    assert sorted(files) == [
        "auth.json",
        "compose.yaml",
        "eb-standalone-1.yaml",
        "flight-control.yaml",
        "keycloak/realm.json",
        "loadgen.yaml",
        "policy.yaml",
        "profile.resolved.yaml",
    ]


def test_two_loadgen_replicas_render_two_services():
    document = validation_document()
    document["topology"]["loadgen"]["replicas"] = 2
    files = render_document(document)

    service = {
        "image": "eb-perf/loadgen:test",
        "build": {
            "context": "../../..",
            "dockerfile": "testing/perf/event-broker/loadgen/Dockerfile",
        },
        "volumes": [
            "./phases:/phases",
            "./auth.json:/auth.json:ro",
            "./keycloak/certs/ca.pem:/keycloak-ca.pem:ro",
        ],
        "environment": {
            "EB_PERF_AUTH": "/auth.json",
            "EB_PERF_IDP_CA": "/keycloak-ca.pem",
            "EB_PERF_WORKER_A_SECRET": "${EB_PERF_WORKER_A_SECRET:?}",
            "EB_PERF_WORKER_B_SECRET": "${EB_PERF_WORKER_B_SECRET:?}",
            "EB_PERF_WORKER_C_SECRET": "${EB_PERF_WORKER_C_SECRET:?}",
            "EB_PERF_WORKER_D_SECRET": "${EB_PERF_WORKER_D_SECRET:?}",
            "EB_PERF_USER_1_1": "${EB_PERF_USER_1_1:?}",
            "EB_PERF_USER_1_2": "${EB_PERF_USER_1_2:?}",
            "EB_PERF_USER_1_3": "${EB_PERF_USER_1_3:?}",
            "EB_PERF_USER_1_4": "${EB_PERF_USER_1_4:?}",
            "EB_PERF_USER_2_1": "${EB_PERF_USER_2_1:?}",
            "EB_PERF_USER_2_2": "${EB_PERF_USER_2_2:?}",
            "EB_PERF_USER_2_3": "${EB_PERF_USER_2_3:?}",
            "EB_PERF_USER_2_4": "${EB_PERF_USER_2_4:?}",
            "EB_PERF_USER_3_1": "${EB_PERF_USER_3_1:?}",
            "EB_PERF_USER_3_2": "${EB_PERF_USER_3_2:?}",
            "EB_PERF_USER_3_3": "${EB_PERF_USER_3_3:?}",
            "EB_PERF_USER_3_4": "${EB_PERF_USER_3_4:?}",
            "EB_PERF_USER_4_1": "${EB_PERF_USER_4_1:?}",
            "EB_PERF_USER_4_2": "${EB_PERF_USER_4_2:?}",
            "EB_PERF_USER_4_3": "${EB_PERF_USER_4_3:?}",
            "EB_PERF_USER_4_4": "${EB_PERF_USER_4_4:?}",
        },
        "stop_grace_period": "30s",
        "cpus": 2,
        "mem_limit": 1073741824,
    }
    assert yaml.safe_load(files["loadgen.yaml"]) == {
        "services": {"loadgen-0": service, "loadgen-1": service}
    }


def test_the_loadgen_service_mounts_the_auth_document_and_the_idp_ca_and_passes_every_secret_env_name():
    files = render_profile(load_profile(VALIDATION))
    service = yaml.safe_load(files["loadgen.yaml"])["services"]["loadgen-0"]

    assert service["volumes"] == [
        "./phases:/phases",
        "./auth.json:/auth.json:ro",
        "./keycloak/certs/ca.pem:/keycloak-ca.pem:ro",
    ]
    assert service["environment"] == {
        "EB_PERF_AUTH": "/auth.json",
        "EB_PERF_IDP_CA": "/keycloak-ca.pem",
        "EB_PERF_WORKER_A_SECRET": "${EB_PERF_WORKER_A_SECRET:?}",
        "EB_PERF_WORKER_B_SECRET": "${EB_PERF_WORKER_B_SECRET:?}",
        "EB_PERF_WORKER_C_SECRET": "${EB_PERF_WORKER_C_SECRET:?}",
        "EB_PERF_WORKER_D_SECRET": "${EB_PERF_WORKER_D_SECRET:?}",
        "EB_PERF_USER_1_1": "${EB_PERF_USER_1_1:?}",
        "EB_PERF_USER_1_2": "${EB_PERF_USER_1_2:?}",
        "EB_PERF_USER_1_3": "${EB_PERF_USER_1_3:?}",
        "EB_PERF_USER_1_4": "${EB_PERF_USER_1_4:?}",
        "EB_PERF_USER_2_1": "${EB_PERF_USER_2_1:?}",
        "EB_PERF_USER_2_2": "${EB_PERF_USER_2_2:?}",
        "EB_PERF_USER_2_3": "${EB_PERF_USER_2_3:?}",
        "EB_PERF_USER_2_4": "${EB_PERF_USER_2_4:?}",
        "EB_PERF_USER_3_1": "${EB_PERF_USER_3_1:?}",
        "EB_PERF_USER_3_2": "${EB_PERF_USER_3_2:?}",
        "EB_PERF_USER_3_3": "${EB_PERF_USER_3_3:?}",
        "EB_PERF_USER_3_4": "${EB_PERF_USER_3_4:?}",
        "EB_PERF_USER_4_1": "${EB_PERF_USER_4_1:?}",
        "EB_PERF_USER_4_2": "${EB_PERF_USER_4_2:?}",
        "EB_PERF_USER_4_3": "${EB_PERF_USER_4_3:?}",
        "EB_PERF_USER_4_4": "${EB_PERF_USER_4_4:?}",
    }


def test_the_auth_document_names_every_worker_and_user_without_a_secret():
    files = render_profile(load_profile(VALIDATION))
    document = json.loads(files["auth.json"])

    assert document == golden_json("auth.json")
    assert document["token_endpoint"] == (
        "https://keycloak:8443/realms/eb-perf/protocol/openid-connect/token"
    )
    assert document["audience"] == "event-broker"
    assert document["workers"] == [
        {
            "tenant": "00000000-0000-0000-0000-00000000000a",
            "client_id": "eb-perf-worker-a",
            "secret_env": "EB_PERF_WORKER_A_SECRET",
        },
        {
            "tenant": "00000000-0000-0000-0000-00000000000b",
            "client_id": "eb-perf-worker-b",
            "secret_env": "EB_PERF_WORKER_B_SECRET",
        },
        {
            "tenant": "00000000-0000-0000-0000-00000000000c",
            "client_id": "eb-perf-worker-c",
            "secret_env": "EB_PERF_WORKER_C_SECRET",
        },
        {
            "tenant": "00000000-0000-0000-0000-00000000000d",
            "client_id": "eb-perf-worker-d",
            "secret_env": "EB_PERF_WORKER_D_SECRET",
        },
    ]
    assert [(user["username"], user["password_env"]) for user in document["users"]] == [
        ("eb-perf-u1-1", "EB_PERF_USER_1_1"),
        ("eb-perf-u1-2", "EB_PERF_USER_1_2"),
        ("eb-perf-u1-3", "EB_PERF_USER_1_3"),
        ("eb-perf-u1-4", "EB_PERF_USER_1_4"),
        ("eb-perf-u2-1", "EB_PERF_USER_2_1"),
        ("eb-perf-u2-2", "EB_PERF_USER_2_2"),
        ("eb-perf-u2-3", "EB_PERF_USER_2_3"),
        ("eb-perf-u2-4", "EB_PERF_USER_2_4"),
        ("eb-perf-u3-1", "EB_PERF_USER_3_1"),
        ("eb-perf-u3-2", "EB_PERF_USER_3_2"),
        ("eb-perf-u3-3", "EB_PERF_USER_3_3"),
        ("eb-perf-u3-4", "EB_PERF_USER_3_4"),
        ("eb-perf-u4-1", "EB_PERF_USER_4_1"),
        ("eb-perf-u4-2", "EB_PERF_USER_4_2"),
        ("eb-perf-u4-3", "EB_PERF_USER_4_3"),
        ("eb-perf-u4-4", "EB_PERF_USER_4_4"),
    ]
    assert all(
        set(user) == {"tenant", "username", "password_env"} for user in document["users"]
    )


def test_a_written_loadgen_cpuset_renders_on_every_loadgen_service():
    document = validation_document()
    document["topology"]["loadgen"]["replicas"] = 2
    document["topology"]["loadgen"]["resources"]["cpuset"] = "6-7"
    files = render_document(document)
    services = yaml.safe_load(files["loadgen.yaml"])["services"]

    assert services["loadgen-0"]["cpuset"] == "6-7"
    assert services["loadgen-1"]["cpuset"] == "6-7"


def test_every_service_gets_the_limits_of_its_own_group():
    document = validation_document()
    topology = document["topology"]
    auth_topology = document["auth"]["topology"]
    topology["event_broker"]["standalone"]["resources"] = {"cpus": 1, "memory": "1GiB"}
    topology["flight_control"]["resources"] = {"cpus": 2, "memory": "2GiB"}
    topology["loadgen"]["resources"] = {"cpus": 3, "memory": "3GiB"}
    topology["infrastructure"]["postgres"]["resources"] = {"cpus": 4, "memory": "4GiB"}
    auth_topology["idp"]["resources"] = {"cpus": 5, "memory": "5GiB"}
    auth_topology["policy"]["resources"] = {"cpus": 6, "memory": "6GiB", "cpuset": "0-1"}
    files = render_document(document)
    services = {
        **yaml.safe_load(files["compose.yaml"])["services"],
        **yaml.safe_load(files["loadgen.yaml"])["services"],
    }

    assert {
        name: (service["cpus"], service["mem_limit"]) for name, service in services.items()
    } == {
        "eb-standalone-1": (1, 1073741824),
        "flight-control": (2, 2147483648),
        "loadgen-0": (3, 3221225472),
        "postgres": (4, 4294967296),
        "keycloak": (5, 5368709120),
        "policy": (6, 6442450944),
    }


def test_the_broker_url_is_the_standalone_rest_url_on_8081():
    assert broker_url(load_profile(VALIDATION)) == "http://eb-standalone-1:8081"


def test_a_cluster_profile_is_refused_by_render_and_broker_url():
    document = validation_document()
    document["topology"]["mode"] = "cluster"
    profile = resolve_profile(document)

    with pytest.raises(RenderError, match="cluster"):
        render_profile(profile)
    with pytest.raises(RenderError, match="cluster"):
        broker_url(profile)


def test_topic_id_and_event_type_id_name_the_registry_entities():
    profile = load_profile(VALIDATION)
    entities = flight_control_entities(profile, REPO_ROOT)

    assert topic_id(1) == "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1"
    assert event_type_id(1, "flat") == "gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~"
    assert entities[0]["id"] == topic_id(1)
    assert entities[4]["$id"] == f"gts://{event_type_id(1, 'flat')}"


def test_the_render_seeds_the_two_event_base_schemas_the_broker_publishes():
    entities = flight_control_entities(load_profile(VALIDATION), REPO_ROOT)

    assert [entity.get("id", entity.get("$id")) for entity in entities] == [
        "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
        "gts.cf.core.events.topic.v1~cf.perf.t0002.topic.v1",
        "gts.cf.core.events.topic.v1~cf.perf.t0003.topic.v1",
        "gts.cf.core.events.topic.v1~cf.perf.t0004.topic.v1",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0001.flat.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0002.flat.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0002.empty.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0003.flat.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0003.empty.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0004.flat.v1~",
        "gts://gts.cf.core.events.event.v1~cf.perf.t0004.empty.v1~",
        "gts://gts.cf.core.events.event.v1~",
        "gts://gts.cf.core.events.topic.v1~",
    ]

    schemas = REPO_ROOT / "gears" / "system" / "event-broker" / "docs" / "schemas"
    assert entities[-2] == json.loads(
        (schemas / "gts.cf.core.events.event.v1~.schema.json").read_text(encoding="utf-8")
    )
    assert entities[-1] == json.loads(
        (schemas / "gts.cf.core.events.topic.v1~.schema.json").read_text(encoding="utf-8")
    )


def test_the_compose_starts_keycloak_flight_control_the_policy_and_one_broker():
    files = render_profile(load_profile(VALIDATION))
    compose = yaml.safe_load(files["compose.yaml"])

    assert compose["name"] == "eb-perf-00000000-0000-4000-8000-000000000001"
    assert list(compose["services"]) == [
        "postgres",
        "keycloak",
        "flight-control",
        "policy",
        "eb-standalone-1",
    ]
    assert [service["image"] for service in compose["services"].values()] == [
        "postgres:${GEARS_TEST_PG_TAG:-18-alpine}",
        "quay.io/keycloak/keycloak:26.0@sha256:09a381c715ab0b111835b70f2905955274843a219c6f27efb348e4d9f4086858",
        "eb-perf/flight-control:test",
        "eb-perf/perf-pdp:test",
        "eb-perf/event-broker:test",
    ]


def test_the_keycloak_service_is_the_fragment_with_the_profile_image():
    files = render_profile(load_profile(VALIDATION))
    keycloak = yaml.safe_load(files["compose.yaml"])["services"]["keycloak"]

    assert keycloak == {
        "image": "quay.io/keycloak/keycloak:26.0@sha256:09a381c715ab0b111835b70f2905955274843a219c6f27efb348e4d9f4086858",
        "command": ["start-dev", "--import-realm"],
        "environment": {
            "KC_HOSTNAME": "https://keycloak:8443",
            "KC_HTTPS_PORT": "8443",
            "KC_HTTPS_CERTIFICATE_FILE": "/opt/keycloak/certs/server.crt",
            "KC_HTTPS_CERTIFICATE_KEY_FILE": "/opt/keycloak/certs/server.key",
            "KC_HEALTH_ENABLED": "true",
            "KC_METRICS_ENABLED": "true",
            "KC_BOOTSTRAP_ADMIN_USERNAME": "${KC_BOOTSTRAP_ADMIN_USERNAME:?}",
            "KC_BOOTSTRAP_ADMIN_PASSWORD": "${KC_BOOTSTRAP_ADMIN_PASSWORD:?}",
            "JAVA_OPTS_KC_HEAP": "-Xms64m -Xmx512m",
        },
        "volumes": [
            "./keycloak/realm.json:/opt/keycloak/data/import/realm.json:ro",
            "./keycloak/certs:/opt/keycloak/certs:ro",
        ],
        "ports": ["127.0.0.1:8443:8443"],
        "healthcheck": {
            "test": ["CMD-SHELL", "exec 3<>/dev/tcp/127.0.0.1/9000"],
            "interval": "2s",
            "timeout": "1s",
            "retries": 60,
            "start_period": "20s",
        },
        "cpus": 2,
        "mem_limit": 1073741824,
    }


def test_the_flight_control_service_mounts_the_rendered_flight_control_yaml():
    files = render_profile(load_profile(VALIDATION))
    service = yaml.safe_load(files["compose.yaml"])["services"]["flight-control"]

    assert service == {
        "image": "eb-perf/flight-control:test",
        "build": {
            "context": "../../..",
            "dockerfile": "deploy/docker/flight-control.Dockerfile",
            "args": {
                "CARGO_NO_DEFAULT_FEATURES": "1",
                "CARGO_FEATURES": "oidc-authn",
                "BUILD_PROFILE": "release",
            },
        },
        "volumes": [
            "./flight-control.yaml:/app/config/flight-control.yaml:ro",
            "flight-control-data:/app/data",
            "./keycloak/certs/ca.pem:/app/certs/ca.pem:ro",
        ],
        "env_file": ["./env/flight-control.env"],
        "environment": {"RUST_LOG": "info"},
        "ports": ["127.0.0.1::8087"],
        "cpus": 1,
        "mem_limit": 536870912,
    }


def test_a_profile_without_a_flight_control_group_renders_the_service_without_limits():
    document = validation_document()
    del document["topology"]["flight_control"]
    service = yaml.safe_load(render_document(document)["compose.yaml"])["services"][
        "flight-control"
    ]

    assert service == {
        "image": "eb-perf/flight-control:test",
        "build": {
            "context": "../../..",
            "dockerfile": "deploy/docker/flight-control.Dockerfile",
            "args": {
                "CARGO_NO_DEFAULT_FEATURES": "1",
                "CARGO_FEATURES": "oidc-authn",
                "BUILD_PROFILE": "release",
            },
        },
        "volumes": [
            "./flight-control.yaml:/app/config/flight-control.yaml:ro",
            "flight-control-data:/app/data",
            "./keycloak/certs/ca.pem:/app/certs/ca.pem:ro",
        ],
        "env_file": ["./env/flight-control.env"],
        "environment": {"RUST_LOG": "info"},
        "ports": ["127.0.0.1::8087"],
    }


def set_group_env(document: dict, path: str, env: dict[str, str]) -> None:
    group = document
    for key in path.split("."):
        group = group[key]
    group["env"] = env


@pytest.mark.parametrize(
    ("path", "file", "service", "environment"),
    [
        pytest.param(
            "topology.event_broker.standalone",
            "compose.yaml",
            "eb-standalone-1",
            {
                "RUST_LOG": "debug",
                "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
                "PERF_EXTRA": "one",
            },
            id="broker",
        ),
        pytest.param(
            "topology.flight_control",
            "compose.yaml",
            "flight-control",
            {"RUST_LOG": "debug", "PERF_EXTRA": "one"},
            id="flight-control",
        ),
        pytest.param(
            "topology.loadgen",
            "loadgen.yaml",
            "loadgen-0",
            {
                "EB_PERF_AUTH": "/auth.json",
                "EB_PERF_IDP_CA": "/keycloak-ca.pem",
                "EB_PERF_WORKER_A_SECRET": "${EB_PERF_WORKER_A_SECRET:?}",
                "EB_PERF_WORKER_B_SECRET": "${EB_PERF_WORKER_B_SECRET:?}",
                "EB_PERF_WORKER_C_SECRET": "${EB_PERF_WORKER_C_SECRET:?}",
                "EB_PERF_WORKER_D_SECRET": "${EB_PERF_WORKER_D_SECRET:?}",
                "EB_PERF_USER_1_1": "${EB_PERF_USER_1_1:?}",
                "EB_PERF_USER_1_2": "${EB_PERF_USER_1_2:?}",
                "EB_PERF_USER_1_3": "${EB_PERF_USER_1_3:?}",
                "EB_PERF_USER_1_4": "${EB_PERF_USER_1_4:?}",
                "EB_PERF_USER_2_1": "${EB_PERF_USER_2_1:?}",
                "EB_PERF_USER_2_2": "${EB_PERF_USER_2_2:?}",
                "EB_PERF_USER_2_3": "${EB_PERF_USER_2_3:?}",
                "EB_PERF_USER_2_4": "${EB_PERF_USER_2_4:?}",
                "EB_PERF_USER_3_1": "${EB_PERF_USER_3_1:?}",
                "EB_PERF_USER_3_2": "${EB_PERF_USER_3_2:?}",
                "EB_PERF_USER_3_3": "${EB_PERF_USER_3_3:?}",
                "EB_PERF_USER_3_4": "${EB_PERF_USER_3_4:?}",
                "EB_PERF_USER_4_1": "${EB_PERF_USER_4_1:?}",
                "EB_PERF_USER_4_2": "${EB_PERF_USER_4_2:?}",
                "EB_PERF_USER_4_3": "${EB_PERF_USER_4_3:?}",
                "EB_PERF_USER_4_4": "${EB_PERF_USER_4_4:?}",
                "RUST_LOG": "debug",
                "PERF_EXTRA": "one",
            },
            id="loadgen",
        ),
        pytest.param(
            "topology.infrastructure.postgres",
            "compose.yaml",
            "postgres",
            {
                "POSTGRES_PASSWORD": "postgres",
                "POSTGRES_DB": "eb_perf",
                "RUST_LOG": "debug",
                "PERF_EXTRA": "one",
            },
            id="postgres",
        ),
        pytest.param(
            "auth.topology.idp",
            "compose.yaml",
            "keycloak",
            {
                "KC_HOSTNAME": "https://keycloak:8443",
                "KC_HTTPS_PORT": "8443",
                "KC_HTTPS_CERTIFICATE_FILE": "/opt/keycloak/certs/server.crt",
                "KC_HTTPS_CERTIFICATE_KEY_FILE": "/opt/keycloak/certs/server.key",
                "KC_HEALTH_ENABLED": "true",
                "KC_METRICS_ENABLED": "true",
                "KC_BOOTSTRAP_ADMIN_USERNAME": "${KC_BOOTSTRAP_ADMIN_USERNAME:?}",
                "KC_BOOTSTRAP_ADMIN_PASSWORD": "${KC_BOOTSTRAP_ADMIN_PASSWORD:?}",
                "RUST_LOG": "debug",
                "PERF_EXTRA": "one",
            },
            id="keycloak",
        ),
    ],
)
def test_a_group_env_reaches_its_service_and_wins_over_the_default_rust_log(
    path, file, service, environment
):
    document = validation_document()
    set_group_env(document, path, {"RUST_LOG": "debug", "PERF_EXTRA": "one"})
    files = render_document(document)

    assert yaml.safe_load(files[file])["services"][service]["environment"] == environment


@pytest.mark.parametrize(
    ("path", "name"),
    [
        pytest.param(
            "topology.event_broker.standalone", "TOOLKIT_DIRECTORY_ENDPOINT", id="broker-owned"
        ),
        pytest.param(
            "topology.event_broker.standalone",
            "APP__OOP_HTTP__INTERNAL_AUTH__SECRET",
            id="broker-secret",
        ),
        pytest.param(
            "topology.flight_control",
            "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET",
            id="flight-control-grpc-secret",
        ),
        pytest.param(
            "topology.flight_control",
            "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET",
            id="flight-control-gateway-secret",
        ),
        pytest.param(
            "topology.event_broker.standalone",
            "APP__OOP_HTTP__INTERNAL_AUTH",
            id="broker-secret-parent",
        ),
        pytest.param(
            "topology.flight_control",
            "APP__GEARS__GRPC_HUB__CONFIG",
            id="flight-control-grpc-secret-parent",
        ),
        pytest.param(
            "topology.event_broker.standalone",
            "APP__OOP_HTTP__INTERNAL_AUTH__SECRET__X",
            id="broker-secret-child",
        ),
        pytest.param("topology.loadgen", "EB_PERF_WORKER_A_SECRET", id="loadgen-owned"),
        pytest.param("topology.infrastructure.postgres", "POSTGRES_DB", id="postgres-owned"),
        pytest.param("auth.topology.idp", "KC_HOSTNAME", id="keycloak-owned"),
    ],
)
def test_a_group_env_name_that_overlaps_one_the_suite_sets_is_refused(path, name):
    document = validation_document()
    set_group_env(document, path, {name: "leaked"})

    with pytest.raises(ProfileError) as refused:
        render_document(document)
    assert str(refused.value) == f"{path}.env sets {name}, which the suite sets itself"


@pytest.mark.parametrize(
    ("path", "service", "name", "environment"),
    [
        pytest.param(
            "topology.event_broker.standalone",
            "eb-standalone-1",
            "APP__OOP_HTTP__LISTEN_ADDR",
            {
                "RUST_LOG": "info",
                "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
                "APP__OOP_HTTP__LISTEN_ADDR": "one",
            },
            id="sibling-of-a-parent",
        ),
        pytest.param(
            "topology.flight_control",
            "flight-control",
            "APP__GEARS__GRPC_HUB__CONFIGS",
            {"RUST_LOG": "info", "APP__GEARS__GRPC_HUB__CONFIGS": "one"},
            id="parent-with-a-longer-last-part",
        ),
        pytest.param(
            "topology.event_broker.standalone",
            "eb-standalone-1",
            "APP__OOP_HTTP__INTERNAL",
            {
                "RUST_LOG": "info",
                "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
                "APP__OOP_HTTP__INTERNAL": "one",
            },
            id="parent-with-a-shorter-last-part",
        ),
        pytest.param(
            "topology.event_broker.standalone",
            "eb-standalone-1",
            "APP__OOP_HTTP__INTERNAL_AUTH__SECRETS",
            {
                "RUST_LOG": "info",
                "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRETS": "one",
            },
            id="secret-with-a-longer-last-part",
        ),
    ],
)
def test_a_group_env_name_beside_a_secret_name_is_rendered(path, service, name, environment):
    document = validation_document()
    set_group_env(document, path, {name: "one"})
    compose = yaml.safe_load(render_document(document)["compose.yaml"])

    assert compose["services"][service]["environment"] == environment


def test_a_dollar_in_a_group_env_value_is_escaped_from_compose_interpolation():
    document = validation_document()
    set_group_env(document, "topology.flight_control", {"PERF_EXTRA": "a$b${HOME}$$"})
    compose = yaml.safe_load(render_document(document)["compose.yaml"])

    assert compose["services"]["flight-control"]["environment"] == {
        "RUST_LOG": "info",
        "PERF_EXTRA": "a$$b$${HOME}$$$$",
    }


def test_the_oop_services_point_at_the_flight_control_directory():
    files = render_profile(load_profile(VALIDATION))
    services = yaml.safe_load(files["compose.yaml"])["services"]

    assert services["eb-standalone-1"]["environment"] == {
        "RUST_LOG": "info",
        "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
    }
    assert services["policy"]["environment"] == {
        "RUST_LOG": "info",
        "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
    }
    assert services["flight-control"]["environment"] == {"RUST_LOG": "info"}


def test_the_broker_mounts_the_idp_ca_file():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["compose.yaml"])["services"]["eb-standalone-1"]

    assert broker["volumes"] == [
        "./eb-standalone-1.yaml:/app/config/gear.yaml:ro",
        "./keycloak/certs/ca.pem:/app/certs/ca.pem:ro",
    ]


def test_every_configured_ca_path_mounts_the_ca_the_run_generates():
    document = validation_document()
    document["auth"]["idp"]["ca_certificate_paths"] = ["/etc/ssl/acme.pem", "/app/certs/ca.pem"]
    compose = yaml.safe_load(render_document(document)["compose.yaml"])

    assert compose["services"]["flight-control"]["volumes"] == [
        "./flight-control.yaml:/app/config/flight-control.yaml:ro",
        "flight-control-data:/app/data",
        "./keycloak/certs/ca.pem:/etc/ssl/acme.pem:ro",
        "./keycloak/certs/ca.pem:/app/certs/ca.pem:ro",
    ]
    assert compose["services"]["eb-standalone-1"]["volumes"] == [
        "./eb-standalone-1.yaml:/app/config/gear.yaml:ro",
        "./keycloak/certs/ca.pem:/etc/ssl/acme.pem:ro",
        "./keycloak/certs/ca.pem:/app/certs/ca.pem:ro",
    ]


def test_the_flight_control_registry_lives_on_a_named_volume():
    files = render_profile(load_profile(VALIDATION))
    compose = yaml.safe_load(files["compose.yaml"])

    assert compose["volumes"] == {"flight-control-data": None}
    assert "flight-control-data:/app/data" in compose["services"]["flight-control"]["volumes"]


def test_the_policy_service_uses_the_profile_replicas_and_cpuset():
    document = validation_document()
    document["auth"]["topology"]["policy"]["replicas"] = 2
    document["auth"]["topology"]["policy"]["resources"]["cpuset"] = "2-3"
    files = render_document(document)
    policy = yaml.safe_load(files["compose.yaml"])["services"]["policy"]

    assert policy == {
        "image": "eb-perf/perf-pdp:test",
        "build": {
            "context": "../../..",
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
        "environment": {
            "RUST_LOG": "info",
            "TOOLKIT_DIRECTORY_ENDPOINT": "http://flight-control:50051",
        },
        "ports": ["127.0.0.1::8082"],
        "cpus": 2,
        "mem_limit": 1073741824,
        "cpuset": "2-3",
        "deploy": {"replicas": 2},
    }


def test_the_policy_gear_config_points_at_an_existing_file_under_the_build_context():
    files = render_profile(load_profile(VALIDATION))
    build = yaml.safe_load(files["compose.yaml"])["services"]["policy"]["build"]
    out_dir = REPO_ROOT / "target" / "eb-perf" / RUN_ID
    config = (out_dir / build["context"] / build["args"]["GEAR_CONFIG"]).resolve()
    assert config == REPO_ROOT / "testing" / "perf" / "event-broker" / "config" / "policy.yaml"
    assert config.is_file()


def test_the_broker_waits_for_postgres_keycloak_and_flight_control():
    files = render_profile(load_profile(VALIDATION))
    broker = yaml.safe_load(files["compose.yaml"])["services"]["eb-standalone-1"]

    assert broker["depends_on"] == {
        "postgres": {"condition": "service_healthy"},
        "keycloak": {"condition": "service_healthy"},
        "flight-control": {"condition": "service_started"},
    }


def test_the_rendered_flight_control_yaml_equals_the_committed_validation_config():
    files = render_profile(load_profile(VALIDATION))

    assert files["flight-control.yaml"] == (SUITE / "config" / "flight-control.yaml").read_text()
    assert (GOLDEN / "flight-control.yaml").read_text() == (
        SUITE / "config" / "flight-control.yaml"
    ).read_text()


def test_every_rendered_allowed_subject_type_is_a_five_token_gts_id():
    profile = load_profile(VALIDATION)
    render_profile(profile)
    entities = flight_control_entities(profile, REPO_ROOT)
    subject_types = sorted({
        subject_type
        for entity in entities
        for subject_type in entity.get("x-gts-traits", {}).get("allowed_subject_types", [])
    })
    assert subject_types, "no allowed subject types were rendered"
    for subject_type in subject_types:
        tokens = subject_type.removeprefix("gts.").removesuffix("~").split(".")
        assert len(tokens) == 5, subject_type
        assert tokens[4].startswith("v"), subject_type
