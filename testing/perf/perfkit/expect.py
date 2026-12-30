"""What every suite expects from the load of the containers during a step, and why. A run proves it or disproves it.

The other expectations are numbers for the results: `ptStep(..., **expecting(scaling=SCALING, slower={500_000: 60}))`. The page
of the job has a column for each kind of them, see "Which problems are found" in README.md.

A guard is about the test itself. If one is disproved, the results of the step say nothing about the gear, and PerfTracker
shows them as not valid. An expectation is about the gear: `ptStep(..., **expecting(FROM_MEMORY, NO_TEMP_FILES))`.

The names are the panels and the series of the dashboard `perf-run`. The value is the 95th percentile during the load of
the step, a share is in percents. See `perftrackerlib.expect`. It needs `--metrics-url`: without the
metrics every verdict is "not measured"."""

import inspect

from perftrackerlib.expect import ptExpect
from perftrackerlib.growth import ptGrowthSuite
from perftrackerlib.rules import ptConnections, ptScaling

# perftrackerlib 0.26 has predefined expectations: the load client and the computer have room, the containers are quiet before
# a step, and no log has an error. Every suite gets them without a word, see `perftrackerlib.guards`
HAS_PREDEFINED = "errors" in inspect.signature(ptGrowthSuite.run).parameters

# The test itself, only for an older perftrackerlib
GUARDS = [
    ptExpect("CPU: client", "throttled", "<", 1,
             because="a client that is stopped by its CPU limit sends less than it should, so the result is its own limit"),
    ptExpect("Memory: client", "used, % of the limit", "<", 90, because="a client without memory slows down or is killed"),
    # Not the pressure of the CPU: a container that waits because of its own limit counts as pressure of the whole host
    ptExpect("CPU: host", "% of all CPUs", "<", 90,
             because="without a free CPU the containers disturb each other, and the result depends on the computer"),
    ptExpect("Pressure of the Docker host", "memory", "<", 1, because="the computer must not swap during a test"),
]

# The gear. Use them where the reason is true for the test
FROM_MEMORY = ptExpect("Cache", "cache hits", ">", 99,
                       because="the rows and the indexes that the request needs fit the memory of the database")
NO_TEMP_FILES = ptExpect("Temporary files", "written", "=", 0,
                         because="no query sorts or joins more rows than fit its memory")
NO_DEADLOCKS = ptExpect("Locks and deadlocks", "deadlocks per second", "=", 0,
                        because="the requests take their locks in one order")
SERVER_MEMORY = ptExpect("Memory: server", "used, % of the limit", "<", 80,
                         because="the server keeps no data of the requests after their answers")

# What more workers must give, for a test where they do not wait for each other. A gear can have its own formula
SCALING = ptScaling(until=8, efficiency=0.5, because="the requests do not wait for each other, so up to 8 workers each one "
                    "gives at least a half of what a single worker gives")


def holding(connections: int, because: str):
    """How many open connections the gear must hold, for `expecting(connections=holding(10_000, because="..."))`.

    Take the number from a requirement or from a model: the memory of the server, divided by the memory of a connection."""
    return ptConnections(connections, because)


def guards(*containers) -> dict:
    """For `ptGrowthSuite.run()`. Before each step the suite waits until the
    `containers` are quiet, so that the work of one test does not go into the next one."""
    return {"quiet": list(containers)} if HAS_PREDEFINED else {"guards": GUARDS, "quiet": list(containers)}


def expecting(*expectations, **numbers) -> dict:
    """For `ptStep`: what its load and its results must be.

    `numbers` are the parameters of `ptStep`: `slower`, `scaling`, `connections`, `errors_allowed`, `dimension`, `because`."""
    return {"expect": list(expectations), **numbers}
