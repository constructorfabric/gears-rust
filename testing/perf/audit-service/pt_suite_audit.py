#!/usr/bin/env python3
"""Performance suite of the Audit gear. See README.md."""

import json
import sys
from dataclasses import dataclass
from functools import partial
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

# The first one, it checks the version of perftrackerlib
from perfkit import (  # noqa: E402
    GROWING_LATENCY, STEADY_LATENCY, STEADY_RATE, Filler, FixedLoad, GearSuite, Probe,
)
from perftrackerlib.growth import ptResult, ptStep, splitBatch  # noqa: E402
from lib import world  # noqa: E402
from lib.database import Database  # noqa: E402

suite = GearSuite(
    "audit-service", "Audit gear", HERE,
    features="postgres-audit-storage,audit-service-test-authz,static-tenants,static-authn,static-authz,otel",
    databases=["types_registry", "event_broker", "event_log", "audit_gear", "audit_storage"],
    unit="events", batch=10_000, workers=[1, 8, 64], target=1_000_000,
    quick={"batch": 1000, "target": 10_000, "probe_duration": 5},
)
suite.parser.add_option("--event-size", type=int, default=2048, help="bytes of a raw event, default %default")
suite.parser.add_option("--events-per-request", type=int, default=1, help="1 to 100, default %default")
suite.parser.add_option("--delivery-timeout", type=int, default=300,
                        help="longest time to store the events of one step (seconds), default %default")


@dataclass
class Ingest(Filler):
    """Creates a batch of events, step by step with more workers. Each worker has its own tenant."""

    kind: str
    enriched: bool = False

    def prepare(self):
        database.remove_access_events()

    def fill(self, options, size, load):
        event = f"{'an' if self.enriched else 'a'} {self.kind} event"
        charts = [self.chart(load, f"submit {event}", "rate"), self.chart(load, f"deliver {event}", "rate"),
                  self.chart(load, f"deliver {event}", "latency")]
        events = splitBatch(options.batch, options.workers)[load.clients]
        yield ptStep(self.step_name(load, f"ingest {self.kind} events"),
                     partial(self.measure, options, size, load.clients, events, charts), charts, self.load_text(options))

    def load_text(self, options) -> str:
        return (
            f"Each worker publishes {self.kind} events of {options.event_size} bytes for its own tenant to Event Broker, "
            f"{options.events_per_request} in a request.{' Every event also gets an enrichment.' if self.enriched else ''}"
        )

    def measure(self, options, size, workers, events, charts):
        source = f"perf-{self.kind}-{size}-{workers}"
        before = database.size()
        since = database.now()
        k6 = load.run(
            "ingest.js", f"ingest-{self.kind}-{workers}", {"test": f"ingest {self.kind}", "workers": workers, "size": size},
            url=stack.server_url, token=world.PRODUCER_TOKEN, world=json.dumps(world.for_k6()), source=source,
            workers=workers, events=events, event_size=options.event_size, enriched=int(self.enriched),
            events_per_request=options.events_per_request, first_round=int(size < options.batch * 2), timeout="30m",
        )
        accepted = k6.get("audit_accepted_events")
        begin, end = k6.begin.timestamp(), k6.end.timestamp()
        delivery = database.delivery(source, since, accepted, self.enriched, options.delivery_timeout)
        # An event that Event Broker accepted must be in the storage
        common = {
            "errors": events - accepted + abs(accepted - delivery["delivered"]), "loops": events,
            # The server works until the last event is stored
            "begin": begin, "end": max(end, delivery["finished"]), "cmdline": k6.cmdline,
        }
        load_text = self.load_text(options)
        submission, rate, latency = charts
        yield ptResult(*submission, accepted / (end - begin), "events/sec", attribs=before,
                     description=f"{load_text} The result is the rate of the events that Event Broker accepted.", **common,
                     # One worker sends only a few events in a round, so this rate changes more than the others
                     **{**STEADY_RATE, "threshold": 30})
        yield ptResult(*rate, delivery["rate"], "events/sec", attribs=before,
                     description=f"{load_text} The result is the rate of the events that arrived in the audit storage.", **common,
                     **STEADY_RATE)
        yield ptResult(
            *latency, delivery["p95"], "ms, p95", less_better=True,
            attribs={**before, "p50": delivery["p50"], "p99": delivery["p99"]},
            description=f"{load_text} The result is the time from the creation of an event until its commit in the storage.",
            **common, **STEADY_LATENCY,
        )


