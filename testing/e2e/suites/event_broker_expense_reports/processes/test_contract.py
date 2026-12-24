"""The GTS documents that the two jobs and the service publish to the platform's types registry."""

from __future__ import annotations

import json
from datetime import datetime
from pathlib import Path

from .registry import OIDC_PLUGIN, list_entities
from .stack import WRONG_PLATFORM_SECRET

REPOSITORY = Path(__file__).parents[5]
EVENT_BASES = REPOSITORY / "gears/system/event-broker/docs/schemas"
CONTRACT = REPOSITORY / "examples/event-broker-expense-reports/reports/reports-sdk/schemas"
EXPECTED = Path(__file__).parent / "expected"

EVENT = "gts.cf.core.events.event.v1~"
TOPIC = "gts.cf.core.events.topic.v1~"
REPORTS_TOPIC = f"{TOPIC}fabrikam.finance.reports.events.v1"
COMPLETED = f"{EVENT}fabrikam.finance.reports.completed.v1~"
READY = f"{EVENT}fabrikam.finance.reports.ready.v1~"
REQUESTED = f"{EVENT}fabrikam.finance.reports.requested.v1~"

WRONG_SECRET = {"APP__OOP_HTTP__INTERNAL_AUTH__SECRET": WRONG_PLATFORM_SECRET}


def _document(folder: Path, name: str) -> dict:
    return json.loads((folder / name).read_text(encoding="utf-8"))


async def _started_at(stack, process: str) -> datetime:
    [line] = await stack.log_lines(process, "OoP gear bootstrap starting", count=1)
    return datetime.fromisoformat(line["timestamp"])


async def _contract(stack) -> list[dict]:
    """The topic, then the event types, as the registry holds them."""
    return [
        *await list_entities(
            stack.flight_control_url, f"{TOPIC}fabrikam.finance.reports.*", "instance"
        ),
        *await list_entities(
            stack.flight_control_url, f"{EVENT}fabrikam.finance.reports.*", "type_schema"
        ),
    ]


async def test_the_broker_publishes_the_event_bases_before_any_service_starts(stack):
    [publishing] = await stack.log_lines(
        "event-broker-publish-gts", "publishing GTS manifests", count=1
    )
    assert publishing["fields"] == {
        "message": "publishing GTS manifests",
        "publishers": 3,
        "registry": stack.flight_control_url,
    }

    [event, completed, ready, requested, topic] = await list_entities(
        stack.flight_control_url, "gts.cf.core.events.*", "type_schema"
    )
    # The three types between the bases are the contract's.
    assert [completed["gts_id"], ready["gts_id"], requested["gts_id"]] == [
        COMPLETED,
        READY,
        REQUESTED,
    ]
    event_document = _document(EVENT_BASES, f"{EVENT}.schema.json")
    topic_document = _document(EVENT_BASES, f"{TOPIC}.schema.json")
    event_created_at = event["origin"]["created_at"]
    topic_created_at = topic["origin"]["created_at"]
    assert [event, topic] == [
        {
            "gts_id": EVENT,
            "gts_uuid": "1eb89084-816e-57ea-b343-2a34ff8240d1",
            "kind": "type_schema",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": event_created_at,
                "updated_at": event_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": event_document,
            # A base refers to no other schema, so resolving it changes nothing.
            "resolved_schema": event_document,
            "effective_traits": {
                "allowed_subject_types": [],
                "partition_key": "/subject_tenant",
            },
            "effective_traits_schema": _document(
                EXPECTED, f"{EVENT}.effective_traits_schema.json"
            ),
            "provenance": {"compatibility_check_skipped": False},
        },
        {
            "gts_id": TOPIC,
            "gts_uuid": "bcbe596d-64f4-51cd-974e-b7434566cda0",
            "kind": "type_schema",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": topic_created_at,
                "updated_at": topic_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": topic_document,
            "resolved_schema": topic_document,
            "effective_traits": {},
            "effective_traits_schema": {"$schema": "http://json-schema.org/draft-07/schema#"},
            "provenance": {"compatibility_check_skipped": False},
        },
    ]
    # The job published them: only flight-control ran.
    published_after = datetime.fromisoformat(publishing["timestamp"])
    policy_started = await _started_at(stack, "policy")
    for created_at in (event_created_at, topic_created_at):
        assert published_after < datetime.fromisoformat(created_at) < policy_started


