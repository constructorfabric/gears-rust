"""Tenants, users, queues, and task types of the tested server, and how the tasks are spread over them.

The volume of the suite is the number of tenants that have tasks. Tenant 1 is the first one, and every round adds the next
ones: a tenant exists for Task Engine from its first task.

`k6/tasks.js` picks the tenant, the user, the type, and the fate of every task with these numbers.
"""

import json
from pathlib import Path

SIZES = ("small", "medium", "large")

# Tasks for every new tenant of a round. One is its first task. The others are for the busy tenants
TASKS_PER_TENANT = 2
# The busy tenants, and their parts of these other tasks. They are tenants of the first round, and all rounds give them more
# tasks. All other tenants are small
BUSY = {"large": 100, "medium": 900}
BUSY_SHARES = {"large": 2 / 3, "medium": 1 / 3}
# The server computes the tenants and the users (see `configure`), so it can know more tenants than any run creates
MAX_TENANTS = 10_000_000
# The first tenants belong to a partner. An administrator of the partner reaches the same number of tenants at any volume.
# The access filter names each of them, and PostgreSQL takes at most 65,535 values in one statement: a user of the root
# tenant, who reaches all tenants, can't search at all
PARTNER_TENANTS = 10_000
# Users of one tenant. The first user creates the most tasks: user = users * x^2, with x from 0 to 1
USERS = {"small": 1, "medium": 4, "large": 20}

# What happens to a task, and the part of the tasks with this fate
FATES = {
    "done": 0.95,       # claimed, started, completed
    "running": 0.01,    # claimed and started, then the worker goes away
    "waiting": 0.01,    # started, then it waits for a timer that is far away
    "failed": 0.01,     # started, then the worker reports an error that must not be retried
    "cancelled": 0.01,  # its creator cancels it while it is queued
    "scheduled": 0.01,  # it must start in a year, so nobody claims it
}
# A worker claims only these
CLAIMED_FATES = ("done", "running", "waiting", "failed")

# Tenants that the read tests ask for, of each size. The same in every round
PROBES = 8
# Tasks of each of them before the first round, so that a small tenant has a full page from the beginning
SEED = 60
# Their fates, one after another: 3 of 60 tasks for each rare fate
SEED_FATES = ["running", "waiting", "failed", "cancelled"] + ["done"] * 16
PAGE = 50
# The time of a task that never starts, and of a wait that never ends
FAR = "2099-01-01T00:00:00Z"

ROOT = "7a5e0000-0000-4000-8000-000000000000"
ADMIN = "7a5e0000-0000-4000-9000-000000000001"
# The first part of every token, see `token`
TOKEN_PREFIX = "perf"
_TENANT_IDS = "7a5e0000-0000-4000-8000-"
_USER_IDS = "7a5e0000-0000-4000-a000-"

_QUEUE = "gts.cf.core.tasks.queue.v1~cf.te_perf._."
_TASK = "gts.cf.core.tasks.task.v1~"
# All tasks of the volume
MAIN_QUEUE = _QUEUE + "main.v1"
# Always at its limit: `LIMIT` tasks run, and as many wait for a free place
LIMITED_QUEUE = _QUEUE + "limited.v1"
LIMIT = 4
# Tasks of the test that measures how late a scheduled task starts
TIMER_QUEUE = _QUEUE + "timers.v1"
# Tasks of the test with many connected tenants
CONNECTED_QUEUE = _QUEUE + "connected.v1"

# Task types of the volume, and the part of the tasks of each
TYPES = {"export": 0.6, "import": 0.3, "cleanup": 0.1}
LIMITED_TYPE = "limited"
TIMER_TYPE = "timer"
CONNECTED_TYPE = "connected"
# A month. The engine must not end the tasks that the test leaves running
LONG = 30 * 24 * 3600
# Longer than all stages of the test with many connected tenants
HOUR = 3600


def type_id(name: str) -> str:
    return f"{_TASK}cf.te_perf._.{name}.v1~"


def tenant_id(number: int) -> str:
    """Tenant 0 is the root. The server computes the same ids: the id of the root plus the number of the tenant."""
    return f"{_TENANT_IDS}{number:012x}"


def user_id(tenant: int, user: int) -> str:
    return f"{_USER_IDS}{tenant:08x}{user:04x}"


def token(tenant: int, user: int = 0) -> str:
    """The token names the tenant and the user: the server keeps no list of tokens. User 0 is also the worker."""
    return f"{TOKEN_PREFIX}.{tenant_id(tenant)}.{user_id(tenant, user)}"


# An administrator of the partner. The partner is the tenant after the last one, see `synthetic-tr-plugin`
ADMIN_TOKEN = f"{TOKEN_PREFIX}.{tenant_id(MAX_TENANTS + 1)}.{ADMIN}"

# The number of the first tenant of each size. Number 0 is the root tenant
FIRST_TENANTS = {"large": 1, "medium": 1 + BUSY["large"], "small": 1 + BUSY["large"] + BUSY["medium"]}
# Numbers of the tenants of the read tests
PROBE_TENANTS = {size: [FIRST_TENANTS[size] + n for n in range(PROBES)] for size in SIZES}
ALL_PROBES = [tenant for size in SIZES for tenant in PROBE_TENANTS[size]]
SEED_TASKS = len(ALL_PROBES) * SEED
# The first round must create all tenants that a test needs
MIN_BATCH = max(ALL_PROBES)


