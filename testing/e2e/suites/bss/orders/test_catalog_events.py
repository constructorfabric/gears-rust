"""The catalog events of Pricing and Products reach the Event Broker on a real host.

This suite is the one host that runs both gears beside a broker, so it holds what no gear test can:
the host's own boot order (the broker registers its client after every gear's ``init``), the types
the gears publish through the host's registry, and a fail-closed policy that grants each producer by
its identity. The seed (``seed_pricing``) published a SKU, a price and a plan revision over REST.
"""

from __future__ import annotations

import sqlite3
import time
from contextlib import closing

import pytest

from .conftest import OrdersEnv

DEADLINE_SECONDS = 30.0


def _outbox(env: OrdersEnv, gear: str) -> dict[str, int]:
    """What the outbox of ``gear`` has handed to the broker, still holds, and gave up on."""
    [database] = env.home.rglob(f"{gear}.db")
    prefix = f"{gear}_outbox"
    queries = {
        "delivered": f"SELECT COALESCE(SUM(processed_seq), 0) FROM {prefix}_processor",
        "sequenced": f"SELECT COALESCE(SUM(sequence), 0) FROM {prefix}_partitions",
        "unsequenced": f"SELECT COUNT(*) FROM {prefix}_incoming",
        "dead": f"SELECT COUNT(*) FROM {prefix}_dead_letters",
    }
    with closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as db:
        return {name: db.execute(sql).fetchone()[0] for name, sql in queries.items()}


@pytest.mark.parametrize(
    ("gear", "events"),
    [
        # SkuPublished and its unit's decision.
        ("bss_products", 2),
        # PricesPublished and PlanRevisionPublished, each with its unit's decision.
        ("bss_pricing", 4),
    ],
)
def test_the_seeds_events_reach_the_broker(env: OrdersEnv, gear: str, events: int):
    until = time.monotonic() + DEADLINE_SECONDS
    while True:
        outbox = _outbox(env, gear)
        settled = outbox["unsequenced"] == 0 and outbox["delivered"] == outbox["sequenced"]
        if (settled and outbox["delivered"] >= events) or time.monotonic() > until:
            break
        time.sleep(0.2)
    assert outbox["dead"] == 0, outbox
    assert settled and outbox["delivered"] >= events, outbox
