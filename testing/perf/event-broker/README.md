# Event Broker performance suite

Measures how fast [Event Broker](../../../gears/system/event-broker/docs/PRD.md) takes, stores, and returns events while its event log
grows to 10 million events. It uses the common part of all suites, [perfkit](../perfkit/README.md), and sends the results to PerfTracker.

## Run it

You need Docker, git, Python 3.9 or newer, and a running
[PerfTracker](https://github.com/perfguru87/perftracker) of the latest `master`. Everything else runs in containers. The first run
builds the server, which takes many minutes.

```bash
python3 -m venv .venv
.venv/bin/pip install -r ../perfkit/requirements.txt
.venv/bin/python pt_suite_event_broker.py --quick --pt-title "Event Broker, quick"
```

Use `--quick` only to check that everything works. Without it, the suite runs 200 rounds, so each chart has 200 points.

**The default run needs most of a day and about 30 GB of free space in Docker.** This is an estimate from the first 100,000 events on a
MacBook Pro, not a measured full run:

- **Time:** a round takes about 4.9 minutes, so 200 rounds take about 16 hours. They take longer if Event Broker becomes slower
  as the log grows. Reading is about 4.2 minutes of each round: 12 tests with 3 steps each, and a step takes `--probe-duration`
  and about 2 seconds more. For a shorter run, set `--probe-duration`, or fewer `--workers`.
- **Space:** about 2 KB per event in the log, up to 8 GB for the write-ahead log of PostgreSQL, and 2 to 3 GB for the outbox. The outbox
  keeps stored events until its cleanup, which runs once an hour.

`docker system df` shows what Docker uses. For a shorter run, set `--target` or `--time-limit`.

| Option | Default | Quick | Meaning |
|--------|---------|-------|---------|
| `--batch` | 50,000 | 2,000 | Events that a round publishes |
| `--workers` | 1,8,64 | | Steps of every test. Each step of the publish test publishes an equal part of the batch |
| `--target` | 10,000,000 | 8,000 | Stop at this number of events |
| `--time-limit` | none | | Start no new round after this many minutes |
| `--probe-duration` | 5 | | Duration of one step of a probe test (a GET test here), in seconds |
| `--pause` | 2 | | Pause before each step, in seconds |
| `--short-pause` | 0.5 | | The same, but between the steps of one GET test |
| `--event-size` | 1024 | | Bytes of an event |
| `--events-per-request` | 1 | | 1 to 100. The events of a request have the same tenant and topic |
| `--partitions` | 8 | | Partitions of each topic. 8 is the default of Event Broker |
| `--profile` | small | | CPU, memory, and disk limits of the containers, see the [profiles](../perfkit/README.md#the-profiles) |

`--help` shows the others. `--pt-to-file job.json` writes the results to a file and needs no PerfTracker server.

## The data

The numbers are in [lib/world.py](lib/world.py). The server knows all topics, types, and tenants before the first event.

**100 topics with 1,000 event types.** A topic has a number of types, and independently of it a size:

| Topics | With 1 type | With 10 types | With 100 types | Events per topic, of 10 million |
|--------|-------------|---------------|----------------|--------------------------------|
| Small: 60 | 30 | 27 | 3 | 12,000 |
| Medium: 30 | 15 | 14 | 1 | 87,000 |
| Large: 10 | 5 | 4 | 1 | 668,000 |

**10,000 tenants:**

| Tenants | Part of all events | Events per tenant, of 10 million |
|---------|--------------------|---------------------------------|
| Small: 9,000 | 10% | 110 |
| Medium: 900 | 30% | 3,300 |
| Large: 100 | 60% | 60,000 |

A tenant sends half of its events to its **home**, which is one type in one topic of its own size. The other half goes to all topics,
and large topics get more of it. The number of an event decides its tenant, topic, and type, so equal runs create equal data.

A platform service publishes for all tenants. Every reader is a user of its own tenant. Access is checked by `tr-authz`, with the
tree of tenants.

## The tests

One round is one point in every chart. The names follow the [common pattern](../README.md#the-names-of-the-tests):

1. **Publish** `--batch` events with 1, 8, and 64 workers, one after another, a third of the batch each. Each step gives three
   results:
   - `Filler, fixed load: submit an event, rate`: what Event Broker accepted (status 202).
   - `Filler, fixed load: store an event, rate`: what arrived in the event log. Event Broker stores events after it has answered.
   - `Filler, fixed load: store an event, latency`: from the creation of an event until its commit, p95. It comes from the partitions of the readers. The
     workers send as fast as they can. If that is faster than the rate of storing, the latency is mostly the waiting time in the queue.
2. **Get the 50 latest events**, 12 tests: a small tenant in a small topic, a medium one in a medium topic, and a large one in a large
   topic, each without a filter and with the filters A, B, and C. Each test runs with 1, 8, and 64 workers, one after another
   (`--workers`). `Probe, fixed load: get the 50 latest events, small tenant and topic` has these results:
   - **`rate`:** whole reads of all workers in a second, for each number of workers. The workers read the pages of the 12
     tenants again and again for `--probe-duration`. Most of these events come from the cache of the broker.
   - **`latency`:** the time of one of these reads, p95, for each number of workers.
   - **`latency of the first read`:** before the load of the first step, the 12 tenants read their page once, one after
     another, p50. Event Broker has none of these events in memory, so they come from the database. This is the chart that shows
     the effect of a growing log.

   With more workers than tenants, several workers read the page of one tenant at the same time. Each worker has its own
   consumer groups, because the members of one group would share the partitions.

| Filter | Selector of the subscription | Finds |
|--------|------------------------------|-------|
| none | One topic, one event type, one tenant | |
| A | `subject_types` with one exact type | Every 5th event |
| B | `ownership_filter: only_mine` | Every 16th event |
| C | `subject_types` with a wildcard | Every 50th event |

### How a consumer gets the latest events

Event Broker has no request for the latest events. A consumer reads a log forward from a position. So the suite finds the position 50
matching events before the end of the log, and one GET is what a consumer does: it joins a consumer group, sets the position (`:seek`), and
reads the stream (`events:sse`) until it has 50 events. The result is the time of all three. The attributes of the test have each of
them, and `scanned_events`: how many events the broker reads to find 50. It also reads the events of other tenants in the same partition.

- The cache keeps a partition for up to a minute after the last read. So each of the 144 readers has a partition of its own, and no
  test warms the cache for another one. With fewer than 8 `--partitions`, there are fewer readers.
- A first read waits up to 50 ms for the next round of the loader of the broker (`loader.tick_ms`). This is most of its time in a small log.
- Before the first round, each reader gets 250 events, 36,000 in total, so that every page is full from the beginning. They are not part
  of `--target` and of the X-axis, but the attribute `db_events` has them.
- The suite checks that each page has 50 events and ends with the right one. Everything else is an error.

**What is not tested:** publishing with `Prefer: wait`, registered producers with deduplication, more than one instance of the broker, and
many consumers at the same time. All settings of the broker are the defaults, also its database pools with 10 connections.

**Filters with expressions are not tested.** Event Broker accepts `filter: { engine, expression }` in a subscription, but
[ignores it today](../../../gears/system/event-broker/docs/ADR/0005-subscription-filter-typing.md). A test with it would show the time
without a filter. When the broker evaluates it, add a `Filter` to `lib/world.py`.

## The expected growth

The suite says how the charts should change when the log grows, see
[the expected growth](../perfkit/README.md#the-expected-growth). PerfTracker lists the charts with points out of the allowed zone under "Problems".

| Charts | Expected |
|--------|----------|
| `submit an event`, `store an event`: rate | Flat, within 20% |
| `store an event`: latency | Flat, within 30% |
| Reads of a large tenant, and of a medium one without a filter and with the filter A | Flat, within 50%. The broker always reads about the same number of events to find 50 |
| Latency of the first read of a small tenant, and of a medium one with the filter C | Linear growth, within 50%. The tenant has fewer than 50 new events, so its page begins before the first round, and the way to it gets longer |

The threshold of the reads is large because the loader of the broker works every 50 ms. These charts have no expectation: the repeated
reads of the tenants in the last row, because they come from the cache only sometimes, and all reads of a medium tenant with the
filter B, because it gets 50 new events only in the middle of a full run.

## Read the results

**For the charts, create a comparison in PerfTracker**, also if it has only one job. The X-axis is the planned number of events before the
test. The attributes have the exact number of events and the size of both databases. The
[audit suite](../audit-service/README.md#read-the-results) explains the ways to Grafana.

The link `Event Broker performance` of the job opens the dashboard of the gear: the accepted and stored events, the publish time,
the parts of a read, the oldest event that is not stored yet, and the errors. It is
[grafana/event-broker-perf.json](grafana/event-broker-perf.json). The suite sends it to PerfTracker at every start, see
[the dashboard of a gear](../perfkit/README.md#the-dashboard-of-a-gear).

## What it leaves behind

A run stops its containers at the end. It keeps the database in the Docker volume `gears-perf-event-broker_database`: the next run needs
`--new-db` or `--existing-db`, see [the database of a run](../README.md#the-database-of-a-run). With `--existing-db`, the suite reads all events of
the readers once to find their latest pages, which takes minutes with a large log. It also keeps the images `gears-perf-server:event-broker` and
`gears-perf-client:event-broker`, the build cache of Docker, and the logs in `target/perf/event-broker`.

The client is k6 with the extension [xk6-sse](https://github.com/phymbert/xk6-sse) (Apache-2.0), see [client.Dockerfile](client.Dockerfile). k6 itself
cannot read a stream that has no end.
