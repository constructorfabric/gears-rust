"""Starts and stops the processes of the expense-reports example."""

from __future__ import annotations

import asyncio
import json
import os
import random
import secrets
import signal
import socket
import subprocess
import time
import uuid
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path

import httpx

from ...event_broker.topology import _Child, replace_once
from .identity_provider import IdentityProvider, WorkerClient
from .postgres import Database, PostgresServer, Role

BINARIES = ("flight-control", "cf-gears-event-broker-server", "expense-pdp-oop", "reports-oop")
CONFIGS = Path(__file__).parents[5] / "examples/event-broker-expense-reports/deploy/compose/config"

# The tests on `pod_platform` take 26, and no worker there serves the whole pool.
TENANT_POOL_SIZE = 32

# The header that carries the platform secret.
INTERNAL_TOKEN = "x-toolkit-internal-token"
PLATFORM_SECRET = "pT7kQ2vX9mLr4wZs8nB3cYh6"
# No process accepts it; a test sends it to be refused.
WRONG_PLATFORM_SECRET = "wR0ngS3cr3tX7qL2mN9vB4kZ"
# The same for every stack; a stack generates the secrets of its worker clients.
SECRETS = {
    "platform secret": PLATFORM_SECRET,
    "wrong platform secret": WRONG_PLATFORM_SECRET,
}
# 64 bytes, the most the `handled_by` column of a report holds.
WORKER_REPLICA_ID = "reports-worker-0123456789abcdef0123456789abcdef0123456789abcdefg"

START_BOUND_SECONDS = 30
POLL_INTERVAL_SECONDS = 0.1
POLL_REQUEST_SECONDS = 2
LOG_BOUND_SECONDS = 10
LOG_TAIL_LINES = 40


def _worker_ports(ports: range) -> range:
    """The part of `ports` for this pytest-xdist worker; all of them without xdist.

    A picked port stays free until the child binds it, so another worker must not pick it too.
    """
    worker = os.environ.get("PYTEST_XDIST_WORKER")
    if worker is None:
        return ports
    number = int(worker.removeprefix("gw"))
    return ports[number :: int(os.environ["PYTEST_XDIST_WORKER_COUNT"])]


# Below every platform's ephemeral range, so no outgoing connection takes a picked port.
LISTEN_PORTS = _worker_ports(range(20_000, 32_768))

# For a client that sends a POST the server refuses. The server can answer before it has read the
# body; it then closes the connection without announcing it, and a next request on it can fail.
NO_KEEP_ALIVE = httpx.Limits(max_keepalive_connections=0)

COMMITTED_FLIGHT_CONTROL = '"http://flight-control:8087"'
COMMITTED_POLICY = '"http://policy:8082"'
COMMITTED_BROKER = '"http://event-broker:8081"'
COMMITTED_ISSUER = '"https://localhost:8443/realms/expense-reports"'
COMMITTED_IDENTITY_PROVIDER = '"https://keycloak:8443/realms/expense-reports"'
COMMITTED_CA_PATHS = '["/app/certs/ca.pem"]'
COMMITTED_WORKER_TENANTS = """\
        - { tenant_id: a0000000-0000-4000-8000-000000000001, client_id: reports-worker-a, \
client_secret: "${WORKER_A_CLIENT_SECRET}" }
        - { tenant_id: b0000000-0000-4000-8000-000000000002, client_id: reports-worker-b, \
client_secret: "${WORKER_B_CLIENT_SECRET}" }
"""

JSON_LOGS = {"APP__LOGGING__DEFAULT__CONSOLE_FORMAT": "json"}


