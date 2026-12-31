#!/usr/bin/env python3
"""Performance suite of Task Engine. See README.md."""

import json
import sys
import time
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from urllib.parse import urlencode

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

# The first one, it checks the version of perftrackerlib
from perfkit import (  # noqa: E402
    FROM_MEMORY, GROWING_LATENCY, NO_DEADLOCKS, NO_TEMP_FILES, SCALING, SERVER_MEMORY, STEADY_LATENCY, STEADY_RATE, Filler,
    GearSuite, Load, Probe, ProgressiveLoad, expecting, holding,
)
from perftrackerlib.growth import ptResult, ptStep, splitBatch  # noqa: E402
from lib import runners, world  # noqa: E402
from lib.database import Tasks  # noqa: E402

suite = GearSuite(
    "task-engine", "Task Engine", HERE, features="task-engine-cluster,synthetic-tenants,synthetic-authn,tr-authz,otel",
    databases=["types_registry", "task_engine"], start_timeout=600,
    # 50 rounds
    unit="tenants", batch=40_000, workers=[1, 8, 64], load_percents=[5], target=2_000_000,
    quick={"batch": 2000, "target": 4000},
    # The names are the ones of k6. Its searches, replays and look-ups are the same route
    requests={
        "create": "POST /cf/task-engine/v1/tasks",
        "claim": "POST /cf/task-engine/v1/tasks/claim",
        "heartbeat": "POST /cf/task-engine/v1/tasks/heartbeat",
        "start": "POST /cf/task-engine/v1/tasks/{id}/start",
        "progress": "POST /cf/task-engine/v1/tasks/{id}/progress",
        "complete": "POST /cf/task-engine/v1/tasks/{id}/complete",
        "fail": "POST /cf/task-engine/v1/tasks/{id}/fail",
        "cancel": "POST /cf/task-engine/v1/tasks/{id}/cancel",
        "wait": "POST /cf/task-engine/v1/tasks/{id}/wait-conditions",
        "search": "GET /cf/task-engine/v1/tasks",
        "count": "GET /cf/task-engine/v1/tasks/count",
        "task": "GET /cf/task-engine/v1/tasks/{id}",
        "events": "GET /cf/task-engine/v1/tasks/{id}/events",
    },
)
# There are about 30 probe tests with 3 steps each, so each second here takes 1.5 minutes of every round
suite.parser.set_defaults(probe_duration=5)
suite.parser.get_option("--workers").help = (
    "steps of every test with a fixed load, which are all but `connections`. Each step of the create test creates tasks "
    "for a part of the new tenants, one worker for a small one, default %default"
)
suite.parser.add_option("--input-size", type=int, default=512, help="bytes of the request that creates a task, default %default")
suite.parser.add_option("--only", default="",
                        help="run only these tests, for example 'create,process,claim'. The names are create, process, "
                             "connections, claim-idle, claim-blocked, timer, read-task, read-events, read-search, "
                             "read-count, and read-replay. The beginning of a name is enough")
suite.parser.add_option("--connections-per-runner", type=int, default=25_000,
                        help="the highest number of connections of one client container, default %default. An IP address has "
                             "ports for about 60000")
suite.parser.add_option("--stage-timeout", type=float, default=600,
                        help="the longest time of one stage of the connections test (seconds), default %default")


def times(k6) -> dict:
    """The first request and the last answer of a k6 run."""
    return {"begin": k6.begin.timestamp() if k6.begin else time.time(), "end": k6.end.timestamp() if k6.end else time.time()}


def seconds(k6) -> float:
    return max(k6.end.timestamp() - k6.begin.timestamp(), 0.001) if k6.begin and k6.end else 0


def ms(k6, metric: str, value: str = "p(95)") -> float:
    # The fastest requests take 0.1 ms. With one digit, such a chart would jump by 100%
    return round(k6.get(metric, value) or 0, 3)


def details(k6, metric: str) -> dict:
    return {name: ms(k6, metric, f"p({name[1:]})") for name in ("p50", "p95", "p99")} | {"max": ms(k6, metric, "max")}


# The part of the tasks of a round for the step with one worker
SINGLE_SHARE = 0.05
# 1% of the tasks fail and 1% wait, so with fewer tasks their latency would come from a few requests
SINGLE_LEAST = 2000


