"""A growth suite that tests a gear: it builds the server, starts it in containers, runs the tests, and stops the containers.
The database stays, so that the next run can continue with it."""

import inspect
import logging
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from shutil import which
from typing import Callable

import requests
import yaml
from perftrackerlib.containers import ptDocker, ptDockerException, ptProfiles
from perftrackerlib.growth import gitVersion, ptGrowthSuite, ptLog
from perftrackerlib.load.k6 import ptK6
from perftrackerlib.metrics.victoria import ptVictoriaMetrics

from .expect import guards
from .dashboard import LOG_ERRORS, count_log_errors, main_dashboard
from .stack import FILES, REPO, START_TIMEOUT, ServerNotReady, Stack, container

# Seconds before a step. After them, the suite waits until the server and the database are quiet. The metrics arrive twice a
# second, so there must be a gap between the steps
PAUSE = 0.5
# Steps in a row where every result has errors. Then the next ones would fail too
STOP_AFTER_FAILED = 10


class GearSuite(ptGrowthSuite):
    """See `ptGrowthSuite` for the tests, their steps, and the other parameters.

    `folder` is the folder of the suite. It has the k6 scripts in `k6`, and in `config/server.yaml` what the server needs in
    addition to `stack/server.yaml`. `config/profiles.yaml` is optional, it changes the limits of `stack/profiles.yaml` for
    this suite. `grafana` is optional too, it has the Grafana dashboards of the gear, see `describe_gear()`. `product` is the name of the gear in PerfTracker. `load_percents` are the steps of the probe tests with a
    progressive load, see `perfkit/load.py`. Without them, there is no option `--load-percents`. See `Stack` for the rest.

    The main dashboard of Grafana has two rows with the requests, the connections, the errors and the response time.
    `requests` gives names to the routes of the gear there: `{"claim": "POST /cf/task-engine/v1/tasks/claim"}`. `rows` are more
    rows with charts, a list of `ptRow`. `hide_rows` are the rows that this suite does not need, for example
    `["perftracker", "host"]`. The others are `server`, `database`, `client`, and `postgresql`.
    """

    def __init__(self, name: str, product: str, folder: Path, features: str, databases: list, client: Path = None,
                 start_timeout: float = START_TIMEOUT, load_percents: list = None, requests: dict = None,
                 rows: list = (), hide_rows: list = (), **growth):
        self.work = REPO / "target/perf" / name
        self.stack = None
        self._name, self._product, self._folder = name, product, folder
        self._stack_settings = {
            "features": features, "databases": databases, "client": client, "start_timeout": start_timeout,
        }
        own_limits = folder / "config/profiles.yaml"
        profiles = ptProfiles(
            yaml.safe_load((FILES / "profiles.yaml").read_text()),
            yaml.safe_load(own_limits.read_text()) if own_limits.exists() else None, default="small",
        )
        # A run goes on for hours after the server is down, and has only errors then. So such a job ends with the reason.
        # `--stop-after-failed 0` never stops. Not every perftrackerlib 0.24 has it, so the version does not tell
        if "stop_after_failed" in inspect.signature(ptGrowthSuite).parameters:
            growth.setdefault("stop_after_failed", STOP_AFTER_FAILED)
        # Before the containers start: an error in the rows must not cost the time of a build
        dashboard = main_dashboard(name, product, requests or {}, list(rows), list(hide_rows), folder / "grafana")
        super().__init__(name, **{
            "job_title": f"{name} performance", "project_name": "Default project", "disk_path": str(self.work),
            "pt_server_url": "http://localhost:8033", "metrics_url": "http://localhost:8031",
            "grafana_url": "http://localhost:8032/grafana", "profiles": profiles, "container_names": container(name, "%s"),
            **growth,
        })
        self.setRunDashboard(dashboard)
        # The charts of the card Environment on the page of the job: the requests to the API and their errors instead of the
        # network. An attribute, so that an older perftrackerlib sends it too
        self.suite.env_charts = ["cpu", "ram", "disk", "api"]
        add = self.parser.add_option
        add("--probe-duration", type=float, default=10, help="duration of one probe test (seconds), default %default")
        add("--probe-loops", type=int, default=0,
            help="stop a probe test earlier, after this number of requests, default: no limit")
        add("--short-pause", type=float, default=0.5,
            help="pause between the steps of a test that leaves no work behind (seconds), instead of --pause, default %default")
        self.parser.set_defaults(pause=PAUSE)
        if load_percents:
            add("--load-percents", default=",".join(f"{percent:g}" for percent in load_percents),
                help=f"steps of a probe test with a progressive load, each has this part of the {self.unit} in the database "
                     "as clients, default %default")
        add("--resize-docker", action="store_true",
            help="give the virtual machine of Docker the CPUs and the memory that the profile needs, only for colima. It "
                 "restarts all containers in it, also the ones of other projects")
        add("--skip-build", action="store_true", help="use the images that were built before")
        add("--keep", action="store_true", help="do not stop the containers after the run. The database always stays")
        add("--existing-db", action="store_true",
            help="continue with the database of the previous run, and start at its volume")
        add("--new-db", action="store_true", help="remove the database of the previous run, and start with an empty one")

    def parse(self, args=None):
        options = super().parse(args)
        # So `--pause 0` is a run without any pause
        options.short_pause = min(options.short_pause, options.pause)
        if hasattr(options, "load_percents"):
            try:
                options.load_percents = sorted({float(percent) for percent in options.load_percents.split(",")})
            except ValueError:
                self.parser.error("--load-percents must be numbers: 1,5")
            if not 0 < options.load_percents[0] <= options.load_percents[-1] <= 100:
                self.parser.error("--load-percents must be above 0 and at most 100")
        return options

    @contextmanager
    def server(self, configure: Callable):
        """Runs the server for the time of a `with` block, and gives its `Stack`.

        `configure(gears)` adds the tenants, the tokens, etc. to the section `gears` of its configuration."""
        if not which("docker"):
            sys.exit("error: install Docker first")
        if self.options.existing_db and self.options.new_db:
            sys.exit("error: --existing-db and --new-db can't be used together")
        self.work.mkdir(parents=True, exist_ok=True)
        self.stack = Stack(self._name, scripts=self._folder / "k6", work=self.work, profile=self.profile, **self._stack_settings)
        # The page of the job shows what happens before the first test: the build, the start, the wait for the server
        self.stack.on_status = lambda name, description="": self.suite.setCurrentTest(
            name, group="Preparation", description=description)
        if self.options.resize_docker:
            self._resize_docker()
        if not self.options.skip_build:
            self.stack.build()
        if self.options.metrics_url and not self.stack.collect_metrics(self.run_id):
            self.options.metrics_url = ""
        try:
            try:
                self.stack.start(self._config(configure), self.options.existing_db, self.options.new_db)
            except ptDockerException as error:
                sys.exit(f"error: {error}")
            except ServerNotReady as error:
                # No traceback: the reason is in the message. The log of the server goes to the job below
                logging.error("%s", error)
                self._attach_log()
                self._abort(str(error))
                sys.exit(1)
            self.suite.setCurrentTest(None)
            yield self.stack
        finally:
            self.stack.save_log()
            if not self.options.keep:
                self.stack.stop()
            self._attach_log()

    def _resize_docker(self) -> None:
        try:
            if not ptDocker().resize(self.profile):
                return
        except ptDockerException as error:
            sys.exit(f"error: {error}")
        # PerfTracker runs in the same Docker
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            try:
                if requests.get(self.suite.pt_server.url, timeout=5).ok:
                    return
            except requests.RequestException:
                pass
            time.sleep(1)
        logging.warning("PerfTracker does not answer after the restart of Docker")

    def _config(self, configure: Callable) -> dict:
        config = yaml.safe_load((FILES / "server.yaml").read_text())
        merge(config, yaml.safe_load((self._folder / "config/server.yaml").read_text()))
        address = self.stack.database_config("postgres")
        del address["dbname"]
        config["database"]["servers"]["postgres"] = address
        gears = config["gears"]
        gears["api-gateway"]["config"]["bind_addr"] = self.stack.bind_addr
        gears["event-broker"]["config"]["backends"]["main"]["url"] = self.stack.database_url("event_log")
        configure(gears)
        if self.stack.otlp_url:
            config["opentelemetry"] = {
                "resource": {"service_name": "perf-server"},
                "exporter": {"kind": "otlp_http", "endpoint": self.stack.otlp_url},
                "metrics": {"enabled": True},
            }
        return config

    def k6(self) -> ptK6:
        """Runs k6 in the client container. PerfTracker shows its command while a step is running."""
        return ptK6(
            self.work / "k6", "/scripts", container=self.stack.container("client"), container_results_dir="/results",
            otlp_url=self.stack.otlp_url, tags={"run": self.run_id}, on_start=self._k6_starts, on_log=self.addLog,
        )

    def _k6_starts(self, cmdline: str) -> None:
        """The command of the load tool is in the output of the suite, and on the page of the job."""
        logging.info("$ %s", cmdline)
        self.reportCommand(cmdline)

    def describe_gear(self, **settings) -> None:
        """Adds the version of the code, the environment, and the settings of the run to the job.

        The environment is the computer, the virtual machine of Docker if there is one, and the containers with their limits
        and software. The database has a file with all its settings.

        It also sends the dashboards from the folder `grafana` of the suite to PerfTracker, see `_add_dashboards()`."""
        if hasattr(self.options, "load_percents"):
            settings["load_percents"] = ", ".join(f"{percent:g}" for percent in self.options.load_percents)
        node = self.describe(self._product, gitVersion(REPO), {"build": "release", **settings}, docker=True)
        self._add_dashboards()
        containers = {child.name: child for child in node.children}
        for role, software in self.stack.software().items():
            containers[self.stack.container(role)].software = software
        try:
            self.suite.attachFile(
                str(self.stack.save_database_settings()), "Settings of PostgreSQL during the test", mime="text/plain",
                node=containers[self.stack.container("database")],
            )
        except Exception as error:  # the results are more important than a file
            logging.warning("the settings of the database are not attached: %s", error)

    def _add_dashboards(self) -> None:
        """Sends `grafana/*.json` of the suite to PerfTracker. It puts them into its Grafana if they are new or changed, and
        shows their links on the page of the job and in the comparisons."""
        for file in sorted((self._folder / "grafana").glob("*.json")):
            self.suite.addDashboard(str(file))

    def _category(self, size: int) -> str:
        """The X value of a result. "60000 events" alone could also be the events of a test, and not the volume."""
        return f"{size} {self.unit} in DB"

    def start_volume(self, count: int) -> int:
        """The volume that a run starts with, for `run(start=...)`.

        `count` is the number of items that the suite found in the database. With a new database it is 0. With
        `--existing-db` it is rounded down to a whole batch, so that the charts have the same X-axis as other runs."""
        if not self.options.existing_db:
            return 0
        return count // self.options.batch * self.options.batch

    def run(self, tests: list, start: int = 0, volume: Callable = None, **checks) -> int:
        """Runs the rounds. The job gets the log of the server at the start and after each round. Returns the exit code.

        Every result also gets the logs of its step: what the server, the database, and k6 wrote while it ran. PerfTracker
        shows them in the sidebar of the result, as "Server logs" and "Client logs", and stores them for 90 days.

        `start` is the volume of the first round, see `start_volume()`.
        `volume` returns how much data the gear has now: `{"Database size": (1.5, "GB"), "Tasks": 80000}`. The job details have
        it. It is called between the steps, after each of the first 10, then about once a minute.
        A step has errors if a container reached its memory limit or stopped during it.

        `checks` turn off or replace the predefined expectations: `guards=[]`, `errors=[]`, `quiet=[]`. See
        `ptGrowthSuite.run()`. The option `--no-guards` turns off the first two for one run."""
        def update_log():
            self.stack.save_log()
            self._attach_log()

        update_log()
        if start:
            logging.info("the database has data already, the run starts at %d %s", start, self.unit)
        return super().run(
            tests, after_round=update_log, problems=self.stack.problems, logs=self._container_logs, start=start, volume=volume,
            **{**guards(self.stack.container("server"), self.stack.container("database")), **checks},
        )

    def _container_logs(self, begin, end) -> list:
        """The logs of the containers during one step, for the results of this step."""
        about = {"server": "Log of the tested server during the test", "database": "Log of PostgreSQL during the test"}
        files = self.stack.save_step_logs(begin, end)
        self._send_log_errors(files["server"])
        return [ptLog(str(file), "server", about[role]) for role, file in files.items()]

    def _send_log_errors(self, log: Path) -> None:
        """The main dashboard shows the errors in the log of the server next to its answers 5xx."""
        errors = count_log_errors(log) if self.options.metrics_url else {}
        if errors:
            metrics = ptVictoriaMetrics(self.options.metrics_url, {"run": self.run_id})
            metrics.trySend("".join(metrics.line(LOG_ERRORS, count, at=second) for second, count in errors.items()))

    def _abort(self, reason: str) -> None:
        """Ends the job as failed, with the reason on its page."""
        try:
            self.suite.abort(reason[:2000])
        except Exception as error:
            logging.warning("the job is not marked as failed: %s", error)

    def _attach_log(self) -> None:
        """PerfTracker counts the errors in the log, and shows it, also while the job is running."""
        if not self.stack.log.exists():
            return
        try:
            # The next call replaces the file
            self.suite.attachFile(str(self.stack.log), "Log of the tested server", mime="text/plain")
        except Exception as error:  # the results are more important than a file
            logging.warning("the log of the server is not attached: %s", error)


def merge(base: dict, more: dict) -> None:
    """Adds `more` to `base`, also inside of the sections that both have."""
    for name, value in more.items():
        if isinstance(value, dict) and isinstance(base.get(name), dict):
            merge(base[name], value)
        else:
            base[name] = value
