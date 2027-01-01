"""The containers of a performance test: the server, its PostgreSQL, the k6 client, and the collectors of metrics."""

import fcntl
import json
import logging
import os
import shlex
import subprocess
import time
from datetime import datetime
from pathlib import Path

import psycopg
import requests
import yaml
from perftrackerlib.containers import ptContainersWatch, ptDocker, ptProfile
from perftrackerlib.load.k6 import ptK6
from psycopg import sql

REPO = Path(__file__).resolve().parents[3]
FILES = Path(__file__).resolve().parent / "stack"
VICTORIAMETRICS = "perftracker_victoriametrics"
START_TIMEOUT = 60
# The last lines of the log of a container that `tail_since` looks at first
TAIL_LINES = 1000
# The wait for the server: silent at first, then a warning from time to time
QUIET_SECS = 5
WARN_EVERY_SECS = 10
# From this moment, a server that says it can't start ends the wait. Before it, a slow start can still print such lines
FAIL_FAST_SECS = 60
# What a server writes when it will never be ready. Lower case
STUCK = ("initialization failed", "still not in the directory", "invalid config", "panicked at")
# The checks of readiness fill the log of a server that is not ready
NOISE = ("/readyz", "tower_http::trace::on_failure")


# Commands that only read a state, many times: they would fill the output of the suite
QUIET_COMMANDS = ("inspect", "logs", "port", "ps")


def log_command(command: list) -> None:
    """Every command of a suite is in its output, with the time, so that the page of the job shows what happens."""
    quiet = any(word in QUIET_COMMANDS for word in command[1:8])
    (logging.debug if quiet else logging.info)("$ %s", shlex.join(map(str, command)))


def tail_since(container: str, begin: datetime) -> int:
    """How many of the last lines of a log are enough to have all lines since `begin`.

    With `--since` alone, Docker reads the log from its start: 10 seconds for 2 GB, after every step. With `--tail` it reads
    from the end. So this looks at the first of the last 1,000 lines. If it is not older than `begin`, it goes 8 times
    further back, and so on. A step without a log needs one look, which takes some milliseconds."""
    lines, before = TAIL_LINES, None
    while True:
        first = first_of_tail(container, lines)
        # The same line again: the log has no older one
        if not first or first == before or log_time(first) < begin:
            # The container can write more lines before the next command reads them
            return lines + TAIL_LINES
        lines, before = lines * 8, first


