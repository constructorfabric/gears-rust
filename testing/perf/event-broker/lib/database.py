"""Measurements in the event log."""

import logging
import time
from collections import deque

import psycopg
from psycopg import sql

from . import world


class Log:
    """`log` is a connection to the database of the event log, `broker` to the one of the gear."""

    def __init__(self, log: psycopg.Connection, broker: psycopg.Connection, readers: list):
        self.log, self.broker = log, broker
        # The schema of the storage plugin
        log.execute("SET search_path TO evbk")
        # Every partition of a topic is a table. Reading the new events of all of them would take too long, so the
        # latency comes from the partitions of the readers. They have all sizes, and about a third of the events.
        self._readers = {(reader.topic, reader.partition): reader for reader in readers}
        self._tables = {
            (topic, partition): table for topic, partition, table in log.execute(
                "SELECT l.topic_id, p.partition, p.table_name FROM evbk__partition p JOIN evbk__log l USING (topic_uuid)"
            ) if (topic, partition) in self._readers
        }
        self._seen = {place: 0 for place in self._tables}
        self._pages = {reader.tenant: deque(maxlen=world.PAGE) for reader in readers}

    def version(self) -> str:
        return "PostgreSQL " + self.log.execute("SHOW server_version").fetchone()[0].split()[0]

    def topics(self) -> int:
        """The number of topics that are ready."""
        return self.log.execute("SELECT count(DISTINCT topic_uuid) FROM evbk__partition").fetchone()[0]

    def events(self) -> int:
        """The exact number of stored events. The log has no gaps, and the test is shorter than the retention."""
        return int(self.log.execute("SELECT coalesce(sum(hwm), 0) FROM evbk__partition").fetchone()[0])

    def size(self) -> dict:
        """The exact size of the data, with the queue of the gear."""
        query = "SELECT pg_database_size(current_database())"
        size = sum(connection.execute(query).fetchone()[0] for connection in (self.log, self.broker))
        return {"db_events": self.events(), "db_mb": round(size / 1024 / 1024)}

    def volume(self) -> dict:
        """The same for the job details, with the first events of the readers."""
        size = self.size()
        return {
            "Database size": (round(size["db_mb"] / 1024, 3), "GB"), "Events": size["db_events"],
            "Tenants": sum(world.TENANTS.values()), "Topics": self.topics(), "Partitions": self.partitions(),
        }

    def partitions(self) -> int:
        return self.log.execute("SELECT count(*) FROM evbk__partition").fetchone()[0]

    def wait_for(self, events: int, timeout: float) -> float:
        """Waits until the log has this number of events. Returns the time of the last commit."""
        deadline = time.monotonic() + timeout
        while self.events() < events:
            if time.monotonic() > deadline:
                logging.error("not finished in %s s: %d of %d events are stored", timeout, self.events(), events)
                break
            time.sleep(0.1)
        # Every commit of new events also changes the row of their partition
        return float(self.log.execute(
            "SELECT extract(epoch FROM max(pg_xact_commit_timestamp(xmin))) FROM evbk__partition"
        ).fetchone()[0])

    def latencies(self) -> list:
        """Reads the new events in the partitions of the readers, and remembers the latest ones of each reader.

        Returns the times from the creation of an event until its commit in the log, in ms, the shortest first. Both
        times are from the same clock, because all containers share it."""
        places = list(self._tables)
        rows = self.log.execute(sql.SQL(" UNION ALL ").join(
            sql.SQL(
                "SELECT {number}::int, sequence, event->>'subject_tenant', event->>'type_id', event->>'subject_type', "
                "event->>'subject_owner', extract(epoch FROM committed - (event->>'occurred_at')::timestamptz) * 1000 "
                "FROM (SELECT sequence, convert_from(body, 'UTF8')::json AS event, "
                "pg_xact_commit_timestamp(xmin) AS committed FROM {table} WHERE sequence > {seen} OFFSET 0) t"
            ).format(number=sql.Literal(number), table=sql.Identifier(self._tables[place]), seen=sql.Literal(self._seen[place]))
            for number, place in enumerate(places)
        )).fetchall()
        for number, sequence, tenant, type_id, subject_type, owner, _ in sorted(rows, key=lambda row: row[:2]):
            reader = self._readers[places[number]]
            self._seen[places[number]] = sequence
            if (tenant, type_id) == (reader.tenant, reader.type) and reader.filter.matches(reader, subject_type, owner):
                self._pages[tenant].append(sequence)
        return sorted(float(row[-1]) for row in rows)

    def latest_page(self, reader: world.Reader) -> dict:
        """Where the latest page of a reader begins and ends in the log."""
        page = self._pages[reader.tenant]
        if len(page) < world.PAGE:
            raise RuntimeError(f"{reader.tenant} has only {len(page)} events for a page, {reader.filter.title or 'no filter'}")
        # The position of a consumer is the last event that it has already read
        return {"partition": reader.partition, "start": page[0] - 1, "end": page[-1]}
