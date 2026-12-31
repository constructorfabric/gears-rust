"""The common part of the performance suites of gears. The loop of the rounds is in perftrackerlib, `ptGrowthSuite`."""

from perftrackerlib import perftrackerlib_require_version

perftrackerlib_require_version("0.24.0")  # exits with a message

from perftrackerlib.metrics.dashboards import ptChart, ptRow  # noqa: E402

from .expect import (  # noqa: E402
    FROM_MEMORY, NO_DEADLOCKS, NO_TEMP_FILES, SCALING, SERVER_MEMORY, expecting, holding,
)
from .gear import GearSuite  # noqa: E402
from .load import (  # noqa: E402
    GROWING_LATENCY, STEADY_LATENCY, STEADY_RATE, Filler, FixedLoad, Load, Probe, ProgressiveLoad,
)

__all__ = [
    "FROM_MEMORY", "NO_DEADLOCKS", "NO_TEMP_FILES", "SCALING", "SERVER_MEMORY", "expecting", "holding",
    "GROWING_LATENCY", "STEADY_LATENCY", "STEADY_RATE", "Filler", "FixedLoad", "GearSuite", "Load", "Probe", "ProgressiveLoad",
    "ptChart", "ptRow",
]