def tasks_of_tenant(size: str, volume: int) -> int:
    """About how many tasks a tenant of the read tests has at a volume."""
    busy = volume * (TASKS_PER_TENANT - 1) * BUSY_SHARES[size] / BUSY[size] if size in BUSY else 0
    return SEED + 1 + round(busy)


def for_clients(source: str, input_size: int) -> dict:
    """The options of `te-clients`, without the ones of a single container. `source` starts the idempotency keys."""
    return {
        "base": "/cf/task-engine/v1", "health": "/cf/healthz", "token-prefix": TOKEN_PREFIX, "tenant-ids": _TENANT_IDS,
        "user-ids": _USER_IDS, "queue": CONNECTED_QUEUE, "task-type": type_id(CONNECTED_TYPE), "source": source,
        "input-size": input_size,
    }


def for_k6() -> dict:
    """What `k6/tasks.js` needs to build tasks."""

    def limits(shares: dict) -> list:
        total, found = 0, []
        for name, share in shares.items():
            total += share
            found.append([name, total])
        return found

    return {
        "tasks_per_tenant": TASKS_PER_TENANT,
        "busy": [
            {"first": FIRST_TENANTS[size], "count": BUSY[size], "share": BUSY_SHARES[size], "users": USERS[size]}
            for size in BUSY
        ],
        # The sums of the parts until each one, from 0 to 1
        "fates": limits(FATES),
        "types": [[type_id(name), limit] for name, limit in limits(TYPES)],
        "claimed_fates": list(CLAIMED_FATES),
        # `k6/tasks.js` builds the same tokens as `token`
        "tokens": {"prefix": TOKEN_PREFIX, "tenant_ids": _TENANT_IDS, "user_ids": _USER_IDS},
        "probes": ALL_PROBES, "seed_fates": SEED_FATES,
        "queues": {"main": MAIN_QUEUE, "limited": LIMITED_QUEUE, "timers": TIMER_QUEUE},
        "limited_type": type_id(LIMITED_TYPE), "timer_type": type_id(TIMER_TYPE), "far": FAR,
    }


def entities() -> list:
    """Queues and task types that Types Registry gets from the configuration."""
    draft = "http://json-schema.org/draft-07/schema#"

    def queue(queue_id, about, limit=0, lease=30, assignment=300):
        return {
            "id": queue_id, "description": f"Performance test: {about}",
            "global_concurrency_limit": limit, "per_tenant_concurrency_limit": 0, "default_priority": 100,
            "timeouts": {
                "queue_timeout_secs": None, "assignment_timeout_secs": assignment,
                "execution_timeout_secs": max(lease, HOUR), "heartbeat_timeout_secs": lease,
                "lifetime_timeout_secs": None,
            },
            # A failed task of the test must stay failed
            "retry_policy": {
                "max_retries": 0, "max_liveness_requeues": 0, "strategy": "fixed", "base_interval_secs": 5,
                "max_interval_secs": 5, "jitter_factor": 0, "non_retryable_codes": [],
            },
            "progress_events": "none", "tenant_fairness": "round_robin",
            "dead_letter_queue": "gts.cf.core.tasks.queue.v1~cf.core.tasks.dead_letter.v1",
        }

    # A new object for each type: YAML writes a shared one as an alias
    def task_type(name, queue_id):
        return {
            "$id": f"gts://{type_id(name)}", "$schema": draft, "type": "object",
            "description": f"Performance test: {name}",
            "allOf": [
                {"$ref": f"gts://{_TASK}"},
                {"type": "object", "properties": {"input": {
                    "type": "object", "additionalProperties": False, "required": ["number"],
                    "properties": {
                        "number": {"type": "integer"}, "fate": {"type": "string"}, "due": {"type": "integer"},
                        "details": {"type": "string"},
                    },
                }}},
            ],
            "x-gts-traits": {"default_queue": queue_id},
        }

    # Types Registry reads the configuration before the engine publishes its own types, so the types that the test
    # derives from are here too. They are the documents that the engine publishes, so nothing changes for it
    schemas = Path(__file__).resolve().parents[4] / "gears/task-engine/docs/schemas/types"
    return [
        *(json.loads((schemas / f"gts.cf.core.tasks.{name}.v1~.schema.json").read_text()) for name in ("task", "queue")),
        queue(MAIN_QUEUE, "all tasks of the volume", lease=LONG),
        queue(LIMITED_QUEUE, "always at its limit", limit=LIMIT, lease=LONG),
        queue(TIMER_QUEUE, "scheduled tasks of the lateness test"),
        queue(CONNECTED_QUEUE, "one task of each connected tenant", lease=HOUR, assignment=HOUR),
        *(task_type(name, MAIN_QUEUE) for name in TYPES),
        task_type(LIMITED_TYPE, LIMITED_QUEUE),
        task_type(TIMER_TYPE, TIMER_QUEUE),
        task_type(CONNECTED_TYPE, CONNECTED_QUEUE),
    ]


def configure(gears: dict) -> None:
    """Adds everything of this file to the configuration of the server."""
    gears["types-registry"]["config"]["entities"] = entities()
    # The tenants and the users are not listed: two plugins for load tests compute them. A list of 10,000 tenants with
    # their users is more than the configuration file of the server can hold
    for listed in ("static-tr-plugin", "static-authn-plugin"):
        gears.pop(listed, None)
    gears["synthetic-tr-plugin"] = {"config": {
        "root_id": ROOT, "tenants": MAX_TENANTS, "partner_tenants": PARTNER_TENANTS,
    }}
    gears["synthetic-authn-plugin"] = {"config": {"token_prefix": TOKEN_PREFIX, "subject_type": "user"}}
