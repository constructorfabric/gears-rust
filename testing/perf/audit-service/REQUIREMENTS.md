# Audit service performance suite: requirements

Status: prototype built, 2026-12-23. The common part is in [perfkit](../perfkit/README.md), so that suites of other gears can use it.

## 1. Goal

One command measures the Audit gear while its
database grows, and uploads the results to PerfTracker. We want to see:

1. How fast events are submitted, and how long they take to reach the audit storage.
2. The same for enriched events.
3. How long typical searches take.
4. How all of this changes when the database grows, and between two versions of the gear.

The suite looks like a typical [perftracker-lib](https://github.com/perfguru87/perftracker-lib) suite: a short Python
file that creates a `ptSuite`, runs tests, adds a `ptTest` for each result, and uploads. **k6 creates the load.** Python
only starts k6 and reads its results.

Not in scope: the 1 billion events of the PRD, a CI gate, tests of lost events, and storage other than
PostgreSQL.

## 2. Terms

| Term | Meaning |
|------|---------|
| Raw event | An audit event, published to Event Broker with `POST /cf/event-broker/v1/events` |
| Enriched event | A raw event and one enrichment for it. The enrichment is a second event, in its own topic |
| Worker | One k6 virtual user. It sends its next request after the answer to the previous one |
| `BATCH` | The number of events that one ingest test creates, for all worker counts together |
| Round | One pass through the whole list of tests |
| DB size | The planned number of events in the audit storage before a test, for example `100000` |

The Audit gear has no REST call to create events. It reads them from Event Broker, so ingest has two results:
**submitted** (Event Broker answered) and **delivered** (the event is in the audit storage).

## 3. How I read the request

Five points of the request were unclear. Point 1 is confirmed. Please correct the others if they are wrong.

| # | Request | Used here | Why |
|---|---------|-----------|-----|
| 1 | Shares of `BATCH`: 1/(1+8+64), 16/(1+8+64), 256/(1+8+64) | **1/73, 8/73, 64/73** | **Confirmed.** The sum is exactly `BATCH`. One worker creates the least, and 64 workers create most of the volume |
| 2 | X-axis is the rate, Y-axis is the DB size | **X is the DB size, Y is the rate** | PerfTracker always draws the score on the Y-axis and the test category on the X-axis |
| 3 | GET test 5 is the same as GET test 1 | Test 5 is **"50 latest events in 16 tenants"** | It completes the pattern of tests 6 to 8 |
| 4 | "Enriched events" | The same worker publishes the raw event and then its enrichment | The gear does not enrich events itself |
| 5 | A point for every `BATCH`, 100 points up to 1 M events | A round adds `BATCH` raw **and** `BATCH` enriched events, so each chart gets **50 points** up to 1 M | Both tests create `BATCH` events. With `--batch 5000`, a chart has 100 points |

## 4. Tests

### 4.1 Ingest

Each of the two ingest tests creates `BATCH` events in a round, 10,000 by default. The worker counts are a setting:

| Workers | Tenants | Share | Events with the default `BATCH` |
|---------|---------|-------|------|
| 1 | 1 | 1/73 | 137 |
| 8 | 8 | 8/73 | 1,096 |
| 64 | 64 | 64/73 | 8,767 |

- **ING-1.** Run the three rows one after another, first with raw events and then with enriched events.
- **ING-2.** Each worker uses its own tenant. The three rows always add up to exactly `BATCH`. If the shares are not whole
  numbers, the row with 64 workers takes the rest.
- **ING-3.** One request carries one event by default. `--events-per-request` can raise it to 100, the limit of
  Event Broker.
- **ING-4.** The average raw event is about 2 KiB, as in the PRD. The size is configurable.
- **ING-5.** Before the next step starts, all events of the current step must be delivered. Otherwise the backlog of one
  step makes the next one slower. If this takes longer than a configurable limit, the step fails.
- **ING-6.** The suite counts the stored events and compares the number with the sent ones. A missing event is an error.

### 4.2 Search

Every test asks for `limit=50`, newest first.

| # | Test | Tenants | Workers |
|---|------|---------|---------|
| GET-1 | Latest events | 1 | 1 |
| GET-2 | Filter A | 1 | 1 |
| GET-3 | Filter B | 1 | 1 |
| GET-4 | Filter C | 1 | 1 |
| GET-5 | Latest events | 16 | 16, one for each tenant |
| GET-6 | Filter A | 16 | 16 |
| GET-7 | Filter B | 16 | 16 |
| GET-8 | Filter C | 16 | 16 |

| Filter | Condition | Expected cost |
|--------|-----------|-----|
| A, simple | `actor/id eq ...` | Low: has an index |
| B, heavier | `tags/any(t: t eq 'security') and outcome eq 'failure'` | Medium: a second table, and a column without an index |
| C, heaviest | `contains(subject_label, '...')` | High: no index, reads the events of the tenant one by one |

The order of cost comes from the design of the gear. A run with a large database must confirm it.

- **GET-R1.** Each test runs for 10 seconds, so that the resource usage has enough samples. The duration is a setting. An optional
  setting limits the number of requests. Each worker first sends 3 requests that are not counted.
- **GET-R2.** The reader belongs to the root tenant, and every request also has `subject_tenant eq <tenant>`. Each search
  writes an audit event into the tenant of the **reader**. A reader from the tested tenant would soon find mostly
  its own searches in "latest 50". A round has thousands of searches, so the suite removes these audit events before the next
  ingest test. Otherwise the DB size on the X-axis would be wrong.
- **GET-R3.** The created events have matches for each filter: every 5th for A, every 16th for B.
- **GET-R4.** The matches for filter C are only in the **first round**. A search stops when its page is full, so evenly spread
  matches would give the same time at every DB size.
- **GET-R5.** The gear stops a search after 10 seconds and can then return a short page with status 200 and a cursor. This is
  an error. Without this check, a slow search looks fast.
- **GET-R6.** With a small `BATCH`, a tenant can have fewer than 50 matches. The page is then short but complete, which is not an error. The
  smallest and the largest page are attributes of the test.

## 5. What is measured

| Result | Definition | Unit |
|--------|------------|------|
| Submission rate | Events that Event Broker accepted / time from the first request to the last answer. For enriched events, a pair counts as one | events/sec |
| Delivery rate | Delivered events / time from the first event to the last commit in the storage | events/sec |
| Delivery latency, raw | From `occurred_at`, which k6 sets just before it sends the event, to the commit in the storage | ms, p95 |
| Delivery latency, enriched | From `occurred_at` to the later commit of the event and its enrichment | ms, p95 |
| Search latency | Duration of the HTTP request, measured by k6 | ms, p95 |
| Errors | Failed requests, missing events, and searches that the gear stopped | count |

- **MES-1.** The time of the commit comes from PostgreSQL (`track_commit_timestamp`), for all events of the step. It is exact for
  events and for enrichments. `stored_at` is set before the insert, and enrichments have no time of arrival at all.
- **MES-2.** The suite reads it with SQL. Reading with the REST API would write more audit events during the test.
- **MES-3.** p50 and p99 are saved as attributes of each test, but do not get their own charts.
- **MES-4.** All containers run on one host, so they share one clock.

**Known limit of the delivery latency:** workers send as fast as they can, but the gear stores events one by one today
([gears-rust#5814](https://github.com/constructorfabric/gears-rust/issues/5814)). If events arrive faster than they are
stored, the latency is mostly **waiting time in the queue** and grows with `BATCH`. It is comparable between versions with
the same `BATCH`, but it does not check the PRD target of 10 seconds. That needs a test with a fixed rate (question 2).

## 6. The loop

The suite repeats the whole list of tests, and the database grows by itself. Every round adds one point to every chart:

```text
round 1:  raw ingest, enriched ingest, 8 GET tests
round 2:  raw ingest, enriched ingest, 8 GET tests
...       until the target size or the time limit
```

- **LOOP-1.** The database is empty at the start. The run stops at `--target` events, or starts no new round after `--time-limit`.
- **LOOP-2.** The DB size is the test category, as text such as `100000 events`. It is the planned number and not the
  exact one, because PerfTracker compares two jobs only where the categories are equal.
- **LOOP-3.** The exact number of events and the size in MB before each test are saved as test attributes. They include one
  audit event for every search.
- **LOOP-4.** A chart needs at least 4 rounds. PerfTracker draws bars for fewer points.
- **LOOP-5.** There is a pause before each step, 2 seconds by default, and 0.5 seconds between the steps of one search test.
- **LOOP-6.** The loop is not specific to the Audit gear. A suite gives only its list of tests and its defaults.
- **LOOP-7.** The suite plans all rounds before the first load: it lists the steps and their charts without running them. The progress
  is the part of the planned results that are ready, and the charts of a running job have the X-axis of the whole run.

| Setting | Default | `--quick` |
|---------|---------|-----------|
| `--batch` | 10,000 | 1,000 |
| `--workers` | 1,8,64 | 1,8,64 |
| `--target` | 1,000,000 | 10,000 |
| `--time-limit` | none | none |
| `--pause` | 2 s | 2 s |
| `--short-pause` | 0.5 s | 0.5 s |
| `--probe-duration` | 10 s | 5 s |
| `--probe-loops` | no limit | no limit |

## 7. Results in PerfTracker

One run is one job. Every row below is one chart for each tag, with the DB size on the X-axis. When two jobs are compared, each
job is one line.

| Group | Tag (chart) | Metric | Better |
|-------|-------------|--------|--------|
| `Filler, fixed load: submit a raw event, rate` | The group and the load: `..., 1 worker` / `8 workers` / `64 workers` | events/sec | higher |
| `Filler, fixed load: deliver a raw event, rate` | The same | events/sec | higher |
| `Filler, fixed load: deliver a raw event, latency` | The same | ms, p95 | lower |
| `Filler, fixed load: submit an enriched event, rate` | The same | events/sec | higher |
| `Filler, fixed load: deliver an enriched event, rate` | The same | events/sec | higher |
| `Filler, fixed load: deliver an enriched event, latency` | The same | ms, p95 | lower |
| `Probe, fixed load: get 50 events, filter A (actor), latency` | `..., 1 worker` for GET-1 to GET-4, and `..., 16 workers` for GET-5 to GET-8. Each worker has its own tenant | ms, p95 | lower |

The names follow the [common pattern of all suites](../README.md#the-names-of-the-tests).

This gives 18 ingest charts and 8 search charts. PerfTracker shows them in a comparison, which can also have only one job.

- **PT-1.** Every test has a link to Grafana with the time range of this test. The job has a link for the whole run. Every chart of a
  comparison has an icon that opens the same chart in Grafana.
- **PT-2.** The job has the git commit, a flag for uncommitted changes, the build profile, the storage engine, `BATCH`,
  the number of partitions, and the CPU and RAM of the machine that runs the test. On macOS, it is the virtual machine of
  Docker, not the computer.
- **PT-3.** The suite uploads after each round, so a run that stops early keeps its results.
- **PT-4.** The server log is attached to the job. The last k6 summaries stay in `target/perf`.
- **PT-4a.** The suite registers its computer on the page `Hosts` of PerfTracker, with the profile of its hardware and OS. The job
  refers to this host.
- **PT-5.** The suite accepts the usual `--pt-*` options. The default server is `http://localhost:8033`, and the default project
  is `Default project`.
- **PT-6.** With `--pt-to-file`, the suite works without a PerfTracker server.

**Limit:** 1, 8, and 64 workers are three charts, not three lines in one chart. In PerfTracker, a line is a job.

## 8. Metrics in VictoriaMetrics and Grafana

PerfTracker keeps the final numbers. Grafana shows what happened during the run.

- **VM-1.** Metrics of **every container** of the test, about twice per second: the client, the server, the database, the collectors, and
  the containers of PerfTracker (server, database, nginx, Grafana, VictoriaMetrics). Other projects on the computer are left out.

  | Resource | Metrics |
  |----------|---------|
  | CPU | total, user, system, share of time waiting for a CPU |
  | Memory | used, free until the limit, file cache |
  | Disk | read and write IOPS, bytes, share of time waiting for the disk |
  | Network | bytes and packets, both ways |

- **VM-2.** The same for the Docker host, with all CPU modes and the **queue of the disk**. Containers share one disk, so the queue exists
  only for the host.
- **VM-2a.** CPU, memory, disk traffic, and disk requests of the **whole computer**, about twice per second. On macOS, the Docker host
  is a virtual machine with only a part of the CPUs and the memory.
- **VM-3.** The standard metrics of PostgreSQL: commits, rollbacks, deadlocks, connections, rows, cache hits, read time, database size,
  WAL, checkpoints, locks, temporary files, and the slowest statements.
- **VM-4.** Live metrics of k6 and of the Audit gear. The gear has its own dashboard, `Audit gear performance`.
- **VM-5.** There are two dashboards with the same charts. The server, the database, the client, and all containers of PerfTracker together have a
  row each, with CPU, memory, disk traffic, and network. Below them are the rows of the host and of PostgreSQL.
  - `Performance: one chart` has one chart of PerfTracker, and the usage during its tests. X is the DB size everywhere.
  - `Performance: whole run` has time as the X-axis and a vertical marker for each step. It also has all result charts.
- **VM-5d.** In `Performance: one chart`, each dot is the 95th percentile of the samples **during the load of this test**. The start of k6,
  the pause, and the waiting after a GET test do not count. The time of a GET test is from its first to its last measured request.
  The time of an ingest test is from its first request until its last event is stored.
- **VM-5a.** The main chart stays at the top of the page while the user scrolls.
- **VM-5b.** A dashboard shows one job at a time. The filter `Comparison` limits the filter `Job`, and can be empty.
  PerfTracker opens a dashboard with its comparison selected.
- **VM-5c.** A run creates no dashboard of its own. The job and the chart are parameters in the URL, and PerfTracker builds the link.
  The suite sends the dashboard of the gear to PerfTracker at the start. PerfTracker writes it to Grafana only if it is new or changed.
- **VM-6.** All metrics have the label `run`. No label contains an event ID.
- **VM-7.** VictoriaMetrics deletes data after 90 days by default, so older links show no data.
- **VM-8.** If VictoriaMetrics is not available, the suite prints a warning and continues without metrics.

## 9. Tested server

- **SRV-1.** The client, the server, and the database run in containers. `--profile` sets the CPUs, the memory, and the disk of the
  server and the database from a [profile of perfkit](../perfkit/README.md#the-profiles). The default is `small`: 2 CPUs and 8 GB each,
  as a cloud VM of this size. The client always has 4 CPUs and 2 GB. The job has the profile and the limits.
- **SRV-2.** The suite builds `cf-gears-example-server` with the **release** profile. Each run starts with new containers and
  empty databases, and removes them at the end.
- **SRV-3.** All gears keep their data in PostgreSQL, also Event Broker with its event log. The
  [configuration](../perfkit/stack/postgresql.conf) is tuned for performance, but keeps every setting that protects data after a crash.
- **SRV-4.** Both audit topics have 32 partitions, as the README of the gear asks.
- **SRV-5.** Authentication is on. The setup of tenants, tokens, and permissions follows the
  E2E suite, with 64 tenants. It needs the feature `audit-service-test-authz`,
  because `static-authz` lets the gear read only the events of the root tenant.

## 10. How it is used

```bash
python3 testing/perf/audit-service/pt_suite_audit.py --quick --pt-title "Audit, quick"
```

- **USE-1.** The settings of section 6, `--event-size`, `--events-per-request`, `--skip-build`, `--keep`, and the `--pt-*` options.
- **USE-2.** The suite needs Docker and Python. It installs nothing on the computer. k6 and the build tools are in the containers.
- **USE-3.** The list of tests in the Python file is short and easy to read. Adding a search test takes one line.
- **USE-4.** The exit code is not zero if a test has errors.

```text
testing/perf/perfkit/         # for all gears
  gear.py                     # the suite: the server for the time of the run, its configuration, the job
  stack.py                    # all containers
  stack/                      # Docker files, the profiles, PostgreSQL, collectors
testing/perf/audit-service/   # for the Audit gear
  pt_suite_audit.py           # the list of tests
  lib/                        # tenants, server configuration, SQL measurements
  k6/ingest.js, k6/search.js
  config/server.yaml
  grafana/audit-perf.json     # dashboard of the gear
```

- k6 is AGPL-3.0. We use it as a separate program. Whether AGPL tools are allowed as separate programs is still an open decision.
- The suite needs `perftrackerlib` 0.12 and the PerfTracker server. The dashboard of the gear needs PerfTracker 0.5.2 or 1.0.0-alpha.3. The library has what is not
  specific to gears: the profile and the load of the host, the metrics for Grafana, the loop of the rounds, the limits of the containers, the k6 runner, and the upload.

## 11. Done when

1. `--quick` runs from start to end with one command, and creates one PerfTracker job.
2. The job has the 26 charts of section 7, with one point for each round on a numeric X-axis.
3. Comparing two jobs shows two lines in each chart.
4. The Grafana links of the job and of each test open the dashboard with data of this run.
5. Stopping the audit storage during an ingest test gives a failed test, and not a good number.

## 12. Questions

1. **Are readings 2 to 5 in section 3 correct?**
2. **Do we also need a fixed-rate ingest test?** It would check the 10-second target of the PRD without the queue effect of
   section 5. *Proposal: yes, but after the prototype.*

The step with one worker is short on purpose: 137 events, or only 14 with `--quick`. Two equal `--quick` runs differed by two to
three times in this step, so `--quick` only checks that the suite works.
