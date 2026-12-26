"""Measurements in the audit storage."""

import logging
import time
from datetime import datetime

import psycopg

from . import world


class Database:
    """`storage` is a connection to the audit storage."""

    def __init__(self, storage: psycopg.Connection):
        self.storage = storage

    def version(self) -> str:
        return "PostgreSQL " + self.storage.execute("SHOW server_version").fetchone()[0].split()[0]

    def now(self) -> datetime:
        """The time in the containers. The clock of this computer can differ."""
        return self.storage.execute("SELECT clock_timestamp()").fetchone()[0]

    def size(self) -> dict:
        """The exact size of the storage."""
        count, size = self.storage.execute(
            "SELECT count(*), pg_database_size(current_database()) FROM audit_storage__events"
        ).fetchone()
        return {"db_events": count, "db_mb": round(size / 1024 / 1024)}

    def volume(self) -> dict:
        """The same for the job details, without the audit events of the searches: they are removed in every round."""
        def count(what: str, table: str) -> int:
            return self.storage.execute(f"SELECT count({what}) FROM audit_storage__{table} WHERE tenant_id <> %s", (world.ROOT,)).fetchone()[0]

        return {
            "Database size": (round(self.size()["db_mb"] / 1024, 3), "GB"), "Events": count("*", "events"),
            "Enrichments": count("*", "enrichments"), "Tenants": count("DISTINCT tenant_id", "events"),
        }

    @staticmethod
    def _wait(check, timeout: float, what: str) -> bool:
        deadline = time.monotonic() + timeout
        while not check():
            if time.monotonic() > deadline:
                logging.error("not finished in %s s: %s", timeout, what)
                return False
            time.sleep(0.2)
        return True

    def delivery(self, source: str, since: datetime, sent: int, enriched: bool, timeout: float) -> dict:
        """Waits until all events of a step are stored, and returns when they were visible.

        The latency starts when k6 creates the event (`occurred_at`), and ends with the commit in
        the storage. For an enriched event, this is the later commit of its two rows. Both times are
        from the same clock, because all containers share it.
        """
        join = commit = ""
        if enriched:
            join = """JOIN audit_storage__enrichments n
                        ON n.tenant_id = e.tenant_id AND n.occurred_at = e.occurred_at AND n.event_id = e.id"""
            commit = ", pg_xact_commit_timestamp(n.xmin)"
        rows = f"FROM audit_storage__events e {join} WHERE e.occurred_at >= %s AND e.source = %s"
        key = (since, source)

        def stored() -> int:
            return self.storage.execute(f"SELECT count(*) {rows}", key).fetchone()[0]

        self._wait(lambda: stored() >= sent, timeout, f"delivery of {sent} events of {source}")
        count, seconds, finished, *latencies = self.storage.execute(
            f"""WITH delivered AS (
                    SELECT occurred_at, committed, extract(epoch FROM committed - occurred_at) * 1000 AS ms
                    FROM (SELECT e.occurred_at,
                                 greatest(pg_xact_commit_timestamp(e.xmin){commit}) AS committed {rows}) t
                )
                SELECT count(*), extract(epoch FROM max(committed) - min(occurred_at)),
                       extract(epoch FROM max(committed)),
                       percentile_cont(ARRAY[0.5, 0.95, 0.99]) WITHIN GROUP (ORDER BY ms)
                FROM delivered""",
            key,
        ).fetchone()
        p50, p95, p99 = (round(ms, 1) for ms in latencies[0] or (0, 0, 0))
        return {
            "delivered": count, "rate": count / float(seconds) if seconds else 0,
            "finished": float(finished or 0), "p50": p50, "p95": p95, "p99": p99,
        }

    def wait_for_access_events(self, since: datetime, searches: int, timeout: float) -> None:
        """Every search writes an audit event. They must not slow down the next test."""
        query = """SELECT count(*) FROM audit_storage__events
                   WHERE tenant_id = %s AND occurred_at >= %s"""
        self._wait(
            lambda: self.storage.execute(query, (world.ROOT, since)).fetchone()[0] >= searches,
            timeout, f"storing the audit events of {searches} searches",
        )

    def remove_access_events(self) -> None:
        """Removes the audit events of all searches. There are thousands in a round, and only the fill tests
        (ingest) may change the volume. The created events belong to other tenants."""
        for table in ("tags", "enrichments", "events"):
            removed = self.storage.execute(f"DELETE FROM audit_storage__{table} WHERE tenant_id = %s", (world.ROOT,))
            if removed.rowcount:
                self.storage.execute(f"VACUUM (ANALYZE) audit_storage__{table}")
                logging.debug("removed %d rows of searches from %s", removed.rowcount, table)
