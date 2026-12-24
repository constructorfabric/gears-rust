"""Reads the database of a worker, also while the worker runs."""

from __future__ import annotations

import uuid

from .postgres import Database


def stored_groups(database: Database, *tenants: str) -> dict[str, str]:
    """The consumer group that the database holds for each of `tenants` that has one."""
    listed = ", ".join(f"'{uuid.UUID(tenant)}'" for tenant in tenants)
    stored = database.rows(
        f"SELECT tenant_id, group_id FROM worker_consumer_group WHERE tenant_id IN ({listed})"
    )
    return {row["tenant_id"]: row["group_id"] for row in stored}