def parts(options, size: int) -> dict:
    """The numbers of the tasks of each step of a round: {workers: (first number, tasks)}.

    `size` is the volume before the create test. One worker is about 5 times slower than many, so it gets only
    `SINGLE_SHARE` of the tasks, and the other steps get equal parts of the rest. With equal parts for all, the step with one
    worker would take most of the time of the process test. With parts in proportion to the workers, it would work for less
    than a second."""
    left = options.batch * world.TASKS_PER_TENANT
    tasks = splitBatch(left, options.workers, equal=True)
    if tasks.get(1) and len(tasks) > 1:
        single = min(tasks[1], max(round(left * SINGLE_SHARE), SINGLE_LEAST))
        tasks = {1: single, **splitBatch(left - single, [workers for workers in tasks if workers != 1], equal=True)}
    found, first = {}, size * world.TASKS_PER_TENANT
    for workers in options.workers:
        found[workers] = first, tasks[workers]
        first += tasks[workers]
    return found


class Create(Filler):
    """Creates the tenants of the round: the first task of each, and as many tasks for the busy tenants, step by step with
    more workers.

    1% of them must start in a year, and the creator cancels 1% of them at once."""

    name = "create"
    TEST = "create a task"

    def fill(self, options, size, load):
        first, tasks = parts(options, size)[load.clients]
        charts = [self.chart(load, self.TEST, "rate"), self.chart(load, self.TEST, "latency"),
                  self.chart(load, "cancel a queued task", "latency")]
        yield ptStep(self.step_name(load, self.TEST), partial(self.measure, options, size, load.clients, first, tasks, charts),
                     charts, self.load_text(options), **expecting(NO_DEADLOCKS, SERVER_MEMORY, scaling=SCALING))

    def load_text(self, options) -> str:
        return (
            f"All workers together create the first task of each new tenant, and as many tasks for {sum(world.BUSY.values())} "
            f"busy tenants. The tasks have {len(world.TYPES)} types, a request has {options.input_size} bytes. Every user "
            "creates the tasks of the own tenant. 1% of the tasks "
            "must start in a year, and the creator cancels 1% at once."
        )

    def measure(self, options, size, workers, first, tasks, charts):
        before = database.size()
        k6 = load.run(
            "create.js", f"create-{workers}", {"test": "create", "workers": workers, "size": size},
            url=stack.server_url, source=f"t{suite.run_id}", workers=workers, first=first, tasks=tasks,
            input_size=options.input_size,
        )
        created = k6.get("te_created")
        stored = database.count() - before["db_tasks"]
        common = {
            # A task that the engine accepted must be in the database
            "errors": tasks - created + abs(created - stored) + k6.get("te_wrong_answers") + k6.get("te_failed_requests"),
            "loops": tasks, "cmdline": k6.cmdline, **times(k6),
        }
        load_text = self.load_text(options)
        rate, latency, cancel = charts
        yield ptResult(*rate, round(created / seconds(k6), 1) if seconds(k6) else 0, "tasks/sec", attribs=before,
                       description=f"{load_text} The result is the rate of the created tasks.", **common, **STEADY_RATE)
        yield ptResult(*latency, ms(k6, "te_create_duration"), "ms, p95", less_better=True,
                       attribs={**before, **details(k6, "te_create_duration")},
                       description=f"{load_text} The result is the time of one request that creates a task.", **common,
                       **STEADY_LATENCY)
        cancelled = k6.get("te_cancelled")
        yield ptResult(*cancel, ms(k6, "te_cancel_duration"), "ms, p95", less_better=True,
                       attribs={**before, **details(k6, "te_cancel_duration"), "cancelled_tasks": cancelled},
                       description=f"{load_text} The result is the time of one request that cancels a queued task.",
                       **{**common, "loops": cancelled}, **STEADY_LATENCY)