class Stack:
    """An identity provider, the processes started on it, and a pool of tenants for the tests."""

    def __init__(
        self,
        binaries: Path,
        folder: Path,
        postgres: PostgresServer,
        tenant_pool_size: int = TENANT_POOL_SIZE,
    ):
        """`postgres` is used from the start of flight-control on."""
        self._binaries = binaries
        self._folder = folder
        self._workers = [
            WorkerClient(
                tenant=str(uuid.uuid4()),
                client_id=f"reports-worker-{number}",
                subject=f"22000000-0000-4000-8000-{number:012}",
                secret=secrets.token_hex(16),
            )
            for number in range(1, tenant_pool_size + 1)
        ]
        # For a worker with the committed tenants. It exits before it signs in, so the identity
        # provider does not know these two clients.
        self.committed_worker_secrets = {
            "WORKER_A_CLIENT_SECRET": secrets.token_hex(16),
            "WORKER_B_CLIENT_SECRET": secrets.token_hex(16),
        }
        # The stacks of a run share one server, where a role or database name is taken once.
        self._prefix = f"s{secrets.token_hex(4)}"
        self._reports_role = self._new_role("reports")
        self._registry_role = self._new_role("types_registry")
        self._broker_role = self._new_role("event_broker")
        # Every secret a process of this stack can get, by the name that a leak is reported with.
        self.secrets = {
            **SECRETS,
            **{f"{worker.client_id} secret": worker.secret for worker in self._workers},
            "reports-worker-a secret": self.committed_worker_secrets["WORKER_A_CLIENT_SECRET"],
            "reports-worker-b secret": self.committed_worker_secrets["WORKER_B_CLIENT_SECRET"],
            "reports database password": self._reports_role.password,
            "types registry database password": self._registry_role.password,
            "event broker database password": self._broker_role.password,
        }
        self.tenants = [worker.tenant for worker in self._workers]
        self._unused_tenants = list(self.tenants)
        self._children: dict[str, _Child] = {}
        self._servers: list[str] = []
        self._used_ports: set[int] = set()
        self._flight_control_name = ""
        self._flight_control: dict = {}
        self.postgres = postgres
        # Each by the name it was created under, without the prefix.
        self._databases: dict[str, Database] = {}
        # The api serves the page's files from here; a test writes them.
        self.page_folder = folder / "page"
        self.page_folder.mkdir()
        self.identity_provider = IdentityProvider(folder, self._workers)
        self.api_url = ""
        self.flight_control_url = ""
        self.directory_url = ""
        self.broker_url = ""
        self.policy_url = ""
        self.worker_url = ""

    def start(self) -> None:
        self.start_platform()
        self.worker_url = self.start_worker(
            "reports-worker", self.tenants, {"REPLICA_ID": WORKER_REPLICA_ID}
        )
        self.start_api()
        self.wait_until_ready("reports-worker", self.worker_url)

    def start_platform(self, clock_skew_leeway: str = "60s") -> None:
        """Everything an api and a worker need, with the `reports` database that they share.

        The broker accepts a token for `clock_skew_leeway` after it expired.
        """
        self.start_flight_control()
        self.publish_event_bases("event-broker-publish-gts")
        self.start_policy()
        self.publish_contract("reports-publish-gts")

        self.broker_url = self.launch_broker("event-broker", clock_skew_leeway)
        self.wait_until_ready("event-broker", self.broker_url)

        # Before any api or worker starts, as the committed deployment does.
        database = self.new_reports_database("reports")
        self._run_job("reports-migrate", *self._migrate_job(), _migrate_env(database))

    def launch_broker(
        self,
        name: str,
        clock_skew_leeway: str = "60s",
        url: str | None = None,
        data_of: str | None = None,
    ) -> str:
        """The URL of a broker with databases of its own; the caller waits until it is ready.

        To replace a killed broker, it gets that one's `url`, and its databases by its name as
        `data_of`.
        """
        config = replace_once(
            self._broker_run_config(
                data_of or name, self._broker_config(self.flight_control_url), self.policy_url
            ),
            "clock_skew_leeway: 60s",
            f"clock_skew_leeway: {clock_skew_leeway}",
        )
        return self._start_server(
            name,
            "cf-gears-event-broker-server",
            config,
            ["run"],
            {"TOOLKIT_DIRECTORY_ENDPOINT": self.directory_url, **self._broker_env()},
            url,
        )

    def kill(self, name: str) -> None:
        """Ends a server of this stack, without a chance to clean up."""
        self._children[name].stop(force=True)
        # A server that never became ready is not listed.
        if name in self._servers:
            self._servers.remove(name)

    def terminate(self, name: str) -> int:
        """The exit status of a server after a SIGTERM.

        Fails when the server still runs and then exits with another status than 0, or takes more
        than 5 s.
        """
        child = self._children[name]
        try:
            child.stop()
        except RuntimeError as error:
            raise self._failure(name, f"was not stopped cleanly: {error}") from None
        if name in self._servers:
            self._servers.remove(name)
        return child.proc.returncode

    def start_flight_control(self) -> None:
        """Also starts the identity provider, whose keys flight-control reads.

        The first start of a stack, so it creates the database roles of every component.
        """
        self.identity_provider.start()
        self._create_roles()
        registry = self._new_database("types_registry", self._registry_role)
        gateway, directory = self._free_port(), self._free_port()
        self.flight_control_url = f"http://127.0.0.1:{gateway}"
        self.directory_url = f"http://127.0.0.1:{directory}"
        self._flight_control = self._flight_control_config(
            self._home("flight-control"), gateway, directory, registry
        )
        self._run_flight_control("flight-control")

    @contextmanager
    def flight_control_down(self, name: str) -> Iterator[None]:
        """Kills flight-control, and starts it again at the end with the same ports and database.

        `name` is the restarted process, whose log is its own. An error of the block stays the one
        raised, with a failed restart as its note.
        """
        self.kill(self._flight_control_name)
        try:
            yield
        except BaseException as error:
            try:
                self._run_flight_control(name)
            except Exception as problem:
                error.add_note(f"{type(problem).__name__}: {problem}")
            raise
        self._run_flight_control(name)

    def start_policy(self) -> None:
        self.policy_url = self._start_server(
            "policy",
            "expense-pdp-oop",
            self._policy_config(),
            [],
            {"TOOLKIT_DIRECTORY_ENDPOINT": self.directory_url},
        )
        self.wait_until_ready("policy", self.policy_url)

    def start_api(self, name: str = "reports-api", database: Database | None = None) -> None:
        """As `launch_api`, and waits until the api is ready.

        Without a broker, it keeps the committed URL, which it calls only for a request.
        """
        self.api_url = self.launch_api(name, database=database)
        self.wait_until_ready(name, self.api_url)

    def launch_api(
        self,
        name: str,
        broker_url: str | None = None,
        env: dict[str, str] | None = None,
        database: Database | None = None,
    ) -> str:
        """The URL of an api on this platform's broker or another; the caller waits for it.

        It uses the shared `reports` database, or `database`. `env` is set over the api's own
        environment, for a setting that a test needs.
        """
        return self._start_server(
            name,
            "reports-oop",
            self._service_config(
                "service.yaml",
                self.flight_control_url,
                self.policy_url,
                broker_url or self.broker_url,
            ),
            ["run"],
            {
                "TOOLKIT_DIRECTORY_ENDPOINT": self.directory_url,
                "REPORTS_DATABASE_URL": (database or self.database("reports")).url,
                "APP__GEARS__REPORTS__CONFIG__PAGE_DIR": str(self.page_folder),
                **(env or {}),
            },
        )

    def start_worker(
        self,
        name: str,
        tenants: list[str],
        env: dict[str, str],
        broker_url: str | None = None,
        database: Database | None = None,
    ) -> str:
        """The URL of a worker for `tenants` of the pool; the caller waits until it is ready.

        It uses this platform's broker, or the one at `broker_url`, and the shared `reports`
        database, or `database`.
        """
        return self._start_server(
            name,
            "reports-oop",
            self._worker_config(tenants, broker_url or self.broker_url),
            ["run"],
            {
                "TOOLKIT_DIRECTORY_ENDPOINT": self.directory_url,
                "REPORTS_DATABASE_URL": (database or self.database("reports")).url,
                **self.worker_secrets(tenants),
                **env,
            },
        )

    @contextmanager
    def stopped_at_the_end(self) -> Iterator[None]:
        """Stops what was started and searches the logs for the secrets, both in every case.

        An error of the block, such as a failed start, stays the one raised, with what the end
        found as notes.
        """
        try:
            yield
        except BaseException as error:
            for problem in self._stop_and_search():
                error.add_note(problem)
            raise
        problems = self._stop_and_search()
        if problems:
            raise RuntimeError("\n".join(problems))

    def stop(self) -> None:
        """Kills what was started, last first; one that cannot be stopped does not keep the rest.

        Ctrl-C is ignored meanwhile, since the processes do not get it and would stay running.
        """
        previous = signal.signal(signal.SIGINT, signal.SIG_IGN)
        failures = []
        try:
            for name, child in reversed(self._children.items()):
                try:
                    child.stop(force=True)
                except Exception as error:
                    failures.append(f"{name}: {error}")
            self.identity_provider.stop()
        finally:
            signal.signal(signal.SIGINT, previous)
        if failures:
            raise RuntimeError("not stopped cleanly: " + "; ".join(failures))

    def publish_event_bases(self, name: str) -> None:
        """Runs the broker's `publish-gts` job; its log is kept under `name`."""
        self._run_job(name, *self._event_bases_job(), JSON_LOGS)

    def publish_contract(self, name: str) -> None:
        """Runs the service's `publish-gts` job; its log is kept under `name`."""
        self._run_job(name, *self._contract_job(), {})

    def run_event_bases_job(self, name: str, env: dict[str, str]) -> tuple[int, str]:
        """The exit status and the log of the broker's `publish-gts` job, whatever the status."""
        return self._job_result(name, *self._event_bases_job(), {**JSON_LOGS, **env})

    def run_contract_job(self, name: str, env: dict[str, str]) -> tuple[int, str]:
        """The exit status and the log of the service's `publish-gts` job, whatever the status."""
        return self._job_result(name, *self._contract_job(), {**JSON_LOGS, **env})

    def run_migrate_job(self, name: str, database: Database) -> tuple[int, str]:
        """As `run_contract_job`, for the service's `migrate` on `database`."""
        return self._job_result(name, *self._migrate_job(), _migrate_env(database))

    def service_config(self, file: str) -> str:
        """The committed `file`, pointed at what runs here; its worker tenants stay as committed."""
        return self._service_config(
            file, self.flight_control_url, self.policy_url, self.broker_url
        )

    def run_policy_to_exit(self, name: str, env: dict[str, str]) -> tuple[int, str]:
        """The exit status and the log of a second policy, which must exit before it is ready."""
        return self._run_to_exit(name, "expense-pdp-oop", self._policy_config(), [], env)

    def run_broker_to_exit(self, name: str, env: dict[str, str]) -> tuple[int, str]:
        """As `run_policy_to_exit`, for a broker with databases of its own."""
        config = self._broker_run_config(
            name, self._broker_config(self.flight_control_url), self.policy_url
        )
        return self._run_to_exit(
            name, "cf-gears-event-broker-server", config, ["run"], {**self._broker_env(), **env}
        )

    def run_service_to_exit(self, name: str, config: str, env: dict[str, str]) -> tuple[int, str]:
        """As `run_policy_to_exit`, for a reports service.

        It uses the shared `reports` database, unless `env` names one in `REPORTS_DATABASE_URL`.
        """
        if "REPORTS_DATABASE_URL" not in env:
            env = {"REPORTS_DATABASE_URL": self.database("reports").url, **env}
        return self._run_to_exit(name, "reports-oop", config, ["run"], env)

    def new_reports_database(self, name: str) -> Database:
        """An empty database of the reports service; `name` is not used twice in a stack."""
        return self._new_database(name, self._reports_role)

    def database(self, name: str) -> Database:
        """The one created under `name`.

        `types_registry` is flight-control's, `reports` the one that apis and workers share. A
        broker has one under its own name, and one for its event log under that name with `_log`.
        """
        return self._databases[name]

    def require_every_server_running(self) -> None:
        exited = [name for name in self._servers if self._children[name].proc.poll() is not None]
        if exited:
            raise RuntimeError(
                "\n\n".join(str(self._failure(name, "exited during the tests")) for name in exited)
            )

    def unused_tenant(self) -> str:
        if not self._unused_tenants:
            raise RuntimeError(
                f"all {len(self._workers)} tenants are taken; "
                "raise the tenant_pool_size of this Stack in conftest.py"
            )
        return self._unused_tenants.pop(0)

    def client_id(self, tenant: str) -> str:
        """The client a worker signs in as for `tenant` of the pool."""
        return next(worker.client_id for worker in self._workers if worker.tenant == tenant)

    def worker_secrets(self, tenants: list[str]) -> dict[str, str]:
        """The variable and the secret of the client of each of `tenants`, in this order."""
        workers = {worker.tenant: worker for worker in self._workers}
        return {
            _secret_variable(workers[tenant].client_id): workers[tenant].secret
            for tenant in tenants
        }

    def worker_subject(self, tenant: str) -> str:
        """The `sub` claim of the tokens that a worker gets for `tenant` of the pool."""
        return next(worker.subject for worker in self._workers if worker.tenant == tenant)

    def broker_version(self) -> str:
        """The version the broker's binary prints."""
        name = "cf-gears-event-broker-server"
        printed = subprocess.run(
            [self._binaries / name, "--version"],
            capture_output=True,
            text=True,
            check=True,
            timeout=POLL_REQUEST_SECONDS,
        ).stdout.strip()
        assert printed.startswith(f"{name} "), printed
        return printed.removeprefix(f"{name} ")

    def report_rows(self, *tenants: str) -> list[dict]:
        """Every column of the tenants' rows in the shared `reports` table; UUIDs as text."""
        listed = ", ".join(f"'{uuid.UUID(tenant)}'" for tenant in tenants)
        rows = self.database("reports").rows(
            f"SELECT * FROM reports WHERE tenant_id IN ({listed}) ORDER BY completed_at"
        )
        return [{**row, "completed_at": _as_the_api_writes(row["completed_at"])} for row in rows]

    def partition_bounds(self, broker: str, topic: str, partition: int) -> list[dict]:
        """The last sequence of a partition, `hwm`, and the last one that expired, `floor`."""
        return self.database(f"{broker}_log").rows(
            "SELECT p.hwm, r.floor FROM evbk.evbk__partition p "
            "JOIN evbk.evbk__retention r USING (topic_uuid, partition) "
            "JOIN evbk.evbk__log l USING (topic_uuid) "
            f"WHERE l.topic_id = '{topic}' AND p.partition = {partition}"
        )

    def expire_events(self, broker: str, topic: str, partition: int, last: int) -> None:
        """Expires a partition's events up to sequence `last`, as the broker's retention does it,
        but at once: the broker drops only full segments, of 1,000,000 events each.

        The events stay in their table; every read leaves out what is at or below the floor.
        """
        changed = self.database(f"{broker}_log").execute(
            f"UPDATE evbk.evbk__retention r SET floor = {last} FROM evbk.evbk__log l "
            f"WHERE l.topic_uuid = r.topic_uuid AND l.topic_id = '{topic}' "
            f"AND r.partition = {partition}"
        )
        assert changed == 1, changed

    def stored_event_counts(self, broker: str, tenant: str) -> dict[str, int]:
        """How many events of each type the broker stored for the tenant, whoever owns them."""
        log = self.database(f"{broker}_log")
        # Each partition of a topic has a table of its own.
        tables = log.rows("SELECT table_name FROM evbk.evbk__partition")
        events = " UNION ALL ".join(
            f"SELECT subject_tenant, body FROM evbk.{table['table_name']}" for table in tables
        )
        counts = log.rows(
            "SELECT convert_from(body, 'UTF8')::jsonb ->> 'type_id' AS type_id, "
            f"count(*) AS stored FROM ({events}) AS events "
            f"WHERE subject_tenant = '{uuid.UUID(tenant)}' GROUP BY type_id"
        )
        return {row["type_id"]: row["stored"] for row in counts}

    async def api_log_records(
        self, message: str, tenant: str, *other_tenants: str, count: int
    ) -> list[dict]:
        """The `fields` of the api's log records with `message` about the tenants, in order.

        A record can reach the log after the response it belongs to, so this waits for `count`.
        """
        lines = await self.log_lines(
            "reports-api", message, tenant, *other_tenants, count=count
        )
        return [line["fields"] for line in lines]

    async def worker_log_records(
        self, message: str, tenant: str, *other_tenants: str, count: int
    ) -> list[dict]:
        """As `api_log_records`, for the worker."""
        lines = await self.log_lines(
            "reports-worker", message, tenant, *other_tenants, count=count
        )
        return [line["fields"] for line in lines]

    async def log_lines(
        self,
        name: str,
        message: str,
        *tenants: str,
        count: int,
        seconds: float = LOG_BOUND_SECONDS,
    ) -> list[dict]:
        """The whole JSON log lines of process `name` with `message`, in order.

        With `tenants`, only the lines about them. A line can reach the log after the response it
        belongs to, so this waits for `count`, at most `seconds`.
        """
        deadline = time.monotonic() + seconds
        while True:
            lines = [
                line
                for line in _log_lines(self._log_text(name))
                if line["fields"].get("message") == message
                and (not tenants or line["fields"].get("tenant") in tenants)
            ]
            if len(lines) >= count:
                return lines
            exited = self._children[name].proc.poll() is not None
            if exited or time.monotonic() > deadline:
                raise self._failure(
                    name,
                    f"logged {[line['fields'] for line in lines]}, expected {count} {message!r} "
                    f"records within {seconds} s",
                )
            await asyncio.sleep(POLL_INTERVAL_SECONDS)

    def log_messages(self, name: str) -> list[str | None]:
        """The message of each JSON line that process `name` has logged so far, in order."""
        return [line["fields"].get("message") for line in _log_lines(self._log_text(name))]

    def api_log(self) -> str:
        """Every line the api has logged so far."""
        return self._log_text("reports-api")

    def check_no_secret_was_logged(self) -> None:
        """Fails naming the file and the line numbers, never the text of a line.

        A server also writes log files of its own, under `logs/` in its home.
        """
        leaks = []
        for name, child in self._children.items():
            home = child.log.parent
            # A rotated file has a timestamp after `.log`, so no suffix is required.
            own_logs = sorted(path for path in (home / "logs").rglob("*") if path.is_file())
            for path in [child.log, *own_logs]:
                text = path.read_text(encoding="utf-8", errors="replace")
                for secret_name, secret in self.secrets.items():
                    if secret not in text:
                        continue
                    numbers = [
                        number for number, line in enumerate(text.splitlines(), 1) if secret in line
                    ]
                    file = path.relative_to(home).as_posix()
                    leaks.append(f"{name}/{file} holds the {secret_name} at lines {numbers}")
        if leaks:
            raise AssertionError("; ".join(leaks))

    def _stop_and_search(self) -> list[str]:
        """What went wrong; a failed stop does not keep the search from running."""
        problems = []
        for step in (self.stop, self.check_no_secret_was_logged):
            try:
                step()
            except Exception as error:
                problems.append(f"{type(error).__name__}: {error}")
        return problems

    def _run_flight_control(self, name: str) -> None:
        """Its gateway serves the types registry; its other port is the directory."""
        self._flight_control_name = name
        self._spawn(
            name,
            "flight-control",
            json.dumps(self._flight_control),
            ["run"],
            {
                "APP__GEARS__GRPC_HUB__CONFIG__INTERNAL_AUTH__SECRET": PLATFORM_SECRET,
                "APP__GEARS__API_GATEWAY__CONFIG__INTERNAL_AUTH__SECRET": PLATFORM_SECRET,
                "TYPES_REGISTRY_DB_PASSWORD": self._registry_role.password,
            },
        )
        self.wait_until_ready(name, self.flight_control_url)

    def unused_url(self) -> str:
        """A URL on this machine where nothing listens."""
        return f"http://127.0.0.1:{self._free_port()}"

    def _start_server(
        self,
        name: str,
        binary: str,
        config: str,
        args: list[str],
        env: dict[str, str],
        url: str | None = None,
    ) -> str:
        """Its URL, a new one when none is given; the caller waits until it is ready."""
        url = url or self.unused_url()
        self._spawn(
            name,
            binary,
            config,
            args,
            {
                "APP__SERVER__HOME_DIR": str(self._home(name)),
                "APP__OOP_HTTP__LISTEN_ADDR": url.removeprefix("http://"),
                "APP__OOP_HTTP__ADVERTISE_URI": url,
                "APP__OOP_HTTP__ALLOW_LOOPBACK_ADVERTISE": "true",
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": PLATFORM_SECRET,
                **JSON_LOGS,
                **env,
            },
        )
        return url

    def _run_to_exit(
        self, name: str, binary: str, config: str, args: list[str], env: dict[str, str]
    ) -> tuple[int, str]:
        url = self._start_server(
            name, binary, config, args, {"TOOLKIT_DIRECTORY_ENDPOINT": self.directory_url, **env}
        )
        child = self._children[name]
        while child.proc.poll() is None:
            try:
                response = httpx.get(f"{url}/readyz", timeout=POLL_REQUEST_SECONDS, trust_env=False)
                ready = response.status_code == 200
            except httpx.TransportError:
                ready = False
            if ready or time.monotonic() > child.started + START_BOUND_SECONDS:
                what = "became ready" if ready else f"did not exit within {START_BOUND_SECONDS} s"
                failure = self._failure(name, what)
                child.stop(force=True)
                raise failure
            time.sleep(POLL_INTERVAL_SECONDS)
        return child.proc.returncode, self._log_text(name)

    def _event_bases_job(self) -> tuple[str, str, list[str]]:
        """The program, its configuration and its arguments."""
        return (
            "cf-gears-event-broker-server",
            self._broker_config(self.flight_control_url),
            ["publish-gts", "--registry", self.flight_control_url],
        )

    def _contract_job(self) -> tuple[str, str, list[str]]:
        """As `_event_bases_job`."""
        return (
            "reports-oop",
            self._service_config("service.yaml", self.flight_control_url),
            ["publish-gts", "--registry", self.flight_control_url],
        )

    def _migrate_job(self) -> tuple[str, str, list[str]]:
        """As `_event_bases_job`; it needs no other process."""
        config = (CONFIGS / "service-worker.yaml").read_text(encoding="utf-8")
        return "reports-oop", config, ["migrate"]

    def _run_job(
        self, name: str, binary: str, config: str, args: list[str], env: dict[str, str]
    ) -> None:
        status, _ = self._job_result(name, binary, config, args, env)
        if status != 0:
            raise self._failure(name, "failed")

    def _job_result(
        self, name: str, binary: str, config: str, args: list[str], env: dict[str, str]
    ) -> tuple[int, str]:
        child = self._spawn(
            name,
            binary,
            config,
            args,
            {
                "APP__SERVER__HOME_DIR": str(self._home(name)),
                "APP__OOP_HTTP__INTERNAL_AUTH__SECRET": PLATFORM_SECRET,
                **env,
            },
        )
        try:
            status = child.wait(START_BOUND_SECONDS)
        except subprocess.TimeoutExpired:
            raise self._failure(name, f"did not end within {START_BOUND_SECONDS} s") from None
        return status, self._log_text(name)

    def _spawn(
        self, name: str, binary: str, config: str, args: list[str], env: dict[str, str]
    ) -> _Child:
        home = self._home(name)
        config_path = home / "config.yaml"
        config_path.write_text(config, encoding="utf-8")
        executable = (self._binaries / binary).resolve(strict=True)
        child = _Child(executable, config_path, home / "output.log", args, env)
        self._children[name] = child
        return child

    def wait_until_ready(self, name: str, url: str) -> None:
        """The bound starts here: a server can be launched while one that it needs is down."""
        child = self._children[name]
        deadline = time.monotonic() + START_BOUND_SECONDS
        while True:
            if child.proc.poll() is not None:
                raise self._failure(name, "exited before it was ready")
            try:
                response = httpx.get(f"{url}/readyz", timeout=POLL_REQUEST_SECONDS, trust_env=False)
                answer = f"{response.status_code} {response.text}"
                if response.status_code == 200:
                    child.require_live()
                    self._servers.append(name)
                    return
            except httpx.TransportError as error:
                answer = type(error).__name__
            if time.monotonic() > deadline:
                raise self._failure(
                    name,
                    f"was not ready within {START_BOUND_SECONDS} s; last /readyz answer: {answer}",
                )
            time.sleep(POLL_INTERVAL_SECONDS)

    def _failure(self, name: str, what: str) -> RuntimeError:
        status = self._children[name].proc.poll()
        state = "still running" if status is None else f"exit status {status}"
        tail = "\n".join(self._log_text(name).splitlines()[-LOG_TAIL_LINES:])
        return RuntimeError(
            self._redacted(f"{name} {what} ({state}); its last log lines:\n{tail}")
        )

    def _log_text(self, name: str) -> str:
        log = self._children[name].log
        return self._redacted(log.read_text(encoding="utf-8", errors="replace"))

    def _redacted(self, text: str) -> str:
        for secret in self.secrets.values():
            text = text.replace(secret, "[REDACTED]")
        return text

    def _new_role(self, component: str) -> Role:
        """Its name and password; `_create_roles` creates it on the server."""
        return Role(f"{self._prefix}_{component}", secrets.token_hex(16))

    def _create_roles(self) -> None:
        statements = "".join(
            f"CREATE ROLE \"{role.name}\" LOGIN PASSWORD '{role.password}';\n"
            for role in (self._reports_role, self._registry_role, self._broker_role)
        )
        try:
            self.postgres.psql(statements)
        except RuntimeError as error:
            # The error holds the statements, and so the passwords.
            raise RuntimeError(self._redacted(str(error))) from None

    def _new_database(self, name: str, owner: Role) -> Database:
        database = Database(self.postgres, f"{self._prefix}_{name}", owner)
        database.create()
        self._databases[name] = database
        return database

    def _broker_env(self) -> dict[str, str]:
        return {"EVENT_BROKER_DB_PASSWORD": self._broker_role.password}

    def _home(self, name: str) -> Path:
        home = self._folder / name
        home.mkdir(exist_ok=True)
        return home

    def _free_port(self) -> int:
        for port in random.sample(LISTEN_PORTS, 64):
            if port in self._used_ports:
                continue
            with socket.socket() as probe:
                try:
                    probe.bind(("127.0.0.1", port))
                except OSError:
                    continue
            self._used_ports.add(port)
            return port
        raise RuntimeError(f"no free loopback port in {LISTEN_PORTS}")

    def _flight_control_config(
        self, home: Path, gateway: int, directory: int, registry: Database
    ) -> dict:
        issuer = self.identity_provider.issuer
        internal_auth = {"provider": "shared_secret", "peer_name": "platform"}
        fabrikam_only = {"allowed_vendors": ["fabrikam"]}
        return {
            "server": {"home_dir": str(home)},
            "logging": {"default": {"console_level": "info", "console_format": "json"}},
            "database": {
                "servers": {
                    "postgres": {
                        "engine": "postgres",
                        "host": "127.0.0.1",
                        "port": self.postgres.port,
                        "user": registry.owner.name,
                        "password": "${TYPES_REGISTRY_DB_PASSWORD}",
                    }
                }
            },
            "gears": {
                "api-gateway": {
                    "config": {
                        "bind_addr": f"127.0.0.1:{gateway}",
                        "advertise_uri": f"http://127.0.0.1:{gateway}",
                        "auth_disabled": False,
                        "require_auth_by_default": True,
                        "internal_auth": internal_auth,
                    }
                },
                "grpc-hub": {
                    "config": {
                        "listen_addr": f"127.0.0.1:{directory}",
                        "internal_auth": internal_auth,
                        "internal_auth_enforcement": "required",
                    }
                },
                "service-discovery": {"config": {"trusted_registrars": ["platform"]}},
                "authn-resolver": {"config": {"vendor": "expense-reports"}},
                "oidc-authn-plugin": {
                    "config": {
                        "vendor": "expense-reports",
                        "jwt": {
                            "clock_skew_leeway": "60s",
                            "require_audience": True,
                            "expected_audience": ["expense-reports"],
                            "trusted_issuers": [{"issuer": issuer, "discovery_url": issuer}],
                            "claim_mapping": {
                                "subject_id": "sub",
                                "subject_tenant_id": "tenant_id",
                                "subject_type": "sub_type",
                                "token_scopes": "scope",
                            },
                        },
                        "http_client": {
                            "request_timeout": "5s",
                            "custom_ca_certificate_paths": [str(self.identity_provider.ca_path)],
                        },
                        "s2s_oauth": {
                            "discovery_url": issuer,
                            "default_subject_type": "gts.fabrikam.finance.reports.worker.v1~",
                        },
                    }
                },
                "types-registry": {
                    "database": {"server": "postgres", "dbname": registry.name},
                    "config": {
                        "registration_policy": {
                            "gts.cf.core.events.topic.v1~fabrikam.finance.reports.*": (
                                fabrikam_only
                            ),
                            "gts.cf.core.events.event.v1~fabrikam.finance.reports.*": (
                                fabrikam_only
                            ),
                            "gts.cf.toolkit.plugins.plugin.v1~"
                            "cf.core.authz_resolver.plugin.v1~fabrikam.finance.*": fabrikam_only,
                        }
                    },
                },
            },
        }

    def _broker_config(self, flight_control_url: str) -> str:
        issuer = json.dumps(self.identity_provider.issuer)
        return _with_values(
            "event-broker.yaml",
            {
                COMMITTED_FLIGHT_CONTROL: (3, json.dumps(flight_control_url)),
                COMMITTED_ISSUER: (1, issuer),
                COMMITTED_IDENTITY_PROVIDER: (2, issuer),
                COMMITTED_CA_PATHS: (1, json.dumps([str(self.identity_provider.ca_path)])),
            },
        )

    def _policy_config(self) -> str:
        return _with_values(
            "policy.yaml", {COMMITTED_FLIGHT_CONTROL: (2, json.dumps(self.flight_control_url))}
        )

    def _broker_run_config(self, name: str, config: str, policy_url: str) -> str:
        """`config` with its cluster in memory and the two databases of broker `name`.

        They are created for its first process; one that replaces it finds them.
        """
        if name not in self._databases:
            self._new_database(name, self._broker_role)
            self._new_database(f"{name}_log", self._broker_role)
        state, log = self.database(name), self.database(f"{name}_log")
        port = self.postgres.dsn_port
        password = "${EVENT_BROKER_DB_PASSWORD}"
        for committed, value in [
            (COMMITTED_POLICY, json.dumps(policy_url)),
            ("mode: remote", "mode: memory"),
            ("      host: postgres", "      host: 127.0.0.1"),
            ("      port: 5432", f"      port: {port}"),
            ("      user: event_broker", f"      user: {state.owner.name}"),
            ("      dbname: event_broker", f"      dbname: {state.name}"),
            (
                f"postgres://event_broker:{password}@postgres:5432/event_broker_log",
                f"postgres://{log.owner.name}:{password}@127.0.0.1:{port}/{log.name}",
            ),
        ]:
            config = replace_once(config, committed, value)
        return config

    def _service_config(
        self,
        file: str,
        flight_control_url: str,
        policy_url: str | None = None,
        broker_url: str | None = None,
    ) -> str:
        """The committed `file`; the policy and the broker stay as committed when not given."""
        issuer = json.dumps(self.identity_provider.issuer)
        return _with_values(
            file,
            {
                COMMITTED_FLIGHT_CONTROL: (3, json.dumps(flight_control_url)),
                COMMITTED_POLICY: (1, json.dumps(policy_url) if policy_url else COMMITTED_POLICY),
                COMMITTED_BROKER: (1, json.dumps(broker_url) if broker_url else COMMITTED_BROKER),
                COMMITTED_ISSUER: (1, issuer),
                COMMITTED_IDENTITY_PROVIDER: (3, issuer),
                COMMITTED_CA_PATHS: (2, json.dumps([str(self.identity_provider.ca_path)])),
            },
        )

    def _worker_config(self, tenants: list[str], broker_url: str) -> str:
        """The committed worker file, pointed at what runs here, for `tenants` in this order."""
        entries = "".join(
            f"        - {{ tenant_id: {tenant}, client_id: {self.client_id(tenant)}, "
            f'client_secret: "${{{_secret_variable(self.client_id(tenant))}}}" }}\n'
            for tenant in tenants
        )
        config = self._service_config(
            "service-worker.yaml", self.flight_control_url, self.policy_url, broker_url
        )
        return replace_once(config, COMMITTED_WORKER_TENANTS, entries)


