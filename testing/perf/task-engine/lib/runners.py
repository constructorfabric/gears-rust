"""Many tenants that are connected at the same time. See `clients/src/main.rs`.

The clients run in several containers, the client runners: one IP address has only about 60,000 ports for one server. The
suite tells all runners to begin a stage at the same moment, waits until every client has ended it, and adds their numbers.
"""

import logging
import math
import subprocess
import time
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

import requests
from perfkit.stack import Stack, log_command

FOLDER = Path(__file__).resolve().parents[1] / "clients"
IMAGE = "gears-perf-client-runner:task-engine"
CONTROL_PORT = 9000
# The limits of one runner, like the ones of k6 in `perfkit/stack/profiles.yaml`: the client is not what we test
CPUS, MEMORY_GB = 2, 1


@dataclass
class Numbers:
    """What all clients did in one stage."""

    clients: int
    # Unix time of the first request and of the last good answer
    begin: float = 0
    end: float = 0
    # Connections that are open after the stage
    connected: int = 0
    # Clients that did not end the stage in time, and clients that could not begin it, because an earlier stage failed
    late: int = 0
    skipped: int = 0
    # Requests that the server refused for a moment (429), and claims without a task. The clients tried again
    refused: int = 0
    empty: int = 0
    # Claims that the server held for the whole time that the client asked for
    held: int = 0
    errors: Counter = field(default_factory=Counter)
    # In ms, sorted. The time from the start of the stage, and the time of the one request that did the work. In the stage
    # `wait`, a client has several requests, and their time is without the wait that the client asked for
    whole: list = field(default_factory=list)
    request: list = field(default_factory=list)

    @property
    def done(self) -> int:
        """Clients that did the work of the stage."""
        return len(self.whole)

    @property
    def failed(self) -> int:
        """Failed requests, and clients that did not do the work of the stage at all."""
        return self.errors.total() + self.clients - self.done

    @property
    def rate(self) -> float:
        return round(self.done / max(self.end - self.begin, 0.001), 1) if self.done else 0

    @property
    def request_rate(self) -> float:
        """Good requests in a second. The same as `rate`, if a client has only one."""
        return round(len(self.request) / max(self.end - self.begin, 0.001), 1) if self.request else 0

    def attribs(self) -> dict:
        found = {name: percentile(self.whole, share) for name, share in PERCENTILES.items()}
        found |= {f"request_{name}": percentile(self.request, share) for name, share in PERCENTILES.items()}
        found |= {"clients": self.clients, "clients_done": self.done}
        counts = {"clients_late": self.late, "clients_skipped": self.skipped, "refused_requests": self.refused,
                  "empty_claims": self.empty, "held_claims": self.held, **{f"error_{kind}": count for kind, count in sorted(self.errors.items())}}
        return found | {name: count for name, count in counts.items() if count}


PERCENTILES = {"p50": 0.5, "p95": 0.95, "p99": 0.99, "max": 1}


def percentile(times: list, share: float) -> float:
    """`times` are sorted. 0 if there are none."""
    return round(times[max(math.ceil(len(times) * share) - 1, 0)], 1) if times else 0


def _docker(*args) -> str:
    log_command(["docker", *args])
    done = subprocess.run(["docker", *args], capture_output=True, text=True)
    if done.returncode:
        raise RuntimeError(f"docker {' '.join(args)}\n{done.stderr[-2000:]}")
    return done.stdout.strip()


def build() -> None:
    logging.info("building the client runner")
    command = ["docker", "build", "-q", "-t", IMAGE, str(FOLDER)]
    log_command(command)
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL)


