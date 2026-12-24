"""The PostgreSQL server that the stacks of a run share, and the databases on it."""

from __future__ import annotations

import atexit
import json
import subprocess
import time
from dataclasses import dataclass, field

from lib.sidecars import DOCKER_TIMEOUT, LABEL_KEY, DockerUnavailable, PostgresSidecar, _run

# PostgreSQL cuts a longer name off without an error, and two names could then be the same.
NAME_BYTES = 63
# The servers a test starts keep their connections until the end of its stack. With a pool of 10
# for each api, worker and broker, and 18 more for each broker's event log, a run with four
# pytest-xdist workers can reach about 1100.
MAX_CONNECTIONS = 1200
LATE_CREATE_SECONDS = 3


class PostgresServer(PostgresSidecar):
    """A throwaway container, reachable from this machine only.

    The pytest process that calls `start` removes it. Another one reaches it through `attached`,
    and neither starts nor stops it.
    """

    LABEL = f"{LABEL_KEY}=expense-reports-postgres"
    NAME_PREFIX = "expense-reports-postgres"
    FIXED_HOST_PORT = True

    @classmethod
    def attached(cls, container_id: str, port: int) -> PostgresServer:
        """The server that another pytest process started."""
        server = cls()
        server.container_id = container_id
        server.port = port
        return server

    def start(self) -> None:
        """A start that fails removes the container it created; the comments below name what can
        still leave it for `reap_stale`.
        """
        try:
            super().start()
        except DockerUnavailable:
            # The search for containers below would hide the message that names Docker.
            raise
        except (KeyboardInterrupt, subprocess.TimeoutExpired):
            # A second Ctrl-C ends the wait below; the exit of the process then repeats it. A
            # third one, SIGTERM or SIGKILL leaves the container for `reap_stale` of a later run.
            atexit.register(self._reap_late_container)
            self._reap_late_container()
            atexit.unregister(self._reap_late_container)
            raise
        except RuntimeError:
            # `docker run` can fail after it created the container, for example on a taken port. A
            # Ctrl-C during this search leaves the container for `reap_stale` of a later run.
            self.reap_orphans(self.label)
            raise

    def _reap_late_container(self) -> None:
        """Removes the container of a `docker run` that ended before its id arrived here.

        The daemon can still create it. One created after this wait stays for `reap_stale` of a
        later run.
        """
        deadline = time.monotonic() + LATE_CREATE_SECONDS
        while time.monotonic() < deadline:
            self.reap_orphans(self.label)
            time.sleep(0.5)

    def stop(self) -> None:
        """Removes the container with `-v`: the image declares a volume for its data."""
        if self.container_id is None:
            return
        _run(["docker", "rm", "-f", "-v", self.container_id])
        self.container_id = None
        self.port = None

    @staticmethod
    def _rm(container_ids: list[str]) -> None:
        """For the containers that a killed run left; another run can remove one first."""
        for container_id in container_ids:
            subprocess.run(
                ["docker", "rm", "-f", "-v", container_id],
                capture_output=True, timeout=DOCKER_TIMEOUT, check=False,
            )

    def _cmd_args(self) -> list[str]:
        return ["-c", f"max_connections={MAX_CONNECTIONS}"]


@dataclass(frozen=True)
class Role:
    """A login of one component of a stack."""

    name: str
    password: str = field(repr=False)


@dataclass(frozen=True)
class Database:
    """A database that only its owner and the superuser can open."""

    server: PostgresServer
    name: str
    owner: Role

    def __post_init__(self):
        if len(self.name.encode()) > NAME_BYTES:
            raise ValueError(f"the database name {self.name} is longer than {NAME_BYTES} bytes")

    @property
    def url(self) -> str:
        return (
            f"postgres://{self.owner.name}:{self.owner.password}"
            f"@127.0.0.1:{self.server.dsn_port}/{self.name}"
        )

    def create(self) -> None:
        self.server.psql(
            f'CREATE DATABASE "{self.name}" OWNER "{self.owner.name}";\n'
            f'REVOKE CONNECT, TEMPORARY ON DATABASE "{self.name}" FROM PUBLIC;\n'
        )

    def rows(self, query: str) -> list[dict]:
        """The rows that `query` selects, each by column; a UUID or a timestamp is text."""
        return json.loads(
            self._psql(f"SELECT coalesce(json_agg(selected), '[]') FROM ({query}) AS selected;")
        )

    def execute(self, statement: str) -> int:
        """Runs and commits one INSERT, UPDATE or DELETE; returns how many rows it changed."""
        # psql prints `INSERT 0 3` or `UPDATE 3`.
        return int(self._psql(f"{statement};").split()[-1])

    def change_schema(self, statement: str) -> None:
        """Runs and commits DDL, such as an ALTER TABLE, or a function and its trigger."""
        self._psql(f"{statement};")

    def _psql(self, sql: str) -> str:
        """What the superuser's session prints for `sql`, with every timestamp in UTC."""
        return self.server.psql(
            f"\\set QUIET on\nSET TIME ZONE 'UTC';\n\\set QUIET off\n{sql}\n", db=self.name
        )