async def test_the_service_job_publishes_the_contract_before_the_broker_starts(stack):
    [topic, completed, ready, requested] = await _contract(stack)
    topic_created_at = topic["origin"]["created_at"]
    completed_created_at = completed["origin"]["created_at"]
    ready_created_at = ready["origin"]["created_at"]
    requested_created_at = requested["origin"]["created_at"]
    assert [topic, completed, ready, requested] == [
        {
            "gts_id": REPORTS_TOPIC,
            "gts_uuid": "f1b161e4-7edb-5279-ba4f-85b0c1760dc0",
            "kind": "instance",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": topic_created_at,
                "updated_at": topic_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": _document(CONTRACT, f"{REPORTS_TOPIC}.json"),
        },
        {
            "gts_id": COMPLETED,
            "gts_uuid": "e9ca1163-4b73-5fa7-86c3-7d80f9d14ead",
            "kind": "type_schema",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": completed_created_at,
                "updated_at": completed_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": _document(CONTRACT, f"{COMPLETED}.schema.json"),
            "resolved_schema": _document(EXPECTED, f"{COMPLETED}.resolved_schema.json"),
            "effective_traits": {
                "topic": REPORTS_TOPIC,
                "allowed_subject_types": ["gts.fabrikam.finance.reports.activity.v1~"],
                "partition_key": "/subject_tenant",
            },
            "effective_traits_schema": _document(
                EXPECTED, f"{EVENT}.effective_traits_schema.json"
            ),
            "provenance": {"compatibility_check_skipped": False},
        },
        {
            "gts_id": READY,
            "gts_uuid": "59d1bf3a-3db8-576f-8053-7998b0638f47",
            "kind": "type_schema",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": ready_created_at,
                "updated_at": ready_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": _document(CONTRACT, f"{READY}.schema.json"),
            "resolved_schema": _document(EXPECTED, f"{READY}.resolved_schema.json"),
            "effective_traits": {
                "topic": REPORTS_TOPIC,
                "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
                "partition_key": "/subject_tenant",
            },
            "effective_traits_schema": _document(
                EXPECTED, f"{EVENT}.effective_traits_schema.json"
            ),
            "provenance": {"compatibility_check_skipped": False},
        },
        {
            "gts_id": REQUESTED,
            "gts_uuid": "94879ee0-3796-548a-a05a-a53595eb4980",
            "kind": "type_schema",
            "origin": {
                "type": "managed",
                "resource_version": 1,
                "created_at": requested_created_at,
                "updated_at": requested_created_at,
            },
            "lifecycle_status": "active",
            "ownership": "global",
            "content": _document(CONTRACT, f"{REQUESTED}.schema.json"),
            "resolved_schema": _document(EXPECTED, f"{REQUESTED}.resolved_schema.json"),
            "effective_traits": {
                "topic": REPORTS_TOPIC,
                "allowed_subject_types": ["gts.fabrikam.finance.reports.report.v1~"],
                "partition_key": "/id",
            },
            "effective_traits_schema": _document(
                EXPECTED, f"{EVENT}.effective_traits_schema.json"
            ),
            "provenance": {"compatibility_check_skipped": False},
        },
    ]
    # The job published them: of the services, only the policy had started.
    policy_started = await _started_at(stack, "policy")
    broker_started = await _started_at(stack, "event-broker")
    for created_at in (
        topic_created_at,
        completed_created_at,
        ready_created_at,
        requested_created_at,
    ):
        assert policy_started < datetime.fromisoformat(created_at) < broker_started


async def test_both_pods_republish_the_contract_unchanged(stack):
    for pod in ("reports-worker", "reports-api"):
        finished = await stack.log_lines(pod, "reconciliation finished", count=3)
        reports = [line["fields"] for line in finished if line["span"]["publisher"] == "reports"]
        assert len(reports) == 1, finished
        [fields] = reports
        assert fields == {
            "message": "reconciliation finished",
            "log_kind": "reconcile_finished",
            "stop": "up_to_date",
            "elapsed_ms": fields["elapsed_ms"],
            "desired": 4,
            "admitted": 4,
            "rejected": 0,
            "pending": 0,
            "undecided": 0,
            "passes": 1,
        }

    contract = await _contract(stack)
    assert [entity["gts_id"] for entity in contract] == [REPORTS_TOPIC, COMPLETED, READY, REQUESTED]
    pods_started = min(
        await _started_at(stack, "reports-worker"), await _started_at(stack, "reports-api")
    )
    # Neither pod changed a document: its last change is older than both.
    for entity in contract:
        created_at = entity["origin"]["created_at"]
        assert entity["origin"] == {
            "type": "managed",
            "resource_version": 1,
            "created_at": created_at,
            "updated_at": created_at,
        }
        assert datetime.fromisoformat(created_at) < pods_started


async def test_a_second_service_job_publishes_nothing_new(stack):
    before = await _contract(stack)
    assert [entity["gts_id"] for entity in before] == [REPORTS_TOPIC, COMPLETED, READY, REQUESTED]

    stack.publish_contract("reports-publish-gts-again")

    assert await _contract(stack) == before


