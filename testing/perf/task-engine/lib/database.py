"""Measurements in the database of Task Engine."""

import psycopg

# `state_code` of `te_task_state` and `te_task_results`
STATES = {
    1: "scheduled", 2: "queued", 3: "blocked", 4: "paused", 5: "claimed", 6: "running", 7: "waiting", 10: "completed",
    11: "failed", 12: "cancelled", 13: "dead_lettered",
}


class Tasks:
    """`connection` is a connection to the database of the gear."""

    def __init__(self, connection: psycopg.Connection):
        self._db = connection
        # The states at the last look, for the tests that do not change them
        self.known = {}

    def version(self) -> str:
        return "PostgreSQL " + self._db.execute("SHOW server_version").fetchone()[0].split()[0]

    def count(self) -> int:
        """The exact number of tasks, with the ones that are not a part of the volume."""
        return self._db.execute("SELECT count(*) FROM te_tasks").fetchone()[0]

    def tenants(self) -> int:
        """The exact number of tenants that have a task. It reads the whole table."""
        return self._db.execute("SELECT count(DISTINCT owner_tenant_id) FROM te_tasks").fetchone()[0]

    def states(self) -> dict:
        """The exact number of tasks in each state. It reads the whole table, so it takes seconds with millions of tasks."""
        found = dict.fromkeys(STATES.values(), 0)
        # A task that has ended moves to the second table
        for table in ("te_task_state", "te_task_results"):
            for code, count in self._db.execute(f"SELECT state_code, count(*) FROM {table} GROUP BY 1"):
                found[STATES.get(code, str(code))] += count
        return found

    def sessions(self) -> int:
        return self._db.execute("SELECT count(*) FROM te_worker_sessions").fetchone()[0]

    def size(self) -> dict:
        """The size of the data, for the attributes of a result."""
        megabytes = self._db.execute("SELECT pg_database_size(current_database())").fetchone()[0] / 1024 / 1024
        states = self.states()
        self.known = {
            "db_tasks": sum(states.values()), "db_mb": round(megabytes), "db_worker_sessions": self.sessions(),
            **{f"db_{state}": count for state, count in states.items() if count},
        }
        return dict(self.known)

    def volume(self) -> dict:
        """The same for the job details. The states that no task has are not there."""
        size = self.size()
        states = {f"Tasks, {state.replace('_', ' ')}": size[f"db_{state}"] for state in STATES.values() if f"db_{state}" in size}
        return {
            "Database size": (round(size["db_mb"] / 1024, 3), "GB"), "Tenants": self.tenants(), "Tasks": size["db_tasks"],
            **states, "Worker sessions": size["db_worker_sessions"],
        }
