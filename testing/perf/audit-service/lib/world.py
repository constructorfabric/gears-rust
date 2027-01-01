"""Tenants, tokens, permissions, and event types of the tested server.

A root tenant with 64 children. The setup follows `testing/e2e/suites/audit_service/world.py`.
"""

ROOT = "a0d20000-0000-4000-8000-000000000000"
TENANTS = [f"a0d20000-0000-4000-8000-{n:012x}" for n in range(1, 65)]

# The identity of the Audit gear (`domain/identity.rs`)
GEAR = "00000000-0000-cf01-0000-617564697400"
PRODUCER = "a0d20000-0000-4000-9000-000000000001"
READER = "a0d20000-0000-4000-9000-000000000002"
PRODUCER_TOKEN = "perf-audit-producer"
READER_TOKEN = "perf-audit-reader"

_EVENT = "gts.cf.core.events.event.v1~"
_AUDIT = f"{_EVENT}cf.core.audit.event.v1~"
_ENRICHMENT = f"{_EVENT}cf.core.audit.enrichment.v1~"
_TOPIC = "gts.cf.core.events.topic.v1~cf.core.audit"
RECORD = "gts.cf.core.audit.record.v1~"
CHANGED = f"{_AUDIT}cf.audit_perf._.changed.v1~"
OBJECT = "gts.cf.audit_perf._.object.v1~"
RISK = f"{_ENRICHMENT}cf.audit_perf._.risk.v1~"

# Of each topic
PARTITIONS = 32

# The filters of the search tests find events with these values
KNOWN_ACTOR = "a0d20000-0000-4000-b000-000000000001"
KNOWN_LABEL = "Northwind contract"


def for_k6() -> dict:
    """What the k6 scripts need to build events."""
    return {
        "root": ROOT, "tenants": TENANTS, "event_type": CHANGED, "subject_type": OBJECT, "enrichment_type": RISK,
        "record_type": RECORD, "known_actor": KNOWN_ACTOR, "known_label": KNOWN_LABEL,
    }


def entities() -> list:
    """Types that Types Registry gets from the configuration."""
    draft = "http://json-schema.org/draft-07/schema#"

    def event_type(type_id, topic, key, subject, base, **data):
        return {
            "$id": f"gts://{type_id}",
            "$schema": draft,
            "type": "object",
            "x-gts-traits": {
                "topic": f"{_TOPIC}.{topic}.v1",
                "partition_key": key,
                "allowed_subject_types": [subject],
            },
            "allOf": [{"$ref": f"gts://{base}"}, *([{"type": "object", **data}] if data else [])],
        }

    payload = {
        "type": "object",
        "required": ["new_value"],
        "properties": {"new_value": {"type": "integer"}, "details": {"type": "string"}},
    }
    return [
        {"$id": f"gts://{OBJECT}", "$schema": draft, "type": "object"},
        event_type(CHANGED, "raw", "/id", OBJECT, _AUDIT, properties={
            "data": {"type": "object", "properties": {"payload": payload}},
        }),
        event_type(RISK, "enrichment", "/subject", RECORD, _ENRICHMENT),
    ]


def configure(gears: dict) -> None:
    """Adds everything of this file to the configuration of the server."""
    gears["event-broker"]["config"]["topics"] |= {
        f"{_TOPIC}.{topic}.v1": {"partitions": PARTITIONS} for topic in ("raw", "enrichment")
    }

    def tenant(id, name, parent):
        return {"id": id, "name": name, "parent_id": parent, "status": "active", "self_managed": False}

    def token(token, subject, kind):
        identity = {"subject_id": subject, "subject_tenant_id": ROOT, "token_scopes": ["*"], "subject_type": kind}
        return {"token": token, "identity": identity}

    def rule(name, subject, resource, action, **extra):
        values = [ROOT, *TENANTS]
        return {
            "id": name,
            "subject": {"id": subject},
            "resource_type": resource,
            "actions": [action],
            "paths": [{"predicates": [{"property": "owner_tenant_id", "values": values}]}],
            **extra,
        }

    def grant(name, subject):
        return {
            "id": name,
            "subject": {"id": subject},
            "resource_type": "gts.cf.core.events.",
            "resource_type_match": "prefix",
            "action": "*",
        }

    gears["types-registry"]["config"]["entities"] = entities()
    gears["static-tr-plugin"]["config"]["tenants"] = [
        tenant(ROOT, "Platform", None),
        *(tenant(id, f"Tenant {n}", ROOT) for n, id in enumerate(TENANTS, 1)),
    ]
    gears["static-authn-plugin"]["config"]["tokens"] = [
        token(PRODUCER_TOKEN, PRODUCER, "service"),
        token(READER_TOKEN, READER, "user"),
    ]
    events = {"resource_type_match": "prefix"}
    policy = gears["bss-orders-test-authz-plugin"]["config"]
    policy["rules"] = [
        rule("gear-events", GEAR, "gts.cf.core.events.", "*", **events),
        rule("producer-events", PRODUCER, "gts.cf.core.events.", "*", **events),
        rule("reader-read", READER, RECORD, "read"),
    ]
    policy["unconditional_grants"] = [
        grant("gear-events-without-tenant", GEAR),
        grant("producer-events-without-tenant", PRODUCER),
    ]