def _secret_variable(client_id: str) -> str:
    """`WORKER_7_CLIENT_SECRET` for `reports-worker-7`, as the committed file names them."""
    return f"{client_id.removeprefix('reports-').replace('-', '_').upper()}_CLIENT_SECRET"


def _migrate_env(database: Database) -> dict[str, str]:
    return {**JSON_LOGS, "REPORTS_DATABASE_URL": database.url}


def _as_the_api_writes(timestamp: str) -> str:
    """`timestamp` with its fraction in 0, 3 or 6 digits, as the api writes it.

    PostgreSQL's JSON has no zeros at the end of a fraction: `.12345` for `.123450`.
    """
    moment = datetime.fromisoformat(timestamp)
    if moment.microsecond % 1000:
        return moment.isoformat(timespec="microseconds")
    return moment.isoformat(timespec="milliseconds" if moment.microsecond else "seconds")


def _with_values(file: str, values: dict[str, tuple[int, str]]) -> str:
    """The committed `file` with each value replaced; a wrong number of occurrences fails."""
    text = (CONFIGS / file).read_text(encoding="utf-8")
    for committed, (times, value) in values.items():
        found = text.count(committed)
        if found != times:
            raise ValueError(f"{file} holds {committed} {found} times, expected {times}")
        text = text.replace(committed, value)
    return text


def _log_lines(log: str) -> list[dict]:
    """Each JSON line with `fields`; other lines, and one still being written, are left out."""
    lines = []
    for text in log.splitlines():
        try:
            line = json.loads(text)
            fields = line["fields"]
        except (ValueError, KeyError, TypeError):
            continue
        if isinstance(fields, dict):
            lines.append(line)
    return lines
