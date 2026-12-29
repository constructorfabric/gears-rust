"""Reads and changes the database of a worker, also while the worker runs."""

from __future__ import annotations

import sqlite3
import uuid
from contextlib import closing
from pathlib import Path

from .stack import DATABASE_BUSY_SECONDS


def execute(database: Path, statement: str, *values: bytes | int | str) -> int:
    """Runs and commits one statement; returns how many rows an INSERT or UPDATE changed."""
    with closing(_connect(database, "rw")) as connection, connection:
        return connection.execute(statement, values).rowcount


def rows(database: Path, query: str, *values: bytes | int | str) -> list[dict]:
    """The rows that `query` selects, each by column; UUIDs as text."""
    with closing(_connect(database, "ro")) as connection:
        connection.row_factory = sqlite3.Row
        return [
            {
                column: str(uuid.UUID(bytes=row[column]))
                if isinstance(row[column], bytes) and len(row[column]) == 16
                else row[column]
                for column in row.keys()
            }
            for row in connection.execute(query, values)
        ]


def stored_groups(database: Path) -> dict[str, str]:
    """The consumer group that the worker's database holds for each tenant."""
    with closing(_connect(database, "ro")) as connection:
        rows = connection.execute("SELECT tenant_id, group_id FROM worker_consumer_group")
        return {str(uuid.UUID(bytes=tenant)): str(uuid.UUID(bytes=group)) for tenant, group in rows}


def _connect(database: Path, mode: str) -> sqlite3.Connection:
    """Waits for a lock that the worker holds; never creates the file."""
    return sqlite3.connect(
        f"file:{database}?mode={mode}", uri=True, timeout=DATABASE_BUSY_SECONDS
    )
