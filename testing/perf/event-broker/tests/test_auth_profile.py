from pathlib import Path

import pytest
import yaml

from runner.profile import ProfileError, load_profile, resolve_profile
from runner.validate import validate_profile

SUITE = Path(__file__).resolve().parents[1]
VALIDATION = SUITE / "profiles" / "validation.yaml"


def validation_document() -> dict:
    return yaml.safe_load(VALIDATION.read_text())


def refusal_of_schema(document: dict) -> str:
    with pytest.raises(ProfileError) as refused:
        resolve_profile(document)
    return str(refused.value)


def refusal_of_validator(document: dict) -> str:
    profile = resolve_profile(document)
    with pytest.raises(ProfileError) as refused:
        validate_profile(profile)
    return str(refused.value)


def test_the_validation_profile_resolves_its_auth_block():
    assert load_profile(VALIDATION)["auth"] == {
        "idp": {
            "kind": "oidc",
            "image": "quay.io/keycloak/keycloak:26.0@sha256:09a381c715ab0b111835b70f2905955274843a219c6f27efb348e4d9f4086858",
            "issuer": "https://keycloak:8443/realms/eb-perf",
            "audience": "event-broker",
            "ca_certificate_paths": ["/app/certs/ca.pem"],
            "access_token_lifetime": "5m",
        },
        "tenants": [
            {
                "id": "00000000-0000-0000-0000-00000000000a",
                "client_id": "eb-perf-worker-a",
                "client_secret_env": "EB_PERF_WORKER_A_SECRET",
                "subject_type": "gts.cf.perf.identity.worker.v1~",
            },
            {
                "id": "00000000-0000-0000-0000-00000000000b",
                "client_id": "eb-perf-worker-b",
                "client_secret_env": "EB_PERF_WORKER_B_SECRET",
                "subject_type": "gts.cf.perf.identity.worker.v1~",
            },
            {
                "id": "00000000-0000-0000-0000-00000000000c",
                "client_id": "eb-perf-worker-c",
                "client_secret_env": "EB_PERF_WORKER_C_SECRET",
                "subject_type": "gts.cf.perf.identity.worker.v1~",
            },
            {
                "id": "00000000-0000-0000-0000-00000000000d",
                "client_id": "eb-perf-worker-d",
                "client_secret_env": "EB_PERF_WORKER_D_SECRET",
                "subject_type": "gts.cf.perf.identity.worker.v1~",
            },
        ],
        "users": {
            "client_id": "eb-perf-cli",
            "password_env_prefix": "EB_PERF_USER_",
            "per_tenant": 4,
            "subject_type": "gts.cf.perf.identity.user.v1~",
        },
        "topology": {
            "idp": {
                "replicas": 1,
                "resources": {"cpus": 2, "memory": "1GiB"},
                "env": {"JAVA_OPTS_KC_HEAP": "-Xms64m -Xmx512m"},
            },
            "policy": {
                "kind": "perf-pdp",
                "replicas": 1,
                "resources": {"cpus": 2, "memory": "1GiB", "cpuset": "0-1"},
                "capacity_evals_per_s": 2000,
            },
        },
    }


def test_a_profile_without_an_auth_block_is_refused():
    document = validation_document()
    del document["auth"]
    assert refusal_of_schema(document) == "$: 'auth' is a required property"


def test_an_auth_block_set_to_none_is_refused():
    document = validation_document()
    document["auth"] = "none"
    assert refusal_of_schema(document) == "$.auth: 'none' is not of type 'object'"


def test_an_unknown_idp_kind_is_refused():
    document = validation_document()
    document["auth"]["idp"]["kind"] = "ldap"
    assert refusal_of_schema(document) == "$.auth.idp.kind: 'ldap' is not one of ['oidc']"


def test_an_unknown_policy_kind_is_refused():
    document = validation_document()
    document["auth"]["topology"]["policy"]["kind"] = "static"
    assert refusal_of_schema(document) == (
        "$.auth.topology.policy.kind: 'static' is not one of ['perf-pdp']"
    )


def test_a_missing_audience_is_refused():
    document = validation_document()
    del document["auth"]["idp"]["audience"]
    assert refusal_of_schema(document) == "$.auth.idp: 'audience' is a required property"


def test_a_token_that_expires_inside_the_measured_window_is_refused():
    document = validation_document()
    document["auth"]["idp"]["access_token_lifetime"] = "30s"
    assert refusal_of_validator(document) == (
        "auth.idp.access_token_lifetime must exceed run.measure + run.drain_timeout + "
        "run.consumer_lead; found 30s <= 155s"
    )


def test_an_issuer_that_ends_with_a_slash_is_refused():
    document = validation_document()
    document["auth"]["idp"]["issuer"] = "https://keycloak:8443/realms/eb-perf/"
    assert refusal_of_validator(document) == (
        "auth.idp.issuer must not end with /; found https://keycloak:8443/realms/eb-perf/"
    )