@dataclass
class Search(Probe):
    """Repeats one search, with one worker in each tenant."""

    load = FixedLoad(1, 16)  # not a field: it has no type

    title: str
    filter: str = ""
    # The server reads more events to find a page when the tenant has more of them
    growing: bool = False

    def probe(self, options, size, load):
        charts = [self.chart(load, self.title, "latency")]
        yield ptStep(self.step_name(load, self.title), partial(self.measure, options, size, load.clients, charts[0]), charts,
                     self.description(options),
                     # Every search writes an audit event, but the step before has waited until all of them were stored
                     pause=None if load.clients == 1 else options.short_pause)

    def description(self, options) -> str:
        limit = f"{options.probe_duration:g} seconds" + (f" or {options.probe_loops} requests" if options.probe_loops else "")
        return (
            f"Each worker repeats one search in its own tenant for {limit}. It returns a page of up to 50 events, {f'filter: {self.filter}' if self.filter else 'without a filter'}. "
            "The result is the response time."
        )

    def measure(self, options, size, workers, chart):
        before = database.size()
        since = database.now()
        k6 = load.run(
            "search.js", f"search-{workers}-" + "".join(c if c.isalnum() else "-" for c in self.title.lower()),
            {"test": f"{self.title}, {workers}", "workers": workers, "size": size},
            url=stack.server_url, token=world.READER_TOKEN, tenants=json.dumps(world.TENANTS[:workers]),
            filter=self.filter, duration=options.probe_duration, loops=options.probe_loops,
        )
        # Every search writes an audit event. They must not slow down the next test.
        database.wait_for_access_events(since, k6.get("http_reqs"), options.delivery_timeout)

        def ms(value):
            return k6.get("audit_search_duration", value)

        yield ptResult(
            *chart, ms("p(95)"), "ms, p95", less_better=True,
            begin=k6.begin.timestamp(), end=k6.end.timestamp(),
            errors=k6.get("audit_failed_requests") + k6.get("audit_incomplete_pages"), loops=ms("count"),
            attribs={**before, "p50": round(ms("p(50)"), 1), "p99": round(ms("p(99)"), 1),
                     "found_min": k6.get("audit_found_events", "min"), "found_max": k6.get("audit_found_events", "max")},
            description=self.description(options), cmdline=k6.cmdline, **(GROWING_LATENCY if self.growing else STEADY_LATENCY),
        )


FILTER_A = f"actor/id eq {world.KNOWN_ACTOR}"
FILTER_B = "tags/any(t: t eq 'security') and outcome eq 'failure'"
FILTER_C = f"contains(subject_label, '{world.KNOWN_LABEL}')"

TESTS = [
    Ingest("raw"),
    Ingest("enriched", enriched=True),
    Search("get the 50 latest events"),
    Search("get 50 events, filter A (actor)", FILTER_A),
    Search("get 50 events, filter B (tag and outcome)", FILTER_B),
    # Its matches are only in the first round, see GET-R4 in REQUIREMENTS.md
    Search("get 50 events, filter C (part of a label)", FILTER_C, growing=True),
]


if __name__ == "__main__":
    options = suite.parse()
    if max(options.workers) > len(world.TENANTS):
        suite.parser.error(f"at most {len(world.TENANTS)} workers, one for each tenant")
    with suite.server(world.configure) as stack:
        load = suite.k6()
        database = Database(stack.connect("audit_storage"))
        suite.describe_gear(
            storage=database.version(), event_broker="PostgreSQL", partitions=world.PARTITIONS, event_size=options.event_size, events_per_request=options.events_per_request,
        )
        # With --existing-db, the run continues at the number of events that are in the storage. The searches of
        # the previous run left access events, they are not a part of the volume
        if options.existing_db:
            database.remove_access_events()
        code = suite.run(TESTS, start=suite.start_volume(database.size()["db_events"]), volume=database.volume)
    sys.exit(code)
