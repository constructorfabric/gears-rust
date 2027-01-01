"""Topics, event types, and tenants of the tested server, and how the events are spread over them.

`k6/events.js` picks the topic, the type, and the tenant of every event with these numbers.
"""

from dataclasses import dataclass, field

SIZES = ("small", "medium", "large")

# Topics by the number of their event types, and by the number of their events: 100 topics, 1000 types
TOPICS = {
    1: {"small": 30, "medium": 15, "large": 5},
    10: {"small": 27, "medium": 14, "large": 4},
    100: {"small": 3, "medium": 1, "large": 1},
}
# A large topic gets 100 times more events than a small one
TOPIC_WEIGHTS = {"small": 1, "medium": 10, "large": 100}

# 10,000 tenants. 1% of them create most of the events
TENANTS = {"small": 9000, "medium": 900, "large": 100}
TENANT_SHARES = {"small": 0.1, "medium": 0.3, "large": 0.6}
# A tenant sends this part of its events to its home: one type in one topic of its own size. The others go to all topics
HOME_SHARE = 0.5

# Readers of each probe test, if there are enough partitions. Every reader of the suite has a partition of its own, so its
# first read in a round comes from the database and not from the cache of the broker
READERS = 12
PAGE = 50
# Events of each reader before the first round, enough for a full page with every filter
SEED = PAGE * 5

ROOT = "eb9e0000-0000-4000-8000-000000000000"
PUBLISHER = "eb9e0000-0000-4000-9000-000000000001"
PUBLISHER_TOKEN = "perf-event-broker-publisher"

_TOPIC = "gts.cf.core.events.topic.v1~cf.eb_perf._"
_EVENT = "gts.cf.core.events.event.v1~"
ACCOUNT = "gts.cf.eb_perf.common.account.v1~"
ORDER = "gts.cf.eb_perf.common.order.v1~"
REFUND = "gts.cf.eb_perf.rare.refund.v1~"


@dataclass
class Topic:
    id: str
    size: str
    types: list


@dataclass
class Reader:
    """A user of one tenant, who reads the home of this tenant with one of the filters."""

    size: str
    filter: "Filter"
    partition: int
    tenant: str
    user: str
    token: str
    topic: str
    type: str


@dataclass
class Filter:
    """What a reader asks for, in addition to its topic, type, and tenant."""

    title: str
    interest: dict = field(default_factory=lambda: {"ownership_filter": "entire_tenant"})

    def matches(self, reader: Reader, subject_type: str, owner: str) -> bool:
        if self.interest["ownership_filter"] == "only_mine":
            return owner == reader.user
        patterns = self.interest.get("subject_types", ["*"])
        return any(subject_type.startswith(pattern.rstrip("*")) for pattern in patterns)


# Event Broker has no other filters today: it accepts the `filter` expression of an interest, but ignores it
ALL = Filter("")
FILTER_A = Filter("filter A (subject type)", {"ownership_filter": "entire_tenant", "subject_types": [ORDER]})
FILTER_B = Filter("filter B (only my events)", {"ownership_filter": "only_mine"})
FILTER_C = Filter("filter C (rare subject types)", {"ownership_filter": "entire_tenant", "subject_types": ["gts.cf.eb_perf.rare.*"]})
FILTERS = [ALL, FILTER_A, FILTER_B, FILTER_C]


def tenant_id(number: int) -> str:
    return f"eb9e0000-0000-4000-8000-{number:012x}"


def user_id(number: int) -> str:
    """The user of a tenant, who owns some of its events."""
    return f"eb9e0000-0000-4000-a000-{number:012x}"


def _topics() -> list:
    found = []
    for types, sizes in TOPICS.items():
        for size in SIZES:
            for _ in range(sizes[size]):
                name = f"topic_{len(found):03d}"
                ids = [f"{_EVENT}cf.eb_perf._.{name}_type_{n:03d}.v1~" for n in range(types)]
                found.append(Topic(f"{_TOPIC}.{name}.v1", size, ids))
    return found


def _first_tenants() -> dict:
    """The number of the first tenant of each size. Number 0 is the root tenant."""
    first, found = 1, {}
    for size in SIZES:
        found[size] = first
        first += TENANTS[size]
    return found


ALL_TOPICS = _topics()
FIRST_TENANTS = _first_tenants()
# Numbers of the topics that are homes of the tenants of each size
HOMES = {size: [n for n, topic in enumerate(ALL_TOPICS) if topic.size == size] for size in SIZES}


