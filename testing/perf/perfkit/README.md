# perfkit: growth suites

The common part of performance suites that ask one question: **what gets slower when the data grows?**

One run is one PerfTracker job. It repeats the whole list of tests, and every round adds one batch of data and one point to
every chart. It stops at the target size or at the time limit.

The page `Jobs` of PerfTracker shows if the suite is running, its progress in rounds and the remaining time. The estimate is rough
in the first round, because the tests take different time.

The loop is `ptGrowthSuite` of [perftracker-lib](https://github.com/perfguru87/perftracker-lib). `perfkit` has what is specific to
gears: it builds the server, starts it in containers with the same limits for all suites, and stops them after the run. The database
stays in a Docker volume: `--existing-db` continues with it, `--new-db` removes it, and without both a run stops if there is one.

## Write a suite

```python
from functools import partial

from perfkit import Filler, FixedLoad, GearSuite, Probe  # the first one, it checks the version of perftrackerlib
from perftrackerlib.growth import ptResult, ptStep, splitBatch
from lib import world

suite = GearSuite("my-gear", "My gear", HERE, features="my-gear,static-tenants,static-authn,otel",
                  databases=["types_registry", "event_broker", "event_log", "my_gear"],
                  unit="orders", batch=10_000, workers=[1, 8, 64], target=1_000_000,
                  quick={"batch": 1000, "target": 10_000})

class Create(Filler):                    # a fill test: it adds `--batch` orders
    def fill(self, options, size, load): # one call for each number of `--workers`. `size` is the volume before the test
        orders = splitBatch(options.batch, options.workers)[load.clients]
        charts = [self.chart(load, "create an order", "rate"), self.chart(load, "create an order", "latency")]
        yield ptStep(self.step_name(load, "create an order"), partial(self.measure, load.clients, orders, charts), charts)

    def measure(self, workers, orders, charts):
        k6 = client.run("create.js", f"create-{workers}", {"workers": workers}, url=stack.server_url, vus=workers, orders=orders)
        rate, latency = charts           # a chart is the group and the tag of a result
        common = {"cmdline": k6.cmdline, "begin": k6.begin, "end": k6.end}
        yield ptResult(*rate, k6.get("http_reqs", "rate"), "orders/sec", **common)
        yield ptResult(*latency, k6.get("http_req_duration", "p(95)"), "ms, p95", less_better=True, **common)

class Search(Probe):                     # a probe test: it adds no orders
    load = FixedLoad()                   # one step for each number of `--workers`

    def probe(self, options, size, load):
        charts = [self.chart(load, "search by customer", "latency")]
        yield ptStep(self.step_name(load, "search by customer"), partial(self.measure, options, load.clients, charts), charts)

    def measure(self, options, workers, charts):
        ...

options = suite.parse()
with suite.server(world.configure) as stack:
    client = suite.k6()
    suite.describe_gear(orders_per_request=1)
    code = suite.run([Create(), Search(), ...])
sys.exit(code)
```

- **`GearSuite`** is a `ptGrowthSuite`, so it has the command line, the loop, the upload, and the exit code. Add options of your
  gear with `suite.parser.add_option`. `features` are the Cargo features of the server, `databases` the databases to create.
  `client` is a Docker file for a k6 with extensions, `start_timeout` is for a server that starts slowly.
- **`Filler`** is a test that adds `--batch` items in a round, and **`Probe`** is a test that leaves the volume as it was. Both
  have `load`, which says how many clients work at the same time:
  - `FixedLoad()` is the same at every volume. The numbers come from `--workers`, or from the code: `FixedLoad(1, 64)`.
  - `ProgressiveLoad("tenants")` is a part of the volume, only for a probe. The percents come from `--load-percents`, or from
    the code: `ProgressiveLoad("tenants", 5)`. The option exists only with `GearSuite(..., load_percents=[5])`.
  - `fill()` and `probe()` get a `Load` with `clients`, `label`, and `percent`.
  - `chart(load, test, what)` makes the names of a result, for example `Probe, fixed load: get an order, latency, 8 workers`.
    `step_name(load, test)` makes the name of the step. All suites use the same
    [pattern for the names](../README.md#the-names-of-the-tests).
  - perfkit adds the load to the description and to the attributes of every result.
  - The [main README](../README.md#fixed-load-and-progressive-load) says when to use which one, and how to read the charts.
- **More client containers.** A suite can start its own, for more connections than k6 can open. Give them the label
  `stack.label` and the network `<stack.project>_default`. Then `suite.server()` removes them with the other containers, also
  after a run that was killed.
- **`suite.server()`** runs the server, PostgreSQL, and k6 in containers with the limits of a [profile](#the-profiles), and collects the metrics of all containers. After the
  block, it stops them, and attaches the log of the server to the job. The log is also updated after every round, so
  PerfTracker shows the server errors while the job is running.
- **The start is never silent.** The page of the job shows "Building the server", "Starting the containers", and
  "Starting the server" as the current step. The suite checks the server with longer and longer pauses. After 5 seconds it
  prints a warning every 10 seconds with the last warning of the server. After 60 seconds it stops if the log of the server
  says that it can't start, and does not wait for the whole `start_timeout`. Then the job is aborted with the reason, and
  has the log of the server.
- **The configuration of the server** is `stack/server.yaml`, then `config/server.yaml` of the suite with its gears, then
  `configure(gears)` for everything that is easier to generate: the tenants, the tokens, and the permissions.
- **`suite.k6()`** returns the `ptK6` of perftracker-lib, which runs k6 in the client container. It passes the arguments as
  environment variables, sends live metrics, and returns the summary.
- **`pt.js`** is its helper for the scripts, the suite copies it to them. Every script must have
  `export { handleSummary } from './pt.js';`. Do the load inside `measured()` or `repeat()`, see `audit-service/k6`.
- **`splitBatch`** divides a batch between the worker counts, in proportion to them or in equal parts. The sum is exactly the batch.
- **`ptStep`** is one measurement. The suite waits before each step, marks it in Grafana, and measures what the
  containers did during it. A step can return several results, for example a rate and a latency. `charts` are their groups and
  tags.
- **The pause before a step** is `--pause`, 2 seconds, so that the server and the database finish the work of the step before.
  A step can set another one: `ptStep(..., pause=options.short_pause)`, 0.5 seconds, if the step before it is of the same test and
  leaves no work behind. The first step of each test keeps the long pause, because the test before it can be any. The
  server sends its metrics every 5 seconds, so in Grafana the values of steps with a short pause can run into each other.
- **`begin` and `end`** are the times of the first request and the last answer, `datetime` or Unix time. `measured()` and
  `repeat()` of `pt.js` report them. By default, it is the time of the whole step.
- **`expected`** says how the values of a chart should change when the data grows, so that PerfTracker finds the bad charts
  itself. See [the expected growth](#the-expected-growth).
- **`description` and `cmdline`** of a `ptResult` say what the test does and how it was run. PerfTracker shows both next to the
  result. Use `k6.cmdline` for the command line: it has the parameters of the script, without tokens and long values.
- **`suite.describe_gear`** adds the environment to the job: the computer, the virtual machine of Docker if there is one, and
  the containers with their limits and the versions of PostgreSQL and k6. PerfTracker shows them as a tree. The node of the
  database has a file with all settings of PostgreSQL during the test.
- **The charts of the environment** need no code. The page of a job shows the CPU, the RAM, and the disk requests of every
  node, and the requests to the API with their 5xx answers and the errors of the server log. `GearSuite` selects them with
  `suite.env_charts`, a suite can set another list: `cpu`, `ram`, `disk`, `net`, `api`.
- **The log of the server** needs no code. The suite attaches it to the job at the start, after every round, and at the end,
  so PerfTracker shows the log and counts the server errors while the job is running.
- **The logs of every result** need no code too. After each step, the suite attaches what the server, PostgreSQL, and k6
  wrote during this step to its results. PerfTracker shows them in the sidebar of a result, as "Server logs" and
  "Client logs", and stores them for 90 days.
- **The order of the charts** in PerfTracker is the order of their groups, and inside a group the order of the steps. All
  charts of a group are together, also when one step gives results of several groups.
- **A step has errors** if a container reached its memory limit or stopped during it.
- A **fill test** adds data and returns the batch from `grows`. A test that deletes data returns a negative number. A **probe test** runs at the current volume and returns 0:
  get, search, update, delete. It must leave the volume as it was. The [main README](../README.md#the-main-idea-fill-tests-and-probe-tests-in-one-run)
  explains both.

The [audit suite](../audit-service/pt_suite_audit.py) and the [Event Broker suite](../event-broker/pt_suite_event_broker.py) are
complete examples.

## The expected growth

A suite can say which shape a chart should have. The page of the job then shows the allowed zone on the chart, marks the points
out of it, and lists such charts under the filter `Unexpected results`.

```python
class Search(Probe):
    load = FixedLoad()

    def probe(self, options, size, load):
        charts = [self.chart(load, "search by customer", "latency")]
        # The same load at every volume, so the latency should stay the same. Up to 10% of a difference is fine
        yield ptStep(self.step_name(load, "search by customer"), partial(self.measure, options, load.clients, charts), charts,
                     expected="flat", threshold=10)
```

| `expected` | The values of the chart | Use it for | Default `threshold` |
|------------|-------------------------|------------|---------------------|
| `flat` | Stay the same | Most tests with `FixedLoad` | 20% |
| `linear-growing` | Follow a line, `Y = k * X + c` where `k` is not negative | The open connections with `ProgressiveLoad` | 20% |
| `linear-stick` | Are flat in the beginning, then grow linearly | The latency with `ProgressiveLoad`, which grows after the saturation | 20% |
| `zero` | Are exactly 0 at every volume | Failures | None, it is always exact |
| `below-X` | Are X or less: `below-100` | A latency with a requirement | 0% |
| `above-X` | Are X or more: `above-500` | A rate with a requirement | 0% |

perfkit has the usual ones, for a result: `ptResult(*chart, value, "ms, p95", less_better=True, **STEADY_LATENCY)`.

| Name | The same as |
|------|-------------|
| `STEADY_RATE` | `expected="flat", threshold=20` |
| `STEADY_LATENCY` | `expected="flat", threshold=30`. A p95 changes more than a rate between equal runs |
| `GROWING_LATENCY` | `expected="linear-growing", threshold=30`, when the work of one request grows with the data |

- **Say what the test should do, not what the last run did.** A search that reads one page should be flat. If it is not, the red
  points are what you want to see.
- **`threshold`** is how far from the expected value a point can be, in percents of this value. Set it in the step if the default
  is too strict or too loose for the test.
- **Several charts in one step.** The values of `ptStep` are for all its results. A result can have its own ones, for example
  `ptResult(*failures, 0, "failures", expected="zero")` next to a latency.
- **The level and the slope** come from the results, there is no need to know them. PerfTracker uses medians, so some bad points do
  not move the zone. Each number of workers has its own zone.
- **Better than expected is fine.** A higher rate, or a lower latency with `less_better=True`, is not marked. Set `strict=True` in
  the step or in the result to mark both sides, for example if a much faster search means that it has found nothing. It needs
  perftrackerlib 0.19.0 and PerfTracker 1.0.0-alpha.11, an older server always marks both sides. `zero`, `below-X` and `above-X`
  are always checked as they are.
- **Small values are noisy.** A latency of 0.2 ms with one decimal digit changes by 50% in one step of rounding. Report more
  digits, or give such a test a larger threshold.
- **Leave it out** if you don't know what to expect. Such a chart has no zone and is never a problem.
- It does not change the errors of the tests and the exit code of the suite.
- It needs perftrackerlib 0.18.0, which `requirements.txt` installs. An older PerfTracker server ignores the values.

The page of a job also puts the charts into panels by the names of the tests: `Probe`, and `Probe, fixed load` in it. The
[pattern for the names](../README.md#the-names-of-the-tests) is enough for that.

## The volume in the job details

The job details in PerfTracker show how much data the gear has now, also during the run. The suite decides what to show, up to 32
numbers with units:

```python
code = suite.run(TESTS, volume=lambda: {"Database size": (database.megabytes() / 1024, "GB"), "Tasks": database.count()})
```

The function is called before the first step, after each of the first 10 steps, then about once a minute, and at the end. It is
always between two steps, so an exact count of millions of rows does not slow down a test. A slow function is called less often.
It needs perftrackerlib 0.19.0, an older one ignores it.

## The containers

| Container | What | Limits |
|-----------|------|--------|
| `<suite>_perf_client` | k6 | 4 CPU, 2 GB in all profiles |
| `<suite>_perf_server` | The release build of `cf-gears-example-server` | From the profile |
| `<suite>_perf_database` | PostgreSQL 18 with [this configuration](stack/postgresql.conf) | From the profile |
| `<suite>_perf_vmagent`, `<suite>_perf_cadvisor`, `<suite>_perf_node_exporter`, `<suite>_perf_postgres_exporter` | Collect the metrics and send them to VictoriaMetrics of PerfTracker | |

`<suite>` is the name of the stack, for example `event_broker_perf_server` and `audit_service_perf_server`. Each suite also
has its own project of Docker Compose, `gears-perf-<suite>`. So the containers of two suites can be on one computer, for
example after a run with `--keep`.

- The containers share the CPUs with everything else in Docker, so stop other projects before a run that matters.
- `<suite>_perf_cadvisor` runs as a privileged container and can read the whole file system of the Docker host. Without it, there are
  no metrics of containers. `--metrics-url ""` turns all collectors off.
- The ports of PostgreSQL and of the server are open only for this computer. Docker chooses free ports, and the suite shows
  them at the start. `PERF_DATABASE_PORT` and `PERF_SERVER_PORT` set fixed ports.
- Only one run at a time. A second one stops with an error.

## The profiles

`--profile NAME` of every suite sets the limits of the containers. [profiles.yaml](stack/profiles.yaml) has them,
with the sources of the numbers:

| Profile | Server and database, each | Disk of the database | Follows |
|---------|---------------------------|----------------------|---------|
| `unlimited` | No limit | No limit | The Docker host |
| `small` (default) | 2 CPU, 8 GB | 3,600 IOPS, 80 MB/s | AWS m6i.large, Azure D2s_v5, GCP n2-standard-2 |
| `medium` | 4 CPU, 16 GB | 6,000 IOPS, 145 MB/s | AWS m6i.xlarge, Azure D4s_v5, GCP n2-standard-4 |
| `large` | 8 CPU, 32 GB | 12,000 IOPS, 290 MB/s | AWS m6i.2xlarge, Azure D8s_v5, GCP n2-standard-8 |

- **All profiles** give 4 CPUs and 2 GB to the client. They also expect that PerfTracker takes at most 1 CPU and 2 GB:
  its `docker-compose.yml` sets this limit.
- **A suite can have other limits.** Put only the values that differ to `config/profiles.yaml` of the suite. For example, less
  memory for the database in `small`, and more CPUs for the client in all profiles:

  ```yaml
  common:
    client: { cpus: 6 }
  profiles:
    small:
      database: { memory_gb: 4 }
  ```

- **The Docker host needs enough for all containers together,** or they compete, and the results are lower than on real
  machines. The suite warns about it, and says which size it needs: the sum of all limits, plus 1 CPU and 2 GB for the system
  and the collectors. `--resize-docker` sets this size on colima. It restarts all containers in it, also the ones of other
  projects.

  | Profile | All containers | Docker host |
  |---------|----------------|-------------|
  | `small` | 9 CPU, 20 GB | 10 CPU, 22 GB |
  | `medium` | 13 CPU, 36 GB | 14 CPU, 38 GB |
  | `large` | 21 CPU, 68 GB | 22 CPU, 70 GB |

- **To compare profiles,** run the suite once for each, and put the jobs into one comparison. The page of
  a job shows its profile next to the suite, and the card `Environment` has the limits of the three containers. A comparison
  of jobs with the same title names them after their profiles. This needs perftrackerlib 0.13.0 and PerfTracker 1.0.0-alpha.4.
  With an older perftrackerlib, the title of the job ends with the profile, for example `Audit, nightly, medium profile`.
- The disk has the limits that the VM keeps for hours, without the burst of the first 30 minutes. A cloud counts reads and
  writes together. Docker can't, so reads and writes have the limit each.
- PostgreSQL gets 25% of the memory limit as `shared_buffers`, and 75% as `effective_cache_size`.
- The memory limit has no swap. If the server or the database reaches it, the kernel stops a process, and the step has an error.
- The run stops at the start if the Docker host has fewer CPUs or less memory than one container needs.
- The disk limits need cgroup v2 and a Docker volume on a real disk. The run stops at the start without them.
- To add a profile, add it to the file. `--help` lists all of them.

## The host

The suite registers the computer on the page `Hosts` of PerfTracker at the start of each run:

- The profile has the OS, the model, the CPU, the RAM, and the size of the disk. A new run updates it, and keeps what people
  edited: the name, the purpose, the notes.
- The job refers to this host. Its page in PerfTracker lists the latest jobs that ran on it. If Docker runs in a virtual
  machine (macOS, Docker Desktop), the job shows this machine instead of the computer, because the tests can use only its
  CPUs and memory. Its name is a link to the computer.
- During the run, perftracker-lib sends the CPU, memory, disk traffic, and disk requests of the whole computer twice per second.
  `perf_node_exporter` sees only the virtual machine of Docker.
- `--pt-to-file` registers nothing, and `--metrics-url ""` measures nothing.

## The dashboards

PerfTracker comes with two Grafana dashboards. They work for all suites, because the job and the chart are in the URL:

| Dashboard | X-axis | Opens from |
|-----------|--------|------------|
| `perf-chart` | Size of the data | The icon above a chart in PerfTracker |
| `perf-run` | Time, with a marker for each step | The links of the job and of each test |

- The rows are Gears Server, Database, Test Client, PerfTracker, Host, PostgreSQL, and the disk requests of the containers.
- Both have the same charts, from the one list in perftracker-lib (`perftrackerlib/metrics/usage.py`). To add a chart, add it
  there and run `compose/grafana/generate.py` of the PerfTracker repository.
- `perf-chart` has the result and the test errors in the main chart, and their average and sum in two cards. The filter
  `Size of the data` selects the points for the cards and for all charts.
- In `perf-chart`, each dot is the 95th percentile of all samples during the load of one step. The suite calculates it at the
  end of a round. The time of the load comes from `begin` and `end` of the `ptResult`s, so the start of k6 does not count.
- The collectors read the containers about twice per second. Give a step at least 5 seconds: 95% of a few samples is just the
  highest one, and a load shorter than a second is mixed with the time before and after it.
- The filter `Comparison` gets its list from PerfTracker (`/metrics/comparisons`).
- The links have these names: `Grafana: whole run` (job), `Grafana: this test` and `Grafana: this chart by data size` (test).
  PerfTracker shows the icon if a test has the last one. An older PerfTracker server knows only the name `Grafana chart`, so
  update the server if the icons are missing.

### The dashboard of a gear

A gear can have its own dashboards, for example with the metrics of its queues. Put them into the folder `grafana` of the
suite, one JSON file for each. There is no code to write: `suite.describe_gear` sends them to PerfTracker.

- PerfTracker compares the file with the one that it has. It writes to Grafana only if the dashboard is new, changed, or
  missing there. So the suite needs no address and no password of Grafana.
- The job page and the comparisons have a link to the dashboard, with the job and its time.
- The dashboards are in the Grafana folder `Test suites`. The last run wins: if two branches have different versions of a file,
  you see the version of the suite that started last.
- The file needs its own `uid` (up to 40 letters, digits, `-`, and `_`) and a `title`. The title is the text of the link.
- The variable `run` gets the job. Use it in every query: `my_metric{run="$run"}`. With a variable `comparison`, a comparison
  has one link for all its jobs. Without it, it has one link for each job. Copy both variables from
  `audit-service/grafana/audit-perf.json`, and change the name of the suite in the query of `run`.
- The marks of the steps are off, because a long run has hundreds of them. Turn them on with the switch `Steps` at the top.
- To change a dashboard, edit it in Grafana, export it as JSON, and save it over the file. An edit that is only in Grafana is
  lost when the file changes.
- If Grafana does not answer, the run goes on, and PerfTracker tries again later. With an old PerfTracker, the suite
  prints a warning and goes on without the dashboard.
