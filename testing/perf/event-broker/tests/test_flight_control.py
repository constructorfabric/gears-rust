from pathlib import Path

import pytest
import yaml

from runner.build import flight_control_recipe
from runner.profile import load_profile, resolve_profile
from runner.render import RenderError, flight_control_document, flight_control_entities

SUITE = Path(__file__).resolve().parents[1]
REPO = SUITE.parents[2]
VALIDATION = SUITE / "profiles" / "validation.yaml"


def validation_document() -> dict:
    return yaml.safe_load(VALIDATION.read_text())


def test_the_validation_profile_renders_the_directory_the_edge_and_a_sqlite_registry():
    document = flight_control_document(load_profile(VALIDATION), REPO)
    assert document["server"] == {"home_dir": "/app/data"}
    assert document["logging"] == {"default": {
        "console_level": "info",
        "file": "logs/flight-control.log",
        "file_level": "info",
        "max_age_days": 28,
        "max_backups": 3,
        "max_size_mb": 10,
    }}
    assert document["database"] == {"servers": {}}
    assert document["gears"]["api-gateway"] == {"config": {
        "bind_addr": "0.0.0.0:8087",
        "advertise_uri": "http://flight-control:8087",
        "auth_disabled": False,
        "require_auth_by_default": True,
        "internal_auth": {"provider": "shared_secret", "peer_name": "platform"},
    }}
    assert document["gears"]["grpc-hub"] == {"config": {
        "listen_addr": "0.0.0.0:50051",
        "internal_auth": {"provider": "shared_secret", "peer_name": "platform"},
        "internal_auth_enforcement": "required",
    }}
    assert document["gears"]["service-discovery"] == {
        "config": {"trusted_registrars": ["platform"]},
    }
    assert document["gears"]["types-registry"]["database"] == {
        "engine": "sqlite", "file": "types_registry.db", "params": {"busy_timeout": "5000"},
    }


def test_the_oidc_plugin_trusts_the_profile_issuer_and_audience():
    document = flight_control_document(load_profile(VALIDATION), REPO)
    assert document["gears"]["authn-resolver"] == {"config": {"vendor": "eb-perf"}}
    assert document["gears"]["oidc-authn-plugin"] == {"config": {
        "vendor": "eb-perf",
        "jwt": {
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
        },
        "http_client": {
            "request_timeout": "5s",
            "custom_ca_certificate_paths": ["/app/certs/ca.pem"],
        },
        "s2s_oauth": {
            "discovery_url": "https://keycloak:8443/realms/eb-perf",
            "default_subject_type": "gts.cf.perf.identity.worker.v1~",
        },
    }}


def test_the_registry_entities_are_the_topics_then_their_event_types():
    entities = flight_control_entities(load_profile(VALIDATION), REPO)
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


def test_a_flat_event_type_carries_the_ten_field_schema_and_an_empty_one_carries_null():
    entities = flight_control_entities(load_profile(VALIDATION), REPO)
    assert entities[0] == {
        "id": "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
        "description": "eb-perf topic t0001",
        "retention": "P1D",
    }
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
            "partition_key": "/subject_tenant",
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
    assert entities[5] == {
        "$id": "gts://gts.cf.core.events.event.v1~cf.perf.t0001.empty.v1~",
        "$schema": "http://json-schema.org/draft-07/schema#",
        "description": "eb-perf event type t0001 empty",
        "x-gts-traits": {
            "topic": "gts.cf.core.events.topic.v1~cf.perf.t0001.topic.v1",
            "allowed_subject_types": [
                "gts.cf.perf.identity.user.v1~",
                "gts.cf.perf.identity.worker.v1~",
            ],
            "partition_key": "/subject_tenant",
        },
        "type": "object",
        "allOf": [
            {"$ref": "gts://gts.cf.core.events.event.v1~"},
            {"type": "object", "properties": {"data": {"type": "null"}}},
        ],
    }


def test_every_event_type_allows_both_identity_classes_on_its_topic():
    entities = flight_control_entities(load_profile(VALIDATION), REPO)
    for index, entity in enumerate(entities[4:-2]):
        assert entity["x-gts-traits"] == {
            "topic": f"gts.cf.core.events.topic.v1~cf.perf.t{index // 2 + 1:04d}.topic.v1",
            "allowed_subject_types": [
                "gts.cf.perf.identity.user.v1~",
                "gts.cf.perf.identity.worker.v1~",
            ],
            "partition_key": "/subject_tenant",
        }


def test_the_committed_config_is_the_validation_render():
    committed = yaml.safe_load((SUITE / "config" / "flight-control.yaml").read_text())
    assert committed == flight_control_document(load_profile(VALIDATION), REPO)


def test_the_flight_control_recipe_builds_oidc_authn_without_the_static_default():
    assert flight_control_recipe(REPO, "test-tag") == {
        "image": "eb-perf/flight-control:test-tag",
        "build": {
            "context": str(REPO),
            "dockerfile": "deploy/docker/flight-control.Dockerfile",
            "args": {
                "CARGO_NO_DEFAULT_FEATURES": "1",
                "CARGO_FEATURES": "oidc-authn",
                "BUILD_PROFILE": "release",
            },
        },
    }


def test_the_flight_control_recipe_points_at_an_existing_dockerfile():
    recipe = flight_control_recipe(REPO, "test-tag")
    assert (Path(recipe["build"]["context"]) / recipe["build"]["dockerfile"]).is_file()


def test_an_unrendered_shape_is_refused_before_any_entity_is_built():
    document = validation_document()
    document["events"]["shapes"] = [{"shape": "nested"}]
    profile = resolve_profile(document)
    with pytest.raises(RenderError) as refused:
        flight_control_document(profile, REPO)
    assert str(refused.value) == "events shape nested is not rendered yet (shape catalog, PR 7)"


def test_the_rendered_flight_control_holds_no_secret_or_password_key():
    document = flight_control_document(load_profile(VALIDATION), REPO)
    forbidden = {"secret", "password", "client_secret_env", "password_env_prefix"}
    keys = set()

    def collect(value):
        if isinstance(value, dict):
            for key, item in value.items():
                keys.add(key)
                collect(item)
        elif isinstance(value, list):
            for item in value:
                collect(item)

    collect(document)
    assert keys & forbidden == set()