class Process(Probe):
    """Workers do the work for the tasks of the round, step by step with more workers.

    A worker of a tenant claims one task, starts it, and then does what the task says: 95% are completed, 1% stay
    running, 1% wait for a timer, and 1% fail. Every kind of request has its own latency chart."""

    name = "process"
    # The whole work for one task
    TEST = "process a task"
    # The requests of a worker: (name in process.js, name of the test)
    REQUESTS = [
        ("claim", "claim a task"), ("start", "start a task"), ("progress", "report progress"),
        ("complete", "complete a task"), ("fail", "report a failed task"), ("wait", "let a task wait"),
        ("heartbeat", "send a heartbeat"),
    ]
    # What the tasks of each fate become in the database
    STATES = {"done": "completed", "running": "running", "waiting": "waiting", "failed": "failed"}

    def probe(self, options, size, load):
        # `size` is the volume after the create test of this round
        first, tasks = parts(options, size - options.batch)[load.clients]
        charts = [self.chart(load, self.TEST, "rate"), self.chart(load, self.TEST, "latency"),
                  *(self.chart(load, title, "latency") for _, title in self.REQUESTS)]
        yield ptStep(self.step_name(load, self.TEST), partial(self.measure, size, load.clients, first, tasks, charts), charts,
                     self.load_text(), **expecting(scaling=SCALING))

    def load_text(self) -> str:
        return (
            "All workers together do the work for a part of the new tasks. For each task, a worker of its tenant "
            "claims one task of this tenant and starts it. Then it completes the task with a progress report before "
            "(95% of the tasks), leaves it running after one heartbeat (1%), lets it wait for a timer (1%), or reports "
            "an error (1%). The other 2% are cancelled or scheduled, and no worker claims them."
        )

    def measure(self, size, workers, first, tasks, charts):
        before = database.size()
        k6 = load.run(
            "process.js", f"process-{workers}", {"test": "process", "workers": workers, "size": size},
            url=stack.server_url, workers=workers, first=first, tasks=tasks,
        )
        after = database.states()
        finished = {fate: k6.get(f"te_{fate}") for fate in self.STATES}
        # Every task that a worker finished must be in the right state
        moved = sum(abs(after[state] - before.get(f"db_{state}", 0) - finished[fate]) for fate, state in self.STATES.items())
        errors = moved + k6.get("te_lost_tasks") + k6.get("te_failed_requests")
        done = sum(finished.values())
        common = {"errors": errors, "cmdline": k6.cmdline, **times(k6)}
        attribs = {**before, **{f"{fate}_tasks": count for fate, count in finished.items()},
                   "empty_claims": k6.get("te_empty_claims")}
        load_text = self.load_text()
        rate, whole, *requests = charts
        yield ptResult(*rate, round(done / seconds(k6), 1) if seconds(k6) else 0, "tasks/sec", loops=done, attribs=attribs,
                       description=f"{load_text} The result is the rate of the tasks that the workers finished.", **common,
                       **STEADY_RATE)
        yield ptResult(*whole, ms(k6, "te_task_duration"), "ms, p95", less_better=True, loops=done,
                       attribs={**attribs, **details(k6, "te_task_duration")},
                       description=f"{load_text} The result is the time of all requests of a worker for one task.", **common,
                       **STEADY_LATENCY)
        for (request, title), chart in zip(self.REQUESTS, requests):
            metric = f"te_{request}_duration"
            yield ptResult(*chart, ms(k6, metric), "ms, p95", less_better=True, loops=k6.get(metric, "count") or 0,
                           attribs={**attribs, **details(k6, metric)},
                           description=f"{load_text} The result is the time of one request: {title}.", **common, **STEADY_LATENCY)


