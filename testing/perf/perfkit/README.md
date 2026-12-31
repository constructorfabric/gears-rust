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
- **The pause before a step** is `--pause`, 0.5 seconds. After it, the suite waits until the server and the database are quiet: their
  CPU and disk are near the level before the first step. This takes from half a second up to `--settle`, 30 seconds. PerfTracker
  shows the tests that started too early, in the column `Noise`. A step that leaves work behind on purpose says how long it may
  take: `ptStep(..., settle=ptSettle(most=120))`.
- **The server sends its metrics every 5 seconds,** so in Grafana the values of two steps can run into each other.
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

The audit suite (`audit-service/pt_suite_audit.py`) and the Event Broker suite (`event-broker/pt_suite_event_broker.py`) are
complete examples.

## The expected growth

A suite can say which shape a chart should have. The page of the job then shows the allowed zone on the chart, marks the points
out of it, and lists such charts under the filter `To check`. A few bad points are
[tolerated](#which-points-are-a-problem).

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
- **`tolerance`** is how many points can be out of the zone, 5% by default, see [below](#which-points-are-a-problem).
- **Several charts in one step.** The values of `ptStep` are for all its results. A result can have its own ones, for example
  `ptResult(*failures, 0, "failures", expected="zero")` next to a latency.
- **The level and the slope** come from the results, there is no need to know them. PerfTracker uses medians, so some bad points do
  not move the zone. Each number of workers has its own zone.
- **Better than expected is fine.** A higher rate, or a lower latency with `less_better=True`, is not marked. Set `strict=True` in
  the step or in the result to mark both sides, for example if a much faster search means that it has found nothing. It needs
  PerfTracker 1.0.0-alpha.11, an older server always marks both sides. `zero`, `below-X` and `above-X`
  are always checked as they are.
- **Small values are noisy.** A latency of 0.2 ms with one decimal digit changes by 50% in one step of rounding. Report more
  digits, or give such a test a larger threshold.
- **Leave it out** if you don't know what to expect. Such a chart has no zone and is never a problem.
- It does not change the errors of the tests and the exit code of the suite.
- An older PerfTracker server ignores the values.

### Which points are a problem

A long run always has a slow moment: a backup of the computer, a checkpoint of the database. If each of them made a chart red, nobody
would look at the red charts. So PerfTracker tolerates a few points out of the zone if the line comes back to it. They are a problem
only if at least one of these is true:

| Problem | Why |
|---------|-----|
| They are 5% of the results of the line or more | Too many to be an accident |
| The 3 last results are out | The line does not come back, and at larger volumes it can only get worse |
| One of them is 3 times worse than expected, or more | Too bad to be noise. A result with errors is reported as an error instead |

- **The last result alone is fine**, the next one can be in the zone again. If you doubt, run the suite to a larger volume.
- **A point that is just out of the zone is not counted**: by a tenth of the threshold or less, up to 22% with a threshold of 20%.
  But 3 or more points out in a row always count, because a small change that stays is real.
- **Short runs are strict.** With 20 results or fewer, one point out in the middle is already 5%. Run more rounds if a chart is noisy.
- **Change it** with `tolerance` of a step or of a result, in percents. `tolerance=0` makes each point out of the zone a problem. Use it
  where one bad point is a failure: `ptResult(*lost, 0, "events", expected="zero", tolerance=0)`.
- Without `tolerance` there is nothing to do, the suites are tolerant by default. The whole concept
  needs PerfTracker 1.0.0-alpha.16. An older server reports each point out of the zone.

The chart marks the points of a problem, and shows the border that they crossed near them. If many other charts are out of their zones at the same volume,
the enlarged chart says so: look at the environment first, and not at this operation.

The page of a job also puts the charts into panels by the names of the tests: `Probe`, and `Probe, fixed load` in it. The
[pattern for the names](../README.md#the-names-of-the-tests) is enough for that.

## The expected load, and the guards

A result is a number. A suite can also say what the containers should do to give it, and why. A run proves it or disproves
it, and the page of the job lists the verdicts.

```python
from perfkit import FROM_MEMORY, NO_TEMP_FILES, expecting

yield ptStep(self.step_name(load, "get an order"), ..., expected="flat",
             **expecting(FROM_MEMORY, NO_TEMP_FILES))
```

| Name | It expects | Because |
|------|------------|---------|
| `FROM_MEMORY` | More than 99% of the blocks come from the cache of the database | The rows and the indexes of the request fit its memory |
| `NO_TEMP_FILES` | The database writes no temporary files | No query sorts or joins more rows than fit its memory |
| `NO_DEADLOCKS` | No deadlocks | The requests take their locks in one order |
| `SERVER_MEMORY` | The server uses less than 80% of its memory limit | It keeps no data of a request after the answer |

Your own one: `ptExpect("Rows read", "scanned", "<", 10, per_request=True, because="it is found by its key")`, from
`perftrackerlib.expect`. The first two values are a panel and a series of the dashboard `perf-run`.

The results can have numbers too, as parameters of `expecting()`:

```python
yield ptStep(self.step_name(load, "get an order"), ...,
             **expecting(FROM_MEMORY, scaling=SCALING, slower={500_000: 60, 1_000_000: 130}, because="the index gets deeper"))
yield ptStep(self.step_name(load, "connect a customer"), ...,
             **expecting(connections=holding(50_000, because="2 GB / 40 KB")))
```

| Number | It expects |
|--------|------------|
| `slower={500_000: 60}` | With this much data a request takes at most 60% longer than in the first 3 rounds. For rates and latencies |
| `scaling=SCALING` | Up to 8 workers each one gives at least a half of what a single worker gives. A gear can have its own `ptScaling(until, efficiency, because)` |
| `connections=holding(50_000, because="...")` | So many connections are open, and none has failed |
| `errors_allowed=0` | Percents of the requests that may fail, 0.01 without it |

**The predefined expectations.** Every step of every suite has them without a word, from `perftrackerlib.guards`:

| Column | It expects |
|--------|------------|
| Load client | The client uses less than 80% of its CPU limit and 90% of its memory, and the limit stops it for less than 5% of the time. The own client containers of a suite, `<name>_perf_clients_01` and so on, belong to it |
| Test env | Less than 90% of the CPUs of the Docker host and of the computer, and less than 95% of the memory of the Docker host, are in use |
| Noise | The server and the database are quiet before the step |
| Errors | No line with ERROR or worse in the logs of the server, the database, k6, and the own clients of the suite, and no container that stopped or had no memory. The failed requests are in `errors_allowed` |

If one of the first two is disproved, the results of the step say nothing about the gear, and PerfTracker shows a warning and does
not use them. They need no metrics, but perftrackerlib 0.26. With an older one a step has only the guards of
[expect.py](expect.py), which need the metrics.

To turn them off: `--no-guards` for one run, or `super().run(..., guards=[], errors=[], quiet=[])` in the suite. A list
of your own replaces the predefined one.

- **Say what should happen, not what the last run did,** and always give the reason.
- The verdicts arrive after each round. A disproved one is a warning in the output, it does not change the exit code.
- It needs PerfTracker 1.0.0-alpha.21. Your own ones need the metrics too: without them the verdict is "not measured".

## Which problems are found, and what your suite must do for it

The page of a job has one row for each test, and one column for each kind of problem. "–" in a column means that the test can't
answer this question. The last column says what perfkit does for you.

| Column | Found without your help | Your part | In perfkit |
|--------|-------------------------|-----------|------------|
| Load client | The client is at its CPU limit, or its memory is full | Nothing, the client has 4 CPU and 2 GB | The [guards](#the-expected-load-and-the-guards) |
| Test env | The Docker host or the computer has no free CPU or memory | Stop other programs before a run | The guards |
| Errors | More than 0.01% of the requests failed | Report lost items and incomplete answers as `errors`. Plan 10,000 requests or more | `errors_allowed` |
| Volume scale | Only a hint, if a request is more than 20% slower than at the start | Say how much slower it may be, at 2 volumes or more. Run at least to the largest of them | `slower`, and [`expected`](#the-expected-growth) for the shape |
| Concurrency scale | Only that more workers do not lower the rate | Run with 3 numbers of `--workers` or more, one of them is 1. Say the gain | `scaling=SCALING`, or your own formula |
| Connections | Failed and lost connections | A test where the connections grow and the data does not. Say how many must be held | `connections=holding(...)`. `ProgressiveLoad` marks its tests as tests of connections |
| Noise | The server, the database, or the disk still work when the next test starts | No hidden work between the steps: a cleanup is a step with a name | It waits before each step until the server and the database are quiet |

- **How much slower** is the additional time for one request, compared with the first 3 rounds: a rate that falls to a half is 100% slower,
  and so is a latency that doubles. The form of the line does not matter. Example: at most 60% slower with 500,000 orders, and at most
  130% with a million.
- **`ProgressiveLoad` grows the clients and the data together.** So it can't fill `Volume scale`, and it says how many connections the gear
  holds only for this volume. Add a `FixedLoad` test for the same request.
- **Hidden work looks like noise.** Example: a step measures how fast the clients get their tasks, and then completes all these tasks
  before the next step. The server is busy for seconds, and no test owns this load. Make it a step with a name.

## The volume in the job details

The job details in PerfTracker show how much data the gear has now, also during the run. The suite decides what to show, up to 32
numbers with units:

```python
code = suite.run(TESTS, volume=lambda: {"Database size": (database.megabytes() / 1024, "GB"), "Tasks": database.count()})
```

The function is called before the first step, after each of the first 10 steps, then about once a minute, and at the end. It is
always between two steps, so an exact count of millions of rows does not slow down a test. A slow function is called less often.
It needs PerfTracker 1.0.0-alpha.11, an older server ignores it.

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

PerfTracker comes with these Grafana dashboards. They work for all suites, because the job and the chart are in the URL:

| Dashboard | X-axis | Opens from |
|-----------|--------|------------|
| `perf-chart` | Size of the data | The icon above a chart in PerfTracker |
| `perf-run` | Time, with a marker for each step | The links of the job and of each test |
| `perf-results` | Size of the data | The link `Results` of the other two |

- `perf-run` is the main one. Every suite has its own version of it, see [the main dashboard](#the-main-dashboard).
- `perf-chart` has its charts from the list in perftracker-lib (`perftrackerlib/metrics/usage.py`). To add a chart, add it there
  and run `compose/grafana/generate.py` of the PerfTracker repository.
- `perf-chart` has the result and the test errors in the main chart, and their average and sum in two cards. The filter
  `Size of the data` selects the points for the cards and for all charts.
- In `perf-chart`, each dot is the 95th percentile of all samples during the load of one step. The suite calculates it at the
  end of a round. The time of the load comes from `begin` and `end` of the `ptResult`s, so the start of k6 does not count.
- The collectors read the containers about twice per second. Give a step at least 5 seconds: 95% of a few samples is just the
  highest one, and a load shorter than a second is mixed with the time before and after it.
- The filter `Comparison` gets its list from PerfTracker (`/metrics/comparisons`).
- The links have these names: `Performance: <gear>, whole run` (job), `Grafana: this test` and `Grafana: this chart by data size` (test).
  PerfTracker shows the icon if a test has the last one. An older PerfTracker server knows only the name `Grafana chart`, so
  update the server if the icons are missing.

### The main dashboard

Each suite sends its own version of `perf-run` to PerfTracker, for example `perf-run-task-engine`. perftrackerlib builds it, and
`perfkit/dashboard.py` adds the rows that are the same for all gears. From the top:

| Row | What it shows |
|-----|---------------|
| Saturation | The used part of the limits of the client, the server and the database. It stays at the top of the page |
| Requests and connections | Requests per second by kind, and the open TCP connections and requests in progress of the server |
| Errors and response time | Answers 5xx and errors in the log of the server, and the p95 of k6 by kind of request |
| The own rows of the suite | From 0 to as many as it needs |
| Gears server, Database, Test Client, PerfTracker | CPU, memory, disk requests, disk traffic, and network of the containers |
| Host | The same of the computer, and the CPU and the memory of the virtual machine of Docker |
| PostgreSQL | Transactions, rows, cache, WAL, locks, and the slowest statements |

You can collapse every row. A suite changes the dashboard with three parameters of `GearSuite`:

```python
suite = GearSuite(
    "my-gear", "My gear", HERE, ...,
    # Names for the routes. Use the names of k6, then a kind of requests has one color in both charts
    requests={"claim": "POST /cf/my-gear/v1/tasks/claim"},
    rows=[ptRow("Queues", [ptChart("Waiting tasks", {"{{queue}}": 'sum(my_waiting{run="$run"}) by (queue)'})])],
    hide_rows=["perftracker", "host"],  # also: server, database, client, postgresql
)
```

- The requests come from the counters of the server. The counters of k6 start again in every step, so their rate is wrong.
- The container `<suite>_perf_sockets` counts the TCP connections. It is in the network of the server. The connections of the
  server to the database are in this number too.
- The errors in the log come after the end of a step, because the suite reads the log of each step. It counts them by the same
  rules as PerfTracker. The time between the steps is not in the chart.
- The flags at the top of the charts are the starts of the steps. A long run has thousands of them. Turn them off with the
  switch `Steps`.
- This needs PerfTracker 1.0.0-alpha.13 and perftrackerlib 0.20.1. With an older PerfTracker, the link `Results` leads nowhere.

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
- Keep `"graphTooltip": 1` in the file. With it, the vertical line under the mouse is at the same time in all charts of the
  dashboard.
- The marks of the steps are off, because a long run has hundreds of them. Turn them on with the switch `Steps` at the top.
- To change a dashboard, edit it in Grafana, export it as JSON, and save it over the file. An edit that is only in Grafana is
  lost when the file changes.
- If Grafana does not answer, the run goes on, and PerfTracker tries again later. With an old PerfTracker, the suite
  prints a warning and goes on without the dashboard.
