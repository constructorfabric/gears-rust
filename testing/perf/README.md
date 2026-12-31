# Performance tests

These tests show how fast a gear works, and how its speed changes **when it has more and more data**.

**All tests use the growth model.** A real gear never works with an empty database. So no test runs on an empty one:
every test runs again and again while the data grows, and every result belongs to an amount of data. A test that asks
another question, for example "how many clients can work at the same time before requests fail?", is written as one more
test of the same suite. Then we get its answer for every amount of data.

You run one command. It does everything:

1. Builds the server.
2. Starts the server and a PostgreSQL database in Docker.
3. Sends requests to the server with [k6](https://github.com/grafana/k6), a tool that creates load.
4. Sends the results to [PerfTracker](https://github.com/perfguru87/perftracker), a web site that shows them as charts.

| Folder | What is inside |
|--------|----------------|
| [perfkit](perfkit/README.md) | Code that all suites share |
| One folder for each suite | The tests of one gear. Each has its own README. Today: audit-service (`audit-service/README.md`), event-broker (`event-broker/README.md`), and [task-engine](task-engine/README.md) |

You start the tests by hand. There is no `make` command and no CI job for them.

## Words used on this page

| Word | Meaning |
|------|---------|
| Suite | All performance tests of one gear. One Python file starts it |
| Test | One thing that we measure, for example "create orders" or "search by customer" |
| Volume | How much data the tested system has, for example 600,000 orders. It is the X-axis of the charts, shown as `600000 orders in DB` |
| Fill test | A test that adds data, so the volume grows. Example: create orders |
| Delete test | A test that removes data, so the volume gets smaller |
| Probe test | A test that runs at the current volume and does not change it. Examples: get, search, update, delete |
| Batch | The number of items that a fill test adds in one round. The option is `--batch` |
| Round | One pass through all tests of the suite |
| Worker | One k6 user. It sends a request, waits for the answer, and sends the next one |
| Fixed load | A probe test has the same number of workers at every volume, for example 8 |
| Progressive load | A probe test has more clients when the volume grows, for example 5% of all tenants |
| Step | One measurement, for example "create orders with 8 workers" |
| Result | One number from a step, for example 950 orders/sec. It is one point in a chart |
| Rate | How many items per second |
| Latency | How long one request takes |
| p95 | 95 of 100 requests were faster than this time. p50 and p99 work the same way |
| Profile | Limits of CPU, memory, and disk for the containers. The option is `--profile` |
| Job | One run of a suite, as PerfTracker shows it |
| Comparison | A PerfTracker page that shows one or more jobs as charts |

## 1. What the tests can do

### The main idea: fill tests and probe tests in one run

Many problems appear only when a gear has a lot of data. So a suite does not test an empty database only. It works with
a **volume**: the amount of data in the tested system, for example the number of orders.

A suite has two main kinds of tests:

| | Fill test | Probe test |
|---|---|---|
| What it does | Adds data. The volume grows | Works with the data that is already there. The volume stays the same |
| Examples | Create orders, publish messages, upload files | Get, search, update, export |
| How much it does | A fixed number of items: `--batch` | A fixed time (`--probe-duration`), or a fixed number of requests (`--probe-loops`) |
| What it shows | How fast the gear takes new data | How fast the gear works **at this volume** |
| In the code | `grows()` returns the number of new items | `grows()` returns 0 |

Both kinds are real tests. Both give results and charts. The only difference is what they do to the volume.

There is a third kind, the **delete test**. It makes the volume smaller. See [below](#delete-tests).

A suite repeats its list of tests in rounds:

```text
round 1:  fill tests add data  ->  probe tests run at the new volume  ->  one new point in every chart
round 2:  fill tests add data  ->  probe tests run at the new volume  ->  one new point in every chart
...       until the volume reaches --target, or until --time-limit
```

This is only the usual order. **You choose the order.** The suite runs the tests in the order of your list, so a probe
test can run before the fill tests, between two fill tests, or after all of them:

```python
TESTS = [
    Search("before the new data"),   # probe
    CreateOrders(),                  # fill
    UpdateOrders(),                  # probe: it changes orders, but not their number
    CreateInvoices(),                # fill
    Search("after the new data"),    # probe
    DeleteOrders(),                  # delete: it removes a part of the orders
    CreateOrders("fill back"),       # fill: it creates the same number again
]
```

Why we mix them:

- **All charts have the same X-axis.** The X-axis is the volume, not the time. So you can read two charts together: "at
  600,000 orders, creating gets slower, and this search needs 2 seconds".
- **The fill tests are also the loader.** We have no other tool to load data. The data comes through the normal API, so
  the database looks like a real one. We also measure every batch on the way.
- **A fill test runs several times with more workers.** The default is 1, 8, and 64 workers (`--workers`). The batch is
  divided between these steps.

Things to know:

- **The X value of a test is the planned volume before this test.** The volume grows after every fill test, also in the
  middle of a round. If a suite has two fill tests, one round adds two batches, and a probe test after them runs at the
  volume after both.
- **A probe test must leave the volume as it was.** Then the next test starts at the planned volume.
  - An update test is fine: it changes items, but not their number.
  - Side effects count too. If every read also writes something, for example an access log, the suite must wait for
    these writes and remove them before the next fill test.
- **`--batch` decides how many points a chart has.** Number of rounds = target / (what one round adds). A
  smaller batch gives more points, but the run is longer.
- **Probe tests take most of the time.** Example: with 12 probe tests and 200 rounds, one more second in
  `--probe-duration` makes the whole run 40 minutes longer.

### Delete tests

A delete test removes data, so the volume gets smaller. Its `grows()` returns a negative number, for example `-1000`.

- **It can delete any data,** not only the items that it has just created. Old items are often the more useful case: a
  real user deletes old data, and old data is in other parts of the database.
- **We recommend to fill the deleted data back.** Put a fill test after the delete test, and let it create the same
  number of items. Then every round still adds a full batch, the X-axis stays simple, and the fill test also shows how fast
  the gear creates data after a delete.
- **The volume of a whole round must grow.** The sum of `grows()` of all tests must be more than 0. If not, the suite
  would never reach `--target`, so it stops at the start with an error.
- **The X value is still the planned volume before the test.** For the test after a delete test, it is smaller.
- **Wait for the background work of a delete,** for example a cleanup job. Otherwise it slows down the next test.

### Other questions are probe tests too

A probe test is not only "send one GET request many times". It can ask any question about the gear at the current volume:

- How many clients can work at the same time, before more than X% of requests fail or the latency is above Y?
- Can the gear handle a fixed number of requests per second?
- What happens with different kinds of requests at the same time, for example reads during writes?

Write the load in a k6 script, and give the answer as a result. The suite runs it in every round, so the chart shows
how the answer changes when the data grows.

### Fixed load and progressive load

A probe test has one of two kinds of load. They answer different questions:

| | Fixed load | Progressive load |
|---|---|---|
| How many clients work at the same time | The same number at every volume: 1, 8, and 64 workers | A part of the volume: 5% of all tenants |
| From point to point of a chart | Only the amount of data grows | The data and the number of clients grow together |
| The question | Does the same work get slower when there is more data? | Does the gear keep up when it has more users? |
| Option | `--workers 1,8,64` | `--load-percents 5`. Several numbers give several lines: `1,5,10` |
| In the code | `load = FixedLoad()` | `load = ProgressiveLoad("tenants")` |
| Example | Search by customer | All online tenants connect and create a task at the same moment |

**How to see which one it is:** the name of every test says it, see [the names of the tests](#the-names-of-the-tests). The
details of a test begin with it too: "Progressive load: 5% of all tenants in the database work at the same time, 100,000 of
2,000,000 in this point". The attributes `load`, `load_clients`, and `load_percent` have the same numbers.

**How to read a chart with a progressive load:**

- **The rate** can grow, because more clients ask for more. When it stays the same from some point, the gear has reached
  its limit.
- **The latency** then grows with the number of clients, because they wait for each other. This alone does not say that the
  data makes the gear slower. Compare it with a fixed load at the same volume.
- **Errors** show the volume at which the gear can't serve all its users any more.

Use a progressive load when the number of users really follows the data. If not, use a fixed load: its charts are easier to
read. The client must be able to make the load: k6 needs a lot of memory for each worker, so for many thousand clients a
suite needs its own program. See [the clients of the Task Engine suite](task-engine/README.md#the-connected-tenants).

### The names of the tests

We recommend the same pattern for the names in every suite. The name alone then says what the test does with the volume, which
load it has, and what the number means:

```text
Filler, fixed load: {TEST}, rate
Filler, fixed load: {TEST}, latency
Probe, fixed load: {TEST}, rate
Probe, fixed load: {TEST}, latency
Probe, progressive load: {TEST}, rate
Probe, progressive load: {TEST}, latency
```

This is the name of the chart. The name of a line has the load at the end: `Filler, fixed load: create a task, rate, 8 workers`,
or `Probe, progressive load: create a task, rate, 5% of all tenants`.

- **`Filler` or `Probe`:** a filler is a fill test, it adds data. A probe works with the data that is there.
- **`{TEST}`** is what one client does, in lower case: "create a task", "get a task, small tenant". Use the same words in all
  tests: "create a task" of a filler and of a probe can then be compared.
- **After `{TEST}`** comes what the result measures. Usually it is `rate` or `latency`. Another word is fine when it is something
  else, for example `failed connections`.
- **Do not write a number of workers, clients, users, connections, or tenants into `{TEST}`.** PerfTracker takes the first
  "8 workers" or "10 tenants" of a name as the name of the line. Write "one tenant" or "1K tenants".
- **A name is the same in all rounds.** A name with the volume or with the number of clients of a progressive load would start a
  new chart in every round.

You do not write the prefix yourself: `Filler` and `Probe` of perfkit have the method `chart(load, test, what)`, which makes the
names. See [perfkit/README.md](perfkit/README.md#write-a-suite).

If you change the name of a test, PerfTracker can't compare it with older jobs.

### Charts with the number of clients on the X-axis

Some questions need another X-axis than the volume. Example: "how does the latency change with 1, 8, 64, and 256 clients
that work at the same time?" The chart of such a test has:

- **X-axis:** the number of clients.
- **Y-axis:** the latency, or the rate.
- **One line for each volume,** for example `1,000 events in DB`, `100,000 events in DB`, and `1,000,000 events in DB`.

So you see on one chart how the gear scales with the clients, and how this changes when the data grows.

It is still a probe test of the growth model. Only two things are different:

- **It does not run in every round.** A line for each of 200 rounds would be too many. The test chooses a few volumes with
  `ptSizes`, and runs at the first round that reaches each of them.
- **Each step says its own X value,** `x="8 clients"`. The volume goes into the name of the line.

```python
class SearchByClients:
    volumes = ptSizes(1_000, 100_000, 1_000_000)

    def grows(self, options):
        return 0

    def steps(self, options, size):
        if not self.volumes.reached(size):
            return                                   # not in this round
        chart = "Probe, fixed load: search, latency by clients"
        line = f"{chart}, {size} events in DB"
        for clients in (1, 8, 64, 256):
            yield ptStep(f"{line}, {clients} clients", partial(self.measure, line, clients),
                         charts=[(chart, line)], x=f"{clients} clients")
```

Good to know:

- PerfTracker shows these charts. The Grafana dashboard of one chart always has the volume on the X-axis, so these tests
  have no icon to it. They still have the link to Grafana for the time of the test.
- The k6 client container has 4 CPUs and 2 GB of memory. Watch its CPU in Grafana: if the client is at its limit, the
  result shows the client, not the gear.

Not built today: a test that runs for many hours at the same volume.

### What a suite measures

- **Rate and latency.** One step can give several results, for example a rate in items/sec and a latency in ms.
- **More details for each result:** p50, p99, and the real volume of the database.
- **Errors.** Failed requests, lost items, and incomplete answers are counted. A chart marks such a point. If any result
  has errors, the suite ends with exit code 1.

### Where the tested server runs

- **Everything runs in Docker:** the server (`cf-gears-example-server`, release build), PostgreSQL 18, and k6.
- **The database stays after a run.** The run stops its containers, but keeps the data in a Docker volume. The next run
  continues with it (`--existing-db`), or removes it and starts empty (`--new-db`). See
  [the database of a run](#the-database-of-a-run).
- **Profiles** limit the CPU, memory, and disk. With them, a laptop behaves like a small cloud machine, and you can compare
  results from different computers. There are four: `unlimited`, `small` (2 CPU, 8 GB, the default), `medium`, and
  `large`. See [the profiles](perfkit/README.md#the-profiles).
- **Out of memory is an error.** If the server or the database uses all its memory during a step, the step has an error.
- **k6 with extensions.** A suite can build its own k6, for example to read Server-Sent Events.

### What is saved with the results

- **CPU, memory, disk, and network** of every container, about two times per second.
- **PostgreSQL numbers,** with its slowest queries.
- **Metrics of the server and of k6.**
- **Facts about the run:** the git commit, a mark if you have changes that are not committed, the profile, the options, and
  the computer.
- **The log of the server.** It is added to the job after every round.
- **For every result:** a text that says what the test does, and the k6 command.

### What PerfTracker adds

- You see a running job: how much is done, how much time is left, which step runs now. Results appear one by one.
- You can compare jobs in one chart, for example two versions of the code, or two profiles.
- The Grafana dashboards that work for all suites:
  - `perf-run` shows the whole run by time: what is at its limit, the requests, the errors, and the CPU, memory, disk, and network
    of every container. Every suite can add its own rows to it.
  - `perf-chart` shows one result, and CPU, memory, and disk by the volume. `perf-results` has all results.
- The Grafana dashboards of the gears. The suite brings its own dashboard, and the job has a link to it.

### Limits

- Only one run at a time on one computer.
- Only PostgreSQL, one server, and one computer. k6 runs on the same computer.
- Nothing finds a slowdown for you, and CI does not run the tests. A person must compare the jobs.
- Large sizes take long, because the data comes through the normal API. A run to 10 million items can need a night.

## 2. How to write a new suite

Start from a copy of an existing suite. audit-service (`audit-service`) is a small one.

```text
testing/perf/my-gear/
  pt_suite_my_gear.py    # the tests and the main program
  config/server.yaml     # the server configuration, without addresses
  lib/world.py           # tenants, tokens, permissions, and types for the test
  lib/database.py        # SQL that checks what the server has stored
  k6/*.js                # the load scripts
  README.md              # how to run it, what it tests, how to read the results
```

### Step 1: configure the server

The tests run `cf-gears-example-server`. Your gear must be a part of it.

`GearSuite` in your `pt_suite_*.py` needs:

- `features`: the Cargo features to build the server with.
- `databases`: the PostgreSQL databases to create.

The configuration of the server has three parts, a later one is stronger:

1. [perfkit/stack/server.yaml](perfkit/stack/server.yaml) is the same for all suites. perfkit adds the addresses.
2. `config/server.yaml` of your suite has the settings of your gears.
3. `configure(gears)` in `lib/world.py` adds what is easier to generate: the tenants, the tokens, and the permissions.

To change the CPU, memory, or disk limits only for your suite, add `config/profiles.yaml`, see
[the profiles](perfkit/README.md#the-profiles).

Use the static plugins for tenants, tokens, and permissions. Existing suites do this in `lib/world.py`.

### Step 2: write the k6 scripts

Write one script for one kind of load. Python starts it like this:

```python
k6 = load.run("create.js", "create-8", {"workers": 8}, url=stack.server_url, workers=8, orders=1000)
```

The named options become environment variables in upper case. In the script, `workers=8` is `__ENV.WORKERS`.

Every script must import the helper `pt.js`. perfkit copies this file into your `k6` folder.

```js
import { measured, repeat, share, TREND_STATS, worker } from './pt.js';
export { handleSummary } from './pt.js';   // do not forget this line: it gives the results to Python
```

- For a **fill test**, put the work inside `measured(...)`. `share(total, workers)` says how many items this worker must
  create. See ingest.js (`audit-service/k6/ingest.js`).
- For a **probe test**, use `repeat(...)`. It repeats one request for some seconds, or a number of times. See search.js (`audit-service/k6/search.js`).
- Count the important things yourself with `Counter` and `Trend`, for example accepted items and failed requests. An
  answer with status 200 can still be wrong.

### Step 3: write the tests

A test is a Python class with these methods:

| Method | What it returns |
|--------|-----------------|
| `grows(options)` | How many items the test adds in one round. A fill test returns the batch, a probe test returns 0, a delete test returns a negative number |
| `steps(options, size)` | The list of `ptStep` objects. `size` is the planned volume before the test |
| `prepare()` | Nothing. It is optional, and runs before the steps in every round |

perfkit has two classes that write `grows()` and `steps()` for you, and give the tests [their names](#the-names-of-the-tests):

- **`Filler`** for a fill test. You write `fill(options, size, load)`.
- **`Probe`** for a probe test. You write `probe(options, size, load)`, and `load`, see
  [fixed load and progressive load](#fixed-load-and-progressive-load).

Both methods return the steps for one load, with `load.clients` workers.

A `ptStep` has a name, a function to run, and `charts`. The function gives one or more `ptResult` objects. Each `ptResult` has a
`group` (the chart) and a `tag` (a line in this chart). `charts` is the list of these `(group, tag)` pairs.

[perfkit/README.md](perfkit/README.md#write-a-suite) has a full example.

### Step 4: write the main program

It is the same in every suite. Copy it from an existing `pt_suite_*.py`. It has these parts, in this order:

1. `suite = GearSuite(...)` has the Cargo features of the server, its databases, and the default sizes.
2. `suite.parse()` reads the command line.
3. `with suite.server(configure) as stack:` builds the server, starts the containers, and collects the metrics. At the end of
   the block it stops the containers. The database stays. `configure(gears)` adds the tenants and the tokens to the configuration.
4. `load = suite.k6()` runs the k6 scripts.
5. `suite.describe_gear(...)` saves facts about the run. Add the facts that explain your results, such as the event size.
6. `suite.run(TESTS)` runs the rounds.

Add your own options with `suite.parser.add_option`.

### Tenants and objects of different sizes: small, medium, large

In real life, data is not equal. A few customers (tenants) have most of the data. Most tenants have only a little. A
request can be fast for a small tenant and slow for a large one.

So a suite can put its tenants into **size groups**, and run every probe test once for each group. It can do the same for
the objects that keep the data: folders, projects, queues, or what your gear has.

An example with made-up numbers, for a gear that stores orders:

| Group | How many tenants | Their part of all orders | Orders of one tenant, when there are 10 million |
|-------|------------------|--------------------------|--------------------------------------------------|
| Small | 9,000 | 10% | about 110 |
| Medium | 900 | 30% | about 3,300 |
| Large | 100 | 60% | about 60,000 |

A probe test then runs for a small tenant, for a medium tenant, and for a large tenant. So every chart has three lines:
small, medium, and large.

**This is not `--profile`.** Both use the words small, medium, and large, but they are different things:

| | Size groups of the data | `--profile` |
|---|---|---|
| What it is | How much data each tenant or object has | How much CPU, memory, and disk the server and the database get |
| Where it is | `lib/world.py` of one suite | [perfkit/stack/profiles.yaml](perfkit/stack/profiles.yaml), the same for all suites |
| In one run | All groups, as lines of one chart | One profile. To compare profiles, run the suite once for each |

**Use size groups when:**

- The speed of a request depends on how much data **one** tenant or object has. Example: reading the orders of one tenant.
- The gear keeps something for every tenant or object, for example a cache or a partition. Then many small tenants can be
  a problem too.
- You want to know who gets slower when the data grows: only the large tenants, or all of them.

**Do not use them when:**

- The speed depends only on the total volume.
- Every worker needs its own tenant, so that workers do not disturb each other. Then all tenants are
  equal, and the probe tests can differ in another way, for example in how many items a filter finds.
- The run is short. With `--quick`, a small tenant has almost no data. A fix: create some data for every
  tested tenant before the first round.

Remember that each group adds probe tests, and time. With 3 groups and 4 filters, a suite has 12 probe tests.

The Event Broker suite (`event-broker/README.md`) is a working example of size groups.

If you add groups:

- Keep all the numbers in `lib/world.py`.
- Calculate the group of an item from its number, not from a random value.
- Put the group into the name of the chart line.
- Write the numbers into the README of your suite. Nobody can read the charts without them.

### Mistakes that are easy to make

- **`steps()` talks to the server.** It must not. The suite calls it for all rounds before the run starts, to plan the
  charts.
- **A step gives different charts in different rounds.** They must always be the same, and the same as in `charts`.
- **A `ptResult` has no `begin` and `end`.** Take them from `k6.begin` and `k6.end`. The suite uses them to find the CPU and
  memory of this test. If the server still works after the last answer, set `end` to the time when it finished.
- **The step does not wait for background work.** Example: wait until all items are stored. If you do not, the next test
  is slower.
- **Errors are not counted.** A lost item or an incomplete page must be in `errors` of the result.
- **A step is too short.** Give it at least 5 seconds of load. A shorter step has too few CPU and memory measurements.
- **Random data.** Calculate the tenant, the type, and the values of an item from its number. Then two runs create the
  same data, and you can compare them.
- **No `--quick` values.** Set small values in `GearSuite(..., quick={...})`, so that people can check the suite in a
  few minutes.

## 3. How to run a suite and see the results

### Before the first run

You need:

- Docker with Docker Compose v2
- git
- Python 3.9 or newer
- A running PerfTracker

**Install PerfTracker.** Its [README](https://github.com/perfguru87/perftracker#installation) describes four ways. All of
them use Docker. The first way, the installer, is the one to use:

```bash
curl -fsSL https://github.com/perfguru87/perftracker/releases/latest/download/install.sh | sh
```

It installs PerfTracker into `~/perftracker`, starts it, and prints its addresses. Run the same command again to upgrade.
Your data stays. Read the script before you run it. Do this with every script from the internet.

**Attention: on 2026-12-24 this command did not work.** PerfTracker had no published release, so the download returned
"404 Not Found". If you see this error, install from the sources. You get the same result:

```bash
git clone https://github.com/perfguru87/perftracker.git ~/perftracker
```

```bash
make -C ~/perftracker run
```

| Way | When to use it |
|-----|----------------|
| [Installer](https://github.com/perfguru87/perftracker#installer) | The normal way, when a release exists. One command |
| [Manual installation](https://github.com/perfguru87/perftracker#manual-installation) | If you want to change settings before the first start. It also needs a release |
| [Demo container](https://github.com/perfguru87/perftracker#demo-container) | Do not use it for the suites. It has no Grafana and no metrics |
| [From the sources](https://github.com/perfguru87/perftracker#from-the-sources) | Works today. Run `git pull && make run` to upgrade |

After the installation, these addresses work. The suites use them by default:

| What | Address | Option to change it |
|------|---------|---------------------|
| PerfTracker | http://localhost:8033 | `--pt-url` |
| VictoriaMetrics, which stores the metrics | http://localhost:8031 | `--metrics-url` |
| Grafana | http://localhost:8032/grafana | `--grafana-url` |

Good to know:

- **Only your computer can open PerfTracker.** It has no login for reading and uploading results. To open it for your
  team network, set `HTTP_BIND=0.0.0.0` in `~/perftracker/.env`. Never open it to the internet.
- **Passwords are in `~/perftracker/.env`.** The first start creates this file with random passwords for the admin panel
  and Grafana.
- **PerfTracker and the suite must use the same Docker.** If not, the suite prints a warning and saves no CPU and memory
  charts.
- **A gear can have its own Grafana dashboard.** Keep it in the `grafana` folder of the suite. The suite sends it to
  PerfTracker, and PerfTracker puts it into Grafana. You copy nothing. This needs PerfTracker 0.5.2 or 1.0.0-alpha.3, and
  perftrackerlib 0.12.0. See [perfkit/README.md](perfkit/README.md#the-dashboard-of-a-gear).
- **To stop PerfTracker,** run `docker compose stop` in `~/perftracker`. Your data stays.

### Run

Go to the folder of the suite, `testing/perf/<suite>`. Then run these three commands:

```bash
python3 -m venv .venv
```

```bash
.venv/bin/pip install -r ../perfkit/requirements.txt
```

```bash
.venv/bin/python pt_suite_<gear>.py --quick --pt-title "My gear, quick"
```

The first run builds the server. This takes many minutes.

`--quick` is only a check that everything works. Its numbers change a lot from run to run, so do not compare them.

| Option | Meaning |
|--------|---------|
| `--quick` | A short run with little data |
| `--target` | Stop when the volume reaches this number |
| `--time-limit` | Do not start a new round after this number of minutes |
| `--batch` | How many items a fill test adds in one round |
| `--workers` | The numbers of workers for a fill test, and for a probe test with a fixed load, for example `1,8,64` |
| `--load-percents` | The parts of the volume for a probe test with a progressive load, for example `1,5`. Only in suites that have such a test |
| `--probe-duration` | How many seconds one probe test runs |
| `--probe-loops` | Stop a probe test earlier, after this number of requests |
| `--profile` | The limits of the server and the database |
| `--skip-build` | Do not build the server again |
| `--new-db` | Remove the database of the previous run, and start with an empty one |
| `--existing-db` | Continue with the database of the previous run |
| `--keep` | Do not stop the containers at the end. Useful to look into the running database |
| `--pt-title` | The title of the job in PerfTracker. The profile is not a part of it, PerfTracker shows it next to the suite |
| `--pt-to-file job.json` | Save the results to a file. You do not need PerfTracker then |
| `--metrics-url ""` | Do not save CPU and memory charts |

`--help` shows all options. Every suite also has its own options. See its README.

Before an important run:

- Stop other Docker projects. They use the same CPUs.
- Use the same `--batch` and `--profile` as the run that you want to compare with.
- Commit your changes. Then the job shows the exact version of the code.

### Watch a run

- **In the terminal:** you see the plan, every round, and every result with its errors.
- **In PerfTracker, page `Jobs`:** you see that the suite runs, how much is done, how much time is left, and the current
  step. New results appear one by one.
- **In Grafana:** open the link `Performance: <gear>, whole run` of the job. Its first chart shows which container is at its limit. The link with the name of the gear
  opens the dashboard of this gear.
- **In the log files:** `target/perf/<suite>/server.log` is the log of the server. The k6 files are in
  `target/perf/<suite>/k6`.
- **In PerfTracker, in the sidebar of a result:** "Server logs" has what the server and PostgreSQL wrote during this
  test, and "Client logs" has the output of k6. PerfTracker stores them for 90 days.

### Read the results

1. Open the job in PerfTracker. Its page shows only a table.
2. **To see charts, create a comparison.** Do this also when you have only one job.
3. Every test is one chart. Every round is one point. A black diamond is a point with errors.
4. Click the icon above a chart. Grafana opens and shows the same chart, and below it the CPU, memory, disk, network, and
   PostgreSQL for each volume.
5. Click the arrow of a test. You see what the test does, its k6 command, more numbers such as p50 and p99, and a link to
   Grafana for the time of this test.
6. To compare two versions of the code or two profiles, run the suite once for each. Then put both jobs into one comparison.

More details about the dashboards are in [perfkit/README.md](perfkit/README.md#the-dashboards). The README of a suite
says what its own charts mean.

### The database of a run

A large database takes hours to fill. So a run never removes it on its own.

- **At the end of a run,** the containers stop. The data stays in the Docker volume `gears-perf-<suite>_database`. Each
  suite has its own.
- **The next run must say what to do with it:**
  - `--new-db` removes the old database, and starts with an empty one.
  - `--existing-db` continues with the old database.
  - Without both options, the run stops at once with an error. So nobody loses a database by accident.
- **With `--existing-db`, the suite decides where the run starts.** It counts the items in the database, and starts at
  this volume, rounded down to a whole batch. So the X-axis has the same points as in other runs. Set `--target` higher
  than this volume.
- **Use the same settings as in the run that created the database,** for example the same `--batch` and the same number
  of partitions. The suite does not check this.
- **An old database may not work with a new server.** If the gear changed its tables or its types since the database
  was created, the server does not start, and the error is in `target/perf/<suite>/server.log`. Then start again with
  `--new-db`.
- **To remove a database by hand:** `docker volume rm gears-perf-<suite>_database`.

In your own suite, give the start to `run()`:

```python
count = ...   # how many items the database has now, from SQL
code = suite.run(TESTS, start=suite.start_volume(count))
```

`start_volume()` returns 0 for a new database.

### After a run

The run stops its containers. These things stay:

- The database, see above
- The Docker image of the server, `gears-perf-server:<suite>`
- The build cache of Docker
- The logs in `target/perf/<suite>`

`docker system df` shows how much disk space Docker uses.
