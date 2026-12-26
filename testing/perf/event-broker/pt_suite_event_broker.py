#!/usr/bin/env python3
"""Performance suite of Event Broker. See README.md."""

import json
import sys
import time
from dataclasses import dataclass
from functools import partial
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

# The first one, it checks the version of perftrackerlib
from perfkit import STEADY_LATENCY, STEADY_RATE, Filler, FixedLoad, GearSuite, Probe  # noqa: E402
from perftrackerlib.growth import ptResult, ptStep, splitBatch  # noqa: E402
from lib import world  # noqa: E402
from lib.database import Log  # noqa: E402

suite = GearSuite(
    "event-broker", "Event Broker", HERE, features="event-broker,static-tenants,static-authn,tr-authz,otel",
    databases=["types_registry", "event_broker", "event_log"], client=HERE / "client.Dockerfile", start_timeout=600,
    unit="events", batch=50_000, workers=[1, 8, 64], target=10_000_000,
    quick={"batch": 2000, "target": 8000},
)
# There are 12 probe tests with 3 steps each and 200 rounds, so each second here takes 2 hours of the whole run
suite.parser.set_defaults(probe_duration=5)
suite.parser.get_option("--workers").help = (
    "steps of every test. Each step of the publish test publishes an equal part of the batch, default %default"
)
suite.parser.add_option("--event-size", type=int, default=1024, help="bytes of an event, default %default")
suite.parser.add_option("--events-per-request", type=int, default=1, help="1 to 100, default %default")
suite.parser.add_option("--partitions", type=int, default=8, help="partitions of each topic, default %default")
suite.parser.add_option("--store-timeout", type=int, default=300,
                        help="longest time to store the events of one step (seconds), default %default")


# The loader of the broker works every 50 ms, so a read waits up to 50 ms, and its time jumps more than the one of a usual request
STEADY_READ = {"expected": "flat", "threshold": 50}
GROWING_READ = {"expected": "linear-growing", "threshold": 50}


def percentile(ordered: list, part: float) -> float:
    return round(ordered[min(len(ordered) - 1, int(len(ordered) * part))], 1) if ordered else 0


class Publish(Filler):
    """Publishes a batch of events of many tenants to all topics, step by step with more workers."""

    def fill(self, options, size, load):
        # With parts in proportion to the workers, one worker would publish for less than a second, and its results would
        # only show how long the outbox of the broker takes to wake up
        parts = splitBatch(options.batch, options.workers, equal=True)
        first = size + sum(events for workers, events in parts.items() if workers < load.clients)
        charts = [self.chart(load, "submit an event", "rate"), self.chart(load, "store an event", "rate"),
                  self.chart(load, "store an event", "latency")]
        yield ptStep(self.step_name(load, "publish events"),
                     partial(self.measure, options, first, size, load.clients, parts[load.clients], charts), charts,
                     self.load_text(options))

    def load_text(self, options) -> str:
        return (
            f"All workers together publish events of {options.event_size} bytes for {sum(world.TENANTS.values())} tenants to "
            f"{len(world.ALL_TOPICS)} topics, {options.events_per_request} in a request."
        )

    def measure(self, options, first, size, workers, events, charts):
        before = log.size()
        k6 = load.run(
            "publish.js", f"publish-{workers}", {"test": "publish", "workers": workers, "size": size},
            url=stack.server_url, token=world.PUBLISHER_TOKEN, source=f"perf-{size}-{workers}", workers=workers,
            first=first, events=events, event_size=options.event_size, events_per_request=options.events_per_request,
            timeout="60m",
        )
        accepted = k6.get("eb_accepted_events")
        begin, end = k6.begin.timestamp(), k6.end.timestamp()
        finished = log.wait_for(before["db_events"] + accepted, options.store_timeout)
        stored = log.events() - before["db_events"]
        latencies = log.latencies()
        common = {
            # An event that Event Broker accepted must be in the log
            "errors": events - accepted + abs(accepted - stored), "loops": events, "cmdline": k6.cmdline,
            # The server works until the last event is stored
            "begin": begin, "end": max(end, finished),
        }
        load_text = self.load_text(options)
        submission, rate, latency = charts
        yield ptResult(*submission, accepted / (end - begin), "events/sec", attribs=before,
                     description=f"{load_text} The result is the rate of the events that Event Broker accepted.", **common,
                     **STEADY_RATE)
        yield ptResult(*rate, stored / (finished - begin), "events/sec", attribs=before,
                     description=f"{load_text} The result is the rate of the events that arrived in the event log.", **common,
                     **STEADY_RATE)
        yield ptResult(
            *latency, percentile(latencies, 0.95), "ms, p95", less_better=True,
            attribs={**before, "p50": percentile(latencies, 0.5), "p99": percentile(latencies, 0.99),
                     "measured_events": len(latencies)},
            description=f"{load_text} The result is the time from the creation of an event until its commit in the event log.",
            **common, **STEADY_LATENCY,
        )