class Runners:
    """The runners of one round. `clients` is the number of all clients, `most` the highest number in one container.

    `settings` are options of `te-clients`. Client `i` is a user of tenant `1 + i * step`."""

    def __init__(self, stack: Stack, clients: int, step: int, most: int, settings: dict):
        self.clients = clients
        self._http = requests.Session()
        self._names, self._urls = [], []
        count = math.ceil(clients / most)
        for number in range(count):
            # Equal parts, so that all runners have the same load
            first, end = clients * number // count, clients * (number + 1) // count
            name = stack.container(f"clients_{number + 1:02}")
            options = {**settings, "server": stack.server_url.removeprefix("http://"), "first-tenant": 1 + first * step,
                       "step": step, "count": end - first}
            _docker(
                "run", "-d", "--name", name, "--label", stack.label, "--network", f"{stack.project}_default",
                "--cpus", str(CPUS), "--memory", f"{MEMORY_GB}g", "--ulimit", "nofile=262144:262144",
                "--sysctl", "net.ipv4.ip_local_port_range=1024 65535", "-p", f"127.0.0.1::{CONTROL_PORT}", IMAGE,
                *(str(word) for option, value in options.items() for word in (f"--{option}", value)),
            )
            self._names.append(name)
            self._urls.append("http://" + _docker("port", name, str(CONTROL_PORT)).splitlines()[0])
        deadline = time.monotonic() + 30
        for name, url in zip(self._names, self._urls):
            while True:
                try:
                    self._http.get(f"{url}/connect/ended", timeout=2).raise_for_status()
                    break
                except requests.RequestException as error:
                    if time.monotonic() > deadline:
                        raise RuntimeError(f"{name} does not answer: {error}\n{self._log(name)}") from None
                    time.sleep(0.1)

    def __len__(self) -> int:
        return len(self._names)

    def run(self, stage: str, timeout: float, **settings) -> Numbers:
        """All clients do the work of the stage, and begin at the same moment. It ends after `timeout` seconds.

        `settings` are more numbers for the runners: the stage `deliver` has some."""
        # The delay is for the requests to all runners. The clock of the Docker machine can differ, so it is not a moment
        start = time.monotonic() + 0.2
        for url in self._urls:
            delay = max(start - time.monotonic(), 0)
            self._http.post(f"{url}/{stage}", timeout=10, json={
                "delay_ms": round(delay * 1000), "timeout_secs": math.ceil(timeout), **settings}).raise_for_status()
        next_report = start + 10
        while (ended := sum(self._get(f"{stage}/ended", "ended"))) < self.clients:
            now = time.monotonic()
            if now > start + timeout + 30:
                raise RuntimeError(f"the runners did not end the stage '{stage}', {ended} of {self.clients} clients did")
            if now > next_report:
                next_report = now + 10
                logging.info("  %s: %d of %d clients after %d s", stage, ended, self.clients, now - start)
            time.sleep(0.1)
        total = Numbers(self.clients)
        for one in self._get(stage):
            total.begin = min(total.begin or one["begin_us"] / 1e6, one["begin_us"] / 1e6)
            total.end = max(total.end, one["end_us"] / 1e6)
            for name in ("connected", "late", "skipped", "refused", "empty", "held"):
                setattr(total, name, getattr(total, name) + one[name])
            total.errors.update(one["errors"])
            total.whole += (time_us / 1000 for time_us in one["whole_us"])
            total.request += (time_us / 1000 for time_us in one["request_us"])
        total.whole.sort()
        total.request.sort()
        # Without a single good answer there is no last one
        total.end = max(total.end, total.begin)
        return total

    def _get(self, path: str, key: str = "") -> list:
        answers = []
        for name, url in zip(self._names, self._urls):
            try:
                answers.append(self._http.get(f"{url}/{path}", timeout=30).json())
            except requests.RequestException as error:
                raise RuntimeError(f"{name} does not answer: {error}\n{self._log(name)}") from None
        return [answer[key] for answer in answers] if key else answers

    @staticmethod
    def _log(name: str) -> str:
        done = subprocess.run(["docker", "logs", "--tail", "50", name], capture_output=True, text=True)
        return done.stdout + done.stderr

    def save_log(self, file: Path) -> bool:
        """Saves what the runners wrote: the first errors of each stage. Returns false if they wrote nothing."""
        logs = {name: self._log(name) for name in self._names}
        file.write_text("".join(f"=== {name}\n{log}" for name, log in logs.items() if log))
        return any(logs.values())

    def stop(self) -> None:
        if self._names:
            _docker("rm", "-f", *self._names)
        self._names, self._urls = [], []