@pytest.mark.parametrize("name", ["EB_PERF_AUTH", "EB_PERF_IDP_CA"])
def test_a_client_secret_variable_that_the_loadgen_uses_for_a_path_is_refused(name):
    document = validation_document()
    document["auth"]["tenants"][1]["client_secret_env"] = name
    assert refusal_of_validator(document) == (
        f"auth.tenants[1].client_secret_env must not be {name}: the suite sets it on the loadgen"
    )


def test_a_standalone_profile_with_a_postgres_cluster_cache_is_refused():
    document = validation_document()
    document["topology"]["cluster_cache"]["provider"] = "postgres"
    assert refusal_of_validator(document) == (
        "topology.mode standalone takes cluster_cache.provider standalone; found postgres"
    )


@pytest.mark.parametrize(
    ("path", "name"),
    [
        pytest.param("topology.event_broker.standalone", "event_broker.standalone", id="broker"),
        pytest.param("topology.flight_control", "topology.flight_control", id="flight-control"),
        pytest.param(
            "topology.infrastructure.postgres", "topology.infrastructure.postgres", id="postgres"
        ),
        pytest.param("auth.topology.idp", "auth.topology.idp", id="keycloak"),
    ],
)
def test_a_standalone_profile_with_two_replicas_of_a_single_instance_group_is_refused(path, name):
    document = validation_document()
    group = document
    for key in path.split("."):
        group = group[key]
    group["replicas"] = 2
    assert refusal_of_validator(document) == f"{name}.replicas must be 1; found 2"


def test_a_pinned_tenant_outside_the_auth_tenants_is_refused():
    document = validation_document()
    document["workload"][0]["producers"]["identity"] = (
        "tenant_wide:00000000-0000-0000-0000-0000000000ff"
    )
    assert refusal_of_validator(document) == (
        "workload[0].producers.identity tenant "
        "00000000-0000-0000-0000-0000000000ff is not in auth.tenants"
    )


def test_topics_tenants_must_equal_the_auth_tenants_for_a_tenant_wide_phase():
    document = validation_document()
    document["topics"]["tenants"] = 5
    assert refusal_of_validator(document) == (
        "topics.tenants must equal len(auth.tenants) for a tenant_wide phase; found 5 != 4"
    )


def test_a_user_scoped_phase_that_outdraws_the_user_pool_is_refused():
    document = validation_document()
    document["workload"][0]["producers"].update({"identity": "user_scoped", "count": 100})
    assert refusal_of_validator(document) == (
        "workload[0] draws 100 users but auth.users.per_tenant x len(auth.tenants) = 16"
    )


def test_tenant_wide_with_only_mine_is_refused():
    document = validation_document()
    document["workload"][0]["consumers"] = {"groups": 2, "ownership": "only_mine"}
    assert refusal_of_validator(document) == (
        "phase 0: consumers in a tenant_wide phase are not supported yet (#7061)"
    )


def test_a_pinned_tenant_wide_phase_with_only_mine_is_refused():
    document = validation_document()
    document["workload"][0]["producers"]["identity"] = (
        "tenant_wide:00000000-0000-0000-0000-00000000000a"
    )
    document["workload"][0]["consumers"] = {"groups": 2, "ownership": "only_mine"}
    assert refusal_of_validator(document) == (
        "phase 0: consumers in a tenant_wide phase are not supported yet (#7061)"
    )


def test_user_scoped_with_entire_tenant_is_refused():
    document = validation_document()
    document["workload"][0]["producers"]["identity"] = "user_scoped"
    document["workload"][0]["consumers"] = {"groups": 2, "ownership": "entire_tenant"}
    assert refusal_of_validator(document) == (
        "workload[0].consumers.ownership must be only_mine for identity user_scoped; "
        "found entire_tenant"
    )


def test_a_profile_with_one_tenant_is_refused():
    document = validation_document()
    document["auth"]["tenants"] = document["auth"]["tenants"][:1]
    document["auth"]["users"]["per_tenant"] = 8
    document["topics"]["tenants"] = 1
    assert refusal_of_validator(document) == (
        "auth.tenants needs two different ids for the cross-tenant deny probe; found 1"
    )


def test_a_profile_with_two_tenants_of_one_id_is_refused():
    document = validation_document()
    document["auth"]["tenants"] = document["auth"]["tenants"][:2]
    document["auth"]["tenants"][1]["id"] = "00000000-0000-0000-0000-00000000000a"
    document["topics"]["tenants"] = 2
    assert refusal_of_validator(document) == (
        "auth.tenants needs two different ids for the cross-tenant deny probe; found 1"
    )


def test_a_profile_with_two_tenants_of_different_ids_is_accepted():
    document = validation_document()
    document["auth"]["tenants"] = document["auth"]["tenants"][:2]
    document["topics"]["tenants"] = 2
    validate_profile(resolve_profile(document))


def test_a_tenant_wide_phase_with_default_consumers_is_refused():
    document = validation_document()
    document["workload"][0]["consumers"] = {"groups": 2}
    assert refusal_of_validator(document) == (
        "phase 0: consumers.ownership entire_tenant is not supported yet (#7061)"
    )