@dataclass
class Read(Probe):
    """Reads the latest events of tenants of one size, in topics of the same size, step by step with more workers.

    Each step gives the rate of the reads and their latency. The first step also gives the latency of the first read of
    every tenant: the broker keeps what it has read in memory for up to a minute, so the first read always needs the
    database, and the others seldom do."""

    size: str
    filter: world.Filter

    @property
    def tag(self) -> str:
        title = f", {self.filter.title}" if self.filter.title else ""
        return f"get the {world.PAGE} latest events, {self.size} tenant and topic{title}"

    def growth(self) -> tuple:
        """What to expect from the repeated reads and from the first read.

        The time depends on the distance to the 50th event from the end of the log, see `scanned_events`. A large tenant always
        has 50 new events that match, so the distance stays the same. A small one still needs the events from before the first
        round, and they get further away with every round. Then the repeated reads are not always in the cache, and have no
        simple shape. A medium tenant with the filter B gets its 50 new events in the middle of a full run, so it has none too."""
        if self.size == "small" or (self.size == "medium" and self.filter is world.FILTER_C):
            return {}, GROWING_READ
        if self.size == "medium" and self.filter is world.FILTER_B:
            return {}, {}
        return STEADY_READ, STEADY_READ

    def probe(self, options, size, load):
        charts = [self.chart(load, self.tag, "rate"), self.chart(load, self.tag, "latency")]
        if load.clients == options.workers[0]:
            # The first reads are before the load of the first step, one after another. So they always have one worker
            charts.append(self.chart(next(FixedLoad(1).at(options, size)), self.tag, "latency of the first read"))
        yield ptStep(self.step_name(load, self.tag), partial(self.measure, options, size, load.clients, charts), charts,
                     self.description(load.clients),
                     # More workers do the same. The step before has left no work behind
                     pause=None if load.clients == options.workers[0] else options.short_pause)

    def description(self, workers: int) -> str:
        who = "One worker reads" if workers == 1 else f"{workers} workers read at the same time"
        return (
            f"{who} the {world.PAGE} latest events of one type in one topic for {self.size} tenants, one read after "
            f"another, {self.filter.title or 'without a filter'}. A read is: to join a consumer group, to set the position, "
            "to get the whole page from the stream, and to leave the group."
        )

    def measure(self, options, size, workers, charts):
        before = log.size()
        started = time.time()
        chosen = [reader for reader in readers if (reader.size, reader.filter) == (self.size, self.filter)]
        pages = [log.latest_page(reader) for reader in chosen]
        with_first = workers == options.workers[0]
        k6 = load.run(
            "read.js", f"read-{workers}-" + "".join(c if c.isalnum() else "-" for c in self.tag.lower()),
            {"test": self.tag, "workers": workers, "size": size},
            url=stack.server_url, page=world.PAGE, interest=json.dumps(self.filter.interest),
            readers=json.dumps([
                {"token": reader.token, "topic": reader.topic, "type": reader.type, **page} for reader, page in zip(chosen, pages)
            ]),
            workers=workers, first=int(with_first), duration=options.probe_duration, loops=options.probe_loops,
        )

        def ms(kind, value, part="read"):
            return round(k6.get(f"eb_{kind}_{part}_duration", value), 1)

        def details(kind):
            return {
                **before, **{name: ms(kind, f"p({name[1:]})") for name in ("p50", "p95", "p99")}, "max": ms(kind, "max"),
                **{f"{part}_p50": ms(kind, "p(50)", part) for part in ("join", "seek", "stream")},
                # The broker reads all of them to find the page, also the events of other tenants
                "scanned_events": round(sum(page["end"] - page["start"] for page in pages) / len(pages)),
                "tenants": len(chosen),
            }

        errors = k6.get("eb_failed_requests") + k6.get("eb_wrong_pages")
        description = self.description(workers)
        common = {
            # Without a single consumer group there was no test, and k6 has no times
            "begin": k6.begin.timestamp() if k6.begin else started, "end": k6.end.timestamp() if k6.end else time.time(),
            "cmdline": k6.cmdline,
        }
        rate, repeated, *first = charts
        repeated_growth, first_growth = self.growth()
        reads = ms("repeated", "count")
        # Only the time of the repeated reads, without the first ones
        seconds = (k6.get("eb_repeat_finished", "max") - k6.get("eb_repeat_started", "min")) / 1000
        # Without a single good page there is no result
        failed = errors + (not reads)
        yield ptResult(
            *rate, round(reads / seconds, 1) if seconds > 0 else 0, "reads/sec", loops=reads, errors=failed,
            attribs=details("repeated"),
            description=f"{description} The result is the number of the whole reads of all workers in a second.", **common,
            **repeated_growth,
        )
        yield ptResult(
            *repeated, ms("repeated", "p(95)"), "ms, p95", less_better=True, loops=reads, errors=failed,
            attribs=details("repeated"),
            description=f"{description} The result is the time of a whole read. The broker has read these events before, so "
                        "most of them come from its cache.", **common, **repeated_growth,
        )
        if first:
            loops = ms("first", "count")
            yield ptResult(
                # There are only a few first reads in a test, too few for p95
                *first[0], ms("first", "p(50)"), "ms, p50", less_better=True, loops=loops, errors=errors + (not loops),
                attribs=details("first"),
                description=f"{self.description(1)} The result is the time of the first read of each tenant, before the "
                            "load of the other workers. It comes from the database.", **common, **first_growth,
            )


