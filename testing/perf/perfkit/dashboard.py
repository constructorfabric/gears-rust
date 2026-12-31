"""The main Grafana dashboard of a suite: what limited the server, what it did, and the load of every container.

perftrackerlib builds it, see `perftrackerlib.metrics.dashboards`. The two rows here are the same for all gears. A suite can add
more rows, and hide the ones that it does not need, see `GearSuite`."""

import json
import re
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

from perftrackerlib.metrics.dashboards import ptChart, ptRow, runDashboard

RUN = 'run="$run"'
# The checks of the health are not a part of the load
SERVER_REQUESTS = f'__name__="http.server.request.duration_count",{RUN},http.route!~".*/(healthz|readyz)"'
# The server sends its metrics every 5 seconds
SERVER_INTERVAL = "15s"

# The number of errors in the log of the server, one sample for each second that has some. `GearSuite` sends it after every step
LOG_ERRORS = "perf_log_errors"
# The same rules as in PerfTracker, which counts the errors of a job: the first level in the line decides
LEVEL = re.compile(rb"\b(FATAL|CRITICAL|PANIC|ERROR|WARNING|WARN)\b", re.IGNORECASE)
# A quick check: a log can have millions of warnings
MAYBE = re.compile(rb"(?i:FATAL|CRITICAL|PANIC|ERROR)")
COLOR = re.compile(rb"\x1b\[[0-9;]*m")
TIME = re.compile(rb"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d")

# A kind of requests has the same color in the charts of the requests and of the response time
COLORS = ("green", "yellow", "blue", "orange", "red", "purple", "super-light-blue", "dark-green", "dark-orange",
          "super-light-red", "dark-purple", "super-light-green", "dark-blue", "super-light-orange")


def requests_per_second(requests: dict) -> str:
    """`requests` gives the names to the routes: `{"claim": "POST /cf/task-engine/v1/tasks/claim"}`. Other routes keep theirs."""
    rate = f"sum(rate({{{SERVER_REQUESTS}}}[$__interval])) by (http.request.method, http.route)"
    query = f'label_join({rate}, "request", " ", "http.request.method", "http.route")'
    if requests:
        names = ", ".join(f"{json.dumps(route)}, {json.dumps(name)}" for name, route in requests.items())
        query = f'label_map({query}, "request", {names})'
    return f"sum({query}) by (request)"


def common_rows(requests: dict) -> list:
    """What the server did, and what the client saw. For every gear."""
    failed = f'sum(rate({{{SERVER_REQUESTS},http.response.status_code=~"5.."}}[$__interval])) or vector(0)'
    logged = f"sum(sum_over_time({LOG_ERRORS}{{{RUN}}}[$__interval])) * 1000 / $__interval_ms or vector(0)"
    latency = f"histogram_quantile(0.95, sum(last_over_time(k6_http_req_duration_bucket{{{RUN}}}[3s])) by (le, name))"
    sockets = f"sum(node_sockstat_TCP_inuse{{{RUN}}}) + (sum(node_sockstat_TCP6_inuse{{{RUN}}}) or vector(0))"
    active = f'sum({{__name__="http.server.active_requests",{RUN}}})'
    colors = dict(zip(requests, COLORS))
    return [
        ptRow("Requests and connections", [
            ptChart("Server requests/sec", {"{{request}}": requests_per_second(requests)}, "reqps",
                    "By the counters of the server, without the checks of its health", interval=SERVER_INTERVAL, colors=colors),
            ptChart("Server open connections", {"open TCP connections": sockets, "requests in progress": active}, "short",
                    "The TCP connections of the container of the server. The ones to the database are among them. A request in "
                    "progress can also wait, for example for an event or a task"),
        ]),
        ptRow("Errors and response time", [
            ptChart("Server errors/sec", {"answers 5xx": failed, "errors in the log": logged}, "short",
                    "The errors in the log are the lines with ERROR or worse during the steps. They come after the end of a step",
                    interval=SERVER_INTERVAL),
            ptChart("Client: response time, p95", {"{{name}}": latency}, "ms",
                    "By the clock of k6, with the time in the network", colors=colors),
        ]),
    ]


def main_dashboard(name: str, product: str, requests: dict, rows: list, hide: list, folder: Path) -> dict:
    """The dashboard of the suite `name`. The links at its top lead to the dashboards of the gear in `folder`."""
    own = [json.loads(file.read_text()) for file in sorted(folder.glob("*.json"))]
    return runDashboard(
        f"perf-run-{name}", f"Performance: {product}, whole run", rows=[*common_rows(requests), *rows], hide=hide,
        links={dashboard["title"]: dashboard["uid"] for dashboard in own}, titles={"server": "Gears server"},
    )


def count_log_errors(log: Path) -> dict:
    """{second: number of the lines with an error} of a log. A line without a time is a part of the error before it."""
    found = Counter()
    with log.open("rb") as lines:
        for line in lines:
            line = line[:1000]
            if not MAYBE.search(line):
                continue
            line = COLOR.sub(b"", line)[:400]
            level, moment = LEVEL.search(line), TIME.search(line[:80])
            if level and moment and not level[1].upper().startswith(b"WARN"):
                second = datetime.fromisoformat(moment[0].decode()).replace(tzinfo=timezone.utc)
                found[second] += 1
    return dict(found)
