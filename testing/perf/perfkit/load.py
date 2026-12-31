"""The kinds of tests, their load, and their names.

What a test does with the volume:

    Filler       adds data, the volume grows
    Probe        works with the data that is there, the volume stays the same

How many clients work at the same time:

    fixed        the same clients at every volume, for example 1, 8, and 64 workers.
                 It asks: does the same work get slower when there is more data?
    progressive  a part of the volume, for example 5% of all tenants. The load grows together with the data.
                 It asks: does the gear keep up when it has more users, and not only more data?

Every result has a name with both, and all suites use the same pattern:

    Filler, fixed load: create a task, rate, 8 workers
    Probe, fixed load: get a task, latency, 64 workers
    Probe, progressive load: create a task, rate, 5% of all tenants

Every result also has the same things as fields, in its attributes: `operation` ("create a task"), `measure` ("rate"),
`workers` (the number of clients), `load` ("fixed" or "progressive"), `role` ("Filler" or "Probe"), and `scope` if the test
has one ("large tenant"). PerfTracker finds "all searches" or "everything with 64 workers" by them, and does not need
to read the names. A test only has to say its `scope`, the rest comes from `chart()`.

A test makes its names with `chart()`:

    class Search(Probe):
        load = FixedLoad()                     # a step for each number of `--workers`

        def probe(self, options, size, load):  # `load.clients` is the number of clients of this step
            charts = [self.chart(load, "search by customer", what) for what in ("rate", "latency")]
            yield ptStep(self.step_name(load, "search by customer"), partial(self.measure, load.clients, charts), charts)

    class Connect(Probe):
        load = ProgressiveLoad("tenants")      # a step for each number of `--load-percents`
        ...                                    # the same, but `load.clients` grows with the volume
"""

from dataclasses import dataclass, replace
from functools import partial
from typing import Iterable, Iterator

from perftrackerlib.growth import ptResult, ptStep

# How a result should change when the data grows, for `ptResult(*chart, ..., **STEADY_LATENCY)`. The thresholds are a bit above
# the difference between equal runs, and a point that is better than the zone is fine. See "The expected growth" in README.md
STEADY_RATE = {"expected": "flat", "threshold": 20}
STEADY_LATENCY = {"expected": "flat", "threshold": 30}
# The work itself grows, for example the number of rows to count or the number of clients that wait
GROWING_LATENCY = {"expected": "linear-growing", "threshold": 30}


@dataclass(frozen=True)
class Load:
    """The load of one step."""

    kind: str
    # How many clients work at the same time
    clients: int
    # The end of the names: "8 workers". It is the same in all rounds, so a progressive load has its percent here
    label: str
    # For people: the kind, how many clients there are at this volume, and how to read the chart
    text: str
    percent: float = 0

    def attribs(self) -> dict:
        return {"load": self.kind, "load_clients": self.clients} | ({"load_percent": self.percent} if self.percent else {})


class FixedLoad:
    """The same number of workers at every volume. Without numbers, they come from the option `--workers`."""

    kind = "fixed"

    def __init__(self, *workers: int):
        self._workers = workers

    def at(self, options, size: int) -> Iterator[Load]:
        for workers in self._workers or options.workers:
            label = f"{workers} worker{'s' if workers > 1 else ''}"
            text = f"Fixed load: {label} at every volume. From point to point of the chart, only the amount of data changes."
            yield Load(self.kind, workers, label, text)


class ProgressiveLoad:
    """A part of the volume. `unit` is what the volume counts. Without percents, they come from `--load-percents`."""

    kind = "progressive"

    def __init__(self, unit: str, *percents: float):
        self._unit, self._percents = unit, percents

    def at(self, options, size: int) -> Iterator[Load]:
        for percent in self._percents or options.load_percents:
            clients = max(round(size * percent / 100), 1)
            label = f"{percent:g}% of all {self._unit}"
            text = (f"Progressive load: {label} in the database work at the same time, {clients:,} of {size:,} in this "
                    "point. From point to point of the chart, both the amount of data and the number of clients grow.")
            yield Load(self.kind, clients, label, text, percent)