def test_a_pinned_tenant_wide_phase_with_consumers_is_refused():
    document = validation_document()
    document["workload"][0]["producers"]["identity"] = (
        "tenant_wide:00000000-0000-0000-0000-00000000000a"
    )
    document["workload"][0]["consumers"] = {"groups": 2, "ownership": "entire_tenant"}
    assert refusal_of_validator(document) == (
        "phase 0: consumers.ownership entire_tenant is not supported yet (#7061)"
    )


def test_a_consumer_only_phase_with_default_ownership_is_refused():
    document = validation_document()
    del document["workload"][1]["producers"]
    document["workload"][1]["consumers"] = {"groups": 2}
    assert refusal_of_validator(document) == (
        "phase 1: consumers.ownership entire_tenant is not supported yet (#7061)"
    )


def test_a_consumer_only_phase_with_only_mine_is_refused():
    document = validation_document()
    del document["workload"][1]["producers"]
    assert refusal_of_validator(document) == (
        "phase 1: consumers.ownership only_mine needs producers in the same phase"
    )


def test_an_open_loop_profile_over_the_pdp_budget_is_refused():
    document = validation_document()
    document["auth"]["topology"]["policy"]["capacity_evals_per_s"] = 100
    assert refusal_of_validator(document) == (
        "PDP budget exceeded: 2 x 300 ev/s = 600 > policy.replicas 1 x "
        "capacity_evals_per_s 100 = 100"
    )


def test_the_validation_identities_resolve_their_default_ownership():
    resolved = resolve_profile(validation_document())
    assert resolved["workload"][0]["producers"]["identity"] == "tenant_wide"
    assert resolved["workload"][1]["consumers"]["ownership"] == "only_mine"


def test_the_schema_accepts_a_pinned_tenant_identity():
    document = validation_document()
    document["workload"][0]["producers"]["identity"] = (
        "tenant_wide:00000000-0000-0000-0000-00000000000a"
    )
    resolved = resolve_profile(document)
    validate_profile(resolved)
    assert resolved["workload"][0]["producers"]["identity"] == (
        "tenant_wide:00000000-0000-0000-0000-00000000000a"
    )


def test_a_tenant_id_that_is_not_a_uuid_is_refused():
    document = validation_document()
    document["auth"]["tenants"][0]["id"] = "tenant-a"
    assert refusal_of_schema(document) == (
        "$.auth.tenants[0].id: 'tenant-a' does not match "
        "'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'"
    )


@pytest.mark.parametrize(
    "name",
    [
        pytest.param("app__oop_http__internal_auth__secret", id="lower-case"),
        pytest.param("APP__GEARS__GRPC-HUB__CONFIG__INTERNAL_AUTH__SECRET", id="dash"),
        pytest.param("APP__OOP_HTTP.INTERNAL_AUTH.SECRET", id="dots"),
        pytest.param(" APP__OOP_HTTP__INTERNAL_AUTH__SECRET", id="leading-space"),
        pytest.param("APP__OOP_HTTP__INTERNAL_AUTH__SECRET\n", id="last-newline"),
    ],
)
def test_a_group_env_name_outside_upper_case_digits_and_underscore_is_refused(name):
    document = validation_document()
    document["topology"]["event_broker"]["standalone"]["env"] = {name: "leaked"}
    assert refusal_of_schema(document) == (
        f"$.topology.event_broker.standalone.env: {name!r} does not match "
        "'^[A-Z_][A-Z0-9_]*$(?!\\\\n)'"
    )


@pytest.mark.parametrize(
    "name",
    [
        pytest.param(True, id="yaml-boolean"),
        pytest.param(1, id="yaml-integer"),
    ],
)
def test_a_group_env_name_that_yaml_does_not_read_as_a_string_is_refused(name):
    document = validation_document()
    document["topology"]["event_broker"]["standalone"]["env"] = {name: "x"}
    assert refusal_of_schema(document) == (
        f"$.topology.event_broker.standalone.env: {name} is not of type 'string'"
    )


def test_a_health_check_name_that_yaml_does_not_read_as_a_string_is_refused():
    document = validation_document()
    document["health"] = {"checks": {True: {"enabled": False}}}
    assert refusal_of_schema(document) == "$.health.checks: True is not of type 'string'"


def test_a_missing_idp_image_is_refused():
    document = validation_document()
    del document["auth"]["idp"]["image"]
    assert refusal_of_schema(document) == "$.auth.idp: 'image' is a required property"


def test_a_tag_only_idp_image_is_refused():
    document = validation_document()
    document["auth"]["idp"]["image"] = "quay.io/keycloak/keycloak:26.0"
    assert refusal_of_schema(document) == (
        "$.auth.idp.image: 'quay.io/keycloak/keycloak:26.0' does not match "
        "'^[a-z0-9][a-z0-9._/-]*:[A-Za-z0-9._-]+@sha256:[0-9a-f]{64}$'"
    )