def first_of_tail(container: str, lines: int) -> bytes:
    """The first one of the last lines of a log, with its time. Docker does not send the others."""
    with subprocess.Popen(["docker", "logs", "--timestamps", "--tail", str(lines), container],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as docker:
        try:
            return docker.stdout.readline()
        finally:
            docker.kill()


def log_time(line: bytes) -> datetime:
    """The time that Docker puts before a line: 2026-12-26T07:56:53.104049613Z. Python knows only microseconds."""
    moment = line.split(b" ", 1)[0].decode().rstrip("Z")
    seconds, _, fraction = moment.partition(".")
    return datetime.fromisoformat(f"{seconds}.{fraction[:6]:0<6}+00:00")


class ServerNotReady(RuntimeError):
    """The server did not become ready. The message has the reason and the important lines of its log."""
# The same image as in stack/compose.yaml: it is on the computer anyway
DATABASE_IMAGE = "postgres:18-alpine"


def container(suite: str, role: str) -> str:
    """The name of a container: `event_broker_perf_server` for the server of the suite `event-broker`. The name of the
    suite is in it, so that the containers of two suites can be on one computer."""
    return f"{suite.replace('-', '_')}_perf_{role}"


class Stack:
    """The data of the databases stays in a Docker volume after `stop()`. A start continues with it, or removes it and
    creates new, empty databases.

    `features` are the Cargo features of the server, `databases` the names of its databases.
    `client` is a Docker file of k6 with extensions, `start_timeout` the longest start of the server in seconds.
    `profile` has the limits of the containers, see `stack/profiles.yaml`.
    """

    # Addresses inside the network of the containers
    server_url = "http://server:8080"
    bind_addr = "0.0.0.0:8080"

    def __init__(self, name: str, features: str, databases: list, scripts: Path, work: Path, profile: ptProfile,
                 client: Path = None, start_timeout: float = START_TIMEOUT):
        self.name = name
        self.work = work
        self.log = work / "server.log"
        self._features = features
        self._databases = databases
        self._client = client
        self._start_timeout = start_timeout
        self.profile = profile
        # `on_status(name, description)` tells what the stack does now, a suite shows it on the page of its job
        self.on_status = lambda name, description="": None
        # What went wrong with the containers since the last call, for example without memory
        self.problems = ptContainersWatch(self.container(service) for service in profile.containers).problems
        # Docker chooses free ports, if the environment does not set them
        self._ports = {}
        self._env = {
            **os.environ, "PERF_WORK": str(work), "PERF_SCRIPTS": str(scripts), "PERF_USER": f"{os.getuid()}:{os.getgid()}",
            "PERF_SERVER_IMAGE": f"gears-perf-server:{name}", "PERF_PREFIX": container(name, "x")[:-len("_perf_x")],
        }
        if client:
            self._env["PERF_CLIENT_IMAGE"] = f"gears-perf-client:{name}"
        self._files = ["compose.yaml"]
        self.otlp_url = None
        for folder in ("config", "k6"):
            (work / folder).mkdir(parents=True, exist_ok=True)
        ptK6.copyHelper(scripts)  # pt.js
        # Two runs at the same time would use the same containers, and disturb each other
        self._lock = (REPO / "target/perf/lock").open("w")
        try:
            fcntl.flock(self._lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise SystemExit("error: another performance test is running") from None

    def _docker(self, *args) -> str:
        log_command(["docker", *args])
        done = subprocess.run(["docker", *args], env=self._env, capture_output=True, text=True)
        if done.returncode:
            raise RuntimeError(f"docker {' '.join(args)}\n{done.stderr[-3000:]}")
        return done.stdout.strip()

    def _compose(self, *args) -> str:
        files = [part for file in self._files for part in ("-f", str(FILES / file))]
        return self._docker("compose", "-p", self.project, *files, *args)

    @property
    def project(self) -> str:
        """Each suite has its own project of Docker Compose."""
        return f"gears-perf-{self.name}"

    def container(self, role: str) -> str:
        return container(self.name, role)

    def _port(self, service: str, port: int) -> str:
        """The port of this computer that leads to a port of a container."""
        if service not in self._ports:
            self._ports[service] = self._compose("port", service, str(port)).rsplit(":", 1)[1]
        return self._ports[service]

    def build(self) -> None:
        """Builds the image of the server, and of the client if it has extensions. Fast if nothing has changed."""
        if self._client:
            logging.info("building the load client")
            command = ["docker", "build", "-t", self._env["PERF_CLIENT_IMAGE"], "-"]
            log_command(command)
            subprocess.run(command, input=self._client.read_bytes(), check=True)
        logging.info("building the server, the first time takes many minutes")
        self.on_status("Building the server", "docker build of the server image. The first time takes many minutes")
        command = ["docker", "build", "-f", str(FILES / "server.Dockerfile"), "--build-arg",
                   f"CARGO_FEATURES={self._features}", "-t", self._env["PERF_SERVER_IMAGE"], str(REPO)]
        log_command(command)
        subprocess.run(command, check=True)

    def collect_metrics(self, run_id: str) -> bool:
        """Turns on the metrics. They go to VictoriaMetrics of PerfTracker on this computer."""
        try:
            networks = json.loads(self._docker("inspect", "-f", "{{json .NetworkSettings.Networks}}", VICTORIAMETRICS))
        except RuntimeError:
            logging.warning("no metrics, because the container %s does not run", VICTORIAMETRICS)
            return False
        self._env |= {
            "PERFTRACKER_NETWORK": next(iter(networks)), "PERF_RUN": run_id,
            "PERF_METRICS_URL": f"http://{VICTORIAMETRICS}:8428",
        }
        self._files.append("compose.metrics.yaml")
        self.otlp_url = "http://vmagent:8429/opentelemetry/v1/metrics"
        return True

    @property
    def volume(self) -> str:
        """The Docker volume with the data of PostgreSQL. Each suite has its own."""
        return f"{self.project}_database"

    def has_data(self) -> bool:
        """True if the data of an earlier run is still there."""
        return subprocess.run(["docker", "volume", "inspect", self.volume], capture_output=True).returncode == 0

    def remove_data(self) -> None:
        """Removes the data of the databases. Stop the containers first."""
        if self.has_data():
            self._docker("volume", "rm", self.volume)

    def start(self, config: dict, existing_db: bool = False, new_db: bool = False) -> None:
        """Starts everything. `config` is the configuration of the server.

        `existing_db` continues with the data of the previous run. `new_db` removes it and starts with empty databases.
        Without both, the start fails if there is data of a previous run: a large database takes hours to fill, so
        nobody should lose it by accident."""
        self.stop()
        if existing_db and not self.has_data():
            raise SystemExit(f"error: --existing-db, but there is no database of a previous run (Docker volume {self.volume})")
        if self.has_data() and not existing_db:
            if not new_db:
                raise SystemExit(
                    f"error: the database of the previous run is still there (Docker volume {self.volume}).\n"
                    "       --existing-db continues with it, --new-db removes it and starts with an empty one"
                )
            logging.info("removing the database of the previous run")
            self.remove_data()
        self._ports = {}
        self._limit()
        logging.info("starting the containers, profile %s", self.profile)
        self.on_status("Starting the containers", f"the database, the server and the load client, profile {self.profile}")
        for name, limits in self.profile.containers.items():
            logging.info("  %-9s %s", name + ":", limits)
        logging.info("starting the database")
        self._compose("up", "-d", "--wait", "database")
        with self.connect("postgres") as admin:
            admin.execute("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
            found = {name for name, in admin.execute("SELECT datname FROM pg_database")}
            for name in self._databases:
                if name not in found:
                    admin.execute(sql.SQL("CREATE DATABASE {}").format(sql.Identifier(name)))
        (self.work / "config/config.yaml").write_text(yaml.safe_dump(config))
        logging.info("the configuration of the server is %s", self.work / "config/config.yaml")
        logging.info("starting the server and the load client")
        self._compose("up", "-d")
        url = f"http://127.0.0.1:{self._port('server', 8080)}/cf/readyz"
        logging.info("the server is at %s, PostgreSQL at 127.0.0.1:%s", url.rsplit("/", 2)[0], self._port("database", 5432))
        server = self.container("server")
        self._wait_until_ready(url, server)

    def _wait_until_ready(self, url: str, server: str) -> None:
        """Waits with longer and longer pauses. After `QUIET_SECS` it says every `WARN_EVERY_SECS` what it waits for.

        It stops early if the container ended, or after `FAIL_FAST_SECS` if the log says that the server can't start."""
        started = time.monotonic()
        pause, next_warning, reason = 0.1, QUIET_SECS, ""
        while True:
            try:
                if requests.get(url, timeout=2).status_code == 200:
                    waited = time.monotonic() - started
                    if waited >= QUIET_SECS:
                        logging.info("the server is ready after %d s", waited)
                    return
            except requests.RequestException:
                pass
            waited = time.monotonic() - started
            if self._docker("inspect", "-f", "{{.State.Running}}", server) != "true":
                reason = "the container of the server stopped"
            elif waited >= self._start_timeout:
                reason = f"the server is not ready after {self._start_timeout:.0f} s"
            elif waited >= FAIL_FAST_SECS and (stuck := self._problem_lines(stuck_only=True)):
                reason = f"the server is not ready after {waited:.0f} s, and its log says that it can't start"
            if reason:
                break
            if waited >= next_warning:
                next_warning = waited + WARN_EVERY_SECS
                # A line that says why it can't start is more useful than the latest warning
                last = self._problem_lines(stuck_only=True)[-1:] or self._problem_lines()[-1:] or ["its log has no warnings"]
                text = f"waiting for the server, {waited:.0f} of {self._start_timeout:.0f} s. Its last warning: {last[0][:300]}"
                logging.warning(text)
                self.on_status("Starting the server", text)
            time.sleep(pause)
            pause = min(pause * 1.5, 2)
        self.save_log()
        lines = self._problem_lines(stuck_only=True) or self._problem_lines()
        raise ServerNotReady(f"{reason}. See {self.log}. The last important lines:\n" + "\n".join(lines[-8:]))

    def _problem_lines(self, stuck_only: bool = False) -> list:
        """The warnings and errors of the server until now, without the noise of the checks of readiness."""
        done = subprocess.run(["docker", "logs", "--tail", "2000", self.container("server")],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace")
        lines = []
        for line in done.stdout.splitlines():
            low = line.lower()
            if any(noise in line for noise in NOISE):
                continue
            if any(text in low for text in STUCK) or (not stuck_only and (" warn " in low or "error" in low)):
                lines.append(line.strip())
        return lines

    def _limit(self) -> None:
        """Writes the limits of the profile to a Docker Compose file. Stops if this Docker can't have them."""
        docker = ptDocker()
        docker.check(self.profile)
        # PostgreSQL does not see the limit of its container. `stack/postgresql.conf` has the values without a limit
        memory = int(self.profile.containers["database"].memory_gb * 1024)
        self._env["PERF_POSTGRES_SETTINGS"] = (
            f"-c shared_buffers={memory // 4}MB -c effective_cache_size={memory * 3 // 4}MB" if memory else "")
        limits = self.profile.composeFile(docker.dataDisk(DATABASE_IMAGE) if self.profile.has_disk else None)
        file = self.work / "compose.profile.yaml"
        if limits["services"] and str(file) not in self._files:
            self._files.append(str(file))
        file.write_text(yaml.safe_dump(limits))

    def save_log(self) -> None:
        with self.log.open("w") as log:
            subprocess.run(["docker", "logs", self.container("server")], stdout=log, stderr=subprocess.STDOUT)

    def save_step_logs(self, begin: datetime, end: datetime) -> dict:
        """Saves what the server and the database wrote from `begin` to `end`: {role of the container: file}.

        The next call replaces the files. The database is not in the answer if it wrote nothing."""
        folder = self.work / "logs"
        folder.mkdir(exist_ok=True)
        files = {}
        for role in ("server", "database"):
            file = folder / f"{role}.log"
            with file.open("w") as log:
                # Docker understands Unix time with any time zone of this computer
                subprocess.run(["docker", "logs", "--tail", str(tail_since(self.container(role), begin)),
                                "--since", f"{begin.timestamp():.6f}", "--until", f"{end.timestamp():.6f}",
                                self.container(role)], stdout=log, stderr=subprocess.STDOUT)
            if role == "server" or file.stat().st_size:
                files[role] = file
        return files

    def software(self) -> dict:
        """What is installed in the containers, with the versions: {"database": {"PostgreSQL": "18.3"}}."""
        found = {}
        try:
            with self.connect("postgres") as admin:
                found["database"] = {"PostgreSQL": admin.execute("SHOW server_version").fetchone()[0].split()[0]}
            # "k6 v2.4.0 (commit/..., go1.25, linux/arm64)", and a line for each extension
            words = self._docker("exec", self.container("client"), "k6", "version").split()
            found["client"] = {"k6": words[1].lstrip("v")}
        except (RuntimeError, psycopg.Error, IndexError) as error:
            logging.warning("the versions of the software are not known: %s", error)
        return found

    def save_database_settings(self) -> Path:
        """Writes all settings of the running PostgreSQL to a file in the format of `postgresql.conf`."""
        with self.connect("postgres") as admin:
            rows = admin.execute(
                "SELECT name, current_setting(name), source NOT IN ('default', 'override') FROM pg_settings ORDER BY 3 DESC, 1"
            ).fetchall()
        lines = ["# The settings of PostgreSQL during the test, from pg_settings", "", "# Changed by the test or by the image"]
        for number, (name, value, changed) in enumerate(rows):
            if not changed and (not number or rows[number - 1][2]):
                lines += ["", "# The defaults of PostgreSQL"]
            lines.append("{} = '{}'".format(name, value.replace("'", "''")))
        file = self.work / "postgresql.conf"
        file.write_text("\n".join(lines) + "\n")
        return file

    @property
    def label(self) -> str:
        """A container with this label belongs to the stack, but not to its Docker Compose project: a suite can start more
        clients. `stop()` removes them, also the ones of a run that was killed."""
        return f"perf.stack={self.project}"

    def stop(self) -> None:
        """Removes the containers. The data of the databases stays, see `remove_data()`."""
        # They hold the network, so Docker Compose could not remove it
        more = self._docker("ps", "-aq", "-f", f"label={self.label}").split()
        if more:
            self._docker("rm", "-f", *more)
        # Both files, also when this run has no metrics: an older run could leave the collectors
        env = {"PERFTRACKER_NETWORK": "none", "PERF_RUN": "", "PERF_METRICS_URL": ""}
        command = ["docker", "compose", "-p", self.project, "-f", str(FILES / "compose.yaml"),
                   "-f", str(FILES / "compose.metrics.yaml"), "down", "--timeout", "40"]
        logging.info("stopping the containers of the suite, the database stays")
        log_command(command)
        subprocess.run(command, env={**env, **self._env}, check=True, capture_output=True)

    def connect(self, database: str) -> psycopg.Connection:
        """A connection from this computer to a database of the server."""
        return psycopg.connect(
            host="127.0.0.1", port=self._port("database", 5432), user="postgres", password="perf", dbname=database,
            autocommit=True,
        )

    def database_config(self, name: str) -> dict:
        """The `database` section of a gear."""
        return {"engine": "postgres", "host": "database", "port": 5432, "user": "postgres", "password": "perf", "dbname": name}

    def database_url(self, name: str) -> str:
        return f"postgres://postgres:perf@database:5432/{name}"