def partition_of(tenant: str, partitions: int) -> int:
    """The partition with the events of a tenant, in every topic. The same as `partition_for` of event-broker-sdk:
    murmur3_x86_32 without the highest bit. The suite stops if a reader has no events there."""
    data, mask = tenant.encode(), 0xFFFFFFFF
    state = 0
    for start in range(0, len(data), 4):
        block = data[start:start + 4]
        k = int.from_bytes(block, "little") * 0xCC9E2D51 & mask
        state ^= (k << 15 | k >> 17) * 0x1B873593 & mask
        if len(block) == 4:
            state = ((state << 13 | state >> 19) & mask) * 5 + 0xE6546B64 & mask
    state ^= len(data)
    state = (state ^ state >> 16) * 0x85EBCA6B & mask
    state = (state ^ state >> 13) * 0xC2B2AE35 & mask
    return ((state ^ state >> 16) & 0x7FFFFFFF) % partitions


def readers(partitions: int) -> list:
    """The readers of all probe tests. No two of them read the same partition of a topic."""
    found = []
    for size in SIZES:
        homes, free = HOMES[size], {}
        for n in range(TENANTS[size]):
            number = FIRST_TENANTS[size] + n
            free.setdefault((n % len(homes), partition_of(tenant_id(number), partitions)), (n, number))
        # In the order of the topics, so the readers of each filter are in topics with few and with many types
        places = sorted(free)
        count = min(READERS, len(places) // len(FILTERS)) * len(FILTERS)
        for index in range(count):
            home, partition = places[index * len(places) // count]
            n, number = free[home, partition]
            topic = ALL_TOPICS[homes[home]]
            found.append(Reader(
                size, FILTERS[index % len(FILTERS)], partition, tenant_id(number), user_id(number),
                f"perf-event-broker-reader-{number}", topic.id, topic.types[n // len(homes) % len(topic.types)],
            ))
    return found


def for_k6(all_readers: list) -> dict:
    """What `k6/events.js` needs to build events."""
    weights, total = [], 0
    for topic in ALL_TOPICS:
        total += TOPIC_WEIGHTS[topic.size]
        weights.append(total)
    return {
        "topics": [topic.types for topic in ALL_TOPICS],
        # The sums of the weights until each topic, from 0 to 1
        "topic_limits": [weight / total for weight in weights],
        "tenants": [
            {"first": FIRST_TENANTS[size], "count": TENANTS[size], "share": TENANT_SHARES[size], "homes": HOMES[size]}
            for size in SIZES
        ],
        "home_share": HOME_SHARE,
        "account": ACCOUNT, "order": ORDER, "refund": REFUND,
        "readers": [{"tenant": reader.tenant, "user": reader.user, "type": reader.type} for reader in all_readers],
        "seed": SEED,
    }


def entities() -> list:
    """Topics and types that Types Registry gets from the configuration."""
    draft = "http://json-schema.org/draft-07/schema#"

    # A new object for each type: YAML writes a shared one as an alias, and the server refuses thousands of them
    def data():
        return {
            "type": "object",
            "required": ["number"],
            "properties": {"number": {"type": "integer"}, "details": {"type": "string"}},
        }

    return [
        *({"$id": f"gts://{subject}", "$schema": draft, "type": "object"} for subject in (ACCOUNT, ORDER, REFUND)),
        *({"id": topic.id, "description": f"Performance test, {topic.size}, types: {len(topic.types)}"} for topic in ALL_TOPICS),
        *(
            {
                "$id": f"gts://{type_id}",
                "$schema": draft,
                "type": "object",
                "x-gts-traits": {
                    "topic": topic.id, "partition_key": "/subject_tenant", "allowed_subject_types": [ACCOUNT, ORDER, REFUND],
                },
                "allOf": [{"$ref": f"gts://{_EVENT}"}, {"type": "object", "properties": {"data": data()}}],
            }
            for topic in ALL_TOPICS for type_id in topic.types
        ),
    ]


def configure(gears: dict, partitions: int, all_readers: list) -> None:
    """Adds everything of this file to the configuration of the server."""

    def tenant(number, name, parent):
        return {"id": tenant_id(number), "name": name, "parent_id": parent, "status": "active", "self_managed": False}

    def token(token, subject, tenant, kind):
        identity = {"subject_id": subject, "subject_tenant_id": tenant, "token_scopes": ["*"], "subject_type": kind}
        return {"token": token, "identity": identity}

    gears["event-broker"]["config"]["topics"]["gts.cf.core.events.topic.v1~"]["partitions"] = partitions
    gears["types-registry"]["config"]["entities"] = entities()
    gears["static-tr-plugin"]["config"]["tenants"] = [
        tenant(0, "Platform", None),
        *(tenant(FIRST_TENANTS[size] + n, f"Tenant {size} {n}", ROOT) for size in SIZES for n in range(TENANTS[size])),
    ]
    gears["static-authn-plugin"]["config"]["tokens"] = [
        # A service of the platform, it may publish for every tenant
        token(PUBLISHER_TOKEN, PUBLISHER, ROOT, "service"),
        *(token(reader.token, reader.user, reader.tenant, "user") for reader in all_readers),
    ]