class Connections(Probe):
    """A part of all tenants is connected at the same time, and each of them runs one task. The load is progressive: with
    more tenants in the database, more of them are connected.

    Every tenant has one client with one connection. All clients do the same stage at the same moment, without a slow
    start: they connect, wait for work, get a task while they wait, create a task, claim it, report progress, send a
    heartbeat, and complete the task. A stage begins when every client has ended the one before, and all stages use the
    connections of the first one. At the end all clients disconnect."""

    name = "connections"
    load = ProgressiveLoad("tenants")
    CONNECT = "connect a tenant"
    # The stages after the first one: (stage, name of the test, what one client does)
    STAGES = [
        ("wait", "wait for a task", "asks for work 3 times. There is none, so each request waits 5 seconds for a task, and "
                                    "then gets an empty answer"),
        ("deliver", "deliver a task to a waiting client", "waits for a task. Then the suite creates one task for each of them"),
        ("finish", "end a delivered task", "starts and completes the task that it got"),
        ("create", "create a task", "creates one task"),
        ("claim", "claim a task", "claims its task"),
        ("progress", "report progress", "reports the progress of its task one time"),
        ("heartbeat", "send a heartbeat", "sends one heartbeat for its running task"),
        ("complete", "complete a task", "completes its task"),
    ]

    # How the charts of a stage should change when more tenants connect: (rate, latency). All clients begin together, so the last
    # one waits for all others, and the latency grows with their number. The rate of the shortest stages depends on the waves
    # of the clients that come back after 1 second, so it has no simple shape. `wait` has none at all: the server holds
    # up to 10,000 claims, and works in another way with more clients. See README.md
    GROWTH = {
        "wait": ({}, {}),
        "deliver": ({**STEADY_RATE, "threshold": 30}, GROWING_LATENCY),
        "finish": ({}, GROWING_LATENCY),
        "create": ({}, GROWING_LATENCY),
        "claim": (STEADY_RATE, GROWING_LATENCY),
        "progress": ({}, GROWING_LATENCY),
        "heartbeat": ({}, GROWING_LATENCY),
        "complete": ({}, GROWING_LATENCY),
    }

    # The PRD, `nfr-idle-scale`. It says it for three engine nodes, and this suite has one, so it is a hard goal here
    HOLD = holding(10_000, because="the PRD: the engine serves 10,000 workers that check in for work")

    # The connections that create the tasks for the waiting clients, in all runners together
    CREATORS = 64

    def __init__(self):
        self.runners = None
        self._completed = 0

    def probe(self, options, size, load):
        charts = [self.chart(load, self.CONNECT, what) for what in ("open connections", "failed connections", "latency")]
        yield ptStep(self.step_name(load, self.CONNECT), partial(self.connect, options, size, load, charts), charts,
                     self.connect_text(load), **expecting(connections=self.HOLD))
        for stage, test, what in self.STAGES:
            charts = [self.chart(load, test, "rate"), self.chart(load, test, "latency")]
            yield ptStep(self.step_name(load, test), partial(self.measure, options, load, stage, what, charts), charts,
                         # The next stage begins as soon as all clients have ended the one before
                         self.stage_text(load, what), pause=0)

    @staticmethod
    def connect_text(load: Load) -> str:
        return (
            f"{load.clients} tenants connect at the same moment. Each has one client. A client is connected when the server "
            "has answered one small request on the new connection. A client that fails tries again.")

    @staticmethod
    def stage_text(load: Load, what: str) -> str:
        return (
            f"{load.clients} tenants are connected. All of them begin at the same moment, and each {what}, on the connection "
            "that it has. A client that the server refuses for a moment (429) comes back after the time that the server says.")

    def connect(self, options, size, load, charts):
        before = database.size()
        self._completed = before.get("db_completed", 0)
        self.runners = runners.Runners(
            stack, load.clients, step=size // load.clients, most=options.connections_per_runner,
            # New tasks in every round, and for every percent
            settings=world.for_clients(f"c{suite.run_id}-{size}-{load.percent:g}", options.input_size))
        numbers = self.runners.run("connect", options.stage_timeout)
        description = self.connect_text(load)
        # A connection that was open and is lost again is a failure too
        failed = max(numbers.failed, load.clients - numbers.connected)
        found = {name.replace("request_", "tcp_connect_"): value for name, value in numbers.attribs().items()}
        common = {"errors": failed, "loops": load.clients, "begin": numbers.begin, "end": numbers.end,
                  "attribs": {**before, "client_runners": len(self.runners), **found}}
        opened, failures, latency = charts
        yield ptResult(*opened, numbers.connected, "connections",
                       description=f"{description} The result is the number of open connections after that.",
                       # A part of all tenants, so the line is exact when nobody fails
                       expected="linear-growing", threshold=5, **common)
        yield ptResult(*failures, failed, "failures", less_better=True,
                       description=f"{description} The result is the number of failed tries to connect, and of clients that "
                                   "are not connected in the end.", expected="zero", **common)
        # Nothing is expected here: some rounds have clients that try again after 1 second, and the others don't
        yield ptResult(*latency, found["p95"], "ms, p95", less_better=True,
                       description=f"{description} The result is the time until a client is connected.", **common)
        self.log_errors()

    def measure(self, options, load, stage, what, charts):
        errors, attribs = 0, {}
        if stage == "progress":
            # Only a task that runs has progress
            start = self.runners.run("start", options.stage_timeout)
            errors, attribs = start.failed, {"start_p95": start.attribs()["p95"], "start_failures": start.failed}
        settings = {}
        if stage == "deliver":
            # All clients must wait before the first task comes. The server takes about 5,000 claims in a second
            settings = {"lead_ms": 2000 + load.clients // 5, "creators": max(self.CREATORS // len(self.runners), 1)}
        creating = len(self.runners)
        numbers = self.runners.run(stage, options.stage_timeout, **settings)
        self.log_errors()
        if stage == "deliver":
            attribs = {"creators": settings["creators"] * creating}
        if stage == "finish":
            # The tasks of the stage before. The stage `complete` counts all completed tasks
            self._completed += numbers.done
        if stage == "complete":
            self.runners.run("disconnect", options.stage_timeout)
            self.runners.stop()
            attribs = database.size()
            # Every task that a client completed must be completed in the database
            errors = abs(attribs.get("db_completed", 0) - self._completed - numbers.done)
        else:
            attribs = {**database.known, **attribs}
        found = numbers.attribs()
        if stage in ("wait", "deliver"):
            # The time of the whole stage is mostly the wait that we want, so only the times of the requests say something
            found = {name: value for name, value in found.items() if not name.startswith("request_")} | {
                name: found[f"request_{name}"] for name in runners.PERCENTILES}
        common = {"errors": errors + numbers.failed, "loops": numbers.done, "begin": numbers.begin, "end": numbers.end,
                  "attribs": {**attribs, "connections": numbers.connected, **found}}
        description = self.stage_text(load, what)
        rate, latency = charts
        rate_growth, latency_growth = self.GROWTH[stage]
        if stage == "wait":
            common["loops"] = len(numbers.request)
            common["attribs"]["answers_not_held"] = len(numbers.request) - numbers.held
            yield ptResult(*rate, numbers.request_rate, f"{UNITS[stage]}/sec", **common, description=(
                f"{description} The server holds only a part of the clients (`claim_parked_max`). The others get an empty "
                "answer at once, and come back after the time that the server says. The result is the number of answers in a "
                "second. When the server keeps up, it is about a fifth of the number of clients."))
            yield ptResult(*latency, found["p95"], "ms, p95", less_better=True, **common, description=(
                f"{description} The result is the time that the server adds: the time of a request without the 5 seconds that "
                "the client wanted to wait. For a client that the server did not hold, it is the whole time of the request."))
            return
        if stage == "deliver":
            common["attribs"]["answers_not_held"] = numbers.empty - numbers.held
            description += (f" It uses about {self.CREATORS} other connections for it, and creates the tasks as fast as the server "
                            "takes them. The server holds only a part of the waiting clients (`claim_parked_max`). The others "
                            "come back after some seconds, and get their task only then.")
            yield ptResult(*rate, numbers.rate, f"{UNITS[stage]}/sec", **common, **rate_growth, description=(
                f"{description} The result is the number of tasks, divided by the time from the first create request until the "
                "last client has its task."))
            yield ptResult(*latency, found["p95"], "ms, p95", less_better=True, **common, **latency_growth, description=(
                f"{description} The result is the time from the request that creates a task until the waiting client has it."))
            return
        yield ptResult(*rate, numbers.rate, f"{UNITS[stage]}/sec", **common, **rate_growth, description=(
            f"{description} The result is the number of clients that did it, divided by the time from the first request until "
            "the last answer."))
        yield ptResult(*latency, found["p95"], "ms, p95", less_better=True, **common, **latency_growth, description=(
            f"{description} The result is the time from the start of the stage until the client has done it, with all its "
            "tries and pauses. `request_p95` is the time of the one request that did it."))

    def log_errors(self) -> None:
        file = suite.work / "logs/clients.log"
        file.parent.mkdir(exist_ok=True)
        if self.runners.save_log(file):
            suite.addLog(file, description="The first errors of the connected clients")


# What the stages of the connections test count
UNITS = {"wait": "claims", "deliver": "tasks", "finish": "tasks", "create": "tasks", "claim": "claims", "progress": "reports", "heartbeat": "heartbeats",
         "complete": "tasks"}


@dataclass
class Read(Probe):
    """Reads for tenants of one size, step by step with more workers. Each step gives the rate and the latency."""

    title: str
    kind: str
    who: str  # a size of tenants, or "partner"
    query: dict = None
    pages: int = 1
    # Fewer items in an answer are an error
    least: int = 0
    # What the request does
    request: str = ""
    # The sizes of tenants for which the server reads more rows when the volume grows. For the others, the work of a
    # request is the same at every volume
    growing: tuple = ()

    @property
    def name(self) -> str:
        return f"read-{self.kind}"

    @property
    def scope(self) -> str:
        return "all tenants of a partner" if self.who == "partner" else f"{self.who} tenant"

    @property
    def tag(self) -> str:
        return f"{self.title}, {self.scope}"

    def probe(self, options, size, load):
        charts = [self.chart(load, self.tag, "rate"), self.chart(load, self.tag, "latency")]
        yield ptStep(self.step_name(load, self.tag), partial(self.measure, options, size, load.clients, charts), charts,
                     self.description(size, load.clients),
                     # More workers do the same. The step before has left no work behind
                     pause=None if load.clients == options.workers[0] else options.short_pause,
                     # A read that does the same work at every volume is served from the memory of the database
                     **expecting(*(() if self.who in self.growing else (FROM_MEMORY,)), NO_TEMP_FILES, scaling=SCALING))

    def description(self, size: int, workers: int) -> str:
        who = "One worker sends" if workers == 1 else f"{workers} workers send at the same time"
        if self.who == "partner":
            whom = (f"as an administrator of a partner, who reaches the tasks of the first {world.PARTNER_TENANTS} tenants, "
                    "with all busy ones")
        else:
            whom = (f"for {world.PROBES} {self.who} tenants, one after another. Such a tenant has about "
                    f"{world.tasks_of_tenant(self.who, size)} tasks now")
        return f"{who} this request again and again, {whom}. {self.request}"

    def measure(self, options, size, workers, charts):
        slug = "".join(c if c.isalnum() else "-" for c in self.tag.lower())
        who = {"token": world.ADMIN_TOKEN} if self.who == "partner" else {"tenants": json.dumps(world.PROBE_TENANTS[self.who])}
        k6 = load.run(
            "read.js", f"read-{workers}-{slug}", {"test": self.tag, "workers": workers, "size": size},
            url=stack.server_url, kind=self.kind, query=urlencode(self.query or {}), pages=self.pages, least=self.least,
            workers=workers, duration=options.probe_duration, loops=options.probe_loops, input_size=options.input_size,
            # The first tasks of a tenant have other fates than the tasks of a round
            seed=int(self.kind == "replay"), **who,
        )
        reads = k6.get("te_read_duration", "count") or 0
        # Without a single good answer there is no result
        errors = k6.get("te_failed_requests") + k6.get("te_wrong_answers") + (not reads)
        attribs = {**database.known, **details(k6, "te_read_duration"),
                   "items_p50": round(k6.get("te_items", "p(50)") or 0), "items_max": round(k6.get("te_items", "max") or 0)}
        common = {"loops": reads, "errors": errors, "attribs": attribs, "cmdline": k6.cmdline, **times(k6)}
        description = self.description(size, workers)
        rate, latency = charts
        growing = self.who in self.growing
        yield ptResult(*rate, round(reads / seconds(k6), 1) if seconds(k6) else 0, "requests/sec",
                       description=f"{description} The result is the number of answers of all workers in a second.", **common,
                       # A rate that falls like 1 / X has no shape that PerfTracker knows. The latency shows the same
                       **({} if growing else STEADY_RATE))
        yield ptResult(*latency, ms(k6, "te_read_duration"), "ms, p95", less_better=True,
                       description=f"{description} The result is the time of one read.", **common,
                       **(GROWING_LATENCY if growing else STEADY_LATENCY))


@dataclass
class Claim(Probe):
    """Workers ask for work that they cannot get, and do not wait. Each step gives the rate and the latency."""

    title: str
    kind: str
    first: int
    count: int
    # Who claims, and what the engine does then
    request: str

    @property
    def name(self) -> str:
        return f"claim-{self.kind}"

    @property
    def scope(self) -> str:
        """Whose queue it is, if the title says it: "one tenant" or "1K tenants"."""
        *_, last = self.title.split(", ")
        return last if "tenant" in last and last != self.title else ""

    def probe(self, options, size, load):
        charts = [self.chart(load, self.title, "rate"), self.chart(load, self.title, "latency")]
        yield ptStep(self.step_name(load, self.title), partial(self.measure, options, size, load.clients, charts), charts,
                     self.description(load.clients),
                     # More workers do the same. The step before has left no work behind
                     pause=None if load.clients == options.workers[0] else options.short_pause, **expecting(scaling=SCALING))

    def description(self, workers: int) -> str:
        who = "One worker asks" if workers == 1 else f"{workers} workers ask at the same time"
        return f"{who} for one task again and again, and does not wait for it. {self.request}"

    def measure(self, options, size, workers, charts):
        slug = "".join(c if c.isalnum() else "-" for c in self.title.lower())
        k6 = load.run(
            "claim.js", f"claim-{workers}-{slug}", {"test": self.title, "workers": workers, "size": size},
            url=stack.server_url, kind=self.kind, tenant_first=self.first, tenant_count=self.count, workers=workers,
            duration=options.probe_duration, loops=options.probe_loops,
        )
        claims = k6.get("te_claim_duration", "count") or 0
        errors = k6.get("te_failed_requests") + k6.get("te_wrong_answers") + (not claims)
        attribs = {**database.known, **details(k6, "te_claim_duration"),
                   "answers_with_retry_after": k6.get("te_retry_after")}
        common = {"loops": claims, "errors": errors, "attribs": attribs, "cmdline": k6.cmdline, **times(k6)}
        description = self.description(workers)
        rate, latency = charts
        yield ptResult(*rate, round(claims / seconds(k6), 1) if seconds(k6) else 0, "claims/sec",
                       description=f"{description} The result is the number of answers of all workers in a second.", **common,
                       **STEADY_RATE)
        yield ptResult(*latency, ms(k6, "te_claim_duration"), "ms, p95", less_better=True,
                       description=f"{description} The result is the time of one claim.", **common, **STEADY_LATENCY)


class Lateness(Probe):
    """How late a scheduled task starts, step by step with more workers."""

    name = "timer"
    TEST = "start a scheduled task"
    DELAY = 1000

    def probe(self, options, size, load):
        charts = [self.chart(load, self.TEST, "latency")]
        yield ptStep(self.step_name(load, self.TEST), partial(self.measure, options, size, load.clients, charts), charts,
                     self.description(load.clients))

    def description(self, workers: int) -> str:
        who = "One worker creates" if workers == 1 else f"{workers} workers create at the same time"
        return (
            f"{who} a task that must start in {self.DELAY} ms, waits for it with a long-poll claim, and completes it, "
            "again and again. The result is the time from the planned start of a task until the answer of the claim that "
            "returns it. All timers of the engine are in one table, with the timers of the tasks that run, wait, or are "
            "scheduled."
        )

    def measure(self, options, size, workers, charts):
        k6 = load.run(
            "timer.js", f"timer-{workers}", {"test": "timer", "workers": workers, "size": size},
            url=stack.server_url, source=f"timer-{suite.run_id}-{size}-{workers}", delay=self.DELAY, workers=workers,
            tenants=json.dumps(world.PROBE_TENANTS["medium"]),
            # A task needs more than a second, so a short test has too few of them
            duration=max(options.probe_duration, 10), loops=options.probe_loops,
        )
        tasks = k6.get("te_lateness", "count") or 0
        errors = k6.get("te_failed_requests") + k6.get("te_lost_tasks") + k6.get("te_early_starts") + (not tasks)
        yield ptResult(
            *charts[0], ms(k6, "te_lateness"), "ms, p95", less_better=True, loops=tasks, errors=errors,
            attribs={**database.known, **details(k6, "te_lateness")}, description=self.description(workers),
            cmdline=k6.cmdline, **times(k6), **STEADY_LATENCY,
        )


def read_tests() -> list:
    state = "$filter"
    export = world.type_id("export")
    page = {"limit": world.PAGE}
    kinds = [
        dict(title="get a task", kind="task", least=1, request="The request gets one of the 50 latest tasks of the tenant."),
        dict(title="get the history of a task", kind="events", least=1,
             request="The request gets the history of one of the 50 latest tasks of the tenant."),
        dict(title="search the 50 latest tasks", kind="search", query=page, least=world.PAGE,
             request="The request gets the 50 latest tasks of the tenant."),
        dict(title="search running tasks", kind="search", query={**page, state: "state eq 'running'"}, least=1,
             growing=("large",),  # until the page is full, at about 750,000 tenants
             request="The request gets the 50 latest running tasks of the tenant. 1% of the tasks are running."),
        dict(title="search failed tasks", kind="search", query={**page, state: "state eq 'failed'"}, least=1, growing=("large",),
             request="The request gets the 50 latest failed tasks of the tenant. 1% of the tasks are failed."),
        dict(title="search completed tasks of one type", kind="search", least=1,
             query={**page, state: f"state eq 'completed' and type eq '{export}'", "$orderby": "terminal_at desc"},
             request="The request gets the 50 tasks of one type that were completed last. 60% of the tasks have this type."),
        dict(title="search 5 pages", kind="search", query=page, pages=5, least=world.PAGE,
             growing=("medium",),  # until such a tenant has 250 tasks, at about 560,000 tenants
             request="One read gets the 250 latest tasks of the tenant, page after page, with 5 requests."),
        dict(title="count the tasks", kind="count", least=world.SEED, growing=("medium", "large"),
             request="The request counts the tasks of the tenant. The engine counts up to 10,000."),
        dict(title="create a task again", kind="replay", least=1,
             request="The request creates a task again, with the idempotency key and the content of an existing task. "
                   "The engine must find the existing task, and create nothing."),
    ]
    tests = [Read(who=size, **kind) for kind in kinds for size in world.SIZES]
    # The filter of such a request names every tenant that the caller reaches
    many = f"of all {world.PARTNER_TENANTS} tenants of the partner"
    tests += [
        Read("search the 50 latest tasks", "search", "partner", page, least=world.PAGE,
             request=f"The request gets the 50 latest tasks {many}."),
        Read("count the tasks", "count", "partner", least=world.SEED,
             request=f"The request counts the tasks {many}. The engine counts up to 10,000."),
    ]
    return tests


def claim_tests() -> list:
    small = world.FIRST_TENANTS["small"]
    return [
        Claim("claim from an empty queue, one tenant", "idle", world.PROBE_TENANTS["large"][0], 1,
              "All workers belong to one tenant, and no task of this tenant is queued. The engine remembers this for a "
              "moment, so most answers come from its memory."),
        Claim("claim from an empty queue, 1K tenants", "idle", small + world.PROBES, 1000,
              "The workers belong to 1,000 tenants, and no task of them is queued. The engine remembers the answer for "
              "each tenant alone, so it asks the database much more often."),
        Claim("claim from a queue at its limit", "blocked", world.PROBE_TENANTS["large"][0], 1,
              f"The queue lets {world.LIMIT} tasks run at the same time, {world.LIMIT} run, and {world.LIMIT} more are "
              "queued. The answer is 429."),
    ]


TESTS = [Create(), Process(), Connections(), *claim_tests(), Lateness(), *read_tests()]


def create_first_tasks(options):
    """The tenants of the read tests get their first tasks, and the limited queue gets its tasks."""
    for script in ("create.js", "process.js"):
        k6 = load.run(script, f"seed-{script[:-3]}", {"test": "seed"}, url=stack.server_url, source="seed", seed=1,
                      workers=8, first=0, tasks=world.SEED_TASKS, input_size=options.input_size)
        if k6.get("te_failed_requests") or k6.get("te_lost_tasks") or k6.get("te_wrong_answers"):
            raise RuntimeError(f"the first tasks are not ready, see {suite.work / 'k6'}/seed-{script[:-3]}.log")
    if database.count() != world.SEED_TASKS:
        raise RuntimeError(f"only {database.count()} of the first {world.SEED_TASKS} tasks are stored")
    k6 = load.run("limited.js", "seed-limited", {"test": "seed"}, url=stack.server_url, limit=world.LIMIT,
                  tenant=world.PROBE_TENANTS["large"][0])
    if k6.get("te_failed_requests") or k6.get("te_running") != world.LIMIT:
        raise RuntimeError(f"the limited queue is not ready, see {suite.work / 'k6'}/seed-limited.log")


if __name__ == "__main__":
    options = suite.parse()
    words = [word.strip().lower() for word in options.only.split(",") if word.strip()]
    if words:
        TESTS = [test for test in TESTS if any(test.name.startswith(word) for word in words)]
        if not any(test.grows(options) > 0 for test in TESTS):
            suite.parser.error("--only must keep the create test: without it, the volume does not grow")
    if options.batch < world.MIN_BATCH:
        suite.parser.error(f"--batch must be at least {world.MIN_BATCH}: the first round creates the tenants of the read tests")
    if options.target > world.MAX_TENANTS:
        suite.parser.error(f"--target must be at most {world.MAX_TENANTS}, the number of tenants that the server knows")
    with suite.server(world.configure) as stack:
        if not options.skip_build and any(test.name == Connections.name for test in TESTS):
            runners.build()
        (suite.work / "k6/world.json").write_text(json.dumps(world.for_k6()))
        load = suite.k6()
        database = Tasks(stack.connect("task_engine"))
        suite.describe_gear(
            storage=database.version(), tasks_per_tenant=world.TASKS_PER_TENANT, busy_tenants=sum(world.BUSY.values()),
            task_types=len(world.TYPES), input_size=options.input_size,
            fates=", ".join(f"{name} {share:.0%}" for name, share in world.FATES.items()),
        )
        # The first tasks of the tenants of the read tests, see README.md
        extra = world.SEED_TASKS + 2 * world.LIMIT
        if options.existing_db:
            if database.count() < extra:
                raise RuntimeError(f"the database has only {database.count()} tasks, not even the first {extra}. Use --new-db")
        else:
            create_first_tasks(options)
        database.size()
        code = suite.run(TESTS, start=suite.start_volume(database.tenants()), volume=database.volume)
    sys.exit(code)