class _Test:
    """What a filler and a probe have in common: the names, and the load in the description and attributes of each result."""

    role = ""
    about = ""
    load = FixedLoad()
    # The part of the data that the test works with, if it is not all of it: "large tenant". It is a field of every result,
    # and it is cut out of their `operation`, so that the same operation has the same name for every scope
    scope = ""

    def chart(self, load: Load, test: str, what: str = "") -> tuple:
        """The chart and the line of a result: (group, tag).

        `test` is what one client does, in lower case: "create a task". `what` is what the result measures: "rate" or
        "latency". PerfTracker cuts the first "8 workers" or "10 tenants" out of the tag, as the name of the line. So `test`
        must not have a number of workers, clients, users, connections, or tenants: write "one tenant" or "1K tenants"."""
        group = f"{self.role}, {load.kind} load: {test}" + (f", {what}" if what else "")
        chart = group, f"{group}, {load.label}"
        # Not a field of the class: a dataclass of a suite would take it as its own
        self.__dict__.setdefault("_fields", {})[chart] = {**self._test_fields(test, what), "workers": load.clients}
        return chart

    def _test_fields(self, test: str, what: str) -> dict:
        """What a result measures, as attributes: PerfTracker groups the results by them."""
        scope = self.scope
        operation = test.replace(f", {scope}", "", 1).strip() if scope else test
        fields = {"operation": operation, "measure": what, "scope": scope, "role": self.role}
        return {name: value for name, value in fields.items() if value}

    def step_name(self, load: Load, test: str) -> str:
        """The name of a step, for the output and for the page of a running job. A step can have several results."""
        return self.chart(load, test)[1]

    def _steps(self, options, size: int, load: Load) -> Iterable[ptStep]:
        raise NotImplementedError

    def steps(self, options, size: int) -> Iterator[ptStep]:
        for load in self.load.at(options, size):
            text = f"{self.about} {load.text}"
            for step in self._steps(options, size, load):
                step = replace(step, run=partial(self._run, step.run, load, text), description=f"{text} {step.description}")
                # The X axis is the volume, but the clients of a progressive load grow with it. So its results say how many
                # clients the gear holds, and not how much slower it is with more data
                if load.kind == ProgressiveLoad.kind and not step.dimension:
                    step = replace(step, dimension="connections")
                yield step

    def _run(self, run, load: Load, text: str) -> Iterator[ptResult]:
        fields = self.__dict__.get("_fields", {})
        for result in run():
            # A chart can have its own number of workers: the first read of Event Broker always has one
            own = fields.get((result.group, result.tag), {})
            result.attribs = {**(result.attribs or {}), **load.attribs(), "workers": load.clients, **own}
            result.description = f"{text} {result.description}"
            yield result


class Filler(_Test):
    """A test that adds `--batch` items in a round. A subclass has `fill()`.

    Its load is fixed: the batch is divided between the numbers of workers, see `splitBatch` of perftrackerlib."""

    role = "Filler"
    about = "Filler: this test adds data."

    def grows(self, options) -> int:
        return options.batch

    def fill(self, options, size: int, load: Load) -> Iterable[ptStep]:
        """The steps with this load. `size` is the volume before all steps of this test."""
        raise NotImplementedError

    def _steps(self, options, size, load):
        return self.fill(options, size, load)


class Probe(_Test):
    """A test that runs at the current volume and leaves it as it was. A subclass has `load` and `probe()`."""

    role = "Probe"
    about = "Probe: this test does not change the amount of data."

    def grows(self, options) -> int:
        return 0

    def probe(self, options, size: int, load: Load) -> Iterable[ptStep]:
        """The steps with this load. Usually it is one. They run one after another, before the steps of the next load."""
        raise NotImplementedError

    def _steps(self, options, size, load):
        return self.probe(options, size, load)