async def test_a_broker_publish_with_a_wrong_platform_secret_fails(new_platform):
    status, log = new_platform.run_event_bases_job("event-broker-publish-gts", WRONG_SECRET)

    assert status == 1, log
    # The report the job ends with; the log's own lines are JSON.
    assert [line for line in log.splitlines() if not line.startswith("{")] == [
        "Error: GTS publication failed:",
        (
            "authn-resolver: refused: authn-resolver: GTS publication refused: authn-resolver: "
            "publishing type schema "
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~ failed: "
            "failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 "
            "pending of 1 identifiers; "
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation "
            "precondition not met"
        ),
        (
            "event-broker: refused: event-broker: GTS publication refused: event-broker: "
            "publishing entities failed: failed_precondition; reconciliation stopped "
            "(read_failed) with 0 rejected and 2 pending of 2 identifiers; "
            "gts.cf.core.events.event.v1~: pending.refused (unauthenticated) "
            "[INTERNAL_AUTH_FAILED]; gts.cf.core.events.topic.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation "
            "precondition not met"
        ),
        (
            "oidc-authn-plugin: refused: oidc-authn-plugin: GTS publication refused: "
            "oidc-authn-plugin: publishing instance "
            f"{OIDC_PLUGIN} "
            "failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected "
            "and 1 pending of 1 identifiers; "
            f"{OIDC_PLUGIN}: "
            "pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: "
            "Operation precondition not met"
        ),
        "",
    ], log
    assert await list_entities(
        new_platform.flight_control_url, "gts.cf.core.events.*", "type_schema"
    ) == []


async def test_a_service_publish_with_a_wrong_platform_secret_fails(new_platform):
    new_platform.publish_event_bases("event-broker-publish-gts")

    status, log = new_platform.run_contract_job("reports-publish-gts", WRONG_SECRET)

    assert status == 1, log
    # The report the job ends with; the log's own lines are JSON.
    assert [line for line in log.splitlines() if not line.startswith("{")] == [
        "Error: GTS publication failed:",
        (
            "authn-resolver: refused: authn-resolver: GTS publication refused: authn-resolver: "
            "publishing type schema "
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~ failed: "
            "failed_precondition; reconciliation stopped (read_failed) with 0 rejected and 1 "
            "pending of 1 identifiers; "
            "gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation "
            "precondition not met"
        ),
        (
            "oidc-authn-plugin: refused: oidc-authn-plugin: GTS publication refused: "
            "oidc-authn-plugin: publishing instance "
            f"{OIDC_PLUGIN} "
            "failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected "
            "and 1 pending of 1 identifiers; "
            f"{OIDC_PLUGIN}: "
            "pending.refused (unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: "
            "Operation precondition not met"
        ),
        (
            "reports: refused: reports: GTS publication refused: reports: publishing entities "
            "failed: failed_precondition; reconciliation stopped (read_failed) with 0 rejected "
            "and 4 pending of 4 identifiers; "
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]; "
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]; "
            "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]; "
            "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1: pending.refused "
            "(unauthenticated) [INTERNAL_AUTH_FAILED]: failed_precondition: Operation "
            "precondition not met"
        ),
        "",
    ], log
    assert await _contract(new_platform) == []


async def test_the_service_publishes_the_contract_before_it_starts(stack, new_platform):
    new_platform.publish_event_bases("event-broker-publish-gts")
    new_platform.start_policy()
    assert await _contract(new_platform) == []

    # Only `start_platform` creates the shared `reports` database.
    new_platform.start_api(database=new_platform.new_reports_database("reports"))

    finished = await new_platform.log_lines("reports-api", "reconciliation finished", count=3)
    [admitted] = [line for line in finished if line["span"]["publisher"] == "reports"]
    assert admitted["fields"] == {
        "message": "reconciliation finished",
        "log_kind": "reconcile_finished",
        "stop": "completed",
        "elapsed_ms": admitted["fields"]["elapsed_ms"],
        "desired": 4,
        "admitted": 4,
        "rejected": 0,
        "pending": 0,
        "undecided": 0,
        "passes": 1,
    }
    [registered] = await new_platform.log_lines(
        "reports-api", "registered with DirectoryService", count=1
    )
    api_started = await _started_at(new_platform, "reports-api")
    admitted_at = datetime.fromisoformat(admitted["timestamp"])
    assert admitted_at < datetime.fromisoformat(registered["timestamp"])

    contract = await _contract(new_platform)
    # The job published the same documents to the shared registry, where another test compares them
    # with the committed ones.
    assert contract == [
        {**published, "origin": entity["origin"]}
        for published, entity in zip(await _contract(stack), contract, strict=True)
    ]
    assert [entity["gts_id"] for entity in contract] == [REPORTS_TOPIC, COMPLETED, READY, REQUESTED]
    for entity in contract:
        created_at = entity["origin"]["created_at"]
        assert entity["origin"] == {
            "type": "managed",
            "resource_version": 1,
            "created_at": created_at,
            "updated_at": created_at,
        }
        assert api_started < datetime.fromisoformat(created_at) < admitted_at
