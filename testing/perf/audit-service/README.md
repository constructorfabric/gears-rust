# Audit gear performance suite

Measures how fast the Audit gear takes, stores, and finds events
while its database grows. The results go to PerfTracker. See the [requirements](REQUIREMENTS.md).

## Run it

You need Docker, git, Python 3.9 or newer, and a running
[PerfTracker](https://github.com/perfguru87/perftracker) of the latest `master`. Everything else runs in containers: k6, the server, and
PostgreSQL. The first run builds the server, which takes several minutes.

```bash
python3 -m venv .venv
.venv/bin/pip install -r ../perfkit/requirements.txt
.venv/bin/python pt_suite_audit.py --quick --pt-title "Audit, quick"
```

Run the install command again if the suite says that perftrackerlib is too old.

Use `--quick` only to check that everything works. One worker then creates only 14 events, so its numbers differ by two or
three times between equal runs. Without `--quick`, the database grows to 1 million events. The
first rounds take about 100 seconds each, so 50 rounds take at least 1.5 hours, and more if tests get slower. Set `--time-limit` or
`--target` for a shorter run.

| Option | Default | Quick | Meaning |
|--------|---------|-------|---------|
| `--batch` | 10,000 | 1,000 | Events that each fill test (ingest) creates in a round |
| `--workers` | 1,8,64 | | Steps of a fill test. The batch is divided in proportion to them |
| `--target` | 1,000,000 | 10,000 | Stop at this number of events |
| `--time-limit` | none | | Start no new round after this many minutes |
| `--pause` | 2 | | Pause before each step, in seconds |
| `--short-pause` | 0.5 | | The same, but between the steps of one search test |
| `--probe-duration` | 10 | 5 | Duration of one probe test (a search here), in seconds |
| `--probe-loops` | 0 | | Stops a probe test earlier, after this number of requests of all its workers. 0 means no limit |
| `--profile` | small | | CPU, memory, and disk limits of the containers, see the [profiles](../perfkit/README.md#the-profiles) |

The database stays after a run: the next run needs `--new-db` (start empty) or `--existing-db` (continue at the number of stored
events), see [the database of a run](../README.md#the-database-of-a-run). `--keep` also leaves the containers running. `--help` shows the others. `--pt-to-file job.json` writes the results to a file and needs no PerfTracker server.

## The expected growth

The suite says how each chart should change when the database grows, see
[the expected growth](../perfkit/README.md#the-expected-growth). PerfTracker lists the charts with points out of the allowed zone under "Problems".

| Charts | Expected | Why |
|--------|----------|-----|
| Submit an event, rate | Flat, within 30% | One worker sends only a few events in a round, so this rate changes more than the others |
| Deliver an event, rate | Flat, within 20% | |
| Deliver an event, latency | Flat, within 30% | It is mostly the waiting time in the queue, and every round has the same `--batch` |
| The 50 latest events, and the filters A and B | Flat, within 30% | The matches are spread evenly, so a page needs the same number of events at every size |
| The filter C | Linear growth, within 30% | Its matches are only in the first round, so the server reads more events to find them |

## Read the results

The page of a job shows only a table. **For the charts, create a comparison**, also if it has only one job. Every test is a
chart with one point for each round, and the X-axis is the planned number of events before the test. Use the same `--batch` for jobs that you compare. Otherwise their
points do not match.

The names follow the [common pattern](../README.md#the-names-of-the-tests):

- `Filler, fixed load: submit a raw event, rate`: what Event Broker accepted. The same for `an enriched event`.
- `Filler, fixed load: deliver a raw event, rate`: what arrived in the audit storage. `latency`: from the creation of the event
  until its commit in the storage.
- `Probe, fixed load: get the 50 latest events, latency`: a search, with 1 and 16 workers. Each worker has its own tenant. There are
  three more searches, with a filter.
- The attributes of a test have the exact size of the database, p50, p99, and the smallest and largest page of a search.
- A black diamond is a point with errors: failed requests, events that were not stored, or searches that the gear stopped.

There are four ways to Grafana:

- **The icon above a chart** in a comparison opens the dashboard of this chart. It has the same chart, and below it the CPU,
  memory, disk, network, and PostgreSQL. Each dot is the 95th percentile of all samples during the load of one test. All charts have
  the size of the database as the X-axis. The filter `Comparison` limits the filter `Job`, and can be empty (`All`). The
  dashboard shows one job at a time.
- **The link of the job** opens the whole run over time. A vertical marker shows the start of each step.
- **The link of a test** (click the arrow of the test) opens the same dashboard at the time of this test.
- **The link `Audit gear performance`** of the job and of a comparison opens the dashboard of the gear: the stored events, the
  publish and search times, the waiting events, and the errors. It is [grafana/audit-perf.json](grafana/audit-perf.json). The
  suite sends it to PerfTracker at every start, see [the dashboard of a gear](../perfkit/README.md#the-dashboard-of-a-gear).

## What it leaves behind

A run stops its containers at the end. It keeps the database in the Docker volume `gears-perf-audit-service_database`, the image `gears-perf-server:audit-service`, the build cache of
Docker, and the logs of the server and of k6 in `target/perf/audit-service`.