TESTS = [Publish(), *(Read(size, wanted) for wanted in world.FILTERS for size in world.SIZES)]


def create_first_events(options):
    """Without them, the small tenants would have no full page for most of the run."""
    expected = len(readers) * world.SEED
    k6 = load.run("seed.js", "seed", {"test": "seed"}, url=stack.server_url, token=world.PUBLISHER_TOKEN,
                  event_size=options.event_size)
    log.wait_for(expected, options.store_timeout)
    if k6.get("eb_accepted_events") != expected or log.events() != expected:
        raise RuntimeError(f"only {log.events()} of the first {expected} events are stored")
    log.latencies()


if __name__ == "__main__":
    options = suite.parse()
    if not 1 <= options.events_per_request <= 100:
        suite.parser.error("--events-per-request must be from 1 to 100")
    readers = world.readers(options.partitions)
    with suite.server(partial(world.configure, partitions=options.partitions, all_readers=readers)) as stack:
        (suite.work / "k6/world.json").write_text(json.dumps(world.for_k6(readers)))
        load = suite.k6()
        log = Log(stack.connect("event_log"), stack.connect("event_broker"), readers)
        if log.topics() != len(world.ALL_TOPICS):
            raise RuntimeError(f"only {log.topics()} of {len(world.ALL_TOPICS)} topics are ready")
        suite.describe_gear(
            storage=log.version(), topics=len(world.ALL_TOPICS),
            event_types=sum(len(topic.types) for topic in world.ALL_TOPICS), tenants=sum(world.TENANTS.values()),
            partitions=options.partitions, event_size=options.event_size, events_per_request=options.events_per_request,
        )
        first = len(readers) * world.SEED
        if options.existing_db:
            if log.events() < first:
                raise RuntimeError(f"the log has only {log.events()} events, not even the first {first}. Use --new-db")
            # Finds the latest page of every reader. It reads all events of their partitions once, so it takes
            # minutes with a large log
            log.latencies()
        else:
            create_first_events(options)
        # The first events are not a part of the volume, see README.md
        code = suite.run(TESTS, start=suite.start_volume(log.events() - first), volume=log.volume)
    sys.exit(code)
